//! Mouse routing tests, driven through both halves: the viewer answers each
//! event from the frame it painted and the session executes what came back,
//! exactly as the running binary does.
//!
//! Session state is read back through [`Server::build_snapshot`] — the same
//! projection the renderer draws — and viewer state through
//! [`ViewerClient::build_viewer_chrome`].

use super::*;
use crate::runtime::delivery_queue::DeliveryReceiver;
use koshi_core::client::ClientOrigin;
use koshi_core::command::TogglePaneFullscreenArgs;
use koshi_core::event::{Event, PaneCreated, RejectReason};
use koshi_test_support::fixtures::build_new_pane_args;

use std::num::NonZeroU16;
use std::num::NonZeroU64;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use crate::runtime::command::tests::{
    attach_client_through_server, build_floating_new_pane_args, create_floating_pane,
    create_session_with_attached_client,
};
use crate::runtime::pty_inbox::InboxSink;
use crate::runtime::tests::{apply_mouse_actions, build_viewer, dispatch_mouse_input_at_time};
use koshi_client::mouse::{MouseAction, TABLINE_DRAG_CELL_COUNT};
use koshi_client::Client as ViewerClient;
use koshi_config::layer::{PartialKoshiConfig, PartialMouseConfig};
use koshi_config::types::WheelScroll;
use koshi_core::command::{
    ClosePaneArgs, FocusTabArgs, GridPosition, MoveFloatingPaneArgs, NewPaneArgs, NewPanePlacement,
    NewTabArgs, Selection, SelectionKind, TabTarget, WriteToPaneArgs,
};
use koshi_core::command_target::TabReference;
use koshi_core::geometry::{
    Direction, FloatingPaneDimension, FloatingPaneSize, PaneArea, Point, Rect, Size,
};
use koshi_core::ids::SessionId;
use koshi_core::key::{
    BindingModifierFlags, KeyEventKind, KeyIdentity, KeyInput, KeyModifierFlags,
};
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind, ScrollDirection};
use koshi_layout::mode::LayoutMode;
use koshi_pty::error::PtyError;
use koshi_renderer::snapshot::{CommittedRegions, Delivery, PaneInputSequences, ViewerChrome};
use koshi_renderer::{compute_clamped_pane_cell_to_grid, resolve_hit_region, HitRegion};
use koshi_test_support::fake_pty::FakePtyBackend;

fn build_runtime() -> (Server, ClientId) {
    let (server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    (server, client_id)
}

/// The viewer from [`build_viewer`], with its `mouse.wheel` setting on
/// `wheel_scroll`.
fn build_viewer_with_wheel(client_id: ClientId, wheel_scroll: WheelScroll) -> ViewerClient {
    let mut viewer = build_viewer(client_id);
    viewer.apply_config_reading(koshi_config::layer::ViewerConfigReading {
        app_config_reading: koshi_config::layer::ConfigFileReading::Parsed(PartialKoshiConfig {
            mouse: Some(PartialMouseConfig {
                wheel_scroll: Some(wheel_scroll),
                ..PartialMouseConfig::default()
            }),
            ..PartialKoshiConfig::default()
        }),
        ..koshi_config::layer::ViewerConfigReading::default()
    });
    viewer
}

/// One mouse event through [`dispatch_mouse_input_at_time`], timed an hour
/// after the one before: no two presses read as a double click.
fn dispatch_mouse_input(server: &mut Server, viewer: &mut ViewerClient, mouse_input: MouseInput) {
    dispatch_mouse_input_at_time(server, viewer, mouse_input, compute_separated_event_time());
}

/// An instant an hour after the last one this returned. Successive presses
/// never fall inside a click threshold.
fn compute_separated_event_time() -> Instant {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ELAPSED_HOUR_COUNT: AtomicU64 = AtomicU64::new(1);
    let elapsed_hour_count = ELAPSED_HOUR_COUNT.fetch_add(1, Ordering::Relaxed);
    Instant::now() + Duration::from_secs(elapsed_hour_count * 3600)
}

fn build_runtime_with_fake_pty_backend() -> (Server, Arc<FakePtyBackend>, ClientId) {
    build_sized_runtime(Size {
        column_count: 80,
        row_count: 24,
    })
}

/// [`build_runtime_with_fake_pty_backend`] on a viewport of `viewport_size`.
fn build_sized_runtime(viewport_size: Size) -> (Server, Arc<FakePtyBackend>, ClientId) {
    let (inbox_event_sender, runtime_event_receiver) = mpsc::channel();
    let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(inbox_event_sender),
    )));
    let mut server = Server::from_runtime_parts(
        fake_pty_backend.clone(),
        runtime_event_receiver,
        Arc::default(),
    );
    let client_id = create_session_with_attached_client(
        &mut server,
        SessionId::new(),
        viewport_size,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap client");
    (server, fake_pty_backend, client_id)
}

/// The active tab's panes top to bottom, each with the row count the layout
/// solved for it.
fn list_stacked_pane_sizes(server: &Server, client_id: ClientId) -> Vec<(PaneId, u16)> {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let mut stacked_pane_positions: Vec<(u16, PaneId, u16)> = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| {
            (
                pane_slot.outer_rect.origin.row,
                pane_slot.pane_id,
                pane_slot.outer_rect.size.row_count,
            )
        })
        .collect();
    stacked_pane_positions.sort_unstable();
    stacked_pane_positions
        .into_iter()
        .map(|(_, pane_id, row_count)| (pane_id, row_count))
        .collect()
}

/// List the pane row counts from [`list_stacked_pane_sizes`].
fn list_pane_row_counts(pane_sizes: &[(PaneId, u16)]) -> Vec<u16> {
    pane_sizes.iter().map(|&(_, row_count)| row_count).collect()
}

/// The client's single bootstrap pane.
fn get_only_pane_id(server: &Server) -> PaneId {
    *server.live_pane_ids.iter().next().expect("one pane")
}

/// A screen cell inside `pane_id`'s content, with the 1-based pane-local column and
/// row a mouse report would carry for it.
fn find_pane_content_cell(
    server: &Server,
    client_id: ClientId,
    pane_id: PaneId,
) -> (Point, u16, u16) {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let viewport_size = render_snapshot.client_snapshot.viewport_size;
    for row_index in 0..viewport_size.row_count {
        for column_index in 0..viewport_size.column_count {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            if resolve_hit_region(
                render_snapshot.build_frame_layout(ViewerChrome::default()),
                screen_point,
            ) == (HitRegion::PaneContent { pane_id })
            {
                let pane_local_cell = compute_clamped_pane_cell_to_grid(
                    render_snapshot.build_frame_layout(ViewerChrome::default()),
                    pane_id,
                    screen_point,
                    None,
                )
                .expect("local cell");
                return (
                    screen_point,
                    pane_local_cell.column + 1,
                    pane_local_cell.row + 1,
                );
            }
        }
    }
    panic!("no content cell for the pane");
}

fn build_left_press_input(column_index: u16, row_index: u16) -> MouseInput {
    build_mouse_input_at(MouseKind::Press(MouseButton::Left), column_index, row_index)
}

/// The wire action that forwards a left press to `pane_id`'s program at the
/// 1-based pane cell `(pane_column, pane_row)` a mouse report carries.
fn build_wire_left_press(pane_id: PaneId, pane_column: u16, pane_row: u16) -> WireMouseAction {
    WireMouseAction::Forward {
        pane_id,
        mouse_kind: MouseKind::Press(MouseButton::Left),
        modifier_flags: BindingModifierFlags::NONE,
        pane_local_cell: Point {
            column: pane_column - 1,
            row: pane_row - 1,
        },
    }
}

/// A `mouse_kind` event with nothing held at the client cell
/// `(column_index, row_index)`.
fn build_mouse_input_at(mouse_kind: MouseKind, column_index: u16, row_index: u16) -> MouseInput {
    MouseInput {
        mouse_kind,
        position: Point {
            column: column_index,
            row: row_index,
        },
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// Open a new tab with a `NewTab` command from `client_id`'s keybinding.
fn create_tab(server: &mut Server, client_id: ClientId) {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewTab(NewTabArgs::default()),
    );
    let _ = server.dispatch(command_envelope);
}

/// The first cell on the tabline row whose hit region satisfies
/// `region_predicate`, scanning from `minimum_column`.
fn find_tabline_pointer_column(
    server: &Server,
    viewer: &ViewerClient,
    minimum_column: u16,
    region_predicate: impl Fn(HitRegion) -> bool,
) -> u16 {
    let render_snapshot = server
        .build_snapshot(viewer.get_client_id())
        .expect("render snapshot");
    let viewer_chrome = viewer.build_viewer_chrome(
        render_snapshot.client_snapshot.active_tab_id,
        &CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0),
    );
    (minimum_column..render_snapshot.client_snapshot.viewport_size.column_count)
        .find(|&pointer_column| {
            region_predicate(resolve_hit_region(
                render_snapshot.build_frame_layout(viewer_chrome.clone()),
                Point {
                    column: pointer_column,
                    row: 0,
                },
            ))
        })
        .expect("a matching tabline cell")
}

/// Where the viewer's tab strip is scrolled to, for the tab it is showing.
fn get_tabline_offset(server: &Server, viewer: &ViewerClient) -> Option<usize> {
    let render_snapshot = server
        .build_snapshot(viewer.get_client_id())
        .expect("render snapshot");
    viewer
        .build_viewer_chrome(
            render_snapshot.client_snapshot.active_tab_id,
            &CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0),
        )
        .tabline_offset
}

/// Scroll the viewer's tab strip to `target_tab_index` by wheeling over the
/// strip.
fn scroll_tabline_to_index(
    server: &mut Server,
    viewer: &mut ViewerClient,
    target_tab_index: usize,
) {
    // Each wheel tick steps one tab. The walk goes up to tab 0 first, then
    // down to `target_tab_index`, whatever the strip was showing.
    let tab_count = server
        .build_snapshot(viewer.get_client_id())
        .expect("render snapshot")
        .session_snapshot
        .tabs_metadata
        .len();
    for _ in 0..tab_count {
        dispatch_mouse_input(
            server,
            viewer,
            build_wheel_input(ScrollDirection::Up, Point { column: 0, row: 0 }),
        );
    }
    for _ in 0..target_tab_index {
        dispatch_mouse_input(
            server,
            viewer,
            build_wheel_input(ScrollDirection::Down, Point { column: 0, row: 0 }),
        );
    }
    assert_eq!(
        get_tabline_offset(server, viewer),
        Some(target_tab_index),
        "the peek was set up"
    );
}

#[test]
fn clicking_an_inactive_tab_focuses_it_and_clears_the_peek() {
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id); // overflow the 80-column strip
    }
    let mut viewer = build_viewer(client_id);

    // Peek from tab 0, then click that (now inactive) tab. Tab 0 is on the
    // strip whatever width the generated session and tab names render at.
    scroll_tabline_to_index(&mut server, &mut viewer, 0);
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let first_tab_id = render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter()
        .find(|tab_metadata| tab_metadata.tab_index == 0)
        .expect("a first tab")
        .tab_id;
    let pointer_column = find_tabline_pointer_column(&server, &viewer, 0, |region| {
        region
            == HitRegion::Tab {
                tab_id: first_tab_id,
            }
    });

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(pointer_column, 0),
    );

    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    assert_eq!(
        render_snapshot.client_snapshot.active_tab_id, first_tab_id,
        "clicked tab is active"
    );
    assert_eq!(
        get_tabline_offset(&server, &viewer),
        None,
        "peek cleared on switch"
    );
}

#[test]
fn a_tab_switch_by_any_route_reveals_the_new_tab() {
    // The peek belongs to the tab it was made on: a switch driven from
    // anywhere — here a `focus-tab` command, not a click — reveals the new tab.
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id);
    }
    let mut viewer = build_viewer(client_id);
    scroll_tabline_to_index(&mut server, &mut viewer, 3);

    let first_tab_id = server
        .build_snapshot(client_id)
        .expect("render snapshot")
        .session_snapshot
        .tabs_metadata
        .iter()
        .find(|tab_metadata| tab_metadata.tab_index == 0)
        .expect("a first tab")
        .tab_id;
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Tab(TabReference::TabId(first_tab_id)),
            client_id: Some(client_id),
        }),
    );
    let _ = server.dispatch(command_envelope);

    assert_eq!(
        get_tabline_offset(&server, &viewer),
        None,
        "the peek did not survive"
    );
}

#[test]
fn clicking_the_right_scroll_arrow_peeks_one_tab_toward_the_end() {
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id); // overflow the 80-column strip
    }
    let mut viewer = build_viewer(client_id);
    scroll_tabline_to_index(&mut server, &mut viewer, 0);

    let pointer_column = find_tabline_pointer_column(&server, &viewer, 0, |region| {
        region == HitRegion::TablineScrollRight
    });

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(pointer_column, 0),
    );

    assert_eq!(get_tabline_offset(&server, &viewer), Some(1));
}

