//! `koshi download --remote` and `koshi upload --remote` against a router
//! that serves remote clients on a loopback port, and the refusals of both
//! verbs.
//!
//! The router runs under one test home and starts one session. The verbs run
//! under a second test home, which holds the server saved as `desk`. Every path is absolute, so no path depends on
//! the home folder of the session. No connection leaves this machine.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use koshi_core::command::CliExitCode;
use koshi_ipc::protocol::{ConnectionToken, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind, IpcResponse, RemoteCaller};
use koshi_ipc::remote_servers::{
    resolve_server_store_path, SavedServer, ServerAddresses, ServerStore,
};
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::{
    RemoteClientFrame, RemoteServerFrame, RemoteSessionListing, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult, SessionSelector};
use koshi_ipc::tls::{connect_first_tls_stream, ReachedTlsStream};
use koshi_ipc::transfer::{DownloadOfferUpdate, TransferId};
use koshi_ipc::transport::Connection;
use koshi_link::download_offer_client::{
    open_download_offer, DownloadOfferAnswer, DownloadOfferConnection,
};
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client::fetch_session_overview_from_endpoint;
use koshi_link::remote_client::{
    attach_remote_session, connect_remote_server, open_ticket_transfer_connection,
    read_forwarded_hello_answer, SavedServerHandle,
};

use common::session_connection::{
    attach_client_on_connection, read_offer_update_within_wait, wait_for_session_connection,
};
use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory, create_session,
    grant_device_access, resolve_data_directory_under_home, resolve_runtime_directory_under_home,
    send_router_request, spawn_stand_in_remote_server, start_router_with_remote_access,
    write_saved_server_store, RunningRouter, RunningSessions,
};

/// One router with remote access on and one running session.
struct SharedSession {
    /// The session's processes, ended when the test ends, before the router.
    _session_processes: RunningSessions,
    /// The router serving the session and the remote listener.
    _router: RunningRouter,
    /// A connection to the router, for grants.
    router_connection: Connection,
    /// Where the remote listener serves.
    listener_address: SocketAddr,
    /// The fingerprint of the certificate the listener presents.
    certificate_fingerprint: String,
    /// The id of the running session.
    session_id: koshi_core::ids::SessionId,
    /// The test home the router and the session run under.
    server_home_directory: tempfile::TempDir,
}

/// Start a router with remote access on under a new test home, and one
/// session.
fn start_shared_session() -> SharedSession {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(server_home_directory.path(), &runtime_directory, "");
    let created_session = create_session(&mut router_connection);
    let session_id = created_session.session_id;
    SharedSession {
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

/// Let the device `viewer` in on `scope`, and hand back its secret.
fn grant_token(router_connection: &mut Connection, scope: TokenScope) -> ConnectionToken {
    grant_device_access(router_connection, "viewer", scope, None)
}

/// Run `koshi <verb_arguments> --remote desk` under `viewer_home_directory`, which
/// holds the server of `shared_session` saved as `desk` with `connection_token`.
fn run_remote_verb(
    viewer_home_directory: &Path,
    shared_session: &SharedSession,
    connection_token: &ConnectionToken,
    verb_arguments: &[&str],
) -> Output {
    write_saved_server_store(
        viewer_home_directory,
        vec![SavedServer {
            connection_token: connection_token.clone(),
            ..build_saved_server(
                "desk",
                shared_session.listener_address.to_string(),
                Some(shared_session.certificate_fingerprint.clone()),
            )
        }],
    );
    build_koshi_command_under_home(viewer_home_directory)
        .args(verb_arguments)
        .args(["--remote", "desk"])
        .output()
        .expect("the koshi binary runs")
}

/// Write `file_bytes` to `file_name` in a new `served` folder under the server
/// home, and hand back the file's absolute path as text.
fn write_served_file(shared_session: &SharedSession, file_name: &str, file_bytes: &[u8]) -> String {
    let served_directory = shared_session.server_home_directory.path().join("served");
    fs::create_dir_all(&served_directory).expect("the served folder is created");
    let served_path = served_directory.join(file_name);
    fs::write(&served_path, file_bytes).expect("the served file is written");
    served_path
        .into_os_string()
        .into_string()
        .expect("the test path is UTF-8")
}

/// A new, empty `received` folder under `viewer_home_directory`.
fn create_received_directory(viewer_home_directory: &Path) -> PathBuf {
    let received_directory = viewer_home_directory.join("received");
    fs::create_dir_all(&received_directory).expect("the received folder is created");
    received_directory
}

#[test]
fn download_remote_copies_a_server_file_into_the_folder_to_names_and_prints_its_path() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let served_path = write_served_file(&shared_session, "report.txt", b"report bytes");
    let viewer_home_directory = build_short_test_directory();
    let received_directory = create_received_directory(viewer_home_directory.path());

    let download_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &[
            "download",
            &served_path,
            "--to",
            received_directory.to_str().expect("the test path is UTF-8"),
        ],
    );

    let received_path = received_directory.join("report.txt");
    assert_eq!(String::from_utf8_lossy(&download_output.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&download_output.stdout),
        format!("{}\n", received_path.display())
    );
    assert_eq!(download_output.status.code(), Some(0));
    assert_eq!(
        fs::read(&received_path).expect("the copy is written"),
        b"report bytes"
    );
    assert_eq!(
        fs::read_dir(&received_directory)
            .expect("the received folder is read")
            .count(),
        1
    );
}

