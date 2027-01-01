//! Helper agents: `newt` processes that gila starts for one task each (#106).
//!
//! A helper works in its own Git worktree, confined by newt to the grants gila
//! hands it. Its changes stay there until someone applies them.
//!
//! Three processes are involved:
//!
//! - `gila helper-server` offers the tools to the model ([`crate::helper_server`])
//!   and owns a [`Helpers`].
//! - `gila helper-run` ([`supervise`]) is started once per helper. It runs newt,
//!   records how it ended, and stops it when its standard input closes. newt
//!   kills its MCP servers outright, so the server can't be trusted to clean up.
//! - `newt headless` does the work.
//!
//! FleetView watches from a process of its own ([`sessions`], #122). A status
//! file can say "running" long after a crash, so the server and each
//! `helper-run` hold a file lock. The system releases it however they end.
//!
//! # What a helper leaves behind is untrusted
//!
//! It can write anything in its worktree, including the `.git` file that says
//! where the repository is. Git runs programs named in a repository's
//! configuration, so gila never lets Git discover the repository from a helper's
//! worktree. See [`changes`].

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use newt_core::agentic::CHILD_STRIPPED_AUTHORITY_ENV;
use serde::{Deserialize, Serialize};

/// Helpers one session may have running at once.
pub const MAX_RUNNING: usize = 4;
/// The most diff text handed to the model. The patch file is complete.
const MAX_DIFF_BYTES: usize = 24 * 1024;
/// Locked by [`Helpers`] in a session's folder while the session lasts.
const SESSION_LOCK: &str = "session.lock";
/// Locked by [`supervise`] in a helper's folder while the helper runs.
const RUN_LOCK: &str = "run.lock";
/// Its presence in a helper's folder asks [`supervise`] to stop the helper.
const STOP: &str = "stop";
/// Seconds a helper may take to lock [`RUN_LOCK`] after it is started.
const STARTING: u64 = 5;
/// How far back to look for a helper's output. Its records take some of it.
const MAX_LOG_BYTES: u64 = 256 * 1024;

/// How to get a `newt` that can run helpers.
pub const INSTALL_HELP: &str = "Helpers need the `newt` program, with support for \
`newt headless --grants` and `--require-fence`. Install a current release from \
https://github.com/Gilamonster-Foundation/newt-agent/releases, or set GILA_NEWT to its path.";

/// What gila hands newt for one helper. Written for [`supervise`] to read.
#[derive(Debug, Serialize, Deserialize)]
struct Launch {
    newt: PathBuf,
    config: Option<PathBuf>,
    config_dir: Option<PathBuf>,
    repository: PathBuf,
    /// The worktree's own Git directory, recorded before the helper ran.
    git_dir: PathBuf,
    base: String,
    title: String,
}

/// How a helper is doing. Written by [`supervise`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    /// Seconds since 1970.
    pub started: u64,
    pub ended: Option<u64>,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    /// newt ended by itself and reported success.
    Finished,
    /// newt couldn't run or reported a failure. The output says why.
    Failed,
    /// Stopped by the model, the operator, or the end of the session.
    Stopped,
}

/// One helper as the model and the operator see it.
#[derive(Debug, Serialize)]
pub struct Report {
    pub id: String,
    pub title: String,
    #[serde(flatten)]
    pub status: Status,
    pub worktree: PathBuf,
}

/// What the model may ask for when it starts a helper.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub task: String,
    /// A short name for lists. Defaults to the start of the task.
    #[serde(default)]
    pub title: Option<String>,
    /// Paths in the repository the helper may change. Empty means all of it.
    #[serde(default)]
    pub write: Vec<String>,
    /// Programs it may run. Absent means any.
    #[serde(default)]
    pub programs: Option<Vec<String>>,
    /// Network hosts it may reach. Empty means none.
    #[serde(default)]
    pub hosts: Vec<String>,
}

