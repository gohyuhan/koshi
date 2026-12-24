//! What an attached client sees when its session server ends.
//!
//! A real session server runs as its own process. The test joins it — Hello
//! then Attach on one connection — and reads the event stream after the server
//! ends:
//!
//! - A killed server writes no frame, and the read fails with `ipc peer
//!   disconnected`. A `koshi attach` client prints `the session ended
//!   unexpectedly` and exits with the runtime-action code.
//! - A session that `koshi kill-session` ends writes [`SessionEvent::Quit`] on
//!   every attached stream.
//! - A `koshi detach --all` ends a `koshi attach` client with exit code `0`.
//! - With `auto-close-session #true`, the session server process ends when its
//!   last client leaves. With the default, it keeps running.
//! - A `koshi attach` client on a terminal ignores `SIGTSTP`, `SIGTTIN` and
//!   `SIGTTOU`. When it gets `SIGTERM`, it writes the terminal mode cleanup
//!   last, then ends by `SIGTERM`.
//!
//! Each test serves its own temporary runtime directory, and starts every
//! `koshi` process under its own temporary home. The tests that start `koshi
//! attach` or write a `koshi.kdl` run on Unix only.

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use koshi_core::command::CliExitCode;
use koshi_core::ids::SessionId;
#[cfg(unix)]
use koshi_ipc::endpoint::EndpointFile;
#[cfg(unix)]
use koshi_ipc::event::SessionEvent;
#[cfg(unix)]
use koshi_ipc::protocol::{IpcRequestKind, IpcResult};
use koshi_test_support::fixtures::build_test_runtime_directory;

mod common;

#[cfg(unix)]
use common::session_connection::send_session_request;
use common::session_connection::{
    attach_client_on_connection, read_session_ending, wait_for_session_connection,
};
#[cfg(unix)]
use common::terminal_client::{start_terminal_koshi_command, APPLICATION_MODE_SETUP_BYTES};
#[cfg(unix)]
use common::{
    build_koshi_command_under_home, format_client_exit, read_client_output_text,
    resolve_runtime_directory_under_home, wait_for_attached_client_count, wait_for_client_exit,
    write_test_config, RouterStartedByClient, RunningClient, POLL_INTERVAL_DURATION, WAIT_DURATION,
};
use common::{build_short_test_directory, start_session_server_under_home};

/// Start the `koshi` binary as a client attaching to `session_id`, the way a
/// user types `koshi attach <id>`.
#[cfg(unix)]
fn start_attaching_client(home_directory: &Path, session_id: SessionId) -> RunningClient {
    let child_process = build_koshi_command_under_home(home_directory)
        .arg("attach")
        .arg(session_id.to_string())
        .spawn()
        .expect("the koshi binary starts");
    RunningClient { child_process }
}

/// The bytes `koshi attach` writes to its terminal when it leaves its modes.
#[cfg(unix)]
const APPLICATION_MODE_CLEANUP_BYTES: &[u8] =
    b"\x1b]72;t=A\x1b\\\x1b[>0s\x1b[?1004l\x1b[?2004l\x1b[?1006l\x1b[?1003l\x1b[<1u\x1b[?7h\x1b[?1049l\x1b[?25h\x1b[0 q";

/// Wait until the session server answers a Hello, then close that connection.
#[cfg(unix)]
fn wait_for_session_server(runtime_directory: &Path, session_id: SessionId) {
    drop(wait_for_session_connection(runtime_directory, session_id));
}

#[test]
fn a_killed_session_server_ends_the_stream_with_a_read_failure() {
    let home_directory = build_short_test_directory();
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let mut session_process = start_session_server_under_home(
        home_directory.path(),
        runtime_directory.path(),
        session_id,
    );

    let (mut viewer_connection, _) =
        wait_for_session_connection(runtime_directory.path(), session_id);
    attach_client_on_connection(&mut viewer_connection, session_id);

    session_process.terminate_session_server();

    // The server wrote neither goodbye frame, so the read reaches end of
    // stream on a socket the operating system closed with its process.
    let read_error =
        read_session_ending(viewer_connection).expect_err("the stream ends with a read failure");
    assert_eq!(read_error.to_string(), "ipc peer disconnected");
}

#[cfg(unix)]
#[test]
fn a_killed_session_server_ends_the_attaching_client_with_the_death_message() {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let session_id = SessionId::new();
    let mut session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);
    let _client_started_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    wait_for_session_server(&runtime_directory, session_id);
    let mut attaching_client = start_attaching_client(home_directory.path(), session_id);
    wait_for_attached_client_count(&runtime_directory, session_id, 1, &mut attaching_client);

    session_process.terminate_session_server();

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attaching_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: the session ended unexpectedly\n  \
             run `koshi list-sessions`; if session {session_id} is still listed, \
             reattach with `koshi attach {session_id}`\n"
        )
    );
}

