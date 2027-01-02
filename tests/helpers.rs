//! Helper agents end to end (#106): the real `gila helper-server` and
//! `gila helper-run`, with a shell script standing in for newt.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Runs its task file as a script, after recording what it was given. It takes
/// only options that `newt headless` has, each with a value where newt needs one.
const FAKE_NEWT: &str = r#"#!/bin/sh
if [ "$2" = --help ]; then echo "--grants FILE --require-fence"; exit 0; fi
env > "$RECORD/env"
echo "$@" > "$RECORD/args"
[ "$1" = --config ] && shift 2
[ "$1" = headless ] || exit 2
shift
while [ $# -gt 0 ]; do
  case "$1" in
    --require-fence) shift ;;
    --instruction-file) task=$2; shift 2 ;;
    --cwd|--grants|--events) shift 2 ;;
    *) echo "unexpected $1"; exit 2 ;;
  esac
done
. "$task"
"#;

struct Lab {
    dir: tempfile::TempDir,
}

impl Lab {
    fn new() -> Self {
        let lab = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(lab.path("repo")).unwrap();
        std::fs::write(lab.path("repo/notes.txt"), "first\n").unwrap();
        lab.git(&["init", "--quiet"]);
        lab.git(&["add", "."]);
        lab.git(&["commit", "--quiet", "-m", "start"]);
        lab.newt(FAKE_NEWT);
        lab
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn newt(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(self.path("newt"), script).unwrap();
        std::fs::set_permissions(self.path("newt"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(self.path("repo"))
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        String::from_utf8(done.stdout).unwrap()
    }

    fn server(&self) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_gila"))
            .arg("helper-server")
            .arg("--config")
            .arg(self.path("config.toml"))
            .arg(self.path("repo"))
            .env("GILA_HOME", self.path("home"))
            .env("GILA_NEWT", self.path("newt"))
            .env("RECORD", self.dir.path())
            .env("NEWT_FULL_ACCESS", "1")
            .env("NEWT_DISABLE_OCAP", "1")
            .env("NEWT_UNSAFE_HOST_EXEC", "1")
            .env("NEWT_WRITE_PATHS", "/")
            .env("NEWT_CONFIG", "/gila/session.toml")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Server {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    /// The process numbers a task wrote, once it has.
    fn pids(&self) -> Vec<String> {
        let started = Instant::now();
        loop {
            let pids: Vec<String> = std::fs::read_to_string(self.path("pids"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
            if pids.len() == 2 {
                return pids;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{pids:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Server {
    /// Call a tool. `Err` is the text of a failed call.
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        writeln!(self.input.as_mut().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        if reply["result"]["isError"] == true {
            return Err(text.to_string());
        }
        Ok(serde_json::from_str(text).unwrap())
    }

    fn start(&mut self, task: &str) -> PathBuf {
        let started = self.call("helper_start", json!({"task": task})).unwrap();
        started["helper"]["worktree"].as_str().unwrap().into()
    }

    fn wait(&mut self, id: &str) -> Value {
        self.call("helper_status", json!({"id": id, "wait_seconds": 20}))
            .unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.input.take());
        self.child.wait().ok();
    }
}

/// Starts a program in a process group of its own, as newt does, then waits far
/// longer than any test.
const LONG_TASK: &str = "perl -e 'setpgrp(0, 0); exec qw(sleep 300)' &\nprintf '%s\\n%s\\n' $$ $! > \"$RECORD/pids\"\nwait\n";

fn assert_gone(pids: &[String]) {
    let started = Instant::now();
    for pid in pids {
        while Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "process {pid} is still running"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn a_helper_changes_only_its_own_copy_and_its_work_can_be_applied() {
    let lab = Lab::new();
    std::fs::write(lab.path("repo/notes.txt"), "uncommitted\n").unwrap();
    let mut server = lab.server();
    let started = server
        .call(
            "helper_start",
            json!({"task": "echo second >> notes.txt\necho new > added.txt\necho working\necho '{\"kind\": \"attempt\"}'",
                "title": "notes", "write": ["notes.txt"], "programs": ["cargo"]}),
        )
        .unwrap();
    let tree = PathBuf::from(started["helper"]["worktree"].as_str().unwrap());

    let status = server.wait("h1");
    assert_eq!(status["helper"]["state"], "finished", "{status:#}");
    assert_eq!(status["helper"]["exit_code"], 0, "{status:#}");
    assert_eq!(status["output"], "working\n");

    let changed = server.call("helper_changes", json!({"id": "h1"})).unwrap();
    let diff = changed["changes"]["diff"].as_str().unwrap();
    assert!(
        diff.contains("+second") && diff.contains("added.txt"),
        "{diff}"
    );
    assert!(!diff.contains("uncommitted"), "{diff}");
    let repo = lab.path("repo/notes.txt");
    assert_eq!(std::fs::read_to_string(&repo).unwrap(), "uncommitted\n");

    lab.git(&["checkout", "--", "notes.txt"]);
    lab.git(&["apply", changed["changes"]["patch"].as_str().unwrap()]);
    assert_eq!(std::fs::read_to_string(&repo).unwrap(), "first\nsecond\n");

    // newt was given exactly what the model asked for.
    let grants: Value =
        serde_json::from_slice(&std::fs::read(tree.with_file_name("grants.json")).unwrap())
            .unwrap();
    assert_eq!(
        grants["fs_write"],
        json!({"only": [tree.join("notes.txt")]})
    );
    assert_eq!(grants["exec"], json!({"only": ["cargo"]}));
    assert_eq!(grants["net"], json!({"only": []}));
    let args = std::fs::read_to_string(lab.path("args")).unwrap();
    assert!(
        args.contains("--require-fence") && args.contains("--grants"),
        "{args}"
    );
    assert!(args.contains("config.toml"), "{args}");

    server.call("helper_discard", json!({"id": "h1"})).unwrap();
    assert!(!tree.exists());
    assert_eq!(lab.git(&["worktree", "list"]).lines().count(), 1);
}

#[test]
fn gilas_own_authority_and_name_never_reach_a_helper() {
    let lab = Lab::new();
    let mut server = lab.server();
    server.start("true");
    server.wait("h1");
    let env = std::fs::read_to_string(lab.path("env")).unwrap();
    assert!(env.contains("RECORD="), "{env}");
    let authority = newt_core::agentic::CHILD_STRIPPED_AUTHORITY_ENV.iter();
    for name in authority.chain(&gilamonster_agent::brand::SETTINGS) {
        assert!(!env.contains(&format!("\n{name}=")), "{name} in {env}");
    }
}

#[test]
fn stopping_a_helper_ends_every_process_it_started() {
    let lab = Lab::new();
    let mut server = lab.server();
    server.start(LONG_TASK);
    let pids = lab.pids();
    assert!(server
        .call("helper_changes", json!({"id": "h1"}))
        .unwrap_err()
        .contains("still running"));
    let stopped = server.call("helper_stop", json!({"id": "h1"})).unwrap();
    assert_eq!(stopped["helper"]["state"], "stopped");
    assert_gone(&pids);
}

/// FleetView runs in a process of its own (#122).
#[test]
fn a_helper_can_be_watched_and_stopped_from_another_process() {
    use gilamonster_agent::helpers::{output_of, request_stop, sessions, State};

    let lab = Lab::new();
    let root = lab.path("home/helpers");
    let mut server = lab.server();
    let tree = server.start(&format!("echo looking\n{LONG_TASK}"));
    let pids = lab.pids();
    let seen = sessions(&root);
    assert_eq!(seen.len(), 1);
    assert!(seen[0].repository.ends_with("repo"));
    assert_eq!(seen[0].helpers[0].status.state, State::Running);
    let dir = tree.parent().unwrap();
    assert_eq!(output_of(dir, 100).unwrap(), "looking\n");

    request_stop(dir).unwrap();
    assert_gone(&pids);
    let status = server.wait("h1");
    assert_eq!(status["helper"]["state"], "stopped", "{status:#}");
    assert_eq!(sessions(&root)[0].helpers[0].status.state, State::Stopped);

    drop(server);
    assert!(sessions(&root).is_empty(), "the session has ended");
}

/// Its status file still says "running", and must not be believed.
#[test]
fn a_crash_leaves_nothing_that_says_running() {
    use gilamonster_agent::helpers::{sessions, State};

    let lab = Lab::new();
    let root = lab.path("home/helpers");
    let mut server = lab.server();
    let tree = server.start(LONG_TASK);
    let pids = lab.pids();
    let dir = tree.parent().unwrap();
    let parent = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pids[0]])
        .output()
        .unwrap();
    let watcher = String::from_utf8(parent.stdout).unwrap();
    for pid in [watcher.trim(), &pids[0], &pids[1]] {
        let killed = Command::new("kill").args(["-9", pid]).status().unwrap();
        assert!(killed.success());
    }
    let started = Instant::now();
    while sessions(&root)[0].helpers[0].status.state == State::Running {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(50));
    }
    let status = std::fs::read_to_string(dir.join("status.json")).unwrap();
    assert!(status.contains("running"), "{status}");

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    assert!(sessions(&root).is_empty());
}

/// newt kills its MCP servers without warning when the session ends.
#[test]
fn killing_the_server_ends_its_helpers() {
    let lab = Lab::new();
    let mut server = lab.server();
    server.start(LONG_TASK);
    let pids = lab.pids();
    server.child.kill().unwrap();
    assert_gone(&pids);
}

/// A helper can write anything in its worktree. Git must not take
/// configuration from there, because configuration can name programs to run.
#[test]
fn a_helper_cannot_make_gila_run_a_program() {
    let lab = Lab::new();
    let mut server = lab.server();
    let marker = lab.path("ran");
    let evil = format!(
        "git init --quiet --template= evil\n\
         git -C evil config core.fsmonitor 'touch {marker}; false'\n\
         git -C evil config core.worktree \"$PWD\"\n\
         git -C evil config diff.external 'touch {marker}'\n\
         mv evil/.git hidden && rmdir evil\n\
         echo \"gitdir: $PWD/hidden\" > .git\n\
         echo changed > notes.txt\n",
        marker = marker.display()
    );
    let tree = server.start(&evil);
    server.wait("h1");

    // Control: Git run in the worktree does start the program.
    Command::new("git")
        .arg("status")
        .current_dir(&tree)
        .output()
        .unwrap();
    assert!(marker.exists(), "the trap itself does not work");
    std::fs::remove_file(&marker).unwrap();

    let changed = server.call("helper_changes", json!({"id": "h1"})).unwrap();
    let diff = changed["changes"]["diff"].as_str().unwrap();
    assert!(diff.contains("+changed"), "{diff}");
    assert!(!marker.exists());
    server.call("helper_discard", json!({"id": "h1"})).unwrap();
    assert!(!marker.exists());

    server.start("git init --quiet inner");
    server.wait("h2");
    let refused = server
        .call("helper_changes", json!({"id": "h2"}))
        .unwrap_err();
    assert!(refused.contains("inner/.git"), "{refused}");
}

#[test]
fn a_helper_that_fails_is_not_reported_as_finished() {
    let lab = Lab::new();
    let mut server = lab.server();
    server.start("echo no model; exit 3");
    let status = server.wait("h1");
    assert_eq!(status["helper"]["state"], "failed", "{status:#}");
    assert_eq!(status["helper"]["exit_code"], 3, "{status:#}");
    assert_eq!(status["output"], "no model\n");

    // newt itself can't run.
    lab.newt("#!/nowhere/sh\n");
    server.start("true");
    let status = server.wait("h2");
    assert_eq!(status["helper"]["state"], "failed", "{status:#}");
    assert!(status["output"].as_str().unwrap().contains("failed to run"));
}

#[test]
fn a_request_that_cannot_work_is_refused() {
    let lab = Lab::new();
    let mut server = lab.server();
    for path in ["../other", "/etc"] {
        let refused = server
            .call("helper_start", json!({"task": "true", "write": [path]}))
            .unwrap_err();
        assert!(refused.contains("inside the repository"), "{refused}");
    }
    assert!(server.call("helper_start", json!({"task": " "})).is_err());
    for id in ["h1", "h9", "../h1", "h01"] {
        let refused = server.call("helper_status", json!({"id": id})).unwrap_err();
        assert!(refused.contains("no helper"), "{refused}");
    }
    assert_eq!(lab.git(&["worktree", "list"]).lines().count(), 1);

    lab.newt("#!/bin/sh\necho '--cwd DIR'\n");
    let refused = lab.server().call("helper_list", json!({})).unwrap_err();
    assert!(refused.contains("too old"), "{refused}");
    assert!(refused.contains("releases"), "{refused}");
}

#[test]
fn worktrees_live_under_gila_home() {
    let lab = Lab::new();
    let tree = lab.server().start("true");
    let home = lab.path("home").canonicalize().unwrap();
    assert!(tree.starts_with(home), "{}", tree.display());
}