#[test]
fn wheel_over_the_tabline_steps_the_offset() {
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id);
    }
    let mut viewer = build_viewer(client_id);
    scroll_tabline_to_index(&mut server, &mut viewer, 0);

    let pointer_column = find_tabline_pointer_column(&server, &viewer, 0, |region| {
        matches!(
            region,
            HitRegion::Tab { .. } | HitRegion::TablineScrollRight
        )
    });

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(
            ScrollDirection::Down,
            Point {
                column: pointer_column,
                row: 0,
            },
        ),
    );

    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(1),
        "wheel down steps one tab"
    );
}

#[test]
fn a_wheel_off_the_tabline_row_does_not_scroll_it() {
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id);
    }
    let mut viewer = build_viewer(client_id);
    scroll_tabline_to_index(&mut server, &mut viewer, 2);

    // Row 10 is pane content, not the tabline.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(
            ScrollDirection::Down,
            Point {
                column: 40,
                row: 10,
            },
        ),
    );

    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(2),
        "offset unchanged off-row"
    );
}

#[test]
fn motion_and_non_left_buttons_leave_state_untouched() {
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id);
    }
    let mut viewer = build_viewer(client_id);
    scroll_tabline_to_index(&mut server, &mut viewer, 2);

    // Buttonless motion over the tabline scrolls nothing and begins no drag.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Motion,
            position: Point { column: 5, row: 0 },
            modifier_flags: BindingModifierFlags::NONE,
        },
    );
    // A right press over a tab is neither a focus nor a scroll.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Press(MouseButton::Right),
            position: Point { column: 5, row: 0 },
            modifier_flags: BindingModifierFlags::NONE,
        },
    );

    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(2),
        "ignored events do not scroll"
    );

    // No drag began: a left drag now scrolls nothing either.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(5 + TABLINE_DRAG_CELL_COUNT as u16, 0),
    );
    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(2),
        "ignored events begin no drag"
    );
}

#[test]
fn dragging_scrolls_from_the_anchor_and_release_ends_it() {
    let (mut server, client_id) = build_runtime();
    for _ in 0..30 {
        create_tab(&mut server, client_id);
    }
    let mut viewer = build_viewer(client_id);
    scroll_tabline_to_index(&mut server, &mut viewer, 2);

    // Press a bare tabline cell far enough along the row that a two-step drag
    // to its left stays on screen.
    let anchor_column = find_tabline_pointer_column(
        &server,
        &viewer,
        2 * TABLINE_DRAG_CELL_COUNT as u16,
        |region| region == HitRegion::Tabline,
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(anchor_column, 0),
    );

    // Drag left by two steps' worth of cells: scroll two tabs toward the end.
    let pointer_column = anchor_column - 2 * TABLINE_DRAG_CELL_COUNT as u16;
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(pointer_column, 0),
    );
    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(4),
        "two steps past anchor 2"
    );

    // Release ends the drag, leaving the scrolled offset.
    dispatch_mouse_input(&mut server, &mut viewer, build_left_release_input());
    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(4),
        "offset stays after release"
    );

    // A drag after release with no press behind it scrolls nothing.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(anchor_column + 2 * TABLINE_DRAG_CELL_COUNT as u16, 0),
    );
    assert_eq!(
        get_tabline_offset(&server, &viewer),
        Some(4),
        "release ended the drag"
    );
}

fn build_left_drag_input(column_index: u16, row_index: u16) -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Drag(MouseButton::Left),
        position: Point {
            column: column_index,
            row: row_index,
        },
        modifier_flags: BindingModifierFlags::NONE,
    }
}

fn build_left_release_input() -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Release(MouseButton::Left),
        position: Point { column: 0, row: 0 },
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// Split the focused pane in the runtime's default direction (Right), leaving
/// the tab with two side-by-side panes and a vertical border between them.
fn split_focused_pane(server: &mut Server, client_id: ClientId) {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(build_new_pane_args()),
    );
    let _ = server.dispatch(command_envelope);
}

/// The solved width, in columns, of `pane_id`'s box in `client_id`'s current frame.
fn get_pane_column_count(server: &Server, client_id: ClientId, pane_id: PaneId) -> u16 {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .find(|pane_slot| pane_slot.pane_id == pane_id)
        .expect("pane in layout")
        .outer_rect
        .size
        .column_count
}

/// A cell on the vertical divider between two side-by-side panes: the left/right
/// border nearest the horizontal center, which is the shared divider and not
/// the pane area's outer frame at either edge. Panics if the frame has no
/// vertical border.
fn find_vertical_border(server: &Server, client_id: ClientId) -> (Point, PaneId, Direction) {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let viewport_size = render_snapshot.client_snapshot.viewport_size;
    let row_index = viewport_size.row_count / 2;
    let center_column = viewport_size.column_count / 2;
    let mut nearest_border: Option<(u16, PaneId, Direction)> = None;
    for column_index in 0..viewport_size.column_count {
        if let HitRegion::PaneBorder {
            pane_id,
            side: border_side,
            ..
        } = resolve_hit_region(
            render_snapshot.build_frame_layout(ViewerChrome::default()),
            Point {
                column: column_index,
                row: row_index,
            },
        ) {
            if matches!(border_side, Direction::Left | Direction::Right)
                && nearest_border.is_none_or(|(border_column, ..)| {
                    center_column.abs_diff(column_index) < center_column.abs_diff(border_column)
                })
            {
                nearest_border = Some((column_index, pane_id, border_side));
            }
        }
    }
    let (border_column, pane_id, border_side) =
        nearest_border.expect("a vertical pane border in the frame");
    (
        Point {
            column: border_column,
            row: row_index,
        },
        pane_id,
        border_side,
    )
}

/// Compute the column `cell_count` cells outward from `border_column` for a
/// vertical `border_side`.
fn compute_outward_column(border_side: Direction, border_column: u16, cell_count: u16) -> u16 {
    match border_side {
        Direction::Right => border_column + cell_count,
        Direction::Left => border_column - cell_count,
        unexpected_direction => panic!("expected a vertical border, got {unexpected_direction:?}"),
    }
}

/// Compute the column `cell_count` cells inward from `border_column` for a
/// vertical `border_side`.
fn compute_inward_column(border_side: Direction, border_column: u16, cell_count: u16) -> u16 {
    match border_side {
        Direction::Right => border_column - cell_count,
        Direction::Left => border_column + cell_count,
        unexpected_direction => panic!("expected a vertical border, got {unexpected_direction:?}"),
    }
}

/// The far viewport edge on a border's outward side: a drag there grows the
/// grabbed pane by more than its neighbor can ever donate.
fn compute_outward_edge_column(border_side: Direction, viewport_column_count: u16) -> u16 {
    match border_side {
        Direction::Right => viewport_column_count - 1,
        Direction::Left => 0,
        unexpected_direction => panic!("expected a vertical border, got {unexpected_direction:?}"),
    }
}

#[test]
fn dragging_a_vertical_border_resizes_the_grabbed_pane_live() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_vertical_border(&server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_outward_column(border_side, border_cell.column, 3),
            border_cell.row,
        ),
    );

    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count + 3,
        "the grabbed pane grew by the three cells dragged toward its border"
    );
}

#[test]
fn a_shrink_drag_tracks_the_pointer_cell_for_cell() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_vertical_border(&server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );

    // Drag three cells inward to shrink the pane.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_inward_column(border_side, border_cell.column, 3),
            border_cell.row,
        ),
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count - 3,
        "the grabbed pane shrank by the three cells dragged inward"
    );

    // One more cell inward from the new pointer position shrinks by exactly one
    // more: the anchor followed the pointer.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_inward_column(border_side, border_cell.column, 4),
            border_cell.row,
        ),
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count - 4,
        "the second drag shrinks one cell, tracking the pointer"
    );
}

#[test]
fn a_release_ends_the_resize_drag_so_a_new_drag_does_nothing() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_vertical_border(&server, client_id);
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_outward_column(border_side, border_cell.column, 2),
            border_cell.row,
        ),
    );
    let column_count_after_drag = get_pane_column_count(&server, client_id, pane_id);

    dispatch_mouse_input(&mut server, &mut viewer, build_left_release_input());

    // With no resize drag in progress, a stray drag resizes nothing.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_outward_column(border_side, border_cell.column, 6),
            border_cell.row,
        ),
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        column_count_after_drag,
        "no resize drag is in progress, so the pointer move is ignored"
    );
}

#[test]
fn a_fast_over_drag_fills_to_the_wall_then_reverses_at_once() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_vertical_border(&server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);
    let viewport_column_count = server
        .build_snapshot(client_id)
        .unwrap()
        .client_snapshot
        .viewport_size
        .column_count;

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );

    // One big jump past the wall grows the pane as far as the neighbor can
    // donate.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_outward_edge_column(border_side, viewport_column_count),
            border_cell.row,
        ),
    );
    let grown_column_count = get_pane_column_count(&server, client_id, pane_id);
    assert_eq!(
        initial_column_count, 40,
        "the split starts even, 40 columns each"
    );
    assert_eq!(
        grown_column_count, 76,
        "the jump grew the pane by every column the neighbor could donate"
    );

    // Pointer still further out: the neighbor is already at its minimum, the
    // anchor sits at the wall, and nothing more moves.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_outward_edge_column(border_side, viewport_column_count),
            border_cell.row,
        ),
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        grown_column_count,
        "held at the wall while the pointer overshoots"
    );

    // Reverse straight back to the original border cell: the anchor held at the
    // wall, and the pane shrinks back with no dead zone.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(border_cell.column, border_cell.row),
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count,
        "a reverse drag returns the border to where it started, no lag"
    );
}

/// Split the focused pane downward, leaving the tab with a top and bottom pane
/// and a horizontal border between them.
fn split_focused_downward(server: &mut Server, client_id: ClientId) {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_reference: None,
                direction: Direction::Down,
            },
            ..build_new_pane_args()
        }),
    );
    let _ = server.dispatch(command_envelope);
}

/// The solved row count of `pane_id`'s box in `client_id`'s current frame.
fn get_pane_row_count(server: &Server, client_id: ClientId, pane_id: PaneId) -> u16 {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .find(|pane_slot| pane_slot.pane_id == pane_id)
        .expect("pane in layout")
        .outer_rect
        .size
        .row_count
}

/// A cell on the horizontal divider between a top and bottom pane: the up/down
/// border nearest the vertical center, which is the shared divider and not the
/// outer frame. Panics if the frame has no horizontal border.
fn find_horizontal_border(server: &Server, client_id: ClientId) -> (Point, PaneId, Direction) {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let viewport_size = render_snapshot.client_snapshot.viewport_size;
    let column_index = viewport_size.column_count / 2;
    let center_row = viewport_size.row_count / 2;
    let mut nearest_border: Option<(u16, PaneId, Direction)> = None;
    for row_index in 1..viewport_size.row_count - 1 {
        if let HitRegion::PaneBorder {
            pane_id,
            side: border_side,
            ..
        } = resolve_hit_region(
            render_snapshot.build_frame_layout(ViewerChrome::default()),
            Point {
                column: column_index,
                row: row_index,
            },
        ) {
            if matches!(border_side, Direction::Up | Direction::Down)
                && nearest_border.is_none_or(|(border_row, ..)| {
                    center_row.abs_diff(row_index) < center_row.abs_diff(border_row)
                })
            {
                nearest_border = Some((row_index, pane_id, border_side));
            }
        }
    }
    let (border_row, pane_id, border_side) =
        nearest_border.expect("a horizontal pane border in the frame");
    (
        Point {
            column: column_index,
            row: border_row,
        },
        pane_id,
        border_side,
    )
}

/// Compute the row `cell_count` cells outward from `border_row` for a horizontal
/// `border_side`.
fn compute_outward_row(border_side: Direction, border_row: u16, cell_count: u16) -> u16 {
    match border_side {
        Direction::Down => border_row + cell_count,
        Direction::Up => border_row - cell_count,
        unexpected_direction => {
            panic!("expected a horizontal border, got {unexpected_direction:?}")
        }
    }
}

