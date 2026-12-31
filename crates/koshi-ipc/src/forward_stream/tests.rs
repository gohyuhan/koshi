//! Tests for the forward stream codec: the control frames, the connect
//! ends, the refusal classification, and the data frame decoder.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use sha2::{Digest, Sha256};

use super::engine::{StreamEntry, StreamOpenState};
use super::*;
use crate::remote_wire::{StreamResume, StreamResumeCount};
use crate::transport::BINARY_FRAME_FLAG;
use crate::transport::{
    build_frame_halves, compute_step_deadline, Deadlined, FrameReader, FrameWriter, ReceivedFrame,
};

/// More bytes than one stream window and the socket buffers of a program that
/// does not read can hold: each of the two buffers grows to at most 4 MiB.
const BYTE_COUNT_PAST_SOCKET_BUFFERS: usize = 16 * 1024 * 1024;

/// How many streams `engine`'s table holds.
pub(crate) fn count_streams(engine: &ForwardStreamEngine) -> usize {
    lock_stream_table(&engine.shared_table).stream_by_id.len()
}

/// Encode `frame_payload` through the head builder and read it back.
fn round_trip_data_frame(stream_id: u32, data_bytes: &[u8]) -> ForwardDataFrame {
    let mut frame_payload = build_forward_data_frame_head(stream_id).to_vec();
    frame_payload.extend_from_slice(data_bytes);
    decode_forward_data_frame(frame_payload).expect("the encoded frame decodes")
}

#[test]
fn every_control_frame_variant_round_trips_through_json() {
    for frame in [
        ForwardControlFrame::OpenStream {
            stream_id: 7,
            forward_id: 3,
        },
        ForwardControlFrame::StreamOpened { stream_id: 7 },
        ForwardControlFrame::StreamRefused {
            stream_id: 7,
            stream_refusal: StreamRefusal::ConnectionRefused,
        },
        ForwardControlFrame::GrantWindow {
            stream_id: 7,
            written_byte_count: 12345,
        },
        ForwardControlFrame::EndStreamDirection {
            stream_id: 7,
            sent_byte_count: 67890,
        },
        ForwardControlFrame::ResetStream { stream_id: 7 },
        ForwardControlFrame::LinkProbe { probe_id: 4 },
        ForwardControlFrame::LinkProbeAnswer { probe_id: 4 },
        ForwardControlFrame::Goodbye,
        ForwardControlFrame::RegisterForward {
            registration_id: 3,
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5173,
            },
        },
        ForwardControlFrame::ForwardRegistered {
            registration_id: 3,
            forward_id: 9,
            bound_listen_end: ForwardListenEnd::Tcp {
                bind_address: Some("*".to_string()),
                port: 41234,
            },
        },
        ForwardControlFrame::ForwardRegisterRefused {
            registration_id: 4,
            refusal: ForwardRegisterRefusal::ListenPortTaken { port: 3000 },
        },
        ForwardControlFrame::ListForwards { request_id: 5 },
        ForwardControlFrame::ForwardList {
            request_id: 5,
            forward_rows: vec![ForwardRecordRow {
                forward_id: 9,
                direction: ForwardDirection::RouterListen,
                bound_listen_end: ForwardListenEnd::UnixSocket {
                    socket_path_names: vec!["tmp".to_string(), "app.sock".to_string()],
                },
                connect_end: ForwardConnectEnd::NamedPipe {
                    pipe_name: "koshi-app".to_string(),
                },
                state: ForwardRecordState::Away,
                is_open_to_other_machines: false,
                is_carried_by_this_connection: true,
            }],
        },
        ForwardControlFrame::CloseForward {
            request_id: 6,
            forward_id: None,
        },
        ForwardControlFrame::ForwardClosed {
            request_id: 6,
            closed_forward_ids: vec![9, 10],
        },
        ForwardControlFrame::ForwardRecordEnded { forward_id: 9 },
    ] {
        let frame_json = serde_json::to_string(&frame).expect("the control frame encodes");
        assert_eq!(
            serde_json::from_str::<ForwardControlFrame>(&frame_json)
                .expect("the control frame reads back"),
            frame
        );
    }
}

#[test]
fn every_connect_end_variant_round_trips_through_json() {
    for connect_end in [
        ForwardConnectEnd::Tcp {
            host: "example host".to_string(),
            port: 0,
        },
        ForwardConnectEnd::UnixSocket {
            socket_path_names: vec!["run".to_string(), "app.sock".to_string()],
        },
        ForwardConnectEnd::NamedPipe {
            pipe_name: "koshi-agent".to_string(),
        },
    ] {
        let connect_end_json =
            serde_json::to_string(&connect_end).expect("the connect end encodes");
        assert_eq!(
            serde_json::from_str::<ForwardConnectEnd>(&connect_end_json)
                .expect("the connect end reads back"),
            connect_end
        );
    }
}

#[test]
fn every_stream_refusal_variant_round_trips_through_json() {
    for stream_refusal in [
        StreamRefusal::ConnectionRefused,
        StreamRefusal::NotFound,
        StreamRefusal::PermissionDenied,
        StreamRefusal::TimedOut,
        StreamRefusal::HostNotFound,
        StreamRefusal::EndKindNotSupported,
        StreamRefusal::InvalidEndName,
        StreamRefusal::ConnectFailed,
    ] {
        let refusal_json = serde_json::to_string(&stream_refusal).expect("the refusal encodes");
        assert_eq!(
            serde_json::from_str::<StreamRefusal>(&refusal_json).expect("the refusal reads back"),
            stream_refusal
        );
    }
}

#[test]
fn a_data_frame_with_a_short_head_is_refused_as_truncated() {
    assert_eq!(
        decode_forward_data_frame(vec![FORWARD_DATA_FRAME_KIND, 0, 0]),
        Err(ForwardDataFrameDecodeError::TruncatedHead)
    );
    assert_eq!(
        decode_forward_data_frame(Vec::new()),
        Err(ForwardDataFrameDecodeError::TruncatedHead)
    );
}

#[test]
fn a_data_frame_with_no_data_byte_is_refused_as_empty() {
    assert_eq!(
        decode_forward_data_frame(build_forward_data_frame_head(7).to_vec()),
        Err(ForwardDataFrameDecodeError::EmptyPayload)
    );
}

#[test]
fn a_data_frame_past_the_size_limit_is_refused_as_too_large() {
    let mut frame_payload = build_forward_data_frame_head(7).to_vec();
    frame_payload.extend(std::iter::repeat_n(0x5a, MAX_FORWARD_DATA_BYTE_COUNT + 1));
    assert_eq!(
        decode_forward_data_frame(frame_payload),
        Err(ForwardDataFrameDecodeError::PayloadTooLarge {
            payload_byte_count: MAX_FORWARD_DATA_BYTE_COUNT + 1,
        })
    );
}

#[test]
fn a_data_frame_with_a_wrong_kind_byte_is_refused_as_wrong_kind() {
    assert_eq!(
        decode_forward_data_frame(vec![2, 0, 0, 0, 7, 104, 105]),
        Err(ForwardDataFrameDecodeError::WrongKind { frame_kind: 2 })
    );
}

#[test]
fn a_data_frame_at_the_size_limit_decodes_with_its_bytes() {
    let data_bytes = vec![0xa5u8; MAX_FORWARD_DATA_BYTE_COUNT];
    let decoded_frame = round_trip_data_frame(9, &data_bytes);
    assert_eq!(decoded_frame.get_stream_id(), 9);
    assert_eq!(decoded_frame.get_data_bytes(), data_bytes.as_slice());
}

proptest! {
    #[test]
    fn any_encoded_data_frame_decodes_to_the_same_stream_and_bytes(
        stream_id in any::<u32>(),
        data_bytes in proptest::collection::vec(any::<u8>(), 1..=4096),
    ) {
        let decoded_frame = round_trip_data_frame(stream_id, &data_bytes);
        prop_assert_eq!(decoded_frame.get_stream_id(), stream_id);
        prop_assert_eq!(decoded_frame.get_data_bytes(), data_bytes.as_slice());
    }
}

#[test]
fn a_connect_error_classifies_by_its_kind() {
    for (error_kind, expected_refusal) in [
        (
            io::ErrorKind::ConnectionRefused,
            StreamRefusal::ConnectionRefused,
        ),
        (io::ErrorKind::NotFound, StreamRefusal::NotFound),
        (
            io::ErrorKind::PermissionDenied,
            StreamRefusal::PermissionDenied,
        ),
        (io::ErrorKind::TimedOut, StreamRefusal::TimedOut),
        (io::ErrorKind::Interrupted, StreamRefusal::ConnectFailed),
        (io::ErrorKind::AddrInUse, StreamRefusal::ConnectFailed),
    ] {
        assert_eq!(
            classify_connect_error(&io::Error::from(error_kind)),
            expected_refusal
        );
    }
}

/// How long engine tests wait for a state that threads settle into.
pub(crate) const ENGINE_TEST_WAIT_DURATION: Duration = Duration::from_secs(15);

/// One TCP half with deadlines, for the framed link halves.
struct TcpHalf {
    socket: StreamSocket,
    deadline: Option<Instant>,
    idle_timeout: Option<Duration>,
}

impl TcpHalf {
    /// A half over a clone of `stream`, with no deadline and no idle timeout.
    fn from_tcp_stream(stream: &TcpStream) -> TcpHalf {
        let cloned_stream = stream.try_clone().expect("clone the stream");
        TcpHalf {
            socket: StreamSocket::from_tcp_stream(cloned_stream),
            deadline: None,
            idle_timeout: None,
        }
    }

    /// Give the stream's writes the time left until the half's limit.
    fn update_write_timeout(&self) {
        let write_timeout =
            compute_step_deadline(self.deadline, self.idle_timeout).map(|step_deadline| {
                step_deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1))
            });
        if let StreamSocket::Tcp(stream) = &self.socket {
            let _ = stream.set_write_timeout(write_timeout);
        }
    }
}

impl Read for TcpHalf {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match compute_step_deadline(self.deadline, self.idle_timeout) {
            Some(step_deadline) => self.socket.read_before(buffer, step_deadline),
            None => {
                self.socket.clear_read_timeout()?;
                self.socket.read(buffer)
            }
        }
    }
}

impl Write for TcpHalf {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

impl Deadlined for TcpHalf {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
        self.update_write_timeout();
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.idle_timeout = idle_timeout;
        self.update_write_timeout();
    }
}

/// A connected TCP pair on the loopback interface.
pub(crate) fn build_tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let client_stream = TcpStream::connect(listener_address).expect("connect the pair");
    let (server_stream, _) = listener.accept().expect("accept the pair");
    (client_stream, server_stream)
}

/// Framed halves over one end of a TCP pair.
pub(crate) fn build_link_halves(stream: &TcpStream) -> (FrameReader, FrameWriter) {
    build_frame_halves(
        Box::new(TcpHalf::from_tcp_stream(stream)),
        Box::new(TcpHalf::from_tcp_stream(stream)),
    )
}

/// Connect one test end by TCP. The host names the test behavior:
/// `"refused"` refuses; `"held-<gate id>"` waits until the gate with that
/// id is released, or connects at once when no harness holds that gate, and
/// then connects to `("127.0.0.1", port)`; any other host connects to
/// `(host, port)`.
fn connect_test_tcp_end(connect_end: &ForwardConnectEnd) -> Result<StreamSocket, StreamRefusal> {
    let ForwardConnectEnd::Tcp { host, port } = connect_end else {
        return Err(StreamRefusal::EndKindNotSupported);
    };
    if host == "refused" {
        return Err(StreamRefusal::ConnectionRefused);
    }
    let connect_host = match host.strip_prefix("held-") {
        Some(gate_id_text) => {
            let gate_id: u64 = gate_id_text.parse().expect("a held host names its gate id");
            wait_for_held_connect_release(gate_id);
            "127.0.0.1"
        }
        None => host.as_str(),
    };
    TcpStream::connect((connect_host, *port))
        .map(StreamSocket::from_tcp_stream)
        .map_err(|connect_error| classify_connect_error(&connect_error))
}

/// A gate that holds the connects of one router harness: `true` once
/// released.
type HeldConnectGate = Arc<(Mutex<bool>, Condvar)>;

/// The gate id the next router harness that holds its connects takes.
static NEXT_HELD_CONNECT_GATE_ID: AtomicU64 = AtomicU64::new(0);

/// Every held connect gate a live router harness owns, by gate id.
fn held_connect_gate_by_id() -> &'static Mutex<HashMap<u64, HeldConnectGate>> {
    static HELD_CONNECT_GATE_BY_ID: std::sync::OnceLock<Mutex<HashMap<u64, HeldConnectGate>>> =
        std::sync::OnceLock::new();
    HELD_CONNECT_GATE_BY_ID.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Block until the gate `gate_id` is released. Returns at once when no
/// harness holds that gate.
fn wait_for_held_connect_release(gate_id: u64) {
    let held_connect_gate = held_connect_gate_by_id()
        .lock()
        .expect("the held connect gates")
        .get(&gate_id)
        .cloned();
    let Some(held_connect_gate) = held_connect_gate else {
        return;
    };
    let (is_released, release_condvar) = &*held_connect_gate;
    let mut is_released = is_released.lock().expect("the held connect gate");
    while !*is_released {
        is_released = release_condvar
            .wait(is_released)
            .expect("the held connect gate");
    }
}

/// The program ends a connect kept for a raw-peer router test, held so
/// their streams stand in the table.
fn standing_test_program_ends() -> &'static Mutex<Vec<TcpStream>> {
    static STANDING_PROGRAM_ENDS: std::sync::OnceLock<Mutex<Vec<TcpStream>>> =
        std::sync::OnceLock::new();
    STANDING_PROGRAM_ENDS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Connect a test end whose program end stands for the rest of the test
/// process: the stream stays in the table.
pub(crate) fn connect_test_end_keeping_stream(
    _connect_end: &ForwardConnectEnd,
) -> Result<StreamSocket, StreamRefusal> {
    let (engine_end_stream, program_end_stream) = build_tcp_pair();
    standing_test_program_ends()
        .lock()
        .expect("the standing program ends")
        .push(program_end_stream);
    Ok(StreamSocket::from_tcp_stream(engine_end_stream))
}

/// How many connects [`connect_test_end_at_gate`] has entered.
static GATED_CONNECT_STARTED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Whether [`connect_test_end_at_gate`] lets its connects end, and the
/// condition variable that wakes them.
static GATED_CONNECT_RELEASE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Connect a test end that counts itself in
/// [`GATED_CONNECT_STARTED_COUNT`], then waits until
/// [`GATED_CONNECT_RELEASE`] lets it end, refused with
/// [`StreamRefusal::ConnectFailed`].
fn connect_test_end_at_gate(
    _connect_end: &ForwardConnectEnd,
) -> Result<StreamSocket, StreamRefusal> {
    GATED_CONNECT_STARTED_COUNT.fetch_add(1, Ordering::SeqCst);
    let (is_released_lock, release_condvar) = &GATED_CONNECT_RELEASE;
    let mut is_released = is_released_lock
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner());
    while !*is_released {
        is_released = release_condvar
            .wait(is_released)
            .unwrap_or_else(|poison_error| poison_error.into_inner());
    }
    Err(StreamRefusal::ConnectFailed)
}

/// Claim and attach one engine on one link end, handing back the link
/// generation.
pub(crate) fn claim_and_attach_link(engine: &ForwardStreamEngine, stream: &TcpStream) -> u64 {
    let claimed_link_generation = engine
        .claim_link_generation()
        .expect("the engine claims a link generation");
    let (frame_reader, frame_writer) = build_link_halves(stream);
    engine
        .attach_link(claimed_link_generation, frame_reader, frame_writer)
        .expect("the link attaches")
}

/// The router side of a test: an engine, the program ends its listener
/// accepted in connect order, the host its connects name, and the id of
/// the gate that holds its connects, when it holds them. Dropping it
/// releases and removes that gate, stops and joins the listener thread,
/// then closes the listener and every accepted program end.
struct RouterHarness {
    engine: ForwardStreamEngine,
    accepted_program_ends: Arc<Mutex<Vec<TcpStream>>>,
    listener_port: u16,
    connect_host: String,
    held_connect_gate_id: Option<u64>,
    is_listener_stopped: Arc<AtomicBool>,
    listener_thread: Option<std::thread::JoinHandle<()>>,
}

impl RouterHarness {
    /// Release the gate that holds this harness's connects: every held
    /// connect goes on, and every later connect goes on at once. A harness
    /// that holds no connects is left as it is.
    fn release_held_connects(&self) {
        let Some(gate_id) = self.held_connect_gate_id else {
            return;
        };
        let held_connect_gate = held_connect_gate_by_id()
            .lock()
            .expect("the held connect gates")
            .get(&gate_id)
            .cloned();
        if let Some(held_connect_gate) = held_connect_gate {
            let (is_released, release_condvar) = &*held_connect_gate;
            *is_released.lock().expect("the held connect gate") = true;
            release_condvar.notify_all();
        }
    }
}

impl Drop for RouterHarness {
    fn drop(&mut self) {
        self.release_held_connects();
        if let Some(gate_id) = self.held_connect_gate_id {
            held_connect_gate_by_id()
                .lock()
                .expect("the held connect gates")
                .remove(&gate_id);
        }
        self.is_listener_stopped.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.listener_port));
        if let Some(listener_thread) = self.listener_thread.take() {
            let _ = listener_thread.join();
        }
    }
}

fn build_router_harness(
    stream_refusal: Option<StreamRefusal>,
    should_hold_connects: bool,
) -> RouterHarness {
    let accepted_program_ends: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the router test listener");
    let listener_port = listener.local_addr().expect("the listener address").port();
    let accepted_for_thread = Arc::clone(&accepted_program_ends);
    let is_listener_stopped = Arc::new(AtomicBool::new(false));
    let is_stopped_for_thread = Arc::clone(&is_listener_stopped);
    let listener_thread = std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            if is_stopped_for_thread.load(Ordering::SeqCst) {
                return;
            }
            let Ok(accepted_stream) = accepted_stream else {
                continue;
            };
            accepted_for_thread
                .lock()
                .expect("the accepted program ends")
                .push(accepted_stream);
        }
    });
    let held_connect_gate_id = if should_hold_connects {
        let gate_id = NEXT_HELD_CONNECT_GATE_ID.fetch_add(1, Ordering::SeqCst);
        held_connect_gate_by_id()
            .lock()
            .expect("the held connect gates")
            .insert(gate_id, Arc::new((Mutex::new(false), Condvar::new())));
        Some(gate_id)
    } else {
        None
    };
    let connect_host = match (stream_refusal, held_connect_gate_id) {
        (Some(_), _) => "refused".to_string(),
        (None, Some(gate_id)) => format!("held-{gate_id}"),
        (None, None) => "127.0.0.1".to_string(),
    };
    RouterHarness {
        engine: ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
            .expect("the engine wake sockets create"),
        accepted_program_ends,
        listener_port,
        connect_host,
        held_connect_gate_id,
        is_listener_stopped,
        listener_thread: Some(listener_thread),
    }
}

