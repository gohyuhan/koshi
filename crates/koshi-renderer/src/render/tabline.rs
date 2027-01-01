//! The tab bar: the session block on the left, the mode tag on the right while
//! a mode is on, the floating pane tray button left of the mode tag, the
//! notification button left of the tray button, the client chips left of the
//! buttons while another client is attached ([`super::client_chip`]), and
//! between them the tabs that fit the row with their scroll arrows.

use std::ops::Range;

use ratatui::widgets::{Clear, Widget};

use super::*;
use crate::pane_label::{fit_pane_label, shorten_to_cell_count};

use crate::notification::{find_notification_button_columns, format_notification_button_text};
use crate::region::TablineInputs;
use crate::snapshot::TabMetadata;
use crate::theme::ClientColor;

use super::client_chip::{draw_client_chip_group, solve_client_chip_group, ClientChipGroup};

#[cfg(test)]
mod tests;

/// Draw the tabline from [`TablineInputs`] in `theme`'s colors.
/// `tabline_area` is the row to paint into `screen_buffer`.
///
/// The whole row is filled with the theme's surface color
/// ([`Theme::get_surface_color`]). The session block on the left holds the
/// session name ([`format_session_block_text`]), in reverse video while the
/// lock mode is `SessionList`. A click on it opens or closes the session
/// list. While a mode or a link state is
/// on, the mode tag on the right holds it ([`build_mode_tags`]), and no mode
/// tag is drawn otherwise. The tray button ` ⧉ ` sits left of the mode tag, in
/// reverse video while the lock mode is `FloatingPaneTray`. The notification
/// button ` ● ` or ` ●3 ` sits left of the tray button, in reverse video while
/// the lock mode is `NotificationCenter`. A center that slides out draws the
/// button with no reverse video. A button that the row has no room for is not
/// drawn, and the notification button is not drawn with no tray button. While
/// another client is attached, the client chips sit left of the buttons: each
/// chip is ` 3 ` in its client's colors from `client_colors`, the colors of the
/// viewing client and then of each peer in list order
/// ([`list_client_colors`]). The viewing client's own chip comes first with its
/// number bold and underlined, then `+N` in the scroll arrows' style when N
/// clients have no chip.
///
/// The active tab is a block filled with the accent color, its text bold
/// ([`compute_active_tab_style`]). Every other tab is quiet text on the surface.
/// A tab that holds a waiting pane starts with `●`. A `◀` or `▶` marks each
/// side that hides tabs, and a `●` stands next to it while a hidden tab of that
/// side holds a waiting pane.
///
/// The block widths, the text of each tab and its cells come from
/// [`solve_tabline_layout`], the same solve [`crate::resolve_hit_region()`]
/// reads. A row outside `screen_buffer` paints nothing, and a zero-width or
/// zero-height `tabline_area` paints nothing.
pub(super) fn draw_tabline(
    tabline_inputs: TablineInputs<'_>,
    tabline_layout: &TablineLayout,
    theme: &Theme,
    client_colors: &[ClientColor],
    tabline_area: RatatuiRect,
    screen_buffer: &mut Buffer,
) {
    if tabline_area.width == 0 || tabline_area.height == 0 {
        return;
    }
    // Reset every cell of the row, then fill it with the surface color. Every
    // block but the active tab and the client chips sets a foreground only,
    // and the fill stays its background.
    Clear.render(tabline_area, screen_buffer);
    screen_buffer.set_style(tabline_area, compute_bar_style(theme));

    // Right block: it owns the right edge whole.
    let right_block_line = build_right_block(tabline_inputs, theme);
    set_line_clipped(
        screen_buffer,
        tabline_layout.right_block_start_column,
        tabline_area.y,
        &right_block_line,
        tabline_area.right() - tabline_layout.right_block_start_column,
    );

    if let Some(floating_pane_tray_button_column) = tabline_layout.floating_pane_tray_button_column
    {
        let mut button_style = compute_mode_style(theme);
        if tabline_inputs.lock_mode == LockMode::FloatingPaneTray {
            button_style = button_style.add_modifier(Modifier::REVERSED);
        }
        set_line_clipped(
            screen_buffer,
            floating_pane_tray_button_column,
            tabline_area.y,
            &Line::from(Span::styled(FLOATING_PANE_TRAY_BUTTON_TEXT, button_style)),
            FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT,
        );
    }
    if let Some(client_chip_group) = &tabline_layout.client_chip_group {
        draw_client_chip_group(
            client_chip_group,
            client_colors,
            compute_scroll_arrow_style(theme),
            tabline_area.y,
            screen_buffer,
        );
    }
    if let Some(notification_button_columns) = &tabline_layout.notification_button_columns {
        let mut button_style = compute_mode_style(theme);
        if tabline_inputs.lock_mode == LockMode::NotificationCenter {
            button_style = button_style.add_modifier(Modifier::REVERSED);
        }
        set_line_clipped(
            screen_buffer,
            notification_button_columns.start,
            tabline_area.y,
            &Line::from(Span::styled(
                format_notification_button_text(tabline_inputs.notification_button),
                button_style,
            )),
            notification_button_columns.end - notification_button_columns.start,
        );
    }

    let mut session_style = compute_session_style(theme);
    if tabline_inputs.lock_mode == LockMode::SessionList {
        session_style = session_style.add_modifier(Modifier::REVERSED);
    }
    let session_line = Line::from(Span::styled(
        format_session_block_text(
            tabline_inputs.server_label,
            tabline_inputs.session_name,
            tabline_layout
                .tab_strip_end_column
                .saturating_sub(tabline_area.x),
        ),
        session_style,
    ));
    set_line_clipped(
        screen_buffer,
        tabline_area.x,
        tabline_area.y,
        &session_line,
        tabline_layout.session_block_width,
    );

    for visible_tab_span in &tabline_layout.visible_tab_spans {
        set_line_clipped(
            screen_buffer,
            visible_tab_span.start_column,
            tabline_area.y,
            &build_tab_line(
                &visible_tab_span.tab_text,
                tabline_inputs.tabs_metadata[visible_tab_span.tab_metadata_index].is_active,
                theme,
            ),
            visible_tab_span.column_count,
        );
    }
    // Each arrow sits on the outer cell of its side, and the waiting mark on
    // the cell between the arrow and the tabs.
    let arrow_style = compute_scroll_arrow_style(theme);
    let waiting_mark_style = compute_waiting_tab_mark_style(theme);
    if let Some(left_scroll_arrow) = &tabline_layout.left_scroll_arrow {
        let mut arrow_spans = vec![Span::styled("◀", arrow_style)];
        if left_scroll_arrow.has_hidden_waiting_tab {
            arrow_spans.push(Span::styled(WAITING_TAB_MARK_TEXT, waiting_mark_style));
        }
        set_line_clipped(
            screen_buffer,
            left_scroll_arrow.columns.start,
            tabline_area.y,
            &Line::from(arrow_spans),
            left_scroll_arrow.columns.end - left_scroll_arrow.columns.start,
        );
    }
    if let Some(right_scroll_arrow) = &tabline_layout.right_scroll_arrow {
        let mut arrow_spans = vec![Span::styled("▶", arrow_style)];
        let mut start_column = right_scroll_arrow.columns.end - 1;
        if right_scroll_arrow.has_hidden_waiting_tab {
            arrow_spans.insert(0, Span::styled(WAITING_TAB_MARK_TEXT, waiting_mark_style));
            start_column = right_scroll_arrow.columns.start;
        }
        set_line_clipped(
            screen_buffer,
            start_column,
            tabline_area.y,
            &Line::from(arrow_spans),
            right_scroll_arrow.columns.end - start_column,
        );
    }
}

