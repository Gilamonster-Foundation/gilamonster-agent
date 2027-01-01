//! `gila` — the Gilamonster agent matrix binary.
//!
//! Thin shim over the [`gilamonster_agent`] library: parse argv, then hand off
//! to newt-agent's inherited TUI (`gila code`), run the read-only follow loop
//! (`gila follow`), or print the matrix scaffold report (`gila matrix`). All
//! testable logic — the CLI shape, the matrix rendering, the identity-path
//! resolution, and the whole shell-observation channel — lives in `src/lib.rs`
//! / `src/follow.rs` and is covered by unit + CLI tests. The lines this binary
//! owns that the library can't (launching the TUI, reading the real identity
//! path, the live tail/print loop) are the only uncovered surface, by design.
//!
//! See the crate-level docs in `src/lib.rs` for the inherit/extend rationale.

use std::io;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use gilamonster_agent::cowork::{
    render_frame, restore_terminal, setup_terminal, CoworkApp, TerminalGuard, COWORK_SYSTEM_PROMPT,
};
use gilamonster_agent::docked::Hub;
use gilamonster_agent::fleet::{render_fleet_frame, FleetModel, Step};
use gilamonster_agent::follow::{
    config_from_backend, drive_comment, follow_tick, FollowTick, ObservationChannel, TypescriptTail,
};
use gilamonster_agent::helpers::Helpers;
use gilamonster_agent::hotseat::{compose_hotseat_config, hotseat_notice, triage_skill_name};
use gilamonster_agent::session_config::{operator_cards_dir, SessionConfig};
use gilamonster_agent::{
    capabilities, carried, code_path, display, follow_no_target_report, follow_target,
    helper_server, helpers, launch, matrix_report, mcp_server, solve, CapabilitiesCmd, Cli,
    Command, DisplayCmd,
};
use newt_core::agentic::{TurnDriver, TurnDriverConfig};
use newt_core::MemMessage;

/// Point newt-tui's brand seam at gila's own splash assets so `gila code` shows
/// the gilamonster silhouette (docs/logos/gilly-*.txt) and "gilamonster"
/// wordmark instead of newt's. Each var is set only if the operator hasn't
/// already, so an explicit environment override still wins.
///
/// Activation note: this consumes the runtime brand seam added in newt-agent
/// (PR #355 — NEWT_BRAND_LOGO_DIR/PREFIX/NAME/TAGLINE/PLUGINS). It takes visible
/// effect once the inherited `newt-tui` git dep is re-pinned to a rev that
/// includes that seam; until then these are inert env vars newt-tui ignores —
/// harmless, and compiles against the current pin.
#[allow(unused_unsafe)]
fn set_brand_defaults() {
    let set = |k: &str, v: &str| {
        if std::env::var_os(k).is_none() {
            // SAFETY: single-threaded — runs before any TUI/async work starts.
            unsafe { std::env::set_var(k, v) };
        }
    };
    set(
        "NEWT_BRAND_LOGO_DIR",
        concat!(env!("CARGO_MANIFEST_DIR"), "/docs/logos"),
    );
    set("NEWT_BRAND_LOGO_PREFIX", "gilly");
    set("NEWT_BRAND_NAME", "gilamonster");
    set("NEWT_BRAND_TAGLINE", "the agent matrix");
}

fn main() -> anyhow::Result<()> {
    // Agent Bridle's carried-coreutils shim may re-exec this same binary. Its
    // dispatch must happen before clap, branding, or the async runtime.
    if let Some(code) = newt_core::maybe_dispatch() {
        std::process::exit(code);
    }

    set_brand_defaults();
    let cli = Cli::parse();
    let command = cli.effective_command();
    let prepared_solve = match &command {
        Command::Solve { config, .. } => Some(solve::prepare(config)?),
        _ => None,
    };
    // Surfaces that open the operator's own shell keep the operator's `PATH`.
    if matches!(command, Command::Code { .. } | Command::Hotseat { .. }) {
        carried::use_carried_bash();
    }
    // Every gila surface is ambient: freeze the posture once, before Tokio.
    launch::apply_and_freeze_with_config(prepared_solve.as_ref().map(solve::PreparedSolve::config));

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(command, prepared_solve))
}

