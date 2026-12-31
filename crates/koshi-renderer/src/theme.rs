//! The resolved chrome theme: every color the renderer paints koshi-owned
//! surfaces with. The viewer passes it to the renderer next to the frame
//! snapshot; the snapshot itself carries no colors.
//!
//! The two rows of koshi, the tabline and the statusline, draw five color
//! roles. Each role reads one theme color:
//!
//! | Role | Theme key | Method |
//! |---|---|---|
//! | surface | `bar-bg` | [`Theme::get_surface_color`] |
//! | text | `on-ramp-dim` | [`Theme::compute_text_color`] |
//! | quiet text | `border-unfocused` | [`Theme::compute_quiet_text_color`] |
//! | accent | `ramp-start`, keys and buttons `ramp-end` |
//! [`Theme::compute_accent_color`], [`Theme::compute_key_color`] |
//! | attention | `border-attention` | [`Theme::compute_readable_color`] |
//!
//! Text, quiet text, accent and attention have a contrast ratio of 4.5:1 or
//! more against the surface. Text on a filled block has 4.5:1 or more against
//! the fill ([`Theme::compute_fill_text_color`]). A contrast ratio is the one
//! of WCAG 2.x: `(L1 + 0.05) / (L2 + 0.05)` over the relative luminances of the
//! lighter and the darker color.
//!
//! [`Theme::compute_client_color`] gives each attached client the color its chip
//! and its cursor marker draw in. [`Theme::reduce_colors`] turns every color
//! into one a 256-color or 16-color terminal shows. [`Theme::default`] is the
//! stock koshi look: a light-purple active tab and light-blue keys over black
//! bars.

use ratatui::style::Color;

use crate::border_glyphs::BorderGlyphSet;

/// The hue step between two clients whose indexes differ by one, in degrees:
/// 360° × (2 − φ), where φ is the golden ratio.
const GOLDEN_ANGLE_DEGREES: f64 = 137.507_764_050_037_85;

/// The contrast ratio against the bar background that a client's fill color
/// reaches at least.
const MINIMUM_CLIENT_FILL_CONTRAST_RATIO: f64 = 3.0;

/// The contrast ratio that chrome text of a computed color reaches at least
/// against its background.
const MINIMUM_TEXT_CONTRAST_RATIO: f64 = 4.5;

/// The colors a viewer's terminal shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorDepth {
    /// 24-bit colors.
    #[default]
    TrueColor,
    /// The indexes 16 to 255 of the 256-color palette.
    Palette256,
    /// The indexes 0 to 15.
    Palette16,
}

/// The colors of the indexes 0 to 15 as xterm draws them by default. A terminal
/// may draw its own.
const BASE_PALETTE_COLORS: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00),
    (0xcd, 0x00, 0x00),
    (0x00, 0xcd, 0x00),
    (0xcd, 0xcd, 0x00),
    (0x00, 0x00, 0xee),
    (0xcd, 0x00, 0xcd),
    (0x00, 0xcd, 0xcd),
    (0xe5, 0xe5, 0xe5),
    (0x7f, 0x7f, 0x7f),
    (0xff, 0x00, 0x00),
    (0x00, 0xff, 0x00),
    (0xff, 0xff, 0x00),
    (0x5c, 0x5c, 0xff),
    (0xff, 0x00, 0xff),
    (0x00, 0xff, 0xff),
    (0xff, 0xff, 0xff),
];

/// The colors one attached client draws in: the number chip in the tab strip
/// and the cursor marker in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientColor {
    /// The background of the chip and of the marker cell.
    pub fill_color: Color,
    /// The text over `fill_color`: black or white.
    pub text_color: Color,
}

