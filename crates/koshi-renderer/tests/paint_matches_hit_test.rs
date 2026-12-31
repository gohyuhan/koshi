//! The crate's two entry points read one frame the same way: the region
//! [`resolve_hit_region`] reports for a cell is the region [`render_frame`] painted
//! there.
//!
//! Each test paints one frame into a buffer and classifies the same frame cell
//! by cell, then checks the two against each other: a chrome row is on the row
//! its committed region owns, a pane's content cells sit inside the rect
//! [`find_pane_content_rect`] gives for that pane, a border cell carries a box
//! glyph, a shown tiled handle cell carries `⠿` and the title cells after it
//! hit the top border, a pane button cell carries its mark, a stack header
//! carries the header background, every notification center and toast control
//! carries its label, and every unclassified cell carries the letterbox
//! backdrop.

use koshi_core::ids::FloatingPaneId;
use koshi_test_support::fixtures::build_floating_pane_id;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::time::SystemTime;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect as RatatuiRect;
use ratatui::style::Color;

use koshi_config::types::ToastPosition;
use koshi_core::client::ClientOrigin;
use koshi_core::geometry::{Direction, Point, Rect, Size};
use koshi_core::ids::{ClientId, PaneId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::mouse::MouseTracking;
use koshi_core::notification::{
    NotificationEntry, NotificationEpoch, NotificationId, NotificationQueueOwner,
    NotificationSeverity, NotificationSource, NotificationSubject,
};
use koshi_layout::mode::LayoutMode;
use koshi_layout::regions::SolvedRegions;
use koshi_layout::solver::{solve_layout_with_sizing, PaneSizing, StackHeader};
use koshi_layout::tree::LayoutNode;
use koshi_renderer::keybinding_hint_popup::{
    find_keybinding_hint_popup_layout, KeybindingHintPopupContent, KeybindingHintPopupRow,
};
use koshi_renderer::notification::{
    find_drawn_notification_center_layout, find_notification_card_at, NotificationCenterEntries,
    NotificationCenterEntry, NotificationToastContent, NotificationToastView, NotificationView,
    QuestionKind, ToastControl, ToastTextRowCache,
};
use koshi_renderer::pane_buttons::{find_pane_button, PaneButton};
use koshi_renderer::prompt_card::{find_prompt_card_layout, PromptCard, PromptCardKind};
use koshi_renderer::snapshot::{
    ClientSnapshot, CommittedRegions, CursorSnapshot, DrawnNotifications, FloatingPane,
    FloatingPaneMoveDraft, FloatingPaneSlot, FloatingPaneTray, GridView, KeybindingHintPopup,
    KeymapHints, LayoutAreaSnapshot, MouseFrame, NotificationButton, NotificationCenter,
    NotificationToast, PaneSlot, PaneSnapshot, PeerSnapshot, PlacementHandleHover, RenderSnapshot,
    ScrollbackMetadata, SessionSnapshot, TabMetadata, TabSnapshot, ViewerChrome,
};
use koshi_renderer::theme::Theme;
use koshi_renderer::{
    build_frame_geometry, find_pane_content_rect, get_cursor_position, render_frame,
    resolve_hit_region, solve_painted_client_chip_groups, DrawnRows, HitRegion, ImageRenderMode,
};
use koshi_terminal::grid::state::{Cell, Grid};
use koshi_terminal::style::Style as CellStyle;
use koshi_test_support::fixtures::build_cell_rect;

/// The client viewport every frame here is painted and hit-tested in.
const TEST_VIEWPORT_SIZE: Size = Size {
    column_count: 60,
    row_count: 14,
};

/// The size the tiled layout is solved for. Smaller than [`TEST_VIEWPORT_SIZE`] on both
/// axes, so the frame carries a letterbox margin on all four sides.
const EFFECTIVE_LAYOUT_SIZE: Size = Size {
    column_count: 50,
    row_count: 10,
};

/// The names of the three tabs every frame here carries, the first active.
const TAB_NAMES: [&str; 3] = ["a", "b", "c"];

/// The glyphs a tiled pane's border ring is drawn with.
const BORDER_GLYPHS: [&str; 6] = ["╭", "╮", "╰", "╯", "─", "│"];

/// A visible pane slot whose content area is `outer_rect` inset by its one-cell
/// border.
fn build_pane_slot(pane_id: PaneId, outer_rect: Rect) -> PaneSlot {
    PaneSlot {
        pane_id,
        outer_rect,
        content_rect: Some(outer_rect.compute_inner_with_border()),
        is_visible: true,
        is_suppressed: false,
    }
}

/// The slot of a floating pane at `outer_rect`, unpinned, that holds
/// `pane_id` alone: its tree solved by the tiled solver over the rows below
/// the strip, with the default pane sizing. A `24x8` outer rect gives one pane
/// box `(0, 0)` `24x7` with content `(1, 1)` `22x5`.
fn build_one_pane_floating_pane_slot(pane_id: PaneId, outer_rect: Rect) -> FloatingPaneSlot {
    let layout_size = Size {
        column_count: outer_rect.size.column_count,
        row_count: outer_rect.size.row_count - 1,
    };
    let layout_solve = solve_layout_with_sizing(
        &LayoutNode::Pane(pane_id),
        Rect::from_size_at_origin(layout_size),
        PaneSizing::default(),
    );
    FloatingPaneSlot {
        floating_pane_id: build_floating_pane_id(pane_id),
        pane_id,
        outer_rect,
        is_pinned: false,
        layout_area: LayoutAreaSnapshot::from_layout_solve(
            &layout_solve,
            layout_size,
            LayoutMode::Tiled,
            0,
        ),
    }
}

/// A pane whose every cell holds `fill_character`, sized `column_count x row_count`.
fn build_filled_grid(column_count: u16, row_count: u16, fill_character: char) -> GridView {
    let mut terminal_grid = Grid::build_blank(row_count, column_count, CellStyle::default());
    for row_index in 0..row_count {
        for column_index in 0..column_count {
            *terminal_grid
                .get_cell_mut(row_index, column_index)
                .expect("the cell is in the grid") =
                Cell::from_character(fill_character, 1, CellStyle::default());
        }
    }
    GridView::from_grid(&terminal_grid, 0)
}

/// One pane's content with the cursor at `(cursor_row_index, cursor_column_index)` of its content
/// area.
fn build_pane_snapshot(
    pane_id: PaneId,
    grid_view: Option<GridView>,
    cursor_row_index: u16,
    cursor_column_index: u16,
) -> PaneSnapshot {
    PaneSnapshot {
        pane_id,
        hyperlink_pane_number: None,
        hyperlinks: Vec::new(),
        pane_name: None,
        pane_folder: None,
        cursor_snapshot: CursorSnapshot {
            row_index: cursor_row_index,
            column_index: cursor_column_index,
            is_visible: true,
            is_blinking: false,
            shape: None,
        },
        terminal_grid_view: grid_view,
        image_placement_snapshots: Vec::new(),
        is_reverse_video: false,
        mouse_tracking: MouseTracking::Off,
        is_alternate_scroll_enabled: false,
        is_on_alternate_screen: false,
        view_top_row_index: 0,
        selection_spans: None,
        has_selection: false,
        scrollback_metadata: ScrollbackMetadata {
            retained_line_count: 0,
        },
        is_waiting: false,
        input_sequences: None,
    }
}

/// A frame with `pane_slots` laid out for `effective_layout_size`, `stack_headers` on top
/// of them, and three tabs.
fn build_render_snapshot(
    effective_layout_size: Size,
    pane_slots: Vec<PaneSlot>,
    pane_snapshots: Vec<PaneSnapshot>,
    stack_headers: Vec<StackHeader>,
    focused_pane_id: Option<PaneId>,
) -> RenderSnapshot {
    let tab_id = TabId::new();
    let tabs_metadata = TAB_NAMES
        .iter()
        .enumerate()
        .map(|(tab_index, tab_name)| TabMetadata {
            tab_id: TabId::new(),
            tab_name: (*tab_name).to_string(),
            tab_index,
            is_active: tab_index == 0,
            has_waiting_pane: false,
            pane_name: Some((*tab_name).to_string()),
            pane_folder: None,
        })
        .collect();
    RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: SessionId::new(),
            session_name: "work".to_string(),
            active_tab_snapshot: TabSnapshot {
                tab_id,
                tab_name: TAB_NAMES[0].to_string(),
                layout_area: LayoutAreaSnapshot {
                    solved_size: effective_layout_size,
                    pane_slots,
                    stack_headers,
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
                last_pane_placement: None,
            },
            tabs_metadata,
            floating_pane_slots: Vec::new(),
            floating_panes: Vec::new(),
            peers: Vec::new(),
            waiting_pane_count: 0,
        },
        pane_snapshots,
        client_snapshot: ClientSnapshot {
            client_id: ClientId::new(),
            color_index: 0,
            label: String::new(),
            viewport_size: TEST_VIEWPORT_SIZE,
            active_tab_id: tab_id,
            focused_pane_id,
            active_tab_focused_pane_id: focused_pane_id,
            // Locked: the row ends in the six cells of ` LOCK `.
            lock_mode: LockMode::Locked,
            last_settled_lock_command_id: None,
            last_applied_floating_pane_move_command_id: None,
            is_mouse_selection_enabled: false,
            typed_pane_id: None,
            last_applied_placement_command_id: None,
            input_pane_moved_by_others_count: 0,
            dropped_input_request_count: 0,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        },
        placement_preview: None,
    }
}

