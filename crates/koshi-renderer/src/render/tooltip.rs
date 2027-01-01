//! The tooltip: the box that opens at the client chip, `+N` mark, chrome
//! button or pane button under the pointer and says what it stands for.
//!
//! A client chip or a `+N` mark opens the box that
//! [`solve_client_chip_tooltip`] builds. A tab opens a box with the tab's
//! generated name. The tabline's tray button ` ⧉ `, its
//! notification button ` ● ` and the statusline's button `[?]` open a box
//! with one text row: the button's name, then the keys of the current mode
//! that run the button's action. A pane button opens the same box. The button
//! `[?]` with `<A-/>` bound to `core:toggle-keybinding-hint-popup` reads
//! `Keybindings  Alt+/`.
//!
//! The box draws last, over every other surface, the keybinding hint popup
//! included. It is not a hit region: a cell under it classifies as the cell
//! beneath it. The box opens below the hovered row, moves left at the
//! viewport's right edge, and opens above the row when it does not fit below.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect as RatatuiRect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use koshi_core::action::ActionReference;
use koshi_core::display_width::compute_text_display_width;
use koshi_core::geometry::{Direction, Point};
use koshi_core::ids::{PaneId, TabId};

use crate::hit_test::{find_statusline_area, find_tabline_area, HitRegion};
use crate::keybinding_hint_popup::{format_chord_sequence_text, KEYBINDING_HINT_POPUP_TITLE_TEXT};
use crate::notification::NOTIFICATION_CENTER_TITLE_TEXT;
use crate::pane_buttons::{find_pane_button, PaneButton};
use crate::session_list::SESSION_LIST_TITLE_TEXT;
use crate::snapshot::{FrameLayout, KeymapHints, RenderSnapshot};
use crate::statusline_hints::find_keybinding_hint_popup_button_column;
use crate::theme::Theme;

use super::client_chip_tooltip::{
    find_client_chip_hover, solve_client_chip_tooltip, ClientChipHover,
};
use super::floating::clear_overlay_area;
use super::style::compute_focused_border_style;
use super::PaintedClientChipGroups;
use super::{draw_pane_border, set_line_clipped, DrawnRows};

#[cfg(test)]
mod tests;

/// The cells the box spends on its two border columns and its two padding
/// columns.
const TOOLTIP_CHROME_CELL_COUNT: u16 = 4;

/// The narrowest box: its two border columns, its two padding columns, and one
/// text cell.
const MINIMUM_TOOLTIP_WIDTH: u16 = 5;

/// The box drawn for the client chip, `+N` mark or chrome button under the
/// pointer, at `rect` in screen cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tooltip {
    /// The box: its border and every text row.
    pub(super) rect: RatatuiRect,
    /// The title in the top border, after the left corner.
    pub(super) title: Line<'static>,
    /// The text rows inside the border, top to bottom.
    pub(super) text_rows: Vec<Line<'static>>,
}

impl Tooltip {
    /// The rows the box covers.
    pub fn list_rows(&self) -> std::ops::Range<u16> {
        self.rect.y..self.rect.bottom()
    }

    /// The box's screen rectangle.
    pub fn get_rect(&self) -> RatatuiRect {
        self.rect
    }
}

/// What the viewer's pointer rests on that opens a tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooltipHover {
    /// A client chip or a `+N` mark.
    ClientChip(ClientChipHover),
    /// A button of the tabline, of the statusline or of a pane's top border.
    ChromeButton(ChromeButtonHover),
}

