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
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use koshi_core::discovery::{PaneLifecycle, SessionOverview};
use koshi_core::forward::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRecordState,
};
use koshi_core::ids::{ClientId, PaneId, SessionId};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::protocol::{ConnectionToken, IpcResponse, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use koshi_ipc::remote_servers::{
    resolve_server_store_path, SavedServer, ServerAddresses, ServerStore,
};
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::{
    ForwardCredential, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::router::{
    resolve_router_endpoint_path, RemotePort, RouterRequestKind, RouterResult, SessionSelector,
};
use koshi_ipc::tls::{connect_first_tls_stream, ReachedTlsStream};
use koshi_ipc::transport::{build_frame_halves, Connection, FrameReader, FrameWriter};
use koshi_link::forward_client::carrier::AttachedForwardCarrier;
use koshi_link::forward_client::listener::StartForwardError;
use sha2::{Digest, Sha256};

use koshi_link::forward_client::{
    dial_forward_connection, ForwardConnection, ForwardDialError, ForwardReturnOutcome,
};
use koshi_link::remote_client::{attach_remote_session, RemoteLink, SavedServerHandle};
use koshi_test_support::tcp_port::{find_unassigned_loopback_address, find_unassigned_port};

use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory,
    connect_to_router, copy_koshi_binary, create_session, grant_device_access,
    resolve_data_directory_under_home, resolve_runtime_directory_under_home, send_router_request,
    start_echo_server, start_router_from_binary, start_router_with_remote_access,
    write_saved_server_store, write_test_config, RunningRouter, RunningSessions, WAIT_DURATION,
};

/// How long a dial in this test may take.
const TEST_DIAL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// The bytes the transfer moves each way through the echo server.
const TRANSFER_BYTE_COUNT: usize = 8 * 1024 * 1024;

/// One router with remote access on and one running session.
struct ForwardTestSession {
    /// The session's processes, ended when the test ends, before the router.
    _session_processes: RunningSessions,
    /// The router serving its remote listener.
    _router: RunningRouter,
    /// A connection to the router, for grants.
    router_connection: Connection,
    /// Where the remote listener serves.
    listener_address: SocketAddr,
    /// The fingerprint of the certificate the listener presents.
    certificate_fingerprint: String,
    /// The id of the running session.
    session_id: SessionId,
    /// The test home the router and the session run under.
    server_home_directory: tempfile::TempDir,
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
        server_home_directory,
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

/// Let the device `viewer` in on the whole machine, and hand back its secret.
fn grant_whole_machine_token(router_connection: &mut Connection) -> ConnectionToken {
    grant_device_access(router_connection, "viewer", TokenScope::HostWide, None)
}

/// A connected TCP pair on the loopback interface.
fn build_tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let client_stream = TcpStream::connect(listener_address).expect("connect the pair");
    let (server_stream, _) = listener.accept().expect("accept the pair");
    (client_stream, server_stream)
}

/// A byte proxy between the viewer dial and the router listener. Closing
/// its sockets cuts the link exactly as a network cut presents it. While
/// it is blocked, it closes every connection it accepts.
struct LinkProxy {
    /// The address the viewer dials.
    proxy_address: SocketAddr,
    /// Both ends of every proxied connection, for cutting.
    proxied_streams: Arc<Mutex<Vec<TcpStream>>>,
    /// Whether the proxy closes the connections it accepts.
    is_blocked: Arc<AtomicBool>,
    /// How many connections the proxy closed while it was blocked.
    closed_connection_count: Arc<AtomicUsize>,
}

fn start_link_proxy(router_address: SocketAddr) -> LinkProxy {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the proxy");
    let proxy_address = listener.local_addr().expect("the proxy address");
    let proxied_streams: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let registered_streams = Arc::clone(&proxied_streams);
    let is_blocked = Arc::new(AtomicBool::new(false));
    let is_blocked_for_thread = Arc::clone(&is_blocked);
    let closed_connection_count = Arc::new(AtomicUsize::new(0));
    let closed_connection_count_for_thread = Arc::clone(&closed_connection_count);
    std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            let Ok(viewer_stream) = accepted_stream else {
                continue;
            };
            if is_blocked_for_thread.load(Ordering::SeqCst) {
                drop(viewer_stream);
                closed_connection_count_for_thread.fetch_add(1, Ordering::SeqCst);
                continue;
            }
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
        is_blocked,
        closed_connection_count,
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
    /// Close every connection the proxy accepts from now on, or proxy
    /// them again.
    fn set_blocked(&self, is_blocked: bool) {
        self.is_blocked.store(is_blocked, Ordering::SeqCst);
    }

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

/// Block until the link that `forward_connection`'s last dial or return
/// attached drops.
fn wait_for_forward_link_drop(forward_connection: &ForwardConnection) {
    forward_connection
        .get_engine()
        .wait_for_link_drop(forward_connection.get_link_generation());
}

/// Register a viewer-listen forward on `forward_connection` whose connect
/// end is the echo server on `echo_port`. Returns the record id.
fn register_echo_forward(forward_connection: &ForwardConnection, echo_port: u16) -> u64 {
    forward_connection
        .register_forward(
            ForwardDirection::ViewerListen,
            &ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            &ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: echo_port,
            },
        )
        .expect("the echo forward registers")
        .forward_id
}

/// Open one stream of the forward `forward_id` on `engine_end_stream`.
/// Returns the stream identifier.
fn open_forward_stream(
    forward_connection: &ForwardConnection,
    forward_id: u64,
    engine_end_stream: TcpStream,
) -> u32 {
    let split_socket = koshi_ipc::forward_stream::split_stream_socket(
        koshi_ipc::forward_stream::StreamSocket::from_tcp_stream(engine_end_stream),
    )
    .expect("the socket splits");
    forward_connection
        .get_engine()
        .open_stream(split_socket, forward_id)
        .expect("the stream opens")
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

/// Attach to the session of `test_session` with `granted_token`, and read up to
/// the session's answer to the hello. Hands back the two halves of the attach
/// connection and the transfer ticket the router minted. The ticket admits
/// while the connection stands.
fn attach_to_test_session(
    test_session: &ForwardTestSession,
    granted_token: &ConnectionToken,
) -> (FrameReader, FrameWriter, ConnectionToken) {
    let ReachedTlsStream {
        tls_reader: attach_reader_stream,
        tls_writer: attach_writer_stream,
        ..
    } = connect_first_tls_stream(
        &[test_session.listener_address.to_string()],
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
            access_term: None,
        } => assert_eq!(remote_protocol_version, REMOTE_PROTOCOL_VERSION),
        other_frame => panic!("want the welcome frame, got {other_frame:?}"),
    }
    attach_frame_reader.set_deadline(None);
    let (mut attach_frame_reader, attach_frame_writer) = attach_remote_session(
        RemoteLink {
            frame_reader: attach_frame_reader,
            frame_writer: attach_frame_writer,
            server_address: test_session.listener_address.to_string(),
            local_address: test_session.listener_address,
            access_term: None,
        },
        SessionSelector::SessionId(test_session.session_id),
        Duration::from_secs(30),
    )
    .expect("the attach reaches the session");
    attach_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let bridged_frame: RemoteServerFrame = attach_frame_reader
        .recv()
        .expect("the router bridges the attach");
    let RemoteServerFrame::Bridged {
        transfer_ticket: Some(transfer_ticket),
    } = bridged_frame
    else {
        panic!("want the bridged frame with the ticket of the attach, got {bridged_frame:?}");
    };
    let _hello_answer: IpcResponse = attach_frame_reader
        .recv()
        .expect("the session answers its hello");
    (attach_frame_reader, attach_frame_writer, transfer_ticket)
}

#[test]
fn a_forward_stream_survives_a_cut_link_and_resumes_byte_identical() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);

    // The attach connection carries session frames only: its first frame
    // after the attach reads as a session answer.
    let (mut attach_frame_reader, _attach_frame_writer, _transfer_ticket) =
        attach_to_test_session(&test_session, &granted_token);
    let forward_connection: ForwardConnection = dial_forward_connection(
        &[proxy.proxy_address.to_string()],
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token.clone()),
    )
    .expect("the forward connection dials");

    let (engine_end_stream, viewer_program_stream) = build_tcp_pair();
    let echo_forward_id = register_echo_forward(&forward_connection, echo_port);
    let stream_id = open_forward_stream(&forward_connection, echo_forward_id, engine_end_stream);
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
    wait_for_forward_link_drop(&forward_connection);
    assert_eq!(
        forward_connection
            .return_after_drop(
                &[proxy.proxy_address.to_string()],
                ForwardCredential::GrantSecret(granted_token.clone()),
            )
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
    let expected_timeout_detail = "this step ran out of time".to_string();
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
fn remote_connection_count(router_connection: &mut Connection) -> u32 {
    match send_router_request(router_connection, RouterRequestKind::RemoteStatus) {
        RouterResult::RemoteStatus(remote_access_status) => {
            remote_access_status.remote_connection_count
        }
        other_result => panic!("want a remote status answer, got {other_result:?}"),
    }
}

#[test]
fn a_registered_forward_survives_a_return_and_opens_a_stream_after_it() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);

    let forward_connection = dial_forward_connection(
        &[proxy.proxy_address.to_string()],
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token.clone()),
    )
    .expect("the forward connection dials");
    let echo_forward_id = register_echo_forward(&forward_connection, echo_port);

    proxy.cut();
    wait_for_forward_link_drop(&forward_connection);
    assert_eq!(
        forward_connection
            .return_after_drop(
                &[proxy.proxy_address.to_string()],
                ForwardCredential::GrantSecret(granted_token),
            )
            .expect("the return dials"),
        ForwardReturnOutcome::Resumed
    );

    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let stream_id = open_forward_stream(&forward_connection, echo_forward_id, engine_end_stream);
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
fn a_forward_returns_through_the_second_address_when_the_first_one_stops_answering() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let dial_addresses = [
        proxy.proxy_address.to_string(),
        test_session.listener_address.to_string(),
    ];
    let forward_connection = dial_forward_connection(
        &dial_addresses,
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the forward connection dials");
    let echo_forward_id = register_echo_forward(&forward_connection, echo_port);
    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    open_forward_stream(&forward_connection, echo_forward_id, engine_end_stream);

    proxy.set_blocked(true);
    proxy.cut();
    wait_for_forward_link_drop(&forward_connection);
    assert_eq!(
        forward_connection
            .return_after_drop(&dial_addresses, grant_credential(&granted_token))
            .expect("the second address answers"),
        ForwardReturnOutcome::Resumed
    );

    viewer_program_stream
        .write_all(b"same stream")
        .expect("write after the return");
    let mut echoed_bytes = [0u8; 11];
    viewer_program_stream
        .read_exact(&mut echoed_bytes)
        .expect("read after the return");
    assert_eq!(&echoed_bytes, b"same stream");
}