/// Two engines on one link, the viewer and a test router.
struct EnginePair {
    viewer_engine: ForwardStreamEngine,
    router_harness: RouterHarness,
    viewer_link_stream: Arc<Mutex<TcpStream>>,
    router_link_stream: Arc<Mutex<TcpStream>>,
    viewer_link_generation: Mutex<u64>,
    router_link_generation: Mutex<u64>,
}

fn build_engine_pair() -> EnginePair {
    build_engine_pair_with(None, false)
}

fn build_engine_pair_with(
    stream_refusal: Option<StreamRefusal>,
    should_hold_connects: bool,
) -> EnginePair {
    let router_harness = build_router_harness(stream_refusal, should_hold_connects);
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let viewer_link_generation = claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    let router_link_generation = claim_and_attach_link(&router_harness.engine, &router_link_stream);
    register_test_forward(&viewer_engine, &router_harness, 1);
    EnginePair {
        viewer_engine,
        router_harness,
        viewer_link_stream: Arc::new(Mutex::new(viewer_link_stream)),
        router_link_stream: Arc::new(Mutex::new(router_link_stream)),
        viewer_link_generation: Mutex::new(viewer_link_generation),
        router_link_generation: Mutex::new(router_link_generation),
    }
}

impl EnginePair {
    /// Cut the link: both ends see a dropped connection.
    fn cut_link(&self) {
        let _ = self
            .viewer_link_stream
            .lock()
            .expect("the viewer link stream")
            .shutdown(Shutdown::Both);
        let _ = self
            .router_link_stream
            .lock()
            .expect("the router link stream")
            .shutdown(Shutdown::Both);
    }

    /// Block until the viewer's current link drops.
    fn wait_for_viewer_link_drop(&self) {
        let viewer_link_generation = *self
            .viewer_link_generation
            .lock()
            .expect("the viewer link generation");
        self.viewer_engine
            .wait_for_link_drop(viewer_link_generation);
    }

    /// Block until the router's current link drops.
    fn wait_for_router_link_drop(&self) {
        let router_link_generation = *self
            .router_link_generation
            .lock()
            .expect("the router link generation");
        self.router_harness
            .engine
            .wait_for_link_drop(router_link_generation);
    }

    /// Claim fresh generations, resume both engines from their stream
    /// resumes, and dial a fresh link.
    fn resume_after_cut(&self) {
        self.resume_after_cut_on(build_tcp_pair());
    }

    /// [`resume_after_cut`](Self::resume_after_cut), with
    /// `link_streams`, the viewer end and the router end, as the fresh link.
    fn resume_after_cut_on(&self, link_streams: (TcpStream, TcpStream)) {
        self.wait_for_viewer_link_drop();
        self.wait_for_router_link_drop();
        let viewer_claimed_generation = self
            .viewer_engine
            .claim_link_generation()
            .expect("the viewer claims a generation");
        let router_claimed_generation = self
            .router_harness
            .engine
            .claim_link_generation()
            .expect("the router claims a generation");
        let viewer_stream_resume = self
            .viewer_engine
            .take_stream_resume(viewer_claimed_generation)
            .expect("the viewer takes its stream resume");
        self.router_harness
            .engine
            .prepare_resume(router_claimed_generation, &viewer_stream_resume)
            .expect("the router prepares the resume");
        let router_stream_resume = self
            .router_harness
            .engine
            .take_stream_resume(router_claimed_generation)
            .expect("the router takes its stream resume");
        self.viewer_engine
            .prepare_resume(viewer_claimed_generation, &router_stream_resume)
            .expect("the viewer prepares the resume");
        self.attach_link_streams(
            viewer_claimed_generation,
            router_claimed_generation,
            link_streams,
        );
    }

    /// Attach a fresh TCP pair as the link of both engines, under the
    /// claimed generations.
    fn attach_fresh_link(&self, viewer_claimed_generation: u64, router_claimed_generation: u64) {
        self.attach_link_streams(
            viewer_claimed_generation,
            router_claimed_generation,
            build_tcp_pair(),
        );
    }

    /// Attach `link_streams`, the viewer end and the router end, as the link
    /// of both engines, under the claimed generations.
    fn attach_link_streams(
        &self,
        viewer_claimed_generation: u64,
        router_claimed_generation: u64,
        link_streams: (TcpStream, TcpStream),
    ) {
        let (viewer_link_stream, router_link_stream) = link_streams;
        *self
            .viewer_link_stream
            .lock()
            .expect("the viewer link stream") = viewer_link_stream
            .try_clone()
            .expect("clone the viewer link stream");
        *self
            .router_link_stream
            .lock()
            .expect("the router link stream") = router_link_stream
            .try_clone()
            .expect("clone the router link stream");
        let (viewer_reader, viewer_writer) = build_link_halves(&viewer_link_stream);
        *self
            .viewer_link_generation
            .lock()
            .expect("the viewer link generation") = self
            .viewer_engine
            .attach_link(viewer_claimed_generation, viewer_reader, viewer_writer)
            .expect("the viewer link attaches");
        let (router_reader, router_writer) = build_link_halves(&router_link_stream);
        *self
            .router_link_generation
            .lock()
            .expect("the router link generation") = self
            .router_harness
            .engine
            .attach_link(router_claimed_generation, router_reader, router_writer)
            .expect("the router link attaches");
    }

