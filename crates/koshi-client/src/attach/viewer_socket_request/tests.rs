//! Viewer socket request handling on the viewer: refusal, sharing,
//! questions, byte relay, and revocation.

use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use koshi_core::ids::SessionId;
use koshi_ipc::endpoint::{compute_viewer_socket_address, resolve_forward_ssh_agent_lock_path};
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::IpcRequestKind;
use koshi_ipc::transport::{Connection, Listener};
use koshi_ipc::viewer_socket_stream::{decode_viewer_socket_frame, ViewerSocketFrame};

use super::*;
use crate::attach::remote_server_list_save::post_remote_server_list_save_failure;
use crate::attach::tests::{build_saved_remote_home, build_test_uplink, TestRemoteHome};
use crate::attach::{
    UplinkFrame, ViewerSocketByteBudget, ViewerSocketStreamCancellation,
    MAX_QUEUED_VIEWER_SOCKET_BYTE_COUNT,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_REMOTE_ADDRESS: &str = "viewer-socket-test.invalid:7654";

static NEXT_TEST_ENVIRONMENT_INDEX: AtomicU32 = AtomicU32::new(0);
static SSH_AUTH_SOCK_TEST_LOCK: Mutex<()> = Mutex::new(());

/// A local viewer socket listener and the environment variable that names it.
struct TestLocalViewerSocket {
    variable_name: String,
    runtime_directory: PathBuf,
    accepted_receiver: Receiver<Connection>,
    accept_thread: Option<JoinHandle<()>>,
}

impl TestLocalViewerSocket {
    /// Bind a new local socket named by a new environment variable.
    fn bind() -> Self {
        let test_index = NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed);
        let variable_name = format!("KVT{test_index}");
        Self::bind_with_variable_name(test_index, variable_name)
    }

    /// Bind a new local socket named by `variable_name`.
    fn bind_with_variable_name(test_index: u32, variable_name: String) -> Self {
        #[cfg(unix)]
        let runtime_directory = PathBuf::from(format!("/tmp/kv{}-{test_index}", process::id()));
        #[cfg(windows)]
        let runtime_directory =
            std::env::temp_dir().join(format!("kv{}-{test_index}", process::id()));
        let socket_address =
            compute_viewer_socket_address(&runtime_directory, SessionId::new(), &variable_name);
        fs::create_dir_all(&runtime_directory).expect("the test runtime folder is created");
        let listener = Listener::bind(&socket_address).expect("the test socket binds");
        let (accepted_sender, accepted_receiver) = mpsc::channel();
        let accept_thread = thread::spawn(move || {
            let accepted_connection = listener.accept().expect("a viewer connects");
            accepted_sender
                .send(accepted_connection)
                .expect("the test receives the connection");
        });
        #[cfg(windows)]
        let environment_value = format!(r"\\.\pipe\{socket_address}");
        #[cfg(unix)]
        let environment_value = socket_address;
        std::env::set_var(&variable_name, environment_value);
        TestLocalViewerSocket {
            variable_name,
            runtime_directory,
            accepted_receiver,
            accept_thread: Some(accept_thread),
        }
    }

    /// The connection the viewer opened after a request.
    fn receive_accepted_connection(&mut self) -> Connection {
        self.accept_thread
            .take()
            .expect("the accept thread has not been joined")
            .join()
            .expect("the accept thread finished");
        self.accepted_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("the viewer opened the local socket")
    }
}

impl Drop for TestLocalViewerSocket {
    fn drop(&mut self) {
        std::env::remove_var(&self.variable_name);
        let _ = fs::remove_dir_all(&self.runtime_directory);
    }
}

