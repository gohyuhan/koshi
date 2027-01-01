//! What a session does for an attached client whose link cannot carry the
//! events as fast as the session produces them.
//!
//! One session server runs on a thread of this process over a fake PTY
//! backend, started by `common::in_process_session`, and two clients attach to
//! it:
//!
//! 1. The throttled client. Its frames do not travel the control socket
//!    directly. A loopback listener in this process accepts its connection,
//!    opens its own connection to the control socket, and relays raw bytes
//!    between the two with one
//!    [`pump_throttled`](koshi_test_support::throttle::pump_throttled) per
//!    direction. The direction carrying the session's events is held to
//!    1024 bytes per 10 ms slice, which the burst below outruns.
//! 2. The control client, attached straight to the control socket with no
//!    throttle, whose reader thread drains everything the session writes.
//!
//! The session then gets a burst it cannot deliver: pane output, which reaches
//! each client in its painted frames, and thousands of `OSC 9` notifications
//! from the pane, each one a [`SessionEvent::PaneAttentionRaised`] event. The
//! control client reads each event before the next notification is pushed, and
//! each notification is one event. The throttled client's queue fills. A frame
//! that does not fit is dropped and leaves the client live. The first event
//! that does not fit marks the client desynced, and the serve loop resyncs it
//! with a [`SessionEvent::Resync`] naming how many events went missing. The
//! burst can desync and resync the client several times, so a resync the client
//! reads can have another one behind it. Nothing in this file reaches into the
//! bus to make that happen. A notification pushed after a resync must arrive on
//! the throttled connection itself: a notification that the session publishes
//! while the client is desynced again reaches the client only inside the next
//! resync, so the test pushes a new one after each resync it reads, until one
//! arrives as its own event.
//!
//! Every wait here is bounded. A queue read waits for the time left until its
//! [`Instant`] deadline, and a session that never resyncs fails the test at that
//! deadline.

mod common;

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use koshi_core::attention::AttentionReason;
use koshi_core::ids::{ClientId, PaneId};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::{IpcResponse, IpcResult};
use koshi_ipc::transport::{build_frame_halves, Connection, Deadlined, FrameReader, FrameWriter};
use koshi_test_support::fixtures::{
    send_attach_answer_received_through_halves, send_committed_request_through_halves,
};
use koshi_test_support::throttle::pump_throttled;

use common::in_process_session::{attach_test_client, forward_session_events, RunningSession};
use common::session_connection::{build_attach_request, build_hello_request};

/// How long a poll waits for something the session server has to do over the
/// throttled link before the test calls it a failure: 60 seconds.
const THROTTLED_LINK_WAIT_DURATION: Duration = Duration::from_secs(60);

/// How long one read on the relay's client stream waits before the pump checks
/// its deadline: 10 ms.
const RELAY_READ_TIMEOUT_DURATION: Duration = Duration::from_millis(10);

/// The span one slice of a relay pump covers.
const RELAY_SLICE_DURATION: Duration = Duration::from_millis(10);

/// Bytes per slice on the direction carrying the throttled client's own frames
/// to the session: 64 KiB, more than its Hello, Attach and commands take.
const TO_SESSION_BYTE_COUNT_PER_SLICE: usize = 64 * 1024;

/// Bytes per slice on the direction carrying the session's events to the
/// throttled client: about 100 kilobytes a second, far under what the burst
/// below produces.
const FROM_SESSION_BYTE_COUNT_PER_SLICE: usize = 1024;

/// How many pane-output chunks the burst pushes.
const PANE_OUTPUT_CHUNK_COUNT: usize = 400;

/// One chunk of pane output: a row of 78 `k` characters, then a new line. A row
/// of equal cells travels as one run in the picture the session composes.
const PANE_OUTPUT_CHUNK_BYTES: &[u8] =
    b"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk\r\n";

/// How many notifications the burst pushes. Each one puts one event on every
/// subscriber's queue: several times the 1024 entries one queue holds.
const PANE_NOTIFICATION_COUNT: usize = 6000;

/// One loopback stream half, as a framed connection reads or writes it.
///
/// [`Deadlined::set_deadline`] and [`Deadlined::set_idle_timeout`] do nothing.
/// A read on it is bounded by the stream's own read timeout, when one is set.
struct LoopbackHalf(TcpStream);

impl Read for LoopbackHalf {
    fn read(&mut self, destination_bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(destination_bytes)
    }
}

