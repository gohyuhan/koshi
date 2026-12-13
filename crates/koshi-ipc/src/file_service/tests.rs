//! Tests for the file service wire shapes, the call record codec, path
//! validation, and the engine kind dispatch.

use std::io::{self, Cursor, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::forward_stream::tests::{build_link_halves, build_tcp_pair, ENGINE_TEST_WAIT_DURATION};
use crate::forward_stream::{
    classify_connect_error, split_stream_socket, CallStreamHandler, ForwardConnectEnd,
    ForwardControlAskRequest, ForwardControlFrame, ForwardDirection, ForwardListenEnd,
    ForwardStreamEngine, ForwardStreamRole, StreamRefusal, StreamSocket,
};
use crate::transport::ReceivedFrame;

fn name_list(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn call_record_round_trips_through_write_and_read() {
    let call = FileServiceCall::ReadRange {
        path_names: name_list(&["home", "user", "notes.md"]),
        start_offset_byte_count: 4096,
        byte_count: 8192,
    };
    let mut record_bytes: Vec<u8> = Vec::new();
    write_file_service_record(&mut record_bytes, &call).expect("the call record writes");
    let read_back: FileServiceCall =
        read_file_service_record(&mut Cursor::new(record_bytes)).expect("the call record reads");
    assert_eq!(read_back, call);
}

#[test]
fn call_record_past_the_cap_is_refused_without_allocating() {
    let oversized_length_bytes = (MAX_FILE_SERVICE_RECORD_BYTE_COUNT + 1).to_be_bytes();
    let read_error =
        read_file_service_record::<FileServiceCall>(&mut Cursor::new(oversized_length_bytes))
            .expect_err("the oversized record is refused");
    assert_eq!(read_error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn call_record_cut_short_by_end_of_input_is_an_error() {
    let mut truncated_bytes = 10u32.to_be_bytes().to_vec();
    truncated_bytes.extend_from_slice(b"abc");
    let read_error = read_file_service_record::<FileServiceCall>(&mut Cursor::new(truncated_bytes))
        .expect_err("the cut record is refused");
    assert_eq!(read_error.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn the_call_record_cap_equals_the_transport_frame_cap() {
    assert_eq!(
        MAX_FILE_SERVICE_RECORD_BYTE_COUNT,
        crate::transport::MAX_FRAME_BYTE_COUNT
    );
}

#[test]
fn validate_path_names_refuses_each_shared_invalid_name() {
    for invalid_names in [
        name_list(&[""]),
        name_list(&["."]),
        name_list(&[".."]),
        name_list(&["a/b"]),
        name_list(&["a\\b"]),
        name_list(&["a\0b"]),
        name_list(&["ok", ".."]),
    ] {
        assert_eq!(
            validate_path_names(&invalid_names, false),
            Err(FileServiceRefusal::InvalidName),
            "names {invalid_names:?} on a one-root machine"
        );
        assert_eq!(
            validate_path_names(
                &{
                    let mut with_drive = name_list(&["C"]);
                    with_drive.extend(invalid_names.iter().cloned());
                    with_drive
                },
                true
            ),
            Err(FileServiceRefusal::InvalidName),
            "names {invalid_names:?} on a drive machine"
        );
    }
}

#[test]
fn validate_path_names_accepts_the_empty_unix_root() {
    assert_eq!(validate_path_names(&[], false), Ok(None));
    assert_eq!(
        validate_path_names(&name_list(&["home", "user"]), false),
        Ok(None)
    );
}

#[test]
fn validate_path_names_refuses_an_empty_windows_path() {
    assert_eq!(
        validate_path_names(&[], true),
        Err(FileServiceRefusal::InvalidName)
    );
}

#[test]
fn validate_path_names_accepts_one_drive_letter_in_either_case() {
    assert_eq!(validate_path_names(&name_list(&["C"]), true), Ok(Some('C')));
    assert_eq!(
        validate_path_names(&name_list(&["c", "Users"]), true),
        Ok(Some('C'))
    );
}

#[test]
fn read_calls_answer_invalid_name_when_the_drive_name_is_not_one_letter() {
    assert_eq!(
        validate_path_names(&name_list(&["CA", "x"]), true),
        Err(FileServiceRefusal::InvalidName)
    );
    assert_eq!(
        validate_path_names(&name_list(&["1", "x"]), true),
        Err(FileServiceRefusal::InvalidName)
    );
}

#[test]
fn validate_path_names_refuses_each_windows_invalid_name() {
    for invalid_name in [
        "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "file.", "file ", "CON", "con.txt",
        "NUL", "com1", "LPT9.log",
    ] {
        assert_eq!(
            validate_path_names(&name_list(&["C", invalid_name]), true),
            Err(FileServiceRefusal::InvalidName),
            "name {invalid_name:?}"
        );
    }
    assert_eq!(
        validate_path_names(&name_list(&["C", "a:b"]), false),
        Ok(None)
    );
}

/// Claim and attach `engine` on one end of a TCP pair.
fn claim_and_attach(engine: &ForwardStreamEngine, stream: &TcpStream) {
    let claimed_link_generation = engine
        .claim_link_generation()
        .expect("the engine claims a link generation");
    let (frame_reader, frame_writer) = build_link_halves(stream);
    engine
        .attach_link(claimed_link_generation, frame_reader, frame_writer)
        .expect("the link attaches");
}

/// Connect one test end by TCP for the engine-kind tests.
fn connect_tcp_end_for_test(
    connect_end: &ForwardConnectEnd,
) -> Result<StreamSocket, StreamRefusal> {
    let ForwardConnectEnd::Tcp { host, port } = connect_end else {
        return Err(StreamRefusal::EndKindNotSupported);
    };
    TcpStream::connect((host.as_str(), *port))
        .map(StreamSocket::from_tcp_stream)
        .map_err(|connect_error| classify_connect_error(&connect_error))
}

/// An echo handler for call streams: every chunk read is written back,
/// and end of input ends the write half.
fn echo_call_handler() -> CallStreamHandler {
    Arc::new(|mut stream_socket: StreamSocket| {
        let mut buffer = [0u8; 8192];
        loop {
            match stream_socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read_byte_count) => {
                    if stream_socket.write_all(&buffer[..read_byte_count]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = stream_socket.shutdown_write();
    })
}

/// A call handler that only counts the calls it served.
fn counting_call_handler(counter: Arc<AtomicUsize>) -> CallStreamHandler {
    Arc::new(move |mut stream_socket: StreamSocket| {
        counter.fetch_add(1, Ordering::SeqCst);
        let mut buffer = [0u8; 8192];
        loop {
            match stream_socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
}

/// Two engines on one link: a file service viewer and a router engine.
/// `router_is_file_service` stands when the router engine serves calls.
fn build_kind_pair(
    router_is_file_service: bool,
) -> (ForwardStreamEngine, ForwardStreamEngine, Arc<AtomicUsize>) {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    let served_call_count = Arc::new(AtomicUsize::new(0));
    let router_engine = if router_is_file_service {
        ForwardStreamEngine::try_new_file_service(
            ForwardStreamRole::Router,
            Some(counting_call_handler(Arc::clone(&served_call_count))),
        )
        .expect("the router engine is created")
    } else {
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_tcp_end_for_test)
            .expect("the router engine is created")
    };
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach(&viewer_engine, &viewer_link_stream);
    claim_and_attach(&router_engine, &router_link_stream);
    (viewer_engine, router_engine, served_call_count)
}

#[test]
fn a_call_stream_moves_bytes_on_a_file_service_connection() {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(echo_call_handler()),
    )
    .expect("the router engine is created");
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach(&viewer_engine, &viewer_link_stream);
    claim_and_attach(&router_engine, &router_link_stream);

    let (client_stream, engine_link_stream) = build_tcp_pair();
    client_stream
        .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
        .expect("the client read timeout sets");
    let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
        .expect("the socket splits");
    let stream_id = viewer_engine
        .open_call_stream(split_socket)
        .expect("the call stream opens");
    assert_eq!(stream_id % 2, 1);

    let mut client_stream = client_stream;
    client_stream.write_all(b"ping").expect("the client writes");
    client_stream
        .shutdown(Shutdown::Write)
        .expect("the client ends its write half");
    let mut echoed_bytes = [0u8; 4];
    client_stream
        .read_exact(&mut echoed_bytes)
        .expect("the echo arrives");
    assert_eq!(&echoed_bytes, b"ping");
    let mut after_echo = [0u8; 1];
    assert_eq!(
        client_stream.read(&mut after_echo).expect("the end reads"),
        0
    );
}

#[test]
fn a_call_stream_open_to_a_forward_engine_is_refused_and_the_link_stays_live() {
    let (viewer_engine, router_engine, served_call_count) = build_kind_pair(false);
    for expected_stream_id in [1, 3] {
        let (mut client_stream, engine_link_stream) = build_tcp_pair();
        client_stream
            .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
            .expect("the client read timeout sets");
        let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
            .expect("the socket splits");
        assert_eq!(
            viewer_engine
                .open_call_stream(split_socket)
                .expect("the open queues"),
            expected_stream_id
        );
        let mut end_bytes = [0u8; 1];
        assert_eq!(
            client_stream
                .read(&mut end_bytes)
                .expect("the refusal ends the socket"),
            0
        );
        assert!(viewer_engine.is_link_live());
        assert!(router_engine.is_link_live());
    }
    assert_eq!(served_call_count.load(Ordering::SeqCst), 0);
}

#[test]
fn an_open_stream_frame_to_a_file_service_engine_is_refused_with_unknown_forward() {
    let served_call_count = Arc::new(AtomicUsize::new(0));
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(counting_call_handler(Arc::clone(&served_call_count))),
    )
    .expect("the router engine is created");
    let (raw_peer_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach(&router_engine, &router_link_stream);
    let (mut raw_reader, mut raw_writer) = build_link_halves(&raw_peer_stream);
    raw_reader.set_idle_timeout(Some(ENGINE_TEST_WAIT_DURATION));
    raw_writer
        .send(&ForwardControlFrame::OpenStream {
            stream_id: 1,
            forward_id: 7,
        })
        .expect("the raw open sends");
    assert_eq!(
        raw_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("the refusal frame arrives"),
        ReceivedFrame::Message(ForwardControlFrame::StreamRefused {
            stream_id: 1,
            stream_refusal: StreamRefusal::UnknownForward,
        })
    );
    assert!(router_engine.is_link_live());
    assert_eq!(served_call_count.load(Ordering::SeqCst), 0);
}

#[test]
fn an_open_call_stream_frame_to_a_forward_engine_is_refused_with_unknown_forward() {
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_tcp_end_for_test)
            .expect("the router engine is created");
    let (raw_peer_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach(&router_engine, &router_link_stream);
    let (mut raw_reader, mut raw_writer) = build_link_halves(&raw_peer_stream);
    raw_reader.set_idle_timeout(Some(ENGINE_TEST_WAIT_DURATION));
    raw_writer
        .send(&ForwardControlFrame::OpenCallStream { stream_id: 1 })
        .expect("the raw open sends");
    assert_eq!(
        raw_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("the refusal frame arrives"),
        ReceivedFrame::Message(ForwardControlFrame::StreamRefused {
            stream_id: 1,
            stream_refusal: StreamRefusal::UnknownForward,
        })
    );
    assert!(router_engine.is_link_live());
}

#[test]
fn register_forward_entry_on_a_file_service_engine_queues_nothing() {
    let (viewer_engine, router_engine, _served_call_count) = build_kind_pair(true);
    assert_eq!(
        viewer_engine.register_forward_entry(
            ForwardDirection::ViewerListen,
            ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 1,
            },
        ),
        None
    );
    assert_eq!(
        viewer_engine.ask_forward_control_entry(ForwardControlAskRequest::List),
        None
    );
    assert!(viewer_engine.is_link_live());
    assert!(router_engine.is_link_live());
}

#[test]
fn an_open_call_stream_frame_to_a_viewer_engine_ends_the_link_as_a_violation() {
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_tcp_end_for_test)
            .expect("the viewer engine is created");
    let (raw_peer_stream, viewer_link_stream) = build_tcp_pair();
    let claimed_link_generation = viewer_engine
        .claim_link_generation()
        .expect("the engine claims a link generation");
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link_stream);
    viewer_engine
        .attach_link(claimed_link_generation, frame_reader, frame_writer)
        .expect("the link attaches");
    let (_raw_reader, mut raw_writer) = build_link_halves(&raw_peer_stream);
    raw_writer
        .send(&ForwardControlFrame::OpenCallStream { stream_id: 2 })
        .expect("the raw open sends");
    viewer_engine.wait_for_link_drop(claimed_link_generation);
    assert_eq!(
        viewer_engine.get_link_end_reason(),
        Some(crate::forward_stream::ForwardLinkEndReason::ProtocolViolation)
    );
}

#[test]
fn a_dropped_link_closes_a_viewer_file_service_engine_and_ends_its_running_call() {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    let (raw_peer_stream, viewer_link_stream) = build_tcp_pair();
    let claimed_link_generation = viewer_engine
        .claim_link_generation()
        .expect("the engine claims a link generation");
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link_stream);
    viewer_engine
        .attach_link(claimed_link_generation, frame_reader, frame_writer)
        .expect("the link attaches");
    let (mut client_stream, engine_end_stream) = build_tcp_pair();
    client_stream
        .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
        .expect("the client read timeout sets");
    let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_end_stream))
        .expect("the socket splits");
    viewer_engine
        .open_call_stream(split_socket)
        .expect("the call opens");

    raw_peer_stream
        .shutdown(Shutdown::Both)
        .expect("the raw peer shuts down");
    viewer_engine.wait_for_link_drop(claimed_link_generation);

    let mut answer_bytes: Vec<u8> = Vec::new();
    let read_byte_count = client_stream
        .read_to_end(&mut answer_bytes)
        .expect("the call stream ends with end of input");
    assert_eq!(read_byte_count, 0);
    assert_eq!(
        viewer_engine.get_link_end_reason(),
        Some(crate::forward_stream::ForwardLinkEndReason::Dropped)
    );
    let (_second_client_stream, second_engine_end_stream) = build_tcp_pair();
    let second_split_socket =
        split_stream_socket(StreamSocket::from_tcp_stream(second_engine_end_stream))
            .expect("the socket splits");
    assert!(matches!(
        viewer_engine.open_call_stream(second_split_socket),
        Err(crate::forward_stream::StreamOpenRefusal::EngineClosed { .. })
    ));
}

#[test]
fn the_17th_open_call_stream_is_refused_too_many_running_calls() {
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(counting_call_handler(Arc::new(AtomicUsize::new(0)))),
    )
    .expect("the router engine is created");
    let (raw_peer_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach(&router_engine, &router_link_stream);
    let (mut raw_reader, mut raw_writer) = build_link_halves(&raw_peer_stream);
    raw_reader.set_idle_timeout(Some(ENGINE_TEST_WAIT_DURATION));
    for stream_id in (1..=33).step_by(2) {
        raw_writer
            .send(&ForwardControlFrame::OpenCallStream { stream_id })
            .expect("the open sends");
        let expected_frame = if stream_id == 33 {
            ForwardControlFrame::StreamRefused {
                stream_id,
                stream_refusal: StreamRefusal::TooManyRunningCalls,
            }
        } else {
            ForwardControlFrame::StreamOpened { stream_id }
        };
        assert_eq!(
            raw_reader
                .recv_message_or_binary::<ForwardControlFrame>()
                .expect("the answer arrives"),
            ReceivedFrame::Message(expected_frame)
        );
    }
    router_engine.close_all();
}

#[test]
fn the_refused_call_socket_ends_without_starting_another_handler() {
    let (viewer_engine, _router_engine, served_call_count) = build_kind_pair(true);
    let mut client_streams: Vec<TcpStream> = Vec::new();
    let mut open_stream_ids: Vec<u32> = Vec::new();
    for _ in 0..16 {
        let (client_stream, engine_link_stream) = build_tcp_pair();
        client_stream
            .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
            .expect("the client read timeout sets");
        let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
            .expect("the socket splits");
        open_stream_ids.push(
            viewer_engine
                .open_call_stream(split_socket)
                .expect("the call opens"),
        );
        client_streams.push(client_stream);
    }
    assert_eq!(open_stream_ids[0], 1);
    assert_eq!(open_stream_ids[15], 31);
    let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while served_call_count.load(Ordering::SeqCst) != 16 {
        assert!(Instant::now() < deadline, "the handlers never started");
        std::thread::sleep(Duration::from_millis(5));
    }

    let (mut refused_client_stream, refused_engine_link_stream) = build_tcp_pair();
    refused_client_stream
        .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
        .expect("the client read timeout sets");
    let split_socket =
        split_stream_socket(StreamSocket::from_tcp_stream(refused_engine_link_stream))
            .expect("the socket splits");
    let refused_stream_id = viewer_engine
        .open_call_stream(split_socket)
        .expect("the 17th open queues");
    assert_eq!(refused_stream_id, 33);
    let mut end_buffer = [0u8; 1];
    assert_eq!(
        refused_client_stream
            .read(&mut end_buffer)
            .expect("the refused socket ends"),
        0
    );
    assert_eq!(served_call_count.load(Ordering::SeqCst), 16);
}

#[test]
fn a_freed_call_stream_lets_the_next_open_through() {
    let (viewer_engine, _router_engine, served_call_count) = build_kind_pair(true);
    let mut client_streams: Vec<TcpStream> = Vec::new();
    for _ in 0..16 {
        let (client_stream, engine_link_stream) = build_tcp_pair();
        let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
            .expect("the socket splits");
        viewer_engine
            .open_call_stream(split_socket)
            .expect("the call opens");
        client_streams.push(client_stream);
    }
    let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while served_call_count.load(Ordering::SeqCst) != 16 {
        assert!(Instant::now() < deadline, "the handlers never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(client_streams.remove(0));
    let open_deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    loop {
        let (client_stream, engine_link_stream) = build_tcp_pair();
        let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
            .expect("the socket splits");
        let _opened_stream_id = viewer_engine
            .open_call_stream(split_socket)
            .expect("the open queues");
        client_streams.push(client_stream);
        if served_call_count.load(Ordering::SeqCst) == 17 {
            break;
        }
        assert!(Instant::now() < open_deadline, "no freed place ever opened");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(served_call_count.load(Ordering::SeqCst), 17);
}

#[test]
fn closing_a_file_service_engine_ends_its_call_handlers() {
    let handler_exited_count = Arc::new(AtomicUsize::new(0));
    let handler_started = Arc::new(AtomicUsize::new(0));
    let exited_for_handler = Arc::clone(&handler_exited_count);
    let started_for_handler = Arc::clone(&handler_started);
    let handler: CallStreamHandler = Arc::new(move |mut stream_socket: StreamSocket| {
        started_for_handler.fetch_add(1, Ordering::SeqCst);
        let mut buffer = [0u8; 8192];
        loop {
            match stream_socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        exited_for_handler.fetch_add(1, Ordering::SeqCst);
    });
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    let router_engine =
        ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Router, Some(handler))
            .expect("the router engine is created");
    let (viewer_link_stream, router_link_stream) = build_tcp_pair();
    claim_and_attach(&viewer_engine, &viewer_link_stream);
    claim_and_attach(&router_engine, &router_link_stream);

    let (mut client_stream, engine_link_stream) = build_tcp_pair();
    client_stream
        .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
        .expect("the client read timeout sets");
    let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
        .expect("the socket splits");
    viewer_engine
        .open_call_stream(split_socket)
        .expect("the call opens");
    client_stream.write_all(b"x").expect("the byte writes");
    let start_deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while handler_started.load(Ordering::SeqCst) != 1 {
        assert!(Instant::now() < start_deadline, "the handler never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    router_engine.close_all();
    let exit_deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while handler_exited_count.load(Ordering::SeqCst) != 1 {
        assert!(Instant::now() < exit_deadline, "the handler never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    viewer_engine.close_all();
    let mut end_buffer = [0u8; 1];
    assert_eq!(
        client_stream.read(&mut end_buffer).expect("the end reads"),
        0
    );
}
