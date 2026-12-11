//! Tests of the forward listen binds: dual-family port allocation,
//! taken ports, and Unix socket modes.

use std::time::Duration;

use super::*;

use crate::forward_stream::{ForwardListenEnd, ForwardRegisterRefusal};

#[test]
fn a_loopback_port_zero_binds_both_families_to_one_port() {
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: None,
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the loopback listener");
    let BoundForwardListener::Tcp(listeners) = &bound_listener else {
        panic!("a tcp listen end binds tcp listeners");
    };
    assert_eq!(listeners.len(), 2);
    let bound_ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().expect("the bound address").port())
        .collect();
    assert_ne!(bound_ports[0], 0);
    assert_eq!(bound_ports[0], bound_ports[1]);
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
    let taken_port = bound_listener.bound_tcp_port().expect("the bound port");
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
    let BoundForwardListener::Tcp(listeners) = &bound_listener else {
        panic!("a tcp listen end binds tcp listeners");
    };
    assert_eq!(listeners.len(), 2);
    let bound_ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().expect("the bound address").port())
        .collect();
    assert_eq!(bound_ports[0], bound_ports[1]);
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

#[test]
fn an_idle_accept_loop_blocks_instead_of_polling() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.1".to_string()),
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the test listener");
    let accept_sources = bound_listener.into_accept_sources();
    assert_eq!(accept_sources.len(), 1);
    let snapshot_count = Arc::new(AtomicUsize::new(0));
    let snapshot_count_for_loop = Arc::clone(&snapshot_count);
    let snapshot_engine = crate::forward_stream::ForwardStreamEngine::new(
        crate::forward_stream::ForwardStreamRole::Viewer,
        None,
    );
    let snapshot = move || {
        snapshot_count_for_loop.fetch_add(1, Ordering::SeqCst);
        crate::forward_listen::ForwardAcceptSnapshotOutcome::Open(
            crate::forward_listen::ForwardAcceptSnapshot {
                engine: snapshot_engine.clone(),
                connect_end: crate::forward_stream::ForwardConnectEnd::Tcp {
                    host: "localhost".to_string(),
                    port: 5173,
                },
                forward_id: 1,
                is_explicit_bind: true,
            },
        )
    };
    let stop = ForwardListenerStop::new();
    let stop_for_thread = stop.clone();
    let (done_sender, done_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        run_forward_accept_loop(
            snapshot,
            std::sync::Arc::new(|_stop| {}),
            accept_sources.into_iter().next().expect("one source"),
            stop_for_thread,
        );
        let _ = done_sender.send(());
    });
    // The loop snapshots, reserves, re-snapshots, then blocks in
    // accept: two snapshot calls and no more while idle.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        snapshot_count.load(Ordering::SeqCst),
        2,
        "an idle loop must not snapshot again"
    );
    stop.request_stop();
    done_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the loop ends on stop");
}

#[test]
fn a_wildcard_listeners_threads_end_on_stop_and_the_port_binds_again() {
    let listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("*".to_string()),
        port: 0,
    };
    let bound_listener = bind_forward_listen_end(&listen_end).expect("bind the wildcard");
    let bound_port = bound_listener.bound_tcp_port().expect("the bound port");
    let accept_sources = bound_listener.into_accept_sources();
    assert_eq!(
        accept_sources.len(),
        2,
        "a wildcard binds one socket per family"
    );
    let snapshot_engine = crate::forward_stream::ForwardStreamEngine::new(
        crate::forward_stream::ForwardStreamRole::Viewer,
        None,
    );
    let stop = ForwardListenerStop::new();
    let mut done_receivers = Vec::new();
    for accept_source in accept_sources {
        let snapshot_engine_for_loop = snapshot_engine.clone();
        let snapshot = move || {
            crate::forward_listen::ForwardAcceptSnapshotOutcome::Open(
                crate::forward_listen::ForwardAcceptSnapshot {
                    engine: snapshot_engine_for_loop.clone(),
                    connect_end: crate::forward_stream::ForwardConnectEnd::Tcp {
                        host: "localhost".to_string(),
                        port: 5173,
                    },
                    forward_id: 1,
                    is_explicit_bind: true,
                },
            )
        };
        let stop_for_thread = stop.clone();
        let (done_sender, done_receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            run_forward_accept_loop(
                snapshot,
                std::sync::Arc::new(|_stop| {}),
                accept_source,
                stop_for_thread,
            );
            let _ = done_sender.send(());
        });
        done_receivers.push(done_receiver);
    }
    stop.request_stop();
    for done_receiver in done_receivers {
        done_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("each wildcard accept thread ends on stop");
    }
    let rebound_listener = TcpListener::bind(("0.0.0.0", bound_port))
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
    let accept_sources = bound_listener.into_accept_sources();
    assert_eq!(accept_sources.len(), 1);
    let snapshot_engine = crate::forward_stream::ForwardStreamEngine::new(
        crate::forward_stream::ForwardStreamRole::Viewer,
        None,
    );
    let stop = ForwardListenerStop::new();
    let snapshot_engine_for_loop = snapshot_engine.clone();
    let snapshot = move || {
        crate::forward_listen::ForwardAcceptSnapshotOutcome::Open(
            crate::forward_listen::ForwardAcceptSnapshot {
                engine: snapshot_engine_for_loop.clone(),
                connect_end: crate::forward_stream::ForwardConnectEnd::Tcp {
                    host: "localhost".to_string(),
                    port: 5173,
                },
                forward_id: 1,
                is_explicit_bind: true,
            },
        )
    };
    let stop_for_thread = stop.clone();
    let (done_sender, done_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        run_forward_accept_loop(
            snapshot,
            std::sync::Arc::new(|_stop| {}),
            accept_sources.into_iter().next().expect("one source"),
            stop_for_thread,
        );
        let _ = done_sender.send(());
    });
    stop.request_stop();
    done_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the pipe accept thread ends on stop");
    drop(stop);
    // The stop's waker held the listener; with it gone the pipe name is
    // free and binds again.
    let rebound_listener = bind_forward_listen_end(&listen_end).expect("rebind the same pipe");
    drop(rebound_listener);
}