async fn run(command: Command, prepared_solve: Option<solve::PreparedSolve>) -> anyhow::Result<()> {
    match command {
        // Inherit: hand off to newt-agent's TUI directly. gilamonster's own
        // surfaces will wrap/extend this rather than reimplement it. `persona =
        // None` → newt's default persona; gila's personas land with the matrix
        // layer (#8-#11).
        Command::Code { path } => run_code_with_caps(path),
        Command::Solve {
            cwd,
            instruction_file,
            config: _,
            model,
            unsafe_host_exec,
            events,
            max_rounds,
            context_window,
            model_digest,
        } => {
            let prepared = prepared_solve
                .ok_or_else(|| anyhow::anyhow!("solve configuration was not prepared"))?;
            let clean = solve::run(
                prepared,
                solve::SolveArgs {
                    cwd,
                    instruction_file,
                    model,
                    unsafe_host_exec,
                    events,
                    max_rounds,
                    context_window,
                    model_digest,
                },
            )
            .await?;
            if clean {
                Ok(())
            } else {
                anyhow::bail!("Gila solve did not complete cleanly")
            }
        }
        // Read-only "follow me": tail the human's `script -F` typescript, feed
        // each burst of shell activity into the shared observation channel, and
        // let the agent comment. The agent NEVER drives the human's shell.
        Command::Follow { logpath, dir } => run_follow(logpath, dir).await,
        // Cowork: the full-screen split-pane cockpit — agent chat on top, the
        // human's (placeholder, until #10) live shell below. Separate command so
        // the inherited inline REPL (`gila code`) never regresses. All the
        // testable logic lives in `cowork.rs`; this arm owns only the raw
        // terminal render/event loop, the by-design-uncovered tty surface.
        Command::Cowork { path } => run_cowork(path),
        // Hotseat: the on-call / triage cockpit. Compose the read-only floor
        // (#307 preset) + the triage skill + the modulex MCP search surface onto
        // the operator's config, write it to a session file, point newt at it,
        // and hand off to the inherited TUI. The operator engages the clamp with
        // `/settings posture hotseat`. All composition logic is in `hotseat.rs` (unit-tested);
        // this arm owns only the config write + TUI hand-off (the by-design-
        // uncovered surface, same carve-out as `gila code`).
        Command::Hotseat { path, skill } => run_hotseat(path, skill),
        // Capabilities: the host side of the capability framework. `list`
        // enumerates installed gila-cap-* packages, `check` connects to one over
        // newt's real MCP client and exercises it, `enable` prints the wiring
        // snippet. Logic lives in `capabilities.rs`; `check` owns the live MCP
        // round-trip (the by-design-uncovered subprocess surface).
        Command::Capabilities { cmd } => match cmd {
            CapabilitiesCmd::List => capabilities::list(),
            CapabilitiesCmd::Check { name } => capabilities::check(&name).await,
            CapabilitiesCmd::Enable { name } => capabilities::enable(&name),
            CapabilitiesCmd::Run { name, tool, args } => capabilities::run(&name, &tool, args),
            CapabilitiesCmd::Config => capabilities::config(),
        },
        // The matrix is the FleetView crew-monitor dashboard. `--mock` opens the
        // full-screen dashboard over a canned roster (Phase 1: the standalone
        // surface); bare `gila matrix` prints the scaffold notice. The render
        // path + roster are unit-tested in `fleet.rs`; this arm owns only the raw
        // terminal loop (the by-design-uncovered tty surface) and the print.
        Command::Matrix { mock, dock } => run_matrix(mock, &dock),
        Command::Monitor {
            display,
            follow,
            replay,
            print,
        } => run_monitor(display.as_deref(), follow, replay, print),
        Command::Display { action } => run_display(action),
        Command::DisplayServer { replay } => {
            let mut displays = display::server::Displays {
                store: display_store()?,
                monty: display::script::find_monty(),
                source: replay.map_or_else(display::server::Source::local, Into::into),
            };
            mcp_server::serve(&mut displays, io::stdin().lock(), io::stdout().lock())
        }
        // Cockpit: the tmux-semantics multiplexer. This first slice renders the
        // tab/pane layout (composing cockpit.rs + layout.rs) and drives it with
        // the keys.rs prefix dispatcher; live per-pane drivers + the ambient
        // shell PTY land in the next ratchet. Raw terminal loop = the same
        // by-design-uncovered carve-out as run_cowork / run_fleet_dashboard.
        Command::Cockpit { path, dock } => run_cockpit(path, &dock),
        // Chain: one question through a LangChain LLMChain against the
        // configured newt backend. All logic is in `chain.rs` (unit + mocked
        // end-to-end tests); this arm owns only the config resolve + print,
        // the same by-design-uncovered carve-out as the other run_* arms.
        #[cfg(feature = "langchain")]
        Command::Chain { question } => run_chain(question).await,
        #[cfg(not(feature = "langchain"))]
        Command::Chain { .. } => anyhow::bail!("gila was built without the langchain feature"),
        // Scrybe: a live Markdown session against a scrybe MCP peer — gila is
        // the client, scrybe owns the doc, edits flow both ways (see `scrybe`
        // and docs/design/scrybe-markdown-surface.md). Phase 1 prints the
        // resolved config and exits; the live MCP loop lands in later phases.
        Command::Scrybe { uri, doc_path } => {
            run_scrybe(&uri, doc_path.as_deref().and_then(|p| p.to_str()))
        }
        // Rust-native git (Phase 1 of the parity plan): commit via libgit2,
        // tend via profile steps that shell out to the git CLI (matching the
        // Python engine 1:1). Graduated out of the shell-delegate fallback.
        #[cfg(feature = "native-git")]
        Command::Git { cmd } => run_git(cmd),
        #[cfg(not(feature = "native-git"))]
        Command::Git { .. } => anyhow::bail!("gila was built without the native-git feature"),
        // Phase 3 Rust-native commands (batch 1): version/daily/ideas/todos/
        // projects/board/cache. Logic lives in the `gila_*` lib modules
        // (unit-tested); these arms own only HOME resolution + file effect.
        Command::Version => {
            println!("{}", gilamonster_agent::gila_version::version_report());
            Ok(())
        }
        Command::Daily { date } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_daily::daily_dir(home.as_deref())?;
            let date = date.unwrap_or_else(today);
            let p = gilamonster_agent::gila_daily::ensure_daily_note(&dir, &date)?;
            println!("{}", p.display());
            Ok(())
        }
        Command::Ideas { idea, list } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let path = gilamonster_agent::gila_ideas::ideas_path(home.as_deref())?;
            if list {
                match std::fs::read_to_string(&path) {
                    Ok(body) => print!("{body}"),
                    Err(_) => println!("no ideas captured yet"),
                }
                return Ok(());
            }
            let text = idea.join(" ");
            if text.is_empty() {
                anyhow::bail!("no idea given — pass text or `--list`");
            }
            gilamonster_agent::gila_ideas::append_idea(&path, &today(), &text)?;
            println!("captured: {text}");
            Ok(())
        }
        Command::Todos { text, list, done } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let path = gilamonster_agent::gila_todos::todos_path(home.as_deref())?;
            if let Some(n) = done {
                let body = std::fs::read_to_string(&path).unwrap_or_default();
                let out = gilamonster_agent::gila_todos::mark_done(&body, n)
                    .ok_or_else(|| anyhow::anyhow!("no open todo #{n}"))?;
                std::fs::write(&path, out)?;
                println!("done: #{n}");
                return Ok(());
            }
            if list {
                let body = std::fs::read_to_string(&path).unwrap_or_default();
                let open = gilamonster_agent::gila_todos::list_open(&body);
                if open.is_empty() {
                    println!("no open todos");
                } else {
                    for l in open {
                        println!("{l}");
                    }
                }
                return Ok(());
            }
            let t = text.join(" ");
            if t.is_empty() {
                anyhow::bail!("no todo given — pass text, `--list`, or `--done N`");
            }
            gilamonster_agent::gila_todos::add_todo(&path, &t)?;
            println!("added: {t}");
            Ok(())
        }
        Command::Projects => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let root = gilamonster_agent::gila_projects::workspace_root(home.as_deref())?;
            let projs = gilamonster_agent::gila_projects::list_projects(&root);
            print!(
                "{}",
                gilamonster_agent::gila_projects::render_projects(&projs)
            );
            Ok(())
        }
        Command::Board => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_board::board_dir(home.as_deref())?;
            let files = gilamonster_agent::gila_board::list_board_files(&dir);
            print!("{}", gilamonster_agent::gila_board::render_board(&files));
            Ok(())
        }
        Command::Cache { clear } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_cache::cache_dir(home.as_deref())?;
            if clear {
                let n = gilamonster_agent::gila_cache::clear(&dir)?;
                println!("cleared {n} entr(y/ies) from {}", dir.display());
            } else {
                let s = gilamonster_agent::gila_cache::status(&dir);
                print!("{}", gilamonster_agent::gila_cache::render_status(&dir, &s));
            }
            Ok(())
        }
        Command::Logs { limit } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_logs::logs_dir(home.as_deref())?;
            let entries = gilamonster_agent::gila_logs::recent_logs(&dir, limit);
            print!("{}", gilamonster_agent::gila_logs::render_logs(&entries));
            Ok(())
        }
        Command::Prompt { cmd } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_prompt::prompts_dir(home.as_deref())?;
            match cmd {
                gilamonster_agent::PromptCmd::List => {
                    let names = gilamonster_agent::gila_prompt::list_prompts(&dir);
                    if names.is_empty() {
                        println!("no prompts found");
                    } else {
                        for n in names {
                            println!("{n}");
                        }
                    }
                }
                gilamonster_agent::PromptCmd::Show { name } => {
                    let p = dir.join(format!("{name}.md"));
                    match std::fs::read_to_string(&p) {
                        Ok(body) => print!("{body}"),
                        Err(_) => anyhow::bail!("prompt `{name}` not found at {}", p.display()),
                    }
                }
                gilamonster_agent::PromptCmd::Create { name } => {
                    let p = gilamonster_agent::gila_prompt::create_prompt(&dir, &name)?;
                    println!("created {}", p.display());
                }
            }
            Ok(())
        }
        Command::CommitMsg { message, file } => {
            let msg = if file {
                std::fs::read_to_string(&message)
                    .map_err(|e| anyhow::anyhow!("reading message file {message}: {e}"))?
            } else {
                message
            };
            match gilamonster_agent::gila_commit_msg::validate(&msg) {
                Ok(()) => {
                    println!("commit message OK");
                    Ok(())
                }
                Err(reason) => {
                    eprintln!("invalid commit message: {reason}");
                    std::process::exit(1);
                }
            }
        }
        Command::Completion { shell } => {
            let sh = gilamonster_agent::gila_completion::Shell::parse(&shell).ok_or_else(|| {
                anyhow::anyhow!("unsupported shell `{shell}` (supported: bash, zsh)")
            })?;
            print!(
                "{}",
                gilamonster_agent::gila_completion::completion_script(sh)
            );
            Ok(())
        }
        Command::Init => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let created = gilamonster_agent::gila_init::init(home.as_deref())?;
            if created.is_empty() {
                println!("gila config already initialized");
            } else {
                for d in created {
                    println!("created {}", d.display());
                }
            }
            Ok(())
        }
        Command::Update { repo } => {
            let repo = repo.unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
            gilamonster_agent::gila_update::run_update(&repo)?;
            println!("updated {}", repo.display());
            Ok(())
        }
        Command::Meeting { title, date } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_meeting::meetings_dir(home.as_deref())?;
            let date = date.unwrap_or_else(today);
            let p = gilamonster_agent::gila_meeting::create_meeting(&dir, &date, &title)?;
            println!("{}", p.display());
            Ok(())
        }
        Command::Top5 { date } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_status::status_dir(home.as_deref())?;
            let date = date.unwrap_or_else(today);
            let p = gilamonster_agent::gila_status::create_status(&dir, "top5", &date)?;
            println!("{}", p.display());
            Ok(())
        }
        Command::Standup { date } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_status::status_dir(home.as_deref())?;
            let date = date.unwrap_or_else(today);
            let p = gilamonster_agent::gila_status::create_status(&dir, "standup", &date)?;
            println!("{}", p.display());
            Ok(())
        }
        #[cfg(feature = "native-git")]
        Command::Checkpoint { cmd } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let dir = gilamonster_agent::gila_checkpoint::checkpoints_dir(home.as_deref())?;
            match cmd {
                gilamonster_agent::CheckpointCmd::Create { name, root } => {
                    let root = match root {
                        Some(r) => r,
                        None => gilamonster_agent::gila_projects::workspace_root(home.as_deref())?,
                    };
                    let repos = gilamonster_agent::gila_projects::list_projects(&root);
                    let snaps: Vec<_> = repos
                        .iter()
                        .map(|r| gilamonster_agent::gila_checkpoint::snapshot_repo(r))
                        .collect();
                    let cp = gilamonster_agent::gila_checkpoint::Checkpoint {
                        name: name.clone(),
                        created: today(),
                        repos: snaps,
                    };
                    let p = gilamonster_agent::gila_checkpoint::save(&dir, &cp)?;
                    println!(
                        "checkpoint `{}` ({} repos) -> {}",
                        name,
                        cp.repos.len(),
                        p.display()
                    );
                }
                gilamonster_agent::CheckpointCmd::List => {
                    let names = gilamonster_agent::gila_checkpoint::list(&dir);
                    if names.is_empty() {
                        println!("no checkpoints");
                    } else {
                        for n in names {
                            println!("{n}");
                        }
                    }
                }
                gilamonster_agent::CheckpointCmd::Show { name } => {
                    match gilamonster_agent::gila_checkpoint::load(&dir, &name) {
                        Some(cp) => {
                            println!("checkpoint `{}` ({})", cp.name, cp.created);
                            for r in &cp.repos {
                                println!(
                                    "  {}: head={} dirty={}",
                                    r.path.display(),
                                    r.head.as_deref().unwrap_or("<none>"),
                                    r.dirty.len()
                                );
                            }
                        }
                        None => anyhow::bail!("checkpoint `{name}` not found"),
                    }
                }
            }
            Ok(())
        }
        #[cfg(not(feature = "native-git"))]
        Command::Checkpoint { .. } => {
            anyhow::bail!("gila was built without the native-git feature")
        }
        #[cfg(feature = "native-git")]
        Command::Insights { path, max } => {
            let path = path.unwrap_or_else(|| std::path::PathBuf::from("."));
            let ins = gilamonster_agent::gila_insights::repo_insights(&path, max)?;
            print!("{}", gilamonster_agent::gila_insights::render(&ins));
            Ok(())
        }
        #[cfg(not(feature = "native-git"))]
        Command::Insights { .. } => {
            anyhow::bail!("gila was built without the native-git feature")
        }
        Command::Dev => {
            let path_var = std::env::var_os("PATH").unwrap_or_default();
            let dirs = gilamonster_agent::gila_dev::path_dirs(&path_var);
            let results = gilamonster_agent::gila_dev::run_checks(&dirs);
            print!("{}", gilamonster_agent::gila_dev::render(&results));
            Ok(())
        }
        Command::Wsl => {
            let proc_version = std::fs::read_to_string("/proc/version").unwrap_or_default();
            let env_val = std::env::var("WSL_DISTRO_NAME").ok();
            println!(
                "{}",
                gilamonster_agent::gila_wsl::wsl_report(&proc_version, env_val.as_deref())
            );
            Ok(())
        }
        #[cfg(feature = "native-git")]
        Command::Log { cmd } => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            match cmd {
                gilamonster_agent::LogCmd::Activity {
                    cmd: gilamonster_agent::LogActivityCmd::Collect { date, root, max },
                } => {
                    let date = date.unwrap_or_else(today);
                    let root = match root {
                        Some(r) => r,
                        None => gilamonster_agent::gila_projects::workspace_root(home.as_deref())?,
                    };
                    let repos = gilamonster_agent::gila_projects::list_projects(&root);
                    let acts: Vec<_> = repos
                        .iter()
                        .map(|r| gilamonster_agent::gila_log::repo_activity(r, &date, max))
                        .collect();
                    print!(
                        "{}",
                        gilamonster_agent::gila_log::render_activity(&date, &acts)
                    );
                }
                gilamonster_agent::LogCmd::Prompt {
                    cmd:
                        gilamonster_agent::LogPromptCmd::Create {
                            message,
                            log_type,
                            duration,
                            date,
                        },
                } => {
                    let dir = gilamonster_agent::gila_log::prompt_log_dir(home.as_deref())?;
                    let date = date.unwrap_or_else(today);
                    let p = gilamonster_agent::gila_log::create_prompt_log(
                        &dir, &date, &message, &log_type, &duration,
                    )?;
                    println!("{}", p.display());
                }
            }
            Ok(())
        }
        #[cfg(not(feature = "native-git"))]
        Command::Log { .. } => anyhow::bail!("gila was built without the native-git feature"),
        Command::Worktree { cmd } => {
            let cwd = std::path::PathBuf::from(".");
            match cmd {
                gilamonster_agent::WorktreeCmd::List { repo } => {
                    let repo = repo.unwrap_or(cwd);
                    let wts = gilamonster_agent::gila_worktree::list(&repo)?;
                    if wts.is_empty() {
                        println!("no worktrees");
                    } else {
                        for w in wts {
                            println!("{}  [{}]", w.path.display(), w.branch);
                        }
                    }
                }
                gilamonster_agent::WorktreeCmd::Add { name, repo } => {
                    let repo = repo.unwrap_or(cwd);
                    let argv = gilamonster_agent::gila_worktree::add_argv(&repo, &name);
                    let status = std::process::Command::new("git")
                        .args(&argv[1..])
                        .status()?;
                    if !status.success() {
                        anyhow::bail!("git worktree add `{name}` failed");
                    }
                    println!(
                        "added worktree {}",
                        gilamonster_agent::gila_worktree::worktree_path(&repo, &name).display()
                    );
                }
                gilamonster_agent::WorktreeCmd::Remove { name, repo } => {
                    let repo = repo.unwrap_or(cwd);
                    let argv = gilamonster_agent::gila_worktree::remove_argv(&repo, &name);
                    let status = std::process::Command::new("git")
                        .args(&argv[1..])
                        .status()?;
                    if !status.success() {
                        anyhow::bail!("git worktree remove `{name}` failed");
                    }
                    println!("removed worktree `{name}`");
                }
            }
            Ok(())
        }
        // Shell-delegate fallback: any subcommand not yet ported from gilabot
        // (Python). clap's external_subcommand catch-all captured the name +
        // args; re-exec the real gilabot binary so every gilabot command works
        // from day one (Phase 1 of the parity plan). Commands graduate out of
        // this arm as they gain their own `Command` variant.
        // Jupyter notebook tooling — compiled out unless `--features jupyter`.
        Command::Dock { cmd } => match gilamonster_agent::gila_dock::run(cmd)? {
            0 => Ok(()),
            code => std::process::exit(code),
        },
        #[cfg(feature = "jupyter")]
        Command::Jupyter { action } => run_jupyter(action).await,
        #[cfg(feature = "voice")]
        Command::Voice { cmd } => gilamonster_agent::gila_voice::run(cmd).await,
        Command::HelperServer {
            config,
            config_dir,
            workspace,
        } => {
            let mut helpers = helpers::find_newt().and_then(|newt| {
                let root = gilamonster_agent::gila_home()?.join("helpers");
                Helpers::new(&root, &workspace, newt, config, config_dir)
            });
            mcp_server::serve(&mut helpers, io::stdin().lock(), io::stdout().lock())
        }
        Command::HelperRun { dir } => helpers::supervise(&dir),
        Command::External(args) => run_delegate(&args),
    }
}

