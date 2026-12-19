//! Tests for drawing the floating pane tray: its floating chrome and titlebar
//! over the floating panes, one ring per slot with the tile's number and
//! title or the `+ new` text, a title cut with `…` where it does not fit, a
//! tile of a floating pane that holds two panes or more with its pane count
//! `[N]` at the right end and its title fitted before it, the
//! lit, gray, `+ new`, selected and empty styles, the attention style of a
//! tile whose floating pane waits for a person, the title of the tile under
//! the pointer in the titlebar, the tabline button in reverse video while the
//! tray is open, and no cursor under the tray.

use super::*;

use ratatui::layout::{Position, Rect as RatatuiRect};
use ratatui::style::{Color, Modifier};

use koshi_terminal::grid::state::Grid;
use koshi_terminal::style::Style as TerminalStyle;
use koshi_test_support::fixtures::build_cell_rect;

use crate::floating_pane_tray::tests::{
    build_open_tray_viewer_chrome, build_tray_test_render_snapshot, show_tray_test_floating_pane,
    EIGHTY_BY_TWENTY_FOUR_SIZE,
};
use crate::images::ImageRenderMode;
use crate::notification::tests::build_test_notification_view;
use crate::notification::NotificationCenterEntries;
use crate::render::style::compute_mode_style;
use crate::render::tests::{build_floating_pane_slot, build_viewport_area, format_rendered_cells};
use crate::render::{build_frame_geometry, get_cursor_position, render_frame};
use crate::snapshot::{CommittedRegions, GridView, KeymapHints, ViewerChrome};
use koshi_core::geometry::SplitDirection;
use koshi_core::ids::PaneId;
use koshi_layout::mode::LayoutMode;
use koshi_layout::tree::{LayoutNode, SplitNode};
use std::num::NonZeroUsize;

/// A session with floating panes `htop`, shown at `(16, 4)` `48x13`, and
/// `logs`, minimized, on an `80x24` viewport.
fn build_htop_and_logs_render_snapshot() -> RenderSnapshot {
    let mut render_snapshot =
        build_tray_test_render_snapshot(EIGHTY_BY_TWENTY_FOUR_SIZE, &["htop", "logs"]);
    show_tray_test_floating_pane(&mut render_snapshot, 0, build_cell_rect(16, 4, 48, 13));
    render_snapshot
}

/// Paint the rows `drawn_rows` of `render_snapshot` with `viewer_chrome` over
/// the compiled-in region solve of its viewport into `render_buffer`, in the
/// default theme, with placeholder images.
fn render_tray_frame_rows(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: ViewerChrome,
    drawn_rows: DrawnRows<'_>,
    render_buffer: &mut Buffer,
) {
    render_frame(
        &build_frame_geometry(
            render_snapshot,
            &CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0),
            &viewer_chrome,
            build_viewport_area(render_snapshot),
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        drawn_rows,
        render_buffer,
    );
}

/// Paint every row of `render_snapshot` with `viewer_chrome` into a fresh
/// buffer of its viewport's size ([`render_tray_frame_rows`]).
fn render_tray_frame(render_snapshot: &RenderSnapshot, viewer_chrome: ViewerChrome) -> Buffer {
    let mut render_buffer = Buffer::empty(build_viewport_area(render_snapshot));
    render_tray_frame_rows(
        render_snapshot,
        viewer_chrome,
        DrawnRows::Every,
        &mut render_buffer,
    );
    render_buffer
}

/// The foreground and the modifiers of the cell at `(column, row)` in
/// `render_buffer`.
fn get_cell_color_and_modifier(render_buffer: &Buffer, column: u16, row: u16) -> (Color, Modifier) {
    let cell = &render_buffer[(column, row)];
    (cell.fg, cell.modifier)
}

/// The foreground and the modifiers `style` sets.
fn get_style_color_and_modifier(style: Style) -> (Color, Modifier) {
    (
        style.fg.expect("the style sets a foreground"),
        style.add_modifier,
    )
}

