//! Runs Python that builds a [`Display`], in Pydantic's Monty (#111).
//!
//! Each script gets a new `monty` process with time and memory limits. Monty
//! offers a script no files, commands, network or environment unless the host
//! adds them, and gila adds none: a script sees only the readings handed to it.
//! A script that crashes Monty ends that process and nothing else.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use super::data::{Host, Metric};
use super::Display;

/// The functions a script can use.
const PRELUDE: &str = include_str!("prelude.py");
/// The guide a model gets before writing a script.
pub const GUIDE: &str = include_str!("guide.md");
/// How to get Monty.
pub const INSTALL_HELP: &str = "Displays written in Python need the `monty` program, version 1.7. \
Install it with `pip install pydantic-monty-runtime==1.7.0`, or set GILA_MONTY to its path.";
/// Starts the line that carries the result.
const RESULT: &str = "gila-display-result:";
const MAX_SCRIPT: usize = 64 * 1024;
/// The most a script may print, its display included.
const MAX_OUTPUT: u64 = 512 * 1024;
/// How much printed text and how much of an error the model sees.
const MAX_SHOWN: usize = 4000;

/// What a script may use. The defaults are far more than a display needs.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub running: Duration,
    pub memory: &'static str,
    /// Time on the clock, which also bounds what Monty doesn't count.
    pub elapsed: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            running: Duration::from_secs(2),
            memory: "64MB",
            elapsed: Duration::from_secs(5),
        }
    }
}

/// A display a script built.
#[derive(Debug)]
pub struct Built {
    pub display: Display,
    /// The display as JSON, in the file format.
    pub json: String,
    /// What the script printed.
    pub printed: String,
}

/// The `monty` to use: `GILA_MONTY`, the one shipped beside gila, or the first
/// on `PATH`.
///
/// # Errors
/// When there is none.
pub fn find_monty() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("GILA_MONTY").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let name = format!("monty{}", std::env::consts::EXE_SUFFIX);
    let beside = std::env::current_exe()
        .ok()
        .and_then(|gila| gila.canonicalize().ok())
        .and_then(|gila| Some(gila.parent()?.join("tools").join(&name)));
    let on_path = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name));
    beside
        .into_iter()
        .chain(on_path)
        .find(|path| path.is_file())
        .context(INSTALL_HELP)
}

/// Run `script` and check the display it builds.
///
/// # Errors
/// With a message for whoever wrote the script, in terms of its own lines.
pub fn run(monty: &Path, script: &str, hosts: &[Host], limits: Limits) -> Result<Built> {
    ensure!(
        script.len() <= MAX_SCRIPT,
        "a script can be at most {MAX_SCRIPT} bytes"
    );
    let program = format!(
        "{PRELUDE}hosts = json.loads({})\n{script}\nprint({RESULT:?} + json.dumps(_display))\n",
        python_string(&readings(hosts).to_string())
    );
    let first_line = PRELUDE.lines().count() + 1;

    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(program.as_bytes())?;
    file.flush()?;
    let (output, errors, finished) = execute(monty, file.path(), limits)?;
    let errors = own_lines(&errors, first_line);
    if !finished {
        bail!("the script was stopped: {}", end(&errors));
    }
    let Some((printed, result)) = output.rsplit_once(RESULT) else {
        bail!("the script failed: {}", end(&errors));
    };
    let json = result.lines().next().unwrap_or_default().to_string();
    ensure!(
        json != "{}",
        "the script didn't call dashboard(title, ...), so there is nothing to show"
    );
    let display = Display::parse(&json).context("the script built a display that isn't valid")?;
    Ok(Built {
        display,
        json,
        printed: end(printed).to_string(),
    })
}

/// What a script sees: each host's name, latest readings and core count.
fn readings(hosts: &[Host]) -> Value {
    hosts
        .iter()
        .map(|host| {
            let values: serde_json::Map<String, Value> = Metric::ALL
                .iter()
                .filter_map(|metric| Some((metric.name().into(), json!(host.value(*metric)?))))
                .collect();
            json!({"name": host.name, "readings": values, "cores": host.cores().count()})
        })
        .collect()
}

/// `text` as a Python string literal. JSON's escapes mean the same in Python,
/// except for characters JSON writes as two escapes, so those stay as they are.
fn python_string(text: &str) -> String {
    Value::from(text).to_string()
}

/// Run Monty on `program`: its output, its errors, and whether it ended within
/// the limits on output and elapsed time.
fn execute(monty: &Path, program: &Path, limits: Limits) -> Result<(String, String, bool)> {
    let mut command = Command::new(monty);
    command.env_clear();
    // Windows programs can need this one to load system libraries.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let mut child = command
        .args([
            "--max-memory",
            limits.memory,
            "--max-total-sleep",
            "0",
            "--max-feed-duration",
        ])
        .arg(limits.running.as_secs_f64().to_string())
        .arg(program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run {}", monty.display()))?;

    // Reading stops at the limit and closes the pipe, which ends a script that
    // keeps printing.
    fn read(pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<(String, bool)> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).ok();
            let whole = bytes.len() as u64 <= MAX_OUTPUT;
            (String::from_utf8_lossy(&bytes).into_owned(), whole)
        })
    }
    let output = read(child.stdout.take().context("no output pipe")?);
    let errors = read(child.stderr.take().context("no error pipe")?);

    let started = Instant::now();
    let in_time = loop {
        if child.try_wait()?.is_some() {
            break true;
        }
        if started.elapsed() > limits.elapsed {
            child.kill().ok();
            child.wait()?;
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let (output, whole) = output.join().unwrap_or_default();
    let (mut errors, _) = errors.join().unwrap_or_default();
    if !in_time {
        errors = format!("it ran longer than {:?}", limits.elapsed);
    } else if !whole {
        errors = format!("it printed more than {MAX_OUTPUT} bytes");
    }
    Ok((output, errors, in_time && whole))
}

/// Rewrite Python's `line 90` to count from the script's first line.
fn own_lines(errors: &str, before: usize) -> String {
    let mut parts = errors.split("line ");
    let mut text = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let digits = part.chars().take_while(char::is_ascii_digit).count();
        text.push_str("line ");
        match part[..digits].parse::<usize>() {
            Ok(line) if line > before => {
                text.push_str(&(line - before).to_string());
                text.push_str(&part[digits..]);
            }
            _ => text.push_str(part),
        }
    }
    text
}

