//! Tests for a move of this terminal to another session.

use std::net::TcpListener;
use std::time::Instant;

use koshi_core::command::SessionEndReport;
use koshi_core::ids::ClientId;
use koshi_ipc::endpoint::compute_socket_address;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind, IpcResponse, IpcResult};
use koshi_ipc::remote_servers::{resolve_server_store_path, ServerStore};
use koshi_ipc::remote_wire::{
    RemoteClientFrame, RemoteRequestAnswer, RemoteRequestFailure, RemoteServerFrame,
    REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::router::{RouterResult, SessionAddress};
use koshi_ipc::transport::Listener;
use koshi_test_support::fixtures::build_accepted_hello_result;
use koshi_test_support::fixtures::build_test_runtime_directory;
use koshi_test_support::fixtures::write_session_endpoint_file;
use koshi_test_support::stand_in_remote_server::spawn_recording_remote_server;

use super::super::tests::{
    build_input_incoming, build_joined_session, build_local_home, build_test_saved_server,
    build_test_screen, build_test_uplink, serve_stand_in_router, spawn_restarted_session,
    TEXT_ONLY_ATTACH_SETTINGS,
};
use super::*;
use crate::attach::clipboard_read_request::tests::refuse_every_host_read;
use crate::attach::tests::build_attached_result;
use crate::attach::{run_attachment_with_host_tools, terminal};
use crate::input::InputReadStamp;
use crate::tests::build_test_client;
use crate::viewer_opener::ViewerOpenAttempt;
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::{ConnectionToken, ViewerOpenOutcome};
use koshi_runtime::runtime::event::RuntimeEvent;

/// How long a test waits for a thread of a move.
const TEST_WAIT_DURATION: Duration = Duration::from_secs(20);

/// An input that `input_number` tells apart from the others.
fn build_numbered_terminal_input(input_number: u64) -> TerminalInput {
    TerminalInput {
        runtime_events: vec![RuntimeEvent::Quit],
        read_stamp: InputReadStamp {
            read_at: Instant::now(),
            painted_input_pane_moved_by_others_count: input_number,
        },
    }
}

/// The number of the next input on `incoming_receiver`.
fn receive_input_number(incoming_receiver: &mpsc::Receiver<Incoming>) -> u64 {
    match incoming_receiver.recv_timeout(TEST_WAIT_DURATION) {
        Ok(Incoming::Input(terminal_input)) => {
            terminal_input
                .read_stamp
                .painted_input_pane_moved_by_others_count
        }
        _ => panic!("the channel holds no input"),
    }
}

/// A client that is attached to no session.
fn build_client() -> Client {
    Client::from_client_id_and_viewport_size(
        ClientId::new(),
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        koshi_observability::cleanup::TerminalCleanupGuard::default(),
    )
}

/// The next report of a move on `incoming_receiver`.
fn receive_report(incoming_receiver: &mpsc::Receiver<Incoming>) -> SessionMoveReport {
    match incoming_receiver.recv_timeout(TEST_WAIT_DURATION) {
        Ok(Incoming::SessionMove(session_move_report)) => session_move_report,
        _ => panic!("the channel holds no report of the move"),
    }
}

/// A move request for a session of this machine that does not run.
fn build_request_for_no_session(runtime_directory: &std::path::Path) -> MoveRequest {
    MoveRequest {
        home: Home::Local {
            runtime_directory: runtime_directory.to_path_buf(),
            owner_user_id: None,
        },
        target: MoveTarget::Session(Some(SessionSelector::SessionId(SessionId::new()))),
        tab_id: None,
        target_label: "session work".to_string(),
        attach_settings: TEXT_ONLY_ATTACH_SETTINGS,
        cell_size: None,
        config_directory: None,
    }
}

/// The texts of the notification entries of `client`.
fn list_notification_texts(client: &Client) -> Vec<String> {
    client
        .notification_history
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

/// A stand-in session that takes a connection and answers nothing. It sends on
/// the returned channel once the connection ends.
fn start_silent_session(
    runtime_directory: &std::path::Path,
    session_id: SessionId,
) -> mpsc::Receiver<()> {
    let listener = Listener::bind(&compute_socket_address(runtime_directory, session_id))
        .expect("bind the stand-in session");
    write_session_endpoint_file(runtime_directory, session_id, "token", std::process::id());
    let (connection_end_sender, connection_end_receiver) = mpsc::channel();
    thread::spawn(move || {
        let Ok(mut connection) = listener.accept() else {
            return;
        };
        while connection.recv::<IpcRequest>().is_ok() {}
        let _ = connection_end_sender.send(());
    });
    connection_end_receiver
}

/// A move request for the session `session_id` of this machine.
fn build_request_for_session(
    runtime_directory: &std::path::Path,
    session_id: SessionId,
) -> MoveRequest {
    MoveRequest {
        target: MoveTarget::Session(Some(SessionSelector::SessionId(session_id))),
        ..build_request_for_no_session(runtime_directory)
    }
}

#[test]
fn input_read_before_the_marker_reaches_the_left_session_and_after_it_the_target() {
    let (left_sender, left_receiver) = build_incoming_channel();
    let (target_sender, target_receiver) = build_incoming_channel();
    let input_relay = InputRelay::start(left_sender);
    let input_sender = input_relay.get_input_sender();

    input_sender
        .send(build_numbered_terminal_input(1))
        .expect("the relay runs");
    input_relay
        .next_target_sender
        .send(target_sender)
        .expect("the relay runs");
    assert!(input_relay.send_marker());
    input_sender
        .send(build_numbered_terminal_input(2))
        .expect("the relay runs");

    assert_eq!(receive_input_number(&left_receiver), 1);
    assert!(matches!(
        receive_report(&left_receiver),
        SessionMoveReport::InputMoved
    ));
    assert_eq!(receive_input_number(&target_receiver), 2);
    assert!(left_receiver.try_recv().is_err());
    assert!(target_receiver.try_recv().is_err());
}

#[test]
fn a_target_that_answers_nothing_is_reported_as_slow_and_then_as_failed() {
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let (_held_sender, held_receiver) = mpsc::channel::<()>();

    let dial_stop = Arc::new(TransferStop::default());
    spawn_move(
        move |_| {
            let _ = held_receiver.recv();
            Err(MoveFailure {
                reason: "released".to_string(),
                next_step: NextStep::TryAgain,
            })
        },
        Duration::from_secs(1),
        NextStep::TryAgain,
        incoming_sender,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&dial_stop),
        &StartedSessionEnds::default(),
    )
    .expect("the move threads start");

    assert!(matches!(
        receive_report(&incoming_receiver),
        SessionMoveReport::Slow { .. }
    ));
    let SessionMoveReport::Ended { move_result, .. } = receive_report(&incoming_receiver) else {
        panic!("the move did not end");
    };
    let Err(move_failure) = move_result else {
        panic!("the target answered nothing");
    };
    assert_eq!(
        move_failure.reason,
        "The session did not answer within 1 seconds"
    );
    assert_eq!(move_failure.next_step, NextStep::TryAgain);
    assert!(dial_stop.get_stop_flag().load(Ordering::SeqCst));
}

#[test]
fn a_move_to_a_session_that_does_not_run_keeps_the_shown_session() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );

    assert_eq!(
        session_mover.start_move(
            &mut build_client(),
            build_request_for_no_session(runtime_directory.path()),
            incoming_sender,
        ),
        None
    );
    // The shown session ends while the join runs.
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        None
    );
    let mut client = build_client();
    let attachment_ending =
        session_mover.handle_report(&mut client, receive_report(&incoming_receiver));

    // The move failed, so the held ending stands, and nothing says the
    // terminal stays.
    assert_eq!(attachment_ending, Some(AttachmentEnding::SessionEnded));
    assert_eq!(list_notification_texts(&client), Vec::<String>::new());
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        Some(AttachmentEnding::SessionEnded)
    );
}

