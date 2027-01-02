//! Named handlers for the `gila` binary's simple subcommands.
//!
//! Each function owns one `Command` arm's logic, lifted out of `main.rs`'s
//! dispatch match so the match stays a readable table. Pure file motion:
//! behaviour is unchanged.

/// Today's date as `YYYY-MM-DD`, the default for the date-taking commands.
pub fn today() -> String {
    std::process::Command::new("date")
        .arg("+%F")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-date".to_string())
}

pub fn run_daily(date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_daily::daily_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = super::gila_daily::ensure_daily_note(&dir, &date)?;
    println!("{}", p.display());
    Ok(())
}

pub fn run_ideas(idea: Vec<String>, list: bool) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let path = super::gila_ideas::ideas_path(home.as_deref())?;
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
    super::gila_ideas::append_idea(&path, &today(), &text)?;
    println!("captured: {text}");
    Ok(())
}

pub fn run_todos(text: Vec<String>, list: bool, done: Option<usize>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let path = super::gila_todos::todos_path(home.as_deref())?;
    if let Some(n) = done {
        let body = std::fs::read_to_string(&path).unwrap_or_default();
        let out = super::gila_todos::mark_done(&body, n)
            .ok_or_else(|| anyhow::anyhow!("no open todo #{n}"))?;
        std::fs::write(&path, out)?;
        println!("done: #{n}");
        return Ok(());
    }
    if list {
        let body = std::fs::read_to_string(&path).unwrap_or_default();
        let open = super::gila_todos::list_open(&body);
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
    super::gila_todos::add_todo(&path, &t)?;
    println!("added: {t}");
    Ok(())
}

pub fn run_projects() -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let root = super::gila_projects::workspace_root(home.as_deref())?;
    let projs = super::gila_projects::list_projects(&root);
    print!("{}", super::gila_projects::render_projects(&projs));
    Ok(())
}

pub fn run_board() -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_board::board_dir(home.as_deref())?;
    let files = super::gila_board::list_board_files(&dir);
    print!("{}", super::gila_board::render_board(&files));
    Ok(())
}

pub fn run_cache(clear: bool) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = crate::gila_cache::cache_dir(home.as_deref())?;
    if clear {
        let n = crate::gila_cache::clear(&dir)?;
        println!("cleared {n} entr(y/ies) from {}", dir.display());
    } else {
        let s = crate::gila_cache::status(&dir);
        print!("{}", crate::gila_cache::render_status(&dir, &s));
    }
    Ok(())
}

pub fn run_logs(limit: usize) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_logs::logs_dir(home.as_deref())?;
    let entries = super::gila_logs::recent_logs(&dir, limit);
    print!("{}", super::gila_logs::render_logs(&entries));
    Ok(())
}

pub fn run_prompt(cmd: crate::PromptCmd) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_prompt::prompts_dir(home.as_deref())?;
    match cmd {
        crate::PromptCmd::List => {
            let names = super::gila_prompt::list_prompts(&dir);
            if names.is_empty() {
                println!("no prompts found");
            } else {
                for n in names {
                    println!("{n}");
                }
            }
        }
        crate::PromptCmd::Show { name } => {
            let p = dir.join(format!("{name}.md"));
            match std::fs::read_to_string(&p) {
                Ok(body) => print!("{body}"),
                Err(_) => anyhow::bail!("prompt `{name}` not found at {}", p.display()),
            }
        }
        crate::PromptCmd::Create { name } => {
            let p = super::gila_prompt::create_prompt(&dir, &name)?;
            println!("created {}", p.display());
        }
    }
    Ok(())
}

pub fn run_commit_msg(message: String, file: bool) -> anyhow::Result<()> {
    let msg = if file {
        std::fs::read_to_string(&message)
            .map_err(|e| anyhow::anyhow!("reading message file {message}: {e}"))?
    } else {
        message
    };
    match super::gila_commit_msg::validate(&msg) {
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

pub fn run_completion(shell: String) -> anyhow::Result<()> {
    let sh = crate::gila_completion::Shell::parse(&shell)
        .ok_or_else(|| anyhow::anyhow!("unsupported shell `{shell}` (supported: bash, zsh)"))?;
    print!("{}", crate::gila_completion::completion_script(sh));
    Ok(())
}

pub fn run_init() -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let created = crate::gila_init::init(home.as_deref())?;
    if created.is_empty() {
        println!("gila config already initialized");
    } else {
        for d in created {
            println!("created {}", d.display());
        }
    }
    Ok(())
}

pub fn run_update_cmd(repo: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let repo = repo.unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    super::gila_update::run_update(&repo)?;
    println!("updated {}", repo.display());
    Ok(())
}

pub fn run_meeting(title: String, date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_meeting::meetings_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = super::gila_meeting::create_meeting(&dir, &date, &title)?;
    println!("{}", p.display());
    Ok(())
}

pub fn run_top5(date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_status::status_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = super::gila_status::create_status(&dir, "top5", &date)?;
    println!("{}", p.display());
    Ok(())
}

pub fn run_standup(date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = super::gila_status::status_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = super::gila_status::create_status(&dir, "standup", &date)?;
    println!("{}", p.display());
    Ok(())
}

#[cfg(feature = "native-git")]
pub fn run_insights(path: Option<std::path::PathBuf>, max: usize) -> anyhow::Result<()> {
    let path = path.unwrap_or_else(|| std::path::PathBuf::from("."));
    let ins = crate::gila_insights::repo_insights(&path, max)?;
    print!("{}", crate::gila_insights::render(&ins));
    Ok(())
}

pub fn run_dev() -> anyhow::Result<()> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs = crate::gila_dev::path_dirs(&path_var);
    let results = crate::gila_dev::run_checks(&dirs);
    print!("{}", crate::gila_dev::render(&results));
    Ok(())
}

pub fn run_wsl() -> anyhow::Result<()> {
    let proc_version = std::fs::read_to_string("/proc/version").unwrap_or_default();
    let env_val = std::env::var("WSL_DISTRO_NAME").ok();
    println!(
        "{}",
        crate::gila_wsl::wsl_report(&proc_version, env_val.as_deref())
    );
    Ok(())
}

pub fn run_worktree(cmd: crate::WorktreeCmd) -> anyhow::Result<()> {
    let cwd = std::path::PathBuf::from(".");
    match cmd {
        crate::WorktreeCmd::List { repo } => {
            let repo = repo.unwrap_or(cwd);
            let wts = crate::gila_worktree::list(&repo)?;
            if wts.is_empty() {
                println!("no worktrees");
            } else {
                for w in wts {
                    println!("{}  [{}]", w.path.display(), w.branch);
                }
            }
        }
        crate::WorktreeCmd::Add { name, repo } => {
            let repo = repo.unwrap_or(cwd);
            let argv = crate::gila_worktree::add_argv(&repo, &name);
            let status = std::process::Command::new("git")
                .args(&argv[1..])
                .status()?;
            if !status.success() {
                anyhow::bail!("git worktree add `{name}` failed");
            }
            println!(
                "added worktree {}",
                crate::gila_worktree::worktree_path(&repo, &name).display()
            );
        }
        crate::WorktreeCmd::Remove { name, repo } => {
            let repo = repo.unwrap_or(cwd);
            let argv = crate::gila_worktree::remove_argv(&repo, &name);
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
