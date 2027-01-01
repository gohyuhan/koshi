//! Tests for the chrome theme: the color roles and their contrast ratios over
//! every shipped theme at every color depth, the reduction to a palette, the
//! client colors, and the stock palette the default theme carries.

use super::*;

use std::ops::Range;
use std::path::Path;

use koshi_config::layer::ConfigLayers;
use koshi_config::theme::parse_theme;
use koshi_config::types::{ColorPalette, RgbColor};

#[test]
fn the_default_theme_is_the_config_crates_default_palette() {
    let theme = Theme::default();
    let palette = ColorPalette::default();
    let to_ratatui_rgb_color = |color: RgbColor| Color::Rgb(color.red, color.green, color.blue);
    let extract_rgb_channels = |color: RgbColor| (color.red, color.green, color.blue);

    assert_eq!(theme.ramp_start, extract_rgb_channels(palette.ramp_start));
    assert_eq!(theme.ramp_end, extract_rgb_channels(palette.ramp_end));
    assert_eq!(
        theme.ramp_block_text_color,
        to_ratatui_rgb_color(palette.on_ramp)
    );
    assert_eq!(
        theme.dimmed_ramp_text_color,
        to_ratatui_rgb_color(palette.on_ramp_dim)
    );
    assert_eq!(theme.accent_color, to_ratatui_rgb_color(palette.accent));
    assert_eq!(
        theme.accent_block_text_color,
        to_ratatui_rgb_color(palette.on_accent)
    );
    assert_eq!(
        theme.focused_border_color,
        to_ratatui_rgb_color(palette.border_focused)
    );
    assert_eq!(
        theme.unfocused_border_color,
        to_ratatui_rgb_color(palette.border_unfocused)
    );
    assert_eq!(
        theme.hover_border_color,
        to_ratatui_rgb_color(palette.border_hover)
    );
    assert_eq!(
        theme.stack_header_text_color,
        to_ratatui_rgb_color(palette.stack_header_fg)
    );
    assert_eq!(
        theme.stack_header_background_color,
        to_ratatui_rgb_color(palette.stack_header_bg)
    );
    assert_eq!(
        theme.letterbox_color,
        to_ratatui_rgb_color(palette.letterbox)
    );
    assert_eq!(
        Color::from(theme.bar_background_color),
        to_ratatui_rgb_color(palette.bar_bg)
    );
}

#[test]
fn every_default_color_is_exact() {
    let theme = Theme::default();
    assert_eq!(theme.ramp_block_text_color, Color::Rgb(0x12, 0x09, 0x1f));
    assert_eq!(theme.dimmed_ramp_text_color, Color::Rgb(0xf0, 0xec, 0xfa));
    assert_eq!(theme.accent_color, Color::Rgb(0xf5, 0xc2, 0xff));
    assert_eq!(theme.accent_block_text_color, Color::Rgb(0x1e, 0x10, 0x33));
    assert_eq!(theme.focused_border_color, Color::Rgb(0x00, 0xaf, 0xd7));
    assert_eq!(theme.unfocused_border_color, Color::Rgb(0x58, 0x58, 0x58));
    assert_eq!(theme.hover_border_color, Color::Rgb(0xaf, 0x5f, 0xff));
    assert_eq!(theme.stack_header_text_color, Color::Rgb(0xf4, 0xf1, 0xfa));
    assert_eq!(
        theme.stack_header_background_color,
        Color::Rgb(0x30, 0x0f, 0x4a)
    );
    assert_eq!(theme.letterbox_color, Color::Rgb(0x00, 0x00, 0x00));
    assert_eq!(theme.bar_background_color, (0x00, 0x00, 0x00));
}

// --- client colors -----------------------------------------------------------

const BLACK_TEXT_COLOR: Color = Color::Rgb(0x00, 0x00, 0x00);
const WHITE_TEXT_COLOR: Color = Color::Rgb(0xff, 0xff, 0xff);

/// The `(fill, text)` colors of each client index of `color_indexes` over
/// the bar of `theme`.
fn list_client_colors(theme: &Theme, color_indexes: Range<u32>) -> Vec<(Color, Color)> {
    color_indexes
        .map(|color_index| {
            let client_color = theme.compute_client_color(color_index);
            (client_color.fill_color, client_color.text_color)
        })
        .collect()
}