/// `gila jupyter …` — dispatch the jupyter subcommand to its gila-native impl.
/// All blocking I/O (process spawning, network, filesystem) runs on a dedicated thread.
#[cfg(feature = "jupyter")]
async fn run_jupyter(
    action: gilamonster_agent::gila_jupyter::JupyterCmd,
) -> Result<(), anyhow::Error> {
    tokio::task::spawn_blocking(move || run_jupyter_blocking(action)).await?
}

#[cfg(feature = "jupyter")]
fn run_jupyter_blocking(
    action: gilamonster_agent::gila_jupyter::JupyterCmd,
) -> Result<(), anyhow::Error> {
    use gilamonster_agent::gila_jupyter::{
        execute_notebook, get_server_status, list_servers, start_server, stop_server, JupyterCmd,
        JupyterExecuteParams, JupyterServerParams, JupyterServerState,
    };
    match action {
        JupyterCmd::Execute {
            notebook_path,
            working_dir,
            timeout,
            kernel,
            no_save_outputs,
        } => {
            let params = JupyterExecuteParams {
                notebook_path: notebook_path.to_string_lossy().into_owned(),
                working_dir,
                timeout_seconds: timeout,
                kernel_name: kernel,
                save_outputs: Some(!no_save_outputs),
            };
            let res = execute_notebook(params)?;
            // Print a concise human summary; full detail is on the struct (Debug).
            println!(
                "executed `{}`: {} cells, {} failed, {:.1}s — {}",
                res.notebook_path,
                res.cells_executed,
                res.cells_failed,
                res.execution_time_seconds,
                if res.success { "ok" } else { "FAILED" },
            );
            if let Some(e) = res.error {
                eprintln!("error: {e}");
            }
            // Return error if execution failed, so CLI exits nonzero
            if !res.success {
                anyhow::bail!(
                    "Notebook execution failed: {} cells executed, {} failed",
                    res.cells_executed,
                    res.cells_failed
                );
            }
            Ok(())
        }
        JupyterCmd::Start {
            working_dir,
            port,
            host,
            token,
            password,
            password_hash,
            open_browser,
            extra,
        } => {
            let params = JupyterServerParams {
                working_dir,
                port,
                host,
                token,
                password_hash,
                password,
                open_browser: Some(open_browser),
                extra_args: extra,
            };
            let res = start_server(params)?;
            if res.success {
                println!(
                    "jupyter server started — handle {} at {} (pid {})",
                    res.handle_id.unwrap_or(0),
                    res.url.as_deref().unwrap_or("?"),
                    res.pid.unwrap_or(0),
                );
                if let Some(log_path) = res.log_path {
                    println!("  log: {log_path}");
                }
            } else {
                let log = res
                    .log_path
                    .as_deref()
                    .map(|path| format!("; log: {path}"))
                    .unwrap_or_default();
                anyhow::bail!(
                    "jupyter server failed: {}{log}",
                    res.error.as_deref().unwrap_or("unknown"),
                );
            }
            Ok(())
        }
        JupyterCmd::Stop { handle_id } => {
            let stopped = stop_server(handle_id)?;
            println!(
                "handle {handle_id}: {}",
                if stopped { "stopped" } else { "not running" },
            );
            Ok(())
        }
        JupyterCmd::Status { handle_id } => {
            let st = get_server_status(handle_id)?;
            let state = match st.state {
                JupyterServerState::Running => "running",
                JupyterServerState::Unreachable => "unreachable",
                JupyterServerState::NotFound => "not found",
            };
            println!("handle {handle_id}: {state}");
            if let Some(error) = st.error {
                println!("  error: {error}");
            }
            if let Some(url) = st.url {
                println!("  url:  {url}");
            }
            if let Some(port) = st.port {
                println!("  port: {port}");
            }
            if let Some(log_path) = st.log_path {
                println!("  log:  {log_path}");
            }
            for k in &st.kernels {
                println!(
                    "  kernel {} `{}` {} ({} conns)",
                    k.id, k.name, k.execution_state, k.connections,
                );
            }
            Ok(())
        }
        JupyterCmd::List => {
            let result = list_servers()?;
            if result.servers.is_empty() {
                println!("no registered jupyter servers");
            } else {
                println!(
                    "{} registered server{}:",
                    result.servers.len(),
                    if result.servers.len() == 1 { "" } else { "s" }
                );
                for server in result.servers {
                    let state = match server.state {
                        JupyterServerState::Running => "running",
                        JupyterServerState::Unreachable => "unreachable",
                        JupyterServerState::NotFound => "not found",
                    };
                    println!(
                        "  handle {}: {} at {} (port {})",
                        server.handle_id, state, server.url, server.port,
                    );
                    if let Some(error) = server.error {
                        println!("    error: {error}");
                    }
                    if let Some(log_path) = server.log_path {
                        println!("    log: {log_path}");
                    }
                }
            }
            Ok(())
        }
        JupyterCmd::Bootstrap {
            confirm,
            working_dir,
        } => {
            use gilamonster_agent::gila_pixi;
            let dir = working_dir
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));

            if !gila_pixi::has_pixi_manifest(&dir) {
                println!("No pixi.toml found in {}", dir.display());
                return Ok(());
            }

            let manifest = gila_pixi::load_manifest(&dir)?;
            let preview = gila_pixi::preview_modernization(&manifest);
            println!("{}", preview);

            if confirm {
                gila_pixi::modernize_manifest(&dir)?;
                println!("✓ Updated pixi.toml to modern [workspace] structure");
            } else {
                println!("\nTo apply: gila jupyter bootstrap --confirm");
            }
            Ok(())
        }
    }
}

