//! Tests for the NFS server's socket: its path, the peers it takes, and the
//! records of one connection.

use super::*;

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};

/// A session folder of a server that does not answer.
fn open_test_folder(data_directory: &Path) -> Arc<SessionFolder> {
    let saved_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:1".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: std::time::SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    Arc::new(SessionFolder::open(data_directory, &saved_server).expect("the folder opens"))
}

/// The record of a call with no arguments, with its record mark.
fn build_null_call_record(transaction_id: u32) -> Vec<u8> {
    let call_words = [
        transaction_id,
        0,
        2,
        100_003,
        3,
        0,
        1,
        20,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    let call_byte_count = u32::try_from(call_words.len() * 4).expect("the call is short");
    std::iter::once(call_byte_count | LAST_FRAGMENT_BIT)
        .chain(call_words)
        .flat_map(u32::to_be_bytes)
        .collect()
}

/// The NFS procedure that finds one name in a folder.
const LOOKUP_PROCEDURE: u32 = 3;

/// The NFS procedure that renames an entry.
const RENAME_PROCEDURE: u32 = 14;

/// The record of a call of this account with `entry_names` in the root folder,
/// with its record mark.
fn build_name_call_record(transaction_id: u32, procedure: u32, entry_names: &[&str]) -> Vec<u8> {
    // SAFETY: geteuid has no preconditions.
    let user_id = unsafe { libc::geteuid() };
    let mut call_bytes: Vec<u8> = [
        transaction_id,
        0,
        2,
        100_003,
        3,
        procedure,
        1,
        20,
        0,
        0,
        user_id,
        0,
        0,
        0,
        0,
    ]
    .into_iter()
    .flat_map(u32::to_be_bytes)
    .collect();
    for entry_name in entry_names {
        let name_byte_count = u32::try_from(entry_name.len()).expect("the name is short");
        call_bytes.extend(8_u32.to_be_bytes());
        call_bytes.extend(1_u64.to_be_bytes());
        call_bytes.extend(name_byte_count.to_be_bytes());
        call_bytes.extend(entry_name.as_bytes());
        call_bytes.resize(call_bytes.len().next_multiple_of(4), 0);
    }
    let call_byte_count = u32::try_from(call_bytes.len()).expect("the call is short");
    [
        (call_byte_count | LAST_FRAGMENT_BIT).to_be_bytes().to_vec(),
        call_bytes,
    ]
    .concat()
}

/// The transaction id of the next reply on `client_stream`.
fn read_reply_transaction_id(client_stream: &mut UnixStream) -> u32 {
    let mut length_bytes = [0u8; 4];
    client_stream
        .read_exact(&mut length_bytes)
        .expect("a reply arrives");
    let reply_byte_count = u32::from_be_bytes(length_bytes) & !LAST_FRAGMENT_BIT;
    let mut reply_bytes = vec![0u8; reply_byte_count as usize];
    client_stream
        .read_exact(&mut reply_bytes)
        .expect("the whole reply arrives");
    let transaction_id_bytes = reply_bytes[..4].try_into().expect("a reply has an id");
    u32::from_be_bytes(transaction_id_bytes)
}

#[test]
fn the_socket_path_is_the_state_folder_name_in_the_runtime_directory() {
    assert_eq!(
        build_nfs_socket_path(
            Path::new("/run/koshi"),
            Path::new("/home/user/data/session-folders/0123456789abcdef")
        ),
        Ok(PathBuf::from("/run/koshi/folder-0123456789abcdef.sock"))
    );
}

#[test]
fn a_runtime_directory_that_the_mount_command_does_not_take_is_refused() {
    for runtime_directory in ["/run/a,b", "/run/a>b"] {
        assert_eq!(
            build_nfs_socket_path(Path::new(runtime_directory), Path::new("/data/1f")),
            Err(format!(
                "the macOS mount command does not take the runtime directory \
                 {runtime_directory}: its path holds a comma, a \">\" or a byte that is not UTF-8"
            ))
        );
    }
}

#[test]
fn a_program_of_this_account_gets_no_answer_and_the_socket_file_goes_with_the_server() {
    let test_directory = tempfile::tempdir().expect("a test folder");
    let socket_path = test_directory.path().join("folder.sock");
    fs::write(&socket_path, b"left by a killed router").expect("the old file is written");
    let listener = bind_nfs_listener(&socket_path).expect("the socket binds");
    let folder = open_test_folder(test_directory.path());
    let server = start_nfs_server(folder, listener, socket_path.clone()).expect("a server");

    let mut client_stream = UnixStream::connect(&socket_path).expect("the program connects");
    let _ = client_stream.write_all(&build_null_call_record(1));
    let (reply_sender, reply_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reply_bytes = Vec::new();
        let _ = client_stream.read_to_end(&mut reply_bytes);
        let _ = reply_sender.send(reply_bytes);
    });
    let reply_bytes = reply_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the server closes the connection");
    assert_eq!(reply_bytes, Vec::<u8>::new());

    drop(server);
    assert!(!socket_path.exists());
}

