//! Tests for the tabline solve and paint: which blocks anchor the two edges,
//! which tabs fit the middle window, where the scroll arrows land, the floating
//! pane tray button and the notification button and their one-cell glyphs, and
//! the exact cells and styles
//! `draw_tabline` writes — including tab widths measured by display width for
//! wide (CJK), emoji, and combining-mark titles, and the `●` of a tab that
//! holds a waiting pane.

use super::*;
use koshi_core::client::ClientOrigin;
use koshi_core::ids::FloatingPaneId;
use std::num::NonZeroUsize;

use crate::render::client_chip::{ClientChipSpan, HiddenClientMark};
use crate::render::tests::format_rendered_cells;
use crate::snapshot::{
    LinkStatus, NotificationButton, NotificationCenter, Reconnecting, ViewerChrome,
};

use koshi_core::geometry::Size;
use koshi_core::ids::{ClientId, PaneId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_layout::mode::LayoutMode;

use crate::snapshot::{
    ClientSnapshot, FloatingPane, FrameLayout, PeerSnapshot, SessionSnapshot, TabMetadata,
    TabSnapshot,
};

/// Build a tabline-only snapshot. `tab_names_and_activity` are
/// `(pane name, active)`, and each pane is in the folder `~`: the tab of `a`
/// reads `" 1 a ~ "`. It carries no
/// panes: the tabline reads only the session name, the tab metadata, and the
/// client's lock/select/offset state.
fn build_tabline_frame(
    session_name: &str,
    tab_names_and_activity: &[(&str, bool)],
    tabline_offset: Option<usize>,
    lock_mode: LockMode,
    is_mouse_selection_enabled: bool,
) -> TablineTestFrame {
    let tab_id = TabId::new();
    let tabs_metadata = tab_names_and_activity
        .iter()
        .enumerate()
        .map(|(tab_index, (tab_name, is_active))| TabMetadata {
            tab_id: TabId::new(),
            tab_name: "quiet-lake".to_string(),
            tab_index,
            is_active: *is_active,
            has_waiting_pane: false,
            pane_name: (!tab_name.is_empty()).then(|| (*tab_name).to_string()),
            pane_folder: Some("~".to_string()),
        })
        .collect();
    let viewport_size = Size {
        column_count: 200,
        row_count: 1,
    };
    let render_snapshot = RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: SessionId::new(),
            session_name: session_name.to_string(),
            active_tab_snapshot: TabSnapshot {
                tab_id,
                tab_name: "active".to_string(),
                layout_area: LayoutAreaSnapshot {
                    solved_size: viewport_size,
                    pane_slots: Vec::new(),
                    stack_headers: Vec::new(),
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
        pane_snapshots: Vec::new(),
        client_snapshot: ClientSnapshot {
            client_id: ClientId::new(),
            color_index: 0,
            label: String::new(),
            viewport_size,
            active_tab_id: tab_id,
            focused_pane_id: None,
            active_tab_focused_pane_id: None,
            lock_mode,
            last_settled_lock_command_id: None,
            last_applied_floating_pane_move_command_id: None,
            is_mouse_selection_enabled,
            typed_pane_id: None,
            last_applied_placement_command_id: None,
            input_pane_moved_by_others_count: 0,
            dropped_input_request_count: 0,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        },
        placement_preview: None,
    };
    TablineTestFrame {
        render_snapshot,
        viewer_chrome: ViewerChrome {
            hovered_pane_id: None,
            placement_handle_hover: None,
            active_input_mode: None,
            tabline_offset,
            link_status: LinkStatus::Linked,
            ..ViewerChrome::default()
        },
    }
}

/// One fixture frame: what the session handed out, plus the tab-strip position
/// the viewer paints it with.
struct TablineTestFrame {
    render_snapshot: RenderSnapshot,
    viewer_chrome: ViewerChrome,
}

/// The metadata index, the first column and the cells of one visible tab.
fn build_visible_tab_span(
    tab_metadata_index: usize,
    start_column: u16,
    column_count: u16,
) -> (usize, u16, u16) {
    (tab_metadata_index, start_column, column_count)
}

/// Each visible tab of `tabline_layout` as [`build_visible_tab_span`] gives it.
fn list_tab_spans(tabline_layout: &TablineLayout) -> Vec<(usize, u16, u16)> {
    tabline_layout
        .visible_tab_spans
        .iter()
        .map(|visible_tab_span| {
            build_visible_tab_span(
                visible_tab_span.tab_metadata_index,
                visible_tab_span.start_column,
                visible_tab_span.column_count,
            )
        })
        .collect()
}

/// The one-cell arrow at `column` with no waiting tab behind it.
fn build_scroll_arrow(column: u16) -> ScrollArrow {
    ScrollArrow {
        columns: column..column + 1,
        has_hidden_waiting_tab: false,
    }
}

/// A one-row render area `column_count` cells wide, anchored at the origin.
fn build_tabline_area(column_count: u16) -> RatatuiRect {
    RatatuiRect {
        x: 0,
        y: 0,
        width: column_count,
        height: 1,
    }
}

/// The frame layout of `tabline_test_frame`, whose tab-row facts
/// `draw_tabline` paints.
fn build_test_frame_layout(tabline_test_frame: &TablineTestFrame) -> FrameLayout<'_> {
    tabline_test_frame
        .render_snapshot
        .build_frame_layout(tabline_test_frame.viewer_chrome.clone())
}

/// Paint the tabline into a fresh one-row buffer of `column_count` cells.
fn render_tabline(tabline_test_frame: &TablineTestFrame, column_count: u16) -> Buffer {
    let tabline_area = build_tabline_area(column_count);
    let mut render_buffer = Buffer::empty(tabline_area);
    let render_theme = Theme::default();
    let tabline_layout = solve_tabline_layout(tabline_test_frame, tabline_area);
    draw_tabline(
        build_test_frame_layout(tabline_test_frame).get_tabline_inputs(),
        &tabline_layout,
        &render_theme,
        &list_client_colors(
            &tabline_test_frame.render_snapshot.session_snapshot,
            tabline_test_frame
                .render_snapshot
                .client_snapshot
                .color_index,
            &render_theme,
        ),
        tabline_area,
        &mut render_buffer,
    );
    render_buffer
}

/// Solve the tabline for `tabline_test_frame` over `tabline_area`.
fn solve_tabline_layout(
    tabline_test_frame: &TablineTestFrame,
    tabline_area: RatatuiRect,
) -> TablineLayout {
    super::solve_tabline_layout(
        build_test_frame_layout(tabline_test_frame).get_tabline_inputs(),
        tabline_area,
    )
}

/// The symbol at `column_index` of the single rendered row.
fn get_rendered_cell_symbol(render_buffer: &Buffer, column_index: u16) -> &str {
    render_buffer[(column_index, 0)].symbol()
}

/// The cells the notification button ` ● ` and the tray button ` ⧉ ` take left
/// of the mode tag on every row with room for them.
const TABLINE_BUTTONS_COLUMN_COUNT: u16 = 6;

// --- geometry: block widths and the fitting window ---------------------------

#[test]
fn one_tab_that_fits_shows_whole_with_no_arrows() {
    // Session block ` s ` (3 cells); right block " LOCK " = 6, with ` ● ` and
    // ` ⧉ ` in the 6 cells left of it; the strip starts one cell past the
    // session block, so the tab " 1 a ~ " (7 cells) starts at column 4.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        build_tabline_area(20 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.session_block_width, 3);
    assert_eq!(
        tabline_layout.right_block_start_column,
        14 + TABLINE_BUTTONS_COLUMN_COUNT
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 4, 7)]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn several_tabs_that_all_fit_pack_left_to_right_with_a_gap() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", false), ("b", false), ("c", true)],
            None,
            LockMode::Normal,
            false,
        ),
        build_tabline_area(40),
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![
            build_visible_tab_span(0, 4, 7),
            build_visible_tab_span(1, 12, 7),
            build_visible_tab_span(2, 20, 7),
        ]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn a_tab_that_exactly_fills_the_gap_is_kept() {
    // One cell wider than the tab needs: the tab's cells end exactly where the
    // notification button starts, so it just fits and no scrolling begins.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false),
        build_tabline_area(17 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 4, 7)]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn a_tab_wider_than_the_row_is_cut_to_its_number() {
    // The strip holds 6 cells, and the arrow-framed window 4: ` 1 a ~ ` is cut
    // to ` 1 `, and no tab is hidden.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false),
        build_tabline_area(10 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 5, 3)]
    );
    assert_eq!(tabline_layout.visible_tab_spans[0].tab_text, " 1 ");
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn two_tabs_fit_when_the_row_holds_both_plus_the_gap_between_them() {
    // Two 7-cell tabs with the one-cell gap need 15 cells of strip. At exactly
    // that they both show unscrolled; one cell less drops the second tab and
    // starts the scrolling window.
    let tabline_test_frame = build_tabline_frame(
        "s",
        &[("a", true), ("b", false)],
        None,
        LockMode::Locked,
        false,
    );

    let fitting_layout = solve_tabline_layout(
        &tabline_test_frame,
        build_tabline_area(25 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(fitting_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&fitting_layout),
        vec![
            build_visible_tab_span(0, 4, 7),
            build_visible_tab_span(1, 12, 7),
        ]
    );
    assert_eq!(fitting_layout.left_scroll_arrow, None);
    assert_eq!(fitting_layout.right_scroll_arrow, None);

    let one_cell_short_layout = solve_tabline_layout(
        &tabline_test_frame,
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(one_cell_short_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&one_cell_short_layout),
        vec![build_visible_tab_span(0, 5, 7)]
    );
    assert_eq!(one_cell_short_layout.left_scroll_arrow, None);
    assert_eq!(
        one_cell_short_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
}

#[test]
fn following_the_active_tab_scrolls_it_into_view() {
    // The strip holds one tab in the arrow-framed window; with the last tab
    // active and no peek offset, the window starts at it and only a left arrow
    // shows.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", false), ("b", false), ("c", true)],
            None,
            LockMode::Locked,
            false,
        ),
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 2);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(2, 5, 7)]
    );
    assert_eq!(
        tabline_layout.left_scroll_arrow,
        Some(build_scroll_arrow(4))
    );
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn the_window_starts_at_the_smallest_index_that_still_shows_the_active_tab() {
    // The arrow-framed window is 16 cells, room for two 7-cell tabs and the gap
    // between them. With the last of four tabs active, the window starts at tab
    // 2 — not at tab 3 — so the active tab sits at the right edge with its
    // neighbor beside it.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", false), ("b", false), ("c", false), ("d", true)],
            None,
            LockMode::Normal,
            false,
        ),
        build_tabline_area(28 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 2);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![
            build_visible_tab_span(2, 5, 7),
            build_visible_tab_span(3, 13, 7),
        ]
    );
    assert_eq!(
        tabline_layout.left_scroll_arrow,
        Some(build_scroll_arrow(4))
    );
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn a_peek_offset_windows_from_that_index_with_both_arrows() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", true), ("b", false), ("c", false)],
            Some(1),
            LockMode::Locked,
            false,
        ),
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 1);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(1, 5, 7)]
    );
    assert_eq!(
        tabline_layout.left_scroll_arrow,
        Some(build_scroll_arrow(4))
    );
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
}

