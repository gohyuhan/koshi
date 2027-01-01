//! Tests of the forward listen binds: dual-family port allocation,
//! taken ports, and Unix socket modes.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use koshi_test_support::tcp_port::{
    bind_released_address, find_unassigned_loopback_address, find_unassigned_port,
};

use super::*;

use crate::forward_stream::tests::{
    build_tcp_pair, claim_and_attach_link, connect_test_end_keeping_stream, count_streams,
    wait_until,
};
use crate::forward_stream::{
    ForwardConnectEnd, ForwardControlAnswer, ForwardControlAskRequest, ForwardDirection,
    ForwardListenEnd, ForwardRegisterRefusal, ForwardStreamEngine, ForwardStreamRole,
};

/// The port the first listener of a bound TCP listener set listens on.
fn bound_tcp_port(bound_listener: &BoundForwardListener) -> Option<u16> {
    let BoundForwardListener::Tcp { listeners, .. } = bound_listener else {
        return None;
    };
    let first_listener = listeners.first()?;
    first_listener
        .local_addr()
        .ok()
        .map(|socket_address| socket_address.port())
}

#[test]
fn a_loopback_port_zero_binds_both_families_to_one_port() {
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: None,
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the loopback listener");
    let BoundForwardListener::Tcp { listeners, .. } = &bound_listener else {
        panic!("a tcp listen end binds tcp listeners");
    };
    let expected_family_count = if is_ipv6_loopback_available() { 2 } else { 1 };
    assert_eq!(listeners.len(), expected_family_count);
    let bound_ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().expect("the bound address").port())
        .collect();
    assert_ne!(bound_ports[0], 0);
    assert!(bound_ports
        .iter()
        .all(|bound_port| *bound_port == bound_ports[0]));
    assert_eq!(
        fill_bound_listen_port(&listen_end, &bound_listener),
        ForwardListenEnd::Tcp {
            bind_address: None,
            port: bound_ports[0],
        }
    );
}

#[test]
fn a_taken_tcp_port_refuses_with_the_port() {
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.1".to_string()),
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the first listener");
    let taken_port = bound_tcp_port(&bound_listener).expect("the bound port");
    let taken_listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.1".to_string()),
        port: taken_port,
    };
    assert_eq!(
        bind_forward_listen_end(&taken_listen_end).unwrap_err(),
        ForwardRegisterRefusal::ListenPortTaken { port: taken_port }
    );
}

#[test]
fn a_star_bind_binds_wildcard_addresses() {
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("*".to_string()),
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the wildcard");
    let BoundForwardListener::Tcp { listeners, .. } = &bound_listener else {
        panic!("a tcp listen end binds tcp listeners");
    };
    let expected_family_count = if is_ipv6_loopback_available() { 2 } else { 1 };
    assert_eq!(listeners.len(), expected_family_count);
    let bound_ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().expect("the bound address").port())
        .collect();
    assert_ne!(bound_ports[0], 0);
    assert!(bound_ports
        .iter()
        .all(|bound_port| *bound_port == bound_ports[0]));
}