/// The fewest cells the title of a tab is cut to before a tab leaves the row.
const MINIMUM_TAB_TITLE_CELL_COUNT: u16 = 8;

/// The tabline's floating pane tray button: the glyph `⧉` with a space each
/// side. `⧉` (`U+29C9`) is one cell wide, also where East Asian ambiguous
/// characters take two.
pub(crate) const FLOATING_PANE_TRAY_BUTTON_TEXT: &str = " ⧉ ";

/// The cells [`FLOATING_PANE_TRAY_BUTTON_TEXT`] takes.
pub(crate) const FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT: u16 = 3;

/// The tabline's solved geometry for one frame: where the two anchored blocks,
/// the tray button, the notification button and the client chips sit, the
/// windowed run of visible tabs, and the scroll arrows framing it.
///
/// [`draw_tabline`] paints from it, and [`crate::resolve_hit_region()`] maps a click to a
/// tab or arrow with it. Both read the same solve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TablineLayout {
    /// Cells the left session block occupies, measured from `tabline_area.x`.
    pub session_block_width: u16,
    /// The column where the right block, the mode tag, starts: the row's end
    /// while no mode is on.
    pub right_block_start_column: u16,
    /// The column where the tray button ` ⧉ ` starts, three cells left of the
    /// mode tag. `None` when the row leaves fewer than three cells left of the
    /// mode tag.
    pub floating_pane_tray_button_column: Option<u16>,
    /// The columns the notification button takes, right before the tray
    /// button. `None` with no tray button, or when the row leaves no room for
    /// the button.
    pub notification_button_columns: Option<Range<u16>>,
    /// The client chips, left to right: the viewing client's own chip, then
    /// one chip per peer in `color_index` order, and the `+N` mark right of
    /// them when not every attached client has a chip. `None` while the
    /// viewing client is the only attached client, and when the row has no
    /// room for the mark.
    pub client_chip_group: Option<ClientChipGroup>,
    /// The column where the session block and the tab strip end: one blank
    /// cell before the first client chip or the `+N` mark, else the
    /// notification button's first column, else the tray button's column,
    /// else the mode tag's column.
    pub tab_strip_end_column: u16,
    /// The metadata index the visible window starts at. When no tab fits, it
    /// is still the index the window starts from.
    pub first_visible_tab_index: usize,
    /// The visible tab spans in left-to-right order.
    pub visible_tab_spans: Vec<VisibleTabSpan>,
    /// The arrow of the left side, or `None` when no tab is hidden off the
    /// left.
    pub left_scroll_arrow: Option<ScrollArrow>,
    /// The arrow of the right side, or `None` when no tab is hidden off the
    /// right.
    pub right_scroll_arrow: Option<ScrollArrow>,
}

