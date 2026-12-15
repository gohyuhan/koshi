//! A production `SessionFolder` against a real router and its TLS
//! listener: shared dialing, kept listings, watched changes, a
//! router restart, an unreachable desk, and a revoked grant.

mod common;

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use koshi_daemon::session_folder::{
    FolderListing, SessionFolder, SessionFolderError, ROOT_ENTRY_ID,
};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::file_service::FileEntryKind;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::REMOTE_REFUSED;
use koshi_ipc::router::{resolve_router_endpoint_path, RouterRequestKind, RouterResult};
use koshi_ipc::transport::Connection;

use common::{
    build_short_test_directory, connect_to_router, create_session,
    resolve_runtime_directory_under_home, send_router_request, start_router_with_remote_access,
    RunningRouter, RunningSessions, WAIT_DURATION,
};

/// One router with remote access on, one running session, and one
/// viewer state directory.
struct SessionFolderTestSession {
    server_home_directory: tempfile::TempDir,
    router: Option<RunningRouter>,
    router_connection: Connection,
    _session_processes: RunningSessions,
    listener_address: SocketAddr,
    certificate_fingerprint: String,
    runtime_directory: PathBuf,
    viewer_state_directory: tempfile::TempDir,
    granted_token: ConnectionToken,
}

fn start_session_folder_test_session() -> SessionFolderTestSession {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(server_home_directory.path(), &runtime_directory, "");
    let created_session = create_session(&mut router_connection);
    let granted_token = grant_token(&mut router_connection, TokenScope::HostWide);
    SessionFolderTestSession {
        server_home_directory,
        router: Some(router),
        router_connection,
        _session_processes: RunningSessions {
            runtime_directory: runtime_directory.clone(),
            session_addresses: vec![created_session],
        },
        listener_address,
        certificate_fingerprint,
        runtime_directory,
        viewer_state_directory: tempfile::tempdir().expect("the viewer temp folder makes"),
        granted_token,
    }
}

impl SessionFolderTestSession {
    /// Open a `SessionFolder` for this test's saved server.
    fn open_session_folder(&self) -> SessionFolder {
        let saved_server = SavedServer {
            server_name: Some("desk".to_string()),
            server_address: self.listener_address.to_string(),
            connection_token: self.granted_token.clone(),
            certificate_fingerprint: Some(self.certificate_fingerprint.clone()),
            added_at: SystemTime::UNIX_EPOCH,
            last_used_at: None,
        };
        SessionFolder::open(self.viewer_state_directory.path(), &saved_server)
            .expect("the session folder opens")
    }

    /// End the router process. Dropping `RunningRouter` ends it.
    fn end_router(&mut self) {
        drop(self.router.take());
    }
}

fn grant_token(router_connection: &mut Connection, scope: TokenScope) -> ConnectionToken {
    match send_router_request(
        router_connection,
        RouterRequestKind::GrantToken {
            identity: "viewer".to_string(),
            scope,
            expires_in: None,
        },
    ) {
        RouterResult::Granted {
            connection_token, ..
        } => connection_token,
        unexpected_result => panic!("the grant was answered with {unexpected_result:?}"),
    }
}

/// The path names of `path` from its root.
fn path_names_of(path: &Path) -> Vec<String> {
    let (parent_path, final_name) = match (path.parent(), path.file_name()) {
        (Some(parent_path), Some(final_name)) => (
            parent_path.to_path_buf(),
            Some(final_name.to_string_lossy().into_owned()),
        ),
        _ => (path.to_path_buf(), None),
    };
    let canonical_parent_path = std::fs::canonicalize(&parent_path).unwrap_or(parent_path);
    let mut path_names = component_names_of(&canonical_parent_path);
    if let Some(final_name) = final_name {
        path_names.push(final_name);
    }
    path_names
}

/// The stored names of `path`'s components, from a canonical path.
fn component_names_of(path: &Path) -> Vec<String> {
    let mut path_names: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_chars = drive_text.chars();
                if let (Some(drive_letter), Some(':')) =
                    (drive_text_chars.next(), drive_text_chars.next())
                {
                    if drive_text_chars.next().is_none() {
                        path_names.push(drive_letter.to_ascii_uppercase().to_string());
                    }
                }
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => path_names.push("..".to_string()),
            Component::Normal(name) => {
                path_names.push(name.to_string_lossy().into_owned());
            }
        }
    }
    path_names
}

fn write_file(path: &Path, content_bytes: &[u8]) {
    std::fs::write(path, content_bytes).expect("the test file writes");
}

/// Sorted entry names of one listing, for exact comparisons.
fn sorted_entry_names(listing: &FolderListing) -> Vec<String> {
    let mut entry_names: Vec<String> = listing
        .entries
        .iter()
        .map(|folder_entry| folder_entry.entry_name.clone())
        .collect();
    entry_names.sort();
    entry_names
}