/// An uplink whose requests and binary frames all arrive on one receiver.
fn build_capturing_uplink() -> (Uplink, Receiver<UplinkFrame>) {
    let (unused_sender, _unused_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(unused_sender);
    let (frame_sender, frame_receiver) = mpsc::channel();
    let uplink_writer = uplink
        .uplink_writer
        .as_mut()
        .expect("the test uplink has a writer");
    uplink_writer.request_sender = frame_sender;
    uplink_writer.direct_request_sender = None;
    (uplink, frame_receiver)
}

/// Untag the next viewer socket answer `expected_request_id` carries.
fn receive_viewer_socket_answer(
    frame_receiver: &Receiver<UplinkFrame>,
    expected_request_id: u64,
) -> bool {
    let frame = frame_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the viewer answers the request");
    let UplinkFrame::Request(request) = frame else {
        panic!("the viewer sent a binary frame before the answer");
    };
    match Arc::unwrap_or_clone(request).request_kind {
        IpcRequestKind::ViewerSocketAnswer {
            viewer_socket_request_id,
            is_accepted,
        } => {
            assert_eq!(viewer_socket_request_id, expected_request_id);
            is_accepted
        }
        other => panic!("the viewer sent an unexpected request: {other:?}"),
    }
}

/// Decode the next binary viewer socket frame.
fn receive_viewer_socket_frame(frame_receiver: &Receiver<UplinkFrame>) -> ViewerSocketFrame {
    let frame = frame_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the viewer sends a socket frame");
    let UplinkFrame::ViewerSocketBinary {
        frame_head,
        frame_body,
        ..
    } = frame
    else {
        panic!("the viewer sent a request where a socket frame was expected");
    };
    let mut socket_frame_bytes = Vec::with_capacity(frame_head.len() + frame_body.len());
    socket_frame_bytes.extend_from_slice(&frame_head);
    socket_frame_bytes.extend_from_slice(&frame_body);
    decode_viewer_socket_frame(&socket_frame_bytes).expect("the viewer socket frame is valid")
}

/// The home of the server at [`TEST_REMOTE_ADDRESS`], which is saved there with
/// no name.
fn build_unnamed_remote_home() -> TestRemoteHome {
    build_saved_remote_home(None, &[TEST_REMOTE_ADDRESS], "ab")
}

/// Apply the result of one local socket connect from the attach loop.
fn deliver_local_connect_finished(
    viewer_socket_requests: &mut ViewerSocketRequests,
    uplink: &mut Uplink,
    incoming_receiver: &Receiver<Incoming>,
) {
    let incoming_event = incoming_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the local socket connect finishes");
    let Incoming::ViewerSocketLocalConnectFinished {
        connection_index,
        viewer_socket_request_id,
        local_connection_result,
    } = incoming_event
    else {
        panic!("the attach loop received a different event");
    };
    viewer_socket_requests.handle_local_socket_connect_finished(
        uplink,
        connection_index,
        viewer_socket_request_id,
        local_connection_result,
    );
}

/// Deliver the local socket connect result and the queued share-socket save
/// result, in either order. Returns the save failure, or `None` when saved.
fn deliver_local_connect_and_share_save_finished(
    viewer_socket_requests: &mut ViewerSocketRequests,
    uplink: &mut Uplink,
    incoming_receiver: &Receiver<Incoming>,
) -> Option<String> {
    let mut has_connected = false;
    let mut share_save_result: Option<Option<String>> = None;
    while !has_connected || share_save_result.is_none() {
        let incoming_event = incoming_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("the local connect and share save finish");
        match incoming_event {
            Incoming::ViewerSocketLocalConnectFinished {
                connection_index,
                viewer_socket_request_id,
                local_connection_result,
            } => {
                viewer_socket_requests.handle_local_socket_connect_finished(
                    uplink,
                    connection_index,
                    viewer_socket_request_id,
                    local_connection_result,
                );
                has_connected = true;
            }
            Incoming::RemoteServerListSaveFinished {
                list_key: RemoteServerListKey::ShareSockets,
                save_failure_detail,
            } => {
                share_save_result = Some(save_failure_detail);
            }
            _ => panic!("the local connect or share save emitted an unexpected event"),
        }
    }
    share_save_result.flatten()
}

/// Receive the next share-socket save result.
fn receive_share_save_finished(incoming_receiver: &Receiver<Incoming>) -> Option<String> {
    let incoming_event = incoming_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the share save finishes");
    let Incoming::RemoteServerListSaveFinished {
        list_key: RemoteServerListKey::ShareSockets,
        save_failure_detail,
    } = incoming_event
    else {
        panic!("the share save emitted an unexpected event");
    };
    save_failure_detail
}

/// Deliver incoming events until the local socket writer finished event is
/// applied.
fn deliver_local_socket_writer_finished(
    viewer_socket_requests: &mut ViewerSocketRequests,
    uplink: &mut Uplink,
    incoming_receiver: &Receiver<Incoming>,
) {
    loop {
        let incoming_event = incoming_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("the local socket writer finishes");
        match incoming_event {
            Incoming::ViewerSocketLocalWriterFinished {
                connection_index,
                viewer_socket_request_id,
            } => {
                viewer_socket_requests.handle_local_socket_writer_finished(
                    uplink,
                    connection_index,
                    viewer_socket_request_id,
                );
                return;
            }
            Incoming::ViewerSocketLocalEnded {
                connection_index,
                viewer_socket_request_id,
            } => {
                viewer_socket_requests.handle_local_socket_ended(
                    uplink,
                    connection_index,
                    viewer_socket_request_id,
                );
            }
            Incoming::ViewerSocketLocalConnectFinished {
                connection_index,
                viewer_socket_request_id,
                local_connection_result,
            } => {
                viewer_socket_requests.handle_local_socket_connect_finished(
                    uplink,
                    connection_index,
                    viewer_socket_request_id,
                    local_connection_result,
                );
            }
            _ => panic!("the local socket emitted an unexpected event"),
        }
    }
}

#[test]
fn a_request_without_a_local_socket_is_refused() {
    let variable_name = format!(
        "KVS{}",
        NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed)
    );
    std::env::remove_var(&variable_name);
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        11,
        PaneId::new(),
        variable_name,
    );
    assert!(!receive_viewer_socket_answer(&frame_receiver, 11));
    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
}