#[test]
fn a_peek_offset_past_the_last_tab_clamps_to_it() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", true), ("b", false), ("c", false)],
            Some(99),
            LockMode::Normal,
            false,
        ),
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 2);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(2, 5, 7)]
    );
    assert_eq!(
        tabline_layout.left_scroll_arrow,
        Some(build_scroll_arrow(4))
    );
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn a_peek_offset_of_zero_holds_the_window_at_the_first_tab() {
    // The same fixture the active-tab case scrolls to index 2: an offset of 0
    // pins the window at the first tab instead, with only a right arrow.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", false), ("b", false), ("c", true)],
            Some(0),
            LockMode::Locked,
            false,
        ),
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 5, 7)]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
}

#[test]
fn a_peek_offset_is_ignored_while_every_tab_fits() {
    // The strip only scrolls once a tab is hidden. On a row wide enough for all
    // three, a peek at index 2 still shows them all from index 0.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", true), ("b", false), ("c", false)],
            Some(2),
            LockMode::Normal,
            false,
        ),
        build_tabline_area(40),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![
            build_visible_tab_span(0, 4, 7),
            build_visible_tab_span(1, 12, 7),
            build_visible_tab_span(2, 20, 7),
        ]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn no_active_tab_windows_from_the_first() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", false), ("b", false), ("c", false)],
            None,
            LockMode::Locked,
            false,
        ),
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 5, 7)]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
}

#[test]
fn the_first_active_tab_wins_when_several_are_marked() {
    // Tabs 0 and 2 both claim active; the window follows tab 0.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", true), ("b", false), ("c", true)],
            None,
            LockMode::Locked,
            false,
        ),
        build_tabline_area(24 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 5, 7)]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
}

#[test]
fn an_active_tab_wider_than_the_window_is_cut_to_it() {
    // The arrow-framed window is 12 cells: the active tab keeps 8 title cells
    // and takes the whole window, between both arrows.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame(
            "s",
            &[("a", false), ("verylongname", true), ("c", false)],
            None,
            LockMode::Normal,
            false,
        ),
        build_tabline_area(18 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.first_visible_tab_index, 1);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(1, 5, 12)]
    );
    assert_eq!(tabline_layout.visible_tab_spans[0].tab_text, " 2 verylon… ");
    assert_eq!(
        tabline_layout.left_scroll_arrow,
        Some(build_scroll_arrow(4))
    );
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
}

#[test]
fn an_empty_tab_list_leaves_only_the_two_blocks() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[], None, LockMode::Locked, false),
        build_tabline_area(20),
    );
    assert_eq!(tabline_layout.session_block_width, 3);
    assert_eq!(tabline_layout.right_block_start_column, 14);
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert!(tabline_layout.visible_tab_spans.is_empty());
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn a_zero_width_row_yields_no_blocks_and_no_tabs() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false),
        build_tabline_area(0),
    );
    assert_eq!(tabline_layout.session_block_width, 0);
    assert_eq!(tabline_layout.right_block_start_column, 0);
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert!(tabline_layout.visible_tab_spans.is_empty());
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn a_row_offset_from_the_origin_places_every_block_from_its_x() {
    // The same row as the origin case, 20 cells plus the buttons' width,
    // starting at column 10: every column below is the
    // origin case shifted by 10, and the right block still ends at the row's
    // right edge.
    let tabline_area = RatatuiRect {
        x: 10,
        y: 0,
        width: 20 + TABLINE_BUTTONS_COLUMN_COUNT,
        height: 1,
    };
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        tabline_area,
    );
    assert_eq!(tabline_layout.session_block_width, 3);
    assert_eq!(
        tabline_layout.right_block_start_column,
        24 + TABLINE_BUTTONS_COLUMN_COUNT
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 14, 7)]
    );
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn an_offset_row_narrower_than_the_mode_tag_anchors_the_right_block_at_its_x() {
    // A 3-cell row starting at column 10 has no room for the 6-cell " LOCK "
    // block: the block starts at the row's own x, never left of it.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        RatatuiRect {
            x: 10,
            y: 0,
            width: 3,
            height: 1,
        },
    );
    assert_eq!(tabline_layout.right_block_start_column, 10);
    assert_eq!(tabline_layout.session_block_width, 0);
    assert!(tabline_layout.visible_tab_spans.is_empty());
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn no_room_between_the_blocks_yields_no_tabs() {
    // width 6 is exactly the right block, leaving no strip at all.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        build_tabline_area(6),
    );
    assert_eq!(tabline_layout.session_block_width, 0);
    assert_eq!(tabline_layout.right_block_start_column, 0);
    assert!(tabline_layout.visible_tab_spans.is_empty());
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

