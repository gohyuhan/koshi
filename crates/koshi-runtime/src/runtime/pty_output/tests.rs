//! Tests for PTY output handling: bytes reach only the owning pane's engine,
//! a decode carries across chunks, output schedules a render, shell-integration
//! markers publish command lifecycle events, device-query replies are written
//! back to the pane's PTY, bytes for a pane with no engine are dropped, and a
//! cell pixel size query answers with the cell size of the pane's tab, or with
//! the floating cell size in a floating pane.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use crate::runtime::pty_inbox::InboxSink;
use koshi_core::geometry::SplitDirection;
use koshi_core::geometry::{FloatingPaneDimension, FloatingPaneSize, PixelCellSize, Size};
use koshi_core::ids::{ClientId, SessionId, TabId};
use koshi_core::process::{PtySize, ShellKind, SpawnSpec};
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_pane::pane::state::PaneRecord;
use koshi_pty::backend::state::PtyBackend;
use koshi_pty::error::PtyError;
use koshi_renderer::snapshot::Delivery;
use koshi_session::client::{Client, ClientOrigin, ClientRegistry};
use koshi_session::session::state::Session;

use crate::runtime::command::tests::{attach_client_record, build_tab};
use koshi_terminal::engine::TerminalEngine;
use koshi_terminal::style::{Color, Style};
use koshi_test_support::fake_pty::FakePtyBackend;

use crate::runtime::bus::WriterHandoff;
use crate::runtime::delivery_queue::DeliveryReceiver;
use crate::runtime::render_schedule::tests::{
    mark_changed_views_then_compute_frame_wait, DEFAULT_FRAME_INTERVAL_DURATION,
};

use koshi_session::session::pane_ops::{commit_new_floating_pane, NewPaneSpec};

use super::*;

/// A bare runtime with stub services and no sessions, plus the fake PTY
/// backend for asserting on writes.
fn build_test_server() -> (Server, Arc<FakePtyBackend>) {
    let (event_sender, event_receiver) = mpsc::channel();
    let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(event_sender),
    )));
    let pty_backend: Arc<dyn PtyBackend> = fake_pty_backend.clone();
    let server = Server::from_runtime_parts(pty_backend, event_receiver, Arc::default());
    (server, fake_pty_backend)
}

/// Install an 8x3 terminal engine for a fresh pane id and return the id.
fn insert_test_terminal_engine(server: &mut Server) -> PaneId {
    let pane_id = PaneId::new();
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 8,
            row_count: 3,
        }),
    );
    pane_id
}

/// Register `pane_id` with the fake backend so its writes are recorded.
fn spawn_test_pane(fake_pty_backend: &FakePtyBackend, pane_id: PaneId) {
    let spawn_spec = SpawnSpec {
        environment_variable_removals: Default::default(),
        program: PathBuf::from("/bin/zsh"),
        arguments: Vec::new(),
        working_directory: None,
        environment_variables: BTreeMap::new(),
        shell_kind: ShellKind::Zsh,
    };
    fake_pty_backend
        .spawn_pane(
            pane_id,
            spawn_spec,
            PtySize {
                column_count: 8,
                row_count: 3,
            },
        )
        .expect("fake spawn succeeds");
}

/// The character at (`row_index`, `column_index`) on `pane_id`'s active grid.
fn get_pane_cell_character(
    server: &Server,
    pane_id: PaneId,
    row_index: u16,
    column_index: u16,
) -> char {
    server.list_terminal_engines()[&pane_id]
        .get_terminal_state()
        .get_active_grid()
        .get_cell(row_index, column_index)
        .expect("cell in bounds")
        .get_character()
}

/// One session whose tab shows one 8x3 pane, and one client viewing that tab,
/// subscribed at 60 frames a second with its first frame pushed at
/// `first_frame_time` and taken off its queue. The pane is not spawned in the
/// fake backend. Returns the server, the backend, the pane, the client and
/// the client's queue.
fn build_viewed_pane_server(
    first_frame_time: Instant,
) -> (
    Server,
    Arc<FakePtyBackend>,
    PaneId,
    ClientId,
    DeliveryReceiver,
) {
    let (mut runtime, fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    let tab_id = TabId::new();
    let mut session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    session
        .tabs
        .insert(tab_id, build_tab(tab_id, "t", 0, LayoutNode::Pane(pane_id)));
    let client = build_measured_client(session.session_id, tab_id, SystemTime::UNIX_EPOCH, 8, 16);
    let client_id = client.get_client_id();
    attach_client_record(&mut session, client);
    runtime.session_by_id.insert(session.session_id, session);
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);
    runtime.push_due_frames(first_frame_time);
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::Frame(Box::new(
            runtime
                .build_snapshot(client_id)
                .expect("the client views a tab")
        )))
    );
    (
        runtime,
        fake_pty_backend,
        pane_id,
        client_id,
        delivery_receiver,
    )
}

