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

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use koshi_core::command::CliExitCode;
use koshi_core::ids::SessionId;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;

use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory, create_session,
    grant_device_access, resolve_runtime_directory_under_home, start_router_with_remote_access,
    wait_for_attached_client_count, wait_for_client_exit, write_saved_server_store, RunningClient,
    RunningSessions,
};

/// The most bytes one read of a relay pump takes: 16 KiB.
const RELAY_READ_BYTE_COUNT: usize = 16 * 1024;

/// A relay between `koshi join --remote` and the router's remote listener.
///
/// Each connection the relay accepts gets its own connection to the listener,
/// and one pump thread per direction. Until [`SilentRelay::drop_every_byte`],
/// the pumps pass every byte on. After it, they drop every byte they read, and
/// the end of one side leaves the other side open. Dropping the relay shuts
/// every connection it holds and ends its accept thread.
struct SilentRelay {
    /// Where a client connects to reach the listener.
    relay_address: SocketAddr,
    /// Set by [`SilentRelay::drop_every_byte`].
    is_dropping_bytes: Arc<AtomicBool>,
    /// Set when the relay is dropped. The accept thread ends at the next
    /// connection it accepts.
    is_stopped: Arc<AtomicBool>,
    /// One handle of each connection the relay accepted or opened.
    relayed_streams: Arc<Mutex<Vec<TcpStream>>>,
}

impl SilentRelay {
    /// Drop every byte read from here on, in both directions, and keep every
    /// connection open.
    fn drop_every_byte(&self) {
        self.is_dropping_bytes.store(true, Ordering::SeqCst);
    }
}

impl Drop for SilentRelay {
    fn drop(&mut self) {
        self.is_stopped.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.relay_address);
        for relayed_stream in self
            .relayed_streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            let _ = relayed_stream.shutdown(Shutdown::Both);
        }
    }
}

/// Start a [`SilentRelay`] on a loopback port, in front of the listener at
/// `listener_address`.
fn start_silent_relay(listener_address: SocketAddr) -> SilentRelay {
    let relay_listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port for the relay");
    let relay_address = relay_listener
        .local_addr()
        .expect("the relay's address can be read");
    let is_dropping_bytes = Arc::new(AtomicBool::new(false));
    let is_stopped = Arc::new(AtomicBool::new(false));
    let relayed_streams = Arc::new(Mutex::new(Vec::new()));
    let accept_is_dropping_bytes = Arc::clone(&is_dropping_bytes);
    let accept_is_stopped = Arc::clone(&is_stopped);
    let accept_relayed_streams = Arc::clone(&relayed_streams);
    thread::spawn(move || {
        for accepted_stream in relay_listener.incoming() {
            if accept_is_stopped.load(Ordering::SeqCst) {
                return;
            }
            let Ok(client_stream) = accepted_stream else {
                return;
            };
            let Ok(listener_stream) = TcpStream::connect(listener_address) else {
                return;
            };
            let (Ok(client_source), Ok(listener_destination)) =
                (client_stream.try_clone(), listener_stream.try_clone())
            else {
                return;
            };
            let (Ok(listener_source), Ok(client_destination)) =
                (listener_stream.try_clone(), client_stream.try_clone())
            else {
                return;
            };
            accept_relayed_streams
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend([client_stream, listener_stream]);
            let client_pump_is_dropping_bytes = Arc::clone(&accept_is_dropping_bytes);
            thread::spawn(move || {
                pump_relayed_bytes(
                    client_source,
                    listener_destination,
                    &client_pump_is_dropping_bytes,
                );
            });
            let listener_pump_is_dropping_bytes = Arc::clone(&accept_is_dropping_bytes);
            thread::spawn(move || {
                pump_relayed_bytes(
                    listener_source,
                    client_destination,
                    &listener_pump_is_dropping_bytes,
                );
            });
        }
    });
    SilentRelay {
        relay_address,
        is_dropping_bytes,
        is_stopped,
        relayed_streams,
    }
}

/// Copy the bytes read from `source_stream` to `destination_stream` until a
/// read or a write fails, or `source_stream` ends.
///
/// While `is_dropping_bytes` is set, each byte read is dropped, and the end of
/// `source_stream` leaves `destination_stream` open. While it is clear, the end
/// of `source_stream` shuts the writing side of `destination_stream`.
fn pump_relayed_bytes(
    mut source_stream: TcpStream,
    mut destination_stream: TcpStream,
    is_dropping_bytes: &AtomicBool,
) {
    let mut relayed_bytes = vec![0_u8; RELAY_READ_BYTE_COUNT];
    loop {
        let read_byte_count = match source_stream.read(&mut relayed_bytes) {
            Ok(0) | Err(_) => break,
            Ok(read_byte_count) => read_byte_count,
        };
        if is_dropping_bytes.load(Ordering::SeqCst) {
            continue;
        }
        if destination_stream
            .write_all(&relayed_bytes[..read_byte_count])
            .is_err()
        {
            return;
        }
    }
    if !is_dropping_bytes.load(Ordering::SeqCst) {
        let _ = destination_stream.shutdown(Shutdown::Write);
    }
}

/// Start `koshi join --remote desk <session_id>` under `home_directory`. A thread
/// reads the client's standard output to its end and drops it.
fn start_remote_client(home_directory: &Path, session_id: SessionId) -> RunningClient {
    let mut child_process = build_koshi_command_under_home(home_directory)
        .args(["join", "--remote", "desk"])
        .arg(session_id.to_string())
        .spawn()
        .expect("the koshi binary starts");
    let mut client_output_stream = child_process
        .stdout
        .take()
        .expect("the client's output is a pipe");
    thread::spawn(move || {
        let _ = std::io::copy(&mut client_output_stream, &mut std::io::sink());
    });
    RunningClient { child_process }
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
    let silent_relay = start_silent_relay(listener_address);
    write_saved_server_store(
        home_directory.path(),
        vec![SavedServer {
            connection_token,
            ..build_saved_server(
                "desk",
                silent_relay.relay_address.to_string(),
                Some(certificate_fingerprint),
            )
        }],
    );
    let mut remote_client = start_remote_client(home_directory.path(), session_id);
    wait_for_attached_client_count(&runtime_directory, session_id, 1, &mut remote_client);

    silent_relay.drop_every_byte();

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
            "koshi: the session ended unexpectedly\n  \
             run `koshi join --remote desk` to see that server's sessions; \
             if session {session_id} is among them, reattach with \
             `koshi join --remote desk {session_id}`\n"
        )
    );
}