/// The one subject folder this test session makes under the server
/// home; returns its path and its entry name in the root listing.
fn make_subject_folder(test_session: &SessionFolderTestSession) -> (PathBuf, String) {
    let subject_folder = test_session.server_home_directory.path().join("subject");
    std::fs::create_dir(&subject_folder).expect("the subject folder makes");
    (subject_folder, "subject".to_string())
}

/// Look the subject folder up from the root, one stored name at
/// a time, and return its id.
fn lookup_subject_entry_in(folder: &SessionFolder, subject_folder: &Path) -> u64 {
    let mut parent_entry_id = ROOT_ENTRY_ID;
    for path_name in path_names_of(subject_folder) {
        parent_entry_id = folder
            .lookup_entry(parent_entry_id, &path_name)
            .expect("each path name looks up")
            .entry_id;
    }
    parent_entry_id
}

/// Look the subject folder up from the root and return its id.
fn lookup_subject_entry(folder: &SessionFolder, subject_folder: &Path) -> u64 {
    lookup_subject_entry_in(folder, subject_folder)
}

#[test]
fn two_threads_listing_a_fresh_folder_both_answer_the_same_root_listing() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let _ = path_names_of(&subject_folder);
    let folder = Arc::new(test_session.open_session_folder());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut listing_threads = Vec::new();
    for _ in 0..2 {
        let folder = Arc::clone(&folder);
        let barrier = Arc::clone(&barrier);
        listing_threads.push(std::thread::spawn(move || {
            barrier.wait();
            folder.list_folder(ROOT_ENTRY_ID)
        }));
    }
    let mut listings: Vec<Vec<String>> = Vec::new();
    for listing_thread in listing_threads {
        let listing = listing_thread
            .join()
            .expect("the listing thread ends")
            .expect("the root listing answers");
        listings.push(sorted_entry_names(&listing));
    }
    assert_eq!(listings.len(), 2);
    assert_eq!(listings[0], listings[1]);
    let first_path_name = path_names_of(&subject_folder)[0].clone();
    assert!(
        listings[0].contains(&first_path_name),
        "the root listing holds the first path name: {:?}",
        listings[0]
    );
    // A call after the two listings answers on the same live connection.
    let subject_listing = folder.list_folder(lookup_subject_entry(&folder, &subject_folder));
    assert!(subject_listing.is_ok());
    folder.close();
}

