//! gilamonster-agent — the Gilamonster agent matrix (library surface).
//!
//! **Inherits** newt-agent's "airframe" — the lean chat + agentic-coding TUI,
//! the object-capability identity (signed, attenuation-only `AgentKey`
//! caveats), the ACP worker and coder — over a git dependency on the
//! `newt-agent` repo, and **extends** it into a Hermes/Thoon-style multi-agent
//! matrix.
//!
//! newt is the cell; gilamonster-agent is the organism. The extension point is
//! a *separate binary* (`gila`), not a plugin slot — which is exactly why newt
//! stays "opinionated, not extensible."
//!
//! This module holds the testable, side-effect-free surface (CLI shape, the
//! `matrix` scaffold rendering, the identity-path resolution). The `gila`
//! binary (`src/main.rs`) is a thin shim that parses argv and either hands off
//! to newt's TUI or prints what these functions return. Keeping the logic here
//! is what lets the gate hold a real coverage floor on a near-empty crate.
//!
//! The matrix layer — many newt airframes over the agent-mesh airspace, drake
//! lifecycle, orchestration, and the rich settings/dashboard surfaces — lands
//! on top in the cowork / hotseat issues (#8-#11).

use std::path::{Path, PathBuf};

pub mod agents_manifest;
pub mod authority;
pub mod brand;
pub mod build_info;
pub mod capabilities;
pub mod carried;
#[cfg(feature = "langchain")]
pub mod chain;
pub mod cli;
pub mod cockpit;
// The cockpit family lives under `cockpit/`; re-exported here so the
// historical top-level paths (gilamonster_agent::keys, ::pty, ::layout, …)
// keep working unchanged.
pub use cockpit::{cockpit_app, keys, layout, pane_backend, pty};
pub mod cowork;
pub mod delegate;
pub mod display;
pub mod docked;
pub mod fleet;
pub mod follow;
pub mod gila_board;
pub mod gila_cache;
#[cfg(feature = "native-git")]
pub mod gila_checkpoint;
pub mod gila_commit_msg;
pub mod gila_completion;
pub mod gila_daily;
pub mod gila_dev;
pub mod gila_dock;
#[cfg(feature = "native-git")]
pub mod gila_git;
pub mod gila_ideas;
pub mod gila_init;
#[cfg(feature = "native-git")]
pub mod gila_insights;
#[cfg(feature = "jupyter")]
pub mod gila_jupyter;
#[cfg(feature = "native-git")]
pub mod gila_log;
pub mod gila_logs;
pub mod gila_meeting;
#[cfg(feature = "jupyter")]
pub mod gila_pixi;
pub mod gila_projects;
pub mod gila_prompt;
pub mod gila_status;
pub mod gila_todos;
pub mod gila_update;
pub mod gila_version;
#[cfg(feature = "voice")]
pub mod gila_voice;
pub mod gila_worktree;
pub mod gila_wsl;
pub mod helper_server;
pub mod helpers;
pub mod hotseat;
pub mod launch;
pub mod manifest;
pub mod mcp_server;
pub mod members;
#[cfg(feature = "python-bridge")]
pub mod python_bridge;
pub mod scrybe;
pub mod session_config;
pub mod solve;
pub mod solve_contract;
pub mod speech;
pub mod turn_log;
pub mod venv;

pub use cli::{
    identity_line, matrix_report, CapabilitiesCmd, CheckpointCmd, Cli, Command, DisplayCmd, GitCmd,
    LogActivityCmd, LogCmd, LogPromptCmd, PromptCmd, WorktreeCmd,
};

/// Print one newt config notice (a migration hint, a deprecation) to stderr.
/// newt's `Config::resolve` / `Config::load` report through a callback so the
/// caller owns the surface; gila has no TUI notice strip, so stderr it is.
pub fn report_notice(notice: newt_core::tty::Notice<'static>) {
    eprintln!("{}", notice.line());
}