    /// The program end the router listener accepted for `stream_id`: the
    /// accepts stand in connect order, and viewer identifiers step by 2
    /// in open order.
    fn router_program_end(&self, stream_id: u32) -> TcpStream {
        let accepted_index = ((stream_id - 1) / 2) as usize;
        let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
        loop {
            if let Some(program_end) = self
                .router_harness
                .accepted_program_ends
                .lock()
                .expect("the accepted program ends")
                .get(accepted_index)
            {
                let program_end = program_end.try_clone().expect("clone the program end");
                program_end
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .expect("set the read timeout");
                return program_end;
            }
            assert!(
                Instant::now() < deadline,
                "the router program end for stream {stream_id} never appeared"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Open one stream from the viewer engine and hand back its program end.
/// The stream identifier is the next viewer identifier in open order.
fn open_viewer_stream(engine_pair: &EnginePair, stream_id: u32) -> TcpStream {
    let (engine_end_stream, program_end_stream) = build_tcp_pair();
    program_end_stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("set the read timeout");
    let opened_stream_id = open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1);
    assert_eq!(opened_stream_id, stream_id);
    wait_for_stream_open(&engine_pair.viewer_engine, stream_id);
    program_end_stream
}

/// Register the viewer-listen forward `forward_id` from `viewer_engine`
/// on the harness router: the router answers `Registered`, and both
/// engines hold the forward. Its connect end is the harness listener.
fn register_test_forward(
    viewer_engine: &ForwardStreamEngine,
    router_harness: &RouterHarness,
    forward_id: u64,
) {
    router_harness
        .engine
        .set_forward_control_handler(Arc::new(move |_engine, ask| match ask {
            ForwardControlAskRequest::Register { listen_end, .. } => {
                ForwardControlAnswer::Registered {
                    forward_id,
                    bound_listen_end: listen_end,
                }
            }
            ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
            ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
        }));
    let test_listen_end = ForwardListenEnd::Tcp {
        bind_address: None,
        port: 0,
    };
    let registration_id = viewer_engine
        .register_forward_entry(
            ForwardDirection::ViewerListen,
            test_listen_end.clone(),
            ForwardConnectEnd::Tcp {
                host: router_harness.connect_host.clone(),
                port: router_harness.listener_port,
            },
        )
        .expect("the registration id");
    assert_eq!(
        viewer_engine.wait_for_control_answer(registration_id),
        Some(ForwardControlAnswer::Registered {
            forward_id,
            bound_listen_end: test_listen_end,
        })
    );
    assert!(viewer_engine.is_holding_forward(forward_id));
    assert!(router_harness.engine.is_holding_forward(forward_id));
}

/// Split `engine_end_stream` and open one stream of `forward_id` on it.
/// Returns the stream identifier.
fn open_test_stream(
    engine: &ForwardStreamEngine,
    engine_end_stream: TcpStream,
    forward_id: u64,
) -> u32 {
    let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_end_stream))
        .expect("the socket splits");
    engine
        .open_stream(split_socket, forward_id)
        .expect("the engine opens the stream")
}

/// Wait until `stream_id` stands open on `engine`.
fn wait_for_stream_open(engine: &ForwardStreamEngine, stream_id: u32) {
    wait_until(|| {
        lock_stream_table(&engine.shared_table)
            .stream_by_id
            .get(&stream_id)
            .is_some_and(|stream| stream.open_state == StreamOpenState::Open)
    });
}

/// `(granted, read, kept)` counts of one stream's outgoing direction.
fn outgoing_counts(engine: &ForwardStreamEngine, stream_id: u32) -> (u64, u64, usize) {
    let table = lock_stream_table(&engine.shared_table);
    let stream = table
        .stream_by_id
        .get(&stream_id)
        .expect("the stream stands in the table");
    (
        stream.outgoing.granted_byte_count,
        stream.outgoing.read_byte_count,
        stream.outgoing.kept_bytes.len(),
    )
}

/// Poll `condition` until it holds or the test wait runs out. A wait that
/// runs out fails the test at the caller's line.
#[track_caller]
pub(crate) fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while !condition() {
        assert!(Instant::now() < deadline, "the waited state never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn sha256_hex(data_bytes: &[u8]) -> String {
    let digest = Sha256::digest(data_bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn bytes_cross_in_both_directions_and_end_of_input_shuts_down_each_write_half() {
    let engine_pair = build_engine_pair();
    let mut viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut router_program = engine_pair.router_program_end(1);

    viewer_program.write_all(b"hello router").expect("write");
    let mut router_received = [0u8; 12];
    router_program
        .read_exact(&mut router_received)
        .expect("read");
    assert_eq!(&router_received, b"hello router");

    router_program.write_all(b"hello viewer").expect("write");
    let mut viewer_received = [0u8; 12];
    viewer_program
        .read_exact(&mut viewer_received)
        .expect("read");
    assert_eq!(&viewer_received, b"hello viewer");

    viewer_program.shutdown(Shutdown::Write).expect("end");
    let mut end_buffer = [0u8; 1];
    assert_eq!(
        router_program.read(&mut end_buffer).expect("read"),
        0,
        "the router program reads end of input"
    );

    router_program.shutdown(Shutdown::Write).expect("end");
    assert_eq!(
        viewer_program.read(&mut end_buffer).expect("read"),
        0,
        "the viewer program reads end of input"
    );
}

#[test]
fn an_active_stream_moves_sixteen_mebibytes_while_the_other_streams_stay_idle() {
    let engine_pair = build_engine_pair();
    let mut idle_viewer_programs = Vec::new();
    for idle_stream_index in 0..255 {
        let idle_stream_id = 1 + 2 * idle_stream_index;
        idle_viewer_programs.push(open_viewer_stream(&engine_pair, idle_stream_id));
        let _idle_router_program = engine_pair.router_program_end(idle_stream_id);
    }
    let mut viewer_program = open_viewer_stream(&engine_pair, 511);
    assert_eq!(count_streams(&engine_pair.viewer_engine), 256);
    let mut router_program = engine_pair.router_program_end(511);
    let sent_bytes: Vec<u8> = (0..16 * 1024 * 1024)
        .map(|byte_index| (byte_index % 251) as u8)
        .collect();

    let echo_thread = std::thread::spawn(move || {
        let mut echo_buffer = [0u8; 65536];
        loop {
            match router_program.read(&mut echo_buffer) {
                Ok(0) => {
                    let _ = router_program.shutdown(Shutdown::Write);
                    return;
                }
                Ok(read_byte_count) => {
                    if router_program
                        .write_all(&echo_buffer[..read_byte_count])
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    let mut writer_program = viewer_program.try_clone().expect("clone the program end");
    let writer_bytes = sent_bytes.clone();
    let transfer_started_at = Instant::now();
    let writer_thread = std::thread::spawn(move || {
        writer_program.write_all(&writer_bytes).expect("write");
        writer_program.shutdown(Shutdown::Write).expect("end");
    });

    let mut received_bytes = Vec::new();
    viewer_program
        .read_to_end(&mut received_bytes)
        .expect("the echo ends at end of input");
    writer_thread.join().expect("the writer finishes");
    echo_thread.join().expect("the echo finishes");
    let transfer_duration = transfer_started_at.elapsed();

    assert_eq!(received_bytes, sent_bytes);
    assert!(
        transfer_duration < Duration::from_secs(30),
        "sixteen mebibytes took {transfer_duration:?} beside 255 idle streams"
    );
    drop(idle_viewer_programs);
}

#[test]
fn a_stream_whose_peer_never_reads_stops_at_the_window_while_a_second_stream_finishes() {
    let engine_pair = build_engine_pair();
    let viewer_program = open_viewer_stream(&engine_pair, 1);
    let sent_bytes = vec![0x5au8; BYTE_COUNT_PAST_SOCKET_BUFFERS];
    let writer_program = viewer_program.try_clone().expect("clone");
    let sent_for_writer = sent_bytes.clone();
    let writer_thread = std::thread::spawn(move || {
        let mut writer_program = writer_program;
        writer_program.write_all(&sent_for_writer).expect("write");
    });

    let mut counts_at_full_window = (0, 0, 0);
    wait_until(|| {
        counts_at_full_window = outgoing_counts(&engine_pair.viewer_engine, 1);
        counts_at_full_window.2 == STREAM_RECEIVE_WINDOW_BYTE_COUNT as usize
    });
    let (granted_byte_count, read_byte_count, kept_byte_count) = counts_at_full_window;
    assert_eq!(
        read_byte_count - granted_byte_count,
        STREAM_RECEIVE_WINDOW_BYTE_COUNT
    );
    assert_eq!(kept_byte_count, STREAM_RECEIVE_WINDOW_BYTE_COUNT as usize);

    let mut second_viewer_program = open_viewer_stream(&engine_pair, 3);
    let mut second_router_program = engine_pair.router_program_end(3);
    second_viewer_program
        .write_all(b"second stream")
        .expect("write");
    let mut second_received = [0u8; 13];
    second_router_program
        .read_exact(&mut second_received)
        .expect("read");
    assert_eq!(&second_received, b"second stream");
    second_router_program
        .write_all(b"back again")
        .expect("write");
    let mut second_back = [0u8; 10];
    second_viewer_program
        .read_exact(&mut second_back)
        .expect("read");
    assert_eq!(&second_back, b"back again");

    let mut first_router_program = engine_pair.router_program_end(1);
    let mut drained_bytes = vec![0u8; sent_bytes.len()];
    first_router_program
        .read_exact(&mut drained_bytes)
        .expect("drain");
    assert_eq!(drained_bytes, sent_bytes);
    writer_thread.join().expect("the writer finishes");
}

#[test]
fn kept_bytes_stay_at_the_window_in_the_router_to_viewer_direction() {
    let engine_pair = build_engine_pair();
    let viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut router_program = engine_pair.router_program_end(1);
    let sent_bytes = vec![0xa5u8; BYTE_COUNT_PAST_SOCKET_BUFFERS];
    let sent_for_writer = sent_bytes.clone();
    let writer_thread = std::thread::spawn(move || {
        let _ = router_program.write_all(&sent_for_writer);
    });
    let _ = viewer_program;

    let mut counts_at_full_window = (0, 0, 0);
    wait_until(|| {
        counts_at_full_window = outgoing_counts(&engine_pair.router_harness.engine, 1);
        counts_at_full_window.2 == STREAM_RECEIVE_WINDOW_BYTE_COUNT as usize
    });
    let (granted_byte_count, read_byte_count, _) = counts_at_full_window;
    assert_eq!(
        read_byte_count - granted_byte_count,
        STREAM_RECEIVE_WINDOW_BYTE_COUNT
    );
    drop(writer_thread);
}

#[test]
fn streams_are_forgotten_after_both_directions_end() {
    let engine_pair = build_engine_pair();
    let mut viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut router_program = engine_pair.router_program_end(1);
    viewer_program.write_all(b"last bytes").expect("write");
    viewer_program.shutdown(Shutdown::Write).expect("end");
    let mut received = [0u8; 10];
    router_program.read_exact(&mut received).expect("read");
    assert_eq!(&received, b"last bytes");
    router_program.shutdown(Shutdown::Write).expect("end");
    let mut end_buffer = [0u8; 1];
    assert_eq!(viewer_program.read(&mut end_buffer).expect("read"), 0);
    wait_until(|| count_streams(&engine_pair.viewer_engine) == 0);
    wait_until(|| count_streams(&engine_pair.router_harness.engine) == 0);
}

#[test]
fn a_refused_stream_leaves_the_table_and_closes_the_opener_socket() {
    let engine_pair = build_engine_pair_with(Some(StreamRefusal::ConnectionRefused), false);
    let (engine_end_stream, mut program_end_stream) = build_tcp_pair();
    program_end_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    assert_eq!(
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    wait_until(|| count_streams(&engine_pair.viewer_engine) == 0);
    let mut end_buffer = [0u8; 1];
    assert_eq!(
        program_end_stream.read(&mut end_buffer).expect("read"),
        0,
        "the opener socket reads end of input"
    );
    assert!(engine_pair.viewer_engine.is_link_live());
}

#[test]
fn the_bytes_behind_a_refused_open_are_ignored_and_the_link_stands() {
    let engine_pair = build_engine_pair_with(Some(StreamRefusal::ConnectionRefused), false);
    for stream_id in [1, 3] {
        let (engine_end_stream, mut program_end_stream) = build_tcp_pair();
        program_end_stream
            .write_all(&[0x55; 200 * 1024])
            .expect("write before the open");
        assert_eq!(
            open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
            stream_id
        );
        wait_until(|| count_streams(&engine_pair.viewer_engine) == 0);
        assert!(engine_pair.viewer_engine.is_link_live());
    }
}

#[test]
fn a_peer_count_outside_the_range_or_repeated_fails_the_resume() {
    let engine_pair = build_engine_pair();
    let mut viewer_program = open_viewer_stream(&engine_pair, 1);
    viewer_program.write_all(&[7u8; 1000]).expect("write");
    let mut router_program = engine_pair.router_program_end(1);
    let mut received = vec![0u8; 1000];
    router_program.read_exact(&mut received).expect("read");
    wait_until(|| outgoing_counts(&engine_pair.viewer_engine, 1).0 == 1000);
    engine_pair.cut_link();
    engine_pair.wait_for_viewer_link_drop();
    engine_pair.wait_for_router_link_drop();

    let duplicate_count = StreamResumeCount {
        stream_id: 1,
        written_byte_count: 0,
        received_byte_count: 0,
        is_open: true,
    };
    let router_claimed_generation = engine_pair
        .router_harness
        .engine
        .claim_link_generation()
        .expect("the router claims a generation");
    assert_eq!(
        engine_pair.router_harness.engine.prepare_resume(
            router_claimed_generation,
            &build_stream_resume(vec![duplicate_count, duplicate_count]),
        ),
        Err(PrepareResumeError::DuplicateStreamCount { stream_id: 1 })
    );
    // Written past received.
    let router_claimed_generation = engine_pair
        .router_harness
        .engine
        .claim_link_generation()
        .expect("the router claims a generation");
    assert_eq!(
        engine_pair.router_harness.engine.prepare_resume(
            router_claimed_generation,
            &build_stream_resume(vec![StreamResumeCount {
                stream_id: 1,
                written_byte_count: 1,
                received_byte_count: 0,
                is_open: true,
            }]),
        ),
        Err(PrepareResumeError::PeerCountOutOfRange { stream_id: 1 })
    );
    // Received past this side's read count.
    let router_claimed_generation = engine_pair
        .router_harness
        .engine
        .claim_link_generation()
        .expect("the router claims a generation");
    assert_eq!(
        engine_pair.router_harness.engine.prepare_resume(
            router_claimed_generation,
            &build_stream_resume(vec![StreamResumeCount {
                stream_id: 1,
                written_byte_count: 0,
                received_byte_count: 1,
                is_open: true,
            }]),
        ),
        Err(PrepareResumeError::PeerCountOutOfRange { stream_id: 1 })
    );
    // Written below this side's granted count: the viewer granted 1000.
    let viewer_claimed_generation = engine_pair
        .viewer_engine
        .claim_link_generation()
        .expect("the viewer claims a generation");
    assert_eq!(
        engine_pair.viewer_engine.prepare_resume(
            viewer_claimed_generation,
            &build_stream_resume(vec![StreamResumeCount {
                stream_id: 1,
                written_byte_count: 500,
                received_byte_count: 1000,
                is_open: true,
            }]),
        ),
        Err(PrepareResumeError::PeerCountOutOfRange { stream_id: 1 })
    );
}

/// A peer stream resume holding `stream_resume_counts`, with no peer
/// stream id seen.
fn build_stream_resume(stream_resume_counts: Vec<StreamResumeCount>) -> StreamResume {
    StreamResume {
        stream_resume_counts,
        highest_seen_peer_stream_id: 0,
    }
}

/// Move `viewer_to_router_bytes` and `router_to_viewer_bytes` over one
/// stream, cutting the link at each delay in `cut_delays`, and hand back
/// what each program end received.
fn run_cut_transfer(
    engine_pair: &EnginePair,
    viewer_to_router_bytes: Vec<u8>,
    router_to_viewer_bytes: Vec<u8>,
    cut_delays: Vec<Duration>,
) -> (Vec<u8>, Vec<u8>) {
    let viewer_program = open_viewer_stream(engine_pair, 1);
    let router_program = engine_pair.router_program_end(1);
    let (viewer_received_sender, viewer_received_receiver) = mpsc::channel();
    let (router_received_sender, router_received_receiver) = mpsc::channel();
    let mut viewer_reader_program = viewer_program.try_clone().expect("clone");
    let viewer_reader_thread = std::thread::spawn(move || {
        let received = read_to_end(&mut viewer_reader_program);
        let _ = viewer_received_sender.send(received);
    });
    let mut router_reader_program = router_program.try_clone().expect("clone");
    let router_reader_thread = std::thread::spawn(move || {
        let received = read_to_end(&mut router_reader_program);
        let _ = router_received_sender.send(received);
    });
    let mut viewer_writer_program = viewer_program.try_clone().expect("clone");
    let viewer_writer_thread = std::thread::spawn(move || {
        viewer_writer_program
            .write_all(&viewer_to_router_bytes)
            .expect("write");
        viewer_writer_program
            .shutdown(Shutdown::Write)
            .expect("end");
    });
    let mut router_writer_program = router_program.try_clone().expect("clone");
    let router_writer_thread = std::thread::spawn(move || {
        router_writer_program
            .write_all(&router_to_viewer_bytes)
            .expect("write");
        router_writer_program
            .shutdown(Shutdown::Write)
            .expect("end");
    });
    for cut_delay in &cut_delays {
        std::thread::sleep(*cut_delay);
        engine_pair.cut_link();
        engine_pair.resume_after_cut();
    }
    let viewer_received = viewer_received_receiver
        .recv_timeout(Duration::from_secs(60))
        .expect("the viewer program finishes");
    let router_received = router_received_receiver
        .recv_timeout(Duration::from_secs(60))
        .expect("the router program finishes");
    viewer_writer_thread
        .join()
        .expect("the viewer writer finishes");
    router_writer_thread
        .join()
        .expect("the router writer finishes");
    viewer_reader_thread
        .join()
        .expect("the viewer reader finishes");
    router_reader_thread
        .join()
        .expect("the router reader finishes");
    viewer_program.shutdown(Shutdown::Both).ok();
    router_program.shutdown(Shutdown::Both).ok();
    (viewer_received, router_received)
}

fn read_to_end(program_stream: &mut TcpStream) -> Vec<u8> {
    let mut received_bytes = Vec::new();
    let mut read_buffer = [0u8; 65536];
    loop {
        match program_stream.read(&mut read_buffer) {
            Ok(0) => return received_bytes,
            Ok(read_byte_count) => {
                received_bytes.extend_from_slice(&read_buffer[..read_byte_count])
            }
            Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
            Err(read_error) => panic!("a program read failed: {read_error}"),
        }
    }
}

/// The viewer end and the router end of a link that a relay cuts at the end of
/// the first data frame from the viewer. It sends to `cut_sender` at the cut.
fn build_link_cut_after_one_data_frame(cut_sender: mpsc::Sender<()>) -> (TcpStream, TcpStream) {
    let (viewer_link_stream, mut from_viewer) = build_tcp_pair();
    let (mut to_router, router_link_stream) = build_tcp_pair();
    let mut from_router = to_router.try_clone().expect("clone");
    let mut to_viewer = from_viewer.try_clone().expect("clone");
    std::thread::spawn(move || {
        let _ = io::copy(&mut from_router, &mut to_viewer);
        let _ = to_viewer.shutdown(Shutdown::Both);
    });
    std::thread::spawn(move || loop {
        let mut length_prefix = [0u8; 4];
        if from_viewer.read_exact(&mut length_prefix).is_err() {
            return;
        }
        let frame_head = u32::from_be_bytes(length_prefix);
        let mut payload = vec![0u8; (frame_head & !BINARY_FRAME_FLAG) as usize];
        if from_viewer.read_exact(&mut payload).is_err()
            || to_router.write_all(&length_prefix).is_err()
            || to_router.write_all(&payload).is_err()
        {
            return;
        }
        if frame_head & BINARY_FRAME_FLAG != 0 {
            let _ = to_router.shutdown(Shutdown::Write);
            let _ = from_viewer.shutdown(Shutdown::Both);
            let _ = cut_sender.send(());
            return;
        }
    });
    (viewer_link_stream, router_link_stream)
}

#[test]
fn a_hundred_mib_stream_cut_after_every_data_frame_ends_byte_identical() {
    let engine_pair = build_engine_pair();
    let sent_bytes: Vec<u8> = (0..100 * 1024 * 1024u32)
        .map(|byte_index| (byte_index % 251) as u8)
        .collect();
    let expected_hash = sha256_hex(&sent_bytes);
    let mut viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut router_program = engine_pair.router_program_end(1);
    let (cut_sender, cut_receiver) = mpsc::channel();
    engine_pair.cut_link();
    engine_pair.resume_after_cut_on(build_link_cut_after_one_data_frame(cut_sender.clone()));
    let (received_sender, received_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = received_sender.send(read_to_end(&mut router_program));
    });
    std::thread::spawn(move || {
        viewer_program.write_all(&sent_bytes).expect("write");
        viewer_program.shutdown(Shutdown::Write).expect("end");
    });

    let started_at = Instant::now();
    let mut cut_count = 0;
    let received_bytes = loop {
        if let Ok(received_bytes) = received_receiver.try_recv() {
            break received_bytes;
        }
        assert!(
            started_at.elapsed() < Duration::from_secs(300),
            "{cut_count} cuts"
        );
        if cut_receiver.recv_timeout(Duration::from_millis(10)).is_ok() {
            cut_count += 1;
            engine_pair
                .resume_after_cut_on(build_link_cut_after_one_data_frame(cut_sender.clone()));
        }
    };

    assert_eq!(sha256_hex(&received_bytes), expected_hash);
    // A data frame holds at most 64 KiB. 100 MiB takes 1 600 frames or more.
    assert!(cut_count >= 1600, "{cut_count} cuts");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]
    #[test]
    fn a_two_mib_stream_cut_at_random_points_resumes_byte_identical(
        viewer_to_router_bytes in proptest::collection::vec(any::<u8>(), 0..=(2 * 1024 * 1024)),
        router_to_viewer_bytes in proptest::collection::vec(any::<u8>(), 0..=(512 * 1024)),
        cut_delays_ms in proptest::collection::vec(0u64..40, 1..=3),
    ) {
        let engine_pair = build_engine_pair();
        let cut_delays: Vec<Duration> = cut_delays_ms
            .iter()
            .map(|delay_ms| Duration::from_millis(*delay_ms))
            .collect();
        let expected_viewer_hash = sha256_hex(&router_to_viewer_bytes);
        let expected_router_hash = sha256_hex(&viewer_to_router_bytes);
        let (viewer_received, router_received) = run_cut_transfer(
            &engine_pair,
            viewer_to_router_bytes,
            router_to_viewer_bytes,
            cut_delays,
        );
        prop_assert_eq!(sha256_hex(&viewer_received), expected_viewer_hash);
        prop_assert_eq!(sha256_hex(&router_received), expected_router_hash);
    }
}

#[test]
fn a_hundred_mib_stream_cut_ten_times_ends_byte_identical() {
    let engine_pair = build_engine_pair();
    let viewer_to_router_bytes = vec![0x3cu8; 100 * 1024 * 1024];
    let router_to_viewer_bytes = vec![0xc3u8; 1024 * 1024];
    let expected_router_hash = sha256_hex(&viewer_to_router_bytes);
    let expected_viewer_hash = sha256_hex(&router_to_viewer_bytes);
    let started_at = Instant::now();
    let cut_delays: Vec<Duration> = (0..10).map(|_| Duration::from_millis(250)).collect();
    let (viewer_received, router_received) = run_cut_transfer(
        &engine_pair,
        viewer_to_router_bytes,
        router_to_viewer_bytes,
        cut_delays,
    );
    let elapsed_duration = started_at.elapsed();
    assert_eq!(sha256_hex(&router_received), expected_router_hash);
    assert_eq!(sha256_hex(&viewer_received), expected_viewer_hash);
    assert!(
        elapsed_duration < Duration::from_secs(30),
        "the 100 MiB cut transfer took {elapsed_duration:?}"
    );
}

/// A viewer engine on a link whose other end the test drives by hand.
struct RawPeerPair {
    viewer_engine: ForwardStreamEngine,
    viewer_link_generation: u64,
    peer_reader: FrameReader,
    peer_writer: FrameWriter,
}

fn build_raw_peer_pair() -> RawPeerPair {
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let (viewer_link_stream, peer_link_stream) = build_tcp_pair();
    let viewer_link_generation = claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    let (mut peer_reader, mut peer_writer) = build_link_halves(&peer_link_stream);
    let test_listen_end = ForwardListenEnd::Tcp {
        bind_address: None,
        port: 0,
    };
    let registration_id = viewer_engine
        .register_forward_entry(
            ForwardDirection::ViewerListen,
            test_listen_end.clone(),
            ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
        )
        .expect("the registration id");
    match peer_reader
        .recv_message_or_binary::<ForwardControlFrame>()
        .expect("read the register ask")
    {
        ReceivedFrame::Message(ForwardControlFrame::RegisterForward { .. }) => {}
        other => panic!("want the register ask, got {other:?}"),
    }
    peer_writer
        .send(&ForwardControlFrame::ForwardRegistered {
            registration_id,
            forward_id: 1,
            bound_listen_end: test_listen_end.clone(),
        })
        .expect("answer the register ask");
    assert_eq!(
        viewer_engine.wait_for_control_answer(registration_id),
        Some(ForwardControlAnswer::Registered {
            forward_id: 1,
            bound_listen_end: test_listen_end,
        })
    );
    RawPeerPair {
        viewer_engine,
        viewer_link_generation,
        peer_reader,
        peer_writer,
    }
}

/// Read data frames of stream `1` until they carry `byte_count` bytes.
fn read_stream_bytes(peer_reader: &mut FrameReader, byte_count: usize) -> Vec<u8> {
    let mut received_bytes = Vec::new();
    while received_bytes.len() < byte_count {
        match peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read data")
        {
            ReceivedFrame::Binary(frame_payload) => {
                let data_frame = decode_forward_data_frame(frame_payload).expect("decode");
                assert_eq!(data_frame.get_stream_id(), 1);
                received_bytes.extend_from_slice(data_frame.get_data_bytes());
            }
            ReceivedFrame::Message(frame) => panic!("want data, got {frame:?}"),
        }
    }
    received_bytes
}

#[test]
fn data_goes_behind_the_open_before_its_answer_and_on_after_it() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let mut program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    let early_bytes = vec![0x77u8; 100 * 1024];
    program_end_stream.write_all(&early_bytes).expect("write");
    assert_eq!(
        read_stream_bytes(&mut raw_peer_pair.peer_reader, early_bytes.len()),
        early_bytes
    );
    assert_eq!(
        stream_open_state(&raw_peer_pair.viewer_engine, 1),
        Some(StreamOpenState::PendingOpen)
    );
    raw_peer_pair
        .peer_writer
        .send(&ForwardControlFrame::StreamOpened { stream_id: 1 })
        .expect("answer the open");
    wait_for_stream_open(&raw_peer_pair.viewer_engine, 1);
    program_end_stream.write_all(b"after").expect("write");
    assert_eq!(
        read_stream_bytes(&mut raw_peer_pair.peer_reader, 5),
        b"after"
    );
}

#[test]
fn data_past_the_window_ends_the_connection() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let (engine_end_stream, _program_end_stream) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&raw_peer_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    match raw_peer_pair
        .peer_reader
        .recv_message_or_binary::<ForwardControlFrame>()
        .expect("read the open")
    {
        ReceivedFrame::Message(ForwardControlFrame::OpenStream { stream_id: 1, .. }) => {}
        other => panic!("want the open frame, got {other:?}"),
    }
    raw_peer_pair
        .peer_writer
        .send(&ForwardControlFrame::StreamOpened { stream_id: 1 })
        .expect("answer the open");
    wait_for_stream_open(&raw_peer_pair.viewer_engine, 1);
    std::thread::spawn(move || {
        let data_chunk = vec![0x42u8; MAX_FORWARD_DATA_BYTE_COUNT];
        let frame_head = build_forward_data_frame_head(1);
        for _send_index in 0..128 {
            if raw_peer_pair
                .peer_writer
                .send_binary_with_head(&frame_head, &data_chunk)
                .is_err()
            {
                return;
            }
        }
    });
    let (drop_sender, drop_receiver) = mpsc::channel();
    let waiting_engine = raw_peer_pair.viewer_engine.clone();
    let viewer_link_generation = raw_peer_pair.viewer_link_generation;
    std::thread::spawn(move || {
        waiting_engine.wait_for_link_drop(viewer_link_generation);
        let _ = drop_sender.send(waiting_engine.get_link_end_reason());
    });
    let end_reason = drop_receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the link ends");
    assert_eq!(end_reason, Some(ForwardLinkEndReason::ProtocolViolation));
}

#[test]
fn a_pending_open_cut_before_its_answer_opens_after_the_return_and_carries_bytes() {
    let engine_pair = build_engine_pair_with(None, true);
    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    viewer_program
        .write_all(b"before the cut")
        .expect("write while the open waits");
    wait_until(|| count_streams(&engine_pair.router_harness.engine) == 1);
    engine_pair.cut_link();
    engine_pair.wait_for_viewer_link_drop();
    assert_eq!(
        stream_open_state(&engine_pair.viewer_engine, 1),
        Some(StreamOpenState::PendingOpen)
    );
    engine_pair.router_harness.release_held_connects();
    engine_pair.resume_after_cut();
    wait_for_stream_open(&engine_pair.viewer_engine, 1);
    let mut router_program = engine_pair.router_program_end(1);
    let mut received_bytes = [0u8; 14];
    router_program
        .read_exact(&mut received_bytes)
        .expect("read the bytes written before the cut");
    assert_eq!(&received_bytes, b"before the cut");
}

/// The open state of `stream_id` in `engine`'s table, or `None` when the
/// table holds no such stream.
fn stream_open_state(engine: &ForwardStreamEngine, stream_id: u32) -> Option<StreamOpenState> {
    lock_stream_table(&engine.shared_table)
        .stream_by_id
        .get(&stream_id)
        .map(|stream| stream.open_state)
}

/// Drop `raw_peer_pair`'s link, wait for the viewer to see it drop, claim
/// the next generation, and prepare the return from `peer_stream_resume`.
/// Hands back the viewer engine, the viewer's own stream resume, and the
/// claimed generation.
fn return_raw_viewer_with(
    raw_peer_pair: RawPeerPair,
    peer_stream_resume: &StreamResume,
) -> (
    ForwardStreamEngine,
    StreamResume,
    u64,
    Result<(), PrepareResumeError>,
) {
    let RawPeerPair {
        viewer_engine,
        viewer_link_generation,
        peer_reader,
        peer_writer,
    } = raw_peer_pair;
    drop(peer_reader);
    drop(peer_writer);
    viewer_engine.wait_for_link_drop(viewer_link_generation);
    let claimed_generation = viewer_engine
        .claim_link_generation()
        .expect("the viewer claims a generation");
    let viewer_stream_resume = viewer_engine
        .take_stream_resume(claimed_generation)
        .expect("the viewer takes its stream resume");
    let prepare_outcome = viewer_engine.prepare_resume(claimed_generation, peer_stream_resume);
    (
        viewer_engine,
        viewer_stream_resume,
        claimed_generation,
        prepare_outcome,
    )
}

/// Open viewer stream `1` on `raw_peer_pair` and read its `OpenStream` on
/// the peer, leaving the open unanswered. Hands back the program end.
fn open_unanswered_raw_stream(raw_peer_pair: &mut RawPeerPair) -> TcpStream {
    let (engine_end_stream, program_end_stream) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&raw_peer_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    match raw_peer_pair
        .peer_reader
        .recv_message_or_binary::<ForwardControlFrame>()
        .expect("read the open")
    {
        ReceivedFrame::Message(ForwardControlFrame::OpenStream { stream_id: 1, .. }) => {}
        other => panic!("want the open frame, got {other:?}"),
    }
    program_end_stream
}

#[test]
fn a_pending_open_the_peer_never_saw_is_sent_again_first_on_the_new_link_with_its_bytes() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let mut program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    program_end_stream
        .write_all(b"lost with the link")
        .expect("write");
    read_stream_bytes(&mut raw_peer_pair.peer_reader, 18);
    let (viewer_engine, viewer_stream_resume, claimed_generation, prepare_outcome) =
        return_raw_viewer_with(raw_peer_pair, &build_stream_resume(Vec::new()));
    assert_eq!(
        viewer_stream_resume.stream_resume_counts,
        vec![StreamResumeCount {
            stream_id: 1,
            written_byte_count: 0,
            received_byte_count: 0,
            is_open: false,
        }]
    );
    assert_eq!(prepare_outcome, Ok(()));
    assert_eq!(
        stream_open_state(&viewer_engine, 1),
        Some(StreamOpenState::PendingOpen)
    );
    let (viewer_link_stream, peer_link_stream) = build_tcp_pair();
    let (viewer_reader, viewer_writer) = build_link_halves(&viewer_link_stream);
    viewer_engine
        .attach_link(claimed_generation, viewer_reader, viewer_writer)
        .expect("the viewer link attaches");
    let (mut peer_reader, _peer_writer) = build_link_halves(&peer_link_stream);
    peer_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    assert_eq!(
        peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the first frame on the new link"),
        ReceivedFrame::Message(ForwardControlFrame::OpenStream {
            stream_id: 1,
            forward_id: 1,
        })
    );
    assert_eq!(
        read_stream_bytes(&mut peer_reader, 18),
        b"lost with the link"
    );
}

#[test]
fn a_pending_open_the_peer_saw_and_no_longer_lists_ends_and_closes_its_socket() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let mut program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    let (viewer_engine, _viewer_stream_resume, _claimed_generation, prepare_outcome) =
        return_raw_viewer_with(
            raw_peer_pair,
            &StreamResume {
                stream_resume_counts: Vec::new(),
                highest_seen_peer_stream_id: 1,
            },
        );
    assert_eq!(prepare_outcome, Ok(()));
    assert_eq!(stream_open_state(&viewer_engine, 1), None);
    program_end_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let mut end_buffer = [0u8; 1];
    assert_eq!(
        program_end_stream
            .read(&mut end_buffer)
            .expect("read the program end"),
        0
    );
}

#[test]
fn a_pending_open_the_peer_lists_as_open_opens_at_the_return() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let _program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    let (viewer_engine, _viewer_stream_resume, _claimed_generation, prepare_outcome) =
        return_raw_viewer_with(
            raw_peer_pair,
            &StreamResume {
                stream_resume_counts: vec![StreamResumeCount {
                    stream_id: 1,
                    written_byte_count: 0,
                    received_byte_count: 0,
                    is_open: true,
                }],
                highest_seen_peer_stream_id: 1,
            },
        );
    assert_eq!(prepare_outcome, Ok(()));
    assert_eq!(
        stream_open_state(&viewer_engine, 1),
        Some(StreamOpenState::Open)
    );
}

#[test]
fn a_pending_open_the_peer_lists_as_connecting_keeps_waiting() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let _program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    let (viewer_engine, _viewer_stream_resume, _claimed_generation, prepare_outcome) =
        return_raw_viewer_with(
            raw_peer_pair,
            &StreamResume {
                stream_resume_counts: vec![StreamResumeCount {
                    stream_id: 1,
                    written_byte_count: 0,
                    received_byte_count: 0,
                    is_open: false,
                }],
                highest_seen_peer_stream_id: 1,
            },
        );
    assert_eq!(prepare_outcome, Ok(()));
    assert_eq!(
        stream_open_state(&viewer_engine, 1),
        Some(StreamOpenState::PendingOpen)
    );
}

#[test]
fn an_answered_open_the_peer_lists_as_not_open_fails_the_resume() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let _program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    raw_peer_pair
        .peer_writer
        .send(&ForwardControlFrame::StreamOpened { stream_id: 1 })
        .expect("answer the open");
    wait_for_stream_open(&raw_peer_pair.viewer_engine, 1);
    let (_viewer_engine, _viewer_stream_resume, _claimed_generation, prepare_outcome) =
        return_raw_viewer_with(
            raw_peer_pair,
            &StreamResume {
                stream_resume_counts: vec![StreamResumeCount {
                    stream_id: 1,
                    written_byte_count: 0,
                    received_byte_count: 0,
                    is_open: false,
                }],
                highest_seen_peer_stream_id: 1,
            },
        );
    assert_eq!(
        prepare_outcome,
        Err(PrepareResumeError::OpenStateMismatch { stream_id: 1 })
    );
}

#[test]
fn a_connecting_stream_the_peer_lists_as_open_fails_the_resume() {
    let engine_pair = build_engine_pair_with(None, true);
    let (engine_end_stream, _viewer_program) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    wait_until(|| {
        stream_open_state(&engine_pair.router_harness.engine, 1)
            == Some(StreamOpenState::Connecting)
    });
    engine_pair.cut_link();
    engine_pair.wait_for_router_link_drop();
    let router_claimed_generation = engine_pair
        .router_harness
        .engine
        .claim_link_generation()
        .expect("the router claims a generation");
    assert_eq!(
        engine_pair.router_harness.engine.prepare_resume(
            router_claimed_generation,
            &StreamResume {
                stream_resume_counts: vec![StreamResumeCount {
                    stream_id: 1,
                    written_byte_count: 0,
                    received_byte_count: 0,
                    is_open: true,
                }],
                highest_seen_peer_stream_id: 0,
            },
        ),
        Err(PrepareResumeError::OpenStateMismatch { stream_id: 1 })
    );
}

#[test]
fn a_pause_ends_the_link_and_no_older_claim_attaches() {
    let engine_pair = build_engine_pair();
    let _viewer_program = open_viewer_stream(&engine_pair, 1);
    let router_engine = engine_pair.router_harness.engine.clone();
    let older_claimed_generation = router_engine
        .claim_link_generation()
        .expect("the router claims a generation");
    router_engine.pause_stream_socket_io();
    assert!(!router_engine.is_link_live());
    assert!(!router_engine.is_claimed_link_generation_current(older_claimed_generation));
    assert_eq!(
        router_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::Dropped)
    );
    let (router_link_stream, _peer_link_stream) = build_tcp_pair();
    let (router_reader, router_writer) = build_link_halves(&router_link_stream);
    assert_eq!(
        router_engine.attach_link(older_claimed_generation, router_reader, router_writer),
        None
    );
    assert_eq!(
        stream_open_state(&router_engine, 1),
        Some(StreamOpenState::Open)
    );
}

