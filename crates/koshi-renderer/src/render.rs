//! Frame composition.
//!
//! [`render_frame`] paints one [`RenderSnapshot`] into a ratatui
//! [`Buffer`] as three zones: a **tabline** (session name, the running
//! koshi version, and the tab list on the left, the right-aligned mode tag),
//! the **pane area** (a bordered box per visible pane, the focused pane's
//! border highlighted), and the **statusline** — a koshi-owned row with
//! per-mode keybinding hints. While another client is attached, the tabline
//! also shows one numbered chip per attached client, and a pane that another
//! client types in shows that client's number chip on its top border and that
//! client's cursor as one cell in that client's color
//! ([`Theme::compute_client_color`]). Placement previews tint the moving and
//! destination panes separately, color their outlines, and explain their
//! proposed positions.
//! The committed region solve supplies all three zones.
//!
//! Collapsed members of a stacked pane group are drawn as one-row title strips
//! in the pane area, and each visible terminal pane's cells are painted into its
//! content rect. The focused pane's cursor cell is reported separately by
//! [`get_cursor_position`] for the caller to place the terminal's hardware cursor;
//! the buffer itself carries no cursor. When the active tab has no room
//! for any pane, a centered "terminal too small" overlay replaces the pane
//! render for that frame. When a pane's grid is smaller than its content rect,
//! the cells the grid does not cover are filled with a dim letterbox.
//!
//! The floating panes the viewing client shows draw over the tiled panes and
//! the letterbox, back to front, each as a titlebar strip over its own layout
//! tree. The tree draws as the tiled panes of a tab draw. They sit in the pane
//! area at their own cells, with no letterbox offset. The viewer's
//! open notification center, its open floating pane tray and its toast draw
//! over the floating panes, in that order.
//!
//! Each drawn cell takes the columns that [`compute_text_display_width`] gives
//! its symbol, and the text of the tabline, the statusline, the borders and
//! the titlebars is placed at those columns. A cell whose symbol ratatui
//! measures at another width gets that width as its forced width: a cell that
//! holds `U+17D8` takes 1 column, not the 3 that ratatui measures.

use std::borrow::Cow;
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::sync::Arc;

use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Rect as RatatuiRect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use koshi_core::command::{PanePlacementAnchor, TiledPlacementTarget};
use koshi_core::display_width::compute_text_display_width;
use koshi_core::geometry::{Point, Rect, Size};
use koshi_core::ids::{PaneId, TabId};
use koshi_core::key::KeySequence;
use koshi_core::lock::LockMode;
use koshi_layout::solver::StackHeader;
use koshi_terminal::style::{Color as CellColor, HyperlinkId, Style as CellStyle, UnderlineStyle};

use self::hyperlink::{format_hyperlink_symbol_prefix, split_linked_cell_symbol};
use crate::border_glyphs::BorderGlyphSet;
use crate::floating_pane_tray::{find_drawn_floating_pane_tray_layout, FloatingPaneTrayLayout};
use crate::hit_test::{compute_tabline_area, compute_tiled_pane_top_border};
use crate::images::{
    compute_floating_pane_image_placeholder_rects, compute_image_placeholder_rects,
    draw_image_placeholders, ImagePlacementKey, ImageRenderMode,
};
use crate::keybinding_hint_popup::{
    find_keybinding_hint_popup_layout, KeybindingHintPopupContent, KeybindingHintPopupLayout,
};
use crate::notification::{
    find_drawn_notification_center_layout, find_drawn_notification_toast_layout,
    NotificationCenterLayout, NotificationToastLayout, NotificationView,
};
use crate::pane_buttons::{compute_pane_button_strip, list_pane_buttons};
use crate::pane_label::fit_pane_label;
use crate::prompt_card::{find_prompt_card_layout, PromptCardLayout};
use crate::region::{LinkTag, StatuslineInputs};
use crate::session_list::find_session_list_layout;
use crate::snapshot::{
    CommittedRegions, CursorStyle, GridView, KeymapHints, LayoutAreaSnapshot, LinkedTag,
    PaneHyperlink, PanePlacementPresentation, PaneSnapshot, PlacementHandleHover, Reconnecting,
    RenderSnapshot, SessionSnapshot, ViewerChrome,
};
use crate::statusline_hints::draw_statusline;
use crate::theme::{ClientColor, Theme};

/// The background, as `(r, g, b)` channels, that the placement hover tint
/// gives each pane content cell it covers.
pub(crate) const PLACEMENT_HOVER_TINT_COLOR: (u8, u8, u8) = (0x3a, 0x3a, 0x3a);

/// The tag a pane that the viewing client zooms writes after its title in
/// its top border, with one blank cell on each side.
pub(crate) const FULLSCREEN_TAG_TEXT: &str = " [fullscreen] ";

/// The mark before the name of a pane that waits for a person.
const WAITING_MARK_TEXT: &str = "●";

mod client_chip;
mod client_chip_tooltip;
mod floating;
mod floating_pane_tray;
pub mod hyperlink;
mod keybinding_hint_popup;
mod notification;
mod pane_chip;
mod peer_cursor_marker;
mod placement;
mod prompt_card;
mod session_list;
mod tooltip;

use client_chip::draw_client_chip_group;
pub use client_chip_tooltip::{ClientChipHover, ClientChipHoverTarget};
use floating::{clear_overlay_area, draw_floating_pane};
pub(crate) use floating::{list_placed_floating_panes, PlacedFloatingPane};
use floating_pane_tray::draw_floating_pane_tray;
use keybinding_hint_popup::draw_keybinding_hint_popup;
use notification::{draw_notification_center, draw_notification_toast};
pub use pane_chip::FramePaneChipGroups;
use pane_chip::{find_layer_pane_chip_group, list_frame_pane_chip_groups, PaneChipGroup};
pub use peer_cursor_marker::FramePeerCursorMarkers;
pub(crate) use peer_cursor_marker::PeerCursorMarker;
use peer_cursor_marker::{draw_peer_cursor_markers, list_frame_peer_cursor_markers};
use placement::draw_pane_placement_presentation;
use prompt_card::draw_prompt_card;
use session_list::draw_session_list;
use tooltip::{draw_tooltip, solve_tooltip};
pub use tooltip::{find_tooltip_hover, ChromeButton, ChromeButtonHover, Tooltip, TooltipHover};

/// The rows of the buffer that one [`render_frame`] call draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawnRows<'rows> {
    /// Every row of the viewport.
    Every,
    /// The listed buffer rows, in ascending order with none repeated. Every
    /// cell of a listed row ends as a call with [`DrawnRows::Every`] leaves
    /// it. A cell of any other row ends in any state. Example: `Listed(&[3,
    /// 9])` draws rows 3 and 9 whole.
    Listed(&'rows [u16]),
}

impl<'rows> DrawnRows<'rows> {
    /// Whether the row `row_index` is drawn. [`DrawnRows::Every`] gives
    /// `true` for every row.
    fn is_row_drawn(self, row_index: u16) -> bool {
        match self {
            DrawnRows::Every => true,
            DrawnRows::Listed(listed_rows) => listed_rows.binary_search(&row_index).is_ok(),
        }
    }

    /// Whether a row of `area`, from its top up to its bottom, is drawn.
    /// [`DrawnRows::Every`] gives `true` for every area. Example: rows `[3,
    /// 9]` and an area of rows 4 to 8 give `false`.
    fn is_area_drawn(self, area: RatatuiRect) -> bool {
        self.list_rows_between(area.top(), area.bottom())
            .next()
            .is_some()
    }

    /// The drawn rows from `top_row` up to, not including, `bottom_row`, top
    /// to bottom. Example: rows `[3, 9]` between `2` and `9` give `3`.
    fn list_rows_between(self, top_row: u16, bottom_row: u16) -> impl Iterator<Item = u16> + 'rows {
        (top_row..bottom_row).filter(move |row_index| self.is_row_drawn(*row_index))
    }
}

/// Where one paint places its surfaces and the colors it paints them in: the
/// frame `render_snapshot` drawn over `viewport_area` with `committed_regions`,
/// `viewer_chrome` and `theme`, solved once by [`build_frame_geometry`].
/// [`render_frame`], [`get_cursor_position`], [`list_changed_screen_rows`],
/// [`build_image_paints`](crate::build_image_paints) and
/// [`build_image_cell_snapshot`](crate::build_image_cell_snapshot) read the
/// frame and its placements from it.
#[derive(Debug)]
pub struct FrameGeometry<'a> {
    /// The frame being painted.
    pub(crate) render_snapshot: &'a RenderSnapshot,
    /// The region solve that places the tabline, the statusline and the pane
    /// area.
    pub(crate) committed_regions: &'a CommittedRegions,
    /// The colors this viewer paints koshi's chrome in.
    pub(crate) theme: &'a Theme,
    /// The bindings of the viewer's current mode: the hint bar lists them, and
    /// a chrome button's tooltip names the keys that act like it.
    pub(crate) keymap_hints: &'a KeymapHints,
    /// The viewer's own chrome, painted with the frame.
    pub(crate) viewer_chrome: &'a ViewerChrome,
    /// The buffer area the frame is painted over.
    pub(crate) viewport_area: RatatuiRect,
    /// The active tab's pane area ([`compute_content_rect`]): the cells the
    /// tiled layout covers.
    pub(crate) effective_layout_rect: RatatuiRect,
    /// The floating panes this viewer draws, back to front
    /// ([`list_placed_floating_panes`]).
    pub(crate) placed_floating_panes: Vec<PlacedFloatingPane<'a>>,
    /// The viewer's open floating pane tray
    /// ([`find_drawn_floating_pane_tray_layout`]). `None` while the tray is
    /// closed or the frame has no room for it.
    pub(crate) floating_pane_tray_layout: Option<FloatingPaneTrayLayout>,
    /// The viewer's open notification center
    /// ([`find_drawn_notification_center_layout`]). `None` while the center
    /// is closed or the frame has no room for it.
    pub(crate) notification_center_layout: Option<NotificationCenterLayout>,
    /// The viewer's toast ([`find_drawn_notification_toast_layout`]). `None`
    /// while no toast shows or the frame draws none of its cells.
    pub(crate) notification_toast_layout: Option<NotificationToastLayout>,
    /// The viewer's prompt card ([`find_prompt_card_layout`]).
    /// `None` while no card shows or the pane area has no room for it.
    pub(crate) prompt_card_layout: Option<PromptCardLayout>,
    /// The viewer's open keybinding hint popup
    /// ([`find_keybinding_hint_popup_layout`]). `None` while the popup is
    /// closed or the viewport has no room for it.
    pub(crate) keybinding_hint_popup_layout: Option<KeybindingHintPopupLayout>,
    /// The color of the viewing client, then of each peer of the session in
    /// list order, in `theme` ([`list_client_colors`]). Empty while the
    /// session has no peer.
    pub(crate) client_colors: Vec<ClientColor>,
    /// The pane content cells the placement hover tint covers
    /// ([`find_placement_hover_tint`]). `None` while the tint covers no pane.
    pub(crate) placement_hover_tint: Option<PlacementHoverTint>,
    /// The peer cursor markers the frame draws on each layer
    /// ([`list_frame_peer_cursor_markers`]).
    pub(crate) peer_cursor_markers: FramePeerCursorMarkers,
    /// The pane chip groups the frame draws on each layer
    /// ([`list_frame_pane_chip_groups`]).
    pub(crate) pane_chip_groups: FramePaneChipGroups,
    /// The tooltip the frame draws over every other surface, at the chip, mark
    /// or chrome button the viewer hovers.
    pub(crate) tooltip: Option<Tooltip>,
    /// The tabline layout and pane chip groups this frame draws. Hover reads
    /// them instead of solving the chips again.
    pub(crate) client_chip_groups: PaintedClientChipGroups,
}

/// The tabline layout and pane chip groups one frame draws. The paint and the
/// hover lookup read the same values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaintedClientChipGroups {
    /// The row the tabline draws on. `None` while the frame draws no tabline.
    pub(crate) tabline_row: Option<u16>,
    /// The tabline layout, with its client chip group. `None` while the frame
    /// draws no tabline.
    pub(crate) tabline_layout: Option<TablineLayout>,
    /// The pane chip groups of every layer.
    pub(crate) pane_chip_groups: FramePaneChipGroups,
}

impl PaintedClientChipGroups {
    /// The first column of the client chips on the top border of the tiled
    /// pane `pane_id`, or `None` when that border holds none.
    pub(crate) fn find_tiled_chip_start_column(&self, pane_id: PaneId) -> Option<u16> {
        self.pane_chip_groups
            .find_pane_chip_group(pane_id, false)
            .map(|pane_chip_group| pane_chip_group.client_chip_group.start_column)
    }
}

/// One layer of panes in a frame. Layers sort back to front: the active
/// tab's tiled layout, then each floating pane this viewer draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FrameLayer {
    /// The active tab's tiled layout.
    ActiveTab,
    /// The floating pane at `floating_pane_index` of the frame's placed
    /// floating panes, back to front.
    FloatingPane { floating_pane_index: usize },
}

/// The pane content cells that the placement hover tint covers, all on one
/// layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlacementHoverTint {
    /// The layer of the tinted panes.
    frame_layer: FrameLayer,
    /// The content area of each tinted pane, cut to the cells its layer shows
    /// pane contents in.
    tint_areas: Vec<RatatuiRect>,
}