#[test]
fn dropping_a_forward_connection_ends_its_registration_on_the_router() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();

    let forward_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        ForwardCredential::GrantSecret(granted_token.clone()),
    )
    .expect("the forward connection dials");
    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let echo_forward_id = register_echo_forward(&forward_connection, echo_port);
    let stream_id = open_forward_stream(&forward_connection, echo_forward_id, engine_end_stream);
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
        &[test_session.listener_address.to_string()],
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
            &[proxy.proxy_address.to_string()],
            &test_session.certificate_fingerprint,
            ForwardCredential::GrantSecret(granted_token.clone()),
        )
        .expect("the forward connection dials"),
    );
    let (engine_end_stream, mut viewer_program_stream) = build_tcp_pair();
    viewer_program_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    let echo_forward_id = register_echo_forward(&forward_connection, echo_port);
    let stream_id = open_forward_stream(&forward_connection, echo_forward_id, engine_end_stream);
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
    wait_for_forward_link_drop(&forward_connection);

    let return_barrier = Arc::new(Barrier::new(2));
    let (return_sender, return_receiver) = mpsc::channel();
    let mut return_threads = Vec::new();
    for _return_index in 0..2 {
        let connection_for_thread = Arc::clone(&forward_connection);
        let barrier_for_thread = Arc::clone(&return_barrier);
        let sender_for_thread = return_sender.clone();
        let credential = ForwardCredential::GrantSecret(granted_token.clone());
        let dial_addresses = [proxy.proxy_address.to_string()];
        return_threads.push(std::thread::spawn(move || {
            barrier_for_thread.wait();
            let _ = sender_for_thread
                .send(connection_for_thread.return_after_drop(&dial_addresses, credential));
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

/// A carrier that dials `dial_address`, which no store holds, and checks the
/// test router's certificate, with its port locks in the test home.
fn build_test_carrier(
    test_session: &ForwardTestSession,
    dial_address: String,
) -> AttachedForwardCarrier {
    AttachedForwardCarrier::new(
        SavedServerHandle::from_store_directory(
            test_session
                .server_home_directory
                .path()
                .join("viewer-data"),
            ServerAddresses::from_single_address(dial_address),
            Some(test_session.certificate_fingerprint.clone()),
        ),
        test_session.certificate_fingerprint.clone(),
        test_session
            .server_home_directory
            .path()
            .join("forward-ports"),
    )
}

/// A carrier for a server that the store under `viewer_data_directory` holds at
/// `first_address` and at the address `test_session` listens on, in that order,
/// never reached before. Its port locks are in the test home.
fn build_two_address_carrier(
    test_session: &ForwardTestSession,
    granted_token: &ConnectionToken,
    viewer_data_directory: &std::path::Path,
    first_address: String,
) -> AttachedForwardCarrier {
    let server_addresses = ServerAddresses::try_from(vec![
        first_address,
        test_session.listener_address.to_string(),
    ])
    .expect("two addresses");
    ServerStore {
        saved_servers: vec![SavedServer {
            server_addresses: server_addresses.clone(),
            ..build_test_session_saved_server(test_session, granted_token)
        }],
        ..ServerStore::new()
    }
    .write_server_store_to_path(&resolve_server_store_path(viewer_data_directory))
    .expect("the saved-server store is written");
    AttachedForwardCarrier::new(
        SavedServerHandle::from_store_directory(
            viewer_data_directory.to_path_buf(),
            server_addresses,
            Some(test_session.certificate_fingerprint.clone()),
        ),
        test_session.certificate_fingerprint.clone(),
        test_session
            .server_home_directory
            .path()
            .join("forward-ports"),
    )
}

/// A saved server named `desk` at the address `test_session` listens on,
/// holding `granted_token` and the certificate it presents.
fn build_test_session_saved_server(
    test_session: &ForwardTestSession,
    granted_token: &ConnectionToken,
) -> SavedServer {
    SavedServer {
        connection_token: granted_token.clone(),
        ..build_saved_server(
            "desk",
            test_session.listener_address.to_string(),
            Some(test_session.certificate_fingerprint.clone()),
        )
    }
}

/// A grant secret credential for `granted_token`.
fn grant_credential(granted_token: &ConnectionToken) -> ForwardCredential {
    ForwardCredential::GrantSecret(granted_token.clone())
}

/// A loopback TCP listen end on `port`.
fn loopback_listen_end(port: u16) -> ForwardListenEnd {
    ForwardListenEnd::Tcp {
        bind_address: None,
        port,
    }
}

/// A TCP connect end on `port`.
fn tcp_connect_end(port: u16) -> ForwardConnectEnd {
    ForwardConnectEnd::Tcp {
        host: "127.0.0.1".to_string(),
        port,
    }
}

#[test]
fn a_viewer_listener_carries_a_connection_to_the_session_machine() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let carrier = build_test_carrier(&test_session, test_session.listener_address.to_string());
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let ForwardListenEnd::Tcp {
        bind_address: None,
        port: bound_port,
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    assert_ne!(bound_port, 0);
    let mut client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the viewer listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream
        .write_all(b"through the listener")
        .expect("write");
    let mut echoed_bytes = [0u8; 20];
    client_stream.read_exact(&mut echoed_bytes).expect("read");
    assert_eq!(&echoed_bytes, b"through the listener");
}

#[test]
fn a_router_listener_carries_a_connection_from_the_session_machine() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let carrier = build_test_carrier(&test_session, test_session.listener_address.to_string());
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::RouterListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the router listener starts");
    let ForwardListenEnd::Tcp {
        bind_address: None,
        port: bound_port,
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    assert_ne!(bound_port, 0, "port 0 allocates a real port");
    let mut client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the router listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream
        .write_all(b"through the router")
        .expect("write");
    let mut echoed_bytes = [0u8; 18];
    client_stream.read_exact(&mut echoed_bytes).expect("read");
    assert_eq!(&echoed_bytes, b"through the router");
    let forward_rows = carrier
        .list_forwards(grant_credential(&granted_token))
        .expect("list the forwards");
    assert_eq!(forward_rows.len(), 1);
    assert_eq!(
        forward_rows[0].bound_listen_end,
        registered_forward.bound_listen_end
    );
    assert_eq!(forward_rows[0].state, ForwardRecordState::Active);
}

/// Send `sent_text` through `forwarded_stream` to the echo server and back.
fn echo_through(forwarded_stream: &mut TcpStream, sent_text: &str) {
    forwarded_stream
        .set_read_timeout(Some(WAIT_DURATION))
        .expect("set the read timeout");
    forwarded_stream
        .write_all(sent_text.as_bytes())
        .expect("the forward takes bytes");
    let mut echoed_bytes = vec![0u8; sent_text.len()];
    forwarded_stream
        .read_exact(&mut echoed_bytes)
        .expect("the bytes come back");
    assert_eq!(echoed_bytes, sent_text.as_bytes());
}

/// Wait until `forwarded_stream` ends with no further byte.
fn assert_stream_ends(forwarded_stream: &mut TcpStream) {
    match forwarded_stream.read(&mut [0u8; 1]) {
        Ok(0) => {}
        Err(read_error)
            if matches!(
                read_error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("the connection stands after its forward ended: {other:?}"),
    }
}

/// End every forward of a carrier that holds one forward in each direction with
/// an open connection each, with the link up, or cut first when
/// `is_link_cut`. Both connections end, both viewer ends are gone, and a
/// carrier whose link returns ends both records on the router.
fn check_ending_every_forward(is_link_cut: bool) {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let carrier = build_test_carrier(&test_session, proxy.proxy_address.to_string());
    let mut forward_ids = Vec::new();
    let mut open_streams = Vec::new();
    for direction in [
        ForwardDirection::ViewerListen,
        ForwardDirection::RouterListen,
    ] {
        let registered_forward = carrier
            .start_forward(
                grant_credential(&granted_token),
                direction,
                &loopback_listen_end(0),
                &tcp_connect_end(echo_port),
            )
            .expect("the forward starts");
        let ForwardListenEnd::Tcp { port, .. } = registered_forward.bound_listen_end else {
            panic!("a loopback listen end fills its port");
        };
        let mut open_stream =
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect to the forward");
        echo_through(&mut open_stream, "before the end");
        forward_ids.push(Some(registered_forward.forward_id));
        open_streams.push((port, open_stream));
    }
    if is_link_cut {
        proxy.set_blocked(true);
        proxy.cut();
    }

    assert_eq!(carrier.end_every_forward(), forward_ids);

    assert_stream_ends(&mut open_streams[0].1);
    TcpStream::connect((Ipv4Addr::LOCALHOST, open_streams[0].0))
        .expect_err("the viewer listener is closed");
    if is_link_cut {
        proxy.set_blocked(false);
        carrier
            .note_link_restored(grant_credential(&granted_token))
            .expect("the carrier returns after the cut");
    } else {
        for forward_id in &forward_ids {
            carrier
                .close_forward(grant_credential(&granted_token), *forward_id)
                .expect("the router closes the record");
        }
    }
    assert_stream_ends(&mut open_streams[1].1);
    assert_eq!(
        carrier
            .list_forwards(grant_credential(&granted_token))
            .expect("list the forwards"),
        Vec::new()
    );
    assert_eq!(carrier.end_every_forward(), Vec::new());
}

#[test]
fn ending_every_forward_closes_the_open_connections_of_both_directions() {
    check_ending_every_forward(false);
}

#[test]
fn ending_every_forward_while_the_link_is_down_ends_the_records_when_it_returns() {
    check_ending_every_forward(true);
}

#[test]
fn a_taken_viewer_port_refuses_with_that_port() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let taken_listener = TcpListener::bind("127.0.0.1:0").expect("bind the taken port");
    let taken_port = taken_listener.local_addr().expect("the taken port").port();
    let carrier = build_test_carrier(&test_session, test_session.listener_address.to_string());
    let start_result = carrier.start_forward(
        grant_credential(&granted_token),
        ForwardDirection::ViewerListen,
        &ForwardListenEnd::Tcp {
            bind_address: Some("127.0.0.1".to_string()),
            port: taken_port,
        },
        &tcp_connect_end(5173),
    );
    assert!(
        matches!(
            start_result,
            Err(koshi_link::forward_client::carrier::CarrierForwardError::Start(
                StartForwardError::BindRefused(
                    koshi_ipc::forward_stream::ForwardRegisterRefusal::ListenPortTaken { port }
                )
            )) if port == taken_port
        ),
        "expected a taken-port bind refusal for {taken_port}, got {start_result:?}"
    );
}

#[test]
fn a_connection_through_a_viewer_listener_survives_a_cut_and_a_return() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let carrier = build_test_carrier(&test_session, proxy.proxy_address.to_string());
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let ForwardListenEnd::Tcp {
        port: bound_port, ..
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    let mut client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the viewer listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream.write_all(b"before the cut").expect("write");
    let mut echoed_before = [0u8; 14];
    client_stream.read_exact(&mut echoed_before).expect("read");
    assert_eq!(&echoed_before, b"before the cut");

    proxy.cut();
    carrier
        .note_link_restored(grant_credential(&granted_token))
        .expect("the carrier returns after the cut");

    client_stream
        .write_all(b"after the cut")
        .expect("write after");
    let mut echoed_after = [0u8; 13];
    client_stream
        .read_exact(&mut echoed_after)
        .expect("read after");
    assert_eq!(&echoed_after, b"after the cut");
}

#[test]
fn a_carrier_returns_through_the_second_address_when_the_first_one_stops_answering() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let viewer_data_directory = test_session
        .server_home_directory
        .path()
        .join("viewer-data");
    let carrier = build_two_address_carrier(
        &test_session,
        &granted_token,
        &viewer_data_directory,
        proxy.proxy_address.to_string(),
    );
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let ForwardListenEnd::Tcp {
        port: bound_port, ..
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    let mut client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the viewer listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream.write_all(b"before").expect("write");
    let mut echoed_before = [0u8; 6];
    client_stream.read_exact(&mut echoed_before).expect("read");
    assert_eq!(&echoed_before, b"before");
    assert_eq!(
        load_last_reached_address(&viewer_data_directory),
        None,
        "the dial opened on the address it started with"
    );

    proxy.set_blocked(true);
    proxy.cut();
    carrier
        .note_link_restored(grant_credential(&granted_token))
        .expect("the carrier returns through the second address");

    client_stream.write_all(b"after").expect("write after");
    let mut echoed_after = [0u8; 5];
    client_stream
        .read_exact(&mut echoed_after)
        .expect("read after");
    assert_eq!(&echoed_after, b"after");
    // The return holds the carrier until the address is saved, and this call
    // waits for it.
    carrier
        .list_forwards(grant_credential(&granted_token))
        .expect("the link is live again");
    assert_eq!(
        load_last_reached_address(&viewer_data_directory),
        Some(test_session.listener_address.to_string())
    );
}

#[test]
fn a_carrier_that_dials_past_a_dead_address_saves_the_one_it_reached() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let viewer_data_directory = test_session
        .server_home_directory
        .path()
        .join("viewer-data");
    let carrier = build_two_address_carrier(
        &test_session,
        &granted_token,
        &viewer_data_directory,
        "127.0.0.1:1".to_string(),
    );

    carrier
        .list_forwards(grant_credential(&granted_token))
        .expect("the carrier dials the second address");

    assert_eq!(
        load_last_reached_address(&viewer_data_directory),
        Some(test_session.listener_address.to_string())
    );
}

#[test]
fn the_drop_watcher_reports_each_forward_link_it_brings_back() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let carrier = build_test_carrier(&test_session, proxy.proxy_address.to_string());
    let (restored_sender, restored_receiver) = mpsc::channel::<()>();
    carrier.set_link_restored_reporter(Arc::new(move || {
        let _ = restored_sender.send(());
    }));
    carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    assert_eq!(
        restored_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty),
        "the first dial is no restore"
    );

    proxy.cut();

    assert_eq!(
        restored_receiver.recv_timeout(Duration::from_secs(15)),
        Ok(()),
        "the watcher brought the cut link back and reported it"
    );
}

#[test]
fn a_ticket_brings_its_forward_link_back_after_failed_dials_and_after_each_drop() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let (_attach_frame_reader, _attach_frame_writer, transfer_ticket) =
        attach_to_test_session(&test_session, &granted_token);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let carrier = build_test_carrier(&test_session, proxy.proxy_address.to_string());
    let (restored_sender, restored_receiver) = mpsc::channel::<()>();
    carrier.set_link_restored_reporter(Arc::new(move || {
        let _ = restored_sender.send(());
    }));
    carrier
        .start_forward(
            ForwardCredential::TransferTicket(transfer_ticket),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");

    proxy.set_blocked(true);
    proxy.cut();
    let failed_dial_deadline = Instant::now() + WAIT_DURATION;
    while proxy.closed_connection_count.load(Ordering::SeqCst) < 2 {
        assert!(
            Instant::now() < failed_dial_deadline,
            "the ticket is presented again after a dial that failed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    proxy.set_blocked(false);
    assert_eq!(
        restored_receiver.recv_timeout(WAIT_DURATION),
        Ok(()),
        "the link is back once the server answers again"
    );

    proxy.cut();
    assert_eq!(
        restored_receiver.recv_timeout(WAIT_DURATION),
        Ok(()),
        "the same ticket brings a second dropped link back"
    );
}

#[test]
fn after_the_carrier_is_cut_the_next_connection_takes_its_remote_forward_over() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let first_connection = dial_forward_connection(
        &[proxy.proxy_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the first forward connection dials");
    let registered_forward = first_connection
        .register_forward(
            ForwardDirection::RouterListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the first remote forward registers");
    let bound_listen_end = registered_forward.bound_listen_end.clone();

    proxy.cut();

    let second_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the second forward connection dials");
    // Poll the listing until the first record reads away, then register
    // the same listen end and take it over.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let forward_rows = second_connection
            .list_forwards()
            .expect("list the forwards");
        let is_away = forward_rows
            .iter()
            .any(|row| row.state == ForwardRecordState::Away);
        if is_away {
            break;
        }
        assert!(Instant::now() < deadline, "the record never went away");
        std::thread::sleep(Duration::from_millis(25));
    }
    let taken_over_forward = second_connection
        .register_forward(
            ForwardDirection::RouterListen,
            &bound_listen_end,
            &tcp_connect_end(echo_port),
        )
        .expect("the away record is taken over at once");
    assert_eq!(taken_over_forward.forward_id, registered_forward.forward_id);
    assert_eq!(taken_over_forward.bound_listen_end, bound_listen_end);
    drop(first_connection);
}

#[test]
fn dropping_the_carrier_ends_its_records_on_the_router() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let carrier = build_test_carrier(&test_session, test_session.listener_address.to_string());
    carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let listing_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the listing connection dials");
    assert_eq!(listing_connection.list_forwards().expect("list").len(), 1);
    drop(carrier);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if listing_connection.list_forwards().expect("list").is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "the record never ended");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Ctrl+C, a closed terminal and `kill` each end `koshi forward` with no record
/// left. On Windows the test sends Ctrl+Break, which reaches one process group.
#[test]
fn ending_koshi_forward_removes_its_records_from_the_list() {
    #[cfg(unix)]
    for signal_name in ["INT", "HUP", "TERM", "QUIT"] {
        check_ending_koshi_forward(signal_name);
    }
    #[cfg(windows)]
    check_ending_koshi_forward("BREAK");
}

/// A running `koshi forward -L 0:127.0.0.1:<echo port> --remote desk` under a
/// viewer test home that saves the test session as `desk`.
struct KoshiForwardChild {
    child: std::process::Child,
    /// Gives the child's whole stderr once the child ends.
    stderr_receiver: mpsc::Receiver<String>,
    /// The port of this machine that the started line names.
    bound_port: u16,
    /// The viewer test home, kept while the child runs.
    _viewer_home_directory: tempfile::TempDir,
}

/// Start `koshi forward` to `echo_port` of the session machine under
/// `granted_token`, and read the port its started line names.
fn start_koshi_forward_child(
    test_session: &ForwardTestSession,
    granted_token: &ConnectionToken,
    echo_port: u16,
) -> KoshiForwardChild {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let viewer_home_directory = build_short_test_directory();
    let saved_server = build_test_session_saved_server(test_session, granted_token);
    write_saved_server_store(viewer_home_directory.path(), vec![saved_server]);
    let spec_text = format!("0:127.0.0.1:{echo_port}");
    let mut child_command = build_koshi_command_under_home(viewer_home_directory.path());
    child_command
        .args(["forward", "-L", &spec_text, "--remote", "desk"])
        .stdout(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        child_command
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = child_command
        .spawn()
        .expect("the koshi forward child starts");
    let child_stdout = child.stdout.take().expect("the child stdout");
    let child_stderr = child.stderr.take().expect("the child stderr");
    let (stderr_sender, stderr_receiver) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut stderr_reader = BufReader::new(child_stderr);
        let mut stderr_text = String::new();
        let _ = stderr_reader.read_to_string(&mut stderr_text);
        let _ = stderr_sender.send(stderr_text);
    });
    let (line_sender, line_receiver) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut stdout_reader = BufReader::new(child_stdout);
        let mut first_line = String::new();
        let _ = stdout_reader.read_line(&mut first_line);
        let _ = line_sender.send(first_line);
    });
    let started_line = line_receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the started line arrives");
    let bound_port: u16 = started_line
        .strip_prefix("localhost:")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|port_text| port_text.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "the started line names its port, got: {started_line:?}, stderr: {:?}",
                stderr_receiver.try_recv().unwrap_or_else(|_| {
                    child.wait().expect("the child ends");
                    stderr_receiver.recv().expect("the child stderr arrives")
                })
            )
        });
    KoshiForwardChild {
        child,
        stderr_receiver,
        bound_port,
        _viewer_home_directory: viewer_home_directory,
    }
}

