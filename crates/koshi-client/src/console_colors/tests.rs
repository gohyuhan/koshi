//! The color depth chosen for a terminal.

use super::*;

#[test]
fn each_terminal_gets_the_depth_its_variables_name() {
    let cases = [
        (
            Some("truecolor"),
            Some("xterm-256color"),
            ColorDepth::TrueColor,
        ),
        (Some("24bit"), Some("linux"), ColorDepth::TrueColor),
        (None, Some("xterm-256color"), ColorDepth::Palette256),
        (None, Some("screen-256color"), ColorDepth::Palette256),
        (None, Some("linux"), ColorDepth::Palette16),
        (None, Some("xterm"), ColorDepth::Palette16),
        (None, Some("xterm-kitty"), ColorDepth::TrueColor),
        (None, None, ColorDepth::TrueColor),
    ];
    for (color_term, term, color_depth) in cases {
        assert_eq!(
            choose_color_depth(color_term, term),
            color_depth,
            "COLORTERM {color_term:?}, TERM {term:?}"
        );
    }
}