#[test]
fn a_server_that_may_not_act_on_this_machine_gets_no_socket_and_asks_nothing() {
    let local_viewer_socket = TestLocalViewerSocket::bind();
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = false;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        13,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );

    assert!(!receive_viewer_socket_answer(&frame_receiver, 13));
    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    assert!(viewer_socket_requests
        .pending_connect_by_request_id
        .is_empty());
}

#[test]
fn a_listed_share_socket_is_refused_when_another_machine_is_saved_at_the_address() {
    let local_viewer_socket = TestLocalViewerSocket::bind();
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    client.record_shared_viewer_socket(TEST_REMOTE_ADDRESS, &local_viewer_socket.variable_name);
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_saved_remote_home(None, &[TEST_REMOTE_ADDRESS], "cd").home,
        0,
        12,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );

    assert!(!receive_viewer_socket_answer(&frame_receiver, 12));
    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    assert!(viewer_socket_requests
        .pending_connect_by_request_id
        .is_empty());
}

#[test]
fn a_listed_share_socket_relays_bytes_in_both_directions() {
    let mut local_viewer_socket = TestLocalViewerSocket::bind();
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    client.record_shared_viewer_socket(TEST_REMOTE_ADDRESS, &local_viewer_socket.variable_name);
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        21,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    deliver_local_connect_finished(&mut viewer_socket_requests, &mut uplink, &incoming_receiver);
    assert!(receive_viewer_socket_answer(&frame_receiver, 21));
    let local_connection = local_viewer_socket.receive_accepted_connection();
    let (mut local_reader, mut local_writer) = local_connection.split_raw();

    local_writer
        .write_all(b"from local")
        .expect("the test writes local socket bytes");
    local_writer.flush().expect("the local bytes flush");
    let Incoming::ViewerSocketLocalBytes {
        connection_index,
        viewer_socket_request_id,
        bytes,
        byte_permit,
    } = incoming_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the local bytes arrive at the attach loop")
    else {
        panic!("the attach loop received a different event");
    };
    assert_eq!(connection_index, 0);
    assert_eq!(viewer_socket_request_id, 21);
    assert_eq!(bytes, b"from local");
    viewer_socket_requests.handle_local_socket_bytes(
        &mut uplink,
        connection_index,
        viewer_socket_request_id,
        bytes,
        byte_permit,
    );
    assert_eq!(
        receive_viewer_socket_frame(&frame_receiver),
        ViewerSocketFrame::Data {
            viewer_socket_request_id: 21,
            bytes: b"from local".to_vec(),
        }
    );

    viewer_socket_requests.handle_session_socket_frame(
        &mut uplink,
        &mut client,
        0,
        ViewerSocketFrame::Data {
            viewer_socket_request_id: 21,
            bytes: b"from the session".to_vec(),
        },
    );
    let local_reader_thread = thread::spawn(move || {
        let mut received_bytes = vec![0u8; b"from the session".len()];
        local_reader
            .read_exact(&mut received_bytes)
            .expect("the local socket receives the session bytes");
        let mut end_byte = [0u8; 1];
        let end_byte_count = local_reader
            .read(&mut end_byte)
            .expect("the local socket reports its end");
        (received_bytes, end_byte_count)
    });

    viewer_socket_requests.handle_session_socket_frame(
        &mut uplink,
        &mut client,
        0,
        ViewerSocketFrame::End {
            viewer_socket_request_id: 21,
        },
    );
    assert!(viewer_socket_requests
        .active_by_request_id
        .contains_key(&21));
    // The attach loop takes this event and drops the stream, which closes the
    // socket.
    deliver_local_socket_writer_finished(
        &mut viewer_socket_requests,
        &mut uplink,
        &incoming_receiver,
    );
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    let (received_bytes, end_byte_count) = local_reader_thread
        .join()
        .expect("the local reader thread finished");
    assert_eq!(received_bytes, b"from the session");
    assert_eq!(end_byte_count, 0);
}