impl<'a> FrameGeometry<'a> {
    /// The frame being painted.
    #[must_use]
    pub fn get_render_snapshot(&self) -> &'a RenderSnapshot {
        self.render_snapshot
    }

    /// The region solve that places the tabline, the statusline and the pane
    /// area.
    #[must_use]
    pub fn get_committed_regions(&self) -> &'a CommittedRegions {
        self.committed_regions
    }

    /// The colors this viewer paints koshi's chrome in.
    #[must_use]
    pub fn get_theme(&self) -> &'a Theme {
        self.theme
    }

    /// The peer cursor markers the frame draws on each layer.
    #[must_use]
    pub fn get_peer_cursor_markers(&self) -> &FramePeerCursorMarkers {
        &self.peer_cursor_markers
    }

    /// The pane chip groups the frame draws on each layer.
    #[must_use]
    pub fn get_pane_chip_groups(&self) -> &FramePaneChipGroups {
        &self.pane_chip_groups
    }

    /// The tooltip the frame draws, or `None` while the viewer hovers no chip,
    /// mark or chrome button.
    #[must_use]
    pub fn get_tooltip(&self) -> Option<&Tooltip> {
        self.tooltip.as_ref()
    }

    /// The cells the placement hover tint covers on `frame_layer`. Empty when
    /// the tint covers no pane of that layer.
    pub(crate) fn list_placement_hover_tint_areas(
        &self,
        frame_layer: FrameLayer,
    ) -> &[RatatuiRect] {
        match &self.placement_hover_tint {
            Some(placement_hover_tint) if placement_hover_tint.frame_layer == frame_layer => {
                &placement_hover_tint.tint_areas
            }
            _ => &[],
        }
    }

    /// The buffer cells of the box of each visible tiled pane that
    /// [`ViewerChrome::raised_pane_ids`] names, in pane slot order.
    pub(crate) fn list_raised_pane_areas(&self) -> impl Iterator<Item = RatatuiRect> + '_ {
        let layout_origin = self.get_layout_origin();
        self.render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots
            .iter()
            .filter(|pane_slot| {
                pane_slot.is_visible
                    && self
                        .viewer_chrome
                        .raised_pane_ids
                        .contains(&pane_slot.pane_id)
            })
            .map(move |pane_slot| place_cell_rect(pane_slot.outer_rect, layout_origin))
    }

    /// Whether a raised tiled pane covers a cell of `area`, which the tiled
    /// pane `pane_id` draws in. `false` for a raised pane.
    pub(crate) fn is_under_raised_pane(&self, pane_id: PaneId, area: RatatuiRect) -> bool {
        !self.viewer_chrome.raised_pane_ids.contains(&pane_id)
            && self
                .list_raised_pane_areas()
                .any(|raised_area| raised_area.intersects(area))
    }

    /// The buffer cell where the tiled layout's `(0, 0)` cell lands: the
    /// top-left cell of `effective_layout_rect`.
    pub(crate) fn get_layout_origin(&self) -> Point {
        get_area_origin(self.effective_layout_rect)
    }

    /// The screen areas this frame draws over every floating pane, in draw
    /// order: the cells the notification center covers
    /// ([`NotificationCenterLayout::drawn_rect`]), the open tray's box, the
    /// cells the toast covers ([`NotificationToastLayout::drawn_rect`]), the
    /// prompt card's box, the keybinding hint popup's box, and the
    /// tooltip's box. Each one is listed
    /// only while it is drawn.
    pub(crate) fn list_overlay_areas(&self) -> impl Iterator<Item = RatatuiRect> + '_ {
        [
            self.notification_center_layout
                .map(|center_layout| center_layout.drawn_rect),
            self.floating_pane_tray_layout
                .map(|tray_layout| tray_layout.tray_rect),
            self.notification_toast_layout
                .map(|toast_layout| toast_layout.drawn_rect),
        ]
        .into_iter()
        .flatten()
        .chain(
            self.prompt_card_layout
                .as_ref()
                .map(|card_layout| card_layout.card_rect),
        )
        .map(place_screen_rect)
        .chain(
            self.keybinding_hint_popup_layout
                .map(|popup_layout| place_screen_rect(popup_layout.popup_rect)),
        )
        .chain(self.tooltip.iter().map(Tooltip::get_rect))
    }
}

/// Solve where `render_snapshot` places its surfaces when it is painted over
/// `viewport_area` with `committed_regions`, `viewer_chrome`, `theme` and the
/// current mode's bindings `keymap_hints`: the
/// centered tiled layout, the floating panes this viewer draws, the open
/// floating pane tray, the open notification center, the toast, the open
/// keybinding hint popup, the colors of the attached clients, the placement
/// hover tint, the peer cursor markers and the pane chip groups. Each is
/// solved once.
#[must_use]
pub fn build_frame_geometry<'a>(
    render_snapshot: &'a RenderSnapshot,
    committed_regions: &'a CommittedRegions,
    viewer_chrome: &'a ViewerChrome,
    viewport_area: RatatuiRect,
    theme: &'a Theme,
    keymap_hints: &'a KeymapHints,
) -> FrameGeometry<'a> {
    let client_chip_groups = solve_painted_client_chip_groups(
        render_snapshot,
        committed_regions,
        viewer_chrome,
        viewport_area,
        theme,
    );
    build_frame_geometry_with_client_chip_groups(
        render_snapshot,
        committed_regions,
        viewer_chrome,
        viewport_area,
        theme,
        keymap_hints,
        client_chip_groups,
    )
}

/// Solve every surface of a frame, drawing the client chips already solved in
/// `client_chip_groups`.
pub fn build_frame_geometry_with_client_chip_groups<'a>(
    render_snapshot: &'a RenderSnapshot,
    committed_regions: &'a CommittedRegions,
    viewer_chrome: &'a ViewerChrome,
    viewport_area: RatatuiRect,
    theme: &'a Theme,
    keymap_hints: &'a KeymapHints,
    client_chip_groups: PaintedClientChipGroups,
) -> FrameGeometry<'a> {
    let effective_layout_rect = compute_content_rect(
        compute_pane_area(committed_regions, viewport_area),
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
    );
    let painted_frame_layout =
        render_snapshot.build_painted_frame_layout(viewer_chrome.clone(), committed_regions);
    let placed_floating_panes =
        list_placed_floating_panes(painted_frame_layout.clone(), viewport_area);
    let layout_origin = get_area_origin(effective_layout_rect);
    let client_colors = list_client_colors(
        &render_snapshot.session_snapshot,
        render_snapshot.client_snapshot.color_index,
        theme,
    );
    let placement_hover_tint = find_placement_hover_tint(
        render_snapshot,
        viewer_chrome,
        layout_origin,
        viewport_area,
        &placed_floating_panes,
    );
    let peer_cursor_markers = list_frame_peer_cursor_markers(
        render_snapshot,
        &client_colors,
        layout_origin,
        viewport_area,
        &placed_floating_panes,
    );
    let tooltip = viewer_chrome.tooltip_hover.and_then(|tooltip_hover| {
        solve_tooltip(
            render_snapshot,
            viewport_area,
            theme,
            keymap_hints,
            &client_chip_groups,
            tooltip_hover,
        )
    });
    let pane_chip_groups = client_chip_groups.pane_chip_groups.clone();
    FrameGeometry {
        render_snapshot,
        committed_regions,
        theme,
        keymap_hints,
        viewer_chrome,
        viewport_area,
        effective_layout_rect,
        placed_floating_panes,
        floating_pane_tray_layout: find_drawn_floating_pane_tray_layout(
            painted_frame_layout.clone(),
        ),
        notification_center_layout: find_drawn_notification_center_layout(
            painted_frame_layout.clone(),
        ),
        notification_toast_layout: find_drawn_notification_toast_layout(
            painted_frame_layout.clone(),
        ),
        prompt_card_layout: viewer_chrome.prompt_card.as_ref().and_then(|prompt_card| {
            find_prompt_card_layout(
                prompt_card,
                compute_pane_area(committed_regions, viewport_area),
            )
        }),
        keybinding_hint_popup_layout: viewer_chrome.keybinding_hint_popup.and_then(
            |keybinding_hint_popup| {
                find_keybinding_hint_popup_layout(
                    Size {
                        column_count: viewport_area.width,
                        row_count: viewport_area.height,
                    },
                    keybinding_hint_popup.content_size,
                )
            },
        ),
        client_colors,
        placement_hover_tint,
        peer_cursor_markers,
        pane_chip_groups,
        tooltip,
        client_chip_groups,
    }
}

/// Solve the tabline layout and the pane chip groups of one frame. Hover and
/// paint both read the result.
pub fn solve_painted_client_chip_groups(
    render_snapshot: &RenderSnapshot,
    committed_regions: &CommittedRegions,
    viewer_chrome: &ViewerChrome,
    viewport_area: RatatuiRect,
    theme: &Theme,
) -> PaintedClientChipGroups {
    let painted_frame_layout =
        render_snapshot.build_painted_frame_layout(viewer_chrome.clone(), committed_regions);
    let placed_floating_panes =
        list_placed_floating_panes(painted_frame_layout.clone(), viewport_area);
    let effective_layout_rect = compute_content_rect(
        compute_pane_area(committed_regions, viewport_area),
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
    );
    let client_colors = list_client_colors(
        &render_snapshot.session_snapshot,
        render_snapshot.client_snapshot.color_index,
        theme,
    );
    let tabline_area = compute_tabline_area(painted_frame_layout.clone(), viewport_area);
    let tabline_layout = solve_tabline_layout(
        painted_frame_layout.clone().get_tabline_inputs(),
        tabline_area,
    );
    let pane_chip_groups = list_frame_pane_chip_groups(
        &render_snapshot.session_snapshot,
        &client_colors,
        get_area_origin(effective_layout_rect),
        viewport_area,
        &placed_floating_panes,
    );
    PaintedClientChipGroups {
        tabline_row: Some(tabline_area.y),
        tabline_layout: Some(tabline_layout),
        pane_chip_groups,
    }
}

/// The color of the viewing client of `render_snapshot`, then of each peer of
/// its session in list order, in `theme` ([`Theme::compute_client_color`]).
/// Empty while the session has no peer. Example: a viewer of index `0` and
/// one peer of index `1` over the default theme give `#ff0000` and
/// `#00ff4a` fills, each with black text.
pub(crate) fn list_client_colors(
    session_snapshot: &SessionSnapshot,
    viewer_color_index: u32,
    theme: &Theme,
) -> Vec<ClientColor> {
    let peers = &session_snapshot.peers;
    if peers.is_empty() {
        return Vec::new();
    }
    std::iter::once(viewer_color_index)
        .chain(peers.iter().map(|peer_snapshot| peer_snapshot.color_index))
        .map(|color_index| theme.compute_client_color(color_index))
        .collect()
}