// --- the mode tag drives the right block's width -----------------------------

#[test]
fn the_select_mode_tag_widens_the_right_block() {
    // " SELECT " is 8 cells, so the right block starts 8 cells from the right
    // edge — two cells left of where the 6-cell " LOCK " block starts.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, true),
        build_tabline_area(20),
    );
    assert_eq!(tabline_layout.right_block_start_column, 12);
}

#[test]
fn the_lock_mode_tag_takes_six_cells() {
    // " LOCK " is 6 cells.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        build_tabline_area(20),
    );
    assert_eq!(tabline_layout.right_block_start_column, 14);
}

#[test]
fn the_active_pane_placement_mode_is_shown_in_the_right_block() {
    let mut tabline_test_frame =
        build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false);
    tabline_test_frame.viewer_chrome.active_input_mode = Some(LockMode::PanePlacement);

    assert_eq!(
        format_right_block_text(
            tabline_test_frame
                .render_snapshot
                .build_frame_layout(tabline_test_frame.viewer_chrome.clone())
                .get_tabline_inputs()
        ),
        " PLACE PANE "
    );
}

#[test]
fn a_composed_mode_tag_pushes_the_right_block_further_left() {
    // Locked and selecting at once joins both tags: " LOCK · SELECT " is 15
    // cells, so the right block starts 15 cells from the row's right edge.
    let tabline_test_frame = build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, true);
    let right_block_text = " LOCK · SELECT ";
    assert_eq!(
        format_right_block_text(
            tabline_test_frame
                .render_snapshot
                .build_frame_layout(tabline_test_frame.viewer_chrome.clone())
                .get_tabline_inputs()
        ),
        right_block_text
    );
    assert_eq!(get_text_width(right_block_text), 15);

    let column_count = 30;
    assert_eq!(
        solve_tabline_layout(&tabline_test_frame, build_tabline_area(column_count))
            .right_block_start_column,
        column_count - 15
    );

    let render_buffer = render_tabline(&tabline_test_frame, column_count);
    let rendered_text: String = (column_count - 15..column_count)
        .map(|column_index| get_rendered_cell_symbol(&render_buffer, column_index))
        .collect();
    assert_eq!(rendered_text, right_block_text);
}

// --- display-width titles ----------------------------------------------------

#[test]
fn a_wide_cjk_title_counts_two_cells_per_glyph() {
    // The tab " 1 字 ~ " is " 1 "(3), 字 (2) and " ~ "(3): 8 cells.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("字", true)], None, LockMode::Normal, false),
        build_tabline_area(60),
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 4, 8)]
    );
}

#[test]
fn an_emoji_title_counts_two_cells() {
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("🎉", true)], None, LockMode::Normal, false),
        build_tabline_area(60),
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 4, 8)]
    );
}

#[test]
fn a_combining_mark_title_stays_one_cell() {
    // "e" + combining acute is one display cell: " é " is 3, tab is 4 + 3 = 7.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &[("e\u{0301}", true)], None, LockMode::Normal, false),
        build_tabline_area(60),
    );
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 4, 7)]
    );
}

#[test]
fn a_wide_session_name_widens_the_left_block() {
    // " 字 " is 1 + 2 + 1 = 4 cells, one more than " s ", so the strip and its
    // first tab start one cell further right.
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("字", &[("a", true)], None, LockMode::Normal, false),
        build_tabline_area(20 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.session_block_width, 4);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 5, 7)]
    );
}

#[test]
fn empty_session_and_tab_names_keep_their_padding() {
    // An empty session name is still the 2-cell block "  ", and the tab of a
    // pane with no name is titled by its folder.
    let tabline_frame = build_tabline_frame("", &[("", true)], None, LockMode::Normal, false);
    let tabline_layout = solve_tabline_layout(
        &tabline_frame,
        build_tabline_area(20 + TABLINE_BUTTONS_COLUMN_COUNT),
    );
    assert_eq!(tabline_layout.session_block_width, 2);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 3, 5)]
    );

    let render_buffer = render_tabline(&tabline_frame, 20 + TABLINE_BUTTONS_COLUMN_COUNT);
    let tab_start_column = 3;
    let rendered_text: String = (tab_start_column..tab_start_column + 5)
        .map(|column_index| get_rendered_cell_symbol(&render_buffer, column_index))
        .collect();
    assert_eq!(rendered_text, " 1 ~ ");
}

#[test]
fn a_two_digit_tab_number_widens_that_tab() {
    // Tab 9 shows "10", one cell wider than the single-digit tabs.
    let tab_names_and_activity: Vec<(&str, bool)> =
        (0..10).map(|tab_index| ("a", tab_index == 0)).collect();
    let tabline_layout = solve_tabline_layout(
        &build_tabline_frame("s", &tab_names_and_activity, None, LockMode::Normal, false),
        build_tabline_area(200),
    );
    assert_eq!(tabline_layout.visible_tab_spans.len(), 10);
    assert_eq!(tabline_layout.visible_tab_spans[8].column_count, 7);
    assert_eq!(tabline_layout.visible_tab_spans[9].column_count, 8);
}

// --- painting: exact cells and styles ----------------------------------------

#[test]
fn draw_paints_session_tab_and_mode_with_their_styles() {
    let render_buffer = render_tabline(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        26,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 0, 0..26),
        " s   1 a ~     ●  ⧉  LOCK "
    );
    // The session name is bold text.
    assert_eq!(render_buffer[(1, 0)].fg, Color::Rgb(0xf0, 0xec, 0xfa));
    assert!(render_buffer[(1, 0)].modifier.contains(Modifier::BOLD));
    // The active tab is a filled block with bold text, on each of its cells.
    for column_index in 4..11 {
        let tab_cell = &render_buffer[(column_index, 0)];
        assert_eq!(
            (tab_cell.fg, tab_cell.bg, tab_cell.modifier),
            (
                Color::Rgb(0xd0, 0xa5, 0xff),
                Color::Rgb(0x12, 0x09, 0x1f),
                Modifier::BOLD | Modifier::REVERSED
            ),
            "column {column_index}"
        );
    }
    assert_eq!(render_buffer[(21, 0)].fg, Color::Rgb(0x7d, 0xbc, 0xff));
    assert!(render_buffer[(21, 0)].modifier.contains(Modifier::BOLD));
}

#[test]
fn an_inactive_tab_is_quiet_text_on_the_surface() {
    let render_buffer = render_tabline(
        &build_tabline_frame(
            "s",
            &[("a", false), ("b", true)],
            None,
            LockMode::Normal,
            false,
        ),
        40,
    );

    for column_index in 4..11 {
        let tab_cell = &render_buffer[(column_index, 0)];
        assert_eq!(
            (tab_cell.fg, tab_cell.bg, tab_cell.modifier),
            (
                Color::Rgb(0x76, 0x76, 0x76),
                Color::Rgb(0x00, 0x00, 0x00),
                Modifier::empty()
            ),
            "column {column_index}"
        );
    }
    assert!(render_buffer[(12, 0)].modifier.contains(Modifier::REVERSED));
}