/// The rightmost vertical border in the frame: the pane area's outer right
/// frame, which has no neighbor on its outward side.
fn find_outer_vertical_frame(server: &Server, client_id: ClientId) -> (Point, PaneId, Direction) {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let viewport_size = render_snapshot.client_snapshot.viewport_size;
    let row_index = viewport_size.row_count / 2;
    let mut rightmost_border: Option<(u16, PaneId, Direction)> = None;
    for column_index in 0..viewport_size.column_count {
        if let HitRegion::PaneBorder {
            pane_id,
            side: border_side,
            ..
        } = resolve_hit_region(
            render_snapshot.build_frame_layout(ViewerChrome::default()),
            Point {
                column: column_index,
                row: row_index,
            },
        ) {
            if matches!(border_side, Direction::Left | Direction::Right)
                && rightmost_border.is_none_or(|(border_column, ..)| column_index > border_column)
            {
                rightmost_border = Some((column_index, pane_id, border_side));
            }
        }
    }
    let (border_column, pane_id, border_side) =
        rightmost_border.expect("a vertical pane border in the frame");
    (
        Point {
            column: border_column,
            row: row_index,
        },
        pane_id,
        border_side,
    )
}

#[test]
fn dragging_a_horizontal_border_resizes_the_grabbed_pane_live() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_downward(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_horizontal_border(&server, client_id);
    let initial_row_count = get_pane_row_count(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            border_cell.column,
            compute_outward_row(border_side, border_cell.row, 3),
        ),
    );

    assert_eq!(
        get_pane_row_count(&server, client_id, pane_id),
        initial_row_count + 3,
        "the grabbed pane grew by the three rows dragged toward its border"
    );
}

#[test]
fn grabbing_the_outer_frame_starts_no_resize() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_outer_vertical_frame(&server, client_id);
    assert_eq!(
        border_side,
        Direction::Right,
        "the rightmost frame is a right border"
    );
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    // The outer frame sits at the tab edge and cannot move: grabbing it starts
    // no resize drag.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );

    // A drag inward after that changes nothing either.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(border_cell.column - 3, border_cell.row),
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count,
        "grabbing the terminal's outer edge resizes nothing"
    );
}

#[test]
fn grabbing_the_frame_of_a_fullscreen_pane_starts_no_resize() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);
    let (_, pane_id, _) = find_vertical_border(&server, client_id);
    let tiled_column_count = get_pane_column_count(&server, client_id, pane_id);

    // Zoom the focused pane: its border ring is now the outer frame, while the
    // tiled tree underneath still has a hidden neighbor to its side.
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::TogglePaneFullscreen(TogglePaneFullscreenArgs::default()),
    );
    let _ = server.dispatch(command_envelope);
    let active_tab_id = server
        .get_client_mut(client_id)
        .unwrap()
        .get_active_tab_id();
    let fullscreen_pane_id = server.find_typed_pane(client_id).expect("a focused pane");

    // Grab the zoomed pane's right frame edge and drag inward: no divider is
    // visible under a zoom, no resize begins, the zoom stands, and the hidden
    // tiled layout is untouched.
    let (border_cell, _, _) = find_vertical_border(&server, client_id);
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(border_cell.column - 3, border_cell.row),
    );
    assert_eq!(
        server
            .get_client_mut(client_id)
            .unwrap()
            .get_layout_mode(active_tab_id),
        LayoutMode::Fullscreen {
            focused_pane_id: fullscreen_pane_id,
        },
        "no resize was dispatched, so the client's zoom stands"
    );

    // Toggle back out: the tiled layout is exactly as it was.
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::TogglePaneFullscreen(TogglePaneFullscreenArgs::default()),
    );
    let _ = server.dispatch(command_envelope);
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        tiled_column_count,
        "the hidden tiled layout was not mutated by the drag"
    );
}

#[test]
fn a_click_in_the_focused_pane_forwards_a_report_when_the_program_asks() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    // The program turns on normal tracking with SGR encoding.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(screen_point.column, screen_point.row),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes()],
        "the click in the focused pane is forwarded as an SGR report"
    );
}

#[test]
fn a_click_forwards_nothing_when_the_program_wants_no_mouse() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(screen_point.column, screen_point.row),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "a pane in no mouse mode receives nothing"
    );
}

#[test]
fn a_press_drag_release_gesture_forwards_each_event() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    // Button-event tracking reports drags; SGR encoding.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(screen_point.column, screen_point.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(screen_point.column, screen_point.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Release(MouseButton::Left),
            position: screen_point,
            modifier_flags: BindingModifierFlags::NONE,
        },
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes(),
            format!("\x1b[<32;{pane_column};{pane_row}M").into_bytes(),
            format!("\x1b[<0;{pane_column};{pane_row}m").into_bytes(),
        ],
        "press, then drag with the motion bit, then release with a lowercase m"
    );
}

#[test]
fn a_drag_reports_the_cell_it_moved_to_with_the_column_and_row_the_right_way_round() {
    // Every other forwarding test presses `find_pane_content_cell`, which is the
    // pane's top-left content cell — column 1, row 1. This one moves three
    // columns across and one row down, where a swapped pair reads `4;2` as
    // `2;4`.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    // Button-event tracking reports drags; SGR encoding.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (start_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(start_point.column, start_point.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(start_point.column + 3, start_point.row + 1),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes(),
            format!("\x1b[<32;{};{}M", pane_column + 3, pane_row + 1).into_bytes(),
        ],
        "the drag reports the cell it moved to, column first"
    );
}

#[test]
fn a_mouse_select_gesture_over_a_mouse_aware_program_forwards_nothing() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    // Button-event tracking would report a bare drag; SGR encoding.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    // Grab the mouse for koshi selection, the way the binding does; the viewer
    // reads the change off the frame it applies before the next event.
    let _ = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::ToggleMouseSelect,
    ));
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mouse_gesture = |mouse_kind| MouseInput {
        mouse_kind,
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    };

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        mouse_gesture(MouseKind::Press(MouseButton::Left)),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        mouse_gesture(MouseKind::Drag(MouseButton::Left)),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        mouse_gesture(MouseKind::Release(MouseButton::Left)),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "in mouse-select mode the gesture is koshi's selection; the program is sent nothing"
    );
}

#[test]
fn a_forwarded_press_is_written_only_to_a_pane_that_asked_for_the_mouse() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    let (_, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);

    // The program asked for no mouse: nothing is written.
    let pane_local_cell = Point {
        column: pane_column - 1,
        row: pane_row - 1,
    };
    server.forward_mouse_to_pane_with_input_sequence(
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        BindingModifierFlags::NONE,
        pane_local_cell,
        None,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "a pane in no mouse mode receives nothing"
    );

    // Normal tracking with SGR encoding: the press is written.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.forward_mouse_to_pane_with_input_sequence(
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        BindingModifierFlags::NONE,
        pane_local_cell,
        None,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes()],
        "the press reached the program"
    );

    // The pane refuses the bytes: nothing is recorded.
    fake_pty_backend.fail_writes_on(pane_id, PtyError::UnknownPane { pane_id });
    server.forward_mouse_to_pane_with_input_sequence(
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        BindingModifierFlags::NONE,
        pane_local_cell,
        None,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes()],
        "the refused press left no record"
    );
}

/// A tab whose only viewer reports [`PaneArea::Starving`] has no effective
/// size: every pane is suppressed, and a press on the cell that held the
/// pane's content reaches no program.
#[test]
fn a_click_from_a_starving_sole_viewer_forwards_nothing() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    // Read the cell off the layout while the client still sizes the tab.
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        Some(PaneArea::Starving),
        false,
        None,
    );
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input_at_time(
        &mut server,
        &mut viewer,
        build_left_press_input(screen_point.column, screen_point.row),
        compute_separated_event_time(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_bare_move_forwards_only_in_any_motion_mode() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    let (screen_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);
    let motion_input = MouseInput {
        mouse_kind: MouseKind::Motion,
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    };

    // Normal tracking does not report motion: the move forwards nothing.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    dispatch_mouse_input(&mut server, &mut viewer, motion_input);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "normal tracking ignores a bare move"
    );

    // Any-motion tracking reports it: no-button 3 + motion bit 32 = 35.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1003h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    dispatch_mouse_input(&mut server, &mut viewer, motion_input);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<35;{pane_column};{pane_row}M").into_bytes()],
        "any-motion tracking reports the move"
    );
}

#[test]
fn a_captured_release_is_re_stamped_to_the_pressed_button() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);

    // A right press captures the gesture (button 2).
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Press(MouseButton::Right),
            position: screen_point,
            modifier_flags: BindingModifierFlags::NONE,
        },
    );
    // The terminal reports the release as the left button (a stand-in); it must
    // still reach the program as a right release, matching the press.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Release(MouseButton::Left),
            position: screen_point,
            modifier_flags: BindingModifierFlags::NONE,
        },
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            format!("\x1b[<2;{pane_column};{pane_row}M").into_bytes(),
            format!("\x1b[<2;{pane_column};{pane_row}m").into_bytes(),
        ],
        "the release re-stamps to button 2, not the reported left button 0"
    );
}

#[test]
fn a_drag_with_no_captured_press_is_dropped() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    // A drag arrives without a press to capture the gesture (a release with no
    // matching press is the orphan-release case) — nothing is forwarded.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(screen_point.column, screen_point.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Release(MouseButton::Left),
            position: screen_point,
            modifier_flags: BindingModifierFlags::NONE,
        },
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "a gesture with no captured press forwards nothing"
    );
}

#[test]
fn a_captured_drag_that_leaves_the_pane_clamps_to_its_edge() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    // Press inside the pane to capture the gesture, then drag far past its top-
    // left corner (0, 0 is the tabline row, outside the pane); the captured drag
    // clamps to the pane's first cell.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(screen_point.column, screen_point.row),
    );
    dispatch_mouse_input(&mut server, &mut viewer, build_left_drag_input(0, 0));

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes")
            .last()
            .expect("a drag"),
        &b"\x1b[<32;1;1M".to_vec(),
        "the drag clamps to the pane's top-left cell (1, 1)"
    );
}

#[test]
fn border_resize_off_leaves_a_border_press_inert() {
    let (mut server, client_id) = build_runtime();
    // The setting is the viewer's own: the viewer is built on it.
    let mut viewer = build_viewer(client_id);
    viewer.apply_config_reading(koshi_config::layer::ViewerConfigReading {
        app_config_reading: koshi_config::layer::ConfigFileReading::Parsed(PartialKoshiConfig {
            mouse: Some(PartialMouseConfig {
                can_resize_pane_border: Some(false),
                ..PartialMouseConfig::default()
            }),
            ..PartialKoshiConfig::default()
        }),
        ..koshi_config::layer::ViewerConfigReading::default()
    });
    split_focused_pane(&mut server, client_id);

    let (border_cell, pane_id, border_side) = find_vertical_border(&server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_cell.column, border_cell.row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(
            compute_outward_column(border_side, border_cell.column, 3),
            border_cell.row,
        ),
    );

    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count,
        "with border resize disabled, a border drag changes nothing"
    );
}

#[test]
fn a_click_on_an_unfocused_pane_focuses_it_rather_than_forwarding() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    split_focused_pane(&mut server, client_id);
    let focused_pane_id = server.find_typed_pane(client_id).expect("a focused pane");

    // The other pane in the split is not focused, and its program turns mouse
    // reporting on.
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let other_pane_id = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| pane_slot.pane_id)
        .find(|&pane_id| pane_id != focused_pane_id)
        .expect("a second pane");
    server.handle_pty_output(
        other_pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, other_pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(screen_point.column, screen_point.row),
    );

    assert_eq!(
        server.find_typed_pane(client_id),
        Some(other_pane_id),
        "the click moved focus"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(other_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "the first click only focuses; it is not forwarded"
    );
}

/// A wheel event at a screen cell.
fn build_wheel_input(direction: ScrollDirection, screen_point: Point) -> MouseInput {
    MouseInput {
        mouse_kind: MouseKind::Scroll(direction),
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    }
}

/// The scrollback view offset for `pane_id` as seen by `client_id`.
fn get_pane_scroll_offset(server: &Server, client_id: ClientId, pane_id: PaneId) -> usize {
    server
        .list_sessions()
        .values()
        .next()
        .unwrap()
        .clients
        .get_client_by_id(client_id)
        .unwrap()
        .get_scroll_offset(pane_id)
}

/// Whether `client_id` has a highlight in `pane_id`.
fn has_pane_highlight(server: &Server, client_id: ClientId, pane_id: PaneId) -> bool {
    server
        .list_sessions()
        .values()
        .next()
        .unwrap()
        .clients
        .get_client_by_id(client_id)
        .unwrap()
        .get_selection(pane_id)
        .is_some()
}

/// The pane the viewer's pointer is marked as hovering over.
fn find_hovered_pane_id(server: &Server, viewer: &ViewerClient) -> Option<PaneId> {
    let render_snapshot = server
        .build_snapshot(viewer.get_client_id())
        .expect("render snapshot");
    viewer
        .build_viewer_chrome(
            render_snapshot.client_snapshot.active_tab_id,
            &CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0),
        )
        .hovered_pane_id
}

/// Fill `pane_id`'s scrollback by printing `line_count` lines of `x`.
fn feed_pane_scrollback(server: &mut Server, pane_id: PaneId, line_count: usize) {
    for _line_index in 0..line_count {
        server.handle_pty_output(pane_id, b"x\r\n", SystemTime::UNIX_EPOCH, Instant::now());
    }
}

