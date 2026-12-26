//! Tests for the clipboard read refusal messages.

use super::*;

#[test]
fn paste_prints_the_exact_refusal_for_each_outcome() {
    let cases = [
        (
            ClipboardReadRefusal::NoReceivingTerminal,
            "no attached terminal can read its clipboard",
        ),
        (
            ClipboardReadRefusal::ReceivingTerminalDisconnected,
            "the receiving terminal disconnected before it answered",
        ),
        (
            ClipboardReadRefusal::MissingAccess,
            "access to the receiving terminal's clipboard is missing",
        ),
        (
            ClipboardReadRefusal::SecretPane,
            "a secret pane does not read a clipboard",
        ),
        (
            ClipboardReadRefusal::Denied,
            "the clipboard read was denied",
        ),
        (
            ClipboardReadRefusal::TimedOut,
            "the clipboard read timed out",
        ),
        (
            ClipboardReadRefusal::ReadFailed,
            "the receiving terminal could not read its clipboard",
        ),
        (
            ClipboardReadRefusal::UnsupportedSelection,
            "the receiving terminal cannot read the requested selection",
        ),
        (
            ClipboardReadRefusal::ReadingInProgress,
            "the receiving terminal is already answering another clipboard read",
        ),
        (
            ClipboardReadRefusal::ReplyTooLarge {
                maximum_reply_byte_count: 16_777_216,
            },
            "the clipboard text is too large to send in one reply (limit 16777216 bytes)",
        ),
        (
            ClipboardReadRefusal::QuestionLimitReached,
            "too many questions wait in the receiving terminal to ask for its clipboard",
        ),
    ];
    for (refusal, expected_message) in cases {
        assert_eq!(format_paste_refusal(&refusal), expected_message);
    }
}