#[test]
fn a_goodbye_ends_the_link_on_the_router_with_the_goodbye_reason() {
    let engine_pair = build_engine_pair();
    let _viewer_program = open_viewer_stream(&engine_pair, 1);
    engine_pair
        .viewer_engine
        .enqueue_control_frame(ForwardControlFrame::Goodbye);
    engine_pair.wait_for_router_link_drop();
    assert_eq!(
        engine_pair.router_harness.engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::Goodbye)
    );
    engine_pair.router_harness.engine.close_all();
    assert_eq!(count_streams(&engine_pair.router_harness.engine), 0);
}

/// The socket of the link stays open: the network it went over is gone, and no
/// end hears of it.
#[test]
fn a_silent_link_dropped_by_the_viewer_ends_at_once_and_resumes() {
    let engine_pair = build_engine_pair();
    let first_viewer_link_generation = *engine_pair
        .viewer_link_generation
        .lock()
        .expect("the viewer link generation");

    engine_pair
        .viewer_engine
        .drop_link(first_viewer_link_generation);

    assert!(!engine_pair.viewer_engine.is_link_live());
    assert_eq!(
        engine_pair.viewer_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::Dropped)
    );
    assert!(!engine_pair.viewer_engine.is_closed());
    engine_pair.cut_link();
    engine_pair.resume_after_cut();
    assert!(engine_pair.viewer_engine.is_link_live());
    // The dropped generation no longer names a link.
    engine_pair
        .viewer_engine
        .drop_link(first_viewer_link_generation);
    assert!(engine_pair.viewer_engine.is_link_live());
}

#[test]
fn a_wait_on_a_dropped_link_returns_while_a_newer_link_stands() {
    let engine_pair = build_engine_pair();
    let first_viewer_link_generation = *engine_pair
        .viewer_link_generation
        .lock()
        .expect("the viewer link generation");
    engine_pair.cut_link();
    engine_pair.resume_after_cut();
    let newer_viewer_link_generation = *engine_pair
        .viewer_link_generation
        .lock()
        .expect("the viewer link generation");
    assert_eq!(first_viewer_link_generation, 1);
    assert_eq!(newer_viewer_link_generation, 2);
    assert!(engine_pair.viewer_engine.is_link_live());

    let (returned_sender, returned_receiver) = mpsc::channel();
    let waiting_engine = engine_pair.viewer_engine.clone();
    std::thread::spawn(move || {
        waiting_engine.wait_for_link_drop(first_viewer_link_generation);
        let _ = returned_sender.send(());
    });
    assert_eq!(
        returned_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(())
    );
    assert!(engine_pair.viewer_engine.is_link_live());
}

/// A router engine on a link whose viewer end the test drives by hand, with
/// the generation of that link.
fn build_router_engine_with_raw_peer() -> (ForwardStreamEngine, FrameWriter, u64) {
    let (router_engine, _peer_reader, peer_writer, router_link_generation) =
        build_router_engine_with_raw_peer_and_reader(connect_test_end_keeping_stream);
    (router_engine, peer_writer, router_link_generation)
}

/// A router engine on a link whose viewer end the test drives by hand,
/// holding the viewer-listen forward 1 as the raw peer registered it.
/// Returns the peer's reader and writer and the router's link generation.
fn build_router_engine_with_raw_peer_and_reader(
    connect_stream_end: fn(&ForwardConnectEnd) -> Result<StreamSocket, StreamRefusal>,
) -> (ForwardStreamEngine, FrameReader, FrameWriter, u64) {
    let router_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_stream_end)
        .expect("the engine wake sockets create");
    router_engine.set_forward_control_handler(Arc::new(|_engine, ask| match ask {
        ForwardControlAskRequest::Register { listen_end, .. } => ForwardControlAnswer::Registered {
            forward_id: 1,
            bound_listen_end: listen_end,
        },
        ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
        ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
    }));
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let (peer_reader, mut peer_writer) = build_link_halves(&viewer_link_stream);
    let router_link_generation = claim_and_attach_link(&router_engine, &router_link_stream);
    peer_writer
        .send(&ForwardControlFrame::RegisterForward {
            registration_id: 1,
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
        })
        .expect("send the register ask");
    wait_until(|| router_engine.is_holding_forward(1));
    (
        router_engine,
        peer_reader,
        peer_writer,
        router_link_generation,
    )
}

fn open_stream_frame(stream_id: u32) -> ForwardControlFrame {
    ForwardControlFrame::OpenStream {
        stream_id,
        forward_id: 1,
    }
}

#[test]
fn an_even_open_stream_id_ends_the_link_on_the_router() {
    let (router_engine, mut peer_writer, router_link_generation) =
        build_router_engine_with_raw_peer();
    peer_writer
        .send(&open_stream_frame(2))
        .expect("send the open");
    router_engine.wait_for_link_drop(router_link_generation);
    assert_eq!(
        router_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::ProtocolViolation)
    );
}

#[test]
fn a_repeated_open_stream_id_ends_the_link_on_the_router() {
    let (router_engine, mut peer_writer, router_link_generation) =
        build_router_engine_with_raw_peer();
    peer_writer
        .send(&open_stream_frame(1))
        .expect("send the first open");
    peer_writer
        .send(&open_stream_frame(1))
        .expect("send the repeated open");
    router_engine.wait_for_link_drop(router_link_generation);
    assert_eq!(
        router_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::ProtocolViolation)
    );
}

#[test]
fn the_257th_open_stream_is_refused_at_the_limit_and_the_link_stands() {
    let (router_engine, mut peer_reader, mut peer_writer, _router_link_generation) =
        build_router_engine_with_raw_peer_and_reader(connect_test_end_keeping_stream);
    for stream_number in 0..MAX_STREAM_COUNT_PER_CONNECTION as u32 {
        peer_writer
            .send(&open_stream_frame(stream_number * 2 + 1))
            .expect("send the open");
    }
    wait_until(|| count_streams(&router_engine) == MAX_STREAM_COUNT_PER_CONNECTION);
    let limit_stream_id = MAX_STREAM_COUNT_PER_CONNECTION as u32 * 2 + 1;
    peer_writer
        .send(&open_stream_frame(limit_stream_id))
        .expect("send the open past the limit");
    peer_reader.set_deadline(Some(Instant::now() + ENGINE_TEST_WAIT_DURATION));
    loop {
        match peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the router frames")
        {
            ReceivedFrame::Message(ForwardControlFrame::StreamRefused {
                stream_id,
                stream_refusal,
            }) => {
                assert_eq!(stream_id, limit_stream_id);
                assert_eq!(stream_refusal, StreamRefusal::StreamLimitReached);
                break;
            }
            ReceivedFrame::Message(_) | ReceivedFrame::Binary(_) => {}
        }
    }
    assert!(router_engine.is_link_live());
    assert_eq!(
        count_streams(&router_engine),
        MAX_STREAM_COUNT_PER_CONNECTION
    );
    router_engine.close_all();
}

/// `(written, queued)` counts of one stream's incoming direction.
fn incoming_counts(engine: &ForwardStreamEngine, stream_id: u32) -> (u64, usize) {
    let table = lock_stream_table(&engine.shared_table);
    let stream = table
        .stream_by_id
        .get(&stream_id)
        .expect("the stream stands in the table");
    (
        stream.incoming.written_byte_count,
        stream.incoming.queued_bytes.len(),
    )
}

#[test]
fn a_data_frame_crossing_a_router_reset_is_dropped_and_stream_3_carries_bytes() {
    let engine_pair = build_engine_pair();
    let mut first_viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut third_viewer_program = open_viewer_stream(&engine_pair, 3);
    // The router reset stream 1 and forgot it: the link writer forgets a
    // reset stream under this lock after its reset frame goes out.
    {
        let mut table = lock_stream_table(&engine_pair.router_harness.engine.shared_table);
        engine::forget_stream_locked(&mut table, 1);
    }
    first_viewer_program
        .write_all(b"crossing bytes")
        .expect("write crossing bytes");
    wait_until(|| outgoing_counts(&engine_pair.viewer_engine, 1).1 == 14);
    std::thread::sleep(Duration::from_millis(300));
    assert!(engine_pair.router_harness.engine.is_link_live());
    assert_eq!(
        engine_pair.router_harness.engine.get_link_end_reason(),
        None
    );

    third_viewer_program
        .write_all(b"third stream")
        .expect("write third stream");
    let mut third_router_program = engine_pair.router_program_end(3);
    let mut third_received = [0u8; 12];
    third_router_program
        .read_exact(&mut third_received)
        .expect("read");
    assert_eq!(&third_received, b"third stream");
    third_router_program
        .write_all(b"third replies")
        .expect("write third reply");
    let mut third_back = [0u8; 13];
    third_viewer_program
        .read_exact(&mut third_back)
        .expect("read third reply");
    assert_eq!(&third_back, b"third replies");
}

#[test]
fn a_data_frame_for_never_opened_stream_5_ends_the_link_as_a_protocol_violation() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let (engine_end_stream, _program_end_stream) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&raw_peer_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    match raw_peer_pair
        .peer_reader
        .recv_message_or_binary()
        .expect("read the open")
    {
        ReceivedFrame::Message(ForwardControlFrame::OpenStream { stream_id: 1, .. }) => {}
        other => panic!("want the open frame, got {other:?}"),
    }
    raw_peer_pair
        .peer_writer
        .send(&ForwardControlFrame::StreamOpened { stream_id: 1 })
        .expect("answer the open");
    wait_for_stream_open(&raw_peer_pair.viewer_engine, 1);
    raw_peer_pair
        .peer_writer
        .send_binary_with_head(&build_forward_data_frame_head(5), b"never opened")
        .expect("send the never-opened data frame");
    raw_peer_pair
        .viewer_engine
        .wait_for_link_drop(raw_peer_pair.viewer_link_generation);
    assert_eq!(
        raw_peer_pair.viewer_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::ProtocolViolation)
    );
}