#[test]
fn over_the_default_black_bar_the_first_twelve_clients_take_these_exact_colors() {
    assert_eq!(
        list_client_colors(&Theme::default(), 0..12),
        vec![
            (Color::Rgb(0xff, 0x00, 0x00), BLACK_TEXT_COLOR),
            (Color::Rgb(0x00, 0xff, 0x4a), BLACK_TEXT_COLOR),
            (Color::Rgb(0x95, 0x00, 0xff), WHITE_TEXT_COLOR),
            (Color::Rgb(0xff, 0xdf, 0x00), BLACK_TEXT_COLOR),
            (Color::Rgb(0x00, 0xd4, 0xff), BLACK_TEXT_COLOR),
            (Color::Rgb(0xff, 0x00, 0x8a), BLACK_TEXT_COLOR),
            (Color::Rgb(0x40, 0xff, 0x00), BLACK_TEXT_COLOR),
            (Color::Rgb(0x3c, 0x33, 0xff), WHITE_TEXT_COLOR),
            (Color::Rgb(0xff, 0x55, 0x00), BLACK_TEXT_COLOR),
            (Color::Rgb(0x00, 0xff, 0xa0), BLACK_TEXT_COLOR),
            (Color::Rgb(0xea, 0x00, 0xff), BLACK_TEXT_COLOR),
            (Color::Rgb(0xca, 0xff, 0x00), BLACK_TEXT_COLOR),
        ]
    );
}

#[test]
fn over_a_light_bar_a_fill_below_three_to_one_steps_darker_until_it_reaches_it() {
    let light_bar_theme = Theme {
        bar_background_color: (0xef, 0xf1, 0xf5),
        ..Theme::default()
    };

    assert_eq!(
        list_client_colors(&light_bar_theme, 0..6),
        vec![
            (Color::Rgb(0xff, 0x00, 0x00), BLACK_TEXT_COLOR),
            (Color::Rgb(0x00, 0x9e, 0x2e), BLACK_TEXT_COLOR),
            (Color::Rgb(0x95, 0x00, 0xff), WHITE_TEXT_COLOR),
            (Color::Rgb(0x9e, 0x8a, 0x00), BLACK_TEXT_COLOR),
            (Color::Rgb(0x00, 0x95, 0xb3), BLACK_TEXT_COLOR),
            (Color::Rgb(0xff, 0x00, 0x8a), BLACK_TEXT_COLOR),
        ]
    );
}

#[test]
fn convert_hsl_to_rgb_gives_the_css_color_at_full_saturation() {
    assert_eq!(convert_hsl_to_rgb(0.0, 50), (255, 0, 0));
    assert_eq!(convert_hsl_to_rgb(240.0, 60), (51, 51, 255));
    assert_eq!(convert_hsl_to_rgb(77.0, 100), (255, 255, 255));
    assert_eq!(convert_hsl_to_rgb(120.0, 0), (0, 0, 0));
}

#[test]
fn relative_luminance_and_contrast_ratio_give_the_wcag_values() {
    assert_eq!(compute_relative_luminance((255, 0, 0)), 0.2126);
    assert_eq!(compute_relative_luminance((0, 0, 0)), 0.0);
    assert_eq!(compute_contrast_ratio(1.0, 0.0), 21.0);
    assert_eq!(compute_contrast_ratio(0.0, 1.0), 21.0);
}

/// The bar background of the default palette and of every theme in
/// `themes-example/`, each with its file name.
fn list_shipped_bar_background_colors() -> Vec<(String, (u8, u8, u8))> {
    let default_bar_background_color = ColorPalette::default().bar_bg;
    let mut bar_background_colors = vec![(
        "the default palette".to_string(),
        (
            default_bar_background_color.red,
            default_bar_background_color.green,
            default_bar_background_color.blue,
        ),
    )];
    let themes_directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../themes-example");
    for theme_directory_entry in
        std::fs::read_dir(&themes_directory).expect("themes-example directory exists")
    {
        let theme_path = theme_directory_entry
            .expect("readable directory entry")
            .path();
        if theme_path
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("kdl")
        {
            continue;
        }
        let theme_file_name = theme_path
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned();
        let theme_source_text =
            std::fs::read_to_string(&theme_path).expect("theme file is readable");
        let (parsed_theme, _) =
            parse_theme(&theme_path, &theme_source_text).unwrap_or_else(|parse_error| {
                panic!("{theme_file_name} does not parse: {parse_error}")
            });
        let bar_background_color = parsed_theme
            .colors
            .and_then(|colors| colors.bar_bg)
            .unwrap_or_else(|| panic!("{theme_file_name} does not set `bar-bg`"));
        bar_background_colors.push((
            theme_file_name,
            (
                bar_background_color.red,
                bar_background_color.green,
                bar_background_color.blue,
            ),
        ));
    }
    bar_background_colors
}

