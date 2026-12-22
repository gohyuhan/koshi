//! Tests for viewer open, clipboard read, and pane-link request routing.

use super::*;

use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use koshi_ipc::protocol::{
    ClipboardReadOutcome, ClipboardReadRefusal, PaneLink, ViewerOpenOptions, ViewerOpenOutcome,
    ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_renderer::snapshot::Delivery;

use crate::runtime::command::tests::{
    build_remote_viewer_runtime, build_runtime_with_fake, create_session_with_attached_client,
};
use crate::runtime::delivery_queue::DeliveryReceiver;

fn target_url(url: &str) -> ViewerOpenTarget {
    ViewerOpenTarget::Url {
        url: url.to_owned(),
    }
}

fn expect_delivery(receiver: &DeliveryReceiver) -> Delivery {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match receiver.try_recv() {
            Ok(delivery) => return delivery,
            Err(mpsc::TryRecvError::Disconnected) => panic!("delivery sender disconnected"),
            Err(mpsc::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "no viewer delivery within 1s");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn expect_result(receiver: &Receiver<IpcResult>) -> IpcResult {
    receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("a viewer answer")
}

#[test]
fn open_on_viewer_for_a_local_same_user_terminal_refuses_handled_locally() {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    let viewport_size = koshi_core::geometry::Size {
        column_count: 80,
        row_count: 24,
    };
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        viewport_size,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        response_sender,
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.com"),
            refusal: ViewerOpenRefusal::HandledLocally,
        })
    );
}

#[test]
fn open_on_viewer_delivers_to_a_consenting_remote_terminal_and_settles_answers() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        response_sender,
    );
    let delivery = expect_delivery(&delivery_receiver);
    assert!(
        matches!(
            delivery,
            Delivery::OpenOnViewerRequested {
                open_on_viewer_request_id: 0,
                pane_id: delivered_pane_id,
                ..
            } if delivered_pane_id == pane_id
        ),
        "{delivery:?}"
    );
    runtime.answer_open_on_viewer(client_id, 0, ViewerOpenOutcome::Opened);
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Opened)
    );

    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.org")],
        ViewerOpenOptions::default(),
        response_sender,
    );
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::OpenOnViewerRequested {
            open_on_viewer_request_id: 1,
            ..
        }
    ));
    runtime.note_viewer_request_client_departed(client_id);
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.org"),
            refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
        })
    );
}

#[test]
fn clipboard_read_refuses_without_whole_machine_grant_and_answers_consenting_remote() {
    let (mut runtime, _client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(false, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        response_sender,
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::MissingAccess,
        })
    );

    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        response_sender,
    );
    let delivery = expect_delivery(&delivery_receiver);
    assert!(
        matches!(
            delivery,
            Delivery::ClipboardReadRequested {
                clipboard_read_request_id: 0,
                pane_id: delivered_pane_id,
            } if delivered_pane_id == pane_id
        ),
        "{delivery:?}"
    );
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        },
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        })
    );
}

#[test]
fn answer_viewer_requests_at_session_ending_answers_open_and_clipboard() {
    let (mut runtime, _client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (open_response_sender, open_response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        open_response_sender,
    );
    let (clipboard_response_sender, clipboard_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        clipboard_response_sender,
    );
    runtime.answer_viewer_requests_at_session_ending();
    assert_eq!(
        expect_result(&open_response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.com"),
            refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
        })
    );
    assert_eq!(
        expect_result(&clipboard_response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReceivingTerminalDisconnected,
        })
    );
}

#[test]
fn a_viewer_request_waiting_when_the_session_tells_clients_it_restarts_keeps_waiting() {
    let (mut runtime, client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        response_sender,
    );
    runtime.announce_restarting();
    assert!(response_receiver.try_recv().is_err());
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        },
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        })
    );
}

#[test]
fn a_stand_in_clipboard_read_during_restart_reports_restarting_not_kept_text() {
    let (mut runtime, _client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let session_id = *runtime
        .session_by_id
        .keys()
        .next()
        .expect("the runtime holds a session");
    runtime
        .kept_clipboard_text_by_session_id
        .insert(session_id, "remembered".to_owned());
    runtime.announce_restarting();
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client_for_stand_in(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        response_sender,
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::Restarting,
            message: SESSION_RESTARTING_MESSAGE.to_owned(),
        })
    );
}

