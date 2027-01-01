//! `gila helper-server`: the MCP server that gives gila's model its helper
//! tools (#106). It lives as long as the session that started it.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::helpers::{Helpers, Report, Request, State};
use crate::mcp_server::Tools;
use newt_mcp_config::McpServerEntry;

/// The name the model sees in front of each tool.
pub const SERVER_NAME: &str = "helpers";
/// The longest `helper_status` waits, well inside newt's request timeout.
const MAX_WAIT: Duration = Duration::from_secs(20);
/// How much of a helper's output `helper_status` shows.
const OUTPUT_BYTES: usize = 4 * 1024;

/// The entry that mounts this server in a session working in `workspace`, whose
/// newt configuration is `config`.
///
/// # Errors
/// When gila's own program can't be found, or a path isn't valid text.
pub fn mcp_entry(
    workspace: &Path,
    config: &Path,
    config_dir: Option<&Path>,
) -> Result<McpServerEntry> {
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_string)
            .with_context(|| format!("{} is not valid text", path.display()))
    };
    let gila = std::env::current_exe().context("failed to find gila's own program")?;
    let mut args = vec!["helper-server".into(), "--config".into(), text(config)?];
    if let Some(dir) = config_dir {
        args.extend(["--config-dir".into(), text(dir)?]);
    }
    args.extend(["--".into(), text(workspace)?]);
    Ok(crate::capabilities::stdio_entry(
        SERVER_NAME,
        text(&gila)?,
        args,
    ))
}

/// The helpers as a set of MCP tools. When there are none, every call says why.
impl Tools for Result<Helpers> {
    fn name(&self) -> &'static str {
        "gila-helpers"
    }

    fn list(&self) -> Value {
        tools()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
        call(self, name, arguments)
    }
}

fn call(helpers: &mut Result<Helpers>, name: &str, arguments: Value) -> Result<Value> {
    let helpers = match helpers {
        Ok(helpers) => helpers,
        Err(error) => bail!("helpers are unavailable: {error:#}"),
    };
    let id = || {
        arguments["id"]
            .as_str()
            .context("`id` is required, for example \"h1\"")
    };
    match name {
        "helper_start" => {
            let request: Request = serde_json::from_value(arguments.clone())?;
            Ok(json!({
                "helper": helpers.start(&request)?,
                "note": "It works from the last commit, so uncommitted changes are not there.",
            }))
        }
        "helper_list" => Ok(json!({"helpers": helpers.list()?})),
        "helper_status" => {
            let id = id()?;
            let wait = Duration::from_secs(arguments["wait_seconds"].as_u64().unwrap_or(0));
            let report = wait_for(helpers, id, wait.min(MAX_WAIT))?;
            Ok(json!({"helper": report, "output": helpers.output(id, OUTPUT_BYTES)?}))
        }
        "helper_changes" => {
            let id = id()?;
            Ok(json!({"helper": helpers.report(id)?, "changes": helpers.changes(id)?}))
        }
        "helper_stop" => Ok(json!({"helper": helpers.stop(id()?)?})),
        "helper_discard" => {
            let id = id()?;
            helpers.discard(id)?;
            Ok(json!({"discarded": id}))
        }
        other => bail!("unknown tool {other:?}"),
    }
}

fn wait_for(helpers: &mut Helpers, id: &str, wait: Duration) -> Result<Report> {
    let started = Instant::now();
    loop {
        let report = helpers.report(id)?;
        if report.status.state != State::Running || started.elapsed() >= wait {
            return Ok(report);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn tools() -> Value {
    let id = json!({"type": "string", "description": "The helper, for example \"h1\"."});
    let strings = |description: &str| json!({"type": "array", "items": {"type": "string"}, "description": description});
    let one = |name: &str, description: &str| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object", "properties": {"id": id}, "required": ["id"],
                "additionalProperties": false
            }
        })
    };
    json!([
        {
            "name": "helper_start",
            "description": "Give one task to a newt helper agent and return at once. The helper \
                works in its own copy of the repository, at the last commit, confined to the \
                permissions you list. It can't see this conversation, so put everything it needs \
                in the task. Nothing it does reaches the operator's files until you apply it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "What to do, and how to tell it is done."},
                    "title": {"type": "string", "description": "A short name for lists."},
                    "write": strings("Paths it may change, relative to the repository. Default: all of it."),
                    "programs": strings("Programs it may run. Default: any, all confined to its copy."),
                    "hosts": strings("Network hosts it may reach. Default: none.")
                },
                "required": ["task"],
                "additionalProperties": false
            }
        },
        {
            "name": "helper_list",
            "description": "List this session's helpers and how each is doing.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "helper_status",
            "description": "Show one helper's state (running, finished, failed or stopped) and the \
                end of its output. It can wait for the helper to end.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id,
                    "wait_seconds": {
                        "type": "integer", "minimum": 0, "maximum": MAX_WAIT.as_secs(),
                        "description": "Wait up to this long for it to end. Default: 0."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        one("helper_changes", "Show what a helper that has ended changed, as a diff. To keep the \
            changes, review them and run `git apply` on the patch file."),
        one("helper_stop", "Stop a helper. What it has changed so far stays available."),
        one("helper_discard", "Stop a helper and delete its copy of the repository.")
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_without_helpers_says_why() {
        let mut unavailable: Result<Helpers> = Err(anyhow::anyhow!("no newt here"));
        for tool in tools().as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let error = Tools::call(&mut unavailable, name, json!({"id": "h1"})).unwrap_err();
            assert!(format!("{error:#}").contains("no newt here"), "{error:#}");
        }
    }
}
