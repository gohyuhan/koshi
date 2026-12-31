//! Mouse hit-testing: map a client-local screen cell to the UI region under it.
//!
//! A decoded mouse event carries a cell coordinate in the client's own screen
//! space (`(0, 0)` top-left, `column` rightward, `row` downward). Before koshi can act
//! on a click — focus a pane, drag a border, forward to a program — it must know
//! *what* that cell sits on. [`resolve_hit_region`] answers that from one frame's
//! [`FrameLayout`] — including its committed region solve — returning a
//! [`HitRegion`] label.
//! It only classifies; it never changes state and never forwards anything.
//!
//! The frame is read the same way [`crate::render`] draws it, so the region a
//! click lands on is the region that was painted there:
//!
//! - The viewer's open **keybinding hint popup** comes first. It is drawn over
//!   every other surface, the tabline and the statusline included. Its
//!   top border holds the floating chrome's close button `✕`.
//! - The **tabline** (top row) and the **statusline** (bottom row) are koshi-owned
//!   chrome painted last, over whatever lies beneath, so a click on those rows
//!   is chrome, not the pane under it. The statusline's last three cells hold
//!   the button `[?]`.
//! - The close control of the viewer's **toast** comes next. The toast is drawn
//!   over every other part of the pane area. Its other cells are no region: a
//!   click on them is the cell under the toast.
//! - The viewer's open **floating pane tray** comes next. It is drawn over the
//!   notification center and the floating panes, so a click on it is the tray,
//!   not the pane under it. Its top border holds the floating chrome's close
//!   button `✕`.
//! - The viewer's **notification center** comes next, on the cells its slide
//!   draws, while it is open and while it slides out. It is drawn over the
//!   floating panes. Its top border holds the floating chrome's close button
//!   `✕`.
//! - **Floating panes** come next, the top of this viewer's draw order first.
//!   They live in cells of the pane rectangle left by the committed region
//!   solve, with no letterbox offset, so a float drawn in the letterbox margin
//!   is hit there. Its titlebar strip row and the controls on it are separate
//!   regions. The rows below the strip hold its layout tree, classified as a
//!   tab's panes are, with no placement handle. A cell of a float that no
//!   pane box covers hits nothing.
//! - The rest is the **pane area**: the solved layout centered in that pane
//!   rectangle, with a dim letterbox margin around it when the client is larger
//!   than the size the layout was solved for. A click in that margin hits
//!   nothing.
//! - Inside the pane area, a pane's one-cell **border** ring is distinct from its
//!   **content**, and a collapsed stack member's title strip is its own region.
//!   A cell inside the pane area that no pane box covers hits nothing.

use koshi_core::geometry::{Direction, Point, Rect, Size};
use koshi_core::ids::{PaneId, TabId};
use ratatui::layout::Rect as RatatuiRect;

use crate::floating_chrome::{
    compute_floating_content_rect, compute_floating_frame_top, compute_floating_pane_layout_origin,
    compute_floating_pane_strip,
};
use crate::floating_pane_tray::{
    compute_tray_tile_count, find_drawn_floating_pane_tray_layout, FloatingPaneTrayLayout,
};
use crate::keybinding_hint_popup::find_keybinding_hint_popup_layout;
use crate::notification::{
    find_drawn_notification_center_layout, find_drawn_notification_toast_layout,
    NotificationCenterLayout, QuestionAnswer,
};
use crate::prompt_card::{find_prompt_card_layout, PromptCardButton};
use crate::render::{
    compute_content_rect, compute_pane_area, find_region_area, is_placement_handle_shown,
    solve_tabline_layout, ScrollArrow, FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT,
};
use crate::session_list::{find_session_list_layout, SessionListContent};
use crate::snapshot::{DrawnFloatingPaneSlot, FrameLayout, LayoutAreaSnapshot};
use crate::statusline_hints::find_keybinding_hint_popup_button_column;

