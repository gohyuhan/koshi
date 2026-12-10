//! Tests for the relay of program notifications to the receiving terminal:
//! the exact bytes queued for the exact client, the picker and consent
//! rules, and the per-pane rate windows.

use super::*;

use std::sync::Arc;

use koshi_core::geometry::Size;
use koshi_session::client::Client;
use koshi_terminal::engine::TimedProgramFact;
use koshi_terminal::state::ProgramFact;

use crate::runtime::bus::WriterHandoff;
use crate::runtime::command::download_offer::{RemoteAttachment, RemoteGrant};
use crate::runtime::command::tests::{
    attach_client_record, build_runtime_with_fake, create_session_with_attached_client,
    get_only_session_slot,
};
use crate::runtime::event::RuntimeEvent;

/// A terminal on another machine whose grant reaches the whole machine.
const WHOLE_MACHINE_REMOTE: ClientOrigin = ClientOrigin::Remote {
    has_whole_machine_grant: true,
};

/// A terminal on another machine whose token reaches one session.
const ONE_SESSION_REMOTE: ClientOrigin = ClientOrigin::Remote {
    has_whole_machine_grant: false,
};

/// One session, one pane, and the host-account terminal attached to it.
struct RelayFixture {
    server: Server,
    session_id: SessionId,
    pane_id: PaneId,
    host_client_id: ClientId,
    host_writer_handoff: Arc<WriterHandoff>,
    held_delivery_receivers: Vec<crate::runtime::delivery_queue::DeliveryReceiver>,
}

fn build_fixture() -> RelayFixture {
    let (mut server, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let host_client_id = create_session_with_attached_client(
        &mut server,
        SessionId::new(),
        Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let (session_id, _tab_id, pane_id) = get_only_session_slot(&server);
    let (host_delivery_receiver, host_writer_handoff) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    server.viewer_consent_by_client_id.insert(
        host_client_id,
        ViewerConsent {
            can_open_on_viewer: false,
            should_show_system_notifications: true,
        },
    );
    RelayFixture {
        server,
        session_id,
        pane_id,
        host_client_id,
        host_writer_handoff,
        held_delivery_receivers: vec![host_delivery_receiver],
    }
}

/// Attach a terminal of `client_origin` labelled `client_label` with
/// `viewer_consent`, subscribed and past its attach answer. A remote
/// terminal gets a test grant. Returns its id and its writer handoff.
fn attach_terminal(
    fixture: &mut RelayFixture,
    client_origin: ClientOrigin,
    client_label: &str,
    viewer_consent: ViewerConsent,
) -> (ClientId, Arc<WriterHandoff>) {
    let client_id = ClientId::new();
    let session = fixture
        .server
        .get_session_for_client_mut(fixture.host_client_id)
        .expect("the host client is in a session");
    let tab_id = session
        .clients
        .get_client_by_id(fixture.host_client_id)
        .expect("the host client is attached")
        .get_active_tab_id();
    let client = Client::from_attachment(
        client_id,
        session.session_id,
        SystemTime::UNIX_EPOCH,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        tab_id,
        client_origin,
        client_label.to_string(),
        1,
    );
    attach_client_record(session, client);
    if let ClientOrigin::Remote { .. } = client_origin {
        fixture.server.file_remote_attachment(
            client_id,
            RemoteAttachment {
                transfer_ticket: None,
                remote_grant: RemoteGrant {
                    grant_token_hash: "0".repeat(64),
                    grant_ends_at: None,
                },
            },
        );
    }
    fixture
        .server
        .viewer_consent_by_client_id
        .insert(client_id, viewer_consent);
    let (delivery_receiver, writer_handoff) = fixture.server.subscribe(client_id, 60, None);
    fixture.held_delivery_receivers.push(delivery_receiver);
    fixture.server.handle_attach_answer_received(client_id);
    (client_id, writer_handoff)
}

/// Relay one OSC 9 notification with body `body` at `read_instant`.
fn relay_osc9(fixture: &mut RelayFixture, body: &str, read_instant: Instant) {
    fixture.server.relay_program_notification(
        fixture.pane_id,
        &None,
        body,
        &None,
        NotificationSequence::Osc9,
        read_instant,
        SystemTime::UNIX_EPOCH,
    );
}

#[test]
fn an_osc9_notification_relays_its_body_as_osc9_bytes() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);

    relay_osc9(&mut fixture, "done", Instant::now());

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;done\x1b\\".to_vec()
    );
}

#[test]
fn an_osc777_notification_relays_title_and_body_as_osc777_bytes() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);

    fixture.server.relay_program_notification(
        fixture.pane_id,
        &Some("Build".to_string()),
        "done",
        &None,
        NotificationSequence::Osc777,
        Instant::now(),
        SystemTime::UNIX_EPOCH,
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]777;notify;Build;done\x1b\\".to_vec()
    );
}

