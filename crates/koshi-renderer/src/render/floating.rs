//! The frame of the floating pane tray, the notification center, the
//! keybinding hint popup and the prompt card, and the floating panes over the
//! tiled layer: where each one this viewer draws
//! sits in the frame, and how one is drawn.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect as RatatuiRect;
use ratatui::style::Style;

use koshi_core::action::ActionReference;
use koshi_core::geometry::{Point, Rect};
use koshi_core::ids::PaneId;
use koshi_core::key::Key;

use crate::border_glyphs::BorderGlyphSet;
use crate::floating_chrome::{
    compute_floating_frame_top, compute_floating_pane_layout_origin, compute_floating_pane_strip,
    FloatingFrameTop, FrameKey, FLOATING_CHROME_SIZE,
};
use crate::keybinding_hint_popup::format_chord_sequence_text;
use crate::notification::build_row_rect;
use crate::snapshot::{
    DrawnFloatingPaneSlot, FrameLayout, KeymapHints, PaneSnapshot, PlacementHandleHover,
    RenderSnapshot, ViewerChrome,
};

use super::{
    clear_drawn_rows, compute_pane_area, compute_pane_border_style, compute_symbol_display_width,
    draw_pane_border, draw_pane_contents, draw_panes, draw_peer_cursor_markers,
    draw_placement_hover_tints, draw_stack_headers, draw_too_small_overlay, get_area_origin,
    get_area_rect, get_text_width, list_visible_layout_area_panes, place_cell_rect,
    place_screen_rect, split_linked_cell_symbol, write_text_clipped, write_text_fitted, DrawnRows,
    FrameGeometry, FrameLayer, LayoutAreaSurface, PlacedLayoutArea,
};

/// The grab handle a floating pane draws on its titlebar strip.
const GRAB_HANDLE_TEXT: &str = "⣿⣿";

/// The pin toggle of a floating pane the viewing client has not pinned.
const UNPINNED_TOGGLE_TEXT: &str = "[ ]";

/// The pin toggle of a floating pane the viewing client pinned.
const PINNED_TOGGLE_TEXT: &str = "[⚪]";

/// The minimize button of a floating pane.
const MINIMIZE_BUTTON_TEXT: &str = "–";

/// The close button of a floating pane, of the tray and of the notification
/// center.
pub(super) const CLOSE_BUTTON_TEXT: &str = "✕";

/// One floating pane this viewer draws, placed in the frame: its drawn slot,
/// its box moved from pane-area cells to frame cells, and where its layout
/// area starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacedFloatingPane<'a> {
    /// The drawn slot this placement comes from.
    pub(crate) drawn_floating_pane_slot: DrawnFloatingPaneSlot<'a>,
    /// The floating pane's whole box: the strip row and the layout area.
    pub(crate) outer_area: RatatuiRect,
    /// The frame cell where the layout area's `(0, 0)` cell lands: the first
    /// cell below the strip.
    pub(crate) layout_origin: Point,
    /// `outer_area` cut to the pane area. The cells, images and cursor of the
    /// floating pane's panes show only here.
    pub(crate) visible_area: RatatuiRect,
}