/// The UI region under a client-local screen cell, as classified by
/// [`resolve_hit_region`].
///
/// Every variant names a region the renderer draws this frame.
/// [`None`](HitRegion::None) is a cell on none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitRegion {
    /// A pane's content area (inside its border) — the cells the program draws.
    PaneContent {
        /// The pane whose content was hit.
        pane_id: PaneId,
    },
    /// A pane's one-cell border ring, and which side of it.
    PaneBorder {
        /// The pane whose border was hit.
        pane_id: PaneId,
        /// The side the cell lies on. A corner cell resolves to the vertical
        /// side ([`Left`](Direction::Left)/[`Right`](Direction::Right)).
        side: Direction,
        /// The horizontal side ([`Up`](Direction::Up)/[`Down`](Direction::Down))
        /// a corner cell also lies on. `None` on every other border cell.
        corner_horizontal_side: Option<Direction>,
    },
    /// The painted placement handle in a tiled pane's top border, or the grab
    /// handle `⣿⣿` on a floating pane's titlebar strip.
    PlacementHandle {
        /// The pane whose handle was hit: the tiled pane, or the input pane of
        /// the floating pane.
        pane_id: PaneId,
    },
    /// A floating pane's titlebar strip, on a cell that holds no control.
    PaneTitlebar {
        /// The input pane of the floating pane whose strip was hit.
        pane_id: PaneId,
    },
    /// A floating pane's pin toggle `[ ]` or `[⚪]`.
    PanePinToggle {
        /// The input pane of the floating pane whose pin toggle was hit.
        pane_id: PaneId,
    },
    /// A floating pane's minimize button `–`.
    PaneMinimizeButton {
        /// The input pane of the floating pane whose minimize button was hit.
        pane_id: PaneId,
    },
    /// A floating pane's close button `✕`.
    PaneCloseButton {
        /// The input pane of the floating pane whose close button was hit.
        pane_id: PaneId,
    },
    /// A collapsed stack member's title strip; clicking it focuses that pane.
    StackHeader {
        /// The collapsed pane the strip represents.
        pane_id: PaneId,
    },
    /// A tab's ribbon in the tabline; clicking it selects that tab.
    Tab {
        /// The tab the ribbon represents.
        tab_id: TabId,
    },
    /// The left scroll arrow, shown when tabs are hidden off the left of a
    /// scrolled tab strip; clicking it steps the strip one tab toward the start.
    TablineScrollLeft,
    /// The right scroll arrow, shown when tabs are hidden off the right of a
    /// scrolled tab strip; clicking it steps the strip one tab toward the end.
    TablineScrollRight,
    /// The tabline's floating pane tray button ` ⧉ `; clicking it opens or
    /// closes the viewer's tray.
    FloatingPaneTrayButton,
    /// A slot of the viewer's open floating pane tray that shows a floating
    /// pane or the `+ new` tile; clicking a pane's tile minimizes or restores
    /// that pane, and clicking `+ new` creates a floating pane.
    FloatingPaneTrayTile {
        /// The tile's index, counted as
        /// [`FloatingPaneTray`](crate::snapshot::FloatingPaneTray) counts it:
        /// the pane's index in the session's
        /// [`floating_panes`](crate::snapshot::SessionSnapshot::floating_panes),
        /// or the index right after the last floating pane for `+ new`.
        tile_index: usize,
    },
    /// The tray top border's `minimize all` or `restore all` label; clicking it
    /// runs `core:toggle-minimize-all-floating-panes`.
    FloatingPaneTrayToggleMinimizeAll,
    /// The close button `✕` on the top border of the viewer's open floating
    /// pane tray; clicking it closes the tray.
    FloatingPaneTrayClose,
    /// A cell of the viewer's open floating pane tray off every tile, the
    /// label and the close button: its border, its title, a blank cell or an
    /// empty slot.
    FloatingPaneTray,
    /// The tabline's notification button ` ● ` or ` ●3 `; clicking it opens
    /// or closes the viewer's notification center.
    NotificationButton,
    /// The session name at the left of the tabline, which opens the session
    /// list.
    SessionListButton,
    /// The close button `✕` of the session list.
    SessionListClose,
    /// A row of the session list, by its index among the list's rows.
    SessionListRow {
        /// The row.
        row_index: usize,
    },
    /// Every other cell of the session list.
    SessionList,
    /// The close button `✕` on the top border of the viewer's notification
    /// center; clicking it closes the center.
    NotificationCenterClose,
    /// The label `Clear all` on the last content row of the viewer's
    /// notification center; clicking it clears the center.
    NotificationCenterClearAll,
    /// The label `Undo clear` on the last content row of the viewer's
    /// notification center; clicking it puts back what the last clear removed.
    NotificationCenterUndoClear,
    /// A cell of the body of the viewer's notification center, where its
    /// cards sit ([`find_notification_card_at`](crate::notification::find_notification_card_at)
    /// names the card).
    NotificationCenterBody,
    /// A cell of the viewer's notification center off its close button, its
    /// clear-all label and its body: its border, its title, or a blank cell.
    NotificationCenter,
    /// The close button `✕` on the top border of the viewer's open keybinding
    /// hint popup; clicking it closes the popup.
    KeybindingHintPopupClose,
    /// A cell of the viewer's open keybinding hint popup off its close button.
    KeybindingHintPopup,
    /// A button of the viewer's prompt card; clicking it runs the card
    /// action the button names.
    PromptCardButton {
        /// The button that was hit.
        card_button: PromptCardButton,
    },
    /// A cell of the viewer's prompt card off its buttons.
    PromptCard,
    /// The close control ` ✕ ` on the top border of the viewer's toast;
    /// clicking it slides the toast out.
    NotificationToastClose,
    /// The focus control ` ↗ ` on the top border of the viewer's toast about
    /// a pane; clicking it takes the viewer to that pane.
    NotificationToastFocusPane,
    /// An answer control on the top border of the viewer's toast about a
    /// question, such as ` Save` on a download offer; clicking it gives that
    /// answer.
    NotificationToastQuestionAnswer {
        /// The answer the control gives.
        question_answer: QuestionAnswer,
    },
    /// A cell of the viewer's toast, where this frame draws it, off its
    /// controls; clicking it opens the notification center on the toast's
    /// entry.
    NotificationToast,
    /// The tabline row, off any tab ribbon, arrow or tray button (session
    /// name, gap, or mode tag).
    Tabline,
    /// The statusline's button `[?]`; clicking it opens or closes the
    /// viewer's keybinding hint popup.
    KeybindingHintPopupButton,
    /// The keybinding statusline on the bottom row, off the button `[?]`.
    Statusline,
    /// No region: the letterbox margin, a cell inside the pane area or below
    /// a floating pane's strip that no pane box covers, the too-small overlay,
    /// or a zero-size viewport.
    None,
}

