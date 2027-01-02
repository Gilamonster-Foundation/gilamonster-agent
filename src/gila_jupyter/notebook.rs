#![allow(unused_imports)]
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::cli::*;
use super::process::*;
use super::registry::*;
use super::serde_compat::*;
use super::server::*;
#[cfg(windows)]
use super::windows::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterExecuteParams {
    /// Path to the notebook file (.ipynb)
    pub notebook_path: String,
    /// Optional working directory to execute the notebook in.
    /// If not provided, uses the notebook's parent directory.
    pub working_dir: Option<String>,
    /// Per-cell execution timeout in seconds, passed to nbconvert's
    /// `ExecutePreprocessor.timeout`. A cell that exceeds this is interrupted
    /// and marks the notebook as failed. Default: 300.
    pub timeout_seconds: Option<u64>,
    /// Whether to save the executed notebook with outputs (default: true)
    pub save_outputs: Option<bool>,
    /// Kernel name to use (default: python3)
    pub kernel_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterExecuteResult {
    /// Whether execution succeeded
    pub success: bool,
    /// Path to the executed notebook
    pub notebook_path: String,
    /// Number of code cells executed (markdown/raw cells are not counted)
    pub cells_executed: usize,
    /// Number of code cells whose execution produced an error
    pub cells_failed: usize,
    /// Execution time in seconds
    pub execution_time_seconds: f64,
    /// Error message if any
    pub error: Option<String>,
    /// Cell outputs summary
    pub cell_outputs: Vec<CellOutputSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellOutputSummary {
    pub cell_index: usize,
    pub cell_type: String,
    pub success: bool,
    pub output_count: usize,
    pub error: Option<String>,
}

/// Resolve a notebook path to an absolute canonical path.
/// Absolute paths are returned as-is.
/// Relative paths are resolved against the working directory.
pub(crate) fn resolve_notebook_path(notebook: &str, working_dir: Option<&str>) -> Result<PathBuf> {
    let notebook_input = PathBuf::from(notebook);
    let resolved = if notebook_input.is_absolute() {
        notebook_input
    } else {
        let work = working_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        work.join(&notebook_input)
    };

    resolved.canonicalize().with_context(|| {
        format!(
            "Failed to resolve notebook path: {} (working_dir: {:?})",
            notebook, working_dir
        )
    })
}

/// Execute a Jupyter notebook using nbconvert.
pub fn execute_notebook(params: JupyterExecuteParams) -> Result<JupyterExecuteResult> {
    let start_time = std::time::Instant::now();

    // Resolve notebook path using production resolver
    let notebook_path =
        resolve_notebook_path(&params.notebook_path, params.working_dir.as_deref())?;

    // Determine working_dir for execution: notebook's parent if not explicitly specified.
    let working_dir = match params.working_dir.as_ref().map(PathBuf::from) {
        Some(d) => d,
        None => notebook_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    if !notebook_path.exists() {
        anyhow::bail!("Notebook not found: {}", notebook_path.display());
    }

    let timeout = params.timeout_seconds.unwrap_or(300);
    let save_outputs = params.save_outputs.unwrap_or(true);
    let kernel_name = params.kernel_name.unwrap_or_else(|| "python3".to_string());

    // Build the nbconvert command (env-scrubbed through the shared helper)
    let mut cmd = jupyter_cmd();
    cmd.arg("nbconvert")
        .arg("--execute")
        .arg("--to")
        .arg("notebook")
        .arg("--inplace")
        .arg("--ExecutePreprocessor.kernel_name")
        .arg(&kernel_name)
        .arg("--ExecutePreprocessor.timeout")
        .arg(timeout.to_string())
        .arg(&notebook_path) // Pass RESOLVED path to nbconvert
        .current_dir(&working_dir);

    if !save_outputs {
        cmd.arg("--no-output");
    }

    let output = cmd
        .output()
        .context("Failed to execute jupyter nbconvert. Is jupyter installed?")?;

    let execution_time = start_time.elapsed().as_secs_f64();

    let success = output.status.success();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse outputs from the executed notebook. nbconvert `--inplace` writes
    // partial outputs (up to and including the failing cell) even on error, so
    // parse best-effort to surface which cell failed. On a non-success run
    // where the file is unreadable, fall back to an empty list.
    let cell_outputs = match parse_notebook_outputs(&notebook_path) {
        Ok(o) => o,
        Err(_) if !success => vec![],
        Err(e) => return Err(e),
    };

    // Count only executed code cells; markdown/raw cells are not "executed".
    let cells_executed = cell_outputs
        .iter()
        .filter(|c| c.cell_type == "code")
        .count();
    let cells_failed = cell_outputs
        .iter()
        .filter(|c| c.cell_type == "code" && !c.success)
        .count();

    Ok(JupyterExecuteResult {
        success,
        notebook_path: params.notebook_path,
        cells_executed,
        cells_failed,
        execution_time_seconds: execution_time,
        error: if success {
            None
        } else {
            Some(format!("stdout: {stdout}\nstderr: {stderr}"))
        },
        cell_outputs,
    })
}

/// Parse cell outputs from an executed notebook.
pub(crate) fn parse_notebook_outputs(notebook_path: &Path) -> Result<Vec<CellOutputSummary>> {
    use nbformat::{parse_notebook, v4, Notebook};
    use std::fs;

    let content = fs::read_to_string(notebook_path).context("Failed to read notebook")?;
    let nb = parse_notebook(&content).context("Failed to parse notebook")?;

    let cells = match nb {
        Notebook::V4(nb) => nb.cells,
        Notebook::Legacy(nb) => {
            // Upgrade legacy notebook to v4
            let upgraded = nbformat::upgrade_legacy_notebook(nb)?;
            upgraded.cells
        }
    };

    let mut summaries = Vec::new();

    for (idx, cell) in cells.iter().enumerate() {
        let cell_type = match cell {
            v4::Cell::Code { .. } => "code",
            v4::Cell::Markdown { .. } => "markdown",
            v4::Cell::Raw { .. } => "raw",
        };

        let mut success = true;
        let mut output_count = 0;
        let mut error = None;

        if let v4::Cell::Code { outputs, .. } = cell {
            output_count = outputs.len();
            for output in outputs {
                if let v4::Output::Error(v4::ErrorOutput { ename, evalue, .. }) = output {
                    success = false;
                    error = Some(format!("{ename}: {evalue}"));
                    break;
                }
            }
        }

        summaries.push(CellOutputSummary {
            cell_index: idx,
            cell_type: cell_type.to_string(),
            success,
            output_count,
            error,
        });
    }

    Ok(summaries)
}
