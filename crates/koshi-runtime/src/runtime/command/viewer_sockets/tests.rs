//! Tests for viewer socket relay acknowledgement and listener teardown.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use koshi_core::client::ClientOrigin;
use koshi_core::ids::{ClientId, SessionId, SubscriberId};
use koshi_ipc::endpoint::compute_viewer_socket_address;
#[cfg(unix)]
use koshi_ipc::endpoint::compute_viewer_socket_environment_value;
use koshi_ipc::protocol::ViewerConsent;
use koshi_ipc::transport::Listener;
use koshi_pty::backend::state::PtyBackend;
use koshi_renderer::snapshot::Delivery;
use koshi_test_support::fake_pty::FakePtyBackend;
use koshi_test_support::fixtures::connect_test_socket_pair;

use super::*;
use crate::runtime::command::tests::build_remote_viewer_runtime;
use crate::runtime::delivery_queue::DeliveryReceiver;
use crate::runtime::pty_inbox::InboxSink;

fn build_runtime() -> Server {
    let (runtime_event_sender, runtime_event_receiver) = mpsc::channel();
    let pty_backend: Arc<dyn PtyBackend> = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender),
    )));
    Server::from_runtime_parts(pty_backend, runtime_event_receiver, Arc::default())
}

fn create_runtime_directory() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .tempdir_in("/tmp")
            .expect("create the runtime directory")
    }
    #[cfg(windows)]
    {
        tempfile::tempdir().expect("create the runtime directory")
    }
}

/// The writing end of `connection`, whose reading end is dropped.
fn build_program_connection(connection: Connection) -> ProgramConnection {
    let connection_closer = connection
        .create_connection_closer()
        .expect("duplicate the socket");
    let (_raw_reader, raw_writer) = connection.split_raw();
    ProgramConnection {
        raw_writer,
        connection_closer: Arc::new(connection_closer),
    }
}

/// A remote viewer's runtime with one `SSH_AUTH_SOCK` connection that waits for
/// the viewer's answer: the runtime, its inbox, the viewer's client id, its
/// delivery queue, the request number, and the program's end.
fn build_runtime_with_waiting_viewer_socket() -> (
    Server,
    mpsc::Receiver<RuntimeEvent>,
    ClientId,
    DeliveryReceiver,
    u64,
    Connection,
) {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (inbox_sender, inbox_receiver) = mpsc::channel();
    runtime.attach_runtime_inbox_sender(inbox_sender);
    while delivery_receiver.try_recv().is_ok() {}
    let (server_connection, program_connection) = connect_test_socket_pair();
    runtime.route_viewer_socket_for_pane(pane_id, server_connection, "SSH_AUTH_SOCK");
    let viewer_socket_request_id = match delivery_receiver.try_recv() {
        Ok(Delivery::ViewerSocketRequested {
            viewer_socket_request_id,
            ..
        }) => viewer_socket_request_id,
        other_delivery => panic!("the viewer reads the request, got {other_delivery:?}"),
    };
    (
        runtime,
        inbox_receiver,
        client_id,
        delivery_receiver,
        viewer_socket_request_id,
        program_connection,
    )
}

/// Take the next event of the socket reader thread from `inbox_receiver` and
/// dispatch it.
fn dispatch_next_event(runtime: &mut Server, inbox_receiver: &mpsc::Receiver<RuntimeEvent>) {
    let runtime_event = inbox_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the reader thread reports");
    let _ = runtime.handle_runtime_event(runtime_event);
}

fn insert_active_viewer_socket(
    runtime: &mut Server,
    client_id: ClientId,
    viewer_socket_request_id: u64,
) -> mpsc::Receiver<Vec<u8>> {
    let (server_connection, _peer_connection) = connect_test_socket_pair();
    let connection_closer = Arc::new(
        server_connection
            .create_connection_closer()
            .expect("duplicate the socket"),
    );
    let (writer_sender, writer_receiver) = mpsc::sync_channel(1);
    runtime.viewer_sockets.active_by_request_id.insert(
        viewer_socket_request_id,
        ActiveViewerSocket {
            client_id,
            subscriber_id: SubscriberId::new(),
            writer_sender: Some(writer_sender),
            connection_closer,
        },
    );
    writer_receiver
}

