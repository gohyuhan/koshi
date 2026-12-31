//! Tests for the render-snapshot builder: mapping live runtime state (session,
//! tabs, client, terminal grids) into a `RenderSnapshot`, the floating pane
//! slots each client shows with their pane content, the per-client invariants
//! the renderer relies on, and the engine-less and dead-pane paths.

use koshi_core::client::TerminalFocus;

use super::*;

use std::sync::{mpsc, Arc};
use std::time::{Instant, SystemTime};

use crate::runtime::pty_inbox::InboxSink;
use koshi_core::attention::{Attention, AttentionReason};
use koshi_core::command::GridPosition;
use koshi_core::geometry::{
    PaneArea, Point, Rect, Size, SplitDirection, DEFAULT_FLOATING_PANE_SIZE,
};
use koshi_core::ids::{CommandId, FloatingPaneId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::process::PtySize;
use koshi_layout::mode::LayoutMode;
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_pane::pane::state::PaneRecord;
use koshi_pty::backend::state::PtyBackend;
use koshi_renderer::snapshot::PaneSlot;
use koshi_session::client::{ClientOrigin, ClientRegistry};
use koshi_session::session::pane_ops::{commit_new_floating_pane, NewPaneSpec};
use koshi_test_support::fixtures::build_cell_rect;

use crate::runtime::command::tests::{
    attach_client_record, build_tab, put_pane_beside_in_floating_pane,
};
use koshi_terminal::engine::TerminalEngine;
use koshi_terminal::grid::row_snapshot::RowSnapshot;
use koshi_terminal::state::CursorShape;
use koshi_test_support::fake_pty::FakePtyBackend;

use crate::runtime::event::RuntimeEvent;

fn build_test_runtime() -> Server {
    let (runtime_event_sender, inbox_receiver) = mpsc::channel::<RuntimeEvent>();
    let pty_backend: Arc<dyn PtyBackend> = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender),
    )));
    Server::from_runtime_parts(pty_backend, inbox_receiver, Arc::default())
}

/// A session with one tab (single-pane layout), the pane registered, and one
/// client attached viewing that tab focused on the pane, reporting no pane
/// area. The tab is solved at its tab size ([`Session::refresh_tab_layout`]).
fn build_session_with_client(viewport_size: Size) -> (Session, SessionId, TabId, PaneId, ClientId) {
    build_session_with_client_reporting(viewport_size, None)
}

/// [`build_session_with_client`] whose one client reports `pane_area`.
fn build_session_with_client_reporting(
    viewport_size: Size,
    pane_area: Option<PaneArea>,
) -> (Session, SessionId, TabId, PaneId, ClientId) {
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let client_id = ClientId::new();

    let mut session = Session::from_identity_and_client_registry(
        session_id,
        "s".to_string(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
        .expect("unique pane id");
    session
        .tabs
        .insert(tab_id, build_tab(tab_id, "t", 0, LayoutNode::Pane(pane_id)));

    let mut client = Client::from_attachment(
        client_id,
        session_id,
        SystemTime::now(),
        viewport_size,
        pane_area,
        tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-client".to_string(),
        0,
    );
    client.update_focused_pane(tab_id, pane_id);
    attach_client_record(&mut session, client);

    (session, session_id, tab_id, pane_id, client_id)
}

/// The id of the floating pane of `server`'s session `session_id` that holds
/// `pane_id`.
fn find_floating_pane_id(
    server: &Server,
    session_id: SessionId,
    pane_id: PaneId,
) -> FloatingPaneId {
    let (_, floating_pane) = server.session_by_id[&session_id]
        .floating_set
        .find_floating_pane_by_pane_id(pane_id)
        .expect("a floating pane holds the pane");
    floating_pane.get_floating_pane_id()
}

#[test]
fn build_snapshot_for_an_unknown_client_is_none() {
    let server = build_test_runtime();
    assert_eq!(server.build_snapshot(ClientId::new()), None);
}

#[test]
fn build_snapshot_is_none_when_the_clients_viewed_tab_is_gone() {
    let mut server = build_test_runtime();
    let (mut session, session_id, tab_id, _pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    // The client still names the tab it was viewing; the tab itself is gone.
    session.tabs.remove(&tab_id);
    server.session_by_id.insert(session_id, session);

    assert_eq!(server.build_snapshot(client_id), None);
}

#[test]
fn build_snapshot_maps_session_tab_and_client() {
    let mut server = build_test_runtime();
    let (session, session_id, tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 80,
            row_count: 24,
        }),
    );

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    // Session + client identity.
    assert_eq!(render_snapshot.session_snapshot.session_id, session_id);
    assert_eq!(render_snapshot.session_snapshot.session_name, "s");
    assert_eq!(render_snapshot.client_snapshot.client_id, client_id);
    assert_eq!(
        render_snapshot.client_snapshot.viewport_size,
        Size {
            column_count: 80,
            row_count: 24
        }
    );
    assert_eq!(
        render_snapshot.client_snapshot.focused_pane_id,
        Some(pane_id)
    );

    // The per-client invariant: both name the same tab.
    assert_eq!(render_snapshot.client_snapshot.active_tab_id, tab_id);
    assert_eq!(
        render_snapshot.session_snapshot.active_tab_snapshot.tab_id,
        tab_id
    );

    // The solved tab: one visible pane slot.
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
        Size {
            column_count: 80,
            row_count: 22
        }
    );
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots
            .len(),
        1
    );
    let pane_slot = &render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0];
    assert_eq!(pane_slot.pane_id, pane_id);
    assert!(pane_slot.is_visible);
    // Full 80×24 client leaves an 80×22 pane region; border insets content.
    assert_eq!(
        pane_slot.outer_rect,
        Rect::from_size_at_origin(Size {
            column_count: 80,
            row_count: 22
        })
    );
    assert_eq!(
        pane_slot.content_rect,
        Some(Rect::from_origin_and_size(
            Point { column: 1, row: 1 },
            Size {
                column_count: 78,
                row_count: 20
            },
        ))
    );
    assert!(!pane_slot.is_suppressed);

    // Tab metadata: a single active tab at index 0.
    assert_eq!(render_snapshot.session_snapshot.tabs_metadata.len(), 1);
    assert_eq!(
        render_snapshot.session_snapshot.tabs_metadata[0].tab_id,
        tab_id
    );
    assert_eq!(
        render_snapshot.session_snapshot.tabs_metadata[0].tab_index,
        0
    );
    assert!(render_snapshot.session_snapshot.tabs_metadata[0].is_active);

    // One pane content entry, with a grid view (engine present).
    assert_eq!(render_snapshot.pane_snapshots.len(), 1);
    assert_eq!(render_snapshot.pane_snapshots[0].pane_id, pane_id);
    let grid_view = render_snapshot.pane_snapshots[0]
        .terminal_grid_view
        .as_ref()
        .expect("grid view");
    assert_eq!(grid_view.view_row_offset, 0);
    assert_eq!(grid_view.get_view_dimensions(), (24, 80));
}

#[test]
fn build_snapshot_carries_the_clients_lock_mode_and_mouse_select() {
    // The snapshot carries the client's lock mode and its mouse-select flag.
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, _pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(render_snapshot.client_snapshot.lock_mode, LockMode::Normal);
    assert_eq!(
        render_snapshot.client_snapshot.last_settled_lock_command_id,
        None
    );
    assert!(!render_snapshot.client_snapshot.is_mouse_selection_enabled);

    let lock_command_id = CommandId::new();
    let client = server.get_client_mut(client_id).expect("client");
    client.update_lock_mode(LockMode::Locked);
    client.set_last_settled_lock_command_id(lock_command_id);
    client.toggle_mouse_selection();

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(render_snapshot.client_snapshot.lock_mode, LockMode::Locked);
    assert_eq!(
        render_snapshot.client_snapshot.last_settled_lock_command_id,
        Some(lock_command_id)
    );
    assert!(render_snapshot.client_snapshot.is_mouse_selection_enabled);
}

#[test]
fn a_pane_without_a_terminal_engine_has_no_grid_view() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    // No engine inserted for pane_id.

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(render_snapshot.pane_snapshots.len(), 1);
    assert_eq!(render_snapshot.pane_snapshots[0].pane_id, pane_id);
    assert_eq!(render_snapshot.pane_snapshots[0].terminal_grid_view, None);
    assert!(!render_snapshot.pane_snapshots[0].cursor_snapshot.is_visible);
    assert_eq!(render_snapshot.pane_snapshots[0].pane_title, None);
}

