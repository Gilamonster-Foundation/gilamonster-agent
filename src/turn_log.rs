//! What a turn prints while it runs, kept for the pane that started it (#117).
//!
//! newt reports progress and tool activity as terminal text. In a pane that text
//! has to go through gila, or it lands on top of everything gila has drawn. A
//! [`TurnLog`] receives it from newt and renders it between the operator's
//! message and the reply.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use newt_core::tty::HostOutput;
use newt_core::MemMessage;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::cowork::transcript_to_lines;

/// Rows kept for one turn. Older ones are dropped.
const MAX_ROWS: usize = 500;
/// Bytes kept of one row, well past what a pane can show.
const MAX_ROW_BYTES: usize = 4096;

/// The activity of a pane's latest turn.
#[derive(Default)]
pub struct TurnLog {
    rows: Arc<Mutex<Rows>>,
    /// How much of the transcript came before this turn's activity.
    starts_after: usize,
}

impl TurnLog {
    /// The receiver to put in the pane's `TurnDriverConfig::host_output`.
    #[must_use]
    pub fn receiver(&self) -> HostOutput {
        let rows = Arc::clone(&self.rows);
        HostOutput::new(move |bytes| {
            rows.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(bytes);
        })
    }

    /// Forget the previous turn's activity. Call before submitting a turn.
    pub fn clear(&self) {
        *self.rows.lock().unwrap_or_else(PoisonError::into_inner) = Rows::default();
    }

    /// Show this turn's activity after the first `messages` of the transcript.
    /// Call once the turn's message has been added.
    pub fn starts_after(&mut self, messages: usize) {
        self.starts_after = messages;
    }

    /// The transcript for a pane `width` columns wide, with the latest turn's
    /// activity above its reply. An activity row longer than the pane is cut.
    #[must_use]
    pub fn render(&self, transcript: &[MemMessage], width: usize) -> Vec<Line<'static>> {
        let activity = self
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .text();
        if activity.is_empty() {
            return transcript_to_lines(transcript, width);
        }
        let (before, after) = transcript.split_at(self.starts_after.min(transcript.len()));
        let dim = Style::default().add_modifier(Modifier::DIM);
        let mut lines = transcript_to_lines(before, width);
        lines.push(Line::default());
        lines.extend(
            activity
                .into_iter()
                .map(|row| Line::from(Span::styled(row, dim))),
        );
        if !after.is_empty() {
            lines.push(Line::default());
            lines.extend(transcript_to_lines(after, width));
        }
        lines
    }
}

/// Terminal text reduced to rows: no colors, no cursor movement.
#[derive(Default)]
struct Rows {
    done: VecDeque<Vec<u8>>,
    current: Vec<u8>,
    /// A carriage return came last. It starts the row over unless a line feed
    /// follows.
    returned: bool,
    escape: Escape,
}

#[derive(Default, Clone, Copy)]
enum Escape {
    #[default]
    None,
    /// After ESC.
    Started,
    /// Inside `ESC [`, up to a final byte.
    Control,
    /// Inside `ESC ]` and the like, up to BEL or ESC.
    Text,
}

impl Rows {
    /// Writes can split anywhere, even inside a character or an escape sequence.
    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match (self.escape, byte) {
                (_, 0x1b) => self.escape = Escape::Started,
                (Escape::Started, b'[') => self.escape = Escape::Control,
                (Escape::Started, b']' | b'P' | b'X' | b'^' | b'_') => self.escape = Escape::Text,
                (Escape::Started, b' '..=b'/') => {}
                (Escape::Control, 0x40..=0x7e) | (Escape::Text, 0x07) | (Escape::Started, _) => {
                    self.escape = Escape::None;
                }
                (Escape::Control | Escape::Text, _) => {}
                (Escape::None, b'\n') => {
                    self.returned = false;
                    self.done.push_back(std::mem::take(&mut self.current));
                    if self.done.len() > MAX_ROWS {
                        self.done.pop_front();
                    }
                }
                (Escape::None, b'\r') => self.returned = true,
                (Escape::None, _) => {
                    if std::mem::take(&mut self.returned) {
                        self.current.clear();
                    }
                    if self.current.len() < MAX_ROW_BYTES {
                        self.current.push(byte);
                    }
                }
            }
        }
    }

    /// The rows worth showing: those with something in them.
    fn text(&self) -> Vec<String> {
        self.done
            .iter()
            .chain(std::iter::once(&self.current))
            .map(|row| {
                String::from_utf8_lossy(row)
                    .replace('\t', "    ")
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .filter(|row| !row.is_empty())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(writes: &[&[u8]]) -> Vec<String> {
        let mut rows = Rows::default();
        for write in writes {
            rows.push(write);
        }
        rows.text()
    }

    #[test]
    fn terminal_codes_are_removed_even_when_a_write_splits_them() {
        assert_eq!(
            rows(&[
                b"\x1b[2m\xe2\x9a",
                b"\x99 read_file\x1b[",
                b"0m: notes\n",
                b"\x1b]0;title\x07next\x1b]8;;x\x1b\\ end",
            ]),
            ["⚙ read_file: notes", "next end"]
        );
    }

    #[test]
    fn a_redrawn_row_shows_only_its_last_state() {
        assert_eq!(
            rows(&[b"waiting 1s\rwaiting 2s\r\x1b[Kdone\r\n", b"\n\nafter"]),
            ["done", "after"]
        );
    }

    #[test]
    fn what_is_kept_is_bounded() {
        let mut kept = Rows::default();
        for n in 0..MAX_ROWS + 5 {
            kept.push(format!("{n}\n").as_bytes());
        }
        kept.push(&vec![b'x'; MAX_ROW_BYTES * 2]);
        let text = kept.text();
        assert_eq!(text.len(), MAX_ROWS + 1);
        assert_eq!(text[0], "5");
        assert_eq!(text[MAX_ROWS].len(), MAX_ROW_BYTES);
    }

    #[test]
    fn activity_sits_between_the_message_and_its_reply() {
        let mut log = TurnLog::default();
        let mut transcript = vec![MemMessage::user("read it")];
        log.starts_after(transcript.len());
        log.rows.lock().unwrap().push(b"read_file: notes\n");
        transcript.push(MemMessage::assistant("it says hi"));
        let shown: Vec<String> = log
            .render(&transcript, 60)
            .iter()
            .map(ToString::to_string)
            .collect();
        let at = |text: &str| shown.iter().position(|l| l.contains(text)).unwrap();
        assert!(at("read it") < at("read_file"), "{shown:?}");
        assert!(at("read_file") < at("it says hi"), "{shown:?}");

        log.clear();
        assert_eq!(
            log.render(&transcript, 60),
            transcript_to_lines(&transcript, 60)
        );
    }
}