/// The `newt` to run helpers with: `GILA_NEWT`, or the first on `PATH`.
///
/// # Errors
/// When there is none, or it can't hold a helper to its grants.
pub fn find_newt() -> Result<PathBuf> {
    // `--require-fence` would stop every helper there, after the model had
    // planned around having one.
    ensure!(
        !cfg!(windows),
        "newt can't confine the programs a helper runs on Windows yet"
    );
    let newt = match std::env::var_os("GILA_NEWT").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => on_path("newt", std::env::var_os("PATH").as_deref()).context(INSTALL_HELP)?,
    };
    check_newt(&newt)?;
    Ok(newt)
}

fn on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .find(|candidate| candidate.is_file())
}

/// Ask for the options themselves. A version number would not tell a release
/// from a build made before they were added.
fn check_newt(newt: &Path) -> Result<()> {
    let help = Command::new(newt)
        .args(["headless", "--help"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {}", newt.display()))?;
    let help = String::from_utf8_lossy(&help.stdout);
    ensure!(
        help.contains("--grants") && help.contains("--require-fence"),
        "{} is too old. {INSTALL_HELP}",
        newt.display()
    );
    Ok(())
}

/// Check that a session in `workspace` can have helpers.
///
/// # Errors
/// With the reason it can't, for the operator.
pub fn check(workspace: &Path) -> Result<()> {
    find_newt()?;
    git(workspace, &["rev-parse", "--verify", "HEAD^{commit}"])
        .context("helpers need a Git repository with a commit to start from")?;
    Ok(())
}

/// The helpers of one gila session.
pub struct Helpers {
    session: PathBuf,
    repository: PathBuf,
    newt: PathBuf,
    config: Option<PathBuf>,
    config_dir: Option<PathBuf>,
    /// The program that understands `helper-run`.
    gila: PathBuf,
    running: BTreeMap<String, Child>,
    next: u32,
    _alive: std::fs::File,
}

impl Helpers {
    /// Helpers for the repository that contains `workspace`.
    ///
    /// # Errors
    /// When `workspace` is not in a Git repository, or `root` can't be written.
    pub fn new(
        root: &Path,
        workspace: &Path,
        newt: PathBuf,
        config: Option<PathBuf>,
        config_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let repository = git(workspace, &["rev-parse", "--show-toplevel"])
            .context("helpers need a Git repository to work in")?;
        create_private_dir_all(root)?;
        let session = tempfile::Builder::new()
            .prefix("session-")
            .tempdir_in(root)
            .with_context(|| format!("failed to create a folder in {}", root.display()))?
            .keep();
        let alive = std::fs::File::create(session.join(SESSION_LOCK))?;
        alive.lock()?;
        Ok(Self {
            // newt compares grants with real paths.
            session: session.canonicalize()?,
            repository: PathBuf::from(repository),
            newt,
            config,
            config_dir,
            gila: std::env::current_exe().context("failed to find gila's own program")?,
            running: BTreeMap::new(),
            next: 1,
            _alive: alive,
        })
    }

    /// Start a helper from the repository's last commit.
    pub fn start(&mut self, request: &Request) -> Result<Report> {
        ensure!(!request.task.trim().is_empty(), "the task is empty");
        self.reap();
        ensure!(
            self.running.len() < MAX_RUNNING,
            "{MAX_RUNNING} helpers are already running. Wait for one, or stop one."
        );
        let base = git(
            &self.repository,
            &["rev-parse", "--verify", "HEAD^{commit}"],
        )
        .context("the repository has no commit to start from")?;

        let id = format!("h{}", self.next);
        self.next += 1;
        let dir = self.session.join(&id);
        std::fs::create_dir(&dir)?;
        let tree = dir.join("tree");
        // Detached: a helper leaves no branch behind.
        git(
            &self.repository,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                tree.as_os_str(),
                OsStr::new(&base),
            ],
        )?;
        match self.launch(&id, &dir, &tree, base, request) {
            Ok(report) => Ok(report),
            Err(error) => {
                self.remove(&dir).ok();
                Err(error)
            }
        }
    }

    fn launch(
        &mut self,
        id: &str,
        dir: &Path,
        tree: &Path,
        base: String,
        request: &Request,
    ) -> Result<Report> {
        let git_dir = PathBuf::from(git(tree, &["rev-parse", "--absolute-git-dir"])?);
        let title = request.title.as_deref().unwrap_or(&request.task);
        let launch = Launch {
            newt: self.newt.clone(),
            config: self.config.clone(),
            config_dir: self.config_dir.clone(),
            repository: self.repository.clone(),
            git_dir,
            base,
            title: title
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(60)
                .collect(),
        };
        std::fs::write(dir.join("task.md"), &request.task)?;
        std::fs::write(
            dir.join("grants.json"),
            serde_json::to_vec_pretty(&grants(tree, request)?)?,
        )?;
        std::fs::write(dir.join("launch.json"), serde_json::to_vec_pretty(&launch)?)?;
        let status = Status {
            state: State::Running,
            started: now(),
            ended: None,
            exit_code: None,
        };
        write_status(dir, &status)?;
        std::fs::File::create(dir.join(RUN_LOCK))?;
        let mut command = Command::new(&self.gila);
        command
            .arg("helper-run")
            .arg(dir)
            // Closing this pipe stops the helper, however gila ends.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Ctrl-C in gila's terminal must not end the watcher and leave newt behind.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0200);
        let child = command.spawn().context("failed to start the helper")?;
        self.running.insert(id.to_string(), child);
        Ok(Report {
            id: id.to_string(),
            title: launch.title,
            status,
            worktree: tree.to_path_buf(),
        })
    }

    /// Every helper of this session, oldest first.
    pub fn list(&mut self) -> Result<Vec<Report>> {
        self.reap();
        let ids: Vec<String> = (1..self.next)
            .map(|n| format!("h{n}"))
            .filter(|id| self.session.join(id).is_dir())
            .collect();
        ids.iter().map(|id| self.report(id)).collect()
    }

    pub fn report(&mut self, id: &str) -> Result<Report> {
        self.reap();
        let dir = self.dir(id)?;
        let launch = read_launch(&dir)?;
        let mut status = read_status(&dir)?;
        // Its watcher ended without a word, so nothing is running any more.
        if status.state == State::Running && !self.running.contains_key(id) {
            status.state = State::Stopped;
        }
        Ok(Report {
            id: id.to_string(),
            title: launch.title,
            status,
            worktree: dir.join("tree"),
        })
    }

    /// The end of what the helper has printed.
    pub fn output(&self, id: &str, bytes: usize) -> Result<String> {
        output_of(&self.dir(id)?, bytes)
    }

    /// Stop a helper and wait until it is gone. Its worktree stays.
    pub fn stop(&mut self, id: &str) -> Result<Report> {
        self.dir(id)?;
        if let Some(mut child) = self.running.remove(id) {
            drop(child.stdin.take());
            child.wait()?;
        }
        self.report(id)
    }

    /// What the helper changed, once it has ended.
    pub fn changes(&mut self, id: &str) -> Result<Changes> {
        let report = self.report(id)?;
        ensure!(
            report.status.state != State::Running,
            "{id} is still running"
        );
        changes(&self.dir(id)?)
    }

    /// Stop a helper and delete its worktree and files.
    pub fn discard(&mut self, id: &str) -> Result<()> {
        self.stop(id)?;
        self.remove(&self.dir(id)?)
    }

    /// Delete the files first. `git worktree remove` would trust the helper's
    /// `.git` file.
    fn remove(&self, dir: &Path) -> Result<()> {
        std::fs::remove_dir_all(dir)?;
        git(&self.repository, &["worktree", "prune"])?;
        Ok(())
    }

    fn dir(&self, id: &str) -> Result<PathBuf> {
        let number = id.strip_prefix('h').and_then(|n| n.parse::<u32>().ok());
        let dir = self.session.join(id);
        ensure!(
            number.is_some_and(|n| format!("h{n}") == id) && dir.is_dir(),
            "there is no helper {id:?}"
        );
        Ok(dir)
    }

    fn reap(&mut self) {
        self.running
            .retain(|_, child| matches!(child.try_wait(), Ok(None)));
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        for child in self.running.values_mut() {
            drop(child.stdin.take());
        }
        for child in self.running.values_mut() {
            child.wait().ok();
        }
    }
}

/// A gila session that is still open, and its helpers, oldest first.
pub struct Session {
    pub repository: PathBuf,
    pub helpers: Vec<Report>,
}

/// The open sessions under `root` that have started a helper, oldest first. For
/// watching from another process. What can't be read, for example because it is
/// being deleted, is left out.
#[must_use]
pub fn sessions(root: &Path) -> Vec<Session> {
    let folders = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).collect::<Vec<_>>()
    };
    let mut sessions: Vec<Session> = folders(root)
        .iter()
        .filter(|session| is_locked(&session.join(SESSION_LOCK)))
        .filter_map(|session| {
            let mut helpers: Vec<(u32, Report, PathBuf)> = folders(session)
                .iter()
                .filter_map(|dir| watch(dir))
                .collect();
            helpers.sort_by_key(|(number, ..)| *number);
            let repository = helpers.first()?.2.clone();
            let helpers = helpers.into_iter().map(|(_, report, _)| report).collect();
            Some(Session {
                repository,
                helpers,
            })
        })
        .collect();
    sessions.sort_by_key(|session| {
        let first = &session.helpers[0];
        (first.status.started, first.worktree.clone())
    });
    sessions
}