#[test]
fn a_row_below_the_buffer_leaves_every_cell_untouched() {
    // A resize can leave the committed tabline row past the buffer's last row.
    // Nothing is painted there and no cell of the buffer changes.
    let tabline_frame = build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false);
    let render_theme = Theme::default();
    let mut render_buffer = Buffer::empty(build_tabline_area(20));
    render_buffer[(0, 0)].set_symbol("x");
    let buffer_before_paint = render_buffer.clone();

    let below_tabline_area = RatatuiRect {
        x: 0,
        y: 1,
        width: 20,
        height: 1,
    };
    let tabline_layout = solve_tabline_layout(&tabline_frame, below_tabline_area);
    draw_tabline(
        build_test_frame_layout(&tabline_frame).get_tabline_inputs(),
        &tabline_layout,
        &render_theme,
        &list_client_colors(
            &tabline_frame.render_snapshot.session_snapshot,
            tabline_frame.render_snapshot.client_snapshot.color_index,
            &render_theme,
        ),
        below_tabline_area,
        &mut render_buffer,
    );
    assert_eq!(render_buffer, buffer_before_paint);
}

#[test]
fn a_row_narrower_than_the_mode_tag_clips_the_tag_at_the_right_edge() {
    // 3 cells hold neither block whole: the right block starts at column 0 and
    // keeps its first 3 cells, and the session block gets no room at all.
    let tabline_test_frame =
        build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false);
    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(3));
    assert_eq!(tabline_layout.session_block_width, 0);
    assert_eq!(tabline_layout.right_block_start_column, 0);
    assert!(tabline_layout.visible_tab_spans.is_empty());

    let render_buffer = render_tabline(&tabline_test_frame, 3);
    let rendered_row: String = (0..3)
        .map(|column_index| get_rendered_cell_symbol(&render_buffer, column_index))
        .collect();
    assert_eq!(rendered_row, " LO");
}

#[test]
fn draw_fills_the_whole_row_with_the_bar_background() {
    // The session block and one tab leave the middle empty; every cell
    // of the row still carries the bar background, painted before any text.
    let column_count = 20;
    let render_buffer = render_tabline(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false),
        column_count,
    );
    // Columns 4 to 10 hold the active tab, whose block fills its own cells.
    for column_index in (0..4).chain(11..column_count) {
        assert_eq!(
            render_buffer[(column_index, 0)].bg,
            Color::Rgb(0x00, 0x00, 0x00),
            "col {column_index}"
        );
    }
}

#[test]
fn draw_paints_the_select_tag_when_the_mouse_is_grabbed() {
    let column_count = 20;
    let render_buffer = render_tabline(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, true),
        column_count,
    );
    // " SELECT " fills the row's last 8 cells.
    let mode_tag_start_column = column_count - 8;
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column),
        " "
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 1),
        "S"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 2),
        "E"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 3),
        "L"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 4),
        "E"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 5),
        "C"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 6),
        "T"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 7),
        " "
    );
}

#[test]
fn draw_paints_the_lock_tag_in_locked_mode() {
    let column_count = 20;
    let render_buffer = render_tabline(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Locked, false),
        column_count,
    );
    // " LOCK " fills the row's last 6 cells.
    let mode_tag_start_column = column_count - 6;
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column),
        " "
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 1),
        "L"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 2),
        "O"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 3),
        "C"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 4),
        "K"
    );
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, mode_tag_start_column + 5),
        " "
    );
}

#[test]
fn draw_paints_the_reconnecting_tag_while_the_viewer_has_no_link() {
    let mut tabline_test_frame =
        build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false);
    tabline_test_frame.viewer_chrome.link_status = LinkStatus::Redialing(Reconnecting {
        attempt: 3,
        retry_in_seconds: Some(8),
    });
    // " RECONNECTING (attempt 3, retry in 8s) " fills the row's last 39 cells,
    // and the row is wider than that block by 16 cells.
    let reconnecting_tag_text = " RECONNECTING (attempt 3, retry in 8s) ";
    assert_eq!(
        format_right_block_text(
            tabline_test_frame
                .render_snapshot
                .build_frame_layout(tabline_test_frame.viewer_chrome.clone())
                .get_tabline_inputs()
        ),
        reconnecting_tag_text
    );
    let reconnecting_tag_column_count = get_text_width(reconnecting_tag_text);
    assert_eq!(reconnecting_tag_column_count, 39);
    let column_count = reconnecting_tag_column_count + 16;
    let render_buffer = render_tabline(&tabline_test_frame, column_count);
    let rendered_text: String = (column_count - reconnecting_tag_column_count..column_count)
        .map(|column_index| get_rendered_cell_symbol(&render_buffer, column_index))
        .collect();
    assert_eq!(rendered_text, reconnecting_tag_text);
}

#[test]
fn a_viewer_with_no_mode_on_gets_no_mode_tag() {
    let render_buffer = render_tabline(
        &build_tabline_frame("s", &[("a", true)], None, LockMode::Normal, false),
        24,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 0, 0..24),
        " s   1 a ~         ●  ⧉ "
    );
}

#[test]
fn draw_paints_the_right_scroll_arrow_when_a_tab_is_hidden() {
    let column_count = 14 + TABLINE_BUTTONS_COLUMN_COUNT;
    let render_buffer = render_tabline(
        &build_tabline_frame(
            "s",
            &[("a", true), ("b", false)],
            None,
            LockMode::Normal,
            false,
        ),
        column_count,
    );
    // The second tab is hidden: a "▶" sits one cell left of the notification
    // button.
    let right_arrow_column = column_count - 1 - TABLINE_BUTTONS_COLUMN_COUNT;
    assert_eq!(
        get_rendered_cell_symbol(&render_buffer, right_arrow_column),
        "▶"
    );
    assert_eq!(
        render_buffer[(right_arrow_column, 0)].fg,
        Color::Rgb(0x76, 0x76, 0x76)
    );
    assert!(render_buffer[(right_arrow_column, 0)]
        .modifier
        .contains(Modifier::BOLD));
}

#[test]
fn draw_paints_the_left_scroll_arrow_when_a_tab_is_hidden_left() {
    let render_buffer = render_tabline(
        &build_tabline_frame(
            "s",
            &[("a", true), ("b", false), ("c", false)],
            Some(1),
            LockMode::Locked,
            false,
        ),
        24 + TABLINE_BUTTONS_COLUMN_COUNT,
    );
    // Peeking from index 1 hides tab 0 off the left: "◀" at the strip start,
    // one cell past the session block.
    assert_eq!(get_rendered_cell_symbol(&render_buffer, 4), "◀");
    assert_eq!(render_buffer[(4, 0)].fg, Color::Rgb(0x76, 0x76, 0x76));
    assert!(render_buffer[(4, 0)].modifier.contains(Modifier::BOLD));
    // And the right arrow marks tab 2 hidden off the right.
    assert_eq!(get_rendered_cell_symbol(&render_buffer, 17), "▶");
}

