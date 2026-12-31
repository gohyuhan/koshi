//! Which box corners the console of this client can draw.

use koshi_renderer::border_glyphs::BorderGlyphSet;

#[cfg(all(test, any(unix, windows)))]
mod tests;

/// The corners the console of this process can draw, read once when the client
/// starts.
///
/// On Unix, `TERM=linux` (the Linux virtual console) gives
/// [`Square`](BorderGlyphSet::Square). On Windows, a console font with no
/// TrueType flag (a raster font), or a console that does not tell its font,
/// gives [`Square`](BorderGlyphSet::Square). Every other console gives
/// [`Rounded`](BorderGlyphSet::Rounded).
pub(crate) fn detect_border_glyph_set() -> BorderGlyphSet {
    #[cfg(unix)]
    {
        choose_border_glyph_set_for_term(std::env::var_os("TERM").as_deref())
    }
    #[cfg(windows)]
    {
        choose_border_glyph_set_for_font(find_console_font_family())
    }
    #[cfg(not(any(unix, windows)))]
    {
        BorderGlyphSet::Rounded
    }
}

/// The corners a Unix terminal that names itself `term` in `TERM` draws.
#[cfg(unix)]
fn choose_border_glyph_set_for_term(term: Option<&std::ffi::OsStr>) -> BorderGlyphSet {
    if term.is_some_and(|term| term == "linux") {
        BorderGlyphSet::Square
    } else {
        BorderGlyphSet::Rounded
    }
}

/// The corners a Windows console whose font has the pitch and family bits
/// `font_family` draws. `None` is a console that did not tell its font.
#[cfg(windows)]
fn choose_border_glyph_set_for_font(font_family: Option<u32>) -> BorderGlyphSet {
    /// `TMPF_TRUETYPE` of `tmPitchAndFamily`.
    const TRUE_TYPE_FONT_FLAG: u32 = 0x04;
    match font_family {
        Some(font_family) if font_family & TRUE_TYPE_FONT_FLAG != 0 => BorderGlyphSet::Rounded,
        _ => BorderGlyphSet::Square,
    }
}

/// The pitch and family bits of the current console font, or `None` when the
/// console does not answer: standard output is not a console.
#[cfg(windows)]
fn find_console_font_family() -> Option<u32> {
    use windows_sys::Win32::System::Console::{
        GetCurrentConsoleFontEx, GetStdHandle, CONSOLE_FONT_INFOEX, STD_OUTPUT_HANDLE,
    };
    // SAFETY: `CONSOLE_FONT_INFOEX` is a plain C struct, and all zero bytes
    // are a value of it.
    let mut console_font: CONSOLE_FONT_INFOEX = unsafe { std::mem::zeroed() };
    console_font.cbSize = std::mem::size_of::<CONSOLE_FONT_INFOEX>() as u32;
    // SAFETY: the pointer is to one `CONSOLE_FONT_INFOEX` whose `cbSize` holds
    // its size. An invalid handle makes the call fail and write nothing.
    let is_answered =
        unsafe { GetCurrentConsoleFontEx(GetStdHandle(STD_OUTPUT_HANDLE), 0, &mut console_font) };
    (is_answered != 0).then_some(console_font.FontFamily)
}