/// `newt_core::Config::resolve` with notices routed to [`report_notice`] — the
/// one call site shape every gila surface uses.
pub fn resolve_config() -> anyhow::Result<newt_core::Config> {
    Ok(newt_core::Config::resolve(&mut report_notice)?)
}

/// Where gila keeps its files: `GILA_HOME`, or `.gila` in the home directory.
///
/// # Errors
/// When `GILA_HOME` is empty, or there is no home directory.
pub fn gila_home() -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    match std::env::var_os("GILA_HOME") {
        Some(value) if value.is_empty() => anyhow::bail!("GILA_HOME must not be empty"),
        Some(value) => Ok(PathBuf::from(value)),
        None => Ok(std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .context("failed to determine the home directory")?
            .join(".gila")),
    }
}

/// Resolve the workspace path for `gila code`, mirroring how the binary threads
/// the optional positional path into `newt_tui::run_code`. Returns the borrow
/// the TUI entry expects (`Option<&Path>`).
pub fn code_path(path: &Option<PathBuf>) -> Option<&Path> {
    path.as_deref()
}

/// Resolve the typescript `gila follow` will tail.
///
/// Threads the optional positional `logpath` and `--dir` into
/// [`follow::locate_typescript`]: an explicit `logpath` wins (it need not exist
/// yet — the tail waits for `script -F` to create it); otherwise the newest file
/// in `dir` (defaulting to the current directory) is chosen. Pure resolution so
/// the binary's `Follow` arm only has to act on the result.
pub fn follow_target(logpath: &Option<PathBuf>, dir: &Option<PathBuf>) -> Option<PathBuf> {
    let cwd = PathBuf::from(".");
    let search_dir = dir.as_deref().unwrap_or(&cwd);
    follow::locate_typescript(logpath.as_deref(), search_dir)
}

/// The text `gila follow` prints when it cannot locate a typescript to tail —
/// the only side-effect-free arm of the command (the tailing loop itself is the
/// binary's live, side-effecting work). Pure so the "no typescript found"
/// message is unit-tested. The message states the read-only contract so the
/// human knows the agent is a passenger, never a pilot.
pub fn follow_no_target_report(dir: &Option<PathBuf>) -> String {
    let cwd = PathBuf::from(".");
    let search_dir = dir.as_deref().unwrap_or(&cwd);
    format!(
        "gila follow (read-only): no typescript found in {}.\n\
         Start one with `script -F <file>` in another pane, then re-run\n\
         `gila follow <file>` (or `gila follow --dir <dir>`). The agent only\n\
         observes — it never drives your shell.\n",
        search_dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follow_target_prefers_explicit_logpath() {
        let logpath = Some(PathBuf::from("/explicit/typescript"));
        let got = follow_target(&logpath, &None).unwrap();
        assert_eq!(got, PathBuf::from("/explicit/typescript"));
    }

    #[test]
    fn follow_target_finds_newest_in_dir() {
        let dir = tempfile::tempdir().unwrap();
        let ts = dir.path().join("session.typescript");
        std::fs::write(&ts, b"x").unwrap();
        let got = follow_target(&None, &Some(dir.path().to_path_buf())).unwrap();
        assert_eq!(got, ts);
    }

    #[test]
    fn follow_target_none_when_dir_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(follow_target(&None, &Some(dir.path().to_path_buf())).is_none());
    }

    #[test]
    fn follow_no_target_report_states_read_only_and_dir() {
        let report = follow_no_target_report(&Some(PathBuf::from("/var/scripts")));
        assert!(report.contains("read-only"));
        assert!(report.contains("/var/scripts"));
        assert!(report.contains("script -F"));
        assert!(report.contains("never drives your shell"));
    }

    #[test]
    fn code_path_borrows_inner() {
        let owned = Some(PathBuf::from("/tmp/x"));
        assert_eq!(code_path(&owned), Some(Path::new("/tmp/x")));
        assert_eq!(code_path(&None), None);
    }
}
