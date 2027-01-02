//! Runs the members of a shepherded plan (#138).
//!
//! gila has no fence, so it starts the operator's `newt` for each member and
//! each check. That newt confines them. gila keeps the plan, the roster and
//! the worktrees.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use newt_core::agentic::shepherd::worktree_host::{MemberProgram, WorktreeHost};
use newt_core::agentic::CHILD_STRIPPED_AUTHORITY_ENV;
use newt_core::config::NEWT_CONFIG_DIR_ENV;
use newt_core::Config;

/// What runs members for a session in `workspace`.
///
/// `config_file` holds `config`, the operator's own, without the tools gila
/// adds to its session: those run with the operator's access.
///
/// # Errors
/// When there is no `newt`, or the one found can't confine members.
pub fn host(
    workspace: &Path,
    config: &Config,
    config_file: &Path,
) -> Result<newt_tui::ShepherdHost> {
    let program = MemberProgram {
        newt: crate::helpers::find_newt()?,
        env: env(config_file, std::env::var_os(NEWT_CONFIG_DIR_ENV)),
    };
    let check = config
        .tui
        .as_ref()
        .and_then(|tui| tui.shepherd_check.clone());
    let host = WorktreeHost::with_program(PathBuf::from(workspace), program)?;
    Ok(Arc::new(host.with_default_check(check)))
}

/// Settings of the operator's own that newt's members also inherit. newt keeps
/// them from the programs a member runs.
const KEPT: [&str; 3] = [
    "NEWT_SHELL_ENV_PASSTHROUGH",
    "NEWT_TOKEN_PASSPHRASE",
    "NEWT_VENV",
];

/// A member is newt: it gets the operator's config, and neither gila's name nor
/// the session's authority.
fn env(config_file: &Path, config_dir: Option<OsString>) -> Vec<(OsString, Option<OsString>)> {
    let removed = CHILD_STRIPPED_AUTHORITY_ENV
        .iter()
        .filter(|name| !KEPT.contains(name))
        .chain(&crate::brand::SETTINGS)
        .map(|name| (OsString::from(name), None));
    let config = ("NEWT_CONFIG".into(), Some(config_file.into()));
    let dir = config_dir.map(|dir| (NEWT_CONFIG_DIR_ENV.into(), Some(dir)));
    removed.chain([config]).chain(dir).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_member_gets_the_operators_config_and_not_gilas_name_or_authority() {
        let env = env(Path::new("/s/config.toml"), Some("/home/gila".into()));
        let value = |name: &str| env.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v);
        assert_eq!(value("NEWT_CONFIG"), Some(&Some("/s/config.toml".into())));
        assert_eq!(value(NEWT_CONFIG_DIR_ENV), Some(&Some("/home/gila".into())));
        assert_eq!(value("NEWT_BRAND_NAME"), Some(&None));
        for name in CHILD_STRIPPED_AUTHORITY_ENV {
            if KEPT.contains(name) {
                assert_eq!(value(name), None, "{name}");
            } else if !["NEWT_CONFIG", NEWT_CONFIG_DIR_ENV].contains(name) {
                assert_eq!(value(name), Some(&None), "{name}");
            }
        }
    }
}