/// Classify the client-local screen cell `screen_point` against `frame_layout`.
///
/// Reads the frame in the renderer's own paint order so chrome wins over the
/// pane content beneath it: the viewer's open keybinding hint popup
/// ([`find_keybinding_hint_popup_layout`]) is tested first, then the committed
/// tabline and statusline regions, then the viewer's prompt card
/// ([`find_prompt_card_layout`]), then the controls and the rest of the
/// viewer's toast ([`find_drawn_notification_toast_layout`]), then the
/// viewer's open
/// floating pane tray ([`find_drawn_floating_pane_tray_layout`]), then the
/// viewer's open notification center
/// ([`find_drawn_notification_center_layout`]), then this viewer's drawn
/// floating panes from the top of the draw order down, then the tiled layer.
/// The tiled layout is centered inside the committed pane rectangle with a
/// letterbox margin that hits nothing.
#[must_use]
pub fn resolve_hit_region(frame_layout: FrameLayout<'_>, screen_point: Point) -> HitRegion {
    let viewport_area = compute_viewport_area(frame_layout.clone());
    if viewport_area.width == 0 || viewport_area.height == 0 {
        return HitRegion::None;
    }

    // The keybinding hint popup is painted over every other surface.
    if let Some(keybinding_hint_popup) = frame_layout.viewer_chrome.keybinding_hint_popup {
        if let Some(popup_layout) = find_keybinding_hint_popup_layout(
            Size {
                column_count: viewport_area.width,
                row_count: viewport_area.height,
            },
            keybinding_hint_popup.content_size,
        ) {
            if popup_layout
                .close_button_rect
                .is_some_and(|close_button_rect| close_button_rect.is_point_inside(screen_point))
            {
                return HitRegion::KeybindingHintPopupClose;
            }
            if popup_layout.popup_rect.is_point_inside(screen_point) {
                return HitRegion::KeybindingHintPopup;
            }
        }
    }

    // The session list is painted over every surface but the popup.
    if let Some(session_list) = &frame_layout.viewer_chrome.session_list {
        if let Some(list_region) = classify_session_list_region(
            session_list,
            Size {
                column_count: viewport_area.width,
                row_count: viewport_area.height,
            },
            screen_point,
        ) {
            return list_region;
        }
    }

    let active_layout_area = &frame_layout
        .session_snapshot
        .active_tab_snapshot
        .layout_area;
    // No room for any pane: the frame draws only the too-small overlay and the
    // popup, no chrome row and no pane.
    if active_layout_area.is_every_pane_suppressed {
        return HitRegion::None;
    }

    // The chrome rows are painted last, over the pane area beneath them: a cell
    // on those rows is chrome, whatever the layout put there.
    let tabline_rect = compute_tabline_area(frame_layout.clone(), viewport_area);
    if is_screen_point_inside(tabline_rect, screen_point) {
        return classify_tabline_region(frame_layout.clone(), tabline_rect, screen_point.column);
    }
    if let Some(statusline_rect) = compute_statusline_area(frame_layout.clone(), viewport_area) {
        if is_screen_point_inside(statusline_rect, screen_point) {
            let is_on_button = find_keybinding_hint_popup_button_column(statusline_rect)
                .is_some_and(|button_column| screen_point.column >= button_column);
            if is_on_button {
                return HitRegion::KeybindingHintPopupButton;
            }
            return HitRegion::Statusline;
        }
    }

    // The prompt card draws over the toast and the panes.
    if let Some(prompt_card) = frame_layout.viewer_chrome.prompt_card.as_ref() {
        let frame_pane_area = compute_frame_pane_area(frame_layout.clone(), viewport_area);
        if let Some(card_layout) = find_prompt_card_layout(prompt_card, frame_pane_area) {
            if let Some(card_button) = card_layout.find_button_at(screen_point) {
                return HitRegion::PromptCardButton { card_button };
            }
            if card_layout.card_rect.is_point_inside(screen_point) {
                return HitRegion::PromptCard;
            }
        }
    }

    // The toast draws over every other part of the pane area: its close,
    // focus and answer controls, then every other cell it draws.
    if let Some(toast_layout) = find_drawn_notification_toast_layout(frame_layout.clone()) {
        if toast_layout
            .close_rect
            .is_some_and(|close_rect| close_rect.is_point_inside(screen_point))
        {
            return HitRegion::NotificationToastClose;
        }
        if toast_layout
            .focus_pane_rect
            .is_some_and(|focus_pane_rect| focus_pane_rect.is_point_inside(screen_point))
        {
            return HitRegion::NotificationToastFocusPane;
        }
        if let Some((question_answer, _)) = toast_layout
            .question_answer_rects
            .into_iter()
            .flatten()
            .find(|(_, answer_rect)| answer_rect.is_point_inside(screen_point))
        {
            return HitRegion::NotificationToastQuestionAnswer { question_answer };
        }
        if toast_layout.drawn_rect.is_point_inside(screen_point) {
            return HitRegion::NotificationToast;
        }
    }

    // The open tray draws over the notification center and the floating panes.
    if let Some(tray_layout) = find_drawn_floating_pane_tray_layout(frame_layout.clone()) {
        if tray_layout.tray_rect.is_point_inside(screen_point) {
            return classify_floating_pane_tray_region(
                frame_layout.clone(),
                &tray_layout,
                screen_point,
            );
        }
    }

    // The notification center draws over the floating panes, on the cells
    // its slide draws.
    if let Some(center_layout) = find_drawn_notification_center_layout(frame_layout.clone()) {
        if let Some(resting_point) = center_layout.find_resting_point(screen_point) {
            return classify_notification_center_region(&center_layout, resting_point);
        }
    }

    // Floating panes draw over the tiled layer and its letterbox margin.
    let frame_pane_area = compute_frame_pane_area(frame_layout.clone(), viewport_area);
    if let Some(pane_area_point) = compute_pane_area_point(frame_pane_area, screen_point) {
        for drawn_floating_pane_slot in frame_layout.list_drawn_floating_pane_slots().rev() {
            if drawn_floating_pane_slot
                .outer_rect
                .is_point_inside(pane_area_point)
            {
                return classify_floating_pane_region(drawn_floating_pane_slot, pane_area_point);
            }
        }
    }

    // The tiled layout is the effective-sized layout centered in the rectangle
    // left by the committed regions. A cell outside it is letterbox margin.
    let effective_layout_rect =
        compute_content_rect(frame_pane_area, active_layout_area.solved_size);
    if !is_screen_point_inside(effective_layout_rect, screen_point) {
        return HitRegion::None;
    }
    // Shift into tab-layout space, where the slot and header rects live.
    let layout_point = Point {
        column: screen_point.column - effective_layout_rect.x,
        row: screen_point.row - effective_layout_rect.y,
    };
    classify_layout_area_point(active_layout_area, layout_point, |pane_id| {
        is_placement_handle_shown(pane_id, frame_layout.viewer_chrome.as_ref())
    })
}

