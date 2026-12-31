//! Theme-derived [`Style`]s for the chrome: tab bar, borders, stack
//! headers, and overlays.

use koshi_core::notification::NotificationSeverity;

use crate::theme::ClientColor;

use super::*;

#[cfg(test)]
mod tests;

/// The active tab of the tabline: a block filled with the accent color
/// ([`Theme::compute_accent_color`]), its text bold. The style is reverse video
/// with the two colors exchanged: a terminal that draws no color still draws
/// the block.
pub(super) fn compute_active_tab_style(theme: &Theme) -> Style {
    let fill_color = theme.compute_accent_color();
    Style::default()
        .fg(fill_color)
        .bg(theme.compute_fill_text_color(fill_color, theme.ramp_block_text_color))
        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
}

/// Every other tab: quiet text on the surface.
pub(super) fn compute_tab_style(theme: &Theme) -> Style {
    Style::default().fg(theme.compute_quiet_text_color())
}

/// The `●` of a tab that waits and is not on screen as the active tab: the
/// attention color, readable on the surface, in bold.
pub(super) fn compute_waiting_tab_mark_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.compute_readable_color(theme.attention_border_color))
        .add_modifier(Modifier::BOLD)
}

/// The session name anchoring the tabline's left edge: bold text on the
/// surface.
pub(super) fn compute_session_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.compute_text_color())
        .add_modifier(Modifier::BOLD)
}

/// The `◀`/`▶` scroll arrows framing a scrolled tab strip, and the `+N` mark of
/// the client chips: the quiet color, in bold.
pub(super) fn compute_scroll_arrow_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.compute_quiet_text_color())
        .add_modifier(Modifier::BOLD)
}

/// The background filling a koshi-owned bar row whole — the tab bar and the
/// statusline — laid down before any text.
pub(crate) fn compute_bar_style(theme: &Theme) -> Style {
    Style::default().bg(theme.get_surface_color())
}

/// A client chip in the tab strip, and a cursor marker in a pane: the client's
/// text color over its fill color.
pub(super) fn compute_client_color_style(client_color: ClientColor) -> Style {
    Style::default()
        .fg(client_color.text_color)
        .bg(client_color.fill_color)
}

/// The filled strip marking a collapsed stack member's koshi-owned header: the
/// theme's stack-header text color on its stack-header background.
pub(super) fn compute_stack_header_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.stack_header_text_color)
        .bg(theme.stack_header_background_color)
}

/// The mode tag anchoring the tabline's right edge, and the buttons of the
/// tabline and the statusline: the key color as bold text on the surface.
pub(crate) fn compute_mode_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.compute_key_color())
        .add_modifier(Modifier::BOLD)
}

/// Bold style for the terminal-too-small overlay message.
pub(super) fn compute_too_small_overlay_style() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

/// Dim backdrop style for the cells a pane's grid does not cover.
pub(super) fn compute_letterbox_style(theme: &Theme) -> Style {
    Style::default().bg(theme.letterbox_color)
}

/// The focused pane's border: the theme's focused-border color, in bold.
pub(super) fn compute_focused_border_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.focused_border_color)
        .add_modifier(Modifier::BOLD)
}

/// An unfocused pane's border: the theme's unfocused-border color, no bold.
pub(super) fn compute_unfocused_border_style(theme: &Theme) -> Style {
    Style::default().fg(theme.unfocused_border_color)
}

/// The border of the pane under the pointer — the wheel's target: the theme's
/// hover-border color, in bold.
pub(super) fn compute_hover_border_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.hover_border_color)
        .add_modifier(Modifier::BOLD)
}

/// The name in a pane's top border, in the terminal's own text color: bold on
/// the focused pane, plain on every other. The name of a pane that waits for a
/// person takes the theme's attention color, made readable, in bold.
pub(super) fn compute_pane_name_style(theme: &Theme, is_focused: bool, is_waiting: bool) -> Style {
    let name_style = Style::default().fg(Color::Reset);
    if is_waiting {
        name_style
            .fg(theme.compute_readable_color(theme.attention_border_color))
            .add_modifier(Modifier::BOLD)
    } else if is_focused {
        name_style.add_modifier(Modifier::BOLD)
    } else {
        name_style.remove_modifier(Modifier::BOLD)
    }
}

/// The folder in a pane's top border: the theme's quiet color, no bold.
pub(super) fn compute_pane_folder_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.compute_quiet_text_color())
        .remove_modifier(Modifier::BOLD)
}

/// The marker of a pane that waits for a person: the theme's attention color,
/// in bold. A waiting pane's border, its collapsed stack header, its tab's `●`,
/// the statusline's `N waiting` and its floating pane's tray tile draw in it.
pub(crate) fn compute_attention_border_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.attention_border_color)
        .add_modifier(Modifier::BOLD)
}

/// A prefix heading of the keybinding hint popup, and the label of a binding
/// whose key opens longer bindings: the theme's accent color, in bold.
pub(super) fn compute_popup_prefix_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.accent_color)
        .add_modifier(Modifier::BOLD)
}

/// A mode heading of the keybinding hint popup: the ramp's start color, in
/// bold.
pub(super) fn compute_popup_mode_heading_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.get_ramp_start_color())
        .add_modifier(Modifier::BOLD)
}

/// The current mode mark of the keybinding hint popup, `● current`: the
/// theme's accent color.
pub(super) fn compute_popup_current_mode_mark_style(theme: &Theme) -> Style {
    Style::default().fg(theme.accent_color)
}

/// The rule under a mode heading of the keybinding hint popup: the theme's
/// unfocused-border color.
pub(super) fn compute_popup_heading_rule_style(theme: &Theme) -> Style {
    Style::default().fg(theme.unfocused_border_color)
}

/// The start of a prefix heading of the keybinding hint popup that names the
/// mode, `Normal › `: dim.
pub(super) fn compute_popup_heading_path_style() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// The keys of a binding of the keybinding hint popup: the ramp's end color,
/// in bold.
pub(super) fn compute_popup_key_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.get_ramp_end_color())
        .add_modifier(Modifier::BOLD)
}

/// A key cap of the prompt card: the theme's ramp-block text color on
/// the ramp's start color, in bold.
pub(super) fn compute_key_cap_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.ramp_block_text_color)
        .bg(theme.get_ramp_start_color())
        .add_modifier(Modifier::BOLD)
}

/// The pane under the placement pointer: the theme's accent color, in bold.
pub(super) fn compute_placement_hover_border_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.accent_color)
        .add_modifier(Modifier::BOLD)
}

/// The style of a notification's header, by its severity: `Info` in the
/// theme's focused-border color, `Warning` in its hover-border color, and
/// `Error` in its accent color in reverse video, each in bold.
pub(super) fn compute_notification_severity_style(
    theme: &Theme,
    notification_severity: NotificationSeverity,
) -> Style {
    match notification_severity {
        NotificationSeverity::Info => compute_focused_border_style(theme),
        NotificationSeverity::Warning => compute_hover_border_style(theme),
        NotificationSeverity::Error => {
            compute_placement_hover_border_style(theme).add_modifier(Modifier::REVERSED)
        }
    }
}
