//! Dictation and spoken replies in gila's chat panes (#113).
//!
//! The audio work is done by `gila voice listen` and `gila voice say`, started
//! as child processes. Ending one closes the microphone or the speaker for
//! certain, and a fault in the audio libraries can't take the cockpit along.
//!
//! The microphone opens only when the operator asks. What was heard becomes a
//! draft they can edit, and only Enter sends it. Spoken replies start off.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use crossterm::event::KeyCode;
use newt_core::MemMessage;

/// What `gila voice listen` prints once the microphone is about to open.
pub const LISTENING: &str = "Listening...";

const NO_SPEECH: &str = "This gila was built without speech. See \"Speech\" in the README.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doing {
    Listening,
    Speaking,
}

/// Makes the command for `gila voice` with this argument.
type Start = Box<dyn Fn(&str) -> Command>;

/// A running `gila voice` command.
struct Job {
    doing: Doing,
    child: Child,
    /// Set when it says that it is listening.
    open: Arc<AtomicBool>,
    said: JoinHandle<String>,
    complaint: JoinHandle<String>,
}

/// The speech of one chat pane.
pub struct Speech {
    /// `None` in a build without speech.
    command: Option<Start>,
    job: Option<Job>,
    replies: bool,
    note: Option<String>,
}

impl Default for Speech {
    /// Speech through this same program.
    fn default() -> Self {
        let program = std::env::current_exe().ok();
        let start = |program| -> Start {
            Box::new(move |verb| {
                let mut command = Command::new(&program);
                command.args(["voice", verb]);
                command
            })
        };
        Self::new(program.filter(|_| cfg!(feature = "voice")).map(start))
    }
}

impl Speech {
    fn new(command: Option<Start>) -> Self {
        Self {
            command,
            job: None,
            replies: false,
            note: None,
        }
    }