/// Classify `layout_point`, a cell counted from the `(0, 0)` cell of
/// `layout_area`: the title strip of a collapsed stack member is
/// [`StackHeader`](HitRegion::StackHeader), then, over the visible pane boxes,
/// a content cell is [`PaneContent`](HitRegion::PaneContent) and a cell of the
/// border ring is [`PaneBorder`](HitRegion::PaneBorder). A cell of a top border
/// on the placement handle cells ([`compute_tiled_pane_top_border`]) of a pane
/// for which `is_placement_handle_drawn` gives `true` is
/// [`PlacementHandle`](HitRegion::PlacementHandle). A cell that no strip and
/// no visible box covers, a split gap among them, is
/// [`None`](HitRegion::None).
///
/// Example: in `[vim | htop]` solved at `40x9` with a gap of 1, `vim` at
/// `(0, 0)` `20x9` and `htop` at `(21, 0)` `19x9`, `(5, 4)` is `vim`'s content,
/// `(19, 4)` its right border, and `(20, 4)` is `None`.
fn classify_layout_area_point(
    layout_area: &LayoutAreaSnapshot,
    layout_point: Point,
    is_placement_handle_drawn: impl Fn(PaneId) -> bool,
) -> HitRegion {
    // Collapsed stack member strips are koshi-owned and hit-test like a border.
    for stack_header in &layout_area.stack_headers {
        if stack_header.header_rect.is_point_inside(layout_point) {
            return HitRegion::StackHeader {
                pane_id: stack_header.pane_id,
            };
        }
    }

    // Visible pane boxes: the content area inside the border wins; the border
    // ring is everything in the outer box that is not content.
    for pane_slot in &layout_area.pane_slots {
        if !pane_slot.is_visible {
            continue;
        }
        if let Some(content_rect) = pane_slot.content_rect {
            if content_rect.is_point_inside(layout_point) {
                return HitRegion::PaneContent {
                    pane_id: pane_slot.pane_id,
                };
            }
        }
        let Some((border_side, corner_horizontal_side)) =
            resolve_border_side(pane_slot.outer_rect, layout_point)
        else {
            continue;
        };
        if border_side == Direction::Up
            && is_placement_handle_drawn(pane_slot.pane_id)
            && compute_tiled_pane_top_border(pane_slot.outer_rect)
                .placement_handle_rect
                .is_some_and(|handle_rect| handle_rect.is_point_inside(layout_point))
        {
            return HitRegion::PlacementHandle {
                pane_id: pane_slot.pane_id,
            };
        }
        return HitRegion::PaneBorder {
            pane_id: pane_slot.pane_id,
            side: border_side,
            corner_horizontal_side,
        };
    }

    HitRegion::None
}

/// The part of the frame or content of the tray or of the notification
/// center under one cell of its box, as [`classify_floating_frame_point`]
/// gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloatingFramePart {
    /// A cell of the content rect.
    Content,
    /// The close button `✕`.
    CloseButton,
    /// Every other cell of the border ring: the title, the keys, and the plain
    /// border cells.
    Border,
}

/// Classify `point`, a cell inside `outer_rect`, the box of the tray or of
/// the notification center whose content sits in `content_rect`. The content
/// wins, then the close button that [`compute_floating_frame_top`] places, and
/// every other cell is [`Border`](FloatingFramePart::Border).
///
/// A `24x22` box at `(0, 0)`: `(21, 0)` is its close button, `(5, 0)` and
/// `(0, 1)` its border, and `(5, 3)` its content.
pub(crate) fn classify_floating_frame_point(
    outer_rect: Rect,
    content_rect: Rect,
    point: Point,
) -> FloatingFramePart {
    if content_rect.is_point_inside(point) {
        return FloatingFramePart::Content;
    }
    if compute_floating_frame_top(outer_rect)
        .close_button_rect
        .is_some_and(|close_button_rect| close_button_rect.is_point_inside(point))
    {
        return FloatingFramePart::CloseButton;
    }
    FloatingFramePart::Border
}