#[test]
fn build_snapshot_carries_the_live_terminal_grid_and_cursor() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 24,
    });
    let _ = terminal_engine.process_pty_output(b"hi");
    server
        .terminal_engine_by_pane_id
        .insert(pane_id, terminal_engine);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let pane_snapshot = &render_snapshot.pane_snapshots[0];

    // Cursor advanced two columns, still visible.
    assert_eq!(pane_snapshot.cursor_snapshot.row_index, 0);
    assert_eq!(pane_snapshot.cursor_snapshot.column_index, 2);
    assert!(pane_snapshot.cursor_snapshot.is_visible);

    // The shared row snapshots carry the printed cells at offset 0.
    let grid_view = pane_snapshot
        .terminal_grid_view
        .as_ref()
        .expect("grid view");
    assert_eq!(grid_view.view_row_offset, 0);
    assert_eq!(
        grid_view.get_cell(0, 0).map(|cell| cell.get_character()),
        Some('h')
    );
    assert_eq!(
        grid_view.get_cell(0, 1).map(|cell| cell.get_character()),
        Some('i')
    );

    // Mode/scrollback passthroughs read from the engine.
    assert!(!pane_snapshot.is_reverse_video);
    assert_eq!(pane_snapshot.scrollback_metadata.retained_line_count, 0);

    // A shell that sent no DECSCUSR asks for no cursor shape.
    assert_eq!(pane_snapshot.cursor_snapshot.shape, None);
    assert!(!pane_snapshot.cursor_snapshot.is_blinking);
}

#[test]
fn build_snapshot_carries_the_cursor_style_the_pane_asked_for() {
    // The bytes vim writes on entering insert mode: DECSCUSR "blinking bar".
    // The snapshot carries the bar shape and the blink flag.
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 80,
            row_count: 24,
        }),
    );

    server.handle_pty_output(pane_id, b"\x1b[5 q", SystemTime::UNIX_EPOCH, Instant::now());
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        render_snapshot.pane_snapshots[0].cursor_snapshot.shape,
        Some(CursorShape::Bar)
    );
    assert!(
        render_snapshot.pane_snapshots[0]
            .cursor_snapshot
            .is_blinking
    );

    // Leaving insert mode: back to a steady block.
    server.handle_pty_output(pane_id, b"\x1b[2 q", SystemTime::UNIX_EPOCH, Instant::now());
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        render_snapshot.pane_snapshots[0].cursor_snapshot.shape,
        Some(CursorShape::Block)
    );
    assert!(
        !render_snapshot.pane_snapshots[0]
            .cursor_snapshot
            .is_blinking
    );

    // vim exiting: `CSI 0 SP q` resets the cursor style, and the pane asks for
    // no cursor shape.
    server.handle_pty_output(pane_id, b"\x1b[0 q", SystemTime::UNIX_EPOCH, Instant::now());
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        render_snapshot.pane_snapshots[0].cursor_snapshot.shape,
        None
    );
    assert!(
        !render_snapshot.pane_snapshots[0]
            .cursor_snapshot
            .is_blinking
    );
}

#[test]
fn a_frozen_snapshot_keeps_its_grid_when_the_engine_writes_again() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 24,
    });
    let _ = terminal_engine.process_pty_output(b"A");
    server
        .terminal_engine_by_pane_id
        .insert(pane_id, terminal_engine);

    // Freeze frame 1 while cell (0, 0) holds 'A'.
    let first_render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    // The engine writes more output after the freeze: CR home, then overwrite (0, 0).
    let _ = server
        .terminal_engine_by_pane_id
        .get_mut(&pane_id)
        .expect("terminal engine")
        .process_pty_output(b"\rB");

    // The first frame's row snapshot still shows the glyph from before the
    // write: the write took the row's snapshot away and left the frozen one
    // unchanged.
    let first_grid = first_render_snapshot.pane_snapshots[0]
        .terminal_grid_view
        .as_ref()
        .expect("grid view");
    assert_eq!(
        first_grid.get_cell(0, 0).map(|cell| cell.get_character()),
        Some('A')
    );

    // A fresh snapshot reflects the new write.
    let second_render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let second_grid = second_render_snapshot.pane_snapshots[0]
        .terminal_grid_view
        .as_ref()
        .expect("grid view");
    assert_eq!(
        second_grid.get_cell(0, 0).map(|cell| cell.get_character()),
        Some('B')
    );
}

/// A runtime whose one client views one pane of a 200×50 terminal engine.
fn build_runtime_with_one_wide_pane() -> (Server, PaneId, ClientId) {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 200,
        row_count: 50,
    });
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 200,
            row_count: 50,
        }),
    );
    (server, pane_id, client_id)
}

/// The row snapshots of the first pane's grid view in `render_snapshot`.
fn list_first_pane_row_snapshots(render_snapshot: &RenderSnapshot) -> &[Arc<RowSnapshot>] {
    &render_snapshot.pane_snapshots[0]
        .terminal_grid_view
        .as_ref()
        .expect("grid view")
        .row_snapshots
}

/// The indexes of the rows that `first_row_snapshots` and
/// `second_row_snapshots` hold as one shared snapshot.
fn list_shared_row_indexes(
    first_row_snapshots: &[Arc<RowSnapshot>],
    second_row_snapshots: &[Arc<RowSnapshot>],
) -> Vec<usize> {
    first_row_snapshots
        .iter()
        .zip(second_row_snapshots)
        .enumerate()
        .filter(|(_, (first_row_snapshot, second_row_snapshot))| {
            Arc::ptr_eq(first_row_snapshot, second_row_snapshot)
        })
        .map(|(row_index, _)| row_index)
        .collect()
}

#[test]
fn a_frame_after_a_write_to_row_seven_shares_every_other_row_with_the_frame_before() {
    let (mut server, pane_id, client_id) = build_runtime_with_one_wide_pane();
    let first_render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    let _ = server
        .terminal_engine_by_pane_id
        .get_mut(&pane_id)
        .expect("terminal engine")
        .process_pty_output(b"\x1b[8;1Hx");
    let second_render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    let second_row_snapshots = list_first_pane_row_snapshots(&second_render_snapshot);
    assert_eq!(second_row_snapshots.len(), 50);
    assert_eq!(
        list_shared_row_indexes(
            list_first_pane_row_snapshots(&first_render_snapshot),
            second_row_snapshots
        ),
        (0..50)
            .filter(|row_index| *row_index != 7)
            .collect::<Vec<usize>>()
    );
    assert_eq!(
        second_row_snapshots[7].list_row_cells()[0].get_character(),
        'x'
    );
}

#[test]
fn two_frames_with_no_write_between_them_share_every_row() {
    let (server, _pane_id, client_id) = build_runtime_with_one_wide_pane();

    let first_render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let second_render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        list_shared_row_indexes(
            list_first_pane_row_snapshots(&first_render_snapshot),
            list_first_pane_row_snapshots(&second_render_snapshot)
        ),
        (0..50).collect::<Vec<usize>>()
    );
}

#[test]
fn building_a_snapshot_leaves_terminal_image_state_unchanged() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);

    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 24,
    });
    let _ =
        terminal_engine.process_pty_output(b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=1,C=1;/wAA/w==\x1b\\");
    let terminal_state_before_insert = terminal_engine.get_terminal_state().clone();
    server
        .terminal_engine_by_pane_id
        .insert(pane_id, terminal_engine);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let terminal_state_after_insert = server
        .terminal_engine_by_pane_id
        .get(&pane_id)
        .expect("terminal engine")
        .get_terminal_state();

    assert_eq!(terminal_state_after_insert, &terminal_state_before_insert);
    assert_eq!(
        render_snapshot.pane_snapshots[0]
            .image_placement_snapshots
            .len(),
        1
    );
    assert_eq!(
        render_snapshot.pane_snapshots[0].image_placement_snapshots[0].get_anchor_cell(),
        (0, 0)
    );
    assert_eq!(
        render_snapshot.pane_snapshots[0].image_placement_snapshots[0]
            .get_image_record()
            .expect("the local snapshot carries image content")
            .image
            .rgba_bytes,
        vec![255, 0, 0, 255]
    );
}

