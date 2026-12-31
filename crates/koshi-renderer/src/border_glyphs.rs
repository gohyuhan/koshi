//! The box-drawing characters of every bordered box koshi draws.

/// Which corners the boxes have. The viewing client chooses one for its own
/// console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderGlyphSet {
    /// `╭ ╮ ╰ ╯`.
    #[default]
    Rounded,
    /// `┌ ┐ └ ┘`, for a console that cannot draw the rounded corners.
    Square,
}

/// The characters of one [`BorderGlyphSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BorderGlyphs {
    pub(crate) top_left: &'static str,
    pub(crate) top_right: &'static str,
    pub(crate) bottom_left: &'static str,
    pub(crate) bottom_right: &'static str,
    pub(crate) horizontal: &'static str,
    pub(crate) vertical: &'static str,
    /// Where a separator meets the left side.
    pub(crate) left_tee: &'static str,
    /// Where a separator meets the right side.
    pub(crate) right_tee: &'static str,
}

impl BorderGlyphSet {
    /// The characters of this set.
    pub(crate) fn get_border_glyphs(self) -> BorderGlyphs {
        let [top_left, top_right, bottom_left, bottom_right] = match self {
            BorderGlyphSet::Rounded => ["╭", "╮", "╰", "╯"],
            BorderGlyphSet::Square => ["┌", "┐", "└", "┘"],
        };
        BorderGlyphs {
            top_left,
            top_right,
            bottom_left,
            bottom_right,
            horizontal: "─",
            vertical: "│",
            left_tee: "├",
            right_tee: "┤",
        }
    }
}