/// How the viewer's chrome looks: every color the renderer's chrome styles draw
/// with, and the corners of its boxes. The style helper functions in
/// [`crate::render`] and the statusline module are the only places chrome picks
/// a color, and each reads its colors from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// The first chrome color, as `(r, g, b)` channels: the fill of the active
    /// tab and of a key cap, and the mode headings of the keybinding hint
    /// popup.
    pub ramp_start: (u8, u8, u8),
    /// The second chrome color, as `(r, g, b)` channels: the keys, the buttons
    /// and the mode tag.
    pub ramp_end: (u8, u8, u8),
    /// Text color over a block filled with a ramp color.
    pub ramp_block_text_color: Color,
    /// Plain text on the surface.
    pub dimmed_ramp_text_color: Color,
    /// The in-progress accent: marks the chords
    /// already pressed in a pending key sequence.
    pub accent_color: Color,
    /// Text color over an accent block.
    pub accent_block_text_color: Color,
    /// Border of the focused pane.
    pub focused_border_color: Color,
    /// Border of unfocused panes.
    pub unfocused_border_color: Color,
    /// Border of the pane the pointer is hovering over — the pane the wheel
    /// scrolls.
    pub hover_border_color: Color,
    /// The marker of a pane that waits for a person: its border, the `●` of
    /// its tab, the statusline's `N waiting` and its floating
    /// pane's tray tile.
    pub attention_border_color: Color,
    /// Text of a collapsed stack member's header strip.
    pub stack_header_text_color: Color,
    /// Background of a collapsed stack member's header strip.
    pub stack_header_background_color: Color,
    /// Background of the cells a pane's grid does not cover.
    pub letterbox_color: Color,
    /// Background filling koshi's own two rows whole: the tab bar on top and
    /// the statusline on the bottom, as `(r, g, b)` channels.
    pub bar_background_color: (u8, u8, u8),
    /// The corners of every bordered box.
    pub border_glyph_set: BorderGlyphSet,
    /// The colors the viewer's terminal shows. [`Theme::reduce_colors`] sets
    /// it.
    pub color_depth: ColorDepth,
}

impl Default for Theme {
    /// The stock koshi chrome: light purple and light blue over black bars,
    /// with a pink mark for pressed keys. Field-for-field the same colors as
    /// `koshi_config::types::ColorPalette::default`: an unthemed frame and a
    /// default-config frame paint identically.
    fn default() -> Self {
        Self {
            ramp_start: (0xd0, 0xa5, 0xff),
            ramp_end: (0x7d, 0xbc, 0xff),
            ramp_block_text_color: Color::Rgb(0x12, 0x09, 0x1f),
            dimmed_ramp_text_color: Color::Rgb(0xf0, 0xec, 0xfa),
            accent_color: Color::Rgb(0xf5, 0xc2, 0xff),
            accent_block_text_color: Color::Rgb(0x1e, 0x10, 0x33),
            focused_border_color: Color::Rgb(0x00, 0xaf, 0xd7),
            unfocused_border_color: Color::Rgb(0x58, 0x58, 0x58),
            hover_border_color: Color::Rgb(0xaf, 0x5f, 0xff),
            attention_border_color: Color::Rgb(0xff, 0xaf, 0x00),
            stack_header_text_color: Color::Rgb(0xf4, 0xf1, 0xfa),
            stack_header_background_color: Color::Rgb(0x30, 0x0f, 0x4a),
            letterbox_color: Color::Rgb(0x00, 0x00, 0x00),
            bar_background_color: (0x00, 0x00, 0x00),
            border_glyph_set: BorderGlyphSet::Rounded,
            color_depth: ColorDepth::TrueColor,
        }
    }
}

impl Theme {
    /// The background of the two rows: `bar-bg`.
    #[must_use]
    pub fn get_surface_color(&self) -> Color {
        match self.color_depth {
            ColorDepth::TrueColor => Color::from(self.bar_background_color),
            depth => Color::Indexed(find_palette_index(depth, self.bar_background_color, None)),
        }
    }

    /// Plain text on the surface: `on-ramp-dim`, made readable
    /// ([`Theme::compute_readable_color`]).
    #[must_use]
    pub fn compute_text_color(&self) -> Color {
        self.compute_readable_color(self.dimmed_ramp_text_color)
    }