#[test]
fn an_absurdly_long_name_saturates_instead_of_wrapping() {
    // Session and tab names are unbounded strings — a profile file can set one
    // of any length. A name past `u16::MAX` cells measures as `u16::MAX`, which
    // reads as wider than the row rather than wrapping to a small number.
    let oversized_session_name = "x".repeat(usize::from(u16::MAX) + 64);
    assert_eq!(get_text_width(&oversized_session_name), u16::MAX);

    // The solve still answers, and the oversized name claims exactly the 28
    // cells left of ` ● `, ` ⧉ ` and the two buttons — never more
    // than the row.
    let tabline_test_frame = build_tabline_frame(
        &oversized_session_name,
        &[("one", true)],
        None,
        LockMode::Normal,
        false,
    );
    let tabline_layout = solve_tabline_layout(
        &tabline_test_frame,
        RatatuiRect {
            x: 0,
            y: 0,
            width: 34,
            height: 1,
        },
    );
    assert_eq!(tabline_layout.session_block_width, 28);
    assert_eq!(tabline_layout.right_block_start_column, 34);
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert!(tabline_layout.visible_tab_spans.is_empty());
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(tabline_layout.right_scroll_arrow, None);
}

#[test]
fn the_tray_button_glyph_takes_one_cell_also_where_ambiguous_characters_take_two() {
    use unicode_width::UnicodeWidthStr;

    assert_eq!(
        get_text_width(FLOATING_PANE_TRAY_BUTTON_TEXT),
        FLOATING_PANE_TRAY_BUTTON_COLUMN_COUNT
    );
    assert_eq!(UnicodeWidthStr::width("⧉"), 1);
    assert_eq!(UnicodeWidthStr::width_cjk("⧉"), 1);
}

#[test]
fn both_buttons_show_with_no_floating_pane_and_no_notification_and_a_floating_pane_changes_nothing()
{
    let mut tabline_test_frame = build_tabline_frame(
        "s",
        &[("one", true), ("two", false)],
        None,
        LockMode::Normal,
        false,
    );
    // ` s ` takes columns 0 to 2; tabs ` 1 one ~ ` and ` 2 two ~ ` take 9
    // columns each, one apart.
    let tabline_column_count = 25;
    let tabline_area = build_tabline_area(tabline_column_count);
    let tabline_layout_without_float = solve_tabline_layout(&tabline_test_frame, tabline_area);
    let rendered_buttons_without_float = format_rendered_cells(
        &render_tabline(&tabline_test_frame, tabline_column_count),
        0,
        19..tabline_column_count,
    );
    tabline_test_frame
        .render_snapshot
        .session_snapshot
        .floating_panes
        .push(FloatingPane::Minimized {
            floating_pane_id: FloatingPaneId::new(),
            pane_id: PaneId::new(),
            pane_name: None,
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        });

    let tabline_layout_with_float = solve_tabline_layout(&tabline_test_frame, tabline_area);

    // ` ⧉ ` takes the last 3 columns and ` ● ` the 3 before it. The two tabs
    // do not fit, and the strip scrolls with a right arrow before ` ● `.
    for tabline_layout in [&tabline_layout_without_float, &tabline_layout_with_float] {
        assert_eq!(tabline_layout.right_block_start_column, 25);
        assert_eq!(tabline_layout.floating_pane_tray_button_column, Some(22));
        assert_eq!(tabline_layout.notification_button_columns, Some(19..22));
        assert_eq!(tabline_layout.tab_strip_end_column, 19);
        assert_eq!(
            list_tab_spans(tabline_layout),
            vec![build_visible_tab_span(0, 5, 9)]
        );
        assert_eq!(tabline_layout.left_scroll_arrow, None);
        assert_eq!(
            tabline_layout.right_scroll_arrow,
            Some(build_scroll_arrow(18))
        );
    }
    assert_eq!(rendered_buttons_without_float, " ●  ⧉ ");
    assert_eq!(
        format_rendered_cells(
            &render_tabline(&tabline_test_frame, tabline_column_count),
            0,
            19..tabline_column_count
        ),
        " ●  ⧉ "
    );
}

#[test]
fn the_notification_button_glyph_takes_one_cell() {
    use unicode_width::UnicodeWidthStr;

    assert_eq!(
        get_text_width(&format_notification_button_text(NotificationButton {
            unread_entry_count: 0
        })),
        3
    );
    assert_eq!(UnicodeWidthStr::width("●"), 1);
}

#[test]
fn the_notification_button_sits_left_of_the_tray_button_and_ends_the_tabs_there() {
    let mut tabline_test_frame = build_tabline_frame(
        "s",
        &[("one", true), ("two", false)],
        None,
        LockMode::Normal,
        false,
    );
    tabline_test_frame
        .render_snapshot
        .session_snapshot
        .floating_panes
        .push(FloatingPane::Minimized {
            floating_pane_id: FloatingPaneId::new(),
            pane_id: PaneId::new(),
            pane_name: None,
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        });
    tabline_test_frame.viewer_chrome.notification_button = NotificationButton {
        unread_entry_count: 3,
    };
    let tabline_column_count = 25;

    let tabline_layout = solve_tabline_layout(
        &tabline_test_frame,
        build_tabline_area(tabline_column_count),
    );

    // ` ⧉ ` starts at column 22, and ` ●3 ` takes the 4 columns before it.
    // Only the first tab fits before the right arrow.
    assert_eq!(tabline_layout.floating_pane_tray_button_column, Some(22));
    assert_eq!(tabline_layout.notification_button_columns, Some(18..22));
    assert_eq!(tabline_layout.tab_strip_end_column, 18);
    assert_eq!(
        list_tab_spans(&tabline_layout),
        vec![build_visible_tab_span(0, 5, 9)]
    );
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(17))
    );
    assert_eq!(
        format_rendered_cells(
            &render_tabline(&tabline_test_frame, tabline_column_count),
            0,
            18..tabline_column_count
        ),
        " ●3  ⧉ "
    );
}

#[test]
fn the_notification_button_is_reversed_only_while_the_lock_mode_is_notification_center() {
    let mut tabline_test_frame =
        build_tabline_frame("s", &[("one", true)], None, LockMode::Normal, false);
    tabline_test_frame.viewer_chrome.notification_button = NotificationButton {
        unread_entry_count: 0,
    };
    let tabline_column_count = 40;
    let mode_style = compute_mode_style(&Theme::default());
    let find_button_glyph_modifier = |render_buffer: &Buffer| {
        let glyph_column = (0..tabline_column_count)
            .find(|column| render_buffer[(*column, 0)].symbol() == "●")
            .expect("the notification button is drawn");
        render_buffer[(glyph_column, 0)].modifier
    };

    let closed_render_buffer = render_tabline(&tabline_test_frame, tabline_column_count);
    tabline_test_frame.viewer_chrome.notification_center = Some(NotificationCenter {
        scroll_row_offset: 0,
        selected_notification_id: None,
        has_clearable_entries: true,
        has_cleared_entries: false,
        hidden_per_mille: 500,
    });
    let sliding_out_render_buffer = render_tabline(&tabline_test_frame, tabline_column_count);
    tabline_test_frame.viewer_chrome.active_input_mode = Some(LockMode::NotificationCenter);
    let open_render_buffer = render_tabline(&tabline_test_frame, tabline_column_count);

    assert_eq!(
        find_button_glyph_modifier(&closed_render_buffer),
        mode_style.add_modifier
    );
    assert_eq!(
        find_button_glyph_modifier(&sliding_out_render_buffer),
        mode_style.add_modifier
    );
    assert_eq!(
        find_button_glyph_modifier(&open_render_buffer),
        mode_style.add_modifier | Modifier::REVERSED
    );
}