/// A button koshi draws: one on its own rows that opens or closes one of the
/// viewer's surfaces, or one on a pane's top border.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeButton {
    /// The session name on the tabline: `core:toggle-session-list`.
    SessionList,
    /// The tabline's tray button ` ⧉ `: `core:toggle-floating-pane-tray`.
    FloatingPaneTray,
    /// The tabline's notification button ` ● `:
    /// `core:toggle-notification-center`.
    NotificationCenter,
    /// The statusline's button `[?]`: `core:toggle-keybinding-hint-popup`.
    KeybindingHintPopup,
    /// A tab of the tabline: a click on it shows that tab.
    Tab {
        /// The tab.
        tab_id: TabId,
    },
    /// A button on the top border of a tiled pane ([`find_pane_button`]).
    Pane {
        /// The pane whose border holds the button.
        pane_id: PaneId,
        /// The button.
        pane_button: PaneButton,
    },
}

/// The chrome button under the viewer's pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromeButtonHover {
    /// The hovered button.
    pub chrome_button: ChromeButton,
    /// The row the button is drawn on.
    pub row_index: u16,
    /// The first column of the button.
    pub start_column: u16,
}

/// The tooltip hover at `pointer_position`, or `None` when the pointer opens
/// no tooltip there.
///
/// `hit_region` is the region [`resolve_hit_region`](crate::resolve_hit_region)
/// gives the pointer cell. A tab gives its hover at its first column. The tray
/// button, the notification button and the
/// button `[?]` give their [`ChromeButtonHover`], at the first column the
/// frame draws the button at: the tabline layout of `client_chip_groups` for
/// the tabline's buttons, and the statusline row of `frame_layout`, three
/// columns from its right end, for `[?]`. A button on a pane's top border
/// ([`find_pane_button`]) gives its hover at its mark's column. Every other
/// region gives the [`ClientChipHover`] of the chip or mark under the
/// pointer, or `None` over no chip.
pub fn find_tooltip_hover(
    frame_layout: FrameLayout<'_>,
    client_chip_groups: &PaintedClientChipGroups,
    hit_region: HitRegion,
    pointer_position: Point,
) -> Option<TooltipHover> {
    let chrome_button = match hit_region {
        HitRegion::SessionListButton => ChromeButton::SessionList,
        HitRegion::FloatingPaneTrayButton => ChromeButton::FloatingPaneTray,
        HitRegion::NotificationButton => ChromeButton::NotificationCenter,
        HitRegion::KeybindingHintPopupButton => ChromeButton::KeybindingHintPopup,
        HitRegion::Tab { tab_id } => ChromeButton::Tab { tab_id },
        _ => {
            let is_on_top_border = matches!(
                hit_region,
                HitRegion::PaneBorder {
                    side: Direction::Up,
                    ..
                }
            );
            let pane_button_hit = is_on_top_border
                .then(|| {
                    find_pane_button(frame_layout.clone(), client_chip_groups, pointer_position)
                })
                .flatten();
            if let Some(pane_button_hit) = pane_button_hit {
                return Some(TooltipHover::ChromeButton(ChromeButtonHover {
                    chrome_button: ChromeButton::Pane {
                        pane_id: pane_button_hit.pane_id,
                        pane_button: pane_button_hit.pane_button,
                    },
                    row_index: pointer_position.row,
                    start_column: pane_button_hit.start_column,
                }));
            }
            return find_client_chip_hover(
                frame_layout,
                client_chip_groups,
                hit_region,
                pointer_position,
            )
            .map(TooltipHover::ClientChip);
        }
    };
    let start_column = match chrome_button {
        // `find_pane_button` above returns a pane button's hover.
        ChromeButton::Pane { .. } => return None,
        ChromeButton::SessionList => find_tabline_area(frame_layout).x,
        ChromeButton::FloatingPaneTray => {
            client_chip_groups
                .tabline_layout
                .as_ref()?
                .floating_pane_tray_button_column?
        }
        ChromeButton::NotificationCenter => {
            client_chip_groups
                .tabline_layout
                .as_ref()?
                .notification_button_columns
                .as_ref()?
                .start
        }
        ChromeButton::KeybindingHintPopup => {
            find_keybinding_hint_popup_button_column(find_statusline_area(frame_layout)?)?
        }
        ChromeButton::Tab { tab_id } => {
            let tabs_metadata = &frame_layout.session_snapshot.tabs_metadata;
            client_chip_groups
                .tabline_layout
                .as_ref()?
                .visible_tab_spans
                .iter()
                .find(|visible_tab_span| {
                    tabs_metadata[visible_tab_span.tab_metadata_index].tab_id == tab_id
                })?
                .start_column
        }
    };
    Some(TooltipHover::ChromeButton(ChromeButtonHover {
        chrome_button,
        row_index: pointer_position.row,
        start_column,
    }))
}

