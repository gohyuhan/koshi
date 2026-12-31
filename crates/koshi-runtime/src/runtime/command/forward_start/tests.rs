//! Tests for the forward starts a pane asks its receiving terminal to
//! carry: the last-typist choice, the consent and origin blocks, the
//! delivery to the client's queue, and every answer the session gives
//! for a terminal that did not answer.

use super::*;

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::SystemTime;

use koshi_core::client::ClientOrigin;
use koshi_core::geometry::Size;
use koshi_ipc::protocol::ViewerConsent;
use koshi_renderer::snapshot::Delivery;

use crate::runtime::command::tests::{
    build_runtime_with_fake, create_session_with_attached_client, get_only_session_slot,
};

/// The caller of a request, on the connection numbered `0`, that takes its
/// answer from `response_sender`.
fn build_test_caller(response_sender: Sender<IpcResult>) -> ViewerRequestCaller {
    ViewerRequestCaller {
        connection_number: 0,
        response_sender,
    }
}

/// One runtime, one session, one pane, and a remote client attached
/// with `origin`, plus its consent record when `can_server_act` stands.
fn build_runtime_with_remote_client(
    origin: ClientOrigin,
    can_server_act: bool,
) -> (
    Server,
    ClientId,
    PaneId,
    crate::runtime::delivery_queue::DeliveryReceiver,
) {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    let viewport_size = Size {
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
    let (tab_id, pane_id) = {
        let session = &runtime.session_by_id[&session_id];
        let tab_id = *session.tabs.keys().next().expect("the session holds a tab");
        let pane_id = session
            .panes
            .list_pane_records()
            .next()
            .expect("the session holds a pane")
            .get_pane_id();
        (tab_id, pane_id)
    };
    let remote_client_id = ClientId::new();
    let _ = runtime.handle_client_attach(
        session_id,
        remote_client_id,
        viewport_size,
        None,
        false,
        tab_id,
        None,
        true,
        SystemTime::UNIX_EPOCH,
        origin,
        None,
        None,
    );
    runtime.viewer_consent_by_client_id.insert(
        remote_client_id,
        ViewerConsent {
            can_server_act_on_viewer: can_server_act,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: can_server_act,
        },
    );
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, remote_client_id);
    let (delivery_receiver, _) = runtime.subscribe(remote_client_id, 60, None);
    runtime.handle_attach_answer_received(remote_client_id);
    (runtime, remote_client_id, pane_id, delivery_receiver)
}

/// A loopback listen end on `port`.
fn loopback_listen_end(port: u16) -> ForwardListenEnd {
    ForwardListenEnd::Tcp {
        bind_address: None,
        port,
    }
}

/// A TCP connect end on `port`.
fn tcp_connect_end(port: u16) -> ForwardConnectEnd {
    ForwardConnectEnd::Tcp {
        host: "localhost".to_string(),
        port,
    }
}

/// Ask `runtime` to start one forward for `pane_id`. Returns the
/// answer's receiver.
fn request_forward_start(runtime: &mut Server, pane_id: PaneId) -> Receiver<IpcResult> {
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.start_forward_on_receiving_client(
        pane_id,
        ForwardDirection::ViewerListen,
        loopback_listen_end(5173),
        tcp_connect_end(5173),
        build_test_caller(response_sender),
    );
    response_receiver
}

/// The number of the one forward start on `delivery_receiver`, which
/// holds the start and nothing after it.
fn take_forward_start_request_id(
    expected_pane_id: PaneId,
    delivery_receiver: &crate::runtime::delivery_queue::DeliveryReceiver,
) -> u64 {
    let Ok(Delivery::ForwardStartRequested {
        forward_start_request_id,
        pane_id,
        direction,
        listen_end,
        connect_end,
    }) = delivery_receiver.try_recv()
    else {
        panic!("the queue holds a forward start");
    };
    assert_eq!(pane_id, expected_pane_id);
    assert_eq!(direction, ForwardDirection::ViewerListen);
    assert_eq!(listen_end, loopback_listen_end(5173));
    assert_eq!(connect_end, tcp_connect_end(5173));
    assert!(delivery_receiver.try_recv().is_err(), "nothing follows it");
    forward_start_request_id
}

#[test]
fn a_forward_start_reaches_the_receiving_terminal_and_its_answer_reaches_the_caller() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    assert_eq!(
        take_forward_start_request_id(pane_id, &delivery_receiver),
        0
    );
    assert_eq!(response_receiver.try_recv(), Err(TryRecvError::Empty));
    runtime.answer_forward_start(
        client_id,
        0,
        ForwardStartOutcome::Started {
            forward_id: 9,
            bound_listen_end: loopback_listen_end(5173),
        },
    );
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardStarted {
            forward_id: 9,
            bound_listen_end: loopback_listen_end(5173),
            receiving_client_label: runtime.format_client_label(client_id),
        })
    );
    assert!(runtime
        .waiting_forward_starts
        .waiting_forward_start_by_request_id
        .is_empty());
}

#[test]
fn a_terminal_without_consent_is_refused_before_any_delivery() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        false,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let client_label = runtime.format_client_label(client_id);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "{client_label} does not allow this server to act on it. To allow it, set `allow-remote-actions` for this server in koshi.kdl on the machine of that terminal."
            ),
        })
    );
    assert!(delivery_receiver.try_recv().is_err());
}