#[test]
fn native_image_fragments_keep_one_content_id_across_snapshot_placements() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);

    let image_bytes = b"\x1b]1337;File=inline=1;width=3;height=1;preserveAspectRatio=0:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\x07";
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 24,
    });
    let mut image_output_bytes = image_bytes.to_vec();
    image_output_bytes.extend_from_slice(b"\x1b[1;2Hx");
    let _ = terminal_engine.process_pty_output(&image_output_bytes);

    let image_placement_fragments = terminal_engine
        .get_terminal_state()
        .list_image_placements_for_view(0);
    assert_eq!(image_placement_fragments.len(), 2);
    assert_ne!(
        image_placement_fragments[0].get_image_placement_id(),
        image_placement_fragments[1].get_image_placement_id()
    );
    assert_eq!(
        image_placement_fragments[0].get_image_content_id(),
        image_placement_fragments[1].get_image_content_id()
    );
    let image_content_id = image_placement_fragments[0].get_image_content_id();
    server
        .terminal_engine_by_pane_id
        .insert(pane_id, terminal_engine);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let image_placement_snapshots = &render_snapshot.pane_snapshots[0].image_placement_snapshots;
    assert_eq!(image_placement_snapshots.len(), 2);
    assert_ne!(
        image_placement_snapshots[0].get_placement_id(),
        image_placement_snapshots[1].get_placement_id()
    );
    assert_eq!(
        image_placement_snapshots[0].get_image_content_id(),
        image_content_id
    );
    assert_eq!(
        image_placement_snapshots[1].get_image_content_id(),
        image_content_id
    );
}

#[test]
fn effective_size_is_each_clients_own_pane_area_not_the_smallest_viewers() {
    let mut server = build_test_runtime();
    let (mut session, session_id, tab_id, pane_id, big_client_id) =
        build_session_with_client(Size {
            column_count: 80,
            row_count: 24,
        });

    // A second client views the same tab at a smaller viewport.
    let small_client_id = ClientId::new();
    let mut small_client = Client::from_attachment(
        small_client_id,
        session_id,
        SystemTime::now(),
        Size {
            column_count: 40,
            row_count: 10,
        },
        None,
        tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-client".to_string(),
        0,
    );
    small_client.update_focused_pane(tab_id, pane_id);
    attach_client_record(&mut session, small_client);
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(big_client_id).expect("snapshot");
    // The requesting client's own viewport is unchanged...
    assert_eq!(
        render_snapshot.client_snapshot.viewport_size,
        Size {
            column_count: 80,
            row_count: 24
        }
    );
    // ...and the tab is solved at the requesting client's own pane area.
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
        Size {
            column_count: 80,
            row_count: 22
        }
    );
}

#[test]
fn build_snapshot_for_a_starving_sole_viewer_suppresses_every_pane() {
    let mut server = build_test_runtime();
    let (mut session, session_id, tab_id, pane_id, client_id) = build_session_with_client_reporting(
        Size {
            column_count: 80,
            row_count: 24,
        },
        Some(PaneArea::Starving),
    );
    let second_pane_id = PaneId::new();
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(second_pane_id))
        .expect("unique pane id");
    let _ = session.update_tab_layout(
        tab_id,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![LayoutNode::Pane(pane_id), LayoutNode::Pane(second_pane_id)],
        )),
    );
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 80,
            row_count: 24,
        }),
    );
    server.terminal_engine_by_pane_id.insert(
        second_pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 80,
            row_count: 24,
        }),
    );

    // The tab's only viewer contributes no pane area: the tab solves at 0x0,
    // every pane is suppressed, and the client still gets a frame.
    let render_snapshot = server.build_snapshot(client_id).expect("a frame");
    assert_eq!(
        render_snapshot.client_snapshot.viewport_size,
        Size {
            column_count: 80,
            row_count: 24
        }
    );
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
        Size {
            column_count: 0,
            row_count: 0
        }
    );
    assert!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed
    );
    let pane_slot_rows: Vec<(PaneId, bool, bool, Option<Rect>)> = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .map(|pane_slot| {
            (
                pane_slot.pane_id,
                pane_slot.is_suppressed,
                pane_slot.is_visible,
                pane_slot.content_rect,
            )
        })
        .collect();
    assert_eq!(
        pane_slot_rows,
        vec![
            (pane_id, true, false, None),
            (second_pane_id, true, false, None)
        ]
    );
}

#[test]
fn build_snapshot_for_a_starving_viewer_solves_at_zero() {
    let mut server = build_test_runtime();
    let (mut session, session_id, tab_id, pane_id, starving_client_id) =
        build_session_with_client_reporting(
            Size {
                column_count: 80,
                row_count: 24,
            },
            Some(PaneArea::Starving),
        );

    // A second client views the same tab at a smaller viewport, reporting no
    // pane area of its own.
    let sizing_client_id = ClientId::new();
    let mut sizing_client = Client::from_attachment(
        sizing_client_id,
        session_id,
        SystemTime::now(),
        Size {
            column_count: 40,
            row_count: 10,
        },
        None,
        tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-client".to_string(),
        0,
    );
    sizing_client.update_focused_pane(tab_id, pane_id);
    attach_client_record(&mut session, sizing_client);
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(starving_client_id).expect("snapshot");
    // The requesting client's own viewport is unchanged...
    assert_eq!(
        render_snapshot.client_snapshot.viewport_size,
        Size {
            column_count: 80,
            row_count: 24
        }
    );
    // ...and the starving client draws the too-small overlay at a `0x0` solve.
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
        Size {
            column_count: 0,
            row_count: 0
        }
    );
}

#[test]
fn tabs_metadata_covers_every_tab_in_index_order_with_the_viewed_tab_active() {
    let mut server = build_test_runtime();
    let (mut session, session_id, first_tab_id, _pane_id, client_id) =
        build_session_with_client(Size {
            column_count: 80,
            row_count: 24,
        });

    // A second tab the client is not viewing.
    let second_tab_id = TabId::new();
    let second_pane_id = PaneId::new();
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(second_pane_id))
        .expect("unique pane id");
    session.tabs.insert(
        second_tab_id,
        build_tab(second_tab_id, "t2", 1, LayoutNode::Pane(second_pane_id)),
    );
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(render_snapshot.session_snapshot.tabs_metadata.len(), 2);
    assert_eq!(
        render_snapshot.session_snapshot.tabs_metadata[0].tab_index,
        0
    );
    assert_eq!(
        render_snapshot.session_snapshot.tabs_metadata[1].tab_index,
        1
    );

    // Only the client's viewed tab is active.
    let active_tab_ids: Vec<TabId> = render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter()
        .filter(|tab_metadata| tab_metadata.is_active)
        .map(|tab_metadata| tab_metadata.tab_id)
        .collect();
    assert_eq!(active_tab_ids, vec![first_tab_id]);
    assert_eq!(
        render_snapshot.session_snapshot.active_tab_snapshot.tab_id,
        first_tab_id
    );
}

#[test]
fn tabs_metadata_is_ordered_by_index_not_by_tab_id() {
    let mut server = build_test_runtime();
    let (mut session, session_id, first_tab_id, _pane_id, client_id) =
        build_session_with_client(Size {
            column_count: 80,
            row_count: 24,
        });

    // Two more tabs, added with the higher index first. `session.tabs` is keyed
    // by tab id, so map order says nothing about bar order.
    let add_session_tab = |session: &mut Session, tab_index: usize| {
        let tab_id = TabId::new();
        let pane_id = PaneId::new();
        session
            .panes
            .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
            .expect("unique pane id");
        session.tabs.insert(
            tab_id,
            build_tab(
                tab_id,
                &format!("t{tab_index}"),
                tab_index,
                LayoutNode::Pane(pane_id),
            ),
        );
        tab_id
    };
    let third_tab_id = add_session_tab(&mut session, 3);
    let second_tab_id = add_session_tab(&mut session, 1);
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    let tab_metadata_rows: Vec<(TabId, usize, bool)> = render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter()
        .map(|tab_metadata| {
            (
                tab_metadata.tab_id,
                tab_metadata.tab_index,
                tab_metadata.is_active,
            )
        })
        .collect();
    assert_eq!(
        tab_metadata_rows,
        vec![
            (first_tab_id, 0, true),
            (second_tab_id, 1, false),
            (third_tab_id, 3, false),
        ]
    );
}

