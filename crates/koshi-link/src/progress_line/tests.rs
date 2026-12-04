//! Tests for the bytes a progress line writes.

use super::*;

#[test]
fn the_erase_bytes_return_the_cursor_and_clear_the_whole_line() {
    assert_eq!(ERASE_LINE_BYTES, b"\r\x1b[2K");
}

#[test]
fn a_line_on_a_stderr_that_is_not_a_terminal_draws_nothing() {
    let mut progress_line = ProgressLine {
        is_stderr_terminal: false,
        is_line_drawn: false,
    };
    progress_line.show_text("waiting for 1 session to answer…");
    assert!(!progress_line.is_line_drawn);
}