#[test]
fn a_second_move_takes_the_place_of_the_first_one() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    let first_request = build_request_for_no_session(runtime_directory.path());
    let second_request = build_request_for_no_session(runtime_directory.path());

    assert_eq!(
        session_mover.start_move(&mut build_client(), first_request, incoming_sender.clone()),
        None
    );
    assert_eq!(
        session_mover.start_move(&mut build_client(), second_request, incoming_sender),
        None
    );
    let mut client = build_client();
    let mut live_report_count = 0;
    for _ in 0..2 {
        let SessionMoveReport::Ended {
            is_cancelled,
            move_result,
        } = receive_report(&incoming_receiver)
        else {
            panic!("a move did not end");
        };
        if !is_cancelled.load(Ordering::SeqCst) {
            live_report_count += 1;
        }
        assert_eq!(
            session_mover.handle_report(
                &mut client,
                SessionMoveReport::Ended {
                    is_cancelled,
                    move_result,
                },
            ),
            None
        );
    }

    assert_eq!(live_report_count, 1);
    assert!(session_mover.pending_move.is_none());
}

#[test]
fn a_joined_target_that_is_never_shown_says_it_does_not_return() {
    let (joined_session, mut session_connection) = build_joined_session(ClientId::new());

    drop(ArrivedSession::from_joined_session(joined_session));

    let leaving_request: IpcRequest = session_connection
        .recv()
        .expect("the session reads the request");
    assert_eq!(
        leaving_request.request_kind,
        IpcRequestKind::Leaving {
            is_returning: false
        }
    );
}

