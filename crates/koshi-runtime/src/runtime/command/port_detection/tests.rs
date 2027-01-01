//! Tests of pane listening-port detection: the eligibility table, the
//! scan due time, changed-set delivery to eligible subscribers alone,
//! the desynced snapshot's set, and the sends eligibility changes
//! make.

use super::*;

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::client::ClientOrigin;
use koshi_core::geometry::Size;
use koshi_ipc::protocol::ViewerConsent;
use koshi_renderer::snapshot::Delivery;

use crate::runtime::command::tests::{
    build_runtime_with_fake, create_session_with_attached_client,
};

/// One runtime with one session and one pane, and the pane id.
fn build_runtime_with_session() -> (
    Server,
    koshi_core::ids::SessionId,
    PaneId,
    koshi_core::ids::TabId,
) {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = koshi_core::ids::SessionId::new();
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
    (runtime, session_id, pane_id, tab_id)
}

/// Attach one client of `origin` with consent (`can_server_act`,
/// `should_auto_forward_ports`) and subscribe it. Returns the client
/// id and its delivery queue.
fn attach_client(
    runtime: &mut Server,
    session_id: koshi_core::ids::SessionId,
    tab_id: koshi_core::ids::TabId,
    origin: ClientOrigin,
    can_server_act: bool,
    should_auto_forward_ports: bool,
) -> (ClientId, crate::runtime::delivery_queue::DeliveryReceiver) {
    attach_client_with_attach_answer_hold(
        runtime,
        session_id,
        tab_id,
        origin,
        can_server_act,
        should_auto_forward_ports,
        true,
    )
}

/// Attach one client like `attach_client`, releasing its attach-answer
/// hold only when `should_release_attach_answer` stands.
fn attach_client_with_attach_answer_hold(
    runtime: &mut Server,
    session_id: koshi_core::ids::SessionId,
    tab_id: koshi_core::ids::TabId,
    origin: ClientOrigin,
    can_server_act: bool,
    should_auto_forward_ports: bool,
    should_release_attach_answer: bool,
) -> (ClientId, crate::runtime::delivery_queue::DeliveryReceiver) {
    let viewport_size = Size {
        column_count: 80,
        row_count: 24,
    };
    let client_id = ClientId::new();
    let _attach_events = runtime.handle_client_attach(
        session_id,
        client_id,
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
        client_id,
        ViewerConsent {
            can_server_act_on_viewer: can_server_act,
            should_auto_forward_ports,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    if should_release_attach_answer {
        runtime.handle_attach_answer_received(client_id);
    }
    (client_id, delivery_receiver)
}

/// One pane listening port on `pane_id`: port 5173, connect host
/// `127.0.0.1`, program `vite`.
fn build_pane_listening_port(pane_id: PaneId) -> PaneListeningPort {
    PaneListeningPort {
        pane_id,
        port: 5173,
        connect_host: "127.0.0.1".to_string(),
        program_name: "vite".to_string(),
    }
}

/// A scan that found `pane_listening_ports` and looked for no hinted port.
fn build_scan_result(pane_listening_ports: Vec<PaneListeningPort>) -> PaneListeningPortScanResult {
    PaneListeningPortScanResult {
        pane_listening_ports,
        ..PaneListeningPortScanResult::default()
    }
}

/// Drain every delivery on `delivery_receiver`.
fn drain_deliveries(delivery_receiver: &crate::runtime::delivery_queue::DeliveryReceiver) {
    while delivery_receiver.try_recv().is_ok() {}
}

#[test]
fn eligibility_holds_only_for_a_whole_machine_remote_client_with_both_consents() {
    let (mut runtime, session_id, _pane_id, tab_id) = build_runtime_with_session();
    let cases: [(ClientOrigin, bool, bool, bool); 12] = [
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            },
            true,
            true,
            true,
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            },
            true,
            false,
            false,
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            },
            false,
            true,
            false,
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            },
            false,
            false,
            false,
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            true,
            true,
            false,
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            true,
            false,
            false,
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            false,
            true,
            false,
        ),
        (
            ClientOrigin::Local { is_same_user: true },
            true,
            true,
            false,
        ),
        (
            ClientOrigin::Local { is_same_user: true },
            false,
            false,
            false,
        ),
        (
            ClientOrigin::Local {
                is_same_user: false,
            },
            true,
            true,
            false,
        ),
        (
            ClientOrigin::Local {
                is_same_user: false,
            },
            true,
            false,
            false,
        ),
        (
            ClientOrigin::Local {
                is_same_user: false,
            },
            false,
            true,
            false,
        ),
    ];
    for (origin, can_server_act, should_auto_forward, is_eligible) in cases {
        let (client_id, _delivery_receiver) = attach_client(
            &mut runtime,
            session_id,
            tab_id,
            origin,
            can_server_act,
            should_auto_forward,
        );
        assert_eq!(
            runtime.is_client_eligible_for_port_detection(client_id),
            is_eligible,
            "origin {origin:?} consent ({can_server_act}, {should_auto_forward})"
        );
    }
}