#[test]
fn session_lookups_return_none_for_ids_no_session_holds() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, _pane_id, _client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);

    assert_eq!(
        server
            .get_session_for_client(ClientId::new())
            .map(|session| session.session_id),
        None
    );
    assert_eq!(
        server
            .get_session_for_pane(PaneId::new())
            .map(|session| session.session_id),
        None
    );
    assert_eq!(
        server
            .get_session_for_client_mut(ClientId::new())
            .map(|session| session.session_id),
        None
    );
    assert_eq!(
        server
            .get_session_for_pane_mut(PaneId::new())
            .map(|session| session.session_id),
        None
    );
}

#[test]
fn session_lookups_pick_the_owner_when_the_server_holds_several_sessions() {
    let mut server = build_test_runtime();
    let (first_session, first_session_id, _first_tab_id, first_pane_id, first_client_id) =
        build_session_with_client(Size {
            column_count: 80,
            row_count: 24,
        });
    let (second_session, second_session_id, _second_tab_id, second_pane_id, second_client_id) =
        build_session_with_client(Size {
            column_count: 80,
            row_count: 24,
        });
    server.session_by_id.insert(first_session_id, first_session);
    server
        .session_by_id
        .insert(second_session_id, second_session);

    assert_eq!(
        server
            .get_session_for_client(first_client_id)
            .map(|session| session.session_id),
        Some(first_session_id)
    );
    assert_eq!(
        server
            .get_session_for_client(second_client_id)
            .map(|session| session.session_id),
        Some(second_session_id)
    );
    assert_eq!(
        server
            .get_session_for_pane(first_pane_id)
            .map(|session| session.session_id),
        Some(first_session_id)
    );
    assert_eq!(
        server
            .get_session_for_pane(second_pane_id)
            .map(|session| session.session_id),
        Some(second_session_id)
    );

    // The mutable twins resolve the same way.
    assert_eq!(
        server
            .get_session_for_client_mut(second_client_id)
            .map(|session| session.session_id),
        Some(second_session_id)
    );
    assert_eq!(
        server
            .get_session_for_pane_mut(first_pane_id)
            .map(|session| session.session_id),
        Some(first_session_id)
    );
}

#[test]
fn snapshot_follows_live_output_when_the_client_has_not_scrolled() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 8,
            row_count: 1,
        }),
    );
    server.handle_pty_output(pane_id, b"\n\n\n", SystemTime::UNIX_EPOCH, Instant::now()); // three retained lines

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let pane_snapshot = render_snapshot.find_pane_snapshot(pane_id).expect("pane");
    assert_eq!(
        pane_snapshot
            .terminal_grid_view
            .as_ref()
            .unwrap()
            .view_row_offset,
        0
    );
    assert_eq!(pane_snapshot.scrollback_metadata.retained_line_count, 3);
}

#[test]
fn snapshot_carries_the_clients_scrolled_back_offset() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 8,
            row_count: 1,
        }),
    );
    server.handle_pty_output(pane_id, b"\n\n\n", SystemTime::UNIX_EPOCH, Instant::now());
    server.scroll_up(client_id, pane_id, 2);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let pane_snapshot = render_snapshot.find_pane_snapshot(pane_id).expect("pane");
    // The scrolled offset reaches the renderer as the view offset.
    assert_eq!(
        pane_snapshot
            .terminal_grid_view
            .as_ref()
            .unwrap()
            .view_row_offset,
        2
    );
    assert_eq!(pane_snapshot.scrollback_metadata.retained_line_count, 3);
}

#[test]
fn snapshot_reports_a_live_offset_for_a_scrolled_client_on_the_alternate_screen() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 8,
            row_count: 1,
        }),
    );
    server.handle_pty_output(pane_id, b"\n\n\n", SystemTime::UNIX_EPOCH, Instant::now());
    server.scroll_up(client_id, pane_id, 2);
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    ); // enter the alternate screen

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let pane_snapshot = render_snapshot.find_pane_snapshot(pane_id).expect("pane");
    // The alternate screen keeps no scrollback: the client's stored offset does
    // not apply there, so the renderer sees effective offset 0.
    assert_eq!(
        pane_snapshot
            .terminal_grid_view
            .as_ref()
            .unwrap()
            .view_row_offset,
        0
    );
}

#[test]
fn shorten_home_replaces_the_prefix_only_on_a_path_boundary() {
    use super::shorten_home_path;
    use std::path::Path;
    let home_path = Some("/home/user");
    assert_eq!(shorten_home_path(Path::new("/home/user"), home_path), "~");
    assert_eq!(
        shorten_home_path(Path::new("/home/user/koshi"), home_path),
        "~/koshi"
    );
    // A sibling directory sharing the prefix text is NOT under home.
    assert_eq!(
        shorten_home_path(Path::new("/home/user2/x"), home_path),
        "/home/user2/x"
    );
    assert_eq!(shorten_home_path(Path::new("/tmp"), None), "/tmp");
}

// ============================================================================
// Highlight resolution: absolute line numbers to the rows a frame shows
// ============================================================================

/// A runtime with one client and a pane whose terminal has received terminal input bytes.
fn build_runtime_with_terminal_input(terminal_input_bytes: &[u8]) -> (Server, PaneId, ClientId) {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    server.session_by_id.insert(session_id, session);
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 24,
    });
    let _ = terminal_engine.process_pty_output(terminal_input_bytes);
    server
        .terminal_engine_by_pane_id
        .insert(pane_id, terminal_engine);
    (server, pane_id, client_id)
}

/// The highlight rows of the first pane in `client_id`'s frame, or `None` when
/// that pane has none.
pub(crate) fn find_selection_row_spans(
    server: &Server,
    client_id: ClientId,
) -> Option<Vec<(u16, u16, u16)>> {
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    render_snapshot.pane_snapshots[0]
        .selection_spans
        .as_ref()
        .map(|selection_spans| selection_spans.row_spans.clone())
}

fn build_character_selection(anchor: GridPosition, cursor: GridPosition) -> Selection {
    Selection {
        selection_kind: SelectionKind::Character,
        anchor,
        cursor,
    }
}

#[test]
fn a_pane_with_no_highlight_carries_none() {
    let (server, _pane_id, client_id) = build_runtime_with_terminal_input(b"hello");
    assert_eq!(find_selection_row_spans(&server, client_id), None);
}

#[test]
fn a_highlight_on_one_row_is_one_span() {
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(b"hello world");
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 0,
                    column_index: 6,
                },
                GridPosition {
                    row_index: 0,
                    column_index: 10,
                },
            ),
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(0, 6, 10)])
    );
}

#[test]
fn a_highlight_over_three_rows_runs_with_the_text() {
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(b"a\r\nb\r\nc\r\nd");
    // From column 12 of row 1 to column 33 of row 3: the first row runs to its
    // end, the middle row is whole, the last stops at its column.
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 1,
                    column_index: 12,
                },
                GridPosition {
                    row_index: 3,
                    column_index: 33,
                },
            ),
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(1, 12, 79), (2, 0, 79), (3, 0, 33)])
    );
}

#[test]
fn a_block_highlight_is_the_same_columns_on_every_row() {
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(b"a\r\nb\r\nc");
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            Selection {
                selection_kind: SelectionKind::Block,
                anchor: GridPosition {
                    row_index: 0,
                    column_index: 4,
                },
                cursor: GridPosition {
                    row_index: 2,
                    column_index: 9,
                },
            },
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(0, 4, 9), (1, 4, 9), (2, 4, 9)]),
        "a rectangle, not a run of text"
    );
}

#[test]
fn a_block_dragged_leftward_still_covers_the_columns_between() {
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(b"a\r\nb");
    // The anchor's column is to the RIGHT of the cursor's.
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            Selection {
                selection_kind: SelectionKind::Block,
                anchor: GridPosition {
                    row_index: 0,
                    column_index: 9,
                },
                cursor: GridPosition {
                    row_index: 1,
                    column_index: 4,
                },
            },
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(0, 4, 9), (1, 4, 9)])
    );
}

#[test]
fn a_highlight_ending_on_a_wide_glyph_covers_its_whole_cell() {
    // `a世b`: the wide glyph is at column 1 and its blank half at column 2. A
    // selection ending on the glyph reaches its left column, and the renderer
    // paints the 2-wide glyph from there and skips the width-0 half. The
    // highlight covers the whole glyph.
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input("a世b".as_bytes());
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 0,
                    column_index: 0,
                },
                GridPosition {
                    row_index: 0,
                    column_index: 1,
                },
            ),
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(0, 0, 1)])
    );
}