/// The painted update that a connection which sent nothing before gives for
/// a screen whose first pane shows the image with content id `1`, and the
/// screen it draws once that image arrived.
fn build_painted_update_with_image() -> (Incoming, koshi_renderer::snapshot::RenderSnapshot) {
    let render_snapshot = crate::attach::paint::tests::build_two_pane_render_snapshot(vec![
        crate::attach::paint::tests::build_content_pane_snapshot_with_image(PaneId::new()),
        koshi_renderer::snapshot::PaneSnapshot::from_empty_pane(PaneId::new()),
    ]);
    let painted_update = Incoming::Painted {
        connection_index: INITIAL_CONNECTION_INDEX,
        received_painted_frame: Box::new(crate::attach::paint::tests::carry_first_painted_frame(
            &render_snapshot,
            &koshi_runtime::runtime::frame::build_wire_frame(&render_snapshot),
        )),
    };
    (painted_update, render_snapshot)
}

/// Put `incoming_events` on the channel of `arrived_session`, in order.
fn send_to_arrived_session(arrived_session: &ArrivedSession, incoming_events: Vec<Incoming>) {
    for incoming_event in incoming_events {
        arrived_session
            .incoming_sender
            .send(incoming_event)
            .expect("the channel has room");
    }
}

#[test]
fn a_move_arrives_once_the_first_frame_and_every_image_it_shows_have_arrived() {
    let (joined_session, _session_connection) = build_joined_session(ClientId::new());
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);
    let (painted_update, expected_render_snapshot) = build_painted_update_with_image();
    send_to_arrived_session(
        &arrived_session,
        vec![
            painted_update,
            Incoming::Frame {
                connection_index: INITIAL_CONNECTION_INDEX,
                session_event_result: Ok(SessionEvent::ImageContentStart {
                    image_transfer: crate::attach::paint::tests::build_image_transfer(1),
                }),
            },
            Incoming::ImageChunk {
                connection_index: INITIAL_CONNECTION_INDEX,
                image_chunk_frame: crate::attach::paint::tests::build_image_chunk(1),
            },
        ],
    );

    assert_eq!(
        arrived_session.read_first_frame(&TransferStop::default()),
        Ok(())
    );

    assert!(matches!(
        arrived_session.incoming_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    assert_eq!(arrived_session.first_events.len(), 1);
    let Some(Incoming::Painted {
        connection_index,
        received_painted_frame,
    }) = arrived_session.first_events.pop_front()
    else {
        panic!("the replayed event is the painted update");
    };
    assert_eq!(connection_index, INITIAL_CONNECTION_INDEX);
    assert_eq!(
        arrived_session
            .image_cache
            .adopt_painted_frame(received_painted_frame),
        Ok(Some(expected_render_snapshot))
    );
}

#[test]
fn an_event_that_carries_no_image_stays_in_order_before_the_first_frame() {
    let (joined_session, _session_connection) = build_joined_session(ClientId::new());
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);
    let (painted_update, _) = build_painted_update_with_image();
    send_to_arrived_session(
        &arrived_session,
        vec![
            painted_update,
            Incoming::Frame {
                connection_index: INITIAL_CONNECTION_INDEX,
                session_event_result: Ok(SessionEvent::Pong),
            },
            Incoming::Frame {
                connection_index: INITIAL_CONNECTION_INDEX,
                session_event_result: Ok(SessionEvent::ImageContentStart {
                    image_transfer: crate::attach::paint::tests::build_image_transfer(1),
                }),
            },
            Incoming::ImageChunk {
                connection_index: INITIAL_CONNECTION_INDEX,
                image_chunk_frame: crate::attach::paint::tests::build_image_chunk(1),
            },
        ],
    );

    assert_eq!(
        arrived_session.read_first_frame(&TransferStop::default()),
        Ok(())
    );

    assert_eq!(arrived_session.first_events.len(), 2);
    assert!(matches!(
        arrived_session.first_events[0],
        Incoming::Frame {
            session_event_result: Ok(SessionEvent::Pong),
            ..
        }
    ));
    assert!(matches!(
        arrived_session.first_events[1],
        Incoming::Painted { .. }
    ));
}

#[test]
fn an_attachment_draws_the_first_frame_of_a_move_with_the_images_the_move_read() {
    let (joined_session, _session_connection) = build_joined_session(ClientId::new());
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);
    let (painted_update, _) = build_painted_update_with_image();
    send_to_arrived_session(
        &arrived_session,
        vec![
            painted_update,
            Incoming::Frame {
                connection_index: INITIAL_CONNECTION_INDEX,
                session_event_result: Ok(SessionEvent::ImageContentStart {
                    image_transfer: crate::attach::paint::tests::build_image_transfer(1),
                }),
            },
            Incoming::ImageChunk {
                connection_index: INITIAL_CONNECTION_INDEX,
                image_chunk_frame: crate::attach::paint::tests::build_image_chunk(1),
            },
        ],
    );
    assert_eq!(
        arrived_session.read_first_frame(&TransferStop::default()),
        Ok(())
    );
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.replayed_events = std::mem::take(&mut arrived_session.first_events);
    uplink.image_cache = std::mem::replace(&mut arrived_session.image_cache, ImageCache::new());
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    incoming_sender
        .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
        .expect("the channel holds the event");
    let mut screen = build_test_screen();

    run_attachment_with_host_tools(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut screen,
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        None,
        refuse_every_host_read,
    );

    let drawn_snapshot = screen
        .last_snapshot
        .expect("the first frame of the move is drawn");
    let drawn_placements = &drawn_snapshot.pane_snapshots[0].image_placement_snapshots;
    assert_eq!(drawn_placements.len(), 1);
    assert_eq!(
        drawn_placements[0]
            .get_image_record()
            .expect("the drawn placement has its image")
            .image
            .rgba_bytes,
        vec![255, 0, 0, 255, 0, 255, 0, 255]
    );
}