/// `gila <unported>` — shell-delegate to the Python gilabot binary.
///
/// Resolves the *other* `gila` on `PATH` (never our own binary, so we don't
/// recurse), warns that the command is delegated, and execs gilabot with the
/// original arguments. The exec itself is the by-design-uncovered subprocess
/// surface; the resolution + arg logic lives in [`gilamonster_agent::delegate`]
/// and is unit-tested.
fn run_delegate(args: &[std::ffi::OsString]) -> anyhow::Result<()> {
    use gilamonster_agent::delegate::{
        delegate_args, explicit_gilabot, path_dirs, resolve_gilabot, GILABOT_BIN_ENV,
        GILA_DELEGATE_SKIP,
    };

    let cmd_name = args
        .first()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<unknown>".to_string());

    // Phase 2: route the high-complexity Python-vendored commands in-process
    // via pyo3 (no subprocess startup cost). Everything else falls through to
    // the shell-delegate subprocess below. If the in-process import fails (venv
    // not embedded), surface the error — don't silently double-fallback.
    #[cfg(feature = "python-bridge")]
    {
        if gilamonster_agent::python_bridge::is_pyo3_routed(&cmd_name) {
            let code = gilamonster_agent::python_bridge::run_python_command(&cmd_name, &args[1..])?;
            std::process::exit(code);
        }
    }

    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs = path_dirs(&path_var);
    let own_exe = std::env::current_exe().ok();
    let mut excluded = std::env::var_os(GILA_DELEGATE_SKIP)
        .map(|paths| path_dirs(&paths))
        .unwrap_or_default();

    let gilabot = if let Some(explicit) = std::env::var_os(GILABOT_BIN_ENV) {
        explicit_gilabot(
            std::path::PathBuf::from(explicit),
            own_exe.as_ref(),
            &excluded,
        )
        .map_err(|error| anyhow::anyhow!("invalid {GILABOT_BIN_ENV}: {error}"))?
    } else {
        resolve_gilabot(&dirs, own_exe.as_ref(), &excluded).ok_or_else(|| {
            anyhow::anyhow!(
                "`gila {cmd_name}` is not yet implemented in gilamonster-agent, and no \
                 Python gilabot (`gila`) was found on PATH to delegate to. Install \
                 gilabot, set {GILABOT_BIN_ENV}, or file an issue to port `{cmd_name}`."
            )
        })?
    };

    eprintln!(
        "gila: `{cmd_name}` is delegated to Python gilabot ({}) — not yet \
         Rust-native.",
        gilabot.display()
    );

    if let Some(own_exe) = own_exe {
        excluded.push(own_exe);
    }
    excluded.push(gilabot.clone());
    let mut command = std::process::Command::new(gilabot);
    command.args(delegate_args(args));
    let skip = std::env::join_paths(excluded)
        .map_err(|error| anyhow::anyhow!("cannot encode delegate recursion guard: {error}"))?;
    command.env(GILA_DELEGATE_SKIP, skip);
    let status = command.status()?;
    std::process::exit(status.code().unwrap_or(1));
}

/// Today's date as `YYYY-MM-DD`, via the `date` binary (avoids a chrono dep;
/// the modules stay date-injected and hermetic, this is the effectful seam).
fn today() -> String {
    std::process::Command::new("date")
        .arg("+%F")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-date".to_string())
}

/// `gila git …` — the Rust-native Phase-1 slice (commit via libgit2, tend via
/// git-CLI profile steps). The lib-side logic is unit-tested in
/// [`gilamonster_agent::gila_git`]; this arm owns only argv → effect.
#[cfg(feature = "native-git")]
fn run_git(cmd: gilamonster_agent::GitCmd) -> anyhow::Result<()> {
    use gilamonster_agent::gila_git;
    use gilamonster_agent::GitCmd;

    match cmd {
        GitCmd::Commit { message, path } => {
            let path = path.unwrap_or_else(|| std::path::PathBuf::from("."));
            match gila_git::commit_all(&path, &message)? {
                Some(oid) => println!("{} committed {}", path.display(), &oid.to_string()[..7]),
                None => println!("{}: nothing to commit", path.display()),
            }
            Ok(())
        }
        GitCmd::Tend {
            config,
            dry_run,
            profile,
        } => {
            let config_path = match config {
                Some(p) => p,
                None => gila_git::default_config_path()?,
            };
            let cfg = gila_git::load_config(&config_path)?;
            let mut failed = 0usize;
            for repo in &cfg.repos {
                if let Some(pf) = &profile {
                    if !repo.profiles(&cfg.defaults).contains(pf) {
                        continue;
                    }
                }
                let report = gila_git::tend_repo(repo, &cfg, dry_run);
                if dry_run {
                    println!("{}: dry-run complete", report.path.display());
                } else if report.success {
                    println!("{}: ok", report.path.display());
                } else {
                    failed += 1;
                    eprintln!(
                        "{}: {}",
                        report.path.display(),
                        report.error.unwrap_or_else(|| "failed".to_string())
                    );
                }
            }
            if failed > 0 {
                anyhow::bail!("{failed} repo(s) failed to tend");
            }
            Ok(())
        }
    }
}