#[test]
fn an_unlisted_socket_asks_then_always_shares_and_revocation_ends_the_stream() {
    let mut local_viewer_socket = TestLocalViewerSocket::bind();
    let config_directory = tempfile::tempdir().expect("create the config folder");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        Some(config_directory.path().to_path_buf()),
        None,
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        31,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    assert!(frame_receiver.try_recv().is_err());
    assert!(viewer_socket_requests
        .waiting_by_request_id
        .contains_key(&31));
    viewer_socket_requests.expire_viewer_socket_questions(
        &mut uplink,
        &mut client,
        Instant::now() + VIEWER_SOCKET_ANSWER_TIMEOUT + Duration::from_secs(1),
    );
    assert!(!receive_viewer_socket_answer(&frame_receiver, 31));

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        32,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    assert!(viewer_socket_requests
        .waiting_by_request_id
        .contains_key(&32));
    client
        .queued_viewer_socket_answers
        .push((32, ViewerSocketAnswer::AlwaysShareSocket));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);
    assert_eq!(
        deliver_local_connect_and_share_save_finished(
            &mut viewer_socket_requests,
            &mut uplink,
            &incoming_receiver,
        ),
        None
    );
    assert!(receive_viewer_socket_answer(&frame_receiver, 32));
    let local_connection = local_viewer_socket.receive_accepted_connection();
    let _local_connection_guard = local_connection;
    let config_text = fs::read_to_string(config_directory.path().join("koshi.kdl"))
        .expect("Always writes the viewer config");
    assert!(config_text.contains(&format!(
        "share-sockets \"{}\"",
        local_viewer_socket.variable_name
    )));
    assert!(client
        .get_client_config()
        .remote_servers
        .iter()
        .any(
            |remote_server| remote_server.server_reference == TEST_REMOTE_ADDRESS
                && remote_server
                    .share_sockets
                    .contains(&local_viewer_socket.variable_name)
        ));

    viewer_socket_requests.update_viewer_access(&mut uplink, &mut client, 0, false);
    assert_eq!(
        receive_viewer_socket_frame(&frame_receiver),
        ViewerSocketFrame::End {
            viewer_socket_request_id: 32,
        }
    );
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
}

#[test]
fn always_sharing_goes_into_the_block_that_names_the_second_address() {
    const SECOND_REMOTE_ADDRESS: &str = "viewer-socket-second.invalid:7654";
    let mut local_viewer_socket = TestLocalViewerSocket::bind();
    let config_directory = tempfile::tempdir().expect("create the config folder");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    client.record_shared_viewer_socket(SECOND_REMOTE_ADDRESS, "KOSHI_TEST_OTHER_SOCKET");
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        Some(config_directory.path().to_path_buf()),
        None,
        incoming_sender,
    );
    let remote_home =
        build_saved_remote_home(None, &[TEST_REMOTE_ADDRESS, SECOND_REMOTE_ADDRESS], "ab");

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &remote_home.home,
        0,
        33,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    client
        .queued_viewer_socket_answers
        .push((33, ViewerSocketAnswer::AlwaysShareSocket));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);
    assert_eq!(
        deliver_local_connect_and_share_save_finished(
            &mut viewer_socket_requests,
            &mut uplink,
            &incoming_receiver,
        ),
        None
    );
    assert!(receive_viewer_socket_answer(&frame_receiver, 33));
    let _local_connection_guard = local_viewer_socket.receive_accepted_connection();

    let config_text = fs::read_to_string(config_directory.path().join("koshi.kdl"))
        .expect("Always writes the viewer config");
    assert!(
        config_text.contains(&format!("remote-server \"{SECOND_REMOTE_ADDRESS}\"")),
        "{config_text}"
    );
    assert!(!config_text.contains(TEST_REMOTE_ADDRESS), "{config_text}");
    let shared_sockets_by_server: Vec<(&str, &[String])> = client
        .get_client_config()
        .remote_servers
        .iter()
        .map(|remote_server| {
            (
                remote_server.server_reference.as_str(),
                remote_server.share_sockets.as_slice(),
            )
        })
        .collect();
    assert_eq!(
        shared_sockets_by_server,
        vec![(
            SECOND_REMOTE_ADDRESS,
            [
                "KOSHI_TEST_OTHER_SOCKET".to_string(),
                local_viewer_socket.variable_name.clone(),
            ]
            .as_slice()
        )]
    );
}

#[test]
fn an_allow_once_answer_relays_without_persisting_and_asks_again() {
    let mut local_viewer_socket = TestLocalViewerSocket::bind();
    let config_directory = tempfile::tempdir().expect("create the config folder");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        Some(config_directory.path().to_path_buf()),
        None,
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        41,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    client
        .queued_viewer_socket_answers
        .push((41, ViewerSocketAnswer::AllowOnce));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);
    deliver_local_connect_finished(&mut viewer_socket_requests, &mut uplink, &incoming_receiver);
    assert!(receive_viewer_socket_answer(&frame_receiver, 41));
    let first_local_connection = local_viewer_socket.receive_accepted_connection();
    assert!(!config_directory.path().join("koshi.kdl").exists());
    assert!(client.get_client_config().remote_servers.is_empty());

    viewer_socket_requests.handle_session_socket_frame(
        &mut uplink,
        &mut client,
        0,
        ViewerSocketFrame::End {
            viewer_socket_request_id: 41,
        },
    );
    deliver_local_socket_writer_finished(
        &mut viewer_socket_requests,
        &mut uplink,
        &incoming_receiver,
    );
    drop(first_local_connection);
    assert!(viewer_socket_requests.active_by_request_id.is_empty());

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        42,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    assert!(viewer_socket_requests
        .waiting_by_request_id
        .contains_key(&42));
    assert!(frame_receiver.try_recv().is_err());
}