/// One helper's number, report and repository, read from its folder.
fn watch(dir: &Path) -> Option<(u32, Report, PathBuf)> {
    let id = dir.file_name()?.to_str()?;
    let number = id.strip_prefix('h')?.parse().ok()?;
    let launch = read_launch(dir).ok()?;
    // Read the lock first: a helper that ends in between has written its status.
    let running = is_locked(&dir.join(RUN_LOCK));
    let mut status = read_status(dir).ok()?;
    if status.state == State::Running && !running && now() > status.started + STARTING {
        status.state = State::Stopped;
    }
    let report = Report {
        id: id.to_string(),
        title: launch.title,
        status,
        worktree: dir.join("tree"),
    };
    Some((number, report, launch.repository))
}

/// Whether a process holds the lock on `file`.
fn is_locked(file: &Path) -> bool {
    std::fs::File::open(file).is_ok_and(|file| {
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    })
}

/// Ask for the helper in `dir` to be stopped. Returns before it has ended.
///
/// # Errors
/// When the helper's folder can't be written.
pub fn request_stop(dir: &Path) -> Result<()> {
    std::fs::File::create(dir.join(STOP))?;
    Ok(())
}

/// The last `bytes` of what the helper in `dir` has printed.
///
/// # Errors
/// When its log can't be read.
pub fn output_of(dir: &Path, bytes: usize) -> Result<String> {
    let text = tail(&dir.join("output.log"), MAX_LOG_BYTES)?;
    let mut text = without_records(&text);
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Ok(text.split_off(start))
}

