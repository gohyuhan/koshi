//! One line on stderr that tells a person what a command waits for.
//!
//! `koshi join --remote desk` draws `connecting to desk…` on it, and
//! `koshi doctor` draws `waiting for 3 sessions to answer…`. Each text
//! replaces the one before it, and the line is erased when the
//! [`ProgressLine`] drops.

use std::io::{self, IsTerminal, Write};

/// The bytes that erase the line under the cursor and move the cursor to its
/// first column: a carriage return, then `ESC [ 2 K`.
pub const ERASE_LINE_BYTES: &[u8] = b"\r\x1b[2K";

/// One line on stderr that tells a person what a command waits for.
///
/// While stderr is not a terminal, the line draws nothing. A write to stderr
/// that fails is dropped: the command goes on with no line.
#[derive(Debug)]
pub struct ProgressLine {
    /// Whether stderr is a terminal, read once when the line is made.
    is_stderr_terminal: bool,
    /// Whether the line under the cursor holds a text this line drew.
    is_line_drawn: bool,
}

impl ProgressLine {
    /// A line on this process's stderr that draws nothing yet.
    #[must_use]
    pub fn from_stderr() -> Self {
        ProgressLine {
            is_stderr_terminal: io::stderr().is_terminal(),
            is_line_drawn: false,
        }
    }

    /// A line that draws nothing, for a program that owns the screen.
    #[must_use]
    pub fn silent() -> Self {
        ProgressLine {
            is_stderr_terminal: false,
            is_line_drawn: false,
        }
    }

    /// Replace the line under the cursor with `progress_text`:
    /// [`ERASE_LINE_BYTES`], then the text. The cursor stays at the end of the
    /// text.
    pub fn show_text(&mut self, progress_text: &str) {
        if !self.is_stderr_terminal {
            return;
        }
        let mut stderr = io::stderr().lock();
        let _ = stderr
            .write_all(ERASE_LINE_BYTES)
            .and_then(|()| stderr.write_all(progress_text.as_bytes()))
            .and_then(|()| stderr.flush());
        self.is_line_drawn = true;
    }

    /// Erase the line this line drew, then write `line_text` and a line end,
    /// which stays on the screen.
    pub fn write_line(&mut self, line_text: &str) {
        if !self.is_stderr_terminal {
            return;
        }
        self.clear();
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{line_text}").and_then(|()| stderr.flush());
    }

    /// Write [`ERASE_LINE_BYTES`] to stderr when the line under the cursor
    /// holds a text this line drew.
    pub fn clear(&mut self) {
        if !self.is_line_drawn {
            return;
        }
        let mut stderr = io::stderr().lock();
        let _ = stderr
            .write_all(ERASE_LINE_BYTES)
            .and_then(|()| stderr.flush());
        self.is_line_drawn = false;
    }
}

impl Drop for ProgressLine {
    /// Erase the line ([`ProgressLine::clear`]).
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests;