/// Wait up to 15 seconds for `koshi_forward_child` to end, and hand back its
/// exit code and its whole stderr. A child still running then is killed, and
/// the test fails.
fn wait_for_koshi_forward_end(mut koshi_forward_child: KoshiForwardChild) -> (Option<i32>, String) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let exit_status = loop {
        if let Some(exit_status) = koshi_forward_child
            .child
            .try_wait()
            .expect("the child status reads")
        {
            break exit_status;
        }
        if Instant::now() >= deadline {
            let _ = koshi_forward_child.child.kill();
            let _ = koshi_forward_child.child.wait();
            panic!(
                "koshi forward still runs, stderr: {:?}",
                koshi_forward_child
                    .stderr_receiver
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stderr_text = koshi_forward_child
        .stderr_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the child stderr arrives");
    (exit_status.code(), stderr_text)
}

#[test]
fn koshi_forward_ends_once_another_command_closed_its_forward() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let koshi_forward_child = start_koshi_forward_child(&test_session, &granted_token, echo_port);
    let closing_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the closing connection dials");
    let forward_ids: Vec<u64> = closing_connection
        .list_forwards()
        .expect("list the forwards")
        .iter()
        .map(|row| row.forward_id)
        .collect();
    assert_eq!(forward_ids.len(), 1, "rows: {forward_ids:?}");
    assert_eq!(
        closing_connection
            .close_forward(Some(forward_ids[0]))
            .expect("close the forward"),
        forward_ids
    );

    let (exit_code, stderr_text) = wait_for_koshi_forward_end(koshi_forward_child);
    assert_eq!(exit_code, Some(0), "stderr: {stderr_text:?}");
    assert_eq!(
        stderr_text.lines().last(),
        Some("koshi forward: every forward of this command ended")
    );
}

#[test]
fn koshi_forward_ends_with_the_refusal_once_its_grant_is_revoked_and_dials_no_more() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let koshi_forward_child = start_koshi_forward_child(&test_session, &granted_token, echo_port);
    let bound_port = koshi_forward_child.bound_port;
    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::RevokeToken {
                identity: "viewer".to_string(),
                scope: None,
            },
        ),
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );

    let (exit_code, stderr_text) = wait_for_koshi_forward_end(koshi_forward_child);
    let Err(ForwardDialError::NotAdmitted(revoked_refusal)) = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    ) else {
        panic!("a dial with the revoked secret is refused");
    };
    assert_eq!(
        exit_code,
        Some(koshi_core::command::CliExitCode::RuntimeAction.get_exit_code()),
        "stderr: {stderr_text:?}"
    );
    let expected_last_line = format!(
        "koshi: {}",
        koshi_core::notification::end_sentence(&revoked_refusal.to_string())
    );
    assert_eq!(
        stderr_text.lines().last(),
        Some(expected_last_line.as_str())
    );
    assert!(TcpStream::connect(("127.0.0.1", bound_port)).is_err());

    let replacement_token = grant_whole_machine_token(&mut test_session.router_connection);
    dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&replacement_token),
    )
    .expect("a new grant dials from the same address");
}

