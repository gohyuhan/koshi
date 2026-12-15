//! Tests for opening a session folder: the fingerprint refusal,
//! the format gate, private modes, the torn-fetch store decision,
//! and the drive-machine root listing builder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use koshi_ipc::file_service::FileServiceAttributes;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_link::file_service_client::FileRangeAnswer;

use super::*;

const TEST_FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn make_saved_server(certificate_fingerprint: Option<String>) -> SavedServer {
    SavedServer {
        server_name: Some("desk".to_string()),
        server_address: "127.0.0.1:4242".to_string(),
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint,
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
    }
}

fn server_state_folder_path(state_directory: &Path) -> PathBuf {
    let server_key = compute_fnv1a_64_hex(TEST_FINGERPRINT.as_bytes());
    state_directory.join("session-folders").join(server_key)
}

fn sorted_entry_names(folder_path: &Path) -> Vec<String> {
    let mut entry_names: Vec<String> = std::fs::read_dir(folder_path)
        .expect("the folder reads")
        .map(|folder_entry| {
            folder_entry
                .expect("the folder entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entry_names.sort();
    entry_names
}

#[test]
fn format_file_holding_2_fails_open_with_unknown_state_format_and_changes_nothing() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let server_folder_path = server_state_folder_path(state_directory.path());
    std::fs::create_dir_all(&server_folder_path).expect("the server folder makes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server_folder_path, std::fs::Permissions::from_mode(0o700))
            .expect("the folder mode sets");
    }
    std::fs::write(server_folder_path.join("format"), "2\n").expect("the format writes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let open_result = SessionFolder::open(state_directory.path(), &saved_server);
    match open_result {
        Err(SessionFolderError::UnknownStateFormat { found_text }) => {
            assert_eq!(found_text, "2\n");
        }
        other => panic!("the open outcome is {:?}", other.map(|_| "opened")),
    }
    assert_eq!(sorted_entry_names(&server_folder_path), ["format"]);
    assert_eq!(
        std::fs::read_to_string(server_folder_path.join("format")).expect("the format reads"),
        "2\n"
    );
}

#[test]
fn saved_server_without_fingerprint_fails_open_and_creates_no_folder() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(None);
    let open_result = SessionFolder::open(state_directory.path(), &saved_server);
    assert!(matches!(
        open_result,
        Err(SessionFolderError::NoCertificateFingerprint)
    ));
    assert_eq!(
        sorted_entry_names(state_directory.path()),
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn state_folder_is_mode_0700_and_files_are_mode_0600_on_unix() {
    use std::os::unix::fs::PermissionsExt;

    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let server_folder_path = server_state_folder_path(state_directory.path());
    let folder_mode = std::fs::metadata(&server_folder_path)
        .expect("the folder metadata reads")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(folder_mode, 0o700);
    let format_mode = std::fs::metadata(server_folder_path.join("format"))
        .expect("the format metadata reads")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(format_mode, 0o600);
    assert_eq!(
        std::fs::read_to_string(server_folder_path.join("format")).expect("the format reads"),
        "1\n"
    );
    let cache_mode = std::fs::metadata(server_folder_path.join("cache"))
        .expect("the cache metadata reads")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(cache_mode, 0o700);
    folder.close();
}

#[test]
fn torn_fetch_rejects_bytes_and_marks_attributes_unknown() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let path_names = vec!["notes.txt".to_string()];
    lock(&folder.shared.kept_entries).store_entry_attributes(
        &path_names,
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::RegularFile,
            file_length_bytes: 5,
            file_version: "v1".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
        },
    );
    let fetched_bytes = b"hello".to_vec();
    let torn_answer = FileRangeAnswer {
        head_file_version: "v1".to_string(),
        trailer_file_version: "v2".to_string(),
        byte_count_read: 5,
    };
    let cached_whole =
        folder.cache_fetched_range_if_whole(&path_names, "v1", &torn_answer, 5, 0, &fetched_bytes);
    assert!(!cached_whole);
    assert_eq!(
        folder
            .shared
            .range_cache
            .read_block(&path_names, "v1", 0, 5),
        None
    );
    assert!(lock(&folder.shared.kept_entries)
        .get_kept_attributes(&path_names)
        .is_none());
    // A whole fetch under the same version caches its block.
    lock(&folder.shared.kept_entries).store_entry_attributes(
        &path_names,
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::RegularFile,
            file_length_bytes: 5,
            file_version: "v1".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
        },
    );
    let whole_answer = FileRangeAnswer {
        head_file_version: "v1".to_string(),
        trailer_file_version: "v1".to_string(),
        byte_count_read: 5,
    };
    let cached_whole =
        folder.cache_fetched_range_if_whole(&path_names, "v1", &whole_answer, 5, 0, &fetched_bytes);
    assert!(cached_whole);
    assert_eq!(
        folder
            .shared
            .range_cache
            .read_block(&path_names, "v1", 0, 5),
        Some(b"hello".to_vec())
    );
    folder.close();
}

#[test]
fn drive_machine_root_listing_holds_drive_names_with_their_attributes() {
    let drive_path_name_lists = vec![vec!["C".to_string()], vec!["D".to_string()]];
    let mut attributes_by_drive_name: HashMap<String, FileServiceAttributes> = HashMap::new();
    attributes_by_drive_name.insert(
        "C".to_string(),
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::Directory,
            file_length_bytes: 0,
            file_version: "c-v1".to_string(),
            unix_mode: 0o755,
            modified_time_unix_ns: 3,
        },
    );
    attributes_by_drive_name.insert(
        "D".to_string(),
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::Directory,
            file_length_bytes: 0,
            file_version: "d-v1".to_string(),
            unix_mode: 0o755,
            modified_time_unix_ns: 4,
        },
    );
    let folder_listing =
        build_drive_root_listing(&drive_path_name_lists, &attributes_by_drive_name)
            .expect("the listing builds");
    assert_eq!(folder_listing.entries.len(), 2);
    assert_eq!(folder_listing.entries[0].entry_name, "C");
    assert_eq!(folder_listing.entries[0].attributes.file_version, "c-v1");
    assert_eq!(folder_listing.entries[1].entry_name, "D");
    assert_eq!(folder_listing.entries[1].attributes.file_version, "d-v1");
    assert_eq!(
        folder_listing.unrepresentable_entry_names,
        Vec::<String>::new()
    );
    let missing_attributes = build_drive_root_listing(
        &drive_path_name_lists,
        &HashMap::from([("C".to_string(), attributes_by_drive_name["C"].clone())]),
    );
    assert!(missing_attributes.is_none());
}