#[test]
fn the_tray_button_is_reversed_only_while_the_lock_mode_is_floating_pane_tray() {
    let mut tabline_test_frame =
        build_tabline_frame("s", &[("one", true)], None, LockMode::Normal, false);
    tabline_test_frame
        .render_snapshot
        .session_snapshot
        .floating_panes
        .push(FloatingPane::Minimized {
            floating_pane_id: FloatingPaneId::new(),
            pane_id: PaneId::new(),
            pane_name: None,
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        });
    let tabline_column_count = 40;
    let mode_style = compute_mode_style(&Theme::default());
    let find_button_glyph_modifier = |render_buffer: &Buffer| {
        let glyph_column = (0..tabline_column_count)
            .find(|column| render_buffer[(*column, 0)].symbol() == "⧉")
            .expect("the tray button is drawn");
        render_buffer[(glyph_column, 0)].modifier
    };

    let closed_render_buffer = render_tabline(&tabline_test_frame, tabline_column_count);
    tabline_test_frame.viewer_chrome.active_input_mode = Some(LockMode::FloatingPaneTray);
    let open_render_buffer = render_tabline(&tabline_test_frame, tabline_column_count);

    assert_eq!(
        find_button_glyph_modifier(&closed_render_buffer),
        mode_style.add_modifier
    );
    assert_eq!(
        find_button_glyph_modifier(&open_render_buffer),
        mode_style.add_modifier | Modifier::REVERSED
    );
}

#[test]
fn a_viewer_with_no_unread_notification_shows_the_button_with_no_count() {
    let tabline_test_frame =
        build_tabline_frame("s", &[("one", true)], None, LockMode::Normal, false);
    let tabline_column_count = 25;

    let tabline_layout = solve_tabline_layout(
        &tabline_test_frame,
        build_tabline_area(tabline_column_count),
    );

    assert_eq!(tabline_layout.notification_button_columns, Some(19..22));
    assert_eq!(tabline_layout.tab_strip_end_column, 19);
    assert_eq!(
        format_rendered_cells(
            &render_tabline(&tabline_test_frame, tabline_column_count),
            0,
            19..22
        ),
        " ● "
    );
}

#[test]
fn a_row_with_no_room_for_the_tray_button_draws_neither_button() {
    // 8 cells hold ` LOCK ` and two more cells: too few for ` ⧉ `, so ` ● `,
    // which sits left of ` ⧉ `, is not drawn either.
    let tabline_test_frame =
        build_tabline_frame("s", &[("one", true)], None, LockMode::Locked, false);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(8));

    assert_eq!(tabline_layout.right_block_start_column, 2);
    assert_eq!(tabline_layout.floating_pane_tray_button_column, None);
    assert_eq!(tabline_layout.notification_button_columns, None);
    assert_eq!(tabline_layout.tab_strip_end_column, 2);
}

// --- client chips -------------------------------------------------------------

/// Make `tabline_test_frame` the frame of the viewer of index
/// `viewer_color_index` with one peer per index of `peer_color_indexes`, in
/// that order, none typing into a pane.
fn set_attached_clients(
    tabline_test_frame: &mut TablineTestFrame,
    viewer_color_index: u32,
    peer_color_indexes: &[u32],
) {
    tabline_test_frame
        .render_snapshot
        .client_snapshot
        .color_index = viewer_color_index;
    tabline_test_frame.render_snapshot.session_snapshot.peers = peer_color_indexes
        .iter()
        .map(|color_index| PeerSnapshot {
            client_id: ClientId::new(),
            color_index: *color_index,
            label: String::new(),
            origin: ClientOrigin::Local { is_same_user: true },
            typed_pane_id: None,
            recent_input_pane_ids: Vec::new(),
        })
        .collect();
}

/// The one-tab frame of session `s` attached by the viewer of index
/// `viewer_color_index` and the peers of `peer_color_indexes`.
fn build_attached_clients_frame(
    viewer_color_index: u32,
    peer_color_indexes: &[u32],
) -> TablineTestFrame {
    let mut tabline_test_frame =
        build_tabline_frame("s", &[("one", true)], None, LockMode::Normal, false);
    set_attached_clients(
        &mut tabline_test_frame,
        viewer_color_index,
        peer_color_indexes,
    );
    tabline_test_frame
}

fn build_client_chip_span(
    color_index: u32,
    is_viewer_chip: bool,
    start_column: u16,
) -> ClientChipSpan {
    ClientChipSpan {
        color_index,
        is_viewer_chip,
        start_column,
    }
}

/// The chips of the viewer of index `0` and the peers of indexes `1` and
/// `2` on an 80-cell row: the buttons sit at `68` and `71`.
fn list_three_chips_at_eighty_columns() -> Vec<ClientChipSpan> {
    vec![
        build_client_chip_span(0, true, 57),
        build_client_chip_span(1, false, 61),
        build_client_chip_span(2, false, 65),
    ]
}

#[test]
fn the_client_chips_sit_left_of_the_buttons_and_end_the_tab_strip_one_cell_before_them() {
    let tabline_test_frame = build_attached_clients_frame(0, &[1, 2]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(74));

    assert_eq!(tabline_layout.right_block_start_column, 74);
    assert_eq!(tabline_layout.floating_pane_tray_button_column, Some(71));
    assert_eq!(tabline_layout.notification_button_columns, Some(68..71));
    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 57,
            client_chip_spans: list_three_chips_at_eighty_columns(),
            hidden_client_mark: None,
        })
    );
    assert_eq!(tabline_layout.tab_strip_end_column, 56);
    assert_eq!(
        format_rendered_cells(&render_tabline(&tabline_test_frame, 74), 0, 56..74),
        "  1   2   3  ●  ⧉ "
    );
}

#[test]
fn a_chip_paints_its_clients_colors_and_the_viewers_own_number_bold_and_underlined() {
    let render_buffer = render_tabline(&build_attached_clients_frame(0, &[1, 2]), 74);
    let theme = Theme::default();

    for (column_index, color_index) in [
        (57, 0),
        (58, 0),
        (59, 0),
        (61, 1),
        (62, 1),
        (63, 1),
        (65, 2),
        (66, 2),
        (67, 2),
    ] {
        let client_color = theme.compute_client_color(color_index);
        assert_eq!(
            (
                render_buffer[(column_index, 0)].fg,
                render_buffer[(column_index, 0)].bg
            ),
            (client_color.text_color, client_color.fill_color),
            "the cell at column {column_index}"
        );
    }
    assert_eq!(
        render_buffer[(58, 0)].modifier,
        Modifier::BOLD | Modifier::UNDERLINED
    );
    for column_index in [57, 59, 61, 62, 63, 65, 66, 67] {
        assert_eq!(render_buffer[(column_index, 0)].modifier, Modifier::empty());
    }
    for column_index in [56, 60, 64] {
        assert_eq!(
            render_buffer[(column_index, 0)].bg,
            Color::from(theme.bar_background_color)
        );
    }
}

#[test]
fn a_two_digit_client_number_widens_its_chip_to_four_cells() {
    let tabline_test_frame = build_attached_clients_frame(11, &[0]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(74));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 60,
            client_chip_spans: vec![
                build_client_chip_span(11, true, 60),
                build_client_chip_span(0, false, 65),
            ],
            hidden_client_mark: None,
        })
    );
    assert_eq!(
        format_rendered_cells(&render_tabline(&tabline_test_frame, 74), 0, 60..68),
        " 12   1 "
    );
}