/// Start `koshi forward`, send a connection through it, end it with
/// `signal_name`, and check that the server lists no forward.
fn check_ending_koshi_forward(signal_name: &str) {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let KoshiForwardChild {
        mut child,
        stderr_receiver,
        bound_port,
        _viewer_home_directory,
    } = start_koshi_forward_child(&test_session, &granted_token, echo_port);
    let mut client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the child listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream
        .write_all(b"through the child")
        .expect("write");
    let mut echoed_bytes = [0u8; 17];
    client_stream.read_exact(&mut echoed_bytes).expect("read");
    assert_eq!(&echoed_bytes, b"through the child");

    #[cfg(unix)]
    {
        let child_id = child.id() as i32;
        let kill_output = std::process::Command::new("kill")
            .args([&format!("-{signal_name}"), &child_id.to_string()])
            .output()
            .expect("the kill command runs");
        assert!(
            kill_output.status.success(),
            "SIG{signal_name} sent to the child"
        );
    }
    #[cfg(windows)]
    {
        // SAFETY: `GenerateConsoleCtrlEvent` reads only its two integer
        // arguments. A child in its own process group receives
        // CTRL_BREAK_EVENT, not CTRL_C_EVENT: a CTRL+C signal cannot
        // be limited to a specific process group, so the event sent
        // to the group is the break event, which the handler in
        // `koshi forward` treats as Ctrl+C.
        let is_sent = unsafe {
            windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(
                windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
                child.id(),
            )
        };
        assert_ne!(is_sent, 0, "Ctrl+Break reaches the child's process group");
    }
    let child_status = child.wait().expect("the child ends");
    assert_eq!(child_status.code(), Some(0), "after {signal_name}");

    let listing_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the listing connection dials");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_seen_rows;
    loop {
        last_seen_rows = listing_connection.list_forwards().expect("list");
        if last_seen_rows.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the record never ended, rows: {last_seen_rows:?}, remote connections: {}, stderr: {:?}",
            remote_connection_count(&mut test_session.router_connection),
            stderr_receiver.try_recv().unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The last 2000 bytes the attach client wrote to its terminal, as
/// lossy text, for a failure message to name its cause.
fn format_terminal_output_tail(output_bytes: &Arc<Mutex<Vec<u8>>>) -> String {
    let locked_output_bytes = output_bytes.lock().expect("the terminal output lock");
    let tail_start = locked_output_bytes.len().saturating_sub(2000);
    String::from_utf8_lossy(&locked_output_bytes[tail_start..]).into_owned()
}

/// The characters on the screen of an 80-column, 24-row terminal that read
/// every byte of `output_bytes`, row after row from the top, with no space, no
/// control character and no box-drawing character (U+2500 to U+257F). A line
/// that wraps inside a pane border reads as one run.
fn read_screen_text(output_bytes: &Arc<Mutex<Vec<u8>>>) -> String {
    let mut terminal_engine =
        koshi_terminal::engine::TerminalEngine::from_pty_size(koshi_core::process::PtySize {
            column_count: 80,
            row_count: 24,
        });
    let _device_query_replies =
        terminal_engine.process_pty_output(&output_bytes.lock().expect("the terminal output lock"));
    let screen_grid = terminal_engine.get_terminal_state().get_active_grid();
    let mut screen_text = String::new();
    for row_index in 0..24 {
        for column_index in 0..80 {
            let Some(cell) = screen_grid.get_cell(row_index, column_index) else {
                continue;
            };
            let character = cell.get_character();
            let is_box_drawing = ('\u{2500}'..='\u{257f}').contains(&character);
            if !character.is_whitespace() && !character.is_control() && !is_box_drawing {
                screen_text.push(character);
            }
        }
    }
    screen_text
}

/// One attach client started on a pseudo terminal: its writer, the
/// bytes it wrote to the terminal, and the end that stops it.
struct SpawnedAttachClient {
    /// Typed into the client's terminal.
    writer: Box<dyn std::io::Write + Send>,
    /// Every byte drained from the terminal's master side.
    output_bytes: Arc<Mutex<Vec<u8>>>,
    /// Stops the client process.
    terminate: Box<dyn FnOnce() + Send>,
}

/// Start `koshi join --remote desk <session_id_text>` on a pseudo
/// terminal under `home_directory`, on Unix through `openpty`.
#[cfg(unix)]
fn spawn_attach_client_on_pty(
    home_directory: &std::path::Path,
    session_id_text: &str,
) -> SpawnedAttachClient {
    use std::io::Read;
    use std::os::unix::io::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    use common::build_koshi_command_under_home;

    let mut leader_descriptor: libc::c_int = -1;
    let mut follower_descriptor: libc::c_int = -1;
    let mut terminal_window_size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `openpty` writes the two descriptors it opens into the two
    // integers. A null name and a null `termios` are allowed, and the
    // window size outlives the call.
    let open_result = unsafe {
        libc::openpty(
            &mut leader_descriptor,
            &mut follower_descriptor,
            std::ptr::null_mut(),
            std::ptr::null_mut::<libc::termios>(),
            &raw mut terminal_window_size,
        )
    };
    assert_eq!(
        open_result,
        0,
        "openpty failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `openpty` opened both descriptors for this process, and each
    // one is owned here once.
    let (leader_terminal, follower_terminal) = unsafe {
        (
            OwnedFd::from_raw_fd(leader_descriptor),
            OwnedFd::from_raw_fd(follower_descriptor),
        )
    };
    let clone_follower = || {
        follower_terminal
            .try_clone()
            .expect("the follower descriptor is duplicated")
    };
    let mut attach_child = build_koshi_command_under_home(home_directory)
        .args(["join", "--remote", "desk", session_id_text])
        .stdin(Stdio::from(clone_follower()))
        .stdout(Stdio::from(clone_follower()))
        .stderr(Stdio::from(clone_follower()))
        .process_group(0)
        .spawn()
        .expect("the attach client starts");
    let leader_writer = std::fs::File::from(leader_terminal.try_clone().expect("clone the leader"));
    let output_bytes = Arc::new(Mutex::new(Vec::new()));
    let reader_output_bytes = Arc::clone(&output_bytes);
    std::thread::spawn(move || {
        let mut leader_reader = std::fs::File::from(leader_terminal);
        let mut read_bytes = [0u8; 4096];
        while let Ok(read_byte_count) = leader_reader.read(&mut read_bytes) {
            if read_byte_count == 0 {
                return;
            }
            reader_output_bytes
                .lock()
                .expect("the terminal output lock")
                .extend_from_slice(&read_bytes[..read_byte_count]);
        }
    });
    let attach_child_id = attach_child.id() as i32;
    SpawnedAttachClient {
        writer: Box::new(leader_writer),
        output_bytes,
        terminate: Box::new(move || {
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &attach_child_id.to_string()])
                .output();
            let _ = attach_child.wait();
        }),
    }
}

/// Start `koshi join --remote desk <session_id_text>` on a pseudo
/// console under `home_directory`, on Windows through the portable
/// PTY backend's ConPTY pane launch.
#[cfg(windows)]
fn spawn_attach_client_on_pty(
    home_directory: &std::path::Path,
    session_id_text: &str,
) -> SpawnedAttachClient {
    use std::collections::BTreeMap;

    use koshi_core::ids::PaneId;
    use koshi_core::process::{ExitStatus, KillPolicy, PtySize, ShellKind, SpawnSpec};
    use koshi_pty::backend::state::{PtyBackend, PtySink};
    use koshi_pty::portable::PortablePtyBackend;

    /// Collects one pane's output bytes for the test.
    struct CollectingSink(Arc<Mutex<Vec<u8>>>);

    impl PtySink for CollectingSink {
        fn accept_output_bytes(&self, _pane_id: PaneId, output_bytes: Vec<u8>) -> bool {
            self.0
                .lock()
                .expect("the terminal output lock")
                .extend_from_slice(&output_bytes);
            true
        }

        fn accept_exit_status(&self, _pane_id: PaneId, _exit_status: ExitStatus) {}
    }

    /// Writes typed bytes into the pane through the backend.
    struct BackendWriter {
        backend: Arc<PortablePtyBackend>,
        pane_id: PaneId,
    }

    impl std::io::Write for BackendWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.backend
                .write_pane_input(self.pane_id, buffer)
                .map_err(|pane_error| std::io::Error::other(pane_error.to_string()))?;
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let output_bytes = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(PortablePtyBackend::with_pty_sink(Arc::new(CollectingSink(
        Arc::clone(&output_bytes),
    ))));
    let pane_id = PaneId::new();
    let (child_environment_variables, removed_variable_names) =
        common::build_koshi_child_environment(home_directory);
    let mut environment_variables: BTreeMap<String, String> = BTreeMap::new();
    for (variable_name, variable_value) in &child_environment_variables {
        environment_variables.insert(
            variable_name.to_string_lossy().into_owned(),
            variable_value.to_string_lossy().into_owned(),
        );
    }
    // A SpawnSpec sets variables but cannot remove any, and the child
    // inherits this process's environment under the overlay. Take the
    // removed names out of this process's environment for the spawn
    // call alone, then put them back: the child gets none of them
    // either way.
    let saved_removed_variables: Vec<(&'static str, Option<std::ffi::OsString>)> =
        removed_variable_names
            .iter()
            .map(|variable_name| (*variable_name, std::env::var_os(variable_name)))
            .collect();
    for variable_name in &removed_variable_names {
        std::env::remove_var(variable_name);
    }
    let spawn_spec = SpawnSpec {
        environment_variable_removals: Default::default(),
        shell_kind: ShellKind::Other("koshi".to_string()),
        program: std::path::PathBuf::from(env!("CARGO_BIN_EXE_koshi")),
        arguments: vec![
            "join".to_string(),
            "--remote".to_string(),
            "desk".to_string(),
            session_id_text.to_string(),
        ],
        working_directory: Some(home_directory.to_path_buf()),
        environment_variables,
    };
    let spawn_result = backend.spawn_pane(
        pane_id,
        spawn_spec,
        PtySize {
            column_count: 80,
            row_count: 24,
        },
    );
    for (variable_name, saved_value) in saved_removed_variables {
        if let Some(saved_value) = saved_value {
            std::env::set_var(variable_name, saved_value);
        }
    }
    spawn_result.expect("the attach client starts");
    let backend_for_terminate = Arc::clone(&backend);
    SpawnedAttachClient {
        writer: Box::new(BackendWriter {
            backend: Arc::clone(&backend),
            pane_id,
        }),
        output_bytes,
        terminate: Box::new(move || {
            let _ = backend_for_terminate.kill_pane(pane_id, KillPolicy::Tree);
        }),
    }
}

#[test]
fn a_forward_run_in_a_pane_reaches_the_session_side_through_the_receiving_terminal() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let viewer_home_directory = build_short_test_directory();
    let saved_server = build_test_session_saved_server(&test_session, &granted_token);
    write_saved_server_store(viewer_home_directory.path(), vec![saved_server]);
    write_test_config(
        viewer_home_directory.path(),
        "version 1\nremote-server \"desk\" {\n    allow-remote-actions #true\n}\n",
    );
    let listen_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);

    // Start the real `koshi join --remote desk` client on a pseudo
    // terminal, the way a person attaches from the laptop.
    let mut attach_client = spawn_attach_client_on_pty(
        viewer_home_directory.path(),
        &test_session.session_id.to_string(),
    );
    start_forward_from_pane(&mut attach_client, listen_port, echo_port);
    drop(connect_to_pane_forward(&attach_client, listen_port));

    (attach_client.terminate)();
}