/// Solve the tooltip of `tooltip_hover` over `viewport_area`: a chip's or a
/// mark's from `render_snapshot` and `client_chip_groups`
/// ([`solve_client_chip_tooltip`]), and a chrome button's from the current
/// mode's bindings `keymap_hints` ([`solve_chrome_button_tooltip`]). `None`
/// when the box has no room.
pub(crate) fn solve_tooltip(
    render_snapshot: &RenderSnapshot,
    viewport_area: RatatuiRect,
    theme: &Theme,
    keymap_hints: &KeymapHints,
    client_chip_groups: &PaintedClientChipGroups,
    tooltip_hover: TooltipHover,
) -> Option<Tooltip> {
    match tooltip_hover {
        TooltipHover::ClientChip(client_chip_hover) => solve_client_chip_tooltip(
            render_snapshot,
            viewport_area,
            theme,
            client_chip_groups,
            client_chip_hover,
        ),
        TooltipHover::ChromeButton(chrome_button_hover) => {
            let text_row = match chrome_button_hover.chrome_button {
                ChromeButton::Tab { tab_id } => Line::from(
                    render_snapshot
                        .session_snapshot
                        .tabs_metadata
                        .iter()
                        .find(|tab_metadata| tab_metadata.tab_id == tab_id)?
                        .tab_name
                        .clone(),
                ),
                chrome_button => build_chrome_button_text_row(keymap_hints, chrome_button)?,
            };
            solve_chrome_button_tooltip(text_row, viewport_area, chrome_button_hover)
        }
    }
}

/// The tooltip of the chrome button `chrome_button_hover`: no title, and the
/// one text row `text_row`, placed at the button. `None` when neither the row
/// under the button nor the row over it has room for the box.
fn solve_chrome_button_tooltip(
    text_row: Line<'static>,
    viewport_area: RatatuiRect,
    chrome_button_hover: ChromeButtonHover,
) -> Option<Tooltip> {
    let text_rows = vec![text_row];
    let (side, text_row_count) = choose_tooltip_side(
        chrome_button_hover.row_index,
        text_rows.len(),
        viewport_area,
    )?;
    let title = Line::default();
    let content_width = compute_tooltip_content_width(&title, &text_rows);
    let rect = place_tooltip_rect(
        chrome_button_hover.row_index,
        chrome_button_hover.start_column,
        content_width,
        text_row_count,
        side,
        viewport_area,
    )?;
    Some(Tooltip {
        rect,
        title,
        text_rows,
    })
}