impl<'a> PlacedFloatingPane<'a> {
    /// Each pane of this floating pane's tree that is visible, has a content
    /// rect and has a pane snapshot in `render_snapshot`, in pane slot order
    /// ([`list_visible_layout_area_panes`]): its snapshot, its content rect
    /// placed at the layout origin, and that rect cut to the visible area.
    pub(crate) fn list_visible_panes(
        &self,
        render_snapshot: &'a RenderSnapshot,
    ) -> impl Iterator<Item = (&'a PaneSnapshot, RatatuiRect, RatatuiRect)> + 'a {
        let visible_area = self.visible_area;
        list_visible_layout_area_panes(
            render_snapshot,
            &self.drawn_floating_pane_slot.floating_pane_slot.layout_area,
            self.layout_origin,
        )
        .map(move |(pane_snapshot, content_area)| {
            (
                pane_snapshot,
                content_area,
                content_area.intersection(visible_area),
            )
        })
    }

    /// Whether the pointer rests on this floating pane's grab handle:
    /// `viewer_chrome.placement_handle_hover` is
    /// [`FloatingHandle`](PlacementHandleHover::FloatingHandle) of its
    /// floating pane id and pin state.
    pub(crate) fn is_grab_handle_hovered(&self, viewer_chrome: &ViewerChrome) -> bool {
        let floating_pane_slot = self.drawn_floating_pane_slot.floating_pane_slot;
        viewer_chrome.placement_handle_hover
            == Some(PlacementHandleHover::FloatingHandle {
                floating_pane_id: floating_pane_slot.floating_pane_id,
                is_pinned: floating_pane_slot.is_pinned,
            })
    }

    /// The content rect of `pane_id`, a visible pane of this floating pane's
    /// tree, placed at the layout origin, and that rect cut to the visible
    /// area. `None` when the tree holds no visible slot of `pane_id`.
    pub(crate) fn find_pane_content_areas(
        &self,
        pane_id: PaneId,
    ) -> Option<(RatatuiRect, RatatuiRect)> {
        let content_rect = self
            .drawn_floating_pane_slot
            .floating_pane_slot
            .layout_area
            .find_visible_pane_slot(pane_id)?
            .content_rect?;
        let content_area = place_cell_rect(content_rect, self.layout_origin);
        Some((content_area, content_area.intersection(self.visible_area)))
    }
}

/// The floating panes this viewer draws in this frame, back to front
/// ([`FrameLayout::list_drawn_floating_pane_slots`](crate::snapshot::FrameLayout::list_drawn_floating_pane_slots)),
/// each moved from pane-area cells by the origin of the pane area that
/// `committed_regions` leave inside `viewport_area`.
///
/// A slot with outer rect `(150, 4)` `40x12` on a viewport whose pane area
/// starts at `(0, 1)` has its outer area at `(150, 5)` and its layout origin
/// at `(150, 6)`.
pub(crate) fn list_placed_floating_panes<'a>(
    frame_layout: FrameLayout<'a>,
    viewport_area: RatatuiRect,
) -> Vec<PlacedFloatingPane<'a>> {
    let Some(committed_regions) = frame_layout.committed_regions else {
        return Vec::new();
    };
    let pane_area = compute_pane_area(committed_regions, viewport_area);
    let pane_area_origin = get_area_origin(pane_area);
    frame_layout
        .list_drawn_floating_pane_slots()
        .map(|drawn_floating_pane_slot| {
            let outer_area = place_cell_rect(drawn_floating_pane_slot.outer_rect, pane_area_origin);
            PlacedFloatingPane {
                drawn_floating_pane_slot,
                outer_area,
                layout_origin: compute_floating_pane_layout_origin(get_area_rect(outer_area)),
                visible_area: outer_area.intersection(pane_area),
            }
        })
        .collect()
}