/// One visible tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisibleTabSpan {
    pub tab_metadata_index: usize,
    pub start_column: u16,
    pub column_count: u16,
    /// What the tab writes ([`format_tab_text`]).
    pub tab_text: String,
}

/// The cells of one side of a scrolled tab strip that hides tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScrollArrow {
    /// One cell, or two while a tab of the session holds a waiting pane. A
    /// click on any of them scrolls that way.
    pub columns: Range<u16>,
    /// Whether a tab hidden off this side holds a waiting pane.
    pub has_hidden_waiting_tab: bool,
}

/// Solve the tabline's block widths, its windowed run of tabs, and its scroll
/// arrows for `tabline_area`.
///
/// The right block anchors the right edge and the session block the left.
/// The tray button takes the three cells left of the right block when the row
/// has them. The notification button takes the cells left of the tray button
/// when the row has them. The client chips take the cells left of the
/// leftmost button ([`solve_client_chips`]), and one blank cell separates
/// them from the gap. The gap ends there, or at the leftmost button with no
/// chip drawn. One blank cell separates two tabs.
///
/// The tabs take the gap in three steps:
///
/// 1. Every tab writes its whole text, when all fit.
/// 2. Else every tab keeps one and the same number of title cells, the largest
///    of [`MINIMUM_TAB_TITLE_CELL_COUNT`] or more at which all fit. A tab
///    drops its folder before its title is cut ([`format_tab_text`]).
/// 3. Else the strip scrolls with every title at
///    [`MINIMUM_TAB_TITLE_CELL_COUNT`] cells. Each side reserves one cell for
///    its arrow, or two while a tab holds a waiting pane. The window starts at:
///    - the client's
///      [`tabline_offset`](crate::snapshot::ViewerChrome::tabline_offset) when it
///      is peeking, clamped to the last tab;
///    - otherwise the smallest index that keeps the active tab in the window.
///
///    The first tab of the window is always drawn. When it is wider than the
///    window, its title is cut further, down to the number alone.
///
/// The first tab marked active is the one followed, and index 0 when none is
/// marked. A row leaving no gap between the two blocks yields no tabs and no
/// arrows.
pub(crate) fn solve_tabline_layout(
    tabline_inputs: TablineInputs<'_>,
    tabline_area: RatatuiRect,
) -> TablineLayout {
    let right_block_start_column = compute_right_block_start_column(tabline_inputs, tabline_area);
    let floating_pane_tray_button_column =
        find_floating_pane_tray_button_column(tabline_area, right_block_start_column);
    let notification_button_columns =
        floating_pane_tray_button_column.and_then(|floating_pane_tray_button_column| {
            find_notification_button_columns(
                tabline_inputs.notification_button,
                tabline_area,
                floating_pane_tray_button_column,
            )
        });
    let leftmost_button_column = notification_button_columns
        .as_ref()
        .map(|notification_button_columns| notification_button_columns.start)
        .or(floating_pane_tray_button_column)
        .unwrap_or(right_block_start_column);
    let client_chip_group =
        solve_client_chips(tabline_inputs, tabline_area.x, leftmost_button_column);
    let tab_strip_end_column = match &client_chip_group {
        Some(client_chip_group) => client_chip_group.start_column.saturating_sub(1),
        None => leftmost_button_column,
    };
    let session_block_room = tab_strip_end_column.saturating_sub(tabline_area.x);
    let session_block_width = get_text_width(&format_session_block_text(
        tabline_inputs.server_label,
        tabline_inputs.session_name,
        session_block_room,
    ))
    .min(session_block_room);
    let tab_strip_start_column = tabline_area
        .x
        .saturating_add(session_block_width)
        .saturating_add(1);

    let mut tabline_layout = TablineLayout {
        session_block_width,
        right_block_start_column,
        floating_pane_tray_button_column,
        notification_button_columns,
        client_chip_group,
        tab_strip_end_column,
        first_visible_tab_index: 0,
        visible_tab_spans: Vec::new(),
        left_scroll_arrow: None,
        right_scroll_arrow: None,
    };
    let tabs_metadata = tabline_inputs.tabs_metadata;
    if tabs_metadata.is_empty() || tab_strip_start_column >= tab_strip_end_column {
        return tabline_layout;
    }

    if let Some(tab_texts) =
        fit_every_tab(tabs_metadata, tab_strip_end_column - tab_strip_start_column)
    {
        tabline_layout.visible_tab_spans = pack_visible_tabs(
            tab_texts.into_iter().enumerate(),
            tab_strip_start_column,
            tab_strip_end_column,
        );
        return tabline_layout;
    }

    // Scrolled: a reserved side that hides no tab stays blank.
    let has_waiting_tab = tabs_metadata
        .iter()
        .any(|tab_metadata| tab_metadata.has_waiting_pane);
    let arrow_column_count = if has_waiting_tab { 2 } else { 1 };
    let visible_tabs_start_column = tab_strip_start_column.saturating_add(arrow_column_count);
    let visible_tabs_end_column = tab_strip_end_column.saturating_sub(arrow_column_count);
    if visible_tabs_start_column >= visible_tabs_end_column {
        return tabline_layout;
    }
    let window_column_count = visible_tabs_end_column - visible_tabs_start_column;

    let tab_texts: Vec<String> = tabs_metadata
        .iter()
        .map(|tab_metadata| format_tab_text(tab_metadata, MINIMUM_TAB_TITLE_CELL_COUNT))
        .collect();
    let active_tab_index = tabs_metadata
        .iter()
        .position(|tab_metadata| tab_metadata.is_active)
        .unwrap_or(0);
    let first_visible_tab_index = match tabline_inputs.tabline_offset {
        Some(peeked_tab_index) => peeked_tab_index.min(tabs_metadata.len() - 1),
        None => compute_first_visible_tab_index(&tab_texts, active_tab_index, window_column_count),
    };

    // The first tab of the window is cut until it fits the window.
    let mut first_tab_text = tab_texts[first_visible_tab_index].clone();
    let mut title_cell_count = MINIMUM_TAB_TITLE_CELL_COUNT;
    while title_cell_count > 0 && get_text_width(&first_tab_text) > window_column_count {
        title_cell_count -= 1;
        first_tab_text = format_tab_text(&tabs_metadata[first_visible_tab_index], title_cell_count);
    }
    let visible_tab_spans = pack_visible_tabs(
        std::iter::once((first_visible_tab_index, first_tab_text)).chain(
            tab_texts
                .into_iter()
                .enumerate()
                .skip(first_visible_tab_index + 1),
        ),
        visible_tabs_start_column,
        visible_tabs_end_column,
    );

    let after_window_tab_index = first_visible_tab_index + visible_tab_spans.len();
    let holds_waiting_tab = |hidden_tabs: &[TabMetadata]| {
        hidden_tabs
            .iter()
            .any(|tab_metadata| tab_metadata.has_waiting_pane)
    };
    tabline_layout.left_scroll_arrow = (first_visible_tab_index > 0).then(|| ScrollArrow {
        columns: tab_strip_start_column..visible_tabs_start_column,
        has_hidden_waiting_tab: holds_waiting_tab(&tabs_metadata[..first_visible_tab_index]),
    });
    tabline_layout.right_scroll_arrow =
        (after_window_tab_index < tabs_metadata.len()).then(|| ScrollArrow {
            columns: visible_tabs_end_column..tab_strip_end_column,
            has_hidden_waiting_tab: holds_waiting_tab(&tabs_metadata[after_window_tab_index..]),
        });
    tabline_layout.first_visible_tab_index = first_visible_tab_index;
    tabline_layout.visible_tab_spans = visible_tab_spans;
    tabline_layout
}