    /// Quiet text on the surface, and the folder in a pane's top border:
    /// `border-unfocused`, made readable ([`Theme::compute_readable_color`]).
    #[must_use]
    pub fn compute_quiet_text_color(&self) -> Color {
        self.compute_readable_color(self.unfocused_border_color)
    }

    /// The fill of the active tab: `ramp-start`, made readable
    /// ([`Theme::compute_readable_color`]).
    #[must_use]
    pub fn compute_accent_color(&self) -> Color {
        let (red_channel, green_channel, blue_channel) = self.ramp_start;
        self.compute_readable_color(Color::Rgb(red_channel, green_channel, blue_channel))
    }

    /// The bright text of a key, a button and the mode tag: `ramp-end`, made
    /// readable ([`Theme::compute_readable_color`]).
    #[must_use]
    pub fn compute_key_color(&self) -> Color {
        let (red_channel, green_channel, blue_channel) = self.ramp_end;
        self.compute_readable_color(Color::Rgb(red_channel, green_channel, blue_channel))
    }

    /// `ramp-start` as the theme gives it, at the theme's color depth.
    #[must_use]
    pub fn get_ramp_start_color(&self) -> Color {
        self.convert_fill_color(self.ramp_start)
    }

    /// `ramp-end` as the theme gives it, at the theme's color depth.
    #[must_use]
    pub fn get_ramp_end_color(&self) -> Color {
        self.convert_fill_color(self.ramp_end)
    }

    /// The text color over a block filled with `fill_color`:
    /// `preferred_color` when it has a contrast ratio of 4.5:1 or more against
    /// the fill, else black or white, whichever has the higher ratio. A color
    /// with no RGB channels leaves `preferred_color`.
    #[must_use]
    pub fn compute_fill_text_color(&self, fill_color: Color, preferred_color: Color) -> Color {
        let (Some(fill_channels), Some(preferred_channels)) = (
            get_color_channels(fill_color),
            get_color_channels(preferred_color),
        ) else {
            return preferred_color;
        };
        let fill_luminance = compute_relative_luminance(fill_channels);
        let preferred_ratio = compute_contrast_ratio(
            compute_relative_luminance(preferred_channels),
            fill_luminance,
        );
        if preferred_ratio >= MINIMUM_TEXT_CONTRAST_RATIO {
            return preferred_color;
        }
        let black_or_white = if compute_contrast_ratio(0.0, fill_luminance)
            >= compute_contrast_ratio(1.0, fill_luminance)
        {
            (0x00, 0x00, 0x00)
        } else {
            (0xff, 0xff, 0xff)
        };
        self.convert_fill_color(black_or_white)
    }

    /// `color_channels` as a color at the theme's color depth: the color
    /// itself, else the nearest palette index.
    #[must_use]
    pub(crate) fn convert_fill_color(&self, color_channels: (u8, u8, u8)) -> Color {
        match self.color_depth {
            ColorDepth::TrueColor => Color::from(color_channels),
            depth => Color::Indexed(find_palette_index(depth, color_channels, None)),
        }
    }

