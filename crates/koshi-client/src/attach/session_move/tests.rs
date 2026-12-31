//! Tests for a move of this terminal to another session.

use std::time::Instant;

use koshi_core::ids::ClientId;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind};
use koshi_test_support::fixtures::build_test_runtime_directory;

use super::super::tests::{build_joined_session, TEXT_ONLY_ATTACH_SETTINGS};
use super::*;
use crate::input::InputReadStamp;
use koshi_runtime::runtime::event::RuntimeEvent;

/// How long a test waits for a thread of a move.
const TEST_WAIT_DURATION: Duration = Duration::from_secs(20);

/// An input that `input_number` tells apart from the others.
fn build_input(input_number: u64) -> TerminalInput {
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
        session_id: SessionId::new(),
        attach_settings: TEXT_ONLY_ATTACH_SETTINGS,
        cell_size: None,
        config_directory: None,
    }
}

#[test]
fn input_read_before_the_marker_reaches_the_left_session_and_after_it_the_target() {
    let (left_sender, left_receiver) = build_incoming_channel();
    let (target_sender, target_receiver) = build_incoming_channel();
    let input_relay = InputRelay::start(left_sender);
    let input_sender = input_relay.get_input_sender();

    input_sender.send(build_input(1)).expect("the relay runs");
    input_relay
        .next_target_sender
        .send(target_sender)
        .expect("the relay runs");
    assert!(input_relay.send_marker());
    input_sender.send(build_input(2)).expect("the relay runs");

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

    spawn_move(
        move || {
            let _ = held_receiver.recv();
            Err("released".to_string())
        },
        Duration::from_secs(1),
        incoming_sender,
        Arc::new(AtomicBool::new(false)),
    );

    assert!(matches!(
        receive_report(&incoming_receiver),
        SessionMoveReport::Slow { .. }
    ));
    let SessionMoveReport::Ended { move_result, .. } = receive_report(&incoming_receiver) else {
        panic!("the move did not end");
    };
    assert_eq!(
        move_result.expect_err("the target answered nothing"),
        "it did not answer within 1 seconds"
    );
}

#[test]
fn a_move_to_a_session_that_does_not_run_keeps_the_shown_session() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover =
        SessionMover::from_input_relay(InputRelay::start(incoming_sender.clone()));

    session_mover.start_move(
        build_request_for_no_session(runtime_directory.path()),
        incoming_sender,
    );
    // The shown session ends while the join runs.
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        None
    );
    let mut client = build_client();
    let attachment_ending =
        session_mover.handle_report(&mut client, receive_report(&incoming_receiver));

    // The move failed, so the held ending stands.
    assert_eq!(attachment_ending, Some(AttachmentEnding::SessionEnded));
    assert_eq!(
        session_mover.hold_ending(AttachmentEnding::SessionEnded),
        Some(AttachmentEnding::SessionEnded)
    );
}

#[test]
fn a_second_move_takes_the_place_of_the_first_one() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover =
        SessionMover::from_input_relay(InputRelay::start(incoming_sender.clone()));
    let first_request = build_request_for_no_session(runtime_directory.path());
    let second_request = build_request_for_no_session(runtime_directory.path());

    session_mover.start_move(first_request, incoming_sender.clone());
    session_mover.start_move(second_request, incoming_sender);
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

#[test]
fn a_target_that_ends_before_its_first_frame_fails_the_move() {
    let (joined_session, mut session_connection) = build_joined_session(ClientId::new());
    let mut arrived_session = ArrivedSession::from_joined_session(joined_session);

    session_connection
        .send(&SessionEvent::Quit)
        .expect("the client reads the event");

    assert_eq!(
        arrived_session.read_first_frame(),
        Err("it closed the connection".to_string())
    );
}

#[test]
fn a_mover_that_is_dropped_cancels_the_move_it_runs() {
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut session_mover =
        SessionMover::from_input_relay(InputRelay::start(incoming_sender.clone()));
    session_mover.start_move(
        build_request_for_no_session(runtime_directory.path()),
        incoming_sender,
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
    let mut session_mover = SessionMover::from_input_relay(InputRelay::start(incoming_sender));
    let (joined_session, _session_connection) = build_joined_session(ClientId::new());
    let session_id = SessionId::new();
    let is_cancelled = Arc::new(AtomicBool::new(false));
    session_mover.pending_move = Some(PendingMove::Joining {
        session_id,
        is_cancelled: Arc::clone(&is_cancelled),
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
