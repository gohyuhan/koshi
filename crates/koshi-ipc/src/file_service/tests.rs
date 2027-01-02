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
    classify_connect_error, split_stream_socket, CallDeliveryState, CallStreamHandler,
    ForwardConnectEnd, ForwardControlAskRequest, ForwardControlFrame, ForwardDirection,
    ForwardListenEnd, ForwardStreamEngine, ForwardStreamRole, StreamRefusal, StreamSocket,
    StreamUrgency,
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
fn validate_path_names_refuses_a_name_and_a_path_past_their_byte_limits() {
    let longest_name = "a".repeat(MAX_ENTRY_NAME_BYTE_COUNT);
    let longest_path = vec![longest_name.clone(); MAX_PATH_NAMES_BYTE_COUNT / longest_name.len()];
    assert_eq!(validate_path_names(&longest_path, false), Ok(None));

    let too_long_name = format!("{longest_name}a");
    let mut too_long_path = longest_path;
    too_long_path.push("a".to_string());
    for invalid_names in [vec![too_long_name], too_long_path] {
        assert_eq!(
            validate_path_names(&invalid_names, false),
            Err(FileServiceRefusal::InvalidName)
        );
    }
}

/// Attributes with `file_version` and `entry_identity_key`.
fn make_attributes(file_version: &str, entry_identity_key: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 1,
        file_version: file_version.to_string(),
        entry_identity_key: entry_identity_key.to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 0,
    }
}