    /// Turn every color of the theme into one that a terminal of
    /// `color_depth` shows, and set [`color_depth`](Theme::color_depth).
    /// [`ColorDepth::TrueColor`] changes no color.
    ///
    /// A background becomes the nearest palette color. A color drawn over a
    /// background becomes the nearest palette color that keeps the contrast
    /// ratio it has against that background, or 4.5:1 when it has more.
    pub fn reduce_colors(&mut self, color_depth: ColorDepth) {
        self.color_depth = color_depth;
        if color_depth == ColorDepth::TrueColor {
            return;
        }
        let bar_background_color = self.bar_background_color;
        let reduce_over = |color: Color, background: (u8, u8, u8)| {
            let Some(color_channels) = get_color_channels(color) else {
                return color;
            };
            let reduced_background =
                find_palette_color(find_palette_index(color_depth, background, None));
            let kept_ratio = compute_contrast_ratio(
                compute_relative_luminance(color_channels),
                compute_relative_luminance(background),
            )
            .min(MINIMUM_TEXT_CONTRAST_RATIO);
            Color::Indexed(find_palette_index(
                color_depth,
                color_channels,
                Some((reduced_background, kept_ratio)),
            ))
        };
        let reduce_fill = |color: Color| match get_color_channels(color) {
            Some(color_channels) => {
                Color::Indexed(find_palette_index(color_depth, color_channels, None))
            }
            None => color,
        };
        for text_color in [
            &mut self.dimmed_ramp_text_color,
            &mut self.accent_color,
            &mut self.focused_border_color,
            &mut self.unfocused_border_color,
            &mut self.hover_border_color,
            &mut self.attention_border_color,
        ] {
            *text_color = reduce_over(*text_color, bar_background_color);
        }
        if let Some(stack_header_background) =
            get_color_channels(self.stack_header_background_color)
        {
            self.stack_header_text_color =
                reduce_over(self.stack_header_text_color, stack_header_background);
        }
        for fill_color in [
            &mut self.ramp_block_text_color,
            &mut self.accent_block_text_color,
            &mut self.stack_header_background_color,
            &mut self.letterbox_color,
        ] {
            *fill_color = reduce_fill(*fill_color);
        }
    }

    /// The colors of the client whose index is `color_index`.
    ///
    /// The fill color is an HSL color at full saturation. Its hue is
    /// `color_index` times 137.508° (the golden angle), modulo 360°. Its
    /// lightness is the first of 50%, 51%, … 99% that has a contrast ratio of
    /// 3:1 or more against [`bar_background_color`](Theme::bar_background_color),
    /// and 100% (white) when none has. On a bar that has a higher contrast
    /// ratio against black than against white, the steps go down instead:
    /// 50%, 49%, … 1%, then 0% (black). The text is black or white, whichever
    /// has the higher contrast ratio against the fill, which is 4.58:1 at
    /// least. A contrast ratio is `(L1 + 0.05) / (L2 + 0.05)` over the WCAG
    /// relative luminances of the lighter and the darker color.
    ///
    /// Example: over the default black bar, index `0` is `#ff0000` with
    /// black text, index `2` is `#9500ff` with white text, and over the bar
    /// `#eff1f5`, index `1` is `#009e2e` with black text.
    #[must_use]
    pub fn compute_client_color(&self, color_index: u32) -> ClientColor {
        let hue_degrees = (f64::from(color_index) * GOLDEN_ANGLE_DEGREES) % 360.0;
        let bar_luminance = compute_relative_luminance(self.bar_background_color);
        let is_white_side_legible = compute_contrast_ratio(1.0, bar_luminance)
            >= compute_contrast_ratio(0.0, bar_luminance);
        let fill_rgb = (0..50_u8)
            .map(|lightness_step| {
                if is_white_side_legible {
                    50 + lightness_step
                } else {
                    50 - lightness_step
                }
            })
            .map(|lightness_percentage| convert_hsl_to_rgb(hue_degrees, lightness_percentage))
            .find(|fill_rgb| {
                compute_contrast_ratio(compute_relative_luminance(*fill_rgb), bar_luminance)
                    >= MINIMUM_CLIENT_FILL_CONTRAST_RATIO
            })
            .unwrap_or(if is_white_side_legible {
                (0xff, 0xff, 0xff)
            } else {
                (0x00, 0x00, 0x00)
            });
        let fill_luminance = compute_relative_luminance(fill_rgb);
        let text_color = if compute_contrast_ratio(0.0, fill_luminance)
            >= compute_contrast_ratio(1.0, fill_luminance)
        {
            (0x00, 0x00, 0x00)
        } else {
            (0xff, 0xff, 0xff)
        };
        let fill_color = self.convert_fill_color(fill_rgb);
        ClientColor {
            fill_color,
            text_color: self
                .compute_fill_text_color(fill_color, self.convert_fill_color(text_color)),
        }
    }

