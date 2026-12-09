//! The OSC 8 sequences the client writes for the cells of one link: the open
//! sequence that names it, the close sequence that ends it, and the split of a
//! drawn cell symbol into the two.
//!
//! A program in a pane marks text as a link with OSC 8, and koshi keeps the
//! link with the cells. The client writes the link into its own terminal, so
//! that terminal underlines the text and opens the target.
//!
//! Example: pane `4` of a frame whose cells carry link number `17` of
//! `file://host/home/user/project/notes.md` draws the eight cells of
//! `notes.md` as `ESC ] 8 ; id=koshi-4-17 ; file://host/home/user/project/notes.md ESC \
//! notes.md ESC ] 8 ; ; ESC \`.

/// The bytes that close one linked run: `ESC ] 8 ; ; ESC \`.
pub const HYPERLINK_CLOSE_SEQUENCE: &str = "\u{1b}]8;;\u{1b}\\";

/// The first bytes of every OSC 8 sequence this client writes: `ESC ] 8 ;`.
const HYPERLINK_OPEN_PREFIX: &str = "\u{1b}]8;";

/// The two bytes that end an OSC 8 sequence: `ESC \`.
const STRING_TERMINATOR: &str = "\u{1b}\\";

/// The bytes that open the run for the entry `link_number` of `uri` in the
/// pane at `frame_pane_index`: `ESC ] 8 ; id=koshi-<pane number>-<link number> ;
/// <uri> ESC \`.
///
/// The written id is koshi's own, and `frame_pane_index + 1` is the pane
/// number in it. Two panes write different pane numbers. The program's id never
/// reaches the outer terminal.
///
/// Example: `format_hyperlink_open_sequence(3, 17, "https://example.com")`
/// gives `ESC ] 8 ; id=koshi-4-17 ; https://example.com ESC \`.
#[must_use]
pub fn format_hyperlink_open_sequence(
    frame_pane_index: u32,
    link_number: u64,
    uri: &str,
) -> String {
    format!(
        "{HYPERLINK_OPEN_PREFIX}id=koshi-{}-{link_number};{uri}{STRING_TERMINATOR}",
        u64::from(frame_pane_index) + 1
    )
}

/// The parts of a cell symbol that draws a linked cell: the open sequence, and
/// the glyph it wraps. `None` for a symbol that draws no link.
///
/// Example: `split_linked_cell_symbol` of
/// `ESC ] 8 ; id=koshi-4-17 ; https://example.com ESC \ x ESC ] 8 ; ; ESC \`
/// gives the open sequence and the glyph `x`.
#[must_use]
pub fn split_linked_cell_symbol(symbol: &str) -> Option<(&str, &str)> {
    symbol.strip_prefix(HYPERLINK_OPEN_PREFIX)?;
    // The prefix holds no `\`, and the first string terminator ends the open
    // sequence. The URI cannot hold `ESC`, and no cell glyph holds one.
    let glyph_start_byte_index = symbol.find(STRING_TERMINATOR)? + STRING_TERMINATOR.len();
    let glyph_end_byte_index = symbol.len().checked_sub(HYPERLINK_CLOSE_SEQUENCE.len())?;
    if glyph_start_byte_index > glyph_end_byte_index {
        return None;
    }
    let (open_sequence, glyph_and_close_sequence) = symbol.split_at(glyph_start_byte_index);
    let (glyph, close_sequence) = glyph_and_close_sequence
        .split_at(glyph_and_close_sequence.len() - HYPERLINK_CLOSE_SEQUENCE.len());
    if close_sequence != HYPERLINK_CLOSE_SEQUENCE {
        return None;
    }
    Some((open_sequence, glyph))
}

#[cfg(test)]
mod tests;
