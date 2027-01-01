//! The remote port against the state of its address: a notice, a status
//! request, a changed `koshi.kdl`, and a restart that is due. Each open port is
//! on the loopback interface. No interface has `192.0.2.1`.

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use koshi_ipc::remote_state::CertificateFile;
use koshi_ipc::remote_wire::MAX_UNADMITTED_ATTEMPT_COUNT;
use koshi_ipc::router::{RemotePort, RouterRequestKind, RouterResult};
use koshi_ipc::tls;
use koshi_link::remote_client::DIAL_TIMEOUT_DURATION;
use koshi_test_support::fixtures::build_test_runtime_directory;

use super::super::tests::{
    assert_serves, build_off_remote_state, build_unread_executable_watch,
    open_remote_port_on_a_free_port, write_koshi_config, write_remote_access_record,
};
use super::super::{
    build_remote_port, is_remote_access_enabled, open_remote_port, serve_router_event,
    RemotePortChange, RouterSessions, SessionRegistry,
};
use super::*;

/// A router whose remote port is open on a free loopback port that its
/// `koshi.kdl` names, with remote access on.
struct PortScene {
    /// Holds every folder of the scene.
    runtime_directory: tempfile::TempDir,
    /// The config directory of the router.
    config_directory: PathBuf,
    remote_state: RemoteState,
    router_events_sender: Sender<RouterEvent>,
    /// Holds the notices of the watch, which no test reads.
    _router_events_receiver: Receiver<RouterEvent>,
    /// The port that the scene opened.
    first_port: RemotePort,
}

impl PortScene {
    fn with_open_port() -> PortScene {
        let runtime_directory = build_test_runtime_directory();
        let config_directory = runtime_directory.path().join("router-config");
        let mut remote_state = build_off_remote_state(None, &runtime_directory.path().join("data"));
        let (router_events_sender, router_events_receiver) = mpsc::channel();
        let first_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);
        let scene = PortScene {
            runtime_directory,
            config_directory,
            remote_state,
            router_events_sender,
            _router_events_receiver: router_events_receiver,
            first_port,
        };
        scene.write_listen_line(scene.first_port.remote_listen_address);
        scene
    }

    /// The scene with its port closed, as for an address that is absent.
    fn with_closed_port() -> PortScene {
        let mut scene = PortScene::with_open_port();
        scene.close_port_on(scene.first_port.remote_listen_address);
        scene
    }

    /// Close the port, as for `listen_address` that is absent.
    fn close_port_on(&mut self, listen_address: SocketAddr) {
        self.remote_state.remote_port_state = RemotePortState::Closed {
            listen_address,
            closed_reason: RemotePortClosedReason::AddressAbsent,
        };
    }

    /// Make the open port name `192.0.2.1`, as after its address left. Gives
    /// that address with the port number of the scene.
    fn remove_open_address(&mut self) -> SocketAddr {
        let absent_address =
            SocketAddr::from(([192, 0, 2, 1], self.first_port.remote_listen_address.port()));
        let RemotePortState::Open(serving_listener) = &mut self.remote_state.remote_port_state
        else {
            panic!("the port is open");
        };
        serving_listener.listen_address = absent_address;
        absent_address
    }

    /// Open the port on `requested_address`, as `koshi invite` does.
    fn open_port(
        &mut self,
        requested_address: SocketAddr,
    ) -> Result<(RemotePort, RemotePortChange), String> {
        open_remote_port(
            &mut self.remote_state,
            Some(requested_address),
            &build_unread_executable_watch(),
            &self.router_events_sender,
        )
    }

    /// Write a `koshi.kdl` that names `named_address`.
    fn write_listen_line(&self, named_address: SocketAddr) {
        write_koshi_config(
            &self.config_directory,
            &format!("version 2\nremote-listen \"{named_address}\"\n"),
        );
    }

    /// The number of the watch that runs.
    fn get_watch_number(&self) -> u64 {
        match &self.remote_state.address_watch_state {
            AddressWatchState::Running { watch_number, .. } => *watch_number,
            AddressWatchState::Unneeded => panic!("no address is followed"),
            AddressWatchState::Failed { watch_error } => panic!("the watch failed: {watch_error}"),
        }
    }

    /// Serve `router_event` as the dispatcher does.
    fn serve_event(&mut self, router_event: RouterEvent) {
        serve_router_event(
            self.runtime_directory.path(),
            Some(&self.config_directory),
            &build_unread_executable_watch(),
            None,
            &mut RouterSessions::from_session_registry(SessionRegistry::new()),
            &mut self.remote_state,
            &self.router_events_sender,
            router_event,
        );
    }

    /// Serve `address_notice` of the watch that runs.
    fn serve_notice(&mut self, address_notice: AddressNotice) {
        let watch_number = self.get_watch_number();
        self.serve_event(RouterEvent::AddressNotice {
            watch_number,
            address_notice,
        });
    }

    /// The answer to a status request: the address, whether the port is open,
    /// why it is closed, and the error of the watch.
    fn request_status(
        &mut self,
    ) -> (
        Option<SocketAddr>,
        bool,
        Option<RemotePortClosedReason>,
        Option<String>,
    ) {
        let (response_sender, response_receiver) = mpsc::channel();
        self.serve_event(RouterEvent::Request {
            request_kind: RouterRequestKind::RemoteStatus,
            shared_sessions_base_directory: None,
            response_sender,
        });
        match response_receiver
            .try_recv()
            .expect("the status is answered")
        {
            RouterResult::RemoteStatus {
                remote_listen_address,
                is_listening,
                closed_reason,
                address_watch_error,
                ..
            } => (
                remote_listen_address,
                is_listening,
                closed_reason.map(|closed_reason| *closed_reason),
                address_watch_error.map(String::from),
            ),
            unexpected_result => panic!("unexpected answer: {unexpected_result:?}"),
        }
    }

    /// Assert that the port is closed on `expected_address` for
    /// `expected_reason`, and that nothing serves.
    fn assert_closed(
        &self,
        expected_address: SocketAddr,
        expected_reason: &RemotePortClosedReason,
    ) {
        match &self.remote_state.remote_port_state {
            RemotePortState::Closed {
                listen_address,
                closed_reason,
            } => assert_eq!(
                (listen_address, closed_reason),
                (&expected_address, expected_reason)
            ),
            RemotePortState::Off { .. } => panic!("the port is off"),
            RemotePortState::Open(serving_listener) => {
                panic!("the port is open on {}", serving_listener.listen_address)
            }
        }
        if !expected_address.ip().is_loopback() {
            return;
        }
        TcpStream::connect(expected_address).expect_err("nothing answers on the closed port");
    }
}

