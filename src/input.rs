//! Raw-mode line input for the dialogue phase.
//!
//! The dialogue input is line-based elsewhere (`gate::LineReader`), which
//! cannot observe Ctrl+E before the user presses Enter. For the
//! press-immediate editor binding the input phase instead reads bytes one
//! at a time in raw mode: [`LineEditor`] is the pure editing state
//! machine (unit-tested without a TTY), [`Input`] drives it over a real
//! terminal — applying raw mode for the duration of one line read,
//! restoring canonical mode around the editor invocation, and redrawing
//! the buffer after the editor returns.
//!
//! Non-TTY stdin (piped input, manual-test launches) keeps the cooked
//! path — Ctrl+E is inert there by design. Windows has no raw-mode
//! implementation: the cooked path stays (Ctrl+E inert), documented.

use std::io::Write;
#[cfg(unix)]
use std::io::IsTerminal;

use anyhow::Result;
#[cfg(unix)]
use anyhow::Context;
#[cfg(unix)]
use tokio::io::AsyncReadExt;
use unicode_width::UnicodeWidthChar;

use crate::editor;

/// What a fed byte means for the line being edited.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing visible changed (an unhandled control byte, or a partial
    /// UTF-8 sequence awaiting its remaining bytes).
    None,
    /// Echo these bytes (the buffer gained complete character(s)).
    Echo(String),
    /// Erase one character: move left `char_width` columns, overwrite
    /// with a space, move back.
    Backspace { char_width: usize },
    /// Enter: the line is complete (the caller takes `LineEditor::text`).
    Submit,
    /// Ctrl+E: hand the buffer to the editor and replace it with the
    /// result.
    Edit,
    /// Ctrl+D on an empty buffer: end of input.
    Eof,
}

/// The pure editing state machine behind the raw-mode input: bytes go
/// in, terminal actions come out. No I/O, no TTY — fully unit-testable.
#[derive(Debug, Default)]
pub struct LineEditor {
    /// The raw buffer (bytes; may hold a partial UTF-8 sequence).
    bytes: Vec<u8>,
    /// How many leading bytes were already echoed.
    echoed: usize,
}

impl LineEditor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one byte; returns the terminal action the driver must
    /// perform.
    pub fn feed(&mut self, byte: u8) -> Action {
        match byte {
            // Ctrl+E — unambiguous at any buffer state (UTF-8
            // continuation bytes are >= 0x80, never control bytes).
            b'\x05' => Action::Edit,
            // Enter (CR and LF both; ICRNL usually delivers LF).
            b'\r' | b'\n' => Action::Submit,
            // Backspace or DEL: erase the last character.
            0x08 | 0x7f => {
                if self.bytes.is_empty() {
                    return Action::None;
                }
                Action::Backspace {
                    char_width: self.pop_char(),
                }
            }
            // Ctrl+D: EOF on an empty buffer (matches the cooked path's
            // EOF behaviour); ignored with text pending.
            0x04 => {
                if self.bytes.is_empty() {
                    Action::Eof
                } else {
                    Action::None
                }
            }
            // Other control bytes: ignored (ISIG stays on, so Ctrl+C
            // still reaches the process as a signal before we see it).
            byte if byte < 0x20 => Action::None,
            // Printable or the start of a UTF-8 sequence.
            _ => {
                self.bytes.push(byte);
                // Echo once the new tail is valid UTF-8 — a partial
                // sequence stays unechoed until it completes.
                match std::str::from_utf8(&self.bytes[self.echoed..]) {
                    Ok(text) => {
                        let echo = text.to_string();
                        self.echoed = self.bytes.len();
                        Action::Echo(echo)
                    }
                    Err(_) => Action::None,
                }
            }
        }
    }

    /// The buffer as text (lossy — a partial trailing sequence becomes
    /// U+FFFD on submit).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    /// Replaces the buffer (after the editor returned) and returns the
    /// display width of the OLD text, so the driver can erase it and
    /// redraw.
    pub fn replace(&mut self, text: &str) -> usize {
        let old_width = self.text().chars().map(|c| c.width().unwrap_or(0)).sum();
        self.bytes = text.as_bytes().to_vec();
        self.echoed = self.bytes.len();
        old_width
    }

    /// Pops the last complete character (or a single byte when the tail
    /// is a partial sequence); returns its display width for the cursor.
    fn pop_char(&mut self) -> usize {
        // Bound first: the borrowed view must not outlive the mutation.
        let last_char = std::str::from_utf8(&self.bytes)
            .ok()
            .and_then(|text| text.chars().last());
        if let Some(ch) = last_char {
            let width = ch.width().unwrap_or(0);
            self.bytes.truncate(self.bytes.len() - ch.len_utf8());
            self.echoed = self.echoed.min(self.bytes.len());
            return width;
        }
        // Partial or invalid tail: drop one byte.
        self.bytes.pop();
        self.echoed = self.echoed.min(self.bytes.len());
        1
    }
}