/// `gila chain` — run one question through the LangChain LLMChain.
///
/// Resolves the operator's first configured newt backend (the same seam
/// `gila follow` / `gila cowork` use), maps it through
/// [`chain::settings_from_backend`](gilamonster_agent::chain::settings_from_backend)
/// (fail-loud on an unset model), and prints the chain's reply.
#[cfg(feature = "langchain")]
async fn run_chain(question: Vec<String>) -> anyhow::Result<()> {
    use gilamonster_agent::chain::{ask, settings_from_backend};
    let cfg = gilamonster_agent::resolve_config()?;
    let backend = cfg.backends.first().ok_or_else(|| {
        anyhow::anyhow!("no inference backend configured — set one up in newt's config first")
    })?;
    let settings = settings_from_backend(backend)?;
    let question = question.join(" ");
    eprintln!(
        "gila chain: LLMChain → {} [{}]",
        settings.model, settings.base_url
    );
    let reply = ask(&settings, &question).await?;
    println!("{reply}");
    Ok(())
}

/// `gila scrybe` — open a live Markdown session against a scrybe MCP peer.
///
/// Phase 1: resolve + validate the [`ScrybeConfig`](gilamonster_agent::scrybe::ScrybeConfig),
/// print it, and exit (the by-design-uncovered surface). The full MCP loop
/// lives in [`gilamonster_agent::scrybe`] and will be wired once the handshake
/// is implemented.
fn run_scrybe(server_uri: &str, doc_path: Option<&str>) -> anyhow::Result<()> {
    use gilamonster_agent::scrybe::{build_config, validate_config, ScrybeConfig};
    let mut config: ScrybeConfig = build_config(doc_path);
    config.server_uri = server_uri.to_string();
    if let Err(e) = validate_config(&config) {
        anyhow::bail!("{e}");
    }
    println!("scrybe session starting");
    println!("  server: {}", config.server_uri);
    println!("  doc:    {}", config.doc_path.display());
    println!("Phase 1 scaffold — the live MCP loop lands in later phases.");
    Ok(())
}

/// The cockpit raw render/event loop (binary-owned, the by-design-uncovered tty
/// surface). Everything it decides is decided elsewhere and unit-tested: the
/// action state machine in [`cockpit`](gilamonster_agent::cockpit), the
/// action→backend bridge in
/// [`cockpit_app`](gilamonster_agent::cockpit_app), the pane backends in
/// [`pane_backend`](gilamonster_agent::pane_backend). This arm owns only the
/// ratatui frame, the crossterm event source, and the terminal guard.
///
/// The backend profile is resolved the same way `run_cowork` resolves its
/// driver — the operator's first configured newt backend — so every cockpit
/// chat pane talks to the same inference endpoint as the rest of the airframe.
/// The clamp, though, is minted only through `authority::driver_config` inside
/// `ChatPaneBackend`: this function never builds a `TurnDriverConfig`.
fn run_cockpit(path: Option<std::path::PathBuf>, dock: &[String]) -> anyhow::Result<()> {
    use crossterm::event::{self, Event, KeyEventKind};
    use gilamonster_agent::cockpit::tab_bar;
    use gilamonster_agent::cockpit_app::{route_app_key, AppKey, BackendProfile, CockpitApp};
    use gilamonster_agent::cowork::to_key_combo;
    use gilamonster_agent::layout::Rect as LRect;
    use gilamonster_agent::pty::pty_shell_program;
    use ratatui::backend::CrosstermBackend;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::Text;
    use ratatui::widgets::{Block, Borders, Paragraph};
    use ratatui::Terminal;

    // --- resolve the operator's backend (same shape as run_cowork) -----------
    let cfg = gilamonster_agent::resolve_config()?;
    let backend = cfg.backends.first().ok_or_else(|| {
        anyhow::anyhow!("no inference backend configured — set one up in newt's config first")
    })?;
    let workspace = match &path {
        Some(p) => p.display().to_string(),
        None => std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string()),
    };
    // newt #1128 made `model`/`kind` optional ("probe at session start"); the
    // cockpit has no probe step, so an unset model fails loud and an unset kind
    // adopts newt's OpenAI wire default.
    let model = backend.effective_model().ok_or_else(|| {
        anyhow::anyhow!(
            "backend `{}` has no model (set model = in the [[backends]] entry)",
            backend.name
        )
    })?;
    let profile = BackendProfile {
        endpoint: backend.endpoint.clone(),
        model: model.to_string(),
        kind: backend.kind.unwrap_or(newt_core::BackendKind::Openai),
        api_key: backend.resolve_api_key(),
        workspace,
    };

    // Shell panes start where the cockpit was launched, not wherever a bare
    // `CommandBuilder` would land them (portable-pty falls back to the user's
    // home when handed no cwd, so `gila cockpit` with no path argument opened
    // every shell in `~` instead of the project you are sitting in).
    let pane_cwd = path.clone().or_else(|| std::env::current_dir().ok());
    let mut app = CockpitApp::new(profile, pty_shell_program(), pane_cwd);
    if let Some(hub) = open_hub(dock)? {
        app.open_docked(std::sync::Arc::new(hub));
    }

    // --- terminal setup under an RAII guard (restored on EVERY exit) ---------
    setup_terminal()?;
    let mut guard = TerminalGuard::new(restore_terminal);
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    // Last rendered rect per pane token, so a pty is resized only on a real
    // change (a resize every frame would SIGWINCH the shell continuously).
    let mut last_areas: std::collections::HashMap<u64, Rect> = std::collections::HashMap::new();

    let loop_result: anyhow::Result<()> = (|| {
        while !app.should_quit() {
            // 1. Step every backend: poll the drivers, notice a dead child.
            app.tick();

            // 2. Draw the tab bar and every pane of the active tab.
            let mut frame_areas: Vec<(u64, Rect)> = Vec::new();
            terminal.draw(|frame| {
                let area = frame.area();
                let bar = tab_bar(&app.cockpit().tab_titles(), app.cockpit().active_tab());
                frame.render_widget(
                    Paragraph::new(bar).style(Style::default().fg(Color::Cyan)),
                    Rect::new(area.x, area.y, area.width, 1),
                );
                let panes_area = LRect::new(0, 1, area.width, area.height.saturating_sub(1));
                app.set_spawn_area(Rect::new(
                    panes_area.x,
                    panes_area.y,
                    panes_area.w,
                    panes_area.h,
                ));
                let focused = app.cockpit().focused_pane();
                for (pane, r) in app.cockpit().rects(panes_area) {
                    let Some(token) = app.cockpit().pane_token(pane) else {
                        continue;
                    };
                    let is_focused = pane == focused;
                    let border = if is_focused {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    let rect = Rect::new(r.x, r.y, r.w, r.h);
                    frame_areas.push((token, rect));
                    // The interior is the rect minus its one-cell border — the
                    // same geometry `pty_size_for` uses for the vt100 grid.
                    let (iw, ih) = (
                        rect.width.saturating_sub(2).max(1),
                        rect.height.saturating_sub(2).max(1),
                    );
                    let (title, lines) = match app.backend_mut(token) {
                        Some(b) => (b.title(), b.render_lines(iw, ih)),
                        None => ("(no backend)".to_string(), Vec::new()),
                    };
                    let block = Block::default()
                        .borders(Borders::ALL)
                        .border_style(border)
                        .title(format!(" {title} "));
                    frame.render_widget(Paragraph::new(Text::from(lines)).block(block), rect);
                }
            })?;

            // 3. Resize the backends whose pane rect actually changed.
            for (token, rect) in &frame_areas {
                if last_areas.get(token) != Some(rect) {
                    if let Some(b) = app.backend_mut(*token) {
                        b.resize(*rect);
                    }
                    last_areas.insert(*token, *rect);
                }
            }
            last_areas.retain(|t, _| frame_areas.iter().any(|(ft, _)| ft == t));

            // 4. Poll input non-blocking (short timeout keeps the tick cadence).
            if event::poll(Duration::from_millis(50))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Release {
                        // Keys the dispatcher has no vocabulary for still belong
                        // to the focused pane (function keys, media keys, …) —
                        // they cannot be a prefix binding, so forwarding them is
                        // safe and keeps a hosted program fully usable. But NOT
                        // while a prefix is armed: `to_key_combo` returns None
                        // for Delete/Insert/BackTab, which `encode_key` happily
                        // turns into PTY bytes, so forwarding one after a bare
                        // prefix would be a post-prefix miss that reaches the
                        // shell — the exact leak `keys.rs` calls its single most
                        // important rule. Absorb them instead, and disarm so the
                        // next keystroke resolves in the Root table.
                        match to_key_combo(key.code, key.modifiers) {
                            Some(combo) => {
                                match route_app_key(
                                    app.dispatcher(),
                                    combo,
                                    std::time::Instant::now(),
                                ) {
                                    AppKey::Quit => app.request_quit(),
                                    AppKey::Do(action) => {
                                        app.apply(action);
                                    }
                                    AppKey::Forward => app.handle_key(key.code, key.modifiers),
                                    // Absorbed: a bare prefix or a post-prefix
                                    // miss reaches NOTHING — the leak guard.
                                    AppKey::Absorbed => {}
                                }
                            }
                            None if app.dispatcher().is_armed() => {
                                app.dispatcher().disarm();
                            }
                            None => app.handle_key(key.code, key.modifiers),
                        }
                    }
                }
            }

            // 5. Drain each pane's buffered output (dropped until supervision
            //    lands in phase 4) so an unread pane cannot grow without bound.
            app.drain_observations();

            // 6. Close panes whose program exited on its own.
            app.reap_closed();
        }
        Ok(())
    })();

    guard.restore();
    loop_result
}