/// A local client of `session_id` attached at `attached_at`, viewing
/// `active_tab_id` and reporting `pixel_width` by `pixel_height` px cells.
fn build_measured_client(
    session_id: SessionId,
    active_tab_id: TabId,
    attached_at: SystemTime,
    pixel_width: u16,
    pixel_height: u16,
) -> Client {
    let mut client = Client::from_attachment(
        ClientId::new(),
        session_id,
        attached_at,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        active_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-client".to_string(),
        0,
    );
    client.update_cell_size(PixelCellSize::from_pixel_dimensions(
        pixel_width,
        pixel_height,
    ));
    client
}

#[test]
fn a_cell_pixel_size_query_answers_with_the_tab_cell_size_or_the_floating_cell_size() {
    let (mut runtime, fake_pty_backend) = build_test_server();
    let tiled_pane_id = insert_test_terminal_engine(&mut runtime);
    let htop_pane_id = insert_test_terminal_engine(&mut runtime);
    let stray_pane_id = insert_test_terminal_engine(&mut runtime);
    for pane_id in [tiled_pane_id, htop_pane_id, stray_pane_id] {
        spawn_test_pane(&fake_pty_backend, pane_id);
    }
    let (db_tab_id, web_tab_id) = (TabId::new(), TabId::new());
    let mut session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    session.tabs.insert(
        db_tab_id,
        build_tab(db_tab_id, "db", 0, LayoutNode::Pane(PaneId::new())),
    );
    session.tabs.insert(
        web_tab_id,
        build_tab(web_tab_id, "web", 1, LayoutNode::Pane(tiled_pane_id)),
    );
    let forty_cells = FloatingPaneDimension::Cells(NonZeroU16::new(40).expect("40 is nonzero"));
    commit_new_floating_pane(
        &mut session,
        htop_pane_id,
        FloatingPaneSize {
            width: forty_cells,
            height: forty_cells,
        },
        Size {
            column_count: 40,
            row_count: 40,
        },
        None,
        NewPaneSpec::default(),
    )
    .expect("the floating set is empty");
    // alice attaches first and views `db` with 10x20 px cells; bob views
    // `web` with 8x16 px cells.
    let alice_client = build_measured_client(
        session.session_id,
        db_tab_id,
        SystemTime::UNIX_EPOCH,
        10,
        20,
    );
    let bob_client = build_measured_client(
        session.session_id,
        web_tab_id,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        8,
        16,
    );
    attach_client_record(&mut session, alice_client);
    attach_client_record(&mut session, bob_client);
    runtime.session_by_id.insert(session.session_id, session);

    // XTWINOPS 16: report the cell size in pixels.
    for pane_id in [tiled_pane_id, htop_pane_id, stray_pane_id] {
        runtime.handle_pty_output(pane_id, b"\x1b[16t", SystemTime::UNIX_EPOCH, Instant::now());
    }

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(tiled_pane_id)
            .unwrap(),
        vec![b"\x1b[6;16;8t".to_vec()]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(htop_pane_id)
            .unwrap(),
        vec![b"\x1b[6;20;10t".to_vec()]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(stray_pane_id)
            .unwrap(),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn bytes_update_only_the_owning_panes_grid() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    let other_pane_id = insert_test_terminal_engine(&mut runtime);

    runtime.handle_pty_output(pane_id, b"hi", SystemTime::UNIX_EPOCH, Instant::now());

    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 0), 'h');
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 1), 'i');
    assert_eq!(
        runtime.list_terminal_engines()[&pane_id]
            .get_terminal_state()
            .get_active_cursor_position(),
        (0, 2)
    );

    // The other pane's engine is untouched.
    assert_eq!(get_pane_cell_character(&runtime, other_pane_id, 0, 0), ' ');
    assert_eq!(
        runtime.list_terminal_engines()[&other_pane_id]
            .get_terminal_state()
            .get_active_cursor_position(),
        (0, 0)
    );
}

