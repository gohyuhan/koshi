//! A forward connection against a real router and its TLS listener: the
//! viewer dials through a proxy, opens a stream to a local echo server, the
//! proxy cuts the link mid-transfer, the viewer returns with its resume
//! token, and every byte arrives once. An attach connection beside it
//! carries session frames only.
//!
//! The router runs under one test home and starts one session. The proxy
//! and the echo server run on the loopback interface. No connection
//! leaves this machine.

mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use koshi_core::ids::SessionId;
use koshi_ipc::protocol::{ConnectionToken, IpcResponse, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::{
    ForwardCredential, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult, SessionSelector};
use koshi_ipc::tls::connect_tls_stream;
use koshi_ipc::transport::{build_frame_halves, Connection};
use koshi_link::forward_client::{
    dial_forward_connection, ForwardConnection, ForwardDialError, ForwardReturnOutcome,
};
use koshi_link::remote_client::{attach_remote_session, RemoteLink};

use common::{
    build_short_test_directory, create_session, resolve_runtime_directory_under_home,
    send_router_request, start_router_with_remote_access, RunningRouter, RunningSessions,
};

/// How long a dial in this test may take.
const TEST_DIAL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// The bytes the transfer moves each way through the echo server.
const TRANSFER_BYTE_COUNT: usize = 8 * 1024 * 1024;

/// One router with remote access on and one running session.
struct ForwardTestSession {
    /// The test home the router and the session run under.
    _server_home_directory: tempfile::TempDir,
    /// The router serving its remote listener.
    _router: RunningRouter,
    /// A connection to the router, for grants.
    router_connection: Connection,
    /// The session's processes, ended when the test ends.
    _session_processes: RunningSessions,
    /// Where the remote listener serves.
    listener_address: SocketAddr,
    /// The fingerprint of the certificate the listener presents.
    certificate_fingerprint: String,
    /// The id of the running session.
    session_id: SessionId,
}

/// Start a router with remote access on under a new test home, and one
/// session.
fn start_forward_test_session() -> ForwardTestSession {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(server_home_directory.path(), &runtime_directory, "");
    let created_session = create_session(&mut router_connection);
    let session_id = created_session.session_id;
    ForwardTestSession {
        _server_home_directory: server_home_directory,
        _router: router,
        router_connection,
        _session_processes: RunningSessions {
            runtime_directory,
            session_addresses: vec![created_session],
        },
        listener_address,
        certificate_fingerprint,
        session_id,
    }
}

/// Ask the router for a whole-machine grant and hand back its secret.
///
/// # Panics
/// When the router answers anything else than `Granted`.
fn grant_whole_machine_token(router_connection: &mut Connection) -> ConnectionToken {
    match send_router_request(
        router_connection,
        RouterRequestKind::GrantToken {
            identity: "viewer".to_string(),
            scope: TokenScope::HostWide,
            expires_in: None,
        },
    ) {
        RouterResult::Granted {
            connection_token, ..
        } => connection_token,
        unexpected_result => panic!("the grant was answered with {unexpected_result:?}"),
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

/// Start the echo server on a loopback port: it echoes every chunk back
/// slowly enough for a cut to land mid-transfer, and ends its write side
/// at end of input.
fn start_echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo server");
    let echo_port = listener.local_addr().expect("the echo address").port();
    std::thread::spawn(move || {
        let Ok((mut echo_stream, _)) = listener.accept() else {
            return;
        };
        let mut read_buffer = [0u8; 32768];
        loop {
            match echo_stream.read(&mut read_buffer) {
                Ok(0) => {
                    let _ = echo_stream.shutdown(Shutdown::Write);
                    return;
                }
                Ok(read_byte_count) => {
                    if echo_stream
                        .write_all(&read_buffer[..read_byte_count])
                        .is_err()
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return,
            }
        }
    });
    echo_port
}

/// A byte proxy between the viewer dial and the router listener. Closing
/// its sockets cuts the link exactly as a network cut presents it.
struct LinkProxy {
    /// The address the viewer dials.
    proxy_address: SocketAddr,
    /// Both ends of every proxied connection, for cutting.
    proxied_streams: Arc<Mutex<Vec<TcpStream>>>,
}

fn start_link_proxy(router_address: SocketAddr) -> LinkProxy {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the proxy");
    let proxy_address = listener.local_addr().expect("the proxy address");
    let proxied_streams: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let registered_streams = Arc::clone(&proxied_streams);
    std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            let Ok(viewer_stream) = accepted_stream else {
                continue;
            };
            let Ok(router_stream) = TcpStream::connect(router_address) else {
                continue;
            };
            let viewer_clone = viewer_stream.try_clone().expect("clone");
            let router_clone = router_stream.try_clone().expect("clone");
            registered_streams
                .lock()
                .expect("the proxied streams")
                .push(viewer_clone);
            registered_streams
                .lock()
                .expect("the proxied streams")
                .push(router_clone);
            std::thread::spawn(move || {
                copy_in_both_directions(viewer_stream, router_stream);
            });
        }
    });
    LinkProxy {
        proxy_address,
        proxied_streams,
    }
}