#[test]
fn acknowledgement_wait_returns_after_the_dispatcher_takes_the_event() {
    let (sender, receiver) = mpsc::sync_channel(1);
    sender.send(()).expect("send acknowledgement");
    assert!(wait_for_viewer_socket_acknowledgement(
        &receiver,
        &AtomicBool::new(false)
    ));
}

#[test]
fn acknowledgement_wait_returns_when_the_listener_stops_without_an_answer() {
    let (_sender, receiver) = mpsc::sync_channel(1);
    assert!(!wait_for_viewer_socket_acknowledgement(
        &receiver,
        &AtomicBool::new(true)
    ));
}

#[test]
fn stopping_listeners_closes_active_viewer_socket_streams() {
    let mut runtime = build_runtime();
    let client_id = ClientId::new();
    let writer_receiver = insert_active_viewer_socket(&mut runtime, client_id, 1);

    runtime.stop_viewer_socket_listeners();

    assert!(runtime.viewer_sockets.active_by_request_id.is_empty());
    assert_eq!(
        writer_receiver.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn stopping_listeners_refuses_waiting_viewer_socket_connections() {
    let (server_connection, program_connection) = connect_test_socket_pair();
    let mut runtime = build_runtime();
    runtime.viewer_sockets.waiting_by_request_id.insert(
        1,
        WaitingViewerSocket {
            client_id: ClientId::new(),
            subscriber_id: SubscriberId::new(),
            variable_name: "SSH_AUTH_SOCK".to_string(),
            program_connection: build_program_connection(server_connection),
            unsent_program_bytes: Vec::new(),
            held_acknowledgement_sender: None,
            deadline: Instant::now() + Duration::from_secs(30),
        },
    );

    runtime.stop_viewer_socket_listeners();

    assert!(runtime.viewer_sockets.waiting_by_request_id.is_empty());
    let (mut program_reader, _program_writer) = program_connection.split_raw();
    let mut failure = [0u8; 5];
    program_reader
        .read_exact(&mut failure)
        .expect("read the agent failure");
    assert_eq!(failure, [0, 0, 0, 1, 5]);
}

#[test]
fn a_missing_original_socket_refuses_with_ssh_agent_failure() {
    let (server_connection, program_connection) = connect_test_socket_pair();
    let mut runtime = build_runtime();
    runtime
        .viewer_sockets
        .original_socket_by_variable
        .insert("SSH_AUTH_SOCK".to_string(), None);

    runtime.proxy_viewer_socket_connection(server_connection, "SSH_AUTH_SOCK");

    let (mut program_reader, _program_writer) = program_connection.split_raw();
    let mut failure = [0u8; 5];
    program_reader
        .read_exact(&mut failure)
        .expect("read the agent failure");
    assert_eq!(failure, [0, 0, 0, 1, 5]);
}

#[test]
fn a_missing_original_socket_for_another_variable_closes_without_bytes() {
    let (server_connection, program_connection) = connect_test_socket_pair();
    let mut runtime = build_runtime();
    runtime
        .viewer_sockets
        .original_socket_by_variable
        .insert("CUSTOM_SOCK".to_string(), None);

    runtime.proxy_viewer_socket_connection(server_connection, "CUSTOM_SOCK");

    let (mut program_reader, _program_writer) = program_connection.split_raw();
    let mut bytes = Vec::new();
    program_reader
        .read_to_end(&mut bytes)
        .expect("read the closed connection");
    assert!(bytes.is_empty());
}

#[test]
fn an_original_socket_relays_bytes_in_both_directions() {
    let runtime_directory = PathBuf::from("/tmp");
    let socket_address =
        compute_viewer_socket_address(&runtime_directory, SessionId::new(), "SSH_AUTH_SOCK");
    let listener = Listener::bind(&socket_address).expect("bind the original socket");
    let listener_address = socket_address.clone();
    let accept_thread = std::thread::spawn(move || listener.accept().expect("accept"));
    let (server_connection, program_connection) = connect_test_socket_pair();
    let mut runtime = build_runtime();
    runtime
        .viewer_sockets
        .original_socket_by_variable
        .insert("SSH_AUTH_SOCK".to_string(), Some(listener_address));

    runtime.proxy_viewer_socket_connection(server_connection, "SSH_AUTH_SOCK");

    let target_connection = accept_thread.join().expect("accept the target");
    let (mut program_reader, mut program_writer) = program_connection.split_raw();
    let (mut target_reader, mut target_writer) = target_connection.split_raw();
    program_writer
        .write_all(b"agent request")
        .expect("write the agent request");
    let mut agent_request = [0u8; 13];
    target_reader
        .read_exact(&mut agent_request)
        .expect("read the agent request");
    assert_eq!(&agent_request, b"agent request");
    target_writer
        .write_all(b"agent answer")
        .expect("write the agent answer");
    let mut agent_answer = [0u8; 12];
    program_reader
        .read_exact(&mut agent_answer)
        .expect("read the agent answer");
    assert_eq!(&agent_answer, b"agent answer");
}

#[test]
fn starting_listeners_binds_a_private_socket_and_stopping_removes_it() {
    let runtime_directory = create_runtime_directory();
    let session_id = SessionId::new();
    #[cfg(unix)]
    let socket_address =
        compute_viewer_socket_address(runtime_directory.path(), session_id, "SSH_AUTH_SOCK");
    let mut runtime = build_runtime();
    runtime.config.viewer_socket_variables = vec!["SSH_AUTH_SOCK".to_string()];
    let (inbox_sender, _inbox_receiver) = mpsc::channel();

    runtime.start_viewer_socket_listeners(runtime_directory.path(), session_id, inbox_sender);

    #[cfg(unix)]
    assert!(PathBuf::from(&socket_address).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&socket_address)
            .expect("read the socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_eq!(
        runtime.viewer_socket_environment_bindings(),
        vec![("SSH_AUTH_SOCK".to_string(), true)]
    );

    runtime.stop_viewer_socket_listeners();

    #[cfg(unix)]
    assert!(!PathBuf::from(&socket_address).exists());
}

/// The test needs root, the one account that starts a program as `nobody`.
/// Without it the test prints that it is skipped and returns.
#[cfg(unix)]
#[test]
fn a_viewer_socket_connection_of_another_account_closes_and_reaches_no_terminal() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    // SAFETY: `geteuid` reads this process's own identity and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipped: connecting as another account needs root");
        return;
    }
    // SAFETY: the name is a valid C string. `getpwnam` answers null or a record
    // that stays valid until the next call from this thread.
    let Some(nobody_account) = (unsafe { libc::getpwnam(c"nobody".as_ptr()).as_ref() }) else {
        eprintln!("skipped: this machine has no nobody account");
        return;
    };
    let runtime_directory = create_runtime_directory();
    let session_id = SessionId::new();
    let socket_address =
        compute_viewer_socket_address(runtime_directory.path(), session_id, "SSH_AUTH_SOCK");
    let mut runtime = build_runtime();
    runtime.config.viewer_socket_variables = vec!["SSH_AUTH_SOCK".to_string()];
    let (inbox_sender, inbox_receiver) = mpsc::channel();
    runtime.start_viewer_socket_listeners(runtime_directory.path(), session_id, inbox_sender);
    // Open the way to the socket. Only the peer check refuses `nobody`.
    for (path, mode) in [
        (runtime_directory.path().to_path_buf(), 0o755),
        (PathBuf::from(&socket_address), 0o666),
    ] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("open the path to every account");
    }

    let other_account_status = std::process::Command::new("/usr/bin/nc")
        .args(["-w", "5", "-U", &socket_address])
        .stdin(std::process::Stdio::null())
        .gid(nobody_account.pw_gid)
        .uid(nobody_account.pw_uid)
        .current_dir("/")
        .status()
        .expect("the program runs as nobody");

    assert!(other_account_status.success());
    assert!(inbox_receiver.recv_timeout(Duration::from_secs(1)).is_err());
    runtime.stop_viewer_socket_listeners();
}