#[cfg(unix)]
#[test]
fn a_unix_listen_socket_is_created_0600_with_0700_parents() {
    use std::os::unix::fs::PermissionsExt;
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let socket_path = socket_directory.path().join("nested").join("app.sock");
    let socket_path_names: Vec<String> = socket_path
        .strip_prefix("/")
        .expect("an absolute path")
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let listen_end = ForwardListenEnd::UnixSocket {
        socket_path_names: socket_path_names.clone(),
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the unix listener");
    let socket_path = validate_unix_socket_path(&socket_path_names).expect("the socket path");
    let socket_mode = std::fs::metadata(&socket_path)
        .expect("the socket metadata")
        .permissions()
        .mode();
    assert_eq!(socket_mode & 0o777, 0o600);
    let parent_mode = std::fs::metadata(socket_path.parent().expect("the parent"))
        .expect("the parent metadata")
        .permissions()
        .mode();
    assert_eq!(parent_mode & 0o777, 0o700);
    drop(bound_listener);
}

#[cfg(unix)]
#[test]
fn a_taken_unix_listen_path_refuses() {
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let socket_path = socket_directory.path().join("taken.sock");
    std::fs::write(&socket_path, b"taken").expect("create the taken path");
    let socket_path_names: Vec<String> = socket_path
        .strip_prefix("/")
        .expect("an absolute path")
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let listen_end = ForwardListenEnd::UnixSocket {
        socket_path_names: socket_path_names.clone(),
    };
    assert_eq!(
        bind_forward_listen_end(&listen_end).unwrap_err(),
        ForwardRegisterRefusal::ListenPathTaken { socket_path_names }
    );
    // The taken path still holds what was written: it was never unlinked.
    assert_eq!(
        std::fs::read(&socket_path).expect("read the taken path"),
        b"taken"
    );
}

#[cfg(unix)]
#[test]
fn dropping_a_unix_listener_removes_its_socket_file() {
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let socket_path = socket_directory.path().join("gone.sock");
    let socket_path_names: Vec<String> = socket_path
        .strip_prefix("/")
        .expect("an absolute path")
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let listen_end = ForwardListenEnd::UnixSocket { socket_path_names };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the unix listener");
    assert!(socket_path.exists(), "the socket file stands while bound");
    drop(bound_listener);
    assert!(
        !socket_path.exists(),
        "the socket file is gone after the drop"
    );
    // The same path binds again at once.
    let rebound_listener = bind_forward_listen_end(&listen_end).expect("rebind the same path");
    drop(rebound_listener);
}

#[test]
fn a_bind_error_naming_an_unavailable_family_skips_that_family() {
    #[cfg(target_os = "linux")]
    let unavailable_codes = [99, 97, 93];
    #[cfg(target_os = "macos")]
    let unavailable_codes = [49, 47, 46];
    #[cfg(windows)]
    let unavailable_codes = [10049, 10047, 10041];
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let unavailable_codes: [i32; 0] = [];
    for raw_os_error in unavailable_codes {
        let bind_error = std::io::Error::from_raw_os_error(raw_os_error);
        assert!(
            is_address_family_unavailable(&bind_error),
            "error {raw_os_error} must read as a family the system does not have"
        );
    }
    let in_use_error = std::io::Error::from_raw_os_error(98);
    assert!(!is_address_family_unavailable(&in_use_error));
}

/// A viewer engine and a router engine on one live link, both holding
/// the viewer-listen forward 1. The router keeps every stream the viewer
/// opens. The link streams come back so the link stands.
fn build_engines_holding_forward_one() -> (
    ForwardStreamEngine,
    ForwardStreamEngine,
    TcpStream,
    TcpStream,
) {
    let viewer_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    let router_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_test_end_keeping_stream)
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
    claim_and_attach_link(&viewer_engine, &viewer_link_stream);
    claim_and_attach_link(&router_engine, &router_link_stream);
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
    assert_eq!(
        viewer_engine.wait_for_control_answer(registration_id),
        Some(ForwardControlAnswer::Registered {
            forward_id: 1,
            bound_listen_end: test_listen_end,
        })
    );
    (
        viewer_engine,
        router_engine,
        viewer_link_stream,
        router_link_stream,
    )
}

/// Bind one loopback listener on port 0 and hand back its only accept
/// source and its address.
fn bind_loopback_accept_source() -> (AcceptSource, std::net::SocketAddr) {
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.1".to_string()),
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the test listener");
    let bound_port = bound_tcp_port(&bound_listener).expect("the bound port");
    let mut accept_sources = bound_listener.into_accept_sources();
    assert_eq!(accept_sources.len(), 1);
    (
        accept_sources.remove(0),
        std::net::SocketAddr::from(([127, 0, 0, 1], bound_port)),
    )
}

/// Run one accept loop on its own thread. The receiver gets `()` when
/// the loop returns.
fn spawn_accept_loop(
    snapshot: impl Fn() -> ForwardAcceptSnapshotOutcome + Send + 'static,
    accept_source: AcceptSource,
    signal: &ForwardListenerSignal,
) -> mpsc::Receiver<()> {
    let signal_for_loop = signal.clone();
    let (done_sender, done_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        run_forward_accept_loop(snapshot, accept_source, signal_for_loop);
        let _ = done_sender.send(());
    });
    done_receiver
}

#[test]
fn an_accept_loop_reads_one_snapshot_per_connection_and_ends_on_stop() {
    let (viewer_engine, router_engine, _viewer_link_stream, _router_link_stream) =
        build_engines_holding_forward_one();
    let (accept_source, listen_address) = bind_loopback_accept_source();
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    let snapshot_engine = viewer_engine.clone();
    let signal = ForwardListenerSignal::new();
    let done_receiver = spawn_accept_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                engine: snapshot_engine.clone(),
                forward_id: Some(1),
            })
        },
        accept_source,
        &signal,
    );
    assert_eq!(count_streams(&viewer_engine), 0);
    let _first_client = TcpStream::connect(listen_address).expect("connect the first client");
    wait_until(|| count_streams(&viewer_engine) == 1 && count_streams(&router_engine) == 1);
    let _second_client = TcpStream::connect(listen_address).expect("connect the second client");
    wait_until(|| count_streams(&viewer_engine) == 2 && count_streams(&router_engine) == 2);
    signal.request_stop();
    assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
    assert_eq!(snapshot_count.load(Ordering::SeqCst), 2);
}