#[test]
fn an_osc99_notification_with_title_and_body_relays_two_packets_with_the_program_id() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    let relay_id = format!(
        "koshi-{}-{}-1",
        fixture.session_id.get_uuid(),
        fixture.pane_id
    );

    fixture.server.relay_program_notification(
        fixture.pane_id,
        &Some("Hello".to_string()),
        "This is cool",
        &Some("1".to_string()),
        NotificationSequence::Osc99,
        Instant::now(),
        SystemTime::UNIX_EPOCH,
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        format!(
            "\x1b]99;i={relay_id}:d=0;Hello\x1b\\\x1b]99;i={relay_id}:p=body;This is cool\x1b\\"
        )
        .into_bytes()
    );
}

#[test]
fn an_osc99_title_only_notification_relays_one_packet() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    let relay_id = format!(
        "koshi-{}-{}-1",
        fixture.session_id.get_uuid(),
        fixture.pane_id
    );

    fixture.server.relay_program_notification(
        fixture.pane_id,
        &Some("Hello".to_string()),
        "",
        &Some("1".to_string()),
        NotificationSequence::Osc99,
        Instant::now(),
        SystemTime::UNIX_EPOCH,
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        format!("\x1b]99;i={relay_id};Hello\x1b\\").into_bytes()
    );
}

#[test]
fn an_osc99_body_only_notification_relays_one_body_packet() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    let relay_id = format!(
        "koshi-{}-{}-1",
        fixture.session_id.get_uuid(),
        fixture.pane_id
    );

    fixture.server.relay_program_notification(
        fixture.pane_id,
        &None,
        "This is cool",
        &Some("1".to_string()),
        NotificationSequence::Osc99,
        Instant::now(),
        SystemTime::UNIX_EPOCH,
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        format!("\x1b]99;i={relay_id}:p=body;This is cool\x1b\\").into_bytes()
    );
}

#[test]
fn an_osc99_notification_without_an_id_relays_with_the_read_time_id() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    let relay_id = format!(
        "koshi-{}-{}-u1234567800",
        fixture.session_id.get_uuid(),
        fixture.pane_id
    );
    let read_at = SystemTime::UNIX_EPOCH + Duration::from_nanos(1_234_567_800);

    fixture.server.relay_program_notification(
        fixture.pane_id,
        &Some("Hello".to_string()),
        "",
        &None,
        NotificationSequence::Osc99,
        Instant::now(),
        read_at,
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        format!("\x1b]99;i={relay_id};Hello\x1b\\").into_bytes()
    );
}

#[test]
fn a_withdrawal_relays_a_close_packet_for_the_program_id() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);

    fixture
        .server
        .relay_notification_withdrawal(fixture.pane_id, "1", Instant::now());

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        format!(
            "\x1b]99;i=koshi-{}-{}-1:p=close;\x1b\\",
            fixture.session_id.get_uuid(),
            fixture.pane_id
        )
        .into_bytes()
    );
}

#[test]
fn a_second_notification_inside_one_second_is_dropped_and_the_next_after_it_relays() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    let first_read_instant = Instant::now();

    relay_osc9(&mut fixture, "one", first_read_instant);
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;one\x1b\\".to_vec()
    );

    relay_osc9(
        &mut fixture,
        "two",
        first_read_instant + Duration::from_millis(999),
    );
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );

    relay_osc9(
        &mut fixture,
        "three",
        first_read_instant + Duration::from_millis(1000),
    );
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;three\x1b\\".to_vec()
    );

    // A withdrawal right after a relayed notification has its own window.
    fixture.server.relay_notification_withdrawal(
        fixture.pane_id,
        "1",
        first_read_instant + Duration::from_millis(1001),
    );
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        format!(
            "\x1b]99;i=koshi-{}-{}-1:p=close;\x1b\\",
            fixture.session_id.get_uuid(),
            fixture.pane_id
        )
        .into_bytes()
    );
}

#[test]
fn a_remote_terminal_without_action_consent_gets_nothing_until_it_allows_and_after_it_revokes() {
    let mut fixture = build_fixture();
    let (bob_client_id, bob_writer_handoff) = attach_terminal(
        &mut fixture,
        WHOLE_MACHINE_REMOTE,
        "bob (laptop)",
        ViewerConsent {
            can_open_on_viewer: false,
            should_show_system_notifications: true,
        },
    );
    fixture
        .server
        .record_pane_typist(bob_client_id, fixture.pane_id);
    let first_read_instant = Instant::now();

    relay_osc9(&mut fixture, "one", first_read_instant);
    assert_eq!(bob_writer_handoff.take_host_write_bytes(), Vec::<u8>::new());
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );

    fixture.server.set_viewer_consent(
        bob_client_id,
        ViewerConsent {
            can_open_on_viewer: true,
            should_show_system_notifications: true,
        },
    );
    relay_osc9(
        &mut fixture,
        "two",
        first_read_instant + Duration::from_secs(1),
    );
    assert_eq!(
        bob_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;two\x1b\\".to_vec()
    );

    let _ = fixture
        .server
        .handle_runtime_event(RuntimeEvent::SetViewerConsent {
            client_id: bob_client_id,
            viewer_consent: ViewerConsent {
                can_open_on_viewer: false,
                should_show_system_notifications: true,
            },
        });
    relay_osc9(
        &mut fixture,
        "three",
        first_read_instant + Duration::from_secs(2),
    );
    assert_eq!(bob_writer_handoff.take_host_write_bytes(), Vec::<u8>::new());
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );
}