#[cfg(unix)]
#[test]
fn a_too_long_socket_path_leaves_the_variable_unbound() {
    let runtime_directory = PathBuf::from("/tmp/koshi-viewer-socket-long-path");
    std::fs::create_dir_all(&runtime_directory).expect("create the runtime directory");
    let session_id = SessionId::new();
    let variable_name = "LONG_VIEWER_SOCKET_VARIABLE_NAME".repeat(3);
    let socket_address =
        compute_viewer_socket_address(&runtime_directory, session_id, &variable_name);
    assert!(compute_viewer_socket_environment_value(
        &runtime_directory,
        session_id,
        &variable_name
    )
    .is_none());
    let mut runtime = build_runtime();
    runtime.config.viewer_socket_variables = vec![variable_name.clone()];
    let (inbox_sender, _inbox_receiver) = mpsc::channel();

    runtime.start_viewer_socket_listeners(&runtime_directory, session_id, inbox_sender);

    assert!(!PathBuf::from(&socket_address).exists());
    assert_eq!(
        runtime.viewer_socket_environment_bindings(),
        vec![(variable_name, false)]
    );

    runtime.stop_viewer_socket_listeners();
    let _ = std::fs::remove_dir(&runtime_directory);
}

#[test]
fn changing_viewer_socket_variables_binds_added_variables_and_keeps_existing_paths() {
    let runtime_directory = create_runtime_directory();
    let session_id = SessionId::new();
    let mut runtime = build_runtime();
    runtime.config.viewer_socket_variables = vec!["SSH_AUTH_SOCK".to_string()];
    let (inbox_sender, _inbox_receiver) = mpsc::channel();
    runtime.start_viewer_socket_listeners(runtime_directory.path(), session_id, inbox_sender);

    #[cfg(unix)]
    let ssh_auth_socket_address =
        compute_viewer_socket_address(runtime_directory.path(), session_id, "SSH_AUTH_SOCK");
    let added_variable_name = "KOSHI_TEST_VIEWER_AGENT";
    #[cfg(unix)]
    let added_socket_address =
        compute_viewer_socket_address(runtime_directory.path(), session_id, added_variable_name);
    runtime.config.viewer_socket_variables =
        vec!["SSH_AUTH_SOCK".to_string(), added_variable_name.to_string()];
    runtime.update_viewer_socket_variables();

    assert_eq!(
        runtime.viewer_socket_environment_bindings(),
        vec![
            ("SSH_AUTH_SOCK".to_string(), true),
            (added_variable_name.to_string(), true)
        ]
    );
    #[cfg(unix)]
    {
        assert!(PathBuf::from(&ssh_auth_socket_address).exists());
        assert!(PathBuf::from(&added_socket_address).exists());
    }

    runtime.config.viewer_socket_variables = vec![added_variable_name.to_string()];
    runtime.update_viewer_socket_variables();
    assert_eq!(
        runtime.viewer_socket_environment_bindings(),
        vec![(added_variable_name.to_string(), true)]
    );

    runtime.stop_viewer_socket_listeners();
    #[cfg(unix)]
    {
        assert!(!PathBuf::from(&ssh_auth_socket_address).exists());
        assert!(!PathBuf::from(&added_socket_address).exists());
    }
}