#[test]
fn an_escape_sequence_split_across_two_chunks_decodes_once() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);

    // SGR 31 (red foreground) split mid-sequence across two output chunks:
    // the pane's parser carries the partial sequence between handler calls.
    runtime.handle_pty_output(pane_id, b"\x1b[3", SystemTime::UNIX_EPOCH, Instant::now());
    runtime.handle_pty_output(pane_id, b"1mx", SystemTime::UNIX_EPOCH, Instant::now());

    let terminal_engines = runtime.list_terminal_engines();
    let grid_cell = terminal_engines[&pane_id]
        .get_terminal_state()
        .get_active_grid()
        .get_cell(0, 0)
        .expect("cell in bounds");
    let mut red = Style::default();
    red.set_foreground_color(Color::Indexed(1));
    assert_eq!(grid_cell.get_character(), 'x');
    assert_eq!(grid_cell.get_style(), red);
}

/// The pane ids and client ids of [`build_floating_pane_viewers_server`].
struct FloatingPaneViewers {
    db_pane_id: PaneId,
    htop_pane_id: PaneId,
    db_client_id: ClientId,
    web_client_id: ClientId,
}

/// A runtime of one session with tabs `db` and `web`, one tiled pane each,
/// and one `20x20` floating pane. Client `db` views tab `db` and holds the
/// floating pane minimized. Client `web` views tab `web` and shows the
/// floating pane. Both subscribe at 60 frames a second, and each one's first
/// frame went at `first_frame_time`. Returns the runtime, the ids, and the
/// delivery queues of `db` and `web`.
fn build_floating_pane_viewers_server(
    first_frame_time: Instant,
) -> (
    Server,
    FloatingPaneViewers,
    [(DeliveryReceiver, Arc<WriterHandoff>); 2],
) {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let (db_tab_id, web_tab_id) = (TabId::new(), TabId::new());
    let db_pane_id = insert_test_terminal_engine(&mut runtime);
    let web_pane_id = insert_test_terminal_engine(&mut runtime);
    let htop_pane_id = insert_test_terminal_engine(&mut runtime);
    let mut session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    session.tabs.insert(
        db_tab_id,
        build_tab(db_tab_id, "db", 0, LayoutNode::Pane(db_pane_id)),
    );
    session.tabs.insert(
        web_tab_id,
        build_tab(web_tab_id, "web", 1, LayoutNode::Pane(web_pane_id)),
    );
    let db_client =
        build_measured_client(session.session_id, db_tab_id, SystemTime::UNIX_EPOCH, 8, 16);
    let web_client = build_measured_client(
        session.session_id,
        web_tab_id,
        SystemTime::UNIX_EPOCH,
        8,
        16,
    );
    let (db_client_id, web_client_id) = (db_client.get_client_id(), web_client.get_client_id());
    attach_client_record(&mut session, db_client);
    attach_client_record(&mut session, web_client);
    let twenty_cells = FloatingPaneDimension::Cells(NonZeroU16::new(20).expect("20 is nonzero"));
    commit_new_floating_pane(
        &mut session,
        htop_pane_id,
        FloatingPaneSize {
            width: twenty_cells,
            height: twenty_cells,
        },
        Size {
            column_count: 20,
            row_count: 20,
        },
        None,
        NewPaneSpec::default(),
    )
    .expect("the floating set is empty");
    let (_, floating_pane) = session
        .floating_set
        .find_floating_pane_by_pane_id(htop_pane_id)
        .expect("the pane is floating");
    // web shows the floating pane; db holds it minimized.
    assert!(session
        .clients
        .get_client_mut_by_id(web_client_id)
        .expect("web is attached")
        .focus_floating_pane(floating_pane.get_floating_pane_id()));
    runtime.session_by_id.insert(session.session_id, session);
    let db_deliveries = runtime.subscribe(db_client_id, 60, None);
    runtime.handle_attach_answer_received(db_client_id);
    let web_deliveries = runtime.subscribe(web_client_id, 60, None);
    runtime.handle_attach_answer_received(web_client_id);
    runtime.push_due_frames(first_frame_time);
    (
        runtime,
        FloatingPaneViewers {
            db_pane_id,
            htop_pane_id,
            db_client_id,
            web_client_id,
        },
        [db_deliveries, web_deliveries],
    )
}

