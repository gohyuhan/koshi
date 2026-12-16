//! Tests for viewer open, clipboard read, and pane-link request routing.

use super::*;

use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use koshi_ipc::protocol::{
    ClipboardReadOutcome, ClipboardReadRefusal, PaneLink, ViewerConsent, ViewerOpenOptions,
    ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_renderer::snapshot::Delivery;

use crate::runtime::command::tests::{
    build_runtime_with_fake, create_session_with_attached_client,
};
use crate::runtime::delivery_queue::DeliveryReceiver;

fn build_remote_viewer_runtime(
    has_whole_machine_grant: bool,
    can_server_act_on_viewer: bool,
) -> (Server, ClientId, PaneId, DeliveryReceiver) {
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
    let session = &runtime.session_by_id[&session_id];
    let tab_id = *session.tabs.keys().next().expect("the session holds a tab");
    let pane_id = session
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    let client_id = ClientId::new();
    let _ = runtime.handle_client_attach(
        session_id,
        client_id,
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        tab_id,
        None,
        true,
        SystemTime::UNIX_EPOCH,
        ClientOrigin::Remote {
            has_whole_machine_grant,
        },
        None,
        None,
    );
    runtime.viewer_consent_by_client_id.insert(
        client_id,
        ViewerConsent {
            can_server_act_on_viewer,
            should_auto_forward_ports: false,
            should_show_system_notifications: false,
        },
    );
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, client_id);
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);
    (runtime, client_id, pane_id, delivery_receiver)
}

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
        response_sender,
    );
    let deadline = runtime
        .find_earliest_clipboard_read_deadline()
        .expect("a waiting clipboard read has a deadline");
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
    runtime.read_clipboard_on_receiving_client(other_local_user, pane_id, None, response_sender);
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