#[test]
fn no_scan_is_due_without_an_eligible_client() {
    let (mut runtime, session_id, _pane_id, tab_id) = build_runtime_with_session();
    let (scan_sender, scan_receiver) = mpsc::channel();
    runtime.port_scan_sender = Some(scan_sender);
    let (_client_id, _delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        false,
    );
    runtime.run_due_port_detection_scan(Instant::now());
    assert_eq!(runtime.find_next_port_scan_deadline(), None);
    assert!(scan_receiver.try_recv().is_err(), "no scan was ordered");
}

#[test]
fn an_eligible_client_makes_a_scan_due_and_the_scan_runs_once_per_second() {
    let (mut runtime, session_id, _pane_id, tab_id) = build_runtime_with_session();
    let (scan_sender, scan_receiver) = mpsc::channel();
    runtime.port_scan_sender = Some(scan_sender);
    let (client_id, _delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    runtime.note_client_port_detection_eligibility_change(client_id, false);
    let first_due_at = Instant::now();
    runtime.run_due_port_detection_scan(first_due_at);
    let _first_request = scan_receiver
        .try_recv()
        .expect("the first scan was ordered");
    assert_eq!(runtime.find_next_port_scan_deadline(), None);
    assert_eq!(
        runtime.next_port_scan_deadline,
        Some(first_due_at + Duration::from_secs(1))
    );
    runtime.run_due_port_detection_scan(first_due_at);
    assert!(
        scan_receiver.try_recv().is_err(),
        "the scan in flight is not reordered"
    );
    runtime.handle_port_scan_finished(Ok(build_scan_result(Vec::new())));
    runtime.run_due_port_detection_scan(first_due_at + Duration::from_millis(500));
    assert!(
        scan_receiver.try_recv().is_err(),
        "the next scan is not due yet"
    );
    runtime.run_due_port_detection_scan(first_due_at + Duration::from_secs(2));
    let _second_request = scan_receiver
        .try_recv()
        .expect("the second scan was ordered at its due time");
}

#[test]
fn a_changed_set_goes_only_to_eligible_subscribers() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (_eligible_id, eligible_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    let (_ineligible_id, ineligible_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        false,
    );
    drain_deliveries(&eligible_receiver);
    drain_deliveries(&ineligible_receiver);
    let pane_listening_ports = vec![build_pane_listening_port(pane_id)];
    runtime.handle_port_scan_finished(Ok(build_scan_result(pane_listening_ports.clone())));
    assert_eq!(
        eligible_receiver.try_recv(),
        Ok(Delivery::PaneListeningPortsChanged(
            pane_listening_ports.clone()
        ))
    );
    assert!(
        ineligible_receiver.try_recv().is_err(),
        "the ineligible client holds nothing"
    );
    assert_eq!(runtime.pane_listening_ports, Some(pane_listening_ports));
}

#[test]
fn an_unchanged_scan_sends_nothing() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (_client_id, delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    drain_deliveries(&delivery_receiver);
    runtime.handle_port_scan_finished(Ok(build_scan_result(vec![build_pane_listening_port(
        pane_id,
    )])));
    assert!(
        delivery_receiver.try_recv().is_ok(),
        "the changed set arrives"
    );
    runtime.handle_port_scan_finished(Ok(build_scan_result(vec![build_pane_listening_port(
        pane_id,
    )])));
    assert!(
        delivery_receiver.try_recv().is_err(),
        "the unchanged set sends nothing"
    );
}

#[test]
fn a_desynced_eligible_subscriber_snapshot_carries_the_set() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (client_id, delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    let pane_listening_ports = vec![build_pane_listening_port(pane_id)];
    runtime.pane_listening_ports = Some(pane_listening_ports.clone());
    let subscriber_id = runtime
        .find_subscriber_id_by_client_id(client_id)
        .expect("the client is subscribed");
    // Fill the subscriber queue past its capacity so it desyncs.
    for _ in 0..1100 {
        runtime
            .event_bus
            .send_pane_listening_ports(subscriber_id, pane_listening_ports.clone());
    }
    drain_deliveries(&delivery_receiver);
    runtime.resync_lagged(Instant::now());
    let mut found_pane_listening_ports = None;
    while let Ok(delivery) = delivery_receiver.try_recv() {
        if let Delivery::Snapshot {
            pane_listening_ports,
            ..
        } = delivery
        {
            found_pane_listening_ports = pane_listening_ports;
        }
    }
    assert_eq!(found_pane_listening_ports, Some(pane_listening_ports));
}

#[test]
fn a_client_turning_eligible_gets_the_current_set() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (client_id, delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        false,
    );
    let pane_listening_ports = vec![build_pane_listening_port(pane_id)];
    runtime.pane_listening_ports = Some(pane_listening_ports.clone());
    drain_deliveries(&delivery_receiver);
    runtime.set_viewer_consent(
        client_id,
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: true,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::PaneListeningPortsChanged(pane_listening_ports))
    );
}

