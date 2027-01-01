//! A terminal viewing a session on another machine whose link goes silent: no
//! byte arrives over the link, and nothing closes it.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. A `koshi join --remote` client reaches that port
//! through a relay in this process. The test home's `koshi.kdl` sets
//! `remote-link-timeout-ms 1000` and `remote-reconnect #false`. Once the client
//! is attached, the relay keeps both of its connections open and drops every
//! byte it reads from either one, as a network that loses every packet does.
//! Then the router ends its connection to the client, the session removes the
//! client and keeps running, and the client ends with the message of a link
//! that broke.
//!
//! Every wait is bounded by [`WAIT_DURATION`](common::WAIT_DURATION).

mod common;

use std::io::Read;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use koshi_core::command::CliExitCode;
use koshi_core::ids::SessionId;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;

use common::link_relay::start_link_relay;
use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory, create_session,
    grant_device_access, resolve_runtime_directory_under_home, start_router_with_remote_access,
    wait_for_attached_client_count, wait_for_client_exit, write_saved_server_store, RunningClient,
    RunningSessions,
};

/// The bytes of the server's label on the tab bar. The client draws them once
/// its join has its answer.
const DRAWN_SERVER_LABEL: &[u8] = b" desk / ";

/// Start `koshi join --remote desk <session_id>` under `home_directory`. A thread
/// reads the client's standard output to its end, and sends on the returned
/// channel once the client drew its tab bar.
fn start_remote_client(
    home_directory: &Path,
    session_id: SessionId,
) -> (RunningClient, mpsc::Receiver<()>) {
    let mut child_process = build_koshi_command_under_home(home_directory)
        .args(["join", "--remote", "desk"])
        .arg(session_id.to_string())
        .spawn()
        .expect("the koshi binary starts");
    let mut client_output_stream = child_process
        .stdout
        .take()
        .expect("the client's output is a pipe");
    let (drawn_sender, drawn_receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output_bytes = Vec::new();
        let mut read_bytes = [0_u8; 4096];
        while let Ok(read_byte_count @ 1..) = client_output_stream.read(&mut read_bytes) {
            output_bytes.extend_from_slice(&read_bytes[..read_byte_count]);
            if output_bytes
                .windows(DRAWN_SERVER_LABEL.len())
                .any(|window| window == DRAWN_SERVER_LABEL)
            {
                let _ = drawn_sender.send(());
                break;
            }
        }
        let _ = std::io::copy(&mut client_output_stream, &mut std::io::sink());
    });
    (RunningClient { child_process }, drawn_receiver)
}

#[test]
fn a_silent_link_ends_the_remote_viewer_and_its_session_removes_it() {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let (_router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(
            home_directory.path(),
            &runtime_directory,
            "remote-link-timeout-ms 1000\nremote-reconnect #false\n",
        );
    let created_session = create_session(&mut router_connection);
    let _session_processes = RunningSessions {
        runtime_directory: runtime_directory.clone(),
        session_addresses: vec![created_session.clone()],
    };
    let session_id = created_session.session_id;
    let connection_token =
        grant_device_access(&mut router_connection, "viewer", TokenScope::HostWide, None);
    let link_relay = start_link_relay(listener_address, Duration::ZERO);
    write_saved_server_store(
        home_directory.path(),
        vec![SavedServer {
            connection_token,
            ..build_saved_server(
                "desk",
                link_relay.relay_address.to_string(),
                Some(certificate_fingerprint),
            )
        }],
    );
    let (mut remote_client, drawn_receiver) =
        start_remote_client(home_directory.path(), session_id);
    wait_for_attached_client_count(&runtime_directory, session_id, 1, &mut remote_client);
    // The session counts the client before the client reads the answer to its
    // join.
    drawn_receiver
        .recv_timeout(common::WAIT_DURATION)
        .expect("the client drew its tab bar");

    link_relay.drop_every_byte();

    // The router reads no byte from the client for 1 second and ends its
    // connection, and the session removes the client. The overview still
    // answers: the session keeps running.
    wait_for_attached_client_count(&runtime_directory, session_id, 0, &mut remote_client);
    // With `remote-reconnect` off, the client that reads no byte for 1 second
    // counts the link as broken and ends.
    let (exit_status, client_error_text) = wait_for_client_exit(&mut remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: The session ended unexpectedly.\n  Run `koshi join --remote desk` to see that server's sessions. If session {session_id} is among them, reattach with `koshi join --remote desk {session_id}`.\n"
        )
    );
}