/// Connects as the `nobody` account, which only root can take on. When this
/// process is not root, or the machine has no `nobody` account, the test prints
/// that it is skipped and returns.
#[cfg(unix)]
#[test]
fn a_connection_of_another_account_closes_and_opens_no_stream() {
    use std::os::unix::process::CommandExt;

    // SAFETY: `geteuid` reads this process's own identity and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipped: connecting as another account needs root");
        return;
    }
    // SAFETY: the name is a valid C string. `getpwnam` answers null or a record
    // that stays valid until the next call from this thread.
    let nobody_account = unsafe { libc::getpwnam(c"nobody".as_ptr()).as_ref() };
    let Some(nobody_account) = nobody_account else {
        eprintln!("skipped: this machine has no nobody account");
        return;
    };
    let (viewer_engine, router_engine, _viewer_link_stream, _router_link_stream) =
        build_engines_holding_forward_one();
    let (accept_source, listen_address) = bind_loopback_accept_source();
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    let snapshot_engine = viewer_engine.clone();
    let signal = ForwardListenerSignal::new();
    let done_receiver = spawn_accept_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                engine: snapshot_engine.clone(),
                forward_id: Some(1),
            })
        },
        accept_source,
        &signal,
    );

    // The shell connects, prints CONNECTED, and reads until the connection closes
    // or 10 seconds pass.
    let other_account_output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg("exec 3<>/dev/tcp/127.0.0.1/$0 && echo CONNECTED && read -t 10 -r line <&3; echo $?")
        .arg(listen_address.port().to_string())
        .gid(nobody_account.pw_gid)
        .uid(nobody_account.pw_uid)
        .current_dir("/")
        .output()
        .expect("the shell runs as nobody");
    assert_eq!(
        String::from_utf8_lossy(&other_account_output.stdout),
        "CONNECTED\n1\n"
    );
    assert_eq!(snapshot_count.load(Ordering::SeqCst), 0);

    let _own_client = TcpStream::connect(listen_address).expect("connect as this account");
    wait_until(|| count_streams(&viewer_engine) == 1 && count_streams(&router_engine) == 1);
    signal.request_stop();
    assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
}

/// Set the linger time of `client` to 0 seconds, then close it. The close
/// sends a reset in place of the close handshake.
fn close_with_reset(client: TcpStream) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let linger_option = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let option_byte_count = libc::socklen_t::try_from(std::mem::size_of::<libc::linger>())
            .expect("the size of a linger fits a socklen_t");
        // SAFETY: `linger_option` is one `linger` that lives through the
        // call, and `option_byte_count` is its size.
        let setsockopt_status = unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                std::ptr::from_ref(&linger_option).cast(),
                option_byte_count,
            )
        };
        assert_eq!(setsockopt_status, 0, "the linger time is set");
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, LINGER, SOL_SOCKET, SO_LINGER};
        let linger_option = LINGER {
            l_onoff: 1,
            l_linger: 0,
        };
        let option_byte_count =
            i32::try_from(std::mem::size_of::<LINGER>()).expect("the size of a LINGER fits an i32");
        // SAFETY: `linger_option` is one `LINGER` that lives through the
        // call, and `option_byte_count` is its size.
        let setsockopt_status = unsafe {
            setsockopt(
                client.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_LINGER,
                std::ptr::from_ref(&linger_option).cast::<u8>(),
                option_byte_count,
            )
        };
        assert_eq!(setsockopt_status, 0, "the linger time is set");
    }
    drop(client);
}

/// The client resets its connection before the loop accepts it. No process
/// of this machine holds the peer of the accepted socket.
#[test]
fn a_connection_whose_owner_cannot_be_read_opens_no_stream() {
    let (viewer_engine, router_engine, _viewer_link_stream, _router_link_stream) =
        build_engines_holding_forward_one();
    let (accept_source, listen_address) = bind_loopback_accept_source();
    close_with_reset(TcpStream::connect(listen_address).expect("connect the client that resets"));
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    let snapshot_engine = viewer_engine.clone();
    let signal = ForwardListenerSignal::new();
    let done_receiver = spawn_accept_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                engine: snapshot_engine.clone(),
                forward_id: Some(1),
            })
        },
        accept_source,
        &signal,
    );

    // The loop accepts in order. This client is read after the closed one.
    let _own_client = TcpStream::connect(listen_address).expect("connect as this account");
    wait_until(|| count_streams(&viewer_engine) == 1 && count_streams(&router_engine) == 1);
    assert_eq!(snapshot_count.load(Ordering::SeqCst), 1);
    signal.request_stop();
    assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
}

