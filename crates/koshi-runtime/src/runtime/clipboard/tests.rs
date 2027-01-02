//! Clipboard tests: paste byte translation, and the runtime copy paths: koshi's
//! own copy for one client, a pane's `OSC 52` copy for the pane's operator or
//! one attached client, and a stand-in clipboard tool's copy routed only to a
//! recipient on another machine. Each path is also run against a client whose
//! waiting host writes replace or refuse the copy.

use std::sync::{mpsc, Arc};
use std::time::{Instant, SystemTime};

use crate::runtime::bus::tests::{
    build_copy_event, build_person_copy_event, build_test_copy, build_test_copy_events_of_two_runs,
};
use crate::runtime::bus::MAX_WAITING_HOST_WRITE_BYTE_COUNT;
use crate::runtime::command::tests::create_session_with_attached_client;
use crate::runtime::pty_inbox::InboxSink;
use koshi_config::layer::{PartialKoshiConfig, PartialPaneClipboardWriteConfig};
use koshi_config::types::PaneClipboardWriteConfig;
use koshi_core::client::ClientOrigin;
use koshi_core::geometry::Size;
use koshi_core::ids::SessionId;
use koshi_ipc::protocol::ViewerConsent;
use koshi_pty::backend::state::PtyBackend;
use koshi_test_support::fake_pty::FakePtyBackend;

use super::*;
use crate::runtime::delivery_queue::DeliveryReceiver;
use koshi_core::clipboard::ClipboardTargets;

/// A bare runtime over a fake backend.
fn build_test_runtime() -> Server {
    let (runtime_event_sender, runtime_event_receiver) = mpsc::channel();
    let pty_backend: Arc<dyn PtyBackend> = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender),
    )));
    Server::from_runtime_parts(pty_backend, runtime_event_receiver, Arc::default())
}

#[test]
fn build_paste_bytes_writes_every_line_break_as_one_return() {
    // Clipboard text from Windows or a browser carries `\r\n`; a paste must
    // send ONE Enter per line break, never two.
    assert_eq!(build_paste_bytes("a\r\nb", false), b"a\rb");
    assert_eq!(build_paste_bytes("a\nb", false), b"a\rb");
    assert_eq!(build_paste_bytes("a\rb", false), b"a\rb");
}

#[test]
fn build_paste_bytes_folds_every_line_break_spelling_in_one_string_to_returns() {
    assert_eq!(build_paste_bytes("a\r\nb\nc\rd", false), b"a\rb\rc\rd");
}

#[test]
fn a_line_feed_followed_by_a_return_is_two_line_breaks() {
    assert_eq!(build_paste_bytes("a\n\rb", false), b"a\r\rb");
}

#[test]
fn text_that_is_only_line_breaks_pastes_only_returns() {
    assert_eq!(build_paste_bytes("\r\n\n\r", false), b"\r\r\r");
}

#[test]
fn a_line_break_at_either_end_stays_at_that_end() {
    assert_eq!(build_paste_bytes("\nls -l\n", false), b"\rls -l\r");
}

#[test]
fn non_ascii_text_pastes_its_utf8_bytes() {
    assert_eq!(build_paste_bytes("héllo 世", false), "héllo 世".as_bytes());
}

#[test]
fn empty_paste_is_empty_bytes_when_unbracketed() {
    assert_eq!(build_paste_bytes("", false), b"");
}

#[test]
fn a_bracketed_paste_wraps_the_payload_in_the_paste_markers() {
    assert_eq!(build_paste_bytes("ab", true), b"\x1b[200~ab\x1b[201~");
}

#[test]
fn a_bracketed_paste_still_folds_line_breaks_to_returns_inside_the_markers() {
    assert_eq!(build_paste_bytes("a\r\nb", true), b"\x1b[200~a\rb\x1b[201~");
}

#[test]
fn an_empty_bracketed_paste_is_just_the_two_markers() {
    assert_eq!(build_paste_bytes("", true), b"\x1b[200~\x1b[201~");
}

#[test]
fn copying_queues_one_copy_of_the_pane_for_the_client() {
    let mut server = build_test_runtime();
    let pane_id = PaneId::new();
    let client_id = ClientId::new();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);

    server.copy_to_clipboard(client_id, pane_id, "hello".to_owned(), 0);

    assert_eq!(
        server.take_host_writes(client_id, &delivery_receiver),
        Some(vec![build_person_copy_event(pane_id, b"hello", 0)])
    );
    // The queue is drained by the take, so a second take finds nothing.
    assert_eq!(server.take_host_writes(client_id, &delivery_receiver), None);
}