#[test]
fn a_forward_run_in_a_pane_names_the_terminal_whose_port_is_taken() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let viewer_home_directory = build_short_test_directory();
    let saved_server = build_test_session_saved_server(&test_session, &granted_token);
    write_saved_server_store(viewer_home_directory.path(), vec![saved_server]);
    write_test_config(
        viewer_home_directory.path(),
        "version 1\nremote-server \"desk\" {\n    allow-remote-actions #true\n}\n",
    );
    let taken_listener = TcpListener::bind("127.0.0.1:0").expect("bind the taken port");
    let taken_port = taken_listener.local_addr().expect("the taken port").port();
    let mut attach_client = spawn_attach_client_on_pty(
        viewer_home_directory.path(),
        &test_session.session_id.to_string(),
    );

    start_forward_from_pane(&mut attach_client, taken_port, 5173);

    let refusal_text =
        format!("viewerdidnotstarttheforward:localhost:{taken_port}isinuseonthatmachine");
    let refusal_deadline = Instant::now() + Duration::from_secs(20);
    while !read_screen_text(&attach_client.output_bytes).contains(&refusal_text) {
        assert!(
            Instant::now() < refusal_deadline,
            "the pane never showed the refusal; terminal tail: {}",
            format_terminal_output_tail(&attach_client.output_bytes)
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    (attach_client.terminate)();
}

#[test]
fn an_attach_and_its_forward_move_to_the_other_address_when_the_first_one_stops_answering() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let proxy = start_link_proxy(test_session.listener_address);
    let listener_address = test_session.listener_address.to_string();
    let viewer_home_directory = build_short_test_directory();
    write_saved_server_store(
        viewer_home_directory.path(),
        vec![SavedServer {
            server_addresses: ServerAddresses::try_from(vec![
                proxy.proxy_address.to_string(),
                listener_address.clone(),
            ])
            .expect("two addresses"),
            ..build_test_session_saved_server(&test_session, &granted_token)
        }],
    );
    write_test_config(
        viewer_home_directory.path(),
        "version 1\nremote-reconnect #true\nremote-server \"desk\" {\n    \
         allow-remote-actions #true\n}\n",
    );
    let listen_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    let mut attach_client = spawn_attach_client_on_pty(
        viewer_home_directory.path(),
        &test_session.session_id.to_string(),
    );
    start_forward_from_pane(&mut attach_client, listen_port, echo_port);
    let mut client_stream = connect_to_pane_forward(&attach_client, listen_port);
    assert_eq!(
        load_last_reached_address(&resolve_data_directory_under_home(
            viewer_home_directory.path()
        )),
        Some(proxy.proxy_address.to_string())
    );
    let overview_before = fetch_test_session_overview(&test_session);

    // The first network goes away: its open connections end, and every dial to
    // it is closed.
    proxy.set_blocked(true);
    proxy.cut();

    client_stream
        .set_read_timeout(Some(WAIT_DURATION))
        .expect("set the read timeout");
    client_stream
        .write_all(b"after the move")
        .expect("the forwarded connection is still open");
    let mut echoed_after_move = [0u8; 14];
    client_stream
        .read_exact(&mut echoed_after_move)
        .unwrap_or_else(|read_error| {
            panic!(
                "the forwarded connection ended: {read_error}; terminal tail: {}",
                format_terminal_output_tail(&attach_client.output_bytes)
            )
        });
    assert_eq!(&echoed_after_move, b"after the move");
    assert_eq!(
        load_last_reached_address(&resolve_data_directory_under_home(
            viewer_home_directory.path()
        )),
        Some(listener_address)
    );
    let overview_after = fetch_test_session_overview(&test_session);
    assert_eq!(
        list_client_ids(&overview_after),
        list_client_ids(&overview_before)
    );
    assert_eq!(
        list_pane_lifecycles(&overview_after),
        list_pane_lifecycles(&overview_before)
    );

    (attach_client.terminate)();
}

/// The address that the first server the store under `data_directory` holds was
/// last reached at.
fn load_last_reached_address(data_directory: &std::path::Path) -> Option<String> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(data_directory))
        .expect("the saved-server store is read")
        .saved_servers
        .remove(0)
        .last_reached_address
}

/// What the session of `test_session` answers about itself.
fn fetch_test_session_overview(test_session: &ForwardTestSession) -> SessionOverview {
    let runtime_directory =
        resolve_runtime_directory_under_home(test_session.server_home_directory.path());
    koshi_link::discovery::fetch_session_overview(
        &runtime_directory,
        None,
        test_session.session_id,
        None,
        None,
    )
    .expect("the session server describes itself")
}

/// The id of each client attached to the session.
fn list_client_ids(session_overview: &SessionOverview) -> Vec<ClientId> {
    session_overview
        .clients
        .iter()
        .map(|client_discovery| client_discovery.client_id)
        .collect()
}

/// The id and the lifecycle of each pane of the session.
fn list_pane_lifecycles(session_overview: &SessionOverview) -> Vec<(PaneId, PaneLifecycle)> {
    session_overview
        .panes
        .iter()
        .map(|pane_discovery| (pane_discovery.pane_id, pane_discovery.lifecycle))
        .collect()
}

