//! Tests for the forward stream codec: the control frames, the connect
//! ends, the refusal classification, and the data frame decoder.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use sha2::{Digest, Sha256};

use super::*;
use crate::remote_wire::StreamWrittenByteCount;
use crate::transport::{build_frame_halves, Deadlined, FrameReader, FrameWriter, ReceivedFrame};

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
            connect_end: ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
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
        ForwardControlFrame::Goodbye,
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
const ENGINE_TEST_WAIT_DURATION: Duration = Duration::from_secs(15);

/// One TCP half with deadlines, for the framed link halves.
struct TcpHalf {
    stream: TcpStream,
}

impl Read for TcpHalf {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }
}

impl Write for TcpHalf {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Deadlined for TcpHalf {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        let timeout_duration = deadline.map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        let _ = self.stream.set_read_timeout(timeout_duration);
        let _ = self.stream.set_write_timeout(timeout_duration);
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        let _ = self.stream.set_read_timeout(idle_timeout);
        let _ = self.stream.set_write_timeout(idle_timeout);
    }
}

/// A connected TCP pair on the loopback interface.
fn build_tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let client_stream = TcpStream::connect(listener_address).expect("connect the pair");
    let (server_stream, _) = listener.accept().expect("accept the pair");
    (client_stream, server_stream)
}

/// Framed halves over one end of a TCP pair.
fn build_link_halves(stream: &TcpStream) -> (FrameReader, FrameWriter) {
    let reader_stream = stream.try_clone().expect("clone the link reader end");
    let writer_stream = stream.try_clone().expect("clone the link writer end");
    build_frame_halves(
        Box::new(TcpHalf {
            stream: reader_stream,
        }),
        Box::new(TcpHalf {
            stream: writer_stream,
        }),
    )
}

/// The router side of a test: an engine plus the program ends its connect
/// handler hands out per stream.
struct RouterHarness {
    engine: ForwardStreamEngine,
    program_ends: Arc<Mutex<HashMap<u32, TcpStream>>>,
}