#[test]
fn prepare_resume_does_not_wait_on_a_stream_whose_destination_never_reads() {
    let engine_pair = build_engine_pair();
    let _first_viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut third_viewer_program = open_viewer_stream(&engine_pair, 3);
    let mut first_router_program = engine_pair.router_program_end(1);
    let blocked_bytes = vec![0x5au8; BYTE_COUNT_PAST_SOCKET_BUFFERS];
    let blocked_for_writer = blocked_bytes.clone();
    std::thread::spawn(move || {
        let _ = first_router_program.write_all(&blocked_for_writer);
    });
    wait_until(|| {
        outgoing_counts(&engine_pair.router_harness.engine, 1).2
            == STREAM_RECEIVE_WINDOW_BYTE_COUNT as usize
    });
    wait_until(|| incoming_counts(&engine_pair.viewer_engine, 1).1 > 0);
    engine_pair.cut_link();
    engine_pair.wait_for_viewer_link_drop();
    engine_pair.wait_for_router_link_drop();

    let (stream_resume_sender, stream_resume_receiver) = mpsc::channel();
    let listing_engine = engine_pair.viewer_engine.clone();
    std::thread::spawn(move || {
        let claimed_generation = listing_engine
            .claim_link_generation()
            .expect("the viewer claims a generation");
        let _ = stream_resume_sender.send((
            claimed_generation,
            listing_engine
                .take_stream_resume(claimed_generation)
                .expect("the viewer takes its stream resume"),
        ));
    });
    let (viewer_claimed_generation, viewer_stream_resume) = stream_resume_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the stream resume returns without a writer wait");

    let router_claimed_generation = engine_pair
        .router_harness
        .engine
        .claim_link_generation()
        .expect("the router claims a generation");
    engine_pair
        .router_harness
        .engine
        .prepare_resume(router_claimed_generation, &viewer_stream_resume)
        .expect("the router prepares the resume");
    let router_stream_resume = engine_pair
        .router_harness
        .engine
        .take_stream_resume(router_claimed_generation)
        .expect("the router takes its stream resume");
    engine_pair
        .viewer_engine
        .prepare_resume(viewer_claimed_generation, &router_stream_resume)
        .expect("the viewer prepares the resume");
    engine_pair.attach_fresh_link(viewer_claimed_generation, router_claimed_generation);

    third_viewer_program
        .write_all(b"second resumes")
        .expect("write after the resume");
    let mut third_router_program = engine_pair.router_program_end(3);
    let mut third_received = [0u8; 14];
    third_router_program
        .read_exact(&mut third_received)
        .expect("read");
    assert_eq!(&third_received, b"second resumes");
    third_router_program
        .write_all(b"whole again")
        .expect("write back");
    let mut third_back = [0u8; 11];
    third_viewer_program
        .read_exact(&mut third_back)
        .expect("read back");
    assert_eq!(&third_back, b"whole again");
}

#[test]
fn bytes_queued_at_a_cut_are_written_once_after_the_resume() {
    let engine_pair = build_engine_pair();
    let mut viewer_program = open_viewer_stream(&engine_pair, 1);
    let mut router_program = engine_pair.router_program_end(1);
    let sent_bytes: Vec<u8> = (0..300_000)
        .map(|byte_index| (byte_index % 251) as u8)
        .collect();
    let sent_for_writer = sent_bytes.clone();
    let writer_thread = std::thread::spawn(move || {
        router_program
            .write_all(&sent_for_writer)
            .expect("write all pattern bytes");
        router_program
            .shutdown(Shutdown::Write)
            .expect("end the router program");
    });
    wait_until(|| {
        let (written_byte_count, queued_byte_count) =
            incoming_counts(&engine_pair.viewer_engine, 1);
        written_byte_count + queued_byte_count as u64 >= 250_000
    });
    engine_pair.cut_link();
    engine_pair.resume_after_cut();

    let mut received_bytes = Vec::new();
    viewer_program
        .read_to_end(&mut received_bytes)
        .expect("read to the end after the resume");
    writer_thread.join().expect("the writer finishes");
    assert_eq!(received_bytes, sent_bytes);
}

#[test]
fn a_second_admission_attach_stays_live_when_the_first_admission_attaches_after_it() {
    let router_harness = build_router_harness(None, false);
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let _viewer_link_generation = claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    let first_claimed_generation = router_harness
        .engine
        .claim_link_generation()
        .expect("the first admission claims");
    let second_claimed_generation = router_harness
        .engine
        .claim_link_generation()
        .expect("the second admission claims");
    let (second_reader, second_writer) = build_link_halves(&router_link_stream);
    assert_eq!(
        router_harness
            .engine
            .attach_link(second_claimed_generation, second_reader, second_writer,),
        Some(second_claimed_generation)
    );

    let (late_viewer_stream, late_router_stream) = build_tcp_pair();
    let _late_peer_stream = late_viewer_stream;
    let (late_reader, late_writer) = build_link_halves(&late_router_stream);
    assert_eq!(
        router_harness
            .engine
            .attach_link(first_claimed_generation, late_reader, late_writer,),
        None
    );
    assert!(router_harness.engine.is_link_live());
    register_test_forward(&viewer_engine, &router_harness, 1);

    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    assert_eq!(open_test_stream(&viewer_engine, engine_end_stream, 1), 1);
    wait_for_stream_open(&viewer_engine, 1);
    viewer_program.write_all(b"second link").expect("write");
    let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    let mut router_received = [0u8; 11];
    loop {
        let accepted = router_harness
            .accepted_program_ends
            .lock()
            .expect("the accepted program ends")
            .first()
            .map(|program_end| program_end.try_clone().expect("clone the program end"));
        if let Some(mut program_end) = accepted {
            program_end
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            program_end.read_exact(&mut router_received).expect("read");
            break;
        }
        assert!(Instant::now() < deadline, "the program end never appeared");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(&router_received, b"second link");
}

#[test]
fn an_open_while_the_link_is_down_hands_the_socket_back_and_opens_after_the_return() {
    let engine_pair = build_engine_pair();
    engine_pair.cut_link();
    engine_pair.wait_for_viewer_link_drop();

    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_end_stream))
        .expect("the socket splits");
    let Err(StreamOpenRefusal::NotReady {
        split_socket,
        change_count,
    }) = engine_pair.viewer_engine.open_stream(split_socket, 1)
    else {
        panic!("an open while the link is down hands the socket back");
    };
    assert_eq!(change_count, engine_pair.viewer_engine.get_change_count());
    assert_eq!(count_streams(&engine_pair.viewer_engine), 0);
    engine_pair.resume_after_cut();
    assert_ne!(engine_pair.viewer_engine.get_change_count(), change_count);
    assert_eq!(
        engine_pair
            .viewer_engine
            .open_stream(split_socket, 1)
            .expect("the open after the return"),
        1
    );
    wait_for_stream_open(&engine_pair.viewer_engine, 1);
    viewer_program.write_all(b"place opens").expect("write");
    let mut router_program = engine_pair.router_program_end(1);
    let mut received = [0u8; 11];
    router_program.read_exact(&mut received).expect("read");
    assert_eq!(&received, b"place opens");
}

#[test]
fn a_failed_socket_split_refuses_a_connecting_router_stream_without_an_opened_frame() {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
        .expect("the engine wake sockets create");
    {
        let mut table = lock_stream_table(&engine.shared_table);
        table.stream_by_id.insert(
            1,
            engine::StreamEntry::new(1, engine::StreamOpenState::Connecting),
        );
    }
    assert!(engine::store_stream_socket_split(
        &engine.shared_table,
        1,
        Err(io::Error::other("the split failed")),
    )
    .is_none());
    let table = lock_stream_table(&engine.shared_table);
    assert_eq!(table.pending_control_frames.len(), 1);
    assert_eq!(
        table.pending_control_frames[0],
        ForwardControlFrame::StreamRefused {
            stream_id: 1,
            stream_refusal: StreamRefusal::ConnectFailed,
        }
    );
    assert_eq!(table.stream_by_id.len(), 0);
}

#[test]
fn closing_a_split_socket_closer_ends_a_reader_blocked_on_the_socket() {
    let (engine_end_stream, _program_end_stream) = build_tcp_pair();
    let (reader_socket, _writer_socket, socket_closer) =
        StreamSocket::from_tcp_stream(engine_end_stream)
            .split_for_workers()
            .expect("the socket splits");
    let (reader_done_sender, reader_done_receiver) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut reader_socket = reader_socket;
        let mut read_buffer = [0u8; 16];
        let _ = reader_socket.read(&mut read_buffer);
        let _ = reader_done_sender.send(());
    });
    socket_closer.close();
    assert_eq!(
        reader_done_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(())
    );
}

#[test]
fn a_stream_opened_while_every_connect_worker_is_busy_waits_in_the_connect_queue() {
    let (router_engine, _peer_reader, mut peer_writer, _router_link_generation) =
        build_router_engine_with_raw_peer_and_reader(connect_test_end_at_gate);
    let mut stream_id = 1;
    for started_connect_count in 1..=MAX_STREAM_COUNT_PER_CONNECTION {
        peer_writer
            .send(&open_stream_frame(stream_id))
            .expect("send the open");
        wait_until(|| GATED_CONNECT_STARTED_COUNT.load(Ordering::SeqCst) == started_connect_count);
        peer_writer
            .send(&ForwardControlFrame::ResetStream { stream_id })
            .expect("send the reset");
        stream_id += 2;
    }
    peer_writer
        .send(&open_stream_frame(stream_id))
        .expect("send the open past the busy workers");
    wait_until(|| {
        let table = lock_stream_table(&router_engine.shared_table);
        table.stream_by_id.len() == 1 && table.stream_by_id.contains_key(&stream_id)
    });
    {
        let table = lock_stream_table(&router_engine.shared_table);
        assert_eq!(
            table.running_connect_worker_count,
            MAX_STREAM_COUNT_PER_CONNECTION
        );
        assert_eq!(table.connect_queue, VecDeque::from([stream_id]));
    }
    assert_eq!(
        GATED_CONNECT_STARTED_COUNT.load(Ordering::SeqCst),
        MAX_STREAM_COUNT_PER_CONNECTION
    );
    router_engine.close_all();
    let (is_released_lock, release_condvar) = &GATED_CONNECT_RELEASE;
    *is_released_lock
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner()) = true;
    release_condvar.notify_all();
}

#[test]
fn dropping_the_last_handle_of_a_closed_router_engine_frees_the_shared_table() {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
        .expect("the engine wake sockets create");
    let shared_table_weak = Arc::downgrade(&engine.shared_table);
    engine.close_all();
    drop(engine);
    assert!(shared_table_weak.upgrade().is_none());
}

#[test]
fn sixty_four_concurrent_opens_all_open_and_the_link_stays_live() {
    let engine_pair = build_engine_pair();
    let start_barrier = Arc::new(std::sync::Barrier::new(64));
    let (opened_sender, opened_receiver) = mpsc::channel::<(u8, u32, TcpStream)>();
    let mut worker_threads = Vec::new();
    for thread_index in 0..64u8 {
        let barrier_for_thread = Arc::clone(&start_barrier);
        let sender_for_thread = opened_sender.clone();
        let viewer_engine = engine_pair.viewer_engine.clone();
        worker_threads.push(std::thread::spawn(move || {
            let (engine_end_stream, program_end_stream) = build_tcp_pair();
            program_end_stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            barrier_for_thread.wait();
            let stream_id = open_test_stream(&viewer_engine, engine_end_stream, 1);
            wait_for_stream_open(&viewer_engine, stream_id);
            let _ = sender_for_thread.send((thread_index, stream_id, program_end_stream));
        }));
    }
    drop(opened_sender);
    let mut opened_streams = Vec::new();
    for _thread_index in 0..64 {
        opened_streams.push(
            opened_receiver
                .recv_timeout(ENGINE_TEST_WAIT_DURATION)
                .expect("every concurrent open resolves"),
        );
    }
    for worker_thread in worker_threads {
        worker_thread.join().expect("the opener thread finishes");
    }
    let mut opened_stream_ids: Vec<u32> = opened_streams
        .iter()
        .map(|(_, stream_id, _)| *stream_id)
        .collect();
    opened_stream_ids.sort_unstable();
    let expected_stream_ids: Vec<u32> = (0..64u32)
        .map(|stream_number| stream_number * 2 + 1)
        .collect();
    assert_eq!(opened_stream_ids, expected_stream_ids);
    assert!(engine_pair.viewer_engine.is_link_live());
    assert_eq!(engine_pair.viewer_engine.get_link_end_reason(), None);

    for (thread_index, _stream_id, program_stream) in opened_streams.iter_mut() {
        program_stream
            .write_all(&[*thread_index; 16])
            .expect("write the thread byte");
    }
    let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    loop {
        if engine_pair
            .router_harness
            .accepted_program_ends
            .lock()
            .expect("the accepted program ends")
            .len()
            == 64
        {
            break;
        }
        assert!(Instant::now() < deadline, "the accepted ends never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    let accepted_program_ends: Vec<TcpStream> = engine_pair
        .router_harness
        .accepted_program_ends
        .lock()
        .expect("the accepted program ends")
        .iter()
        .map(|program_end| {
            let program_end = program_end.try_clone().expect("clone the program end");
            program_end
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set the read timeout");
            program_end
        })
        .collect();
    let mut received_thread_bytes = Vec::new();
    for mut program_end in accepted_program_ends {
        let mut received = [0u8; 16];
        program_end.read_exact(&mut received).expect("read");
        assert_eq!(received, [received[0]; 16]);
        received_thread_bytes.push(received[0]);
    }
    received_thread_bytes.sort_unstable();
    let expected_thread_bytes: Vec<u8> = (0..64u8).collect();
    assert_eq!(received_thread_bytes, expected_thread_bytes);
}

#[test]
fn taking_the_stream_resume_drops_the_queued_grants_it_passes_and_a_later_grant_stays() {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
        .expect("the engine wake sockets create");
    let claimed_generation = engine.claim_link_generation().expect("the engine is open");
    {
        let mut table = lock_stream_table(&engine.shared_table);
        table.highest_viewer_open_stream_id = 1;
        let mut stream = StreamEntry::new(1, StreamOpenState::Open);
        stream.incoming.written_byte_count = 70_000;
        stream.incoming.last_granted_byte_count = 4_096;
        stream.incoming.queued_bytes.extend([7u8; 2_000]);
        table.stream_by_id.insert(1, stream);
        table
            .pending_control_frames
            .push_back(ForwardControlFrame::GrantWindow {
                stream_id: 1,
                written_byte_count: 4_096,
            });
    }

    let own_stream_resume = engine
        .take_stream_resume(claimed_generation)
        .expect("the stream resume is taken");

    assert_eq!(own_stream_resume.highest_seen_peer_stream_id, 1);
    assert_eq!(
        own_stream_resume.stream_resume_counts,
        vec![StreamResumeCount {
            stream_id: 1,
            written_byte_count: 70_000,
            received_byte_count: 72_000,
            is_open: true,
        }]
    );
    {
        let mut table = lock_stream_table(&engine.shared_table);
        assert_eq!(table.pending_control_frames, VecDeque::new());
        let stream = table.stream_by_id.get_mut(&1).expect("stream 1 stands");
        assert_eq!(stream.incoming.last_granted_byte_count, 70_000);
        stream.incoming.written_byte_count = 72_000;
        stream.incoming.last_granted_byte_count = 72_000;
        table
            .pending_control_frames
            .push_back(ForwardControlFrame::GrantWindow {
                stream_id: 1,
                written_byte_count: 72_000,
            });
    }
    engine
        .prepare_resume(
            claimed_generation,
            &build_stream_resume(vec![StreamResumeCount {
                stream_id: 1,
                written_byte_count: 0,
                received_byte_count: 0,
                is_open: true,
            }]),
        )
        .expect("the resume prepares");
    let table = lock_stream_table(&engine.shared_table);
    assert_eq!(
        table.pending_control_frames,
        VecDeque::from([ForwardControlFrame::GrantWindow {
            stream_id: 1,
            written_byte_count: 72_000,
        }])
    );
}

#[cfg(windows)]
#[test]
fn closing_a_split_named_pipe_ends_a_read_and_a_write_blocked_on_it() {
    let pipe_name = format!("koshi-forward-close-test-{}", std::process::id());
    let listener = crate::transport::Listener::bind(&pipe_name).expect("bind the pipe");
    let accept_thread = std::thread::spawn(move || listener.accept().expect("accept the caller"));
    let pipe_socket =
        crate::transport::connect_forward_pipe_stream(&pipe_name, Duration::from_secs(5))
            .expect("connect the pipe");
    let server_connection = accept_thread.join().expect("the accept finishes");
    let (mut reader_socket, mut writer_socket, socket_closer) =
        pipe_socket.split_for_workers().expect("the pipe splits");

    let (read_sender, read_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut read_buffer = [0u8; 16];
        let read_outcome = reader_socket
            .read(&mut read_buffer)
            .map_err(|read_error| read_error.kind());
        let _ = read_sender.send(read_outcome);
    });
    let (write_sender, write_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let chunk_bytes = vec![0u8; 64 * 1024];
        let write_error_kind = loop {
            if let Err(write_error) = writer_socket.write(&chunk_bytes) {
                break write_error.kind();
            }
        };
        let _ = write_sender.send(write_error_kind);
    });
    // Both threads get 300 ms to block on the pipe: the peer reads and
    // writes nothing.
    std::thread::sleep(Duration::from_millis(300));
    socket_closer.close();

    assert_eq!(
        read_receiver.recv_timeout(Duration::from_secs(5)),
        Ok(Ok(0))
    );
    assert_eq!(
        write_receiver.recv_timeout(Duration::from_secs(5)),
        Ok(io::ErrorKind::BrokenPipe)
    );
    drop(server_connection);
}

#[cfg(windows)]
#[test]
fn a_pausable_pipe_read_reports_the_end_when_the_other_end_closes() {
    let pipe_name = format!("koshi-forward-end-test-{}", std::process::id());
    let listener = crate::transport::Listener::bind(&pipe_name).expect("bind the pipe");
    let accept_thread = std::thread::spawn(move || listener.accept().expect("accept the caller"));
    let mut pipe_socket =
        crate::transport::connect_forward_pipe_stream(&pipe_name, Duration::from_secs(5))
            .expect("connect the pipe");
    let server_connection = accept_thread.join().expect("the accept finishes");
    drop(server_connection);
    let mut read_buffer = [0u8; 16];
    assert!(matches!(
        pipe_socket.read_pausable(&mut read_buffer),
        crate::forward_stream::stream_socket::PausableStepOutcome::Completed(0)
    ));
}