/// Copy bytes both ways between two proxy ends until either ends.
fn copy_in_both_directions(first_stream: TcpStream, second_stream: TcpStream) {
    let mut first_to_second = first_stream.try_clone().expect("clone");
    let mut second_to_first = second_stream.try_clone().expect("clone");
    let first_writer = second_stream;
    let mut second_writer = first_stream;
    std::thread::spawn(move || {
        copy_until_end(&mut second_to_first, &mut second_writer);
    });
    let mut first_writer = first_writer;
    copy_until_end(&mut first_to_second, &mut first_writer);
}

fn copy_until_end(source_stream: &mut TcpStream, target_stream: &mut TcpStream) {
    let mut copy_buffer = [0u8; 16384];
    loop {
        match source_stream.read(&mut copy_buffer) {
            Ok(0) => {
                let _ = target_stream.shutdown(Shutdown::Write);
                return;
            }
            Ok(read_byte_count) => {
                if target_stream
                    .write_all(&copy_buffer[..read_byte_count])
                    .is_err()
                {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

impl LinkProxy {
    /// Cut every proxied connection at once.
    fn cut(&self) {
        for proxied_stream in self
            .proxied_streams
            .lock()
            .expect("the proxied streams")
            .iter()
        {
            let _ = proxied_stream.shutdown(Shutdown::Both);
        }
    }
}

/// Read a program end to end of input. The count lands in
/// `received_byte_count` as bytes arrive. A read failure hands back the
/// partial bytes with the failure.
fn read_program_to_end(
    mut program_stream: TcpStream,
    received_byte_count: Arc<AtomicUsize>,
    received_sender: mpsc::Sender<Result<Vec<u8>, String>>,
) {
    let mut received_bytes = Vec::new();
    let mut read_buffer = [0u8; 65536];
    let read_outcome = loop {
        match program_stream.read(&mut read_buffer) {
            Ok(0) => break Ok(received_bytes),
            Ok(read_byte_count) => {
                received_bytes.extend_from_slice(&read_buffer[..read_byte_count]);
                received_byte_count.fetch_add(read_byte_count, Ordering::SeqCst);
            }
            Err(read_error) if read_error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(read_error) => {
                break Err(format!(
                    "a program read failed after {} bytes: {read_error}",
                    received_bytes.len()
                ));
            }
        }
    };
    let _ = received_sender.send(read_outcome);
}

#[test]
fn a_forward_stream_survives_a_cut_link_and_resumes_byte_identical() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);

    // The attach connection carries session frames only: its first frame
    // after the attach reads as a session answer.
    let (attach_reader_stream, attach_writer_stream) = connect_tls_stream(
        &test_session.listener_address.to_string(),
        &test_session.certificate_fingerprint,
        TEST_DIAL_TIMEOUT_DURATION,
    )
    .expect("the attach dial finishes its handshake");
    let (mut attach_frame_reader, mut attach_frame_writer) = build_frame_halves(
        Box::new(attach_reader_stream),
        Box::new(attach_writer_stream),
    );
    attach_frame_writer
        .send(&RemoteClientFrame::Hello {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            connection_token: granted_token.clone(),
        })
        .expect("the hello goes out");
    attach_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    match attach_frame_reader
        .recv::<RemoteServerFrame>()
        .expect("the welcome arrives")
    {
        RemoteServerFrame::Welcome {
            remote_protocol_version,
        } => assert_eq!(remote_protocol_version, REMOTE_PROTOCOL_VERSION),
        other_frame => panic!("want the welcome frame, got {other_frame:?}"),
    }
    attach_frame_reader.set_deadline(None);
    let (mut attach_frame_reader, _attach_frame_writer) = attach_remote_session(
        RemoteLink {
            frame_reader: attach_frame_reader,
            frame_writer: attach_frame_writer,
        },
        SessionSelector::SessionId(test_session.session_id),
        Duration::from_secs(30),
    )
    .expect("the attach reaches the session");
    attach_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let bridged_frame: RemoteServerFrame = attach_frame_reader
        .recv()
        .expect("the router bridges the attach");
    match bridged_frame {
        RemoteServerFrame::Bridged { transfer_ticket } => {
            assert!(transfer_ticket.is_some(), "the attach mints its ticket");
        }
        other_frame => panic!("want the bridged frame, got {other_frame:?}"),
    }
    let _hello_answer: IpcResponse = attach_frame_reader
        .recv()
        .expect("the session answers its hello");
    let forward_connection: ForwardConnection = dial_forward_connection(
        &proxy.proxy_address.to_string(),
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token.clone()),
    )
    .expect("the forward connection dials");

    let (engine_end_stream, viewer_program_stream) = build_tcp_pair();
    let stream_place = forward_connection.reserve_stream_place();
    let stream_id = forward_connection
        .open_stream(
            stream_place,
            koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: echo_port,
            },
            koshi_ipc::forward_stream::StreamSocket::from_tcp_stream(engine_end_stream),
        )
        .expect("the stream opens to the echo server");
    assert_eq!(stream_id, 1);

    let sent_bytes: Vec<u8> = (0..TRANSFER_BYTE_COUNT)
        .map(|byte_index| (byte_index % 251) as u8)
        .collect();
    let received_byte_count = Arc::new(AtomicUsize::new(0));
    let (received_sender, received_receiver) = mpsc::channel();
    let reader_program_stream = viewer_program_stream.try_clone().expect("clone");
    let reader_received_byte_count = Arc::clone(&received_byte_count);
    let reader_thread = std::thread::spawn(move || {
        read_program_to_end(
            reader_program_stream,
            reader_received_byte_count,
            received_sender,
        );
    });
    let mut writer_program_stream = viewer_program_stream.try_clone().expect("clone");
    let sent_for_writer = sent_bytes.clone();
    let writer_thread = std::thread::spawn(move || {
        writer_program_stream
            .write_all(&sent_for_writer)
            .expect("write");
        writer_program_stream
            .shutdown(Shutdown::Write)
            .expect("end");
    });

    let cut_deadline = Instant::now() + Duration::from_secs(15);
    while received_byte_count.load(Ordering::SeqCst) < 1024 * 1024 {
        assert!(Instant::now() < cut_deadline, "the transfer never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    proxy.cut();
    forward_connection.wait_for_link_drop();
    assert_eq!(
        forward_connection
            .return_after_drop(ForwardCredential::GrantSecret(granted_token.clone()))
            .expect("the return dials"),
        ForwardReturnOutcome::Resumed
    );

    let received_bytes = match received_receiver.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(received_bytes)) => received_bytes,
        Ok(Err(read_failure)) => panic!("{read_failure}"),
        Err(recv_error) => panic!(
            "the transfer finishes: {recv_error} after {} bytes; router tail:\n{}",
            received_byte_count.load(Ordering::SeqCst),
            test_session._router.format_error_tail()
        ),
    };
    writer_thread.join().expect("the writer finishes");
    reader_thread.join().expect("the reader finishes");
    assert_eq!(received_bytes.len(), sent_bytes.len());
    let first_difference = received_bytes
        .iter()
        .zip(sent_bytes.iter())
        .position(|(received_byte, sent_byte)| received_byte != sent_byte);
    assert_eq!(first_difference, None, "every echoed byte matches");
    drop(forward_connection);

    // No frame arrived on the attach connection during the transfer: a
    // fresh 300 ms window on the attach reader runs out.
    attach_frame_reader.set_deadline(Some(Instant::now() + Duration::from_millis(300)));
    // Unix waits with `poll`; Windows reads under `SO_RCVTIMEO`, which ends
    // with `WSAETIMEDOUT` (10060).
    #[cfg(unix)]
    let expected_timeout_detail = "the socket was not ready before the deadline".to_string();
    #[cfg(windows)]
    let expected_timeout_detail = std::io::Error::from_raw_os_error(10060).to_string();
    match attach_frame_reader.recv::<IpcResponse>() {
        Err(koshi_ipc::error::IpcError::Transport { error_detail }) => {
            assert_eq!(error_detail, expected_timeout_detail);
        }
        other_read => panic!("want the window to run out of time, got {other_read:?}"),
    }
}

/// How many remote connections the test router holds admitted now.
fn remote_connection_count(router_connection: &mut Connection) -> usize {
    match send_router_request(router_connection, RouterRequestKind::RemoteStatus) {
        RouterResult::RemoteStatus {
            remote_connection_count,
            ..
        } => remote_connection_count,
        other_result => panic!("want a remote status answer, got {other_result:?}"),
    }
}

#[test]
fn a_forward_place_with_no_stream_survives_a_return_and_opens_after_it() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);

    let forward_connection = dial_forward_connection(
        &proxy.proxy_address.to_string(),
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token.clone()),
    )
    .expect("the forward connection dials");
    let stream_place = forward_connection.reserve_stream_place();

    proxy.cut();
    forward_connection.wait_for_link_drop();
    assert_eq!(
        forward_connection
            .return_after_drop(ForwardCredential::GrantSecret(granted_token))
            .expect("the return dials"),
        ForwardReturnOutcome::Resumed
    );

    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let stream_id = forward_connection
        .open_stream(
            stream_place,
            koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: echo_port,
            },
            koshi_ipc::forward_stream::StreamSocket::from_tcp_stream(engine_end_stream),
        )
        .expect("the place opens its stream after the return");
    assert_eq!(stream_id, 1);
    viewer_program_stream
        .write_all(b"after the return")
        .expect("write to the echo server");
    let mut echoed_bytes = [0u8; 16];
    viewer_program_stream
        .read_exact(&mut echoed_bytes)
        .expect("read the echo");
    assert_eq!(&echoed_bytes, b"after the return");
    drop(forward_connection);
}