/// newt's grants file. Reading stays open, as it is for gila's own model. With
/// no hosts granted, newt also keeps the programs a helper runs off the network:
/// always on macOS, and on Linux where the kernel's Landlock covers it.
fn grants(tree: &Path, request: &Request) -> Result<serde_json::Value> {
    let write = if request.write.is_empty() {
        vec![tree.to_path_buf()]
    } else {
        request
            .write
            .iter()
            .map(|path| inside(tree, path))
            .collect::<Result<_>>()?
    };
    let only = |items: serde_json::Value| serde_json::json!({ "only": items });
    Ok(serde_json::json!({
        "fs_read": "all",
        "fs_write": only(serde_json::json!(write)),
        "exec": match &request.programs {
            Some(programs) => only(serde_json::json!(programs)),
            None => serde_json::json!("all"),
        },
        "net": only(serde_json::json!(request.hosts)),
        "max_calls": "unlimited",
        "valid_for_generation": "all",
    }))
}

fn inside(tree: &Path, path: &str) -> Result<PathBuf> {
    use std::path::Component;
    let relative = Path::new(path);
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "{path:?} must be a path inside the repository"
    );
    Ok(tree.join(relative))
}

/// Run one helper to its end: `gila helper-run <dir>`.
///
/// # Errors
/// When newt can't be started or the outcome can't be recorded.
pub fn supervise(dir: &Path) -> Result<()> {
    // Held until this process ends. A reader may hold it for a moment.
    let running = std::fs::File::create(dir.join(RUN_LOCK))?;
    running.lock()?;
    let mut status = read_status(dir)?;
    let outcome = run_newt(dir);
    status.ended = Some(now());
    match &outcome {
        Ok((state, code)) => {
            status.state = *state;
            status.exit_code = *code;
        }
        Err(error) => {
            status.state = State::Failed;
            std::fs::write(dir.join("output.log"), format!("{error:#}\n")).ok();
        }
    }
    write_status(dir, &status)?;
    outcome.map(|_| ())
}