/// Accept one client on a loop whose `snapshot` never lets it open,
/// stop the signal while the loop waits, and check that the loop ends
/// and the client's connection closes.
fn assert_stop_ends_a_waiting_loop(
    snapshot: impl Fn() -> ForwardAcceptSnapshotOutcome + Send + 'static,
    snapshot_count: &AtomicUsize,
) {
    let (accept_source, listen_address) = bind_loopback_accept_source();
    let signal = ForwardListenerSignal::new();
    let done_receiver = spawn_accept_loop(snapshot, accept_source, &signal);
    let mut client = TcpStream::connect(listen_address).expect("connect the client");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set the read timeout");
    wait_until(|| snapshot_count.load(Ordering::SeqCst) >= 1);
    signal.request_stop();
    assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
    let mut end_buffer = [0u8; 1];
    assert_eq!(client.read(&mut end_buffer).expect("read"), 0);
}

#[test]
fn a_stop_ends_a_loop_waiting_for_an_engine() {
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    assert_stop_ends_a_waiting_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            ForwardAcceptSnapshotOutcome::NoEngine
        },
        &snapshot_count,
    );
}

#[test]
fn a_stop_ends_a_loop_waiting_for_its_record_to_register() {
    let (viewer_engine, _router_engine, _viewer_link_stream, _router_link_stream) =
        build_engines_holding_forward_one();
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    assert_stop_ends_a_waiting_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                engine: viewer_engine.clone(),
                forward_id: None,
            })
        },
        &snapshot_count,
    );
}

#[test]
fn a_stop_ends_a_loop_waiting_for_a_link() {
    let unlinked_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_test_end_keeping_stream)
            .expect("the engine wake sockets create");
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    let snapshot_engine = unlinked_engine.clone();
    assert_stop_ends_a_waiting_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                engine: snapshot_engine.clone(),
                forward_id: Some(1),
            })
        },
        &snapshot_count,
    );
    assert_eq!(count_streams(&unlinked_engine), 0);
}

#[test]
fn a_waiting_connection_opens_once_the_listener_gains_an_engine_and_a_record() {
    let (viewer_engine, router_engine, _viewer_link_stream, _router_link_stream) =
        build_engines_holding_forward_one();
    let listener_target: Arc<Mutex<(Option<ForwardStreamEngine>, Option<u64>)>> =
        Arc::new(Mutex::new((None, None)));
    let target_for_loop = Arc::clone(&listener_target);
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    let (accept_source, listen_address) = bind_loopback_accept_source();
    let signal = ForwardListenerSignal::new();
    let done_receiver = spawn_accept_loop(
        move || {
            snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
            let target = target_for_loop.lock().expect("the listener target");
            match &target.0 {
                None => ForwardAcceptSnapshotOutcome::NoEngine,
                Some(engine) => ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                    engine: engine.clone(),
                    forward_id: target.1,
                }),
            }
        },
        accept_source,
        &signal,
    );
    let _client = TcpStream::connect(listen_address).expect("connect the client");
    wait_until(|| snapshot_count.load(Ordering::SeqCst) == 1);

    listener_target.lock().expect("the listener target").0 = Some(viewer_engine.clone());
    signal.notify_change();
    // The loop can read a snapshot twice for one change.
    wait_until(|| snapshot_count.load(Ordering::SeqCst) >= 2);
    assert_eq!(count_streams(&viewer_engine), 0);

    listener_target.lock().expect("the listener target").1 = Some(1);
    signal.notify_change();
    wait_until(|| count_streams(&viewer_engine) == 1 && count_streams(&router_engine) == 1);

    signal.request_stop();
    assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
}