#[test]
fn a_deny_answer_refuses_without_an_active_stream() {
    let variable_name = format!(
        "KVD{}",
        NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed)
    );
    std::env::set_var(&variable_name, "/tmp/koshi-viewer-socket-missing");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        51,
        PaneId::new(),
        variable_name.clone(),
    );
    assert!(viewer_socket_requests
        .waiting_by_request_id
        .contains_key(&51));
    client
        .queued_viewer_socket_answers
        .push((51, ViewerSocketAnswer::DenyShareSocket));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);

    assert!(!receive_viewer_socket_answer(&frame_receiver, 51));
    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    std::env::remove_var(&variable_name);
}

#[test]
fn always_sharing_persists_when_the_local_socket_cannot_open() {
    let test_index = NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed);
    let variable_name = format!("KVA{test_index}");
    #[cfg(unix)]
    let missing_socket_address = format!("/tmp/kv-missing-{}-{test_index}", process::id());
    #[cfg(windows)]
    let missing_socket_address = format!(r"\\.\pipe\koshi-missing-{}-{test_index}", process::id());
    std::env::set_var(&variable_name, missing_socket_address);
    let config_directory = tempfile::tempdir().expect("create the config folder");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        Some(config_directory.path().to_path_buf()),
        None,
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        61,
        PaneId::new(),
        variable_name.clone(),
    );
    client
        .queued_viewer_socket_answers
        .push((61, ViewerSocketAnswer::AlwaysShareSocket));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);
    assert_eq!(
        deliver_local_connect_and_share_save_finished(
            &mut viewer_socket_requests,
            &mut uplink,
            &incoming_receiver,
        ),
        None
    );

    assert!(!receive_viewer_socket_answer(&frame_receiver, 61));
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    let config_text = fs::read_to_string(config_directory.path().join("koshi.kdl"))
        .expect("Always writes the viewer config");
    assert!(config_text.contains(&format!("share-sockets \"{variable_name}\"")));
    assert!(client
        .get_client_config()
        .remote_servers
        .iter()
        .any(
            |remote_server| remote_server.server_reference == TEST_REMOTE_ADDRESS
                && remote_server.share_sockets.contains(&variable_name)
        ));
    std::env::remove_var(&variable_name);
}

#[test]
fn always_sharing_persists_when_the_local_socket_environment_disappears() {
    let test_index = NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed);
    let variable_name = format!("KVB{test_index}");
    #[cfg(unix)]
    let socket_address = format!("/tmp/kv-missing-{}-{test_index}", process::id());
    #[cfg(windows)]
    let socket_address = format!(r"\\.\pipe\koshi-missing-{}-{test_index}", process::id());
    std::env::set_var(&variable_name, socket_address);
    let config_directory = tempfile::tempdir().expect("create the config folder");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        Some(config_directory.path().to_path_buf()),
        None,
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        71,
        PaneId::new(),
        variable_name.clone(),
    );
    assert!(viewer_socket_requests
        .waiting_by_request_id
        .contains_key(&71));
    std::env::remove_var(&variable_name);
    client
        .queued_viewer_socket_answers
        .push((71, ViewerSocketAnswer::AlwaysShareSocket));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);

    assert!(!receive_viewer_socket_answer(&frame_receiver, 71));
    assert_eq!(receive_share_save_finished(&incoming_receiver), None);
    let config_text = fs::read_to_string(config_directory.path().join("koshi.kdl"))
        .expect("Always writes the viewer config");
    assert!(config_text.contains(&format!("share-sockets \"{variable_name}\"")));
}

#[test]
fn a_connection_change_drops_waiting_and_active_streams_without_frames() {
    let mut local_viewer_socket = TestLocalViewerSocket::bind();
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    client.record_shared_viewer_socket(TEST_REMOTE_ADDRESS, &local_viewer_socket.variable_name);
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        81,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );
    deliver_local_connect_finished(&mut viewer_socket_requests, &mut uplink, &incoming_receiver);
    assert!(receive_viewer_socket_answer(&frame_receiver, 81));
    viewer_socket_requests.waiting_by_request_id.insert(
        82,
        WaitingViewerSocket {
            connection_index: 0,
            variable_name: local_viewer_socket.variable_name.clone(),
            server_reference: TEST_REMOTE_ADDRESS.to_string(),
            question_deadline: Instant::now() + VIEWER_SOCKET_ANSWER_TIMEOUT,
        },
    );
    viewer_socket_requests.pending_connect_by_request_id.insert(
        83,
        PendingViewerSocketConnect {
            connection_index: 0,
            forward_ssh_agent_server_reference: None,
        },
    );

    viewer_socket_requests.update_viewer_access(&mut uplink, &mut client, 1, false);

    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    assert!(viewer_socket_requests
        .pending_connect_by_request_id
        .is_empty());
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    let _local_connection = local_viewer_socket.receive_accepted_connection();
    assert!(frame_receiver
        .recv_timeout(Duration::from_millis(100))
        .is_err());
}