#[test]
fn word_and_line_highlights_run_with_the_text_like_a_character_one() {
    for selection_kind in [SelectionKind::Word, SelectionKind::Line] {
        let (mut server, pane_id, client_id) =
            build_runtime_with_terminal_input(b"a\r\nb\r\nc\r\nd");
        server
            .get_client_mut(client_id)
            .expect("client")
            .set_selection(
                pane_id,
                Selection {
                    selection_kind,
                    anchor: GridPosition {
                        row_index: 1,
                        column_index: 12,
                    },
                    cursor: GridPosition {
                        row_index: 3,
                        column_index: 33,
                    },
                },
            );

        assert_eq!(
            find_selection_row_spans(&server, client_id),
            Some(vec![(1, 12, 79), (2, 0, 79), (3, 0, 33)]),
            "{selection_kind:?} resolves to the same rows as a character highlight"
        );
    }
}

#[test]
fn a_highlight_below_the_bottom_of_the_view_is_not_drawn() {
    // Five characters through a 24-row screen: nothing has scrolled off, so the
    // frame shows absolute lines 0..=23. Line 30 is below all of them.
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(b"hello");
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 30,
                    column_index: 0,
                },
                GridPosition {
                    row_index: 30,
                    column_index: 4,
                },
            ),
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        None,
        "nothing of it is on screen"
    );
    assert!(
        server
            .build_snapshot(client_id)
            .expect("snapshot")
            .pane_snapshots[0]
            .has_selection,
        "the client still holds a highlight in the pane"
    );
}

#[test]
fn a_highlight_starting_past_the_last_column_draws_no_row() {
    // The pane is 80 columns wide, so columns 90..=95 are off the right edge
    // and the row they name carries no span at all.
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(b"hello");
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 0,
                    column_index: 90,
                },
                GridPosition {
                    row_index: 0,
                    column_index: 95,
                },
            ),
        );

    assert_eq!(find_selection_row_spans(&server, client_id), None);
}

#[test]
fn a_highlight_the_view_has_scrolled_past_is_not_drawn() {
    // 30 lines through a 24-row screen: rows 0..=6 are in history, and the view
    // follows live output, so a highlight back at row 1 is off screen.
    let mut terminal_input_bytes = Vec::new();
    for line_number in 0..30 {
        terminal_input_bytes.extend_from_slice(format!("line{line_number}\r\n").as_bytes());
    }
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(&terminal_input_bytes);
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 1,
                    column_index: 0,
                },
                GridPosition {
                    row_index: 1,
                    column_index: 3,
                },
            ),
        );

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        None,
        "nothing of it is on screen"
    );
    assert!(
        server
            .build_snapshot(client_id)
            .expect("snapshot")
            .pane_snapshots[0]
            .has_selection,
        "the client still holds a highlight in the pane, so the wheel still \
         scrolls koshi's own view"
    );
}

#[test]
fn scrolling_back_to_a_highlight_draws_it_again() {
    let mut terminal_input_bytes = Vec::new();
    for line_number in 0..30 {
        terminal_input_bytes.extend_from_slice(format!("line{line_number}\r\n").as_bytes());
    }
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(&terminal_input_bytes);
    let mutable_client = server.get_client_mut(client_id).expect("client");
    mutable_client.set_selection(
        pane_id,
        build_character_selection(
            GridPosition {
                row_index: 1,
                column_index: 0,
            },
            GridPosition {
                row_index: 1,
                column_index: 3,
            },
        ),
    );
    // Scroll up far enough that line 1 is back on screen.
    mutable_client.set_scroll_offset(pane_id, 7);

    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(1, 0, 3)]),
        "the same absolute row, now drawn at a screen row the scroll put it on"
    );
}

#[test]
fn a_highlight_running_off_the_top_of_the_view_starts_at_the_first_visible_row() {
    let mut terminal_input_bytes = Vec::new();
    for line_number in 0..30 {
        terminal_input_bytes.extend_from_slice(format!("line{line_number}\r\n").as_bytes());
    }
    let (mut server, pane_id, client_id) = build_runtime_with_terminal_input(&terminal_input_bytes);
    // Rows 0..=6 are in history and the view follows live, so the visible rows
    // are 7..=30. A highlight from row 2 to row 9 is half off the top.
    server
        .get_client_mut(client_id)
        .expect("client")
        .set_selection(
            pane_id,
            build_character_selection(
                GridPosition {
                    row_index: 2,
                    column_index: 4,
                },
                GridPosition {
                    row_index: 9,
                    column_index: 5,
                },
            ),
        );

    // Screen rows 0 and 1 are covered whole. Screen row 2 ends at column 5.
    assert_eq!(
        find_selection_row_spans(&server, client_id),
        Some(vec![(0, 0, 79), (1, 0, 79), (2, 0, 5)])
    );
}

// ============================================================================
// Pane titles: the reported working directory, the OSC title, and the screen
// that decides between them
// ============================================================================

/// The title the frame carries for the client's only pane.
fn get_pane_title(server: &Server, client_id: ClientId) -> Option<String> {
    server
        .build_snapshot(client_id)
        .expect("snapshot")
        .pane_snapshots[0]
        .pane_title
        .clone()
}

#[test]
fn the_pane_title_is_the_shells_reported_directory_on_the_primary_screen() {
    // OSC 2 names the window, OSC 7 reports the working directory. On the
    // primary screen the directory wins.
    let (server, _pane_id, client_id) = build_runtime_with_terminal_input(
        b"\x1b]2;window title\x07\x1b]7;file://localhost/tmp\x07",
    );

    assert_eq!(get_pane_title(&server, client_id), Some("/tmp".to_string()));
}

#[test]
fn the_pane_title_falls_back_to_the_osc_title_when_no_directory_was_reported() {
    let (server, _pane_id, client_id) =
        build_runtime_with_terminal_input(b"\x1b]2;window title\x07");

    assert_eq!(
        get_pane_title(&server, client_id),
        Some("window title".to_string())
    );
}

#[test]
fn the_pane_title_on_the_alternate_screen_is_the_apps_osc_title() {
    // `CSI ?1049h` enters the alternate screen; the reported directory no
    // longer names the pane there.
    let (server, _pane_id, client_id) = build_runtime_with_terminal_input(
        b"\x1b]2;window title\x07\x1b]7;file://localhost/tmp\x07\x1b[?1049h",
    );

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert!(render_snapshot.pane_snapshots[0].is_on_alternate_screen);
    assert_eq!(
        render_snapshot.pane_snapshots[0].pane_title.as_deref(),
        Some("window title")
    );
}

#[test]
fn a_pane_on_the_alternate_screen_with_no_osc_title_has_none() {
    let (server, _pane_id, client_id) =
        build_runtime_with_terminal_input(b"\x1b]7;file://localhost/tmp\x07\x1b[?1049h");

    assert_eq!(get_pane_title(&server, client_id), None);
}

#[test]
fn format_display_path_is_bounded_and_filtered() {
    use super::format_display_path;

    let long_path = std::path::PathBuf::from(format!("/{}", "a".repeat(4_000)));
    assert_eq!(
        format_display_path(&long_path),
        format!(
            "/{}",
            "a".repeat(koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT - 1)
        )
    );

    let hostile_path = std::path::PathBuf::from("/tmp/a\u{7f}b\u{202e}c");
    assert_eq!(format_display_path(&hostile_path), "/tmp/abc");
}

/// Add `pane_id` to `session` alone as its newest floating pane, asking for
/// the default size and holding `solved_size`, with a minimized view of it for
/// every attached client. Returns the floating pane's id.
fn add_floating_pane(session: &mut Session, pane_id: PaneId, solved_size: Size) -> FloatingPaneId {
    commit_new_floating_pane(
        session,
        pane_id,
        DEFAULT_FLOATING_PANE_SIZE,
        solved_size,
        None,
        NewPaneSpec::default(),
    )
    .expect("the set has room");
    session
        .floating_set
        .find_floating_pane_by_pane_id(pane_id)
        .expect("the pane is floating")
        .1
        .get_floating_pane_id()
}

/// The attached client `client_id` of `session`, for in-place edits.
fn get_attached_client_mut(session: &mut Session, client_id: ClientId) -> &mut Client {
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client is attached")
}