    /// `color` when it has a contrast ratio of 4.5:1 or more against the
    /// surface. Otherwise the first mix of it with white in steps of 1% that
    /// does, or with black on a surface that has a higher contrast ratio
    /// against black. At a palette depth, the nearest palette color to that
    /// mix that reaches 4.5:1 against the palette's surface. A color with no
    /// RGB channels stays as it is.
    ///
    /// Example: over black, `#585858` (2.95:1) gives `#767676` or a shade
    /// next to it, and `#ffaf00` stays.
    #[must_use]
    pub fn compute_readable_color(&self, color: Color) -> Color {
        let Some((red_channel, green_channel, blue_channel)) = get_color_channels(color) else {
            return color;
        };
        let bar_luminance = compute_relative_luminance(self.bar_background_color);
        let target_channel: u8 = if compute_contrast_ratio(1.0, bar_luminance)
            >= compute_contrast_ratio(0.0, bar_luminance)
        {
            255
        } else {
            0
        };
        let mix_channel = |channel: u8, percentage: u16| {
            let mixed =
                u16::from(channel) * (100 - percentage) + u16::from(target_channel) * percentage;
            (mixed / 100) as u8
        };
        let readable_channels = (0..=100)
            .map(|percentage| {
                (
                    mix_channel(red_channel, percentage),
                    mix_channel(green_channel, percentage),
                    mix_channel(blue_channel, percentage),
                )
            })
            .find(|mixed_channels| {
                compute_contrast_ratio(compute_relative_luminance(*mixed_channels), bar_luminance)
                    >= MINIMUM_TEXT_CONTRAST_RATIO
            });
        let Some(readable_channels) = readable_channels else {
            return color;
        };
        match self.color_depth {
            ColorDepth::TrueColor => Color::from(readable_channels),
            depth => {
                let surface_channels =
                    find_palette_color(find_palette_index(depth, self.bar_background_color, None));
                Color::Indexed(find_palette_index(
                    depth,
                    readable_channels,
                    Some((surface_channels, MINIMUM_TEXT_CONTRAST_RATIO)),
                ))
            }
        }
    }
}

/// The color of the 256-color palette index `palette_index`, as xterm draws it
/// by default.
fn find_palette_color(palette_index: u8) -> (u8, u8, u8) {
    let compute_cube_channel = |step: u8| if step == 0 { 0 } else { 55 + step * 40 };
    match palette_index {
        0..=15 => BASE_PALETTE_COLORS[usize::from(palette_index)],
        16..=231 => {
            let cube_index = palette_index - 16;
            (
                compute_cube_channel(cube_index / 36),
                compute_cube_channel(cube_index / 6 % 6),
                compute_cube_channel(cube_index % 6),
            )
        }
        232..=255 => {
            let grey_channel = 8 + (palette_index - 232) * 10;
            (grey_channel, grey_channel, grey_channel)
        }
    }
}

/// The palette index of `color_depth` nearest to `color_channels`. With
/// `required_contrast`, a background and a ratio, the nearest index among those
/// that reach the ratio against the background, and the index of the highest
/// ratio when none does.
fn find_palette_index(
    color_depth: ColorDepth,
    color_channels: (u8, u8, u8),
    required_contrast: Option<((u8, u8, u8), f64)>,
) -> u8 {
    let palette_indexes = match color_depth {
        ColorDepth::Palette16 => 0..=15_u8,
        ColorDepth::TrueColor | ColorDepth::Palette256 => 16..=255_u8,
    };
    let compute_distance = |palette_index: &u8| {
        let (red_channel, green_channel, blue_channel) = find_palette_color(*palette_index);
        let square = |first: u8, second: u8| u32::from(first.abs_diff(second)).pow(2);
        square(red_channel, color_channels.0)
            + square(green_channel, color_channels.1)
            + square(blue_channel, color_channels.2)
    };
    let nearest_index = match required_contrast {
        None => palette_indexes.clone().min_by_key(compute_distance),
        Some((background_channels, minimum_ratio)) => {
            let background_luminance = compute_relative_luminance(background_channels);
            let compute_ratio = |palette_index: u8| {
                compute_contrast_ratio(
                    compute_relative_luminance(find_palette_color(palette_index)),
                    background_luminance,
                )
            };
            palette_indexes
                .clone()
                .filter(|palette_index| compute_ratio(*palette_index) >= minimum_ratio)
                .min_by_key(compute_distance)
                .or_else(|| {
                    palette_indexes.clone().max_by(|first_index, second_index| {
                        compute_ratio(*first_index).total_cmp(&compute_ratio(*second_index))
                    })
                })
        }
    };
    nearest_index.expect("a palette holds at least one index")
}