#[test]
fn a_stale_local_connect_result_leaves_a_newer_pending_connect() {
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.pending_connect_by_request_id.insert(
        91,
        PendingViewerSocketConnect {
            connection_index: 1,
            forward_ssh_agent_server_reference: None,
        },
    );

    viewer_socket_requests.handle_local_socket_connect_finished(
        &mut uplink,
        0,
        91,
        Err(IpcError::Disconnected),
    );

    assert_eq!(
        viewer_socket_requests
            .pending_connect_by_request_id
            .get(&91)
            .expect("the newer pending connect stays")
            .connection_index,
        1
    );
    assert!(frame_receiver.try_recv().is_err());
}

#[test]
fn a_program_that_ends_takes_the_question_about_its_socket_away() {
    let variable_name = format!(
        "KVE{}",
        NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed)
    );
    std::env::set_var(&variable_name, "/tmp/koshi-viewer-socket-missing");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        91,
        PaneId::new(),
        variable_name.clone(),
    );
    let count_questions = |client: &Client| {
        client
            .get_notification_history()
            .list_merged_entries()
            .count()
    };
    assert_eq!(count_questions(&client), 1);

    for (connection_index, question_count) in [(1, 1), (0, 0)] {
        viewer_socket_requests.handle_session_socket_frame(
            &mut uplink,
            &mut client,
            connection_index,
            ViewerSocketFrame::End {
                viewer_socket_request_id: 91,
            },
        );
        assert_eq!(count_questions(&client), question_count);
        assert_eq!(
            viewer_socket_requests.waiting_by_request_id.len(),
            question_count
        );
    }
    assert!(frame_receiver.try_recv().is_err());
    std::env::remove_var(&variable_name);
}

#[test]
fn a_duplicate_viewer_socket_request_id_keeps_the_waiting_question() {
    let variable_name = format!(
        "KVQ{}",
        NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed)
    );
    std::env::set_var(&variable_name, "/tmp/koshi-viewer-socket-missing");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        101,
        PaneId::new(),
        variable_name.clone(),
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        101,
        PaneId::new(),
        variable_name.clone(),
    );

    assert_eq!(viewer_socket_requests.waiting_by_request_id.len(), 1);
    assert_eq!(
        viewer_socket_requests
            .waiting_by_request_id
            .get(&101)
            .expect("the first waiting question stays")
            .variable_name,
        variable_name
    );
    assert!(frame_receiver.try_recv().is_err());
    std::env::remove_var(&variable_name);
}

#[test]
fn a_running_forward_ssh_agent_shares_ssh_auth_sock_without_a_question() {
    let _ssh_auth_sock_test_guard = SSH_AUTH_SOCK_TEST_LOCK
        .lock()
        .expect("the SSH_AUTH_SOCK test lock is not poisoned");
    let mut local_viewer_socket = TestLocalViewerSocket::bind_with_variable_name(
        NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed),
        "SSH_AUTH_SOCK".to_string(),
    );
    let runtime_directory = tempfile::tempdir().expect("create the runtime folder");
    let marker_path =
        resolve_forward_ssh_agent_lock_path(runtime_directory.path(), TEST_REMOTE_ADDRESS);
    let marker_file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&marker_path)
        .expect("create the marker file");
    marker_file.lock_shared().expect("hold the shared lock");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        None,
        Some(runtime_directory.path().to_path_buf()),
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        111,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );

    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    deliver_local_connect_finished(&mut viewer_socket_requests, &mut uplink, &incoming_receiver);
    assert!(receive_viewer_socket_answer(&frame_receiver, 111));
    let _local_connection = local_viewer_socket.receive_accepted_connection();
    drop(marker_file);
    viewer_socket_requests.expire_ended_forward_ssh_agent_streams(
        &mut uplink,
        Instant::now() + VIEWER_SOCKET_MARKER_CHECK_INTERVAL,
    );
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    assert_eq!(
        receive_viewer_socket_frame(&frame_receiver),
        ViewerSocketFrame::End {
            viewer_socket_request_id: 111,
        }
    );
}