#[test]
fn kept_attributes_unknown_after_torn_fetch_plan_asks_desk() {
    // A standalone record with unknown attributes never answers a
    // plan: the next use asks desk once.
    let mut kept = kept_entries::KeptEntries::new();
    kept.store_entry_attributes(
        &["notes.txt".to_string()],
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::RegularFile,
            file_length_bytes: 5,
            file_version: "v1".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
        },
    );
    kept.mark_attributes_unknown(&["notes.txt".to_string()]);
    assert_eq!(
        kept.plan_read_entry_attributes(&["notes.txt".to_string()]),
        KeptEntryPlan::AskDesk
    );
}

#[test]
fn call_timeout_fails_the_call_alone_with_unreachable() {
    assert!(matches!(
        classify_call_failure(FileServiceCallError::CallTimedOut, true),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::CallTimedOut, false),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::StreamLimitReached, true),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
}

#[test]
fn connection_ended_on_dead_link_ends_the_connection_only() {
    assert!(matches!(
        classify_call_failure(FileServiceCallError::ConnectionEnded, false),
        CallFailure::EndConnection
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::ConnectionEnded, true),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
}

#[test]
fn refused_call_fails_with_the_exact_refusal() {
    assert!(matches!(
        classify_call_failure(
            FileServiceCallError::Refused(FileServiceRefusal::NotFound),
            true
        ),
        CallFailure::FailCall(SessionFolderError::Refused(FileServiceRefusal::NotFound))
    ));
}

#[test]
fn root_kind_refusal_ends_the_dial_with_the_refusal() {
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::Refused(FileServiceRefusal::NotFound)),
        RootKindFailure::EndDial(SessionFolderError::Refused(FileServiceRefusal::NotFound))
    ));
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::MalformedAnswer {
            error_detail: "bad roots".to_string(),
        }),
        RootKindFailure::EndDial(SessionFolderError::MalformedAnswer {
            error_detail: detail
        }) if detail == "bad roots"
    ));
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::CallTimedOut),
        RootKindFailure::EndDial(SessionFolderError::Unreachable)
    ));
}