#[test]
fn dropping_a_forward_connection_ends_its_registration_on_the_router() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();

    let forward_connection = dial_forward_connection(
        &test_session.listener_address.to_string(),
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token.clone()),
    )
    .expect("the forward connection dials");
    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let stream_id = forward_connection
        .open_stream(
            forward_connection.reserve_stream_place(),
            koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: echo_port,
            },
            koshi_ipc::forward_stream::StreamSocket::from_tcp_stream(engine_end_stream),
        )
        .expect("the stream opens to the echo server");
    assert_eq!(stream_id, 1);
    viewer_program_stream
        .write_all(b"before the drop")
        .expect("write to the echo server");
    let mut echoed_bytes = [0u8; 15];
    viewer_program_stream
        .read_exact(&mut echoed_bytes)
        .expect("read the echo");
    assert_eq!(&echoed_bytes, b"before the drop");
    assert_eq!(
        remote_connection_count(&mut test_session.router_connection),
        1
    );

    drop(forward_connection);

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if remote_connection_count(&mut test_session.router_connection) == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the router still holds the dropped forward connection"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let redialled_connection = dial_forward_connection(
        &test_session.listener_address.to_string(),
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token),
    )
    .expect("a fresh dial after the drop admits");
    drop(redialled_connection);
}