#[test]
fn a_paused_loop_hands_back_only_peer_connections_and_a_resumed_loop_accepts_again() {
    let (accept_source, listen_address) = bind_loopback_accept_source();
    let signal = ForwardListenerSignal::new();
    let paused_snapshot_count = Arc::new(AtomicUsize::new(0));
    let paused_snapshot_count_for_loop = Arc::clone(&paused_snapshot_count);
    let signal_for_paused_loop = signal.clone();
    let (paused_return_sender, paused_return_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let returned = run_forward_accept_loop(
            move || {
                paused_snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
                ForwardAcceptSnapshotOutcome::NoEngine
            },
            accept_source,
            signal_for_paused_loop,
        );
        let _ = paused_return_sender.send(returned);
    });
    let _held_client = TcpStream::connect(listen_address).expect("connect the held client");
    wait_until(|| paused_snapshot_count.load(Ordering::SeqCst) == 1);

    signal.request_pause();
    let (returned_source, returned_pending_sockets) = paused_return_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the loop returns on the pause");
    assert_eq!(returned_pending_sockets.len(), 1);
    assert!(matches!(
        returned_pending_sockets[0],
        PendingAcceptedSocket::Split(_)
    ));
    assert_eq!(
        returned_source
            .accept_one()
            .expect_err("the backlog holds no connection")
            .kind(),
        io::ErrorKind::WouldBlock
    );

    signal.resume_accepting();
    let resumed_snapshot_count = Arc::new(AtomicUsize::new(0));
    let resumed_snapshot_count_for_loop = Arc::clone(&resumed_snapshot_count);
    let signal_for_resumed_loop = signal.clone();
    let (resumed_return_sender, resumed_return_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let returned = run_forward_accept_loop(
            move || {
                resumed_snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
                ForwardAcceptSnapshotOutcome::NoEngine
            },
            returned_source,
            signal_for_resumed_loop,
        );
        let _ = resumed_return_sender.send(returned);
    });
    let _resumed_client = TcpStream::connect(listen_address).expect("connect the resumed client");
    wait_until(|| resumed_snapshot_count.load(Ordering::SeqCst) == 1);

    signal.request_stop();
    let (_stopped_source, stopped_pending_sockets) = resumed_return_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the loop returns on the stop");
    assert_eq!(stopped_pending_sockets.len(), 0);
}

#[cfg(unix)]
#[test]
fn a_rebuilt_carried_listener_takes_close_on_exec_back() {
    let (accept_source, _listen_address) = bind_loopback_accept_source();
    let carried_socket = accept_source
        .get_carried_socket(std::process::id())
        .expect("the listener carries");
    let descriptor = accept_source
        .get_unix_descriptor()
        .expect("a tcp listener has a descriptor");
    set_descriptor_close_on_exec(descriptor, false).expect("clear close-on-exec for the carry");
    std::mem::forget(accept_source);
    let rebuilt_listener = BoundForwardListener::from_carried_sockets(vec![carried_socket])
        .expect("the listener rebuilds");
    // SAFETY: `F_GETFD` reads no memory.
    let descriptor_flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    assert_eq!(descriptor_flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    drop(rebuilt_listener);
}

#[cfg(unix)]
#[test]
fn a_connected_stream_carried_as_a_listener_is_closed_when_the_rebuild_refuses_it() {
    use std::os::fd::IntoRawFd;
    let (connected_stream, mut peer_stream) = build_tcp_pair();
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let descriptor = connected_stream.into_raw_fd();
    let rebuild_error =
        BoundForwardListener::from_carried_sockets(vec![CarriedSocket::UnixStream {
            descriptor,
            socket_kind: CarriedSocketKind::Tcp,
        }])
        .expect_err("a connected stream does not rebuild a listener");
    assert_eq!(rebuild_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        rebuild_error.to_string(),
        "the socket listening state does not match the carried kind"
    );
    let mut read_buffer = [0u8; 1];
    let read_byte_count = peer_stream
        .read(&mut read_buffer)
        .expect("the peer end reads");
    assert_eq!(read_byte_count, 0, "the refused stream is closed");
}

#[cfg(windows)]
#[test]
fn a_pipe_loop_paused_after_its_first_accept_accepts_again_once_resumed() {
    let pipe_name = "koshi-forward-pause-resume-test".to_string();
    let listen_end = ForwardListenEnd::NamedPipe {
        pipe_name: pipe_name.clone(),
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the pipe listener");
    let mut accept_sources = bound_listener.into_accept_sources();
    assert_eq!(accept_sources.len(), 1);
    let signal = ForwardListenerSignal::new();
    let paused_snapshot_count = Arc::new(AtomicUsize::new(0));
    let paused_snapshot_count_for_loop = Arc::clone(&paused_snapshot_count);
    let signal_for_paused_loop = signal.clone();
    let paused_source = accept_sources.remove(0);
    let (paused_return_sender, paused_return_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let returned = run_forward_accept_loop(
            move || {
                paused_snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
                ForwardAcceptSnapshotOutcome::NoEngine
            },
            paused_source,
            signal_for_paused_loop,
        );
        let _ = paused_return_sender.send(returned);
    });
    let pipe_connect_end = ForwardConnectEnd::NamedPipe {
        pipe_name: pipe_name.clone(),
    };
    let _held_client = crate::forward_stream::connect_forward_end(&pipe_connect_end)
        .expect("connect the held client");
    wait_until(|| paused_snapshot_count.load(Ordering::SeqCst) == 1);

    signal.request_pause();
    let (returned_source, returned_pending_sockets) = paused_return_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the loop returns on the pause");
    assert_eq!(returned_pending_sockets.len(), 1);

    signal.resume_accepting();
    let resumed_snapshot_count = Arc::new(AtomicUsize::new(0));
    let resumed_snapshot_count_for_loop = Arc::clone(&resumed_snapshot_count);
    let signal_for_resumed_loop = signal.clone();
    let (resumed_return_sender, resumed_return_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let returned = run_forward_accept_loop(
            move || {
                resumed_snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
                ForwardAcceptSnapshotOutcome::NoEngine
            },
            returned_source,
            signal_for_resumed_loop,
        );
        let _ = resumed_return_sender.send(returned);
    });
    let _resumed_client = crate::forward_stream::connect_forward_end(&pipe_connect_end)
        .expect("connect the resumed client");
    wait_until(|| resumed_snapshot_count.load(Ordering::SeqCst) == 1);

    signal.request_stop();
    let (_stopped_source, stopped_pending_sockets) = resumed_return_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the loop returns on the stop");
    assert_eq!(stopped_pending_sockets.len(), 0);
}