/// The displays kept under `GILA_HOME`.
fn display_store() -> anyhow::Result<display::store::Store> {
    display::store::Store::open(&gilamonster_agent::gila_home()?)
}

/// `gila display`.
fn run_display(action: DisplayCmd) -> anyhow::Result<()> {
    use display::server::{Displays, Source};
    use display::store::By;

    let store = display_store()?;
    let show = |store, run: &dyn Fn(&mut Displays) -> anyhow::Result<serde_json::Value>| {
        let shown = run(&mut Displays {
            store,
            monty: display::script::find_monty(),
            source: Source::local(),
        })?;
        println!(
            "{} {}",
            shown["id"].as_str().unwrap_or_default(),
            shown["title"]
        );
        anyhow::Ok(())
    };
    match action {
        DisplayCmd::List => {
            let on_screen = store.screen().unwrap_or_default();
            for (id, cached) in store.list()? {
                let mark = match (id == on_screen.id, on_screen.pinned) {
                    (true, true) => " (on screen, pinned)",
                    (true, false) => " (on screen)",
                    _ => "",
                };
                println!("{id}  {}{mark}\n    {}", cached.title, cached.situation);
            }
            Ok(())
        }
        DisplayCmd::Show { id } => show(store, &|displays| displays.reuse(&id, By::Operator)),
        DisplayCmd::Run { script, situation } => {
            let script = std::fs::read_to_string(&script)
                .with_context(|| format!("can't read {}", script.display()))?;
            show(store, &|displays| {
                displays.show(&script, &situation, By::Operator)
            })
        }
        DisplayCmd::Back => {
            let id = store.back()?;
            show(store, &|displays| displays.reuse(&id, By::Operator))
        }
        DisplayCmd::Pin => store.pin(true),
        DisplayCmd::Unpin => store.pin(false),
        DisplayCmd::Script { id } => {
            println!("{}", store.get(&id)?.script);
            Ok(())
        }
        DisplayCmd::Rename { id, title } => store.rename(&id, &title),
        DisplayCmd::Delete { id } => store.delete(&id),
    }
}

/// Show a display full-screen, or print it once.
fn run_monitor(
    file: Option<&std::path::Path>,
    follow: bool,
    replay: bool,
    print: Option<(u16, u16)>,
) -> anyhow::Result<()> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use display::{data, render, Display, SUMMARY};
    use ratatui::backend::CrosstermBackend;
    use ratatui::Terminal;

    let mut display = match file {
        Some(file) => std::fs::read_to_string(file)
            .map_err(anyhow::Error::from)
            .and_then(|text| Display::parse(&text))
            .with_context(|| format!("can't show {}", file.display()))?,
        None => Display::parse(SUMMARY)?,
    };
    let store = if follow { Some(display_store()?) } else { None };
    let mut shown = String::new();
    // Until the agent shows something, and if what it showed can't be read, the
    // last good display stays.
    let mut update = |display: &mut Display| {
        let Some(screen) = store.as_ref().and_then(display::store::Store::screen) else {
            return;
        };
        if screen.json != shown {
            if let Ok(next) = Display::parse(&screen.json) {
                *display = next;
            }
            shown = screen.json;
        }
    };
    update(&mut display);

    let mut local = (!replay).then(data::Local::default);
    let mut hosts = match &mut local {
        Some(local) => {
            let mut host = data::Host::new(data::Local::name());
            host.push(local.sample());
            vec![host]
        }
        None => data::replay(),
    };
    if let Some((width, height)) = print {
        if let Some(local) = &mut local {
            // CPU and network use need a second reading.
            std::thread::sleep(Duration::from_secs(1));
            hosts[0].push(local.sample());
        }
        let text = render::to_text(&display, &hosts, data::now(), width, height);
        print!("{text}");
        return Ok(());
    }

    setup_terminal()?;
    let mut guard = TerminalGuard::new(restore_terminal);
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut sampled = std::time::Instant::now();
    let result: anyhow::Result<()> = (|| loop {
        if sampled.elapsed() >= Duration::from_secs(1) {
            sampled = std::time::Instant::now();
            if let Some(local) = &mut local {
                hosts[0].push(local.sample());
            }
            update(&mut display);
        }
        terminal.draw(|frame| {
            let area = frame.area();
            render::render(&display, &hosts, data::now(), area, frame.buffer_mut());
        })?;
        if event::poll(Duration::from_millis(250))? {
            if let Event::Key(key) = event::read()? {
                let quit = matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL));
                if quit && key.kind != KeyEventKind::Release {
                    return Ok(());
                }
            }
        }
    })();
    guard.restore();
    result
}

/// Dock the machines at `addresses`, if there are any.
fn open_hub(addresses: &[String]) -> anyhow::Result<Option<Hub>> {
    if addresses.is_empty() {
        return Ok(None);
    }
    let root = newt_core::Config::user_config_dir().context("no config directory")?;
    Hub::open(root, addresses).map(Some)
}

/// `gila matrix` — watch the helper agents of every open session, or (`--mock`)
/// a canned roster. Without a terminal it prints what it would show.
///
/// It also shows the sessions of the machines at the `dock` addresses.
fn run_matrix(mock: bool, dock: &[String]) -> anyhow::Result<()> {
    use std::io::IsTerminal;

    if mock {
        return run_fleet_dashboard(FleetModel::mock(), None);
    }
    let root = gilamonster_agent::gila_home()?.join("helpers");
    let hub = open_hub(dock)?;
    let read = || {
        let hosts = hub.as_ref().map(Hub::hosts).unwrap_or_default();
        let now = helpers::now();
        FleetModel::helpers(&helpers::sessions(&root), now).with_docked(&hosts, now)
    };
    if io::stdout().is_terminal() {
        return run_fleet_dashboard(read(), Some(&read));
    }
    if let Some(hub) = &hub {
        hub.settle();
    }
    let model = read();
    print!("{}", matrix_report(newt_identity::default_key_path()));
    println!("\nAgents:");
    for phase in model.phases() {
        for agent in &phase.agents {
            let state = agent.state.label();
            // Names and titles can come from another machine.
            let [name, model, label] = [&phase.name, &agent.model, &agent.label]
                .map(|text| text.escape_debug().to_string());
            println!("{name}  {model}  {}  {label}", state.escape_debug());
        }
    }
    Ok(())
}