/// Put a highlight in `pane_id`, as a drag would.
fn set_pane_highlight(server: &mut Server, client_id: ClientId, pane_id: PaneId) {
    server.get_client_mut(client_id).unwrap().set_selection(
        pane_id,
        Selection {
            selection_kind: SelectionKind::Character,
            anchor: GridPosition {
                row_index: 0,
                column_index: 0,
            },
            cursor: GridPosition {
                row_index: 0,
                column_index: 4,
            },
        },
    );
}

#[test]
fn a_wheel_over_a_plain_pane_scrolls_its_scrollback() {
    let (mut server, client_id) = build_runtime();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    // `scroll_lines` defaults to 3: one wheel up moves the view three lines.
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        3,
        "wheel up scrolls"
    );
    assert_eq!(
        get_tabline_offset(&server, &viewer),
        None,
        "the pane wheel leaves the tab strip alone"
    );
}

#[test]
fn a_wheel_down_returns_the_view_toward_live() {
    let (mut server, client_id) = build_runtime();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    let mut viewer = build_viewer(client_id);
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        6,
        "two ups, six lines"
    );

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Down, screen_point),
    );
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        3,
        "a wheel down walks the view back three lines"
    );
}

#[test]
fn a_wheel_with_a_highlight_up_scrolls_and_keeps_the_highlight() {
    let (mut server, client_id) = build_runtime();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    set_pane_highlight(&mut server, client_id, pane_id);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        3,
        "a highlighted view still scrolls on the wheel"
    );
    assert!(
        has_pane_highlight(&server, client_id, pane_id),
        "the wheel holds the highlight; it does not clear it"
    );
}

#[test]
fn a_wheel_over_a_mouse_reporting_pane_forwards_a_report() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    // The program turns on normal tracking with SGR encoding.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    // Wheel up is SGR button 64; the program gets it, and koshi does not scroll.
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<64;{pane_column};{pane_row}M").into_bytes()],
        "the wheel is forwarded as a mouse report"
    );
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        0,
        "a mouse-reporting pane keeps its own scrollback still"
    );
}

#[test]
fn a_wheel_on_the_alternate_screen_with_alternate_scroll_sends_arrow_keys() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    // Enter the alternate screen and turn alternate-scroll on, with no mouse mode.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[A\x1b[A\x1b[A".to_vec()],
        "wheel up becomes three up-arrows under default cursor keys"
    );

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Down, screen_point),
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes")
            .last()
            .expect("a write"),
        &b"\x1b[B\x1b[B\x1b[B".to_vec(),
        "wheel down becomes three down-arrows"
    );
}

#[test]
fn alternate_scroll_uses_application_cursor_keys_when_the_program_asks() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    // Alternate screen, alternate-scroll on, application cursor keys on.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h\x1b[?1h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1bOA\x1bOA\x1bOA".to_vec()],
        "application cursor keys send the SS3 form ESC O A"
    );
}

#[test]
fn the_ignore_wheel_config_does_nothing_over_a_plain_pane() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    // The setting is the viewer's own: the viewer is built on it.
    let mut viewer = build_viewer_with_wheel(client_id, WheelScroll::Ignore);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        0,
        "the ignore setting leaves the view where it is"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "the ignore setting forwards nothing either"
    );
}

#[test]
fn a_horizontal_wheel_does_not_scroll_the_scrollback() {
    let (mut server, client_id) = build_runtime();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Left, screen_point),
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        0,
        "a horizontal wheel leaves the vertical scrollback view alone"
    );
}

#[test]
fn a_move_marks_the_hovered_pane_and_clears_it_off_a_pane() {
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Motion,
            position: screen_point,
            modifier_flags: BindingModifierFlags::NONE,
        },
    );
    assert_eq!(
        find_hovered_pane_id(&server, &viewer),
        Some(pane_id),
        "a move over pane content marks it hovered"
    );

    // Row 0 is the tabline, not a pane.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        MouseInput {
            mouse_kind: MouseKind::Motion,
            position: Point { column: 0, row: 0 },
            modifier_flags: BindingModifierFlags::NONE,
        },
    );
    assert_eq!(
        find_hovered_pane_id(&server, &viewer),
        None,
        "a move onto chrome clears the hover"
    );
}

#[test]
fn a_wheel_scrolls_the_pane_under_the_pointer_not_the_focused_one() {
    let (mut server, client_id) = build_runtime();
    split_focused_pane(&mut server, client_id);
    let focused_pane_id = server.find_typed_pane(client_id).expect("a focused pane");
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let other_pane_id = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| pane_slot.pane_id)
        .find(|&pane_id| pane_id != focused_pane_id)
        .expect("a second pane");

    feed_pane_scrollback(&mut server, other_pane_id, 40);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, other_pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, other_pane_id),
        3,
        "the pane under the pointer scrolls"
    );
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, focused_pane_id),
        0,
        "the focused pane is left alone"
    );
}

#[test]
fn a_wheel_over_a_pane_border_scrolls_the_focused_pane() {
    let (mut server, client_id) = build_runtime();
    split_focused_pane(&mut server, client_id);
    let focused_pane_id = server.find_typed_pane(client_id).expect("a focused pane");
    feed_pane_scrollback(&mut server, focused_pane_id, 40);

    // The divider between the two panes is chrome, not pane content: a wheel
    // there has no pane under the pointer and falls to the focused pane.
    let (border_cell, _, _) = find_vertical_border(&server, client_id);
    let mut viewer = build_viewer(client_id);
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, border_cell),
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, focused_pane_id),
        3,
        "a wheel over chrome scrolls the focused pane"
    );
}

#[test]
fn a_wheel_over_an_unfocused_mouse_app_forwards_to_that_pane() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    split_focused_pane(&mut server, client_id);
    let focused_pane_id = server.find_typed_pane(client_id).expect("a focused pane");
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let other_pane_id = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| pane_slot.pane_id)
        .find(|&pane_id| pane_id != focused_pane_id)
        .expect("a second pane");

    // The unfocused pane's program wants the mouse: normal tracking, SGR.
    server.handle_pty_output(
        other_pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, pane_column, pane_row) =
        find_pane_content_cell(&server, client_id, other_pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    // Wheel up is SGR button 64; it reaches the pane under the pointer even
    // though that pane is unfocused, and the focused pane gets nothing.
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(other_pane_id)
            .expect("writes"),
        vec![format!("\x1b[<64;{pane_column};{pane_row}M").into_bytes()],
        "the wheel forwards to the unfocused pane under the pointer"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "the focused pane receives nothing"
    );
}

#[test]
fn a_highlight_holds_the_view_even_over_a_mouse_reporting_program() {
    // The frame carries whether this client has a highlight in the pane, and a
    // highlight outranks the program's mouse mode: koshi scrolls its own view
    // and the program is told nothing.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    set_pane_highlight(&mut server, client_id, pane_id);
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        3,
        "the highlighted view scrolls"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "the program receives no report"
    );
}

#[test]
fn a_forwarded_wheel_is_dropped_when_the_program_turned_the_mouse_off() {
    // The viewer decides from the frame it painted, which can name a pane whose
    // program has since stopped asking for the mouse. The session re-reads the
    // live mode when it writes and drops the wheel event.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);
    let wheel_input = build_wheel_input(ScrollDirection::Up, screen_point);
    let mouse_frame = crate::runtime::tests::build_mouse_frame(
        server.build_snapshot(client_id).expect("render snapshot"),
        &viewer,
    );
    let mouse_action = viewer.handle_mouse_wheel(wheel_input, &mouse_frame);
    assert_eq!(
        mouse_action,
        Some(MouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Scroll(ScrollDirection::Up),
            modifier_flags: BindingModifierFlags::NONE,
            pane_local_cell: Point { column: 0, row: 0 },
        }),
        "the painted frame still said the program wanted the mouse"
    );

    // The program turns mouse reporting off between that frame and the write.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000l",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.forward_mouse_to_pane_with_input_sequence(
        client_id,
        pane_id,
        MouseKind::Scroll(ScrollDirection::Up),
        BindingModifierFlags::NONE,
        Point { column: 0, row: 0 },
        None,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "nothing is written to a program that no longer wants the mouse"
    );
}

#[test]
fn alternate_scroll_arrows_follow_the_cursor_key_mode_at_the_moment_they_are_written() {
    // DECCKM (`?1`) is read when the arrows are written, not when the frame the
    // viewer decided from was painted.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);
    let mouse_frame = crate::runtime::tests::build_mouse_frame(
        server.build_snapshot(client_id).expect("render snapshot"),
        &viewer,
    );
    let mouse_action = viewer.handle_mouse_wheel(
        build_wheel_input(ScrollDirection::Up, screen_point),
        &mouse_frame,
    );
    assert_eq!(
        mouse_action,
        Some(MouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: true,
            arrow_count: 3,
        })
    );

    // The program switches to application cursor keys before the write.
    server.handle_pty_output(pane_id, b"\x1b[?1h", SystemTime::UNIX_EPOCH, Instant::now());
    server.write_alternate_scroll_arrows_with_input_sequence(client_id, pane_id, true, 3, None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1bOA\x1bOA\x1bOA".to_vec()],
        "the SS3 form the live mode asks for, not the frame's"
    );
}

#[test]
fn arrow_keys_are_dropped_when_the_pane_left_the_alternate_screen_before_the_write() {
    // The viewer decides from the frame it painted, which can name a pane whose
    // program has since left the alternate screen.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);
    let mouse_frame = crate::runtime::tests::build_mouse_frame(
        server.build_snapshot(client_id).expect("render snapshot"),
        &viewer,
    );
    let mouse_action = viewer.handle_mouse_wheel(
        build_wheel_input(ScrollDirection::Up, screen_point),
        &mouse_frame,
    );
    assert_eq!(
        mouse_action,
        Some(MouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: true,
            arrow_count: 3,
        }),
        "the painted frame still said the pane was on the alternate screen"
    );

    // The program leaves the alternate screen before the write.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049l",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.write_alternate_scroll_arrows_with_input_sequence(client_id, pane_id, true, 3, None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "nothing is written to a pane that is back on the primary screen"
    );
}

#[test]
fn the_mouse_write_methods_do_nothing_for_a_pane_that_is_gone() {
    // The viewer names a pane off a frame it painted, which can name one the
    // session has since released. Each write method does nothing for it.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let live_pane_id = get_only_pane_id(&server);
    let missing_pane_id = PaneId::new();

    let view_top_row_index = server.scroll_pane_view(client_id, missing_pane_id, true, 3);
    server.forward_mouse_to_pane_with_input_sequence(
        client_id,
        missing_pane_id,
        MouseKind::Scroll(ScrollDirection::Up),
        BindingModifierFlags::NONE,
        Point { column: 5, row: 5 },
        None,
    );
    server.write_alternate_scroll_arrows_with_input_sequence(
        client_id,
        missing_pane_id,
        true,
        3,
        None,
    );
    let applied_cell_count = server.drag_resize(client_id, missing_pane_id, Direction::Right, 1, 3);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(missing_pane_id)
            .expect_err("no write log"),
        PtyError::UnknownPane {
            pane_id: missing_pane_id,
        },
        "a missing pane was never opened, so it has no write log"
    );
    assert_eq!(
        view_top_row_index, None,
        "a missing pane reports no top row"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(live_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "nothing landed on the live pane instead"
    );
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, missing_pane_id),
        0,
        "no view was stored for a missing pane"
    );
    assert_eq!(applied_cell_count, 0, "no border of a missing pane moved");
}

#[test]
fn a_zero_line_notch_sends_no_arrow_keys() {
    // `mouse.scroll_lines 0` reaches
    // `write_alternate_scroll_arrows_with_input_sequence` as a count
    // of zero.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    server.write_alternate_scroll_arrows_with_input_sequence(client_id, pane_id, true, 0, None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "a zero-line notch sends no arrows at all"
    );
}

#[test]
fn arrows_whose_bytes_would_pass_the_pane_input_limit_write_nothing() {
    // An arrow is 3 bytes here. A count that overflows the byte count, and the
    // smallest count whose bytes pass the limit, are refused before anything is
    // allocated for them.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    server.write_alternate_scroll_arrows_with_input_sequence(
        client_id,
        pane_id,
        true,
        usize::MAX,
        None,
    );
    server.write_alternate_scroll_arrows_with_input_sequence(
        client_id,
        pane_id,
        true,
        MAX_QUEUED_PANE_INPUT_BYTE_COUNT / 3 + 1,
        None,
    );
    server.write_alternate_scroll_arrows_with_input_sequence(client_id, pane_id, false, 768, None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[B".repeat(768)],
        "only the count inside the limit is written"
    );
}