/// The pane content cells that the placement hover tint covers in the frame
/// of `render_snapshot` drawn with `viewer_chrome`:
///
/// 1. While `viewer_chrome.placement_handle_hover` is
///    [`TiledHandle`](PlacementHandleHover::TiledHandle) of a pane with a
///    visible slot and a content rect on the active tab, that content rect,
///    placed at `layout_origin` and cut to `viewport_area`.
/// 2. While it is [`FloatingHandle`](PlacementHandleHover::FloatingHandle) of
///    one of `placed_floating_panes` with its pin state, the content rect of
///    each visible pane of that floating pane, cut to its visible area.
///
/// `None` in every other case.
fn find_placement_hover_tint(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: &ViewerChrome,
    layout_origin: Point,
    viewport_area: RatatuiRect,
    placed_floating_panes: &[PlacedFloatingPane<'_>],
) -> Option<PlacementHoverTint> {
    match viewer_chrome.placement_handle_hover? {
        PlacementHandleHover::TiledHandle { pane_id } => {
            let content_rect = render_snapshot
                .session_snapshot
                .active_tab_snapshot
                .layout_area
                .find_visible_pane_slot(pane_id)?
                .content_rect?;
            Some(PlacementHoverTint {
                frame_layer: FrameLayer::ActiveTab,
                tint_areas: vec![
                    place_cell_rect(content_rect, layout_origin).intersection(viewport_area)
                ],
            })
        }
        PlacementHandleHover::FloatingHandle { .. } => {
            let (floating_pane_index, placed_floating_pane) = placed_floating_panes
                .iter()
                .enumerate()
                .find(|(_, placed_floating_pane)| {
                    placed_floating_pane.is_grab_handle_hovered(viewer_chrome)
                })?;
            let tint_areas = placed_floating_pane
                .drawn_floating_pane_slot
                .floating_pane_slot
                .layout_area
                .pane_slots
                .iter()
                .filter(|pane_slot| pane_slot.is_visible)
                .filter_map(|pane_slot| pane_slot.content_rect)
                .map(|content_rect| {
                    place_cell_rect(content_rect, placed_floating_pane.layout_origin)
                        .intersection(placed_floating_pane.visible_area)
                })
                .collect();
            Some(PlacementHoverTint {
                frame_layer: FrameLayer::FloatingPane {
                    floating_pane_index,
                },
                tint_areas,
            })
        }
        PlacementHandleHover::TiledTopBorder { .. } => None,
    }
}

/// Paint `frame_geometry`'s `render_snapshot` into `screen_buffer` over its
/// `viewport_area`.
///
/// It does nothing for a zero-size area. When the active tab has no room for any
/// pane (`is_every_pane_suppressed`), it blanks `viewport_area`, draws a centered too-small
/// overlay, runs steps 15 and 16 below, and returns, skipping the panes and
/// both chrome rows.
///
/// Otherwise paints in this order:
///
/// 1. Blanks every cell of `viewport_area`.
/// 2. Draws one bordered box per visible pane: the terminal title in the top
///    border, `[fullscreen]` after it while the viewer zooms the pane, the
///    number chip of each peer whose keys reach the pane at the right of the
///    top border, and the scroll position in the bottom border when the pane
///    is scrolled back.
/// 3. Draws each visible terminal pane's cells into its content rect, fills
///    the cells of the content rect that the grid does not cover with the
///    letterbox color, tints the content of the pane whose placement handle
///    the pointer rests on, and paints each peer cursor marker in its peer's
///    colors.
/// 4. Keeps pane cells under native images or writes the unavailable-image
///    text over unavailable coverage.
/// 5. Draws the one-row title strip for every collapsed stack member, with
///    the number chip of each peer whose keys reach that member left of its
///    `[n/total]`.
/// 6. Tints each visible affected pane with a role color and colors its outline.
///    The moving pane and the uncovered area of one visible destination pane
///    show preview text when both areas are visible.
/// 7. Draws the floating panes this viewer draws, back to front, over every
///    cell drawn before them: each one's titlebar strip and layout tree, then
///    the unavailable-image text over the images of its panes. They sit in
///    the pane area with no letterbox offset. While
///    `viewer_chrome.is_pane_placement_visible` is `true`, only the placement
///    source pane is drawn, and only while the active tab holds no slot of
///    it. None is drawn while every pane of the active tab is suppressed.
/// 8. Draws the viewer's notification center, open or sliding, over every
///    cell drawn before it, on the cells of `frame_geometry`'s
///    `notification_center_layout` that its slide draws, while
///    `viewer_chrome.notification_center` is `Some` and the center fits. It
///    lists the entries of `notification_view`.
/// 9. Draws the viewer's open floating pane tray over every cell drawn before
///    it, at `frame_geometry`'s `floating_pane_tray_layout`, while
///    `viewer_chrome.floating_pane_tray` is `Some` and the tray fits.
/// 10. Draws the viewer's toast over every cell drawn before it, at
///     `frame_geometry`'s `notification_toast_layout`, while
///     `notification_view.shown_toast` is `Some` and the toast has a drawn
///     cell.
/// 11. Draws the viewer's prompt card over every cell drawn before it,
///     at `frame_geometry`'s `prompt_card_layout`, while
///     `viewer_chrome.prompt_card` is `Some` and the card fits.
/// 12. Draws the tabline in the first committed region, over that margin, with
///     the tray button ` ⧉ ` and the notification button ` ● ` while the row
///     has room for them, and the client chips left of them while another
///     client is attached.
/// 13. Draws the statusline in the second committed region, over that margin,
///     with the button `[?]` in its last three cells.
/// 14. Draws the viewer's open keybinding hint popup over every cell drawn
///     before it, at `frame_geometry`'s `keybinding_hint_popup_layout`, while
///     `viewer_chrome.keybinding_hint_popup` is `Some`, the popup fits, and
///     `keybinding_hint_popup_content` is `Some`. It lists the rows of
///     `keybinding_hint_popup_content`.
/// 15. Draws the tooltip at `frame_geometry`'s `tooltip` over every cell
///     drawn before it, the popup included, while the viewer hovers a client
///     chip, a `+N` mark or a chrome button.
/// 16. Gives each cell of `viewport_area` whose symbol ratatui measures at
///     another width than [`compute_text_display_width`] gives it that width as
///     its forced width. Example: a cell that holds `U+17D8` takes 1 column, not
///     the 3 that ratatui measures.
///
/// The `keymap_hints` of `frame_geometry` and `pending_key_sequence` come from
/// the viewer: the statusline data for the mode it is in, and the multi-chord
/// sequence it has open. The `theme` of `frame_geometry` holds the colors it
/// paints koshi's chrome in, and its `viewer_chrome` holds the pane its pointer is over,
/// where its tab strip is scrolled and whether it is dialing the session
/// again.
/// The attached client passes the same `frame_geometry` to this function and
/// to [`get_cursor_position`]. For example, a left region of 20 columns on a
/// `120x40` viewport leaves the pane rectangle at `x = 20`.
///
/// `image_render_mode` `Placeholder` writes `terminal image unavailable` into visible
/// image rectangles: a four-column image at `(12, 6)` shows `term` across its
/// first four cells. `Native` keeps the pane cells beneath image pixels. In
/// `Native` mode, an image shows the unavailable-image text while its record
/// is missing or `unavailable_image_keys` names its placement. A `Native`
/// image that a floating pane drawn above its pane covers shows no text. The
/// open tray covers the text of every image under it.
///
/// `placement_presentation` tints visible affected panes and paints messages
/// inside visible pane content outside stack headers. Collapsed stack headers
/// keep their text under the tint. The moving pane's tint and text take priority
/// where pane rectangles overlap outside those headers. `placement_target`
/// selects destination border styling before the preview colors affected panes.
///
/// `drawn_rows` [`DrawnRows::Every`] runs every step above over every row.
/// [`DrawnRows::Listed`] leaves each listed row as `Every` would, and runs
/// each step that writes whole rows (steps 1, 3, 7, 8's cells, 9, 10, 11, 12,
/// 15 and 17) only over the listed rows. A box, strip or bar that covers no listed
/// row is not drawn. Example: rows `[10]` of a frame whose one pane prints on
/// row 10 redraws the 200 cells of row 10, and the pane's border cells on
/// that row.
///
/// # Panics
///
/// In a debug build, when `render_snapshot.client_snapshot.active_tab_id` is not
/// `render_snapshot.session_snapshot.active_tab_snapshot.tab_id`.
#[allow(clippy::too_many_arguments)]
pub fn render_frame(
    frame_geometry: &FrameGeometry<'_>,
    pending_key_sequence: Option<&KeySequence>,
    image_render_mode: ImageRenderMode,
    unavailable_image_keys: &[ImagePlacementKey],
    placement_presentation: Option<&PanePlacementPresentation>,
    placement_target: Option<&TiledPlacementTarget>,
    notification_view: NotificationView<'_>,
    keybinding_hint_popup_content: Option<&KeybindingHintPopupContent>,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let render_snapshot = frame_geometry.render_snapshot;
    let committed_regions = frame_geometry.committed_regions;
    let theme = frame_geometry.theme;
    let keymap_hints = frame_geometry.keymap_hints;
    let viewer_chrome = frame_geometry.viewer_chrome;
    let viewport_area = frame_geometry.viewport_area;
    if viewport_area.width == 0 || viewport_area.height == 0 {
        return;
    }

    // `session_snapshot.active_tab_snapshot` is the tab this client views: its
    // id equals the client's `active_tab_id`.
    debug_assert_eq!(
        render_snapshot.client_snapshot.active_tab_id,
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .tab_id,
        "snapshot builder must solve the client's active tab into session_snapshot.active_tab_snapshot"
    );

    // Reset every cell of each drawn row of `viewport_area` first.
    clear_drawn_rows(viewport_area, drawn_rows, screen_buffer);

    // No room for any pane: the whole frame becomes the too-small overlay.
    let active_layout_area = &render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area;
    if active_layout_area.is_every_pane_suppressed {
        draw_too_small_overlay(viewport_area, drawn_rows, screen_buffer);
        draw_open_keybinding_hint_popup(
            frame_geometry,
            keybinding_hint_popup_content,
            drawn_rows,
            screen_buffer,
        );
        apply_display_widths(viewport_area, drawn_rows, screen_buffer);
        return;
    }

    // The tab is solved for this client's own pane area. `effective_layout_rect`
    // is the pane area left by the committed regions, and `layout_origin`
    // shifts each layout rect into it.
    let effective_layout_rect = frame_geometry.effective_layout_rect;
    let layout_origin = frame_geometry.get_layout_origin();
    let placed_floating_panes = &frame_geometry.placed_floating_panes;
    // With a raised pane, the other panes draw first and the raised ones over
    // them.
    let is_raised = |pane_id: &PaneId| viewer_chrome.raised_pane_ids.contains(pane_id);
    let (lower_layout_area, raised_layout_area) = if active_layout_area
        .pane_slots
        .iter()
        .any(|pane_slot| is_raised(&pane_slot.pane_id))
    {
        let build_part = |is_raised_part: bool| {
            let mut layout_area = active_layout_area.clone();
            layout_area
                .pane_slots
                .retain(|pane_slot| is_raised(&pane_slot.pane_id) == is_raised_part);
            layout_area
                .stack_headers
                .retain(|stack_header| is_raised(&stack_header.pane_id) == is_raised_part);
            layout_area
        };
        (Cow::Owned(build_part(false)), Some(build_part(true)))
    } else {
        (Cow::Borrowed(active_layout_area), None)
    };
    let placed_active_layout_area = PlacedLayoutArea {
        layout_area: &lower_layout_area,
        layout_area_surface: LayoutAreaSurface::ActiveTab,
        layout_origin,
        content_clip_area: screen_buffer.area,
        pane_chip_groups: frame_geometry
            .pane_chip_groups
            .list_layer_groups(FrameLayer::ActiveTab),
    };

    draw_panes(
        render_snapshot,
        placed_active_layout_area,
        viewer_chrome,
        placement_target,
        theme,
        drawn_rows,
        screen_buffer,
    );
    draw_pane_contents(
        render_snapshot,
        placed_active_layout_area,
        theme,
        drawn_rows,
        screen_buffer,
    );
    draw_placement_hover_tints(
        frame_geometry.list_placement_hover_tint_areas(FrameLayer::ActiveTab),
        drawn_rows,
        screen_buffer,
    );
    draw_peer_cursor_markers(
        frame_geometry
            .peer_cursor_markers
            .list_layer_markers(FrameLayer::ActiveTab),
        drawn_rows,
        screen_buffer,
    );
    draw_stack_headers(
        render_snapshot,
        placed_active_layout_area,
        viewer_chrome,
        placement_target,
        theme,
        drawn_rows,
        screen_buffer,
    );
    if let Some(raised_layout_area) = &raised_layout_area {
        for raised_area in frame_geometry.list_raised_pane_areas() {
            clear_overlay_area(raised_area, drawn_rows, screen_buffer);
        }
        let placed_raised_layout_area = PlacedLayoutArea {
            layout_area: raised_layout_area,
            ..placed_active_layout_area
        };
        draw_panes(
            render_snapshot,
            placed_raised_layout_area,
            viewer_chrome,
            placement_target,
            theme,
            drawn_rows,
            screen_buffer,
        );
        draw_pane_contents(
            render_snapshot,
            placed_raised_layout_area,
            theme,
            drawn_rows,
            screen_buffer,
        );
        for (_, content_area) in
            list_visible_layout_area_panes(render_snapshot, raised_layout_area, layout_origin)
        {
            if frame_geometry
                .list_placement_hover_tint_areas(FrameLayer::ActiveTab)
                .contains(&content_area)
            {
                draw_placement_hover_tint(content_area, drawn_rows, screen_buffer);
            }
        }
        let raised_markers: Vec<PeerCursorMarker> = frame_geometry
            .peer_cursor_markers
            .list_layer_markers(FrameLayer::ActiveTab)
            .iter()
            .filter(|peer_cursor_marker| is_raised(&peer_cursor_marker.pane_id))
            .copied()
            .collect();
        draw_peer_cursor_markers(&raised_markers, drawn_rows, screen_buffer);
        draw_stack_headers(
            render_snapshot,
            placed_raised_layout_area,
            viewer_chrome,
            placement_target,
            theme,
            drawn_rows,
            screen_buffer,
        );
    }
    let placeholder_rects = compute_image_placeholder_rects(
        frame_geometry,
        image_render_mode,
        unavailable_image_keys,
        placement_presentation,
    );
    draw_image_placeholders(&placeholder_rects, screen_buffer);
    if let Some(placement_presentation) = placement_presentation {
        draw_pane_placement_presentation(
            render_snapshot,
            placement_presentation,
            layout_origin,
            theme,
            screen_buffer,
        );
    }

    // The margin fills first; the floating panes, the tabline and the
    // statusline paint over it.
    draw_letterbox(
        viewport_area,
        effective_layout_rect,
        theme,
        drawn_rows,
        screen_buffer,
    );

    // Back to front: each floating pane, then the unavailable-image text over
    // its images.
    for (floating_pane_index, placed_floating_pane) in placed_floating_panes.iter().enumerate() {
        draw_floating_pane(
            frame_geometry,
            floating_pane_index,
            drawn_rows,
            screen_buffer,
        );
        let floating_pane_placeholder_rects = compute_floating_pane_image_placeholder_rects(
            render_snapshot,
            placed_floating_pane,
            &placed_floating_panes[floating_pane_index + 1..],
            viewport_area,
            image_render_mode,
            unavailable_image_keys,
        );
        draw_image_placeholders(&floating_pane_placeholder_rects, screen_buffer);
    }

    // The viewer's notification center, open or sliding, draws over the
    // floating panes.
    if let (Some(notification_center), Some(center_layout)) = (
        viewer_chrome.notification_center,
        &frame_geometry.notification_center_layout,
    ) {
        draw_notification_center(
            center_layout,
            notification_center,
            notification_view,
            keymap_hints,
            theme,
            drawn_rows,
            screen_buffer,
        );
    }

    // The viewer's open floating pane tray draws over the notification center
    // and the floating panes.
    if let (Some(floating_pane_tray), Some(tray_layout)) = (
        viewer_chrome.floating_pane_tray,
        &frame_geometry.floating_pane_tray_layout,
    ) {
        draw_floating_pane_tray(
            render_snapshot,
            tray_layout,
            floating_pane_tray,
            frame_geometry.keymap_hints,
            theme,
            drawn_rows,
            screen_buffer,
        );
    }

    // The toast draws over every other part of the pane area.
    if let (Some(shown_toast), Some(toast_layout)) = (
        notification_view.shown_toast,
        &frame_geometry.notification_toast_layout,
    ) {
        let toast_control = viewer_chrome
            .notification_toast
            .as_ref()
            .and_then(|notification_toast| notification_toast.toast_control.as_ref());
        draw_notification_toast(
            toast_layout,
            shown_toast,
            toast_control,
            theme,
            drawn_rows,
            screen_buffer,
        );
    }

    // The prompt card draws over the toast and every pane.
    if let (Some(prompt_card), Some(card_layout)) = (
        viewer_chrome.prompt_card.as_ref(),
        &frame_geometry.prompt_card_layout,
    ) {
        draw_prompt_card(
            card_layout,
            prompt_card,
            keymap_hints,
            theme,
            drawn_rows,
            screen_buffer,
        );
    }

    // The tabline draws from the same tab-row facts hit-testing reads.
    if let Some(tabline_rect) = find_region_area(committed_regions, 0, viewport_area)
        .filter(|tabline_rect| drawn_rows.is_area_drawn(*tabline_rect))
    {
        let frame_layout = render_snapshot.build_frame_layout(viewer_chrome.clone());
        let tabline_inputs = frame_layout.get_tabline_inputs();
        draw_tabline(
            tabline_inputs,
            frame_geometry
                .client_chip_groups
                .tabline_layout
                .as_ref()
                .expect("a drawn tabline has a solved layout"),
            theme,
            &frame_geometry.client_colors,
            tabline_rect,
            screen_buffer,
        );
    }

    if let Some(statusline_rect) = find_region_area(committed_regions, 1, viewport_area)
        .filter(|statusline_rect| drawn_rows.is_area_drawn(*statusline_rect))
    {
        draw_statusline(
            StatuslineInputs {
                keymap_hints,
                pending_key_sequence,
                waiting_pane_count: frame_geometry
                    .render_snapshot
                    .session_snapshot
                    .waiting_pane_count,
                is_keybinding_hint_popup_open: viewer_chrome.keybinding_hint_popup.is_some(),
            },
            theme,
            statusline_rect,
            screen_buffer,
        );
    }

    // The session list draws over every surface but the popup.
    if let Some(session_list) = &viewer_chrome.session_list {
        if let Some(list_layout) = find_session_list_layout(Size {
            column_count: viewport_area.width,
            row_count: viewport_area.height,
        }) {
            draw_session_list(
                &list_layout,
                session_list,
                keymap_hints,
                theme,
                drawn_rows,
                screen_buffer,
            );
        }
    }

    draw_open_keybinding_hint_popup(
        frame_geometry,
        keybinding_hint_popup_content,
        drawn_rows,
        screen_buffer,
    );

    // The tooltip draws over every surface, the popup included.
    if let Some(tooltip) = &frame_geometry.tooltip {
        draw_tooltip(tooltip, theme, drawn_rows, screen_buffer);
    }

    apply_display_widths(viewport_area, drawn_rows, screen_buffer);
}

/// Draw the viewer's open keybinding hint popup over every cell drawn before
/// it ([`draw_keybinding_hint_popup`]), while
/// `frame_geometry.viewer_chrome.keybinding_hint_popup` is `Some`, the popup
/// fits (`frame_geometry.keybinding_hint_popup_layout`), and
/// `keybinding_hint_popup_content` is `Some`. Draws nothing otherwise.
fn draw_open_keybinding_hint_popup(
    frame_geometry: &FrameGeometry<'_>,
    keybinding_hint_popup_content: Option<&KeybindingHintPopupContent>,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    if let (Some(keybinding_hint_popup), Some(popup_layout), Some(popup_content)) = (
        frame_geometry.viewer_chrome.keybinding_hint_popup,
        &frame_geometry.keybinding_hint_popup_layout,
        keybinding_hint_popup_content,
    ) {
        draw_keybinding_hint_popup(
            popup_layout,
            popup_content,
            keybinding_hint_popup,
            frame_geometry.keymap_hints,
            frame_geometry.theme,
            drawn_rows,
            screen_buffer,
        );
    }
}

/// The buffer rows that differ between the frame [`render_frame`] draws from
/// `previous_render_snapshot` and the one it draws from `next_frame_geometry`,
/// when every other input of the two calls is equal: in ascending order, none
/// repeated. `None` when the two snapshots differ in anything a frame draws
/// other than pane rows.
///
/// A pane row differs when the grid views of the two snapshots hold different
/// shared rows at its index ([`Arc::ptr_eq`]). That row lands on the buffer
/// row of its pane's content area, tiled or floating, when that area shows
/// it. Each pane's mouse modes, alternate screen state, top line number and
/// `has_selection` are drawn into no cell and may differ, and so may the
/// placement preview, which [`render_frame`] does not read. Each pane's
/// cursor and the session's peer list may differ too: the rows of each peer
/// cursor marker that one of `previous_peer_cursor_markers` and the next
/// frame's markers ([`FrameGeometry::get_peer_cursor_markers`]) holds and the
/// other does not are listed, the row of each pane chip group that one of
/// `previous_pane_chip_groups` and the next frame's groups
/// ([`FrameGeometry::get_pane_chip_groups`]) holds and the other does not,
/// the tabline rows when the peers' `color_index` list differs, and the rows
/// of the tooltip when it differs between the two frames.
/// `previous_peer_cursor_markers`, `previous_pane_chip_groups` and
/// `previous_tooltip` belong to the frame drawn from
/// `previous_render_snapshot`.
/// Every other field must be equal, each grid view must keep its row count,
/// column count and scroll offset, and each pane must show the same scroll
/// position text.
///
/// Example: one pane whose content area starts at buffer row 2, with grid row
/// 8 alone replaced, gives `[10]`. A peer whose cursor in that pane moves
/// from grid row 3 to grid row 4, with no grid row replaced, gives `[5, 6]`.
/// A peer whose keys move from a pane whose top border is on buffer row 1 to
/// a pane whose top border is on buffer row 14 gives those two rows and the
/// rows of the marker it moves.
#[must_use]
pub fn list_changed_screen_rows(
    previous_render_snapshot: &RenderSnapshot,
    previous_peer_cursor_markers: &FramePeerCursorMarkers,
    previous_pane_chip_groups: &FramePaneChipGroups,
    previous_tooltip: Option<&Tooltip>,
    next_frame_geometry: &FrameGeometry<'_>,
) -> Option<Vec<u16>> {
    let viewport_area = next_frame_geometry.viewport_area;
    let RenderSnapshot {
        session_snapshot:
            SessionSnapshot {
                session_id,
                session_name,
                active_tab_snapshot,
                tabs_metadata,
                floating_pane_slots,
                floating_panes,
                waiting_pane_count,
                peers,
            },
        pane_snapshots,
        client_snapshot,
        placement_preview: _,
    } = next_frame_geometry.render_snapshot;
    let previous_session_snapshot = &previous_render_snapshot.session_snapshot;
    if previous_session_snapshot.session_id != *session_id
        || previous_session_snapshot.session_name != *session_name
        || previous_session_snapshot.active_tab_snapshot != *active_tab_snapshot
        || previous_session_snapshot.tabs_metadata != *tabs_metadata
        || previous_session_snapshot.floating_pane_slots != *floating_pane_slots
        || previous_session_snapshot.floating_panes != *floating_panes
        || previous_session_snapshot.waiting_pane_count != *waiting_pane_count
        || previous_render_snapshot.client_snapshot != *client_snapshot
        || previous_render_snapshot.pane_snapshots.len() != pane_snapshots.len()
    {
        return None;
    }
    let layout_origin = next_frame_geometry.get_layout_origin();
    let mut changed_screen_rows = Vec::new();
    for (previous_pane_snapshot, next_pane_snapshot) in previous_render_snapshot
        .pane_snapshots
        .iter()
        .zip(pane_snapshots)
    {
        if !is_pane_drawn_alike_except_rows(previous_pane_snapshot, next_pane_snapshot) {
            return None;
        }
        let (Some(previous_grid_view), Some(next_grid_view)) = (
            &previous_pane_snapshot.terminal_grid_view,
            &next_pane_snapshot.terminal_grid_view,
        ) else {
            continue;
        };
        let pane_id = next_pane_snapshot.pane_id;
        let tiled_content_area = active_tab_snapshot
            .layout_area
            .find_visible_pane_slot(pane_id)
            .and_then(|pane_slot| pane_slot.content_rect)
            .map(|content_rect| place_cell_rect(content_rect, layout_origin));
        let floating_content_area = next_frame_geometry
            .placed_floating_panes
            .iter()
            .find_map(|placed_floating_pane| placed_floating_pane.find_pane_content_areas(pane_id))
            .map(|(_, visible_content_area)| visible_content_area);
        for content_area in [tiled_content_area, floating_content_area]
            .into_iter()
            .flatten()
        {
            let shown_area = content_area.intersection(viewport_area);
            let shown_row_count = next_grid_view
                .get_view_dimensions()
                .0
                .min(shown_area.height);
            for (screen_row, (previous_row_snapshot, next_row_snapshot)) in
                (shown_area.y..shown_area.y + shown_row_count).zip(
                    previous_grid_view
                        .row_snapshots
                        .iter()
                        .zip(&next_grid_view.row_snapshots),
                )
            {
                if !Arc::ptr_eq(previous_row_snapshot, next_row_snapshot) {
                    changed_screen_rows.push(screen_row);
                }
            }
        }
    }
    let is_peer_color_index_list_unchanged = previous_session_snapshot
        .peers
        .iter()
        .map(|peer_snapshot| peer_snapshot.color_index)
        .eq(peers.iter().map(|peer_snapshot| peer_snapshot.color_index));
    if !is_peer_color_index_list_unchanged {
        if let Some(tabline_rect) =
            find_region_area(next_frame_geometry.committed_regions, 0, viewport_area)
        {
            changed_screen_rows.extend(tabline_rect.top()..tabline_rect.bottom());
        }
    }
    changed_screen_rows.extend(
        previous_peer_cursor_markers
            .list_unshared_marker_rows(&next_frame_geometry.peer_cursor_markers),
    );
    changed_screen_rows.extend(
        previous_pane_chip_groups.list_unshared_group_rows(&next_frame_geometry.pane_chip_groups),
    );
    let next_tooltip = next_frame_geometry.tooltip.as_ref();
    if previous_tooltip != next_tooltip {
        changed_screen_rows.extend(
            previous_tooltip
                .into_iter()
                .chain(next_tooltip)
                .flat_map(Tooltip::list_rows),
        );
    }
    changed_screen_rows.sort_unstable();
    changed_screen_rows.dedup();
    Some(changed_screen_rows)
}

/// Whether `previous_pane_snapshot` and `next_pane_snapshot` draw the same
/// cells apart from their grid rows: the same pane, its position in the frame,
/// title, image placements, hyperlinks, reverse video, selection, scroll
/// position text and wait for a person, and grid views with the same row count,
/// column count and scroll offset, or no grid view in both.
///
/// A hyperlink entry or a hyperlink pane number that changed draws another
/// symbol on a cell whose row did not change. This answers `false`, and the
/// caller draws every row of the pane.
/// The fields drawn into no cell are not compared.
fn is_pane_drawn_alike_except_rows(
    previous_pane_snapshot: &PaneSnapshot,
    next_pane_snapshot: &PaneSnapshot,
) -> bool {
    let PaneSnapshot {
        pane_id,
        hyperlink_pane_number,
        pane_name,
        pane_folder,
        cursor_snapshot: _,
        terminal_grid_view,
        image_placement_snapshots,
        hyperlinks,
        is_reverse_video,
        mouse_tracking: _,
        is_alternate_scroll_enabled: _,
        is_on_alternate_screen: _,
        view_top_row_index: _,
        selection_spans,
        has_selection: _,
        is_waiting,
        scrollback_metadata: _,
        input_sequences: _,
    } = next_pane_snapshot;
    let is_grid_shape_alike = match (
        &previous_pane_snapshot.terminal_grid_view,
        terminal_grid_view,
    ) {
        (None, None) => true,
        (Some(previous_grid_view), Some(next_grid_view)) => {
            let GridView {
                row_snapshots,
                column_count,
                view_row_offset,
            } = next_grid_view;
            previous_grid_view.row_snapshots.len() == row_snapshots.len()
                && previous_grid_view.column_count == *column_count
                && previous_grid_view.view_row_offset == *view_row_offset
        }
        (None, Some(_)) | (Some(_), None) => false,
    };
    is_grid_shape_alike
        && previous_pane_snapshot.pane_id == *pane_id
        && previous_pane_snapshot.hyperlink_pane_number == *hyperlink_pane_number
        && previous_pane_snapshot.pane_name == *pane_name
        && previous_pane_snapshot.pane_folder == *pane_folder
        && previous_pane_snapshot.image_placement_snapshots == *image_placement_snapshots
        && previous_pane_snapshot.hyperlinks == *hyperlinks
        && previous_pane_snapshot.is_reverse_video == *is_reverse_video
        && previous_pane_snapshot.selection_spans == *selection_spans
        && previous_pane_snapshot.is_waiting == *is_waiting
        && get_pane_scroll(previous_pane_snapshot) == get_pane_scroll(next_pane_snapshot)
}

/// Reset every cell of `clear_area` inside the buffer on each row that
/// `drawn_rows` draws.
fn clear_drawn_rows(
    clear_area: RatatuiRect,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let clear_area = clear_area.intersection(screen_buffer.area);
    for row_index in drawn_rows.list_rows_between(clear_area.top(), clear_area.bottom()) {
        for column_index in clear_area.left()..clear_area.right() {
            screen_buffer[(column_index, row_index)].reset();
        }
    }
}

/// The buffer cell where the client's focused pane wants the hardware cursor, or
/// `None` when no cursor should show this frame.
///
/// Companion to [`render_frame`]: the buffer carries no cursor, so the caller
/// reads this alongside the paint — passing the same `frame_geometry` — and
/// places the terminal's cursor at the returned [`Position`] (or hides it on
/// `None`). The position is the focused pane's cursor cell — its row and
/// column within the pane's content area, clamped to that content area's last
/// cell — in the same absolute buffer coordinates the panes are drawn in. A
/// tiled pane's content area takes the letterbox offset `render_frame` centers
/// the layout with; a floating pane's takes none.
///
/// Returns `None` when the client has no focused pane; that pane is neither a
/// visible slot of a floating pane this viewer draws nor a visible slot of the
/// active tab; it has no content snapshot; it is not visible or has no
/// content area (suppressed, hidden, a collapsed stack member, or a slot of
/// two or fewer columns or rows, whose content rect holds no cells); it has
/// no terminal grid this frame; its view is scrolled back into history; the
/// application has hidden its cursor; the cursor cell of a floating pane lies
/// outside the pane area; a floating pane drawn above the focused pane covers
/// the cursor cell; or the viewer's open floating pane tray, its open
/// notification center or its toast covers it.
///
/// A `120x40` viewport with a 20-column left region places the same pane cursor
/// 20 columns farther right than a whole-area layout. A focused pane of a
/// floating pane whose content starts at `(10, 3)` in a pane area at `(0, 1)`
/// puts a cursor at row `2`, column `5` at `(15, 6)`.
pub fn get_cursor_position(frame_geometry: &FrameGeometry<'_>) -> Option<Position> {
    let render_snapshot = frame_geometry.render_snapshot;
    let focused_pane_id = render_snapshot.client_snapshot.focused_pane_id?;
    let placed_floating_panes = &frame_geometry.placed_floating_panes;

    // The content area the cursor sits in, the part of it that is drawn, and
    // the floating panes drawn above it.
    let focused_floating_pane = placed_floating_panes.iter().enumerate().find_map(
        |(floating_pane_index, placed_floating_pane)| {
            let content_areas = placed_floating_pane.find_pane_content_areas(focused_pane_id)?;
            Some((floating_pane_index, content_areas))
        },
    );
    let (content_area, visible_content_area, covering_floating_panes) = match focused_floating_pane
    {
        Some((floating_pane_index, (content_area, visible_content_area))) => (
            content_area,
            visible_content_area,
            &placed_floating_panes[floating_pane_index + 1..],
        ),
        None => {
            let pane_slot = render_snapshot
                .session_snapshot
                .active_tab_snapshot
                .layout_area
                .find_visible_pane_slot(focused_pane_id)?;
            // `content_rect` is in tab-layout space; `place_cell_rect`
            // shifts it by the same letterbox offset `render_frame`
            // centers with.
            let placed_content_rect =
                place_cell_rect(pane_slot.content_rect?, frame_geometry.get_layout_origin());
            (
                placed_content_rect,
                placed_content_rect,
                &placed_floating_panes[..],
            )
        }
    };
    let pane_snapshot = render_snapshot.find_pane_snapshot(focused_pane_id)?;
    // A view scrolled back into history shows no hardware cursor.
    if pane_snapshot.terminal_grid_view.as_ref()?.view_row_offset > 0 {
        return None;
    }
    let cursor_position = find_shown_cursor_cell(pane_snapshot, content_area)?;
    if !visible_content_area.contains(cursor_position)
        || covering_floating_panes
            .iter()
            .any(|placed_floating_pane| placed_floating_pane.outer_area.contains(cursor_position))
        || (focused_floating_pane.is_none()
            && frame_geometry.is_under_raised_pane(
                focused_pane_id,
                RatatuiRect::new(cursor_position.x, cursor_position.y, 1, 1),
            ))
        || frame_geometry
            .list_overlay_areas()
            .any(|overlay_area| overlay_area.contains(cursor_position))
    {
        return None;
    }
    Some(cursor_position)
}

/// The buffer cell where the cursor of `pane_snapshot` shows in its content
/// area `content_area`: the cursor's column and row, each clamped to the
/// area's last one, with the row moved down by the grid view's scroll offset.
/// `None` when `content_area` holds no cell, the pane has no terminal grid,
/// the program hid the cursor, or the moved row lies past the area's last row.
///
/// Example: a 24-row area at `(0, 1)` with the cursor at row `5`, column `12`
/// gives `(12, 6)` at scroll offset `0`, `(12, 9)` at offset `3`, and `None`
/// at offset `20` and at offset `usize::MAX`.
fn find_shown_cursor_cell(
    pane_snapshot: &PaneSnapshot,
    content_area: RatatuiRect,
) -> Option<Position> {
    if content_area.width == 0 || content_area.height == 0 {
        return None;
    }
    let terminal_grid_view = pane_snapshot.terminal_grid_view.as_ref()?;
    if !pane_snapshot.cursor_snapshot.is_visible {
        return None;
    }
    let live_row_index = pane_snapshot
        .cursor_snapshot
        .row_index
        .min(content_area.height - 1);
    let shown_row_index =
        usize::from(live_row_index).saturating_add(terminal_grid_view.view_row_offset);
    if shown_row_index >= usize::from(content_area.height) {
        return None;
    }
    let shown_row_index = shown_row_index as u16;
    let column_index = pane_snapshot
        .cursor_snapshot
        .column_index
        .min(content_area.width - 1);
    Some(Position::new(
        content_area.x + column_index,
        content_area.y + shown_row_index,
    ))
}

/// How the outer terminal's cursor should look this frame:
/// [`Shaped`](CursorStyle::Shaped) with what the focused pane asked for via
/// DECSCUSR, or [`UserDefault`](CursorStyle::UserDefault) when it asked for
/// nothing — a plain shell never sends DECSCUSR, so its cursor stays whatever
/// the user configured.
///
/// `None` — meaning "leave the cursor as it is" — when the client has no
/// focused pane, or the focused pane has no content snapshot or no terminal
/// grid this frame.
///
/// Companion to [`get_cursor_position`], which says where the cursor goes; this
/// says what it looks like once it is there. The caller applies it to the outer
/// terminal with crossterm's `SetCursorStyle`: vim's insert-mode bar then
/// shows as a bar, not a block.
///
/// Not gated on the cursor being visible or the view being scrolled back.
#[must_use]
pub fn get_cursor_style(render_snapshot: &RenderSnapshot) -> Option<CursorStyle> {
    let pane_snapshot =
        render_snapshot.find_pane_snapshot(render_snapshot.client_snapshot.focused_pane_id?)?;
    pane_snapshot.terminal_grid_view.as_ref()?;
    let cursor_style = match pane_snapshot.cursor_snapshot.shape {
        Some(cursor_shape) => CursorStyle::Shaped {
            shape: cursor_shape,
            is_blinking: pane_snapshot.cursor_snapshot.is_blinking,
        },
        None => CursorStyle::UserDefault,
    };
    Some(cursor_style)
}

/// The surface a layout area is drawn on. It decides which panes take the
/// placement hover style and tint, and whether a pane draws its placement
/// handle `⠿⠿⠿`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LayoutAreaSurface {
    /// The active tab's tiled layer.
    ActiveTab,
    /// The layout tree of a floating pane. No pane of it draws a placement
    /// handle.
    FloatingPane {
        /// Whether `viewer_chrome.placement_handle_hover` is
        /// [`FloatingHandle`](PlacementHandleHover::FloatingHandle) of the
        /// floating pane with its pin state.
        is_grab_handle_hovered: bool,
    },
}