/// The text row of `chrome_button`'s tooltip: the button's name, then two
/// blank cells and, in bold, the keys of the shortest binding of
/// `keymap_hints` that fires the button's toggle action, the first in key
/// order among bindings of that length. With no such binding, the name alone.
///
/// The names read `Floating panes`, `Notifications` and `Keybindings`.
/// Example: `<A-/>` bound to `core:toggle-keybinding-hint-popup` gives
/// `Keybindings  Alt+/`, and `<C-p> w` bound to
/// `core:toggle-floating-pane-tray` gives `Floating panes  Ctrl+p w`. `None`
/// for a tab, which has no action of its own.
fn build_chrome_button_text_row(
    keymap_hints: &KeymapHints,
    chrome_button: ChromeButton,
) -> Option<Line<'static>> {
    let (button_name, toggle_action_name) = match chrome_button {
        ChromeButton::SessionList => (SESSION_LIST_TITLE_TEXT, "toggle-session-list"),
        ChromeButton::FloatingPaneTray => ("Floating panes", "toggle-floating-pane-tray"),
        ChromeButton::NotificationCenter => {
            (NOTIFICATION_CENTER_TITLE_TEXT, "toggle-notification-center")
        }
        ChromeButton::KeybindingHintPopup => (
            KEYBINDING_HINT_POPUP_TITLE_TEXT,
            "toggle-keybinding-hint-popup",
        ),
        ChromeButton::Pane { pane_button, .. } => match pane_button {
            PaneButton::SplitRight => ("Split right", "new-pane-right"),
            PaneButton::SplitDown => ("Split down", "new-pane-down"),
            PaneButton::Float => ("Float", "toggle-pane-floating"),
            PaneButton::Zoom => ("Zoom", "toggle-pane-fullscreen"),
            PaneButton::Unzoom => ("Unzoom", "toggle-pane-fullscreen"),
            PaneButton::Close => ("Close", "close-pane"),
        },
        ChromeButton::Tab { .. } => return None,
    };
    let toggle_action_reference = ActionReference::from_core_action_name(toggle_action_name)
        .expect("a built-in action name is valid");
    let mut text_spans = vec![Span::raw(button_name)];
    let toggle_key_sequence = keymap_hints
        .hint_bindings
        .iter()
        .filter(|hint_binding| hint_binding.action_reference == toggle_action_reference)
        .map(|hint_binding| &hint_binding.key_sequence)
        .min_by_key(|key_sequence| key_sequence.list_chords().len());
    if let Some(toggle_key_sequence) = toggle_key_sequence {
        text_spans.push(Span::raw("  "));
        text_spans.push(Span::styled(
            format_chord_sequence_text(toggle_key_sequence.list_chords()),
            Style::default().add_modifier(Modifier::BOLD),
        ));
    }
    Some(Line::from(text_spans))
}

/// The side of the hovered row the box opens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TooltipSide {
    /// The box starts one row under the hovered row.
    Below,
    /// The box ends one row over the hovered row.
    Above,
}

