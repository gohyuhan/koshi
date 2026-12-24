//! A terminal viewing a session on another machine while the saved server it
//! joined through changes in the saved-server store.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. The store holds that server as `work`, with a
//! secret granted to `viewer`, and `koshi join --remote work` joins the session.
//! The test then changes the saved server in the store, as `koshi remote edit`,
//! `koshi join --invite` and `koshi remote forget` do, and revokes the grant to `viewer`, which ends the client's connection. Each
//! dial the client makes after that, and the way back it prints when it stops,
//! reads the saved server at the address it joined through from the store. One
//! test overwrites the store with bytes that are not a store. The tests of a
//! store from a newer koshi run the client from a copy of the binary, and
//! replace that copy as an update does.
//!
//! Every wait is bounded by [`WAIT_DURATION`](common::WAIT_DURATION).

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use koshi_core::command::CliExitCode;
use koshi_core::ids::{ClientId, SessionId};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_migration::migrate_saved_server_file;
use koshi_ipc::remote_servers::{
    resolve_server_store_path, SavedServer, ServerAddresses, ServerStore, SERVER_STORE_FORMAT,
};
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_ipc::transport::Connection;

use common::{
    build_koshi_command_at, build_koshi_command_under_home, build_saved_server,
    build_short_test_directory, create_session, format_client_exit, grant_device_access,
    resolve_data_directory_under_home, resolve_runtime_directory_under_home, send_router_request,
    start_router_with_remote_access, wait_for_attached_client_count, wait_for_client_exit,
    write_saved_server_store, RunningClient, RunningRouter, RunningSessions,
    POLL_INTERVAL_DURATION, WAIT_DURATION,
};

/// The `koshi.kdl` lines after `remote-listen` for a client that dials again
/// when its link drops.
const RECONNECT_CONFIG_TEXT: &str = "remote-reconnect #true\n";

/// The `koshi.kdl` lines after `remote-listen` for a client that ends when its
/// link drops.
const NO_RECONNECT_CONFIG_TEXT: &str = "remote-reconnect #false\n";

/// One router with remote access on, one session, and one client attached to
/// that session through the server saved as `work`.
struct AttachedViewer {
    /// The test home every process runs under.
    home_directory: tempfile::TempDir,
    /// The runtime directory under `home_directory`.
    runtime_directory: std::path::PathBuf,
    /// The router serving the session and the remote listener.
    _router: RunningRouter,
    /// A connection to the router, for grants and revokes.
    router_connection: Connection,
    /// The session's processes, ended when the test ends.
    _session_processes: RunningSessions,
    /// Where the remote listener serves.
    listener_address: SocketAddr,
    /// The session the client joined.
    session_id: SessionId,
    /// The client the session lists once the attach joined.
    first_client_id: ClientId,
    /// The `koshi join --remote` client.
    remote_client: RunningClient,
}

/// Start a router whose `koshi.kdl` ends with `remote_config_text`, start one
/// session, grant `viewer` a host-wide token, save the server as `work` with
/// that token, and attach a client to the session with `koshi join --remote work
/// <session id>`. Returns once the session lists the client.
fn attach_viewer_saved_as_work(remote_config_text: &str) -> AttachedViewer {
    attach_viewer_from_program(remote_config_text, |_| {
        PathBuf::from(env!("CARGO_BIN_EXE_koshi"))
    })
}