fn build_router_harness(
    stream_refusal: Option<StreamRefusal>,
    connect_delay_duration: Duration,
) -> RouterHarness {
    let program_ends: Arc<Mutex<HashMap<u32, TcpStream>>> = Arc::new(Mutex::new(HashMap::new()));
    let engine_slot: Arc<Mutex<Option<ForwardStreamEngine>>> = Arc::new(Mutex::new(None));
    let handler_program_ends = Arc::clone(&program_ends);
    let handler_engine_slot = Arc::clone(&engine_slot);
    let open_stream_handler = Arc::new(move |stream_id: u32, _connect_end: ForwardConnectEnd| {
        let handler_program_ends = Arc::clone(&handler_program_ends);
        let handler_engine_slot = Arc::clone(&handler_engine_slot);
        std::thread::spawn(move || {
            if !connect_delay_duration.is_zero() {
                std::thread::sleep(connect_delay_duration);
            }
            let engine = handler_engine_slot
                .lock()
                .expect("the engine slot")
                .clone()
                .expect("the router engine stands");
            if let Some(stream_refusal) = stream_refusal {
                engine.refuse_stream(stream_id, stream_refusal);
                return;
            }
            let (engine_end_stream, program_end_stream) = build_tcp_pair();
            handler_program_ends
                .lock()
                .expect("the program ends")
                .insert(stream_id, program_end_stream);
            engine.set_stream_socket(stream_id, StreamSocket::from_tcp_stream(engine_end_stream));
        });
    });
    let engine = ForwardStreamEngine::new(ForwardStreamRole::Router, Some(open_stream_handler));
    *engine_slot.lock().expect("the engine slot") = Some(engine.clone());
    RouterHarness {
        engine,
        program_ends,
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
    build_engine_pair_with(None, Duration::ZERO)
}

fn build_engine_pair_with(
    stream_refusal: Option<StreamRefusal>,
    connect_delay_duration: Duration,
) -> EnginePair {
    let router_harness = build_router_harness(stream_refusal, connect_delay_duration);
    let viewer_engine = ForwardStreamEngine::new(ForwardStreamRole::Viewer, None);
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let (viewer_reader, viewer_writer) = build_link_halves(&viewer_link_stream);
    let viewer_link_generation = viewer_engine
        .attach_link(viewer_reader, viewer_writer)
        .expect("the viewer link attaches");
    let (router_reader, router_writer) = build_link_halves(&router_link_stream);
    let router_link_generation = router_harness
        .engine
        .attach_link(router_reader, router_writer)
        .expect("the router link attaches");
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

    /// Dial a fresh link after a cut and resume both engines from their
    /// written counts.
    fn resume_after_cut(&self) {
        self.wait_for_viewer_link_drop();
        self.wait_for_router_link_drop();
        let viewer_counts = self.viewer_engine.list_written_byte_counts();
        let router_counts = self
            .router_harness
            .engine
            .prepare_resume(&viewer_counts)
            .expect("the router prepares the resume");
        self.viewer_engine
            .prepare_resume(&router_counts)
            .expect("the viewer prepares the resume");
        self.attach_fresh_link();
    }

    /// Attach a fresh TCP pair as the link of both engines.
    fn attach_fresh_link(&self) {
        let (viewer_link_stream, router_link_stream) = build_tcp_pair();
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
            .attach_link(viewer_reader, viewer_writer)
            .expect("the viewer link attaches");
        let (router_reader, router_writer) = build_link_halves(&router_link_stream);
        *self
            .router_link_generation
            .lock()
            .expect("the router link generation") = self
            .router_harness
            .engine
            .attach_link(router_reader, router_writer)
            .expect("the router link attaches");
    }

    /// The program end the router handler made for `stream_id`.
    fn router_program_end(&self, stream_id: u32) -> TcpStream {
        let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
        loop {
            if let Some(program_end) = self
                .router_harness
                .program_ends
                .lock()
                .expect("the program ends")
                .get(&stream_id)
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
fn open_viewer_stream(engine_pair: &EnginePair, stream_id: u32) -> TcpStream {
    let (engine_end_stream, program_end_stream) = build_tcp_pair();
    program_end_stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("set the read timeout");
    engine_pair
        .viewer_engine
        .reserve_stream(stream_id)
        .expect("reserve the stream place");
    assert!(engine_pair.viewer_engine.open_stream_entry(
        stream_id,
        StreamSocket::from_tcp_stream(engine_end_stream),
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
    ));
    assert_eq!(
        engine_pair.viewer_engine.wait_for_open_outcome(stream_id),
        OpenStreamOutcome::Opened
    );
    program_end_stream
}

/// `(granted, read, kept)` counts of one stream's outgoing direction.
fn outgoing_counts(engine: &ForwardStreamEngine, stream_id: u32) -> (u64, u64, usize) {
    let table = lock_stream_table(&engine.shared_table);
    let entry = table
        .entries
        .get(&stream_id)
        .expect("the stream stands in the table");
    (
        entry.outgoing.granted_byte_count,
        entry.outgoing.read_byte_count,
        entry.outgoing.kept_bytes.len(),
    )
}

/// Poll `condition` until it holds or the test wait runs out.
fn wait_until(mut condition: impl FnMut() -> bool) {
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
    assert_eq!(engine_pair.viewer_engine.count_streams(), 256);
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
    let sent_bytes = vec![0x5au8; 4 * 1024 * 1024];
    let writer_program = viewer_program.try_clone().expect("clone");
    let sent_for_writer = sent_bytes.clone();
    let writer_thread = std::thread::spawn(move || {
        let mut writer_program = writer_program;
        writer_program.write_all(&sent_for_writer).expect("write");
    });

    wait_until(|| {
        outgoing_counts(&engine_pair.viewer_engine, 1).2
            == STREAM_RECEIVE_WINDOW_BYTE_COUNT as usize
    });
    let (granted_byte_count, read_byte_count, kept_byte_count) =
        outgoing_counts(&engine_pair.viewer_engine, 1);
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
    let sent_bytes = vec![0xa5u8; 8 * 1024 * 1024];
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
    wait_until(|| engine_pair.viewer_engine.count_streams() == 0);
    wait_until(|| engine_pair.router_harness.engine.count_streams() == 0);
}

#[test]
fn a_refused_stream_end_gives_the_refusal_to_the_opener() {
    let engine_pair =
        build_engine_pair_with(Some(StreamRefusal::ConnectionRefused), Duration::ZERO);
    let (engine_end_stream, _program_end_stream) = build_tcp_pair();
    engine_pair
        .viewer_engine
        .reserve_stream(1)
        .expect("reserve");
    assert!(engine_pair.viewer_engine.open_stream_entry(
        1,
        StreamSocket::from_tcp_stream(engine_end_stream),
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 9,
        },
    ));
    assert_eq!(
        engine_pair.viewer_engine.wait_for_open_outcome(1),
        OpenStreamOutcome::Refused(StreamRefusal::ConnectionRefused)
    );
    wait_until(|| engine_pair.viewer_engine.count_streams() == 0);
}

#[test]
fn a_peer_count_outside_the_range_or_repeated_fails_the_resume() {
    let engine_pair = build_engine_pair();
    let mut viewer_program = open_viewer_stream(&engine_pair, 1);
    viewer_program.write_all(&[7u8; 1000]).expect("write");
    let mut router_program = engine_pair.router_program_end(1);
    let mut received = vec![0u8; 1000];
    router_program.read_exact(&mut received).expect("read");
    engine_pair.cut_link();
    engine_pair.wait_for_viewer_link_drop();
    engine_pair.wait_for_router_link_drop();

    let duplicate_count = StreamWrittenByteCount {
        stream_id: 1,
        written_byte_count: 0,
    };
    assert_eq!(
        engine_pair
            .router_harness
            .engine
            .prepare_resume(&[duplicate_count, duplicate_count]),
        Err(PrepareResumeError::DuplicateStreamCount { stream_id: 1 })
    );
    assert_eq!(
        engine_pair
            .router_harness
            .engine
            .prepare_resume(&[StreamWrittenByteCount {
                stream_id: 1,
                written_byte_count: 500,
            }]),
        Err(PrepareResumeError::PeerCountOutOfRange { stream_id: 1 })
    );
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
    let viewer_engine = ForwardStreamEngine::new(ForwardStreamRole::Viewer, None);
    let (viewer_link_stream, peer_link_stream) = build_tcp_pair();
    let (viewer_reader, viewer_writer) = build_link_halves(&viewer_link_stream);
    let viewer_link_generation = viewer_engine
        .attach_link(viewer_reader, viewer_writer)
        .expect("the viewer link attaches");
    let (peer_reader, peer_writer) = build_link_halves(&peer_link_stream);
    RawPeerPair {
        viewer_engine,
        viewer_link_generation,
        peer_reader,
        peer_writer,
    }
}

#[test]
fn data_waits_for_the_open_answer_and_then_flows() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let (engine_end_stream, mut program_end_stream) = build_tcp_pair();
    raw_peer_pair
        .viewer_engine
        .reserve_stream(1)
        .expect("reserve");
    assert!(raw_peer_pair.viewer_engine.open_stream_entry(
        1,
        StreamSocket::from_tcp_stream(engine_end_stream),
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
    ));
    let open_frame: ForwardControlFrame = match raw_peer_pair
        .peer_reader
        .recv_message_or_binary()
        .expect("read the open")
    {
        ReceivedFrame::Message(frame) => frame,
        ReceivedFrame::Binary(_) => panic!("the open is a control frame"),
    };
    assert_eq!(
        open_frame,
        ForwardControlFrame::OpenStream {
            stream_id: 1,
            connect_end: ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
        }
    );
    let early_bytes = vec![0x77u8; 100 * 1024];
    program_end_stream.write_all(&early_bytes).expect("write");

    raw_peer_pair
        .peer_reader
        .set_deadline(Some(Instant::now() + Duration::from_millis(300)));
    let gated_read = raw_peer_pair
        .peer_reader
        .recv_message_or_binary::<ForwardControlFrame>();
    raw_peer_pair.peer_reader.set_deadline(None);
    assert!(
        gated_read.is_err(),
        "no data frame precedes the open answer"
    );

    raw_peer_pair
        .peer_writer
        .send(&ForwardControlFrame::StreamOpened { stream_id: 1 })
        .expect("answer the open");
    assert_eq!(
        raw_peer_pair.viewer_engine.wait_for_open_outcome(1),
        OpenStreamOutcome::Opened
    );
    let mut received_bytes = Vec::new();
    while received_bytes.len() < early_bytes.len() {
        match raw_peer_pair
            .peer_reader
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
    assert_eq!(received_bytes, early_bytes);
}

#[test]
fn data_past_the_window_ends_the_connection() {
    let mut raw_peer_pair = build_raw_peer_pair();
    let (engine_end_stream, _program_end_stream) = build_tcp_pair();
    raw_peer_pair
        .viewer_engine
        .reserve_stream(1)
        .expect("reserve");
    assert!(raw_peer_pair.viewer_engine.open_stream_entry(
        1,
        StreamSocket::from_tcp_stream(engine_end_stream),
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
    ));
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
    assert_eq!(
        raw_peer_pair.viewer_engine.wait_for_open_outcome(1),
        OpenStreamOutcome::Opened
    );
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
fn a_pending_open_lost_to_a_cut_fails_and_the_return_ends_the_router_side() {
    let engine_pair = build_engine_pair_with(None, Duration::from_secs(2));
    let (engine_end_stream, _program_end_stream) = build_tcp_pair();
    engine_pair
        .viewer_engine
        .reserve_stream(1)
        .expect("reserve");
    assert!(engine_pair.viewer_engine.open_stream_entry(
        1,
        StreamSocket::from_tcp_stream(engine_end_stream),
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
    ));
    let (outcome_sender, outcome_receiver) = mpsc::channel();
    let waiting_engine = engine_pair.viewer_engine.clone();
    std::thread::spawn(move || {
        let _ = outcome_sender.send(waiting_engine.wait_for_open_outcome(1));
    });
    engine_pair.cut_link();
    assert_eq!(
        outcome_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the open resolves"),
        OpenStreamOutcome::LinkDropped
    );
    engine_pair.resume_after_cut();
    wait_until(|| engine_pair.router_harness.engine.count_streams() == 0);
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
    assert_eq!(engine_pair.router_harness.engine.count_streams(), 0);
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
    assert_eq!(newer_viewer_link_generation, 3);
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
    let router_engine = ForwardStreamEngine::new(ForwardStreamRole::Router, None);
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    let (_peer_reader, peer_writer) = build_link_halves(&viewer_link_stream);
    let (router_reader, router_writer) = build_link_halves(&router_link_stream);
    let router_link_generation = router_engine
        .attach_link(router_reader, router_writer)
        .expect("the router link attaches");
    (router_engine, peer_writer, router_link_generation)
}

fn open_stream_frame(stream_id: u32) -> ForwardControlFrame {
    ForwardControlFrame::OpenStream {
        stream_id,
        connect_end: ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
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
fn the_257th_open_stream_ends_the_link_on_the_router() {
    let (router_engine, mut peer_writer, router_link_generation) =
        build_router_engine_with_raw_peer();
    for stream_number in 0..257u32 {
        let stream_id = stream_number * 2 + 1;
        let _ = peer_writer.send(&open_stream_frame(stream_id));
    }
    router_engine.wait_for_link_drop(router_link_generation);
    assert_eq!(
        router_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::ProtocolViolation)
    );
}