/// Two panes tiling [`EFFECTIVE_LAYOUT_SIZE`] side by side, a one-row stack header covering
/// the right pane's first content row, and the left pane filled with `a`.
///
/// Returns the frame, the left pane, the right pane, and the header's pane.
fn build_tiled_frame() -> (RenderSnapshot, PaneId, PaneId, PaneId) {
    let left_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let left_outer_rect = build_cell_rect(0, 0, 25, 10);
    let right_outer_rect = build_cell_rect(25, 0, 25, 10);
    let stack_header = StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(26, 1, 23, 1),
        member_index: 0,
        member_count: 2,
    };
    let render_snapshot = build_render_snapshot(
        EFFECTIVE_LAYOUT_SIZE,
        vec![
            build_pane_slot(left_pane_id, left_outer_rect),
            build_pane_slot(right_pane_id, right_outer_rect),
        ],
        vec![
            build_pane_snapshot(left_pane_id, Some(build_filled_grid(23, 8, 'a')), 3, 7),
            build_pane_snapshot(right_pane_id, None, 0, 0),
        ],
        vec![stack_header],
        Some(left_pane_id),
    );
    (
        render_snapshot,
        left_pane_id,
        right_pane_id,
        collapsed_pane_id,
    )
}

/// A `viewport_size` viewport as a ratatui area at the origin.
fn build_viewport_area(viewport_size: Size) -> RatatuiRect {
    RatatuiRect::new(0, 0, viewport_size.column_count, viewport_size.row_count)
}

/// Paint `render_snapshot` with `committed_regions` and `viewer_chrome` into a
/// fresh viewport-sized buffer, with no notification.
fn paint_render_snapshot(
    render_snapshot: &RenderSnapshot,
    committed_regions: &CommittedRegions,
    viewer_chrome: ViewerChrome,
) -> Buffer {
    paint_render_snapshot_with_notifications(
        render_snapshot,
        committed_regions,
        viewer_chrome,
        NotificationView {
            center_entries: &NotificationCenterEntries::default(),
            dropped_entry_count: 0,
            shown_toast: None,
        },
    )
}