#[test]
fn the_open_tray_draws_its_titlebar_its_slots_and_each_tiles_number_and_title() {
    let render_buffer = render_tray_frame(
        &build_htop_and_logs_render_snapshot(),
        build_open_tray_viewer_chrome(0),
    );

    let tray_rows: Vec<String> = (1..11)
        .map(|row_index| format_rendered_cells(&render_buffer, row_index, 5..74))
        .collect();
    assert_eq!(
        tray_rows,
        [
            "┌───────────────────────────────────────────────────────────────────┐",
            "│ htop                                             minimize all  ✕  │",
            "├───────────────────────────────────────────────────────────────────┤",
            "│ ┌ 1 ─────┐ ┌ 2 ─────┐ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ │",
            "│ │ htop   │ │ logs   │ │ + new  │ │        │ │        │ │        │ │",
            "│ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ │",
            "│ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ │",
            "│ │        │ │        │ │        │ │        │ │        │ │        │ │",
            "│ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ │",
            "└───────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn a_tile_of_a_floating_pane_with_several_panes_reads_its_title_and_its_pane_count() {
    let mut render_snapshot = build_tray_test_render_snapshot(
        EIGHTY_BY_TWENTY_FOUR_SIZE,
        &["htop", "logserver", "vim", "zsh"],
    );
    let htop_pane_id =
        show_tray_test_floating_pane(&mut render_snapshot, 0, build_cell_rect(16, 4, 48, 13));
    render_snapshot.session_snapshot.floating_pane_slots[0] = build_floating_pane_slot(
        htop_pane_id,
        &LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(htop_pane_id),
                LayoutNode::Pane(PaneId::new()),
                LayoutNode::Pane(PaneId::new()),
            ],
        )),
        LayoutMode::Tiled,
        build_cell_rect(16, 4, 48, 13),
        false,
    );
    let three_pane_count = NonZeroUsize::new(3).expect("3 is above 0");
    for floating_pane in &mut render_snapshot.session_snapshot.floating_panes[1..3] {
        let FloatingPane::Minimized { pane_count, .. } = floating_pane else {
            panic!("tiles 1 and 2 are minimized");
        };
        *pane_count = three_pane_count;
    }

    let render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));

    assert_eq!(
        format_rendered_cells(&render_buffer, 5, 5..74),
        "│ │htop [3]│ │log… [3]│ │vim  [3]│ │ zsh    │ │ + new  │ │        │ │"
    );
}

#[test]
fn a_title_too_long_for_its_cells_ends_in_an_ellipsis_and_every_tile_keeps_its_number() {
    let mut render_snapshot = build_tray_test_render_snapshot(
        EIGHTY_BY_TWENTY_FOUR_SIZE,
        &[
            "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz0123456789",
            "nginx",
            "a日本語テ",
            "postgres",
            "logserv",
            "untitled",
            "7",
            "8",
            "9",
            "10",
            "11",
            "12",
        ],
    );
    let FloatingPane::Minimized { pane_title, .. } =
        &mut render_snapshot.session_snapshot.floating_panes[5]
    else {
        panic!("every tray test pane starts minimized");
    };
    *pane_title = None;

    let render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));

    let tray_rows: Vec<String> = (1..11)
        .map(|row_index| format_rendered_cells(&render_buffer, row_index, 5..74))
        .collect();
    assert_eq!(
        tray_rows,
        [
            "┌───────────────────────────────────────────────────────────────────┐",
            "│ abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstu…  restore all  ✕  │",
            "├───────────────────────────────────────────────────────────────────┤",
            "│ ┌ 1 ─────┐ ┌ 2 ─────┐ ┌ 3 ─────┐ ┌ 4 ─────┐ ┌ 5 ─────┐ ┌ 6 ─────┐ │",
            "│ │ abcdef…│ │ nginx  │ │ a日 本 … │ │ postgr…│ │ logserv│ │        │ │",
            "│ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ │",
            "│ ┌ 7 ─────┐ ┌ 8 ─────┐ ┌ 9 ─────┐ ┌ 10 ────┐ ┌ 11 ────┐ ┌ 12 ────┐ │",
            "│ │ 7      │ │ 8      │ │ 9      │ │ 10     │ │ 11     │ │ 12     │ │",
            "│ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ │",
            "└───────────────────────────────────────────────────────────────────┘",
        ]
    );
}

#[test]
fn a_closed_tray_draws_nothing_over_the_floating_pane() {
    let render_snapshot = build_htop_and_logs_render_snapshot();
    let open_render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));
    let closed_render_buffer = render_tray_frame(&render_snapshot, ViewerChrome::default());

    // The `htop` box takes screen rows 5 to 17: its strip on row 5, its pane
    // box's top border on row 6 and its content from row 7. The tray's bottom
    // border is row 10.
    assert_eq!(
        format_rendered_cells(&open_render_buffer, 10, 17..21),
        "────"
    );
    assert_eq!(
        format_rendered_cells(&closed_render_buffer, 10, 17..21),
        "    "
    );
    assert_eq!(
        format_rendered_cells(&closed_render_buffer, 5, 16..24),
        " ⣿⣿     "
    );
    assert_eq!(
        format_rendered_cells(&closed_render_buffer, 6, 16..24),
        "┌─── hto"
    );
}