#[test]
fn a_client_leaving_sends_the_remaining_eligible_clients_nothing() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (leaving_client_id, _leaving_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    let (_remaining_client_id, remaining_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    let pane_listening_ports = vec![build_pane_listening_port(pane_id)];
    runtime.pane_listening_ports = Some(pane_listening_ports.clone());
    drain_deliveries(&remaining_receiver);
    runtime.handle_client_detach(leaving_client_id);
    assert!(
        !remaining_receiver
            .try_iter()
            .any(|delivery| matches!(delivery, Delivery::PaneListeningPortsChanged(_))),
        "the remaining client already holds the set"
    );
    assert_eq!(runtime.pane_listening_ports, Some(pane_listening_ports));
}

#[test]
fn a_second_scan_without_a_load_still_maps_the_resolved_owner() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the listener");
    let bound_port = listener.local_addr().expect("the listener address").port();
    let (inbox_sender, inbox_receiver) = mpsc::channel();
    let scan_sender = spawn_listening_port_scan_thread(inbox_sender);
    let pane_id = PaneId::new();
    let scan_request = PaneListeningPortScanRequest {
        pane_roots: vec![(pane_id, std::process::id())],
        hinted_ports: BTreeSet::new(),
    };
    let read_finished_scan = |inbox_receiver: &mpsc::Receiver<RuntimeEvent>| {
        let finished = inbox_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the scan finishes");
        let RuntimeEvent::ListeningPortScanFinished { scan_result } = finished else {
            panic!("the scan thread posts a finished scan");
        };
        scan_result
            .expect("the scan reads its table")
            .pane_listening_ports
    };
    scan_sender
        .send(scan_request.clone())
        .expect("order the first scan");
    let first_set = read_finished_scan(&inbox_receiver);
    let bound_entries: Vec<&PaneListeningPort> = first_set
        .iter()
        .filter(|pane_listening_port| pane_listening_port.port == bound_port)
        .collect();
    assert_eq!(bound_entries.len(), 1);
    assert_eq!(bound_entries[0].pane_id, pane_id);
    assert_eq!(bound_entries[0].connect_host, "127.0.0.1");
    scan_sender
        .send(scan_request)
        .expect("order the second scan");
    let second_set = read_finished_scan(&inbox_receiver);
    let second_bound_entries: Vec<&PaneListeningPort> = second_set
        .iter()
        .filter(|pane_listening_port| pane_listening_port.port == bound_port)
        .collect();
    assert_eq!(
        second_bound_entries, bound_entries,
        "an idle scan still maps the resolved owner instead of posting an empty set"
    );
}

