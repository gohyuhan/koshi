//! Tests for the OSC 8 bytes of a drawn linked cell and of a written run.

use std::num::NonZeroU32;

use super::*;

#[test]
fn format_hyperlink_written_id_writes_the_pane_number_and_the_link_number() {
    // The pane number is the client's, 1-based, and link number 17.
    assert_eq!(
        format_hyperlink_written_id(NonZeroU32::new(4).expect("4 is not zero"), 17),
        "koshi-4-17"
    );
    assert_eq!(
        format_hyperlink_written_id(NonZeroU32::new(1).expect("1 is not zero"), 1),
        "koshi-1-1"
    );
    assert_eq!(
        format_hyperlink_written_id(NonZeroU32::new(2).expect("2 is not zero"), 4096),
        "koshi-2-4096"
    );
}

#[test]
fn format_hyperlink_symbol_prefix_writes_the_written_id() {
    assert_eq!(
        format_hyperlink_symbol_prefix(NonZeroU32::new(4).expect("4 is not zero"), 17),
        "\u{1b}]8;id=koshi-4-17\u{1b}\\"
    );
}

#[test]
fn split_linked_cell_symbol_gives_the_written_id_and_the_glyph() {
    let symbol_prefix =
        format_hyperlink_symbol_prefix(NonZeroU32::new(4).expect("4 is not zero"), 17);
    for glyph in ["x", "notes.md", "世", "e\u{0301}"] {
        let symbol = format!("{symbol_prefix}{glyph}");
        assert_eq!(
            split_linked_cell_symbol(&symbol),
            Some(("koshi-4-17", glyph)),
            "glyph {glyph}"
        );
    }
}

#[test]
fn split_linked_cell_symbol_gives_none_for_a_malformed_symbol() {
    let too_long_written_id = "a".repeat(MAX_WRITTEN_ID_BYTE_COUNT + 1);
    for symbol in [
        String::new(),
        String::from("x"),
        String::from("notes.md"),
        // No string terminator.
        String::from("\u{1b}]8;id=koshi-1-1"),
        // No glyph.
        String::from("\u{1b}]8;id=koshi-1-1\u{1b}\\"),
        // No written id.
        String::from("\u{1b}]8;id=\u{1b}\\x"),
        // Multibyte text where the written id goes, and a glyph after it.
        String::from("\u{1b}]8;\u{1b}\\éééé"),
        // A written id over the limit.
        format!("\u{1b}]8;id={too_long_written_id}\u{1b}\\x"),
        // A written id with a byte outside the printable range.
        String::from("\u{1b}]8;id=koshi-1-\u{7f}\u{1b}\\x"),
    ] {
        assert_eq!(
            split_linked_cell_symbol(&symbol),
            None,
            "symbol {:?}",
            symbol
        );
    }
}

#[test]
fn format_hyperlink_open_sequence_writes_the_written_id_and_the_uri() {
    assert_eq!(
        format_hyperlink_open_sequence("koshi-4-17", "file://host/home/user/project/notes.md"),
        "\u{1b}]8;id=koshi-4-17;file://host/home/user/project/notes.md\u{1b}\\"
    );
    assert_eq!(
        format_hyperlink_open_sequence("koshi-1-1", "https://example.com/a;b\\c"),
        "\u{1b}]8;id=koshi-1-1;https://example.com/a;b\\c\u{1b}\\"
    );
}