#[test]
fn output_marks_the_view_of_each_client_that_shows_its_pane_and_of_no_other() {
    let first_frame_time = Instant::now();
    let (mut runtime, floating_pane_viewers, _delivery_queues) =
        build_floating_pane_viewers_server(first_frame_time);
    let FloatingPaneViewers {
        db_pane_id,
        htop_pane_id,
        db_client_id,
        web_client_id,
    } = floating_pane_viewers;

    runtime.handle_pty_output(db_pane_id, b"hi", SystemTime::UNIX_EPOCH, Instant::now());
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, db_client_id, first_frame_time),
        Some(DEFAULT_FRAME_INTERVAL_DURATION)
    );
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, web_client_id, first_frame_time),
        None
    );

    let second_frame_time = first_frame_time + DEFAULT_FRAME_INTERVAL_DURATION;
    runtime.push_frames(second_frame_time);
    runtime.handle_pty_output(htop_pane_id, b"hi", SystemTime::UNIX_EPOCH, Instant::now());
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, db_client_id, second_frame_time),
        None
    );
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, web_client_id, second_frame_time),
        Some(Duration::ZERO)
    );

    runtime.push_frames(second_frame_time + DEFAULT_FRAME_INTERVAL_DURATION);
    runtime.handle_pty_output(PaneId::new(), b"hi", SystemTime::UNIX_EPOCH, Instant::now());
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, db_client_id, second_frame_time),
        None
    );
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, web_client_id, second_frame_time),
        None
    );
}

#[test]
fn a_change_of_a_floating_panes_title_marks_the_view_of_the_client_that_minimized_it() {
    let first_frame_time = Instant::now();
    let (mut runtime, floating_pane_viewers, _delivery_queues) =
        build_floating_pane_viewers_server(first_frame_time);
    let FloatingPaneViewers {
        db_pane_id,
        htop_pane_id,
        db_client_id,
        web_client_id,
    } = floating_pane_viewers;
    // `other` is attached to a second session, which holds no floating pane.
    let other_tab_id = TabId::new();
    let other_pane_id = insert_test_terminal_engine(&mut runtime);
    let mut other_session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "other".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    other_session.tabs.insert(
        other_tab_id,
        build_tab(other_tab_id, "other", 0, LayoutNode::Pane(other_pane_id)),
    );
    let other_client = build_measured_client(
        other_session.session_id,
        other_tab_id,
        SystemTime::UNIX_EPOCH,
        8,
        16,
    );
    let other_client_id = other_client.get_client_id();
    attach_client_record(&mut other_session, other_client);
    runtime
        .session_by_id
        .insert(other_session.session_id, other_session);
    let _other_deliveries = runtime.subscribe(other_client_id, 60, None);
    runtime.handle_attach_answer_received(other_client_id);
    runtime.push_due_frames(first_frame_time);
    // Each row: the pane, its output, and whether the view of `db`, which
    // minimized the floating pane, changes. The floating pane starts on the
    // primary screen with no title and no working directory.
    let output_steps: [(PaneId, &[u8], bool); 10] = [
        (htop_pane_id, b"\x1b]2;make\x07", true),
        (htop_pane_id, b"\x1b]2;make\x07", false),
        (
            htop_pane_id,
            b"\x1b]7;file://host/home/user/project\x07",
            true,
        ),
        (htop_pane_id, b"\x1b]2;vim\x07", true),
        (htop_pane_id, b"hi", false),
        (htop_pane_id, b"\x1b[?1049h", false),
        (htop_pane_id, b"\x1b]2;htop\x07", true),
        (htop_pane_id, b"\x1b]7;file://host/tmp\x07", true),
        (htop_pane_id, b"\x1b[?1049l", false),
        (db_pane_id, b"\x1b]7;file://host/home/user\x07", true),
    ];
    let mut step_time = first_frame_time;

    for (pane_id, output_bytes, is_db_view_changed) in output_steps {
        step_time += DEFAULT_FRAME_INTERVAL_DURATION;
        runtime.handle_pty_output(
            pane_id,
            output_bytes,
            SystemTime::UNIX_EPOCH,
            Instant::now(),
        );

        assert_eq!(
            mark_changed_views_then_compute_frame_wait(&mut runtime, db_client_id, step_time),
            is_db_view_changed.then_some(Duration::ZERO),
            "{output_bytes:?}"
        );
        assert_eq!(
            mark_changed_views_then_compute_frame_wait(&mut runtime, web_client_id, step_time),
            (pane_id == htop_pane_id).then_some(Duration::ZERO),
            "{output_bytes:?}"
        );
        assert_eq!(
            mark_changed_views_then_compute_frame_wait(&mut runtime, other_client_id, step_time),
            None,
            "{output_bytes:?}"
        );
        runtime.push_frames(step_time);
    }
}

