//! The buttons on the top border of the tiled pane under the pointer: split
//! right, split down, float, zoom and close.
//!
//! They take 11 cells at the right end of the top border, left of the corner
//! and of the pane's client chips: ` │ ─ ⧉ □ ✕ `.

use ratatui::layout::Rect as RatatuiRect;

use koshi_core::geometry::{Direction, Point};
use koshi_core::ids::PaneId;

use crate::hit_test::{
    compute_viewport_area, find_pane_content_rect, resolve_hit_region, HitRegion,
};
use crate::render::{is_placement_handle_shown, PaintedClientChipGroups, FULLSCREEN_TAG_TEXT};
use crate::snapshot::FrameLayout;

#[cfg(test)]
mod tests;

/// The cells of the strip: a blank cell, then each mark and a blank cell.
const PANE_BUTTON_STRIP_COLUMN_COUNT: u16 = 11;

/// The cells a waiting pane's label needs to show `●`: a blank cell, the mark
/// and one more cell.
const WAITING_LABEL_COLUMN_COUNT: u16 = 3;

/// The first column of the pane label, counted from the pane's left corner.
const LABEL_START_COLUMN: u16 = 4;

/// One button of the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneButton {
    /// Splits the pane to the right.
    SplitRight,
    /// Splits the pane downward.
    SplitDown,
    /// Moves the pane into a floating pane.
    Float,
    /// Zooms the pane.
    Zoom,
    /// Ends the zoom of the pane.
    Unzoom,
    /// Closes the pane.
    Close,
}

/// The buttons of a pane, left to right. `is_zoomed` gives
/// [`Unzoom`](PaneButton::Unzoom) in place of [`Zoom`](PaneButton::Zoom).
pub(crate) fn list_pane_buttons(is_zoomed: bool) -> [PaneButton; 5] {
    [
        PaneButton::SplitRight,
        PaneButton::SplitDown,
        PaneButton::Float,
        if is_zoomed {
            PaneButton::Unzoom
        } else {
            PaneButton::Zoom
        },
        PaneButton::Close,
    ]
}

impl PaneButton {
    /// The one-cell mark of the button.
    pub(crate) fn get_mark_text(self) -> &'static str {
        match self {
            PaneButton::SplitRight => "│",
            PaneButton::SplitDown => "─",
            PaneButton::Float => "⧉",
            PaneButton::Zoom | PaneButton::Unzoom => "□",
            PaneButton::Close => "✕",
        }
    }
}

/// The cells of the strip of a pane whose box is `pane_area`, in screen cells.
///
/// The strip ends at `chip_start_column`, the first cell of the pane's client
/// chips, else before the right corner. `None` when the strip does not fit
/// right of the grab handle with room for a waiting pane's `●`, and for a
/// zoomed pane for its `[fullscreen]` tag too, or when it reaches past
/// `viewport_area`. A pane 19 columns wide has a strip; a zoomed one needs 33.
pub(crate) fn compute_pane_button_strip(
    pane_area: RatatuiRect,
    chip_start_column: Option<u16>,
    is_zoomed: bool,
    viewport_area: RatatuiRect,
) -> Option<RatatuiRect> {
    let end_column = chip_start_column.unwrap_or_else(|| pane_area.right().saturating_sub(1));
    let start_column = end_column.checked_sub(PANE_BUTTON_STRIP_COLUMN_COUNT)?;
    let tag_column_count = if is_zoomed {
        FULLSCREEN_TAG_TEXT.len() as u16
    } else {
        0
    };
    let first_free_column = pane_area
        .x
        .saturating_add(LABEL_START_COLUMN + WAITING_LABEL_COLUMN_COUNT + tag_column_count);
    let is_inside_viewport = pane_area.y >= viewport_area.top()
        && pane_area.y < viewport_area.bottom()
        && end_column <= viewport_area.right();
    (start_column >= first_free_column && is_inside_viewport).then_some(RatatuiRect {
        x: start_column,
        y: pane_area.y,
        width: PANE_BUTTON_STRIP_COLUMN_COUNT,
        height: 1,
    })
}

/// The button at one screen cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneButtonHit {
    /// The pane whose top border holds the button.
    pub pane_id: PaneId,
    /// The button.
    pub pane_button: PaneButton,
    /// The column of the button's mark.
    pub start_column: u16,
}

/// The button `frame_layout` draws at `screen_point`, with the client chips of
/// `client_chip_groups`, the groups that frame painted. A button takes its
/// mark's cell and the blank cell after it.
///
/// `None` when the point is on no top border of a tiled pane of the active tab,
/// when the chrome of `frame_layout` shows no buttons on that pane, or when the
/// pane has no room for the strip.
#[must_use]
pub fn find_pane_button(
    frame_layout: FrameLayout<'_>,
    client_chip_groups: &PaintedClientChipGroups,
    screen_point: Point,
) -> Option<PaneButtonHit> {
    let HitRegion::PaneBorder {
        pane_id,
        side: Direction::Up,
        ..
    } = resolve_hit_region(frame_layout.clone(), screen_point)
    else {
        return None;
    };
    if !is_placement_handle_shown(pane_id, &frame_layout.viewer_chrome) {
        return None;
    }
    let layout_area = &frame_layout
        .session_snapshot
        .active_tab_snapshot
        .layout_area;
    layout_area.find_visible_pane_slot(pane_id)?;
    let is_zoomed = layout_area.is_pane_zoomed(pane_id);
    let viewport_area = compute_viewport_area(frame_layout.clone());
    let content_rect = find_pane_content_rect(frame_layout, pane_id)?;
    let pane_area = RatatuiRect {
        x: content_rect.origin.column.saturating_sub(1),
        y: content_rect.origin.row.saturating_sub(1),
        width: content_rect.size.column_count.saturating_add(2),
        height: content_rect.size.row_count.saturating_add(2),
    };
    let strip_area = compute_pane_button_strip(
        pane_area,
        client_chip_groups.find_tiled_chip_start_column(pane_id),
        is_zoomed,
        viewport_area,
    )?;
    let column_offset = screen_point.column.checked_sub(strip_area.x + 1)?;
    let pane_button = *list_pane_buttons(is_zoomed).get(usize::from(column_offset / 2))?;
    Some(PaneButtonHit {
        pane_id,
        pane_button,
        start_column: strip_area.x + 1 + column_offset / 2 * 2,
    })
}