/// [`attach_viewer_saved_as_work`], with the client run from the program file
/// `prepare_program` hands back. It gets the test home.
fn attach_viewer_from_program(
    remote_config_text: &str,
    prepare_program: impl FnOnce(&Path) -> PathBuf,
) -> AttachedViewer {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(
            home_directory.path(),
            &runtime_directory,
            remote_config_text,
        );
    let created_session = create_session(&mut router_connection);
    let session_processes = RunningSessions {
        runtime_directory: runtime_directory.clone(),
        session_addresses: vec![created_session.clone()],
    };
    let session_id = created_session.session_id;
    let connection_token = grant_host_wide_token(&mut router_connection, "viewer");
    write_saved_server_store(
        home_directory.path(),
        vec![SavedServer {
            connection_token,
            ..build_saved_server(
                "work",
                listener_address.to_string(),
                Some(certificate_fingerprint),
            )
        }],
    );
    let client_program_path = prepare_program(home_directory.path());
    let child_process = build_koshi_command_at(&client_program_path, home_directory.path())
        .args(["join", "--remote", "work"])
        .arg(session_id.to_string())
        .spawn()
        .expect("the koshi binary starts");
    let mut remote_client = RunningClient { child_process };
    let mut client_output_stream = remote_client
        .child_process
        .stdout
        .take()
        .expect("the client's output is a pipe");
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut client_output_stream, &mut std::io::sink());
    });
    wait_for_attached_client_count(&runtime_directory, session_id, 1, &mut remote_client);
    let first_client_id = list_attached_client_ids(&runtime_directory, session_id)[0];
    AttachedViewer {
        home_directory,
        runtime_directory,
        _router: router,
        router_connection,
        _session_processes: session_processes,
        listener_address,
        session_id,
        first_client_id,
        remote_client,
    }
}

/// Let the device `identity` in on the whole machine, and hand back its secret.
fn grant_host_wide_token(router_connection: &mut Connection, identity: &str) -> ConnectionToken {
    grant_device_access(router_connection, identity, TokenScope::HostWide, None)
}

/// Ask the router to stop every grant `identity` holds. The router ends every
/// connection those grants admitted.
///
/// # Panics
/// When the router answers anything else than `Revoked` naming the host-wide
/// grant.
fn revoke_every_grant(router_connection: &mut Connection, identity: &str) {
    assert_eq!(
        send_router_request(
            router_connection,
            RouterRequestKind::RevokeToken {
                identity: identity.to_string(),
                scope: None,
            },
        ),
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );
}

/// Every server the saved-server store under `home_directory` holds, in store
/// order.
///
/// # Panics
/// When the store cannot be read.
fn load_saved_servers(home_directory: &Path) -> Vec<SavedServer> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(
        &resolve_data_directory_under_home(home_directory),
    ))
    .expect("the saved-server store is read")
    .saved_servers
}

/// The id and the attach time of each client the overview of session
/// `session_id` lists.
///
/// # Panics
/// When the overview cannot be read.
fn list_attached_clients(
    runtime_directory: &Path,
    session_id: SessionId,
) -> Vec<(ClientId, SystemTime)> {
    koshi_link::discovery::fetch_session_overview(runtime_directory, None, session_id, None, None)
        .expect("the session server describes itself")
        .clients
        .into_iter()
        .map(|client_discovery| (client_discovery.client_id, client_discovery.attached_at))
        .collect()
}

/// The ids of the clients the overview of session `session_id` lists.
///
/// # Panics
/// When the overview cannot be read.
fn list_attached_client_ids(runtime_directory: &Path, session_id: SessionId) -> Vec<ClientId> {
    list_attached_clients(runtime_directory, session_id)
        .into_iter()
        .map(|(client_id, _)| client_id)
        .collect()
}

/// Poll the overview of session `session_id` every [`POLL_INTERVAL_DURATION`]
/// until it lists one client, `client_id`, attached after
/// `attached_at_before`.
///
/// # Panics
/// When the overview cannot be read, or lists another set of clients after
/// [`WAIT_DURATION`]. The message names how `running_client` exited, when it
/// has.
fn wait_for_client_to_attach_again(
    runtime_directory: &Path,
    session_id: SessionId,
    client_id: ClientId,
    attached_at_before: SystemTime,
    running_client: &mut RunningClient,
) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let attached_clients = list_attached_clients(runtime_directory, session_id);
        let has_attached_again = matches!(
            attached_clients.as_slice(),
            [(attached_client_id, attached_at)]
                if *attached_client_id == client_id && *attached_at > attached_at_before
        );
        if has_attached_again {
            return;
        }
        assert!(
            Instant::now() < wait_deadline,
            "session {session_id} lists the clients {attached_clients:?}; {}",
            format_client_exit(running_client)
                .unwrap_or_else(|| "the client is still running".to_string())
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// `saved_server` renamed `server_name`, as `koshi remote edit` leaves it.
fn rename_saved_server(saved_server: &SavedServer, server_name: &str) -> SavedServer {
    SavedServer {
        server_name: Some(server_name.to_string()),
        ..saved_server.clone()
    }
}

#[test]
fn a_viewer_whose_saved_server_was_renamed_names_the_new_name_when_its_link_ends() {
    let mut attached_viewer = attach_viewer_saved_as_work(NO_RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let listener_address = attached_viewer.listener_address;
    let session_id = attached_viewer.session_id;
    let saved_servers = load_saved_servers(&home_directory);
    assert_eq!(
        saved_servers
            .iter()
            .map(|saved_server| (
                saved_server.server_name.clone(),
                saved_server.server_addresses.to_string()
            ))
            .collect::<Vec<_>>(),
        vec![(Some("work".to_string()), listener_address.to_string())]
    );

    // `work` becomes `lab`, and another machine is then saved as `work`.
    write_saved_server_store(
        &home_directory,
        vec![
            rename_saved_server(&saved_servers[0], "lab"),
            build_saved_server("work", "192.0.2.30:7654".to_string(), None),
        ],
    );
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    // With `remote-reconnect` off, the ended link ends the client.
    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: the session ended unexpectedly\n  \
             run `koshi join --remote lab` to see that server's sessions; \
             if session {session_id} is among them, reattach with \
             `koshi join --remote lab {session_id}`\n"
        )
    );
}