/// Paint `render_snapshot` with `committed_regions`, `viewer_chrome` and
/// `notification_view` into a fresh buffer the size of `render_snapshot`'s
/// viewport.
fn paint_render_snapshot_with_notifications(
    render_snapshot: &RenderSnapshot,
    committed_regions: &CommittedRegions,
    viewer_chrome: ViewerChrome,
    notification_view: NotificationView<'_>,
) -> Buffer {
    let viewport_area = build_viewport_area(render_snapshot.client_snapshot.viewport_size);
    let mut screen_buffer = Buffer::empty(viewport_area);
    render_frame(
        &build_frame_geometry(
            render_snapshot,
            committed_regions,
            &viewer_chrome,
            viewport_area,
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        notification_view,
        None,
        DrawnRows::Every,
        &mut screen_buffer,
    );
    screen_buffer
}

/// The text painted on row `row_index` across the half-open column span
/// `[starting_column, ending_column)`.
fn get_row_text(
    screen_buffer: &Buffer,
    row_index: u16,
    starting_column: u16,
    ending_column: u16,
) -> String {
    (starting_column..ending_column)
        .map(|column_index| screen_buffer[(column_index, row_index)].symbol())
        .collect()
}

#[test]
fn every_cell_classifies_as_what_was_painted() {
    let (render_snapshot, left_pane_id, right_pane_id, collapsed_pane_id) = build_tiled_frame();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let screen_buffer = paint_render_snapshot(
        &render_snapshot,
        &committed_regions,
        ViewerChrome::default(),
    );
    let theme = Theme::default();
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        ViewerChrome::default(),
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    let statusline_row_index = TEST_VIEWPORT_SIZE.row_count - 1;
    let mut content_cell_count = 0_u32;
    let mut border_cell_count = 0_u32;
    let mut header_cell_count = 0_u32;
    let mut letterbox_cell_count = 0_u32;
    let mut floating_pane_tray_button_cell_count = 0_u32;
    let mut notification_button_cell_count = 0_u32;
    let mut keybinding_hint_popup_button_cell_count = 0_u32;

    for row_index in 0..TEST_VIEWPORT_SIZE.row_count {
        for column_index in 0..TEST_VIEWPORT_SIZE.column_count {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let painted_cell = &screen_buffer[(column_index, row_index)];
            match resolve_hit_region(frame_layout.clone(), screen_point) {
                HitRegion::Tabline
                | HitRegion::Tab { .. }
                | HitRegion::TablineScrollLeft
                | HitRegion::TablineScrollRight => {
                    assert_eq!(
                        row_index, 0,
                        "tabline classified off the tabline row at ({column_index}, {row_index})"
                    );
                }
                HitRegion::SessionListButton => {
                    assert_eq!(
                        row_index, 0,
                        "session name classified off the tabline row at ({column_index}, {row_index})"
                    );
                }
                HitRegion::SessionListClose
                | HitRegion::SessionListRow { .. }
                | HitRegion::SessionList => {
                    panic!("a closed session list was hit at ({column_index}, {row_index})")
                }
                HitRegion::Statusline => {
                    assert_eq!(
                        row_index, statusline_row_index,
                        "statusline classified off its row at ({column_index}, {row_index})"
                    );
                    assert_eq!(
                        painted_cell.bg,
                        Color::from(theme.bar_background_color),
                        "statusline cell ({column_index}, {row_index}) is not the bar background"
                    );
                }
                HitRegion::PaneContent { pane_id } => {
                    let content_rect = find_pane_content_rect(frame_layout.clone(), pane_id)
                        .unwrap_or_else(|| panic!("pane {pane_id:?} has no content rect"));
                    assert!(
                        content_rect.is_point_inside(screen_point),
                        "content hit at ({column_index}, {row_index}) is outside {content_rect:?}"
                    );
                    if pane_id == left_pane_id {
                        assert_eq!(
                            painted_cell.symbol(),
                            "a",
                            "left pane content cell ({column_index}, {row_index}) was not painted"
                        );
                    } else {
                        assert_eq!(
                            pane_id, right_pane_id,
                            "unexpected pane hit at ({column_index}, {row_index})"
                        );
                    }
                    content_cell_count += 1;
                }
                HitRegion::PaneBorder { pane_id, .. } => {
                    let content_rect = find_pane_content_rect(frame_layout.clone(), pane_id)
                        .unwrap_or_else(|| panic!("pane {pane_id:?} has no content rect"));
                    assert!(
                        !content_rect.is_point_inside(screen_point),
                        "border hit at ({column_index}, {row_index}) is inside {content_rect:?}"
                    );
                    assert!(
                        BORDER_GLYPHS.contains(&painted_cell.symbol()),
                        "border hit at ({column_index}, {row_index}) painted {:?}",
                        painted_cell.symbol()
                    );
                    border_cell_count += 1;
                }
                HitRegion::PlacementHandle { pane_id } => {
                    let content_rect = find_pane_content_rect(frame_layout.clone(), pane_id)
                        .unwrap_or_else(|| panic!("pane {pane_id:?} has no content rect"));
                    assert!(
                        !content_rect.is_point_inside(screen_point),
                        "placement handle hit at ({column_index}, {row_index}) is inside {content_rect:?}"
                    );
                    assert_eq!(
                        painted_cell.symbol(),
                        "⠿",
                        "placement handle cell ({column_index}, {row_index}) was not painted"
                    );
                    border_cell_count += 1;
                }
                HitRegion::FloatingPaneTrayButton => {
                    assert_eq!(row_index, 0);
                    assert!(
                        [" ", "⧉"].contains(&painted_cell.symbol()),
                        "tray button cell ({column_index}, {row_index}) was not painted"
                    );
                    floating_pane_tray_button_cell_count += 1;
                }
                HitRegion::NotificationButton => {
                    assert_eq!(row_index, 0);
                    assert!(
                        [" ", "●"].contains(&painted_cell.symbol()),
                        "notification button cell ({column_index}, {row_index}) was not painted"
                    );
                    notification_button_cell_count += 1;
                }
                HitRegion::KeybindingHintPopupButton => {
                    assert_eq!(row_index, statusline_row_index);
                    let button_text_index =
                        usize::from(column_index - (TEST_VIEWPORT_SIZE.column_count - 3));
                    assert_eq!(
                        painted_cell.symbol(),
                        &"[?]"[button_text_index..=button_text_index],
                        "keybinding hint popup button cell ({column_index}, {row_index}) was not painted"
                    );
                    keybinding_hint_popup_button_cell_count += 1;
                }
                HitRegion::PaneTitlebar { .. }
                | HitRegion::PanePinToggle { .. }
                | HitRegion::PaneMinimizeButton { .. }
                | HitRegion::PaneCloseButton { .. }
                | HitRegion::FloatingPaneTrayTile { .. }
                | HitRegion::FloatingPaneTrayToggleMinimizeAll
                | HitRegion::FloatingPaneTrayClose
                | HitRegion::FloatingPaneTray => {
                    panic!(
                        "floating pane region at ({column_index}, {row_index}) in a frame with no floating pane"
                    );
                }
                HitRegion::NotificationCenterClose
                | HitRegion::NotificationCenterClearAll
                | HitRegion::NotificationCenterUndoClear
                | HitRegion::NotificationCenterBody
                | HitRegion::NotificationCenter
                | HitRegion::NotificationToastClose
                | HitRegion::NotificationToastFocusPane
                | HitRegion::NotificationToastQuestionAnswer { .. }
                | HitRegion::NotificationToast => {
                    panic!(
                        "notification region at ({column_index}, {row_index}) in a frame with no notification"
                    );
                }
                HitRegion::KeybindingHintPopupClose | HitRegion::KeybindingHintPopup => {
                    panic!(
                        "keybinding hint popup region at ({column_index}, {row_index}) in a frame with no open popup"
                    );
                }
                HitRegion::PromptCardButton { .. } | HitRegion::PromptCard => {
                    panic!(
                        "prompt card region at ({column_index}, {row_index}) in a frame with no card"
                    );
                }
                HitRegion::StackHeader { pane_id } => {
                    assert_eq!(pane_id, collapsed_pane_id);
                    assert_eq!(
                        painted_cell.bg, theme.stack_header_background_color,
                        "stack header cell ({column_index}, {row_index}) is not the header background"
                    );
                    header_cell_count += 1;
                }
                HitRegion::None => {
                    assert_eq!(
                        painted_cell.bg, theme.letterbox_color,
                        "unclassified cell ({column_index}, {row_index}) is not letterbox margin"
                    );
                    letterbox_cell_count += 1;
                }
            }
        }
    }

    // Both panes' content minus the row the stack header takes.
    assert_eq!(content_cell_count, 2 * 23 * 8 - 23);
    assert_eq!(border_cell_count, 2 * (25 * 10 - 23 * 8));
    assert_eq!(header_cell_count, 23);
    // ` ⧉ ` and ` ● ` show with no floating pane and no notification.
    assert_eq!(floating_pane_tray_button_cell_count, 3);
    assert_eq!(notification_button_cell_count, 3);
    assert_eq!(keybinding_hint_popup_button_cell_count, 3);
    // The 60x14 viewport less the two chrome rows and the centered 50x10 layout.
    assert_eq!(
        letterbox_cell_count,
        u32::from(
            TEST_VIEWPORT_SIZE.column_count * 12
                - EFFECTIVE_LAYOUT_SIZE.column_count * EFFECTIVE_LAYOUT_SIZE.row_count
        )
    );
}

#[test]
fn every_open_keybinding_hint_popup_cell_classifies_as_what_was_painted() {
    let (render_snapshot, ..) = build_tiled_frame();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let popup_content = KeybindingHintPopupContent {
        rows: vec![KeybindingHintPopupRow::Binding {
            key_text: "Alt+/".to_owned(),
            action_label: "Toggle Keybinding Hint Popup".to_owned(),
            is_prefix_key: false,
        }],
        prefix_section_starts: Vec::new(),
        key_column_count: 5,
        content_column_count: 35,
    };
    let viewer_chrome = ViewerChrome {
        keybinding_hint_popup: Some(KeybindingHintPopup {
            first_shown_row_index: 0,
            content_size: popup_content.get_content_size(),
        }),
        ..ViewerChrome::default()
    };
    let viewport_area = build_viewport_area(TEST_VIEWPORT_SIZE);
    let mut screen_buffer = Buffer::empty(viewport_area);
    render_frame(
        &build_frame_geometry(
            &render_snapshot,
            &committed_regions,
            &viewer_chrome,
            viewport_area,
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        NotificationView {
            center_entries: &NotificationCenterEntries::default(),
            dropped_entry_count: 0,
            shown_toast: None,
        },
        Some(&popup_content),
        DrawnRows::Every,
        &mut screen_buffer,
    );
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();
    let popup_layout =
        find_keybinding_hint_popup_layout(TEST_VIEWPORT_SIZE, popup_content.get_content_size())
            .expect("the test viewport fits the popup");
    let close_button_rect = popup_layout
        .close_button_rect
        .expect("the popup's top border has room for its close button");

    let mut popup_cell_count = 0_u32;
    for row_index in 0..TEST_VIEWPORT_SIZE.row_count {
        for column_index in 0..TEST_VIEWPORT_SIZE.column_count {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let hit_region = resolve_hit_region(frame_layout.clone(), screen_point);
            if close_button_rect.is_point_inside(screen_point) {
                assert_eq!(hit_region, HitRegion::KeybindingHintPopupClose);
                assert_eq!(screen_buffer[(column_index, row_index)].symbol(), "✕");
            } else if popup_layout.popup_rect.is_point_inside(screen_point) {
                assert_eq!(
                    hit_region,
                    HitRegion::KeybindingHintPopup,
                    "({column_index}, {row_index})"
                );
                popup_cell_count += 1;
            } else {
                assert!(
                    !matches!(
                        hit_region,
                        HitRegion::KeybindingHintPopup | HitRegion::KeybindingHintPopupClose
                    ),
                    "popup region outside the popup at ({column_index}, {row_index})"
                );
            }
        }
    }
    // The 39x3 popup that fits the content's 35 columns and one row at
    // `(10, 5)` on a 60x14 viewport, less its close button.
    assert_eq!(popup_cell_count, 39 * 3 - 1);
    assert_eq!(
        get_row_text(&screen_buffer, 6, 12, 17),
        "Alt+/",
        "the popup's first body row"
    );
}

#[test]
fn every_prompt_card_cell_classifies_as_what_was_painted() {
    let (render_snapshot, ..) = build_tiled_frame();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let card_text = "Upload a.png?";
    let prompt_card = PromptCard {
        card_kind: PromptCardKind::FileUploadQuestion,
        card_text: card_text.into(),
        hovered_button: None,
    };
    let viewer_chrome = ViewerChrome {
        prompt_card: Some(prompt_card.clone()),
        ..ViewerChrome::default()
    };
    let viewport_area = build_viewport_area(TEST_VIEWPORT_SIZE);
    let mut screen_buffer = Buffer::empty(viewport_area);
    render_frame(
        &build_frame_geometry(
            &render_snapshot,
            &committed_regions,
            &viewer_chrome,
            viewport_area,
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        NotificationView {
            center_entries: &NotificationCenterEntries::default(),
            dropped_entry_count: 0,
            shown_toast: None,
        },
        None,
        DrawnRows::Every,
        &mut screen_buffer,
    );
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();
    // The pane area of the 60x14 viewport: every row between the tabline and
    // the statusline.
    let card_layout = find_prompt_card_layout(
        &prompt_card,
        RatatuiRect::new(0, 1, TEST_VIEWPORT_SIZE.column_count, 12),
    )
    .expect("the test viewport fits the card");

    let mut card_cell_count = 0_u32;
    let mut button_cell_count = 0_u32;
    for row_index in 0..TEST_VIEWPORT_SIZE.row_count {
        for column_index in 0..TEST_VIEWPORT_SIZE.column_count {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let hit_region = resolve_hit_region(frame_layout.clone(), screen_point);
            if let Some((card_button, button_rect)) = card_layout
                .button_rects
                .iter()
                .find(|(_, button_rect)| button_rect.is_point_inside(screen_point))
            {
                assert_eq!(
                    hit_region,
                    HitRegion::PromptCardButton {
                        card_button: *card_button
                    }
                );
                let button_text_index = usize::from(column_index - button_rect.origin.column);
                assert_eq!(
                    screen_buffer[(column_index, row_index)].symbol(),
                    &card_button.get_button_text()[button_text_index..=button_text_index],
                    "({column_index}, {row_index})"
                );
                button_cell_count += 1;
            } else if card_layout.card_rect.is_point_inside(screen_point) {
                assert_eq!(
                    hit_region,
                    HitRegion::PromptCard,
                    "({column_index}, {row_index})"
                );
                card_cell_count += 1;
            } else {
                assert!(
                    !matches!(
                        hit_region,
                        HitRegion::PromptCard | HitRegion::PromptCardButton { .. }
                    ),
                    "card region outside the card at ({column_index}, {row_index})"
                );
            }
        }
    }
    // A 45x3 card at (7, 10): 13 columns of text, `[Upload]` and
    // `[Paste the text]` with 2 blank columns before each.
    assert_eq!(card_layout.card_rect.origin, Point { column: 7, row: 10 });
    assert_eq!(button_cell_count, 8 + 16);
    assert_eq!(card_cell_count, 45 * 3 - 8 - 16);
    assert_eq!(get_row_text(&screen_buffer, 11, 9, 22), card_text);
}

#[test]
fn a_shown_tiled_handle_paints_and_hits_the_three_cells_before_the_title() {
    let (mut render_snapshot, left_pane_id, ..) = build_tiled_frame();
    render_snapshot.pane_snapshots[0].pane_name = Some("user@host".to_string());
    let viewer_chrome = ViewerChrome {
        placement_handle_hover: Some(PlacementHandleHover::TiledTopBorder {
            pane_id: left_pane_id,
        }),
        ..ViewerChrome::default()
    };
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let screen_buffer =
        paint_render_snapshot(&render_snapshot, &committed_regions, viewer_chrome.clone());
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();
    // The left pane's 25x10 box starts at screen (5, 2).
    assert_eq!(
        find_pane_content_rect(frame_layout.clone(), left_pane_id),
        Some(build_cell_rect(6, 3, 23, 8))
    );

    let top_row_hit_regions: Vec<HitRegion> = (5..30)
        .map(|column_index| {
            resolve_hit_region(
                frame_layout.clone(),
                Point {
                    column: column_index,
                    row: 2,
                },
            )
        })
        .collect();

    assert_eq!(
        get_row_text(&screen_buffer, 2, 5, 30),
        "╭⠿⠿⠿ user@ho… │ ─ ⧉ □ ✕ ╮"
    );
    let mut expected_hit_regions = vec![HitRegion::PaneBorder {
        pane_id: left_pane_id,
        side: Direction::Left,
        corner_horizontal_side: Some(Direction::Up),
    }];
    expected_hit_regions.extend(
        [HitRegion::PlacementHandle {
            pane_id: left_pane_id,
        }; 3],
    );
    expected_hit_regions.extend(
        [HitRegion::PaneBorder {
            pane_id: left_pane_id,
            side: Direction::Up,
            corner_horizontal_side: None,
        }; 20],
    );
    expected_hit_regions.push(HitRegion::PaneBorder {
        pane_id: left_pane_id,
        side: Direction::Right,
        corner_horizontal_side: Some(Direction::Up),
    });
    assert_eq!(top_row_hit_regions, expected_hit_regions);
}

#[test]
fn every_floating_pane_cell_classifies_as_what_was_painted() {
    let (mut render_snapshot, left_pane_id, ..) = build_tiled_frame();
    let floating_slot_pane_id = PaneId::new();
    // Pane-area (1, 0) is screen (1, 1): the float covers letterbox margin
    // cells and the left tiled pane.
    let floating_outer_rect = build_cell_rect(1, 0, 24, 8);
    render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            floating_slot_pane_id,
            floating_outer_rect,
        ));
    let mut floating_pane_snapshot = build_pane_snapshot(
        floating_slot_pane_id,
        Some(build_filled_grid(22, 5, 'f')),
        0,
        0,
    );
    floating_pane_snapshot.pane_name = Some("htop".to_string());
    render_snapshot.pane_snapshots.push(floating_pane_snapshot);
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let screen_buffer = paint_render_snapshot(
        &render_snapshot,
        &committed_regions,
        ViewerChrome::default(),
    );
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        ViewerChrome::default(),
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();
    let floating_content_rect = find_pane_content_rect(frame_layout.clone(), floating_slot_pane_id)
        .unwrap_or_else(|| panic!("the floating pane has no content rect"));
    assert_eq!(floating_content_rect, build_cell_rect(2, 3, 22, 5));

    let mut region_cell_counts = [0_u32; 7];
    for row_index in 1..9 {
        for column_index in 1..25 {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let painted_symbol = screen_buffer[(column_index, row_index)].symbol();
            let (region_index, pane_id, painted_symbols): (usize, PaneId, &[&str]) =
                match resolve_hit_region(frame_layout.clone(), screen_point) {
                    HitRegion::PaneContent { pane_id } => {
                        assert!(
                            floating_content_rect.is_point_inside(screen_point),
                            "content hit at ({column_index}, {row_index}) is outside {floating_content_rect:?}"
                        );
                        (0, pane_id, &["f"])
                    }
                    HitRegion::PaneBorder {
                        pane_id,
                        side: Direction::Up,
                        ..
                    } => (1, pane_id, &["╭", "╮", "─", " ", "h", "t", "o", "p"]),
                    HitRegion::PaneBorder { pane_id, .. } => (1, pane_id, &BORDER_GLYPHS),
                    HitRegion::PlacementHandle { pane_id } => (2, pane_id, &["⣿"]),
                    HitRegion::PaneTitlebar { pane_id } => (3, pane_id, &[" "]),
                    HitRegion::PanePinToggle { pane_id } => (4, pane_id, &["[", " ", "]"]),
                    HitRegion::PaneMinimizeButton { pane_id } => (5, pane_id, &["–"]),
                    HitRegion::PaneCloseButton { pane_id } => (6, pane_id, &["✕"]),
                    unexpected_region => {
                        panic!(
                            "({column_index}, {row_index}) inside the float hit {unexpected_region:?}"
                        )
                    }
                };
            assert_eq!(
                pane_id, floating_slot_pane_id,
                "({column_index}, {row_index}) inside the float hit another pane"
            );
            assert!(
                painted_symbols.contains(&painted_symbol),
                "({column_index}, {row_index}) painted {painted_symbol:?} for region {region_index}"
            );
            region_cell_counts[region_index] += 1;
        }
    }

    // Content 22x5; ring 2x24 + 2x5 with the label ` htop ` on the top
    // border; handle 2; strip cells with no control 16; pin 4; minimize 1;
    // close 1. 24x8 = 192 cells.
    assert_eq!(region_cell_counts, [110, 58, 2, 16, 4, 1, 1]);
    // The cell right of the float is the left tiled pane again.
    assert_eq!(
        resolve_hit_region(frame_layout, Point { column: 25, row: 5 }),
        HitRegion::PaneContent {
            pane_id: left_pane_id
        }
    );
}

#[test]
fn every_open_tray_cell_classifies_as_what_was_painted() {
    let (mut render_snapshot, ..) = build_tiled_frame();
    let htop_pane_id = PaneId::new();
    // Pane-area (1, 0) is screen (1, 1): the float lies under the tray's left
    // part.
    render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            htop_pane_id,
            build_cell_rect(1, 0, 24, 8),
        ));
    let mut htop_pane_snapshot =
        build_pane_snapshot(htop_pane_id, Some(build_filled_grid(22, 5, 'f')), 0, 0);
    htop_pane_snapshot.pane_name = Some("htop".to_string());
    render_snapshot.pane_snapshots.push(htop_pane_snapshot);
    render_snapshot.session_snapshot.floating_panes = vec![
        FloatingPane::Shown {
            floating_pane_id: build_floating_pane_id(htop_pane_id),
            pane_id: htop_pane_id,
        },
        FloatingPane::Minimized {
            floating_pane_id: FloatingPaneId::new(),
            pane_id: PaneId::new(),
            pane_name: Some("logs".to_string()),
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        },
    ];
    let viewer_chrome = ViewerChrome {
        active_input_mode: Some(LockMode::FloatingPaneTray),
        floating_pane_tray: Some(FloatingPaneTray {
            selected_tile_index: 0,
            hovered_tile_index: None,
        }),
        ..ViewerChrome::default()
    };
    // A 15-row viewport leaves a 13-row pane area: the height of a tray of
    // three rows of slots.
    let tray_viewport_size = Size {
        column_count: TEST_VIEWPORT_SIZE.column_count,
        row_count: 15,
    };
    render_snapshot.client_snapshot.viewport_size = tray_viewport_size;
    let committed_regions = CommittedRegions::build_core(tray_viewport_size, 0);
    let screen_buffer =
        paint_render_snapshot(&render_snapshot, &committed_regions, viewer_chrome.clone());
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    // ` TRAY ` takes columns 54 to 59 and the button 51 to 53. Four slots per
    // row fit the 54 columns left of the tray's right border: the tray is
    // 47x11 at (7, 1), slot 0 at (9, 2) and slot 1 at (20, 2).
    assert_eq!(get_row_text(&screen_buffer, 0, 51, 54), " ⧉ ");
    for column_index in 51..54 {
        assert_eq!(
            resolve_hit_region(
                frame_layout.clone(),
                Point {
                    column: column_index,
                    row: 0
                }
            ),
            HitRegion::FloatingPaneTrayButton
        );
    }
    // The tray paints, row by row from (7, 1): the top border with the
    // selected tile's title, the label at columns 37 to 48 and the close
    // button at column 51, three rows of four slots, and the bottom border.
    let empty_slot_rows = ["╭────────╮", "│        │", "╰────────╯"];
    let expected_tray_rows = vec![
        format!(
            "╭ Floating panes · htop {} minimize all  ✕ ╮",
            "─".repeat(5)
        ),
        format!("│ ╭ 1 ─────╮ ╭ 2 ─────╮ {0} {0} │", empty_slot_rows[0]),
        format!(
            "│ │▌htop   │ │ logs   │ │ + new  │ {0} │",
            empty_slot_rows[1]
        ),
        format!("│ ╰────────╯ ╰────────╯ {0} {0} │", empty_slot_rows[2]),
        format!("│ {0} {0} {0} {0} │", empty_slot_rows[0]),
        format!("│ {0} {0} {0} {0} │", empty_slot_rows[1]),
        format!("│ {0} {0} {0} {0} │", empty_slot_rows[2]),
        format!("│ {0} {0} {0} {0} │", empty_slot_rows[0]),
        format!("│ {0} {0} {0} {0} │", empty_slot_rows[1]),
        format!("│ {0} {0} {0} {0} │", empty_slot_rows[2]),
        format!("╰{}╯", "─".repeat(45)),
    ];
    let painted_tray_rows: Vec<String> = (1..12)
        .map(|row_index| get_row_text(&screen_buffer, row_index, 7, 54))
        .collect();
    assert_eq!(painted_tray_rows, expected_tray_rows);

    // Every cell of the tray hits the region painted there: tile 0's box at
    // (9, 2) 10x3, tile 1's box at (20, 2) 10x3, the `+ new` tile's box at
    // (31, 2) 10x3, the label's 12 cells and the close button on row 1, and
    // the tray for every other cell, the empty slots included.
    let tile_rects = [
        build_cell_rect(9, 2, 10, 3),
        build_cell_rect(20, 2, 10, 3),
        build_cell_rect(31, 2, 10, 3),
    ];
    let label_rect = build_cell_rect(37, 1, 12, 1);
    let close_button_point = Point { column: 51, row: 1 };
    for row_index in 1..12 {
        for column_index in 7..54 {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let expected_hit_region = if tile_rects[0].is_point_inside(screen_point) {
                HitRegion::FloatingPaneTrayTile { tile_index: 0 }
            } else if tile_rects[1].is_point_inside(screen_point) {
                HitRegion::FloatingPaneTrayTile { tile_index: 1 }
            } else if tile_rects[2].is_point_inside(screen_point) {
                HitRegion::FloatingPaneTrayTile { tile_index: 2 }
            } else if label_rect.is_point_inside(screen_point) {
                HitRegion::FloatingPaneTrayToggleMinimizeAll
            } else if screen_point == close_button_point {
                HitRegion::FloatingPaneTrayClose
            } else {
                HitRegion::FloatingPaneTray
            };
            assert_eq!(
                resolve_hit_region(frame_layout.clone(), screen_point),
                expected_hit_region,
                "({column_index}, {row_index})"
            );
        }
    }
}