/// Classify `pane_area_point`, a cell inside the outer rect of
/// `drawn_floating_pane_slot` counted from the pane-area origin, by the part of
/// the floating pane under it. On the strip row, the parts that
/// [`compute_floating_pane_strip`] places: the grab handle
/// ([`PlacementHandle`](HitRegion::PlacementHandle)), the pin toggle, the
/// minimize button and the close button, each with the slot's input pane, and
/// [`PaneTitlebar`](HitRegion::PaneTitlebar) for every other strip cell. Below
/// the strip, the layout area's cell ([`classify_layout_area_point`] from the
/// layout origin, with no placement handle), or [`None`](HitRegion::None)
/// while every pane of the layout area is suppressed.
///
/// A `40x12` outer rect at `(0, 0)` holding one pane: `(1, 0)` is its grab
/// handle, `(30, 0)` its pin toggle, `(35, 0)` minimize, `(38, 0)` close,
/// `(5, 0)` its titlebar, `(0, 1)` the pane's left border and `(5, 3)` its
/// content.
fn classify_floating_pane_region(
    drawn_floating_pane_slot: DrawnFloatingPaneSlot<'_>,
    pane_area_point: Point,
) -> HitRegion {
    let outer_rect = drawn_floating_pane_slot.outer_rect;
    let floating_pane_slot = drawn_floating_pane_slot.floating_pane_slot;
    let pane_id = floating_pane_slot.pane_id;
    let layout_origin = compute_floating_pane_layout_origin(outer_rect);
    if pane_area_point.row < layout_origin.row {
        let strip = compute_floating_pane_strip(outer_rect);
        let is_on_strip_part = |part_rect: Option<Rect>| {
            part_rect.is_some_and(|part_rect| part_rect.is_point_inside(pane_area_point))
        };
        if is_on_strip_part(strip.grab_handle_rect) {
            return HitRegion::PlacementHandle { pane_id };
        }
        if is_on_strip_part(strip.pin_toggle_rect) {
            return HitRegion::PanePinToggle { pane_id };
        }
        if is_on_strip_part(strip.minimize_button_rect) {
            return HitRegion::PaneMinimizeButton { pane_id };
        }
        if is_on_strip_part(strip.close_button_rect) {
            return HitRegion::PaneCloseButton { pane_id };
        }
        return HitRegion::PaneTitlebar { pane_id };
    }
    let layout_area = &floating_pane_slot.layout_area;
    if layout_area.is_every_pane_suppressed {
        return HitRegion::None;
    }
    let layout_point = Point {
        column: pane_area_point.column - layout_origin.column,
        row: pane_area_point.row - layout_origin.row,
    };
    classify_layout_area_point(layout_area, layout_point, |_| false)
}

/// Classify `screen_point`, a cell inside `tray_layout`'s tray rect, by the
/// part of the tray's frame under it
/// ([`classify_floating_frame_point`]): a content
/// cell in the slot of a tile ([`compute_tray_tile_count`]) is that tile, the
/// close button is [`FloatingPaneTrayClose`](HitRegion::FloatingPaneTrayClose),
/// a top border cell of the label is the label, and every other cell is
/// [`FloatingPaneTray`](HitRegion::FloatingPaneTray).
///
/// With two floating panes on an `80`-column viewport, whose tray holds slot
/// `1` at `(18, 2)` `10x3`, `(20, 3)` gives
/// `FloatingPaneTrayTile { tile_index: 1 }`, a cell of slot `2`, the `+ new`
/// tile, gives `FloatingPaneTrayTile { tile_index: 2 }`, a cell of slot `3`
/// gives `FloatingPaneTray`, and `(71, 1)` gives `FloatingPaneTrayClose`.
fn classify_floating_pane_tray_region(
    frame_layout: FrameLayout<'_>,
    tray_layout: &FloatingPaneTrayLayout,
    screen_point: Point,
) -> HitRegion {
    let tray_rect = tray_layout.tray_rect;
    match classify_floating_frame_point(
        tray_rect,
        compute_floating_content_rect(tray_rect),
        screen_point,
    ) {
        FloatingFramePart::Content => {
            let tile_count =
                compute_tray_tile_count(frame_layout.session_snapshot.floating_panes.len());
            tray_layout
                .slot_rects
                .iter()
                .take(tile_count)
                .position(|slot_rect| slot_rect.is_point_inside(screen_point))
                .map_or(HitRegion::FloatingPaneTray, |tile_index| {
                    HitRegion::FloatingPaneTrayTile { tile_index }
                })
        }
        FloatingFramePart::CloseButton => HitRegion::FloatingPaneTrayClose,
        FloatingFramePart::Border
            if tray_layout
                .toggle_minimize_all_rect
                .is_some_and(|label_rect| label_rect.is_point_inside(screen_point)) =>
        {
            HitRegion::FloatingPaneTrayToggleMinimizeAll
        }
        _ => HitRegion::FloatingPaneTray,
    }
}

/// Classify `resting_point`, a cell of `center_layout`'s center at rest, by
/// the part of the center's floating chrome under it
/// ([`classify_floating_frame_point`]): the close
/// button is [`NotificationCenterClose`](HitRegion::NotificationCenterClose),
/// a content cell of `Clear all` is
/// [`NotificationCenterClearAll`](HitRegion::NotificationCenterClearAll), a
/// content cell of the body is
/// [`NotificationCenterBody`](HitRegion::NotificationCenterBody), and every
/// other cell is [`NotificationCenter`](HitRegion::NotificationCenter).
///
/// A center at rest at `(56, 1)` `24x22` gives `NotificationCenterClose` at
/// `(77, 1)`, `NotificationCenterClearAll` at `(65, 21)`,
/// `NotificationCenterBody` at `(60, 5)`, and `NotificationCenter` at
/// `(60, 1)`.
fn classify_notification_center_region(
    center_layout: &NotificationCenterLayout,
    resting_point: Point,
) -> HitRegion {
    let center_rect = center_layout.center_rect;
    match classify_floating_frame_point(
        center_rect,
        compute_floating_content_rect(center_rect),
        resting_point,
    ) {
        FloatingFramePart::CloseButton => HitRegion::NotificationCenterClose,
        FloatingFramePart::Content
            if center_layout
                .clear_all_rect
                .is_some_and(|label_rect| label_rect.is_point_inside(resting_point)) =>
        {
            HitRegion::NotificationCenterClearAll
        }
        FloatingFramePart::Content
            if center_layout
                .undo_clear_rect
                .is_some_and(|label_rect| label_rect.is_point_inside(resting_point)) =>
        {
            HitRegion::NotificationCenterUndoClear
        }
        FloatingFramePart::Content if center_layout.body_rect.is_point_inside(resting_point) => {
            HitRegion::NotificationCenterBody
        }
        _ => HitRegion::NotificationCenter,
    }
}