#[test]
fn a_connection_routes_to_the_last_typist_at_connection_time() {
    let (mut runtime, remote_client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let local_client_id = runtime
        .get_session_for_pane(pane_id)
        .expect("the pane belongs to a session")
        .clients
        .list_attached_clients()
        .find(|client| matches!(client.get_origin(), ClientOrigin::Local { .. }))
        .expect("the session holds a local client")
        .get_client_id();
    let (inbox_sender, _inbox_receiver) = mpsc::channel();
    runtime.attach_runtime_inbox_sender(inbox_sender);
    let (first_server_connection, _first_program_connection) = connect_test_socket_pair();

    runtime.route_viewer_socket_for_pane(pane_id, first_server_connection, "SSH_AUTH_SOCK");

    let delivery = delivery_receiver
        .try_recv()
        .expect("the remote typist receives the question");
    let Delivery::ViewerSocketRequested {
        viewer_socket_request_id,
        pane_id: requested_pane_id,
        variable_name,
    } = delivery
    else {
        panic!("the remote viewer received a different delivery: {delivery:?}");
    };
    assert_eq!(requested_pane_id, pane_id);
    assert_eq!(variable_name, "SSH_AUTH_SOCK");
    let waiting = runtime
        .viewer_sockets
        .waiting_by_request_id
        .get(&viewer_socket_request_id)
        .expect("the request waits for the remote viewer's answer");
    assert_eq!(waiting.client_id, remote_client_id);

    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, local_client_id);
    let (second_server_connection, second_program_connection) = connect_test_socket_pair();
    runtime.route_viewer_socket_for_pane(pane_id, second_server_connection, "SSH_AUTH_SOCK");

    let (mut second_program_reader, _second_program_writer) = second_program_connection.split_raw();
    let mut failure = [0u8; 5];
    second_program_reader
        .read_exact(&mut failure)
        .expect("the local typist's connection falls back to the missing original socket");
    assert_eq!(failure, [0, 0, 0, 1, 5]);
    assert!(runtime
        .viewer_sockets
        .waiting_by_request_id
        .contains_key(&viewer_socket_request_id));
}