#[test]
fn a_lit_tile_a_gray_tile_the_new_pane_tile_the_selected_ring_and_an_empty_slot_take_their_styles()
{
    let theme = Theme::default();
    let render_buffer = render_tray_frame(
        &build_htop_and_logs_render_snapshot(),
        build_open_tray_viewer_chrome(0),
    );

    // Tile 0 shows `htop`, which the viewer shows, and is selected.
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 9, 5),
        get_style_color_and_modifier(compute_placement_hover_border_style(&theme))
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 7, 4),
        get_style_color_and_modifier(compute_hover_border_style(&theme))
    );
    // Tile 1 shows `logs`, which the viewer minimized.
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 20, 5),
        get_style_color_and_modifier(compute_unfocused_border_style(&theme))
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 18, 4),
        get_style_color_and_modifier(compute_unfocused_border_style(&theme))
    );
    // Slot 2 is the `+ new` tile, lit.
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 31, 5),
        get_style_color_and_modifier(compute_placement_hover_border_style(&theme))
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 29, 4),
        get_style_color_and_modifier(compute_placement_hover_border_style(&theme))
    );
    // Slot 3 shows no tile.
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 40, 4),
        get_style_color_and_modifier(compute_unfocused_border_style(&theme))
    );
    // The tray's ring, its tile title, its label, its close button and its
    // separator.
    for (column, row) in [(5, 1), (7, 2), (60, 2), (70, 2), (30, 3)] {
        assert_eq!(
            get_cell_color_and_modifier(&render_buffer, column, row),
            get_style_color_and_modifier(compute_focused_border_style(&theme)),
            "({column}, {row})"
        );
    }
}

#[test]
fn the_selected_ring_moves_with_the_selected_tile() {
    let theme = Theme::default();
    let render_buffer = render_tray_frame(
        &build_htop_and_logs_render_snapshot(),
        build_open_tray_viewer_chrome(1),
    );

    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 7, 4),
        get_style_color_and_modifier(compute_placement_hover_border_style(&theme))
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 18, 4),
        get_style_color_and_modifier(compute_hover_border_style(&theme))
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 2, 5..15),
        "│ logs    "
    );
}

#[test]
fn the_titlebar_names_the_tile_under_the_pointer_before_the_selected_tile() {
    let mut viewer_chrome = build_open_tray_viewer_chrome(0);
    viewer_chrome.floating_pane_tray = Some(FloatingPaneTray {
        selected_tile_index: 0,
        hovered_tile_index: Some(1),
    });

    let render_buffer = render_tray_frame(&build_htop_and_logs_render_snapshot(), viewer_chrome);

    assert_eq!(
        format_rendered_cells(&render_buffer, 2, 5..15),
        "│ logs    "
    );
}

#[test]
fn every_pane_minimized_reads_restore_all_in_the_titlebar() {
    let render_snapshot =
        build_tray_test_render_snapshot(EIGHTY_BY_TWENTY_FOUR_SIZE, &["htop", "logs"]);

    let render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));

    assert_eq!(
        format_rendered_cells(&render_buffer, 2, 55..74),
        "  restore all  ✕  │"
    );
}

#[test]
fn the_tabline_button_reverses_while_the_tray_is_open() {
    let theme = Theme::default();
    let render_snapshot = build_htop_and_logs_render_snapshot();
    let closed_render_buffer = render_tray_frame(&render_snapshot, ViewerChrome::default());
    let open_render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));

    assert_eq!(
        format_rendered_cells(&closed_render_buffer, 0, 71..80),
        " ⧉  BASE "
    );
    assert_eq!(
        format_rendered_cells(&open_render_buffer, 0, 71..80),
        " ⧉  TRAY "
    );
    assert_eq!(
        get_cell_color_and_modifier(&closed_render_buffer, 72, 0),
        get_style_color_and_modifier(compute_mode_style(&theme))
    );
    assert_eq!(
        get_cell_color_and_modifier(&open_render_buffer, 72, 0),
        get_style_color_and_modifier(compute_mode_style(&theme).add_modifier(Modifier::REVERSED))
    );
}

#[test]
fn a_session_with_no_floating_pane_draws_both_buttons_and_a_tray_of_only_the_new_pane_tile() {
    let render_snapshot = build_tray_test_render_snapshot(EIGHTY_BY_TWENTY_FOUR_SIZE, &[]);

    let closed_render_buffer = render_tray_frame(&render_snapshot, ViewerChrome::default());
    let open_render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));

    assert_eq!(
        format_rendered_cells(&closed_render_buffer, 0, 68..80),
        " ●  ⧉  BASE "
    );
    let tray_rows: Vec<String> = (2..7)
        .map(|row_index| format_rendered_cells(&open_render_buffer, row_index, 5..74))
        .collect();
    assert_eq!(
        tray_rows,
        [
            "│                                                                ✕  │",
            "├───────────────────────────────────────────────────────────────────┤",
            "│ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ ┌────────┐ │",
            "│ │ + new  │ │        │ │        │ │        │ │        │ │        │ │",
            "│ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ └────────┘ │",
        ]
    );
}