    /// Take one key: F8 dictates, F10 turns spoken replies on or off, and Esc
    /// interrupts. Returns whether it was one of those.
    pub fn key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::F(8) => self.listen(),
            KeyCode::F(10) => self.toggle_replies(),
            KeyCode::Esc => {
                self.stop();
                self.note = None;
            }
            _ => return false,
        }
        true
    }

    /// Open the microphone, or stop listening.
    fn listen(&mut self) {
        if self.stop() != Some(Doing::Listening) {
            self.start(Doing::Listening, None);
        }
    }

    fn toggle_replies(&mut self) {
        if self.command.is_none() {
            self.note = Some(NO_SPEECH.to_string());
            return;
        }
        self.replies = !self.replies;
        self.note = Some(match self.replies {
            true => "Replies are spoken. Esc interrupts, F10 turns it off.".to_string(),
            false => "Replies are no longer spoken.".to_string(),
        });
        if !self.replies {
            self.hush();
        }
    }

    /// Stop speaking, as when the operator sends the next message.
    pub fn hush(&mut self) {
        if matches!(&self.job, Some(job) if job.doing == Doing::Speaking) {
            self.stop();
        }
    }

    /// Say the reply that ends `transcript`, if the operator wants that. It
    /// never talks over their dictation.
    pub fn reply(&mut self, transcript: &[MemMessage]) {
        let Some(reply) = transcript
            .last()
            .filter(|message| message.role == newt_core::Role::Assistant)
        else {
            return;
        };
        let text = speakable(&reply.content);
        if self.replies && self.job.is_none() && !text.is_empty() {
            self.start(Doing::Speaking, Some(text));
        }
    }

    /// Look once, without waiting, whether something ended. Returns what was
    /// heard.
    pub fn poll(&mut self) -> Option<String> {
        let status = self.job.as_mut()?.child.try_wait();
        if let Ok(None) = status {
            return None;
        }
        let job = self.job.take()?;
        let said = job.said.join().unwrap_or_default();
        let complaint = job.complaint.join().unwrap_or_default();
        self.note = None;
        if !status.is_ok_and(|status| status.is_some_and(|status| status.success())) {
            let why = complaint.trim();
            self.note = Some(match why {
                "" => "Speech stopped without saying why.".to_string(),
                why => why.to_string(),
            });
            return None;
        }
        if job.doing == Doing::Speaking {
            return None;
        }
        let heard = said.split_whitespace().collect::<Vec<_>>().join(" ");
        if heard.is_empty() {
            self.note = Some("Nothing was heard.".to_string());
            return None;
        }
        Some(heard)
    }

    /// What to show the operator, with Monty's face while audio is in use.
    #[must_use]
    pub fn status(&self) -> Option<String> {
        let Some(job) = &self.job else {
            return self.note.clone();
        };
        Some(match (job.doing, job.open.load(Ordering::Relaxed)) {
            (Doing::Listening, true) => "( •o• ) Listening. F8 or Esc cancels.".to_string(),
            (Doing::Listening, false) => "( -ᴗ- ) Getting ready to listen…".to_string(),
            (Doing::Speaking, _) => "( •ᗜ• )♪ Speaking. Esc interrupts.".to_string(),
        })
    }

    fn start(&mut self, doing: Doing, text: Option<String>) {
        let Some(command) = &self.command else {
            self.note = Some(NO_SPEECH.to_string());
            return;
        };
        let verb = match doing {
            Doing::Listening => "listen",
            Doing::Speaking => "say",
        };
        let child = command(verb)
            .stdin(match text {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                self.note = Some(format!("couldn't start speech: {error}"));
                return;
            }
        };
        if let (Some(text), Some(mut input)) = (text, child.stdin.take()) {
            // On a thread: the child may read it only after loading its model.
            std::thread::spawn(move || input.write_all(text.as_bytes()));
        }
        let open = Arc::new(AtomicBool::new(false));
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let said = std::thread::spawn(move || {
            let mut said = Vec::new();
            let _ = stdout.map(|mut out| out.read_to_end(&mut said));
            String::from_utf8_lossy(&said).into_owned()
        });
        let opened = open.clone();
        let complaint = std::thread::spawn(move || {
            let mut complaint = String::new();
            let Some(stderr) = stderr else {
                return complaint;
            };
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                if line.trim() == LISTENING {
                    opened.store(true, Ordering::Relaxed);
                } else if let Some(reason) = line.strip_prefix("Error: ") {
                    // The audio libraries log here too. Keep what gila says.
                    complaint = reason.to_string();
                } else if line.trim() == "Caused by:" {
                    complaint.push(':');
                } else if !complaint.is_empty() && !line.trim().is_empty() {
                    complaint.push(' ');
                    complaint.push_str(line.trim());
                }
            }
            complaint
        });
        self.note = None;
        self.job = Some(Job {
            doing,
            child,
            open,
            said,
            complaint,
        });
    }

    fn stop(&mut self) -> Option<Doing> {
        let mut job = self.job.take()?;
        let _ = job.child.kill();
        let _ = job.child.wait();
        Some(job.doing)
    }
}

