//! Theme-derived [`Style`]s for the chrome: tab bar, borders, stack
//! headers, and overlays.

use koshi_core::notification::NotificationSeverity;

use crate::theme::ClientColor;

use super::*;

#[cfg(test)]
mod tests;

/// A tab's `#N` block. The active tab takes its ramp stop as bold text and
/// sets no background, so the bar background shows through; an inactive tab
/// paints the dimmed stop as the block background with quiet text.
pub(super) fn compute_tab_index_style(
    theme: &Theme,
    is_active: bool,
    tab_index: usize,
    tab_count: usize,
) -> Style {
    if is_active {
        Style::default()
            .fg(theme.get_ramp_color(tab_index, tab_count))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme.dimmed_ramp_text_color)
            .bg(theme.get_dimmed_ramp_color(tab_index, tab_count))
    }
}

/// A tab's name block: the same split as the `#N` block, without its bold.
/// The active tab's name is its ramp stop as text over the bar background; an
/// inactive tab's sits on the dimmed stop.
pub(super) fn compute_tab_name_style(
    theme: &Theme,
    is_active: bool,
    tab_index: usize,
    tab_count: usize,
) -> Style {
    if is_active {
        Style::default().fg(theme.get_ramp_color(tab_index, tab_count))
    } else {
        Style::default()
            .fg(theme.dimmed_ramp_text_color)
            .bg(theme.get_dimmed_ramp_color(tab_index, tab_count))
    }
}

/// The session name anchoring the tabline's left edge: the ramp's start end
/// as bold text over the bar background.
pub(super) fn compute_session_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.get_ramp_color(0, 2))
        .add_modifier(Modifier::BOLD)
}

/// The `[v0.1.0]` badge beside the session name: the ramp's start end again,
/// without the name's bold.
pub(super) fn compute_version_badge_style(theme: &Theme) -> Style {
    Style::default().fg(theme.get_ramp_color(0, 2))
}

/// The `◀`/`▶` scroll arrows framing a scrolled tab strip: the dimmed-ramp
/// text color, in bold.
pub(super) fn compute_scroll_arrow_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.dimmed_ramp_text_color)
        .add_modifier(Modifier::BOLD)
}

/// The background filling a koshi-owned bar row whole — the tab bar and the
/// statusline — laid down before any text.
pub(crate) fn compute_bar_style(theme: &Theme) -> Style {
    Style::default().bg(Color::from(theme.bar_background_color))
}

/// A client chip in the tab strip, and a cursor marker in a pane: the client's
/// text color over its fill color.
pub(super) fn compute_client_color_style(client_color: ClientColor) -> Style {
    Style::default()
        .fg(Color::from(client_color.text_color))
        .bg(Color::from(client_color.fill_color))
}

/// The filled strip marking a collapsed stack member's koshi-owned header: the
/// theme's stack-header text color on its stack-header background.
pub(super) fn compute_stack_header_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.stack_header_text_color)
        .bg(theme.stack_header_background_color)
}

/// The mode tag anchoring the tabline's right edge, and the buttons of the
/// tabline and the statusline: the ramp's other end as bold text over the bar
/// background.
pub(crate) fn compute_mode_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.get_ramp_color(1, 2))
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
        .fg(theme.compute_folder_text_color())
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
        .fg(theme.get_ramp_color(0, 2))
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
        .fg(theme.get_ramp_color(1, 2))
        .add_modifier(Modifier::BOLD)
}

/// A key cap of the prompt card: the theme's ramp-block text color on
/// the ramp's start color, in bold.
pub(super) fn compute_key_cap_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.ramp_block_text_color)
        .bg(theme.get_ramp_color(0, 2))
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
