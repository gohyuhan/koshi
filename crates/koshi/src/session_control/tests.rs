//! Tests for ending the session `koshi kill-session` names, against stand-in
//! sessions.

use std::path::PathBuf;
use std::thread::JoinHandle;

use koshi_core::command::{CliExitCode, Command};
use koshi_core::discovery::SessionOverview;
use koshi_core::event::{Event, QuitCause};
use koshi_core::ids::{OwnedSessionId, SessionId};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::protocol::{ConnectionToken, IpcRequest, IpcRequestKind, IpcResult};
use koshi_ipc::transport::{Connection, Listener};

use super::*;
use koshi_test_support::fixtures::{
    build_accepted_hello_result, build_session_overview, send_ipc_reply,
};

fn build_test_runtime_directory(test_label: &str) -> PathBuf {
    #[cfg(unix)]
    let runtime_base_directory = PathBuf::from("/tmp");
    #[cfg(windows)]
    let runtime_base_directory = std::env::temp_dir();
    let runtime_directory =
        runtime_base_directory.join(format!("koshi-kill-{}-{test_label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&runtime_directory);
    std::fs::create_dir_all(&runtime_directory).expect("create runtime dir");
    runtime_directory
}

/// Answer the Hello numbered `hello_request_id` on `kill_connection`, answer
/// `kill_prepare_request` with `Prepared`, read the `Commit` that follows,
/// and answer it with a quit for [`QuitCause::Requested`].
///
/// # Panics
/// When `kill_prepare_request` is not a `Prepare` of a submitted
/// [`Command::KillSession`], or the next request is not a `Commit`.
fn answer_prepared_kill_session(
    kill_connection: &mut Connection,
    kill_prepare_request: IpcRequest,
) {
    let IpcRequestKind::Prepare(prepared_request_kind) = kill_prepare_request.request_kind else {
        panic!("expected a Prepare after the Hello");
    };
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = *prepared_request_kind
    else {
        panic!("expected a prepared submitted command");
    };
    assert_eq!(command_envelope.command, Command::KillSession);
    send_ipc_reply(
        kill_connection,
        kill_prepare_request.request_id,
        IpcResult::Prepared,
    );
    let kill_commit_request: IpcRequest = kill_connection.recv().expect("read kill commit");
    assert_eq!(kill_commit_request.request_kind, IpcRequestKind::Commit);
    send_ipc_reply(
        kill_connection,
        kill_commit_request.request_id,
        IpcResult::CommandResult(CommandResult::Ok {
            command_id: command_envelope.command_id,
            emitted_events: vec![Event::Quit(QuitCause::Requested)],
        }),
    );
}

fn serve_kill_session(
    runtime_directory: &Path,
    session_overview: SessionOverview,
) -> JoinHandle<()> {
    let session_id = session_overview.session.session_id;
    let socket_address = koshi_ipc::endpoint::compute_socket_address(runtime_directory, session_id);
    let connection_token = ConnectionToken::generate();
    let listener = Listener::bind(&socket_address).expect("stand-in session binds");
    EndpointFile {
        socket_address,
        connection_token: connection_token.clone(),
        process_id: std::process::id(),
    }
    .write_to_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    ))
    .expect("endpoint file written");

    std::thread::spawn(move || {
        let mut discovery_connection = listener.accept().expect("accept discovery");
        let hello_request: IpcRequest = discovery_connection.recv().expect("read discovery hello");
        assert_eq!(
            hello_request.request_kind,
            IpcRequestKind::build_hello_request(connection_token.clone())
        );
        send_ipc_reply(
            &mut discovery_connection,
            hello_request.request_id,
            build_accepted_hello_result(),
        );
        let discovery_request: IpcRequest =
            discovery_connection.recv().expect("read discovery request");
        assert_eq!(discovery_request.request_kind, IpcRequestKind::Discovery);
        send_ipc_reply(
            &mut discovery_connection,
            discovery_request.request_id,
            IpcResult::Overview(session_overview),
        );
        drop(discovery_connection);

        let mut kill_connection = listener.accept().expect("accept kill command");
        let kill_hello_request: IpcRequest = kill_connection.recv().expect("read kill hello");
        assert_eq!(
            kill_hello_request.request_kind,
            IpcRequestKind::build_hello_request(connection_token.clone())
        );
        send_ipc_reply(
            &mut kill_connection,
            kill_hello_request.request_id,
            build_accepted_hello_result(),
        );
        let kill_prepare_request: IpcRequest = kill_connection.recv().expect("read kill prepare");
        answer_prepared_kill_session(&mut kill_connection, kill_prepare_request);
    })
}