#[test]
fn a_closed_port_opens_on_its_first_port_when_the_address_comes_back() {
    // A `koshi.kdl` that names port `0` names the port that was open.
    for has_free_port_line in [false, true] {
        let mut scene = PortScene::with_closed_port();
        let first_port = scene.first_port.clone();
        if has_free_port_line {
            scene.write_listen_line(SocketAddr::new(first_port.remote_listen_address.ip(), 0));
        }

        scene.serve_notice(AddressNotice::AddressesChanged);

        assert_serves(&scene.remote_state, Some(&first_port));
    }
}

#[test]
fn a_closed_port_stays_closed_while_the_config_file_does_not_name_its_address() {
    let mut scene = PortScene::with_closed_port();
    let first_port = scene.first_port.clone();
    let listen_address = first_port.remote_listen_address;
    let other_address = SocketAddr::new(listen_address.ip(), listen_address.port() ^ 1);

    for config_text in [
        "version 2\n".to_string(),
        format!("version 2\nremote-listen \"{other_address}\"\n"),
        "version 2\nremote-listen \"desk.local:7654\"\n".to_string(),
        "version 2\nremote-listen {\n".to_string(),
    ] {
        write_koshi_config(&scene.config_directory, &config_text);
        scene.serve_notice(AddressNotice::AddressesChanged);
        scene.assert_closed(listen_address, &RemotePortClosedReason::AddressNotNamed);
        assert!(
            !scene.remote_state.should_remote_port_keep_router_running(),
            "{config_text}"
        );
    }
    std::fs::remove_file(scene.config_directory.join(APP_CONFIG_FILE_NAME))
        .expect("the koshi.kdl is deleted");
    scene.serve_notice(AddressNotice::AddressesChanged);
    scene.assert_closed(listen_address, &RemotePortClosedReason::AddressNotNamed);

    scene.write_listen_line(listen_address);
    assert_eq!(
        scene.request_status(),
        (Some(listen_address), true, None, None)
    );
    assert_serves(&scene.remote_state, Some(&first_port));
}