#[test]
fn over_every_shipped_bar_the_first_hundred_clients_reach_three_to_one_fill_and_four_and_a_half_to_one_text(
) {
    let bar_background_colors = list_shipped_bar_background_colors();
    assert_eq!(bar_background_colors.len(), 26);
    for (theme_name, bar_background_color) in bar_background_colors {
        let theme = Theme {
            bar_background_color,
            ..Theme::default()
        };
        let bar_luminance = compute_relative_luminance(bar_background_color);
        for color_index in 0..100 {
            let client_color = theme.compute_client_color(color_index);
            let fill_luminance = compute_relative_luminance(
                get_color_channels(client_color.fill_color).expect("a fill has RGB channels"),
            );
            let fill_contrast_ratio = compute_contrast_ratio(fill_luminance, bar_luminance);
            assert!(
                fill_contrast_ratio >= 3.0,
                "client {color_index} over {theme_name}: fill {:?} has {fill_contrast_ratio:.3}:1",
                client_color.fill_color
            );
            let text_contrast_ratio = compute_contrast_ratio(
                compute_relative_luminance(
                    get_color_channels(client_color.text_color).expect("a text color has RGB"),
                ),
                fill_luminance,
            );
            assert!(
                text_contrast_ratio >= 4.5,
                "client {color_index} over {theme_name}: text {:?} on fill {:?} has {text_contrast_ratio:.3}:1",
                client_color.text_color,
                client_color.fill_color
            );
        }
    }
}

/// The default palette and every theme of `themes-example/`, each with its
/// file name, as the renderer themes a viewer paints with.
fn list_shipped_themes() -> Vec<(String, Theme)> {
    let themes_directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../themes-example");
    let mut theme_palettes = vec![("the default palette".to_string(), ColorPalette::default())];
    for theme_directory_entry in
        std::fs::read_dir(&themes_directory).expect("themes-example directory exists")
    {
        let theme_path = theme_directory_entry
            .expect("readable directory entry")
            .path();
        if theme_path
            .extension()
            .is_none_or(|extension| extension != "kdl")
        {
            continue;
        }
        let theme_source_text =
            std::fs::read_to_string(&theme_path).expect("theme file is readable");
        let (parsed_theme, _) =
            parse_theme(&theme_path, &theme_source_text).expect("the theme parses");
        let client_config = ConfigLayers::from_config_file_layers(None, Some(parsed_theme), None)
            .resolve_effective_client_config();
        theme_palettes.push((theme_path.display().to_string(), client_config.theme.colors));
    }
    assert_eq!(theme_palettes.len(), 26);

    let as_channels = |color: RgbColor| (color.red, color.green, color.blue);
    let as_color = |color: RgbColor| Color::Rgb(color.red, color.green, color.blue);
    theme_palettes
        .into_iter()
        .map(|(theme_name, colors)| {
            let theme = Theme {
                ramp_start: as_channels(colors.ramp_start),
                ramp_end: as_channels(colors.ramp_end),
                ramp_block_text_color: as_color(colors.on_ramp),
                dimmed_ramp_text_color: as_color(colors.on_ramp_dim),
                accent_color: as_color(colors.accent),
                accent_block_text_color: as_color(colors.on_accent),
                focused_border_color: as_color(colors.border_focused),
                unfocused_border_color: as_color(colors.border_unfocused),
                hover_border_color: as_color(colors.border_hover),
                attention_border_color: as_color(colors.border_attention),
                stack_header_text_color: as_color(colors.stack_header_fg),
                stack_header_background_color: as_color(colors.stack_header_bg),
                letterbox_color: as_color(colors.letterbox),
                bar_background_color: as_channels(colors.bar_bg),
                ..Theme::default()
            };
            (theme_name, theme)
        })
        .collect()
}

/// The contrast ratio of two colors that hold RGB channels or a palette index.
fn compute_color_ratio(first_color: Color, second_color: Color) -> f64 {
    let compute_luminance = |color: Color| {
        compute_relative_luminance(get_color_channels(color).expect("a color with channels"))
    };
    compute_contrast_ratio(
        compute_luminance(first_color),
        compute_luminance(second_color),
    )
}

