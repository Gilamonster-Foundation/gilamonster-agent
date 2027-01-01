//! `gila dock`: decide which devices may join a session shared with
//! `/dock server` (#108).
//!
//! Approvals are newt's: signed by the operator's own key and kept in the same
//! registry, so either program can read or revoke them. Every change asks at
//! the terminal, and without a terminal the answer is no.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use newt_core::dock_registry::{self, DockRecord, DockScope};
use newt_core::{interaction_form, interaction_terminal, tty};
use newt_identity::UserKey;

/// `gila dock` subcommands.
#[derive(clap::Subcommand, Debug, PartialEq, Eq)]
pub enum DockCmd {
    /// Let a device join the sessions this machine shares, or let this machine
    /// join a session it shares. Each side approves the other.
    Approve {
        /// The device's key, which its app or `/dock client` shows.
        #[arg(value_name = "KEY")]
        key: String,
        /// A name to recognize the device by.
        #[arg(long)]
        name: String,
        /// Also let prompts through. Prompts it sends run with your own access
        /// to this machine. Without this, a session can only be read.
        #[arg(long)]
        allow_prompts: bool,
    },
    /// Take a device's approval away. A connected device loses access at once.
    Revoke {
        /// The start of the device's ID, as `gila dock list` shows it.
        #[arg(value_name = "ID", required_unless_present = "all")]
        id: Option<String>,
        /// Revoke every device.
        #[arg(long, conflicts_with = "id")]
        all: bool,
    },
    /// List the approved devices.
    List,
    /// Show the key this gila docks with. Approve it on a machine whose sessions
    /// you want to see here with `--dock`.
    Key,
}

/// Run one `gila dock` command and return its exit code.
pub fn run(cmd: DockCmd) -> Result<i32> {
    let config = newt_core::Config::user_config_path().context("no config directory")?;
    let owner = newt_identity::load_user_key(&newt_identity::default_key_path()?)
        .context("no key for this machine yet. `/dock server` in `gila code` creates it")?;
    run_with(cmd, &config, &owner, ask)
}

/// Show `facts`, then ask. Only an explicit yes at a terminal is a yes.
fn ask(facts: &str, question: &str) -> bool {
    let window = tty::Terminal::suspend_for_prompt(tty::TerminalTaker::PlainCliConfirm);
    if !facts.is_empty() && window.notice(facts).is_err() {
        return false;
    }
    let form = interaction_form::confirm(question, "", "yes", "no, change nothing");
    interaction_terminal::confirmed_on_terminal(&window, &form, false)
}

fn run_with(
    cmd: DockCmd,
    config: &Path,
    owner: &UserKey,
    ask: impl FnOnce(&str, &str) -> bool,
) -> Result<i32> {
    match cmd {
        DockCmd::Approve {
            key,
            name,
            allow_prompts,
        } => {
            let key = key.trim().to_lowercase();
            let bytes = dock_registry::decode_agent_pubkey(&key)
                .context("the key must be 64 hexadecimal characters")?;
            let words = dock_registry::pubkey_words(&bytes).join(" ");
            let may = if allow_prompts {
                "read the session and send prompts, which run with your access to this machine"
            } else {
                "read the session, and not send prompts"
            };
            let facts = format!(
                "Key words: {words}\nThe device must show the same six words.\nIt may {may}."
            );
            // The name is the operator's own, but show control characters.
            let shown = name.escape_debug();
            if !ask(&facts, &format!("Approve {shown}?")) {
                return unchanged();
            }
            approve(config, owner, &key, &bytes, &name, allow_prompts)?;
            println!("Approved {shown}.");
        }
        DockCmd::Revoke { id: Some(id), .. } => {
            let device = one_device(live(config, owner), &id)?;
            if !ask("", &format!("Revoke {}?", device.peer_label.escape_debug())) {
                return unchanged();
            }
            dock_registry::revoke_dock(config, &device.peer_agent_fingerprint, owner)?;
            println!("Revoked {}.", device.peer_label.escape_debug());
        }
        DockCmd::Revoke { id: None, .. } => {
            if !ask("", "Revoke every device?") {
                return unchanged();
            }
            let revoked = dock_registry::revoke_all_docks(config, owner)?;
            println!("Revoked {}.", revoked.len());
        }
        DockCmd::List => print!("{}", render(&live(config, owner))),
        DockCmd::Key => {
            let root = config.parent().context("no config directory")?;
            let key = crate::docked::key(root)?;
            let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
            let words = dock_registry::pubkey_words(&key).join(" ");
            println!("Key:   {hex}\nWords: {words}");
        }
    }
    Ok(0)
}

fn unchanged() -> Result<i32> {
    println!("Nothing changed.");
    Ok(1)
}

fn approve(
    config: &Path,
    owner: &UserKey,
    key: &str,
    bytes: &[u8; 32],
    name: &str,
    allow_prompts: bool,
) -> Result<PathBuf> {
    let scope = if allow_prompts {
        DockScope::MirrorInject
    } else {
        DockScope::Mirror
    };
    // Unpredictable values that bind the signed record to this approval.
    let (nonce, blinding) = (
        newt_core::new_conversation_id(),
        newt_core::new_conversation_id(),
    );
    let issuer = owner.public().fingerprint().hex();
    let ceremony =
        dock_registry::dock_ceremony(&issuer, name, bytes, nonce.as_bytes(), blinding.as_bytes());
    let id = dock_registry::agent_fingerprint_of_pubkey(bytes);
    dock_registry::approve_dock(
        config,
        &id,
        name,
        key,
        scope,
        &ceremony.transcript_id,
        owner,
    )
}