fn run_newt(dir: &Path) -> Result<(State, Option<i32>)> {
    let launch = read_launch(dir)?;
    let log = std::fs::File::create(dir.join("output.log"))?;
    let mut command = Command::new(&launch.newt);
    if let Some(config) = &launch.config {
        command.arg("--config").arg(config);
    }
    command
        .args(["headless", "--require-fence", "--cwd"])
        .arg(dir.join("tree"))
        .arg("--instruction-file")
        .arg(dir.join("task.md"))
        .arg("--grants")
        .arg(dir.join("grants.json"))
        .arg("--events")
        .arg(dir.join("events.jsonl"))
        .current_dir(dir.join("tree"))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // gila runs unconfined. None of the settings that make it so may reach the
    // helper.
    for name in CHILD_STRIPPED_AUTHORITY_ENV {
        command.env_remove(name);
    }
    // A helper is newt, and signs its work as newt.
    for name in crate::brand::SETTINGS {
        command.env_remove(name);
    }
    if let Some(config_dir) = &launch.config_dir {
        command.env(newt_core::config::NEWT_CONFIG_DIR_ENV, config_dir);
    }

    let mut command = process_wrap::std::CommandWrap::from(command);
    #[cfg(unix)]
    command.wrap(process_wrap::std::ProcessGroup::leader());
    #[cfg(windows)]
    command.wrap(process_wrap::std::JobObject);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run {}", launch.newt.display()))?;

    let (closed, parent_closed) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).ok();
        drop(closed);
    });
    loop {
        if let Some(exit) = child.try_wait()? {
            // Programs the helper started may still be there.
            child.start_kill().ok();
            let state = if exit.success() {
                State::Finished
            } else {
                State::Failed
            };
            return Ok((state, exit.code()));
        }
        if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) =
            parent_closed.recv_timeout(Duration::from_millis(100))
        {
            break;
        }
        if dir.join(STOP).exists() {
            break;
        }
    }
    #[cfg(unix)]
    end_descendants(child.id());
    child.kill().ok();
    Ok((State::Stopped, None))
}

/// End everything `root` started, directly or not. newt runs programs in
/// process groups of their own and doesn't end them when it is stopped, so
/// ending its group isn't enough.
#[cfg(unix)]
fn end_descendants(root: u32) {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, Signal, System};

    let list = ProcessRefreshKind::nothing();
    let Ok(mut system) = System::new_with_specifics(RefreshKind::nothing().with_processes(list))
    else {
        return;
    };
    let mut tree = std::collections::BTreeSet::new();
    let mut found = vec![Pid::from_u32(root)];
    // A paused process can't start another, so this ends once a look around
    // finds nothing new.
    while !found.is_empty() {
        for process in found.iter().filter_map(|pid| system.process(*pid)) {
            process.kill_with(Signal::Stop);
        }
        tree.extend(found);
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, list);
        found = system
            .processes()
            .values()
            .filter(|process| {
                process
                    .parent()
                    .is_some_and(|parent| tree.contains(&parent))
            })
            .map(sysinfo::Process::pid)
            .filter(|pid| !tree.contains(pid))
            .collect();
    }
    tree.remove(&Pid::from_u32(root));
    for pid in tree {
        if let Some(process) = system.process(pid) {
            process.kill();
        }
    }
}