impl Drop for Speech {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Add what was heard to a draft.
pub fn dictate(draft: &mut String, heard: &str) {
    if !draft.is_empty() && !draft.ends_with(char::is_whitespace) {
        draft.push(' ');
    }
    draft.push_str(heard);
}

/// A reply without what makes no sense aloud: code blocks, link targets and
/// Markdown's marks.
fn speakable(markdown: &str) -> String {
    let mut spoken = Vec::new();
    let mut code = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            code = !code;
            continue;
        }
        if code {
            continue;
        }
        let mut text = line
            .trim()
            .trim_start_matches(['#', '>', '-', '*', '+', ' '])
            .replace(['`', '*'], "");
        while let Some(middle) = text.find("](") {
            let Some(end) = text[middle..].find(')') else {
                break;
            };
            text.replace_range(middle..=middle + end, "");
            if let Some(start) = text[..middle].rfind('[') {
                text.remove(start);
            }
        }
        if !text.is_empty() {
            spoken.push(text);
        }
    }
    spoken.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    /// Speech where each `gila voice` command is a shell script instead.
    #[cfg(unix)]
    fn scripted(listen: &str, say: &str) -> Speech {
        let (listen, say) = (listen.to_string(), say.to_string());
        Speech::new(Some(Box::new(move |verb| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", if verb == "say" { &say } else { &listen }]);
            command
        })))
    }

    #[cfg(unix)]
    fn finish(speech: &mut Speech) -> Option<String> {
        let start = Instant::now();
        loop {
            let heard = speech.poll();
            if speech.job.is_none() {
                return heard;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn until(speech: &Speech, text: &str) {
        let start = Instant::now();
        while !speech.status().is_some_and(|status| status.contains(text)) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "waited for {text}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn reply(text: &str) -> Vec<MemMessage> {
        vec![MemMessage::user("q"), MemMessage::assistant(text)]
    }

    #[cfg(unix)]
    #[test]
    fn dictation_becomes_a_draft_and_the_microphone_state_is_shown() {
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let mut speech = scripted(
            &format!(
                "echo noise >&2; echo Listening... >&2; until [ -e {} ]; do sleep 0.05; done; echo ' fix the  build '",
                go.display()
            ),
            "",
        );
        assert!(speech.key(KeyCode::F(8)));
        until(&speech, "Listening. F8");
        std::fs::write(&go, "").unwrap();
        let heard = finish(&mut speech).unwrap();
        let mut draft = "Please".to_string();
        dictate(&mut draft, &heard);
        assert_eq!(draft, "Please fix the build");
        assert_eq!(speech.status(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_second_press_or_escape_ends_the_process() {
        for key in [KeyCode::F(8), KeyCode::Esc] {
            let mut speech = scripted("echo Listening... >&2; exec sleep 60", "");
            speech.key(KeyCode::F(8));
            until(&speech, "Listening. F8");
            let id = speech.job.as_ref().unwrap().child.id().to_string();
            speech.key(key);
            assert!(speech.job.is_none());
            let alive = Command::new("/bin/kill").args(["-0", &id]).output();
            assert!(!alive.unwrap().status.success(), "{key:?} left it running");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_or_silence_is_explained_and_leaves_no_draft() {
        let mut speech = scripted(
            "printf 'log\\nError: loading\\n\\nCaused by:\\n    no model\\n' >&2; exit 1",
            "",
        );
        speech.key(KeyCode::F(8));
        assert_eq!(finish(&mut speech), None);
        assert_eq!(speech.status().unwrap(), "loading: no model");
        speech.key(KeyCode::Esc);
        assert_eq!(speech.status(), None);

        let mut speech = scripted("echo", "");
        speech.key(KeyCode::F(8));
        assert_eq!(finish(&mut speech), None);
        assert_eq!(speech.status().unwrap(), "Nothing was heard.");
    }

    #[cfg(unix)]
    #[test]
    fn replies_are_spoken_only_when_asked_for_and_never_over_dictation() {
        let dir = tempfile::tempdir().unwrap();
        let said = dir.path().join("said");
        let say = format!("cat > {}", said.display());
        let mut speech = scripted("exec sleep 60", &say);
        speech.reply(&reply("one"));
        assert!(speech.job.is_none(), "off until asked for");
        speech.key(KeyCode::F(10));
        speech.reply(&[MemMessage::user("no reply")]);
        assert!(speech.job.is_none());
        speech.reply(&reply("**two**"));
        finish(&mut speech);
        assert_eq!(std::fs::read_to_string(&said).unwrap(), "two");

        speech.key(KeyCode::F(8));
        speech.reply(&reply("three"));
        assert_eq!(speech.job.as_ref().unwrap().doing, Doing::Listening);
        speech.hush();
        assert!(speech.job.is_some(), "sending doesn't cancel dictation");
    }

    #[test]
    fn a_build_without_speech_says_so() {
        let mut speech = Speech::new(None);
        for key in [KeyCode::F(8), KeyCode::F(10)] {
            assert!(speech.key(key));
            assert!(speech.status().unwrap().contains("without speech"));
            speech.key(KeyCode::Esc);
        }
        speech.reply(&reply("hello"));
        assert!(speech.job.is_none());
        assert!(!speech.key(KeyCode::Char('x')));
    }

    #[test]
    fn only_what_makes_sense_aloud_is_spoken() {
        let text = "## Done\n\n- See [the log](http://x/y) and `main`.\n```rust\nfn x() {}\n```\n**Next**: a[0] (b)";
        assert_eq!(
            speakable(text),
            "Done\nSee the log and main.\nNext: a[0] (b)"
        );
        assert_eq!(speakable("```\nonly code\n```"), "");
    }
}