/// A stand-in session for `session_id` that serves one connection: a Hello,
/// then a `Prepare` of a submitted [`Command::KillSession`] and its `Commit`,
/// answered with [`QuitCause::Requested`]. Any other first request after the Hello, such as
/// a discovery request, panics the thread, and joining it raises that panic.
fn serve_kill_session_without_discovery(
    runtime_directory: &Path,
    session_id: SessionId,
) -> JoinHandle<()> {
    let socket_address = koshi_ipc::endpoint::compute_socket_address(runtime_directory, session_id);
    let connection_token = ConnectionToken::generate();
    let listener = Listener::bind(&socket_address).expect("stand-in session binds");
    EndpointFile {
        socket_address,
        connection_token: connection_token.clone(),
        process_id: std::process::id(),
    }
    .write_to_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    ))
    .expect("endpoint file written");

    std::thread::spawn(move || {
        let mut kill_connection = listener.accept().expect("accept kill command");
        let kill_hello_request: IpcRequest = kill_connection.recv().expect("read kill hello");
        assert_eq!(
            kill_hello_request.request_kind,
            IpcRequestKind::build_hello_request(connection_token.clone())
        );
        send_ipc_reply(
            &mut kill_connection,
            kill_hello_request.request_id,
            build_accepted_hello_result(),
        );
        let kill_prepare_request: IpcRequest = kill_connection.recv().expect("read kill prepare");
        answer_prepared_kill_session(&mut kill_connection, kill_prepare_request);
    })
}

#[test]
fn kill_by_name_submits_quit_to_that_session() {
    let runtime_directory = build_test_runtime_directory("named");
    let quiet_session_overview =
        build_session_overview("quiet-lake", SessionId::new(), &[], &[], &[]);
    let kill_server_thread = serve_kill_session(&runtime_directory, quiet_session_overview);

    let session_end_report = kill_session_in_runtime_directory(
        &runtime_directory,
        None,
        Some(&SessionReference::SessionName("quiet-lake".to_string())),
    )
    .expect("kill exchange succeeds");

    assert_eq!(
        session_end_report,
        SessionEndReport::Quit {
            stopped_process_count: 0
        }
    );
    kill_server_thread.join().expect("stand-in session exits");
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn kill_without_a_name_submits_quit_to_the_only_session() {
    let runtime_directory = build_test_runtime_directory("sole");
    let quiet_session_overview =
        build_session_overview("quiet-lake", SessionId::new(), &[], &[], &[]);
    let kill_server_thread = serve_kill_session(&runtime_directory, quiet_session_overview);

    let session_end_report = kill_session_in_runtime_directory(&runtime_directory, None, None)
        .expect("kill exchange succeeds");

    assert_eq!(
        session_end_report,
        SessionEndReport::Quit {
            stopped_process_count: 0
        }
    );
    kill_server_thread.join().expect("stand-in session exits");
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn kill_by_session_id_submits_quit_without_discovery() {
    let runtime_directory = build_test_runtime_directory("by-session-id");
    let session_id = SessionId::new();
    let kill_server_thread = serve_kill_session_without_discovery(&runtime_directory, session_id);

    let session_end_report = kill_session_in_runtime_directory(
        &runtime_directory,
        None,
        Some(&SessionReference::SessionId(session_id)),
    )
    .expect("kill exchange succeeds");

    assert_eq!(
        session_end_report,
        SessionEndReport::Quit {
            stopped_process_count: 0
        }
    );
    kill_server_thread
        .join()
        .expect("stand-in session saw no discovery");
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn kill_by_unknown_session_id_is_session_not_found() {
    let runtime_directory = build_test_runtime_directory("unknown-session-id");
    let session_id = SessionId::new();

    let kill_error = kill_session_in_runtime_directory(
        &runtime_directory,
        None,
        Some(&SessionReference::SessionId(session_id)),
    )
    .expect_err("nothing advertises that id");

    assert_eq!(CliExitCode::from(&kill_error), CliExitCode::SessionNotFound);
    let CliError::SessionNotFound { session_name } = kill_error else {
        panic!("expected SessionNotFound, got {kill_error:?}");
    };
    assert_eq!(session_name, session_id.to_string());
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn kill_by_owned_session_id_looks_in_that_users_folder_alone() {
    let runtime_directory = build_test_runtime_directory("owned-session-id");
    #[cfg(unix)]
    let other_user_id = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&runtime_directory)
            .expect("read the runtime directory")
            .uid()
            + 1
    };
    #[cfg(windows)]
    let other_user_id = 1001;
    let session_id = SessionId::new();
    EndpointFile {
        socket_address: koshi_ipc::endpoint::compute_socket_address(&runtime_directory, session_id),
        connection_token: ConnectionToken::generate(),
        process_id: std::process::id(),
    }
    .write_to_path(&EndpointFile::resolve_endpoint_file_path(
        &runtime_directory,
        session_id,
    ))
    .expect("endpoint file written");

    let kill_error = kill_session_in_runtime_directory(
        &runtime_directory,
        None,
        Some(&SessionReference::OwnedSessionId(OwnedSessionId {
            owner_user_id: other_user_id,
            session_id,
        })),
    )
    .expect_err("no folder of that user advertises the session");

    assert_eq!(CliExitCode::from(&kill_error), CliExitCode::SessionNotFound);
    let CliError::SessionNotFound { session_name } = kill_error else {
        panic!("expected SessionNotFound, got {kill_error:?}");
    };
    assert_eq!(session_name, format!("{other_user_id}/{session_id}"));
    let _ = std::fs::remove_dir_all(&runtime_directory);
}