/// `screen_point` counted from the top-left cell of `frame_pane_area`, or
/// `None` when it lies left of or above that cell. A pane area at `(0, 1)`
/// turns screen `(30, 14)` into `(30, 13)`, and screen `(30, 0)` into `None`.
fn compute_pane_area_point(frame_pane_area: RatatuiRect, screen_point: Point) -> Option<Point> {
    Some(Point {
        column: screen_point.column.checked_sub(frame_pane_area.x)?,
        row: screen_point.row.checked_sub(frame_pane_area.y)?,
    })
}

/// The column, counted from the outer rect's left edge, of the first
/// placement handle cell: the cell after the top-left corner.
const PLACEMENT_HANDLE_START_COLUMN: u16 = 1;

/// The cells the placement handle `⠿⠿⠿` takes.
const PLACEMENT_HANDLE_COLUMN_COUNT: u16 = 3;

/// The column, counted from the outer rect's left edge, where the pane label
/// starts: the cell after the last placement handle cell.
const TILED_PANE_TITLE_START_COLUMN: u16 =
    PLACEMENT_HANDLE_START_COLUMN + PLACEMENT_HANDLE_COLUMN_COUNT;

/// The cells at the right end of the top border that the pane label leaves
/// to the border: one `─` and the top-right corner.
const TILED_PANE_TITLE_END_COLUMN_OFFSET: u16 = 2;

/// The cells of the parts of a tiled pane's top border, each one row tall on
/// the top border row, in the coordinates of the outer rect they come from.
/// A part with no room is `None`, and its cells are plain border cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TiledPaneTopBorder {
    /// The placement handle `⠿⠿⠿`, three cells.
    pub placement_handle_rect: Option<Rect>,
    /// The cells the pane label ` <title> ` may take, at least one.
    pub title_rect: Option<Rect>,
}

/// The top border parts of a tiled pane whose outer rect is `outer_rect`.
///
/// The top border reads `╭⠿⠿⠿ <title> ─╮` while the handle shows and
/// `╭─── <title> ─╮` while it does not: the handle in columns 1 to 3, and
/// the pane label from column 4 to the column before the last `─`. The
/// handle needs 5 columns and the label 7. A pane 5 or 6 columns wide keeps
/// the handle and draws no label. A pane 4 columns wide or narrower has
/// neither.
///
/// A `20`-column outer rect at `(0, 0)` gives the handle at `(1, 0)` `3x1`
/// and the label at `(4, 0)` `14x1`.
#[must_use]
pub fn compute_tiled_pane_top_border(outer_rect: Rect) -> TiledPaneTopBorder {
    let outer_column_count = outer_rect.size.column_count;
    let build_top_border_rect = |start_column: u16, part_column_count: u16| {
        Rect::from_origin_and_size(
            Point {
                column: outer_rect.origin.column.saturating_add(start_column),
                row: outer_rect.origin.row,
            },
            Size {
                column_count: part_column_count,
                row_count: 1,
            },
        )
    };
    let has_placement_handle_room =
        outer_column_count > PLACEMENT_HANDLE_START_COLUMN + PLACEMENT_HANDLE_COLUMN_COUNT;
    let title_column_count = outer_column_count
        .saturating_sub(TILED_PANE_TITLE_START_COLUMN + TILED_PANE_TITLE_END_COLUMN_OFFSET);
    TiledPaneTopBorder {
        placement_handle_rect: has_placement_handle_room.then(|| {
            build_top_border_rect(PLACEMENT_HANDLE_START_COLUMN, PLACEMENT_HANDLE_COLUMN_COUNT)
        }),
        title_rect: (title_column_count > 0)
            .then(|| build_top_border_rect(TILED_PANE_TITLE_START_COLUMN, title_column_count)),
    }
}

/// The region of `screen_point` on the open list, or `None` off the list.
fn classify_session_list_region(
    session_list: &SessionListContent,
    viewport_size: Size,
    screen_point: Point,
) -> Option<HitRegion> {
    let layout = find_session_list_layout(viewport_size)?;
    if !layout.list_rect.is_point_inside(screen_point) {
        return None;
    }
    if layout
        .close_button_rect
        .is_some_and(|close_button_rect| close_button_rect.is_point_inside(screen_point))
    {
        return Some(HitRegion::SessionListClose);
    }
    if layout.body_rect.is_point_inside(screen_point) {
        let row_index = session_list.first_shown_row_index
            + usize::from(screen_point.row - layout.body_rect.origin.row);
        if row_index < session_list.rows.len() {
            return Some(HitRegion::SessionListRow { row_index });
        }
    }
    Some(HitRegion::SessionList)
}