/// A real client rides the session replacing its own process image: it leaves
/// the socket it was on, waits for the one the new image binds, and attaches
/// again there. The detach at the end ends the client, which only a client
/// reading a live connection reads.
#[cfg(unix)]
#[test]
fn an_attaching_client_comes_back_after_the_session_replaces_its_image() {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let session_id = SessionId::new();
    let _session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);
    let _client_started_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    wait_for_session_server(&runtime_directory, session_id);
    let mut attaching_client = start_attaching_client(home_directory.path(), session_id);
    wait_for_attached_client_count(&runtime_directory, session_id, 1, &mut attaching_client);
    let attached_client_id = koshi_link::discovery::fetch_session_overview(
        &runtime_directory,
        None,
        session_id,
        None,
        None,
    )
    .expect("the session server describes itself")
    .clients
    .first()
    .expect("one client is attached")
    .client_id;

    let endpoint_before_restart = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(&runtime_directory, session_id),
    )
    .expect("the session advertises a socket");
    let (mut control_connection, _) = wait_for_session_connection(&runtime_directory, session_id);
    assert_eq!(
        send_session_request(&mut control_connection, 3, IpcRequestKind::Restart),
        IpcResult::Restarting
    );
    drop(control_connection);

    // Every image binds a socket under a fresh token, so a token other than the
    // one read above is the new image serving.
    let advertise_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let endpoint_attempt = EndpointFile::load_from_path(
            &EndpointFile::resolve_endpoint_file_path(&runtime_directory, session_id),
        );
        if endpoint_attempt.is_ok_and(|advertised_endpoint| {
            advertised_endpoint.connection_token.expose_secret()
                != endpoint_before_restart.connection_token.expose_secret()
        }) {
            break;
        }
        assert!(
            Instant::now() < advertise_deadline,
            "the session advertised no new socket; {}",
            format_client_exit(&mut attaching_client)
                .unwrap_or_else(|| "the client is still running".to_string())
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }
    // The client's record is carried across the swap. Until the client attaches
    // again on the new socket, `detach --all` refuses with `client <id> is
    // reconnecting` and detaches nobody. Asked for until the client takes it.
    let reconnecting_refusal_text = format!(
        "koshi: invalid in the current state\n  client {attached_client_id} is reconnecting\n"
    );
    let detach_deadline = Instant::now() + WAIT_DURATION;
    while attaching_client
        .child_process
        .try_wait()
        .expect("the client's state can be read")
        .is_none()
    {
        let detach_output = build_koshi_command_under_home(home_directory.path())
            .arg("detach")
            .arg("--all")
            .arg(session_id.to_string())
            .output()
            .expect("the koshi binary starts");
        let detach_exit_code = detach_output.status.code();
        let detach_error_text = String::from_utf8_lossy(&detach_output.stderr);
        let is_reconnecting_refusal = detach_exit_code
            == Some(CliExitCode::RuntimeAction.get_exit_code())
            && detach_error_text == reconnecting_refusal_text;
        assert!(
            detach_exit_code == Some(CliExitCode::Success.get_exit_code())
                || is_reconnecting_refusal,
            "the detach exited with {detach_exit_code:?} and left {detach_error_text}"
        );
        assert!(
            Instant::now() < detach_deadline,
            "the client never took a detach, so it never came back on the new socket"
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attaching_client);
    let client_output_text = read_client_output_text(&mut attaching_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::Success.get_exit_code())
    );
    assert_eq!(client_error_text, "");
    assert!(
        client_output_text.ends_with(&format!("detached from session {session_id}\n")),
        "the client ended with {client_output_text:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_detach_ends_the_attaching_client_with_a_success() {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let session_id = SessionId::new();
    let _session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);
    let _client_started_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    wait_for_session_server(&runtime_directory, session_id);
    let mut attaching_client = start_attaching_client(home_directory.path(), session_id);
    wait_for_attached_client_count(&runtime_directory, session_id, 1, &mut attaching_client);

    // The session keeps running, so the goodbye frame the server writes as it
    // closes the client's queue is the whole ending the client reads.
    let detach_output = build_koshi_command_under_home(home_directory.path())
        .arg("detach")
        .arg("--all")
        .arg(session_id.to_string())
        .output()
        .expect("the koshi binary starts");
    assert_eq!(
        detach_output.status.code(),
        Some(CliExitCode::Success.get_exit_code()),
        "the detach left {}",
        String::from_utf8_lossy(&detach_output.stderr)
    );

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attaching_client);
    let client_output_text = read_client_output_text(&mut attaching_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::Success.get_exit_code())
    );
    assert_eq!(client_error_text, "");
    // The client leaves the alternate screen before it prints, so what it says
    // about the ending is the last thing on its output.
    assert!(
        client_output_text.ends_with(&format!("detached from session {session_id}\n")),
        "the client ended with {client_output_text:?}"
    );
}