impl LayoutAreaSurface {
    /// Whether the pane `pane_id` of the tab `displayed_tab_id` takes the
    /// placement hover style as a placement candidate: on the active tab,
    /// while `placement_target` names it ([`is_placement_target_pane`]); in a
    /// floating pane, while the pointer rests on the grab handle.
    fn is_placement_candidate(
        self,
        pane_id: PaneId,
        displayed_tab_id: TabId,
        placement_target: Option<&TiledPlacementTarget>,
    ) -> bool {
        match self {
            LayoutAreaSurface::ActiveTab => {
                is_placement_target_pane(pane_id, displayed_tab_id, placement_target)
            }
            LayoutAreaSurface::FloatingPane {
                is_grab_handle_hovered,
            } => is_grab_handle_hovered,
        }
    }

    /// Whether the pointer rests on the handle that moves the pane `pane_id`:
    /// on the active tab, while `viewer_chrome.placement_handle_hover` is
    /// [`TiledHandle`](PlacementHandleHover::TiledHandle) of `pane_id`; in a
    /// floating pane, while it rests on the grab handle.
    fn is_placement_handle_hovered(self, pane_id: PaneId, viewer_chrome: &ViewerChrome) -> bool {
        match self {
            LayoutAreaSurface::ActiveTab => {
                viewer_chrome.placement_handle_hover
                    == Some(PlacementHandleHover::TiledHandle { pane_id })
            }
            LayoutAreaSurface::FloatingPane {
                is_grab_handle_hovered,
            } => is_grab_handle_hovered,
        }
    }
}