/// Whether this machine can bind an IPv6 loopback socket.
fn is_ipv6_loopback_available() -> bool {
    TcpListener::bind("[::1]:0").is_ok()
}

#[test]
fn a_wildcard_listeners_threads_end_on_stop_and_the_port_binds_again() {
    let mut wildcard_addresses = vec![IpAddr::from(Ipv4Addr::UNSPECIFIED)];
    if is_ipv6_loopback_available() {
        wildcard_addresses.push(Ipv6Addr::UNSPECIFIED.into());
    }
    let listen_port = find_unassigned_port(&wildcard_addresses);
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("*".to_string()),
        port: listen_port,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the wildcard");
    let accept_sources = bound_listener.into_accept_sources();
    assert_eq!(
        accept_sources.len(),
        wildcard_addresses.len(),
        "a wildcard binds one socket per available family"
    );
    let signal = ForwardListenerSignal::new();
    let mut done_receivers = Vec::new();
    for accept_source in accept_sources {
        done_receivers.push(spawn_accept_loop(
            || ForwardAcceptSnapshotOutcome::NoEngine,
            accept_source,
            &signal,
        ));
    }
    signal.request_stop();
    for done_receiver in done_receivers {
        assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
    }
    let rebound_listener = TcpListener::bind(("0.0.0.0", listen_port))
        .expect("the wildcard port binds again after the stop");
    drop(rebound_listener);
}