fn live(config: &Path, owner: &UserKey) -> Vec<DockRecord> {
    let (registry, warnings) = dock_registry::load_docks(config, Some(&owner.public()));
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    registry.live()
}

fn one_device(devices: Vec<DockRecord>, id: &str) -> Result<DockRecord> {
    let mut matches = devices
        .into_iter()
        .filter(|device| !id.is_empty() && device.peer_agent_fingerprint.starts_with(id));
    match (matches.next(), matches.next()) {
        (Some(device), None) => Ok(device),
        (None, _) => anyhow::bail!("no approved device has that ID. See `gila dock list`"),
        _ => anyhow::bail!("more than one device starts with that ID. Give more of it"),
    }
}

fn render(devices: &[DockRecord]) -> String {
    if devices.is_empty() {
        return "No approved devices.\n".to_string();
    }
    let line = |device: &DockRecord| {
        let may = if device.scope.allows_inject() {
            "read and send prompts"
        } else {
            "read only"
        };
        let id: String = device.peer_agent_fingerprint.chars().take(16).collect();
        format!("{id}  {}  ({may})\n", device.peer_label.escape_debug())
    };
    devices.iter().map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

    struct Machine {
        _dir: tempfile::TempDir,
        config: PathBuf,
        owner: UserKey,
    }

    impl Machine {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("config.toml");
            let owner = UserKey::generate();
            Self {
                _dir: dir,
                config,
                owner,
            }
        }
        fn run(&self, cmd: DockCmd, answer: bool) -> Result<(i32, String)> {
            let mut asked = String::new();
            let code = run_with(cmd, &self.config, &self.owner, |facts, question| {
                asked = format!("{facts}\n{question}");
                answer
            })?;
            Ok((code, asked))
        }
        fn live(&self) -> Vec<DockRecord> {
            live(&self.config, &self.owner)
        }
    }

    fn phone(allow_prompts: bool) -> DockCmd {
        DockCmd::Approve {
            key: KEY.to_uppercase(),
            name: "phone".into(),
            allow_prompts,
        }
    }

    fn revoke(id: &str) -> DockCmd {
        DockCmd::Revoke {
            id: Some(id.into()),
            all: false,
        }
    }

    #[test]
    fn a_device_is_read_only_unless_prompts_are_allowed() {
        let machine = Machine::new();
        let (code, asked) = machine.run(phone(false), true).unwrap();
        assert_eq!(code, 0);
        let bytes = dock_registry::decode_agent_pubkey(KEY).unwrap();
        assert!(asked.contains(&dock_registry::pubkey_words(&bytes).join(" ")));
        assert!(asked.contains("not send prompts"), "{asked}");
        assert!(!machine.live()[0].scope.allows_inject());

        let (_, asked) = machine.run(phone(true), true).unwrap();
        assert!(asked.contains("run with your access"), "{asked}");
        let devices = machine.live();
        assert_eq!(
            devices.len(),
            1,
            "approving again replaces the old approval"
        );
        assert!(devices[0].scope.allows_inject());
        assert!(render(&devices).contains("phone  (read and send prompts)"));
    }

    #[test]
    fn no_changes_nothing() {
        let machine = Machine::new();
        assert_eq!(machine.run(phone(true), false).unwrap().0, 1);
        assert!(machine.live().is_empty());
        machine.run(phone(true), true).unwrap();
        let id = machine.live()[0].peer_agent_fingerprint.clone();
        assert_eq!(machine.run(revoke(&id), false).unwrap().0, 1);
        let all = DockCmd::Revoke {
            id: None,
            all: true,
        };
        assert_eq!(machine.run(all, false).unwrap().0, 1);
        assert_eq!(machine.live().len(), 1);
    }

    #[test]
    fn revoking_takes_the_start_of_an_id_or_every_device() {
        let machine = Machine::new();
        machine.run(phone(false), true).unwrap();
        let id = machine.live()[0].peer_agent_fingerprint.clone();
        for wrong in ["", "zz"] {
            assert!(machine.run(revoke(wrong), true).is_err(), "{wrong:?}");
        }
        machine.run(revoke(&id[..8]), true).unwrap();
        assert!(machine.live().is_empty());

        machine.run(phone(false), true).unwrap();
        let all = DockCmd::Revoke {
            id: None,
            all: true,
        };
        machine.run(all, true).unwrap();
        assert_eq!(render(&machine.live()), "No approved devices.\n");
    }

    #[test]
    fn a_bad_key_is_refused_before_asking() {
        let machine = Machine::new();
        let cmd = DockCmd::Approve {
            key: "abc".into(),
            name: "phone".into(),
            allow_prompts: false,
        };
        let asked = run_with(cmd, &machine.config, &machine.owner, |_, _| {
            panic!("must not ask")
        });
        assert!(asked.unwrap_err().to_string().contains("64 hexadecimal"));
    }

    #[test]
    fn an_approval_signed_by_someone_else_does_not_count() {
        let machine = Machine::new();
        machine.run(phone(true), true).unwrap();
        assert!(live(&machine.config, &UserKey::generate()).is_empty());
    }
}