/// The pane each content snapshot of `render_snapshot` belongs to, in order.
fn list_snapshot_pane_ids(render_snapshot: &RenderSnapshot) -> Vec<PaneId> {
    render_snapshot
        .pane_snapshots
        .iter()
        .map(|pane_snapshot| pane_snapshot.pane_id)
        .collect()
}

/// The pane each floating pane slot of `render_snapshot` places, back to front.
fn list_floating_slot_pane_ids(render_snapshot: &RenderSnapshot) -> Vec<PaneId> {
    render_snapshot
        .session_snapshot
        .floating_pane_slots
        .iter()
        .map(|floating_pane_slot| floating_pane_slot.pane_id)
        .collect()
}

/// The layout area a viewer sees in a floating pane of outer size
/// `outer_size` that holds `pane_id` alone, tiled with no gap: one pane box
/// over the rows below the strip, its content inside the border. `72x22` →
/// box `(0, 0)` `72x21`, content `(1, 1)` `70x19`.
fn build_one_pane_layout_area(pane_id: PaneId, outer_size: Size) -> LayoutAreaSnapshot {
    let solved_size = Size {
        column_count: outer_size.column_count,
        row_count: outer_size.row_count - 1,
    };
    let pane_rect = Rect::from_size_at_origin(solved_size);
    LayoutAreaSnapshot {
        solved_size,
        pane_slots: vec![PaneSlot {
            pane_id,
            outer_rect: pane_rect,
            content_rect: Some(pane_rect.compute_inner_with_border()),
            is_visible: true,
            is_suppressed: false,
        }],
        stack_headers: Vec::new(),
        layout_mode: LayoutMode::Tiled,
        is_every_pane_suppressed: false,
        gap_cell_count: 0,
    }
}

/// A session whose one client has a `120x40` viewport and reports a `120x38`
/// pane area, holding one floating pane of `solved_size` that holds `pane_id`
/// alone. Returns the session, its id, the tab id, the tiled pane id, the
/// client id and the floating pane id.
fn build_session_with_floating_pane(
    pane_id: PaneId,
    solved_size: Size,
) -> (Session, SessionId, TabId, PaneId, ClientId, FloatingPaneId) {
    let (mut session, session_id, tab_id, tiled_pane_id, client_id) =
        build_session_with_client_reporting(
            Size {
                column_count: 120,
                row_count: 40,
            },
            Some(PaneArea::Reported(Size {
                column_count: 120,
                row_count: 38,
            })),
        );
    let floating_pane_id = add_floating_pane(&mut session, pane_id, solved_size);
    (
        session,
        session_id,
        tab_id,
        tiled_pane_id,
        client_id,
        floating_pane_id,
    )
}

#[test]
fn a_focused_floating_pane_gets_a_slot_placed_for_its_client() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    assert!(
        get_attached_client_mut(&mut session, client_id).focus_floating_pane(htop_floating_pane_id)
    );
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        render_snapshot.session_snapshot.floating_pane_slots,
        [FloatingPaneSlot {
            floating_pane_id: find_floating_pane_id(&server, session_id, htop_pane_id),
            pane_id: htop_pane_id,
            outer_rect: Rect::from_origin_and_size(
                Point { column: 24, row: 8 },
                Size {
                    column_count: 72,
                    row_count: 22,
                },
            ),
            is_pinned: false,
            layout_area: build_one_pane_layout_area(
                htop_pane_id,
                Size {
                    column_count: 72,
                    row_count: 22,
                },
            ),
        }]
    );
    assert_eq!(
        render_snapshot.client_snapshot.focused_pane_id,
        Some(htop_pane_id)
    );
    assert_eq!(
        render_snapshot.client_snapshot.active_tab_focused_pane_id,
        Some(tiled_pane_id)
    );
    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Shown {
            floating_pane_id: find_floating_pane_id(&server, session_id, htop_pane_id),
            pane_id: htop_pane_id,
        }]
    );
    assert_eq!(
        list_snapshot_pane_ids(&render_snapshot),
        [tiled_pane_id, htop_pane_id]
    );
}

#[test]
fn a_floating_pane_of_two_panes_names_the_front_of_the_clients_focus_history_in_its_slot() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    let logs_pane_id = PaneId::new();
    put_pane_beside_in_floating_pane(&mut session, htop_pane_id, logs_pane_id);
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    client.update_floating_pane_focused_pane(htop_floating_pane_id, logs_pane_id);
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        render_snapshot.session_snapshot.floating_pane_slots,
        [FloatingPaneSlot {
            floating_pane_id: find_floating_pane_id(&server, session_id, logs_pane_id),
            pane_id: logs_pane_id,
            outer_rect: Rect::from_origin_and_size(
                Point { column: 24, row: 8 },
                Size {
                    column_count: 72,
                    row_count: 22,
                },
            ),
            is_pinned: false,
            // `htop` beside `logs` over the `72x21` rows below the strip.
            layout_area: LayoutAreaSnapshot {
                solved_size: Size {
                    column_count: 72,
                    row_count: 21,
                },
                pane_slots: vec![
                    PaneSlot {
                        pane_id: htop_pane_id,
                        outer_rect: build_cell_rect(0, 0, 36, 21),
                        content_rect: Some(build_cell_rect(1, 1, 34, 19)),
                        is_visible: true,
                        is_suppressed: false,
                    },
                    PaneSlot {
                        pane_id: logs_pane_id,
                        outer_rect: build_cell_rect(36, 0, 36, 21),
                        content_rect: Some(build_cell_rect(37, 1, 34, 19)),
                        is_visible: true,
                        is_suppressed: false,
                    },
                ],
                stack_headers: Vec::new(),
                layout_mode: LayoutMode::Tiled,
                is_every_pane_suppressed: false,
                gap_cell_count: 0,
            },
        }]
    );
    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Shown {
            floating_pane_id: find_floating_pane_id(&server, session_id, logs_pane_id),
            pane_id: logs_pane_id,
        }]
    );
    assert_eq!(
        render_snapshot.client_snapshot.focused_pane_id,
        Some(logs_pane_id)
    );
    assert_eq!(
        list_snapshot_pane_ids(&render_snapshot),
        [tiled_pane_id, htop_pane_id, logs_pane_id]
    );

    assert!(server
        .get_client_mut(client_id)
        .expect("client")
        .minimize_floating_pane(htop_floating_pane_id));
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(render_snapshot.session_snapshot.floating_pane_slots, []);
    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Minimized {
            floating_pane_id: find_floating_pane_id(&server, session_id, logs_pane_id),
            pane_id: logs_pane_id,
            pane_title: None,
            pane_count: NonZeroUsize::new(2).expect("2 is above 0"),
            is_waiting: false,
        }]
    );
    assert_eq!(list_snapshot_pane_ids(&render_snapshot), [tiled_pane_id]);
}

#[test]
fn floating_panes_list_every_floating_pane_in_the_order_it_was_created() {
    let mut server = build_test_runtime();
    let floating_pane_size = Size {
        column_count: 20,
        row_count: 8,
    };
    let first_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, first_floating_pane_id) =
        build_session_with_floating_pane(first_pane_id, floating_pane_size);
    let second_pane_id = PaneId::new();
    let second_floating_pane_id =
        add_floating_pane(&mut session, second_pane_id, floating_pane_size);
    let third_pane_id = PaneId::new();
    let third_floating_pane_id = add_floating_pane(&mut session, third_pane_id, floating_pane_size);
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(third_floating_pane_id));
    assert!(client.focus_floating_pane(second_floating_pane_id));
    assert!(client.minimize_floating_pane(second_floating_pane_id));
    assert!(client.focus_floating_pane(first_floating_pane_id));
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [
            FloatingPane::Shown {
                floating_pane_id: find_floating_pane_id(&server, session_id, first_pane_id),
                pane_id: first_pane_id,
            },
            FloatingPane::Minimized {
                floating_pane_id: find_floating_pane_id(&server, session_id, second_pane_id),
                pane_id: second_pane_id,
                pane_title: None,
                pane_count: NonZeroUsize::MIN,
                is_waiting: false,
            },
            FloatingPane::Shown {
                floating_pane_id: find_floating_pane_id(&server, session_id, third_pane_id),
                pane_id: third_pane_id,
            },
        ]
    );
    assert_eq!(
        render_snapshot.client_snapshot.focused_pane_id,
        Some(first_pane_id)
    );
    assert_eq!(
        render_snapshot.client_snapshot.active_tab_focused_pane_id,
        Some(tiled_pane_id)
    );
}