/// One layout area placed in the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlacedLayoutArea<'a> {
    /// The tree to draw.
    pub(super) layout_area: &'a LayoutAreaSnapshot,
    /// The surface the tree is drawn on.
    pub(super) layout_area_surface: LayoutAreaSurface,
    /// The buffer cell where the layout area's `(0, 0)` cell lands.
    pub(super) layout_origin: Point,
    /// The cells the pane contents and their tints may cover. The borders,
    /// the titles and the stack headers are cut to the buffer only.
    pub(super) content_clip_area: RatatuiRect,
    /// The pane chip groups on this layout area's layer, sorted by pane id
    /// ([`FramePaneChipGroups::list_layer_groups`]).
    pub(super) pane_chip_groups: &'a [PaneChipGroup],
}

/// Draw a bordered box for every visible pane of `placed_layout_area`,
/// coloring the focused pane's border (and an unfocused hovered pane's),
/// writing its name and folder into the top border ([`draw_pane_label`]), and
/// drawing its scroll position when it is scrolled back.
///
/// Each border takes [`compute_pane_border_style`], with the placement hover
/// style for every pane that is a placement candidate
/// ([`LayoutAreaSurface::is_placement_candidate`]) or whose placement handle
/// the pointer rests on ([`LayoutAreaSurface::is_placement_handle_hovered`]).
/// The label is cut to the label cells [`compute_tiled_pane_top_border`]
/// gives. On the active tab, the top border of the pane that shows its
/// placement handle ([`is_placement_handle_shown`]) draws the handle `⠿⠿⠿` on
/// the handle cells that function gives, so `user@host` reads
/// `╭⠿⠿⠿ user@host ─╮`. That pane also draws the buttons of
/// [`compute_pane_button_strip`] ([`draw_pane_buttons`]), and its label ends
/// before them. A pane with a pane chip group on its top border in
/// `placed_layout_area` draws the group's chips in their peers' colors and its
/// `+N` mark in the border style, after the label and the handle, and its
/// label ends one cell before the group: `╭─── vim ──── 2 ─╮`. While
/// `viewer_chrome.is_pane_placement_visible` is `true`, the pointer hover
/// color is not drawn: hovering `pane-123` does not change its border color. `layout_origin` shifts each pane into the frame. A
/// box that covers no row `drawn_rows` draws is not drawn. The label, the
/// handle and the scroll position are drawn only when `drawn_rows` draws their
/// row.
fn draw_panes(
    render_snapshot: &RenderSnapshot,
    placed_layout_area: PlacedLayoutArea<'_>,
    viewer_chrome: &ViewerChrome,
    placement_target: Option<&TiledPlacementTarget>,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let displayed_tab_id = render_snapshot.client_snapshot.active_tab_id;
    let PlacedLayoutArea {
        layout_area,
        layout_area_surface,
        layout_origin,
        content_clip_area,
        pane_chip_groups,
    } = placed_layout_area;
    for pane_slot in &layout_area.pane_slots {
        let pane_rect = place_cell_rect(pane_slot.outer_rect, layout_origin);
        if !pane_slot.is_visible || !drawn_rows.is_area_drawn(pane_rect) {
            continue;
        }
        let is_placement_hovered = layout_area_surface.is_placement_candidate(
            pane_slot.pane_id,
            displayed_tab_id,
            placement_target,
        ) || layout_area_surface
            .is_placement_handle_hovered(pane_slot.pane_id, viewer_chrome);
        let pane_snapshot = render_snapshot.find_pane_snapshot(pane_slot.pane_id);
        let is_waiting = pane_snapshot.is_some_and(|pane_snapshot| pane_snapshot.is_waiting);
        let border_style = compute_pane_border_style(
            render_snapshot,
            pane_slot.pane_id,
            is_waiting,
            is_placement_hovered,
            viewer_chrome,
            theme,
        );
        draw_pane_border(
            pane_rect,
            border_style,
            theme.border_glyph_set,
            drawn_rows,
            screen_buffer,
        );

        let pane_chip_group = find_layer_pane_chip_group(pane_chip_groups, pane_slot.pane_id)
            .filter(|pane_chip_group| !pane_chip_group.is_on_stack_header);

        let top_border = compute_tiled_pane_top_border(pane_slot.outer_rect);
        let is_top_border_drawn = drawn_rows.is_row_drawn(pane_rect.y);
        let is_zoomed = layout_area.is_pane_zoomed(pane_slot.pane_id);
        let button_strip = (layout_area_surface == LayoutAreaSurface::ActiveTab
            && is_placement_handle_shown(pane_slot.pane_id, viewer_chrome))
        .then(|| {
            compute_pane_button_strip(
                pane_rect,
                pane_chip_group
                    .map(|pane_chip_group| pane_chip_group.client_chip_group.start_column),
                is_zoomed,
                content_clip_area,
            )
        })
        .flatten();
        if is_top_border_drawn {
            if let Some(title_rect) = top_border.title_rect {
                let mut label_area = place_cell_rect(title_rect, layout_origin);
                if let Some(pane_chip_group) = pane_chip_group {
                    let label_end_column = pane_chip_group
                        .client_chip_group
                        .start_column
                        .saturating_sub(1);
                    label_area.width = label_area
                        .width
                        .min(label_end_column.saturating_sub(label_area.x));
                }
                if let Some(button_strip) = button_strip {
                    label_area.width = label_area
                        .width
                        .min(button_strip.x.saturating_sub(label_area.x));
                }
                let is_focused =
                    Some(pane_slot.pane_id) == find_focused_pane_id(render_snapshot, viewer_chrome);
                draw_pane_label(
                    label_area,
                    pane_snapshot.and_then(|pane_snapshot| pane_snapshot.pane_name.as_deref()),
                    pane_snapshot.and_then(|pane_snapshot| pane_snapshot.pane_folder.as_deref()),
                    PaneLabelStyles {
                        name_style: compute_pane_name_style(theme, is_focused, is_waiting),
                        folder_style: compute_pane_folder_style(theme),
                        border_style,
                    },
                    is_waiting,
                    is_zoomed,
                    screen_buffer,
                );
            }
        }

        if is_top_border_drawn
            && layout_area_surface == LayoutAreaSurface::ActiveTab
            && is_placement_handle_shown(pane_slot.pane_id, viewer_chrome)
        {
            if let Some(handle_rect) = top_border.placement_handle_rect {
                let handle_area = place_cell_rect(handle_rect, layout_origin);
                screen_buffer.set_string(
                    handle_area.x,
                    handle_area.y,
                    "⠿".repeat(usize::from(handle_area.width)),
                    border_style,
                );
            }
        }

        if let Some(button_strip) = button_strip.filter(|_| is_top_border_drawn) {
            draw_pane_buttons(button_strip, is_zoomed, border_style, screen_buffer);
        }

        if let Some(pane_chip_group) = pane_chip_group.filter(|_| is_top_border_drawn) {
            draw_client_chip_group(
                &pane_chip_group.client_chip_group,
                &pane_chip_group.client_colors,
                border_style,
                pane_chip_group.row_index,
                screen_buffer,
            );
        }

        if let Some(pane_snapshot) =
            pane_snapshot.filter(|_| drawn_rows.is_row_drawn(pane_rect.bottom().saturating_sub(1)))
        {
            draw_pane_scroll_position(pane_snapshot, pane_rect, border_style, screen_buffer);
        }
    }
}

/// Write the buttons of a pane into `button_strip`, the 11 cells
/// [`compute_pane_button_strip`] gives, in `border_style`: ` │ ─ ⧉ □ ✕ `.
fn draw_pane_buttons(
    button_strip: RatatuiRect,
    is_zoomed: bool,
    border_style: Style,
    screen_buffer: &mut Buffer,
) {
    let mut strip_text = String::from(" ");
    for pane_button in list_pane_buttons(is_zoomed) {
        strip_text.push_str(pane_button.get_mark_text());
        strip_text.push(' ');
    }
    screen_buffer.set_string(button_strip.x, button_strip.y, strip_text, border_style);
}

/// The styles of the parts of a pane's label.
#[derive(Debug, Clone, Copy)]
struct PaneLabelStyles {
    /// The name and the waiting mark.
    name_style: Style,
    /// The folder.
    folder_style: Style,
    /// The `[fullscreen]` tag and the blank cells around the label.
    border_style: Style,
}

/// `pane_name` with the waiting mark before it: `● codex`, or `●` for a pane
/// with no name. A pane that does not wait keeps its name.
fn mark_waiting_name(pane_name: Option<&str>, is_waiting: bool) -> Option<Cow<'_, str>> {
    if !is_waiting {
        return pane_name.map(Cow::Borrowed);
    }
    Some(match pane_name {
        Some(pane_name) if !pane_name.is_empty() => {
            Cow::Owned(format!("{WAITING_MARK_TEXT} {pane_name}"))
        }
        _ => Cow::Borrowed(WAITING_MARK_TEXT),
    })
}

