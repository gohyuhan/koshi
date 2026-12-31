//! How many colors the viewing client's console shows.

use koshi_renderer::theme::ColorDepth;

#[cfg(test)]
mod tests;

/// The colors this console shows, from `COLORTERM` and `TERM`
/// ([`choose_color_depth`]). A Windows console shows 24-bit colors.
pub(crate) fn detect_color_depth() -> ColorDepth {
    #[cfg(windows)]
    {
        ColorDepth::TrueColor
    }
    #[cfg(not(windows))]
    {
        choose_color_depth(
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var("TERM").ok().as_deref(),
        )
    }
}

/// The colors of a terminal whose `COLORTERM` is `color_term` and whose `TERM`
/// is `term`:
///
/// - a `COLORTERM` holding `truecolor` or `24bit` gives
///   [`ColorDepth::TrueColor`];
/// - else a `TERM` holding `256color` gives [`ColorDepth::Palette256`];
/// - else a `TERM` of a 16-color terminal (`linux`, `xterm`, `xterm-color`,
///   `ansi`, `vt100`, `vt220`, `screen`, `tmux`, `rxvt`) gives
///   [`ColorDepth::Palette16`];
/// - else, and with no `TERM`, [`ColorDepth::TrueColor`].
#[cfg(any(not(windows), test))]
fn choose_color_depth(color_term: Option<&str>, term: Option<&str>) -> ColorDepth {
    let is_true_color_named = color_term
        .is_some_and(|color_term| color_term.contains("truecolor") || color_term.contains("24bit"));
    let Some(term) = term else {
        return ColorDepth::TrueColor;
    };
    if is_true_color_named {
        ColorDepth::TrueColor
    } else if term.contains("256color") {
        ColorDepth::Palette256
    } else if matches!(
        term,
        "linux" | "xterm" | "xterm-color" | "ansi" | "vt100" | "vt220" | "screen" | "tmux" | "rxvt"
    ) {
        ColorDepth::Palette16
    } else {
        ColorDepth::TrueColor
    }
}