#[test]
fn synchronized_body_keeps_the_committed_state_and_side_effects_hidden() {
    let render_time = Instant::now();
    let (mut runtime, fake_pty_backend, pane_id, client_id, delivery_receiver) =
        build_viewed_pane_server(render_time);
    spawn_test_pane(&fake_pty_backend, pane_id);
    runtime.handle_pty_output(pane_id, b"old", SystemTime::UNIX_EPOCH, Instant::now());
    let old_frame_time = render_time + DEFAULT_FRAME_INTERVAL_DURATION;
    runtime.push_frames(old_frame_time);
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::Frame(Box::new(
            runtime
                .build_snapshot(client_id)
                .expect("the client views a tab")
        )))
    );

    runtime.handle_pty_output(
        pane_id,
        b"\x1b[?2026h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    runtime.handle_pty_output(
        pane_id,
        b"\x1b[2J\x1b[Hnew\x1b[5n\x1b]133;C\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 0), 'o');
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 1), 'l');
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 2), 'd');
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("pane exists"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(list_recorded_command_events(&runtime), Vec::new());
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, client_id, old_frame_time),
        None
    );

    runtime.handle_pty_output(
        pane_id,
        b"\x1b[?2026l",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 0), 'n');
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 1), 'e');
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 2), 'w');
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("pane exists"),
        [b"\x1b[0n".to_vec()]
    );
    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(
        list_recorded_command_events(&runtime),
        [("PaneCommandStarted".to_string(), Some(pane_id))]
    );
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, client_id, old_frame_time),
        Some(DEFAULT_FRAME_INTERVAL_DURATION)
    );
}

#[test]
fn synchronized_deadline_uses_the_runtime_wakeup_and_common_delivery_path() {
    let current_time = Instant::now();
    let (mut runtime, fake_pty_backend, pane_id, client_id, delivery_receiver) =
        build_viewed_pane_server(current_time);
    spawn_test_pane(&fake_pty_backend, pane_id);
    let engine = runtime
        .terminal_engine_by_pane_id
        .get_mut(&pane_id)
        .expect("the pane has an engine");
    let _ = engine.process_pty_output_at(b"\x1b[?2026h", current_time);
    let _ = engine.process_pty_output_at(b"X\x1b[5n\x1b]133;C\x07", current_time);
    runtime.refresh_pane_render_deadlines(pane_id, current_time);

    assert_eq!(
        runtime.compute_next_render_wakeup(current_time + Duration::from_millis(149)),
        Some(Duration::from_millis(1))
    );
    runtime.advance_due_pane_renders(current_time + Duration::from_millis(149));
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(
            &mut runtime,
            client_id,
            current_time + Duration::from_millis(149)
        ),
        None
    );
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 0), ' ');
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("pane exists"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(list_recorded_command_events(&runtime), Vec::new());

    assert_eq!(
        runtime.compute_next_render_wakeup(current_time + Duration::from_millis(150)),
        Some(Duration::ZERO)
    );
    runtime.advance_due_pane_renders(current_time + Duration::from_millis(150));
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(
            &mut runtime,
            client_id,
            current_time + Duration::from_millis(150)
        ),
        Some(Duration::ZERO)
    );
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 0), 'X');
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("pane exists"),
        [b"\x1b[0n".to_vec()]
    );
    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(
        list_recorded_command_events(&runtime),
        [("PaneCommandStarted".to_string(), Some(pane_id))]
    );
}