/// What a helper changed.
#[derive(Debug, Serialize)]
pub struct Changes {
    /// `git diff --stat` against the commit the helper started from.
    pub summary: String,
    /// The start of the diff. `patch` has all of it.
    pub diff: String,
    pub truncated: bool,
    /// Apply it with `git apply`.
    pub patch: PathBuf,
}

/// Compare a helper's files with the commit it started from.
///
/// Git reads the repository recorded before the helper ran, never the `.git` the
/// helper could have replaced. It uses an index of its own, and no hooks, file
/// system monitor, external diff or text conversion. A repository nested in the
/// worktree would bring its own configuration, so that is refused.
fn changes(dir: &Path) -> Result<Changes> {
    let launch = read_launch(dir)?;
    let tree = dir.join("tree");
    if let Some(nested) = nested_repository(&tree)? {
        bail!(
            "the helper left a Git repository at {}. Review {} by hand.",
            nested.display(),
            tree.display()
        );
    }
    let index = dir.join("review.index");
    std::fs::remove_file(&index).ok();
    let run = |args: &[&str]| -> Result<Vec<u8>> {
        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(&launch.git_dir)
            .arg("--work-tree")
            .arg(&tree)
            .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath="])
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .current_dir(&tree);
        output(command)
    };
    run(&["read-tree", &launch.base])?;
    run(&["add", "--all", "--", "."])?;
    let diff = |extra: &[&str]| {
        let mut args = vec![
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
        ];
        args.extend(extra);
        args.push(&launch.base);
        run(&args)
    };
    let summary = String::from_utf8_lossy(&diff(&["--stat"])?).into_owned();
    let text = diff(&["--binary"])?;
    let patch = dir.join("changes.patch");
    std::fs::write(&patch, &text)?;
    std::fs::remove_file(&index).ok();
    Ok(Changes {
        summary,
        truncated: text.len() > MAX_DIFF_BYTES,
        diff: String::from_utf8_lossy(&text[..text.len().min(MAX_DIFF_BYTES)]).into_owned(),
        patch,
    })
}

/// A `.git` anywhere but at the top of `tree`.
fn nested_repository(tree: &Path) -> Result<Option<PathBuf>> {
    let mut pending = vec![tree.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let is_git = entry.file_name().eq_ignore_ascii_case(".git");
            if is_git && dir != tree {
                return Ok(Some(entry.path()));
            }
            // `file_type` does not follow symbolic links.
            if !is_git && entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(None)
}

fn git<S: AsRef<OsStr>>(repository: &Path, args: &[S]) -> Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repository).args(args);
    Ok(String::from_utf8_lossy(&output(command)?)
        .trim_end()
        .to_string())
}

/// Run Git without the variables that point it at another repository.
fn output(mut command: Command) -> Result<Vec<u8>> {
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_PREFIX"] {
        command.env_remove(name);
    }
    let done = command
        .stdin(Stdio::null())
        .output()
        .context("failed to run git")?;
    ensure!(
        done.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&done.stderr).trim()
    );
    Ok(done.stdout)
}

fn create_private_dir_all(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("failed to create {}", dir.display()))
}

fn read_launch(dir: &Path) -> Result<Launch> {
    Ok(serde_json::from_slice(&std::fs::read(
        dir.join("launch.json"),
    )?)?)
}

fn read_status(dir: &Path) -> Result<Status> {
    Ok(serde_json::from_slice(&std::fs::read(
        dir.join("status.json"),
    )?)?)
}

/// Replaced in one step, so a reader never sees half a file.
fn write_status(dir: &Path, status: &Status) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, status)?;
    file.persist(dir.join("status.json"))?;
    Ok(())
}

/// `log` without the records newt prints as JSON lines after its answer. They
/// are in `events.jsonl` too, and would push the answer out of sight.
fn without_records(log: &str) -> String {
    log.split_inclusive('\n')
        .filter(|line| !matches!(serde_json::from_str(line), Ok(serde_json::Value::Object(_))))
        .collect()
}

fn tail(path: &Path, bytes: u64) -> Result<String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error.into()),
    };
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(bytes)))?;
    let mut text = Vec::new();
    file.take(bytes).read_to_end(&mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Seconds since 1970, as in [`Status`].
#[must_use]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