#[test]
fn the_cursor_under_the_open_tray_is_hidden_and_shows_once_the_tray_closes() {
    let mut render_snapshot =
        build_tray_test_render_snapshot(EIGHTY_BY_TWENTY_FOUR_SIZE, &["htop"]);
    // The tiled pane's content starts at screen (1, 2): its cursor at row 0,
    // column 20 sits at (21, 2), inside the tray.
    let tiled_pane_snapshot = &mut render_snapshot.pane_snapshots[0];
    tiled_pane_snapshot.terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(20, 78, TerminalStyle::default()),
        0,
    ));
    tiled_pane_snapshot.cursor_snapshot.column_index = 20;
    tiled_pane_snapshot.cursor_snapshot.is_visible = true;
    let committed_regions = CommittedRegions::build_core(EIGHTY_BY_TWENTY_FOUR_SIZE, 0);
    let viewport_area = RatatuiRect::new(0, 0, 80, 24);

    assert_eq!(
        get_cursor_position(&build_frame_geometry(
            &render_snapshot,
            &committed_regions,
            &build_open_tray_viewer_chrome(0),
            viewport_area,
            &Theme::default(),
            &KeymapHints::default()
        )),
        None
    );
    assert_eq!(
        get_cursor_position(&build_frame_geometry(
            &render_snapshot,
            &committed_regions,
            &ViewerChrome::default(),
            viewport_area,
            &Theme::default(),
            &KeymapHints::default()
        )),
        Some(Position::new(21, 2))
    );
}

#[test]
fn each_listed_row_draws_the_open_tray_as_a_frame_of_every_row_and_other_rows_keep_their_cells() {
    let render_snapshot = build_htop_and_logs_render_snapshot();
    let viewer_chrome = build_open_tray_viewer_chrome(0);
    let every_row_buffer = render_tray_frame(&render_snapshot, viewer_chrome.clone());
    let viewport_area = build_viewport_area(&render_snapshot);
    let row_width = usize::from(viewport_area.width);
    let list_row_cells = |render_buffer: &Buffer, row_index: u16| {
        let row_start = usize::from(row_index) * row_width;
        render_buffer.content[row_start..row_start + row_width].to_vec()
    };

    // The tray takes rows 1 to 10: row 2 holds its titlebar, rows 5 and 8
    // the tile titles, and row 12 lies below it.
    for listed_rows in [vec![2], vec![5], vec![3, 4, 10], vec![0, 8, 12], vec![12]] {
        let mut listed_row_buffer = Buffer::empty(viewport_area);
        for stale_cell in &mut listed_row_buffer.content {
            stale_cell.set_symbol("Z");
        }
        let stale_row_cells = list_row_cells(&listed_row_buffer, 0);

        render_tray_frame_rows(
            &render_snapshot,
            viewer_chrome.clone(),
            DrawnRows::Listed(&listed_rows),
            &mut listed_row_buffer,
        );

        for row_index in 0..viewport_area.height {
            let expected_row_cells = if listed_rows.contains(&row_index) {
                list_row_cells(&every_row_buffer, row_index)
            } else {
                stale_row_cells.clone()
            };
            assert_eq!(
                list_row_cells(&listed_row_buffer, row_index),
                expected_row_cells,
                "listed rows {listed_rows:?}, row {row_index}"
            );
        }
    }
}

/// Tile 0 shows `htop`, which the viewer shows and whose pane waits, and is
/// selected. Tile 1 shows `logs`, which the viewer minimized and which waits.
#[test]
fn a_tile_whose_floating_pane_waits_draws_its_text_and_its_unselected_ring_in_the_attention_style()
{
    let theme = Theme::default();
    let mut render_snapshot = build_htop_and_logs_render_snapshot();
    let htop_pane_id = render_snapshot.session_snapshot.floating_pane_slots[0].pane_id;
    render_snapshot
        .pane_snapshots
        .iter_mut()
        .find(|pane_snapshot| pane_snapshot.pane_id == htop_pane_id)
        .expect("the shown floating pane has a pane snapshot")
        .is_waiting = true;
    let FloatingPane::Minimized { is_waiting, .. } =
        &mut render_snapshot.session_snapshot.floating_panes[1]
    else {
        panic!("tile 1 shows a minimized floating pane");
    };
    *is_waiting = true;

    let render_buffer = render_tray_frame(&render_snapshot, build_open_tray_viewer_chrome(0));

    let attention_color_and_modifier =
        get_style_color_and_modifier(compute_attention_border_style(&theme));
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 9, 5),
        attention_color_and_modifier
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 7, 4),
        get_style_color_and_modifier(compute_hover_border_style(&theme))
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 20, 5),
        attention_color_and_modifier
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 18, 4),
        attention_color_and_modifier
    );
    assert_eq!(
        get_cell_color_and_modifier(&render_buffer, 31, 5),
        get_style_color_and_modifier(compute_placement_hover_border_style(&theme))
    );
}