#[cfg(unix)]
#[test]
fn a_wrapped_carried_stream_takes_close_on_exec_back() {
    use std::os::fd::IntoRawFd;
    let (carried_end, _peer_end) = std::os::unix::net::UnixStream::pair().expect("the pair");
    let descriptor = carried_end.into_raw_fd();
    set_descriptor_close_on_exec(descriptor, false).expect("clear close-on-exec for the carry");
    let wrapped_socket = CarriedSocket::UnixStream {
        descriptor,
        socket_kind: CarriedSocketKind::Unix,
    }
    .wrap_stream_socket()
    .expect("the carried stream wraps");
    // SAFETY: `F_GETFD` reads no memory.
    let descriptor_flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    assert_eq!(descriptor_flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    drop(wrapped_socket);
}

#[cfg(unix)]
#[test]
fn a_carried_listening_socket_that_fails_stream_validation_is_closed() {
    use std::os::fd::IntoRawFd;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the listener");
    let mut queued_client = TcpStream::connect(listener.local_addr().expect("the address"))
        .expect("queue a connection on the listener");
    queued_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let descriptor = listener.into_raw_fd();
    let wrap_error = CarriedSocket::UnixStream {
        descriptor,
        socket_kind: CarriedSocketKind::Tcp,
    }
    .wrap_stream_socket()
    .expect_err("a listening socket does not wrap as a stream");
    assert_eq!(wrap_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        wrap_error.to_string(),
        "the socket listening state does not match the carried kind"
    );
    // A closed listener resets the connection still waiting in its queue.
    let mut read_buffer = [0u8; 1];
    let read_outcome = queued_client.read(&mut read_buffer);
    assert!(
        matches!(&read_outcome, Ok(0))
            || matches!(&read_outcome, Err(read_error) if read_error.kind() == io::ErrorKind::ConnectionReset),
        "the listener is closed, got {read_outcome:?}"
    );
}

#[cfg(unix)]
#[test]
fn an_import_closes_the_socket_of_a_stream_whose_bytes_do_not_decode() {
    use std::os::fd::IntoRawFd;
    let (carried_end, mut peer_end) = std::os::unix::net::UnixStream::pair().expect("the pair");
    peer_end
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let descriptor = carried_end.into_raw_fd();
    let carried = CarriedForwardConnection {
        role: ForwardStreamRole::Router,
        link_generation: 1,
        next_viewer_stream_id: 3,
        next_router_stream_id: 2,
        highest_viewer_open_stream_id: 1,
        highest_router_open_stream_id: 0,
        held_forwards: vec![(1, CarriedHeldForward::Listens)],
        streams: vec![CarriedForwardStream {
            stream_id: 1,
            forward_id: 1,
            kept_bytes_base64: "not base64!".to_string(),
            granted_byte_count: 0,
            read_byte_count: 0,
            has_seen_end_of_input: false,
            queued_bytes_base64: String::new(),
            written_byte_count: 0,
            last_granted_byte_count: 0,
            peer_end_byte_count: None,
            has_delivered_end: false,
            open_state: CarriedStreamOpenState::Open {
                socket: CarriedSocket::UnixStream {
                    descriptor,
                    socket_kind: CarriedSocketKind::Unix,
                },
            },
        }],
        dropped_stream_ids: Vec::new(),
    };
    let imported = ForwardStreamEngine::import_carried_connection(carried, connect_test_tcp_end)
        .expect("the connection imports");
    assert_eq!(imported.dropped_streams, vec![(1, 1)]);
    let mut end_buffer = [0u8; 1];
    assert_eq!(
        peer_end.read(&mut end_buffer).expect("read the peer end"),
        0
    );
}

/// Start an echo server on a loopback port: it echoes every chunk back
/// until end of input and hands back its port.
fn start_echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo listener");
    let echo_port = listener.local_addr().expect("the echo address").port();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut buffer = [0u8; 8192];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read_byte_count) => {
                    if stream.write_all(&buffer[..read_byte_count]).is_err() {
                        return;
                    }
                }
            }
        }
    });
    echo_port
}

#[test]
fn a_router_opened_stream_connects_on_the_viewer_and_carries_bytes() {
    let echo_port = start_echo_server();
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    router_engine.set_forward_control_handler(Arc::new(|_engine, ask| match ask {
        ForwardControlAskRequest::Register { listen_end, .. } => ForwardControlAnswer::Registered {
            forward_id: 7,
            bound_listen_end: listen_end,
        },
        ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
        ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
    }));
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
    let registration_id = viewer_engine
        .register_forward_entry(
            ForwardDirection::RouterListen,
            ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: echo_port,
            },
        )
        .expect("the registration id");
    assert_eq!(
        viewer_engine.wait_for_control_answer(registration_id),
        Some(ForwardControlAnswer::Registered {
            forward_id: 7,
            bound_listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
        })
    );
    let (viewer_socket_end, _viewer_program_end) = build_tcp_pair();
    let viewer_split_socket = split_stream_socket(StreamSocket::from_tcp_stream(viewer_socket_end))
        .expect("the socket splits");
    let Err(StreamOpenRefusal::NotReady { .. }) = viewer_engine.open_stream(viewer_split_socket, 7)
    else {
        panic!("the viewer opens no stream of a forward it connects for");
    };

    let (router_socket_end, mut program_end_stream) = build_tcp_pair();
    program_end_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let stream_id = open_test_stream(&router_engine, router_socket_end, 7);
    assert_eq!(stream_id, 2);
    wait_for_stream_open(&router_engine, stream_id);
    program_end_stream.write_all(b"ping").expect("write");
    let mut received_bytes = [0u8; 4];
    program_end_stream
        .read_exact(&mut received_bytes)
        .expect("read the echo");
    assert_eq!(&received_bytes, b"ping");
}

#[test]
fn a_viewer_open_with_an_even_id_ends_the_link_on_the_router() {
    let (router_engine, mut peer_writer, router_link_generation) =
        build_router_engine_with_raw_peer();
    peer_writer
        .send(&ForwardControlFrame::OpenStream {
            stream_id: 2,
            forward_id: 1,
        })
        .expect("send the open");
    router_engine.wait_for_link_drop(router_link_generation);
    assert!(!router_engine.is_link_live());
}

#[test]
fn a_stream_naming_an_unknown_forward_is_refused_and_the_link_stands() {
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let (peer_link_stream, router_link_stream) = build_tcp_pair();
    let (mut peer_reader, mut peer_writer) = build_link_halves(&peer_link_stream);
    let router_link_generation = claim_and_attach_link(&router_engine, &router_link_stream);
    peer_writer
        .send(&ForwardControlFrame::OpenStream {
            stream_id: 1,
            forward_id: 99,
        })
        .expect("send the open");
    peer_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let answer_frame = peer_reader
        .recv_message_or_binary::<ForwardControlFrame>()
        .expect("read the refusal");
    assert_eq!(
        answer_frame,
        ReceivedFrame::Message(ForwardControlFrame::StreamRefused {
            stream_id: 1,
            stream_refusal: StreamRefusal::UnknownForward,
        })
    );
    assert!(router_engine.is_link_live());
    router_engine.close_all();
    let _ = router_link_generation;
}

#[test]
fn a_registration_ask_is_answered_by_the_installed_handler() {
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    router_engine.set_forward_control_handler(Arc::new(|_engine, ask| match ask {
        ForwardControlAskRequest::Register { .. } => ForwardControlAnswer::Registered {
            forward_id: 9,
            bound_listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 3000,
            },
        },
        ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
        ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
    }));
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
    let registration_id = viewer_engine
        .register_forward_entry(
            ForwardDirection::RouterListen,
            ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 3000,
            },
        )
        .expect("the registration id");
    assert_eq!(
        viewer_engine.wait_for_control_answer(registration_id),
        Some(ForwardControlAnswer::Registered {
            forward_id: 9,
            bound_listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 3000,
            },
        })
    );
    assert!(router_engine.is_holding_forward(9));
    assert!(viewer_engine.is_holding_forward(9));
}

#[test]
fn a_forward_record_ended_frame_runs_the_installed_handler() {
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_tcp_end)
            .expect("the engine wake sockets create");
    let ended_forward_ids: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let ended_forward_ids_for_handler = Arc::clone(&ended_forward_ids);
    viewer_engine.set_forward_record_ended_handler(Arc::new(move |forward_id| {
        ended_forward_ids_for_handler
            .lock()
            .expect("the ended ids")
            .push(forward_id);
    }));
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
    router_engine.enqueue_control_frame(ForwardControlFrame::ForwardRecordEnded { forward_id: 42 });
    wait_until(|| *ended_forward_ids.lock().expect("the ended ids") == vec![42]);
}

#[test]
fn reset_streams_of_forward_ends_only_its_streams() {
    let engine_pair = build_engine_pair();
    register_test_forward(&engine_pair.viewer_engine, &engine_pair.router_harness, 2);
    let open_forward_stream = |forward_id: u64| {
        let (engine_end_stream, _program_end_stream) = build_tcp_pair();
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, forward_id)
    };
    let first_stream_id = open_forward_stream(1);
    let second_stream_id = open_forward_stream(2);
    wait_for_stream_open(&engine_pair.viewer_engine, first_stream_id);
    wait_for_stream_open(&engine_pair.viewer_engine, second_stream_id);
    assert_eq!(count_streams(&engine_pair.viewer_engine), 2);
    engine_pair.viewer_engine.reset_streams_of_forward(1);
    assert_eq!(count_streams(&engine_pair.viewer_engine), 1);
    let table = lock_stream_table(&engine_pair.viewer_engine.shared_table);
    assert!(table.stream_by_id.contains_key(&second_stream_id));
    assert!(!table.stream_by_id.contains_key(&first_stream_id));
}

#[test]
fn wait_for_change_returns_after_the_link_attaches() {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_tcp_end)
        .expect("the engine wake sockets create");
    let seen_change_count = engine.get_change_count();
    let (waiter_done_sender, waiter_done_receiver) = mpsc::channel::<()>();
    let waiter_engine = engine.clone();
    let waiter_thread = std::thread::spawn(move || {
        waiter_engine.wait_for_change(seen_change_count, &|| false);
        let _ = waiter_done_sender.send(());
    });
    let (link_stream, _peer_stream) = build_tcp_pair();
    claim_and_attach_link(&engine, &link_stream);
    assert_eq!(
        waiter_done_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(())
    );
    waiter_thread.join().expect("the waiter ends");
    assert_ne!(engine.get_change_count(), seen_change_count);
}

/// Read control frames from `peer_reader` until `is_wanted` accepts one,
/// skipping data frames and every other control frame.
fn read_control_frame_until(
    peer_reader: &mut FrameReader,
    is_wanted: impl Fn(&ForwardControlFrame) -> bool,
) -> ForwardControlFrame {
    peer_reader.set_deadline(Some(Instant::now() + ENGINE_TEST_WAIT_DURATION));
    loop {
        match peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the next frame")
        {
            ReceivedFrame::Message(control_frame) if is_wanted(&control_frame) => {
                return control_frame;
            }
            ReceivedFrame::Message(_) | ReceivedFrame::Binary(_) => {}
        }
    }
}

#[test]
fn an_open_for_a_forward_the_router_listens_for_is_refused_as_unknown() {
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    router_engine.set_forward_control_handler(Arc::new(|_engine, ask| match ask {
        ForwardControlAskRequest::Register { listen_end, .. } => ForwardControlAnswer::Registered {
            forward_id: 5,
            bound_listen_end: listen_end,
        },
        ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
        ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
    }));
    let (peer_link_stream, router_link_stream) = build_tcp_pair();
    let (mut peer_reader, mut peer_writer) = build_link_halves(&peer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
    peer_writer
        .send(&ForwardControlFrame::RegisterForward {
            registration_id: 1,
            direction: ForwardDirection::RouterListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
        })
        .expect("send the register ask");
    wait_until(|| router_engine.is_holding_forward(5));
    peer_writer
        .send(&ForwardControlFrame::OpenStream {
            stream_id: 1,
            forward_id: 5,
        })
        .expect("send the open");
    assert_eq!(
        read_control_frame_until(&mut peer_reader, |control_frame| matches!(
            control_frame,
            ForwardControlFrame::StreamRefused { .. }
        )),
        ForwardControlFrame::StreamRefused {
            stream_id: 1,
            stream_refusal: StreamRefusal::UnknownForward,
        }
    );
    assert!(router_engine.is_link_live());
    assert_eq!(count_streams(&router_engine), 0);
    router_engine.close_all();
}

#[test]
fn a_late_data_frame_for_a_closed_router_opened_stream_is_dropped_and_the_link_stands() {
    let connect_listener = TcpListener::bind("127.0.0.1:0").expect("bind the connect listener");
    let connect_port = connect_listener
        .local_addr()
        .expect("the connect listener address")
        .port();
    let mut raw_peer_pair = build_raw_peer_pair();
    let test_listen_end = ForwardListenEnd::Tcp {
        bind_address: None,
        port: 0,
    };
    let registration_id = raw_peer_pair
        .viewer_engine
        .register_forward_entry(
            ForwardDirection::RouterListen,
            test_listen_end.clone(),
            ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: connect_port,
            },
        )
        .expect("the registration id");
    read_control_frame_until(&mut raw_peer_pair.peer_reader, |control_frame| {
        matches!(control_frame, ForwardControlFrame::RegisterForward { .. })
    });
    raw_peer_pair
        .peer_writer
        .send(&ForwardControlFrame::ForwardRegistered {
            registration_id,
            forward_id: 2,
            bound_listen_end: test_listen_end.clone(),
        })
        .expect("answer the register ask");
    assert_eq!(
        raw_peer_pair
            .viewer_engine
            .wait_for_control_answer(registration_id),
        Some(ForwardControlAnswer::Registered {
            forward_id: 2,
            bound_listen_end: test_listen_end,
        })
    );
    for router_stream_id in [2u32, 4] {
        raw_peer_pair
            .peer_writer
            .send(&ForwardControlFrame::OpenStream {
                stream_id: router_stream_id,
                forward_id: 2,
            })
            .expect("send the router open");
        assert_eq!(
            read_control_frame_until(&mut raw_peer_pair.peer_reader, |control_frame| matches!(
                control_frame,
                ForwardControlFrame::StreamOpened { .. }
            )),
            ForwardControlFrame::StreamOpened {
                stream_id: router_stream_id
            }
        );
        if router_stream_id == 2 {
            raw_peer_pair
                .peer_writer
                .send(&ForwardControlFrame::ResetStream { stream_id: 2 })
                .expect("send the reset");
            wait_until(|| count_streams(&raw_peer_pair.viewer_engine) == 0);
            raw_peer_pair
                .peer_writer
                .send_binary_with_head(&build_forward_data_frame_head(2), b"late bytes")
                .expect("send the late data frame");
        }
    }
    assert!(raw_peer_pair.viewer_engine.is_link_live());
    assert_eq!(count_streams(&raw_peer_pair.viewer_engine), 1);
}

#[test]
fn a_record_ended_while_its_registration_runs_is_refused_and_never_held() {
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    router_engine.set_forward_control_handler(Arc::new(|engine, ask| match ask {
        ForwardControlAskRequest::Register { listen_end, .. } => {
            engine.end_held_forward(5);
            engine.enqueue_control_frame(ForwardControlFrame::ForwardRecordEnded { forward_id: 5 });
            ForwardControlAnswer::Registered {
                forward_id: 5,
                bound_listen_end: listen_end,
            }
        }
        ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
        ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
    }));
    let (peer_link_stream, router_link_stream) = build_tcp_pair();
    let (mut peer_reader, mut peer_writer) = build_link_halves(&peer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
    peer_writer
        .send(&ForwardControlFrame::RegisterForward {
            registration_id: 1,
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
        })
        .expect("send the register ask");
    assert_eq!(
        read_control_frame_until(&mut peer_reader, |_| true),
        ForwardControlFrame::ForwardRecordEnded { forward_id: 5 }
    );
    assert_eq!(
        read_control_frame_until(&mut peer_reader, |_| true),
        ForwardControlFrame::ForwardRegisterRefused {
            registration_id: 1,
            refusal: ForwardRegisterRefusal::RecordEndedDuringRegistration,
        }
    );
    assert!(!router_engine.is_holding_forward(5));
    let table = lock_stream_table(&router_engine.shared_table);
    assert_eq!(table.running_registration_count, 0);
    assert!(table.ended_forward_ids_during_registration.is_empty());
}

#[test]
fn ending_an_unheld_record_with_no_registration_running_notes_nothing() {
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    router_engine.end_held_forward(5);
    assert!(lock_stream_table(&router_engine.shared_table)
        .ended_forward_ids_during_registration
        .is_empty());
}

#[test]
fn a_held_record_ended_while_its_own_takeover_registers_is_refused_and_not_held_again() {
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    let register_count = Arc::new(AtomicUsize::new(0));
    let register_count_for_handler = Arc::clone(&register_count);
    router_engine.set_forward_control_handler(Arc::new(move |engine, ask| match ask {
        ForwardControlAskRequest::Register { listen_end, .. } => {
            if register_count_for_handler.fetch_add(1, Ordering::SeqCst) == 1 {
                engine.end_held_forward(5);
                engine.enqueue_control_frame(ForwardControlFrame::ForwardRecordEnded {
                    forward_id: 5,
                });
            }
            ForwardControlAnswer::Registered {
                forward_id: 5,
                bound_listen_end: listen_end,
            }
        }
        ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
        ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
    }));
    let (peer_link_stream, router_link_stream) = build_tcp_pair();
    let (mut peer_reader, mut peer_writer) = build_link_halves(&peer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
    let register_frame = |registration_id: u64| ForwardControlFrame::RegisterForward {
        registration_id,
        direction: ForwardDirection::RouterListen,
        listen_end: ForwardListenEnd::Tcp {
            bind_address: None,
            port: 3000,
        },
        connect_end: ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 4000,
        },
    };
    peer_writer
        .send(&register_frame(1))
        .expect("send the first register ask");
    assert_eq!(
        read_control_frame_until(&mut peer_reader, |_| true),
        ForwardControlFrame::ForwardRegistered {
            registration_id: 1,
            forward_id: 5,
            bound_listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 3000,
            },
        }
    );
    assert!(router_engine.is_holding_forward(5));
    peer_writer
        .send(&register_frame(2))
        .expect("send the takeover register ask");
    assert_eq!(
        read_control_frame_until(&mut peer_reader, |_| true),
        ForwardControlFrame::ForwardRecordEnded { forward_id: 5 }
    );
    assert_eq!(
        read_control_frame_until(&mut peer_reader, |_| true),
        ForwardControlFrame::ForwardRegisterRefused {
            registration_id: 2,
            refusal: ForwardRegisterRefusal::RecordEndedDuringRegistration,
        }
    );
    assert!(!router_engine.is_holding_forward(5));
    assert!(lock_stream_table(&router_engine.shared_table)
        .ended_forward_ids_during_registration
        .is_empty());
}