/// The end of `text`, where Python puts the error itself.
fn end(text: &str) -> &str {
    let text = text.trim();
    let mut start = text.len().saturating_sub(MAX_SHOWN);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::super::data::replay;
    use super::super::{render, SUMMARY};
    use super::*;

    /// These tests need the real Monty. CI installs it and sets
    /// `GILA_REQUIRE_MONTY`, so they can't be skipped there unnoticed.
    fn build(script: &str) -> Option<Result<Built>> {
        let monty = match find_monty() {
            Ok(monty) => monty,
            Err(error) => {
                assert!(
                    std::env::var_os("GILA_REQUIRE_MONTY").is_none(),
                    "{error:#}"
                );
                eprintln!("skipped: {error:#}");
                return None;
            }
        };
        Some(run(&monty, script, &replay(), Limits::default()))
    }

    #[test]
    fn line_numbers_count_from_the_script() {
        assert_eq!(
            own_lines("line 12, in f\n  line 3\nno line here, line 11", 10),
            "line 2, in f\n  line 3\nno line here, line 1"
        );
    }

    #[test]
    fn a_script_builds_a_display_from_the_readings() {
        let script = r#"
print("looking at", len(hosts), "hosts")
busy = sorted(hosts, key=lambda h: h["readings"]["cpu.percent"], reverse=True)[:2]
dashboard("Busiest", *[
    host(h["name"], box("{host} {cpu.percent}", columns(graph("cpu.percent"), cores())))
    for h in busy
])
"#;
        let Some(built) = build(script) else { return };
        let built = built.unwrap();
        assert_eq!(built.printed, "looking at 5 hosts");
        let text = render::to_text(&built.display, &replay(), 0, 80, 12);
        assert!(text.contains("┌ desk 16% "), "{text}");
        assert!(text.contains("┌ build 11% "), "{text}");
    }

    #[test]
    fn a_script_can_rebuild_the_summary() {
        let Some(built) = build(include_str!("summary.py")) else {
            return;
        };
        assert_eq!(built.unwrap().display, Display::parse(SUMMARY).unwrap());
    }

    #[test]
    fn a_script_that_goes_wrong_gets_a_useful_error() {
        for (script, expected) in [
            ("while True: pass", "time limit exceeded"),
            (
                "x = []\nwhile True: x.append('a' * 1000000 + str(len(x)))",
                "memory limit exceeded",
            ),
            ("import time\ntime.sleep(60)", "sleep"),
            ("while True: print('x' * 1000)", "printed more than"),
            ("def f(): return f()\nf()", "recursion"),
            ("x = 1\n\nprint(nothing)", "line 3"),
            ("x = (", "the script failed"),
            ("x = 1", "didn't call dashboard"),
            (
                "dashboard('t', each_host(3, rows(text('a'), graph('cpu.pct'))))",
                "show.each_host.show.rows[1].graph.data: unknown variant `cpu.pct`",
            ),
            ("dashboard('t', graph('cpu.percent'))", "needs a host"),
            ("open('/etc/hosts')", "the script failed"),
            ("import os\nos.environ", "the script failed"),
            ("import subprocess", "No module named"),
            ("import socket", "No module named"),
        ] {
            let Some(result) = build(script) else { return };
            let error = format!("{:#}", result.expect_err(script));
            assert!(error.contains(expected), "{script}: {error}");
        }
    }

    /// A worker that dies says nothing useful itself.
    #[cfg(unix)]
    #[test]
    fn a_crash_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let run_as = |name: &str, body: &str, limits| {
            let monty = dir.path().join(name);
            // Another process writes the program. If this one did, a test that
            // starts a program meanwhile could keep the file open for writing,
            // and Linux won't run such a file.
            let written = Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"printf '#!/bin/sh\n%s\n' "$1" >"$0" && chmod 755 "$0""#,
                ])
                .arg(&monty)
                .arg(body)
                .status()
                .unwrap();
            assert!(written.success());
            format!("{:#}", run(&monty, "", &[], limits).unwrap_err())
        };
        let error = run_as("crashes", "kill -SEGV $$", Limits::default());
        assert!(error.contains("the script failed"), "{error}");
        let limits = Limits {
            elapsed: Duration::from_millis(300),
            ..Limits::default()
        };
        let error = run_as("hangs", "exec sleep 30", limits);
        assert!(error.contains("longer than 300ms"), "{error}");
    }
}