#[test]
fn a_local_terminal_with_system_notifications_off_gets_nothing() {
    let mut fixture = build_fixture();
    fixture.server.set_viewer_consent(
        fixture.host_client_id,
        ViewerConsent {
            can_open_on_viewer: false,
            should_show_system_notifications: false,
        },
    );
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);

    relay_osc9(&mut fixture, "one", Instant::now());

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );
}

#[test]
fn a_remote_terminal_with_actions_allowed_and_system_notifications_off_gets_nothing() {
    let mut fixture = build_fixture();
    let (bob_client_id, bob_writer_handoff) = attach_terminal(
        &mut fixture,
        WHOLE_MACHINE_REMOTE,
        "bob (laptop)",
        ViewerConsent {
            can_open_on_viewer: true,
            should_show_system_notifications: false,
        },
    );
    fixture
        .server
        .record_pane_typist(bob_client_id, fixture.pane_id);

    relay_osc9(&mut fixture, "one", Instant::now());

    assert_eq!(bob_writer_handoff.take_host_write_bytes(), Vec::<u8>::new());
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );
}

#[test]
fn the_last_typist_is_the_only_terminal_that_gets_the_notification() {
    let mut fixture = build_fixture();
    let (bob_client_id, bob_writer_handoff) = attach_terminal(
        &mut fixture,
        WHOLE_MACHINE_REMOTE,
        "bob (laptop)",
        ViewerConsent {
            can_open_on_viewer: true,
            should_show_system_notifications: true,
        },
    );
    let first_read_instant = Instant::now();

    fixture
        .server
        .record_pane_typist(bob_client_id, fixture.pane_id);
    relay_osc9(&mut fixture, "one", first_read_instant);
    assert_eq!(
        bob_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;one\x1b\\".to_vec()
    );
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );

    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    relay_osc9(
        &mut fixture,
        "two",
        first_read_instant + Duration::from_secs(1),
    );
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;two\x1b\\".to_vec()
    );
    assert_eq!(bob_writer_handoff.take_host_write_bytes(), Vec::<u8>::new());
}

#[test]
fn a_one_session_token_last_typist_gets_nothing_to_anyone() {
    let mut fixture = build_fixture();
    let (bob_client_id, bob_writer_handoff) = attach_terminal(
        &mut fixture,
        ONE_SESSION_REMOTE,
        "bob (tablet)",
        ViewerConsent {
            can_open_on_viewer: true,
            should_show_system_notifications: true,
        },
    );
    fixture
        .server
        .record_pane_typist(bob_client_id, fixture.pane_id);

    relay_osc9(&mut fixture, "one", Instant::now());

    assert_eq!(bob_writer_handoff.take_host_write_bytes(), Vec::<u8>::new());
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );
}

#[test]
fn with_no_last_typist_the_only_capable_terminal_gets_it_and_two_capable_get_nothing() {
    let mut fixture = build_fixture();
    let (_bob_client_id, bob_writer_handoff) = attach_terminal(
        &mut fixture,
        WHOLE_MACHINE_REMOTE,
        "bob (laptop)",
        ViewerConsent {
            can_open_on_viewer: true,
            should_show_system_notifications: true,
        },
    );

    // Host account and bob can both take it, and nobody typed last.
    relay_osc9(&mut fixture, "one", Instant::now());
    assert_eq!(bob_writer_handoff.take_host_write_bytes(), Vec::<u8>::new());
    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        Vec::<u8>::new()
    );

    let mut solo_fixture = build_fixture();
    relay_osc9(&mut solo_fixture, "one", Instant::now());
    assert_eq!(
        solo_fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]9;one\x1b\\".to_vec()
    );
}

#[test]
fn a_program_fact_notification_relays_through_apply_program_facts() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);
    let read_instant = Instant::now();

    fixture.server.apply_program_facts(
        fixture.pane_id,
        vec![TimedProgramFact {
            program_fact: ProgramFact::Notify {
                title: Some("Build".to_string()),
                body: "done".to_string(),
                notification_id: None,
                notification_sequence: NotificationSequence::Osc777,
            },
            read_instant,
        }],
        SystemTime::UNIX_EPOCH,
        read_instant,
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]777;notify;Build;done\x1b\\".to_vec()
    );
}

#[test]
fn a_title_ended_by_a_bel_from_raw_output_never_reaches_the_relayed_bytes() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);

    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"\x1b]777;notify;Build\x07done\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]777;notify;Build;\x1b\\".to_vec()
    );
}

#[test]
fn a_title_holding_a_control_character_from_raw_output_is_sanitized_before_relay() {
    let mut fixture = build_fixture();
    fixture
        .server
        .record_pane_typist(fixture.host_client_id, fixture.pane_id);

    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"\x1b]777;notify;Bui\x02ld;done\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture.host_writer_handoff.take_host_write_bytes(),
        b"\x1b]777;notify;Build;done\x1b\\".to_vec()
    );
}