#[test]
fn a_viewer_whose_saved_server_was_renamed_names_the_new_name_in_a_refused_dial() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let listener_address = attached_viewer.listener_address;
    let session_id = attached_viewer.session_id;
    let saved_servers = load_saved_servers(&home_directory);

    write_saved_server_store(
        &home_directory,
        vec![
            rename_saved_server(&saved_servers[0], "lab"),
            build_saved_server("work", "192.0.2.30:7654".to_string(), None),
        ],
    );
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    // The client dials `lab` again with the revoked secret, and the server
    // refuses it. No dial follows a refusal.
    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: the server {listener_address} did not admit the connection: the token \
             expired, was revoked, or was never granted on that machine, or that machine already \
             serves as many remote connections as it admits. `koshi invite --list` on that \
             machine shows when each grant expires or was revoked. to get access again, run \
             `koshi invite` there, then `koshi join --invite` on this machine\n  \
             the session continues without you\n  \
             run `koshi join --remote lab` to see that server's sessions; \
             if session {session_id} is among them, reattach with \
             `koshi join --remote lab {session_id}`\n"
        )
    );
}

#[test]
fn a_viewer_dials_again_with_the_secret_its_saved_server_holds_now() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let saved_servers = load_saved_servers(&home_directory);
    let replacement_token =
        grant_host_wide_token(&mut attached_viewer.router_connection, "viewer-2");
    let first_attached_at = list_attached_clients(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
    )[0]
    .1;

    // `koshi join --invite` stores the secret granted to `viewer-2`.
    write_saved_server_store(
        &home_directory,
        vec![SavedServer {
            connection_token: replacement_token.clone(),
            ..saved_servers[0].clone()
        }],
    );
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    // The client dials again with the secret the store holds, and the session
    // lists it again under its own client id.
    wait_for_client_to_attach_again(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
        attached_viewer.first_client_id,
        first_attached_at,
        &mut attached_viewer.remote_client,
    );
    assert_eq!(
        load_saved_servers(&home_directory)[0].connection_token,
        replacement_token
    );
}

/// What a client prints on its error stream when it stops dialing because the
/// saved-server store holds no server at `listener_address`, the address it
/// joined session `session_id` through.
fn build_not_saved_ending_text(listener_address: SocketAddr, session_id: SessionId) -> String {
    format!(
        "koshi: the server at {listener_address} is not saved any more: it was forgotten, saved \
         under another address, or replaced by another machine\n  \
         the session continues without you\n  \
         run `koshi remote list` to find the name that server is saved under now, then reattach \
         with `koshi join --remote <server> {session_id}`; if it is not saved, run `koshi invite` \
         on that machine, then `koshi join --invite` on this one\n"
    )
}

#[test]
fn a_viewer_whose_saved_server_was_forgotten_stops_dialing_and_names_the_next_step() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();

    // `koshi remote forget work` leaves the store empty.
    write_saved_server_store(&home_directory, Vec::new());
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        build_not_saved_ending_text(attached_viewer.listener_address, attached_viewer.session_id)
    );
}