#[test]
fn root_kind_connection_ended_retries_the_dial() {
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::ConnectionEnded),
        RootKindFailure::RetryDial
    ));
}

#[test]
fn ensure_live_connection_rejects_an_expired_wait_without_changing_the_slot() {
    let directory = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open(directory.path(), &server).unwrap();
    *lock(&folder.shared.connection_slot) = ConnectionSlot::Dialing;
    let expired = Instant::now() - UNREACHABLE_READ_WAIT_DURATION;
    assert!(matches!(
        folder.shared.ensure_live_connection(expired),
        Err(SessionFolderError::Unreachable)
    ));
    assert!(matches!(
        *lock(&folder.shared.connection_slot),
        ConnectionSlot::Dialing
    ));
    *lock(&folder.shared.connection_slot) = ConnectionSlot::Idle;
    assert!(matches!(
        folder.shared.ensure_live_connection(expired),
        Err(SessionFolderError::Unreachable)
    ));
}

#[test]
fn exclusive_state_lease_ends_at_close_or_drop() {
    let directory = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let open = || SessionFolder::open(directory.path(), &server);
    let first = open().unwrap();
    let SessionFolderError::StateFolder(lock_error) = open().err().unwrap() else {
        panic!("expected a lease conflict")
    };
    assert_eq!(lock_error.kind(), io::ErrorKind::WouldBlock);
    let id = first.assign_entry_id(ROOT_ENTRY_ID, "folder").unwrap();
    first.close();
    assert!(matches!(
        first.list_folder(ROOT_ENTRY_ID),
        Err(SessionFolderError::Unreachable)
    ));
    let second = open().unwrap();
    assert_eq!(second.assign_entry_id(ROOT_ENTRY_ID, "folder").unwrap(), id);
    drop(second);
    assert_eq!(
        open().unwrap().resolve_entry_path_names(id).unwrap(),
        ["folder"]
    );
}

#[test]
fn unwritable_id_snapshot_stops_id_publication() {
    let directory = tempfile::tempdir().unwrap();
    let folder = SessionFolder::open(
        directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .unwrap();
    let path = &folder.shared.ids_file_path;
    *lock(&folder.shared.id_append_lock) = Some(std::fs::File::open(path).unwrap());
    let blocked_path = path.with_extension("new");
    std::fs::create_dir(&blocked_path).unwrap();
    for entry_name in ["a", "a", "b"] {
        assert!(matches!(
            folder.assign_entry_id(ROOT_ENTRY_ID, entry_name),
            Err(SessionFolderError::StateFolder(_))
        ));
    }
    std::fs::remove_dir(blocked_path).unwrap();
}

#[test]
fn failed_append_open_leaves_no_unsaved_id() {
    let directory = tempfile::tempdir().unwrap();
    let folder = SessionFolder::open(
        directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .unwrap();
    let ids_path = folder.shared.ids_file_path.clone();
    let saved_ids = std::fs::read(&ids_path).unwrap();
    *lock(&folder.shared.id_append_lock) = None;
    std::fs::remove_file(&ids_path).unwrap();
    std::fs::create_dir(&ids_path).unwrap();
    assert!(matches!(
        folder.assign_entry_id(ROOT_ENTRY_ID, "a"),
        Err(SessionFolderError::StateFolder(_))
    ));
    assert_eq!(
        lock(&folder.shared.id_table).find_entry_id(ROOT_ENTRY_ID, "a"),
        None
    );
    std::fs::remove_dir(&ids_path).unwrap();
    std::fs::write(&ids_path, saved_ids).unwrap();
    let entry_id = folder.assign_entry_id(ROOT_ENTRY_ID, "a").unwrap();
    assert_eq!(
        folder.resolve_entry_path_names(entry_id).unwrap(),
        ["a".to_string()]
    );
}

#[test]
fn local_file_lives_in_local_store_without_desk_and_unmount_clears_mounted_state() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let created = folder
        .create_file(ROOT_ENTRY_ID, ".DS_Store")
        .expect("the local file creates");
    assert_eq!(created.attributes.entry_kind, FileEntryKind::RegularFile);
    assert_eq!(created.attributes.file_length_bytes, 0);
    assert_eq!(created.attributes.unix_mode & 0o111, 0);
    folder
        .write_file_range(created.entry_id, 1, b"xy")
        .expect("the local write lands");
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(created.entry_id, 0, 4, &mut read_bytes)
        .expect("the local read lands");
    assert_eq!(read_bytes, [0, b'x', b'y']);
    folder
        .truncate_file(created.entry_id, 2)
        .expect("the local truncate lands");
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(created.entry_id, 0, 4, &mut read_bytes)
        .expect("the local read lands");
    assert_eq!(read_bytes, [0, b'x']);

    let spooled_path = vec![
        "home".to_string(),
        "user".to_string(),
        "notes.txt".to_string(),
    ];
    folder
        .shared
        .spool
        .write(&spooled_path, "version-1", 3, 0, b"hey")
        .expect("the spool write lands");
    folder.unmount().expect("the unmount finishes");

    let server_folder_path = server_state_folder_path(state_directory.path());
    assert_eq!(
        sorted_entry_names(&server_folder_path),
        ["format", "outbox"]
    );
    drop(folder);
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder reopens");
    let entries = folder.list_outbox_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].outbox_state, OutboxEntryState::NeedsChoice);

    let shown = folder
        .answer_outbox_entry(entries[0].entry_number, OutboxAnswer::Show)
        .expect("the show answers")
        .expect("the entry shows");
    assert_eq!(shown.path_names, spooled_path);
    assert_eq!(shown.written_ranges.len(), 1);
    assert_eq!(shown.written_ranges[0].start_offset_byte_count, 0);
    assert_eq!(shown.written_ranges[0].byte_count, 3);
    assert_eq!(shown.file_length_bytes, 3);
    assert_eq!(folder.list_outbox_entries().len(), 1);

    folder
        .answer_outbox_entry(entries[0].entry_number, OutboxAnswer::Discard)
        .expect("the discard answers");
    assert!(folder.list_outbox_entries().is_empty());
}