/// Type `koshi forward -L <listen_port>:<echo_port>` into the pane
/// `attach_client` shows, once that pane's shell echoes what is typed.
fn start_forward_from_pane(
    attach_client: &mut SpawnedAttachClient,
    listen_port: u16,
    echo_port: u16,
) {
    let terminal_output_bytes = Arc::clone(&attach_client.output_bytes);
    // Readiness on every shell: type an echo of an invented marker
    // until the marker stands in the terminal output. The marker in
    // the output proves the input path (attach client to pane shell)
    // works on this shell, whatever its prompt looks like; a typing
    // that lands before the attach joined is lost, so it repeats.
    let ready_marker: &[u8] = b"KOSHI-PANE-READY-MARKER";
    let ready_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        attach_client
            .writer
            .write_all(b"echo KOSHI-PANE-READY-MARKER\r")
            .unwrap_or_else(|write_error| {
                panic!(
                    "type the readiness marker: {write_error}; terminal tail: {}",
                    format_terminal_output_tail(&terminal_output_bytes)
                )
            });
        let marker_attempt_deadline = Instant::now() + Duration::from_secs(2);
        let mut is_marker_shown = false;
        while Instant::now() < marker_attempt_deadline {
            {
                let output_bytes = terminal_output_bytes
                    .lock()
                    .expect("the terminal output lock");
                is_marker_shown = output_bytes
                    .windows(ready_marker.len())
                    .any(|window| window == ready_marker);
            }
            if is_marker_shown {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if is_marker_shown {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "the pane shell never echoed the readiness marker; terminal tail: {}",
            format_terminal_output_tail(&terminal_output_bytes)
        );
    }

    // Type the forward command into the pane, as the person in the
    // receiving terminal would, until the pane echoes it. A typing
    // that lands before the attach joined is lost; a second typing of
    // a command that already ran only refuses its taken port, and the
    // first forward stands.
    let typed_command = format!(
        "\"{}\" forward -L {listen_port}:{echo_port}\r",
        env!("CARGO_BIN_EXE_koshi")
    );
    let typed_echo_bytes: &[u8] = b"forward";
    for _typing_attempt in 0..3 {
        attach_client
            .writer
            .write_all(typed_command.as_bytes())
            .unwrap_or_else(|write_error| {
                panic!(
                    "type the forward command: {write_error}; terminal tail: {}",
                    format_terminal_output_tail(&terminal_output_bytes)
                )
            });
        let echo_deadline = Instant::now() + Duration::from_secs(5);
        let mut is_command_echoed = false;
        while Instant::now() < echo_deadline {
            {
                let output_bytes = terminal_output_bytes
                    .lock()
                    .expect("the terminal output lock");
                is_command_echoed = output_bytes
                    .windows(typed_echo_bytes.len())
                    .any(|window| window == typed_echo_bytes);
            }
            if is_command_echoed {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if is_command_echoed {
            break;
        }
    }
}

/// Connect to the forward that `attach_client` carries on `listen_port`, and
/// hand back the connection after 21 bytes came back through it from the echo
/// server.
fn connect_to_pane_forward(attach_client: &SpawnedAttachClient, listen_port: u16) -> TcpStream {
    // The viewer port answers once the receiving terminal carries the
    // forward: connect and echo through it, retrying until it stands.
    let echo_deadline = Instant::now() + Duration::from_secs(20);
    let mut echoed_bytes = [0u8; 21];
    loop {
        let connect_result = TcpStream::connect(("127.0.0.1", listen_port));
        if let Ok(mut client_stream) = connect_result {
            client_stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .expect("set the read timeout");
            if client_stream.write_all(b"from the pane forward").is_ok()
                && client_stream.read_exact(&mut echoed_bytes).is_ok()
            {
                assert_eq!(&echoed_bytes, b"from the pane forward");
                return client_stream;
            }
        }
        assert!(
            Instant::now() < echo_deadline,
            "the pane-started forward never carried a connection; terminal tail: {}",
            format_terminal_output_tail(&attach_client.output_bytes)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The address this machine reaches the network by, read from a UDP
/// socket that sends nothing. The pane listener binds it on systems
/// where `127.0.0.2` is not routed to loopback, so the viewer's
/// loopback listener never collides with it.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn find_pane_listener_address() -> std::net::IpAddr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")
        .expect("bind a UDP socket to read this machine's address");
    socket
        .connect("8.8.8.8:80")
        .expect("name a network address to read this machine's address");
    socket.local_addr().expect("the UDP address").ip()
}

/// The shell command that starts a pane listener on
/// `listen_address:port`: it prints its ready marker, answers each
/// connection with `pane-listener-ready`, and exits after five
/// seconds with none, then three seconds after the last one.
#[cfg(unix)]
fn build_pane_listener_command(
    listen_address: std::net::IpAddr,
    port: u16,
    listener_ready_file_path: &std::path::Path,
) -> String {
    let listener_ready_file_text = listener_ready_file_path.display();
    format!(
        "python3 -c 'import socket; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind((\"{listen_address}\",{port})); s.listen(5); open(\"{listener_ready_file_text}\",\"w\").close(); s.settimeout(5); print(\"PANE\"+\"-LISTENER-READY\", flush=True);\nwhile True:\n try:\n  c,_=s.accept(); s.settimeout(3)\n except socket.timeout:\n  break\n try:\n  c.sendall(b\"pane-listener-ready\")\n except OSError:\n  pass\n c.close()' &\r"
    )
}

/// Base64 of the UTF-16LE bytes of `script`, the form
/// `powershell -EncodedCommand` takes. Example: `AB` gives
/// `QQBCAA==`.
#[cfg(any(windows, test))]
fn encode_utf16le_command_base64(script: &str) -> String {
    let script_bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|code_unit| code_unit.to_le_bytes())
        .collect();
    const BASE64_ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded_text = String::with_capacity(script_bytes.len().div_ceil(3) * 4);
    for chunk in script_bytes.chunks(3) {
        let first_byte = chunk[0] as u32;
        let second_byte = *chunk.get(1).unwrap_or(&0) as u32;
        let third_byte = *chunk.get(2).unwrap_or(&0) as u32;
        let combined_word = (first_byte << 16) | (second_byte << 8) | third_byte;
        encoded_text.push(BASE64_ALPHABET[(combined_word >> 18) as usize & 63] as char);
        encoded_text.push(BASE64_ALPHABET[(combined_word >> 12) as usize & 63] as char);
        encoded_text.push(if chunk.len() > 1 {
            BASE64_ALPHABET[(combined_word >> 6) as usize & 63] as char
        } else {
            '='
        });
        encoded_text.push(if chunk.len() > 2 {
            BASE64_ALPHABET[combined_word as usize & 63] as char
        } else {
            '='
        });
    }
    encoded_text
}

/// One line that starts PowerShell with the pane listener script
/// encoded, so no PowerShell text reaches the pane's `cmd.exe`. The
/// script answers each connection until three seconds pass with
/// none. Windows only.
#[cfg(windows)]
fn build_pane_listener_command(
    listen_address: std::net::IpAddr,
    port: u16,
    listener_ready_file_path: &std::path::Path,
) -> String {
    let listener_ready_file_text = listener_ready_file_path.display();
    let listener_script = format!(
        "$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Parse(\"{listen_address}\"), {port}); $listener.Start(); [IO.File]::WriteAllText(\"{listener_ready_file_text}\", \"\"); [Console]::Out.WriteLine(\"PANE-LISTENER\" + \"-READY\"); [Console]::Out.Flush(); $bytes = [System.Text.Encoding]::ASCII.GetBytes(\"pane-listener-ready\"); while ($true) {{ $pending = $listener.AcceptTcpClientAsync(); if (-not $pending.Wait(3000)) {{ break }}; $client = $pending.Result; $stream = $client.GetStream(); $stream.Write($bytes, 0, $bytes.Length); $stream.Flush(); $client.Close() }}; $listener.Stop()"
    );
    format!(
        "powershell -NoProfile -EncodedCommand {}\r",
        encode_utf16le_command_base64(&listener_script)
    )
}

/// The UTF-16LE command encoding names its known vectors.
#[test]
fn the_utf16le_command_encoding_names_its_known_vectors() {
    assert_eq!(encode_utf16le_command_base64("AB"), "QQBCAA==");
    assert_eq!(encode_utf16le_command_base64("A"), "QQA=");
    assert_eq!(encode_utf16le_command_base64(""), "");
}

/// The one line that creates `shell_ready_file_path` in the pane
/// shell on Unix.
#[cfg(unix)]
fn build_shell_ready_command(shell_ready_file_path: &std::path::Path) -> String {
    format!(": > '{}'\r", shell_ready_file_path.display())
}

/// The one line that creates `shell_ready_file_path` in the pane
/// shell on Windows, where the shell is `cmd.exe`.
#[cfg(windows)]
fn build_shell_ready_command(shell_ready_file_path: &std::path::Path) -> String {
    format!("type nul > \"{}\"\r", shell_ready_file_path.display())
}

/// Poll until `ready_file_path` exists or `deadline` passes.
fn wait_for_ready_file(ready_file_path: &std::path::Path, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if ready_file_path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    ready_file_path.exists()
}

/// What one automatic-forward scenario observed.
struct PaneListenerScenarioOutcome {
    /// How long after the listener created its ready file a
    /// connection to the viewer port first succeeded, when it did.
    first_connect_elapsed_after_ready: Option<Duration>,
    /// How long after the listener created its ready file the
    /// listener's ready bytes first arrived through the viewer port,
    /// when they did.
    first_read_elapsed_after_ready: Option<Duration>,
    /// Whether the viewer port refused connections once the listener
    /// program exited.
    is_viewer_port_closed_after_exit: bool,
    /// Whether the viewer port refused every connection of the whole
    /// observation window.
    has_viewer_port_refused_throughout: bool,
    /// The connect ends of the viewer-side records on the listener's
    /// port, as the router listed them when the viewer port first took a
    /// connection. Empty when it never took one.
    forwarded_connect_ends: Vec<ForwardConnectEnd>,
    /// The attach terminal's last output, for failure messages.
    terminal_output_tail: String,
    /// The address the pane listener listened on.
    listen_address: std::net::IpAddr,
    /// The port the pane listener listened on.
    listen_port: u16,
}

/// Run a pane listener under a real remote attach whose viewer config
/// holds `allow-remote-actions #true` and, when
/// `should_auto_forward_ports`, `auto-forward-ports #true`.
fn run_pane_listener_scenario(should_auto_forward_ports: bool) -> PaneListenerScenarioOutcome {
    use std::io::Write;

    use common::{write_saved_server_store, write_test_config};

    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let viewer_home_directory = build_short_test_directory();
    let saved_server = build_test_session_saved_server(&test_session, &granted_token);
    write_saved_server_store(viewer_home_directory.path(), vec![saved_server]);
    let auto_forward_key_line = if should_auto_forward_ports {
        "    auto-forward-ports #true\n"
    } else {
        ""
    };
    write_test_config(
        viewer_home_directory.path(),
        &format!(
            "version 1\nremote-server \"desk\" {{\n    allow-remote-actions #true\n{auto_forward_key_line}}}\n"
        ),
    );
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let listen_address = std::net::IpAddr::from([127, 0, 0, 2]);
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let listen_address = find_pane_listener_address();
    let listen_port = find_unassigned_port(&[listen_address, Ipv4Addr::LOCALHOST.into()]);

    let mut attach_client = spawn_attach_client_on_pty(
        viewer_home_directory.path(),
        &test_session.session_id.to_string(),
    );
    let terminal_output_bytes = Arc::clone(&attach_client.output_bytes);
    let ready_directory = build_short_test_directory();
    let shell_ready_file_path = ready_directory.path().join("shell-ready");
    let listener_ready_file_path = ready_directory.path().join("listener-ready");
    // The pane shell answers typed input once it creates the shell
    // ready file; a typing before the attach joined is lost, so the
    // shell ready command repeats until the file exists. Readiness
    // goes through files, never terminal bytes.
    let shell_ready_command = build_shell_ready_command(&shell_ready_file_path);
    let ready_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        attach_client
            .writer
            .write_all(shell_ready_command.as_bytes())
            .expect("type the shell ready command");
        if wait_for_ready_file(
            &shell_ready_file_path,
            Instant::now() + Duration::from_secs(2),
        ) {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "the pane shell never created its ready file; terminal tail: {}",
            format_terminal_output_tail(&terminal_output_bytes)
        );
    }
    // Type the listener command once. It creates the listener ready
    // file after it listens; the test polls for that file.
    let listener_command =
        build_pane_listener_command(listen_address, listen_port, &listener_ready_file_path);
    attach_client
        .writer
        .write_all(listener_command.as_bytes())
        .expect("type the listener command");
    let listener_deadline = Instant::now() + Duration::from_secs(20);
    let listener_ready_at = loop {
        if listener_ready_file_path.exists() {
            break Instant::now();
        }
        assert!(
            Instant::now() < listener_deadline,
            "the pane listener never created its ready file; terminal tail: {}",
            format_terminal_output_tail(&terminal_output_bytes)
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    let mut first_connect_elapsed_after_ready: Option<Duration> = None;
    let mut first_read_elapsed_after_ready: Option<Duration> = None;
    let mut has_viewer_port_refused_throughout = true;
    let mut forwarded_connect_ends: Vec<ForwardConnectEnd> = Vec::new();
    let observation_deadline = if should_auto_forward_ports {
        listener_ready_at + Duration::from_secs(10)
    } else {
        Instant::now() + Duration::from_secs(3)
    };
    let ready_bytes: &[u8] = b"pane-listener-ready";
    while Instant::now() < observation_deadline {
        // Windows asks a port that nothing listens on again every 500 ms for
        // 2 seconds. An attempt that ends after 100 ms finds a new listener
        // within 125 ms.
        if let Ok(mut client_stream) = TcpStream::connect_timeout(
            &std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, listen_port)),
            Duration::from_millis(100),
        ) {
            has_viewer_port_refused_throughout = false;
            let is_first_connect = first_connect_elapsed_after_ready.is_none();
            if is_first_connect {
                first_connect_elapsed_after_ready =
                    Some(Instant::now().duration_since(listener_ready_at));
            }
            client_stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .expect("set the read timeout");
            let mut read_bytes = vec![0u8; ready_bytes.len()];
            let has_read_ready_bytes =
                client_stream.read_exact(&mut read_bytes).is_ok() && read_bytes == ready_bytes;
            if has_read_ready_bytes {
                first_read_elapsed_after_ready =
                    Some(Instant::now().duration_since(listener_ready_at));
            }
            // The forward list is read after the read attempt, while the
            // connection stays open.
            if is_first_connect {
                forwarded_connect_ends =
                    list_viewer_record_connect_ends(&test_session, &granted_token, listen_port);
            }
            if has_read_ready_bytes {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut is_viewer_port_closed_after_exit = false;
    if should_auto_forward_ports {
        // The listener exits after three seconds with no connection,
        // so attempts stand seconds apart: each attempt the forward
        // still carries dials it and holds it one idle window longer.
        // The viewer port closes once a scan finds no pane listening
        // on it.
        let close_deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < close_deadline {
            if TcpStream::connect(("127.0.0.1", listen_port)).is_err() {
                is_viewer_port_closed_after_exit = true;
                break;
            }
            std::thread::sleep(Duration::from_secs(4));
        }
    }
    let terminal_output_tail = format_terminal_output_tail(&terminal_output_bytes);
    (attach_client.terminate)();
    PaneListenerScenarioOutcome {
        first_connect_elapsed_after_ready,
        first_read_elapsed_after_ready,
        is_viewer_port_closed_after_exit,
        has_viewer_port_refused_throughout,
        forwarded_connect_ends,
        terminal_output_tail,
        listen_address,
        listen_port,
    }
}

/// The connect ends of the viewer-side records that listen on
/// `listen_port` with no bind address, as the router lists them to
/// `granted_token`'s grant.
fn list_viewer_record_connect_ends(
    test_session: &ForwardTestSession,
    granted_token: &ConnectionToken,
    listen_port: u16,
) -> Vec<ForwardConnectEnd> {
    let listing_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(granted_token),
    )
    .expect("the listing connection dials");
    listing_connection
        .list_forwards()
        .expect("list the forwards")
        .into_iter()
        .filter(|forward_row| {
            forward_row.direction == ForwardDirection::ViewerListen
                && forward_row.bound_listen_end
                    == (ForwardListenEnd::Tcp {
                        bind_address: None,
                        port: listen_port,
                    })
        })
        .map(|forward_row| forward_row.connect_end)
        .collect()
}

#[test]
fn a_pane_program_listening_port_is_forwarded_to_the_viewer_by_itself() {
    let outcome = run_pane_listener_scenario(true);
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let Some(first_read_elapsed) = outcome.first_read_elapsed_after_ready else {
            panic!(
                "the listener's bytes arrived through the viewer port; terminal tail: {}",
                outcome.terminal_output_tail
            );
        };
        assert!(
            first_read_elapsed < Duration::from_secs(2),
            "the listener's bytes arrived {first_read_elapsed:?} after the program listened, the first connection {:?}; terminal tail: {}",
            outcome.first_connect_elapsed_after_ready,
            outcome.terminal_output_tail
        );
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let Some(first_connect_elapsed) = outcome.first_connect_elapsed_after_ready else {
            panic!(
                "a connection to the viewer port succeeded through the automatic forward; terminal tail: {}",
                outcome.terminal_output_tail
            );
        };
        assert!(
            first_connect_elapsed < Duration::from_secs(2),
            "the viewer port listened {first_connect_elapsed:?} after the program listened; terminal tail: {}",
            outcome.terminal_output_tail
        );
        // The listener binds this machine's network address. A host that
        // carries no bytes to its own network address delivers none here;
        // a host that carries them delivers them within 2 seconds.
        if let Some(first_read_elapsed) = outcome.first_read_elapsed_after_ready {
            assert!(
                first_read_elapsed < Duration::from_secs(2),
                "the listener's bytes arrived {first_read_elapsed:?} after the program listened; terminal tail: {}",
                outcome.terminal_output_tail
            );
        }
    }
    assert_eq!(
        outcome.forwarded_connect_ends,
        vec![ForwardConnectEnd::Tcp {
            host: outcome.listen_address.to_string(),
            port: outcome.listen_port,
        }],
        "the automatic forward dials the address the program listens on"
    );
    assert!(
        outcome.is_viewer_port_closed_after_exit,
        "the viewer port stayed open after the program stopped listening"
    );
}

#[test]
fn a_pane_program_listening_port_is_not_forwarded_when_auto_forward_ports_is_off() {
    let outcome = run_pane_listener_scenario(false);
    assert_eq!(outcome.first_connect_elapsed_after_ready, None);
    assert_eq!(
        outcome.forwarded_connect_ends,
        Vec::<ForwardConnectEnd>::new()
    );
    assert!(
        outcome.has_viewer_port_refused_throughout,
        "the viewer port listened while auto-forward-ports was off"
    );
}

/// Poll the router until it holds exactly `expected_count` admitted remote
/// connections.
fn wait_for_remote_connection_count(router_connection: &mut Connection, expected_count: u32) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while remote_connection_count(router_connection) != expected_count {
        assert!(
            Instant::now() < deadline,
            "the router never held {expected_count} remote connections"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn a_carrier_whose_router_engine_ended_dials_fresh_and_registers_its_forward_again() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let carrier_proxy = start_link_proxy(test_session.listener_address);
    let carrier = build_test_carrier(&test_session, carrier_proxy.proxy_address.to_string());
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let ForwardListenEnd::Tcp {
        port: bound_port, ..
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    wait_for_remote_connection_count(&mut test_session.router_connection, 1);

    carrier_proxy.set_blocked(true);
    carrier_proxy.cut();
    wait_for_remote_connection_count(&mut test_session.router_connection, 0);

    let crowding_proxy = start_link_proxy(test_session.listener_address);
    let mut crowding_connections = Vec::new();
    for _crowding_index in 0..8 {
        crowding_connections.push(
            dial_forward_connection(
                &[crowding_proxy.proxy_address.to_string()],
                &test_session.certificate_fingerprint,
                grant_credential(&granted_token),
            )
            .expect("a crowding connection dials"),
        );
    }
    wait_for_remote_connection_count(&mut test_session.router_connection, 8);
    crowding_proxy.cut();
    wait_for_remote_connection_count(&mut test_session.router_connection, 0);

    carrier_proxy.set_blocked(false);
    carrier
        .note_link_restored(grant_credential(&granted_token))
        .expect("the carrier restores with a fresh dial");
    let forward_rows = carrier
        .list_forwards(grant_credential(&granted_token))
        .expect("list the forwards");
    let row_summaries: Vec<(u64, ForwardRecordState, bool)> = forward_rows
        .iter()
        .map(|row| (row.forward_id, row.state, row.is_carried_by_this_connection))
        .collect();
    assert_eq!(
        row_summaries,
        vec![(
            registered_forward.forward_id,
            ForwardRecordState::Active,
            true
        )]
    );

    let mut client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the viewer listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream
        .write_all(b"after the fresh dial")
        .expect("write");
    let mut echoed_bytes = [0u8; 20];
    client_stream.read_exact(&mut echoed_bytes).expect("read");
    assert_eq!(&echoed_bytes, b"after the fresh dial");
    drop(crowding_connections);
}

#[test]
fn a_record_the_router_ends_stops_the_carriers_local_listener() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let carrier = build_test_carrier(&test_session, test_session.listener_address.to_string());
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(find_unassigned_loopback_address().port()),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let ForwardListenEnd::Tcp {
        port: bound_port, ..
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    let closing_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the closing connection dials");
    assert_eq!(
        closing_connection
            .close_forward(Some(registered_forward.forward_id))
            .expect("close the forward"),
        vec![registered_forward.forward_id]
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect(("127.0.0.1", bound_port)).is_ok() {
        assert!(
            Instant::now() < deadline,
            "the viewer listener still accepts after its record ended"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(carrier
        .list_forwards(grant_credential(&granted_token))
        .expect("list the forwards")
        .is_empty());
}

#[test]
fn a_listing_that_misses_a_router_ended_forward_returns_after_its_reporter() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let carrier = Arc::new(build_test_carrier(
        &test_session,
        test_session.listener_address.to_string(),
    ));
    let (entered_sender, entered_receiver) = mpsc::channel::<ForwardListenEnd>();
    let (release_sender, release_receiver) = mpsc::channel::<()>();
    let release_receiver = Mutex::new(release_receiver);
    carrier.set_record_ended_reporter(Arc::new(move |_direction, listen_end| {
        let _ = entered_sender.send(listen_end);
        let _ = release_receiver
            .lock()
            .expect("the release lock")
            .recv_timeout(Duration::from_secs(30));
    }));
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let closing_connection = dial_forward_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        grant_credential(&granted_token),
    )
    .expect("the closing connection dials");
    closing_connection
        .close_forward(Some(registered_forward.forward_id))
        .expect("close the forward");
    assert_eq!(
        entered_receiver.recv_timeout(Duration::from_secs(15)),
        Ok(registered_forward.bound_listen_end.clone()),
        "the reporter runs for the ended forward"
    );

    let (listing_sender, listing_receiver) = mpsc::channel::<Vec<ForwardListenEnd>>();
    let listing_carrier = Arc::clone(&carrier);
    std::thread::spawn(move || {
        let _ = listing_sender.send(listing_carrier.list_viewer_listen_ends());
    });
    assert_eq!(
        listing_receiver.recv_timeout(Duration::from_millis(500)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the listing waits while the reporter runs"
    );
    release_sender.send(()).expect("release the reporter");
    assert_eq!(
        listing_receiver.recv_timeout(Duration::from_secs(15)),
        Ok(Vec::new()),
        "the listing returns once the reporter returned, without the ended forward"
    );
}

/// Start an echo server that counts the bytes it received.
fn start_counting_echo_server() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo server");
    let echo_port = listener.local_addr().expect("the echo address").port();
    let received_byte_count = Arc::new(AtomicUsize::new(0));
    let received_for_thread = Arc::clone(&received_byte_count);
    std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            let Ok(mut echo_stream) = accepted_stream else {
                continue;
            };
            let received_for_connection = Arc::clone(&received_for_thread);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    match echo_stream.read(&mut buffer) {
                        Ok(0) => return,
                        Ok(read_byte_count) => {
                            received_for_connection.fetch_add(read_byte_count, Ordering::SeqCst);
                            if echo_stream.write_all(&buffer[..read_byte_count]).is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }
            });
        }
    });
    (echo_port, received_byte_count)
}

/// Start a forward test session whose router runs a copied binary, so a
/// restart request execs the copy and replaces the router image for real.
fn start_forward_test_session_from_copied_binary() -> (ForwardTestSession, std::path::PathBuf) {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let binary_path = copy_koshi_binary(server_home_directory.path());
    let mut last_router_result = None;
    for _attempt_index in 0..8 {
        let remote_listen_address = find_unassigned_loopback_address();
        write_test_config(
            server_home_directory.path(),
            &format!(
                "version 2\n\
                 remote-listen \"{remote_listen_address}\"\n"
            ),
        );
        let router = start_router_from_binary(
            &binary_path,
            server_home_directory.path(),
            &runtime_directory,
        );
        let mut router_connection = connect_to_router(&runtime_directory);
        match send_router_request(
            &mut router_connection,
            RouterRequestKind::OpenConfiguredRemotePort {
                is_default_port_approved: false,
            },
        ) {
            RouterResult::RemotePortOpen {
                remote_port:
                    RemotePort {
                        remote_listen_address,
                        certificate_fingerprint,
                    },
                ..
            } => {
                let created_session = create_session(&mut router_connection);
                let session_id = created_session.session_id;
                return (
                    ForwardTestSession {
                        server_home_directory,
                        _router: router,
                        router_connection,
                        _session_processes: RunningSessions {
                            runtime_directory,
                            session_addresses: vec![created_session],
                        },
                        listener_address: remote_listen_address,
                        certificate_fingerprint,
                        session_id,
                    },
                    binary_path,
                );
            }
            router_result => last_router_result = Some(router_result),
        }
    }
    panic!(
        "remote access was not switched on in 8 tries; the last answer was {last_router_result:?}"
    );
}

#[test]
fn a_stream_through_a_local_forward_survives_a_router_restart() {
    let (mut test_session, _binary_path) = start_forward_test_session_from_copied_binary();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let (echo_port, server_received_byte_count) = start_counting_echo_server();
    let carrier = build_test_carrier(&test_session, test_session.listener_address.to_string());
    let registered_forward = carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(0),
            &tcp_connect_end(echo_port),
        )
        .expect("the viewer listener starts");
    let ForwardListenEnd::Tcp {
        port: bound_port, ..
    } = registered_forward.bound_listen_end
    else {
        panic!("a loopback listen end fills its port");
    };
    let forward_rows_before = carrier
        .list_forwards(grant_credential(&granted_token))
        .expect("list before the restart");
    let forward_ids_before: Vec<u64> = forward_rows_before
        .iter()
        .map(|row| row.forward_id)
        .collect();
    assert_eq!(forward_ids_before, vec![registered_forward.forward_id]);

    let transfer_byte_count: usize = 64 * 1024 * 1024;
    let pattern_bytes: Vec<u8> = (0..transfer_byte_count)
        .map(|index| ((index as u32).wrapping_mul(31).wrapping_add(7) % 251) as u8)
        .collect();
    let query_bytes: &[u8] = b"after-the-restart-query";
    let client_stream =
        TcpStream::connect(("127.0.0.1", bound_port)).expect("connect to the viewer listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(180)))
        .expect("set the read timeout");
    let reader_stream = client_stream
        .try_clone()
        .expect("clone the client stream for the reader");
    let reader_thread = std::thread::spawn(move || {
        let mut stream = reader_stream;
        let mut hasher = Sha256::new();
        let mut remaining_byte_count = transfer_byte_count;
        let mut buffer = [0u8; 64 * 1024];
        while remaining_byte_count > 0 {
            let read_limit = remaining_byte_count.min(buffer.len());
            let read_byte_count = stream
                .read(&mut buffer[..read_limit])
                .expect("read the transfer echo");
            assert_ne!(read_byte_count, 0, "the echo ended before the transfer");
            hasher.update(&buffer[..read_byte_count]);
            remaining_byte_count -= read_byte_count;
        }
        let mut reply_bytes = vec![0u8; query_bytes.len()];
        stream.read_exact(&mut reply_bytes).expect("read the reply");
        let digest_hex: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (digest_hex, reply_bytes)
    });
    let (release_sender, release_receiver) = mpsc::channel::<()>();
    let pattern_for_writer = pattern_bytes.clone();
    let writer_thread = std::thread::spawn(move || {
        let mut stream = client_stream;
        stream
            .write_all(&pattern_for_writer)
            .expect("write the transfer");
        release_receiver.recv().expect("the release");
        stream
            .write_all(query_bytes)
            .expect("write the query after the restart");
        stream.shutdown(Shutdown::Write).expect("end the stream");
    });

    let transfer_deadline = Instant::now() + Duration::from_secs(60);
    while server_received_byte_count.load(Ordering::SeqCst) < 1024 * 1024 {
        assert!(
            Instant::now() < transfer_deadline,
            "the transfer never started flowing"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let runtime_directory =
        resolve_runtime_directory_under_home(test_session.server_home_directory.path());
    let endpoint_before_restart =
        EndpointFile::load_from_path(&resolve_router_endpoint_path(&runtime_directory))
            .expect("the router advertises its socket");
    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::Restart
        ),
        RouterResult::Restarting
    );

    let endpoint_deadline = Instant::now() + WAIT_DURATION;
    let restarted_endpoint = loop {
        match EndpointFile::load_from_path(&resolve_router_endpoint_path(&runtime_directory)) {
            Ok(advertised_endpoint)
                if advertised_endpoint.connection_token.expose_secret()
                    != endpoint_before_restart.connection_token.expose_secret() =>
            {
                break advertised_endpoint;
            }
            _ => {
                assert!(
                    Instant::now() < endpoint_deadline,
                    "the restarted router never advertised itself"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    #[cfg(windows)]
    let _restarted_router_process = {
        assert_ne!(
            restarted_endpoint.process_id, endpoint_before_restart.process_id,
            "the restart handed over to a new process"
        );
        common::RunningProcess {
            process_id: restarted_endpoint.process_id,
        }
    };
    #[cfg(unix)]
    assert_eq!(
        restarted_endpoint.process_id, endpoint_before_restart.process_id,
        "the restart replaced the image in place"
    );
    drop(connect_to_router(&runtime_directory));

    let restore_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match carrier.note_link_restored(grant_credential(&granted_token)) {
            Ok(()) => break,
            Err(_) => {
                assert!(
                    Instant::now() < restore_deadline,
                    "the carrier never returned after the restart"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let forward_rows_after = loop {
        let rows = carrier
            .list_forwards(grant_credential(&granted_token))
            .expect("list after the restart");
        let is_active = rows
            .iter()
            .all(|row| row.state == ForwardRecordState::Active);
        if is_active {
            break rows;
        }
        assert!(
            Instant::now() < restore_deadline,
            "the forward never went active after the restart"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let forward_ids_after: Vec<u64> = forward_rows_after
        .iter()
        .map(|row| row.forward_id)
        .collect();
    assert_eq!(forward_ids_after, forward_ids_before);

    release_sender.send(()).expect("release the writer");
    let (digest_hex, reply_bytes) = reader_thread.join().expect("the reader ends");
    writer_thread.join().expect("the writer ends");
    let expected_digest_hex: String = Sha256::digest(&pattern_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(digest_hex, expected_digest_hex);
    assert_eq!(reply_bytes, query_bytes);
}

#[test]
fn a_viewer_port_another_carrier_holds_is_refused_until_that_carrier_lets_go() {
    let mut test_session = start_forward_test_session();
    let granted_token = grant_whole_machine_token(&mut test_session.router_connection);
    let echo_port = start_echo_server();
    let viewer_port = find_unassigned_loopback_address().port();
    let holding_carrier =
        build_test_carrier(&test_session, test_session.listener_address.to_string());
    let waiting_carrier =
        build_test_carrier(&test_session, test_session.listener_address.to_string());
    holding_carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(viewer_port),
            &tcp_connect_end(echo_port),
        )
        .expect("the first carrier starts");

    let locked_result = waiting_carrier.start_forward(
        grant_credential(&granted_token),
        ForwardDirection::ViewerListen,
        &loopback_listen_end(viewer_port),
        &tcp_connect_end(echo_port),
    );
    assert!(
        matches!(
            locked_result,
            Err(koshi_link::forward_client::carrier::CarrierForwardError::Start(
                StartForwardError::ListenPortLocked { port }
            )) if port == viewer_port
        ),
        "expected the port lock refusal for {viewer_port}, got {locked_result:?}"
    );

    holding_carrier.stop_viewer_forward(&loopback_listen_end(viewer_port));
    waiting_carrier
        .start_forward(
            grant_credential(&granted_token),
            ForwardDirection::ViewerListen,
            &loopback_listen_end(viewer_port),
            &tcp_connect_end(echo_port),
        )
        .expect("the second carrier starts on the released port");
    let mut client_stream =
        TcpStream::connect(("127.0.0.1", viewer_port)).expect("connect to the second listener");
    client_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    client_stream
        .write_all(b"after the release")
        .expect("write");
    let mut echoed_bytes = [0u8; 17];
    client_stream.read_exact(&mut echoed_bytes).expect("read");
    assert_eq!(&echoed_bytes, b"after the release");
}