/// The event name and pane of each `PaneCommandStarted` and
/// `PaneCommandFinished` record in `runtime`'s recent-events ring, oldest
/// first.
fn list_recorded_command_events(runtime: &Server) -> Vec<(String, Option<PaneId>)> {
    runtime
        .recent_event_ring
        .list_recent_events()
        .into_iter()
        .filter(|event_record| {
            matches!(
                event_record.event_name.as_ref(),
                "PaneCommandStarted" | "PaneCommandFinished"
            )
        })
        .map(|event_record| (event_record.event_name.into_owned(), event_record.pane_id))
        .collect()
}

#[test]
fn shell_markers_publish_command_events_in_order() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    let client_id = ClientId::new();
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);

    runtime.handle_pty_output(
        pane_id,
        b"\x1b]133;C\x07\x1b]133;D;137\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(
        list_recorded_command_events(&runtime),
        [
            ("PaneCommandStarted".to_string(), Some(pane_id)),
            ("PaneCommandFinished".to_string(), Some(pane_id)),
        ]
    );
}

#[test]
fn duplicate_shell_starts_publish_one_command_pair() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    let client_id = ClientId::new();
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);

    runtime.handle_pty_output(
        pane_id,
        b"\x1b]133;C\x07\x1b]133;C\x07\x1b]133;D;0\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(
        list_recorded_command_events(&runtime),
        [
            ("PaneCommandStarted".to_string(), Some(pane_id)),
            ("PaneCommandFinished".to_string(), Some(pane_id)),
        ]
    );
}

#[test]
fn an_unmatched_finish_and_plain_output_publish_no_command_events() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    let client_id = ClientId::new();
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);

    runtime.handle_pty_output(
        pane_id,
        b"\x1b]133;D;1\x07plain output",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(list_recorded_command_events(&runtime), Vec::new());
}

#[test]
fn command_lifecycle_state_is_independent_per_pane() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let first_pane_id = insert_test_terminal_engine(&mut runtime);
    let second_pane_id = insert_test_terminal_engine(&mut runtime);
    let client_id = ClientId::new();
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);

    runtime.handle_pty_output(
        first_pane_id,
        b"\x1b]133;C\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    runtime.handle_pty_output(
        second_pane_id,
        b"\x1b]133;C\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    runtime.handle_pty_output(
        first_pane_id,
        b"\x1b]133;D;0\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    runtime.handle_pty_output(
        second_pane_id,
        b"\x1b]133;D\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
    assert_eq!(
        list_recorded_command_events(&runtime),
        [
            ("PaneCommandStarted".to_string(), Some(first_pane_id)),
            ("PaneCommandStarted".to_string(), Some(second_pane_id)),
            ("PaneCommandFinished".to_string(), Some(first_pane_id)),
            ("PaneCommandFinished".to_string(), Some(second_pane_id)),
        ]
    );
}