#[test]
fn a_second_copy_to_one_client_replaces_the_first_while_it_waits() {
    let mut server = build_test_runtime();
    let pane_id = PaneId::new();
    let client_id = ClientId::new();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);

    server.copy_to_clipboard(client_id, pane_id, "one".to_owned(), 0);
    server.copy_to_clipboard(client_id, pane_id, "two".to_owned(), 0);

    assert_eq!(
        server.take_host_writes(client_id, &delivery_receiver),
        Some(vec![build_person_copy_event(pane_id, b"two", 0)])
    );
}

#[test]
fn a_copy_that_the_waiting_host_writes_refuse_is_skipped_and_they_stay_whole() {
    let mut server = build_test_runtime();
    let pane_id = PaneId::new();
    let client_id = ClientId::new();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let waiting_copied_bytes = vec![b'a'; MAX_WAITING_HOST_WRITE_BYTE_COUNT];
    assert!(server.queue_host_write(client_id, build_test_copy("p", &waiting_copied_bytes)));

    server.copy_to_clipboard(client_id, pane_id, "hello".to_owned(), 0);

    assert_eq!(
        server.take_host_writes(client_id, &delivery_receiver),
        Some(build_test_copy_events_of_two_runs(
            "p",
            &waiting_copied_bytes
        ))
    );
}

#[test]
fn copying_an_empty_selection_queues_an_empty_copy() {
    let mut server = build_test_runtime();
    let pane_id = PaneId::new();
    let client_id = ClientId::new();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);

    server.copy_to_clipboard(client_id, pane_id, "".to_owned(), 0);

    assert_eq!(
        server.take_host_writes(client_id, &delivery_receiver),
        Some(vec![build_person_copy_event(pane_id, b"", 0)])
    );
}

#[test]
fn each_client_takes_only_the_copy_made_for_it() {
    let mut server = build_test_runtime();
    let pane_id = PaneId::new();
    let client_with_first_copy = ClientId::new();
    let client_with_second_copy = ClientId::new();
    let (first_receiver, _) = server.subscribe(client_with_first_copy, 60, None);
    server.handle_attach_answer_received(client_with_first_copy);
    let (second_receiver, _) = server.subscribe(client_with_second_copy, 60, None);
    server.handle_attach_answer_received(client_with_second_copy);

    server.copy_to_clipboard(client_with_first_copy, pane_id, "one".to_owned(), 0);
    server.copy_to_clipboard(client_with_second_copy, pane_id, "two".to_owned(), 0);

    assert_eq!(
        server.take_host_writes(client_with_first_copy, &first_receiver),
        Some(vec![build_person_copy_event(pane_id, b"one", 0)])
    );
    assert_eq!(
        server.take_host_writes(client_with_second_copy, &second_receiver),
        Some(vec![build_person_copy_event(pane_id, b"two", 0)])
    );
}

/// One session whose one pane both clients focus: the client on this machine
/// that the bootstrap made, and a client on another machine. Each client has
/// a subscription.
struct ClipboardRoutingFixture {
    /// The server, with `pane-clipboard-writes` as the fixture was built with.
    server: Server,
    /// The session's one pane.
    pane_id: PaneId,
    /// The client on this machine.
    local_client_id: ClientId,
    /// The client on another machine.
    remote_client_id: ClientId,
    /// The subscription of the client on this machine.
    local_receiver: DeliveryReceiver,
    /// The subscription of a client on another machine.
    remote_receiver: DeliveryReceiver,
}