#[cfg(windows)]
#[test]
fn a_named_pipe_listeners_thread_ends_on_stop_and_the_pipe_binds_again() {
    let listen_end = ForwardListenEnd::NamedPipe {
        pipe_name: "koshi-forward-stop-test".to_string(),
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the pipe listener");
    let mut accept_sources = bound_listener.into_accept_sources();
    assert_eq!(accept_sources.len(), 1);
    let signal = ForwardListenerSignal::new();
    let done_receiver = spawn_accept_loop(
        || ForwardAcceptSnapshotOutcome::NoEngine,
        accept_sources.remove(0),
        &signal,
    );
    signal.request_stop();
    assert_eq!(done_receiver.recv_timeout(Duration::from_secs(10)), Ok(()));
    drop(signal);
    let rebound_listener = bind_forward_listen_end(&listen_end).expect("rebind the same pipe");
    drop(rebound_listener);
}

/// A Unix forward listener bound at `socket_path`, carried toward this
/// process. Its accept source is released without closing anything: the
/// carried form owns the descriptor, and the socket file stays.
#[cfg(unix)]
fn carry_unix_listener_at(socket_path: &std::path::Path) -> CarriedSocket {
    let socket_path_names: Vec<String> = socket_path
        .strip_prefix("/")
        .expect("an absolute path")
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let bound_listener =
        bind_forward_listen_end(&ForwardListenEnd::UnixSocket { socket_path_names })
            .expect("bind the unix listener");
    let mut accept_sources = bound_listener.into_accept_sources();
    assert_eq!(accept_sources.len(), 1);
    let accept_source = accept_sources.remove(0);
    let carried_socket = accept_source
        .get_carried_socket(std::process::id())
        .expect("the unix listener carries");
    std::mem::forget(accept_source);
    carried_socket
}

#[cfg(unix)]
#[test]
fn a_unix_stream_carried_as_a_listener_is_closed_when_the_rebuild_refuses_it() {
    use std::os::fd::IntoRawFd;
    let (carried_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the carried pair");
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let descriptor = carried_stream.into_raw_fd();
    let rebuild_error =
        BoundForwardListener::from_carried_sockets(vec![CarriedSocket::UnixStream {
            descriptor,
            socket_kind: CarriedSocketKind::Unix,
        }])
        .expect_err("a unix stream does not rebuild a listener");
    assert_eq!(rebuild_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        rebuild_error.to_string(),
        "a stream socket cannot rebuild a listener"
    );
    let mut read_buffer = [0u8; 1];
    let read_byte_count = peer_stream
        .read(&mut read_buffer)
        .expect("the peer end reads");
    assert_eq!(read_byte_count, 0, "the refused stream is closed");
}

#[cfg(unix)]
#[test]
fn a_connected_unix_stream_carried_as_a_unix_listener_is_closed_when_validation_refuses_it() {
    use std::os::fd::IntoRawFd;
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let (carried_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the carried pair");
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let descriptor = carried_stream.into_raw_fd();
    let socket_path_names: Vec<String> = socket_directory
        .path()
        .join("app.sock")
        .strip_prefix("/")
        .expect("an absolute path")
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let rebuild_error =
        BoundForwardListener::from_carried_sockets(vec![CarriedSocket::UnixListener {
            descriptor,
            socket_path_names,
            device: 0,
            inode: 0,
        }])
        .expect_err("a connected stream does not rebuild a unix listener");
    assert_eq!(rebuild_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        rebuild_error.to_string(),
        "the socket listening state does not match the carried kind"
    );
    let mut read_buffer = [0u8; 1];
    let read_byte_count = peer_stream
        .read(&mut read_buffer)
        .expect("the peer end reads");
    assert_eq!(read_byte_count, 0, "the refused stream is closed");
}

#[cfg(unix)]
#[test]
fn a_carry_of_two_unix_listeners_closes_both_when_the_rebuild_refuses_it() {
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let first_socket_path = socket_directory.path().join("first.sock");
    let second_socket_path = socket_directory.path().join("second.sock");
    let first_carried_socket = carry_unix_listener_at(&first_socket_path);
    let second_carried_socket = carry_unix_listener_at(&second_socket_path);
    let rebuild_error = BoundForwardListener::from_carried_sockets(vec![
        first_carried_socket,
        second_carried_socket,
    ])
    .expect_err("two unix listeners do not rebuild one listener");
    assert_eq!(rebuild_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        rebuild_error.to_string(),
        "a listener carries two unix sockets"
    );
    // The adopted first listener closes and removes its socket file; the
    // second closes and leaves its file.
    assert!(!first_socket_path.exists());
    let connect_error = std::os::unix::net::UnixStream::connect(&second_socket_path)
        .expect_err("nothing listens at the second path");
    assert_eq!(connect_error.kind(), io::ErrorKind::ConnectionRefused);
}

#[cfg(unix)]
#[test]
fn a_carried_unix_listener_does_not_wrap_as_a_stream_and_is_closed() {
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let socket_path = socket_directory.path().join("app.sock");
    let carried_socket = carry_unix_listener_at(&socket_path);
    let wrap_error = carried_socket
        .wrap_stream_socket()
        .expect_err("a unix listener does not wrap as a stream");
    assert_eq!(wrap_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        wrap_error.to_string(),
        "a listener descriptor cannot wrap as a stream"
    );
    let connect_error = std::os::unix::net::UnixStream::connect(&socket_path)
        .expect_err("nothing listens at the path");
    assert_eq!(connect_error.kind(), io::ErrorKind::ConnectionRefused);
}

#[test]
fn a_removed_waker_has_finished_the_run_that_began_before_its_removal() {
    let signal = ForwardListenerSignal::new();
    let (entered_sender, entered_receiver) = std::sync::mpsc::channel::<()>();
    let has_waker_finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let has_waker_finished_for_waker = std::sync::Arc::clone(&has_waker_finished);
    let waker_id = signal.register_pause_waker(std::sync::Arc::new(move || {
        let _ = entered_sender.send(());
        std::thread::sleep(Duration::from_millis(200));
        has_waker_finished_for_waker.store(true, std::sync::atomic::Ordering::SeqCst);
    }));
    let pausing_signal = signal.clone();
    let pause_thread = std::thread::spawn(move || pausing_signal.request_pause());
    entered_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the pause runs the waker");
    signal.remove_waker(waker_id);
    assert!(has_waker_finished.load(std::sync::atomic::Ordering::SeqCst));
    pause_thread.join().expect("the pause thread ends");
}

#[cfg(unix)]
#[test]
fn an_ipv6_listener_closes_on_exec() {
    use std::os::fd::AsRawFd;
    if !is_ipv6_loopback_available() {
        return;
    }
    let listener =
        bind_tcp_listener("[::1]:0".parse().expect("parse the address")).expect("bind [::1]:0");
    // SAFETY: `F_GETFD` reads no memory.
    let descriptor_flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFD) };
    assert_eq!(descriptor_flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
}

#[cfg(windows)]
#[test]
fn an_ipv6_listener_is_not_inherited_by_child_processes() {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};
    if !is_ipv6_loopback_available() {
        return;
    }
    let listener =
        bind_tcp_listener("[::1]:0".parse().expect("parse the address")).expect("bind [::1]:0");
    let mut handle_flags: u32 = 0;
    // SAFETY: the listener's socket is a handle this process holds, and
    // `handle_flags` outlives the call.
    let has_read_flags = unsafe {
        GetHandleInformation(
            listener.as_raw_socket() as usize as HANDLE,
            &raw mut handle_flags,
        )
    } != 0;
    assert!(has_read_flags, "GetHandleInformation reads the flags");
    assert_eq!(handle_flags & HANDLE_FLAG_INHERIT, 0);
}

#[test]
fn a_stopped_tcp_listener_ends_its_waiting_accept_and_every_accept_after_it() {
    let listen_address = find_unassigned_loopback_address();
    let tcp_listener = TcpListener::bind(listen_address).expect("a loopback port");
    let (listener, accept_stop) =
        StoppableTcpListener::from_tcp_listener(tcp_listener).expect("the stoppable listener");

    let caller_stream = std::net::TcpStream::connect(listen_address).expect("the caller connects");
    let (accepted_stream, peer_address) = listener
        .accept()
        .expect("the accept succeeds")
        .expect("no stop ran");
    assert_eq!(
        peer_address,
        caller_stream.local_addr().expect("the caller's address")
    );
    // A blocking stream waits for its read limit; a non-blocking one fails at once.
    let read_limit = std::time::Duration::from_millis(100);
    accepted_stream
        .set_read_timeout(Some(read_limit))
        .expect("the read limit is set");
    let read_started_at = std::time::Instant::now();
    std::io::Read::read(&mut &accepted_stream, &mut [0u8; 1]).expect_err("the caller sent nothing");
    assert!(read_started_at.elapsed() >= read_limit / 2);

    let accept_thread = std::thread::spawn(move || {
        let waiting_accept = listener.accept().map(|accepted| accepted.is_none());
        let _late_caller = std::net::TcpStream::connect(listen_address)
            .expect("the late caller connects while the listener is bound");
        let next_accept = listener.accept().map(|accepted| accepted.is_none());
        (
            waiting_accept.expect("the wait ends"),
            next_accept.expect("the wait ends"),
        )
    });
    accept_stop.stop_accepting();

    assert_eq!(
        accept_thread.join().expect("the accept thread ends"),
        (true, true)
    );
    bind_released_address(listen_address);
}

#[test]
fn a_default_bind_refuses_a_port_another_socket_holds_on_every_address() {
    for wildcard_address in ["0.0.0.0:0", "[::]:0"] {
        let Ok(holder) = TcpListener::bind(wildcard_address) else {
            // The machine has no IPv6 to bind.
            continue;
        };
        let held_port = holder.local_addr().expect("the listener address").port();
        let listen_end = ForwardListenEnd::Tcp {
            bind_address: None,
            port: held_port,
        };
        assert_eq!(
            bind_forward_listen_end(&listen_end).map(|_| ()),
            Err(ForwardRegisterRefusal::ListenPortTaken { port: held_port }),
            "{wildcard_address}"
        );
        drop(holder);
        assert_eq!(
            bind_forward_listen_end(&listen_end).map(|_| ()),
            Ok(()),
            "{wildcard_address}"
        );
    }
}