#[test]
fn an_image_chunk_with_no_open_transfer_fails_the_move() {
    let (joined_session, _session_connection) = build_joined_session(ClientId::new());
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);
    let (painted_update, _) = build_painted_update_with_image();
    send_to_arrived_session(
        &arrived_session,
        vec![
            painted_update,
            Incoming::ImageChunk {
                connection_index: INITIAL_CONNECTION_INDEX,
                image_chunk_frame: crate::attach::paint::tests::build_image_chunk(1),
            },
        ],
    );

    assert_eq!(
        arrived_session.read_first_frame(&TransferStop::default()),
        Err(
            "The session sent an image this terminal cannot read: image chunk names transfer 1, which is not open"
                .to_string()
        )
    );
}

#[test]
fn a_target_that_ends_before_its_first_frame_fails_the_move() {
    let (joined_session, mut session_connection) = build_joined_session(ClientId::new());
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);

    session_connection
        .send(&SessionEvent::Quit)
        .expect("the client reads the event");

    assert_eq!(
        arrived_session.read_first_frame(&TransferStop::default()),
        Err("The session closed the connection".to_string())
    );
}

#[test]
fn a_mover_that_is_dropped_cancels_the_move_it_runs() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    assert_eq!(
        session_mover.start_move(
            &mut build_client(),
            build_request_for_no_session(runtime_directory.path()),
            incoming_sender,
        ),
        None
    );

    drop(session_mover);

    let SessionMoveReport::Ended { is_cancelled, .. } = receive_report(&incoming_receiver) else {
        panic!("the move did not end");
    };
    assert!(is_cancelled.load(Ordering::SeqCst));
}

#[test]
fn an_arrived_target_takes_the_input_and_then_ends_the_left_attachment() {
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender),
        StartedSessionEnds::default(),
    );
    let (joined_session, _session_connection) = build_joined_session(ClientId::new());
    let session_id = SessionId::new();
    let is_cancelled = Arc::new(AtomicBool::new(false));
    session_mover.pending_move = Some(PendingMove::Joining {
        target_label: "session work".to_string(),
        is_cancelled: Arc::clone(&is_cancelled),
        dial_stop: Arc::new(TransferStop::default()),
        held_ending: None,
    });
    let moved_session = Box::new(MovedSession {
        home: Home::Local {
            runtime_directory: std::path::PathBuf::new(),
            owner_user_id: None,
        },
        session_id,
        arrived_session: ArrivedSession::from_joined_session(joined_session),
        viewer_config_reading: read_viewer_config_files(
            None,
            koshi_link::config::load_app_config_file(None),
            None,
        ),
        notices: Vec::new(),
        is_terminal_focused: None,
        tab_id: None,
        unshown_started_session: None,
    });
    let mut client = build_client();

    let attachment_ending = session_mover.handle_report(
        &mut client,
        SessionMoveReport::Ended {
            is_cancelled,
            move_result: Ok(moved_session),
        },
    );

    // The left attachment goes on until the input is handed over.
    assert_eq!(attachment_ending, None);
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        None
    );
    let input_moved_report = receive_report(&incoming_receiver);
    let Some(AttachmentEnding::SwitchSession(moved_session)) =
        session_mover.handle_report(&mut client, input_moved_report)
    else {
        panic!("the handed over input did not end the attachment");
    };
    assert_eq!(moved_session.session_id, session_id);
}

#[test]
fn a_cancelled_move_closes_the_connection_to_a_target_that_answers_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let connection_end_receiver = start_silent_session(runtime_directory.path(), session_id);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    let mut client = build_client();
    assert_eq!(
        session_mover.start_move(
            &mut build_client(),
            build_request_for_session(runtime_directory.path(), session_id),
            incoming_sender,
        ),
        None
    );
    // The join waits for the answer to its Hello by now or before it.
    assert!(matches!(
        receive_report(&incoming_receiver),
        SessionMoveReport::Slow { .. }
    ));

    assert_eq!(session_mover.stay(&mut client), None);

    connection_end_receiver
        .recv_timeout(TEST_WAIT_DURATION)
        .expect("the connection ended");
    assert_eq!(
        list_notification_texts(&client),
        ["Cancelled the move to session work. You are still in this session."]
    );
}