/// Draw one placed floating pane over every cell drawn before it, in this
/// order:
///
/// 1. Blanks its box and the glyph that reaches into it from the left
///    ([`clear_overlay_area`]).
/// 2. Writes the grab handle `⣿⣿`, the pin toggle `[ ]` (`[⚪]` while the slot
///    is pinned), the minimize button `–` and the close button `✕` on the
///    strip row, each where [`compute_floating_pane_strip`] places it, in the
///    style [`compute_pane_border_style`] gives the slot's input pane: the
///    attention style while that pane waits for a person, else the placement
///    hover style while `viewer_chrome.placement_handle_hover` is
///    [`FloatingHandle`](PlacementHandleHover::FloatingHandle) of that pane
///    with its pin state.
/// 3. Draws the layout area at the layout origin as the tiled layer draws a
///    tab ([`LayoutAreaSurface::FloatingPane`]): the pane boxes with their
///    labels, pane chips and scroll positions, the pane cells, the placement
///    hover tint, the peer cursor markers and the stack headers with their
///    pane chips. The titlebar strip draws no pane chip. The pane cells and the
///    tint are cut to the visible area. No pane draws a placement handle, and
///    while that hover is `FloatingHandle`, every pane takes the placement
///    hover style and tint. While every pane of the layout area is suppressed,
///    it draws `Terminal too small — enlarge window` centered in the visible
///    cells below the strip instead ([`draw_too_small_overlay`]).
///
/// The floating pane is the one at `floating_pane_index` of
/// `frame_geometry`'s placed floating panes, drawn in `frame_geometry`'s
/// theme with its viewer chrome. Its tint areas, peer cursor markers and pane
/// chip groups are those `frame_geometry` holds for its layer. Every step
/// runs only over the rows `drawn_rows` draws. A box on no drawn row is not
/// drawn.
pub(super) fn draw_floating_pane(
    frame_geometry: &FrameGeometry<'_>,
    floating_pane_index: usize,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let render_snapshot = frame_geometry.render_snapshot;
    let theme = frame_geometry.theme;
    let viewer_chrome = frame_geometry.viewer_chrome;
    let placed_floating_pane = &frame_geometry.placed_floating_panes[floating_pane_index];
    let frame_layer = FrameLayer::FloatingPane {
        floating_pane_index,
    };
    let floating_pane_slot = placed_floating_pane
        .drawn_floating_pane_slot
        .floating_pane_slot;
    let outer_area = placed_floating_pane.outer_area;
    if !drawn_rows.is_area_drawn(outer_area) {
        return;
    }
    clear_overlay_area(outer_area, drawn_rows, screen_buffer);
    let is_grab_handle_hovered = placed_floating_pane.is_grab_handle_hovered(viewer_chrome);
    if drawn_rows.is_row_drawn(outer_area.y) {
        let strip_style = compute_pane_border_style(
            render_snapshot,
            floating_pane_slot.pane_id,
            render_snapshot
                .find_pane_snapshot(floating_pane_slot.pane_id)
                .is_some_and(|pane_snapshot| pane_snapshot.is_waiting),
            is_grab_handle_hovered,
            viewer_chrome,
            theme,
        );
        let strip = compute_floating_pane_strip(get_area_rect(outer_area));
        let pin_toggle_text = if floating_pane_slot.is_pinned {
            PINNED_TOGGLE_TEXT
        } else {
            UNPINNED_TOGGLE_TEXT
        };
        let strip_parts = [
            (strip.grab_handle_rect, GRAB_HANDLE_TEXT),
            (strip.pin_toggle_rect, pin_toggle_text),
            (strip.minimize_button_rect, MINIMIZE_BUTTON_TEXT),
            (strip.close_button_rect, CLOSE_BUTTON_TEXT),
        ];
        for (part_rect, part_text) in strip_parts {
            if let Some(part_rect) = part_rect {
                write_text_clipped(screen_buffer, part_rect, part_text, strip_style);
            }
        }
    }

    let layout_area = &floating_pane_slot.layout_area;
    if layout_area.is_every_pane_suppressed {
        let below_strip_area = place_screen_rect(Rect::from_origin_and_size(
            placed_floating_pane.layout_origin,
            layout_area.solved_size,
        ))
        .intersection(placed_floating_pane.visible_area);
        draw_too_small_overlay(below_strip_area, drawn_rows, screen_buffer);
        return;
    }
    let placed_layout_area = PlacedLayoutArea {
        layout_area,
        layout_area_surface: LayoutAreaSurface::FloatingPane {
            is_grab_handle_hovered,
        },
        layout_origin: placed_floating_pane.layout_origin,
        content_clip_area: placed_floating_pane.visible_area,
        pane_chip_groups: frame_geometry
            .pane_chip_groups
            .list_layer_groups(frame_layer),
    };
    draw_panes(
        render_snapshot,
        placed_layout_area,
        viewer_chrome,
        None,
        theme,
        drawn_rows,
        screen_buffer,
    );
    draw_pane_contents(
        render_snapshot,
        placed_layout_area,
        theme,
        drawn_rows,
        screen_buffer,
    );
    draw_placement_hover_tints(
        frame_geometry.list_placement_hover_tint_areas(frame_layer),
        drawn_rows,
        screen_buffer,
    );
    draw_peer_cursor_markers(
        frame_geometry
            .peer_cursor_markers
            .list_layer_markers(frame_layer),
        drawn_rows,
        screen_buffer,
    );
    draw_stack_headers(
        render_snapshot,
        placed_layout_area,
        viewer_chrome,
        None,
        theme,
        drawn_rows,
        screen_buffer,
    );
}