/// `auto-close-session #true`: the session server process really ends when its
/// last client leaves, not merely that a flag was set.
#[cfg(unix)]
#[test]
fn auto_close_ends_the_session_server_process_when_the_last_client_leaves() {
    let home_directory = build_short_test_directory();
    write_test_config(
        home_directory.path(),
        "version 1\nauto-close-session #true\n",
    );
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("a runtime directory under the test home");
    let session_id = SessionId::new();
    let mut session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);

    let (mut viewer_connection, _) = wait_for_session_connection(&runtime_directory, session_id);
    attach_client_on_connection(&mut viewer_connection, session_id);
    // The connection ending is what the server reads as this client leaving.
    drop(viewer_connection);

    assert!(
        session_process.wait_for_session_server_exit(),
        "the session server outlived its last client"
    );
}

/// A session told to end writes the quit frame on every attached stream before
/// its process goes, and the client says the session ended.
#[cfg(unix)]
#[test]
fn a_kill_session_ends_every_attached_stream_with_the_quit_frame() {
    let home_directory = build_short_test_directory();
    write_test_config(home_directory.path(), "version 1\n");
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("a runtime directory under the test home");
    let session_id = SessionId::new();
    let mut session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);

    let (mut viewer_connection, _) = wait_for_session_connection(&runtime_directory, session_id);
    attach_client_on_connection(&mut viewer_connection, session_id);

    // The stream is read while `kill-session` runs. `kill-session` names no
    // client: the session ends.
    let session_ending_reader = std::thread::spawn(move || read_session_ending(viewer_connection));
    let kill_output = build_koshi_command_under_home(home_directory.path())
        .arg("kill-session")
        .arg(session_id.to_string())
        .output()
        .expect("the koshi binary starts");

    assert_eq!(
        session_ending_reader
            .join()
            .expect("the stream reader ends")
            .expect("the stream ends with a frame"),
        SessionEvent::Quit,
        "the kill left {}",
        String::from_utf8_lossy(&kill_output.stderr).trim()
    );
    assert_eq!(
        kill_output.status.code(),
        Some(CliExitCode::Success.get_exit_code())
    );
    assert_eq!(String::from_utf8_lossy(&kill_output.stdout), "");
    assert_eq!(String::from_utf8_lossy(&kill_output.stderr), "");
    assert!(
        session_process.wait_for_session_server_exit(),
        "the session server outlived the kill"
    );
}

/// The default leaves the session server running with nothing attached, which is
/// what makes `koshi attach` able to rejoin it.
#[cfg(unix)]
#[test]
fn a_session_server_outlives_its_last_client_by_default() {
    let home_directory = build_short_test_directory();
    write_test_config(home_directory.path(), "version 1\n");
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("a runtime directory under the test home");
    let session_id = SessionId::new();
    let mut session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);

    let (mut viewer_connection, _) = wait_for_session_connection(&runtime_directory, session_id);
    attach_client_on_connection(&mut viewer_connection, session_id);
    drop(viewer_connection);

    // It answers a fresh connection after the client that was attached is gone.
    let (rejoined_connection, _) = wait_for_session_connection(&runtime_directory, session_id);
    drop(rejoined_connection);
    assert_eq!(
        session_process
            .child_process
            .try_wait()
            .expect("the session server's state can be read"),
        None,
        "the session server ended without being asked to"
    );
}

#[cfg(unix)]
#[test]
fn an_attaching_client_ignores_stop_signals_and_ends_by_a_termination_signal() {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let session_id = SessionId::new();
    let _session_process =
        start_session_server_under_home(home_directory.path(), &runtime_directory, session_id);
    let _client_started_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    wait_for_session_server(&runtime_directory, session_id);
    let mut terminal_attaching_client = start_terminal_koshi_command(
        home_directory.path(),
        &["attach", &session_id.to_string()],
        &[],
    );
    // The client starts its signal watch before it writes its terminal modes.
    terminal_attaching_client
        .terminal_output
        .wait_for_output_bytes("entered the client's modes", |terminal_output_bytes| {
            terminal_output_bytes
                .windows(APPLICATION_MODE_SETUP_BYTES.len())
                .any(|window| window == APPLICATION_MODE_SETUP_BYTES)
        });

    let client_process_id =
        libc::pid_t::try_from(terminal_attaching_client.running_client.child_process.id())
            .expect("a process id fits pid_t");
    // The client ignores each stop signal, then ends by the `SIGTERM` below.
    for stop_signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
        // SAFETY: `kill` sends `stop_signal` to the client this test started.
        assert_eq!(unsafe { libc::kill(client_process_id, stop_signal) }, 0);
    }
    // SAFETY: `kill` sends `SIGTERM` to the client this test started.
    assert_eq!(unsafe { libc::kill(client_process_id, libc::SIGTERM) }, 0);

    let exit_status = terminal_attaching_client.wait_for_exit();
    assert_eq!(exit_status.signal(), Some(libc::SIGTERM));
    terminal_attaching_client
        .terminal_output
        .wait_for_output_bytes("ended with the mode cleanup", |terminal_output_bytes| {
            terminal_output_bytes.ends_with(APPLICATION_MODE_CLEANUP_BYTES)
        });
}