/// Classify a cell on the tabline row at `column`: the session name, the tray
/// button, the notification button, a scroll arrow, the tab whose ribbon spans it, or
/// [`Tabline`](HitRegion::Tabline) off all of them.
fn classify_tabline_region(
    frame_layout: FrameLayout<'_>,
    tabline_rect: RatatuiRect,
    screen_column: u16,
) -> HitRegion {
    let tabline_inputs = frame_layout.get_tabline_inputs();
    let tabline_geometry = solve_tabline_layout(tabline_inputs, tabline_rect);
    if screen_column < tabline_rect.x + tabline_geometry.session_block_width {
        return HitRegion::SessionListButton;
    }
    if tabline_geometry
        .floating_pane_tray_button_column
        .is_some_and(|button_column| {
            screen_column >= button_column
                && screen_column < button_column + FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT
        })
    {
        return HitRegion::FloatingPaneTrayButton;
    }
    if tabline_geometry
        .notification_button_columns
        .as_ref()
        .is_some_and(|notification_button_columns| {
            notification_button_columns.contains(&screen_column)
        })
    {
        return HitRegion::NotificationButton;
    }
    let holds_column = |scroll_arrow: &Option<ScrollArrow>| {
        scroll_arrow
            .as_ref()
            .is_some_and(|scroll_arrow| scroll_arrow.columns.contains(&screen_column))
    };
    if holds_column(&tabline_geometry.left_scroll_arrow) {
        return HitRegion::TablineScrollLeft;
    }
    if holds_column(&tabline_geometry.right_scroll_arrow) {
        return HitRegion::TablineScrollRight;
    }
    for visible_tab_span in tabline_geometry.visible_tab_spans {
        if screen_column >= visible_tab_span.start_column
            && screen_column < visible_tab_span.start_column + visible_tab_span.column_count
        {
            return HitRegion::Tab {
                tab_id: frame_layout.session_snapshot.tabs_metadata
                    [visible_tab_span.tab_metadata_index]
                    .tab_id,
            };
        }
    }
    HitRegion::Tabline
}

/// The content area of `pane_id` in client-local screen coordinates, or [`None`]
/// when the pane is not drawn this frame.
///
/// This is the region a program's own grid maps onto — its cells inside the
/// border. It reads the frame the same way [`resolve_hit_region`] does: a
/// visible pane of a floating pane this viewer draws sits at its content rect
/// moved by the floating pane's layout origin
/// ([`compute_floating_pane_layout_origin`]) and the pane-area origin, and a
/// tiled pane in the layout centered in the committed pane rectangle, with a
/// letterbox margin around it.
#[must_use]
pub fn find_pane_content_rect(frame_layout: FrameLayout<'_>, pane_id: PaneId) -> Option<Rect> {
    let viewport_area = compute_viewport_area(frame_layout.clone());
    if viewport_area.width == 0 || viewport_area.height == 0 {
        return None;
    }
    let active_layout_area = &frame_layout
        .session_snapshot
        .active_tab_snapshot
        .layout_area;
    if active_layout_area.is_every_pane_suppressed {
        return None;
    }
    let frame_pane_area = compute_frame_pane_area(frame_layout.clone(), viewport_area);
    let floating_content_rect =
        frame_layout
            .list_drawn_floating_pane_slots()
            .find_map(|drawn_floating_pane_slot| {
                let content_rect = drawn_floating_pane_slot
                    .floating_pane_slot
                    .layout_area
                    .find_visible_pane_slot(pane_id)?
                    .content_rect?;
                let layout_origin =
                    compute_floating_pane_layout_origin(drawn_floating_pane_slot.outer_rect);
                Some(Rect::from_origin_and_size(
                    Point {
                        column: frame_pane_area
                            .x
                            .saturating_add(layout_origin.column)
                            .saturating_add(content_rect.origin.column),
                        row: frame_pane_area
                            .y
                            .saturating_add(layout_origin.row)
                            .saturating_add(content_rect.origin.row),
                    },
                    content_rect.size,
                ))
            });
    if floating_content_rect.is_some() {
        return floating_content_rect;
    }
    let effective_layout_rect =
        compute_content_rect(frame_pane_area, active_layout_area.solved_size);
    let content_rect = active_layout_area
        .find_visible_pane_slot(pane_id)?
        .content_rect?;
    Some(Rect::from_origin_and_size(
        Point {
            column: effective_layout_rect.x + content_rect.origin.column,
            row: effective_layout_rect.y + content_rect.origin.row,
        },
        content_rect.size,
    ))
}

/// The 0-based cell inside `pane_id`'s content that client-local screen cell
/// `screen_point` falls on, `(0, 0)` at the content's top-left cell, with a
/// cell outside that content pulled to the nearest edge. [`None`] when the
/// pane is not drawn this frame.
///
/// Limited to `grid_size` when the pane's grid is smaller than its content
/// rect. A point past the grid's last column or row gives that last cell, so a
/// click in the letterbox around the grid names the nearest grid cell.
///
/// On a pane whose content spans columns 10–49, `screen_point.column = 70`
/// gives column `39`, the pane's last, and `screen_point.column = 3` gives
/// column `0`, its first.
#[must_use]
pub fn compute_clamped_pane_cell_to_grid(
    frame_layout: FrameLayout<'_>,
    pane_id: PaneId,
    screen_point: Point,
    grid_size: Option<Size>,
) -> Option<Point> {
    let content_rect = find_pane_content_rect(frame_layout, pane_id)?;
    let column_count = grid_size.map_or(content_rect.size.column_count, |grid_size| {
        grid_size.column_count.min(content_rect.size.column_count)
    });
    let row_count = grid_size.map_or(content_rect.size.row_count, |grid_size| {
        grid_size.row_count.min(content_rect.size.row_count)
    });
    let right_column = content_rect.origin.column + column_count.saturating_sub(1);
    let bottom_row = content_rect.origin.row + row_count.saturating_sub(1);
    Some(Point {
        column: screen_point
            .column
            .clamp(content_rect.origin.column, right_column)
            - content_rect.origin.column,
        row: screen_point.row.clamp(content_rect.origin.row, bottom_row) - content_rect.origin.row,
    })
}