#[test]
fn chips_past_half_of_the_room_left_of_the_buttons_count_into_the_hidden_client_mark() {
    let tabline_test_frame = build_attached_clients_frame(0, &[1, 2, 3, 4, 5, 6, 7, 8]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(74));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 54,
            client_chip_spans: (0..3_u16)
                .map(|chip_index| build_client_chip_span(
                    u32::from(chip_index),
                    chip_index == 0,
                    54 + 4 * chip_index
                ))
                .collect(),
            hidden_client_mark: Some(HiddenClientMark {
                start_column: 66,
                client_count: 6,
            }),
        })
    );
    assert_eq!(tabline_layout.tab_strip_end_column, 53);
    let render_buffer = render_tabline(&tabline_test_frame, 74);
    assert_eq!(
        format_rendered_cells(&render_buffer, 0, 54..68),
        " 1   2   3  +6"
    );
    let hidden_client_mark_style = compute_scroll_arrow_style(&Theme::default());
    assert_eq!(
        (render_buffer[(66, 0)].fg, render_buffer[(67, 0)].fg),
        (
            hidden_client_mark_style
                .fg
                .expect("the arrow style sets a text color"),
            hidden_client_mark_style
                .fg
                .expect("the arrow style sets a text color")
        )
    );
}

#[test]
fn twelve_cells_of_half_room_draw_two_chips_and_a_mark_for_the_other_three() {
    let tabline_test_frame = build_attached_clients_frame(0, &[1, 2, 3, 4]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(30));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 14,
            client_chip_spans: vec![
                build_client_chip_span(0, true, 14),
                build_client_chip_span(1, false, 18),
            ],
            hidden_client_mark: Some(HiddenClientMark {
                start_column: 22,
                client_count: 3,
            }),
        })
    );
    assert_eq!(
        format_rendered_cells(&render_tabline(&tabline_test_frame, 30), 0, 14..24),
        " 1   2  +3"
    );
}

#[test]
fn the_largest_client_index_takes_a_twelve_cell_chip_and_moves_into_the_mark_when_it_does_not_fit()
{
    let tabline_test_frame = build_attached_clients_frame(0, &[u32::MAX]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(26));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 14,
            client_chip_spans: vec![build_client_chip_span(0, true, 14)],
            hidden_client_mark: Some(HiddenClientMark {
                start_column: 18,
                client_count: 1,
            }),
        })
    );
    assert_eq!(tabline_layout.tab_strip_end_column, 13);
    assert_eq!(
        format_rendered_cells(&render_tabline(&tabline_test_frame, 26), 0, 14..20),
        " 1  +1"
    );
}

#[test]
fn the_hidden_client_mark_takes_the_digits_of_the_clients_without_a_chip() {
    let tabline_test_frame = build_attached_clients_frame(0, &[1, 2, 3, 4, 5, 6, 7, 8, 9]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(18));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 6,
            client_chip_spans: vec![build_client_chip_span(0, true, 6)],
            hidden_client_mark: Some(HiddenClientMark {
                start_column: 10,
                client_count: 9,
            }),
        })
    );
    assert_eq!(tabline_layout.tab_strip_end_column, 5);
    assert_eq!(
        format_rendered_cells(&render_tabline(&tabline_test_frame, 18), 0, 6..12),
        " 1  +9"
    );
}

#[test]
fn a_row_with_room_for_the_mark_alone_draws_the_mark_with_every_client_counted() {
    let tabline_test_frame = build_attached_clients_frame(0, &[1]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(16));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 8,
            client_chip_spans: Vec::new(),
            hidden_client_mark: Some(HiddenClientMark {
                start_column: 8,
                client_count: 2,
            }),
        })
    );
    assert_eq!(tabline_layout.tab_strip_end_column, 7);
    assert_eq!(
        format_rendered_cells(&render_tabline(&tabline_test_frame, 16), 0, 8..10),
        "+2"
    );
}

#[test]
fn a_row_with_no_room_for_the_mark_draws_what_a_lone_client_draws() {
    let tabline_test_frame = build_attached_clients_frame(0, &[1]);
    let lone_client_frame = build_attached_clients_frame(0, &[]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(8));

    assert_eq!(tabline_layout.client_chip_group, None);
    assert_eq!(tabline_layout.tab_strip_end_column, 2);
    assert_eq!(
        render_tabline(&tabline_test_frame, 8),
        render_tabline(&lone_client_frame, 8)
    );
}

#[test]
fn a_lone_client_draws_no_chip_and_its_tab_strip_ends_at_the_buttons() {
    let tabline_test_frame = build_attached_clients_frame(5, &[]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(74));

    assert_eq!(tabline_layout.client_chip_group, None);
    assert_eq!(tabline_layout.tab_strip_end_column, 68);
}

#[test]
fn the_tab_strip_scrolls_inside_the_cells_the_chips_leave() {
    let tab_names_and_activity: Vec<(&str, bool)> = (0..9)
        .map(|tab_metadata_index| ("tab", tab_metadata_index == 0))
        .collect();
    let mut tabline_test_frame =
        build_tabline_frame("s", &tab_names_and_activity, None, LockMode::Normal, false);
    set_attached_clients(&mut tabline_test_frame, 0, &[1, 2]);

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(74));

    assert_eq!(
        tabline_layout.client_chip_group,
        Some(ClientChipGroup {
            start_column: 57,
            client_chip_spans: list_three_chips_at_eighty_columns(),
            hidden_client_mark: None,
        })
    );
    assert_eq!(tabline_layout.tab_strip_end_column, 56);
    assert_eq!(tabline_layout.first_visible_tab_index, 0);
    assert_eq!(tabline_layout.left_scroll_arrow, None);
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(build_scroll_arrow(55))
    );
    let expected_visible_tab_spans: Vec<(usize, u16, u16)> = (0..9_u16)
        .map(|tab_position| {
            build_visible_tab_span(usize::from(tab_position), 5 + 10 * tab_position, 9)
        })
        .take_while(|visible_tab_span| visible_tab_span.1 + visible_tab_span.2 <= 55)
        .collect();
    assert_eq!(list_tab_spans(&tabline_layout), expected_visible_tab_spans);
}

#[test]
fn a_tab_that_holds_a_waiting_pane_draws_a_dot_in_place_of_its_leading_space_at_the_same_width() {
    let quiet_frame = build_tabline_frame(
        "s",
        &[("build", false), ("docs", true)],
        None,
        LockMode::Normal,
        false,
    );
    let mut waiting_frame = build_tabline_frame(
        "s",
        &[("build", false), ("docs", true)],
        None,
        LockMode::Normal,
        false,
    );
    waiting_frame.render_snapshot.session_snapshot.tabs_metadata[0].has_waiting_pane = true;

    let quiet_render_buffer = render_tabline(&quiet_frame, 60);
    let waiting_render_buffer = render_tabline(&waiting_frame, 60);

    assert_eq!(
        format_rendered_cells(&quiet_render_buffer, 0, 4..15),
        " 1 build ~ "
    );
    assert_eq!(
        format_rendered_cells(&waiting_render_buffer, 0, 4..15),
        "● 1 build ~"
    );
    let mark_cell = &waiting_render_buffer[(4, 0)];
    assert_eq!(
        (mark_cell.fg, mark_cell.modifier),
        (Theme::default().attention_border_color, Modifier::BOLD)
    );
    for column_index in 15..60 {
        assert_eq!(
            waiting_render_buffer[(column_index, 0)],
            quiet_render_buffer[(column_index, 0)],
            "column {column_index}"
        );
    }
}

#[test]
fn the_active_tab_draws_its_waiting_dot_in_the_blocks_own_colors() {
    let mut waiting_frame =
        build_tabline_frame("s", &[("build", true)], None, LockMode::Normal, false);
    waiting_frame.render_snapshot.session_snapshot.tabs_metadata[0].has_waiting_pane = true;

    let render_buffer = render_tabline(&waiting_frame, 40);

    assert_eq!(render_buffer[(4, 0)].symbol(), "●");
    assert_eq!(render_buffer[(4, 0)].style(), render_buffer[(6, 0)].style());
}