/// The RGB channels of `color`: its own, or those of its palette index
/// ([`find_palette_color`]). `None` for every other color.
pub(crate) fn get_color_channels(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(red_channel, green_channel, blue_channel) => {
            Some((red_channel, green_channel, blue_channel))
        }
        Color::Indexed(palette_index) => Some(find_palette_color(palette_index)),
        _ => None,
    }
}

/// The sRGB color of hue `hue_degrees` (0 to 360), full saturation and
/// lightness `lightness_percentage` (0 to 100), by the HSL to sRGB conversion
/// of CSS Color 4, each channel rounded to the nearest of 0 to 255. Hue `0` at
/// `50` is `(255, 0, 0)`, hue `240` at `60` is `(51, 51, 255)`, and any
/// hue at `100` is `(255, 255, 255)`.
pub(crate) fn convert_hsl_to_rgb(hue_degrees: f64, lightness_percentage: u8) -> (u8, u8, u8) {
    let lightness = f64::from(lightness_percentage) / 100.0;
    let chroma_half = lightness.min(1.0 - lightness);
    let compute_channel = |channel_offset: f64| {
        let hue_position = (channel_offset + hue_degrees / 30.0) % 12.0;
        let channel_fraction = lightness
            - chroma_half
                * (hue_position - 3.0)
                    .min(9.0 - hue_position)
                    .clamp(-1.0, 1.0);
        (channel_fraction * 255.0).round() as u8
    };
    (
        compute_channel(0.0),
        compute_channel(8.0),
        compute_channel(4.0),
    )
}

/// The WCAG relative luminance of an sRGB color, from `0.0` (black) to
/// `1.0` (white): `0.2126 R + 0.7152 G + 0.0722 B` over the linear channels,
/// where a channel `c` of `0.0` to `1.0` is `c / 12.92` up to `0.04045` and
/// `((c + 0.055) / 1.055)^2.4` above it. `(255, 0, 0)` gives `0.2126`.
pub(crate) fn compute_relative_luminance(
    (red_channel, green_channel, blue_channel): (u8, u8, u8),
) -> f64 {
    let linearize_channel = |channel_value: u8| {
        let channel_fraction = f64::from(channel_value) / 255.0;
        if channel_fraction <= 0.04045 {
            channel_fraction / 12.92
        } else {
            ((channel_fraction + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linearize_channel(red_channel)
        + 0.7152 * linearize_channel(green_channel)
        + 0.0722 * linearize_channel(blue_channel)
}

/// The WCAG contrast ratio of two relative luminances, from `1.0` to `21.0`:
/// `(L1 + 0.05) / (L2 + 0.05)` with `L1` the larger. White against black
/// gives `21.0`, in either order.
pub(crate) fn compute_contrast_ratio(first_luminance: f64, second_luminance: f64) -> f64 {
    let lighter_luminance = first_luminance.max(second_luminance);
    let darker_luminance = first_luminance.min(second_luminance);
    (lighter_luminance + 0.05) / (darker_luminance + 0.05)
}

#[cfg(test)]
mod tests;