#[test]
fn a_one_line_notch_sends_one_arrow() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    server.write_alternate_scroll_arrows_with_input_sequence(client_id, pane_id, false, 1, None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[B".to_vec()],
        "a one-line notch sends exactly one down-arrow"
    );
}

#[test]
fn a_scroll_of_a_pane_on_the_alternate_screen_stores_no_offset() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    // Enter the alternate screen. `scroll_pane_view` is called directly, with
    // no viewer deciding anything first.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let view_top_row_index = server.scroll_pane_view(client_id, pane_id, true, 5);

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        0,
        "a pane on the alternate screen stores no offset"
    );
    // 40 lines through a 20-row pane push 21 into history: the primary
    // screen's live view starts at line 21.
    assert_eq!(
        view_top_row_index,
        Some(21),
        "the answer is the live top row"
    );
}

#[test]
fn a_scroll_for_a_client_the_session_does_not_hold_moves_nothing() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    let unattached_client_id = ClientId::new();

    let view_top_row_index = server.scroll_pane_view(unattached_client_id, pane_id, true, 5);

    // A client with no record has no stored offset and reads the live top
    // row: 40 lines through a 20-row pane push 21 into history.
    assert_eq!(
        view_top_row_index,
        Some(21),
        "the unattached client is answered the live top row"
    );
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        0,
        "and the session's own client's view did not move"
    );
}

#[test]
fn a_wheel_on_the_alternate_screen_without_alternate_scroll_stores_no_offset() {
    let (mut server, client_id) = build_runtime();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    // Enter the alternate screen with neither mouse mode nor alt-scroll (?1007):
    // a full-screen app that ignores the wheel.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);
    let mut viewer = build_viewer(client_id);

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, screen_point),
    );

    // The alternate screen keeps no scrollback: the wheel stores no offset.
    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        0,
        "a wheel on the alternate screen leaves the primary offset at 0"
    );
}

/// A screen cell that is chrome, not any pane's content — a pane border, the
/// status line, or a gap — where a wheel falls through to the focused pane.
fn find_chrome_cell(server: &Server, client_id: ClientId) -> Point {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let viewport_size = render_snapshot.client_snapshot.viewport_size;
    for row_index in 0..viewport_size.row_count {
        for column_index in 0..viewport_size.column_count {
            let screen_point = Point {
                column: column_index,
                row: row_index,
            };
            if matches!(
                resolve_hit_region(
                    render_snapshot.build_frame_layout(ViewerChrome::default()),
                    screen_point
                ),
                HitRegion::PaneBorder { .. } | HitRegion::Statusline | HitRegion::None
            ) {
                return screen_point;
            }
        }
    }
    panic!("no chrome cell in the render frame");
}

#[test]
fn a_wheel_over_chrome_reaches_the_focused_mouse_app() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    // The focused pane's program wants the mouse: normal tracking, SGR.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    // A wheel over chrome (no pane under the pointer) goes to the focused pane,
    // clamped to its edge, instead of being dropped.
    let chrome_point = find_chrome_cell(&server, client_id);
    let mut viewer = build_viewer(client_id);
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_wheel_input(ScrollDirection::Up, chrome_point),
    );

    assert_eq!(
        chrome_point,
        Point { column: 0, row: 1 },
        "the first chrome cell is the pane's own left border"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<64;1;1M".to_vec()],
        "an SGR wheel-up report (button 64), clamped to the pane's first cell"
    );
}

#[test]
fn a_forward_decided_from_a_stale_frame_writes_nothing_once_tracking_is_off() {
    // The viewer answers from the frame it last painted, which can be one event
    // out of date. Here the program turns mouse reporting off after that frame
    // was painted and before the press is applied. The session reads the live
    // level at the moment of the write: the program that stopped asking gets
    // nothing.
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let mut viewer = build_viewer(client_id);
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (screen_point, _, _) = find_pane_content_cell(&server, client_id, pane_id);

    let mouse_frame = crate::runtime::tests::build_mouse_frame(
        server.build_snapshot(client_id).expect("render snapshot"),
        &viewer,
    );
    let press_input = build_left_press_input(screen_point.column, screen_point.row);
    let mouse_actions =
        viewer.handle_mouse(press_input, &mouse_frame, compute_separated_event_time());
    assert_eq!(
        mouse_actions,
        vec![MouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Press(MouseButton::Left),
            modifier_flags: BindingModifierFlags::NONE,
            pane_local_cell: Point { column: 0, row: 0 },
        }],
        "the frame said the program wanted the mouse"
    );

    // The program turns reporting off; no frame is painted in between.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000l",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    apply_mouse_actions(&mut server, &mut viewer, &mouse_frame, mouse_actions);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "the live level, not the painted one, decides what is written"
    );
}

/// Stack a second pane onto the focused one. The tab holds one stack whose
/// members share a rect: the active member shows its content and the other
/// collapses to a one-row header strip.
fn stack_pane_onto_focused(server: &mut Server, client_id: ClientId) {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Stacked {
                source_pane_id: None,
                tab_reference: None,
            },
            ..build_new_pane_args()
        }),
    );
    let _ = server.dispatch(command_envelope);
}

/// A border cell of a drawn pane that sits right against a collapsed stack
/// member's header strip. Panics if the frame has no such cell.
fn find_border_against_stack_header(server: &Server, client_id: ClientId) -> Point {
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    let viewport_size = render_snapshot.client_snapshot.viewport_size;
    let hit_region_at = |screen_point: Point| {
        resolve_hit_region(
            render_snapshot.build_frame_layout(ViewerChrome::default()),
            screen_point,
        )
    };
    let column_index = viewport_size.column_count / 2;
    for row_index in 1..viewport_size.row_count - 1 {
        let HitRegion::PaneBorder {
            side: border_side, ..
        } = hit_region_at(Point {
            column: column_index,
            row: row_index,
        })
        else {
            continue;
        };
        let adjacent_region = match border_side {
            Direction::Up => hit_region_at(Point {
                column: column_index,
                row: row_index - 1,
            }),
            Direction::Down => hit_region_at(Point {
                column: column_index,
                row: row_index + 1,
            }),
            _ => continue,
        };
        if matches!(adjacent_region, HitRegion::StackHeader { .. }) {
            return Point {
                column: column_index,
                row: row_index,
            };
        }
    }
    panic!("no pane border against a stack header");
}

#[test]
fn grabbing_the_border_against_a_collapsed_stack_member_starts_no_resize() {
    // A collapsed stack member is drawn as a one-row header strip with no
    // content area. A press on the border against it begins no drag.
    let (mut server, client_id) = build_runtime();
    let mut viewer = build_viewer(client_id);
    stack_pane_onto_focused(&mut server, client_id);

    let border_cell = find_border_against_stack_header(&server, client_id);
    let mouse_frame = crate::runtime::tests::build_mouse_frame(
        server.build_snapshot(client_id).expect("render snapshot"),
        &viewer,
    );

    let press_mouse_actions = viewer.handle_mouse(
        build_left_press_input(border_cell.column, border_cell.row),
        &mouse_frame,
        compute_separated_event_time(),
    );
    assert_eq!(
        press_mouse_actions,
        Vec::new(),
        "the header strip is no neighbor to resize against, so the press \
         begins no drag"
    );

    let drag_mouse_actions = viewer.handle_mouse(
        build_left_drag_input(border_cell.column, border_cell.row + 3),
        &mouse_frame,
        compute_separated_event_time(),
    );
    assert_eq!(
        drag_mouse_actions,
        Vec::new(),
        "with no drag under way the pointer asks for no border move"
    );
}

/// The runtime, its fake PTY backend, a client, and that client's own
/// subscriber queue — the queue a mouse round's answer lands on.
fn build_server_with_mouse_event_queue() -> (Server, Arc<FakePtyBackend>, ClientId, DeliveryReceiver)
{
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let (mouse_event_queue, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    (server, fake_pty_backend, client_id, mouse_event_queue)
}

/// Every mouse answer waiting on `mouse_event_queue`, in order, as its round id
/// and its list. Render frames and other events are left out.
fn list_mouse_answers(mouse_event_queue: &DeliveryReceiver) -> Vec<(u64, Vec<MouseAnswer>)> {
    mouse_event_queue
        .try_iter()
        .filter_map(|delivery| match delivery {
            Delivery::MouseAnswer {
                request_id,
                mouse_answers,
            } => Some((request_id, mouse_answers)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_mouse_write_command_records_its_input_sequence_for_the_frame() {
    let (mut server, fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    let input_sequence = NonZeroU64::new(11).expect("nonzero");

    server.run_client_mouse_with_input_sequence(
        client_id,
        12,
        vec![WireMouseAction::Command(Box::new(Command::WriteToPane(
            WriteToPaneArgs {
                pane_id: Some(pane_id),
                pane_input_bytes: b"mouse".to_vec(),
            },
        )))],
        Some(input_sequence),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes")
            .concat(),
        b"mouse".to_vec()
    );
    server.push_frames(Instant::now());
    let frame = mouse_event_queue
        .try_iter()
        .find_map(|delivery| match delivery {
            Delivery::Frame(frame) => Some(frame),
            _ => None,
        })
        .expect("frame");
    let input_sequences = frame
        .pane_snapshots
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .and_then(|pane| pane.input_sequences);
    assert_eq!(
        input_sequences,
        Some(PaneInputSequences {
            taken_input_sequence: Some(input_sequence),
            settled_input_sequence: None,
            prompt_input_sequence: None,
        })
    );
}

/// The program can print its prompt before the write returns to the session.
#[test]
fn a_prompt_read_as_the_pane_gets_an_input_names_that_input() {
    type WriteInput = fn(&mut Server, ClientId, PaneId, NonZeroU64);
    let input_sequence = NonZeroU64::new(11).expect("nonzero");
    let writers: [(&str, WriteInput); 5] = [
        ("a key", |server, client_id, _, input_sequence| {
            server.handle_key_inputs(
                client_id,
                &[KeyInput {
                    key: KeyIdentity::Key(Key::Named(NamedKey::Enter)),
                    key_event_kind: KeyEventKind::Press,
                    shifted_key: None,
                    base_layout_key: None,
                    associated_text: String::new(),
                    modifier_flags: KeyModifierFlags::NONE,
                    input_sequence: Some(input_sequence),
                }],
            );
        }),
        ("a paste", |server, client_id, _, input_sequence| {
            server.handle_host_paste_with_input_sequence(client_id, "ls", Some(input_sequence));
        }),
        (
            "a mouse report",
            |server, client_id, pane_id, input_sequence| {
                server.forward_mouse_to_pane_with_input_sequence(
                    client_id,
                    pane_id,
                    MouseKind::Press(MouseButton::Left),
                    BindingModifierFlags::NONE,
                    Point { column: 5, row: 5 },
                    Some(input_sequence),
                );
            },
        ),
        (
            "wheel arrows",
            |server, client_id, pane_id, input_sequence| {
                server.write_alternate_scroll_arrows_with_input_sequence(
                    client_id,
                    pane_id,
                    true,
                    3,
                    Some(input_sequence),
                );
            },
        ),
        (
            "a mouse command",
            |server, client_id, pane_id, input_sequence| {
                server.run_client_mouse_with_input_sequence(
                    client_id,
                    12,
                    vec![WireMouseAction::Command(Box::new(Command::WriteToPane(
                        WriteToPaneArgs {
                            pane_id: Some(pane_id),
                            pane_input_bytes: b"mouse".to_vec(),
                        },
                    )))],
                    Some(input_sequence),
                );
            },
        ),
    ];
    for (input_name, write_input) in writers {
        let (mut server, fake_pty_backend, client_id, mouse_event_queue) =
            build_server_with_mouse_event_queue();
        let pane_id = get_only_pane_id(&server);
        // Mouse reports, then the alternate screen with wheel arrows.
        server.handle_pty_output(
            pane_id,
            b"\x1b[?1000h\x1b[?1006h\x1b[?1049h\x1b[?1007h",
            SystemTime::UNIX_EPOCH,
            Instant::now(),
        );

        write_input(&mut server, client_id, pane_id, input_sequence);

        let written_at = *fake_pty_backend
            .list_pane_write_instants(pane_id)
            .expect("the pane is known")
            .last()
            .unwrap_or_else(|| panic!("{input_name} writes to the pane"));
        server.handle_pty_output(
            pane_id,
            b"\x1b]133;B\x07",
            SystemTime::UNIX_EPOCH,
            written_at,
        );
        server.push_frames(Instant::now());
        let prompt_input_sequence = mouse_event_queue
            .try_iter()
            .filter_map(|delivery| match delivery {
                Delivery::Frame(frame) => Some(frame),
                _ => None,
            })
            .last()
            .expect("a frame")
            .pane_snapshots
            .iter()
            .find(|pane_snapshot| pane_snapshot.pane_id == pane_id)
            .and_then(|pane_snapshot| pane_snapshot.input_sequences)
            .and_then(|input_sequences| input_sequences.prompt_input_sequence);
        assert_eq!(prompt_input_sequence, Some(input_sequence), "{input_name}");
    }
}

#[test]
fn a_round_holding_one_scroll_answers_with_the_line_the_view_landed_on() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);

    server.run_client_mouse_with_input_sequence(
        client_id,
        7,
        vec![WireMouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 5,
        }],
        None,
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        5,
        "the view moved five lines into history"
    );
    // A zero-line `scroll_pane_view` reads the same line back without moving
    // the view.
    let view_top_row_index = server.scroll_pane_view(client_id, pane_id, true, 0);
    // 40 lines through a 20-row pane push 21 into history: the live view's
    // top row is line 21, and five lines up is line 16.
    assert_eq!(view_top_row_index, Some(16));
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            7,
            vec![MouseAnswer::Scrolled {
                pane_id,
                top_row_number: view_top_row_index,
            }],
        )],
        "the round is answered with the line the scroll landed on"
    );
}