#[test]
fn a_waiting_tab_hidden_off_a_side_marks_that_sides_arrow() {
    let mut tabline_test_frame = build_tabline_frame(
        "s",
        &[("a", false), ("b", true), ("c", false)],
        Some(1),
        LockMode::Normal,
        false,
    );
    for tab_metadata_index in [0, 2] {
        tabline_test_frame
            .render_snapshot
            .session_snapshot
            .tabs_metadata[tab_metadata_index]
            .has_waiting_pane = true;
    }

    let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(21));
    let render_buffer = render_tabline(&tabline_test_frame, 21);

    assert_eq!(
        tabline_layout.left_scroll_arrow,
        Some(ScrollArrow {
            columns: 4..6,
            has_hidden_waiting_tab: true
        })
    );
    assert_eq!(
        tabline_layout.right_scroll_arrow,
        Some(ScrollArrow {
            columns: 13..15,
            has_hidden_waiting_tab: true
        })
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 0, 0..21),
        " s  ◀● 2 b ~ ●▶ ●  ⧉ "
    );
}

/// The frame of the session `quiet-lake` with one tab per entry of `panes`,
/// each a `(pane name, pane folder)`, the tab `active_tab_index` active.
fn build_labelled_tabs_frame(panes: &[(&str, &str)], active_tab_index: usize) -> TablineTestFrame {
    let tabs: Vec<(&str, bool)> = panes
        .iter()
        .enumerate()
        .map(|(tab_index, (pane_name, _))| (*pane_name, tab_index == active_tab_index))
        .collect();
    let mut tabline_test_frame =
        build_tabline_frame("quiet-lake", &tabs, None, LockMode::Normal, false);
    for (tab_metadata, (_, pane_folder)) in tabline_test_frame
        .render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter_mut()
        .zip(panes)
    {
        tab_metadata.pane_folder = Some((*pane_folder).to_string());
    }
    tabline_test_frame
}

/// The text of each visible tab on a row of `column_count` cells.
fn list_tab_texts(tabline_test_frame: &TablineTestFrame, column_count: u16) -> Vec<String> {
    solve_tabline_layout(tabline_test_frame, build_tabline_area(column_count))
        .visible_tab_spans
        .into_iter()
        .map(|visible_tab_span| visible_tab_span.tab_text)
        .collect()
}

#[test]
fn a_tab_reads_its_number_then_the_name_and_the_folder_of_its_pane() {
    let tabline_test_frame =
        build_labelled_tabs_frame(&[("claude", "~/storefront"), ("vim", "~/api")], 0);

    assert_eq!(
        list_tab_texts(&tabline_test_frame, 80),
        [" 1 claude ~/storefront ", " 2 vim ~/api "]
    );
}

#[test]
fn two_tabs_with_the_same_title_differ_by_their_numbers() {
    let tabline_test_frame = build_labelled_tabs_frame(&[("zsh", "~/api"), ("zsh", "~/api")], 1);

    assert_eq!(
        list_tab_texts(&tabline_test_frame, 80),
        [" 1 zsh ~/api ", " 2 zsh ~/api "]
    );
}

#[test]
fn a_narrow_row_drops_folders_first_then_cuts_titles_down_to_eight_cells() {
    let tabline_test_frame = build_labelled_tabs_frame(
        &[
            ("refactor the checkout", "~/storefront"),
            ("vim", "~/api"),
            ("pnpm dev server", "~/web"),
        ],
        0,
    );
    // 12 cells of the session block and its gap, and 6 of the buttons, leave
    // `row - 19` cells for the tabs.
    assert_eq!(
        list_tab_texts(&tabline_test_frame, 84),
        [
            " 1 refactor the checkout ",
            " 2 vim ~/api ",
            " 3 pnpm dev server ~/web "
        ]
    );
    assert_eq!(
        list_tab_texts(&tabline_test_frame, 62),
        [" 1 refactor … ", " 2 vim ~/api ", " 3 pnpm dev … "]
    );
    assert_eq!(
        list_tab_texts(&tabline_test_frame, 52),
        [" 1 refacto… ", " 2 vim ", " 3 pnpm de… "]
    );
}

#[test]
fn a_pane_with_no_name_titles_its_tab_with_its_folder_and_with_neither_shows_the_number() {
    let mut tabline_test_frame = build_labelled_tabs_frame(&[("", "~/api"), ("", "")], 0);
    tabline_test_frame
        .render_snapshot
        .session_snapshot
        .tabs_metadata[1]
        .pane_folder = None;

    assert_eq!(
        list_tab_texts(&tabline_test_frame, 80),
        [" 1 ~/api ", " 2 "]
    );
}

#[test]
fn sixty_tabs_in_forty_columns_keep_the_active_tab_in_view_with_both_arrows() {
    let panes = vec![("claude", "~/storefront"); 60];
    for active_tab_index in [0, 30, 59] {
        let tabline_test_frame = build_labelled_tabs_frame(&panes, active_tab_index);
        let tabline_layout = solve_tabline_layout(&tabline_test_frame, build_tabline_area(40));

        assert!(
            tabline_layout
                .visible_tab_spans
                .iter()
                .any(|visible_tab_span| visible_tab_span.tab_metadata_index == active_tab_index),
            "tab {active_tab_index}"
        );
        assert_eq!(
            tabline_layout.left_scroll_arrow.is_some(),
            active_tab_index > 0
        );
        assert_eq!(
            tabline_layout.right_scroll_arrow.is_some(),
            active_tab_index < 59
        );
    }
    let tabline_test_frame = build_labelled_tabs_frame(&panes, 30);
    assert_eq!(list_tab_texts(&tabline_test_frame, 40), [" 31 claude "]);
}

/// The session block text of the session `quiet-lake` on the server
/// `server_label` in `session_block_room` cells.
fn build_server_place_text(server_label: &str, session_block_room: u16) -> String {
    format_session_block_text(Some(server_label), "quiet-lake", session_block_room)
}

#[test]
fn a_session_on_a_server_shows_the_server_before_its_name() {
    assert_eq!(build_server_place_text("desk", 68), " desk / quiet-lake ");
}

#[test]
fn the_server_stands_alone_when_both_names_pass_half_of_the_room() {
    // ` desk / quiet-lake ` takes 19 cells.
    assert_eq!(build_server_place_text("desk", 38), " desk / quiet-lake ");
    assert_eq!(build_server_place_text("desk", 37), " desk ");
}

#[test]
fn a_long_server_name_is_cut_to_24_cells() {
    let long_server_label = "workstation-in-the-back-room.example";

    assert_eq!(
        build_server_place_text(long_server_label, 200),
        " workstation-in-the-back… / quiet-lake "
    );
    assert_eq!(
        build_server_place_text(long_server_label, 40),
        " workstation-in-the-back… "
    );
}

#[test]
fn a_wide_server_name_is_cut_between_two_characters() {
    assert_eq!(shorten_to_cell_count("漢字漢字", 8), "漢字漢字");
    assert_eq!(shorten_to_cell_count("漢字漢字", 7), "漢字漢…");
    assert_eq!(shorten_to_cell_count("漢字漢字", 6), "漢字…");
}

#[test]
fn a_40_column_row_shows_the_server_and_the_active_tab() {
    let mut tabline_test_frame = build_tabline_frame(
        "quiet-lake",
        &[("shell", true)],
        None,
        LockMode::Normal,
        false,
    );
    tabline_test_frame.viewer_chrome.server_label = Some("desk".into());

    let render_buffer = render_tabline(&tabline_test_frame, 40);

    assert_eq!(
        format_rendered_cells(&render_buffer, 0, 0..40),
        " desk   1 shell ~                  ●  ⧉ "
    );
}