#[test]
fn an_answer_with_a_version_text_past_its_byte_limit_does_not_decode() {
    let build_answers = |version_text: &str| {
        [
            FileServiceAnswer::RangeHead {
                file_version: version_text.to_string(),
                byte_count: 1,
            },
            FileServiceAnswer::RangeTrailer {
                file_version: version_text.to_string(),
                file_byte_count: 1,
            },
            FileServiceAnswer::AttributesSet {
                attributes: make_attributes("v1", "1"),
                replaced_version: Some(version_text.to_string()),
            },
            FileServiceAnswer::Saved {
                attributes: make_attributes(version_text, "1"),
            },
            FileServiceAnswer::EntryAbsent {
                parent_folder: FolderWatchState {
                    folder_attributes: make_attributes(version_text, "1"),
                    change_watch_number: None,
                },
            },
            FileServiceAnswer::EntryAbsent {
                parent_folder: FolderWatchState {
                    folder_attributes: make_attributes("v1", version_text),
                    change_watch_number: None,
                },
            },
        ]
    };
    let read_back = |answer: &FileServiceAnswer| {
        let mut record_bytes = Vec::new();
        write_file_service_record(&mut record_bytes, answer).expect("the answer writes");
        read_file_service_record::<FileServiceAnswer>(&mut Cursor::new(record_bytes))
    };
    let longest_text = "v".repeat(MAX_VERSION_TEXT_BYTE_COUNT);
    for answer in build_answers(&longest_text) {
        assert_eq!(read_back(&answer).expect("the answer reads"), answer);
    }
    for answer in build_answers(&format!("{longest_text}v")) {
        let read_error = read_back(&answer).expect_err("the answer is refused");
        assert_eq!(read_error.kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn a_watch_record_keeps_only_names_that_a_viewer_can_use() {
    let build_entry_record =
        |folder_name: &str, entry_name: &str| FileServiceWatchRecord::EntryChanged {
            watch_number: 7,
            folder_path_names: name_list(&[folder_name]),
            entry_name: entry_name.to_string(),
            change_kind: EntryChangeKind::Created,
            attributes: None,
            folder_attributes: Some(make_attributes("v1", "1")),
            last_answer_number: 3,
        };
    let build_folder_record = |folder_name: &str| FileServiceWatchRecord::FolderChanged {
        watch_number: 7,
        folder_path_names: name_list(&[folder_name]),
        folder_attributes: Some(make_attributes("v1", "1")),
        last_answer_number: 3,
    };
    let build_end_record = |folder_name: &str| FileServiceWatchRecord::WatchEnded {
        watch_number: 7,
        folder_path_names: name_list(&[folder_name]),
    };
    let too_long_name = "a".repeat(MAX_ENTRY_NAME_BYTE_COUNT + 1);
    for unchanged_record in [
        build_entry_record("docs", "notes.md"),
        build_folder_record("docs"),
        build_end_record("docs"),
        FileServiceWatchRecord::WatchesLost,
    ] {
        assert_eq!(
            unchanged_record.clone().into_valid_record(),
            Some(unchanged_record)
        );
    }
    for invalid_name in ["..", "a/b", "", &too_long_name] {
        assert_eq!(
            build_entry_record("docs", invalid_name).into_valid_record(),
            Some(build_folder_record("docs"))
        );
        for dropped_record in [
            build_entry_record(invalid_name, "notes.md"),
            build_folder_record(invalid_name),
            build_end_record(invalid_name),
        ] {
            assert_eq!(dropped_record.into_valid_record(), None);
        }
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
/// and end of input ends the write half. The handler spawns its
/// serving thread and returns at once.
fn echo_call_handler() -> CallStreamHandler {
    Arc::new(|stream_socket: StreamSocket, _stream_kind| {
        let spawn_result = std::thread::Builder::new()
            .name("koshi-test-echo-call".to_string())
            .spawn(move || {
                let mut stream_socket = stream_socket;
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
            });
        spawn_result.is_ok()
    })
}

/// A call handler that only counts the calls it served. The handler
/// spawns its serving thread and returns at once.
fn counting_call_handler(counter: Arc<AtomicUsize>) -> CallStreamHandler {
    Arc::new(move |stream_socket: StreamSocket, _stream_kind| {
        counter.fetch_add(1, Ordering::SeqCst);
        let spawn_result = std::thread::Builder::new()
            .name("koshi-test-counting-call".to_string())
            .spawn(move || {
                let mut stream_socket = stream_socket;
                let mut buffer = [0u8; 8192];
                loop {
                    match stream_socket.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        spawn_result.is_ok()
    })
}

/// Two engines on one link: a file service viewer and a router engine.
/// `is_router_file_service` stands when the router engine serves calls.
fn build_kind_pair(
    is_router_file_service: bool,
) -> (ForwardStreamEngine, ForwardStreamEngine, Arc<AtomicUsize>) {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    let served_call_count = Arc::new(AtomicUsize::new(0));
    let router_engine = if is_router_file_service {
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
        .open_call_stream(
            split_socket,
            StreamUrgency::Foreground,
            FileServiceCall::ListRoots,
        )
        .map(|(stream_id, _)| stream_id)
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
                .open_call_stream(
                    split_socket,
                    StreamUrgency::Foreground,
                    FileServiceCall::ListRoots
                )
                .map(|(stream_id, _)| stream_id)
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
        .send(&ForwardControlFrame::OpenCallStream {
            stream_id: 1,
            stream_urgency: StreamUrgency::Foreground,
            call: FileServiceCall::ListRoots,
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
        .send(&ForwardControlFrame::OpenCallStream {
            stream_id: 2,
            stream_urgency: StreamUrgency::Foreground,
            call: FileServiceCall::ListRoots,
        })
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
        .open_call_stream(
            split_socket,
            StreamUrgency::Foreground,
            FileServiceCall::ListRoots,
        )
        .map(|(stream_id, _)| stream_id)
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
        viewer_engine
            .open_call_stream(
                second_split_socket,
                StreamUrgency::Foreground,
                FileServiceCall::ListRoots
            )
            .map(|(stream_id, _)| stream_id),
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
            .send(&ForwardControlFrame::OpenCallStream {
                stream_id,
                stream_urgency: StreamUrgency::Foreground,
                call: FileServiceCall::ListRoots,
            })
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
                .open_call_stream(
                    split_socket,
                    StreamUrgency::Foreground,
                    FileServiceCall::ListRoots,
                )
                .map(|(stream_id, _)| stream_id)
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
        .open_call_stream(
            split_socket,
            StreamUrgency::Foreground,
            FileServiceCall::ListRoots,
        )
        .map(|(stream_id, _)| stream_id)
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
            .open_call_stream(
                split_socket,
                StreamUrgency::Foreground,
                FileServiceCall::ListRoots,
            )
            .map(|(stream_id, _)| stream_id)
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
            .open_call_stream(
                split_socket,
                StreamUrgency::Foreground,
                FileServiceCall::ListRoots,
            )
            .map(|(stream_id, _)| stream_id)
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
    let handler: CallStreamHandler = Arc::new(move |stream_socket: StreamSocket, _stream_kind| {
        started_for_handler.fetch_add(1, Ordering::SeqCst);
        let exited_in_thread = Arc::clone(&exited_for_handler);
        let spawn_result = std::thread::Builder::new()
            .name("koshi-test-closing-call".to_string())
            .spawn(move || {
                let mut stream_socket = stream_socket;
                let mut buffer = [0u8; 8192];
                loop {
                    match stream_socket.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                exited_in_thread.fetch_add(1, Ordering::SeqCst);
            });
        spawn_result.is_ok()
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
        .open_call_stream(
            split_socket,
            StreamUrgency::Foreground,
            FileServiceCall::ListRoots,
        )
        .map(|(stream_id, _)| stream_id)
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

#[test]
fn write_and_name_change_calls_round_trip_with_exact_values() {
    let calls = vec![
        FileServiceCall::WriteSessionFile {
            path_names: name_list(&["home", "user", "f.txt"]),
            base_version: "v1".into(),
            file_length_bytes: 12,
            written_ranges: vec![
                WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                },
                WrittenRange {
                    start_offset_byte_count: 10,
                    byte_count: 2,
                },
            ],
            entry_times: EntryTimes {
                accessed_time: Some(EntryTime::Now),
                modified_time: Some(EntryTime::UnixNanoseconds(-1_500_000_000)),
            },
        },
        FileServiceCall::ListFolder {
            path_names: name_list(&["home"]),
            maximum_entry_count: Some(2048),
            should_include_subfolders: true,
        },
        FileServiceCall::ReadSmallFiles {
            folders: vec![SmallFilesOfFolder {
                folder_path_names: name_list(&["home", "src"]),
                file_names: name_list(&["a.rs", "b.rs"]),
            }],
        },
        FileServiceCall::CreateFile {
            path_names: name_list(&["a.txt"]),
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
        FileServiceCall::CreateFolder {
            path_names: name_list(&["dir"]),
            unix_mode: 0o777,
            create_request_id: CreateRequestId([7; 16]),
        },
        FileServiceCall::SetAttributes {
            path_names: name_list(&["run.sh"]),
            known_version: Some("v3".into()),
            unix_mode: Some(0o755),
            entry_times: EntryTimes::default(),
        },
        FileServiceCall::SetAttributes {
            path_names: name_list(&["old.txt"]),
            known_version: None,
            unix_mode: None,
            entry_times: EntryTimes {
                accessed_time: Some(EntryTime::UnixNanoseconds(i64::MIN)),
                modified_time: Some(EntryTime::UnixNanoseconds(i64::MAX)),
            },
        },
        FileServiceCall::CreateLink {
            path_names: name_list(&["link"]),
            link_target: CreatedLinkTarget::Relative {
                target_names: name_list(&["..", "a.txt"]),
            },
            create_request_id: CreateRequestId([7; 16]),
        },
        FileServiceCall::FindCreatedFile {
            path_names: name_list(&["a.txt"]),
            create_request_id: CreateRequestId([9; 16]),
        },
        FileServiceCall::CreateLink {
            path_names: name_list(&["link2"]),
            link_target: CreatedLinkTarget::SessionMachinePath {
                path_names: name_list(&["home", "user", "a.txt"]),
            },
            create_request_id: CreateRequestId([7; 16]),
        },
        FileServiceCall::Delete {
            path_names: name_list(&["a.txt"]),
            deleted_version: Some("v9".into()),
        },
        FileServiceCall::Delete {
            path_names: name_list(&["folder"]),
            deleted_version: None,
        },
        FileServiceCall::Rename {
            from_path_names: name_list(&["a.txt"]),
            to_path_names: name_list(&["b.txt"]),
            replaced_version: None,
            source_identity_key: None,
        },
        FileServiceCall::Rename {
            from_path_names: name_list(&["a.txt"]),
            to_path_names: name_list(&["b.txt"]),
            replaced_version: Some("v2".into()),
            source_identity_key: Some("identity-1".into()),
        },
    ];
    for call in calls {
        let mut bytes: Vec<u8> = Vec::new();
        write_file_service_record(&mut bytes, &call).expect("write");
        let back: FileServiceCall =
            read_file_service_record(&mut Cursor::new(bytes)).expect("read");
        assert_eq!(back, call);
    }
}

#[test]
fn new_answers_refusals_and_watch_records_round_trip_with_exact_values() {
    let attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 3,
        file_version: "v1".into(),
        unix_mode: 0o644,
        modified_time_unix_ns: 0,
        entry_identity_key: "identity-1".to_string(),
    };
    let answers = vec![
        FileServiceAnswer::Attributes {
            entry_name: "a.txt".into(),
            attributes: attributes.clone(),
            parent_folder: Some(Box::new(FolderWatchState {
                folder_attributes: attributes.clone(),
                change_watch_number: Some(3),
            })),
        },
        FileServiceAnswer::EntryAbsent {
            parent_folder: FolderWatchState {
                folder_attributes: attributes.clone(),
                change_watch_number: None,
            },
        },
        FileServiceAnswer::Saved {
            attributes: attributes.clone(),
        },
        FileServiceAnswer::Deleted,
        FileServiceAnswer::FolderCreated {
            folder: FolderWatchState {
                folder_attributes: attributes.clone(),
                change_watch_number: Some(5),
            },
        },
        FileServiceAnswer::FolderListed {
            folder_path_names: name_list(&["home"]),
            folder: FolderWatchState {
                folder_attributes: attributes.clone(),
                change_watch_number: Some(7),
            },
        },
        FileServiceAnswer::FolderListed {
            folder_path_names: name_list(&["home"]),
            folder: FolderWatchState {
                folder_attributes: attributes.clone(),
                change_watch_number: None,
            },
        },
    ];
    for answer in answers {
        let mut bytes: Vec<u8> = Vec::new();
        let numbered_answer = NumberedAnswer {
            answer_number: 5,
            answer,
        };
        write_file_service_record(&mut bytes, &numbered_answer).expect("write");
        let back: NumberedAnswer = read_file_service_record(&mut Cursor::new(bytes)).expect("read");
        assert_eq!(back, numbered_answer);
    }
    let refusals = vec![
        FileServiceRefusal::TooManyEntries,
        FileServiceRefusal::Exists,
        FileServiceRefusal::NotEmpty,
        FileServiceRefusal::CrossDevice,
        FileServiceRefusal::RenameUnsupportedByFileSystem,
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::ReadOnlyFileSystem,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram,
        },
        FileServiceRefusal::InvalidWrittenRanges,
        FileServiceRefusal::LinkTargetNotContained,
    ];
    for refusal in refusals {
        let answer = FileServiceAnswer::Refused { refusal };
        let mut bytes: Vec<u8> = Vec::new();
        let numbered_answer = NumberedAnswer {
            answer_number: 5,
            answer,
        };
        write_file_service_record(&mut bytes, &numbered_answer).expect("write");
        let back: NumberedAnswer = read_file_service_record(&mut Cursor::new(bytes)).expect("read");
        assert_eq!(back, numbered_answer);
    }
    let records = vec![
        FileServiceWatchRecord::EntryChanged {
            watch_number: 7,
            folder_path_names: name_list(&["home"]),
            entry_name: "a.txt".into(),
            change_kind: EntryChangeKind::Created,
            attributes: Some(attributes.clone()),
            folder_attributes: Some(attributes.clone()),
            last_answer_number: 0,
        },
        FileServiceWatchRecord::FolderChanged {
            watch_number: 7,
            folder_path_names: name_list(&["home"]),
            folder_attributes: Some(attributes.clone()),
            last_answer_number: 12,
        },
        FileServiceWatchRecord::EntryChanged {
            watch_number: 7,
            folder_path_names: name_list(&["home"]),
            entry_name: "a.txt".into(),
            change_kind: EntryChangeKind::Removed,
            attributes: None,
            folder_attributes: None,
            last_answer_number: u64::MAX,
        },
        FileServiceWatchRecord::WatchEnded {
            watch_number: 7,
            folder_path_names: name_list(&["home"]),
        },
        FileServiceWatchRecord::WatchesLost,
    ];
    for record in records {
        let mut bytes: Vec<u8> = Vec::new();
        write_file_service_record(&mut bytes, &record).expect("write");
        let back: FileServiceWatchRecord =
            read_file_service_record(&mut Cursor::new(bytes)).expect("read");
        assert_eq!(back, record);
    }
    for kind in [
        EntryChangeKind::Created,
        EntryChangeKind::ContentChanged,
        EntryChangeKind::AttributesChanged,
        EntryChangeKind::Removed,
        EntryChangeKind::Renamed,
    ] {
        let record = FileServiceWatchRecord::EntryChanged {
            watch_number: 1,
            folder_path_names: vec![],
            entry_name: "x".into(),
            change_kind: kind,
            attributes: None,
            folder_attributes: None,
            last_answer_number: 1,
        };
        let mut bytes: Vec<u8> = Vec::new();
        write_file_service_record(&mut bytes, &record).expect("write");
        let back: FileServiceWatchRecord =
            read_file_service_record(&mut Cursor::new(bytes)).expect("read");
        assert_eq!(back, record);
    }
}

#[test]
fn validate_written_ranges_table() {
    let range = |start: u64, count: u64| WrittenRange {
        start_offset_byte_count: start,
        byte_count: count,
    };
    assert_eq!(validate_written_ranges(&[], 12), Ok(0));
    assert_eq!(
        validate_written_ranges(&[range(0, 4), range(10, 2)], 12),
        Ok(6)
    );
    assert_eq!(
        validate_written_ranges(&[range(0, 4), range(3, 1)], 12),
        Err(FileServiceRefusal::InvalidWrittenRanges)
    );
    assert_eq!(
        validate_written_ranges(&[range(5, 1), range(0, 1)], 12),
        Err(FileServiceRefusal::InvalidWrittenRanges)
    );
    assert_eq!(
        validate_written_ranges(&[range(0, 0)], 12),
        Err(FileServiceRefusal::InvalidWrittenRanges)
    );
    assert_eq!(
        validate_written_ranges(&[range(10, 3)], 12),
        Err(FileServiceRefusal::InvalidWrittenRanges)
    );
    assert_eq!(
        validate_written_ranges(&[range(u64::MAX, 2)], u64::MAX),
        Err(FileServiceRefusal::InvalidWrittenRanges)
    );
}

fn recording_call_handler(
    kinds: Arc<std::sync::Mutex<Vec<FileServiceStreamKind>>>,
) -> CallStreamHandler {
    Arc::new(move |stream_socket: StreamSocket, stream_kind| {
        kinds.lock().expect("kinds lock").push(stream_kind.clone());
        let spawn_result = std::thread::Builder::new()
            .name("koshi-test-recording-call".to_string())
            .spawn(move || {
                let mut stream_socket = stream_socket;
                let mut buffer = [0u8; 8192];
                loop {
                    match stream_socket.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read_byte_count) => {
                            if stream_kind == FileServiceStreamKind::Watch {
                                break;
                            }
                            if stream_socket.write_all(&buffer[..read_byte_count]).is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = stream_socket.shutdown_write();
            });
        spawn_result.is_ok()
    })
}

#[test]
fn a_watch_stream_opens_while_sixteen_calls_run_and_the_handler_gets_the_watch_kind() {
    let kinds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(recording_call_handler(Arc::clone(&kinds))),
    )
    .expect("router engine");
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("viewer engine");
    let (viewer_link, router_link) = build_tcp_pair();
    claim_and_attach(&viewer_engine, &viewer_link);
    claim_and_attach(&router_engine, &router_link);
    let mut clients = Vec::new();
    for _ in 0..16 {
        let (client, engine_end) = build_tcp_pair();
        client
            .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
            .expect("timeout");
        let split = split_stream_socket(StreamSocket::from_tcp_stream(engine_end)).expect("split");
        viewer_engine
            .open_call_stream(split, StreamUrgency::Foreground, FileServiceCall::ListRoots)
            .map(|(stream_id, _)| stream_id)
            .expect("call opens");
        clients.push(client);
    }
    let (watch_client, watch_engine_end) = build_tcp_pair();
    watch_client
        .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
        .expect("timeout");
    let split =
        split_stream_socket(StreamSocket::from_tcp_stream(watch_engine_end)).expect("split");
    viewer_engine
        .open_watch_stream(split)
        .expect("watch opens while 16 calls run");
    let deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while kinds.lock().expect("kinds").len() < 17 {
        assert!(Instant::now() < deadline, "handlers never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let recorded = kinds.lock().expect("kinds").clone();
    assert_eq!(
        recorded
            .iter()
            .filter(|kind| **kind
                == FileServiceStreamKind::Call {
                    call: FileServiceCall::ListRoots
                })
            .count(),
        16
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|kind| **kind == FileServiceStreamKind::Watch)
            .count(),
        1
    );
    viewer_engine.close_all();
    router_engine.close_all();
}

#[test]
fn a_second_watch_stream_open_is_refused_watch_stream_stands() {
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(counting_call_handler(Arc::new(AtomicUsize::new(0)))),
    )
    .expect("router engine");
    let (raw_peer, router_link) = build_tcp_pair();
    claim_and_attach(&router_engine, &router_link);
    let (mut raw_reader, mut raw_writer) = build_link_halves(&raw_peer);
    raw_reader.set_idle_timeout(Some(ENGINE_TEST_WAIT_DURATION));
    raw_writer
        .send(&ForwardControlFrame::OpenWatchStream { stream_id: 1 })
        .expect("open 1");
    assert_eq!(
        raw_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("answer"),
        ReceivedFrame::Message(ForwardControlFrame::StreamOpened { stream_id: 1 })
    );
    raw_writer
        .send(&ForwardControlFrame::OpenWatchStream { stream_id: 3 })
        .expect("open 2");
    assert_eq!(
        raw_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("answer"),
        ReceivedFrame::Message(ForwardControlFrame::StreamRefused {
            stream_id: 3,
            stream_refusal: StreamRefusal::WatchStreamStands
        })
    );
    assert!(router_engine.is_link_live());
    router_engine.close_all();
}

#[test]
fn the_seventeenth_call_is_still_refused_with_a_watch_stream_standing() {
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(counting_call_handler(Arc::new(AtomicUsize::new(0)))),
    )
    .expect("router engine");
    let (raw_peer, router_link) = build_tcp_pair();
    claim_and_attach(&router_engine, &router_link);
    let (mut raw_reader, mut raw_writer) = build_link_halves(&raw_peer);
    raw_reader.set_idle_timeout(Some(ENGINE_TEST_WAIT_DURATION));
    raw_writer
        .send(&ForwardControlFrame::OpenWatchStream { stream_id: 1 })
        .expect("watch");
    assert_eq!(
        raw_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("answer"),
        ReceivedFrame::Message(ForwardControlFrame::StreamOpened { stream_id: 1 })
    );
    for stream_id in (3..=35).step_by(2) {
        raw_writer
            .send(&ForwardControlFrame::OpenCallStream {
                stream_id,
                stream_urgency: StreamUrgency::Foreground,
                call: FileServiceCall::ListRoots,
            })
            .expect("call");
        let expected = if stream_id == 35 {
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
                .expect("answer"),
            ReceivedFrame::Message(expected)
        );
    }
    router_engine.close_all();
}

#[test]
fn a_watch_stream_open_to_a_viewer_engine_ends_the_link_as_a_violation() {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("viewer engine");
    let (raw_peer, viewer_link) = build_tcp_pair();
    let generation = viewer_engine.claim_link_generation().expect("claim");
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link);
    viewer_engine
        .attach_link(generation, frame_reader, frame_writer)
        .expect("attach");
    let (_raw_reader, mut raw_writer) = build_link_halves(&raw_peer);
    raw_writer
        .send(&ForwardControlFrame::OpenWatchStream { stream_id: 2 })
        .expect("send");
    viewer_engine.wait_for_link_drop(generation);
    assert_eq!(
        viewer_engine.get_link_end_reason(),
        Some(crate::forward_stream::ForwardLinkEndReason::ProtocolViolation)
    );
}

#[test]
fn after_both_sides_end_a_watch_stream_a_new_one_opens() {
    let kinds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let router_engine = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(recording_call_handler(Arc::clone(&kinds))),
    )
    .expect("router engine");
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("viewer engine");
    let (viewer_link, router_link) = build_tcp_pair();
    claim_and_attach(&viewer_engine, &viewer_link);
    claim_and_attach(&router_engine, &router_link);
    for _round in 0..2 {
        let (mut client, engine_end) = build_tcp_pair();
        client
            .set_read_timeout(Some(ENGINE_TEST_WAIT_DURATION))
            .expect("timeout");
        let split = split_stream_socket(StreamSocket::from_tcp_stream(engine_end)).expect("split");
        viewer_engine.open_watch_stream(split).expect("watch opens");
        client.shutdown(Shutdown::Write).expect("client ends write");
        let mut byte = [0u8; 1];
        assert_eq!(client.read(&mut byte).expect("end reads"), 0);
    }
    viewer_engine.close_all();
    router_engine.close_all();
}

#[test]
fn a_watch_stream_counts_toward_the_stream_cap() {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("viewer engine");
    let (raw_peer, viewer_link) = build_tcp_pair();
    let generation = viewer_engine.claim_link_generation().expect("claim");
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link);
    viewer_engine
        .attach_link(generation, frame_reader, frame_writer)
        .expect("attach");
    let (_raw_reader, _raw_writer) = build_link_halves(&raw_peer);
    let mut clients = Vec::new();
    let (watch_client, watch_end) = build_tcp_pair();
    clients.push(watch_client);
    let split = split_stream_socket(StreamSocket::from_tcp_stream(watch_end)).expect("split");
    viewer_engine.open_watch_stream(split).expect("watch opens");
    for _ in 0..255 {
        let (client, engine_end) = build_tcp_pair();
        clients.push(client);
        let split = split_stream_socket(StreamSocket::from_tcp_stream(engine_end)).expect("split");
        viewer_engine
            .open_call_stream(split, StreamUrgency::Foreground, FileServiceCall::ListRoots)
            .map(|(stream_id, _)| stream_id)
            .expect("call opens to the cap");
    }
    let (_client, engine_end) = build_tcp_pair();
    let split = split_stream_socket(StreamSocket::from_tcp_stream(engine_end)).expect("split");
    assert!(matches!(
        viewer_engine
            .open_call_stream(split, StreamUrgency::Foreground, FileServiceCall::ListRoots)
            .map(|(stream_id, _)| stream_id),
        Err(crate::forward_stream::StreamOpenRefusal::StreamLimitReached)
    ));
    viewer_engine.close_all();
}

#[test]
fn build_path_names_drops_the_root_and_applies_the_dot_steps() {
    let (root, expected_names) = if cfg!(windows) {
        ("c:\\", name_list(&["C", "home", "notes.md"]))
    } else {
        ("/", name_list(&["home", "notes.md"]))
    };
    let path = Path::new(root).join("home/./user/../notes.md");
    assert_eq!(build_path_names(&path), Ok(expected_names));
}

#[cfg(unix)]
#[test]
fn build_path_names_refuses_a_folder_that_is_not_utf8() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let non_utf8_path = test_directory
        .path()
        .join(OsString::from_vec(b"bad\xff".to_vec()))
        .join("report.pdf");

    let refusal = build_path_names(&non_utf8_path).expect_err("a refusal");
    assert!(refusal.contains("is not valid UTF-8"), "{refusal}");
}

#[cfg(windows)]
#[test]
fn build_path_names_refuses_a_windows_prefix_other_than_a_drive_name() {
    let path = Path::new("\\\\server\\share\\report.pdf");
    assert_eq!(
        build_path_names(path),
        Err(format!("{} has an unsupported path prefix", path.display()))
    );
}

#[test]
fn a_call_whose_open_frame_went_to_the_link_settles_sent() {
    let (viewer_engine, router_engine, served_call_count) = build_kind_pair(true);
    let (_client_stream, engine_link_stream) = build_tcp_pair();
    let split_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_link_stream))
        .expect("the socket splits");
    let (stream_id, call_delivery) = viewer_engine
        .open_call_stream(
            split_socket,
            StreamUrgency::Foreground,
            FileServiceCall::ListRoots,
        )
        .expect("the call opens");
    let serve_deadline = Instant::now() + ENGINE_TEST_WAIT_DURATION;
    while served_call_count.load(Ordering::SeqCst) != 1 {
        assert!(
            Instant::now() < serve_deadline,
            "the router never served the call"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(call_delivery.get_state(), CallDeliveryState::Sent);
    assert_eq!(
        viewer_engine.settle_unanswered_call_stream(stream_id, &call_delivery),
        CallDeliveryState::Sent
    );
    viewer_engine.close_all();
    router_engine.close_all();
}