#[test]
fn listed_ssh_auth_sock_sharing_stays_open_when_the_forward_ssh_agent_marker_stops() {
    let _ssh_auth_sock_test_guard = SSH_AUTH_SOCK_TEST_LOCK
        .lock()
        .expect("the SSH_AUTH_SOCK test lock is not poisoned");
    let mut local_viewer_socket = TestLocalViewerSocket::bind_with_variable_name(
        NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed),
        "SSH_AUTH_SOCK".to_string(),
    );
    let runtime_directory = tempfile::tempdir().expect("create the runtime folder");
    let marker_path =
        resolve_forward_ssh_agent_lock_path(runtime_directory.path(), TEST_REMOTE_ADDRESS);
    let marker_file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&marker_path)
        .expect("create the marker file");
    marker_file.lock_shared().expect("hold the shared lock");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    client.record_shared_viewer_socket(TEST_REMOTE_ADDRESS, "SSH_AUTH_SOCK");
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        None,
        Some(runtime_directory.path().to_path_buf()),
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        121,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );

    assert!(viewer_socket_requests.waiting_by_request_id.is_empty());
    deliver_local_connect_finished(&mut viewer_socket_requests, &mut uplink, &incoming_receiver);
    assert!(receive_viewer_socket_answer(&frame_receiver, 121));
    let _local_connection = local_viewer_socket.receive_accepted_connection();
    drop(marker_file);
    viewer_socket_requests.expire_ended_forward_ssh_agent_streams(
        &mut uplink,
        Instant::now() + VIEWER_SOCKET_MARKER_CHECK_INTERVAL,
    );
    assert!(viewer_socket_requests
        .active_by_request_id
        .contains_key(&121));
    assert!(frame_receiver.try_recv().is_err());
}

#[test]
fn a_running_forward_ssh_agent_does_not_share_another_variable() {
    let local_viewer_socket = TestLocalViewerSocket::bind();
    let runtime_directory = tempfile::tempdir().expect("create the runtime folder");
    let marker_path =
        resolve_forward_ssh_agent_lock_path(runtime_directory.path(), TEST_REMOTE_ADDRESS);
    let marker_file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&marker_path)
        .expect("create the marker file");
    marker_file.lock_shared().expect("hold the shared lock");
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(
        None,
        Some(runtime_directory.path().to_path_buf()),
        incoming_sender,
    );

    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        112,
        PaneId::new(),
        local_viewer_socket.variable_name.clone(),
    );

    assert!(viewer_socket_requests
        .waiting_by_request_id
        .contains_key(&112));
    assert!(viewer_socket_requests.active_by_request_id.is_empty());
    assert!(frame_receiver.try_recv().is_err());
    drop(marker_file);
}

#[test]
fn the_viewer_socket_byte_budget_waits_and_releases_after_the_frame_drops() {
    let byte_budget = Arc::new(ViewerSocketByteBudget::default());
    let holder_cancellation = ViewerSocketStreamCancellation::new(Arc::clone(&byte_budget));
    let chunk_count = MAX_QUEUED_VIEWER_SOCKET_BYTE_COUNT / MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT;
    let mut permits = Vec::new();
    for _ in 0..chunk_count {
        permits.push(
            holder_cancellation
                .acquire_byte_permit(MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT)
                .expect("room exists for every budgeted chunk"),
        );
    }
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    let queued_permit = permits.pop().expect("one permit is queued in a frame");
    uplink.send_viewer_socket_frame(
        ViewerSocketFrame::Data {
            viewer_socket_request_id: 211,
            bytes: b"queued".to_vec(),
        },
        Some(queued_permit),
    );
    let queued_frame = frame_receiver.recv().expect("the frame queues");
    let waiting_cancellation = Arc::new(ViewerSocketStreamCancellation::new(Arc::clone(
        &byte_budget,
    )));
    let (wait_finished_sender, wait_finished_receiver) = mpsc::channel();
    let waiting_thread = thread::spawn(move || {
        let permit = waiting_cancellation
            .acquire_byte_permit(MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT)
            .expect("the released frame returns room");
        wait_finished_sender
            .send(())
            .expect("the test observes the permit");
        permit
    });
    assert!(wait_finished_receiver
        .recv_timeout(Duration::from_millis(100))
        .is_err());
    drop(queued_frame);
    wait_finished_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the permit returns room when the frame drops");
    drop(waiting_thread.join().expect("the waiting reader finished"));
    drop(permits);
}