/// The live FleetView dashboard loop (binary-owned, the by-design-uncovered tty
/// surface).
///
/// Puts the terminal into raw mode + the alternate screen under a
/// [`TerminalGuard`] so it is **always** restored (clean exit, error, or panic
/// mid-render), then draws the dashboard each frame via the tested
/// [`render_fleet_frame`] and folds each key press through the tested
/// [`FleetModel::apply_key`] navigation state machine. With `live`, it reads the
/// model again twice a second. All
/// render/layout/navigation logic lives in the tested `fleet.rs`; this function
/// only wires it to a real terminal — the same carve-out `run_cowork` uses.
fn run_fleet_dashboard(
    mut model: FleetModel,
    live: Option<&dyn Fn() -> FleetModel>,
) -> anyhow::Result<()> {
    use crossterm::event::{self, Event, KeyEventKind};
    use ratatui::backend::CrosstermBackend;
    use ratatui::Terminal;

    setup_terminal()?;
    // The guard restores the terminal on a clean return, on an error unwinding
    // out of this function, AND on a panic mid-render.
    let mut guard = TerminalGuard::new(restore_terminal);
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    let loop_result: anyhow::Result<()> = (|| {
        let mut read = std::time::Instant::now();
        loop {
            if let Some(read_again) = live {
                if !model.frozen() && read.elapsed() >= Duration::from_millis(500) {
                    model.update(read_again());
                    read = std::time::Instant::now();
                }
                if let Some(helper) = model.open_helper().filter(|_| !model.frozen()) {
                    let output = helpers::output_of(helper, 64 * 1024).unwrap_or_default();
                    model.set_output(output);
                }
            }
            terminal.draw(|f| render_fleet_frame(&model, f))?;

            // Block until a key (short timeout keeps resize redraws responsive),
            // then fold it through the navigation state machine.
            if event::poll(Duration::from_millis(100))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Release {
                        continue;
                    }
                    match model.apply_key(key) {
                        Step::Quit => break,
                        Step::Stop(helper) => {
                            if let Err(error) = helpers::request_stop(&helper) {
                                model.set_notice(format!("couldn't stop it: {error:#}"));
                            }
                        }
                        Step::Continue => {}
                    }
                }
            }
        }
        Ok(())
    })();

    // Restore deterministically before any post-exit output; Drop is then a
    // no-op (it would still fire on the error/panic paths above).
    guard.restore();
    loop_result
}