/// The text of every tab when all of them fit `strip_column_count` cells with
/// one blank cell between two: whole, else with the largest title cell count
/// that fits, [`MINIMUM_TAB_TITLE_CELL_COUNT`] at least. `None` when they do
/// not fit at that count.
fn fit_every_tab(tabs_metadata: &[TabMetadata], strip_column_count: u16) -> Option<Vec<String>> {
    let fit_at = |title_cell_count: u16| {
        let tab_texts: Vec<String> = tabs_metadata
            .iter()
            .map(|tab_metadata| format_tab_text(tab_metadata, title_cell_count))
            .collect();
        let used_column_count: usize = tab_texts
            .iter()
            .map(|tab_text| usize::from(get_text_width(tab_text)) + 1)
            .sum();
        (used_column_count <= usize::from(strip_column_count) + 1).then_some(tab_texts)
    };
    if let Some(tab_texts) = fit_at(u16::MAX) {
        return Some(tab_texts);
    }
    let mut fitted_tab_texts = fit_at(MINIMUM_TAB_TITLE_CELL_COUNT)?;
    // A tab that fits the strip holds no more title cells than the strip.
    let mut fitting_count = MINIMUM_TAB_TITLE_CELL_COUNT;
    let mut too_large_count = strip_column_count.saturating_add(1);
    while fitting_count + 1 < too_large_count {
        let middle_count = fitting_count + (too_large_count - fitting_count) / 2;
        match fit_at(middle_count) {
            Some(tab_texts) => {
                fitted_tab_texts = tab_texts;
                fitting_count = middle_count;
            }
            None => too_large_count = middle_count,
        }
    }
    Some(fitted_tab_texts)
}