/// [`ClipboardRoutingFixture`] over a server whose `pane-clipboard-writes`
/// is `pane_clipboard_writes` from before the session starts.
fn build_clipboard_routing_fixture(
    pane_clipboard_writes: PaneClipboardWriteConfig,
) -> ClipboardRoutingFixture {
    let viewport_size = Size {
        column_count: 80,
        row_count: 24,
    };
    let mut server = build_test_runtime();
    server.config.pane_clipboard_writes = pane_clipboard_writes;
    let session_id = SessionId::new();
    let local_client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        viewport_size,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap");
    let pane_id = *server.live_pane_ids.iter().next().expect("one pane");
    let active_tab_id = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(local_client_id)
        .expect("the bootstrapped client")
        .get_active_tab_id();
    let remote_client_id = ClientId::new();
    let _ = server.handle_client_attach(
        session_id,
        remote_client_id,
        viewport_size,
        None,
        false,
        active_tab_id,
        None,
        true,
        SystemTime::UNIX_EPOCH,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        None,
        None,
    );
    let (local_receiver, _) = server.subscribe(local_client_id, 60, None);
    server.handle_attach_answer_received(local_client_id);
    let (remote_receiver, _) = server.subscribe(remote_client_id, 60, None);
    server.handle_attach_answer_received(remote_client_id);
    ClipboardRoutingFixture {
        server,
        pane_id,
        local_client_id,
        remote_client_id,
        local_receiver,
        remote_receiver,
    }
}

/// Writes allowed, with copies of at most 8 bytes.
const ALLOWED_PANE_CLIPBOARD_WRITES: PaneClipboardWriteConfig = PaneClipboardWriteConfig {
    should_allow_writes: true,
    maximum_copy_byte_count: 8,
};

/// Writes disallowed, with a copy limit of 8 bytes.
const DISALLOWED_PANE_CLIPBOARD_WRITES: PaneClipboardWriteConfig = PaneClipboardWriteConfig {
    should_allow_writes: false,
    maximum_copy_byte_count: 8,
};

impl ClipboardRoutingFixture {
    /// Record the client on this machine as the operator of the fixture's pane.
    fn record_local_operator(&mut self) {
        self.server
            .record_pane_operator(self.local_client_id, self.pane_id);
    }

    /// Record the client on another machine as the operator of the fixture's pane.
    fn record_remote_operator(&mut self) {
        self.server
            .record_pane_operator(self.remote_client_id, self.pane_id);
    }

    /// Store that the terminal of the client on another machine takes the
    /// copies of programs in panes when `can_server_write_clipboard` is
    /// `true`, and refuses them when it is `false`.
    fn set_remote_clipboard_consent(&mut self, can_server_write_clipboard: bool) {
        self.server.viewer_consent_by_client_id.insert(
            self.remote_client_id,
            ViewerConsent {
                can_server_act_on_viewer: true,
                should_auto_forward_ports: true,
                can_server_write_clipboard,
                should_show_system_notifications: true,
            },
        );
    }

    /// Detach the client on this machine from the server.
    fn detach_local_client(&mut self) {
        let _ = self.server.handle_client_detach(self.local_client_id);
    }

    /// Detach the client on another machine from the server.
    fn detach_remote_client(&mut self) {
        let _ = self.server.handle_client_detach(self.remote_client_id);
    }
}

#[test]
fn a_pane_copy_reaches_only_the_operator_in_order() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();
    let clipboard_copies = vec![
        ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"p"),
            copied_bytes: b"one".to_vec(),
        },
        ClipboardCopy {
            clipboard_targets: ClipboardTargets::default(),
            copied_bytes: b"two".to_vec(),
        },
    ];

    fixture
        .server
        .copy_pane_clipboard_to_clients(fixture.pane_id, clipboard_copies);

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        Some(vec![
            build_copy_event(fixture.pane_id, "p", b"one"),
            build_copy_event(fixture.pane_id, "", b"two"),
        ])
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_pane_copy_for_a_pane_no_client_focuses_reaches_no_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);

    fixture.server.copy_pane_clipboard_to_clients(
        PaneId::new(),
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_pane_copy_to_an_operator_becomes_nothing_while_writes_are_off() {
    let mut fixture = build_clipboard_routing_fixture(DISALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    fixture.server.copy_pane_clipboard_to_clients(
        fixture.pane_id,
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_pane_copy_that_its_operators_waiting_host_writes_refuse_reaches_no_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    let waiting_copied_bytes = vec![b'a'; MAX_WAITING_HOST_WRITE_BYTE_COUNT];
    assert!(fixture.server.queue_host_write(
        fixture.remote_client_id,
        build_test_copy("p", &waiting_copied_bytes)
    ));

    fixture.server.copy_pane_clipboard_to_clients(
        fixture.pane_id,
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(build_test_copy_events_of_two_runs(
            "p",
            &waiting_copied_bytes
        ))
    );
}

#[test]
fn pane_output_with_an_osc_52_copy_reaches_only_the_operator_while_writes_are_allowed() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"a\x1b]52;c;aGk=\x07b",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"hi")])
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_pane_copy_with_no_operator_reaches_the_one_attached_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();

    fixture.server.copy_pane_clipboard_to_clients(
        fixture.pane_id,
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"one")])
    );
}