#[test]
fn every_notification_center_toast_and_button_cell_classifies_as_what_was_painted() {
    let (render_snapshot, ..) = build_tiled_frame();
    let notification_entries = VecDeque::from([NotificationEntry {
        notification_id: NotificationId {
            owner: NotificationQueueOwner::Session(SessionId::new()),
            epoch: NotificationEpoch::new(),
            sequence: 0,
        },
        source: NotificationSource::Core,
        severity: NotificationSeverity::Error,
        text: "pane exited".to_string(),
        created_at: SystemTime::UNIX_EPOCH,
        repeat_count: 1,
        subject: None,
    }]);
    let viewer_chrome = ViewerChrome {
        active_input_mode: Some(LockMode::NotificationCenter),
        notification_center: Some(NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: None,
            has_clearable_entries: true,
            has_cleared_entries: false,
            hidden_per_mille: 0,
        }),
        notification_button: NotificationButton {
            unread_entry_count: 3,
        },
        notification_toast: Some(NotificationToast {
            toast_control: Some(ToastControl::FocusPane),
            toast_position: ToastPosition::BottomLeft,
            text_row_count: 1,
            has_more_text_rows: false,
            hidden_per_mille: 0,
        }),
        ..ViewerChrome::default()
    };
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let mut center_entries = NotificationCenterEntries::default();
    for notification_entry in &notification_entries {
        center_entries.add_newest_center_entry(NotificationCenterEntry::from_notification_entry(
            notification_entry.clone(),
        ));
    }
    let screen_buffer = paint_render_snapshot_with_notifications(
        &render_snapshot,
        &committed_regions,
        viewer_chrome.clone(),
        NotificationView {
            center_entries: &center_entries,
            dropped_entry_count: 0,
            shown_toast: Some(NotificationToastView {
                toast_content: NotificationToastContent::Entry(&notification_entries[0]),
                toast_text_row_cache: &ToastTextRowCache::default(),
            }),
        },
    );
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    // The mode tag ` NOTIFICATIONS ` takes columns 45 to 59, the tray button
    // ` ⧉ ` the 3 columns before it, and the notification button ` ●3 ` the 4
    // columns before that.
    assert_eq!(get_row_text(&screen_buffer, 0, 45, 60), " NOTIFICATIONS ");
    assert_eq!(get_row_text(&screen_buffer, 0, 42, 45), " ⧉ ");
    assert_eq!(get_row_text(&screen_buffer, 0, 38, 42), " ●3 ");
    for column_index in 38..42 {
        assert_eq!(
            resolve_hit_region(
                frame_layout.clone(),
                Point {
                    column: column_index,
                    row: 0
                }
            ),
            HitRegion::NotificationButton
        );
    }

    // The center is 24x12 at (36, 1): its close button at (57, 1), its body
    // at (37, 2) 22x9 with the entry's card on rows 2 to 5, and `Clear all`
    // at columns 43 to 51 of row 11.
    let expected_center_rows = vec![
        format!("╭ Notifications {} ✕ ╮", "─".repeat(4)),
        format!("│╭{} ✕ ─╮│", "─".repeat(16)),
        format!("││ [Koshi] Error{}││", " ".repeat(6)),
        format!("││ pane exited{}││", " ".repeat(8)),
        format!("│╰{}╯│", "─".repeat(20)),
        format!("│{}│", " ".repeat(22)),
        format!("│{}│", " ".repeat(22)),
        format!("│{}│", " ".repeat(22)),
        format!("│{}│", " ".repeat(22)),
        format!("│{}│", " ".repeat(22)),
        "│      Clear all       │".to_string(),
        format!("╰{}╯", "─".repeat(22)),
    ];
    let painted_center_rows: Vec<String> = (1..13)
        .map(|row_index| get_row_text(&screen_buffer, row_index, 36, 60))
        .collect();
    assert_eq!(painted_center_rows, expected_center_rows);
    let center_close_point = Point { column: 57, row: 1 };
    let center_body_rect = build_cell_rect(37, 2, 22, 9);
    let center_clear_all_rect = build_cell_rect(43, 11, 9, 1);
    for row_index in 1..13 {
        for column_index in 36..60 {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let expected_hit_region = if screen_point == center_close_point {
                HitRegion::NotificationCenterClose
            } else if center_clear_all_rect.is_point_inside(screen_point) {
                HitRegion::NotificationCenterClearAll
            } else if center_body_rect.is_point_inside(screen_point) {
                HitRegion::NotificationCenterBody
            } else {
                HitRegion::NotificationCenter
            };
            assert_eq!(
                resolve_hit_region(frame_layout.clone(), screen_point),
                expected_hit_region,
                "({column_index}, {row_index})"
            );
        }
    }

    // The toast is 24x3 at (0, 10): its focus control at columns 17 to 19 of
    // row 10, and its close control at columns 20 to 22. Every other toast
    // cell hits the toast.
    let expected_toast_rows = vec![
        "╭ [Koshi] Error ─ ↗  ✕ ╮".to_owned(),
        format!("│ pane exited{}│", " ".repeat(10)),
        format!("╰{}╯", "─".repeat(22)),
    ];
    let painted_toast_rows: Vec<String> = (10..13)
        .map(|row_index| get_row_text(&screen_buffer, row_index, 0, 24))
        .collect();
    assert_eq!(painted_toast_rows, expected_toast_rows);
    let toast_focus_pane_rect = build_cell_rect(17, 10, 3, 1);
    let toast_close_rect = build_cell_rect(20, 10, 3, 1);
    for row_index in 10..13 {
        for column_index in 0..24 {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            let hit_region = resolve_hit_region(frame_layout.clone(), screen_point);
            if toast_close_rect.is_point_inside(screen_point) {
                assert_eq!(
                    hit_region,
                    HitRegion::NotificationToastClose,
                    "({column_index}, {row_index})"
                );
            } else if toast_focus_pane_rect.is_point_inside(screen_point) {
                assert_eq!(
                    hit_region,
                    HitRegion::NotificationToastFocusPane,
                    "({column_index}, {row_index})"
                );
            } else {
                assert_eq!(
                    hit_region,
                    HitRegion::NotificationToast,
                    "({column_index}, {row_index})"
                );
            }
        }
    }
}