#[test]
fn a_cancelled_viewer_socket_stream_leaves_the_byte_budget_wait() {
    let byte_budget = Arc::new(ViewerSocketByteBudget::default());
    let holder_cancellation = ViewerSocketStreamCancellation::new(Arc::clone(&byte_budget));
    let chunk_count = MAX_QUEUED_VIEWER_SOCKET_BYTE_COUNT / MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT;
    let mut permits = Vec::new();
    for _ in 0..chunk_count {
        permits.push(
            holder_cancellation
                .acquire_byte_permit(MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT)
                .expect("room exists for every budgeted chunk"),
        );
    }
    let cancelled_cancellation = Arc::new(ViewerSocketStreamCancellation::new(Arc::clone(
        &byte_budget,
    )));
    let waiting_cancellation = Arc::clone(&cancelled_cancellation);
    let (wait_started_sender, wait_started_receiver) = mpsc::channel();
    let waiting_thread = thread::spawn(move || {
        wait_started_sender
            .send(())
            .expect("the test starts the wait");
        waiting_cancellation
            .acquire_byte_permit(MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT)
            .is_some()
    });
    wait_started_receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("the waiting thread starts");
    thread::sleep(Duration::from_millis(50));
    cancelled_cancellation.cancel();
    assert!(!waiting_thread.join().expect("the waiting reader finished"));
    drop(permits);
}

#[test]
fn always_sharing_reports_a_failed_share_sockets_save() {
    let test_index = NEXT_TEST_ENVIRONMENT_INDEX.fetch_add(1, Ordering::Relaxed);
    let variable_name = format!("KVF{test_index}");
    #[cfg(unix)]
    let missing_socket_address = format!("/tmp/kv-missing-{}-{test_index}", process::id());
    #[cfg(windows)]
    let missing_socket_address = format!(r"\\.\pipe\koshi-missing-{}-{test_index}", process::id());
    std::env::set_var(&variable_name, missing_socket_address);
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    uplink.sent_viewer_consent.can_server_act_on_viewer = true;
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.take_viewer_socket_request(
        &mut uplink,
        &mut client,
        &build_unnamed_remote_home().home,
        0,
        221,
        PaneId::new(),
        variable_name.clone(),
    );
    client
        .queued_viewer_socket_answers
        .push((221, ViewerSocketAnswer::AlwaysShareSocket));
    viewer_socket_requests.apply_viewer_socket_answers(&mut uplink, &mut client);
    let mut share_socket_save_failure_detail = None;
    let mut has_connect_finished = false;
    while share_socket_save_failure_detail.is_none() || !has_connect_finished {
        let incoming_event = incoming_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("the failed save and refused connect report");
        match incoming_event {
            Incoming::RemoteServerListSaveFinished {
                list_key,
                save_failure_detail,
            } => {
                assert_eq!(list_key, RemoteServerListKey::ShareSockets);
                post_remote_server_list_save_failure(
                    &mut client,
                    list_key,
                    save_failure_detail.as_deref(),
                );
                share_socket_save_failure_detail = save_failure_detail;
            }
            Incoming::ViewerSocketLocalConnectFinished {
                connection_index,
                viewer_socket_request_id,
                local_connection_result,
            } => {
                viewer_socket_requests.handle_local_socket_connect_finished(
                    &mut uplink,
                    connection_index,
                    viewer_socket_request_id,
                    local_connection_result,
                );
                has_connect_finished = true;
            }
            _ => panic!("an unexpected event arrived while waiting for the save"),
        }
    }
    assert!(!receive_viewer_socket_answer(&frame_receiver, 221));
    assert_eq!(
        share_socket_save_failure_detail.as_deref(),
        Some("this machine has no config folder")
    );
    assert!(client
        .get_notification_history()
        .list_merged_entries()
        .any(|notification_entry| {
            notification_entry.severity == koshi_core::notification::NotificationSeverity::Warning
                && notification_entry.text
                    == "share-sockets was not saved: this machine has no config folder."
        }));
    std::env::remove_var(&variable_name);
}

#[test]
fn a_session_end_drops_a_pending_local_socket_connect() {
    let (mut uplink, frame_receiver) = build_capturing_uplink();
    let mut client = crate::tests::build_test_client();
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(16);
    let mut viewer_socket_requests = ViewerSocketRequests::new(None, None, incoming_sender);
    viewer_socket_requests.pending_connect_by_request_id.insert(
        231,
        PendingViewerSocketConnect {
            connection_index: 1,
            forward_ssh_agent_server_reference: None,
        },
    );

    viewer_socket_requests.handle_session_socket_frame(
        &mut uplink,
        &mut client,
        0,
        ViewerSocketFrame::End {
            viewer_socket_request_id: 231,
        },
    );
    assert_eq!(
        viewer_socket_requests
            .pending_connect_by_request_id
            .get(&231)
            .expect("an End from another connection leaves the connect")
            .connection_index,
        1
    );
    assert!(frame_receiver.try_recv().is_err());

    viewer_socket_requests.handle_session_socket_frame(
        &mut uplink,
        &mut client,
        1,
        ViewerSocketFrame::End {
            viewer_socket_request_id: 231,
        },
    );
    assert!(viewer_socket_requests
        .pending_connect_by_request_id
        .is_empty());
    assert!(!receive_viewer_socket_answer(&frame_receiver, 231));
}