#[test]
fn a_pane_copy_with_no_operator_and_two_attached_clients_reaches_no_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);

    fixture.server.copy_pane_clipboard_to_clients(
        fixture.pane_id,
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

/// The `koshi.kdl` layer whose `pane-clipboard-writes` block sets
/// `allow-writes` to `should_allow_writes` and `max-copy-bytes` to 8.
fn build_pane_clipboard_writes_layer(should_allow_writes: bool) -> PartialKoshiConfig {
    PartialKoshiConfig {
        pane_clipboard_writes: Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: Some(should_allow_writes),
            maximum_copy_byte_count: Some(8),
        }),
        ..PartialKoshiConfig::default()
    }
}

#[test]
fn a_reload_that_allows_writes_makes_a_running_panes_osc_52_copy_reach_its_operator() {
    let mut fixture = build_clipboard_routing_fixture(DISALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    let _ = fixture
        .server
        .reload_app_config(build_pane_clipboard_writes_layer(true));
    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"a\x1b]52;c;aGk=\x07b",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"hi")])
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_reload_that_turns_writes_off_stops_a_running_panes_osc_52_copy() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    let _ = fixture
        .server
        .reload_app_config(build_pane_clipboard_writes_layer(false));
    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"a\x1b]52;c;aGk=\x07b",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_reload_that_lowers_the_copy_limit_drops_a_running_panes_copy_past_it() {
    let mut fixture = build_clipboard_routing_fixture(PaneClipboardWriteConfig {
        should_allow_writes: true,
        maximum_copy_byte_count: 64,
    });
    fixture.record_local_operator();

    let _ = fixture
        .server
        .reload_app_config(build_pane_clipboard_writes_layer(true));
    // `aGVsbG8gd29ybGQ=` is the 11 bytes `hello world`, past the 8-byte limit.
    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"\x1b]52;c;aGVsbG8gd29ybGQ=\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
}

#[test]
fn pane_output_with_an_osc_52_copy_reaches_no_client_while_writes_are_off() {
    let mut fixture = build_clipboard_routing_fixture(DISALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    fixture.server.handle_pty_output(
        fixture.pane_id,
        b"a\x1b]52;c;aGk=\x07b",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
}

#[test]
fn a_tool_copy_with_only_a_client_on_another_machine_attached_is_routed_to_it() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();

    let is_routed = fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true,
        )
        .expect("routed to the remote terminal");

    assert!(is_routed);
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"hello")])
    );
}

#[test]
fn a_tool_copy_with_an_operator_on_this_machine_is_not_routed_and_reaches_no_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    let is_routed = fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true,
        )
        .expect("the local terminal has a real clipboard tool");

    assert!(!is_routed);
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_tool_copy_with_an_operator_on_another_machine_is_routed_to_it_and_not_the_local_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();

    let is_routed = fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true,
        )
        .expect("routed to the remote terminal");

    assert!(is_routed);
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"hello")])
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
}

#[test]
fn a_tool_copy_for_a_pane_whose_operator_detached_is_not_routed() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    fixture.detach_remote_client();

    let is_routed = fixture.server.route_clipboard_tool_copy(
        fixture.pane_id,
        &ClipboardTargets::from_target_bytes(b"c"),
        b"hello".to_vec(),
        true,
    );

    assert!(matches!(
        is_routed,
        Err(ClipboardCopyRefusal::OperatorLeft { .. })
    ));
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
}

#[test]
fn a_tool_copy_with_no_operator_and_two_attached_clients_is_not_routed() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);

    let is_routed = fixture.server.route_clipboard_tool_copy(
        fixture.pane_id,
        &ClipboardTargets::from_target_bytes(b"c"),
        b"hello".to_vec(),
        true,
    );

    assert_eq!(
        is_routed,
        Err(ClipboardCopyRefusal::SeveralReceivingTerminals)
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_tool_copy_keeps_only_the_clipboard_targets_once_each() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();

    assert!(fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"pXcp"),
            b"hello".to_vec(),
            true
        )
        .expect("routed to the remote terminal"));

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "cp", b"hello")])
    );
}