/// No `user-dirs.dirs` stands under the home folder of the viewer. Windows is
/// left out: its download folder does not follow the home folder of the test.
#[cfg(unix)]
#[test]
fn download_remote_with_no_folder_named_saves_in_downloads_of_the_home_folder() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let served_path = write_served_file(&shared_session, "report.txt", b"report bytes");
    let viewer_home_directory = build_short_test_directory();

    let download_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &["download", &served_path],
    );

    let received_path = viewer_home_directory
        .path()
        .join("Downloads")
        .join("report.txt");
    assert_eq!(String::from_utf8_lossy(&download_output.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&download_output.stdout),
        format!("{}\n", received_path.display())
    );
    assert_eq!(download_output.status.code(), Some(0));
    assert_eq!(
        fs::read(&received_path).expect("the copy is written"),
        b"report bytes"
    );
}

#[test]
fn download_remote_refuses_a_taken_name_and_replaces_it_with_replace() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let served_path = write_served_file(&shared_session, "report.txt", b"new bytes");
    let viewer_home_directory = build_short_test_directory();
    let received_directory = create_received_directory(viewer_home_directory.path());
    let received_path = received_directory.join("report.txt");
    fs::write(&received_path, b"old bytes").expect("the old file is written");
    let received_directory_text = received_directory.to_str().expect("the test path is UTF-8");

    let refused_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &["download", &served_path, "--to", received_directory_text],
    );
    assert_eq!(
        String::from_utf8_lossy(&refused_output.stderr),
        format!(
            "koshi: {} exists; add --replace to replace it\n",
            received_path.display()
        )
    );
    assert_eq!(String::from_utf8_lossy(&refused_output.stdout), "");
    assert_eq!(
        refused_output.status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        fs::read(&received_path).expect("the old file stays"),
        b"old bytes"
    );

    let replaced_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &[
            "download",
            &served_path,
            "--to",
            received_directory_text,
            "--replace",
        ],
    );
    assert_eq!(String::from_utf8_lossy(&replaced_output.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&replaced_output.stdout),
        format!("{}\n", received_path.display())
    );
    assert_eq!(replaced_output.status.code(), Some(0));
    assert_eq!(
        fs::read(&received_path).expect("the copy is written"),
        b"new bytes"
    );
}