#[test]
fn folder_mount_lifetime_tracks_attached_terminals_and_grant_end() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open_with_idle_minutes(state_directory.path(), &saved_server, 10)
        .expect("the folder opens");
    let start = Instant::now();
    assert!(!folder.is_mounted());
    assert!(!folder.should_attempt_idle_unmount(start));
    folder.attach_terminal(start);
    assert!(folder.is_mounted());
    assert_eq!(folder.attached_terminal_count(), 1);
    assert!(!folder.should_attempt_idle_unmount(start + UNREACHABLE_READ_WAIT_DURATION));
    folder.detach_terminal(start + Duration::from_secs(10));
    assert_eq!(folder.attached_terminal_count(), 0);
    assert!(!folder.should_attempt_idle_unmount(start + Duration::from_secs(60)));
    assert!(folder.should_attempt_idle_unmount(start + Duration::from_secs(610)));
    folder.note_idle_unmount_refused(start + Duration::from_secs(610));
    assert!(!folder.should_attempt_idle_unmount(start + Duration::from_secs(611)));
    assert!(folder.should_attempt_idle_unmount(start + Duration::from_secs(1210)));
    assert!(folder
        .unmount_on_grant_end()
        .expect("the grant unmount finishes"));
    assert!(!folder
        .unmount_on_grant_end()
        .expect("the grant unmount finishes"));
    assert!(!folder.is_mounted());
}

#[test]
fn closed_handle_unmount_keeps_the_next_handle_state() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let first =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the first folder opens");
    first.close();
    let second = SessionFolder::open(state_directory.path(), &saved_server)
        .expect("the second folder opens");
    let created = second
        .create_file(ROOT_ENTRY_ID, ".DS_Store")
        .expect("the local file creates");
    second
        .write_file_range(created.entry_id, 0, b"xy")
        .expect("the local write lands");
    first
        .unmount()
        .expect("the close-ended handle unmount is a no-op");
    let mut read_bytes = Vec::new();
    second
        .read_file_range(created.entry_id, 0, 2, &mut read_bytes)
        .expect("the second folder still reads");
    assert_eq!(read_bytes, b"xy");
}