/// The live `gila follow` loop (binary-owned, side-effecting).
///
/// Resolves the typescript to tail (pure: [`follow_target`]), loads the
/// operator's existing newt backend for the inference endpoint, builds the
/// read-only [`ObservationChannel`], then tails: each new chunk becomes a
/// redacted observation; after fresh activity, the agent is asked for a brief
/// comment which is printed. The channel is clamped read-only ([the agent can't
/// write/exec/net or call tools][gilamonster_agent::follow::read_only_caveats]),
/// so this loop can never touch the human's shell or the world.
async fn run_follow(
    logpath: Option<std::path::PathBuf>,
    dir: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    let Some(target) = follow_target(&logpath, &dir) else {
        print!("{}", follow_no_target_report(&dir));
        return Ok(());
    };

    // Reuse the operator's first configured newt backend for the endpoint.
    let cfg = gilamonster_agent::resolve_config()?;
    let backend = cfg.backends.first().ok_or_else(|| {
        anyhow::anyhow!("no inference backend configured — set one up in newt's config first")
    })?;
    let workspace = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let driver_config = config_from_backend(backend, workspace)?;

    println!(
        "gila follow (read-only): watching {} via {} [{}]. The agent observes only — it never drives your shell. Ctrl-C to stop.",
        target.display(),
        driver_config.model,
        backend.endpoint,
    );

    let mut channel = ObservationChannel::new(TurnDriver::new(driver_config));
    let mut tail = TypescriptTail::new(&target);
    let mut pending_since_comment = false;

    loop {
        match follow_tick(&mut channel, &mut tail) {
            FollowTick::Observed => pending_since_comment = true,
            FollowTick::Idle => {
                // No new activity. If something accumulated since the last
                // comment, ask the agent for one now, then print it.
                if pending_since_comment {
                    pending_since_comment = false;
                    if let Some(reply) =
                        drive_comment(&mut channel, Duration::from_millis(100), 1200).await?
                    {
                        let reply = reply.trim();
                        if !reply.is_empty() {
                            println!("gila> {reply}");
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            FollowTick::Exhausted => break,
        }
    }
    Ok(())
}

/// The live `gila cowork` cockpit (binary-owned, the by-design-uncovered tty
/// surface).
///
/// Builds the [`CoworkApp`] around an [`ObservationChannel`] (the same seam #10's
/// PTY source will feed), puts the terminal into raw mode + the alternate screen
/// under a [`TerminalGuard`] so it is **always** restored, then runs the
/// non-blocking render/event loop: each frame it pumps the [`TurnDriver`]
/// without blocking ([`CoworkApp::pump`]), draws the split via [`split_panes`],
/// and polls crossterm for input with a short timeout so the chat updates as the
/// turn progresses while the UI stays responsive.
///
/// The bottom pane hosts the human's **real** `$SHELL` on a pseudo-terminal
/// ([`PtyShell`]): `ssh`, `vim`, `less` — the full command suite — run natively.
/// Each frame this loop (1) refreshes the shell grid from the PTY's vt100 screen
/// into the app, (2) feeds the shell's new output into the SAME #8
/// [`ObservationChannel`] as `gila follow` (so the agent observes the human and
/// assists, redaction-gated by construction), and (3) routes keystrokes by focus
/// — to the chat input when the chat pane has focus, or, when `Ctrl-O` swaps
/// focus to the shell pane, encoded straight to the PTY. The PTY resizes with the
/// pane.
///
/// All decision logic (focus swap, input edit/submit, status transitions, the
/// vt100-grid → ratatui mapping, the key→PTY encoding, the resize math, the
/// channel feed, the layout, both RAII guards' teardown-on-drop) is unit-tested
/// in `cowork.rs` / `pty.rs`; this function only wires those tested units to a
/// real terminal + a real shell, which is the carve-out the coverage gate
/// excludes — the same shape `gila follow` uses for its live tail loop.
fn run_cowork(path: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use gilamonster_agent::pty::{pty_shell_program, pty_size_for, screen_to_lines, PtyShell};
    use ratatui::backend::CrosstermBackend;
    use ratatui::Terminal;

    // Build the driver against the operator's first configured newt backend, so
    // cowork talks to the same inference endpoint as the rest of the airframe.
    let cfg = gilamonster_agent::resolve_config()?;
    let backend = cfg.backends.first().ok_or_else(|| {
        anyhow::anyhow!("no inference backend configured — set one up in newt's config first")
    })?;
    let workspace = match &path {
        Some(p) => p.display().to_string(),
        None => std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string()),
    };
    // newt #1128 made `model`/`kind` optional ("probe at session start");
    // cowork has no probe step, so an unset model fails loud (same shape as
    // `gila follow` / `newt solve`) and an unset kind adopts newt's OpenAI
    // wire default.
    let model = backend.effective_model().ok_or_else(|| {
        anyhow::anyhow!(
            "backend `{}` has no model (set model = in the [[backends]] entry)",
            backend.name
        )
    })?;
    let kind = backend.kind.unwrap_or(newt_core::BackendKind::Openai);
    let caveats = gilamonster_agent::cowork::driver_caveats(&cfg, &workspace);
    let mut driver_config = TurnDriverConfig::new(&backend.endpoint, model, kind, workspace);
    driver_config.api_key = backend.resolve_api_key();
    driver_config.caveats = caveats;

    // Seed the cowork framing so the agent knows it shares a screen with the
    // human's shell.
    let mut app = CoworkApp::new(
        driver_config,
        vec![MemMessage::system(COWORK_SYSTEM_PROMPT)],
    );
    // #48: the tmux prefix dispatcher. Every keystroke passes through it before
    // reaching the PTY, so a bare Ctrl+B arms a prefix instead of leaking 0x02
    // into the user's shell.
    let mut dispatcher = gilamonster_agent::keys::KeyDispatcher::default();

    // --- terminal setup under an RAII guard (restored on EVERY exit) ---------
    setup_terminal()?;
    // The guard restores the terminal on a clean return, on an error unwinding
    // out of this function, AND on a panic mid-render. Nothing below may early-
    // return without the guard on the stack.
    let mut guard = TerminalGuard::new(restore_terminal);

    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    // --- spawn the human's real shell on a PTY, sized to the shell pane -------
    // Compute the shell pane's size from the current terminal area, then spawn
    // the human's $SHELL (fallback /bin/bash) on a fresh pty. The PtyShell owns
    // an RAII guard that kills the child + joins the reader thread on drop, so a
    // clean quit, an error, or a panic never orphans the shell.
    let initial_area = terminal.size()?;
    let initial_rect = ratatui::layout::Rect::new(0, 0, initial_area.width, initial_area.height);
    let shell_area = gilamonster_agent::cowork::split_panes(initial_rect).shell;
    // The write half is split off into a non-`Clone` `PtyWriter` owned only here
    // in the input router; the agent-facing observation channel never sees it,
    // so the agent is structurally unable to type into the human's shell.
    let (mut shell, mut shell_writer) = PtyShell::spawn(
        &pty_shell_program(),
        pty_size_for(shell_area),
        path.as_deref(),
    )?;
    // The PTY's output also feeds the SAME #8 observation channel the chat side
    // uses, so the agent observes the human's shell. We drain it via the source.
    let mut pty_source = shell.observation_source();
    let shared_screen = shell.shared();
    // Track the last shell-pane size so we only resize the pty on a real change.
    let mut last_shell_area = shell_area;

    let loop_result: anyhow::Result<()> = (|| {
        while !app.should_quit() {
            // 1. Pump the driver without blocking — the chat updates as the turn
            //    progresses.
            app.pump();

            // 2. Drain the shell's new output into the #8 channel (redaction-gated
            //    by construction) so the agent observes the human's activity.
            gilamonster_agent::follow::follow_tick(app.channel(), &mut pty_source);

            // 3. Refresh the shell pane from the PTY's current vt100 grid.
            if let Ok(s) = shared_screen.lock() {
                app.set_shell_lines(screen_to_lines(s.screen()));
            }

            // 4. Draw the split. The whole render path lives in the tested
            //    `render_frame`; this loop owns only the terminal + input.
            terminal.draw(|f| render_frame(&mut app, f))?;

            // 5. Resize the pty if the shell pane changed size (terminal resize).
            let area = terminal.size()?;
            let rect = ratatui::layout::Rect::new(0, 0, area.width, area.height);
            let new_shell_area = gilamonster_agent::cowork::split_panes(rect).shell;
            if new_shell_area != last_shell_area {
                shell.resize(new_shell_area);
                last_shell_area = new_shell_area;
            }

            // 6. Poll input non-blocking (short timeout keeps the pump cadence).
            if event::poll(Duration::from_millis(50))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Release {
                        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                        // Ctrl-Q quits and Ctrl-O swaps focus, from EITHER pane —
                        // the cockpit's direct global keys. They are held while a
                        // prefix is armed, so a post-prefix key always resolves
                        // through the dispatcher (never as a stray global).
                        if !dispatcher.is_armed() && ctrl && key.code == KeyCode::Char('q') {
                            app.request_quit();
                        } else if !dispatcher.is_armed() && ctrl && key.code == KeyCode::Char('o') {
                            app.swap_focus();
                        } else {
                            // Everything else routes through the prefix dispatcher
                            // FIRST (kills the Ctrl+B → 0x02 leak); the pure router
                            // in cowork.rs decides what actually happens.
                            use gilamonster_agent::cowork::CoworkKey;
                            match gilamonster_agent::cowork::route_key(
                                &mut dispatcher,
                                key.code,
                                key.modifiers,
                                app.focus(),
                                std::time::Instant::now(),
                            ) {
                                CoworkKey::Pty(bytes) => {
                                    let _ = shell_writer.write_input(&bytes);
                                }
                                CoworkKey::Submit => {
                                    app.submit_input();
                                }
                                CoworkKey::Backspace => app.backspace(),
                                CoworkKey::Char(c) => app.push_char(c),
                                CoworkKey::Speech(code) => app.speech_key(code),
                                // Focus actions the scaffold already supports; the
                                // rest of the cockpit actions land in later phases.
                                CoworkKey::Action(
                                    gilamonster_agent::keys::Action::FocusNext
                                    | gilamonster_agent::keys::Action::FocusLast,
                                ) => app.swap_focus(),
                                CoworkKey::Action(_) | CoworkKey::Absorbed | CoworkKey::Ignore => {}
                            }
                        }
                    }
                }
            }

            // 7. If the human exited their shell, leave cowork too.
            if shell.has_exited() {
                app.request_quit();
            }
        }
        Ok(())
    })();

    // Restore deterministically before printing anything post-exit; Drop is then
    // a no-op. (Drop would still fire on an error/panic path above.)
    guard.restore();
    loop_result
}

/// Launch the **hotseat** on-call / triage cockpit (binary-owned, side-effecting).
///
/// Composition lives in [`compose_hotseat_config`] (pure, unit-tested); this arm
/// only performs the side effects the library can't:
///
/// 1. Resolve the operator's existing newt [`Config`](newt_core::Config) (their
///    backends, skill search path, any MCP servers).
/// 2. Resolve the triage skill name ([`triage_skill_name`]) and overlay the
///    hotseat preset + mode + modulex MCP entry ([`compose_hotseat_config`]).
/// 3. Serialize the composed config to a per-session file and point
///    `$NEWT_CONFIG` at it — the highest-precedence config source newt resolves —
///    so the inherited TUI sees the hotseat mode/preset/MCP alongside everything
///    the operator already had.
/// 4. Print the [`hotseat_notice`] (read-only contract + the `/settings posture hotseat`
///    engage step) and hand off to newt's TUI exactly as `gila code` does.
///
/// The read-only authority FLOOR is engaged in-session with `/settings posture hotseat`
/// (newt #307): the preset clamp is `meet`-ed into the session authority and
/// wins over `--yolo` / session grants. The config write + TUI hand-off are the
/// only by-design-uncovered lines (they need a real tty + a writable session
/// dir); the composition they wrap is fully unit-tested in `hotseat.rs`.
fn run_hotseat(path: Option<std::path::PathBuf>, skill: Option<String>) -> anyhow::Result<()> {
    let skill = triage_skill_name(skill.as_deref());

    // Start from the operator's resolved config so hotseat is an OVERLAY, not a
    // replacement — their backends, skills path, and MCP servers carry through.
    let base = gilamonster_agent::resolve_config()?;
    let composed = compose_hotseat_config(base, &skill);

    // Write the composed config to a per-session file and point newt at it via
    // $NEWT_CONFIG (its highest-precedence config source). `session` has to
    // outlive the TUI: dropping it removes the file.
    let session = SessionConfig::write(&composed, operator_cards_dir().as_deref())?;
    std::env::set_var("NEWT_CONFIG", session.path());

    print!("{}", hotseat_notice(&skill));

    // Hand off to the inherited TUI exactly as `gila code` does; the operator
    // engages the read-only floor in-session with `/settings posture hotseat`.
    newt_tui::run_code(code_path(&path), false, None, None, None, None)
}

/// `gila code` — the inherited TUI, with the **opted-in capabilities auto-mounted**
/// as agent tools.
///
/// If the selection manifest (`~/.gila/capabilities.toml`, written by `gila cap
/// config`) exposes any capability to the agent surface (`expose = agent|both`),
/// compose those `[[mcp_servers]]` onto the operator's resolved newt config, write
/// a per-session file, and point `$NEWT_CONFIG` at it before handing off — the same
/// overlay pattern `gila hotseat` uses. With no agent-exposed caps (the default),
/// hand off to the inherited TUI unchanged, so plain `gila code` is untouched. The
/// config write + TUI launch are the by-design-uncovered surface (real tty +
/// filesystem), mirroring `run_hotseat` / `run_cowork`.
fn run_code_with_caps(path: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let mut entries = capabilities::agent_mcp_entries();
    let mounted = entries.len();
    let workspace = match &path {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };
    match display::server::mcp_entry() {
        Ok(entry) => entries.push(entry),
        Err(reason) => eprintln!("→ gila: no display tools in this session: {reason:#}"),
    }
    let helpers = helpers::check(&workspace);
    if let Err(reason) = &helpers {
        eprintln!("→ gila: no helper agents in this session: {reason:#}");
        if entries.is_empty() {
            return newt_tui::run_code(code_path(&path), false, None, None, None, None);
        }
    }
    let base = gilamonster_agent::resolve_config()?;
    let cards = operator_cards_dir();
    // Helpers run on the operator's config, without the tools added here. Both
    // places are arguments, because newt strips its own settings from the
    // environment of the servers it starts.
    let for_helpers = match helpers {
        Ok(()) => Some(SessionConfig::write(&base, cards.as_deref())?),
        Err(_) => None,
    };
    if let Some(config) = &for_helpers {
        let config_dir = std::env::var_os(newt_core::config::NEWT_CONFIG_DIR_ENV)
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from);
        entries.push(helper_server::mcp_entry(
            &workspace,
            &config.path(),
            config_dir.as_deref(),
        )?);
    }
    let config = capabilities::compose_agent_mcp(base, entries);
    let session = SessionConfig::write(&config, cards.as_deref())?;
    std::env::set_var("NEWT_CONFIG", session.path());
    if mounted > 0 {
        eprintln!("→ gila: mounted {mounted} capability MCP server(s) as agent tools");
    }
    newt_tui::run_code(code_path(&path), false, None, None, None, None)
}