#[test]
fn a_move_draft_past_the_pane_area_paints_and_hits_inside_the_pane_area() {
    let (mut render_snapshot, ..) = build_tiled_frame();
    let floating_slot_pane_id = PaneId::new();
    render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            floating_slot_pane_id,
            build_cell_rect(1, 0, 24, 8),
        ));
    render_snapshot.pane_snapshots.push(build_pane_snapshot(
        floating_slot_pane_id,
        Some(build_filled_grid(22, 5, 'f')),
        0,
        0,
    ));
    let viewer_chrome = ViewerChrome {
        floating_pane_move_draft: Some(FloatingPaneMoveDraft {
            floating_pane_id: build_floating_pane_id(floating_slot_pane_id),

            top_left_cell: Point { column: 50, row: 9 },
        }),
        ..ViewerChrome::default()
    };
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let screen_buffer =
        paint_render_snapshot(&render_snapshot, &committed_regions, viewer_chrome.clone());
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    // The 24x8 pane in the 60x12 pane area, which starts at screen row 1,
    // draws with its top-left cell at pane-area (36, 4), its strip on screen
    // row 5 and its pane box below it.
    let floating_content_rect = find_pane_content_rect(frame_layout.clone(), floating_slot_pane_id)
        .unwrap_or_else(|| panic!("the floating pane has no content rect"));
    assert_eq!(floating_content_rect, build_cell_rect(37, 7, 22, 5));
    for row_index in 7..12 {
        for column_index in 37..59 {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            assert_eq!(
                resolve_hit_region(frame_layout.clone(), screen_point),
                HitRegion::PaneContent {
                    pane_id: floating_slot_pane_id
                },
                "({column_index}, {row_index}) does not hit the moved pane"
            );
            assert_eq!(
                screen_buffer[(column_index, row_index)].symbol(),
                "f",
                "({column_index}, {row_index}) was not painted with the moved pane"
            );
        }
    }
}