/// Draw `tooltip` over every other frame surface, the keybinding hint popup
/// included. Its title goes on the top
/// border after the left corner. Each text row starts one blank cell after
/// the left border. A row wider than the box ends in `…`.
pub(super) fn draw_tooltip(
    tooltip: &Tooltip,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    clear_overlay_area(tooltip.rect, drawn_rows, screen_buffer);
    draw_pane_border(
        tooltip.rect,
        compute_focused_border_style(theme),
        theme.border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
    if drawn_rows.is_row_drawn(tooltip.rect.y) {
        write_line_fitted(
            screen_buffer,
            RatatuiRect {
                x: tooltip.rect.x.saturating_add(1),
                y: tooltip.rect.y,
                width: tooltip.rect.width.saturating_sub(2),
                height: 1,
            },
            &tooltip.title,
        );
    }
    for (text_row_index, text_row) in tooltip.text_rows.iter().enumerate() {
        let row_index = tooltip
            .rect
            .y
            .saturating_add(1)
            .saturating_add(text_row_index as u16);
        if !drawn_rows.is_row_drawn(row_index) {
            continue;
        }
        write_line_fitted(
            screen_buffer,
            RatatuiRect {
                x: tooltip.rect.x.saturating_add(2),
                y: row_index,
                width: tooltip.rect.width.saturating_sub(4),
                height: 1,
            },
            text_row,
        );
    }
}

/// Write `line` at `line_area.x`. When the line is wider than
/// `line_area.width`, write its first `width - 1` cells and `…` in the last
/// cell.
pub(super) fn write_line_fitted(
    screen_buffer: &mut Buffer,
    line_area: RatatuiRect,
    line: &Line<'_>,
) {
    if compute_line_cell_count(line) <= line_area.width {
        set_line_clipped(
            screen_buffer,
            line_area.x,
            line_area.y,
            line,
            line_area.width,
        );
        return;
    }
    let next_column = set_line_clipped(
        screen_buffer,
        line_area.x,
        line_area.y,
        line,
        line_area.width.saturating_sub(1),
    );
    set_line_clipped(screen_buffer, next_column, line_area.y, &Line::from("…"), 1);
}

/// The width of `line` in cells.
pub(super) fn compute_line_cell_count(line: &Line<'_>) -> u16 {
    let cell_count = line
        .spans
        .iter()
        .map(|span| compute_text_display_width(&span.content))
        .sum::<usize>();
    u16::try_from(cell_count).unwrap_or(u16::MAX)
}

/// Return the side of the anchor and the number of text rows the box shows.
///
/// The four outcomes, with an example for a 10-row viewport:
/// - all rows below when they fit: anchor row 2, 3 text rows -> below, 3;
/// - all rows above when they fit: anchor row 7, 3 text rows -> above, 3;
/// - the side with more rows, cut to that side's row count: anchor row 4,
///   10 text rows -> below, 3;
/// - no side holds one text row: anchor row 1, 1 text row -> `None`.
pub(super) fn choose_tooltip_side(
    anchor_row_index: u16,
    text_row_count: usize,
    viewport_area: RatatuiRect,
) -> Option<(TooltipSide, usize)> {
    if text_row_count == 0 {
        return None;
    }
    let below_row_count = viewport_area
        .bottom()
        .saturating_sub(anchor_row_index.saturating_add(1))
        .saturating_sub(2) as usize;
    let above_row_count = anchor_row_index
        .saturating_sub(viewport_area.y)
        .saturating_sub(2) as usize;
    if below_row_count >= text_row_count {
        return Some((TooltipSide::Below, text_row_count));
    }
    if above_row_count >= text_row_count {
        return Some((TooltipSide::Above, text_row_count));
    }
    if below_row_count >= above_row_count && below_row_count > 0 {
        return Some((TooltipSide::Below, text_row_count.min(below_row_count)));
    }
    if above_row_count > 0 {
        return Some((TooltipSide::Above, text_row_count.min(above_row_count)));
    }
    None
}

/// The cells the widest title or text row needs.
pub(super) fn compute_tooltip_content_width(title: &Line<'_>, text_rows: &[Line<'_>]) -> u16 {
    std::iter::once(compute_line_cell_count(title))
        .chain(text_rows.iter().map(compute_line_cell_count))
        .max()
        .unwrap_or(0)
}

/// Where the box of `text_row_count` text rows sits, or `None` when the
/// viewport cannot hold it.
pub(super) fn place_tooltip_rect(
    anchor_row_index: u16,
    anchor_start_column: u16,
    content_width: u16,
    text_row_count: usize,
    side: TooltipSide,
    viewport_area: RatatuiRect,
) -> Option<RatatuiRect> {
    let text_row_count = u16::try_from(text_row_count).ok()?;
    let box_width = content_width
        .saturating_add(TOOLTIP_CHROME_CELL_COUNT)
        .min(viewport_area.width);
    if box_width < MINIMUM_TOOLTIP_WIDTH {
        return None;
    }
    let box_height = text_row_count.saturating_add(2);
    let box_column = anchor_start_column
        .min(viewport_area.right().saturating_sub(box_width))
        .max(viewport_area.x);
    let box_row = match side {
        TooltipSide::Below => anchor_row_index.saturating_add(1),
        TooltipSide::Above => anchor_row_index.saturating_sub(box_height),
    };
    if box_row < viewport_area.y || box_row.saturating_add(box_height) > viewport_area.bottom() {
        return None;
    }
    Some(RatatuiRect {
        x: box_column,
        y: box_row,
        width: box_width,
        height: box_height,
    })
}