#[test]
fn a_terminal_that_did_not_allow_the_server_or_holds_one_session_gets_no_connection() {
    for (has_whole_machine_grant, can_server_act_on_viewer) in [(true, false), (false, true)] {
        let (mut runtime, _remote_client_id, pane_id, delivery_receiver) =
            build_remote_viewer_runtime(has_whole_machine_grant, can_server_act_on_viewer);
        let (server_connection, program_connection) = connect_test_socket_pair();

        runtime.route_viewer_socket_for_pane(pane_id, server_connection, "SSH_AUTH_SOCK");

        let (mut program_reader, _program_writer) = program_connection.split_raw();
        let mut failure = [0u8; 5];
        program_reader
            .read_exact(&mut failure)
            .expect("the connection falls back to the missing original socket");
        assert_eq!(failure, [0, 0, 0, 1, 5]);
        while let Ok(delivery) = delivery_receiver.try_recv() {
            assert!(!matches!(delivery, Delivery::ViewerSocketRequested { .. }));
        }
        assert!(runtime.viewer_sockets.waiting_by_request_id.is_empty());
    }
}

#[test]
fn a_terminal_on_this_machine_uses_the_original_socket_of_this_machine() {
    let (mut runtime, remote_client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let local_client_id = runtime
        .get_session_for_pane(pane_id)
        .expect("the pane belongs to a session")
        .clients
        .list_attached_clients()
        .find(|client| matches!(client.get_origin(), ClientOrigin::Local { .. }))
        .expect("the session holds a local client")
        .get_client_id();
    runtime
        .subscriptions
        .iter_mut()
        .find(|frame_subscription| frame_subscription.client_id == remote_client_id)
        .expect("the remote client takes deliveries")
        .client_id = local_client_id;
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, local_client_id);
    let (server_connection, program_connection) = connect_test_socket_pair();

    runtime.route_viewer_socket_for_pane(pane_id, server_connection, "SSH_AUTH_SOCK");

    assert!(runtime.viewer_sockets.waiting_by_request_id.is_empty());
    while let Ok(delivery) = delivery_receiver.try_recv() {
        assert!(!matches!(delivery, Delivery::ViewerSocketRequested { .. }));
    }
    let (mut program_reader, _program_writer) = program_connection.split_raw();
    let mut failure = [0u8; 5];
    program_reader
        .read_exact(&mut failure)
        .expect("the connection goes to the missing original socket");
    assert_eq!(failure, [0, 0, 0, 1, 5]);
}

#[test]
fn an_answer_over_a_newer_link_of_the_terminal_refuses_the_program() {
    let (
        mut runtime,
        _inbox_receiver,
        client_id,
        _delivery_receiver,
        viewer_socket_request_id,
        program_connection,
    ) = build_runtime_with_waiting_viewer_socket();
    runtime
        .subscriptions
        .iter_mut()
        .find(|frame_subscription| frame_subscription.client_id == client_id)
        .expect("the terminal takes deliveries")
        .subscriber_id = SubscriberId::new();

    runtime.handle_viewer_socket_answer(client_id, viewer_socket_request_id, true);

    assert!(runtime.viewer_sockets.active_by_request_id.is_empty());
    let (mut program_reader, _program_writer) = program_connection.split_raw();
    let mut failure = [0u8; 5];
    program_reader
        .read_exact(&mut failure)
        .expect("the program reads the refusal");
    assert_eq!(failure, [0, 0, 0, 1, 5]);
}