#[test]
fn a_viewer_whose_saved_server_moved_to_another_address_stops_dialing_and_names_the_next_step() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let saved_servers = load_saved_servers(&home_directory);

    // `koshi remote edit work` keeps the name and gives another address. The
    // store holds no server at the address the client joined through.
    write_saved_server_store(
        &home_directory,
        vec![SavedServer {
            server_addresses: ServerAddresses::from_single_address("192.0.2.30:7654".to_string()),
            ..saved_servers[0].clone()
        }],
    );
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        build_not_saved_ending_text(attached_viewer.listener_address, attached_viewer.session_id)
    );
}

#[test]
fn a_viewer_whose_address_another_machine_took_stops_dialing_and_names_the_next_step() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();

    // The store holds another machine at the address the client joined through.
    write_saved_server_store(
        &home_directory,
        vec![build_saved_server(
            "lab",
            attached_viewer.listener_address.to_string(),
            Some("cd".repeat(32)),
        )],
    );
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        build_not_saved_ending_text(attached_viewer.listener_address, attached_viewer.session_id)
    );
}

#[test]
fn a_viewer_whose_address_two_saved_servers_hold_stops_dialing_and_names_the_next_step() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let listener_address = attached_viewer.listener_address;
    let session_id = attached_viewer.session_id;
    let saved_servers = load_saved_servers(&home_directory);

    // A store written by hand holds a second server at the same address.
    write_saved_server_store(
        &home_directory,
        vec![
            saved_servers[0].clone(),
            rename_saved_server(&saved_servers[0], "lab"),
        ],
    );
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: more than one saved server is at {listener_address}\n  \
             the session continues without you\n  \
             run `koshi remote list` to see the saved servers at {listener_address}, keep one of \
             them, then reattach with `koshi join --remote {listener_address} {session_id}`\n"
        )
    );
}

#[test]
fn a_viewer_whose_saved_servers_cannot_be_read_stops_dialing_and_names_the_next_step() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let listener_address = attached_viewer.listener_address;
    let session_id = attached_viewer.session_id;
    let server_store_path = resolve_server_store_path(&resolve_data_directory_under_home(
        attached_viewer.home_directory.path(),
    ));

    std::fs::write(&server_store_path, "not a saved-server store")
        .expect("the saved-server store is overwritten");
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    // The client reads the store as `migrate_saved_server_file` and then
    // `ServerStore::load_server_store_from_path` read it.
    let store_read_error = migrate_saved_server_file(&server_store_path)
        .and_then(|()| ServerStore::load_server_store_from_path(&server_store_path).map(drop))
        .expect_err("the saved-server store cannot be read");
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: the saved servers could not be read: {store_read_error}\n  \
             the session continues without you\n  \
             once the saved servers can be read, run `koshi join --remote {listener_address}` \
             to see that server's sessions; if session {session_id} is among them, reattach with \
             `koshi join --remote {listener_address} {session_id}`\n"
        )
    );
}

/// Where the client of the replaced-program tests runs from, under
/// `home_directory`.
fn resolve_client_program_path(home_directory: &Path) -> PathBuf {
    home_directory.join(if cfg!(windows) { "koshi.exe" } else { "koshi" })
}

/// Copy the binary this build produced to [`resolve_client_program_path`], set
/// the time of the copy to now, and hand back that path. A copy on Windows
/// starts with the time of its source.
fn copy_client_program(home_directory: &Path) -> PathBuf {
    let client_program_path = resolve_client_program_path(home_directory);
    std::fs::copy(env!("CARGO_BIN_EXE_koshi"), &client_program_path)
        .expect("the koshi binary is copied");
    std::fs::File::options()
        .write(true)
        .open(&client_program_path)
        .and_then(|client_program_file| client_program_file.set_modified(SystemTime::now()))
        .expect("the time of the copy is set");
    client_program_path
}

/// Overwrite the store under `home_directory` with one of the next format
/// number, whose other fields this build does not know, as a newer koshi writes
/// it. Hands back the path of the store.
fn write_store_of_newer_koshi(home_directory: &Path) -> PathBuf {
    let server_store_path =
        resolve_server_store_path(&resolve_data_directory_under_home(home_directory));
    std::fs::write(
        &server_store_path,
        format!(
            r#"{{"store_format":{},"servers":[]}}"#,
            SERVER_STORE_FORMAT + 1
        ),
    )
    .expect("the saved-server store is overwritten");
    server_store_path
}