#[test]
fn osc52_read_replies_name_the_refused_target_and_use_c_for_text() {
    let (mut runtime, fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    runtime.write_osc52_read_reply(
        pane_id,
        "p",
        &ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::Denied,
        },
    );
    runtime.write_osc52_read_reply(
        pane_id,
        "p",
        &ClipboardReadOutcome::Text {
            clipboard_text: "hi".to_owned(),
        },
    );
    runtime.write_osc52_read_reply(
        pane_id,
        "",
        &ClipboardReadOutcome::Text {
            clipboard_text: "hi".to_owned(),
        },
    );
    assert_eq!(
        fake_pty_backend.list_pane_write_bytes(pane_id).unwrap(),
        vec![
            b"\x1b]52;p;\x1b\\".to_vec(),
            b"\x1b]52;c;aGk=\x1b\\".to_vec(),
            b"\x1b]52;c;aGk=\x1b\\".to_vec(),
        ]
    );
}

#[test]
fn kept_clipboard_text_replaces_only_receiving_terminal_refusals() {
    for refusal in [
        ClipboardReadRefusal::NoReceivingTerminal,
        ClipboardReadRefusal::Denied,
        ClipboardReadRefusal::TimedOut,
        ClipboardReadRefusal::ReceivingTerminalDisconnected,
        ClipboardReadRefusal::ReadFailed,
    ] {
        assert!(should_use_kept_clipboard_text(&refusal), "{refusal:?}");
    }
    for refusal in [
        ClipboardReadRefusal::MissingAccess,
        ClipboardReadRefusal::SecretPane,
        ClipboardReadRefusal::UnsupportedSelection,
        ClipboardReadRefusal::ReadingInProgress,
        ClipboardReadRefusal::ReplyTooLarge {
            maximum_reply_byte_count: MAX_FRAME_BYTE_COUNT as usize,
        },
    ] {
        assert!(!should_use_kept_clipboard_text(&refusal), "{refusal:?}");
    }
}

#[test]
fn clipboard_read_reply_refuses_text_longer_than_one_frame() {
    let small_outcome = ClipboardReadOutcome::Text {
        clipboard_text: "hi".to_owned(),
    };
    assert_eq!(
        fit_clipboard_read_outcome_in_reply_frame(small_outcome.clone()),
        small_outcome
    );
    let oversized_text = "\u{1}".repeat(MAX_FRAME_BYTE_COUNT as usize / 6 + 1);
    assert_eq!(
        fit_clipboard_read_outcome_in_reply_frame(ClipboardReadOutcome::Text {
            clipboard_text: oversized_text,
        }),
        ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReplyTooLarge {
                maximum_reply_byte_count: MAX_FRAME_BYTE_COUNT as usize,
            },
        }
    );
}

#[test]
fn clipboard_read_refuses_a_selection_other_than_the_clipboard() {
    for clipboard_targets in ["p", "pc", "s"] {
        let (mut runtime, _client_id, pane_id, delivery_receiver) =
            build_remote_viewer_runtime(true, true);
        let (response_sender, response_receiver) = mpsc::channel();
        runtime.read_clipboard_on_receiving_client(
            ClientOrigin::Local { is_same_user: true },
            pane_id,
            None,
            clipboard_targets.to_owned(),
            response_sender,
        );
        assert_eq!(
            expect_result(&response_receiver),
            IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::UnsupportedSelection,
            })
        );
        assert!(delivery_receiver.try_recv().is_err());
    }
}

#[test]
fn second_clipboard_read_for_the_same_receiving_client_is_refused() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (first_response_sender, first_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        first_response_sender,
    );
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id: 0,
            ..
        }
    ));
    let (second_response_sender, second_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        second_response_sender,
    );
    assert_eq!(
        expect_result(&second_response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReadingInProgress,
        })
    );
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        },
    );
    assert_eq!(
        expect_result(&first_response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        })
    );
}