#[test]
fn a_round_holding_one_border_move_answers_with_the_cells_it_took() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    server.run_client_mouse_with_input_sequence(
        client_id,
        8,
        vec![WireMouseAction::Resize {
            pane_id,
            border_side: Direction::Right,
            resize_step: 1,
            requested_cell_count: 3,
        }],
        None,
    );

    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count + 3,
        "the border moved three cells"
    );
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            8,
            vec![MouseAnswer::Resized {
                pane_id,
                border_side: Direction::Right,
                resize_step: 1,
                applied_cell_count: 3,
            }]
        )],
        "the answer names the border it moved and the cells it really took"
    );
}

#[test]
fn a_round_holding_one_forward_writes_the_report_and_answers_with_an_empty_list() {
    let (mut server, fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    // The program turns on normal tracking with SGR encoding.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (_, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);

    server.run_client_mouse_with_input_sequence(
        client_id,
        9,
        vec![build_wire_left_press(pane_id, pane_column, pane_row)],
        None,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes()],
        "the press reached the program as an SGR report"
    );
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(9, Vec::new())],
        "a forward reports nothing, and the round is still answered"
    );
}

#[test]
fn a_round_holding_one_alternate_scroll_writes_the_arrows_and_answers_with_an_empty_list() {
    let (mut server, fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    // Enter the alternate screen and turn alternate-scroll on.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        10,
        vec![WireMouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: true,
            arrow_count: 3,
        }],
        None,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[A\x1b[A\x1b[A".to_vec()],
        "wheel up became three up-arrows under default cursor keys"
    );
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(10, Vec::new())],
        "arrows report nothing, and the round is still answered"
    );
}

#[test]
fn a_round_holding_one_command_runs_it_and_answers_with_an_empty_list() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let count_tabs = |server: &Server| {
        server
            .build_snapshot(client_id)
            .expect("render snapshot")
            .session_snapshot
            .tabs_metadata
            .len()
    };
    assert_eq!(count_tabs(&server), 1, "the session starts on one tab");

    server.run_client_mouse_with_input_sequence(
        client_id,
        11,
        vec![WireMouseAction::Command(Box::new(Command::NewTab(
            NewTabArgs::default(),
        )))],
        None,
    );

    assert_eq!(count_tabs(&server), 2, "the command the round carried ran");
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(11, Vec::new())],
        "a command reports nothing, and the round is still answered"
    );
}

#[test]
fn a_round_that_reports_nothing_is_still_answered() {
    let (mut server, fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (_, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);
    let forward_mouse_action = build_wire_left_press(pane_id, pane_column, pane_row);

    server.run_client_mouse_with_input_sequence(
        client_id,
        12,
        vec![forward_mouse_action.clone(), forward_mouse_action],
        None,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes(),
            format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes(),
        ],
        "both presses reached the program"
    );
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(12, Vec::new())],
        "exactly one answer, holding an empty list"
    );
}

#[test]
fn a_round_with_no_actions_is_still_answered() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();

    server.run_client_mouse_with_input_sequence(client_id, 15, Vec::new(), None);

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(15, Vec::new())],
        "an empty round is answered with an empty list"
    );
}

#[test]
fn the_answers_follow_the_order_of_the_actions_that_reported() {
    let (mut server, fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);
    feed_pane_scrollback(&mut server, pane_id, 40);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (_, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    server.run_client_mouse_with_input_sequence(
        client_id,
        13,
        vec![
            WireMouseAction::Scroll {
                pane_id,
                is_scrolling_up: true,
                scroll_line_count: 5,
            },
            build_wire_left_press(pane_id, pane_column, pane_row),
            WireMouseAction::Resize {
                pane_id,
                border_side: Direction::Right,
                resize_step: 1,
                requested_cell_count: 3,
            },
        ],
        None,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes()],
        "the forward in the middle of the round still reached the program"
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count + 3,
        "the border move at the end of the round still ran"
    );
    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            13,
            vec![
                MouseAnswer::Scrolled {
                    pane_id,
                    top_row_number: Some(16),
                },
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Right,
                    resize_step: 1,
                    applied_cell_count: 3,
                },
            ]
        )],
        "the scroll and the border move answer in that order; the forward is silent"
    );
}

#[test]
fn a_client_with_no_subscription_is_answered_nothing() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    feed_pane_scrollback(&mut server, pane_id, 40);
    // Another client's queue, which would catch an answer sent to the wrong one.
    let unrelated_client_id = ClientId::new();
    let (unrelated_event_queue, _) = server.subscribe(unrelated_client_id, 60, None);
    server.handle_attach_answer_received(unrelated_client_id);

    server.run_client_mouse_with_input_sequence(
        client_id,
        14,
        vec![WireMouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 5,
        }],
        None,
    );

    assert_eq!(
        get_pane_scroll_offset(&server, client_id, pane_id),
        5,
        "the round still ran"
    );
    assert_eq!(
        list_mouse_answers(&unrelated_event_queue),
        Vec::new(),
        "and nothing was answered"
    );
}

#[test]
fn a_two_cell_drag_moves_the_border_as_far_as_two_one_cell_drags_do() {
    // Five stacked panes on a 40-row viewport, on the stock 1-row pane
    // minimum. The donating pane's solved height does not change on the first
    // cell of offset: the layout still has a cell to give after it, and the
    // second cell moves the border one row. The donor is then at its floor.
    let (mut server, _fake_pty_backend, client_id) = build_sized_runtime(Size {
        column_count: 80,
        row_count: 40,
    });
    for _ in 0..4 {
        split_focused_downward(&mut server, client_id);
    }
    let initial_pane_sizes = list_stacked_pane_sizes(&server, client_id);
    assert_eq!(
        list_pane_row_counts(&initial_pane_sizes),
        vec![19, 9, 4, 3, 3],
        "the five panes start at the heights this case needs"
    );

    let applied_cell_count =
        server.drag_resize(client_id, initial_pane_sizes[3].0, Direction::Up, 1, 2);

    assert_eq!(
        applied_cell_count, 1,
        "the border moved one row on screen before the donor reached its floor"
    );
    assert_eq!(
        list_pane_row_counts(&list_stacked_pane_sizes(&server, client_id)),
        vec![19, 9, 3, 3, 4],
        "the border landed where two one-cell drags put it"
    );
}

#[test]
fn a_border_drag_of_zero_cells_moves_nothing_and_reports_zero() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    let applied_cell_count = server.drag_resize(client_id, pane_id, Direction::Right, 1, 0);

    assert_eq!(applied_cell_count, 0, "a drag of no cells takes none");
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count,
        "and the border did not move"
    );
}

#[test]
fn a_negative_step_moves_the_border_the_other_way() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    let applied_cell_count = server.drag_resize(client_id, pane_id, Direction::Right, -1, 4);

    assert_eq!(
        applied_cell_count, 4,
        "all four cells of the shrink were taken"
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count - 4,
        "a step of -1 shrinks the grabbed pane"
    );
}

#[test]
fn a_step_above_one_moves_the_border_only_the_cells_asked_for() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);
    let initial_column_count = get_pane_column_count(&server, client_id, pane_id);

    let applied_cell_count = server.drag_resize(client_id, pane_id, Direction::Right, 3, 2);

    assert_eq!(applied_cell_count, 2, "the two cells asked for were taken");
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        initial_column_count + 2,
        "a step of 3 grows the grabbed pane like a step of 1"
    );
}

#[test]
fn a_border_drag_into_a_neighbor_at_its_minimum_reports_no_cells_taken() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);

    // Ask for far more than the neighbor can donate: the drag fills right up to
    // the neighbor's minimum size and reports the cells it really took.
    let filled_cell_count = server.drag_resize(client_id, pane_id, Direction::Right, 1, 200);
    assert_eq!(
        filled_cell_count, 36,
        "the neighbor gave every column above its minimum"
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        76,
        "40 columns plus 36"
    );

    let applied_cell_count = server.drag_resize(client_id, pane_id, Direction::Right, 1, 5);

    assert_eq!(
        applied_cell_count, 0,
        "a neighbor at its minimum donates nothing"
    );
    assert_eq!(
        get_pane_column_count(&server, client_id, pane_id),
        76,
        "and the border stayed at the wall"
    );
}

/// Create a `40x12` floating pane for `client_id` with its top-left cell at
/// `top_left_cell` of the client's `80x22` pane area, pinned when
/// `is_pinned`, and return it.
fn create_forty_by_twelve_floating_pane(
    server: &mut Server,
    client_id: ClientId,
    top_left_cell: Point,
    is_pinned: bool,
) -> PaneId {
    create_floating_pane(
        server,
        CommandSource::from_key_binding(client_id),
        build_floating_new_pane_args(
            Some(FloatingPaneSize {
                width: FloatingPaneDimension::Cells(NonZeroU16::new(40).expect("nonzero")),
                height: FloatingPaneDimension::Cells(NonZeroU16::new(12).expect("nonzero")),
            }),
            Some(top_left_cell),
            is_pinned,
        ),
    )
}

/// The box `client_id` draws `pane_id` in, counted from its pane area.
fn get_floating_pane_outer_rect(server: &Server, client_id: ClientId, pane_id: PaneId) -> Rect {
    server
        .build_snapshot(client_id)
        .expect("render snapshot")
        .session_snapshot
        .floating_pane_slots
        .iter()
        .find(|floating_pane_slot| floating_pane_slot.pane_id == pane_id)
        .expect("the floating pane is drawn")
        .outer_rect
}

/// The last floating pane move `client_id`'s next frame names.
fn get_frame_floating_pane_move_command_id(
    server: &Server,
    client_id: ClientId,
) -> Option<CommandId> {
    server
        .build_snapshot(client_id)
        .expect("render snapshot")
        .client_snapshot
        .last_applied_floating_pane_move_command_id
}

#[test]
fn a_floating_pane_move_from_the_clients_own_connection_is_named_in_its_next_frame() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 10, row: 4 },
        false,
    );
    let moved_outer_rect = Rect::from_origin_and_size(
        Point { column: 2, row: 3 },
        Size {
            column_count: 40,
            row_count: 12,
        },
    );
    let move_args = MoveFloatingPaneArgs {
        pane_id: htop_pane_id,
        top_left_cell: Point { column: 2, row: 3 },
    };
    let command_id = CommandId::new();
    assert_eq!(
        get_frame_floating_pane_move_command_id(&server, client_id),
        None
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        5,
        vec![WireMouseAction::MoveFloatingPane {
            command_id,
            command_args: move_args,
        }],
        None,
    );

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(5, Vec::new())]
    );
    assert_eq!(
        get_frame_floating_pane_move_command_id(&server, client_id),
        Some(command_id)
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        moved_outer_rect
    );

    // A move to the cell the client already stores changes nothing, and the
    // next frame still names it.
    let repeated_command_id = CommandId::new();
    server.run_client_mouse_with_input_sequence(
        client_id,
        6,
        vec![WireMouseAction::MoveFloatingPane {
            command_id: repeated_command_id,
            command_args: move_args,
        }],
        None,
    );
    assert_eq!(
        get_frame_floating_pane_move_command_id(&server, client_id),
        Some(repeated_command_id)
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        moved_outer_rect
    );

    // A move from the client's own key bindings comes from its own
    // connection too: the next frame names it.
    let key_binding_command_id = CommandId::new();
    let _ = server.submit_command(CommandEnvelope::from_parts(
        key_binding_command_id,
        CommandSource::from_key_binding(client_id),
        Command::MoveFloatingPane(MoveFloatingPaneArgs {
            pane_id: htop_pane_id,
            top_left_cell: Point { column: 4, row: 5 },
        }),
    ));
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id).origin,
        Point { column: 4, row: 5 }
    );
    assert_eq!(
        get_frame_floating_pane_move_command_id(&server, client_id),
        Some(key_binding_command_id)
    );

    // A move from the command line that names this client's view moves the
    // pane, and the frame keeps naming the key binding move.
    let _ = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_external_cli(None, Some(client_id)),
        Command::MoveFloatingPane(MoveFloatingPaneArgs {
            pane_id: htop_pane_id,
            top_left_cell: Point { column: 6, row: 7 },
        }),
    ));
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id).origin,
        Point { column: 6, row: 7 }
    );
    assert_eq!(
        get_frame_floating_pane_move_command_id(&server, client_id),
        Some(key_binding_command_id)
    );
}