#[test]
fn a_program_that_ends_while_the_question_waits_ends_the_request() {
    let (
        mut runtime,
        inbox_receiver,
        client_id,
        delivery_receiver,
        viewer_socket_request_id,
        program_connection,
    ) = build_runtime_with_waiting_viewer_socket();
    let (program_reader, mut program_writer) = program_connection.split_raw();
    program_writer
        .write_all(b"list keys")
        .expect("the program writes its request");
    dispatch_next_event(&mut runtime, &inbox_receiver);
    assert_eq!(
        runtime.viewer_sockets.waiting_by_request_id[&viewer_socket_request_id]
            .unsent_program_bytes,
        b"list keys"
    );
    assert!(delivery_receiver.try_recv().is_err());

    drop((program_reader, program_writer));
    dispatch_next_event(&mut runtime, &inbox_receiver);

    let end_delivery = Delivery::ViewerSocketFrame {
        viewer_socket_request_id,
        frame: ViewerSocketFrame::End {
            viewer_socket_request_id,
        },
    };
    assert_eq!(delivery_receiver.try_recv(), Ok(end_delivery.clone()));
    assert!(runtime.viewer_sockets.waiting_by_request_id.is_empty());

    // An answer that crossed the end on the wire.
    runtime.handle_viewer_socket_answer(client_id, viewer_socket_request_id, true);
    assert_eq!(delivery_receiver.try_recv(), Ok(end_delivery));
    assert!(runtime.viewer_sockets.active_by_request_id.is_empty());
}

#[test]
fn an_accepted_request_sends_what_the_program_wrote_before() {
    let (
        mut runtime,
        inbox_receiver,
        client_id,
        delivery_receiver,
        viewer_socket_request_id,
        program_connection,
    ) = build_runtime_with_waiting_viewer_socket();
    let (mut program_reader, mut program_writer) = program_connection.split_raw();
    program_writer
        .write_all(b"list keys")
        .expect("the program writes its request");
    dispatch_next_event(&mut runtime, &inbox_receiver);

    runtime.handle_viewer_socket_answer(client_id, viewer_socket_request_id, true);

    let build_data_delivery = |program_bytes: &[u8]| Delivery::ViewerSocketFrame {
        viewer_socket_request_id,
        frame: ViewerSocketFrame::Data {
            viewer_socket_request_id,
            bytes: program_bytes.to_vec(),
        },
    };
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(build_data_delivery(b"list keys"))
    );
    program_writer
        .write_all(b"sign")
        .expect("the program writes again");
    dispatch_next_event(&mut runtime, &inbox_receiver);
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(build_data_delivery(b"sign"))
    );
    runtime.handle_viewer_socket_client_frame(
        client_id,
        viewer_socket_request_id,
        ViewerSocketFrame::Data {
            viewer_socket_request_id,
            bytes: b"keys".to_vec(),
        },
    );
    let mut answer_bytes = [0u8; 4];
    program_reader
        .read_exact(&mut answer_bytes)
        .expect("the program reads the answer");
    assert_eq!(&answer_bytes, b"keys");
    runtime.stop_viewer_socket_listeners();
}

#[test]
fn a_waiting_request_holds_the_reader_at_one_full_chunk() {
    let (
        mut runtime,
        _inbox_receiver,
        client_id,
        delivery_receiver,
        viewer_socket_request_id,
        _program_connection,
    ) = build_runtime_with_waiting_viewer_socket();
    let (acknowledgement_sender, acknowledgement_receiver) = mpsc::sync_channel(1);
    let half_chunk_bytes = vec![b'a'; MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT / 2];

    runtime.handle_viewer_socket_program_bytes(
        viewer_socket_request_id,
        half_chunk_bytes.clone(),
        acknowledgement_sender.clone(),
    );
    assert_eq!(acknowledgement_receiver.try_recv(), Ok(()));
    runtime.handle_viewer_socket_program_bytes(
        viewer_socket_request_id,
        half_chunk_bytes,
        acknowledgement_sender,
    );
    assert_eq!(
        acknowledgement_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    );

    runtime.handle_viewer_socket_answer(client_id, viewer_socket_request_id, true);
    assert_eq!(acknowledgement_receiver.try_recv(), Ok(()));
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::ViewerSocketFrame {
            viewer_socket_request_id,
            frame: ViewerSocketFrame::Data {
                viewer_socket_request_id,
                bytes: vec![b'a'; MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT],
            },
        })
    );
    runtime.stop_viewer_socket_listeners();
}