/// The message for the store at `server_store_path` that
/// [`write_store_of_newer_koshi`] wrote.
fn format_newer_store_message(server_store_path: &Path) -> String {
    format!(
        "the saved servers file at {} is from a newer koshi: it is in format {}, and this koshi \
         reads format {SERVER_STORE_FORMAT}; use the newer koshi",
        server_store_path.display(),
        SERVER_STORE_FORMAT + 1
    )
}

#[test]
fn a_viewer_whose_store_a_newer_koshi_wrote_stops_dialing_while_its_own_program_file_stays() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let listener_address = attached_viewer.listener_address;
    let session_id = attached_viewer.session_id;

    let server_store_path = write_store_of_newer_koshi(attached_viewer.home_directory.path());
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: {}\n  \
             the session continues without you\n  \
             with the newer koshi, run `koshi join --remote {listener_address}` to see that \
             server's sessions; if session {session_id} is among them, reattach with `koshi \
             join --remote {listener_address} {session_id}`\n",
            format_newer_store_message(&server_store_path)
        )
    );
}

#[test]
fn a_viewer_whose_program_file_was_replaced_runs_the_new_one_once_and_exits_with_its_code() {
    let mut attached_viewer =
        attach_viewer_from_program(RECONNECT_CONFIG_TEXT, copy_client_program);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let client_program_path = resolve_client_program_path(&home_directory);

    // The new program file is the same build, which does not read the store
    // either: it stops at its first dial, and starts no program again.
    std::fs::rename(&client_program_path, home_directory.join("koshi.old"))
        .expect("the running program file is moved away");
    copy_client_program(&home_directory);
    let server_store_path = write_store_of_newer_koshi(&home_directory);
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    let (exit_status, client_error_text) = wait_for_client_exit(&mut attached_viewer.remote_client);
    assert_eq!(
        exit_status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(
        client_error_text,
        format!(
            "koshi: another koshi build is installed now; attaching to session {} again with {}\n\
             koshi: {}\n",
            attached_viewer.session_id,
            client_program_path.display(),
            format_newer_store_message(&server_store_path)
        )
    );
}

/// The new program file is a script: it converts the store, as a newer koshi
/// does, then runs the koshi binary with the arguments and the environment it
/// got. A Windows program file cannot be a script.
#[cfg(unix)]
#[test]
fn a_viewer_whose_program_file_was_replaced_comes_back_as_the_same_client() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut attached_viewer =
        attach_viewer_from_program(RECONNECT_CONFIG_TEXT, copy_client_program);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let saved_servers = load_saved_servers(&home_directory);
    let replacement_token =
        grant_host_wide_token(&mut attached_viewer.router_connection, "viewer-2");
    let first_attached_at = list_attached_clients(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
    )[0]
    .1;

    // The store the new koshi reads: `work` under another name, at one more
    // address, with the secret granted to `viewer-2`.
    write_saved_server_store(
        &home_directory,
        vec![SavedServer {
            connection_token: replacement_token,
            server_addresses: ServerAddresses::try_from(vec![
                "127.0.0.1:1".to_string(),
                attached_viewer.listener_address.to_string(),
            ])
            .expect("two addresses"),
            ..rename_saved_server(&saved_servers[0], "lab")
        }],
    );
    let server_store_path =
        resolve_server_store_path(&resolve_data_directory_under_home(&home_directory));
    let converted_store_path = home_directory.join("converted-store");
    std::fs::copy(&server_store_path, &converted_store_path).expect("the store is copied");
    write_store_of_newer_koshi(&home_directory);

    let new_program_path = home_directory.join("koshi.new");
    std::fs::write(
        &new_program_path,
        format!(
            "#!/bin/sh\ncp '{}' '{}' && exec '{}' \"$@\"\n",
            converted_store_path.display(),
            server_store_path.display(),
            env!("CARGO_BIN_EXE_koshi")
        ),
    )
    .expect("the new program file is written");
    std::fs::set_permissions(&new_program_path, std::fs::Permissions::from_mode(0o755))
        .expect("the new program file runs");
    std::fs::rename(
        &new_program_path,
        resolve_client_program_path(&home_directory),
    )
    .expect("the program file is replaced");
    revoke_every_grant(&mut attached_viewer.router_connection, "viewer");

    wait_for_client_to_attach_again(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
        attached_viewer.first_client_id,
        first_attached_at,
        &mut attached_viewer.remote_client,
    );
}

