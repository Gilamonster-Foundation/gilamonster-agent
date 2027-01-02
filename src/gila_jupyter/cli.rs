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

use super::notebook::*;
use super::process::*;
use super::registry::*;
use super::serde_compat::*;
use super::server::*;
#[cfg(windows)]
use super::windows::*;


/// `gila jupyter …` subcommands. The whole enum (and the `Jupyter` arm of the
/// top-level `Command`) is compiled out unless the `jupyter` feature is on.
#[derive(clap::Subcommand, Debug, PartialEq, Eq)]
pub enum JupyterCmd {
    /// Execute a Jupyter notebook (.ipynb) in place via `jupyter nbconvert`.
    Execute {
        /// Path to the notebook file (.ipynb).
        notebook_path: PathBuf,
        /// Working directory for execution (default: the notebook's parent dir).
        #[arg(long)]
        working_dir: Option<String>,
        /// Per-cell execution timeout in seconds (default: 300).
        #[arg(long)]
        timeout: Option<u64>,
        /// Kernel name (default: python3).
        #[arg(long)]
        kernel: Option<String>,
        /// Do not save outputs into the notebook (default: outputs are saved).
        #[arg(long)]
        no_save_outputs: bool,
    },
    /// Start a durable Jupyter notebook server bound to a typed loopback IP.
    Start {
        /// Working directory for the server (default: current directory).
        #[arg(long)]
        working_dir: Option<String>,
        /// Port to run the server on (default: 8888).
        #[arg(long)]
        port: Option<u16>,
        /// Bind address — must be a typed loopback IP (for example 127.0.0.1 or ::1).
        #[arg(long)]
        host: Option<String>,
        /// Auth token. Headless use requires this, --password, or
        /// --password-hash; --open-browser may generate a private token.
        #[arg(long)]
        token: Option<String>,
        /// Plaintext password; hashed with argon2 before being passed to jupyter.
        #[arg(long)]
        password: Option<String>,
        /// Already-hashed `argon2:$argon2id$…` PHC string (takes precedence over
        /// `--password`).
        #[arg(long)]
        password_hash: Option<String>,
        /// Open the operator's browser on start. This permits Gila to generate
        /// initial authentication when no explicit credential was supplied.
        #[arg(long)]
        open_browser: bool,
        /// Extra flags. Only exact --ServerApp.default_url spellings are allowed.
        #[arg(long, value_delimiter = ' ')]
        extra: Option<Vec<String>>,
    },
    /// Stop a Jupyter server by its handle id (from `gila jupyter start`).
    Stop {
        /// Opaque handle id returned by `gila jupyter start`.
        handle_id: u64,
    },
    /// Query a Jupyter server's status + kernels by handle id.
    Status {
        /// Opaque handle id returned by `gila jupyter start`.
        handle_id: u64,
    },
    /// List all durable Jupyter registrations, including unreachable servers.
    List,
    /// Bootstrap: modernize pixi.toml from [project] to [workspace] syntax.
    Bootstrap {
        /// Auto-confirm the update (preview-only by default).
        #[arg(long)]
        confirm: bool,
        /// Working directory (default: current directory).
        #[arg(long)]
        working_dir: Option<String>,
    },
}