#[test]
fn a_minimized_floating_pane_gets_no_slot_and_no_content() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    assert!(client.minimize_floating_pane(htop_floating_pane_id));
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(render_snapshot.session_snapshot.floating_pane_slots, []);
    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Minimized {
            floating_pane_id: find_floating_pane_id(&server, session_id, htop_pane_id),
            pane_id: htop_pane_id,
            pane_title: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        }]
    );
    assert_eq!(list_snapshot_pane_ids(&render_snapshot), [tiled_pane_id]);
}

#[test]
fn a_minimized_floating_pane_keeps_its_title_in_the_floating_pane_list() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, _tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    assert!(client.minimize_floating_pane(htop_floating_pane_id));
    server.session_by_id.insert(session_id, session);
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 70,
        row_count: 18,
    });
    let _ = terminal_engine.process_pty_output(b"\x1b]2;htop\x07\x1b[?1049h");
    server
        .terminal_engine_by_pane_id
        .insert(htop_pane_id, terminal_engine);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(render_snapshot.session_snapshot.floating_pane_slots, []);
    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Minimized {
            floating_pane_id: find_floating_pane_id(&server, session_id, htop_pane_id),
            pane_id: htop_pane_id,
            pane_title: Some("htop".to_string()),
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        }]
    );
}

#[test]
fn a_floating_pane_the_client_never_focused_gets_no_slot_and_no_content() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (session, session_id, _tab_id, tiled_pane_id, client_id, _htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(render_snapshot.session_snapshot.floating_pane_slots, []);
    assert_eq!(list_snapshot_pane_ids(&render_snapshot), [tiled_pane_id]);
    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Minimized {
            floating_pane_id: find_floating_pane_id(&server, session_id, htop_pane_id),
            pane_id: htop_pane_id,
            pane_title: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        }]
    );
}

#[test]
fn a_client_resized_to_a_pane_area_narrower_than_five_columns_gets_no_floating_slot() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 20,
                row_count: 6,
            },
        );
    assert!(
        get_attached_client_mut(&mut session, client_id).focus_floating_pane(htop_floating_pane_id)
    );
    server.session_by_id.insert(session_id, session);

    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 3,
            row_count: 40,
        },
        Some(PaneArea::Reported(Size {
            column_count: 3,
            row_count: 38,
        })),
        false,
        None,
    );
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(render_snapshot.session_snapshot.floating_pane_slots, []);
    assert_eq!(list_snapshot_pane_ids(&render_snapshot), [tiled_pane_id]);
    assert_eq!(
        server.session_by_id[&session_id]
            .clients
            .get_client_by_id(client_id)
            .expect("the client is attached")
            .list_shown_floating_pane_ids(),
        []
    );
}

#[test]
fn floating_slots_follow_the_shown_order_and_a_refocus_moves_a_pane_to_the_top() {
    let mut server = build_test_runtime();
    let first_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, first_floating_pane_id) =
        build_session_with_floating_pane(
            first_pane_id,
            Size {
                column_count: 20,
                row_count: 6,
            },
        );
    let second_pane_id = PaneId::new();
    let second_floating_pane_id = add_floating_pane(
        &mut session,
        second_pane_id,
        Size {
            column_count: 20,
            row_count: 6,
        },
    );
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(first_floating_pane_id));
    assert!(client.focus_floating_pane(second_floating_pane_id));
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        list_floating_slot_pane_ids(&render_snapshot),
        [first_pane_id, second_pane_id]
    );
    assert_eq!(
        list_snapshot_pane_ids(&render_snapshot),
        [tiled_pane_id, first_pane_id, second_pane_id]
    );

    assert!(!server
        .get_client_mut(client_id)
        .expect("client")
        .focus_floating_pane(first_floating_pane_id));
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        list_floating_slot_pane_ids(&render_snapshot),
        [second_pane_id, first_pane_id]
    );
    assert_eq!(
        list_snapshot_pane_ids(&render_snapshot),
        [tiled_pane_id, second_pane_id, first_pane_id]
    );
}

#[test]
fn a_second_floating_pane_at_the_default_position_cascades_one_step() {
    let mut server = build_test_runtime();
    let (mut session, session_id, _tab_id, _tiled_pane_id, client_id) =
        build_session_with_client_reporting(
            Size {
                column_count: 80,
                row_count: 24,
            },
            Some(PaneArea::Reported(Size {
                column_count: 80,
                row_count: 22,
            })),
        );
    for pane_id in [PaneId::new(), PaneId::new()] {
        let floating_pane_id = add_floating_pane(
            &mut session,
            pane_id,
            Size {
                column_count: 48,
                row_count: 13,
            },
        );
        assert!(
            get_attached_client_mut(&mut session, client_id).focus_floating_pane(floating_pane_id)
        );
    }
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    let outer_rects: Vec<Rect> = render_snapshot
        .session_snapshot
        .floating_pane_slots
        .iter()
        .map(|floating_pane_slot| floating_pane_slot.outer_rect)
        .collect();
    assert_eq!(
        outer_rects,
        [
            Rect::from_origin_and_size(
                Point { column: 16, row: 4 },
                Size {
                    column_count: 48,
                    row_count: 13,
                },
            ),
            Rect::from_origin_and_size(
                Point { column: 18, row: 5 },
                Size {
                    column_count: 48,
                    row_count: 13,
                },
            ),
        ]
    );
}

#[test]
fn a_pinned_floating_pane_is_marked_pinned_at_its_pinned_cell() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, _tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 20,
                row_count: 6,
            },
        );
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    client.pin_floating_pane(htop_floating_pane_id, Point { column: 10, row: 3 });
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        render_snapshot.session_snapshot.floating_pane_slots,
        [FloatingPaneSlot {
            floating_pane_id: find_floating_pane_id(&server, session_id, htop_pane_id),
            pane_id: htop_pane_id,
            outer_rect: Rect::from_origin_and_size(
                Point { column: 10, row: 3 },
                Size {
                    column_count: 20,
                    row_count: 6,
                },
            ),
            is_pinned: true,
            layout_area: build_one_pane_layout_area(
                htop_pane_id,
                Size {
                    column_count: 20,
                    row_count: 6,
                },
            ),
        }]
    );
}

#[test]
fn two_clients_place_one_floating_pane_at_the_same_size_and_their_own_cells() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, tab_id, tiled_pane_id, moving_client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 48,
                row_count: 13,
            },
        );
    let default_position_client_id = ClientId::new();
    let mut default_position_client = Client::from_attachment(
        default_position_client_id,
        session_id,
        SystemTime::now(),
        Size {
            column_count: 80,
            row_count: 24,
        },
        Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 22,
        })),
        tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-default-position".to_string(),
        1,
    );
    default_position_client.update_focused_pane(tab_id, tiled_pane_id);
    attach_client_record(&mut session, default_position_client);
    assert!(
        get_attached_client_mut(&mut session, default_position_client_id)
            .focus_floating_pane(htop_floating_pane_id)
    );
    let moving_client = get_attached_client_mut(&mut session, moving_client_id);
    assert!(moving_client.focus_floating_pane(htop_floating_pane_id));
    assert!(moving_client
        .set_floating_pane_position(htop_floating_pane_id, Point { column: 60, row: 2 }));
    server.session_by_id.insert(session_id, session);

    let moving_client_snapshot = server.build_snapshot(moving_client_id).expect("snapshot");
    let default_position_client_snapshot = server
        .build_snapshot(default_position_client_id)
        .expect("snapshot");

    let solved_size = Size {
        column_count: 48,
        row_count: 13,
    };
    assert_eq!(
        moving_client_snapshot.session_snapshot.floating_pane_slots[0].outer_rect,
        Rect::from_origin_and_size(Point { column: 60, row: 2 }, solved_size)
    );
    assert_eq!(
        default_position_client_snapshot
            .session_snapshot
            .floating_pane_slots[0]
            .outer_rect,
        Rect::from_origin_and_size(Point { column: 16, row: 4 }, solved_size)
    );
}