#[test]
fn a_move_that_runs_out_of_time_closes_the_connection_to_the_target() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let connection_end_receiver = start_silent_session(runtime_directory.path(), session_id);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let move_request = build_request_for_session(runtime_directory.path(), session_id);

    let session_ends = StartedSessionEnds::default();
    let join_session_ends = session_ends.clone();
    spawn_move(
        move |dial_stop| join_target(move_request, dial_stop, &join_session_ends),
        Duration::from_secs(1),
        NextStep::TryAgain,
        incoming_sender,
        Arc::new(AtomicBool::new(false)),
        Arc::new(TransferStop::default()),
        &session_ends,
    )
    .expect("the move threads start");

    connection_end_receiver
        .recv_timeout(TEST_WAIT_DURATION)
        .expect("the connection ended");
    drop(incoming_receiver);
}

#[test]
fn a_target_that_refuses_the_join_is_named_and_the_session_stays() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    spawn_restarted_session(
        runtime_directory.path(),
        session_id,
        None,
        Err("this session takes no client"),
    );
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    let mut client = build_client();

    assert_eq!(
        session_mover.start_move(
            &mut build_client(),
            build_request_for_session(runtime_directory.path(), session_id),
            incoming_sender,
        ),
        None
    );
    let attachment_ending =
        session_mover.handle_report(&mut client, receive_report(&incoming_receiver));

    assert_eq!(attachment_ending, None);
    assert!(session_mover.pending_move.is_none());
    let notification_texts = list_notification_texts(&client);
    assert_eq!(notification_texts.len(), 1);
    assert!(
        notification_texts[0].starts_with("The move failed: ")
            && notification_texts[0].contains("this session takes no client")
            && notification_texts[0].ends_with(
                ". You are still in this session, and session work did not open. To see the \
                 sessions that run, press Alt+o."
            ),
        "{notification_texts:?}"
    );
}

/// Run an attachment to a session of this machine over `incoming_events` while
/// a move to a target that answers nothing runs. The terminal ends after the
/// last of them. Returns the ending, whether the move still ran then, and the
/// requests the shown session got.
fn run_attachment_while_a_move_runs(
    incoming_events: Vec<Incoming>,
) -> (AttachmentEnding, bool, Vec<IpcRequestKind>) {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let _connection_end_receiver = start_silent_session(runtime_directory.path(), session_id);
    let mut client = build_test_client();
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    assert_eq!(
        uplink.session_mover.start_move(
            &mut client,
            build_request_for_session(runtime_directory.path(), session_id),
            build_incoming_channel().0,
        ),
        None
    );
    for incoming_event in incoming_events {
        incoming_sender
            .send(incoming_event)
            .expect("the channel holds the event");
    }
    incoming_sender
        .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
        .expect("the channel holds the event");
    let attachment_ending = run_attachment_with_host_tools(
        &build_local_home(),
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        &mut client,
        &mut build_test_screen(),
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        None,
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        None,
        refuse_every_host_read,
    );
    let is_move_running = uplink.session_mover.pending_move.is_some();
    let request_kinds = request_receiver
        .try_iter()
        .map(|request| request.request_kind)
        .collect();
    (attachment_ending, is_move_running, request_kinds)
}

#[test]
fn a_session_of_this_machine_that_drops_its_link_during_a_move_does_not_end_the_attachment() {
    let (attachment_ending, is_move_running, _) =
        run_attachment_while_a_move_runs(vec![Incoming::Frame {
            connection_index: INITIAL_CONNECTION_INDEX,
            session_event_result: Err(IpcError::Disconnected),
        }]);

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert!(is_move_running);
}

#[test]
fn a_focus_change_during_a_move_goes_to_the_session_on_the_screen() {
    let (attachment_ending, is_move_running, request_kinds) =
        run_attachment_while_a_move_runs(vec![build_input_incoming(
            RuntimeEvent::OuterTerminalFocusChanged {
                client_id: ClientId::new(),
                is_terminal_focused: false,
            },
            Instant::now(),
        )]);

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert!(is_move_running);
    assert!(
        request_kinds.contains(&IpcRequestKind::TerminalFocus {
            is_terminal_focused: false
        }),
        "{request_kinds:?}"
    );
}

#[test]
fn after_a_deny_a_request_to_move_posts_nothing() {
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(build_incoming_channel().0),
        StartedSessionEnds::default(),
    );
    let mut client = build_client();

    assert!(session_mover
        .answer_move_question(&mut client, false)
        .is_none());
    session_mover.ask_to_move(&mut client, "desk", None, None, "work");

    // The `Deny` is said once, and the request that follows says nothing.
    assert_eq!(
        list_notification_texts(&client),
        [
            "This terminal stays. No pane can ask it to move to a server until it detaches or \
             moves. To go there yourself, press Alt+o and pick the session in the list."
        ]
    );
}