/// The metadata index of the first tab currently visible in `frame_layout`'s committed
/// tabline window, or [`None`] when no tabline is drawn this frame — a zero-size
/// viewport, or every pane suppressed for want of room.
///
/// It resolves the same window the renderer draws and [`resolve_hit_region`] classifies.
#[must_use]
pub fn compute_first_visible_tab_index(frame_layout: FrameLayout<'_>) -> Option<usize> {
    let viewport_area = compute_viewport_area(frame_layout.clone());
    if viewport_area.width == 0 || viewport_area.height == 0 {
        return None;
    }
    if frame_layout
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .is_every_pane_suppressed
    {
        return None;
    }
    let tabline_rect = compute_tabline_area(frame_layout.clone(), viewport_area);
    if tabline_rect.width == 0 || tabline_rect.height == 0 {
        return None;
    }
    Some(
        solve_tabline_layout(frame_layout.clone().get_tabline_inputs(), tabline_rect)
            .first_visible_tab_index,
    )
}

/// Return the pane rectangle from the committed solve, or the whole area for
/// the server-side layout view that has no client commit.
pub(crate) fn compute_frame_pane_area(
    frame_layout: FrameLayout<'_>,
    viewport_area: RatatuiRect,
) -> RatatuiRect {
    frame_layout
        .committed_regions
        .map_or(viewport_area, |committed_regions| {
            compute_pane_area(committed_regions, viewport_area)
        })
}

/// The viewing client's whole viewport as a screen rect, origin `(0, 0)`. A
/// client 80 cells across and 24 rows tall gives `x: 0, y: 0, width: 80,
/// height: 24`.
pub(crate) fn compute_viewport_area(frame_layout: FrameLayout<'_>) -> RatatuiRect {
    let viewport_size = frame_layout.committed_regions.map_or(
        frame_layout.client_snapshot.viewport_size,
        |committed_regions| committed_regions.viewport_size,
    );
    RatatuiRect {
        x: 0,
        y: 0,
        width: viewport_size.column_count,
        height: viewport_size.row_count,
    }
}

/// The tabline rectangle, using the committed solve when this is a painted
/// client frame and the built-in top row for a server layout view.
pub(crate) fn compute_tabline_area(
    frame_layout: FrameLayout<'_>,
    viewport_area: RatatuiRect,
) -> RatatuiRect {
    match frame_layout.committed_regions {
        Some(committed_regions) => {
            find_region_area(committed_regions, 0, viewport_area).unwrap_or(RatatuiRect {
                x: viewport_area.x,
                y: viewport_area.y,
                width: 0,
                height: 0,
            })
        }
        None => RatatuiRect {
            x: viewport_area.x,
            y: viewport_area.y,
            width: viewport_area.width,
            height: viewport_area.height.min(1),
        },
    }
}

/// The statusline rectangle, or `None` when a one-row viewport has no bottom
/// row distinct from its tabline.
fn compute_statusline_area(
    frame_layout: FrameLayout<'_>,
    viewport_area: RatatuiRect,
) -> Option<RatatuiRect> {
    if viewport_area.height < 2 {
        return None;
    }
    match frame_layout.committed_regions {
        Some(committed_regions) => find_region_area(committed_regions, 1, viewport_area),
        None => Some(RatatuiRect {
            x: viewport_area.x,
            y: viewport_area.bottom() - 1,
            width: viewport_area.width,
            height: 1,
        }),
    }
}

/// The cells of the tabline.
pub(crate) fn find_tabline_area(frame_layout: FrameLayout<'_>) -> RatatuiRect {
    compute_tabline_area(frame_layout.clone(), compute_viewport_area(frame_layout))
}

/// The statusline row of `frame_layout` over its viewport, as
/// [`resolve_hit_region`] places it. `None` while the frame draws no
/// statusline: a viewport shorter than two rows, or a region solve with no
/// statusline region.
pub(crate) fn find_statusline_area(frame_layout: FrameLayout<'_>) -> Option<RatatuiRect> {
    compute_statusline_area(frame_layout.clone(), compute_viewport_area(frame_layout))
}

/// Whether `screen_point` is inside the half-open ratatui rectangle `screen_rect`.
fn is_screen_point_inside(screen_rect: RatatuiRect, screen_point: Point) -> bool {
    screen_point.column >= screen_rect.x
        && screen_point.row >= screen_rect.y
        && u32::from(screen_point.column) < u32::from(screen_rect.x) + u32::from(screen_rect.width)
        && u32::from(screen_point.row) < u32::from(screen_rect.y) + u32::from(screen_rect.height)
}

/// The side of `outer_rect`'s one-cell border ring that `screen_point` lies on,
/// and the horizontal side a corner cell also lies on. `None` when
/// `screen_point` is outside `outer_rect` or inside the ring. A corner cell
/// resolves to its vertical side and names its horizontal side. On a `10x5`
/// rect at `(0, 0)`: `(0, 0)` gives `Some((Left, Some(Up)))`, `(4, 0)` gives
/// `Some((Up, None))`, and `(4, 2)` gives `None`.
fn resolve_border_side(
    outer_rect: Rect,
    screen_point: Point,
) -> Option<(Direction, Option<Direction>)> {
    if !outer_rect.is_point_inside(screen_point) {
        return None;
    }
    let right_column = outer_rect.origin.column + outer_rect.size.column_count - 1;
    let bottom_row = outer_rect.origin.row + outer_rect.size.row_count - 1;
    let horizontal_side = if screen_point.row == outer_rect.origin.row {
        Some(Direction::Up)
    } else if screen_point.row == bottom_row {
        Some(Direction::Down)
    } else {
        None
    };
    if screen_point.column == outer_rect.origin.column {
        return Some((Direction::Left, horizontal_side));
    }
    if screen_point.column == right_column {
        return Some((Direction::Right, horizontal_side));
    }
    horizontal_side.map(|side| (side, None))
}

#[cfg(test)]
mod tests;