/// The client chips and the `+N` mark of the tab strip, right-aligned so that
/// the last one ends at `group_end_column` ([`solve_client_chip_group`]).
/// `tabline_area_column` is the row's first column. `None` while
/// `tabline_inputs.peers` is empty, and when the mark alone does not fit.
///
/// The chips are the viewing client's own, then one per peer in list order.
/// One blank cell separates two chips, and a chip and the mark. The group
/// takes at most half of the cells from `tabline_area_column` up to
/// `group_end_column`, rounded down. `N` counts the viewing client too when
/// its own chip does not fit.
///
/// Example: with 12 cells of half room, a viewer of index `0` and peers of
/// indexes `1` to `4` draw ` 1 ` and ` 2 ` and `+3`: ` 1   2  +3`. With 6
/// cells, a viewer of index `0` and peers of indexes `1` to `9` draw ` 1 `
/// and `+9`: ` 1  +9`.
fn solve_client_chips(
    tabline_inputs: TablineInputs<'_>,
    tabline_area_column: u16,
    group_end_column: u16,
) -> Option<ClientChipGroup> {
    if tabline_inputs.peers.is_empty() {
        return None;
    }
    let chip_clients = std::iter::once((tabline_inputs.viewer_color_index, true)).chain(
        tabline_inputs
            .peers
            .iter()
            .map(|peer_snapshot| (peer_snapshot.color_index, false)),
    );
    solve_client_chip_group(
        chip_clients,
        tabline_inputs.peers.len() + 1,
        group_end_column.saturating_sub(tabline_area_column) / 2,
        group_end_column,
    )
}

