//! Tests for the router's session folder service.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_machine_without_a_mount_tool_reads_what_it_lacks() {
    #[cfg(target_os = "linux")]
    let expected_message =
        "this machine cannot show the folder of desk: it has no fusermount3. Install fuse3.";
    #[cfg(target_os = "macos")]
    let expected_message = "this machine cannot show the folder of desk: it has no /sbin/mount_nfs";
    assert_eq!(missing_mount_tool_message("desk"), expected_message);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_saved_server(
    server_name: Option<&str>,
    server_address: &str,
    certificate_fingerprint: &str,
) -> koshi_ipc::remote_servers::SavedServer {
    koshi_ipc::remote_servers::SavedServer {
        server_name: server_name.map(str::to_string),
        server_addresses: koshi_ipc::remote_servers::ServerAddresses::from_single_address(
            server_address.to_string(),
        ),
        last_reached_address: None,
        connection_token: koshi_ipc::protocol::ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some(certificate_fingerprint.to_string()),
        added_at: std::time::SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn state_folder_key_for_fingerprint(certificate_fingerprint: &str) -> String {
    koshi_ipc::session_folder::compute_fnv1a_64_hex(certificate_fingerprint.as_bytes())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn carried_folder_restores_the_server_with_its_state_key_after_a_name_swap() {
    let first_fingerprint = "aa".repeat(32);
    let second_fingerprint = "bb".repeat(32);
    let mut store = koshi_ipc::remote_servers::ServerStore::new();
    store
        .save_server(build_saved_server(
            Some("archive"),
            "first.server:7654",
            &first_fingerprint,
        ))
        .expect("the store takes the renamed record");
    store
        .save_server(build_saved_server(
            Some("desk"),
            "second.server:7654",
            &second_fingerprint,
        ))
        .expect("the store takes the replacement record");
    let carried_state_folder_key = state_folder_key_for_fingerprint(&first_fingerprint);
    let selected_server =
        saved_server_for_carried_folder(&store, "desk", &carried_state_folder_key)
            .expect("the carried folder finds its original server");
    assert_eq!(
        selected_server.server_addresses.list_addresses(),
        ["first.server:7654"]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn carried_folder_restores_the_named_server_when_its_key_matches() {
    let fingerprint = "aa".repeat(32);
    let mut store = koshi_ipc::remote_servers::ServerStore::new();
    store
        .save_server(build_saved_server(
            Some("desk"),
            "desk.server:7654",
            &fingerprint,
        ))
        .expect("the store takes the record");
    let carried_state_folder_key = state_folder_key_for_fingerprint(&fingerprint);
    let selected_server =
        saved_server_for_carried_folder(&store, "desk", &carried_state_folder_key)
            .expect("the matching named server restores");
    assert_eq!(
        selected_server.server_addresses.list_addresses(),
        ["desk.server:7654"]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn carried_folder_refuses_restore_when_no_saved_server_holds_its_key() {
    let mut store = koshi_ipc::remote_servers::ServerStore::new();
    store
        .save_server(build_saved_server(
            Some("desk"),
            "desk.server:7654",
            &"bb".repeat(32),
        ))
        .expect("the store takes the record");
    let carried_state_folder_key = state_folder_key_for_fingerprint(&"aa".repeat(32));
    let restore_result = saved_server_for_carried_folder(&store, "desk", &carried_state_folder_key);
    assert_eq!(
        restore_result.expect_err("the mismatched server refuses"),
        "no saved server matches the carried folder for desk"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn carried_folder_refuses_restore_when_two_saved_servers_hold_its_key() {
    let fingerprint = "aa".repeat(32);
    let mut store = koshi_ipc::remote_servers::ServerStore::new();
    store
        .save_server(build_saved_server(
            Some("first"),
            "first.server:7654",
            &fingerprint,
        ))
        .expect("the store takes the first record");
    store
        .save_server(build_saved_server(
            Some("second"),
            "second.server:7654",
            &fingerprint,
        ))
        .expect("the store takes the second record");
    let carried_state_folder_key = state_folder_key_for_fingerprint(&fingerprint);
    let restore_result =
        saved_server_for_carried_folder(&store, "removed", &carried_state_folder_key);
    assert_eq!(
        restore_result.expect_err("two matching servers refuse"),
        "more than one saved server matches the carried folder for removed"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn close_waiters_are_taken_with_open_waiters() {
    let mut service = SessionFolderService::default();
    let (open_sender, _open_receiver) =
        std::sync::mpsc::channel::<koshi_ipc::router::RouterResult>();
    let (close_sender, _close_receiver) =
        std::sync::mpsc::channel::<koshi_ipc::router::RouterResult>();
    service.add_open_waiter("desk", open_sender);
    service.add_close_waiter("desk", close_sender);
    let (open_waiters, close_waiters) = service.take_folder_waiters("desk");
    assert_eq!(open_waiters.len(), 1);
    assert_eq!(close_waiters.len(), 1);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_store_the_previous_build_wrote_is_converted_before_the_router_reads_it() {
    let data_directory = tempfile::tempdir().expect("the temp folder makes");
    let server_store_path =
        koshi_ipc::remote_servers::resolve_server_store_path(data_directory.path());
    let saved_server = build_saved_server(Some("desk"), "desk.local:7654", &"aa".repeat(32));
    koshi_ipc::remote_servers::ServerStore::new()
        .write_server_store_to_path(&server_store_path)
        .expect("the store folder is made");
    std::fs::write(
        &server_store_path,
        format!(
            r#"{{"store_format":2,"saved_servers":[{{"server_name":"desk","server_address":"desk.local:7654","connection_token":"a secret","certificate_fingerprint":"{}","added_at":{{"secs_since_epoch":0,"nanos_since_epoch":0}},"last_used_at":null}}]}}"#,
            "aa".repeat(32)
        ),
    )
    .expect("the store of the previous build is written");

    let server_store = load_server_store(data_directory.path()).expect("the store converts");

    assert_eq!(server_store.saved_servers, vec![saved_server]);
    assert_eq!(
        koshi_ipc::remote_servers::ServerStore::load_server_store_from_path(&server_store_path)
            .expect("the converted store is on disk"),
        server_store
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_idle_minutes_come_from_a_block_that_names_the_server_or_any_of_its_addresses() {
    let mut saved_server = build_saved_server(Some("desk"), "192.0.2.20:7654", &"aa".repeat(32));
    saved_server.server_addresses = koshi_ipc::remote_servers::ServerAddresses::try_from(vec![
        "192.0.2.20:7654".to_string(),
        "100.101.102.103:7654".to_string(),
    ])
    .expect("two addresses");
    for (block_server_reference, expected_idle_minutes) in [
        ("desk", 30),
        ("192.0.2.20:7654", 30),
        ("100.101.102.103:7654", 30),
        (
            "lab",
            koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES,
        ),
    ] {
        let config_directory = tempfile::tempdir().expect("the temp folder makes");
        std::fs::write(
            config_directory.path().join("koshi.kdl"),
            format!(
                "version 1\nremote-server \"{block_server_reference}\" {{\n    \
                 session-folder-idle-minutes 30\n}}\n"
            ),
        )
        .expect("the config is written");

        assert_eq!(
            saved_server_idle_minutes(Some(config_directory.path()), &saved_server),
            expected_idle_minutes,
            "the block names {block_server_reference}"
        );
    }
}

/// The data directory of a machine that saved `desk` and `archive`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_data_directory_with_two_servers() -> tempfile::TempDir {
    let data_directory = tempfile::tempdir().expect("the temp folder makes");
    let mut server_store = koshi_ipc::remote_servers::ServerStore::new();
    for (server_name, server_address, certificate_fingerprint) in [
        ("desk", "desk.server:7654", "aa".repeat(32)),
        ("archive", "archive.server:7654", "bb".repeat(32)),
    ] {
        server_store
            .save_server(build_saved_server(
                Some(server_name),
                server_address,
                &certificate_fingerprint,
            ))
            .expect("the store takes the server");
    }
    server_store
        .write_server_store_to_path(&koshi_ipc::remote_servers::resolve_server_store_path(
            data_directory.path(),
        ))
        .expect("the store is written");
    data_directory
}

/// The state of a folder that is not mounted, with `folder_event`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_closed_folder_change(folder_event: Option<SessionFolderEvent>) -> SessionFolderChange {
    SessionFolderChange {
        mount_path: None,
        waiting_edits_change: WaitingEditsChange::Every {
            waiting_edits: Vec::new(),
        },
        is_server_reachable: true,
        folder_event,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_saved_event(file_name: &str) -> SessionFolderEvent {
    SessionFolderEvent::EditSaved {
        path_names: vec![file_name.to_string()],
    }
}

/// The two ends of one connection, and the handle that closes it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct TestFollowerConnection {
    terminal_end: koshi_ipc::transport::Connection,
    router_end: koshi_ipc::transport::Connection,
    connection_closer: ConnectionCloser,
}

/// Connect a terminal over the socket `socket_name` in `directory`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn connect_test_follower(directory: &Path, socket_name: &str) -> TestFollowerConnection {
    let socket_path = directory.join(socket_name);
    let socket_address = socket_path.to_str().expect("the socket path is text");
    let listener =
        koshi_ipc::transport::Listener::bind(socket_address).expect("the socket is bound");
    let terminal_end =
        koshi_ipc::transport::Connection::connect(socket_address).expect("the terminal connects");
    let router_end = listener.accept().expect("the router takes the terminal");
    let connection_closer = router_end
        .create_connection_closer()
        .expect("the closer is made");
    TestFollowerConnection {
        terminal_end,
        router_end,
        connection_closer,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_follower_gets_the_state_at_once_and_only_the_changes_of_its_own_server() {
    let data_directory = build_data_directory_with_two_servers();
    let mut service = SessionFolderService::default();
    let (desk_sender, desk_receiver) = std::sync::mpsc::sync_channel(8);
    let (archive_sender, archive_receiver) = std::sync::mpsc::sync_channel(8);
    let test_connection = connect_test_follower(data_directory.path(), "follower.sock");
    let desk_follower_number = service
        .add_folder_follower(
            data_directory.path(),
            "desk",
            desk_sender,
            test_connection.connection_closer.clone(),
            Instant::now(),
        )
        .expect("desk is saved");
    let archive_follower_number = service
        .add_folder_follower(
            data_directory.path(),
            "archive.server:7654",
            archive_sender,
            test_connection.connection_closer.clone(),
            Instant::now(),
        )
        .expect("archive is saved");
    assert_ne!(desk_follower_number, archive_follower_number);

    let desk_identity = service.folder_followers[0].server_identity.clone();
    service.send_whole_folder_state(&desk_identity, Some(build_saved_event("a.txt")));
    service.remove_folder_follower(desk_follower_number, Instant::now());
    service.send_whole_folder_state(&desk_identity, Some(build_saved_event("b.txt")));

    assert_eq!(
        desk_receiver.iter().collect::<Vec<_>>(),
        [
            build_closed_folder_change(None),
            build_closed_folder_change(Some(build_saved_event("a.txt"))),
        ]
    );
    assert_eq!(
        archive_receiver.try_iter().collect::<Vec<_>>(),
        [build_closed_folder_change(None)]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_follower_that_reads_too_slowly_is_dropped_with_its_connection_and_another_one_stays() {
    let data_directory = build_data_directory_with_two_servers();
    let mut service = SessionFolderService::default();
    let (slow_sender, slow_receiver) = std::sync::mpsc::sync_channel(1);
    let (quick_sender, quick_receiver) = std::sync::mpsc::sync_channel(8);
    let mut slow_connection = connect_test_follower(data_directory.path(), "slow.sock");
    let mut quick_connection = connect_test_follower(data_directory.path(), "quick.sock");
    for (change_sender, test_connection) in [
        (slow_sender, &slow_connection),
        (quick_sender, &quick_connection),
    ] {
        service
            .add_folder_follower(
                data_directory.path(),
                "desk",
                change_sender,
                test_connection.connection_closer.clone(),
                Instant::now(),
            )
            .expect("desk is saved");
    }

    let desk_identity = service.folder_followers[0].server_identity.clone();
    service.send_whole_folder_state(&desk_identity, Some(build_saved_event("a.txt")));

    assert_eq!(service.folder_followers.len(), 1);
    assert!(matches!(
        slow_connection.router_end.send(&1u8),
        Err(koshi_ipc::error::IpcError::Disconnected)
    ));
    assert!(matches!(
        slow_connection.terminal_end.recv::<u8>(),
        Err(koshi_ipc::error::IpcError::Disconnected)
    ));
    quick_connection
        .router_end
        .send(&1u8)
        .expect("the quick follower stays connected");
    assert_eq!(
        quick_connection
            .terminal_end
            .recv::<u8>()
            .expect("the quick follower reads"),
        1
    );
    assert_eq!(
        slow_receiver.iter().collect::<Vec<_>>(),
        [build_closed_folder_change(None)]
    );
    assert_eq!(
        quick_receiver.try_iter().collect::<Vec<_>>(),
        [
            build_closed_folder_change(None),
            build_closed_folder_change(Some(build_saved_event("a.txt"))),
        ]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_follow_of_a_server_that_is_not_saved_is_refused() {
    let data_directory = build_data_directory_with_two_servers();
    let mut service = SessionFolderService::default();
    let (change_sender, change_receiver) = std::sync::mpsc::sync_channel(1);
    assert_eq!(
        service.add_folder_follower(
            data_directory.path(),
            "printer",
            change_sender,
            connect_test_follower(data_directory.path(), "follower.sock").connection_closer,
            Instant::now()
        ),
        Err("no saved server is named printer".to_string())
    );
    assert_eq!(service.folder_followers.len(), 0);
    assert_eq!(change_receiver.iter().count(), 0);
}