/// A stand-in session that answers a join, shows no frame, and sends each
/// request it reads after the `Commit` on the returned channel.
fn start_session_that_shows_no_frame(
    runtime_directory: &std::path::Path,
    session_id: SessionId,
) -> mpsc::Receiver<IpcRequestKind> {
    let listener = Listener::bind(&compute_socket_address(runtime_directory, session_id))
        .expect("bind the stand-in session");
    write_session_endpoint_file(runtime_directory, session_id, "token", std::process::id());
    let (request_sender, request_receiver) = mpsc::channel();
    thread::spawn(move || {
        let Ok(mut connection) = listener.accept() else {
            return;
        };
        while let Ok(request) = connection.recv::<IpcRequest>() {
            let answer_result = match request.request_kind {
                IpcRequestKind::Hello { .. } => build_accepted_hello_result(),
                IpcRequestKind::Prepare(_) => IpcResult::Prepared,
                IpcRequestKind::Commit => {
                    build_attached_result(ClientId::new(), session_id, None, None)
                }
                request_kind => {
                    let is_leaving = matches!(request_kind, IpcRequestKind::Leaving { .. });
                    let _ = request_sender.send(request_kind);
                    if is_leaving {
                        return;
                    }
                    continue;
                }
            };
            let _ = connection.send(&IpcResponse {
                request_id: Some(request.request_id),
                answer_result,
            });
        }
    });
    request_receiver
}

#[test]
fn a_move_cancelled_after_its_commit_and_before_a_frame_says_it_leaves() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let request_receiver = start_session_that_shows_no_frame(runtime_directory.path(), session_id);
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    assert_eq!(
        session_mover.start_move(
            &mut build_client(),
            build_request_for_session(runtime_directory.path(), session_id),
            incoming_sender,
        ),
        None
    );
    assert_eq!(
        request_receiver.recv_timeout(TEST_WAIT_DURATION),
        Ok(IpcRequestKind::AttachAnswerReceived)
    );

    assert_eq!(session_mover.stay(&mut build_client()), None);

    assert_eq!(
        request_receiver.recv_timeout(TEST_WAIT_DURATION),
        Ok(IpcRequestKind::Leaving {
            is_returning: false
        })
    );
}

/// A saved server at `server_address` that presents `certificate_fingerprint`,
/// with the data directory whose store holds it.
fn build_stand_in_server_handle(
    server_address: &str,
    certificate_fingerprint: &str,
) -> (SavedServerHandle, tempfile::TempDir) {
    let data_directory = tempfile::tempdir().expect("create the data directory");
    let saved_server = SavedServer {
        certificate_fingerprint: Some(certificate_fingerprint.to_string()),
        ..build_test_saved_server(None, &[server_address])
    };
    let server_addresses = saved_server.server_addresses.clone();
    ServerStore {
        saved_servers: vec![saved_server],
        ..ServerStore::new()
    }
    .write_server_store_to_path(&resolve_server_store_path(data_directory.path()))
    .expect("the saved servers are written");
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        server_addresses,
        Some(certificate_fingerprint.to_string()),
    );
    (saved_server_handle, data_directory)
}

/// A stand-in server that answers one request with `request_result`, the
/// handle of its saved record, the data directory that holds the record, and
/// the receiver of each frame the server reads.
fn start_server_answering_request(
    request_result: Result<Box<RemoteRequestAnswer>, RemoteRequestFailure>,
) -> (
    SavedServerHandle,
    tempfile::TempDir,
    mpsc::Receiver<RemoteClientFrame>,
) {
    let (client_frames_sender, client_frames_receiver) = mpsc::channel();
    let (server_address, certificate_fingerprint) = spawn_recording_remote_server(
        std::iter::once(vec![
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            },
            RemoteServerFrame::RequestAnswer {
                gap_notes: Vec::new(),
                request_result,
            },
        ]),
        client_frames_sender,
    );
    let (saved_server_handle, data_directory) =
        build_stand_in_server_handle(&server_address, &certificate_fingerprint);
    (saved_server_handle, data_directory, client_frames_receiver)
}

/// The session a move started on the server `saved_server_handle` names, not
/// shown, ended through `session_ends`.
fn build_unshown_remote_session(
    saved_server_handle: &SavedServerHandle,
    session_id: SessionId,
    session_ends: &StartedSessionEnds,
) -> UnshownStartedSession {
    UnshownStartedSession::Remote(UnshownRemoteSession {
        started_session: Some((saved_server_handle.clone(), session_id)),
        session_ends: session_ends.clone(),
    })
}

/// Whether `client_frames` asked the server to end the session `session_id`,
/// after the Hello.
fn assert_kill_session_sent(
    client_frames_receiver: &mpsc::Receiver<RemoteClientFrame>,
    session_id: SessionId,
) {
    let Ok(RemoteClientFrame::Hello { .. }) = client_frames_receiver.try_recv() else {
        panic!("the server reads the Hello first");
    };
    let Ok(RemoteClientFrame::Request(remote_request)) = client_frames_receiver.try_recv() else {
        panic!("the server reads the request second");
    };
    let RemoteRequest::KillSession {
        session_reference: Some(SessionReference::SessionId(killed_session_id)),
    } = *remote_request
    else {
        panic!("the request ends a session by its id");
    };
    assert_eq!(killed_session_id, session_id);
}