impl Write for LoopbackHalf {
    fn write(&mut self, source_bytes: &[u8]) -> io::Result<usize> {
        self.0.write(source_bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Deadlined for LoopbackHalf {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

/// Start a relay listening on loopback, and return the address it listens on.
///
/// The relay accepts one connection, opens its own connection to the socket
/// `endpoint_file` advertises, and copies raw bytes between the two. The
/// direction carrying the session's events moves
/// [`FROM_SESSION_BYTE_COUNT_PER_SLICE`] per [`RELAY_SLICE_DURATION`]; the
/// direction carrying the client's own frames moves
/// [`TO_SESSION_BYTE_COUNT_PER_SLICE`]. Both pumps stop at `deadline`.
fn start_throttled_relay(endpoint_file: EndpointFile, deadline: Instant) -> String {
    let relay_listener = TcpListener::bind("127.0.0.1:0").expect("bind the relay's listener");
    let relay_socket_address = relay_listener
        .local_addr()
        .expect("read the relay's bound address")
        .to_string();
    std::thread::spawn(move || {
        let (accepted_client_stream, _) = relay_listener
            .accept()
            .expect("the relay accepts one client");
        // A read on this stream returns within `RELAY_READ_TIMEOUT_DURATION`,
        // and the pump checks its deadline after each one.
        accepted_client_stream
            .set_read_timeout(Some(RELAY_READ_TIMEOUT_DURATION))
            .expect("set the relay's read timeout");
        let client_reader_stream = accepted_client_stream
            .try_clone()
            .expect("duplicate the relay's client stream");
        let session_connection =
            Connection::connect(&endpoint_file.socket_address).expect("the socket answers");
        let (session_reader, session_writer) = session_connection.split_raw();
        pump_throttled(
            client_reader_stream,
            session_writer,
            TO_SESSION_BYTE_COUNT_PER_SLICE,
            RELAY_SLICE_DURATION,
            deadline,
        );
        pump_throttled(
            session_reader,
            accepted_client_stream,
            FROM_SESSION_BYTE_COUNT_PER_SLICE,
            RELAY_SLICE_DURATION,
            deadline,
        );
    });
    relay_socket_address
}

/// A client attached through the relay: the halves of its framed connection,
/// plus what the attach reply said.
struct ThrottledClient {
    /// The client the session minted for this connection.
    client_id: ClientId,
    /// The half the session's frames arrive on. Nothing reads it until the test
    /// hands it to [`forward_session_events`].
    session_frame_reader: FrameReader,
    /// The half this client's own frames go out on. The connection stays open
    /// while this is held: here, then on the thread of
    /// [`forward_session_events`].
    client_frame_writer: FrameWriter,
}

/// Connect to the relay at `relay_socket_address`, do the Hello and the Attach
/// for `session` over it, the Attach as a `Prepare` and its `Commit`, send
/// the attach answer receipt numbered 3, and hand back the attached client with
/// its stream unread.
fn attach_client_through_relay(
    session: &RunningSession,
    relay_socket_address: &str,
) -> ThrottledClient {
    let endpoint_file = session.load_session_endpoint();
    let client_relay_stream = TcpStream::connect(relay_socket_address).expect("the relay answers");
    let client_reader_half = client_relay_stream
        .try_clone()
        .expect("duplicate the client's relay stream");
    let (mut session_frame_reader, mut client_frame_writer) = build_frame_halves(
        Box::new(LoopbackHalf(client_reader_half)),
        Box::new(LoopbackHalf(client_relay_stream)),
    );

    client_frame_writer
        .send(&build_hello_request(&endpoint_file))
        .expect("the relay carries the Hello");
    let ipc_response: IpcResponse = session_frame_reader
        .recv()
        .expect("the server answers the Hello");
    let IpcResult::Hello { .. } = ipc_response.answer_result else {
        panic!(
            "the Hello was answered with {:?}",
            ipc_response.answer_result
        );
    };

    send_committed_request_through_halves(
        &mut session_frame_reader,
        &mut client_frame_writer,
        build_attach_request(),
    );
    let ipc_response: IpcResponse = session_frame_reader
        .recv()
        .expect("the server answers the attach");
    assert_eq!(ipc_response.request_id, Some(2));
    let IpcResult::Attached {
        client_id,
        session_id,
        ..
    } = ipc_response.answer_result
    else {
        panic!(
            "expected an attach reply, got {:?}",
            ipc_response.answer_result
        );
    };
    assert_eq!(session_id, session.session_id);
    send_attach_answer_received_through_halves(&mut client_frame_writer, 3);

    ThrottledClient {
        client_id,
        session_frame_reader,
        client_frame_writer,
    }
}

/// Push `OSC 9` carrying `notification_body` as output of `pane_id`, which
/// puts one [`SessionEvent::PaneAttentionRaised`] on every subscriber's queue.
fn push_pane_notification(session: &RunningSession, pane_id: PaneId, notification_body: &str) {
    session
        .fake_pty_backend
        .push_output(
            pane_id,
            format!("\x1b]9;{notification_body}\x07").into_bytes(),
        )
        .expect("the fake backend takes the pane's output");
}

/// Whether `session_event` reports the pane waiting on the notification
/// `notification_body`.
fn is_notification_event(session_event: &SessionEvent, notification_body: &str) -> bool {
    matches!(
        session_event,
        SessionEvent::PaneAttentionRaised {
            reason: AttentionReason::Notify { body, .. },
            ..
        } if body == notification_body
    )
}

/// Read `session_events` until the event of the notification
/// `notification_body`, or fail at `deadline`.
fn wait_for_notification_event(
    session_events: &std::sync::mpsc::Receiver<SessionEvent>,
    notification_body: &str,
    deadline: Instant,
) {
    loop {
        let session_event = session_events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the control client is told of each notification");
        if is_notification_event(&session_event, notification_body) {
            return;
        }
    }
}

/// `client_id` as the session reports its attached clients, and `None` when
/// the session no longer holds that client.
fn find_attached_client_id(session: &RunningSession, client_id: ClientId) -> Option<ClientId> {
    session
        .fetch_session_overview()
        .clients
        .iter()
        .find(|client_discovery| client_discovery.client_id == client_id)
        .map(|client_discovery| client_discovery.client_id)
}

#[test]
fn a_burst_the_throttled_link_cannot_carry_desyncs_that_client_and_resyncs_it() {
    let session = RunningSession::start_session();
    let root_pane_id = session.fake_pty_backend.list_spawned_pane_ids()[0];

    // Every pump stops at this instant, whether or not an assertion below ends
    // the test first.
    let relay_deadline = Instant::now() + THROTTLED_LINK_WAIT_DURATION * 3;
    let relay_socket_address =
        start_throttled_relay(session.load_session_endpoint(), relay_deadline);
    let throttled_client = attach_client_through_relay(&session, &relay_socket_address);
    let control_client = attach_test_client(&session);

    // The first half of the burst: pane output, which reaches each client in
    // its painted frames.
    for _ in 0..PANE_OUTPUT_CHUNK_COUNT {
        session
            .fake_pty_backend
            .push_output(root_pane_id, PANE_OUTPUT_CHUNK_BYTES.to_vec())
            .expect("the fake backend takes the pane's output");
    }

    // The second half: notifications. Nothing reads the throttled client's
    // stream while this runs: its queue fills, then overflows. The control
    // client's own stream never stops: it reads each notification.
    for notification_index in 0..PANE_NOTIFICATION_COUNT {
        // An `OSC 9` body that starts with digits and `;`, or is digits alone,
        // is read as a subcommand.
        let notification_body = format!("notification-{notification_index}");
        push_pane_notification(&session, root_pane_id, &notification_body);
        wait_for_notification_event(
            &control_client.session_events,
            &notification_body,
            Instant::now() + THROTTLED_LINK_WAIT_DURATION,
        );
    }

    // Only now does the throttled client start reading. Its queue holds the
    // backlog, and the first resync the serve loop owes it lands after that
    // backlog.
    let throttled_events = forward_session_events(
        throttled_client.session_frame_reader,
        throttled_client.client_frame_writer,
    );
    let deadline = Instant::now() + THROTTLED_LINK_WAIT_DURATION;
    let mut received_event_count = 0;
    let dropped_event_count = loop {
        assert!(
            Instant::now() < deadline,
            "the throttled client was never resynced after reading {received_event_count} events"
        );
        let session_event = throttled_events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the session keeps writing to the throttled client");
        received_event_count += 1;
        assert!(
            Instant::now() < deadline,
            "the throttled client was never resynced after reading {received_event_count} events"
        );
        if let SessionEvent::Resync {
            dropped_event_count,
            ..
        } = session_event
        {
            break dropped_event_count;
        }
    };
    assert!(
        dropped_event_count >= 1,
        "the resync reported {dropped_event_count} missed events, not at least one"
    );

    // The resync arrived on the connection the client attached on, and the
    // session still holds that client: the throttled link was never dropped and
    // remade.
    assert_eq!(
        find_attached_client_id(&session, throttled_client.client_id),
        Some(throttled_client.client_id)
    );

    // A notification pushed after a resync must reach the throttled client
    // through the relay. Events still in flight from the burst are read past. A
    // further resync means the client was desynced again, and the notifications
    // pushed before it can be inside its snapshot instead of on the stream: one
    // more goes after each one.
    let mut probe_count = 1;
    let mut probe_body = format!("probe-{probe_count}");
    push_pane_notification(&session, root_pane_id, &probe_body);
    let probe_deadline = Instant::now() + THROTTLED_LINK_WAIT_DURATION;
    loop {
        assert!(
            Instant::now() < probe_deadline,
            "no notification pushed after a resync reached the throttled client"
        );
        let session_event = throttled_events
            .recv_timeout(probe_deadline.saturating_duration_since(Instant::now()))
            .expect("the session keeps writing to the throttled client");
        if is_notification_event(&session_event, &probe_body) {
            break;
        }
        if let SessionEvent::Resync { .. } = session_event {
            probe_count += 1;
            probe_body = format!("probe-{probe_count}");
            push_pane_notification(&session, root_pane_id, &probe_body);
        }
    }
}
