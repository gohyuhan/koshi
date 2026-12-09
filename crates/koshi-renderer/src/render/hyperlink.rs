//! The OSC 8 bytes of the links koshi draws and writes: the written id a linked
//! cell's symbol carries, the symbol itself, the split of a drawn symbol, and
//! the open sequence the client writes.
//!
//! A written id is `koshi-<hyperlink pane number>-<link number>`. A client
//! gives each pane of a frame a number that only counts up for the life of one
//! attach, and a pane keeps its number while it stays in consecutive frames.
//! Two drawn symbols are equal only when they name one URI.
//!
//! A program in a pane marks text as a link with OSC 8, and koshi keeps the
//! link with the cells. A drawn cell carries the link's written id only: its
//! symbol is the prefix `ESC ] 8 ; id=koshi-4-17 ESC \` and the glyph. The URI
//! stays in the pane's link list, which the client reads once per frame.
//!
//! Example: the eight cells of `notes.md` in the pane the client numbers `4`,
//! in link number `17`, draw with the symbol `ESC ] 8 ; id=koshi-4-17 ESC \`
//! and one glyph each, and the client writes
//! `ESC ] 8 ; id=koshi-4-17 ; file://host/home/user/project/notes.md ESC \ notes.md ESC ] 8 ; ; ESC \`.

use std::num::NonZeroU32;

/// The bytes that close one linked run: `ESC ] 8 ; ; ESC \`.
pub const HYPERLINK_CLOSE_SEQUENCE: &str = "\u{1b}]8;;\u{1b}\\";

/// The first bytes of a linked cell's symbol: `ESC ] 8 ; id=`.
const HYPERLINK_SYMBOL_PREFIX: &str = "\u{1b}]8;id=";

/// The longest written id a linked cell's symbol holds: 64 bytes.
const MAX_WRITTEN_ID_BYTE_COUNT: usize = 64;

/// The two bytes that end an OSC 8 sequence: `ESC \`.
const STRING_TERMINATOR: &str = "\u{1b}\\";

/// The written id of the entry `link_number` of the pane the client numbers
/// `hyperlink_pane_number`: `koshi-<hyperlink pane number>-<link number>`, at
/// most 37 bytes.
///
/// Two panes write different pane numbers, and two entries of one pane write
/// different link numbers.
///
/// Example: `format_hyperlink_written_id(4, 17)` gives `koshi-4-17`.
#[must_use]
pub fn format_hyperlink_written_id(hyperlink_pane_number: NonZeroU32, link_number: u64) -> String {
    format!("koshi-{}-{link_number}", hyperlink_pane_number.get())
}

/// The symbol prefix of a linked cell: `ESC ] 8 ; id=<written id> ESC \`.
///
/// Example: `format_hyperlink_symbol_prefix(4, 17)` gives
/// `ESC ] 8 ; id=koshi-4-17 ESC \`.
#[must_use]
pub fn format_hyperlink_symbol_prefix(
    hyperlink_pane_number: NonZeroU32,
    link_number: u64,
) -> String {
    format!(
        "{HYPERLINK_SYMBOL_PREFIX}{}{STRING_TERMINATOR}",
        format_hyperlink_written_id(hyperlink_pane_number, link_number)
    )
}

/// The parts of a cell symbol that draws a linked cell: the written id, and the
/// glyph that follows it. `None` for a symbol with no prefix, for a symbol
/// whose prefix holds no string terminator, for an empty or unprintable written
/// id, and for a symbol with no glyph.
///
/// Example: the symbol `ESC ] 8 ; id=koshi-4-17 ESC \ x` gives
/// `("koshi-4-17", "x")`.
#[must_use]
pub fn split_linked_cell_symbol(symbol: &str) -> Option<(&str, &str)> {
    let written_id_and_glyph = symbol.strip_prefix(HYPERLINK_SYMBOL_PREFIX)?;
    // The prefix holds no `\`, and the first string terminator ends the
    // written id.
    let string_terminator_byte_index = written_id_and_glyph.find(STRING_TERMINATOR)?;
    let written_id = &written_id_and_glyph[..string_terminator_byte_index];
    let glyph = &written_id_and_glyph[string_terminator_byte_index + STRING_TERMINATOR.len()..];
    if !is_written_id(written_id) || glyph.is_empty() {
        return None;
    }
    Some((written_id, glyph))
}

/// Whether `written_id` is 1 to 64 bytes of printable ASCII.
fn is_written_id(written_id: &str) -> bool {
    !written_id.is_empty()
        && written_id.len() <= MAX_WRITTEN_ID_BYTE_COUNT
        && written_id
            .bytes()
            .all(|written_id_byte| (32..=126).contains(&written_id_byte))
}

/// The bytes that open the run of `written_id` toward `uri`:
/// `ESC ] 8 ; id=<written id> ; <uri> ESC \`.
///
/// Example: `format_hyperlink_open_sequence("koshi-4-17",
/// "https://example.com")` gives
/// `ESC ] 8 ; id=koshi-4-17 ; https://example.com ESC \`.
#[must_use]
pub fn format_hyperlink_open_sequence(written_id: &str, uri: &str) -> String {
    format!("{HYPERLINK_SYMBOL_PREFIX}{written_id};{uri}{STRING_TERMINATOR}")
}

#[cfg(test)]
mod tests;