#[test]
fn clipboard_read_refuses_a_pane_output_read_until_the_receiving_terminal_allows_it() {
    let (mut runtime, _client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    assert!(runtime
        .read_clipboard_from_pane_output(pane_id, "c".to_owned())
        .is_none());
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id: 0,
            ..
        }
    ));
}

#[test]
fn local_pane_output_read_waits_for_its_copy_and_the_receiving_terminal() {
    let (mut runtime, fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    let viewport_size = koshi_core::geometry::Size {
        column_count: 80,
        row_count: 24,
    };
    let client_id = create_session_with_attached_client(
        &mut runtime,
        session_id,
        viewport_size,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, client_id);
    let (delivery_receiver, _writer_handoff) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);
    runtime.copy_to_clipboard(client_id, pane_id, "hi".to_owned());
    assert!(runtime
        .read_clipboard_from_pane_output(pane_id, "c".to_owned())
        .is_none());
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::HostWrite
    ));
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id: 0,
            pane_id: delivered_pane_id,
        } if delivered_pane_id == pane_id
    ));
    assert!(fake_pty_backend
        .list_pane_write_bytes(pane_id)
        .expect("recorded pane writes")
        .is_empty());
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::Denied,
        },
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("recorded pane writes"),
        vec![b"\x1b]52;c;\x1b\\".to_vec()]
    );
}

#[test]
fn viewer_receiving_block_classifies_each_origin_and_consent() {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let local_client_id = runtime.session_by_id[&session_id]
        .clients
        .list_attached_clients()
        .next()
        .expect("the session holds an attached client")
        .get_client_id();
    assert_eq!(
        runtime.find_viewer_receiving_block(
            local_client_id,
            ClientOrigin::Local { is_same_user: true }
        ),
        None
    );
    assert_eq!(
        runtime.find_viewer_receiving_block(
            local_client_id,
            ClientOrigin::Local {
                is_same_user: false,
            }
        ),
        Some(ReceivingRefusal::Denied)
    );

    let (runtime, client_id, _pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(false, true);
    assert_eq!(
        runtime.find_viewer_receiving_block(
            client_id,
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            }
        ),
        Some(ReceivingRefusal::MissingAccess)
    );
    let (runtime, client_id, _pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, false);
    assert_eq!(
        runtime.find_viewer_receiving_block(
            client_id,
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            }
        ),
        Some(ReceivingRefusal::Denied)
    );
    let (runtime, client_id, _pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    assert_eq!(
        runtime.find_viewer_receiving_block(
            client_id,
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            }
        ),
        None
    );
}

#[test]
fn find_pane_link_for_a_missing_pane_is_no_link() {
    let (runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    assert_eq!(
        runtime.find_pane_link(
            ClientOrigin::Local { is_same_user: true },
            PaneId::new(),
            0,
            0
        ),
        PaneLink::NoLink
    );
}

#[test]
fn clipboard_read_deadline_answers_timed_out_when_overdue() {
    let (mut runtime, client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        "c".to_owned(),
        response_sender,
    );
    let deadline = runtime
        .find_earliest_clipboard_read_deadline()
        .expect("a waiting clipboard read has a deadline");
    assert!(deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(85));
    runtime.answer_overdue_clipboard_reads(deadline - Duration::from_millis(1));
    assert!(response_receiver.try_recv().is_err());
    runtime.answer_overdue_clipboard_reads(deadline);
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::TimedOut,
        })
    );
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "late".to_owned(),
        },
    );
    assert_eq!(runtime.find_earliest_clipboard_read_deadline(), None);
}

#[test]
fn viewer_requests_from_another_local_user_are_refused() {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    let other_local_user = ClientOrigin::Local {
        is_same_user: false,
    };
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        other_local_user,
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        response_sender,
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.com"),
            refusal: ViewerOpenRefusal::Denied,
        })
    );
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        other_local_user,
        pane_id,
        None,
        "c".to_owned(),
        response_sender,
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::MissingAccess,
        })
    );
    assert_eq!(
        runtime.find_pane_link(other_local_user, pane_id, 0, 0),
        PaneLink::NoLink
    );
}