#[test]
fn desk_change_to_watched_file_makes_next_range_read_return_new_bytes() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let file_path = subject_folder.join("notes.txt");
    write_file(&file_path, b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let subject_listing = folder
        .list_folder(subject_entry_id)
        .expect("the subject folder lists");
    assert_eq!(sorted_entry_names(&subject_listing), ["notes.txt"]);
    let notes_entry_id = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up")
        .entry_id;
    let mut first_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(notes_entry_id, 0, 100, &mut first_bytes)
        .expect("the first read answers");
    assert_eq!(first_bytes, b"hello notes");
    write_file(&file_path, b"HELLO NOTES v2");
    let deadline = Instant::now() + WAIT_DURATION;
    let final_bytes = loop {
        let mut read_bytes: Vec<u8> = Vec::new();
        folder
            .read_file_range(notes_entry_id, 0, 100, &mut read_bytes)
            .expect("the range read answers");
        if read_bytes == b"HELLO NOTES v2" {
            break read_bytes;
        }
        assert!(
            Instant::now() < deadline,
            "the watched change never arrived: {:?}",
            String::from_utf8_lossy(&read_bytes)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(final_bytes, b"HELLO NOTES v2");
    let current_attributes = folder
        .read_entry_attributes(notes_entry_id)
        .expect("the attributes read");
    assert_eq!(current_attributes.file_length_bytes, 14);
    assert_eq!(current_attributes.entry_kind, FileEntryKind::RegularFile);
    folder.close();
}

#[test]
fn second_list_folder_of_watched_folder_shows_the_added_file() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let first_listing = folder
        .list_folder(subject_entry_id)
        .expect("the first listing answers");
    assert_eq!(sorted_entry_names(&first_listing), ["notes.txt"]);
    write_file(&subject_folder.join("added.txt"), b"new");
    let deadline = Instant::now() + WAIT_DURATION;
    let final_listing = loop {
        let listing = folder
            .list_folder(subject_entry_id)
            .expect("the folder lists");
        if sorted_entry_names(&listing) == ["added.txt", "notes.txt"] {
            break listing;
        }
        assert!(
            Instant::now() < deadline,
            "the added file never showed: {:?}",
            sorted_entry_names(&listing)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        sorted_entry_names(&final_listing),
        ["added.txt", "notes.txt"]
    );
    folder.close();
}

#[test]
fn router_restart_makes_next_listing_ask_desk_again_and_answer() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let root_listing = folder.list_folder(ROOT_ENTRY_ID).expect("the root lists");
    let first_path_name = path_names_of(&subject_folder)[0].clone();
    assert!(sorted_entry_names(&root_listing).contains(&first_path_name));
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let subject_listing = folder
        .list_folder(subject_entry_id)
        .expect("the subject lists");
    assert_eq!(sorted_entry_names(&subject_listing), ["notes.txt"]);

    let endpoint_before_restart = EndpointFile::load_from_path(&resolve_router_endpoint_path(
        &test_session.runtime_directory,
    ))
    .expect("the router advertises its socket");
    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::Restart,
        ),
        RouterResult::Restarting
    );
    let endpoint_deadline = Instant::now() + WAIT_DURATION;
    loop {
        match EndpointFile::load_from_path(&resolve_router_endpoint_path(
            &test_session.runtime_directory,
        )) {
            Ok(advertised_endpoint)
                if advertised_endpoint.connection_token.expose_secret()
                    != endpoint_before_restart.connection_token.expose_secret() =>
            {
                break;
            }
            _ => {
                assert!(
                    Instant::now() < endpoint_deadline,
                    "the restarted router never advertised itself"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
    drop(connect_to_router(&test_session.runtime_directory));

    write_file(&subject_folder.join("after-restart.txt"), b"back");
    // The kept listing answers until the watch reader processes
    // the ended link; poll until the re-listing carries the file.
    let restart_deadline = Instant::now() + WAIT_DURATION;
    let restarted_listing = loop {
        let listing = folder
            .list_folder(subject_entry_id)
            .expect("the subject lists after the restart");
        if sorted_entry_names(&listing) == ["after-restart.txt", "notes.txt"] {
            break listing;
        }
        assert!(
            Instant::now() < restart_deadline,
            "the restarted listing never arrived: {:?}",
            sorted_entry_names(&listing)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        sorted_entry_names(&restarted_listing),
        ["after-restart.txt", "notes.txt"]
    );
    folder.close();
}

#[test]
fn router_gone_unheld_range_read_answers_unreachable_after_ten_seconds() {
    let mut test_session = start_session_folder_test_session();
    let folder = test_session.open_session_folder();
    test_session.end_router();
    let call_start = Instant::now();
    let lookup_outcome = folder.lookup_entry(ROOT_ENTRY_ID, "anything.txt");
    let elapsed = call_start.elapsed();
    match lookup_outcome {
        Err(SessionFolderError::Unreachable) => {}
        other => panic!("the lookup outcome is {other:?}"),
    }
    assert!(elapsed >= Duration::from_secs(10), "elapsed is {elapsed:?}");
    assert!(elapsed < Duration::from_secs(13), "elapsed is {elapsed:?}");
    folder.close();
}

#[test]
fn router_gone_held_watched_attributes_answer_at_once() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    folder
        .list_folder(subject_entry_id)
        .expect("the subject lists");
    let found_notes = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up");
    let held_attributes = found_notes.attributes.clone();
    assert_eq!(held_attributes.file_length_bytes, 11);
    assert_eq!(held_attributes.entry_kind, FileEntryKind::RegularFile);
    test_session.end_router();
    let call_start = Instant::now();
    let answered_attributes = folder
        .read_entry_attributes(found_notes.entry_id)
        .expect("the held attributes answer");
    let elapsed = call_start.elapsed();
    assert_eq!(answered_attributes, held_attributes);
    assert!(elapsed < Duration::from_secs(2), "elapsed is {elapsed:?}");
    folder.close();
}

#[test]
fn revoked_grant_answers_grant_refused_without_another_dial() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    folder
        .list_folder(subject_entry_id)
        .expect("the subject lists");
    let found_notes = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up");
    let revoke_answer = send_router_request(
        &mut test_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    );
    assert_eq!(
        revoke_answer,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );
    // A call that needs desk redials once, is refused, and latches.
    let first_outcome = folder.lookup_entry(ROOT_ENTRY_ID, "unheld-name.txt");
    match first_outcome {
        Err(SessionFolderError::GrantRefused { message }) => {
            assert_eq!(message, REMOTE_REFUSED);
        }
        other => panic!("the first outcome is {other:?}"),
    }
    let second_call_start = Instant::now();
    let second_outcome = folder.read_entry_attributes(found_notes.entry_id);
    let second_elapsed = second_call_start.elapsed();
    match second_outcome {
        Err(SessionFolderError::GrantRefused { message }) => {
            assert_eq!(message, REMOTE_REFUSED);
        }
        other => panic!("the second outcome is {other:?}"),
    }
    assert!(
        second_elapsed < Duration::from_secs(2),
        "elapsed is {second_elapsed:?}"
    );
    folder.close();
}

#[test]
fn read_link_and_range_of_a_file_answer_over_tls() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let file_path = subject_folder.join("notes.txt");
    write_file(&file_path, b"hello notes");
    #[cfg(unix)]
    std::os::unix::fs::symlink("notes.txt", subject_folder.join("link.txt"))
        .expect("the symlink makes");
    #[cfg(windows)]
    std::os::windows::fs::symlink_file("notes.txt", subject_folder.join("link.txt"))
        .expect("the symlink makes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let notes_entry_id = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up")
        .entry_id;
    let mut range_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(notes_entry_id, 6, 5, &mut range_bytes)
        .expect("the range reads");
    assert_eq!(range_bytes, b"notes");
    let link_entry_id = folder
        .lookup_entry(subject_entry_id, "link.txt")
        .expect("the link looks up")
        .entry_id;
    let link_target = folder
        .read_link(link_entry_id)
        .expect("the link target reads");
    assert_eq!(link_target, Some(vec!["notes.txt".to_string()]));
    // A second range read of the kept bytes answers the same slice.
    let mut second_range_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(notes_entry_id, 0, 11, &mut second_range_bytes)
        .expect("the second range reads");
    assert_eq!(second_range_bytes, b"hello notes");
    let mut stream_reader = std::io::Cursor::new(second_range_bytes.clone());
    let mut first_byte = [0u8; 1];
    stream_reader
        .read_exact(&mut first_byte)
        .expect("the byte reads");
    assert_eq!(first_byte, [b'h']);
    folder.close();
}

#[test]
fn torn_middle_run_returns_full_requested_byte_count_with_remaining_blocks_fetched() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let file_path = subject_folder.join("notes.bin");
    let block_byte_count = 256 * 1024usize;
    let patterned_file = |first_block_seed: u8| -> Vec<u8> {
        let mut file_bytes: Vec<u8> = Vec::new();
        for block_index in 0..3u8 {
            file_bytes.extend(std::iter::repeat_n(
                first_block_seed + block_index,
                block_byte_count,
            ));
        }
        file_bytes
    };
    write_file(&file_path, &patterned_file(0xA0));
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let notes_entry_id = folder
        .lookup_entry(subject_entry_id, "notes.bin")
        .expect("the notes file looks up")
        .entry_id;
    // Cache blocks zero and two under the first version. No
    // listing of the subject folder happens, so no watch stands
    // and the kept attributes stay at the first version.
    let mut block_zero_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            0,
            block_byte_count as u64,
            &mut block_zero_bytes,
        )
        .expect("block zero reads");
    assert_eq!(block_zero_bytes.len(), block_byte_count);
    assert!(block_zero_bytes.iter().all(|byte| *byte == 0xA0));
    let mut block_two_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            (2 * block_byte_count) as u64,
            block_byte_count as u64,
            &mut block_two_bytes,
        )
        .expect("block two reads");
    assert_eq!(block_two_bytes.len(), block_byte_count);
    assert!(block_two_bytes.iter().all(|byte| *byte == 0xA2));
    // Desk changes every block. The middle block fetch now tears
    // against the kept version; the read must still return the
    // full requested count, with later blocks fetched from desk.
    write_file(&file_path, &patterned_file(0xB0));
    let mut full_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            0,
            (3 * block_byte_count) as u64,
            &mut full_bytes,
        )
        .expect("the full read answers");
    assert_eq!(full_bytes.len(), 3 * block_byte_count);
    assert!(full_bytes[..block_byte_count]
        .iter()
        .all(|byte| *byte == 0xA0));
    assert!(full_bytes[block_byte_count..2 * block_byte_count]
        .iter()
        .all(|byte| *byte == 0xB1));
    assert!(full_bytes[2 * block_byte_count..]
        .iter()
        .all(|byte| *byte == 0xB2));
    // Nothing of the torn read was cached: a second full read
    // asks desk and returns the new version whole.
    let mut second_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            0,
            (3 * block_byte_count) as u64,
            &mut second_bytes,
        )
        .expect("the second full read answers");
    assert_eq!(second_bytes.len(), 3 * block_byte_count);
    assert!(second_bytes[..block_byte_count]
        .iter()
        .all(|byte| *byte == 0xB0));
    assert!(second_bytes[block_byte_count..2 * block_byte_count]
        .iter()
        .all(|byte| *byte == 0xB1));
    assert!(second_bytes[2 * block_byte_count..]
        .iter()
        .all(|byte| *byte == 0xB2));
    folder.close();
}