/// Deterministic pattern bytes for the pause and carry tests.
fn build_pattern_bytes(byte_count: usize, seed: u8) -> Vec<u8> {
    (0..byte_count)
        .map(|index| {
            ((index as u32)
                .wrapping_mul(31)
                .wrapping_add(u32::from(seed))
                % 251) as u8
        })
        .collect()
}

/// Read `stream` to its end, hashing as it goes.
/// Returns the hex digest and the byte count read.
fn spawn_hash_reader(mut stream: TcpStream) -> std::thread::JoinHandle<(String, usize)> {
    std::thread::spawn(move || {
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut total_byte_count: usize = 0;
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read_byte_count) => {
                    hasher.update(&buffer[..read_byte_count]);
                    total_byte_count += read_byte_count;
                }
                Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
                Err(read_error) => panic!("the hash reader stops: {read_error}"),
            }
        }
        (
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            total_byte_count,
        )
    })
}

/// Assert the outgoing invariant of stream 1 on `engine`: every byte read
/// past the peer's grant stands kept, and no other byte does.
fn assert_outgoing_count_invariant(engine: &ForwardStreamEngine) {
    let (granted_byte_count, read_byte_count, kept_byte_count) = outgoing_counts(engine, 1);
    assert_eq!(
        read_byte_count - granted_byte_count,
        kept_byte_count as u64,
        "read past the grant must equal the kept bytes"
    );
}

#[test]
fn pause_with_bytes_flowing_counts_every_byte() {
    let engine_pair = build_engine_pair();
    let viewer_program = open_viewer_stream(&engine_pair, 1);
    let router_program = engine_pair.router_program_end(1);
    let pattern_to_router = build_pattern_bytes(8 * 1024 * 1024, 7);
    let pattern_to_viewer = build_pattern_bytes(8 * 1024 * 1024, 19);

    let viewer_reader = spawn_hash_reader(
        viewer_program
            .try_clone()
            .expect("clone the viewer program end"),
    );
    let router_reader = spawn_hash_reader(
        router_program
            .try_clone()
            .expect("clone the router program end"),
    );
    let viewer_writer_program = viewer_program
        .try_clone()
        .expect("clone the viewer program end");
    let pattern_to_router_for_writer = pattern_to_router.clone();
    let viewer_writer = std::thread::spawn(move || {
        let mut writer = viewer_writer_program;
        writer
            .write_all(&pattern_to_router_for_writer)
            .expect("write to the router");
    });
    let router_writer_program = router_program
        .try_clone()
        .expect("clone the router program end");
    let pattern_to_viewer_for_writer = pattern_to_viewer.clone();
    let router_writer = std::thread::spawn(move || {
        let mut writer = router_writer_program;
        writer
            .write_all(&pattern_to_viewer_for_writer)
            .expect("write to the viewer");
    });

    for target_read_byte_count in [1024 * 1024u64, 4 * 1024 * 1024, 7 * 1024 * 1024] {
        wait_until(|| {
            outgoing_counts(&engine_pair.viewer_engine, 1).1 >= target_read_byte_count
                && outgoing_counts(&engine_pair.router_harness.engine, 1).1
                    >= target_read_byte_count
        });
        engine_pair.viewer_engine.pause_stream_socket_io();
        engine_pair.router_harness.engine.pause_stream_socket_io();
        assert!(lock_stream_table(&engine_pair.viewer_engine.shared_table).is_stream_io_paused);
        assert!(
            lock_stream_table(&engine_pair.router_harness.engine.shared_table).is_stream_io_paused
        );
        assert_outgoing_count_invariant(&engine_pair.viewer_engine);
        assert_outgoing_count_invariant(&engine_pair.router_harness.engine);
        engine_pair.viewer_engine.resume_stream_socket_io();
        engine_pair.router_harness.engine.resume_stream_socket_io();
        assert!(!lock_stream_table(&engine_pair.viewer_engine.shared_table).is_stream_io_paused);
        assert!(
            !lock_stream_table(&engine_pair.router_harness.engine.shared_table).is_stream_io_paused
        );
        engine_pair.cut_link();
        engine_pair.resume_after_cut();
    }

    viewer_writer.join().expect("the viewer writer ends");
    router_writer.join().expect("the router writer ends");
    wait_until(|| {
        let viewer_table = lock_stream_table(&engine_pair.viewer_engine.shared_table);
        let router_table = lock_stream_table(&engine_pair.router_harness.engine.shared_table);
        let viewer_stream = viewer_table.stream_by_id.get(&1);
        let router_stream = router_table.stream_by_id.get(&1);
        viewer_stream.is_some_and(|stream| stream.incoming.written_byte_count == 8 * 1024 * 1024)
            && router_stream
                .is_some_and(|stream| stream.incoming.written_byte_count == 8 * 1024 * 1024)
    });
    let viewer_table = lock_stream_table(&engine_pair.viewer_engine.shared_table);
    let viewer_stream = viewer_table
        .stream_by_id
        .get(&1)
        .expect("the viewer stream stands");
    assert_eq!(viewer_stream.outgoing.read_byte_count, 8 * 1024 * 1024);
    assert_eq!(
        viewer_stream.incoming.written_byte_count
            + viewer_stream.incoming.queued_bytes.len() as u64,
        8 * 1024 * 1024
    );
    drop(viewer_table);
    let router_table = lock_stream_table(&engine_pair.router_harness.engine.shared_table);
    let router_stream = router_table
        .stream_by_id
        .get(&1)
        .expect("the router stream stands");
    assert_eq!(router_stream.outgoing.read_byte_count, 8 * 1024 * 1024);
    assert_eq!(
        router_stream.incoming.written_byte_count
            + router_stream.incoming.queued_bytes.len() as u64,
        8 * 1024 * 1024
    );
    drop(router_table);
    viewer_program
        .shutdown(Shutdown::Write)
        .expect("end to the router");
    router_program
        .shutdown(Shutdown::Write)
        .expect("end to the viewer");
    let (router_digest, router_byte_count) = router_reader.join().expect("the router reader ends");
    let (viewer_digest, viewer_byte_count) = viewer_reader.join().expect("the viewer reader ends");
    assert_eq!(router_byte_count, pattern_to_router.len());
    assert_eq!(router_digest, sha256_hex(&pattern_to_router));
    assert_eq!(viewer_byte_count, pattern_to_viewer.len());
    assert_eq!(viewer_digest, sha256_hex(&pattern_to_viewer));
}

/// `carried` with every stream descriptor replaced by a duplicate of it.
/// The import then owns numbers of its own, and the old engine closes its
/// originals.
#[cfg(unix)]
fn duplicate_carried_stream_descriptors(
    mut carried: CarriedForwardConnection,
) -> CarriedForwardConnection {
    for stream in &mut carried.streams {
        let carried_socket = match &mut stream.open_state {
            CarriedStreamOpenState::PendingOpen { socket }
            | CarriedStreamOpenState::Open { socket } => socket,
            CarriedStreamOpenState::Connecting => continue,
        };
        if let CarriedSocket::UnixStream { descriptor, .. } = carried_socket {
            // SAFETY: `dup` returns a new descriptor for the same open
            // file, or -1 on failure.
            let duplicated_descriptor = unsafe { libc::dup(*descriptor) };
            assert!(
                duplicated_descriptor >= 0,
                "the carried descriptor duplicates"
            );
            *descriptor = duplicated_descriptor;
        }
    }
    carried
}

#[test]
fn export_then_import_resumes_with_the_same_sha256() {
    let engine_pair = build_engine_pair();
    let viewer_program = open_viewer_stream(&engine_pair, 1);
    let router_program = engine_pair.router_program_end(1);
    let pattern_to_router = build_pattern_bytes(4 * 1024 * 1024, 41);
    let pattern_to_viewer = build_pattern_bytes(4 * 1024 * 1024, 97);

    let viewer_reader = spawn_hash_reader(
        viewer_program
            .try_clone()
            .expect("clone the viewer program end"),
    );
    let router_reader = spawn_hash_reader(
        router_program
            .try_clone()
            .expect("clone the router program end"),
    );
    let viewer_writer_program = viewer_program
        .try_clone()
        .expect("clone the viewer program end");
    let pattern_to_router_for_writer = pattern_to_router.clone();
    // Each writer sends its last MiB and its end after the cut, so the stream
    // stays open until then.
    let (viewer_cut_sender, viewer_cut_receiver) = std::sync::mpsc::channel::<()>();
    let (router_cut_sender, router_cut_receiver) = std::sync::mpsc::channel::<()>();
    let viewer_writer = std::thread::spawn(move || {
        let mut writer = viewer_writer_program;
        let (first_bytes, last_bytes) = pattern_to_router_for_writer.split_at(3 * 1024 * 1024);
        writer.write_all(first_bytes).expect("write to the router");
        viewer_cut_receiver.recv().expect("the link is cut");
        writer.write_all(last_bytes).expect("write to the router");
        writer.shutdown(Shutdown::Write).expect("end to the router");
    });
    let router_writer_program = router_program
        .try_clone()
        .expect("clone the router program end");
    let pattern_to_viewer_for_writer = pattern_to_viewer.clone();
    let router_writer = std::thread::spawn(move || {
        let mut writer = router_writer_program;
        let (first_bytes, last_bytes) = pattern_to_viewer_for_writer.split_at(3 * 1024 * 1024);
        writer.write_all(first_bytes).expect("write to the viewer");
        router_cut_receiver.recv().expect("the link is cut");
        writer.write_all(last_bytes).expect("write to the viewer");
        writer.shutdown(Shutdown::Write).expect("end to the viewer");
    });

    wait_until(|| {
        [
            &engine_pair.viewer_engine,
            &engine_pair.router_harness.engine,
        ]
        .iter()
        .all(|engine| {
            lock_stream_table(&engine.shared_table)
                .stream_by_id
                .get(&1)
                .is_some_and(|stream| stream.outgoing.read_byte_count >= 1024 * 1024)
        })
    });
    let old_router_engine = engine_pair.router_harness.engine.clone();
    old_router_engine.pause_stream_socket_io();
    engine_pair.cut_link();
    engine_pair.wait_for_router_link_drop();
    viewer_cut_sender.send(()).expect("the viewer writer waits");
    router_cut_sender.send(()).expect("the router writer waits");
    let carried = old_router_engine
        .export_carried_connection(std::process::id())
        .expect("the paused router engine exports");
    assert_eq!(carried.dropped_stream_ids, Vec::<u32>::new());
    assert_eq!(carried.streams.len(), 1);
    assert_eq!(carried.streams[0].stream_id, 1);
    assert_eq!(carried.streams[0].forward_id, 1);
    let viewer_engine = engine_pair.viewer_engine.clone();
    #[cfg(unix)]
    let carried = duplicate_carried_stream_descriptors(carried);

    let imported = ForwardStreamEngine::import_carried_connection(carried, connect_test_tcp_end)
        .expect("the carried connection imports");
    assert_eq!(imported.dropped_streams, Vec::<(u32, u64)>::new());
    let new_router_engine = imported.engine;
    assert!(!lock_stream_table(&new_router_engine.shared_table).is_stream_io_paused);

    viewer_engine.wait_for_link_drop(1);
    let viewer_claimed_generation = viewer_engine
        .claim_link_generation()
        .expect("the viewer claims");
    let router_claimed_generation = new_router_engine
        .claim_link_generation()
        .expect("the imported router claims");
    let viewer_stream_resume = viewer_engine
        .take_stream_resume(viewer_claimed_generation)
        .expect("the viewer counts");
    new_router_engine
        .prepare_resume(router_claimed_generation, &viewer_stream_resume)
        .expect("the imported router prepares");
    let router_stream_resume = new_router_engine
        .take_stream_resume(router_claimed_generation)
        .expect("the imported router counts");
    viewer_engine
        .prepare_resume(viewer_claimed_generation, &router_stream_resume)
        .expect("the viewer prepares");
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let (viewer_reader_half, viewer_writer_half) = build_link_halves(&viewer_link_stream);
    viewer_engine
        .attach_link(
            viewer_claimed_generation,
            viewer_reader_half,
            viewer_writer_half,
        )
        .expect("the viewer link attaches");
    let (router_reader_half, router_writer_half) = build_link_halves(&router_link_stream);
    new_router_engine
        .attach_link(
            router_claimed_generation,
            router_reader_half,
            router_writer_half,
        )
        .expect("the imported router link attaches");

    viewer_writer.join().expect("the viewer writer ends");
    router_writer.join().expect("the router writer ends");
    let (router_digest, router_byte_count) = router_reader.join().expect("the router reader ends");
    let (viewer_digest, viewer_byte_count) = viewer_reader.join().expect("the viewer reader ends");
    assert_eq!(router_byte_count, pattern_to_router.len());
    assert_eq!(router_digest, sha256_hex(&pattern_to_router));
    assert_eq!(viewer_byte_count, pattern_to_viewer.len());
    assert_eq!(viewer_digest, sha256_hex(&pattern_to_viewer));
    assert_eq!(new_router_engine.get_link_end_reason(), None);
}

#[test]
fn a_pending_open_carried_across_an_export_is_sent_again_and_carries_its_bytes() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let mut program_end_stream = open_unanswered_raw_stream(&mut raw_peer_pair);
    program_end_stream
        .write_all(b"carried before its answer")
        .expect("write while the open waits");
    let RawPeerPair {
        viewer_engine: old_viewer_engine,
        viewer_link_generation,
        peer_reader,
        peer_writer,
    } = raw_peer_pair;
    drop(peer_reader);
    drop(peer_writer);
    old_viewer_engine.wait_for_link_drop(viewer_link_generation);
    old_viewer_engine.pause_stream_socket_io();
    let carried = old_viewer_engine
        .export_carried_connection(std::process::id())
        .expect("the paused engine exports");
    assert_eq!(carried.dropped_stream_ids, Vec::<u32>::new());
    assert_eq!(carried.streams.len(), 1);
    assert!(matches!(
        carried.streams[0].open_state,
        CarriedStreamOpenState::PendingOpen { .. }
    ));
    #[cfg(unix)]
    let carried = duplicate_carried_stream_descriptors(carried);
    let imported = ForwardStreamEngine::import_carried_connection(carried, connect_test_tcp_end)
        .expect("the carried connection imports");
    assert_eq!(imported.dropped_streams, Vec::<(u32, u64)>::new());
    let new_viewer_engine = imported.engine;
    assert_eq!(
        stream_open_state(&new_viewer_engine, 1),
        Some(StreamOpenState::PendingOpen)
    );

    let claimed_generation = new_viewer_engine
        .claim_link_generation()
        .expect("the imported engine claims");
    new_viewer_engine
        .take_stream_resume(claimed_generation)
        .expect("the imported engine takes its stream resume");
    new_viewer_engine
        .prepare_resume(claimed_generation, &build_stream_resume(Vec::new()))
        .expect("the imported engine prepares");
    let (viewer_link_stream, peer_link_stream) = build_tcp_pair();
    let (viewer_reader, viewer_writer) = build_link_halves(&viewer_link_stream);
    new_viewer_engine
        .attach_link(claimed_generation, viewer_reader, viewer_writer)
        .expect("the imported link attaches");
    let (mut peer_reader, mut peer_writer) = build_link_halves(&peer_link_stream);
    peer_reader.set_deadline(Some(Instant::now() + ENGINE_TEST_WAIT_DURATION));
    assert_eq!(
        peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the first frame on the new link"),
        ReceivedFrame::Message(ForwardControlFrame::OpenStream {
            stream_id: 1,
            forward_id: 1,
        })
    );
    peer_writer
        .send(&ForwardControlFrame::StreamOpened { stream_id: 1 })
        .expect("answer the open");
    let mut received_bytes: Vec<u8> = Vec::new();
    while received_bytes.len() < b"carried before its answer".len() {
        match peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the new link")
        {
            ReceivedFrame::Message(_) => {}
            ReceivedFrame::Binary(frame_payload) => {
                if frame_payload.is_empty() {
                    continue;
                }
                let data_frame = decode_forward_data_frame(frame_payload).expect("a data frame");
                received_bytes.extend_from_slice(data_frame.get_data_bytes());
            }
        }
    }
    assert_eq!(received_bytes, b"carried before its answer".to_vec());
}

#[test]
fn a_socket_handed_to_a_connecting_stream_during_a_pause_stays_in_its_entry_and_exports_as_open() {
    let engine_pair = build_engine_pair_with(None, true);
    let (engine_end_stream, _viewer_program) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    wait_until(|| {
        let router_table = lock_stream_table(&engine_pair.router_harness.engine.shared_table);
        router_table
            .stream_by_id
            .get(&1)
            .is_some_and(|stream| stream.open_state == StreamOpenState::Connecting)
            && router_table.connect_queue.is_empty()
    });
    let router_engine = engine_pair.router_harness.engine.clone();
    router_engine.pause_stream_socket_io();
    let (connected_stream, _program_end) = build_tcp_pair();
    assert!(router_engine.set_stream_socket(1, StreamSocket::from_tcp_stream(connected_stream)));
    {
        let router_table = lock_stream_table(&router_engine.shared_table);
        assert_eq!(router_table.live_stream_worker_count, 0);
        let stream = router_table
            .stream_by_id
            .get(&1)
            .expect("the stream stands");
        assert_eq!(stream.open_state, StreamOpenState::Open);
        assert!(stream.paused_reader_socket.is_some());
        assert!(stream.paused_writer_socket.is_some());
    }
    let carried = router_engine
        .export_carried_connection(std::process::id())
        .expect("the paused router engine exports");
    router_engine.close_all();
    assert_eq!(carried.dropped_stream_ids, Vec::<u32>::new());
    assert_eq!(carried.streams.len(), 1);
    assert!(matches!(
        carried.streams[0].open_state,
        CarriedStreamOpenState::Open { .. }
    ));
}