#[test]
fn a_terminal_that_comes_back_finds_its_server_by_any_address_it_was_known_by() {
    let mut attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let child_process = build_koshi_command_under_home(attached_viewer.home_directory.path())
        .arg("join")
        .arg("--remote")
        .arg(format!(
            "192.0.2.30:7654,{}",
            attached_viewer.listener_address
        ))
        .arg(attached_viewer.session_id.to_string())
        .env("KOSHI_REJOIN_CLIENT_ID", ClientId::new().to_string())
        .env("KOSHI_REJOIN_TOKEN", "a token the session never minted")
        .spawn()
        .expect("the koshi binary starts");
    let mut second_client = RunningClient { child_process };

    wait_for_attached_client_count(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
        2,
        &mut second_client,
    );
    assert!(list_attached_client_ids(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id
    )
    .contains(&attached_viewer.first_client_id));
    assert_eq!(format_client_exit(&mut attached_viewer.remote_client), None);
}

#[test]
fn a_terminal_that_comes_back_tells_two_servers_at_one_address_apart_by_the_certificate() {
    let attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let listener_address = attached_viewer.listener_address.to_string();
    let saved_server = load_saved_servers(&home_directory).remove(0);
    let certificate_fingerprint = saved_server
        .certificate_fingerprint
        .clone()
        .expect("the saved server holds a fingerprint");
    write_saved_server_store(
        &home_directory,
        vec![
            build_saved_server("lab", listener_address.clone(), Some("0".repeat(64))),
            saved_server,
        ],
    );
    let child_process = build_koshi_command_under_home(&home_directory)
        .args(["join", "--remote", &listener_address])
        .arg(attached_viewer.session_id.to_string())
        .env("KOSHI_REJOIN_CLIENT_ID", ClientId::new().to_string())
        .env("KOSHI_REJOIN_TOKEN", "a token the session never minted")
        .env(
            "KOSHI_REJOIN_CERTIFICATE_FINGERPRINT",
            certificate_fingerprint,
        )
        .spawn()
        .expect("the koshi binary starts");
    let mut returning_client = RunningClient { child_process };

    wait_for_attached_client_count(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
        2,
        &mut returning_client,
    );
}

#[test]
fn a_terminal_that_comes_back_dials_again_while_no_address_answers() {
    let attached_viewer = attach_viewer_saved_as_work(RECONNECT_CONFIG_TEXT);
    let home_directory = attached_viewer.home_directory.path().to_path_buf();
    let saved_servers = load_saved_servers(&home_directory);
    // Nothing listens on port 1, the one address of the saved server.
    write_saved_server_store(
        &home_directory,
        vec![SavedServer {
            server_addresses: ServerAddresses::from_single_address("127.0.0.1:1".to_string()),
            ..saved_servers[0].clone()
        }],
    );
    let child_process = build_koshi_command_under_home(&home_directory)
        .arg("join")
        .arg("--remote")
        .arg("127.0.0.1:1")
        .arg(attached_viewer.session_id.to_string())
        .env("KOSHI_REJOIN_CLIENT_ID", ClientId::new().to_string())
        .env("KOSHI_REJOIN_TOKEN", "a token the session never minted")
        .spawn()
        .expect("the koshi binary starts");
    let mut returning_client = RunningClient { child_process };

    // The first dial goes out and fails. Then the server is reachable.
    std::thread::sleep(std::time::Duration::from_secs(1));
    write_saved_server_store(
        &home_directory,
        vec![SavedServer {
            server_addresses: ServerAddresses::try_from(vec![
                "127.0.0.1:1".to_string(),
                attached_viewer.listener_address.to_string(),
            ])
            .expect("two addresses"),
            ..saved_servers[0].clone()
        }],
    );

    wait_for_attached_client_count(
        &attached_viewer.runtime_directory,
        attached_viewer.session_id,
        2,
        &mut returning_client,
    );
}