#[test]
fn a_tab_ribbon_spells_the_tab_it_hits() {
    let (render_snapshot, ..) = build_tiled_frame();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let screen_buffer = paint_render_snapshot(
        &render_snapshot,
        &committed_regions,
        ViewerChrome::default(),
    );
    let tabs_metadata = render_snapshot.session_snapshot.tabs_metadata.clone();
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        ViewerChrome::default(),
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    for tab_metadata in &tabs_metadata {
        let tab_column_indexes: Vec<u16> = (0..TEST_VIEWPORT_SIZE.column_count)
            .filter(|&column_index| {
                resolve_hit_region(
                    frame_layout.clone(),
                    Point {
                        column: column_index,
                        row: 0,
                    },
                ) == HitRegion::Tab {
                    tab_id: tab_metadata.tab_id,
                }
            })
            .collect();
        let first_column_index = *tab_column_indexes.first().expect("every tab fits this row");
        let last_column_index = *tab_column_indexes.last().expect("every tab fits this row");
        assert_eq!(
            tab_column_indexes.len() as u16,
            last_column_index - first_column_index + 1,
            "tab {} hits a broken column run",
            tab_metadata.tab_name
        );
        assert_eq!(
            get_row_text(&screen_buffer, 0, first_column_index, last_column_index + 1),
            format!(" {} {} ", tab_metadata.tab_index + 1, tab_metadata.tab_name),
            "tab {} hits columns that spell something else",
            tab_metadata.tab_name
        );
    }
}

#[test]
fn every_client_chip_cell_hits_the_tabline_and_a_click_on_tab_3_hits_tab_3() {
    let (mut render_snapshot, ..) = build_tiled_frame();
    render_snapshot.session_snapshot.peers = [1, 2]
        .map(|color_index| PeerSnapshot {
            client_id: ClientId::new(),
            color_index,
            label: String::new(),
            origin: ClientOrigin::Local { is_same_user: true },
            typed_pane_id: None,
            recent_input_pane_ids: Vec::new(),
        })
        .to_vec();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let screen_buffer = paint_render_snapshot(
        &render_snapshot,
        &committed_regions,
        ViewerChrome::default(),
    );
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        ViewerChrome::default(),
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();
    let theme = Theme::default();
    let chip_fill_colors: Vec<Color> = (0..3)
        .map(|color_index| theme.compute_client_color(color_index).fill_color)
        .collect();

    let chip_column_indexes: Vec<u16> = (0..TEST_VIEWPORT_SIZE.column_count)
        .filter(|column_index| chip_fill_colors.contains(&screen_buffer[(*column_index, 0)].bg))
        .collect();

    assert_eq!(
        chip_column_indexes,
        vec![37, 38, 39, 41, 42, 43, 45, 46, 47]
    );
    assert_eq!(get_row_text(&screen_buffer, 0, 37, 48), " 1   2   3 ");
    for column_index in chip_column_indexes {
        assert_eq!(
            resolve_hit_region(
                frame_layout.clone(),
                Point {
                    column: column_index,
                    row: 0,
                },
            ),
            HitRegion::Tabline,
            "the chip cell at column {column_index}"
        );
    }

    let peeking_viewer_chrome = ViewerChrome {
        tabline_offset: Some(2),
        ..ViewerChrome::default()
    };
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let peeking_screen_buffer = paint_render_snapshot(
        &render_snapshot,
        &committed_regions,
        peeking_viewer_chrome.clone(),
    );
    let peeking_mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        peeking_viewer_chrome,
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let third_tab_id = render_snapshot.session_snapshot.tabs_metadata[2].tab_id;
    let third_tab_column_indexes: Vec<u16> = (0..TEST_VIEWPORT_SIZE.column_count)
        .filter(|&column_index| {
            resolve_hit_region(
                peeking_mouse_frame.build_frame_layout(),
                Point {
                    column: column_index,
                    row: 0,
                },
            ) == HitRegion::Tab {
                tab_id: third_tab_id,
            }
        })
        .collect();
    let first_column_index = *third_tab_column_indexes
        .first()
        .expect("tab 3 is in the window");
    let last_column_index = *third_tab_column_indexes
        .last()
        .expect("tab 3 is in the window");
    assert_eq!(
        third_tab_column_indexes,
        (first_column_index..=last_column_index).collect::<Vec<u16>>()
    );
    assert!(last_column_index < 36, "tab 3 ends left of the chips");
    assert_eq!(
        get_row_text(
            &peeking_screen_buffer,
            0,
            first_column_index,
            last_column_index + 1
        ),
        " 3 c "
    );
}

#[test]
fn the_cursor_lands_in_the_focused_pane_content() {
    let (render_snapshot, left_pane_id, ..) = build_tiled_frame();
    let committed_regions = CommittedRegions::build_core(TEST_VIEWPORT_SIZE, 0);
    let cursor_position = get_cursor_position(&build_frame_geometry(
        &render_snapshot,
        &committed_regions,
        &ViewerChrome::default(),
        build_viewport_area(TEST_VIEWPORT_SIZE),
        &Theme::default(),
        &KeymapHints::default(),
    ))
    .expect("the focused pane has a cursor");
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        ViewerChrome::default(),
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    let content_rect = find_pane_content_rect(frame_layout.clone(), left_pane_id)
        .expect("the focused pane is drawn");
    let cursor_point = Point {
        column: cursor_position.x,
        row: cursor_position.y,
    };
    assert!(
        content_rect.is_point_inside(cursor_point),
        "cursor {cursor_point:?} is outside {content_rect:?}"
    );
    assert_eq!(cursor_point.column, content_rect.origin.column + 7);
    assert_eq!(cursor_point.row, content_rect.origin.row + 3);
    assert_eq!(
        resolve_hit_region(frame_layout, cursor_point),
        HitRegion::PaneContent {
            pane_id: left_pane_id
        },
        "the cursor cell does not hit the pane it belongs to"
    );
}

#[test]
fn a_zero_height_chrome_region_paints_nothing() {
    let only_pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        TEST_VIEWPORT_SIZE,
        vec![build_pane_slot(
            only_pane_id,
            build_cell_rect(
                0,
                0,
                TEST_VIEWPORT_SIZE.column_count,
                TEST_VIEWPORT_SIZE.row_count,
            ),
        )],
        vec![build_pane_snapshot(only_pane_id, None, 0, 0)],
        Vec::new(),
        None,
    );
    let empty_height_rect = Rect::from_origin_and_size(
        Point { column: 0, row: 0 },
        Size {
            column_count: TEST_VIEWPORT_SIZE.column_count,
            row_count: 0,
        },
    );
    let committed_regions = CommittedRegions::from_solved_regions(
        TEST_VIEWPORT_SIZE,
        SolvedRegions {
            region_rects: vec![empty_height_rect, empty_height_rect],
            pane_rect: Rect::from_size_at_origin(TEST_VIEWPORT_SIZE),
        },
        0,
    );
    let screen_buffer = paint_render_snapshot(
        &render_snapshot,
        &committed_regions,
        ViewerChrome::default(),
    );
    let mouse_frame = MouseFrame::from_snapshot(
        &render_snapshot,
        committed_regions,
        ViewerChrome::default(),
        DrawnNotifications::default(),
        koshi_renderer::PaintedClientChipGroups::default(),
    );
    let frame_layout = mouse_frame.build_frame_layout();

    let top_row_text = get_row_text(&screen_buffer, 0, 0, TEST_VIEWPORT_SIZE.column_count);
    assert!(
        !top_row_text.contains("work") && !top_row_text.contains("⧉"),
        "a zero-height tabline region painted the tab bar: {top_row_text:?}"
    );
    assert_eq!(
        top_row_text,
        format!(
            "╭{}╮",
            "─".repeat(usize::from(TEST_VIEWPORT_SIZE.column_count) - 2)
        )
    );
    assert_eq!(
        resolve_hit_region(frame_layout, Point { column: 0, row: 0 }),
        HitRegion::PaneBorder {
            pane_id: only_pane_id,
            side: Direction::Left,
            corner_horizontal_side: Some(Direction::Up),
        }
    );
}

