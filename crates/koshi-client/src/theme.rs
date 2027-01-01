//! Turning a viewer's configured palette into the colors it paints with.
//!
//! A config theme names each chrome role as `#RRGGBB` text, and the renderer
//! paints truecolor values. [`resolve_theme`] converts one into the other once
//! each time a viewer's config loads or reloads.

use koshi_config::types::{RgbColor, ThemeConfig};
use koshi_renderer::border_glyphs::BorderGlyphSet;
use koshi_renderer::theme::{ColorDepth, Theme};
use ratatui::style::Color;

#[cfg(test)]
mod tests;

/// Resolve a config theme into the renderer [`Theme`] a viewer paints with:
/// each palette role's `#RRGGBB` value becomes the matching truecolor field,
/// the boxes have rounded corners and the color depth is 24-bit.
/// For example, a theme with `ramp_start "#ff0000"` yields a `Theme` whose
/// active tab paints red. Resolving the default config theme yields
/// exactly [`Theme::default`].
#[must_use]
pub fn resolve_theme(theme_config: &ThemeConfig) -> Theme {
    let theme_colors = &theme_config.colors;
    Theme {
        ramp_start: extract_rgb_channels(theme_colors.ramp_start),
        ramp_end: extract_rgb_channels(theme_colors.ramp_end),
        ramp_block_text_color: convert_rgb_color(theme_colors.on_ramp),
        dimmed_ramp_text_color: convert_rgb_color(theme_colors.on_ramp_dim),
        accent_color: convert_rgb_color(theme_colors.accent),
        accent_block_text_color: convert_rgb_color(theme_colors.on_accent),
        focused_border_color: convert_rgb_color(theme_colors.border_focused),
        unfocused_border_color: convert_rgb_color(theme_colors.border_unfocused),
        hover_border_color: convert_rgb_color(theme_colors.border_hover),
        attention_border_color: convert_rgb_color(theme_colors.border_attention),
        stack_header_text_color: convert_rgb_color(theme_colors.stack_header_fg),
        stack_header_background_color: convert_rgb_color(theme_colors.stack_header_bg),
        letterbox_color: convert_rgb_color(theme_colors.letterbox),
        bar_background_color: extract_rgb_channels(theme_colors.bar_bg),
        border_glyph_set: BorderGlyphSet::default(),
        color_depth: ColorDepth::default(),
    }
}

/// A config color's `(r, g, b)` channels, for the theme's ramp endpoints and
/// its bar background.
fn extract_rgb_channels(rgb_color: RgbColor) -> (u8, u8, u8) {
    (rgb_color.red, rgb_color.green, rgb_color.blue)
}

/// A config color as a ratatui truecolor.
fn convert_rgb_color(rgb_color: RgbColor) -> Color {
    Color::Rgb(rgb_color.red, rgb_color.green, rgb_color.blue)
}