/// Write a pane's label into `label_area`, the one-row label cells of its top
/// border: a blank cell, the name, two blank cells, the folder and a blank
/// cell. `● ` stands before the name while `is_waiting` is `true`. While
/// `is_zoomed` is `true` and `label_area` holds the 14 cells of
/// ` [fullscreen] `, that tag follows the label. The name and the folder take
/// the cells the tag and the blank cells leave ([`fit_pane_label`]). A pane
/// with neither writes nothing, or the tag alone.
///
/// Example: in 20 cells a zoomed `vim` reads ` vim [fullscreen] `, in 16 cells
/// ` … [fullscreen] `, and in 13 cells ` vim `.
fn draw_pane_label(
    label_area: RatatuiRect,
    pane_name: Option<&str>,
    pane_folder: Option<&str>,
    label_styles: PaneLabelStyles,
    is_waiting: bool,
    is_zoomed: bool,
    screen_buffer: &mut Buffer,
) {
    let fullscreen_tag_width = get_text_width(FULLSCREEN_TAG_TEXT);
    let is_fullscreen_tag_shown = is_zoomed && label_area.width >= fullscreen_tag_width;
    // The tag starts with the blank cell that otherwise follows the label.
    // A label that fills the cells leaves out the blank cell after it.
    let label_cell_count = if is_fullscreen_tag_shown {
        (label_area.width - fullscreen_tag_width).saturating_sub(1)
    } else {
        label_area.width.saturating_sub(1)
    };
    let marked_name = mark_waiting_name(pane_name, is_waiting);
    let mut label = fit_pane_label(marked_name.as_deref(), pane_folder, label_cell_count);
    // One cell holds the waiting mark, not the `…` of a cut name.
    if is_waiting && label_cell_count == 1 {
        label.name_text = WAITING_MARK_TEXT.to_string();
    }

    let mut label_spans = Vec::new();
    if !label.name_text.is_empty() {
        label_spans.push(Span::styled(" ", label_styles.border_style));
        label_spans.push(Span::styled(label.name_text, label_styles.name_style));
    }
    if !label.folder_text.is_empty() {
        let gap_text = if label_spans.is_empty() { " " } else { "  " };
        label_spans.push(Span::styled(gap_text, label_styles.border_style));
        label_spans.push(Span::styled(label.folder_text, label_styles.folder_style));
    }
    if !label_spans.is_empty() && !is_fullscreen_tag_shown {
        label_spans.push(Span::styled(" ", label_styles.border_style));
    }
    if is_fullscreen_tag_shown {
        label_spans.push(Span::styled(FULLSCREEN_TAG_TEXT, label_styles.border_style));
    }
    set_line_clipped(
        screen_buffer,
        label_area.x,
        label_area.y,
        &Line::from(label_spans),
        label_area.width,
    );
}

/// Draw the one-cell border of `pane_area`, cut to the buffer, in
/// `border_style` on each row `drawn_rows` draws, with the characters of
/// `border_glyph_set`: `╭─╮` on the top row, `╰─╯` on the bottom row and `│`
/// at both ends of each row between. The cells inside the border keep their
/// symbols and styles. A one-row area draws `╭─╮`, and a one-column area draws
/// `╭`, then `│`, then `╰`. Example: a `4x3` area draws `╭──╮`, `│  │` and
/// `╰──╯`.
fn draw_pane_border(
    pane_area: RatatuiRect,
    border_style: Style,
    border_glyph_set: BorderGlyphSet,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let border_area = pane_area.intersection(screen_buffer.area);
    if border_area.is_empty() {
        return;
    }
    let glyphs = border_glyph_set.get_border_glyphs();
    let left_column = border_area.left();
    let right_column = border_area.right() - 1;
    let top_row = border_area.top();
    let bottom_row = border_area.bottom() - 1;
    for row_index in drawn_rows.list_rows_between(border_area.top(), border_area.bottom()) {
        let (left_symbol, inner_symbol, right_symbol) = if row_index == top_row {
            (glyphs.top_left, Some(glyphs.horizontal), glyphs.top_right)
        } else if row_index == bottom_row {
            (
                glyphs.bottom_left,
                Some(glyphs.horizontal),
                glyphs.bottom_right,
            )
        } else {
            (glyphs.vertical, None, glyphs.vertical)
        };
        if let Some(inner_symbol) = inner_symbol {
            for column_index in left_column + 1..right_column {
                screen_buffer[(column_index, row_index)]
                    .set_symbol(inner_symbol)
                    .set_style(border_style);
            }
        }
        screen_buffer[(right_column, row_index)]
            .set_symbol(right_symbol)
            .set_style(border_style);
        screen_buffer[(left_column, row_index)]
            .set_symbol(left_symbol)
            .set_style(border_style);
    }
}

/// The pane that takes the focus style: `viewer_chrome.placement_source_pane_id`,
/// or, with no placement source, the client's `focused_pane_id`.
fn find_focused_pane_id(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: &ViewerChrome,
) -> Option<PaneId> {
    viewer_chrome
        .placement_source_pane_id
        .or(render_snapshot.client_snapshot.focused_pane_id)
}

/// The style of the border of the pane `pane_id`, and of the text drawn in
/// that border. The first match wins:
///
/// 1. The attention style, when `is_waiting` is `true`: the pane waits for a
///    person.
/// 2. The focus style, when `pane_id` is the focused pane
///    ([`find_focused_pane_id`]).
/// 3. The placement hover style, when `is_placement_hovered` is `true`.
/// 4. The hover style, when `viewer_chrome.hovered_pane_id` is `pane_id` and
///    `viewer_chrome.is_pane_placement_visible` is `false`.
/// 5. The unfocused style.
fn compute_pane_border_style(
    render_snapshot: &RenderSnapshot,
    pane_id: PaneId,
    is_waiting: bool,
    is_placement_hovered: bool,
    viewer_chrome: &ViewerChrome,
    theme: &Theme,
) -> Style {
    if is_waiting {
        compute_attention_border_style(theme)
    } else if Some(pane_id) == find_focused_pane_id(render_snapshot, viewer_chrome) {
        compute_focused_border_style(theme)
    } else if is_placement_hovered {
        compute_placement_hover_border_style(theme)
    } else if !viewer_chrome.is_pane_placement_visible
        && Some(pane_id) == viewer_chrome.hovered_pane_id
    {
        compute_hover_border_style(theme)
    } else {
        compute_unfocused_border_style(theme)
    }
}

/// Whether the tiled pane `pane_id` shows its placement handle:
/// `viewer_chrome.placement_handle_hover` is
/// [`TiledTopBorder`](PlacementHandleHover::TiledTopBorder) or
/// [`TiledHandle`](PlacementHandleHover::TiledHandle) of `pane_id`.
pub(crate) fn is_placement_handle_shown(pane_id: PaneId, viewer_chrome: &ViewerChrome) -> bool {
    viewer_chrome.placement_handle_hover == Some(PlacementHandleHover::TiledTopBorder { pane_id })
        || viewer_chrome.placement_handle_hover
            == Some(PlacementHandleHover::TiledHandle { pane_id })
}

/// Write the scroll position of a pane scrolled back into the bottom border of
/// its box `pane_rect`, right-aligned against the bottom-right corner: a pane
/// scrolled 5 lines up of 200 retained shows ` 5/200 `. Writes nothing for a
/// pane at the live tail, or when `pane_rect` is narrower than the text plus
/// its two corners.
fn draw_pane_scroll_position(
    pane_snapshot: &PaneSnapshot,
    pane_rect: RatatuiRect,
    border_style: Style,
    screen_buffer: &mut Buffer,
) {
    let Some((scrolled_line_count, retained_line_count)) = get_pane_scroll(pane_snapshot) else {
        return;
    };
    let scroll_text = format!(" {scrolled_line_count}/{retained_line_count} ");
    let scroll_text_width = get_text_width(&scroll_text);
    if pane_rect.width < scroll_text_width + 2 {
        return;
    }
    let scroll_line = Line::from(Span::styled(scroll_text, border_style));
    let scroll_start_column = pane_rect.right() - 1 - scroll_text_width;
    set_line_clipped(
        screen_buffer,
        scroll_start_column,
        pane_rect.bottom() - 1,
        &scroll_line,
        scroll_text_width,
    );
}

/// Return whether `placement_target` names `pane_id` in the tab `displayed_tab_id`.
///
/// A swap and a stack name their target pane in every tab. An insertion names
/// panes only in its destination tab: its anchor pane, every pane of its
/// anchor group, or every pane for a whole-tab anchor. `None` names no pane.
#[must_use]
pub fn is_placement_target_pane(
    pane_id: PaneId,
    displayed_tab_id: TabId,
    placement_target: Option<&TiledPlacementTarget>,
) -> bool {
    match placement_target {
        Some(
            TiledPlacementTarget::Swap { target_pane_id }
            | TiledPlacementTarget::Stack { target_pane_id },
        ) => pane_id == *target_pane_id,
        Some(TiledPlacementTarget::Split {
            destination_tab_id,
            anchor,
            ..
        }) if *destination_tab_id == displayed_tab_id => match anchor {
            PanePlacementAnchor::Pane(target_pane_id) => pane_id == *target_pane_id,
            PanePlacementAnchor::Group(target_pane_ids) => target_pane_ids.contains(&pane_id),
            PanePlacementAnchor::Tab => true,
        },
        Some(TiledPlacementTarget::Split { .. }) | None => false,
    }
}

/// Tint each of `tint_areas`
/// ([`FrameGeometry::list_placement_hover_tint_areas`]) on each row
/// `drawn_rows` draws.
fn draw_placement_hover_tints(
    tint_areas: &[RatatuiRect],
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    for tint_area in tint_areas {
        draw_placement_hover_tint(*tint_area, drawn_rows, screen_buffer);
    }
}

/// Set the background of every cell of `content_area` inside the buffer, on
/// each row `drawn_rows` draws, to the placement hover tint, keeping each
/// cell's text and foreground.
fn draw_placement_hover_tint(
    content_area: RatatuiRect,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let content_area = content_area.intersection(screen_buffer.area);
    for row_index in drawn_rows.list_rows_between(content_area.top(), content_area.bottom()) {
        for column_index in content_area.left()..content_area.right() {
            screen_buffer[(column_index, row_index)]
                .set_bg(Color::from(PLACEMENT_HOVER_TINT_COLOR));
        }
    }
}

/// Draw the "terminal too small" overlay: one centered, bold line telling the
/// user to enlarge the window, shown when a tab or a floating pane has no room
/// for any pane.
///
/// Centered on the middle row of `overlay_area` and horizontally within it. A
/// message wider than `overlay_area` is clipped at its right edge. An
/// `overlay_area` with no row, or a middle row `drawn_rows` does not draw,
/// writes nothing.
fn draw_too_small_overlay(
    overlay_area: RatatuiRect,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let message_row = overlay_area.y + overlay_area.height / 2;
    if overlay_area.height == 0 || !drawn_rows.is_row_drawn(message_row) {
        return;
    }
    let too_small_message = Line::from(Span::styled(
        "Terminal too small — enlarge window",
        compute_too_small_overlay_style(),
    ));
    let too_small_message_width = get_line_width(&too_small_message);
    let too_small_message_start_column =
        overlay_area.x + overlay_area.width.saturating_sub(too_small_message_width) / 2;
    set_line_clipped(
        screen_buffer,
        too_small_message_start_column,
        message_row,
        &too_small_message,
        overlay_area
            .right()
            .saturating_sub(too_small_message_start_column),
    );
}

/// Paint the cells of each visible terminal pane of `placed_layout_area` into
/// its content rect, cut to its `content_clip_area`.
///
/// For every visible pane slot that has a content rect and a terminal grid,
/// fills the content rect with the letterbox color, then draws the grid at its
/// top-left ([`list_visible_layout_area_panes`]). Panes with no grid or no
/// content rect (suppressed, hidden, or a collapsed stack member) draw nothing.
/// Only the rows `drawn_rows` draws are drawn.
fn draw_pane_contents(
    render_snapshot: &RenderSnapshot,
    placed_layout_area: PlacedLayoutArea<'_>,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    for (pane_snapshot, placed_content_rect) in list_visible_layout_area_panes(
        render_snapshot,
        placed_layout_area.layout_area,
        placed_layout_area.layout_origin,
    ) {
        let Some(terminal_grid_view) = &pane_snapshot.terminal_grid_view else {
            continue;
        };
        let content_area = placed_content_rect.intersection(placed_layout_area.content_clip_area);
        // The grid sits at the content area's top-left. Every cell the grid does
        // not fill keeps the letterbox color.
        for row_index in drawn_rows.list_rows_between(content_area.top(), content_area.bottom()) {
            screen_buffer.set_style(
                RatatuiRect {
                    y: row_index,
                    height: 1,
                    ..content_area
                },
                compute_letterbox_style(theme),
            );
        }
        draw_grid(
            terminal_grid_view,
            pane_snapshot,
            content_area,
            drawn_rows,
            screen_buffer,
        );
    }
}

