//! Tests for the chrome style helpers: each one turns a theme into an exact
//! ratatui `Style`.

use super::*;

/// The stock theme most cases below read their colors from.
fn build_default_theme() -> Theme {
    Theme::default()
}

#[test]
fn the_active_tab_is_the_accent_block_in_reverse_video() {
    let active_tab_style = compute_active_tab_style(&build_default_theme());
    let expected_active_tab_style = Style::default()
        .fg(Color::Rgb(0xd0, 0xa5, 0xff))
        .bg(Color::Rgb(0x12, 0x09, 0x1f))
        .add_modifier(Modifier::BOLD | Modifier::REVERSED);
    assert_eq!(active_tab_style, expected_active_tab_style);
}

#[test]
fn a_tab_that_is_not_active_is_quiet_text() {
    let tab_style = compute_tab_style(&build_default_theme());
    assert_eq!(tab_style, Style::default().fg(Color::Rgb(0x76, 0x76, 0x76)));
}

#[test]
fn the_waiting_tab_mark_is_the_attention_color_in_bold() {
    let waiting_tab_mark_style = compute_waiting_tab_mark_style(&build_default_theme());
    let expected_waiting_tab_mark_style = Style::default()
        .fg(Color::Rgb(0xff, 0xaf, 0x00))
        .add_modifier(Modifier::BOLD);
    assert_eq!(waiting_tab_mark_style, expected_waiting_tab_mark_style);
}

#[test]
fn a_custom_ramp_start_fills_the_active_tab() {
    let custom_theme = Theme {
        ramp_start: (0xff, 0x00, 0x00),
        ..Theme::default()
    };
    assert_eq!(
        compute_active_tab_style(&custom_theme).fg,
        Some(Color::Rgb(0xff, 0x00, 0x00))
    );
}

#[test]
fn a_custom_bar_background_recolors_the_bar_fill() {
    let custom_theme = Theme {
        bar_background_color: (0x01, 0x02, 0x03),
        ..Theme::default()
    };
    let custom_bar_style = compute_bar_style(&custom_theme);
    let expected_bar_style = Style::default().bg(Color::Rgb(0x01, 0x02, 0x03));
    assert_eq!(custom_bar_style, expected_bar_style);
}

#[test]
fn session_block_is_the_bar_text_color_in_bold() {
    let session_name_style = compute_session_style(&build_default_theme());
    let expected_session_name_style = Style::default()
        .fg(Color::Rgb(0xf0, 0xec, 0xfa))
        .add_modifier(Modifier::BOLD);
    assert_eq!(session_name_style, expected_session_name_style);
}

#[test]
fn mode_tag_is_the_ramp_far_end_as_bold_text() {
    let mode_tag_style = compute_mode_style(&build_default_theme());
    let expected_mode_tag_style = Style::default()
        .fg(Color::Rgb(0x7d, 0xbc, 0xff))
        .add_modifier(Modifier::BOLD);
    assert_eq!(mode_tag_style, expected_mode_tag_style);
}

#[test]
fn scroll_arrow_is_quiet_text_in_bold() {
    let scroll_arrow_style = compute_scroll_arrow_style(&build_default_theme());
    let expected_scroll_arrow_style = Style::default()
        .fg(Color::Rgb(0x76, 0x76, 0x76))
        .add_modifier(Modifier::BOLD);
    assert_eq!(scroll_arrow_style, expected_scroll_arrow_style);
}

#[test]
fn bar_sets_only_the_row_background() {
    let bar_background_style = compute_bar_style(&build_default_theme());
    let expected_bar_background_style = Style::default().bg(Color::Rgb(0x00, 0x00, 0x00));
    assert_eq!(bar_background_style, expected_bar_background_style);
}

#[test]
fn stack_header_uses_its_own_two_colors() {
    let stack_header_style = compute_stack_header_style(&build_default_theme());
    let expected_stack_header_style = Style::default()
        .fg(Color::Rgb(0xf4, 0xf1, 0xfa))
        .bg(Color::Rgb(0x30, 0x0f, 0x4a));
    assert_eq!(stack_header_style, expected_stack_header_style);
}

#[test]
fn too_small_overlay_is_bold_with_no_colors() {
    let too_small_overlay_style = compute_too_small_overlay_style();
    let expected_too_small_overlay_style = Style::default().add_modifier(Modifier::BOLD);
    assert_eq!(too_small_overlay_style, expected_too_small_overlay_style);
}

#[test]
fn letterbox_sets_only_the_backdrop() {
    let letterbox_style = compute_letterbox_style(&build_default_theme());
    let expected_letterbox_style = Style::default().bg(Color::Rgb(0x00, 0x00, 0x00));
    assert_eq!(letterbox_style, expected_letterbox_style);
}

#[test]
fn focused_border_is_the_focus_color_in_bold() {
    let focused_border_style = compute_focused_border_style(&build_default_theme());
    let expected_focused_border_style = Style::default()
        .fg(Color::Rgb(0x00, 0xaf, 0xd7))
        .add_modifier(Modifier::BOLD);
    assert_eq!(focused_border_style, expected_focused_border_style);
}

#[test]
fn unfocused_border_is_the_dim_color_without_bold() {
    let unfocused_border_style = compute_unfocused_border_style(&build_default_theme());
    let expected_unfocused_border_style = Style::default().fg(Color::Rgb(0x58, 0x58, 0x58));
    assert_eq!(unfocused_border_style, expected_unfocused_border_style);
}

#[test]
fn hover_border_is_the_hover_color_in_bold() {
    let hovered_border_style = compute_hover_border_style(&build_default_theme());
    let expected_hovered_border_style = Style::default()
        .fg(Color::Rgb(0xaf, 0x5f, 0xff))
        .add_modifier(Modifier::BOLD);
    assert_eq!(hovered_border_style, expected_hovered_border_style);
}