/// Blank the box `outer_area` and the glyph that reaches into it from the left
/// ([`clear_overlay_area`]), then draw its border ring in `chrome_style`, over
/// the rows `drawn_rows` draws. This is the ring of the notification center,
/// the toast, the floating pane tray, the keybinding hint popup and the prompt
/// card.
pub(super) fn draw_frame_ring(
    outer_area: RatatuiRect,
    chrome_style: Style,
    border_glyph_set: BorderGlyphSet,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    clear_overlay_area(outer_area, drawn_rows, screen_buffer);
    draw_pane_border(
        outer_area,
        chrome_style,
        border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
}

/// Draw the frame of the box `outer_area` over every cell drawn before it, in
/// `chrome_style`, and return where its top border parts sit
/// ([`compute_floating_frame_top`]). In this order:
///
/// 1. Blanks the box and draws its border ring ([`draw_frame_ring`]).
/// 2. Draws the close button `✕` on the top border, one blank cell on each
///    side of it.
///
/// The component writes its title into the returned title cells
/// ([`write_frame_label`]) and its keys into the bottom border
/// ([`draw_frame_keys`]). Every step runs
/// only over the rows `drawn_rows` draws.
///
/// Example: a `24`-column box at `(0, 0)` reads
/// `╭─────────────────── ✕ ╮` on its first row.
pub(super) fn draw_floating_frame(
    outer_area: RatatuiRect,
    chrome_style: Style,
    border_glyph_set: BorderGlyphSet,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) -> FloatingFrameTop {
    draw_frame_ring(
        outer_area,
        chrome_style,
        border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
    let frame_top = compute_floating_frame_top(get_area_rect(outer_area));
    if let Some(close_button_rect) = frame_top.close_button_rect {
        if drawn_rows.is_row_drawn(close_button_rect.origin.row) {
            write_frame_label(
                screen_buffer,
                close_button_rect,
                CLOSE_BUTTON_TEXT,
                chrome_style,
            );
        }
    }
    frame_top
}

/// Write `label_text` in the one-row `label_rect` of a border, in
/// `label_style`: whole when it fits, and ending in `…` when it is wider. The
/// cell before the rect and the cell after the text are blank. An empty text
/// writes nothing.
pub(super) fn write_frame_label(
    screen_buffer: &mut Buffer,
    label_rect: Rect,
    label_text: &str,
    label_style: Style,
) {
    if label_text.is_empty() {
        return;
    }
    let shown_column_count = get_text_width(label_text).min(label_rect.size.column_count);
    let row = label_rect.origin.row;
    let blank_columns = [
        label_rect.origin.column.checked_sub(1),
        Some(label_rect.origin.column + shown_column_count),
    ];
    for blank_column in blank_columns.into_iter().flatten() {
        write_text_clipped(
            screen_buffer,
            build_row_rect(blank_column, row, 1),
            " ",
            label_style,
        );
    }
    write_text_fitted(screen_buffer, label_rect, label_text, label_style);
}

/// The cells between two entries of the keys on a bottom border.
const FRAME_KEY_SEPARATOR_TEXT: &str = " · ";

/// The text of `frame_keys` on a bottom border, at most `column_count` cells
/// wide: `↑↓ move · Esc close`. Each entry shows one key of each of its
/// actions, as `keymap_hints` binds them, then its verb. A named key wins over
/// a character, and a shorter sequence over a longer one. An entry whose
/// actions have no key is left out. While the text is too wide, the entry
/// before the last one goes, and the last entry goes when it alone does not
/// fit.
pub(super) fn format_frame_key_text(
    frame_keys: &[FrameKey],
    keymap_hints: &KeymapHints,
    column_count: u16,
) -> String {
    let find_key_text = |action_name: &str| {
        let action_reference = ActionReference::from_core_action_name(action_name).ok()?;
        keymap_hints
            .hint_bindings
            .iter()
            .filter(|hint_binding| hint_binding.action_reference == action_reference)
            .map(|hint_binding| hint_binding.key_sequence.list_chords())
            .min_by_key(|key_chords| {
                let is_character = matches!(key_chords[0].key, Key::Char(_));
                (key_chords.len(), is_character)
            })
            .map(format_chord_sequence_text)
    };
    let mut entry_texts: Vec<String> = frame_keys
        .iter()
        .filter_map(|frame_key| {
            let key_text: String = frame_key
                .action_names
                .iter()
                .filter_map(|action_name| find_key_text(action_name))
                .collect();
            (!key_text.is_empty()).then(|| format!("{key_text} {}", frame_key.verb))
        })
        .collect();
    loop {
        let frame_key_text = entry_texts.join(FRAME_KEY_SEPARATOR_TEXT);
        if get_text_width(&frame_key_text) <= column_count {
            return frame_key_text;
        }
        let dropped_entry_index = entry_texts.len().saturating_sub(2);
        entry_texts.remove(dropped_entry_index);
    }
}

/// Write `frame_keys` on the bottom border of the box `outer_area`, one blank
/// cell on each side, from column 2 ([`format_frame_key_text`]). With
/// `position_text`, such as ` 3/12 `, that text ends two cells before the
/// right corner and the keys take the cells before it. A position text that
/// does not fit between the corners is left out. Writes nothing on a row
/// `drawn_rows` does not draw, and on a box of fewer than 2 rows.
pub(super) fn draw_frame_keys(
    outer_area: RatatuiRect,
    frame_keys: &[FrameKey],
    keymap_hints: &KeymapHints,
    position_text: Option<&str>,
    chrome_style: Style,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let bottom_row = outer_area.bottom().saturating_sub(1);
    if outer_area.height < FLOATING_CHROME_SIZE.row_count || !drawn_rows.is_row_drawn(bottom_row) {
        return;
    }
    // The corner and one blank cell on each side.
    let mut key_column_count = outer_area.width.saturating_sub(4);
    if let Some(position_text) = position_text {
        let position_column_count = get_text_width(position_text);
        let position_start_column = outer_area
            .right()
            .saturating_sub(2)
            .checked_sub(position_column_count);
        if let Some(position_start_column) = position_start_column {
            if position_start_column > outer_area.x {
                write_text_clipped(
                    screen_buffer,
                    build_row_rect(position_start_column, bottom_row, position_column_count),
                    position_text,
                    chrome_style,
                );
                key_column_count = key_column_count.saturating_sub(position_column_count);
            }
        }
    }
    let frame_key_text = format_frame_key_text(frame_keys, keymap_hints, key_column_count);
    if frame_key_text.is_empty() {
        return;
    }
    write_frame_label(
        screen_buffer,
        build_row_rect(outer_area.x + 2, bottom_row, key_column_count),
        &frame_key_text,
        chrome_style,
    );
}

/// Blank every cell of `overlay_area` on each row `drawn_rows` draws, and the
/// glyph that starts left of `overlay_area` and reaches into it. The row is
/// read from its first column, and each glyph covers the number of columns
/// that [`compute_symbol_display_width`] gives its symbol, 1 at least.
/// Example: `世` at column `5` beside an area that starts at column `6`
/// becomes a blank at column `5` with the style `世` had, and `U+17D8` at
/// column `5` stays.
pub(super) fn clear_overlay_area(
    overlay_area: RatatuiRect,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    clear_drawn_rows(overlay_area, drawn_rows, screen_buffer);
    for row_index in drawn_rows.list_rows_between(overlay_area.top(), overlay_area.bottom()) {
        let mut column_index = screen_buffer.area.left();
        while column_index < overlay_area.x {
            let Some(glyph_cell) = screen_buffer.cell_mut((column_index, row_index)) else {
                break;
            };
            let glyph_width = compute_symbol_display_width(
                split_linked_cell_symbol(glyph_cell.symbol())
                    .map_or(glyph_cell.symbol(), |(_, glyph)| glyph),
            )
            .max(1);
            if column_index.saturating_add(glyph_width) > overlay_area.x {
                glyph_cell.set_symbol(" ");
            }
            column_index = column_index.saturating_add(glyph_width);
        }
    }
}

#[cfg(test)]
mod tests;