#[test]
fn an_open_port_stays_open_without_its_line_until_its_address_goes_away() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    write_koshi_config(&scene.config_directory, "version 2\n");

    scene.serve_notice(AddressNotice::AddressesChanged);
    assert_serves(&scene.remote_state, Some(&first_port));

    let absent_address = scene.remove_open_address();
    scene.serve_notice(AddressNotice::AddressesChanged);
    scene.assert_closed(absent_address, &RemotePortClosedReason::AddressNotNamed);
    TcpStream::connect(first_port.remote_listen_address)
        .expect_err("the listener gave its port back");
}

#[test]
fn a_port_that_closes_and_opens_again_keeps_an_accepted_connection() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    // A handshake that ends proves that the router accepted the connection.
    let accepted_tls_stream = tls::connect_first_tls_stream(
        &[first_port.remote_listen_address.to_string()],
        &first_port.certificate_fingerprint,
        DIAL_TIMEOUT_DURATION,
    )
    .expect("the port serves");
    let mut accepted_stream = accepted_tls_stream
        .tls_reader
        .try_clone_socket()
        .expect("the socket is duplicated");

    scene.close_port_on(first_port.remote_listen_address);
    scene.serve_notice(AddressNotice::AddressesChanged);

    assert_serves(&scene.remote_state, Some(&first_port));
    accepted_stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("the read limit is set");
    let read_error = loop {
        // The first reads can hold what the server sent after its handshake.
        match accepted_stream.read(&mut [0u8; 1024]) {
            Ok(0) => panic!("the accepted connection was closed"),
            Ok(_) => {}
            Err(read_error) => break read_error,
        }
    };
    assert!(
        matches!(
            read_error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "the read ran into its limit, got {read_error:?}"
    );
}

#[test]
fn a_status_request_closes_an_open_port_whose_address_is_absent() {
    let mut scene = PortScene::with_open_port();
    let loopback_address = scene.first_port.remote_listen_address;
    let absent_address = scene.remove_open_address();
    scene.write_listen_line(absent_address);

    assert_eq!(
        scene.request_status(),
        (
            Some(absent_address),
            false,
            Some(RemotePortClosedReason::AddressAbsent),
            None
        )
    );
    assert!(scene.remote_state.should_remote_port_keep_router_running());
    TcpStream::connect(loopback_address).expect_err("the listener gave its port back");
}

#[test]
fn a_port_opens_after_a_restart_that_did_not_happen_and_not_while_it_is_due() {
    let mut scene = PortScene::with_closed_port();
    let first_port = scene.first_port.clone();
    let commit_gate = Arc::clone(&scene.remote_state.file_service_write_context.commit_gate);
    commit_gate.close_to_new_commits();

    scene.serve_notice(AddressNotice::AddressesChanged);
    scene.assert_closed(
        first_port.remote_listen_address,
        &RemotePortClosedReason::AddressAbsent,
    );

    commit_gate.open_to_new_commits();
    update_remote_port(
        &mut scene.remote_state,
        Some(&scene.config_directory),
        &build_unread_executable_watch(),
        &scene.router_events_sender,
    );
    assert_serves(&scene.remote_state, Some(&first_port));
}

#[test]
fn a_notice_of_another_watch_changes_nothing() {
    let mut scene = PortScene::with_closed_port();
    let listen_address = scene.first_port.remote_listen_address;
    let watch_number = scene.get_watch_number();

    for address_notice in [
        AddressNotice::AddressesChanged,
        AddressNotice::WatchEnded {
            watch_error: "the socket closed".to_string(),
        },
    ] {
        scene.serve_event(RouterEvent::AddressNotice {
            watch_number: watch_number + 1,
            address_notice,
        });
        scene.assert_closed(listen_address, &RemotePortClosedReason::AddressAbsent);
        assert_eq!(scene.get_watch_number(), watch_number);
    }
}

#[test]
fn a_watch_that_ends_keeps_the_port_open_and_the_next_open_starts_a_new_one() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    let first_watch_number = scene.get_watch_number();

    scene.serve_notice(AddressNotice::WatchEnded {
        watch_error: "the socket closed".to_string(),
    });

    assert_serves(&scene.remote_state, Some(&first_port));
    assert_eq!(
        scene.request_status(),
        (
            Some(first_port.remote_listen_address),
            true,
            None,
            Some("the socket closed".to_string())
        )
    );

    assert_eq!(
        scene.open_port(first_port.remote_listen_address),
        Ok((first_port.clone(), RemotePortChange::Kept))
    );
    assert_serves(&scene.remote_state, Some(&first_port));
    assert_eq!(scene.get_watch_number(), first_watch_number + 1);
}