/// Paint one pane's `grid_view` into `target_area`, one buffer cell per grid cell.
///
/// Each grid cell is placed at its own column, so on-screen column positions
/// always match grid column positions. The continuation half of a
/// wide glyph (width 0) is skipped — the wide base already covers it. A wide
/// glyph whose second half falls outside the content area is replaced by a blank
/// so no half-glyph bleeds past the edge. A cell whose base character and
/// combining marks together take more columns than the cell
/// ([`compute_symbol_display_width`]) draws its base character alone: `U+2764`
/// with VS16 in a 1-column cell draws `U+2764`. `is_reverse_video` (DECSCNM) toggles
/// reverse for every cell. `target_area` is clipped to the buffer so an oversized rect
/// cannot index out of bounds.
///
/// A highlighted cell in `selection_spans` is drawn in reverse. The highlight
/// combines with the cell's own reverse and with `is_reverse_video` by exclusive-or, so
/// highlighting a cell that is already reverse swaps it back to normal.
///
/// Only the screen rows `drawn_rows` draws are drawn. A run of cells with one
/// style and one reverse state converts the style once, and the symbol of
/// each cell with combining marks is built in one string that the call
/// reuses.
///
/// A cell whose style names an entry of the pane's `hyperlinks` draws the
/// entry's written-id prefix then its glyph, and takes its own display width as
/// its forced width. A cell whose id the pane's list does not hold, and every
/// cell of a pane with no hyperlink pane number, draws with no link. The pane's
/// `hyperlink_pane_number` names the pane inside the written id.
fn draw_grid(
    grid_view: &GridView,
    pane_snapshot: &PaneSnapshot,
    target_area: RatatuiRect,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let hyperlinks = &pane_snapshot.hyperlinks;
    let hyperlink_pane_number = pane_snapshot.hyperlink_pane_number;
    let selection_spans = pane_snapshot.selection_spans.as_ref();
    let is_reverse_video = pane_snapshot.is_reverse_video;
    let clipped_area = target_area.intersection(screen_buffer.area);
    let (grid_row_count, grid_column_count) = grid_view.get_view_dimensions();
    let visible_row_count = grid_row_count.min(clipped_area.height);
    let visible_column_count = grid_column_count.min(clipped_area.width);
    let mut converted_style: Option<(CellStyle, bool, Style)> = None;
    let mut cell_symbol = String::new();
    let mut linked_cell_symbol = String::new();
    let mut hyperlink_symbol_prefix = String::new();
    let mut last_hyperlink_id: Option<HyperlinkId> = None;
    let hyperlink_by_id: HashMap<HyperlinkId, &PaneHyperlink> = hyperlinks
        .iter()
        .map(|pane_hyperlink| (pane_hyperlink.hyperlink_id, pane_hyperlink))
        .collect();
    for screen_row in
        drawn_rows.list_rows_between(clipped_area.y, clipped_area.y + visible_row_count)
    {
        let row_index = screen_row - clipped_area.y;
        let Some(row_snapshot) = grid_view.row_snapshots.get(usize::from(row_index)) else {
            continue;
        };
        let cell_row = row_snapshot.list_row_cells();
        // A highlight is one column range per row, resolved before the row's
        // cells are walked.
        let row_span = selection_spans.and_then(|spans| spans.find_row_span(row_index));
        for column_index in 0..visible_column_count {
            let Some(cell) = cell_row.get(usize::from(column_index)) else {
                continue;
            };
            let cell_width = cell.get_display_width();
            if cell_width == 0 {
                continue;
            }
            let screen_column = clipped_area.x + column_index;
            let is_selected = row_span.is_some_and(|(start_column, end_column)| {
                column_index >= start_column && column_index <= end_column
            });
            let is_cell_reversed = is_reverse_video ^ is_selected;
            let cell_style = match converted_style {
                Some((last_cell_style, last_is_cell_reversed, last_style))
                    if last_cell_style == cell.get_style()
                        && last_is_cell_reversed == is_cell_reversed =>
                {
                    last_style
                }
                _ => {
                    let cell_style = get_cell_style(cell.get_style(), is_cell_reversed);
                    converted_style = Some((cell.get_style(), is_cell_reversed, cell_style));
                    cell_style
                }
            };
            if cell_width >= 2 && column_index + 1 >= visible_column_count {
                screen_buffer[(screen_column, screen_row)]
                    .set_char(' ')
                    .set_style(cell_style);
                continue;
            }
            let cell_hyperlink = cell
                .get_style()
                .get_hyperlink_id()
                .and_then(|hyperlink_id| hyperlink_by_id.get(&hyperlink_id).copied());
            let cell_hyperlink_entry = match (hyperlink_pane_number, cell_hyperlink) {
                (Some(hyperlink_pane_number), Some(cell_hyperlink)) => {
                    Some((hyperlink_pane_number, cell_hyperlink))
                }
                _ => None,
            };
            let screen_cell = &mut screen_buffer[(screen_column, screen_row)];
            screen_cell.set_style(cell_style);
            // A cell in no link with no continuation code point draws its base
            // character alone, with no symbol string.
            if cell_hyperlink_entry.is_none() && cell.list_combining_characters().is_empty() {
                screen_cell.set_char(cell.get_character());
                continue;
            }
            // The glyph: the base character alone, or with its continuation
            // code points when they fit the cell.
            cell_symbol.clear();
            cell_symbol.push(cell.get_character());
            if !cell.list_combining_characters().is_empty() {
                cell_symbol.extend(cell.list_combining_characters().iter().copied());
                if compute_symbol_display_width(&cell_symbol) > u16::from(cell_width) {
                    cell_symbol.clear();
                    cell_symbol.push(cell.get_character());
                }
            }
            let Some((hyperlink_pane_number, cell_hyperlink)) = cell_hyperlink_entry else {
                if cell_symbol.chars().count() == 1 {
                    screen_cell.set_char(cell.get_character());
                } else {
                    screen_cell.set_symbol(&cell_symbol);
                }
                continue;
            };
            if last_hyperlink_id != Some(cell_hyperlink.hyperlink_id) {
                hyperlink_symbol_prefix = format_hyperlink_symbol_prefix(
                    hyperlink_pane_number,
                    cell_hyperlink.link_number,
                );
                last_hyperlink_id = Some(cell_hyperlink.hyperlink_id);
            }
            linked_cell_symbol.clear();
            linked_cell_symbol.push_str(&hyperlink_symbol_prefix);
            linked_cell_symbol.push_str(&cell_symbol);
            screen_cell.set_symbol(&linked_cell_symbol);
            screen_cell.set_diff_option(CellDiffOption::ForcedWidth(
                NonZeroU16::new(u16::from(cell_width))
                    .expect("a drawn cell is at least one column"),
            ));
        }
    }
}

/// Give each cell of `viewport_area` whose symbol ratatui measures at another
/// width ([`CellWidth::cell_width`]) than [`compute_symbol_display_width`]
/// that width as its forced width ([`CellDiffOption::ForcedWidth`]). A cell
/// whose symbol takes 0 columns keeps ratatui's width, and a cell that draws a
/// link keeps the width it took when it was drawn.
///
/// Example: ratatui measures `U+17D8` 3 columns wide, and
/// [`compute_symbol_display_width`] gives it 1. Its cell gets the forced width
/// 1, and the frame diff takes the cell after it as the next screen column.
/// Only the rows `drawn_rows` draws are visited.
fn apply_display_widths(
    viewport_area: RatatuiRect,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let drawn_area = viewport_area.intersection(screen_buffer.area);
    for row_index in drawn_rows.list_rows_between(drawn_area.top(), drawn_area.bottom()) {
        for column_index in drawn_area.left()..drawn_area.right() {
            let screen_cell = &mut screen_buffer[(column_index, row_index)];
            // A linked cell already took its own width as its forced width.
            if split_linked_cell_symbol(screen_cell.symbol()).is_some() {
                continue;
            }
            let display_width = compute_symbol_display_width(screen_cell.symbol());
            if screen_cell.cell_width() == display_width {
                continue;
            }
            if let Some(forced_cell_width) = NonZeroU16::new(display_width) {
                screen_cell.set_diff_option(CellDiffOption::ForcedWidth(forced_cell_width));
            }
        }
    }
}

/// The columns `symbol`, the text of one cell or one grapheme, takes on the
/// screen: its [`compute_text_display_width`], at most `u16::MAX`. Example:
/// `U+17D8` is 1, `世` is 2, and `世ﾞ` (`U+4E16` `U+FF9E`) is 3.
pub(crate) fn compute_symbol_display_width(symbol: &str) -> u16 {
    u16::try_from(compute_text_display_width(symbol)).unwrap_or(u16::MAX)
}

/// Map a terminal cell style to a ratatui [`Style`].
///
/// Colors map directly, the terminal default becoming ratatui's reset. Each
/// boolean attribute maps to its modifier; every underline variant collapses to
/// a single underline, and overline and underline color have no ratatui modifier
/// and are not drawn. `is_reverse_video` (DECSCNM) combines with the cell's own
/// reverse by exclusive-or, so a screen-wide reverse cancels a cell already in
/// reverse.
fn get_cell_style(cell_style: CellStyle, is_reverse_video: bool) -> Style {
    let cell_attributes = cell_style.get_attributes();
    let mut text_modifier = Modifier::empty();
    if cell_attributes.is_bold() {
        text_modifier |= Modifier::BOLD;
    }
    if cell_attributes.is_faint() {
        text_modifier |= Modifier::DIM;
    }
    if cell_attributes.is_italic() {
        text_modifier |= Modifier::ITALIC;
    }
    if cell_attributes.get_underline_style() != UnderlineStyle::None {
        text_modifier |= Modifier::UNDERLINED;
    }
    if cell_attributes.is_blinking() {
        text_modifier |= Modifier::SLOW_BLINK;
    }
    if cell_attributes.is_concealed() {
        text_modifier |= Modifier::HIDDEN;
    }
    if cell_attributes.is_strikethrough() {
        text_modifier |= Modifier::CROSSED_OUT;
    }
    if cell_attributes.is_reverse() ^ is_reverse_video {
        text_modifier |= Modifier::REVERSED;
    }
    Style::default()
        .fg(get_cell_color(cell_style.get_foreground_color()))
        .bg(get_cell_color(cell_style.get_background_color()))
        .add_modifier(text_modifier)
}

/// Map a terminal color to a ratatui [`Color`]; the terminal default becomes
/// ratatui's reset (the outer terminal's own default).
fn get_cell_color(cell_color: CellColor) -> Color {
    match cell_color {
        CellColor::Default => Color::Reset,
        CellColor::Indexed(color_index) => Color::Indexed(color_index),
        CellColor::Rgb(red_channel, green_channel, blue_channel) => {
            Color::Rgb(red_channel, green_channel, blue_channel)
        }
    }
}

/// Draw one header strip for each collapsed stack member of
/// `placed_layout_area`: a collapse arrow and the pane title on the left, and
/// a `[position/total]` indicator on the right. A member with a pane chip
/// group on its stack header in `placed_layout_area` draws the group's chips
/// in their peers' colors and its `+N` mark in the strip's style, and its
/// title ends one cell before the group: `▸ cargo watch    2  [2/3]`. The
/// strip of a member that waits for a person takes the attention color. Of the
/// other strips, the strip of `viewer_chrome.placement_source_pane_id` takes
/// the focus color, and the strip of a placement candidate
/// ([`LayoutAreaSurface::is_placement_candidate`]) takes the placement hover
/// color. Each strip first blanks every cell of its row
/// ([`clear_overlay_area`]), then fills the row with its style.
/// `layout_origin` shifts each strip into the frame. A strip on no row
/// `drawn_rows` draws is not drawn.
fn draw_stack_headers(
    render_snapshot: &RenderSnapshot,
    placed_layout_area: PlacedLayoutArea<'_>,
    viewer_chrome: &ViewerChrome,
    placement_target: Option<&TiledPlacementTarget>,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let displayed_tab_id = render_snapshot.client_snapshot.active_tab_id;
    for stack_header in &placed_layout_area.layout_area.stack_headers {
        let header_rect =
            place_cell_rect(stack_header.header_rect, placed_layout_area.layout_origin);
        if header_rect.width == 0
            || header_rect.height == 0
            || !drawn_rows.is_area_drawn(header_rect)
        {
            continue;
        }

        let pane_snapshot = render_snapshot.find_pane_snapshot(stack_header.pane_id);
        let stack_header_style =
            if pane_snapshot.is_some_and(|pane_snapshot| pane_snapshot.is_waiting) {
                compute_attention_border_style(theme)
            } else if Some(stack_header.pane_id) == viewer_chrome.placement_source_pane_id {
                compute_focused_border_style(theme)
            } else if placed_layout_area
                .layout_area_surface
                .is_placement_candidate(stack_header.pane_id, displayed_tab_id, placement_target)
            {
                compute_placement_hover_border_style(theme)
            } else {
                compute_stack_header_style(theme)
            };

        clear_overlay_area(header_rect, drawn_rows, screen_buffer);
        screen_buffer.set_style(header_rect, stack_header_style);

        let pane_chip_group =
            find_layer_pane_chip_group(placed_layout_area.pane_chip_groups, stack_header.pane_id);
        let pane_label_width = match pane_chip_group {
            Some(pane_chip_group) => pane_chip_group
                .client_chip_group
                .start_column
                .saturating_sub(1)
                .saturating_sub(header_rect.x)
                .min(header_rect.width),
            None => header_rect.width,
        };
        let indicator_text = format_stack_header_indicator(stack_header);
        let indicator_start_column =
            compute_stack_header_indicator_start_column(header_rect, &indicator_text);
        // The name and the folder take the cells after `▸ ` and before the
        // blank cell in front of the indicator.
        let label_cell_count = pane_label_width
            .min(indicator_start_column.saturating_sub(header_rect.x))
            .saturating_sub(3);
        let marked_name = mark_waiting_name(
            pane_snapshot.and_then(|pane_snapshot| pane_snapshot.pane_name.as_deref()),
            pane_snapshot.is_some_and(|pane_snapshot| pane_snapshot.is_waiting),
        );
        let pane_label = fit_pane_label(
            marked_name.as_deref(),
            pane_snapshot.and_then(|pane_snapshot| pane_snapshot.pane_folder.as_deref()),
            label_cell_count,
        )
        .into_text();
        let pane_label_line = Line::from(format!("▸ {pane_label}"));
        set_line_clipped(
            screen_buffer,
            header_rect.x,
            header_rect.y,
            &pane_label_line,
            pane_label_width,
        );

        // Right-align `[N/total]`, with its start column clamped to
        // `header_rect.x`. A strip narrower than the indicator writes only inside
        // the strip.
        set_line_clipped(
            screen_buffer,
            indicator_start_column,
            header_rect.y,
            &Line::from(indicator_text),
            header_rect.right() - indicator_start_column,
        );

        if let Some(pane_chip_group) = pane_chip_group {
            draw_client_chip_group(
                &pane_chip_group.client_chip_group,
                &pane_chip_group.client_colors,
                stack_header_style,
                pane_chip_group.row_index,
                screen_buffer,
            );
        }
    }
}

/// The position indicator of `stack_header`: its member index plus one, then
/// its member count. The second of three members gives `[2/3]`.
pub(super) fn format_stack_header_indicator(stack_header: &StackHeader) -> String {
    format!(
        "[{}/{}]",
        stack_header.member_index.saturating_add(1),
        stack_header.member_count
    )
}

/// The column where `indicator_text` starts on the stack header
/// `header_area`: right-aligned, and at `header_area.x` at least. `[2/3]` on a
/// header of columns `0` to `29` starts at `25`.
pub(super) fn compute_stack_header_indicator_start_column(
    header_area: RatatuiRect,
    indicator_text: &str,
) -> u16 {
    header_area
        .right()
        .saturating_sub(get_text_width(indicator_text))
        .max(header_area.x)
}

/// The mode indicator shown in the tabline: every active mode label joined with
/// ` · `, and empty while the client is in plain mode with the mouse ungrabbed
/// and `link_tag` is `None`.
///
/// The labels compose from independent axes, always in this order:
/// `link_tag` adds `RECONNECTING (attempt 4, retry in 8s)` from a
/// `LinkTag::Reconnecting(Reconnecting { attempt: 4, retry_in_seconds: Some(8) })`,
/// `RECONNECTING (attempt 4, dialing)` from a
/// `LinkTag::Reconnecting(Reconnecting { attempt: 4, retry_in_seconds: None })`,
/// `RECONNECTED` from `LinkedTag::Reconnected`, and `no answer for 5s` from
/// `LinkedTag::NoAnswer { waited_seconds: 5 }`, the `lock_mode` layer
/// contributes at most one tag (nothing when `Normal`), and mouse-selection mode adds
/// `SELECT`. So that same client, locked and grabbing the mouse, reads
/// `RECONNECTING (attempt 4, retry in 8s) · LOCK · SELECT`, and a plain one
/// grabbing it reads `SELECT`.
fn build_mode_tags(
    lock_mode: LockMode,
    is_mouse_selection_enabled: bool,
    link_tag: Option<LinkTag>,
) -> String {
    let link_tag_label = link_tag.map(|link_tag| match link_tag {
        LinkTag::Reconnecting(Reconnecting {
            attempt,
            retry_in_seconds: Some(retry_in_seconds),
        }) => format!("RECONNECTING (attempt {attempt}, retry in {retry_in_seconds}s)"),
        LinkTag::Reconnecting(Reconnecting {
            attempt,
            retry_in_seconds: None,
        }) => format!("RECONNECTING (attempt {attempt}, dialing)"),
        LinkTag::Linked(LinkedTag::Reconnected) => "RECONNECTED".to_string(),
        LinkTag::Linked(LinkedTag::NoAnswer { waited_seconds }) => {
            format!("no answer for {waited_seconds}s")
        }
    });
    let mut mode_tag_labels: Vec<&str> = Vec::new();
    if let Some(mode_tag) = link_tag_label.as_deref() {
        mode_tag_labels.push(mode_tag);
    }
    if let Some(mode_tag) = lock_mode_tag(lock_mode) {
        mode_tag_labels.push(mode_tag);
    }
    if is_mouse_selection_enabled {
        mode_tag_labels.push("SELECT");
    }
    mode_tag_labels.join(" · ")
}

