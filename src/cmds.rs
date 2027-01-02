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
    let dir = gilamonster_agent::gila_daily::daily_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = gilamonster_agent::gila_daily::ensure_daily_note(&dir, &date)?;
    println!("{}", p.display());
    Ok(())
}

pub fn run_ideas(idea: Vec<String>, list: bool) -> anyhow::Result<()> {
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

pub fn run_todos(text: Vec<String>, list: bool, done: Option<usize>) -> anyhow::Result<()> {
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

pub fn run_projects() -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let root = gilamonster_agent::gila_projects::workspace_root(home.as_deref())?;
    let projs = gilamonster_agent::gila_projects::list_projects(&root);
    print!(
        "{}",
        gilamonster_agent::gila_projects::render_projects(&projs)
    );
    Ok(())
}

pub fn run_board() -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = gilamonster_agent::gila_board::board_dir(home.as_deref())?;
    let files = gilamonster_agent::gila_board::list_board_files(&dir);
    print!("{}", gilamonster_agent::gila_board::render_board(&files));
    Ok(())
}

pub fn run_cache(clear: bool) -> anyhow::Result<()> {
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

pub fn run_logs(limit: usize) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = gilamonster_agent::gila_logs::logs_dir(home.as_deref())?;
    let entries = gilamonster_agent::gila_logs::recent_logs(&dir, limit);
    print!("{}", gilamonster_agent::gila_logs::render_logs(&entries));
    Ok(())
}

pub fn run_prompt(cmd: gilamonster_agent::PromptCmd) -> anyhow::Result<()> {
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

pub fn run_commit_msg(message: String, file: bool) -> anyhow::Result<()> {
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

pub fn run_completion(shell: String) -> anyhow::Result<()> {
    let sh = gilamonster_agent::gila_completion::Shell::parse(&shell).ok_or_else(|| {
        anyhow::anyhow!("unsupported shell `{shell}` (supported: bash, zsh)")
    })?;
    print!(
        "{}",
        gilamonster_agent::gila_completion::completion_script(sh)
    );
    Ok(())
}

pub fn run_init() -> anyhow::Result<()> {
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

pub fn run_update_cmd(repo: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let repo = repo.unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    gilamonster_agent::gila_update::run_update(&repo)?;
    println!("updated {}", repo.display());
    Ok(())
}

pub fn run_meeting(title: String, date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = gilamonster_agent::gila_meeting::meetings_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = gilamonster_agent::gila_meeting::create_meeting(&dir, &date, &title)?;
    println!("{}", p.display());
    Ok(())
}

pub fn run_top5(date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = gilamonster_agent::gila_status::status_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = gilamonster_agent::gila_status::create_status(&dir, "top5", &date)?;
    println!("{}", p.display());
    Ok(())
}

pub fn run_standup(date: Option<String>) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = gilamonster_agent::gila_status::status_dir(home.as_deref())?;
    let date = date.unwrap_or_else(today);
    let p = gilamonster_agent::gila_status::create_status(&dir, "standup", &date)?;
    println!("{}", p.display());
    Ok(())
}

#[cfg(feature = "native-git")]
pub fn run_insights(path: Option<std::path::PathBuf>, max: usize) -> anyhow::Result<()> {
    let path = path.unwrap_or_else(|| std::path::PathBuf::from("."));
    let ins = gilamonster_agent::gila_insights::repo_insights(&path, max)?;
    print!("{}", gilamonster_agent::gila_insights::render(&ins));
    Ok(())
}

pub fn run_dev() -> anyhow::Result<()> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs = gilamonster_agent::gila_dev::path_dirs(&path_var);
    let results = gilamonster_agent::gila_dev::run_checks(&dirs);
    print!("{}", gilamonster_agent::gila_dev::render(&results));
    Ok(())
}

pub fn run_wsl() -> anyhow::Result<()> {
    let proc_version = std::fs::read_to_string("/proc/version").unwrap_or_default();
    let env_val = std::env::var("WSL_DISTRO_NAME").ok();
    println!(
        "{}",
        gilamonster_agent::gila_wsl::wsl_report(&proc_version, env_val.as_deref())
    );
    Ok(())
}

pub fn run_worktree(cmd: gilamonster_agent::WorktreeCmd) -> anyhow::Result<()> {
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