#[test]
fn a_refused_floating_pane_move_is_rejected_ahead_of_an_empty_answer() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    // A pinned pane refuses a move.
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 10, row: 4 },
        true,
    );
    let command_id = CommandId::new();

    server.run_client_mouse_with_input_sequence(
        client_id,
        6,
        vec![WireMouseAction::MoveFloatingPane {
            command_id,
            command_args: MoveFloatingPaneArgs {
                pane_id: htop_pane_id,
                top_left_cell: Point { column: 2, row: 3 },
            },
        }],
        None,
    );

    let rejections_and_answers: Vec<Delivery> = mouse_event_queue
        .try_iter()
        .filter(|delivery| {
            matches!(
                delivery,
                Delivery::CommandRejected { .. } | Delivery::MouseAnswer { .. }
            )
        })
        .collect();
    assert_eq!(
        rejections_and_answers,
        vec![
            Delivery::CommandRejected {
                command_id,
                fired_action: None,
                reject_reason: RejectReason::InvalidState,
                help: Some(format!("{htop_pane_id} is pinned. Unpin it to move it.")),
            },
            Delivery::MouseAnswer {
                request_id: 6,
                mouse_answers: Vec::new(),
            },
        ]
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id).origin,
        Point { column: 10, row: 4 }
    );
    assert_eq!(
        get_frame_floating_pane_move_command_id(&server, client_id),
        None
    );
}

#[test]
fn a_refused_command_a_mouse_round_carries_is_rejected_to_that_client_ahead_of_the_answer() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 10, row: 4 },
        true,
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        8,
        vec![WireMouseAction::Command(Box::new(
            Command::MoveFloatingPane(MoveFloatingPaneArgs {
                pane_id: htop_pane_id,
                top_left_cell: Point { column: 2, row: 3 },
            }),
        ))],
        None,
    );

    let rejections_and_answers: Vec<Delivery> = mouse_event_queue
        .try_iter()
        .filter(|delivery| {
            matches!(
                delivery,
                Delivery::CommandRejected { .. } | Delivery::MouseAnswer { .. }
            )
        })
        .collect();
    let [Delivery::CommandRejected {
        command_id: _,
        fired_action,
        reject_reason,
        help,
    }, mouse_answer] = rejections_and_answers.as_slice()
    else {
        panic!("expected one rejection, then the answer, got {rejections_and_answers:?}");
    };
    assert_eq!(*fired_action, None);
    assert_eq!(*reject_reason, RejectReason::InvalidState);
    assert_eq!(
        *help,
        Some(format!("{htop_pane_id} is pinned. Unpin it to move it."))
    );
    assert_eq!(
        *mouse_answer,
        Delivery::MouseAnswer {
            request_id: 8,
            mouse_answers: Vec::new(),
        }
    );
}

#[test]
fn a_refused_border_drag_answers_zero_cells_and_sends_no_rejection() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let pane_id = get_only_pane_id(&server);

    // The only pane of the tab has no neighbor on its right to take cells from.
    server.run_client_mouse_with_input_sequence(
        client_id,
        9,
        vec![WireMouseAction::Resize {
            pane_id,
            border_side: Direction::Right,
            resize_step: 1,
            requested_cell_count: 3,
        }],
        None,
    );

    let rejections_and_answers: Vec<Delivery> = mouse_event_queue
        .try_iter()
        .filter(|delivery| {
            matches!(
                delivery,
                Delivery::CommandRejected { .. } | Delivery::MouseAnswer { .. }
            )
        })
        .collect();
    assert_eq!(
        rejections_and_answers,
        vec![Delivery::MouseAnswer {
            request_id: 9,
            mouse_answers: vec![MouseAnswer::Resized {
                pane_id,
                border_side: Direction::Right,
                resize_step: 1,
                applied_cell_count: 0,
            }],
        }]
    );
}

#[test]
fn a_floating_pane_right_border_drag_answers_the_cells_it_grew() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    // Drawn at column 30 of the 80-column pane area: 10 columns of room on
    // the right.
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 30, row: 4 },
        false,
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        7,
        vec![WireMouseAction::Resize {
            pane_id: htop_pane_id,
            border_side: Direction::Right,
            resize_step: 1,
            requested_cell_count: 15,
        }],
        None,
    );

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            7,
            vec![MouseAnswer::Resized {
                pane_id: htop_pane_id,
                border_side: Direction::Right,
                resize_step: 1,
                applied_cell_count: 10,
            }]
        )]
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        Rect::from_origin_and_size(
            Point { column: 30, row: 4 },
            Size {
                column_count: 50,
                row_count: 12
            }
        )
    );
}

#[test]
fn an_inner_border_drag_inside_a_floating_pane_answers_the_cells_the_border_moved() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 10, row: 4 },
        false,
    );
    // `htop` splits into `[htop | zsh]`, two `20`-column panes.
    let split_command_result = server.dispatch(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(build_new_pane_args()),
    ));
    let CommandResult::Ok { emitted_events, .. } = &split_command_result else {
        panic!("expected the floating pane to split, got {split_command_result:?}");
    };
    let Some(Event::PaneCreated(PaneCreated {
        pane_id: zsh_pane_id,
        tab_id: None,
    })) = emitted_events.first().cloned()
    else {
        panic!("expected a floating PaneCreated first, got {emitted_events:?}");
    };

    server.run_client_mouse_with_input_sequence(
        client_id,
        7,
        vec![WireMouseAction::Resize {
            pane_id: zsh_pane_id,
            border_side: Direction::Left,
            resize_step: 1,
            requested_cell_count: 5,
        }],
        None,
    );

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            7,
            vec![MouseAnswer::Resized {
                pane_id: zsh_pane_id,
                border_side: Direction::Left,
                resize_step: 1,
                applied_cell_count: 5,
            }]
        )]
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, zsh_pane_id),
        Rect::from_origin_and_size(
            Point { column: 10, row: 4 },
            Size {
                column_count: 40,
                row_count: 12
            }
        )
    );
}

#[test]
fn each_floating_pane_border_drag_answers_the_cells_it_shrank() {
    // A 40x12 pane at (30, 4), shrunk by 2 cells from each side in turn.
    let shrunk_outer_rect_by_border_side = [
        (Direction::Left, Point { column: 32, row: 4 }, 38, 12),
        (Direction::Right, Point { column: 30, row: 4 }, 38, 12),
        (Direction::Up, Point { column: 30, row: 6 }, 40, 10),
        (Direction::Down, Point { column: 30, row: 4 }, 40, 10),
    ];
    for (border_side, top_left_cell, column_count, row_count) in shrunk_outer_rect_by_border_side {
        let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
            build_server_with_mouse_event_queue();
        let htop_pane_id = create_forty_by_twelve_floating_pane(
            &mut server,
            client_id,
            Point { column: 30, row: 4 },
            false,
        );

        server.run_client_mouse_with_input_sequence(
            client_id,
            7,
            vec![WireMouseAction::Resize {
                pane_id: htop_pane_id,
                border_side,
                resize_step: -1,
                requested_cell_count: 2,
            }],
            None,
        );

        assert_eq!(
            list_mouse_answers(&mouse_event_queue),
            vec![(
                7,
                vec![MouseAnswer::Resized {
                    pane_id: htop_pane_id,
                    border_side,
                    resize_step: -1,
                    applied_cell_count: 2,
                }]
            )],
            "{border_side:?}"
        );
        assert_eq!(
            get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
            Rect::from_origin_and_size(
                top_left_cell,
                Size {
                    column_count,
                    row_count
                }
            ),
            "{border_side:?}"
        );
    }
}

#[test]
fn a_floating_pane_border_drag_from_a_client_too_short_to_draw_it_answers_no_cells() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 30, row: 4 },
        false,
    );
    // A 4-row pane area is below the 5 rows a floating pane needs.
    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 80,
            row_count: 6,
        },
        Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 4,
        })),
        false,
        None,
    );
    assert_eq!(
        server
            .build_snapshot(client_id)
            .expect("render snapshot")
            .session_snapshot
            .floating_pane_slots,
        Vec::new()
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        7,
        vec![WireMouseAction::Resize {
            pane_id: htop_pane_id,
            border_side: Direction::Right,
            resize_step: 1,
            requested_cell_count: 3,
        }],
        None,
    );

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            7,
            vec![MouseAnswer::Resized {
                pane_id: htop_pane_id,
                border_side: Direction::Right,
                resize_step: 1,
                applied_cell_count: 0,
            }]
        )]
    );
}

#[test]
fn a_pinned_floating_pane_drawn_pulled_in_answers_the_cells_it_shrank_though_its_border_stays() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 20, row: 5 },
        true,
    );
    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 50,
            row_count: 24,
        },
        Some(PaneArea::Reported(Size {
            column_count: 50,
            row_count: 22,
        })),
        false,
        None,
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        Rect::from_origin_and_size(
            Point { column: 10, row: 5 },
            Size {
                column_count: 40,
                row_count: 12
            }
        )
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        7,
        vec![WireMouseAction::Resize {
            pane_id: htop_pane_id,
            border_side: Direction::Right,
            resize_step: -1,
            requested_cell_count: 3,
        }],
        None,
    );

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            7,
            vec![MouseAnswer::Resized {
                pane_id: htop_pane_id,
                border_side: Direction::Right,
                resize_step: -1,
                applied_cell_count: 3,
            }]
        )]
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        Rect::from_origin_and_size(
            Point { column: 13, row: 5 },
            Size {
                column_count: 37,
                row_count: 12
            }
        )
    );
}

#[test]
fn a_pinned_floating_pane_drawn_pulled_in_shrinks_only_as_far_as_its_right_border_is_dragged() {
    let (mut server, _fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 20, row: 5 },
        true,
    );
    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 50,
            row_count: 24,
        },
        Some(PaneArea::Reported(Size {
            column_count: 50,
            row_count: 22,
        })),
        false,
        None,
    );
    let mut viewer = build_viewer(client_id);
    let render_snapshot = server.build_snapshot(client_id).expect("render snapshot");
    // Screen row 11 crosses the pane, drawn on pane-area rows 5 to 16.
    let border_row = 11;
    let border_column = (0..50)
        .find(|&column_index| {
            resolve_hit_region(
                render_snapshot.build_frame_layout(ViewerChrome::default()),
                Point {
                    column: column_index,
                    row: border_row,
                },
            ) == HitRegion::PaneBorder {
                pane_id: htop_pane_id,
                side: Direction::Right,
                corner_horizontal_side: None,
            }
        })
        .expect("the pane's right border on screen row 11");
    let shrunk_outer_rect = Rect::from_origin_and_size(
        Point { column: 13, row: 5 },
        Size {
            column_count: 37,
            row_count: 12,
        },
    );

    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_press_input(border_column, border_row),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(border_column - 3, border_row),
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        shrunk_outer_rect
    );

    // The pointer moves down a row and stays in its column.
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        build_left_drag_input(border_column - 3, border_row + 1),
    );

    assert_eq!(
        get_floating_pane_outer_rect(&server, client_id, htop_pane_id),
        shrunk_outer_rect
    );
}

#[test]
fn a_floating_pane_border_drag_from_a_too_short_client_answers_the_cells_a_taller_client_allows() {
    let (mut server, _fake_pty_backend, client_id, mouse_event_queue) =
        build_server_with_mouse_event_queue();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        client_id,
        Point { column: 30, row: 4 },
        false,
    );
    let _ = attach_client_through_server(
        &mut server,
        client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 22,
        })),
    );
    // A 4-row pane area is below the 5 rows a floating pane needs.
    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 80,
            row_count: 6,
        },
        Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 4,
        })),
        false,
        None,
    );

    server.run_client_mouse_with_input_sequence(
        client_id,
        7,
        vec![WireMouseAction::Resize {
            pane_id: htop_pane_id,
            border_side: Direction::Right,
            resize_step: 1,
            requested_cell_count: 3,
        }],
        None,
    );

    assert_eq!(
        list_mouse_answers(&mouse_event_queue),
        vec![(
            7,
            vec![MouseAnswer::Resized {
                pane_id: htop_pane_id,
                border_side: Direction::Right,
                resize_step: 1,
                applied_cell_count: 3,
            }]
        )]
    );
    let (_, floating_pane) = server
        .get_session_for_client(client_id)
        .expect("session")
        .floating_set
        .find_floating_pane_by_pane_id(htop_pane_id)
        .expect("the pane is floating");
    assert_eq!(
        floating_pane.get_solved_size(),
        Size {
            column_count: 43,
            row_count: 12,
        }
    );
}