/// The tag for a non-plain lock mode, or `None` for `Normal`.
fn lock_mode_tag(lock_mode: LockMode) -> Option<&'static str> {
    match lock_mode {
        LockMode::Normal => None,
        LockMode::Locked => Some("LOCK"),
        LockMode::PanePlacement => Some("PLACE PANE"),
        LockMode::PaneMoveChoice => Some("MOVE"),
        LockMode::FloatingPaneMove => Some("MOVE FLOAT"),
        LockMode::FloatingPaneTray => Some("TRAY"),
        LockMode::NotificationCenter => Some("NOTIFICATIONS"),
        LockMode::SessionList => Some("SESSIONS"),
        LockMode::FileUploadQuestion => Some("UPLOAD?"),
        LockMode::FileUploadProgress => Some("UPLOADING"),
        LockMode::SendEnterQuestion => Some("ENTER?"),
        LockMode::KeybindingHintPopup => Some("KEYBINDINGS"),
    }
}

/// A pane's scroll position as `(lines scrolled up, retained lines)`, or `None`
/// when the pane is at the live tail (nothing to indicate).
fn get_pane_scroll(pane_snapshot: &PaneSnapshot) -> Option<(usize, usize)> {
    let view_row_offset = pane_snapshot
        .terminal_grid_view
        .as_ref()
        .map_or(0, |grid_view| grid_view.view_row_offset);
    (view_row_offset > 0).then_some((
        view_row_offset,
        pane_snapshot.scrollback_metadata.retained_line_count,
    ))
}

/// The top-left cell of a ratatui rect, as the layout origin [`place_cell_rect`]
/// shifts by. An area at `column: 20, row: 1` gives
/// `Point { column: 20, row: 1 }`.
fn get_area_origin(screen_area: RatatuiRect) -> Point {
    Point {
        column: screen_area.x,
        row: screen_area.y,
    }
}

/// `screen_area` as a koshi-core rect with the same cells: the inverse of
/// [`place_screen_rect`]. An area at `column: 20, row: 1`, `10x3` gives the
/// rect at `(20, 1)` `10x3`.
fn get_area_rect(screen_area: RatatuiRect) -> Rect {
    Rect::from_origin_and_size(
        get_area_origin(screen_area),
        Size {
            column_count: screen_area.width,
            row_count: screen_area.height,
        },
    )
}

/// Place a koshi-core cell rect into a ratatui area by shifting its origin.
///
/// A region solution starts at `(0, 0)`; a ratatui frame area can start elsewhere.
pub(crate) fn place_cell_rect(cell_rect: Rect, layout_origin: Point) -> RatatuiRect {
    RatatuiRect {
        x: cell_rect.origin.column + layout_origin.column,
        y: cell_rect.origin.row + layout_origin.row,
        width: cell_rect.size.column_count,
        height: cell_rect.size.row_count,
    }
}

/// `screen_rect` as a ratatui area, both in screen cells: [`place_cell_rect`]
/// at origin `(0, 0)`.
pub(crate) fn place_screen_rect(screen_rect: Rect) -> RatatuiRect {
    place_cell_rect(screen_rect, Point { column: 0, row: 0 })
}

/// Each visible pane of `layout_area` that has a content rect and a pane
/// snapshot in `render_snapshot`, in pane slot order: its snapshot, and its
/// content rect placed at `layout_origin` by [`place_cell_rect`]. A hidden
/// pane, a pane with no content rect, and a pane with no snapshot are left
/// out.
pub(crate) fn list_visible_layout_area_panes<'a>(
    render_snapshot: &'a RenderSnapshot,
    layout_area: &'a LayoutAreaSnapshot,
    layout_origin: Point,
) -> impl Iterator<Item = (&'a PaneSnapshot, RatatuiRect)> + 'a {
    layout_area
        .pane_slots
        .iter()
        .filter(|pane_slot| pane_slot.is_visible)
        .filter_map(move |pane_slot| {
            let content_rect = pane_slot.content_rect?;
            let pane_snapshot = render_snapshot.find_pane_snapshot(pane_slot.pane_id)?;
            Some((pane_snapshot, place_cell_rect(content_rect, layout_origin)))
        })
}

/// Return one committed region in the ratatui frame's coordinate space.
pub(crate) fn find_region_area(
    committed_regions: &CommittedRegions,
    region_index: usize,
    viewport_area: RatatuiRect,
) -> Option<RatatuiRect> {
    committed_regions
        .solved_regions
        .region_rects
        .get(region_index)
        .map(|&region_rect| place_cell_rect(region_rect, get_area_origin(viewport_area)))
}

/// Return the pane rectangle left by the committed regions in frame coordinates.
pub fn compute_pane_area(
    committed_regions: &CommittedRegions,
    viewport_area: RatatuiRect,
) -> RatatuiRect {
    place_cell_rect(
        committed_regions.solved_regions.pane_rect,
        get_area_origin(viewport_area),
    )
}

/// The cells `text` occupies when drawn ([`count_span_cells`]), never counted
/// from its bytes or chars: `漢字` is 4, `🦀` is 2, `e` plus a combining acute
/// is 1, `ｶﾞ` (`U+FF76` `U+FF9E`) is 2, and `U+17D8` is 1.
///
/// Text wider than `u16::MAX` cells gives `u16::MAX`, which every width
/// comparison in this crate reads as wider than the row.
pub(crate) fn get_text_width(text: &str) -> u16 {
    u16::try_from(count_span_cells(&Span::raw(text))).unwrap_or(u16::MAX)
}

/// The cells `line` occupies when drawn: [`count_span_cells`] of each span,
/// summed, and never taken from their styles.
///
/// A line wider than `u16::MAX` cells gives `u16::MAX`, which every width
/// comparison in this crate reads as wider than the row.
pub(crate) fn get_line_width(line: &Line<'_>) -> u16 {
    let line_cell_count: usize = line.spans.iter().map(count_span_cells).sum();
    u16::try_from(line_cell_count).unwrap_or(u16::MAX)
}

/// The cells [`set_line_clipped`] places `span` in: the
/// [`compute_text_display_width`] of each grapheme of the span that holds no
/// control character, summed. Example: `ｶﾞ` (`U+FF76` `U+FF9E`) is 2, and
/// `U+17D8` is 1.
fn count_span_cells(span: &Span<'_>) -> usize {
    span.styled_graphemes(Style::default())
        .map(|styled_grapheme| compute_text_display_width(styled_grapheme.symbol))
        .sum()
}

/// Draw `line` from `start_column` on `row_index`, in at most `maximum_width`
/// columns and never past the buffer's right edge. A `row_index` outside the
/// buffer's rows writes nothing: a buffer shorter than the laid-out frame
/// leaves the chrome rows below it undrawn.
///
/// Each span is drawn in the line's style patched with the span's own. Each
/// grapheme with no control character takes the columns that
/// [`compute_symbol_display_width`] gives it. Its first cell gets the grapheme
/// and the style, and each further cell it covers is reset. A grapheme of 0
/// columns is left out. A span stops at its first grapheme that does not fit
/// the columns left, and the next span is drawn from the column where that one
/// stopped.
///
/// Returns the column after the last cell drawn: `start_column` when nothing
/// is drawn, a `row_index` outside the buffer's rows included.
///
/// Example: `U+17D8` then `x` in 2 columns puts `U+17D8` at `start_column` and
/// `x` in the column after it, and returns `start_column + 2`. `漢x` in 1
/// column draws nothing and returns `start_column`.
pub(crate) fn set_line_clipped(
    screen_buffer: &mut Buffer,
    start_column: u16,
    row_index: u16,
    line: &Line<'_>,
    maximum_width: u16,
) -> u16 {
    if row_index < screen_buffer.area.top() || row_index >= screen_buffer.area.bottom() {
        return start_column;
    }
    let end_column = screen_buffer
        .area
        .right()
        .min(start_column.saturating_add(maximum_width));
    let mut column_index = start_column;
    for span in &line.spans {
        for styled_grapheme in span.styled_graphemes(line.style) {
            let grapheme_width = compute_symbol_display_width(styled_grapheme.symbol);
            if grapheme_width == 0 {
                continue;
            }
            let Some(next_column_index) = column_index
                .checked_add(grapheme_width)
                .filter(|next_column_index| *next_column_index <= end_column)
            else {
                break;
            };
            screen_buffer[(column_index, row_index)]
                .set_symbol(styled_grapheme.symbol)
                .set_style(styled_grapheme.style);
            for covered_column_index in column_index + 1..next_column_index {
                screen_buffer[(covered_column_index, row_index)].reset();
            }
            column_index = next_column_index;
        }
    }
    column_index
}

/// Write `text` in `text_style` from the top-left cell of the one-row
/// `text_rect`, cut to its columns ([`set_line_clipped`]).
fn write_text_clipped(screen_buffer: &mut Buffer, text_rect: Rect, text: &str, text_style: Style) {
    set_line_clipped(
        screen_buffer,
        text_rect.origin.column,
        text_rect.origin.row,
        &Line::from(Span::styled(text, text_style)),
        text_rect.size.column_count,
    );
}

/// Write `text` in `text_style` from the top-left cell of the one-row
/// `text_rect` of at least one cell, then `…`: the characters that fit before
/// the rect's last cell, and `…` right after them. In 8 cells, `pane exited`
/// reads `pane ex…`, and `abc` reads `abc…`.
fn write_text_ending_in_ellipsis(
    screen_buffer: &mut Buffer,
    text_rect: Rect,
    text: &str,
    text_style: Style,
) {
    let column_count = text_rect.size.column_count;
    let text_column_count = get_text_width(text).min(column_count - 1);
    let ellipsis_column = set_line_clipped(
        screen_buffer,
        text_rect.origin.column,
        text_rect.origin.row,
        &Line::from(Span::styled(text, text_style)),
        text_column_count,
    );
    set_line_clipped(
        screen_buffer,
        ellipsis_column,
        text_rect.origin.row,
        &Line::from(Span::styled("…", text_style)),
        1,
    );
}

/// Write `text` in `text_style` from the top-left cell of the one-row
/// `text_rect` of at least one cell: whole when it fits
/// ([`write_text_clipped`]), and ending in `…` when it is wider
/// ([`write_text_ending_in_ellipsis`]). In 8 cells, `pane` reads `pane`, and
/// `pane exited` reads `pane ex…`.
fn write_text_fitted(screen_buffer: &mut Buffer, text_rect: Rect, text: &str, text_style: Style) {
    if get_text_width(text) <= text_rect.size.column_count {
        write_text_clipped(screen_buffer, text_rect, text, text_style);
    } else {
        write_text_ending_in_ellipsis(screen_buffer, text_rect, text, text_style);
    }
}

/// The centered rect of the effective (solved) size within the pane area.
///
/// A pane area larger than `tab_size` leaves a letterbox margin around the
/// rect. Each dimension is clamped to the pane area's own.
pub fn compute_content_rect(pane_area: RatatuiRect, tab_size: Size) -> RatatuiRect {
    let pane_area_size = Size {
        column_count: pane_area.width,
        row_count: pane_area.height,
    };
    let content_origin = pane_area_size.compute_centered_origin(tab_size);
    RatatuiRect {
        x: pane_area.x + content_origin.column,
        y: pane_area.y + content_origin.row,
        width: tab_size.column_count.min(pane_area.width),
        height: tab_size.row_count.min(pane_area.height),
    }
}

/// Fill the letterbox margin — the cells of `viewport_area` outside the centered
/// `effective_layout_rect` — with a dim backdrop. Does nothing when the content fills the
/// whole area.
///
/// The margin is the four bands around `effective_layout_rect` once it is cut
/// to `viewport_area`: a layout solved for a larger viewport reaches past the
/// painted area, and the part outside it is not a band. Each band is restyled
/// in place, never blanked: [`render_frame`] clears every cell of each drawn
/// row of `viewport_area` before this runs. [`Buffer::set_style`] clips to the
/// buffer, so a viewport area larger than `screen_buffer` writes only inside
/// `screen_buffer`. Only the rows `drawn_rows` draws are restyled.
fn draw_letterbox(
    viewport_area: RatatuiRect,
    effective_layout_rect: RatatuiRect,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let effective_layout_rect = viewport_area.intersection(effective_layout_rect);
    if effective_layout_rect == viewport_area {
        return;
    }
    let letterbox_style = compute_letterbox_style(theme);
    let letterbox_bands = [
        // Above the content, full width.
        RatatuiRect {
            x: viewport_area.x,
            y: viewport_area.y,
            width: viewport_area.width,
            height: effective_layout_rect.y - viewport_area.y,
        },
        // Below the content, full width.
        RatatuiRect {
            x: viewport_area.x,
            y: effective_layout_rect.bottom(),
            width: viewport_area.width,
            height: viewport_area
                .bottom()
                .saturating_sub(effective_layout_rect.bottom()),
        },
        // Left of the content, its own height.
        RatatuiRect {
            x: viewport_area.x,
            y: effective_layout_rect.y,
            width: effective_layout_rect.x - viewport_area.x,
            height: effective_layout_rect.height,
        },
        // Right of the content, its own height.
        RatatuiRect {
            x: effective_layout_rect.right(),
            y: effective_layout_rect.y,
            width: viewport_area
                .right()
                .saturating_sub(effective_layout_rect.right()),
            height: effective_layout_rect.height,
        },
    ];
    for letterbox_band in letterbox_bands {
        for row_index in drawn_rows.list_rows_between(letterbox_band.top(), letterbox_band.bottom())
        {
            screen_buffer.set_style(
                RatatuiRect {
                    y: row_index,
                    height: 1,
                    ..letterbox_band
                },
                letterbox_style,
            );
        }
    }
}

mod style;
mod tabline;

use style::*;
use tabline::{draw_tabline, TablineLayout};
// The statusline fills its row with the same bar background as the tabline.
pub(crate) use style::{compute_attention_border_style, compute_bar_style, compute_mode_style};
pub(crate) use tabline::{
    compute_right_block_start_column, find_floating_pane_tray_button_column, solve_tabline_layout,
    ScrollArrow, FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT,
};

#[cfg(test)]
pub(crate) mod tests;
