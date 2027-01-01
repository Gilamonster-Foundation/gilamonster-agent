//! `gila hotseat` tells the operator how to turn on its read-only protection.
//! 0.5.0 printed a command that newt rejects, so protection stayed off (#119).
//! This types the printed command into a real session.
#![cfg(unix)]

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

const SIZE: PtySize = PtySize {
    rows: 50,
    cols: 200,
    pixel_width: 0,
    pixel_height: 0,
};

struct Session {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    keys: Box<dyn Write + Send>,
    screen: Arc<Mutex<vt100::Parser>>,
    _pty: Box<dyn portable_pty::MasterPty + Send>,
}

impl Session {
    /// Wait until the screen shows `text`, below the last `after` if given.
    fn wait_for(&self, text: &str, after: &str) {
        // Rows wrap at the edge of the screen, so compare without spaces.
        let squeeze = |text: &str| text.split_whitespace().collect::<String>();
        let start = Instant::now();
        loop {
            let screen = self.screen.lock().unwrap().screen().contents();
            let squeezed = squeeze(&screen);
            let below = squeezed.rsplit_once(&squeeze(after));
            let part = match after {
                "" => Some(squeezed.as_str()),
                _ => below.map(|(_, below)| below),
            };
            if part.is_some_and(|part| part.contains(&squeeze(text))) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "waited for {text:?} below {after:?}:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hotseat(home: &std::path::Path) -> Session {
    let pty = native_pty_system().openpty(SIZE).unwrap();
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_gila"));
    command.args(["hotseat", "--skill", "triage"]);
    command.cwd(home);
    command.env_clear();
    command.env("HOME", home);
    command.env("PATH", "/usr/bin:/bin");
    command.env("TERM", "xterm-256color");
    // Where gila finds Python when it isn't in a system folder, as in CI.
    if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", path);
    }
    let child = pty.slave.spawn_command(command).unwrap();
    let screen = Arc::new(Mutex::new(vt100::Parser::new(SIZE.rows, SIZE.cols, 0)));
    let (mut output, shown) = (pty.master.try_clone_reader().unwrap(), screen.clone());
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(read @ 1..) = output.read(&mut bytes) {
            shown.lock().unwrap().process(&bytes[..read]);
        }
    });
    Session {
        child,
        keys: pty.master.take_writer().unwrap(),
        screen,
        _pty: pty.master,
    }
}

fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let skill = home.path().join(".newt/skills/triage");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: triage\ndescription: On-call triage\n---\nRead first.\n",
    )
    .unwrap();
    // Nothing is sent to the model, so nothing needs to answer here.
    std::fs::write(
        home.path().join(".newt/config.toml"),
        "default_backend = 'none'\n[[backends]]\nname = 'none'\n\
         endpoint = 'http://127.0.0.1:9'\nmodel = 'none'\nkind = 'openai'\n",
    )
    .unwrap();
    home
}

/// Without newt's `live-spill` feature the wheel went to the terminal, whose
/// scrollback showed the pinned header in the middle of older output.
#[test]
fn the_session_takes_the_mouse_wheel() {
    let home = home();
    let session = hotseat(home.path());
    session.wait_for("INSERT", "");
    let start = Instant::now();
    while session
        .screen
        .lock()
        .unwrap()
        .screen()
        .mouse_protocol_mode()
        == vt100::MouseProtocolMode::None
    {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the terminal still has the mouse"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_command_gila_prints_turns_protection_on() {
    let home = home();
    let notice = gilamonster_agent::hotseat::hotseat_notice("triage");
    let (_, command) = notice.split_once("`/").expect("the notice has a command");
    let command = format!("/{}", command.split_once('`').unwrap().0);

    let mut session = hotseat(home.path());
    session.wait_for("INSERT", "");
    session.keys.write_all(command.as_bytes()).unwrap();
    // The prompt's own mark tells it from the same words in the notice.
    session.wait_for(&format!("❯ {command}"), "");
    session.keys.write_all(b"\r").unwrap();
    // The notice has these words too. Newt's answer is below the command.
    session.wait_for("permission posture: hotseat", &command);
}