#[test]
fn upload_remote_copies_a_local_file_into_the_uploads_folder_and_prints_its_path() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let viewer_home_directory = build_short_test_directory();
    let local_path = viewer_home_directory.path().join("shot.png");
    fs::write(&local_path, b"shot bytes").expect("the local file is written");

    let upload_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &[
            "upload",
            local_path.to_str().expect("the test path is UTF-8"),
        ],
    );

    assert_eq!(String::from_utf8_lossy(&upload_output.stderr), "");
    assert_eq!(upload_output.status.code(), Some(0));
    let upload_stdout = String::from_utf8_lossy(&upload_output.stdout).into_owned();
    let remote_paths: Vec<&str> = upload_stdout.lines().collect();
    assert_eq!(
        remote_paths.len(),
        1,
        "one path per entry: {upload_stdout:?}"
    );
    let remote_path = Path::new(remote_paths[0]);
    assert_eq!(remote_path.file_name(), Some("shot.png".as_ref()));
    assert!(
        fs::canonicalize(remote_path)
            .expect("the copy exists")
            .starts_with(
                fs::canonicalize(shared_session.server_home_directory.path())
                    .expect("the server home exists")
            ),
        "the copy lands under the server home: {remote_path:?}"
    );
    assert_eq!(
        fs::read(remote_path).expect("the copy is written"),
        b"shot bytes"
    );
}

#[test]
fn a_saved_server_whose_first_address_is_dead_downloads_through_the_second_and_starts_there_next() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let served_path = write_served_file(&shared_session, "report.txt", b"report bytes");
    let viewer_home_directory = build_short_test_directory();
    let received_directory = create_received_directory(viewer_home_directory.path());
    let listener_address = shared_session.listener_address.to_string();
    let saved_server = SavedServer {
        server_addresses: ServerAddresses::try_from(vec![
            "127.0.0.1:1".to_string(),
            listener_address.clone(),
        ])
        .expect("two addresses"),
        connection_token,
        ..build_saved_server(
            "desk",
            listener_address.clone(),
            Some(shared_session.certificate_fingerprint.clone()),
        )
    };
    write_saved_server_store(viewer_home_directory.path(), vec![saved_server.clone()]);

    let download_output = build_koshi_command_under_home(viewer_home_directory.path())
        .args(["download", &served_path, "--remote", "desk", "--to"])
        .arg(&received_directory)
        .output()
        .expect("the koshi binary runs");

    let received_path = received_directory.join("report.txt");
    assert_eq!(String::from_utf8_lossy(&download_output.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&download_output.stdout),
        format!("{}\n", received_path.display())
    );
    assert_eq!(download_output.status.code(), Some(0));
    assert_eq!(
        fs::read(&received_path).expect("the copy is written"),
        b"report bytes"
    );
    let stored_server = ServerStore::load_server_store_from_path(&resolve_server_store_path(
        &resolve_data_directory_under_home(viewer_home_directory.path()),
    ))
    .expect("the saved-server store is read")
    .saved_servers
    .remove(0);
    assert_eq!(
        stored_server.server_addresses,
        saved_server.server_addresses
    );
    assert_eq!(
        stored_server.list_addresses_in_dial_order(),
        vec![listener_address, "127.0.0.1:1".to_string()]
    );
}

#[test]
fn a_ticket_transfer_that_dials_past_a_dead_address_saves_the_one_it_reached() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let listener_address = shared_session.listener_address.to_string();
    let session_selector = SessionSelector::SessionId(shared_session.session_id);
    let link_timeout = Duration::from_secs(30);
    let remote_link = connect_remote_server(
        std::slice::from_ref(&listener_address),
        &connection_token,
        "desk",
        &shared_session.certificate_fingerprint,
        None,
        Duration::from_secs(10),
        Some(Duration::from_secs(10)),
        None,
        || {},
    )
    .expect("the router admits the token");
    let (mut attach_frame_reader, _attach_frame_writer) =
        attach_remote_session(remote_link, session_selector.clone(), link_timeout)
            .expect("the attach goes out");
    let transfer_ticket = read_forwarded_hello_answer(
        &mut attach_frame_reader,
        &listener_address,
        &session_selector,
    )
    .expect("the session answers the attach")
    .transfer_ticket
    .expect("the attach gets a transfer ticket");
    let viewer_data_directory = build_short_test_directory();
    let server_addresses =
        ServerAddresses::try_from(vec!["127.0.0.1:1".to_string(), listener_address.clone()])
            .expect("two addresses");
    let saved_server_store_path = resolve_server_store_path(viewer_data_directory.path());
    ServerStore {
        saved_servers: vec![SavedServer {
            server_addresses: server_addresses.clone(),
            ..build_saved_server(
                "desk",
                listener_address.clone(),
                Some(shared_session.certificate_fingerprint.clone()),
            )
        }],
        ..ServerStore::new()
    }
    .write_server_store_to_path(&saved_server_store_path)
    .expect("the saved-server store is written");

    let _transfer_connection = open_ticket_transfer_connection(
        &SavedServerHandle::from_store_directory(
            viewer_data_directory.path().to_path_buf(),
            server_addresses,
            None,
        ),
        &session_selector,
        &transfer_ticket,
        link_timeout,
        None,
        |_| {},
    )
    .expect("the ticket is admitted at the second address");

    let stored_server = ServerStore::load_server_store_from_path(&saved_server_store_path)
        .expect("the saved-server store is read")
        .saved_servers
        .remove(0);
    assert_eq!(stored_server.last_reached_address, Some(listener_address));
}