#[test]
fn a_connection_after_the_last_typist_left_reaches_no_other_viewer() {
    let (mut runtime, _remote_client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let local_client_id = runtime
        .get_session_for_pane(pane_id)
        .expect("the pane belongs to a session")
        .clients
        .list_attached_clients()
        .find(|client| matches!(client.get_origin(), ClientOrigin::Local { .. }))
        .expect("the session holds a local client")
        .get_client_id();
    runtime.handle_client_detach(local_client_id);
    while delivery_receiver.try_recv().is_ok() {}
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, local_client_id);
    let (server_connection, program_connection) = connect_test_socket_pair();

    runtime.route_viewer_socket_for_pane(pane_id, server_connection, "SSH_AUTH_SOCK");

    let (mut program_reader, _program_writer) = program_connection.split_raw();
    let mut failure = [0u8; 5];
    program_reader
        .read_exact(&mut failure)
        .expect("the connection falls back to the missing original socket");
    assert_eq!(failure, [0, 0, 0, 1, 5]);
    assert!(delivery_receiver.try_recv().is_err());
    assert!(runtime.viewer_sockets.waiting_by_request_id.is_empty());
}

#[test]
fn revoking_viewer_consent_closes_active_viewer_socket_streams() {
    let mut runtime = build_runtime();
    let client_id = ClientId::new();
    runtime.viewer_consent_by_client_id.insert(
        client_id,
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );
    let writer_receiver = insert_active_viewer_socket(&mut runtime, client_id, 1);

    runtime.set_viewer_consent(
        client_id,
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    );

    assert!(runtime.viewer_sockets.active_by_request_id.is_empty());
    assert_eq!(
        writer_receiver.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_stale_accepted_connection_is_left_untaken_after_a_listener_restart() {
    use std::sync::Mutex;

    let runtime_directory = create_runtime_directory();
    let variable_name = "KOSHI_STALE_LISTENER_SOCKET";
    let mut runtime = build_runtime();
    runtime.config.viewer_socket_variables = vec![variable_name.to_string()];
    let (inbox_sender, _inbox_receiver) = mpsc::channel();
    let session_id = SessionId::new();
    runtime.start_viewer_socket_listeners(
        runtime_directory.path(),
        session_id,
        inbox_sender.clone(),
    );
    let stale_generation = runtime.viewer_sockets.listener_generation;
    runtime.stop_viewer_socket_listeners();
    runtime.start_viewer_socket_listeners(runtime_directory.path(), session_id, inbox_sender);
    assert_ne!(runtime.viewer_sockets.listener_generation, stale_generation);
    let (server_connection, peer_connection) = connect_test_socket_pair();
    let connection_slot = Arc::new(Mutex::new(Some(server_connection)));

    runtime.handle_viewer_socket_accepted(
        stale_generation,
        variable_name.to_string(),
        None,
        Arc::clone(&connection_slot),
    );

    assert!(connection_slot
        .lock()
        .expect("the connection slot lock is not poisoned")
        .is_some());
    drop(connection_slot);
    let (mut peer_reader, _peer_writer) = peer_connection.split_raw();
    let mut peer_bytes = Vec::new();
    peer_reader
        .read_to_end(&mut peer_bytes)
        .expect("the dropped stale connection reaches the peer as an end");
    assert!(peer_bytes.is_empty());
    runtime.stop_viewer_socket_listeners();
}

#[test]
fn a_program_outside_every_pane_reaches_the_socket_of_this_machine() {
    use std::sync::Mutex;

    let runtime_directory = create_runtime_directory();
    let variable_name = "KOSHI_OUTSIDE_PANE_SOCKET";
    let original_address = compute_viewer_socket_address(
        runtime_directory.path(),
        SessionId::new(),
        "KOSHI_ORIGINAL_SOCKET",
    );
    let original_listener = Listener::bind(&original_address).expect("bind the original socket");
    let accept_thread = std::thread::spawn(move || original_listener.accept().expect("accept"));
    let mut runtime = build_runtime();
    runtime.config.viewer_socket_variables = vec![variable_name.to_string()];
    let (inbox_sender, _inbox_receiver) = mpsc::channel();
    runtime.start_viewer_socket_listeners(runtime_directory.path(), SessionId::new(), inbox_sender);
    runtime
        .viewer_sockets
        .original_socket_by_variable
        .insert(variable_name.to_string(), Some(original_address));
    let (server_connection, program_connection) = connect_test_socket_pair();

    // No pane holds a process with this id.
    runtime.handle_viewer_socket_accepted(
        runtime.viewer_sockets.listener_generation,
        variable_name.to_string(),
        None,
        Arc::new(Mutex::new(Some(server_connection))),
    );

    let original_connection = accept_thread.join().expect("accept the program");
    let (_program_reader, mut program_writer) = program_connection.split_raw();
    let (mut original_reader, _original_writer) = original_connection.split_raw();
    program_writer
        .write_all(b"agent request")
        .expect("the program writes");
    let mut received_bytes = [0u8; 13];
    original_reader
        .read_exact(&mut received_bytes)
        .expect("the socket of this machine reads");
    assert_eq!(&received_bytes, b"agent request");
    runtime.stop_viewer_socket_listeners();
}

#[test]
fn viewer_socket_request_ids_are_distinct_across_servers() {
    let _first_runtime = build_runtime();
    let first_request_id = Server::allocate_viewer_socket_request_id();
    let _second_runtime = build_runtime();
    let second_request_id = Server::allocate_viewer_socket_request_id();
    assert_ne!(first_request_id, second_request_id);
}

#[test]
fn finish_viewer_socket_stream_keeps_the_stream_until_the_writer_finishes() {
    let mut runtime = build_runtime();
    let writer_receiver = insert_active_viewer_socket(&mut runtime, ClientId::new(), 301);

    runtime.finish_viewer_socket_stream(301);

    let active = runtime
        .viewer_sockets
        .active_by_request_id
        .get(&301)
        .expect("the stream waits for its writer thread");
    assert!(active.writer_sender.is_none());
    assert_eq!(
        writer_receiver.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );

    runtime.handle_viewer_socket_relay_writer_finished(301);
    assert!(runtime.viewer_sockets.active_by_request_id.is_empty());
}

#[test]
fn stopping_listeners_closes_fallback_proxy_connections() {
    let runtime_directory = create_runtime_directory();
    let socket_address =
        compute_viewer_socket_address(runtime_directory.path(), SessionId::new(), "SSH_AUTH_SOCK");
    let listener = Listener::bind(&socket_address).expect("bind the original socket");
    let accept_thread = std::thread::spawn(move || listener.accept().expect("accept the proxy"));
    let (server_connection, program_connection) = connect_test_socket_pair();
    let mut runtime = build_runtime();
    runtime
        .viewer_sockets
        .original_socket_by_variable
        .insert("SSH_AUTH_SOCK".to_string(), Some(socket_address.clone()));

    runtime.proxy_viewer_socket_connection(server_connection, "SSH_AUTH_SOCK");
    let target_connection = accept_thread.join().expect("the proxy connects");
    let (mut program_reader, mut program_writer) = program_connection.split_raw();
    let (mut target_reader, target_writer) = target_connection.split_raw();
    program_writer
        .write_all(b"ready")
        .expect("write the proxy readiness byte");
    let mut readiness = [0u8; 5];
    target_reader
        .read_exact(&mut readiness)
        .expect("the proxy relays the readiness byte");
    assert_eq!(&readiness, b"ready");

    runtime.stop_viewer_socket_listeners();

    let mut program_end = [0u8; 1];
    assert_eq!(
        program_reader
            .read(&mut program_end)
            .expect("read the program end"),
        0
    );
    let mut target_end = [0u8; 1];
    assert_eq!(
        target_reader
            .read(&mut target_end)
            .expect("read the target end"),
        0
    );
    drop(target_writer);
    let _ = std::fs::remove_file(&socket_address);
}

#[test]
fn a_late_viewer_socket_answer_tells_the_viewer_the_stream_ended() {
    let (mut runtime, client_id, _pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    while delivery_receiver.try_recv().is_ok() {}

    runtime.handle_viewer_socket_answer(client_id, 377, true);

    assert_eq!(
        delivery_receiver
            .try_recv()
            .expect("the late answer sends an End to the viewer"),
        Delivery::ViewerSocketFrame {
            viewer_socket_request_id: 377,
            frame: ViewerSocketFrame::End {
                viewer_socket_request_id: 377,
            },
        }
    );
}