#[test]
fn every_pane_button_cell_holds_the_painted_mark_at_each_width() {
    let marks = ["│", "─", "⧉", "□", "✕"];
    let kinds = |is_zoomed| {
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
    };
    let mut buttoned_case_count = 0_u32;
    for column_count in 4..=200u16 {
        for case_index in 0..8u8 {
            let is_waiting = case_index & 1 != 0;
            let is_zoomed = case_index & 2 != 0;
            let has_chip = case_index & 4 != 0;
            let pane_id = PaneId::new();
            let size = Size {
                column_count,
                row_count: 8,
            };
            let mut pane_snapshot = build_pane_snapshot(pane_id, None, 0, 0);
            pane_snapshot.pane_name = Some("claude".to_string());
            pane_snapshot.pane_folder = Some("~/code/storefront".to_string());
            pane_snapshot.is_waiting = is_waiting;
            let mut render_snapshot = build_render_snapshot(
                size,
                vec![build_pane_slot(
                    pane_id,
                    build_cell_rect(0, 0, column_count, 8),
                )],
                vec![pane_snapshot],
                Vec::new(),
                Some(pane_id),
            );
            render_snapshot.client_snapshot.viewport_size = Size {
                column_count,
                row_count: 10,
            };
            if is_zoomed {
                render_snapshot
                    .session_snapshot
                    .active_tab_snapshot
                    .layout_area
                    .layout_mode = LayoutMode::Fullscreen {
                    focused_pane_id: pane_id,
                };
            }
            if has_chip {
                render_snapshot.session_snapshot.peers = vec![PeerSnapshot {
                    client_id: ClientId::new(),
                    color_index: 1,
                    label: "bob".to_string(),
                    origin: ClientOrigin::Local { is_same_user: true },
                    typed_pane_id: Some(pane_id),
                    recent_input_pane_ids: Vec::new(),
                }];
            }
            let committed_regions =
                CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0);
            let viewer_chrome = ViewerChrome {
                placement_handle_hover: Some(PlacementHandleHover::TiledTopBorder { pane_id }),
                ..ViewerChrome::default()
            };
            let viewport_area = build_viewport_area(render_snapshot.client_snapshot.viewport_size);
            let theme = Theme::default();
            let screen_buffer =
                paint_render_snapshot(&render_snapshot, &committed_regions, viewer_chrome.clone());
            let chip_groups = solve_painted_client_chip_groups(
                &render_snapshot,
                &committed_regions,
                &viewer_chrome,
                viewport_area,
                &theme,
            );
            let mouse_frame = MouseFrame::from_snapshot(
                &render_snapshot,
                committed_regions,
                viewer_chrome,
                DrawnNotifications::default(),
                chip_groups.clone(),
            );
            let frame_layout = mouse_frame.build_frame_layout();
            let case = format!(
                "{column_count} columns, waiting {is_waiting}, zoomed {is_zoomed}, chip {has_chip}"
            );
            let top_row = find_pane_content_rect(frame_layout.clone(), pane_id)
                .map(|content_rect| content_rect.origin.row - 1);
            let Some(top_row) = top_row else {
                continue;
            };
            let mut hit_columns = Vec::new();
            for column in 0..column_count {
                if let Some(hit) = find_pane_button(
                    frame_layout.clone(),
                    &chip_groups,
                    Point {
                        column,
                        row: top_row,
                    },
                ) {
                    assert_eq!(hit.pane_id, pane_id, "{case}");
                    hit_columns.push((column, hit.pane_button, hit.start_column));
                }
            }
            let top_text = get_row_text(&screen_buffer, top_row, 0, column_count);
            if hit_columns.is_empty() {
                assert!(!top_text.contains('✕'), "{case}: {top_text}");
                continue;
            }
            buttoned_case_count += 1;
            assert_eq!(hit_columns.len(), 10, "{case}: {top_text}");
            for (index, (column, pane_button, mark_column)) in hit_columns.iter().enumerate() {
                assert_eq!(*pane_button, kinds(is_zoomed)[index / 2], "{case}");
                assert_eq!(*mark_column, column - (index as u16 % 2), "{case}");
                assert_eq!(
                    screen_buffer[(*mark_column, top_row)].symbol(),
                    marks[index / 2],
                    "{case}: {top_text}"
                );
            }
            assert!(top_text.contains("⠿⠿⠿"), "{case}: {top_text}");
            assert_eq!(top_text.contains('●'), is_waiting, "{case}: {top_text}");
            assert_eq!(
                top_text.contains("[fullscreen]"),
                is_zoomed,
                "{case}: {top_text}"
            );
        }
    }
    // Buttons start at 19 columns, 33 while zoomed, and 4 columns later beside
    // one client chip; each of those 4 cases runs with and without `●`.
    assert_eq!(buttoned_case_count, 2 * (182 + 168 + 178 + 164));
}

/// A frame of one pane and two floating panes, `htop` shown and `logs`
/// minimized, on a `viewport_size` viewport.
fn build_surface_render_snapshot(viewport_size: Size) -> RenderSnapshot {
    let pane_id = PaneId::new();
    let layout_size = Size {
        column_count: viewport_size.column_count,
        row_count: viewport_size.row_count - 2,
    };
    let mut render_snapshot = build_render_snapshot(
        layout_size,
        vec![build_pane_slot(
            pane_id,
            Rect::from_size_at_origin(layout_size),
        )],
        vec![build_pane_snapshot(pane_id, None, 0, 0)],
        Vec::new(),
        Some(pane_id),
    );
    render_snapshot.client_snapshot.viewport_size = viewport_size;
    render_snapshot.session_snapshot.floating_panes = ["htop", "logs"]
        .into_iter()
        .map(|pane_name| FloatingPane::Minimized {
            floating_pane_id: FloatingPaneId::new(),
            pane_id: PaneId::new(),
            pane_name: Some(pane_name.to_string()),
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        })
        .collect();
    render_snapshot
}

/// An entry of `text` with `subject`.
fn build_surface_entry(text: &str, subject: Option<NotificationSubject>) -> NotificationEntry {
    NotificationEntry {
        notification_id: NotificationId {
            owner: NotificationQueueOwner::Session(SessionId::new()),
            epoch: NotificationEpoch::new(),
            sequence: 0,
        },
        source: NotificationSource::Core,
        severity: NotificationSeverity::Info,
        text: text.to_string(),
        created_at: SystemTime::UNIX_EPOCH,
        repeat_count: 1,
        subject,
    }
}

/// The name of the control at `screen_point`, or `None` on a cell that holds
/// none. The buttons of a center card are named too.
fn find_control_name(
    mouse_frame: &MouseFrame,
    center_entries: &NotificationCenterEntries,
    screen_point: Point,
) -> Option<String> {
    let hit_region = resolve_hit_region(mouse_frame.build_frame_layout(), screen_point);
    match hit_region {
        HitRegion::NotificationCenterBody => {
            let center_layout =
                find_drawn_notification_center_layout(mouse_frame.build_frame_layout())?;
            let notification_view = NotificationView {
                center_entries,
                dropped_entry_count: 0,
                shown_toast: None,
            };
            let body_rows = notification_view.compute_center_body_rows(center_layout.body_rect, 0);
            let card_hit =
                find_notification_card_at(&body_rows.card_rows, &center_layout, screen_point)?;
            Some(format!("card {:?}", card_hit.pressed_button?))
        }
        HitRegion::NotificationCenterClose
        | HitRegion::NotificationCenterClearAll
        | HitRegion::NotificationCenterUndoClear
        | HitRegion::NotificationToastClose
        | HitRegion::NotificationToastFocusPane
        | HitRegion::NotificationToastQuestionAnswer { .. }
        | HitRegion::FloatingPaneTrayClose
        | HitRegion::FloatingPaneTrayToggleMinimizeAll
        | HitRegion::FloatingPaneTrayTile { .. }
        | HitRegion::KeybindingHintPopupClose
        | HitRegion::PromptCardButton { .. } => Some(format!("{hit_region:?}")),
        _ => None,
    }
}