#[test]
fn a_token_for_one_session_is_refused_by_both_verbs_with_the_scope_reason() {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(
        &mut shared_session.router_connection,
        TokenScope::Session(shared_session.session_id),
    );
    let served_path = write_served_file(&shared_session, "report.txt", b"report bytes");
    let viewer_home_directory = build_short_test_directory();
    let received_directory = create_received_directory(viewer_home_directory.path());
    let local_path = viewer_home_directory.path().join("shot.png");
    fs::write(&local_path, b"shot bytes").expect("the local file is written");

    let download_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &[
            "download",
            &served_path,
            "--to",
            received_directory.to_str().expect("the test path is UTF-8"),
        ],
    );
    let upload_output = run_remote_verb(
        viewer_home_directory.path(),
        &shared_session,
        &connection_token,
        &[
            "upload",
            local_path.to_str().expect("the test path is UTF-8"),
        ],
    );

    assert_eq!(
        String::from_utf8_lossy(&download_output.stderr),
        "koshi: this token reaches one session; koshi download --remote needs a token for the \
         whole machine\n"
    );
    assert_eq!(String::from_utf8_lossy(&download_output.stdout), "");
    assert_eq!(
        download_output.status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        fs::read_dir(&received_directory)
            .expect("the received folder is read")
            .count(),
        0
    );
    assert_eq!(
        String::from_utf8_lossy(&upload_output.stderr),
        "koshi: this token reaches one session; koshi upload --remote needs a token for the \
         whole machine\n"
    );
    assert_eq!(String::from_utf8_lossy(&upload_output.stdout), "");
    assert_eq!(
        upload_output.status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
}

#[test]
fn download_remote_from_a_server_that_lists_no_session_is_refused_naming_the_server() {
    let (server_address, certificate_fingerprint) = spawn_stand_in_remote_server(vec![
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        },
        RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: Vec::new(),
            has_whole_machine_grant: true,
            unanswered_session_count: 0,
        }),
    ]);
    let viewer_home_directory = build_short_test_directory();
    write_saved_server_store(
        viewer_home_directory.path(),
        vec![build_saved_server(
            "desk",
            server_address,
            Some(certificate_fingerprint),
        )],
    );

    let download_output = build_koshi_command_under_home(viewer_home_directory.path())
        .args([
            "download",
            "/home/user/report.txt",
            "--to",
            viewer_home_directory
                .path()
                .to_str()
                .expect("the test path is UTF-8"),
            "--remote",
            "desk",
        ])
        .output()
        .expect("the koshi binary runs");

    assert_eq!(
        String::from_utf8_lossy(&download_output.stderr),
        "koshi: desk runs no session; run `koshi` on desk to start one, then `koshi join --remote desk` \
         here to open it\n"
    );
    assert_eq!(String::from_utf8_lossy(&download_output.stdout), "");
    assert_eq!(
        download_output.status.code(),
        Some(CliExitCode::SessionNotFound.get_exit_code())
    );
}