#[test]
fn every_shipped_theme_keeps_the_contrast_rule_at_every_color_depth() {
    for color_depth in [
        ColorDepth::TrueColor,
        ColorDepth::Palette256,
        ColorDepth::Palette16,
    ] {
        for (theme_name, mut theme) in list_shipped_themes() {
            theme.reduce_colors(color_depth);
            let surface_color = theme.get_surface_color();
            let accent_color = theme.compute_accent_color();
            let pressed_key_color = theme.compute_readable_color(theme.accent_color);
            let attention_color = theme.compute_readable_color(theme.attention_border_color);
            for (pair_name, color, background_color, minimum_ratio) in [
                ("text", theme.compute_text_color(), surface_color, 4.5),
                (
                    "quiet text",
                    theme.compute_quiet_text_color(),
                    surface_color,
                    4.5,
                ),
                ("key", theme.compute_key_color(), surface_color, 4.5),
                ("waiting text and mark", attention_color, surface_color, 4.5),
                ("active tab block", accent_color, surface_color, 3.0),
                (
                    "active tab text",
                    theme.compute_fill_text_color(accent_color, theme.ramp_block_text_color),
                    accent_color,
                    4.5,
                ),
                ("pressed key block", pressed_key_color, surface_color, 3.0),
                (
                    "pressed key text",
                    theme.compute_fill_text_color(pressed_key_color, theme.accent_block_text_color),
                    pressed_key_color,
                    4.5,
                ),
                (
                    "focused border",
                    theme.focused_border_color,
                    surface_color,
                    3.0,
                ),
            ] {
                let ratio = compute_color_ratio(color, background_color);
                assert!(
                    ratio >= minimum_ratio,
                    "{pair_name} of {theme_name} at {color_depth:?}: {ratio:.3}:1"
                );
            }
        }
    }
}

#[test]
fn a_256_color_theme_draws_only_the_fixed_indexes() {
    let mut theme = Theme::default();
    theme.reduce_colors(ColorDepth::Palette256);
    let client_color = theme.compute_client_color(0);

    for color in [
        theme.get_surface_color(),
        theme.compute_text_color(),
        theme.compute_accent_color(),
        theme.focused_border_color,
        theme.unfocused_border_color,
        theme.letterbox_color,
        client_color.fill_color,
        client_color.text_color,
    ] {
        assert!(
            matches!(color, Color::Indexed(palette_index) if palette_index >= 16),
            "{color:?}"
        );
    }
    // Black, `#00afd7` and `#ff0000` are colors of the 256-color cube.
    assert_eq!(theme.get_surface_color(), Color::Indexed(16));
    assert_eq!(theme.focused_border_color, Color::Indexed(38));
    assert_eq!(client_color.fill_color, Color::Indexed(196));
}

#[test]
fn a_16_color_theme_draws_only_the_first_sixteen_indexes() {
    let mut theme = Theme::default();
    theme.reduce_colors(ColorDepth::Palette16);

    for color in [
        theme.get_surface_color(),
        theme.compute_text_color(),
        theme.compute_quiet_text_color(),
        theme.compute_accent_color(),
        theme.compute_key_color(),
        theme.focused_border_color,
        theme.stack_header_background_color,
        theme.compute_client_color(3).fill_color,
    ] {
        assert!(
            matches!(color, Color::Indexed(palette_index) if palette_index < 16),
            "{color:?}"
        );
    }
}

#[test]
fn a_true_color_theme_is_not_reduced() {
    let mut theme = Theme::default();
    theme.reduce_colors(ColorDepth::TrueColor);
    assert_eq!(theme, Theme::default());
}

#[test]
fn compute_readable_color_lifts_a_weak_color_toward_the_far_end_of_the_bar() {
    let theme = Theme::default();
    assert_eq!(
        theme.compute_readable_color(Color::Rgb(0xff, 0xaf, 0x00)),
        Color::Rgb(0xff, 0xaf, 0x00)
    );
    assert_eq!(
        theme.compute_quiet_text_color(),
        Color::Rgb(0x76, 0x76, 0x76)
    );
    let light_theme = Theme {
        bar_background_color: (0xff, 0xff, 0xff),
        ..Theme::default()
    };
    assert_eq!(
        light_theme.compute_readable_color(Color::Rgb(0x88, 0x88, 0x88)),
        Color::Rgb(0x76, 0x76, 0x76)
    );
    assert_eq!(theme.compute_readable_color(Color::Reset), Color::Reset);
}

#[test]
fn text_on_a_block_it_cannot_be_read_on_is_black_or_white() {
    let theme = Theme::default();
    let dark_blue = Color::Rgb(0x00, 0x00, 0x80);
    let pale_yellow = Color::Rgb(0xff, 0xff, 0xc0);

    assert_eq!(
        theme.compute_fill_text_color(dark_blue, Color::Rgb(0x20, 0x20, 0x20)),
        Color::Rgb(0xff, 0xff, 0xff)
    );
    assert_eq!(
        theme.compute_fill_text_color(pale_yellow, Color::Rgb(0xff, 0xff, 0xff)),
        Color::Rgb(0x00, 0x00, 0x00)
    );
    assert_eq!(
        theme.compute_fill_text_color(pale_yellow, Color::Rgb(0x20, 0x20, 0x20)),
        Color::Rgb(0x20, 0x20, 0x20)
    );
}