#[test]
fn every_control_of_every_surface_is_hit_where_it_is_drawn_at_three_sizes() {
    let popup_content = KeybindingHintPopupContent {
        rows: vec![KeybindingHintPopupRow::Binding {
            key_text: "Alt+/".to_owned(),
            action_label: "Toggle Keybinding Hint Popup".to_owned(),
            is_prefix_key: false,
        }],
        prefix_section_starts: Vec::new(),
        key_column_count: 5,
        content_column_count: 35,
    };
    let download_entry = build_surface_entry(
        "a.png",
        Some(NotificationSubject::DownloadOffer {
            download_id_bytes: [7; 32],
        }),
    );
    let plain_entry = build_surface_entry("done", None);
    let mut center_entries = NotificationCenterEntries::default();
    for notification_entry in [&plain_entry, &download_entry] {
        center_entries.add_newest_center_entry(NotificationCenterEntry::from_notification_entry(
            notification_entry.clone(),
        ));
    }
    let toast_of = |toast_control| ViewerChrome {
        notification_toast: Some(NotificationToast {
            toast_control: Some(toast_control),
            toast_position: ToastPosition::TopRight,
            text_row_count: 1,
            has_more_text_rows: false,
            hidden_per_mille: 0,
        }),
        ..ViewerChrome::default()
    };
    let card_of = |card_kind| ViewerChrome {
        prompt_card: Some(PromptCard {
            card_kind,
            card_text: "Upload a.png?".into(),
            hovered_button: None,
        }),
        ..ViewerChrome::default()
    };
    let surfaces: Vec<(&str, ViewerChrome)> = vec![
        (
            "center",
            ViewerChrome {
                notification_center: Some(NotificationCenter {
                    scroll_row_offset: 0,
                    selected_notification_id: None,
                    has_clearable_entries: true,
                    has_cleared_entries: true,
                    hidden_per_mille: 0,
                }),
                ..ViewerChrome::default()
            },
        ),
        ("pane toast", toast_of(ToastControl::FocusPane)),
        (
            "question toast",
            toast_of(ToastControl::QuestionAnswers(QuestionKind::Download)),
        ),
        (
            "tray",
            ViewerChrome {
                floating_pane_tray: Some(FloatingPaneTray {
                    selected_tile_index: 0,
                    hovered_tile_index: None,
                }),
                ..ViewerChrome::default()
            },
        ),
        (
            "popup",
            ViewerChrome {
                keybinding_hint_popup: Some(KeybindingHintPopup {
                    first_shown_row_index: 0,
                    content_size: popup_content.get_content_size(),
                }),
                ..ViewerChrome::default()
            },
        ),
        ("upload card", card_of(PromptCardKind::FileUploadQuestion)),
        ("progress card", card_of(PromptCardKind::FileUploadProgress)),
        ("enter card", card_of(PromptCardKind::SendEnterQuestion)),
        ("paste card", card_of(PromptCardKind::SendPasteQuestion)),
    ];

    let first_controls = [
        "center: NotificationCenterClose \"✕\"",
        "center: card QuestionAnswer(SaveDownload) \"Save\"",
        "center: card QuestionAnswer(DenyDownload) \"Deny\"",
        "center: card Dismiss \"✕\"",
        "center: NotificationCenterClearAll \"Clear all\"",
        "center: NotificationCenterUndoClear \"Undo clear\"",
        "pane toast: NotificationToastFocusPane \" ↗ \"",
        "pane toast: NotificationToastClose \" ✕ \"",
        "question toast: NotificationToastClose \" ✕ \"",
        "question toast: NotificationToastQuestionAnswer { question_answer: SaveDownload } \" Save\"",
        "question toast: NotificationToastQuestionAnswer { question_answer: DenyDownload } \" Deny\"",
        "tray: FloatingPaneTrayToggleMinimizeAll \"restore all\"",
        "tray: FloatingPaneTrayClose \"✕\"",
    ];
    let wrapped_tray_tiles = [
        "tray: FloatingPaneTrayTile { tile_index: 0 } \"╭ 1 ─────╮\"",
        "tray: FloatingPaneTrayTile { tile_index: 1 } \"╭ 2 ─────╮\"",
        "tray: FloatingPaneTrayTile { tile_index: 0 } \"│▌htop   │\"",
        "tray: FloatingPaneTrayTile { tile_index: 1 } \"│ logs   │\"",
        "tray: FloatingPaneTrayTile { tile_index: 0 } \"╰────────╯\"",
        "tray: FloatingPaneTrayTile { tile_index: 1 } \"╰────────╯\"",
        "tray: FloatingPaneTrayTile { tile_index: 2 } \"╭────────╮\"",
        "tray: FloatingPaneTrayTile { tile_index: 2 } \"│ + new  │\"",
        "tray: FloatingPaneTrayTile { tile_index: 2 } \"╰────────╯\"",
    ];
    let one_row_tray_tiles = [
        "tray: FloatingPaneTrayTile { tile_index: 0 } \"╭ 1 ─────╮\"",
        "tray: FloatingPaneTrayTile { tile_index: 1 } \"╭ 2 ─────╮\"",
        "tray: FloatingPaneTrayTile { tile_index: 2 } \"╭────────╮\"",
        "tray: FloatingPaneTrayTile { tile_index: 0 } \"│▌htop   │\"",
        "tray: FloatingPaneTrayTile { tile_index: 1 } \"│ logs   │\"",
        "tray: FloatingPaneTrayTile { tile_index: 2 } \"│ + new  │\"",
        "tray: FloatingPaneTrayTile { tile_index: 0 } \"╰────────╯\"",
        "tray: FloatingPaneTrayTile { tile_index: 1 } \"╰────────╯\"",
        "tray: FloatingPaneTrayTile { tile_index: 2 } \"╰────────╯\"",
    ];
    let last_controls = [
        "popup: KeybindingHintPopupClose \"✕\"",
        "upload card: PromptCardButton { card_button: Upload } \"[Upload]\"",
        "upload card: PromptCardButton { card_button: PasteText } \"[Paste the text]\"",
        "progress card: PromptCardButton { card_button: Stop } \"[Stop]\"",
        "enter card: PromptCardButton { card_button: SendEnter } \"[Send Enter]\"",
        "enter card: PromptCardButton { card_button: Cancel } \"[Cancel]\"",
        "paste card: PromptCardButton { card_button: SendPaste } \"[Send paste]\"",
        "paste card: PromptCardButton { card_button: Cancel } \"[Cancel]\"",
    ];

    for (column_count, row_count, tray_tiles) in [
        (40, 12, wrapped_tray_tiles),
        (80, 24, one_row_tray_tiles),
        (200, 50, one_row_tray_tiles),
    ] {
        let viewport_size = Size {
            column_count,
            row_count,
        };
        let render_snapshot = build_surface_render_snapshot(viewport_size);
        let committed_regions = CommittedRegions::build_core(viewport_size, 0);
        let mut drawn_controls = Vec::new();
        for (surface_name, viewer_chrome) in &surfaces {
            let viewport_area = build_viewport_area(viewport_size);
            let mut screen_buffer = Buffer::empty(viewport_area);
            render_frame(
                &build_frame_geometry(
                    &render_snapshot,
                    &committed_regions,
                    viewer_chrome,
                    viewport_area,
                    &Theme::default(),
                    &KeymapHints::default(),
                ),
                None,
                ImageRenderMode::Placeholder,
                &[],
                None,
                None,
                NotificationView {
                    center_entries: &center_entries,
                    dropped_entry_count: 0,
                    shown_toast: viewer_chrome.notification_toast.as_ref().map(|_| {
                        NotificationToastView {
                            toast_content: NotificationToastContent::Entry(&download_entry),
                            toast_text_row_cache: Box::leak(Box::default()),
                        }
                    }),
                },
                viewer_chrome
                    .keybinding_hint_popup
                    .as_ref()
                    .map(|_| &popup_content),
                DrawnRows::Every,
                &mut screen_buffer,
            );
            let mouse_frame = MouseFrame::from_snapshot(
                &render_snapshot,
                committed_regions.clone(),
                viewer_chrome.clone(),
                DrawnNotifications::default(),
                koshi_renderer::PaintedClientChipGroups::default(),
            );
            for row_index in 0..row_count {
                let mut open_run: Option<(String, String)> = None;
                for column_index in 0..=column_count {
                    let control_name = (column_index < column_count)
                        .then(|| {
                            find_control_name(
                                &mouse_frame,
                                &center_entries,
                                Point {
                                    column: column_index,
                                    row: row_index,
                                },
                            )
                        })
                        .flatten();
                    if open_run.as_ref().map(|(run_name, _)| run_name) != control_name.as_ref() {
                        if let Some((run_name, painted_text)) = open_run.take() {
                            drawn_controls
                                .push(format!("{surface_name}: {run_name} {painted_text:?}"));
                        }
                        open_run = control_name.map(|control_name| (control_name, String::new()));
                    }
                    if let Some((_, painted_text)) = open_run.as_mut() {
                        painted_text.push_str(screen_buffer[(column_index, row_index)].symbol());
                    }
                }
            }
        }

        let expected_controls = [&first_controls[..], &tray_tiles[..], &last_controls[..]].concat();
        assert_eq!(
            drawn_controls, expected_controls,
            "{column_count}x{row_count}"
        );
    }
}