#[test]
fn upload_without_remote_is_refused_naming_the_drop() {
    let viewer_home_directory = build_short_test_directory();
    let local_path = viewer_home_directory.path().join("shot.png");
    fs::write(&local_path, b"shot bytes").expect("the local file is written");

    let upload_output = build_koshi_command_under_home(viewer_home_directory.path())
        .args([
            "upload",
            local_path.to_str().expect("the test path is UTF-8"),
        ])
        .output()
        .expect("the koshi binary runs");

    assert_eq!(
        String::from_utf8_lossy(&upload_output.stderr),
        "koshi: invalid arguments: koshi upload needs --remote; to send a file into a pane, drop it on the window\n"
    );
    assert_eq!(String::from_utf8_lossy(&upload_output.stdout), "");
    assert_eq!(
        upload_output.status.code(),
        Some(CliExitCode::UsageOrConfig.get_exit_code())
    );
}

#[test]
fn download_outside_a_pane_without_remote_is_refused_naming_remote() {
    let viewer_home_directory = build_short_test_directory();
    let local_path = viewer_home_directory.path().join("report.txt");
    fs::write(&local_path, b"report bytes").expect("the local file is written");

    let download_output = build_koshi_command_under_home(viewer_home_directory.path())
        .args([
            "download",
            local_path.to_str().expect("the test path is UTF-8"),
        ])
        .output()
        .expect("the koshi binary runs");

    assert_eq!(
        String::from_utf8_lossy(&download_output.stderr),
        "koshi: invalid arguments: koshi download runs in a koshi pane; to download from a server, add --remote \
         <server>\n"
    );
    assert_eq!(String::from_utf8_lossy(&download_output.stdout), "");
    assert_eq!(
        download_output.status.code(),
        Some(CliExitCode::UsageOrConfig.get_exit_code())
    );
}

/// Open a TLS connection to the listener of `shared_session`, send
/// `opening_frame` as one length-prefixed JSON frame, and hand back every byte
/// the listener writes before it closes the connection.
fn read_answer_bytes_to(
    shared_session: &SharedSession,
    opening_frame: &RemoteClientFrame,
) -> Vec<u8> {
    let ReachedTlsStream {
        mut tls_reader,
        mut tls_writer,
        ..
    } = connect_first_tls_stream(
        &[shared_session.listener_address.to_string()],
        &shared_session.certificate_fingerprint,
        Duration::from_secs(10),
    )
    .expect("the listener accepts the connection");
    let frame_payload = serde_json::to_vec(opening_frame).expect("the frame encodes");
    let frame_length = u32::try_from(frame_payload.len()).expect("the frame fits a u32 length");
    tls_writer
        .write_all(&frame_length.to_be_bytes())
        .expect("write the frame length");
    tls_writer
        .write_all(&frame_payload)
        .expect("write the frame");
    tls_writer.flush().expect("flush the frame");
    let mut answer_bytes = Vec::new();
    let mut read_buffer = [0u8; 4096];
    loop {
        match tls_reader.read(&mut read_buffer) {
            Ok(0) | Err(_) => return answer_bytes,
            Ok(read_byte_count) => answer_bytes.extend_from_slice(&read_buffer[..read_byte_count]),
        }
    }
}

#[test]
fn an_unknown_transfer_ticket_and_an_unknown_secret_get_byte_equal_refusals() {
    let shared_session = start_shared_session();

    let secret_refusal_bytes = read_answer_bytes_to(
        &shared_session,
        &RemoteClientFrame::Hello {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            connection_token: ConnectionToken::generate(),
        },
    );
    let ticket_refusal_bytes = read_answer_bytes_to(
        &shared_session,
        &RemoteClientFrame::TransferHello {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            transfer_ticket: ConnectionToken::generate(),
        },
    );

    let refusal_payload = serde_json::to_vec(&RemoteServerFrame::Refused {
        message: koshi_ipc::remote_wire::REMOTE_REFUSED.to_string(),
        remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
        server_remote_protocol_versions: None,
    })
    .expect("the refusal encodes");
    let mut expected_refusal_bytes = u32::try_from(refusal_payload.len())
        .expect("the refusal fits a u32 length")
        .to_be_bytes()
        .to_vec();
    expected_refusal_bytes.extend(refusal_payload);
    assert_eq!(secret_refusal_bytes, expected_refusal_bytes);
    assert_eq!(ticket_refusal_bytes, expected_refusal_bytes);
}