#[test]
fn wire_ranges_clip_zero_ranges_to_old_length_and_omit_later_zeros() {
    let logged_ranges = vec![
        SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 10,
            data_offset_in_log: None,
        },
        SnapshotRange {
            start_offset_byte_count: 10,
            byte_count: 1 << 40,
            data_offset_in_log: None,
        },
    ];
    let snapshot = LogSnapshot {
        file_length_bytes: 10 + (1 << 40),
        ranges: logged_ranges,
    };
    let wire_ranges = build_send_wire_ranges(&snapshot, 5).expect("the ranges build");
    assert_eq!(
        wire_ranges,
        vec![SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 5,
            data_offset_in_log: None,
        }]
    );
    let huge_extension = LogSnapshot {
        file_length_bytes: 1 << 40,
        ranges: vec![SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 1 << 40,
            data_offset_in_log: None,
        }],
    };
    assert!(build_send_wire_ranges(&huge_extension, 0)
        .expect("the ranges build")
        .is_empty());
}

#[test]
fn comparing_range_writer_streams_match_and_detects_a_changed_byte() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("log.data");
    let byte_count = COMPARE_CHUNK_BYTE_COUNT * 2 + 7;
    let local_bytes: Vec<u8> = (0..byte_count).map(|index| (index % 251) as u8).collect();
    std::fs::write(&data_file_path, &local_bytes).expect("the log data writes");
    let data_file = std::fs::File::open(&data_file_path).expect("the log data opens");
    let snapshot = LogSnapshot {
        file_length_bytes: 100 + byte_count as u64,
        ranges: vec![SnapshotRange {
            start_offset_byte_count: 100,
            byte_count: byte_count as u64,
            data_offset_in_log: Some(0),
        }],
    };
    let mut matching_writer = ComparingRangeWriter {
        source: RangeSource::new(&data_file, &snapshot.ranges),
        remaining_byte_count: byte_count as u64,
        is_changed: false,
        local_error: None,
    };
    for desk_chunk in local_bytes.chunks(COMPARE_CHUNK_BYTE_COUNT / 2) {
        matching_writer
            .write_all(desk_chunk)
            .expect("the compare accepts the chunk");
    }
    assert!(!matching_writer.is_changed);
    assert_eq!(matching_writer.remaining_byte_count, 0);
    let requested = byte_count as u64;
    assert_eq!(
        matching_writer.check_answer(Err(FileServiceCallError::ConnectionEnded), "v1", requested),
        Err(FileServiceCallError::ConnectionEnded)
    );
    for (head, trailer, count, expected) in [
        ("v1", "v1", requested, ContentCompareOutcome::SameContent),
        ("v2", "v1", requested, ContentCompareOutcome::ChangedOnDesk),
        ("v1", "v2", requested, ContentCompareOutcome::ChangedOnDesk),
        (
            "v1",
            "v1",
            requested - 1,
            ContentCompareOutcome::ChangedOnDesk,
        ),
    ] {
        let reply = FileRangeAnswer {
            head_file_version: head.into(),
            trailer_file_version: trailer.into(),
            byte_count_read: count,
        };
        assert_eq!(
            matching_writer.check_answer(Ok(reply), "v1", requested),
            Ok(expected)
        );
    }

    let mut changed_writer = ComparingRangeWriter {
        source: RangeSource::new(&data_file, &snapshot.ranges),
        remaining_byte_count: byte_count as u64,
        is_changed: false,
        local_error: None,
    };
    let mut desk_bytes = local_bytes.clone();
    desk_bytes[COMPARE_CHUNK_BYTE_COUNT + 3] ^= 0xff;
    for desk_chunk in desk_bytes.chunks(COMPARE_CHUNK_BYTE_COUNT) {
        changed_writer
            .write_all(desk_chunk)
            .expect("the compare drains the chunk");
    }
    assert!(changed_writer.is_changed);
}