#[test]
fn a_device_querys_reply_is_written_back_to_the_pty() {
    let (mut runtime, fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    spawn_test_pane(&fake_pty_backend, pane_id);

    // DSR 5 (operating status) embedded in ordinary output.
    runtime.handle_pty_output(
        pane_id,
        b"hi\x1b[5n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend.list_pane_write_bytes(pane_id).unwrap(),
        vec![b"\x1b[0n".to_vec()]
    );
}

#[test]
fn replies_from_one_chunk_are_written_as_one_batch_in_query_order() {
    let (mut runtime, fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    spawn_test_pane(&fake_pty_backend, pane_id);

    runtime.handle_pty_output(
        pane_id,
        b"\x1b[5n\x1b[6n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend.list_pane_write_bytes(pane_id).unwrap(),
        vec![b"\x1b[0n\x1b[1;1R".to_vec()]
    );
}

#[test]
fn refused_clipboard_reads_from_one_chunk_are_written_as_one_batch() {
    let (mut runtime, fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    spawn_test_pane(&fake_pty_backend, pane_id);

    runtime.handle_pty_output(
        pane_id,
        b"\x1b]52;c;?\x1b\\\x1b]52;c;?\x1b\\\x1b]52;c;?\x1b\\",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend.list_pane_write_bytes(pane_id).unwrap(),
        vec![b"\x1b]52;c;\x1b\\\x1b]52;c;\x1b\\\x1b]52;c;\x1b\\".to_vec()]
    );
}

#[test]
fn output_without_a_query_writes_nothing_back() {
    let (mut runtime, fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    spawn_test_pane(&fake_pty_backend, pane_id);

    runtime.handle_pty_output(
        pane_id,
        b"hi\x1b[31m",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend.list_pane_write_bytes(pane_id).unwrap(),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_failed_reply_write_is_dropped_and_output_still_lands() {
    // The engine exists but the pane was never spawned in the backend, so the
    // reply write fails with an unknown-pane error.
    let first_frame_time = Instant::now();
    let (mut runtime, fake_pty_backend, pane_id, client_id, _delivery_receiver) =
        build_viewed_pane_server(first_frame_time);

    runtime.handle_pty_output(pane_id, b"x\x1b[5n", SystemTime::UNIX_EPOCH, Instant::now());

    // The chunk still reached the grid and marked the view changed; the
    // failed write left no record.
    assert_eq!(get_pane_cell_character(&runtime, pane_id, 0, 0), 'x');
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, client_id, first_frame_time),
        Some(DEFAULT_FRAME_INTERVAL_DURATION)
    );
    assert_eq!(
        fake_pty_backend.list_pane_write_bytes(pane_id).unwrap_err(),
        PtyError::UnknownPane { pane_id }
    );
}

#[test]
fn bytes_for_a_pane_with_no_engine_are_ignored() {
    let first_frame_time = Instant::now();
    let (mut runtime, _fake_pty_backend, live_pane_id, client_id, _delivery_receiver) =
        build_viewed_pane_server(first_frame_time);
    let closed_pane_id = PaneId::new();

    runtime.handle_pty_output(
        closed_pane_id,
        b"\x1b[31mboom",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    // No engine changed, no engine was created, and no view was marked.
    assert_eq!(get_pane_cell_character(&runtime, live_pane_id, 0, 0), ' ');
    assert_eq!(runtime.list_terminal_engines().len(), 1);
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut runtime, client_id, first_frame_time),
        None
    );
}

#[test]
fn lines_scrolled_off_the_top_enter_the_panes_scrollback() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);

    // Five lines on a three-row grid: the first two scroll off the top.
    runtime.handle_pty_output(
        pane_id,
        b"a\r\nb\r\nc\r\nd\r\ne",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let scrollback_state = runtime.list_terminal_engines()[&pane_id]
        .get_terminal_state()
        .get_scrollback();
    assert_eq!(scrollback_state.get_total_pushed_line_count(), 2);
    assert_eq!(scrollback_state.get_retained_line_count(), 2);
}

#[test]
fn erasing_the_scrollback_empties_it_and_keeps_the_push_count() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    runtime.handle_pty_output(
        pane_id,
        b"a\r\nb\r\nc\r\nd\r\ne",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    // CSI 3 J drops every retained line.
    runtime.handle_pty_output(pane_id, b"\x1b[3J", SystemTime::UNIX_EPOCH, Instant::now());

    let scrollback_state = runtime.list_terminal_engines()[&pane_id]
        .get_terminal_state()
        .get_scrollback();
    assert_eq!(scrollback_state.get_retained_line_count(), 0);
    assert_eq!(scrollback_state.get_total_pushed_line_count(), 2);
}

#[test]
fn entering_the_alternate_screen_keeps_the_primary_scrollback() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let pane_id = insert_test_terminal_engine(&mut runtime);
    runtime.handle_pty_output(
        pane_id,
        b"a\r\nb\r\nc\r\nd\r\ne",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    runtime.handle_pty_output(
        pane_id,
        b"\x1b[?1049h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let terminal_state = runtime.list_terminal_engines()[&pane_id].get_terminal_state();
    assert!(!terminal_state.is_primary_screen_active());
    assert_eq!(terminal_state.get_scrollback().get_retained_line_count(), 2);
    assert_eq!(
        terminal_state
            .get_active_grid()
            .get_cell(0, 0)
            .expect("cell")
            .get_character(),
        ' '
    );
}

#[test]
fn a_title_change_marks_each_client_whose_tab_bar_names_the_pane() {
    let (mut runtime, _fake_pty_backend) = build_test_server();
    let (db_tab_id, web_tab_id) = (TabId::new(), TabId::new());
    let first_pane_id = insert_test_terminal_engine(&mut runtime);
    let second_pane_id = insert_test_terminal_engine(&mut runtime);
    let web_pane_id = insert_test_terminal_engine(&mut runtime);
    let mut session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    for pane_id in [first_pane_id, second_pane_id, web_pane_id] {
        session
            .panes
            .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
            .expect("unique pane id");
    }
    let db_layout = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            LayoutNode::Pane(first_pane_id),
            LayoutNode::Pane(second_pane_id),
        ],
    ));
    session
        .tabs
        .insert(db_tab_id, build_tab(db_tab_id, "db", 0, db_layout));
    session.tabs.insert(
        web_tab_id,
        build_tab(web_tab_id, "web", 1, LayoutNode::Pane(web_pane_id)),
    );
    // `db` last focused the second pane of tab `db`. `web` never viewed that
    // tab, so its tab bar names the first pane.
    let mut db_client =
        build_measured_client(session.session_id, db_tab_id, SystemTime::UNIX_EPOCH, 8, 16);
    db_client.update_focused_pane(db_tab_id, second_pane_id);
    let mut web_client = build_measured_client(
        session.session_id,
        web_tab_id,
        SystemTime::UNIX_EPOCH,
        8,
        16,
    );
    web_client.update_focused_pane(web_tab_id, web_pane_id);
    let (db_client_id, web_client_id) = (db_client.get_client_id(), web_client.get_client_id());
    attach_client_record(&mut session, db_client);
    attach_client_record(&mut session, web_client);
    runtime.session_by_id.insert(session.session_id, session);
    let _db_deliveries = runtime.subscribe(db_client_id, 60, None);
    runtime.handle_attach_answer_received(db_client_id);
    let _web_deliveries = runtime.subscribe(web_client_id, 60, None);
    runtime.handle_attach_answer_received(web_client_id);
    let first_frame_time = Instant::now();
    runtime.push_due_frames(first_frame_time);

    // `web` shows neither pane of tab `db`. Only the pane its tab bar names
    // marks its view.
    let mut step_time = first_frame_time;
    for (pane_id, title_bytes, is_web_view_changed) in [
        (second_pane_id, &b"\x1b]2;vim\x07"[..], false),
        (first_pane_id, &b"\x1b]2;make\x07"[..], true),
        (first_pane_id, &b"output"[..], false),
    ] {
        step_time += DEFAULT_FRAME_INTERVAL_DURATION;
        runtime.handle_pty_output(pane_id, title_bytes, SystemTime::UNIX_EPOCH, Instant::now());
        assert_eq!(
            mark_changed_views_then_compute_frame_wait(&mut runtime, web_client_id, step_time),
            is_web_view_changed.then_some(Duration::ZERO),
            "{title_bytes:?}"
        );
        runtime.push_frames(step_time);
    }

    // In tab `db`, a resize keeps the pane `web` lands on, and swapping the
    // panes changes it.
    let session_id = *runtime.session_by_id.keys().next().expect("one session");
    let build_db_layout = |pane_ids: [PaneId; 2]| {
        let mut split_node = SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            pane_ids.map(LayoutNode::Pane).to_vec(),
        );
        split_node.weights[0].resize_offset_parts_per_million = 100_000;
        LayoutNode::Split(split_node)
    };
    for (db_layout, is_web_view_changed) in [
        (build_db_layout([first_pane_id, second_pane_id]), false),
        (build_db_layout([second_pane_id, first_pane_id]), true),
        (build_db_layout([first_pane_id, second_pane_id]), true),
    ] {
        step_time += DEFAULT_FRAME_INTERVAL_DURATION;
        let _ = runtime
            .session_by_id
            .get_mut(&session_id)
            .expect("one session")
            .update_tab_layout(db_tab_id, db_layout);
        assert_eq!(
            mark_changed_views_then_compute_frame_wait(&mut runtime, web_client_id, step_time),
            is_web_view_changed.then_some(Duration::ZERO)
        );
        runtime.push_frames(step_time);
    }

    let list_tab_pane_names = |client_id: ClientId| {
        runtime
            .build_snapshot(client_id)
            .expect("the client views a tab")
            .session_snapshot
            .tabs_metadata
            .iter()
            .map(|tab_metadata| tab_metadata.pane_name.clone())
            .collect::<Vec<Option<String>>>()
    };
    assert_eq!(
        list_tab_pane_names(web_client_id),
        vec![Some("make".to_owned()), None]
    );
    assert_eq!(
        list_tab_pane_names(db_client_id),
        vec![Some("vim".to_owned()), None]
    );
}