/// A shared session that let the device `viewer` in on the whole machine, the
/// secret of that device, and the `koshi download` connection of an offer to its
/// terminal whose link dropped, after it read `ReceiverAway`.
fn offer_download_to_a_terminal_whose_link_dropped(
) -> (SharedSession, ConnectionToken, DownloadOfferConnection) {
    let mut shared_session = start_shared_session();
    let connection_token = grant_token(&mut shared_session.router_connection, TokenScope::HostWide);
    let runtime_directory =
        resolve_runtime_directory_under_home(shared_session.server_home_directory.path());
    let (_control_connection, endpoint_file) =
        wait_for_session_connection(&runtime_directory, shared_session.session_id);
    let mut viewer_connection =
        Connection::connect(&endpoint_file.socket_address).expect("connect to the session");
    viewer_connection
        .send(&IpcRequest {
            request_id: 1,
            request_kind: IpcRequestKind::Hello {
                minimum_protocol_version: MIN_PROTOCOL_VERSION,
                maximum_protocol_version: PROTOCOL_VERSION,
                connection_token: endpoint_file.connection_token.clone(),
                remote_caller: Some(RemoteCaller {
                    granted_identity: "viewer".to_string(),
                    grant_token_hash: hash_connection_token(&connection_token),
                    has_whole_machine_grant: true,
                    transfer_ticket: Some(ConnectionToken::from_secret("viewer-ticket")),
                    grant_expires_at: None,
                }),
            },
        })
        .expect("send the Hello");
    let _: IpcResponse = viewer_connection.recv().expect("the Hello is answered");
    let viewer_client_id =
        attach_client_on_connection(&mut viewer_connection, shared_session.session_id);
    let pane_id =
        fetch_session_overview_from_endpoint(&endpoint_file, shared_session.session_id, None)
            .expect("the session describes itself")
            .panes[0]
            .pane_id;
    let served_path = write_served_file(&shared_session, "report.txt", b"report");
    let offer_answer = open_download_offer(
        &runtime_directory,
        &InSessionContext {
            session_id: shared_session.session_id,
            client_id: None,
            pane_id,
        },
        TransferId::from_bytes([5; 32]),
        &[served_path],
        Some(viewer_client_id),
    )
    .expect("the session answers the offer");
    let DownloadOfferAnswer::Offered {
        offer_connection, ..
    } = offer_answer
    else {
        panic!("the offer is taken");
    };

    drop(viewer_connection);

    let (offer_connection, offer_update) = read_offer_update_within_wait(offer_connection);
    assert_eq!(offer_update, DownloadOfferUpdate::ReceiverAway);
    (shared_session, connection_token, offer_connection)
}

#[test]
fn a_revoke_ends_the_pane_download_offered_to_a_terminal_whose_link_dropped() {
    let (mut shared_session, _, offer_connection) =
        offer_download_to_a_terminal_whose_link_dropped();

    let RouterResult::Revoked(revoked_scopes) = send_router_request(
        &mut shared_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    ) else {
        panic!("the revoke is answered Revoked");
    };
    assert_eq!(revoked_scopes, vec![TokenScope::HostWide]);

    let (_, offer_update) = read_offer_update_within_wait(offer_connection);
    assert_eq!(offer_update, DownloadOfferUpdate::ReceiverLeft);
}

#[test]
fn a_device_that_joins_again_ends_the_pane_download_offered_to_its_terminal_whose_link_dropped() {
    let (mut shared_session, connection_token, offer_connection) =
        offer_download_to_a_terminal_whose_link_dropped();

    grant_device_access(
        &mut shared_session.router_connection,
        "viewer",
        TokenScope::HostWide,
        Some(&connection_token),
    );

    let (_, offer_update) = read_offer_update_within_wait(offer_connection);
    assert_eq!(offer_update, DownloadOfferUpdate::ReceiverLeft);
}