#[test]
fn a_started_session_on_a_server_the_terminal_never_showed_is_ended_there() {
    let (saved_server_handle, _data_directory, client_frames_receiver) =
        start_server_answering_request(Ok(Box::new(RemoteRequestAnswer::SessionEnded(
            SessionEndReport::Quit {
                stopped_process_count: 0,
            },
        ))));
    let session_id = SessionId::new();
    let session_ends = StartedSessionEnds::default();

    drop(build_unshown_remote_session(
        &saved_server_handle,
        session_id,
        &session_ends,
    ));

    assert_eq!(session_ends.wait_for_session_ends(), Vec::<String>::new());
    assert_kill_session_sent(&client_frames_receiver, session_id);
}

#[test]
fn a_started_session_on_a_server_that_already_ended_counts_as_ended() {
    let (saved_server_handle, _data_directory, client_frames_receiver) =
        start_server_answering_request(Err(RemoteRequestFailure {
            exit_code: CliExitCode::SessionNotFound,
            message: "no session matches the given session reference".to_string(),
        }));
    let session_id = SessionId::new();
    let session_ends = StartedSessionEnds::default();

    drop(build_unshown_remote_session(
        &saved_server_handle,
        session_id,
        &session_ends,
    ));

    assert_eq!(session_ends.wait_for_session_ends(), Vec::<String>::new());
    assert_kill_session_sent(&client_frames_receiver, session_id);
}

#[test]
fn an_end_on_a_server_that_fails_hands_back_the_command_that_ends_the_session() {
    let (saved_server_handle, _data_directory, client_frames_receiver) =
        start_server_answering_request(Err(RemoteRequestFailure {
            exit_code: CliExitCode::RuntimeAction,
            message: "the session did not answer".to_string(),
        }));
    let session_id = SessionId::new();
    let session_ends = StartedSessionEnds::default();

    drop(build_unshown_remote_session(
        &saved_server_handle,
        session_id,
        &session_ends,
    ));

    let end_failures = session_ends.wait_for_session_ends();
    assert_kill_session_sent(&client_frames_receiver, session_id);
    let server_address = saved_server_handle
        .list_known_addresses()
        .get_first_address()
        .to_string();
    assert_eq!(
        end_failures,
        vec![format!(
            "Session {session_id} was started by a move and never shown, and koshi could not end it: {server_address}: the session did not answer. End it with `koshi --remote {server_address} kill-session {session_id}`."
        )]
    );
}

#[test]
fn dropping_a_started_session_on_a_server_returns_before_its_end_finishes() {
    let server_listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let server_address = server_listener
        .local_addr()
        .expect("the bound loopback address")
        .to_string();
    let (saved_server_handle, _data_directory) =
        build_stand_in_server_handle(&server_address, &"ab".repeat(32));
    let (release_sender, release_receiver) = mpsc::channel::<()>();
    let silent_server = thread::spawn(move || {
        let accepted_connection = server_listener.accept();
        let _ = release_receiver.recv();
        drop(accepted_connection);
    });
    let session_ends = StartedSessionEnds::default();

    drop(build_unshown_remote_session(
        &saved_server_handle,
        SessionId::new(),
        &session_ends,
    ));

    assert!(session_ends.has_running_thread());
    drop(release_sender);
    silent_server.join().expect("the silent server ends");
    assert_eq!(session_ends.wait_for_session_ends().len(), 1);
    assert!(!session_ends.has_running_thread());
}

#[test]
fn waiting_for_session_ends_waits_for_an_end_that_a_held_thread_starts() {
    let (saved_server_handle, _data_directory, client_frames_receiver) =
        start_server_answering_request(Ok(Box::new(RemoteRequestAnswer::SessionEnded(
            SessionEndReport::Quit {
                stopped_process_count: 0,
            },
        ))));
    let session_id = SessionId::new();
    let session_ends = StartedSessionEnds::default();
    let (release_sender, release_receiver) = mpsc::channel::<()>();
    let thread_saved_server_handle = saved_server_handle.clone();
    let thread_session_ends = session_ends.clone();
    let move_thread_handle = thread::spawn(move || {
        let _ = release_receiver.recv();
        drop(build_unshown_remote_session(
            &thread_saved_server_handle,
            session_id,
            &thread_session_ends,
        ));
    });
    session_ends.hold_thread(move_thread_handle);
    drop(release_sender);

    assert_eq!(session_ends.wait_for_session_ends(), Vec::<String>::new());
    assert_kill_session_sent(&client_frames_receiver, session_id);
}

#[test]
fn a_started_session_on_a_server_the_terminal_shows_keeps_running() {
    let (saved_server_handle, _data_directory, client_frames_receiver) =
        start_server_answering_request(Ok(Box::new(RemoteRequestAnswer::SessionEnded(
            SessionEndReport::Quit {
                stopped_process_count: 0,
            },
        ))));
    let session_ends = StartedSessionEnds::default();

    build_unshown_remote_session(&saved_server_handle, SessionId::new(), &session_ends)
        .mark_shown();

    assert!(!session_ends.has_running_thread());
    assert_eq!(session_ends.wait_for_session_ends(), Vec::<String>::new());
    assert_eq!(
        client_frames_receiver.try_recv().map(|_| ()),
        Err(mpsc::TryRecvError::Empty)
    );
}

