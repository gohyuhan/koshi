//! Tests for the OSC 8 bytes the client writes and the split of a linked cell
//! symbol.

use super::*;

#[test]
fn format_hyperlink_open_sequence_writes_koshis_own_id() {
    // Pane 4 is the pane at frame position 3, and link number 17.
    assert_eq!(
        format_hyperlink_open_sequence(3, 17, "file://host/home/user/project/notes.md"),
        "\u{1b}]8;id=koshi-4-17;file://host/home/user/project/notes.md\u{1b}\\"
    );
    assert_eq!(
        format_hyperlink_open_sequence(0, 1, "https://example.com"),
        "\u{1b}]8;id=koshi-1-1;https://example.com\u{1b}\\"
    );
}

#[test]
fn split_linked_cell_symbol_gives_the_open_sequence_and_the_glyph() {
    let open_sequence = format_hyperlink_open_sequence(3, 17, "https://example.com");
    for glyph in ["x", "notes.md", "世"] {
        let symbol = format!("{open_sequence}{glyph}{HYPERLINK_CLOSE_SEQUENCE}");
        assert_eq!(
            split_linked_cell_symbol(&symbol),
            Some((open_sequence.as_str(), glyph)),
            "glyph {glyph}"
        );
    }
}

#[test]
fn split_linked_cell_symbol_keys_a_uri_with_a_semicolon_and_a_backslash_whole() {
    let open_sequence = format_hyperlink_open_sequence(0, 2, "https://example.com/a;b\\c");
    let symbol = format!("{open_sequence}x{HYPERLINK_CLOSE_SEQUENCE}");
    assert_eq!(
        split_linked_cell_symbol(&symbol),
        Some((open_sequence.as_str(), "x"))
    );
}

#[test]
fn split_linked_cell_symbol_gives_none_for_an_unlinked_symbol() {
    for symbol in [
        "",
        "x",
        "notes.md",
        "\u{1b}]8;x",
        "\u{1b}]8;id=koshi-1-1;\u{1b}\\x",
    ] {
        assert_eq!(split_linked_cell_symbol(symbol), None, "symbol {symbol:?}");
    }
}