#[test]
fn a_connection_answers_every_request_and_ends_when_it_closes() {
    let test_directory = tempfile::tempdir().expect("a test folder");
    let shared = Arc::new(SharedServer::new(
        open_test_folder(test_directory.path()),
        42,
    ));
    let (server_stream, mut client_stream) = UnixStream::pair().expect("a socket pair");
    let connection = Arc::new(NfsConnection::new(server_stream));
    start_connection_workers(&connection, &shared).expect("the workers start");

    let transaction_ids: Vec<u32> = (1..=100).collect();
    for transaction_id in &transaction_ids {
        client_stream
            .write_all(&build_null_call_record(*transaction_id))
            .expect("the request is sent");
    }
    let mut answered_ids: Vec<u32> = transaction_ids
        .iter()
        .map(|_| read_reply_transaction_id(&mut client_stream))
        .collect();
    answered_ids.sort_unstable();
    assert_eq!(answered_ids, transaction_ids);

    connection.close();
    assert_eq!(client_stream.read(&mut [0u8; 1]).expect("the end reads"), 0);
}

#[test]
fn a_record_in_parts_or_past_the_limit_ends_the_connection() {
    let too_long_byte_count = u32::try_from(MAX_RECORD_BYTE_COUNT + 1).expect("the limit fits");
    for record_mark in [4, too_long_byte_count | LAST_FRAGMENT_BIT] {
        let (server_stream, mut client_stream) = UnixStream::pair().expect("a socket pair");
        client_stream
            .write_all(&record_mark.to_be_bytes())
            .expect("the record mark is sent");
        assert_eq!(NfsConnection::new(server_stream).read_record(), None);
    }
}

/// Send `entry_names` with `procedure` once for each worker of a connection of
/// `folder`, then one call with no arguments. Checks that this last call gets
/// the first reply. Then drops `held_change` and closes the folder.
fn assert_waiting_calls_hold_no_worker(
    folder: Arc<SessionFolder>,
    procedure: u32,
    entry_names: &[&str],
    held_change: impl Sized,
) {
    let shared = Arc::new(SharedServer::new(Arc::clone(&folder), 42));
    let (server_stream, mut client_stream) = UnixStream::pair().expect("a socket pair");
    let connection = Arc::new(NfsConnection::new(server_stream));
    start_connection_workers(&connection, &shared).expect("the workers start");

    let waiting_call_count = u32::try_from(NFS_WORKER_COUNT).expect("the count fits");
    for transaction_id in 1..=waiting_call_count {
        client_stream
            .write_all(&build_name_call_record(
                transaction_id,
                procedure,
                entry_names,
            ))
            .expect("the call is sent");
    }
    let null_transaction_id = waiting_call_count + 1;
    client_stream
        .write_all(&build_null_call_record(null_transaction_id))
        .expect("the null call is sent");

    assert_eq!(
        read_reply_transaction_id(&mut client_stream),
        null_transaction_id
    );
    drop(held_change);
    connection.close();
    folder.close();
}

#[test]
fn a_rename_that_waits_for_desk_holds_no_worker_of_the_connection() {
    let test_directory = tempfile::tempdir().expect("a test folder");
    let folder = open_test_folder(test_directory.path());
    folder.write_unfinished_test_edit(&["notes.txt".to_string()]);
    assert_waiting_calls_hold_no_worker(folder, RENAME_PROCEDURE, &["notes.txt", "new.text"], ());
}

#[test]
fn a_lookup_that_waits_for_a_rename_holds_no_worker_of_the_connection() {
    let test_directory = tempfile::tempdir().expect("a test folder");
    let folder = open_test_folder(test_directory.path());
    let held_rename = folder.hold_test_rename("notes.txt", "new.text");
    assert_waiting_calls_hold_no_worker(
        Arc::clone(&folder),
        LOOKUP_PROCEDURE,
        &["new.text"],
        held_rename,
    );
}

#[test]
fn the_mounted_root_is_named_from_itself() {
    let test_directory = tempfile::tempdir().expect("a test folder");
    let shared = SharedServer::new(open_test_folder(test_directory.path()), 42);
    let (folder_path_names, entry_name) = split_replay_path(&[]);
    let root_descriptor =
        open_replay_folder(test_directory.path(), folder_path_names).expect("the root opens");
    set_present_mode(&shared, &root_descriptor, entry_name).expect("the root takes its own mode");
    shared.folder.close();
}

#[test]
fn a_record_that_comes_late_is_read_past_the_read_timeout_of_the_socket() {
    let (server_stream, mut client_stream) = UnixStream::pair().expect("a socket pair");
    server_stream
        .set_read_timeout(Some(Duration::from_millis(20)))
        .expect("set the socket's read timeout");
    let late_record = build_null_call_record(7);
    let record_bytes = late_record[4..].to_vec();
    let sending_thread = std::thread::spawn(move || {
        for late_part in [&late_record[..4], &late_record[4..]] {
            std::thread::sleep(Duration::from_millis(100));
            client_stream
                .write_all(late_part)
                .expect("the late part is sent");
        }
        client_stream
    });

    assert_eq!(
        NfsConnection::new(server_stream).read_record(),
        Some(record_bytes)
    );
    drop(sending_thread.join().expect("the sending thread ends"));
}

#[test]
fn the_mount_options_name_the_socket_and_let_the_system_decide_access() {
    assert_eq!(
        format_mount_options(Path::new("/run/koshi/desk.sock")),
        "noexec,nosuid,nodev,vers=3,proto=ticotsord,port=/run/koshi/desk.sock,mountport=/run/koshi/desk.sock,noac,\
         locallocks,soft,intr,noacl,noopaque_auth,dumbtimer,timeo=100,retrans=1,deadtimeout=60"
    );
}