#[test]
fn a_tool_copy_of_exactly_the_copy_limit_is_taken() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();

    assert!(fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"12345678".to_vec(),
            true
        )
        .expect("routed to the remote terminal"));

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"12345678")])
    );
}

#[test]
fn a_tool_copy_past_the_copy_limit_is_not_routed_and_reaches_no_client() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"123456789".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::CopyTooLarge {
            maximum_copy_byte_count: 8,
        })
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_tool_copy_while_writes_are_off_is_not_routed_and_reaches_no_client() {
    let mut fixture = build_clipboard_routing_fixture(DISALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::PaneClipboardWritesDisabled)
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_tool_copy_for_a_pane_no_client_focuses_is_not_routed() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            PaneId::new(),
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::PaneNotFound)
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_tool_copy_whose_operator_lost_its_receiver_is_not_routed() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    drop(fixture.remote_receiver);

    let expected_label = fixture.server.format_client_label(fixture.remote_client_id);
    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::ReceivingTerminalRefused {
            client_label: expected_label,
        })
    );
}

#[test]
fn a_tool_copy_whose_operator_has_no_subscriber_is_not_routed_and_does_not_reach_the_other() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    let session_id = *fixture
        .server
        .session_by_id
        .keys()
        .next()
        .expect("one session");
    let active_tab_id = fixture.server.session_by_id[&session_id]
        .clients
        .get_client_by_id(fixture.local_client_id)
        .expect("the client on this machine")
        .get_active_tab_id();
    let unsubscribed_operator_id = ClientId::new();
    let _ = fixture.server.handle_client_attach(
        session_id,
        unsubscribed_operator_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        false,
        active_tab_id,
        None,
        true,
        SystemTime::UNIX_EPOCH,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        None,
        None,
    );
    fixture
        .server
        .record_pane_operator(unsubscribed_operator_id, fixture.pane_id);

    assert!(matches!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::ReceivingTerminalRefused { .. })
    ));

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_tool_copy_that_the_operators_waiting_host_writes_refuse_is_not_routed_and_they_stay_whole() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    let waiting_copied_bytes = vec![b'a'; MAX_WAITING_HOST_WRITE_BYTE_COUNT];
    assert!(fixture.server.queue_host_write(
        fixture.remote_client_id,
        build_test_copy("p", &waiting_copied_bytes)
    ));

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::ReceivingTerminalRefused {
            client_label: fixture.server.format_client_label(fixture.remote_client_id),
        })
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(build_test_copy_events_of_two_runs(
            "p",
            &waiting_copied_bytes
        ))
    );
}

#[test]
fn a_tool_copy_replaces_the_waiting_copy_for_its_clipboard_targets_kept_once_each() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    let waiting_copied_bytes = vec![b'a'; MAX_WAITING_HOST_WRITE_BYTE_COUNT];
    assert!(fixture.server.queue_host_write(
        fixture.remote_client_id,
        build_test_copy("p", &waiting_copied_bytes)
    ));

    assert!(fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"pXp"),
            b"hello".to_vec(),
            true
        )
        .expect("routed to the remote terminal"));

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "p", b"hello")])
    );
}

#[test]
fn the_session_takes_a_tool_copy_up_to_the_copy_limit_while_writes_are_allowed() {
    let allowed_fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    assert!(allowed_fixture.server.can_take_clipboard_tool_copy(0));
    assert!(allowed_fixture.server.can_take_clipboard_tool_copy(8));
    assert!(!allowed_fixture.server.can_take_clipboard_tool_copy(9));

    let off_fixture = build_clipboard_routing_fixture(DISALLOWED_PANE_CLIPBOARD_WRITES);
    assert!(!off_fixture.server.can_take_clipboard_tool_copy(0));
}

#[test]
fn a_tool_copy_without_a_real_tool_is_routed_to_a_local_recipient() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    let is_routed = fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            false,
        )
        .expect("routed to the local terminal");

    assert!(is_routed);
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"hello")])
    );
}