/// Place the tabs of `indexed_tab_texts`, each a metadata index and its text,
/// into the half-open column range
/// `[visible_tabs_start_column, visible_tabs_end_column)` with a one-cell gap
/// between them, stopping at the first tab that would not fit.
fn pack_visible_tabs(
    indexed_tab_texts: impl Iterator<Item = (usize, String)>,
    visible_tabs_start_column: u16,
    visible_tabs_end_column: u16,
) -> Vec<VisibleTabSpan> {
    let mut visible_tab_spans = Vec::new();
    let mut start_column = visible_tabs_start_column;
    for (tab_metadata_index, tab_text) in indexed_tab_texts {
        let mut column_count = get_text_width(&tab_text);
        if visible_tab_spans.is_empty() {
            // The first tab is drawn also in a window narrower than its number.
            column_count = column_count.min(visible_tabs_end_column - visible_tabs_start_column);
        }
        if u32::from(start_column) + u32::from(column_count) > u32::from(visible_tabs_end_column) {
            break;
        }
        visible_tab_spans.push(VisibleTabSpan {
            tab_metadata_index,
            start_column,
            column_count,
            tab_text,
        });
        start_column = start_column.saturating_add(column_count).saturating_add(1);
    }
    visible_tab_spans
}

/// The smallest first-visible index that keeps the tab `active_tab_index` of
/// `tab_texts` in a window of `window_column_count` cells, and
/// `active_tab_index` when that tab is wider than the window.
fn compute_first_visible_tab_index(
    tab_texts: &[String],
    active_tab_index: usize,
    window_column_count: u16,
) -> usize {
    let mut used_column_count = u32::from(get_text_width(&tab_texts[active_tab_index]));
    let mut first_visible_tab_index = active_tab_index;
    while first_visible_tab_index > 0 {
        used_column_count += u32::from(get_text_width(&tab_texts[first_visible_tab_index - 1])) + 1;
        if used_column_count > u32::from(window_column_count) {
            break;
        }
        first_visible_tab_index -= 1;
    }
    first_visible_tab_index
}

/// The column where the right block starts on the row `tabline_area`: the
/// row's end minus the width of [`format_right_block_text`], and the row's
/// first column at least. An `80`-column row ending in ` LOCK ` gives `74`, and
/// with no mode on, `80`.
pub(crate) fn compute_right_block_start_column(
    tabline_inputs: TablineInputs<'_>,
    tabline_area: RatatuiRect,
) -> u16 {
    let right_block_width = get_text_width(&format_right_block_text(tabline_inputs));
    tabline_area
        .right()
        .saturating_sub(right_block_width)
        .max(tabline_area.x)
}

/// The column where the tray button ` ⧉ ` starts: the three cells left of
/// `right_block_start_column`. `None` when fewer than three cells of
/// `tabline_area` lie left of `right_block_start_column`. A right block at
/// column `74` gives `71`.
pub(crate) fn find_floating_pane_tray_button_column(
    tabline_area: RatatuiRect,
    right_block_start_column: u16,
) -> Option<u16> {
    let is_button_drawn = right_block_start_column.saturating_sub(tabline_area.x)
        >= FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT;
    is_button_drawn.then(|| right_block_start_column - FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT)
}

/// The tabline's right-anchored block text: the tag [`build_mode_tags`]
/// composes, with a space each side. A locked client that is selecting and
/// dialing the session again gives
/// ` RECONNECTING (attempt 4, retry in 8s) · LOCK · SELECT `. Empty while no
/// mode and no link state is on.
fn format_right_block_text(tabline_inputs: TablineInputs<'_>) -> String {
    let mode_tags = build_mode_tags(
        tabline_inputs.lock_mode,
        tabline_inputs.is_mouse_selection_enabled,
        tabline_inputs.link_tag,
    );
    if mode_tags.is_empty() {
        return mode_tags;
    }
    format!(" {mode_tags} ")
}

/// The right-anchored block, colored for drawing.
fn build_right_block(tabline_inputs: TablineInputs<'_>, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format_right_block_text(tabline_inputs),
        compute_mode_style(theme),
    ))
}

/// The most cells a server's name takes on the tabline. A longer one ends in
/// `…`.
const MAX_SERVER_LABEL_CELL_COUNT: u16 = 24;