#[test]
fn a_connecting_stream_carried_across_an_export_connects_again_and_carries_bytes() {
    let engine_pair = build_engine_pair_with(None, true);
    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    viewer_program
        .write_all(b"written while connecting")
        .expect("write while the router connects");
    // The old engine's connect worker has taken the stream from its queue:
    // its held connect goes on after the close below, and the closed engine
    // drops that socket.
    wait_until(|| {
        let router_table = lock_stream_table(&engine_pair.router_harness.engine.shared_table);
        router_table
            .stream_by_id
            .get(&1)
            .is_some_and(|stream| stream.open_state == StreamOpenState::Connecting)
            && router_table.connect_queue.is_empty()
    });
    let old_router_engine = engine_pair.router_harness.engine.clone();
    old_router_engine.pause_stream_socket_io();
    engine_pair.cut_link();
    let carried = old_router_engine
        .export_carried_connection(std::process::id())
        .expect("the paused router engine exports");
    old_router_engine.close_all();
    assert_eq!(carried.dropped_stream_ids, Vec::<u32>::new());
    assert_eq!(carried.streams.len(), 1);
    assert_eq!(
        carried.streams[0].open_state,
        CarriedStreamOpenState::Connecting
    );
    let imported = ForwardStreamEngine::import_carried_connection(carried, connect_test_tcp_end)
        .expect("the carried connection imports");
    assert_eq!(imported.dropped_streams, Vec::<(u32, u64)>::new());
    let new_router_engine = imported.engine;
    assert_eq!(
        stream_open_state(&new_router_engine, 1),
        Some(StreamOpenState::Connecting)
    );
    engine_pair.router_harness.release_held_connects();

    let viewer_engine = engine_pair.viewer_engine.clone();
    engine_pair.wait_for_viewer_link_drop();
    let viewer_claimed_generation = viewer_engine
        .claim_link_generation()
        .expect("the viewer claims");
    let router_claimed_generation = new_router_engine
        .claim_link_generation()
        .expect("the imported router claims");
    let viewer_stream_resume = viewer_engine
        .take_stream_resume(viewer_claimed_generation)
        .expect("the viewer takes its stream resume");
    new_router_engine
        .prepare_resume(router_claimed_generation, &viewer_stream_resume)
        .expect("the imported router prepares");
    let router_stream_resume = new_router_engine
        .take_stream_resume(router_claimed_generation)
        .expect("the imported router takes its stream resume");
    viewer_engine
        .prepare_resume(viewer_claimed_generation, &router_stream_resume)
        .expect("the viewer prepares");
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let (viewer_reader_half, viewer_writer_half) = build_link_halves(&viewer_link_stream);
    viewer_engine
        .attach_link(
            viewer_claimed_generation,
            viewer_reader_half,
            viewer_writer_half,
        )
        .expect("the viewer link attaches");
    let (router_reader_half, router_writer_half) = build_link_halves(&router_link_stream);
    new_router_engine
        .attach_link(
            router_claimed_generation,
            router_reader_half,
            router_writer_half,
        )
        .expect("the imported router link attaches");
    wait_for_stream_open(&viewer_engine, 1);

    // The closed old engine drops the socket its own connect returns; that
    // program end reads end of input. The imported engine's program end
    // carries the bytes.
    wait_until(|| {
        engine_pair
            .router_harness
            .accepted_program_ends
            .lock()
            .expect("the accepted program ends")
            .len()
            == 2
    });
    let program_ends: Vec<TcpStream> = engine_pair
        .router_harness
        .accepted_program_ends
        .lock()
        .expect("the accepted program ends")
        .iter()
        .map(|program_end| program_end.try_clone().expect("clone the program end"))
        .collect();
    let mut received_payloads: Vec<Vec<u8>> = Vec::new();
    for mut program_end in program_ends {
        program_end
            .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
            .expect("set the read timeout");
        let mut received_bytes: Vec<u8> = Vec::new();
        let mut read_buffer = [0u8; 64];
        while received_bytes.len() < b"written while connecting".len() {
            let read_byte_count = program_end
                .read(&mut read_buffer)
                .expect("read the program end");
            if read_byte_count == 0 {
                break;
            }
            received_bytes.extend_from_slice(&read_buffer[..read_byte_count]);
        }
        received_payloads.push(received_bytes);
    }
    received_payloads.sort();
    assert_eq!(
        received_payloads,
        vec![Vec::new(), b"written while connecting".to_vec()]
    );
}

#[test]
fn the_end_reaches_a_program_that_ended_first_while_another_handle_holds_the_socket() {
    let engine_pair = build_engine_pair();
    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    viewer_program
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let engine_end_extra_handle = engine_end_stream.try_clone().expect("clone the engine end");
    let opened_stream_id = open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1);
    assert_eq!(opened_stream_id, 1);
    wait_for_stream_open(&engine_pair.viewer_engine, 1);
    let mut router_program = engine_pair.router_program_end(1);

    viewer_program
        .shutdown(Shutdown::Write)
        .expect("end toward the router");
    let mut router_received_bytes = Vec::new();
    router_program
        .read_to_end(&mut router_received_bytes)
        .expect("the router program reads the end");
    assert_eq!(router_received_bytes, Vec::<u8>::new());

    router_program
        .write_all(b"the last bytes")
        .expect("write toward the viewer");
    router_program
        .shutdown(Shutdown::Write)
        .expect("end toward the viewer");
    let mut viewer_received_bytes = Vec::new();
    viewer_program
        .read_to_end(&mut viewer_received_bytes)
        .expect("the viewer program reads the end");
    assert_eq!(viewer_received_bytes, b"the last bytes".to_vec());
    drop(engine_end_extra_handle);
}

#[test]
fn resume_after_pause_without_export_keeps_streaming() {
    let engine_pair = build_engine_pair();
    let viewer_program = open_viewer_stream(&engine_pair, 1);
    let router_program = engine_pair.router_program_end(1);
    let pattern = build_pattern_bytes(2 * 1024 * 1024, 3);
    let reader = spawn_hash_reader(
        router_program
            .try_clone()
            .expect("clone the router program end"),
    );
    let writer_program = viewer_program
        .try_clone()
        .expect("clone the viewer program end");
    let pattern_for_writer = pattern.clone();
    let writer = std::thread::spawn(move || {
        let mut writer_stream = writer_program;
        writer_stream.write_all(&pattern_for_writer).expect("write");
        writer_stream.shutdown(Shutdown::Write).expect("end");
    });
    wait_until(|| outgoing_counts(&engine_pair.viewer_engine, 1).1 >= 512 * 1024);
    engine_pair.viewer_engine.pause_stream_socket_io();
    assert!(lock_stream_table(&engine_pair.viewer_engine.shared_table).is_stream_io_paused);
    assert_outgoing_count_invariant(&engine_pair.viewer_engine);
    engine_pair.viewer_engine.resume_stream_socket_io();
    assert!(!lock_stream_table(&engine_pair.viewer_engine.shared_table).is_stream_io_paused);
    engine_pair.cut_link();
    engine_pair.resume_after_cut();
    writer.join().expect("the writer ends");
    let (digest, byte_count) = reader.join().expect("the reader ends");
    assert_eq!(byte_count, pattern.len());
    assert_eq!(digest, sha256_hex(&pattern));
}

#[test]
fn a_pending_open_stays_through_the_pause_and_opens_after_the_return() {
    let engine_pair = build_engine_pair_with(None, true);
    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    let opened_stream_id = open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1);
    assert_eq!(opened_stream_id, 1);
    viewer_program
        .write_all(b"held through the pause")
        .expect("write while the open waits");
    engine_pair.viewer_engine.pause_stream_socket_io();
    assert!(lock_stream_table(&engine_pair.viewer_engine.shared_table).is_stream_io_paused);
    assert_eq!(
        stream_open_state(&engine_pair.viewer_engine, 1),
        Some(StreamOpenState::PendingOpen)
    );
    engine_pair.viewer_engine.resume_stream_socket_io();
    assert!(!lock_stream_table(&engine_pair.viewer_engine.shared_table).is_stream_io_paused);
    engine_pair.cut_link();
    engine_pair.router_harness.release_held_connects();
    engine_pair.resume_after_cut();
    wait_for_stream_open(&engine_pair.viewer_engine, 1);
    let mut router_program = engine_pair.router_program_end(1);
    let mut received_bytes = [0u8; 22];
    router_program
        .read_exact(&mut received_bytes)
        .expect("read the bytes written while the open waited");
    assert_eq!(&received_bytes, b"held through the pause");
}

#[test]
fn a_stream_the_router_opens_during_the_return_opens_without_a_second_answer() {
    let engine_pair = build_engine_pair_with(None, true);
    let (engine_end_stream, mut viewer_program) = build_tcp_pair();
    assert_eq!(
        open_test_stream(&engine_pair.viewer_engine, engine_end_stream, 1),
        1
    );
    wait_until(|| {
        stream_open_state(&engine_pair.router_harness.engine, 1)
            == Some(StreamOpenState::Connecting)
    });
    engine_pair.cut_link();
    engine_pair.wait_for_viewer_link_drop();
    engine_pair.wait_for_router_link_drop();
    let router_claimed_generation = engine_pair
        .router_harness
        .engine
        .claim_link_generation()
        .expect("the router claims a generation");
    // The connect finishes after the claim: its opened answer waits in the
    // router's control queue.
    engine_pair.router_harness.release_held_connects();
    wait_until(|| {
        stream_open_state(&engine_pair.router_harness.engine, 1) == Some(StreamOpenState::Open)
    });
    let viewer_claimed_generation = engine_pair
        .viewer_engine
        .claim_link_generation()
        .expect("the viewer claims a generation");
    let viewer_stream_resume = engine_pair
        .viewer_engine
        .take_stream_resume(viewer_claimed_generation)
        .expect("the viewer takes its stream resume");
    engine_pair
        .router_harness
        .engine
        .prepare_resume(router_claimed_generation, &viewer_stream_resume)
        .expect("the router prepares the resume");
    let router_stream_resume = engine_pair
        .router_harness
        .engine
        .take_stream_resume(router_claimed_generation)
        .expect("the router takes its stream resume");
    engine_pair
        .viewer_engine
        .prepare_resume(viewer_claimed_generation, &router_stream_resume)
        .expect("the viewer prepares the resume");
    engine_pair.attach_fresh_link(viewer_claimed_generation, router_claimed_generation);
    wait_for_stream_open(&engine_pair.viewer_engine, 1);
    let mut router_program = engine_pair.router_program_end(1);
    viewer_program
        .write_all(b"after the return")
        .expect("write after the return");
    let mut received_bytes = [0u8; 16];
    router_program
        .read_exact(&mut received_bytes)
        .expect("read the bytes written after the return");
    assert_eq!(&received_bytes, b"after the return");
    assert_eq!(engine_pair.viewer_engine.get_link_end_reason(), None);
}

#[cfg(unix)]
#[test]
fn an_import_refuses_a_descriptor_that_is_not_a_stream_socket() {
    use std::os::fd::AsRawFd;
    let mut pipe_descriptors = [0i32; 2];
    // SAFETY: `pipe_descriptors` is a writable pair of descriptor places.
    let pipe_result = unsafe { libc::pipe(pipe_descriptors.as_mut_ptr()) };
    assert_eq!(pipe_result, 0, "the pipe opens");
    let (pipe_read_descriptor, pipe_write_descriptor) = (pipe_descriptors[0], pipe_descriptors[1]);
    let carried = CarriedForwardConnection {
        role: ForwardStreamRole::Router,
        link_generation: 3,
        next_viewer_stream_id: 3,
        next_router_stream_id: 2,
        highest_viewer_open_stream_id: 1,
        highest_router_open_stream_id: 0,
        held_forwards: Vec::new(),
        streams: vec![CarriedForwardStream {
            stream_id: 1,
            forward_id: 1,
            kept_bytes_base64: String::new(),
            granted_byte_count: 0,
            read_byte_count: 0,
            has_seen_end_of_input: false,
            queued_bytes_base64: String::new(),
            written_byte_count: 0,
            last_granted_byte_count: 0,
            peer_end_byte_count: None,
            has_delivered_end: false,
            open_state: CarriedStreamOpenState::Open {
                socket: CarriedSocket::UnixStream {
                    descriptor: pipe_read_descriptor,
                    socket_kind: crate::forward_stream::CarriedSocketKind::Tcp,
                },
            },
        }],
        dropped_stream_ids: Vec::new(),
    };
    let imported = ForwardStreamEngine::import_carried_connection(carried, connect_test_tcp_end)
        .expect("the carried connection imports");
    assert_eq!(imported.dropped_streams, vec![(1, 1)]);
    let table = lock_stream_table(&imported.engine.shared_table);
    assert_eq!(table.stream_by_id.len(), 0);
    drop(table);
    // SAFETY: the write end is still ours to close.
    unsafe {
        libc::close(pipe_write_descriptor);
    }
    let _ = pipe_read_descriptor.as_raw_fd();
}

#[test]
fn closing_the_halves_after_the_peer_shut_its_write_side_ends_a_blocked_write() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the listener binds");
    let peer_stream =
        TcpStream::connect(listener.local_addr().expect("the address")).expect("the peer connects");
    let (served_stream, _) = listener.accept().expect("the listener accepts");
    let (mut reader_socket, mut writer_socket, halves_closer) =
        StreamSocket::from_tcp_stream(served_stream)
            .split_into_halves()
            .expect("the socket splits");
    let written_byte_count = Arc::new(AtomicU64::new(0));
    let writer_byte_count = Arc::clone(&written_byte_count);
    let (write_ended_sender, write_ended_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let chunk_bytes = [b'x'; 4096];
        while let Ok(chunk_byte_count) = writer_socket.write(&chunk_bytes) {
            writer_byte_count.fetch_add(chunk_byte_count as u64, Ordering::SeqCst);
        }
        let _ = write_ended_sender.send(());
    });
    // The writer stands blocked once its byte count holds still for 500 ms.
    let mut previous_byte_count = u64::MAX;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let current_byte_count = written_byte_count.load(Ordering::SeqCst);
        if current_byte_count == previous_byte_count && current_byte_count > 0 {
            break;
        }
        previous_byte_count = current_byte_count;
    }
    peer_stream
        .shutdown(Shutdown::Write)
        .expect("the peer shuts its write side");
    let mut read_bytes = [0u8; 16];
    assert_eq!(
        reader_socket.read(&mut read_bytes).expect("the read ends"),
        0
    );
    halves_closer.close();
    assert_eq!(
        write_ended_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(())
    );
    drop(peer_stream);
}

#[test]
fn loopback_urls_name_their_port() {
    assert_eq!(
        find_loopback_url_port("http://localhost:5173/app"),
        Some(5173)
    );
    assert_eq!(
        find_loopback_url_port("http://127.0.0.1:38121/oauth"),
        Some(38121)
    );
    assert_eq!(find_loopback_url_port("http://[::1]:3000/"), Some(3000));
    assert_eq!(
        find_loopback_url_port("https://localhost/callback"),
        Some(443)
    );
    assert_eq!(find_loopback_url_port("http://localhost/"), Some(80));
}

#[test]
fn a_loopback_url_takes_another_port() {
    for (url_text, moved_url) in [
        ("http://localhost:5173/app", "http://localhost:5174/app"),
        (
            "http://localhost/x?next=a:1",
            "http://localhost:5174/x?next=a:1",
        ),
        ("https://127.0.0.1", "https://127.0.0.1:5174"),
        ("http://[::1]:3000/", "http://[::1]:5174/"),
        ("http://[::1]#top", "http://[::1]:5174#top"),
        (
            "http://user:secret@localhost/",
            "http://user:secret@localhost:5174/",
        ),
        ("HTTP://LocalHost:80", "HTTP://LocalHost:5174"),
    ] {
        assert_eq!(
            replace_loopback_url_port(url_text, 5174).as_deref(),
            Some(moved_url),
            "{url_text}"
        );
    }
    assert_eq!(
        replace_loopback_url_port("http://example.com:5173/", 5174),
        None
    );
}

#[test]
fn non_loopback_urls_name_no_port() {
    assert_eq!(find_loopback_url_port("https://example.com:5173/"), None);
    assert_eq!(find_loopback_url_port("ftp://localhost:21/"), None);
    assert_eq!(find_loopback_url_port("http://128.0.0.1:5173/"), None);
    assert_eq!(find_loopback_url_port("localhost:5173"), None);
    assert_eq!(find_loopback_url_port("http://127.5.0.9:8080/"), None);
    assert_eq!(find_loopback_url_port("http://localhost:0/"), None);
}

#[cfg(unix)]
#[test]
fn a_stream_socket_read_waits_past_the_read_timeout_of_the_socket() {
    let (tcp_stream, tcp_peer) = build_tcp_pair();
    tcp_stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .expect("set the TCP read timeout");
    let (unix_stream, unix_peer) =
        std::os::unix::net::UnixStream::pair().expect("a Unix socket pair");
    unix_stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .expect("set the Unix read timeout");

    for (mut stream_socket, mut peer_socket) in [
        (
            StreamSocket::from_tcp_stream(tcp_stream),
            StreamSocket::from_tcp_stream(tcp_peer),
        ),
        (
            StreamSocket::from_unix_stream(unix_stream),
            StreamSocket::from_unix_stream(unix_peer),
        ),
    ] {
        let sending_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            peer_socket
                .write_all(b"late")
                .expect("the late bytes are sent");
            peer_socket
                .shutdown_write()
                .expect("the peer ends its write direction");
            peer_socket
        });

        let mut read_bytes = Vec::new();
        stream_socket
            .read_to_end(&mut read_bytes)
            .expect("the late bytes and the end are read");

        assert_eq!(read_bytes, b"late");
        drop(sending_thread.join().expect("the sending thread ends"));
    }
}