#[test]
fn a_tool_copy_stores_the_text_it_routes_for_the_session() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();

    let is_routed = fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true,
        )
        .expect("routed to the remote terminal");

    assert!(is_routed);
    assert_eq!(
        fixture.server.find_kept_clipboard_text(fixture.pane_id),
        Some(String::from("hello"))
    );
}

#[test]
fn a_tool_copy_without_the_clipboard_target_keeps_no_text() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_local_operator();

    assert!(fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"p"),
            b"hello".to_vec(),
            false
        )
        .expect("routed to the local terminal"));
    assert_eq!(
        fixture.server.find_kept_clipboard_text(fixture.pane_id),
        None
    );

    assert!(fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b""),
            b"hello".to_vec(),
            false
        )
        .expect("routed to the local terminal"));
    assert_eq!(
        fixture.server.find_kept_clipboard_text(fixture.pane_id),
        None
    );
}

#[test]
fn a_tool_copy_is_routed_by_a_fresh_session_because_the_default_allows_writes() {
    let mut fixture = build_clipboard_routing_fixture(PaneClipboardWriteConfig::default());
    fixture.record_remote_operator();

    assert!(fixture
        .server
        .route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        )
        .expect("routed to the remote terminal"));

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"hello")])
    );
}

#[test]
fn a_tool_copy_a_session_refuses_keeps_its_text_for_read_stand_ins() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.detach_local_client();
    fixture.detach_remote_client();

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            false
        ),
        Err(ClipboardCopyRefusal::NoReceivingTerminal)
    );
    assert_eq!(
        fixture.server.find_kept_clipboard_text(fixture.pane_id),
        Some(String::from("hello"))
    );
}

#[test]
fn a_tool_copy_larger_than_the_copy_limit_is_refused_and_keeps_no_text() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"123456789".to_vec(),
            false
        ),
        Err(ClipboardCopyRefusal::CopyTooLarge {
            maximum_copy_byte_count: 8,
        })
    );
    assert_eq!(
        fixture.server.find_kept_clipboard_text(fixture.pane_id),
        None
    );
}

#[test]
fn a_pane_copy_reaches_no_client_while_the_operators_terminal_refuses_copies() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    fixture.set_remote_clipboard_consent(false);

    fixture.server.copy_pane_clipboard_to_clients(
        fixture.pane_id,
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.local_client_id, &fixture.local_receiver),
        None
    );
    assert_eq!(
        fixture.server.find_kept_clipboard_text(fixture.pane_id),
        Some(String::from("one"))
    );
}

#[test]
fn a_pane_copy_reaches_the_operator_again_after_its_terminal_allows_copies() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    fixture.set_remote_clipboard_consent(false);
    fixture.set_remote_clipboard_consent(true);

    fixture.server.copy_pane_clipboard_to_clients(
        fixture.pane_id,
        vec![ClipboardCopy {
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"one".to_vec(),
        }],
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_copy_event(fixture.pane_id, "c", b"one")])
    );
}

#[test]
fn a_tool_copy_is_refused_by_name_while_the_operators_terminal_refuses_copies() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.record_remote_operator();
    fixture.set_remote_clipboard_consent(false);
    let client_label = fixture
        .server
        .get_session_for_pane(fixture.pane_id)
        .expect("the pane's session")
        .clients
        .get_client_by_id(fixture.remote_client_id)
        .expect("the client on another machine")
        .get_label()
        .to_owned();

    assert_eq!(
        fixture.server.route_clipboard_tool_copy(
            fixture.pane_id,
            &ClipboardTargets::from_target_bytes(b"c"),
            b"hello".to_vec(),
            true
        ),
        Err(ClipboardCopyRefusal::ViewerClipboardWritesDisabled { client_label })
    );
    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        None
    );
}

#[test]
fn a_persons_own_copy_reaches_a_terminal_that_refuses_copies_of_programs() {
    let mut fixture = build_clipboard_routing_fixture(ALLOWED_PANE_CLIPBOARD_WRITES);
    fixture.set_remote_clipboard_consent(false);

    fixture.server.copy_to_clipboard(
        fixture.remote_client_id,
        fixture.pane_id,
        "hello".to_owned(),
        0,
    );

    assert_eq!(
        fixture
            .server
            .take_host_writes(fixture.remote_client_id, &fixture.remote_receiver),
        Some(vec![build_person_copy_event(fixture.pane_id, b"hello", 0)])
    );
}