#[test]
fn a_one_session_terminal_is_refused_before_any_delivery() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let client_label = runtime.format_client_label(client_id);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "{client_label} holds a one-session token. A forward needs a whole-machine grant."
            ),
        })
    );
    assert!(delivery_receiver.try_recv().is_err());
}

#[test]
fn a_host_account_terminal_answers_already_here() {
    let (mut runtime, _fake_pty_backend, _sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    let viewport_size = Size {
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
    let _ = get_only_session_slot(&runtime);
    runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, client_id);
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "Pane {pane_id} is already on this machine. Its ports need no forward."
            ),
        })
    );
}

#[test]
fn a_terminal_refusal_reaches_the_caller_with_the_name_of_the_terminal() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let forward_start_request_id = take_forward_start_request_id(pane_id, &delivery_receiver);
    let client_label = runtime.format_client_label(client_id);
    runtime.answer_forward_start(
        client_id,
        forward_start_request_id,
        ForwardStartOutcome::Refused {
            message: "localhost:5173 is in use on that machine".to_string(),
        },
    );
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "{client_label} did not start the forward: localhost:5173 is in use on that \
                 machine"
            ),
        })
    );
}

#[test]
fn a_departed_terminal_answers_the_caller() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let _ = take_forward_start_request_id(pane_id, &delivery_receiver);
    let client_label = runtime.format_client_label(client_id);
    runtime.note_forward_start_client_departed(client_id);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "{client_label} left before it answered. The forward stands if that terminal read the request, and `koshi forward list` shows it."
            ),
        })
    );
    assert!(runtime
        .waiting_forward_starts
        .waiting_forward_start_by_request_id
        .is_empty());
}

#[test]
fn a_caller_that_leaves_withdraws_its_forward_start() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let forward_start_request_id = take_forward_start_request_id(pane_id, &delivery_receiver);
    let viewer_request = ViewerRequest::ForwardStart {
        forward_start_request_id,
    };
    assert_eq!(
        runtime.list_client_waiting_viewer_requests(client_id),
        [viewer_request]
    );

    runtime.withdraw_viewer_requests_of_connection(1);
    assert!(delivery_receiver.try_recv().is_err());
    runtime.withdraw_viewer_requests_of_connection(0);

    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::ViewerRequestWithdrawn { viewer_request })
    );
    assert_eq!(runtime.list_client_waiting_viewer_requests(client_id), []);
    assert!(response_receiver.try_recv().is_err());
}

#[test]
fn a_session_restart_answers_every_waiting_start() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let _ = take_forward_start_request_id(pane_id, &delivery_receiver);
    let client_label = runtime.format_client_label(client_id);
    runtime.answer_forward_starts_at_session_ending(SessionEnding::Restarting);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "The session began to restart before {client_label} answered. The forward stands if that terminal read the request, and `koshi forward list` shows it."
            ),
        })
    );
    assert!(runtime
        .waiting_forward_starts
        .waiting_forward_start_by_request_id
        .is_empty());
}

#[test]
fn a_pane_no_terminal_typed_in_refuses_before_any_delivery() {
    let (mut runtime, _client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    runtime.last_typist_client_id_by_pane_id.remove(&pane_id);
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!(
                "No attached terminal typed in pane {pane_id}. A forward goes to the terminal that typed there."
            ),
        })
    );
    assert!(delivery_receiver.try_recv().is_err());
}

#[test]
fn a_last_typist_that_is_not_attached_refuses_before_any_delivery() {
    let (mut runtime, _client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let detached_client_id = ClientId::new();
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, detached_client_id);
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardRefused {
            message: format!("client {detached_client_id} is not attached to this session"),
        })
    );
    assert!(delivery_receiver.try_recv().is_err());
}

#[test]
fn an_answer_from_another_client_is_dropped() {
    let (mut runtime, client_id, pane_id, delivery_receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let response_receiver = request_forward_start(&mut runtime, pane_id);
    let forward_start_request_id = take_forward_start_request_id(pane_id, &delivery_receiver);
    runtime.answer_forward_start(
        ClientId::new(),
        forward_start_request_id,
        ForwardStartOutcome::Started {
            forward_id: 9,
            bound_listen_end: loopback_listen_end(5173),
        },
    );
    assert_eq!(response_receiver.try_recv(), Err(TryRecvError::Empty));
    runtime.answer_forward_start(
        client_id,
        forward_start_request_id,
        ForwardStartOutcome::Started {
            forward_id: 9,
            bound_listen_end: loopback_listen_end(5173),
        },
    );
    assert_eq!(
        response_receiver.try_recv(),
        Ok(IpcResult::ForwardStarted {
            forward_id: 9,
            bound_listen_end: loopback_listen_end(5173),
            receiving_client_label: runtime.format_client_label(client_id),
        })
    );
}

#[test]
fn a_missing_pane_gives_the_no_such_pane_refusal() {
    let (runtime, _client_id, _pane_id, _receiver) = build_runtime_with_remote_client(
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
    );
    let missing_pane_id = PaneId::new();
    assert_eq!(
        runtime.list_pane_listening_ports(missing_pane_id),
        IpcResult::ForwardRefused {
            message: format_no_such_pane_message(missing_pane_id),
        }
    );
}