#[test]
fn a_watch_that_ends_keeps_an_open_port_that_the_config_file_does_not_name() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    write_koshi_config(&scene.config_directory, "version 2\n");

    scene.serve_notice(AddressNotice::WatchEnded {
        watch_error: "the socket closed".to_string(),
    });

    assert_serves(&scene.remote_state, Some(&first_port));
}

#[test]
fn a_new_watch_keeps_the_open_port_when_the_certificate_file_cannot_be_read() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    let first_watch_number = scene.get_watch_number();
    scene.serve_notice(AddressNotice::WatchEnded {
        watch_error: "the socket closed".to_string(),
    });
    std::fs::write(
        CertificateFile::resolve_certificate_file_path(
            &scene.runtime_directory.path().join("data"),
        ),
        b"unreadable certificate",
    )
    .expect("write an unreadable certificate");

    assert_eq!(
        scene.open_port(first_port.remote_listen_address),
        Ok((first_port.clone(), RemotePortChange::Kept))
    );
    assert_serves(&scene.remote_state, Some(&first_port));
    assert_eq!(scene.get_watch_number(), first_watch_number + 1);
}

#[test]
fn a_new_watch_closes_the_open_port_when_its_address_is_absent() {
    let mut scene = PortScene::with_open_port();
    let first_watch_number = scene.get_watch_number();
    scene.serve_notice(AddressNotice::WatchEnded {
        watch_error: "the socket closed".to_string(),
    });
    let absent_address = scene.remove_open_address();

    assert_eq!(
        scene.open_port(absent_address),
        Err(
            "192.0.2.1 is not an address of this machine now. Turn on the network that has it."
                .to_string()
        )
    );
    scene.assert_closed(absent_address, &RemotePortClosedReason::AddressAbsent);
    assert_eq!(scene.get_watch_number(), first_watch_number + 1);
}

#[test]
fn a_failed_open_on_port_0_keeps_the_port_number_of_the_closed_port() {
    let mut scene = PortScene::with_open_port();
    let absent_address = SocketAddr::from(([192, 0, 2, 1], 49152));
    scene.close_port_on(absent_address);

    scene
        .open_port(SocketAddr::new(absent_address.ip(), 0))
        .expect_err("the address is absent");

    scene.assert_closed(absent_address, &RemotePortClosedReason::AddressAbsent);
}

#[test]
fn an_open_on_port_0_takes_the_port_number_of_the_closed_port() {
    let mut scene = PortScene::with_closed_port();
    let first_port = scene.first_port.clone();

    assert_eq!(
        scene.open_port(SocketAddr::new(first_port.remote_listen_address.ip(), 0)),
        Ok((first_port.clone(), RemotePortChange::Opened))
    );
    assert_serves(&scene.remote_state, Some(&first_port));
}

#[test]
fn an_open_on_port_0_takes_a_free_port_while_another_socket_holds_the_closed_one() {
    let mut scene = PortScene::with_closed_port();
    let held_address = scene.first_port.remote_listen_address;
    let _holding_listener = TcpListener::bind(held_address).expect("hold the closed port");

    let (opened_port, port_change) = scene
        .open_port(SocketAddr::new(held_address.ip(), 0))
        .expect("a free port opens");

    assert_eq!(port_change, RemotePortChange::Opened);
    assert_eq!(opened_port.remote_listen_address.ip(), held_address.ip());
    assert_ne!(opened_port.remote_listen_address, held_address);
    assert_serves(&scene.remote_state, Some(&opened_port));
}

#[test]
fn a_port_that_another_socket_holds_opens_at_a_notice_once_it_is_free() {
    let mut scene = PortScene::with_closed_port();
    let first_port = scene.first_port.clone();
    let listen_address = first_port.remote_listen_address;
    let holding_listener = TcpListener::bind(listen_address).expect("hold the closed port");
    let bind_error = TcpListener::bind(listen_address).expect_err("the port is held");

    scene.serve_notice(AddressNotice::AddressesChanged);
    match &scene.remote_state.remote_port_state {
        RemotePortState::Closed { closed_reason, .. } => assert_eq!(
            closed_reason,
            &RemotePortClosedReason::OpenFailed {
                open_error: bind_error.to_string()
            }
        ),
        _ => panic!("the port stays closed"),
    }

    drop(holding_listener);
    scene.serve_notice(AddressNotice::AddressesChanged);
    assert_serves(&scene.remote_state, Some(&first_port));
}