/// The raw-mode input driver for the dialogue phase.
pub struct Input {
    /// True when the dialogue input can use raw mode (a TTY on a unix
    /// platform); otherwise the caller keeps the cooked path.
    tty: bool,
}

impl Input {
    pub fn new() -> Self {
        Self { tty: raw_mode_available() }
    }

    /// Whether the raw-mode path is available (TTY on unix; Windows has
    /// no raw-mode implementation — the cooked path stays there).
    pub fn is_tty(&self) -> bool {
        self.tty
    }

    /// Reads one line in raw mode. `None` ends the dialogue (Ctrl+D on
    /// an empty buffer, or stdin EOF) — the same contract as the cooked
    /// reader's `None`. Ctrl+E hands the buffer to `$EDITOR` and replaces
    /// it with the edited text; an editor failure keeps the buffer and
    /// reports the error.
    #[cfg(unix)]
    pub async fn read_line_raw(&mut self) -> Result<Option<String>> {
        // Raw mode for the duration of this line; the guard restores the
        // canonical mode on every exit path (including panics).
        let mut guard = RawGuard::acquire().context("failed to put the terminal in raw mode")?;
        let mut stdin = tokio::io::stdin();
        let mut editor_state = LineEditor::new();
        let mut byte = [0u8; 1];
        loop {
            if stdin.read_exact(&mut byte).await.is_err() {
                return Ok(None);
            }
            match editor_state.feed(byte[0]) {
                Action::None => {}
                Action::Echo(text) => {
                    print!("{text}");
                    std::io::stdout().flush()?;
                }
                Action::Backspace { char_width } => {
                    // Left, overwrite with a space, left again.
                    print!("\x1b[{char_width}D \x1b[{char_width}D");
                    std::io::stdout().flush()?;
                }
                Action::Submit => {
                    println!();
                    return Ok(Some(editor_state.text()));
                }
                Action::Eof => {
                    // The caller prints the newline (same as the cooked
                    // path's EOF handling).
                    return Ok(None);
                }
                Action::Edit => {
                    let prefill = editor_state.text();
                    match editor::resolve_editor() {
                        Err(error) => {
                            // No editor configured: report and keep
                            // reading — the buffer stays intact.
                            eprintln!("error: {error:#}");
                        }
                        Ok(command) => {
                            // The editor owns the terminal: canonical
                            // mode while it runs, raw mode after.
                            guard.restore();
                            let edited = editor::edit(&command, &prefill).await;
                            guard.apply();
                            match edited {
                                Ok(text) => {
                                    let old_width = editor_state.replace(&text);
                                    // Erase the old buffer, write the new
                                    // one, clear to end of line.
                                    print!("\x1b[{old_width}D{text}\x1b[K");
                                    std::io::stdout().flush()?;
                                }
                                Err(error) => {
                                    eprintln!("error: {error:#}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Off unix there is no raw mode: the caller's `is_tty()` is false,
    /// so the cooked path is used and this is never reached.
    #[cfg(not(unix))]
    pub async fn read_line_raw(&mut self) -> Result<Option<String>> {
        unreachable!("the cooked input path is used off unix")
    }
}

/// Raw mode requires a unix TTY (Windows console raw mode is not
/// implemented — the cooked path stays there).
#[cfg(unix)]
fn raw_mode_available() -> bool {
    std::io::stdin().is_terminal()
}

#[cfg(not(unix))]
fn raw_mode_available() -> bool {
    false
}

/// The saved terminal state and the raw variant; restores the canonical
/// mode on drop. ISIG stays on, so Ctrl+C still terminates the process
/// exactly as in the cooked path.
#[cfg(unix)]
struct RawGuard {
    fd: libc::c_int,
    canonical: libc::termios,
    raw: libc::termios,
    raw_applied: bool,
}

#[cfg(unix)]
impl RawGuard {
    fn acquire() -> Result<Self> {
        let fd = libc::STDIN_FILENO;
        let mut canonical = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: `canonical` is a valid zeroed termios for tcgetattr;
        // the fd is the process stdin.
        let result = unsafe { libc::tcgetattr(fd, &mut canonical) };
        anyhow::ensure!(result == 0, "tcgetattr failed");

        let mut raw = canonical;
        // Canonical mode off, echo off (we echo ourselves); ISIG stays
        // on. VMIN=1/VTIME=0: every byte arrives immediately.
        raw.c_lflag &= !(libc::ICANON | libc::ECHO);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        Self::apply_termios(fd, &raw)?;

        Ok(Self {
            fd,
            canonical,
            raw,
            raw_applied: true,
        })
    }

    /// Puts the terminal back into canonical mode (for the editor).
    fn restore(&mut self) {
        if self.raw_applied {
            let _ = Self::apply_termios(self.fd, &self.canonical);
            self.raw_applied = false;
        }
    }

    /// Re-applies raw mode (after the editor exited).
    fn apply(&mut self) {
        if !self.raw_applied {
            let _ = Self::apply_termios(self.fd, &self.raw);
            self.raw_applied = true;
        }
    }

    fn apply_termios(fd: libc::c_int, termios: &libc::termios) -> Result<()> {
        // SAFETY: `termios` is a valid structure read from / written to
        // the terminal; TCSANOW keeps pending type-ahead (no flush).
        let result = unsafe { libc::tcsetattr(fd, libc::TCSANOW, termios) };
        anyhow::ensure!(result == 0, "tcsetattr failed");
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for RawGuard {
    fn drop(&mut self) {
        if self.raw_applied {
            let _ = Self::apply_termios(self.fd, &self.canonical);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds a string byte by byte; returns the echoed text.
    fn feed_all(editor: &mut LineEditor, text: &str) -> String {
        let mut echoed = String::new();
        for byte in text.bytes() {
            if let Action::Echo(part) = editor.feed(byte) {
                echoed.push_str(&part);
            }
        }
        echoed
    }

    #[test]
    fn printable_chars_accumulate_and_echo() {
        let mut editor = LineEditor::new();
        assert_eq!(feed_all(&mut editor, "hi"), "hi");
        assert_eq!(editor.text(), "hi");
    }

    #[test]
    fn partial_utf8_is_not_echoed_until_complete() {
        let mut editor = LineEditor::new();
        assert_eq!(editor.feed(0xC3), Action::None);
        assert_eq!(editor.feed(0xA9), Action::Echo("é".to_string()));
        assert_eq!(editor.text(), "é");
    }

    #[test]
    fn enter_submits_the_line() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "abc");
        assert_eq!(editor.feed(b'\n'), Action::Submit);
        assert_eq!(editor.feed(b'\r'), Action::Submit);
        assert_eq!(editor.text(), "abc");
    }

    #[test]
    fn ctrl_e_requests_the_editor() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "draft");
        assert_eq!(editor.feed(b'\x05'), Action::Edit);
        // The buffer survives the request — the editor result replaces it.
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn ctrl_d_on_empty_is_eof_but_with_text_is_ignored() {
        let mut editor = LineEditor::new();
        assert_eq!(editor.feed(0x04), Action::Eof);
        feed_all(&mut editor, "x");
        assert_eq!(editor.feed(0x04), Action::None);
        assert_eq!(editor.text(), "x");
    }

    #[test]
    fn backspace_erases_one_char() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "ab");
        assert_eq!(
            editor.feed(0x7f),
            Action::Backspace { char_width: 1 }
        );
        assert_eq!(editor.text(), "a");
        // On an empty buffer it is a no-op.
        editor.feed(0x7f);
        assert_eq!(editor.text(), "");
        assert_eq!(editor.feed(0x08), Action::None);
    }

    #[test]
    fn backspace_respects_cjk_width() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "あ"); // 3 bytes, display width 2
        assert_eq!(editor.feed(0x7f), Action::Backspace { char_width: 2 });
        assert_eq!(editor.text(), "");
        assert_eq!(editor.echoed, 0);
    }

    #[test]
    fn backspace_after_a_partial_sequence_drops_bytes() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "a");
        assert_eq!(editor.feed(0xC3), Action::None); // partial
        assert_eq!(editor.feed(0x7f), Action::Backspace { char_width: 1 });
        assert_eq!(editor.text(), "a");
    }

    #[test]
    fn control_bytes_are_ignored_without_corrupting_the_buffer() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "a");
        assert_eq!(editor.feed(0x01), Action::None);
        feed_all(&mut editor, "b");
        assert_eq!(editor.text(), "ab");
    }

    #[test]
    fn replace_returns_the_old_width_and_swaps_the_buffer() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "ab"); // display width 2
        let old_width = editor.replace("привет");
        assert_eq!(old_width, 2);
        assert_eq!(editor.text(), "привет");
        // The echoed pointer is correct after the swap: the next char
        // echoes only itself, not the whole buffer again.
        assert_eq!(editor.feed(b'x'), Action::Echo("x".to_string()));
        assert_eq!(editor.text(), "приветx");
    }

    #[test]
    fn replace_counts_cjk_width() {
        let mut editor = LineEditor::new();
        feed_all(&mut editor, "ab");
        // The old buffer's display width is returned ("ab" = 2 columns).
        assert_eq!(editor.replace("あい"), 2);
        // ... and the new buffer's width counts the same way.
        assert_eq!(editor.replace(""), 4); // あい = 2 + 2 columns
    }
}