/// A session `session_id` that a stand-in router of `runtime_directory`
/// started for a claimed create, with the connection that asked for it. The
/// router records the name of each request it reads.
fn start_claimed_session(
    runtime_directory: &std::path::Path,
    session_id: SessionId,
) -> (router_client::SessionClaim, Arc<Mutex<Vec<&'static str>>>) {
    let request_kind_names = serve_stand_in_router(runtime_directory, move |_| {
        RouterResult::Created(SessionAddress {
            session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: "/home/user/session.sock".to_string(),
            process_id: 5000,
        })
    });
    let (started_session_id, session_claim) =
        router_client::request_claimed_session(runtime_directory, &TransferStop::default())
            .expect("the stand-in router starts the session");
    assert_eq!(started_session_id, session_id);
    (session_claim, request_kind_names)
}

#[test]
fn a_started_session_on_this_machine_the_terminal_never_showed_is_left_to_its_router() {
    let runtime_directory = build_test_runtime_directory();
    let (session_claim, request_kind_names) =
        start_claimed_session(runtime_directory.path(), SessionId::new());

    drop(UnshownStartedSession::Local(session_claim));

    assert_eq!(
        *request_kind_names
            .lock()
            .expect("the list outlives every panic"),
        vec!["Hello", "CreateSession"]
    );
}

#[test]
fn a_started_session_on_this_machine_the_terminal_shows_is_claimed() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let (session_claim, request_kind_names) =
        start_claimed_session(runtime_directory.path(), session_id);

    UnshownStartedSession::Local(session_claim).mark_shown();

    let wait_deadline = Instant::now() + TEST_WAIT_DURATION;
    while request_kind_names
        .lock()
        .expect("the list outlives every panic")
        .len()
        < 3
        && Instant::now() < wait_deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *request_kind_names
            .lock()
            .expect("the list outlives every panic"),
        vec!["Hello", "CreateSession", "ClaimSession"]
    );
}

#[test]
fn a_stopped_start_on_this_machine_asks_the_router_for_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let dial_stop = TransferStop::default();
    dial_stop.stop();

    let Err(move_failure) = start_session(
        &Home::Local {
            runtime_directory: runtime_directory.path().to_path_buf(),
            owner_user_id: None,
        },
        &dial_stop,
        &StartedSessionEnds::default(),
    ) else {
        panic!("a stopped start starts no session");
    };

    assert_eq!(
        move_failure.reason,
        format!(
            "The move failed: {}",
            CliError::Runtime {
                detail: "the request was stopped before it was sent".to_string()
            }
        )
    );
    assert_eq!(move_failure.next_step, NextStep::TryAgain);
    assert_eq!(
        std::fs::read_dir(runtime_directory.path())
            .expect("the runtime directory reads")
            .count(),
        0
    );
}

#[test]
fn staying_after_the_shown_session_ended_during_a_move_ends_the_attachment_with_that_ending() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    let mut client = build_client();
    assert_eq!(
        session_mover.start_move(
            &mut client,
            build_request_for_no_session(runtime_directory.path()),
            incoming_sender,
        ),
        None
    );
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        None
    );

    let attachment_ending = session_mover.stay(&mut client);

    assert_eq!(attachment_ending, Some(AttachmentEnding::SessionEnded));
    assert!(session_mover.pending_move.is_none());
    assert_eq!(list_notification_texts(&client), Vec::<String>::new());
}

#[test]
fn a_move_holds_the_first_ending_of_the_shown_session() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    let mut client = build_client();
    assert_eq!(
        session_mover.start_move(
            &mut client,
            build_request_for_no_session(runtime_directory.path()),
            incoming_sender,
        ),
        None
    );

    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        None
    );
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::ConnectionDied),
        None
    );

    assert_eq!(
        session_mover.stay(&mut client),
        Some(AttachmentEnding::SessionEnded)
    );
}

#[test]
fn a_move_that_takes_the_place_of_another_keeps_the_ending_it_held() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let mut session_mover = SessionMover::from_input_relay(
        InputRelay::start(incoming_sender.clone()),
        StartedSessionEnds::default(),
    );
    let mut client = build_client();
    assert_eq!(
        session_mover.start_move(
            &mut client,
            build_request_for_no_session(runtime_directory.path()),
            incoming_sender.clone(),
        ),
        None
    );
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        None
    );

    assert_eq!(
        session_mover.start_move(
            &mut client,
            build_request_for_no_session(runtime_directory.path()),
            incoming_sender,
        ),
        None
    );

    assert_eq!(
        session_mover.stay(&mut client),
        Some(AttachmentEnding::SessionEnded)
    );
}