/// The tabline's left-anchored block text: where the session runs
/// ([`format_session_place`]) with a space each side. Session `my-session` gives
/// ` my-session `, and ` desk / my-session ` on the server `desk`.
///
/// `session_block_room` is the cells the block has before the tab strip's end
/// column. A text wider than it carries its own full width out.
fn format_session_block_text(
    server_label: Option<&str>,
    session_name: &str,
    session_block_room: u16,
) -> String {
    format!(
        " {} ",
        format_session_place(server_label, session_name, session_block_room)
    )
}

/// Where the session runs: `session_name` on the viewer's machine, and
/// `<server> / <session>` on the server `server_label`. The server alone stands
/// when both, with a space each side, take more than half of
/// `session_block_room`. The server's name is cut to
/// [`MAX_SERVER_LABEL_CELL_COUNT`].
///
/// Example: `desk` and `quiet-lake` give `desk / quiet-lake` in 68 cells, and
/// `desk` in 28 cells.
fn format_session_place(
    server_label: Option<&str>,
    session_name: &str,
    session_block_room: u16,
) -> String {
    let Some(server_label) = server_label else {
        return session_name.to_string();
    };
    let server_text = shorten_to_cell_count(server_label, MAX_SERVER_LABEL_CELL_COUNT);
    let server_and_session_text = format!("{server_text} / {session_name}");
    if get_text_width(&server_and_session_text).saturating_add(2) <= session_block_room / 2 {
        server_and_session_text
    } else {
        server_text
    }
}

/// The mark of a tab that holds a pane waiting for a person.
const WAITING_TAB_MARK_TEXT: &str = "●";

/// What the tab of `tab_metadata` writes with at most `title_cell_count` cells
/// of title and folder: its number (`tab_index` plus one), then the name and the
/// folder of its pane ([`TabMetadata::pane_name`]), with one blank cell on each
/// side.
///
/// The folder is left out when the name already holds it, and when the name, a
/// blank cell and the folder are wider than `title_cell_count`. A name wider
/// than `title_cell_count` is cut and ends in `…`. A pane with no name is
/// titled by its folder. `0` cells, and a pane with neither, give the number
/// alone. A tab that holds a waiting pane starts with `●` and a blank cell and
/// has no blank cell at its end.
///
/// Example: tab 0 running `claude` in `~/storefront` gives
/// `" 1 claude ~/storefront "` with 19 cells, `" 1 claude "` with 18, and
/// `" 1 cla… "` with 4.
fn format_tab_text(tab_metadata: &TabMetadata, title_cell_count: u16) -> String {
    let pane_label = fit_pane_label(
        tab_metadata.pane_name.as_deref(),
        tab_metadata.pane_folder.as_deref(),
        u16::MAX,
    );
    let (title, pane_folder) = if pane_label.name_text.is_empty() {
        (pane_label.folder_text, String::new())
    } else {
        (pane_label.name_text, pane_label.folder_text)
    };
    let mut tab_text = (tab_metadata.tab_index + 1).to_string();
    if title_cell_count > 0 && !title.is_empty() {
        let whole_title = if pane_folder.is_empty() {
            title.clone()
        } else {
            format!("{title} {pane_folder}")
        };
        tab_text.push(' ');
        if get_text_width(&whole_title) <= title_cell_count {
            tab_text.push_str(&whole_title);
        } else {
            tab_text.push_str(&shorten_to_cell_count(&title, title_cell_count));
        }
    }
    if tab_metadata.has_waiting_pane {
        format!("{WAITING_TAB_MARK_TEXT} {tab_text}")
    } else {
        format!(" {tab_text} ")
    }
}

/// The text of one tab, colored for drawing. The `●` of a tab that is not active
/// takes the waiting mark's style; the `●` of the active tab takes the active
/// tab's style.
fn build_tab_line<'text>(tab_text: &'text str, is_active: bool, theme: &Theme) -> Line<'text> {
    if is_active {
        return Line::from(Span::styled(tab_text, compute_active_tab_style(theme)));
    }
    let tab_style = compute_tab_style(theme);
    match tab_text.strip_prefix(WAITING_TAB_MARK_TEXT) {
        Some(tab_text_after_mark) => Line::from(vec![
            Span::styled(WAITING_TAB_MARK_TEXT, compute_waiting_tab_mark_style(theme)),
            Span::styled(tab_text_after_mark, tab_style),
        ]),
        None => Line::from(Span::styled(tab_text, tab_style)),
    }
}