#[test]
fn two_concurrent_returns_resume_once_and_the_other_finds_the_link_live() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);

    let forward_connection = Arc::new(
        dial_forward_connection(
            &proxy.proxy_address.to_string(),
            &test_session.certificate_fingerprint,
            ForwardCredential::GrantSecret(granted_token.clone()),
        )
        .expect("the forward connection dials"),
    );
    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let stream_id = forward_connection
        .open_stream(
            forward_connection.reserve_stream_place(),
            koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: echo_port,
            },
            koshi_ipc::forward_stream::StreamSocket::from_tcp_stream(engine_end_stream),
        )
        .expect("the stream opens to the echo server");
    assert_eq!(stream_id, 1);
    viewer_program_stream
        .write_all(b"before the cut")
        .expect("write before the cut");
    let mut echoed_before = [0u8; 14];
    viewer_program_stream
        .read_exact(&mut echoed_before)
        .expect("read before the cut");
    assert_eq!(&echoed_before, b"before the cut");

    proxy.cut();
    forward_connection.wait_for_link_drop();

    let return_barrier = Arc::new(Barrier::new(2));
    let (return_sender, return_receiver) = mpsc::channel();
    let mut return_threads = Vec::new();
    for _return_index in 0..2 {
        let connection_for_thread = Arc::clone(&forward_connection);
        let barrier_for_thread = Arc::clone(&return_barrier);
        let sender_for_thread = return_sender.clone();
        let credential = ForwardCredential::GrantSecret(granted_token.clone());
        return_threads.push(std::thread::spawn(move || {
            barrier_for_thread.wait();
            let _ = sender_for_thread.send(connection_for_thread.return_after_drop(credential));
        }));
    }
    drop(return_sender);
    let mut return_outcomes = Vec::new();
    for _return_index in 0..2 {
        return_outcomes.push(
            return_receiver
                .recv_timeout(Duration::from_secs(30))
                .expect("both returns answer"),
        );
    }
    for return_thread in return_threads {
        return_thread.join().expect("the return thread finishes");
    }
    let resumed_count = return_outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Ok(ForwardReturnOutcome::Resumed)))
        .count();
    assert_eq!(resumed_count, 1);
    let link_not_dropped_count = return_outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Err(ForwardDialError::LinkNotDropped)))
        .count();
    assert_eq!(link_not_dropped_count, 1);

    viewer_program_stream
        .write_all(b"after the returns")
        .expect("write after the returns");
    let mut echoed_after = [0u8; 17];
    viewer_program_stream
        .read_exact(&mut echoed_after)
        .expect("read after the returns");
    assert_eq!(&echoed_after, b"after the returns");
}
