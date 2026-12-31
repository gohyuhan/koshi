//! The corners each console draws.

use super::*;

#[cfg(unix)]
#[test]
fn choose_border_glyph_set_for_term_squares_the_linux_virtual_console_alone() {
    use std::ffi::OsStr;
    let choose = |term: &str| choose_border_glyph_set_for_term(Some(OsStr::new(term)));
    assert_eq!(choose("linux"), BorderGlyphSet::Square);
    assert_eq!(choose("xterm-256color"), BorderGlyphSet::Rounded);
    assert_eq!(
        choose_border_glyph_set_for_term(None),
        BorderGlyphSet::Rounded
    );
}

#[cfg(windows)]
#[test]
fn choose_border_glyph_set_for_font_rounds_a_true_type_font_alone() {
    // 54 is a modern TrueType vector font, 48 a raster font.
    assert_eq!(
        choose_border_glyph_set_for_font(Some(54)),
        BorderGlyphSet::Rounded
    );
    assert_eq!(
        choose_border_glyph_set_for_font(Some(48)),
        BorderGlyphSet::Square
    );
    assert_eq!(
        choose_border_glyph_set_for_font(None),
        BorderGlyphSet::Square
    );
}