#[test]
fn sync_preserves_overwrites_and_newer_truncates_during_a_save() {
    let folder_path = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open(folder_path.path(), &server).unwrap();
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let path = vec!["notes.txt".to_string()];
    let entry_id = folder.assign_entry_id(ROOT_ENTRY_ID, &path[0]).unwrap();
    {
        let mut kept = lock(&folder.shared.kept_entries);
        kept.set_current_connection_generation(1);
        let started = kept.read_stamp();
        kept.store_listing_answer(
            &[ListedFolder {
                folder_path_names: Vec::new(),
                entries: vec![FileServiceEntry {
                    entry_name: path[0].clone(),
                    attributes: FileServiceAttributes {
                        entry_kind: FileEntryKind::RegularFile,
                        file_length_bytes: 100,
                        file_version: "v1".into(),
                        unix_mode: 0o644,
                        modified_time_unix_ns: 1,
                    },
                }],
                change_watch_number: Some(1),
                unrepresentable_entry_names: Vec::new(),
            }],
            1,
            started,
        );
    }
    let reply = FileRangeAnswer {
        head_file_version: "v1".into(),
        trailer_file_version: "v1".into(),
        byte_count_read: 100,
    };
    assert!(folder.cache_fetched_range_if_whole(&path, "v1", &reply, 100, 0, &[b'a'; 100]));
    folder.truncate_file(entry_id, 10).unwrap();
    folder.write_file_range(entry_id, 0, b"XYZ").unwrap();
    let before_sync = folder.describe_local_edits(&path).unwrap();
    assert_eq!(before_sync.logical_length_bytes, 10);
    folder.sync_file(entry_id).unwrap();
    let mut fetched_bytes = *b"aaaaaaaaaa";
    assert!(folder
        .overlay_local_edits(&path, &before_sync, 0, 10, &mut fetched_bytes)
        .unwrap());
    assert_eq!(&fetched_bytes, b"XYZaaaaaaa");
    folder.write_file_range(entry_id, 0, b"Q").unwrap();
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 100, &mut read_bytes)
        .unwrap();
    assert_eq!(read_bytes, b"QYZaaaaaaa");
    let entry_number = folder.shared.outbox.list_entries()[0].entry_number;
    let sent = folder.shared.outbox.snapshot(entry_number).unwrap();
    folder.truncate_file(entry_id, 5).unwrap();
    assert!(!folder
        .overlay_local_edits(&path, &before_sync, 0, 10, &mut fetched_bytes)
        .unwrap());
    assert_eq!(&fetched_bytes, b"XYZaaaaaaa");
    folder.sync_file(entry_id).unwrap();
    folder.write_file_range(entry_id, 1, b"!").unwrap();
    finish_outbox_save(&folder.shared, entry_number, &sent, "v2").unwrap();
    assert_eq!(
        folder.describe_local_edits(&path),
        Some(SpoolDescription {
            base_version: "v2".into(),
            base_file_length_bytes: 10,
            logical_length_bytes: 5
        })
    );
    folder.sync_file(entry_id).unwrap();
    let newest = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(newest.finished_write.file_length_bytes, 5);
    assert_eq!(newest.finished_write.range_bytes().unwrap(), b"Q!Z");
    finish_outbox_save(&folder.shared, entry_number, &newest, "v3").unwrap();
    assert_eq!(folder.shared.outbox.entry_meta_for_path(&path), None);
    folder.close();
}

#[test]
fn adjacent_log_records_stream_as_one_four_mib_file_range() {
    let folder = tempfile::tempdir().unwrap();
    let mut log = write_log::WriteLog::create(folder.path().join("edits.data")).unwrap();
    let mut expected_bytes = Vec::new();
    for block_index in 0..1024 {
        let block = [(block_index % 251) as u8; 4096];
        log.append_write(expected_bytes.len() as u64, &block, 0, folder.path())
            .unwrap();
        expected_bytes.extend_from_slice(&block);
    }
    let snapshot = log.snapshot();
    let ranges = build_send_wire_ranges(&snapshot, 0).unwrap();
    let written_ranges = write_log::merge_file_ranges(&ranges);
    assert_eq!(
        written_ranges,
        vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4 * 1024 * 1024
        }]
    );
    let mut record = Vec::new();
    koshi_ipc::file_service::write_file_service_record(
        &mut record,
        &koshi_ipc::file_service::FileServiceCall::WriteSessionFile {
            path_names: vec!["file".into()],
            base_version: "v1".into(),
            file_length_bytes: snapshot.file_length_bytes,
            written_ranges,
        },
    )
    .unwrap();
    assert!(record.len() <= koshi_ipc::file_service::MAX_CALL_RECORD_BYTE_COUNT as usize + 4);
    let data_file = log.try_clone_data_file().unwrap();
    let mut source = RangeSource::new(&data_file, &ranges);
    for expected_chunk in expected_bytes.chunks(65001) {
        let mut actual_chunk = vec![0; expected_chunk.len()];
        source.read_exact(&mut actual_chunk).unwrap();
        assert_eq!(actual_chunk, expected_chunk);
    }
    assert_eq!(source.read(&mut [0]).unwrap(), 0);
}