#[test]
fn a_floating_pane_carries_its_content_at_the_clients_scroll_offset() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, _tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    client.set_scroll_offset(htop_pane_id, 7);
    server.session_by_id.insert(session_id, session);
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 70,
        row_count: 18,
    });
    let mut terminal_input_bytes = Vec::new();
    for line_number in 0..30 {
        terminal_input_bytes.extend_from_slice(format!("line{line_number}\r\n").as_bytes());
    }
    let _ = terminal_engine.process_pty_output(&terminal_input_bytes);
    server
        .terminal_engine_by_pane_id
        .insert(htop_pane_id, terminal_engine);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    let floating_pane_snapshot = &render_snapshot.pane_snapshots[1];
    assert_eq!(floating_pane_snapshot.pane_id, htop_pane_id);
    assert_eq!(
        floating_pane_snapshot
            .terminal_grid_view
            .as_ref()
            .expect("grid view")
            .view_row_offset,
        7
    );
}

/// A bell attention raised at the Unix epoch.
fn build_bell_attention() -> Attention {
    Attention::from_pending_reason(
        SystemTime::UNIX_EPOCH,
        koshi_core::attention::PendingAttentionReason {
            reason: AttentionReason::Bell,
            withdrawable_notification_id: None,
        },
    )
}

/// Each tab of `render_snapshot`'s tab bar as its name and whether a pane of
/// its layout tree waits for a person.
fn list_tab_waiting_marks(render_snapshot: &RenderSnapshot) -> Vec<(String, bool)> {
    render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter()
        .map(|tab_metadata| (tab_metadata.tab_name.clone(), tab_metadata.has_waiting_pane))
        .collect()
}

/// Whether the pane snapshot of `pane_id` waits for a person. `None` when the
/// frame carries no snapshot of the pane.
fn find_pane_waiting_mark(render_snapshot: &RenderSnapshot, pane_id: PaneId) -> Option<bool> {
    render_snapshot
        .find_pane_snapshot(pane_id)
        .map(|pane_snapshot| pane_snapshot.is_waiting)
}

#[test]
fn a_waiting_pane_in_the_viewed_tab_marks_its_snapshot_its_tab_and_the_count_with_or_without_an_engine(
) {
    for has_terminal_engine in [true, false] {
        let mut server = build_test_runtime();
        let (mut session, session_id, _tab_id, pane_id, client_id) =
            build_session_with_client(Size {
                column_count: 80,
                row_count: 24,
            });
        assert_eq!(
            session.set_pane_attention(pane_id, Some(build_bell_attention())),
            None
        );
        get_attached_client_mut(&mut session, client_id)
            .set_terminal_focus(TerminalFocus::Unfocused);
        server.session_by_id.insert(session_id, session);
        if has_terminal_engine {
            server.terminal_engine_by_pane_id.insert(
                pane_id,
                TerminalEngine::from_pty_size(PtySize {
                    column_count: 80,
                    row_count: 24,
                }),
            );
        }

        let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

        assert_eq!(
            find_pane_waiting_mark(&render_snapshot, pane_id),
            Some(true),
            "has_terminal_engine {has_terminal_engine}"
        );
        assert_eq!(
            list_tab_waiting_marks(&render_snapshot),
            [("t".to_string(), true)]
        );
        assert_eq!(render_snapshot.session_snapshot.waiting_pane_count, 1);
    }
}

#[test]
fn a_waiting_pane_in_a_tab_the_client_does_not_view_marks_that_tab_and_the_count_only() {
    let mut server = build_test_runtime();
    let (mut session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 24,
    });
    let (logs_tab_id, logs_pane_id) = (TabId::new(), PaneId::new());
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(logs_pane_id))
        .expect("unique pane id");
    session.tabs.insert(
        logs_tab_id,
        build_tab(logs_tab_id, "logs", 1, LayoutNode::Pane(logs_pane_id)),
    );
    let _ = session.set_pane_attention(logs_pane_id, Some(build_bell_attention()));
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        list_tab_waiting_marks(&render_snapshot),
        [("t".to_string(), false), ("logs".to_string(), true)]
    );
    assert_eq!(render_snapshot.session_snapshot.waiting_pane_count, 1);
    assert_eq!(list_snapshot_pane_ids(&render_snapshot), [pane_id]);
    assert_eq!(
        find_pane_waiting_mark(&render_snapshot, pane_id),
        Some(false)
    );
}

/// The floating pane holds `htop` and `logs` and shows `logs` on its strip;
/// `htop`, the pane the strip does not name, waits.
#[test]
fn a_waiting_pane_in_a_minimized_floating_pane_marks_that_floating_pane_and_no_tab() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    let logs_pane_id = PaneId::new();
    put_pane_beside_in_floating_pane(&mut session, htop_pane_id, logs_pane_id);
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    client.update_floating_pane_focused_pane(htop_floating_pane_id, logs_pane_id);
    assert!(client.minimize_floating_pane(htop_floating_pane_id));
    let _ = session.set_pane_attention(htop_pane_id, Some(build_bell_attention()));
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Minimized {
            floating_pane_id: htop_floating_pane_id,
            pane_id: logs_pane_id,
            pane_title: None,
            pane_count: NonZeroUsize::new(2).expect("2 is above 0"),
            is_waiting: true,
        }]
    );
    assert_eq!(
        list_tab_waiting_marks(&render_snapshot),
        [("t".to_string(), false)]
    );
    assert_eq!(render_snapshot.session_snapshot.waiting_pane_count, 1);
    assert_eq!(
        find_pane_waiting_mark(&render_snapshot, tiled_pane_id),
        Some(false)
    );
}

#[test]
fn a_waiting_pane_in_a_shown_floating_pane_marks_its_pane_snapshot_and_no_tab() {
    let mut server = build_test_runtime();
    let htop_pane_id = PaneId::new();
    let (mut session, session_id, _tab_id, tiled_pane_id, client_id, htop_floating_pane_id) =
        build_session_with_floating_pane(
            htop_pane_id,
            Size {
                column_count: 72,
                row_count: 22,
            },
        );
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(htop_floating_pane_id));
    client.set_terminal_focus(TerminalFocus::Unfocused);
    let _ = session.set_pane_attention(htop_pane_id, Some(build_bell_attention()));
    server.session_by_id.insert(session_id, session);

    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");

    assert_eq!(
        render_snapshot.session_snapshot.floating_panes,
        [FloatingPane::Shown {
            floating_pane_id: htop_floating_pane_id,
            pane_id: htop_pane_id,
        }]
    );
    assert_eq!(
        find_pane_waiting_mark(&render_snapshot, htop_pane_id),
        Some(true)
    );
    assert_eq!(
        find_pane_waiting_mark(&render_snapshot, tiled_pane_id),
        Some(false)
    );
    assert_eq!(
        list_tab_waiting_marks(&render_snapshot),
        [("t".to_string(), false)]
    );
    assert_eq!(render_snapshot.session_snapshot.waiting_pane_count, 1);
}

#[test]
fn build_snapshot_lists_only_the_links_the_visible_rows_name() {
    let mut server = build_test_runtime();
    let (session, session_id, _tab_id, pane_id, client_id) = build_session_with_client(Size {
        column_count: 80,
        row_count: 3,
    });
    server.session_by_id.insert(session_id, session);
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 3,
    });
    // A linked line, then enough lines to push it into the scrollback.
    let device_query_replies = terminal_engine.process_pty_output(
        b"\x1b]8;;https://example.com/notes\x1b\\notes\x1b]8;;\x1b\\\r\none\r\ntwo\r\nthree",
    );
    assert_eq!(device_query_replies, Vec::<u8>::new());
    server
        .terminal_engine_by_pane_id
        .insert(pane_id, terminal_engine);

    // Following the live tail, the linked line is above the window.
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    let pane_snapshot = &render_snapshot.pane_snapshots[0];
    assert_eq!(pane_snapshot.hyperlinks, Vec::new());

    // The scrolled-back view holds the linked row, and the pane lists its
    // entry.
    let hyperlink_entries = {
        let terminal_engine = server
            .terminal_engine_by_pane_id
            .get(&pane_id)
            .expect("the pane has an engine");
        let terminal_state = terminal_engine.get_terminal_state();
        let (row_snapshots, _) = terminal_state.get_scrolled_view(1);
        terminal_state.list_hyperlink_entries_for_rows(&row_snapshots)
    };
    assert_eq!(
        hyperlink_entries,
        vec![koshi_terminal::state::HyperlinkSnapshot {
            hyperlink_id: koshi_terminal::style::HyperlinkId::from_number(1).expect("1 is an id"),
            link_number: 1,
            uri: Arc::from("https://example.com/notes"),
        }]
    );
}