#[test]
fn opening_an_absent_address_follows_it_only_when_remote_access_is_on() {
    let absent_address = SocketAddr::from(([192, 0, 2, 1], 7654));
    for is_enabled in [false, true] {
        let runtime_directory = build_test_runtime_directory();
        let data_directory = runtime_directory.path().join("data");
        if is_enabled {
            write_remote_access_record(&data_directory);
        }
        let (router_events_sender, _router_events_receiver) = mpsc::channel();
        let mut remote_state = build_off_remote_state(None, &data_directory);

        assert_eq!(
            open_remote_port(
                &mut remote_state,
                Some(absent_address),
                &build_unread_executable_watch(),
                &router_events_sender,
            ),
            Err(
                "192.0.2.1 is not an address of this machine now. Turn on the network that has it."
                    .to_string()
            )
        );

        assert_eq!(is_remote_access_enabled(&data_directory), is_enabled);
        assert_eq!(
            remote_state.remote_port_state.get_listen_address(),
            is_enabled.then_some(absent_address)
        );
        assert_eq!(
            matches!(
                remote_state.address_watch_state,
                AddressWatchState::Running { .. }
            ),
            is_enabled
        );
        assert_eq!(
            remote_state.should_remote_port_keep_router_running(),
            is_enabled
        );
    }
}

#[test]
fn a_move_that_fails_keeps_the_watch_of_the_open_port() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    let watch_number = scene.get_watch_number();

    scene
        .open_port(SocketAddr::from(([192, 0, 2, 1], 7654)))
        .expect_err("the address is absent");

    assert_serves(&scene.remote_state, Some(&first_port));
    assert_eq!(scene.get_watch_number(), watch_number);
}

#[test]
fn a_closed_port_keeps_the_router_running_only_while_a_watch_can_open_it() {
    let mut scene = PortScene::with_open_port();
    assert!(scene.remote_state.should_remote_port_keep_router_running());

    scene.remote_state.remote_port_state = RemotePortState::Closed {
        listen_address: scene.first_port.remote_listen_address,
        closed_reason: RemotePortClosedReason::AddressAbsent,
    };
    assert!(scene.remote_state.should_remote_port_keep_router_running());

    for address_watch_state in [
        AddressWatchState::Unneeded,
        AddressWatchState::Failed {
            watch_error: "no more files".to_string(),
        },
    ] {
        scene.remote_state.address_watch_state = address_watch_state;
        assert!(!scene.remote_state.should_remote_port_keep_router_running());
    }
}

#[test]
fn an_address_that_covers_every_interface_needs_no_watch() {
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let runtime_directory = build_test_runtime_directory();
    let mut remote_state = build_off_remote_state(None, runtime_directory.path());
    for listen_text in ["0.0.0.0:7654", "[::]:7654", "[::ffff:0.0.0.0]:7654"] {
        let listen_address = listen_text.parse().expect("an address literal");
        assert!(
            matches!(
                remote_state.start_address_watch(listen_address, &router_events_sender),
                AddressWatchState::Unneeded
            ),
            "{listen_text}"
        );
    }
}

#[test]
fn a_port_that_reopens_still_counts_the_attempts_made_before() {
    let mut scene = PortScene::with_open_port();
    let first_port = scene.first_port.clone();
    let connect_with_tls = || {
        tls::connect_first_tls_stream(
            &[first_port.remote_listen_address.to_string()],
            &first_port.certificate_fingerprint,
            DIAL_TIMEOUT_DURATION,
        )
    };
    let _counted_streams: Vec<_> = (0..MAX_UNADMITTED_ATTEMPT_COUNT)
        .map(|_| connect_with_tls().expect("an attempt under the limit is served"))
        .collect();

    scene.close_port_on(first_port.remote_listen_address);
    scene.serve_notice(AddressNotice::AddressesChanged);

    assert_eq!(
        scene
            .remote_state
            .remote_port_state
            .get_open_listener()
            .map(build_remote_port),
        Some(first_port.clone())
    );
    assert!(
        connect_with_tls().is_err(),
        "the address used its attempts before the port reopened"
    );
}
