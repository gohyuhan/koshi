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
fn torn_fetch_returns_bytes_without_caching_and_marks_attributes_unknown() {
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
    assert!(!lock(&folder.shared.kept_entries).has_kept_attributes(&path_names));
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
fn partition_claims_only_the_blocks_no_caller_holds() {
    let mut in_flight_range_fetches: HashSet<RangeFetchKey> = HashSet::new();
    in_flight_range_fetches.insert(RangeFetchKey {
        path_names: vec!["a.txt".to_string()],
        file_version: "v1".to_string(),
        block_index: 5,
    });
    let (claimed_block_indices, held_block_indices) = partition_range_claims(
        &in_flight_range_fetches,
        &["a.txt".to_string()],
        "v1",
        &[5, 6, 7],
    );
    assert_eq!(claimed_block_indices, [6, 7]);
    assert_eq!(held_block_indices, [5]);
}

#[test]
fn contiguous_groups_merge_adjacent_blocks_only() {
    assert_eq!(
        contiguous_block_groups(&[0, 1, 3, 4, 9]),
        [vec![0, 1], vec![3, 4], vec![9]]
    );
    assert_eq!(contiguous_block_groups(&[]), Vec::<Vec<u64>>::new());
}