#[test]
fn a_pass_with_no_scan_deadline_orders_no_scan() {
    let (mut runtime, session_id, _pane_id, tab_id) = build_runtime_with_session();
    let (scan_sender, scan_receiver) = mpsc::channel();
    runtime.port_scan_sender = Some(scan_sender);
    let (_client_id, _delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    assert_eq!(runtime.find_next_port_scan_deadline(), None);
    runtime.run_due_port_detection_scan(Instant::now());
    assert_eq!(runtime.find_next_port_scan_deadline(), None);
    assert!(
        scan_receiver.try_recv().is_err(),
        "no scan was ordered without a due time"
    );
}

#[test]
fn awaiting_states_are_not_eligible_and_the_attach_answer_release_makes_eligible() {
    let (mut runtime, session_id, _pane_id, tab_id) = build_runtime_with_session();
    let (held_client_id, _held_receiver) = attach_client_with_attach_answer_hold(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
        false,
    );
    assert!(
        !runtime.is_client_eligible_for_port_detection(held_client_id),
        "a client awaiting its attach answer is not eligible"
    );
    let is_port_detection_eligible_before_change =
        runtime.is_client_eligible_for_port_detection(held_client_id);
    runtime.handle_attach_answer_received(held_client_id);
    runtime.note_client_port_detection_eligibility_change(
        held_client_id,
        is_port_detection_eligible_before_change,
    );
    assert!(
        runtime.is_client_eligible_for_port_detection(held_client_id),
        "the released client is eligible"
    );
    runtime.client_ids_awaiting_reconnect.insert(held_client_id);
    assert!(
        !runtime.is_client_eligible_for_port_detection(held_client_id),
        "a client waiting to reconnect is not eligible"
    );
}

#[test]
fn the_last_eligible_client_leaving_clears_the_set_and_stops_the_scan() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (client_id, _delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    runtime.pane_listening_ports = Some(vec![build_pane_listening_port(pane_id)]);
    runtime.next_port_scan_deadline = Some(Instant::now() + Duration::from_secs(1));
    runtime.handle_client_detach(client_id);
    assert_eq!(runtime.pane_listening_ports, None);
    assert_eq!(runtime.find_next_port_scan_deadline(), None);
}

/// A scan whose system table did not read keeps the set the session
/// holds and sends nothing: `Err` after a set of one port leaves that
/// set in place, and no delivery reaches the eligible subscriber.
#[test]
fn a_failed_scan_keeps_the_last_set_and_sends_nothing() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (_client_id, delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    drain_deliveries(&delivery_receiver);
    let held_set = vec![build_pane_listening_port(pane_id)];
    runtime.handle_port_scan_finished(Ok(build_scan_result(held_set.clone())));
    drain_deliveries(&delivery_receiver);
    runtime.handle_port_scan_finished(Err(
        koshi_host::socket_table::ListeningPortScanError::ProcessTableReadFailed,
    ));
    assert_eq!(runtime.pane_listening_ports, Some(held_set));
    assert!(
        delivery_receiver.try_recv().is_err(),
        "a failed scan sends nothing"
    );
}

#[test]
fn a_running_scan_holds_no_due_time_and_its_finish_sets_the_next_one() {
    let (mut runtime, session_id, _pane_id, tab_id) = build_runtime_with_session();
    let (scan_sender, scan_receiver) = mpsc::channel();
    runtime.port_scan_sender = Some(scan_sender);
    let (_client_id, _delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    let due_time = Instant::now();
    runtime.next_port_scan_deadline = Some(due_time);
    runtime.run_due_port_detection_scan(due_time);
    assert!(scan_receiver.try_recv().is_ok(), "the due scan was ordered");
    assert_eq!(runtime.find_next_port_scan_deadline(), None);
    runtime.handle_port_scan_finished(Ok(build_scan_result(Vec::new())));
    let next_due_time = runtime
        .find_next_port_scan_deadline()
        .expect("the finished scan sets the next due time");
    assert!(next_due_time > due_time);
}

/// A scan that looked for `hinted_ports` and found each of `answered_ports`
/// listening on `127.0.0.1`.
fn build_hinted_scan_result(
    hinted_ports: &[u16],
    answered_ports: &[u16],
) -> PaneListeningPortScanResult {
    PaneListeningPortScanResult {
        pane_listening_ports: Vec::new(),
        hinted_ports: hinted_ports.iter().copied().collect(),
        hinted_address_by_port: answered_ports
            .iter()
            .map(|&port| (port, IpAddr::from([127, 0, 0, 1])))
            .collect(),
    }
}

/// Attach one whole-machine remote client that allows automatic forwards, and
/// note its eligibility as the attach does. Returns the client id and its
/// delivery queue.
fn attach_eligible_client(
    runtime: &mut Server,
    session_id: koshi_core::ids::SessionId,
    tab_id: koshi_core::ids::TabId,
) -> (ClientId, crate::runtime::delivery_queue::DeliveryReceiver) {
    let (client_id, delivery_receiver) = attach_client(
        runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    runtime.note_client_port_detection_eligibility_change(client_id, false);
    (client_id, delivery_receiver)
}

#[test]
fn a_session_that_no_eligible_client_reads_reads_no_printed_port() {
    let (mut runtime, _session_id, pane_id, _tab_id) = build_runtime_with_session();

    runtime.handle_pty_output(
        pane_id,
        b"http://localhost:8080/ ready\r\n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(runtime.port_hints.list_ports(), BTreeSet::new());
    assert_eq!(runtime.next_port_scan_deadline, None);
}

#[test]
fn the_first_eligible_client_looks_only_for_ports_printed_after_it_attached() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    runtime.handle_pty_output(
        pane_id,
        b"Local: http://localhost:5173/\r\n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let attach_time = Instant::now();

    let (_client_id, _delivery_receiver) = attach_eligible_client(&mut runtime, session_id, tab_id);
    runtime.handle_pty_output(
        pane_id,
        b"localhost:3000  1\r\n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(runtime.port_hints.list_ports(), BTreeSet::from([3000]));
    assert_eq!(runtime.port_hints.find_pane_id(3000), Some(pane_id));
    let next_port_scan_deadline = runtime.next_port_scan_deadline.expect("a scan is due");
    assert!(attach_time <= next_port_scan_deadline && next_port_scan_deadline <= Instant::now());
}

#[test]
fn the_last_eligible_client_leaving_stops_the_reading_of_printed_ports() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (client_id, _delivery_receiver) = attach_eligible_client(&mut runtime, session_id, tab_id);
    runtime.handle_pty_output(
        pane_id,
        b"localhost:8080\r\n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    assert_eq!(runtime.port_hints.list_ports(), BTreeSet::from([8080]));

    runtime.set_viewer_consent(
        client_id,
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    runtime.handle_pty_output(
        pane_id,
        b"localhost:9000\r\n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(runtime.port_hints.list_ports(), BTreeSet::new());
    assert_eq!(runtime.next_port_scan_deadline, None);
}

#[test]
fn a_printed_port_that_this_user_listens_on_joins_the_set_with_its_pane() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (_client_id, _delivery_receiver) = attach_eligible_client(&mut runtime, session_id, tab_id);
    runtime.handle_pty_output(
        pane_id,
        b"http://localhost:8080/ and 127.0.0.1:9000 ready\r\n",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    assert_eq!(
        runtime.port_hints.list_ports(),
        BTreeSet::from([8080, 9000])
    );

    runtime.handle_port_scan_finished(Ok(build_hinted_scan_result(&[8080, 9000], &[8080])));

    assert_eq!(
        runtime.pane_listening_ports,
        Some(vec![PaneListeningPort {
            pane_id,
            port: 8080,
            connect_host: "127.0.0.1".to_string(),
            program_name: String::new(),
        }])
    );
}

#[test]
fn a_port_of_a_pane_process_stands_over_the_same_printed_port() {
    let (mut runtime, session_id, pane_id, tab_id) = build_runtime_with_session();
    let (_client_id, _delivery_receiver) = attach_client(
        &mut runtime,
        session_id,
        tab_id,
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        },
        true,
        true,
    );
    runtime
        .port_hints
        .read_pane_output(pane_id, b"localhost:5173\n");
    let mut scan_result = build_hinted_scan_result(&[5173], &[5173]);
    scan_result.pane_listening_ports = vec![build_pane_listening_port(pane_id)];

    runtime.handle_port_scan_finished(Ok(scan_result));

    assert_eq!(
        runtime.pane_listening_ports,
        Some(vec![build_pane_listening_port(pane_id)])
    );
}

#[test]
fn closing_the_pane_forgets_the_ports_it_printed() {
    let (mut runtime, session_id, pane_id, _tab_id) = build_runtime_with_session();
    runtime
        .port_hints
        .read_pane_output(pane_id, b"localhost:8080\n");

    runtime.release_pane_bookkeeping(session_id, pane_id);

    assert_eq!(runtime.port_hints.list_ports(), BTreeSet::new());
}