#[test]
fn a_handle_drag_moves_only_the_dragging_viewers_view_of_the_floating_pane() {
    let (mut server, _fake_pty_backend, alice_client_id) = build_runtime_with_fake_pty_backend();
    let htop_pane_id = create_forty_by_twelve_floating_pane(
        &mut server,
        alice_client_id,
        Point { column: 10, row: 4 },
        false,
    );
    let bob_client_id = attach_client_through_server(
        &mut server,
        alice_client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
    );
    let mut alice_viewer = build_viewer(alice_client_id);
    let bob_frame_before_the_drag = server.build_snapshot(bob_client_id).expect("bob's frame");

    // The grab handle sits on screen row 5, columns 11 and 12.
    dispatch_mouse_input_at_time(
        &mut server,
        &mut alice_viewer,
        build_left_press_input(12, 5),
        compute_separated_event_time(),
    );
    dispatch_mouse_input_at_time(
        &mut server,
        &mut alice_viewer,
        build_mouse_input_at(MouseKind::Drag(MouseButton::Left), 17, 6),
        compute_separated_event_time(),
    );
    assert_eq!(
        get_floating_pane_outer_rect(&server, alice_client_id, htop_pane_id).origin,
        Point { column: 10, row: 4 },
        "the drag reaches no session"
    );
    assert_eq!(
        server.build_snapshot(bob_client_id).expect("bob's frame"),
        bob_frame_before_the_drag
    );

    dispatch_mouse_input_at_time(
        &mut server,
        &mut alice_viewer,
        build_mouse_input_at(MouseKind::Release(MouseButton::Left), 17, 6),
        compute_separated_event_time(),
    );

    assert_eq!(
        get_floating_pane_outer_rect(&server, alice_client_id, htop_pane_id).origin,
        Point { column: 15, row: 5 }
    );
    assert_eq!(
        server.build_snapshot(bob_client_id).expect("bob's frame"),
        bob_frame_before_the_drag
    );
}

/// Forward a `mouse_kind` event from `client_id` to `pane_id` at
/// `pane_local_cell`, with no modifier held.
fn forward_mouse_at(
    server: &mut Server,
    client_id: ClientId,
    pane_id: PaneId,
    mouse_kind: MouseKind,
    pane_local_cell: Point,
) {
    server.forward_mouse_to_pane_with_input_sequence(
        client_id,
        pane_id,
        mouse_kind,
        BindingModifierFlags::NONE,
        pane_local_cell,
        None,
    );
}

#[test]
fn a_release_is_written_only_for_a_button_the_client_holds_in_that_pane() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let pane_local_cell = Point { column: 0, row: 0 };
    let other_client_id = ClientId::new();

    // No press behind it.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Left),
        pane_local_cell,
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Right),
        pane_local_cell,
    );
    // Another button, then another client.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Left),
        pane_local_cell,
    );
    forward_mouse_at(
        &mut server,
        other_client_id,
        pane_id,
        MouseKind::Release(MouseButton::Right),
        pane_local_cell,
    );
    // The held button, then the same release again.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Right),
        pane_local_cell,
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Right),
        pane_local_cell,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<2;1;1M".to_vec(), b"\x1b[<2;1;1m".to_vec()],
        "only the right press and its one release reach the program"
    );
}

#[test]
fn removing_a_client_releases_its_held_button_at_the_cell_of_its_last_drag() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let other_client_id = ClientId::new();
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Drag(MouseButton::Left),
        Point { column: 3, row: 1 },
    );
    forward_mouse_at(
        &mut server,
        other_client_id,
        pane_id,
        MouseKind::Press(MouseButton::Right),
        Point { column: 5, row: 5 },
    );
    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            b"\x1b[<0;1;1M".to_vec(),
            b"\x1b[<32;4;2M".to_vec(),
            b"\x1b[<2;6;6M".to_vec(),
            b"\x1b[<0;4;2m".to_vec(),
        ],
        "the left release goes out at the cell of the last drag"
    );

    // The other client still holds its right button.
    forward_mouse_at(
        &mut server,
        other_client_id,
        pane_id,
        MouseKind::Release(MouseButton::Right),
        Point { column: 5, row: 5 },
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes")
            .last(),
        Some(&b"\x1b[<2;6;6m".to_vec())
    );
}

#[test]
fn a_press_the_program_did_not_take_is_never_released() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    let pane_local_cell = Point { column: 0, row: 0 };

    // The program has not asked for the mouse: the press is not written.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        pane_local_cell,
    );
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Left),
        pane_local_cell,
    );
    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new(),
        "a program that never read the press reads no release"
    );
}

#[test]
fn a_release_the_tracking_level_does_not_report_still_ends_the_held_button() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    let pane_local_cell = Point { column: 0, row: 0 };
    // X10 compatibility reports presses only.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?9h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        pane_local_cell,
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Left),
        pane_local_cell,
    );
    // Normal tracking reports releases.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<0;1;1M".to_vec()],
        "the release ended the held button, so leaving writes no second one"
    );
}

#[test]
fn a_token_that_takes_a_client_over_releases_the_button_that_client_held() {
    let (mut server, fake_pty_backend, _genesis_client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let viewport_size = Size {
        column_count: 80,
        row_count: 24,
    };
    let first_attachment = server
        .handle_ipc_attach(
            None,
            None,
            viewport_size,
            None,
            false,
            None,
            true,
            SystemTime::UNIX_EPOCH,
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the first dial attaches");
    forward_mouse_at(
        &mut server,
        first_attachment.client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );

    // The viewer dials again before the session read that its first link dropped.
    let second_attachment = server
        .handle_ipc_attach(
            None,
            Some(first_attachment.resume_token.clone()),
            viewport_size,
            None,
            false,
            None,
            true,
            SystemTime::UNIX_EPOCH,
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the second dial attaches");

    assert_ne!(second_attachment.client_id, first_attachment.client_id);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<0;1;1M".to_vec(), b"\x1b[<0;1;1m".to_vec()],
        "the take-over releases the left button the first link held"
    );
}

#[test]
fn carrying_the_session_out_releases_every_held_button_in_press_order() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );
    forward_mouse_at(
        &mut server,
        ClientId::new(),
        pane_id,
        MouseKind::Press(MouseButton::Right),
        Point { column: 5, row: 5 },
    );

    let _ = server.carry_out(&[]).expect("a session to carry");

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            b"\x1b[<0;1;1M".to_vec(),
            b"\x1b[<2;6;6M".to_vec(),
            b"\x1b[<0;1;1m".to_vec(),
            b"\x1b[<2;6;6m".to_vec(),
        ],
        "every program that read a press reads its release before the swap"
    );
}

#[test]
fn a_second_press_of_a_held_button_keeps_one_held_button_at_the_newer_cell() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 2, row: 0 },
    );

    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![
            b"\x1b[<0;1;1M".to_vec(),
            b"\x1b[<0;3;1M".to_vec(),
            b"\x1b[<0;3;1m".to_vec(),
        ],
        "one release, at the cell of the second press"
    );
}

#[test]
fn a_detach_for_a_client_the_session_does_not_hold_still_releases_its_buttons() {
    let (mut server, fake_pty_backend, _client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    // A round from a client whose record a take-over already removed.
    let removed_client_id = ClientId::new();
    forward_mouse_at(
        &mut server,
        removed_client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );

    assert_eq!(server.handle_client_detach(removed_client_id), Vec::new());
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<0;1;1M".to_vec(), b"\x1b[<0;1;1m".to_vec()],
        "the connection's end releases the button its late round pressed"
    );
}

#[test]
fn a_drag_is_written_only_for_a_button_the_client_holds_in_that_pane() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    let other_client_id = ClientId::new();

    // The program has not asked for the mouse: the press is not written.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1002h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Drag(MouseButton::Left),
        Point { column: 3, row: 1 },
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Release(MouseButton::Left),
        Point { column: 3, row: 1 },
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Right),
        Point { column: 0, row: 0 },
    );
    // Another button, then another client.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Drag(MouseButton::Left),
        Point { column: 3, row: 1 },
    );
    forward_mouse_at(
        &mut server,
        other_client_id,
        pane_id,
        MouseKind::Drag(MouseButton::Right),
        Point { column: 3, row: 1 },
    );
    // The held button.
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Drag(MouseButton::Right),
        Point { column: 3, row: 1 },
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<2;1;1M".to_vec(), b"\x1b[<34;4;2M".to_vec()],
        "only the right press and the drag of the held right button reach the program"
    );
}

#[test]
fn a_drag_the_tracking_level_does_not_report_leaves_the_release_at_the_press_cell() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    // Normal tracking reports presses and releases, not drags.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point { column: 0, row: 0 },
    );
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Drag(MouseButton::Left),
        Point { column: 3, row: 1 },
    );

    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<0;1;1M".to_vec(), b"\x1b[<0;1;1m".to_vec()],
        "the release goes out at the cell of the press the program read"
    );
}

#[test]
fn closing_a_pane_ends_the_buttons_held_in_it_and_keeps_the_others() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let kept_pane_id = get_only_pane_id(&server);
    split_focused_pane(&mut server, client_id);
    let closed_pane_id = *server
        .live_pane_ids
        .iter()
        .find(|&&pane_id| pane_id != kept_pane_id)
        .expect("the split pane");
    for pane_id in [kept_pane_id, closed_pane_id] {
        server.handle_pty_output(
            pane_id,
            b"\x1b[?1000h\x1b[?1006h",
            SystemTime::UNIX_EPOCH,
            Instant::now(),
        );
        forward_mouse_at(
            &mut server,
            client_id,
            pane_id,
            MouseKind::Press(MouseButton::Left),
            Point { column: 0, row: 0 },
        );
    }

    let _ = server.dispatch(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::ClosePane(ClosePaneArgs {
            pane_id: Some(closed_pane_id),
            should_force_close: true,
            should_kill_process_tree: false,
        }),
    ));

    assert_eq!(
        server.live_pane_ids.iter().copied().collect::<Vec<_>>(),
        vec![kept_pane_id]
    );
    assert_eq!(
        server
            .held_mouse_buttons
            .iter()
            .map(|held_mouse_button| held_mouse_button.pane_id)
            .collect::<Vec<_>>(),
        vec![kept_pane_id],
        "only the button held in the pane that stays is still held"
    );
    let _ = server.handle_returning_client_detach(client_id);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(kept_pane_id)
            .expect("writes"),
        vec![b"\x1b[<0;1;1M".to_vec(), b"\x1b[<0;1;1m".to_vec()],
        "the pane that stays still gets its release"
    );
}

#[test]
fn a_click_in_a_press_only_mode_leaves_no_release_to_write_when_the_client_leaves() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    // X10 compatibility reports presses only.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?9h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let mut viewer = build_viewer(client_id);
    let (screen_point, pane_column, pane_row) = find_pane_content_cell(&server, client_id, pane_id);
    let mouse_gesture = |mouse_kind| MouseInput {
        mouse_kind,
        position: screen_point,
        modifier_flags: BindingModifierFlags::NONE,
    };
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        mouse_gesture(MouseKind::Press(MouseButton::Left)),
    );
    dispatch_mouse_input(
        &mut server,
        &mut viewer,
        mouse_gesture(MouseKind::Release(MouseButton::Left)),
    );
    // Normal tracking reports releases.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![format!("\x1b[<0;{pane_column};{pane_row}M").into_bytes()],
        "the click ended with its release, so leaving writes none"
    );
}

#[test]
fn a_release_written_when_the_client_leaves_follows_the_pointer_cell_into_a_grown_grid() {
    let (mut server, fake_pty_backend, client_id) = build_runtime_with_fake_pty_backend();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let resize_pane_grid = |server: &mut Server, column_count: u16, row_count: u16| {
        server
            .terminal_engine_by_pane_id
            .get_mut(&pane_id)
            .expect("the pane's engine")
            .resize_terminal_state(koshi_core::process::PtySize {
                column_count,
                row_count,
            });
    };
    resize_pane_grid(&mut server, 40, 12);
    forward_mouse_at(
        &mut server,
        client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        Point {
            column: 70,
            row: 20,
        },
    );
    resize_pane_grid(&mut server, 80, 24);

    let _ = server.handle_returning_client_detach(client_id);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[<0;40;12M".to_vec(), b"\x1b[<0;71;21m".to_vec()],
        "the press is pulled to the 40x12 edge; the release lands at the pointer's cell"
    );
}
