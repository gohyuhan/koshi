//! Tests for the session folder id table and its framed `ids` journal.

use super::*;
use crate::session_folder::SessionFolderError;
use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes};
use std::fs;
use tempfile::TempDir;

fn make_file_attributes(file_version: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 11,
        file_version: file_version.to_string(),
        entry_identity_key: String::new(),
        unix_mode: 0o644,
        modified_time_unix_ns: 42,
    }
}

fn make_path_names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

fn open_test_store(directory: &TempDir) -> (PathBuf, Arc<IdTableStore>) {
    let ids_file_path = directory.path().join("ids");
    let store = IdTableStore::open(&ids_file_path).expect("the store opens");
    (ids_file_path, store)
}

fn assign_path_names(store: &IdTableStore, names: &[&str]) -> u64 {
    let mut parent_entry_id = ROOT_ENTRY_ID;
    for entry_name in names {
        parent_entry_id = store
            .assign_entry_ids(parent_entry_id, &[(*entry_name).to_string()])
            .expect("the entry assigns")[0];
    }
    parent_entry_id
}

fn encode_raw_frame(payload: &[u8]) -> Vec<u8> {
    let payload_length_bytes = (payload.len() as u32).to_le_bytes();
    let header_checksum = compute_journal_header_checksum(&payload_length_bytes);
    let mut frame_bytes = Vec::new();
    frame_bytes.extend_from_slice(&JOURNAL_FRAME_MAGIC);
    frame_bytes.extend_from_slice(&payload_length_bytes);
    frame_bytes.extend_from_slice(&header_checksum.to_le_bytes());
    frame_bytes.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    frame_bytes.extend_from_slice(payload);
    frame_bytes
}

#[test]
fn a_fresh_store_lists_no_children_and_starts_the_counter_at_two() {
    let directory = tempfile::tempdir().unwrap();
    let (_ids_file_path, store) = open_test_store(&directory);
    assert!(store
        .shared_table()
        .lock()
        .unwrap()
        .list_child_entry_ids(ROOT_ENTRY_ID)
        .is_empty());
    let (entry_id, _) = store
        .shared_table()
        .lock()
        .unwrap()
        .assign_entry_id_with_operation(ROOT_ENTRY_ID, "notes.txt")
        .unwrap();
    assert_eq!(entry_id, 2);
}

#[test]
fn assign_lists_children_and_resolves_paths() {
    let directory = tempfile::tempdir().unwrap();
    let (_ids_file_path, store) = open_test_store(&directory);
    let docs_entry_id = assign_path_names(&store, &["docs"]);
    let notes_entry_id = assign_path_names(&store, &["docs", "notes.txt"]);
    assert_eq!(
        store
            .shared_table()
            .lock()
            .unwrap()
            .list_child_entry_ids(ROOT_ENTRY_ID),
        vec![docs_entry_id]
    );
    assert_eq!(
        store.resolve_entry_path_names(notes_entry_id).unwrap(),
        make_path_names(&["docs", "notes.txt"])
    );
    assert_eq!(
        store.find_served_file(&make_path_names(&["docs", "notes.txt"])),
        None
    );
}

#[test]
fn reopening_keeps_ids_counter_and_served_versions() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["docs", "notes.txt"]);
    let notes_path_names = make_path_names(&["docs", "notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    drop(store);

    let reopened = IdTableStore::open(&ids_file_path).expect("the store reopens");
    assert_eq!(
        reopened.resolve_entry_path_names(notes_entry_id).unwrap(),
        notes_path_names
    );
    assert_eq!(
        reopened.find_served_file(&notes_path_names),
        Some(ServedFile {
            file_version: "version-1".to_string(),
            file_length_bytes: 11,
            unix_mode: 0o644,
        })
    );
    let next_entry_id = reopened
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"]))
        .unwrap()[0];
    assert!(next_entry_id > notes_entry_id);
}

#[test]
fn reopening_an_existing_same_name_keeps_the_same_id() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let entry_id = assign_path_names(&store, &["docs"]);
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    let same_entry_id = reopened
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["docs"]))
        .unwrap()[0];
    assert_eq!(same_entry_id, entry_id);
}

#[test]
fn reopen_truncates_a_torn_tail_and_keeps_whole_frames() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    drop(store);
    let valid_byte_count = fs::metadata(&ids_file_path).unwrap().len();
    let mut file_bytes = fs::read(&ids_file_path).unwrap();
    file_bytes.extend_from_slice(b"KID1\x05\x00");
    fs::write(&ids_file_path, &file_bytes).unwrap();

    let reopened = IdTableStore::open(&ids_file_path).expect("the store opens");
    assert_eq!(
        fs::metadata(&ids_file_path).unwrap().len(),
        valid_byte_count
    );
    assert_eq!(
        reopened.resolve_entry_path_names(notes_entry_id).unwrap(),
        notes_path_names
    );
    assert_eq!(
        reopened.find_served_file(&notes_path_names),
        Some(ServedFile {
            file_version: "version-1".to_string(),
            file_length_bytes: 11,
            unix_mode: 0o644,
        })
    );
}

#[test]
fn reopen_rejects_a_corrupted_frame_length_without_rewriting_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    drop(store);
    let mut file_bytes = fs::read(&ids_file_path).unwrap();
    file_bytes[JOURNAL_FRAME_PAYLOAD_LENGTH_OFFSET] ^= 0xff;
    fs::write(&ids_file_path, &file_bytes).unwrap();

    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("a corrupt header must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&ids_file_path).unwrap(), file_bytes);
}

#[test]
fn reopen_rejects_a_corrupt_complete_frame_without_rewriting_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    drop(store);
    let mut file_bytes = fs::read(&ids_file_path).unwrap();
    let payload_index = JOURNAL_FRAME_HEADER_BYTE_COUNT + 4;
    file_bytes[payload_index] ^= 0xff;
    fs::write(&ids_file_path, &file_bytes).unwrap();

    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("a corrupt frame must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&ids_file_path).unwrap(), file_bytes);
}

#[test]
fn reopen_rejects_a_malformed_json_frame() {
    let directory = tempfile::tempdir().unwrap();
    let ids_file_path = directory.path().join("ids");
    fs::write(&ids_file_path, encode_raw_frame(b"not json")).unwrap();
    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("a malformed frame must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn reopen_rejects_a_commit_without_a_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let ids_file_path = directory.path().join("ids");
    let commit_frame = encode_journal_frame(JournalFrameBody::Commit {
        operations: vec![JournalOperation::InsertRecord {
            entry_id: 2,
            parent_entry_id: ROOT_ENTRY_ID,
            entry_name: "notes.txt".to_string(),
        }],
    })
    .unwrap();
    fs::write(&ids_file_path, commit_frame).unwrap();
    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("a commit without a snapshot must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn reopen_rejects_a_snapshot_served_version_for_an_unknown_entry() {
    let directory = tempfile::tempdir().unwrap();
    let ids_file_path = directory.path().join("ids");
    let snapshot = SnapshotFrame {
        records: vec![SnapshotRecord {
            entry_id: ROOT_ENTRY_ID,
            parent_entry_id: ROOT_ENTRY_ID,
            entry_name: String::new(),
        }],
        served_files: vec![SnapshotServedFile {
            served_entry_id: 99,
            file_version: "version-1".to_string(),
            file_length_bytes: 11,
            unix_mode: 0o644,
        }],
        next_entry_id: 2,
    };
    let snapshot_frame = encode_journal_frame(JournalFrameBody::Snapshot(snapshot)).unwrap();
    fs::write(&ids_file_path, snapshot_frame).unwrap();
    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("a served version for an unknown entry must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn reopen_accepts_a_snapshot_that_already_has_a_root_record() {
    let directory = tempfile::tempdir().unwrap();
    let ids_file_path = directory.path().join("ids");
    let snapshot = SnapshotFrame {
        records: vec![SnapshotRecord {
            entry_id: ROOT_ENTRY_ID,
            parent_entry_id: ROOT_ENTRY_ID,
            entry_name: String::new(),
        }],
        served_files: Vec::new(),
        next_entry_id: 2,
    };
    let snapshot_frame = encode_journal_frame(JournalFrameBody::Snapshot(snapshot)).unwrap();
    fs::write(&ids_file_path, snapshot_frame).unwrap();
    let store = IdTableStore::open(&ids_file_path).expect("the store opens");
    assert!(store
        .shared_table()
        .lock()
        .unwrap()
        .list_child_entry_ids(ROOT_ENTRY_ID)
        .is_empty());
}

#[test]
fn compaction_rewrites_the_journal_to_the_live_table() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    {
        let mut journal = lock_mutex(&store.journal);
        journal.stored_operation_count = 100_000;
    }
    let other_entry_id = store
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"]))
        .unwrap()[0];
    {
        let journal = lock_mutex(&store.journal);
        assert_eq!(
            journal.stored_operation_count,
            store.shared_table().lock().unwrap().snapshot_entry_count()
        );
    }
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened
            .shared_table()
            .lock()
            .unwrap()
            .find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened
            .shared_table()
            .lock()
            .unwrap()
            .find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Some(other_entry_id)
    );
}

#[test]
fn removing_a_subtree_removes_descendants_served_versions_and_runs_callback() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let folder_entry_id = assign_path_names(&store, &["docs"]);
    let notes_entry_id = assign_path_names(&store, &["docs", "notes.txt"]);
    let nested_entry_id = assign_path_names(&store, &["docs", "nested"]);
    let nested_file_entry_id = assign_path_names(&store, &["docs", "nested", "deep.txt"]);
    let other_entry_id = assign_path_names(&store, &["other.txt"]);
    let notes_path_names = make_path_names(&["docs", "notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    let removed_callbacks: Arc<Mutex<Vec<Vec<u64>>>> = Arc::new(Mutex::new(Vec::new()));
    let callback_removed = Arc::clone(&removed_callbacks);
    store
        .remove_entry_subtree(folder_entry_id, |removed_entry_ids| {
            callback_removed
                .lock()
                .unwrap()
                .push(removed_entry_ids.to_vec());
        })
        .unwrap();
    let removed_entry_ids = removed_callbacks.lock().unwrap()[0].clone();
    assert!(removed_entry_ids.contains(&folder_entry_id));
    assert!(removed_entry_ids.contains(&notes_entry_id));
    assert!(removed_entry_ids.contains(&nested_entry_id));
    assert!(removed_entry_ids.contains(&nested_file_entry_id));
    assert!(!removed_entry_ids.contains(&other_entry_id));
    assert!(matches!(
        store.resolve_entry_path_names(notes_entry_id),
        Err(SessionFolderError::StaleEntryId)
    ));
    assert_eq!(store.find_served_file(&notes_path_names), None);
    assert_eq!(
        store.resolve_entry_path_names(other_entry_id).unwrap(),
        make_path_names(&["other.txt"])
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened.resolve_entry_path_names(other_entry_id).unwrap(),
        make_path_names(&["other.txt"])
    );
    assert_eq!(reopened.find_served_file(&notes_path_names), None);
}

#[test]
fn removing_the_root_or_an_unknown_entry_changes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let (_ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    assert!(matches!(
        store.remove_entry_subtree(ROOT_ENTRY_ID, |_| {}),
        Err(SessionFolderError::StaleEntryId)
    ));
    assert!(matches!(
        store.remove_entry_subtree(999, |_| {}),
        Err(SessionFolderError::StaleEntryId)
    ));
    assert_eq!(
        store.resolve_entry_path_names(notes_entry_id).unwrap(),
        make_path_names(&["notes.txt"])
    );
}

#[test]
fn moving_an_entry_keeps_its_id_and_served_version_under_the_new_path() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let source_folder_entry_id = assign_path_names(&store, &["source"]);
    let target_folder_entry_id = assign_path_names(&store, &["target"]);
    let notes_entry_id = assign_path_names(&store, &["source", "notes.txt"]);
    let old_path_names = make_path_names(&["source", "notes.txt"]);
    let new_path_names = make_path_names(&["target", "notes.txt"]);
    store.record_served_file(&old_path_names, &make_file_attributes("version-1"));
    store
        .move_entry_id(notes_entry_id, target_folder_entry_id, "notes.txt", |_| {})
        .unwrap();
    assert_eq!(
        store.resolve_entry_path_names(notes_entry_id).unwrap(),
        new_path_names
    );
    assert_eq!(
        store
            .resolve_entry_path_names(source_folder_entry_id)
            .unwrap(),
        make_path_names(&["source"])
    );
    assert_eq!(store.find_served_file(&old_path_names), None);
    assert_eq!(
        store.find_served_file(&new_path_names),
        Some(ServedFile {
            file_version: "version-1".to_string(),
            file_length_bytes: 11,
            unix_mode: 0o644,
        })
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened.resolve_entry_path_names(notes_entry_id).unwrap(),
        new_path_names
    );
    assert_eq!(
        reopened.find_served_file(&new_path_names),
        Some(ServedFile {
            file_version: "version-1".to_string(),
            file_length_bytes: 11,
            unix_mode: 0o644,
        })
    );
}

#[test]
fn moving_an_entry_over_another_removes_the_replaced_subtree() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let source_entry_id = assign_path_names(&store, &["source.txt"]);
    let target_entry_id = assign_path_names(&store, &["target.txt"]);
    let target_child_entry_id = assign_path_names(&store, &["target.txt", "child.txt"]);
    let mut callback_removed_ids = Vec::new();
    store
        .move_entry_id(
            source_entry_id,
            ROOT_ENTRY_ID,
            "target.txt",
            |removed_entry_ids| callback_removed_ids.extend_from_slice(removed_entry_ids),
        )
        .unwrap();
    assert!(callback_removed_ids.contains(&target_entry_id));
    assert!(callback_removed_ids.contains(&target_child_entry_id));
    assert_eq!(
        store.resolve_entry_path_names(source_entry_id).unwrap(),
        make_path_names(&["target.txt"])
    );
    assert!(matches!(
        store.resolve_entry_path_names(target_entry_id),
        Err(SessionFolderError::StaleEntryId)
    ));
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened.resolve_entry_path_names(source_entry_id).unwrap(),
        make_path_names(&["target.txt"])
    );
}

#[test]
fn moving_an_entry_to_its_own_path_changes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    store
        .move_entry_id(notes_entry_id, ROOT_ENTRY_ID, "notes.txt", |_| {})
        .unwrap();
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened.resolve_entry_path_names(notes_entry_id).unwrap(),
        make_path_names(&["notes.txt"])
    );
}

#[test]
fn serving_files_after_permission_change_uses_the_new_attributes_only_from_the_matching_version() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    store.record_served_file_if_served_at(
        &notes_path_names,
        &make_file_attributes("version-2"),
        "version-1",
    );
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
    store.record_served_file_if_served_at(
        &notes_path_names,
        &make_file_attributes("version-3"),
        "version-1",
    );
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
}

#[test]
fn a_path_without_an_id_keeps_no_served_version_and_gets_no_synthetic_id() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let ghost_path_names = make_path_names(&["missing", "notes.txt"]);
    store.record_served_file(&ghost_path_names, &make_file_attributes("version-1"));
    assert_eq!(store.find_served_file(&ghost_path_names), None);
    assert_eq!(
        store
            .shared_table()
            .lock()
            .unwrap()
            .list_child_entry_ids(ROOT_ENTRY_ID),
        Vec::<u64>::new()
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(reopened.find_served_file(&ghost_path_names), None);
}

#[test]
fn recording_a_folder_for_a_file_path_forgets_its_served_version() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    let mut folder_attributes = make_file_attributes("");
    folder_attributes.entry_kind = FileEntryKind::Directory;
    store.record_served_file(&notes_path_names, &folder_attributes);
    assert_eq!(store.find_served_file(&notes_path_names), None);
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(reopened.find_served_file(&notes_path_names), None);
}

#[test]
fn forgetting_a_served_version_persists_across_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    store.forget_served_file(&notes_path_names);
    assert_eq!(store.find_served_file(&notes_path_names), None);
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(reopened.find_served_file(&notes_path_names), None);
}

#[test]
fn removing_a_subtree_runs_its_callback_only_after_the_removal_persists() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    fs::remove_file(&ids_file_path).unwrap();
    fs::create_dir(&ids_file_path).unwrap();
    lock_mutex(&store.journal).append_file = None;
    let mut callback_was_called = false;
    assert!(matches!(
        store.remove_entry_subtree(notes_entry_id, |_| callback_was_called = true),
        Err(SessionFolderError::StateFolder(_))
    ));
    assert!(!callback_was_called);
}

#[test]
fn a_failed_id_append_rewrites_a_snapshot_and_keeps_the_change() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    lock_mutex(&store.journal).fail_next_append_write = true;
    let other_entry_id = store
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"]))
        .unwrap()[0];
    assert_eq!(store.state_error(), None);
    assert_eq!(
        store.resolve_entry_path_names(other_entry_id).unwrap(),
        make_path_names(&["other.txt"])
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened
            .shared_table()
            .lock()
            .unwrap()
            .find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened
            .shared_table()
            .lock()
            .unwrap()
            .find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Some(other_entry_id)
    );
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
}

#[test]
fn a_failed_id_append_and_failed_snapshot_restore_the_durable_table_and_keep_read_versions() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    {
        let mut journal = lock_mutex(&store.journal);
        journal.fail_next_append_write = true;
        journal.fail_next_snapshot_write = true;
    }
    assert!(matches!(
        store.assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"])),
        Err(SessionFolderError::StateFolder(_))
    ));
    assert_eq!(store.state_error(), None);
    assert_eq!(
        store.resolve_entry_path_names(notes_entry_id).unwrap(),
        notes_path_names
    );
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
    assert_eq!(
        store.find_served_file(&make_path_names(&["other.txt"])),
        None
    );
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened
            .shared_table()
            .lock()
            .unwrap()
            .find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened
            .shared_table()
            .lock()
            .unwrap()
            .find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        None
    );
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
}

#[test]
fn a_failed_append_and_failed_snapshot_keeps_a_read_version_in_memory_and_later_saves_it() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    {
        let mut journal = lock_mutex(&store.journal);
        journal.fail_next_append_write = true;
        journal.fail_next_snapshot_write = true;
    }
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    assert_eq!(store.state_error(), None);
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
    let reopened_before = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(reopened_before.find_served_file(&notes_path_names), None);
    drop(reopened_before);

    store.record_served_file(&notes_path_names, &make_file_attributes("version-2"));
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
}

#[test]
fn a_failed_id_append_and_failed_snapshot_keeps_a_new_read_version_over_the_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    {
        let mut journal = lock_mutex(&store.journal);
        journal.fail_next_append_write = true;
        journal.fail_next_snapshot_write = true;
    }
    assert!(matches!(
        store.assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"])),
        Err(SessionFolderError::StateFolder(_))
    ));
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
    assert_eq!(
        store.find_served_file(&make_path_names(&["other.txt"])),
        None
    );
    store.record_served_file(&notes_path_names, &make_file_attributes("version-2"));
    assert_eq!(
        store
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
}

#[test]
fn failed_append_open_and_snapshot_leave_the_store_in_a_fatal_error_state() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let saved_bytes = fs::read(&ids_file_path).unwrap();
    fs::remove_file(&ids_file_path).unwrap();
    fs::create_dir(&ids_file_path).unwrap();
    lock_mutex(&store.journal).append_file = None;
    assert!(matches!(
        store.assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["notes.txt"])),
        Err(SessionFolderError::StateFolder(_))
    ));
    assert!(store.state_error().is_some());
    assert!(matches!(
        store.assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"])),
        Err(SessionFolderError::StateFolder(_))
    ));
    fs::remove_dir(&ids_file_path).unwrap();
    fs::write(&ids_file_path, saved_bytes).unwrap();
}

#[test]
fn a_failed_snapshot_replace_sync_keeps_later_id_writes_on_the_replaced_journal() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    {
        let mut journal = lock_mutex(&store.journal);
        journal.fail_next_append_write = true;
        journal.fail_next_snapshot_write_after_replace = true;
    }
    assert!(matches!(
        store.assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"])),
        Err(SessionFolderError::StateFolder(_))
    ));
    assert_eq!(store.state_error(), None);
    let other_entry_id = store
        .shared_table()
        .lock()
        .unwrap()
        .find_entry_id(ROOT_ENTRY_ID, "other.txt")
        .expect("the replacement snapshot holds the other entry");
    assert_eq!(other_entry_id, 3);
    let later_entry_id = store
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["later.txt"]))
        .expect("the later entry assigns")[0];
    assert_eq!(later_entry_id, 4);
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    let reopened_table = reopened.shared_table();
    let reopened_table = reopened_table.lock().unwrap();
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Some(other_entry_id)
    );
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "later.txt"),
        Some(later_entry_id)
    );
    drop(reopened_table);
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
}

#[test]
fn a_failed_snapshot_replace_sync_during_compaction_keeps_later_id_writes() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    {
        let mut journal = lock_mutex(&store.journal);
        journal.stored_operation_count = 100_000;
        journal.fail_next_snapshot_write_after_replace = true;
    }
    let other_entry_id = store
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"]))
        .expect("the other entry assigns")[0];
    assert_eq!(other_entry_id, 3);
    assert_eq!(store.state_error(), None);
    let later_entry_id = store
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["later.txt"]))
        .expect("the later entry assigns")[0];
    assert_eq!(later_entry_id, 4);
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    let reopened_table = reopened.shared_table();
    let reopened_table = reopened_table.lock().unwrap();
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Some(other_entry_id)
    );
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "later.txt"),
        Some(later_entry_id)
    );
}

#[test]
fn a_failed_snapshot_replace_sync_during_a_served_version_rewrite_keeps_later_id_writes() {
    let directory = tempfile::tempdir().unwrap();
    let (ids_file_path, store) = open_test_store(&directory);
    let notes_entry_id = assign_path_names(&store, &["notes.txt"]);
    let notes_path_names = make_path_names(&["notes.txt"]);
    {
        let mut journal = lock_mutex(&store.journal);
        journal.fail_next_append_write = true;
        journal.fail_next_snapshot_write_after_replace = true;
    }
    store.record_served_file(&notes_path_names, &make_file_attributes("version-1"));
    assert_eq!(store.state_error(), None);
    let other_entry_id = store
        .assign_entry_ids(ROOT_ENTRY_ID, &make_path_names(&["other.txt"]))
        .expect("the other entry assigns")[0];
    assert_eq!(other_entry_id, 3);
    drop(store);
    let reopened = IdTableStore::open(&ids_file_path).unwrap();
    let reopened_table = reopened.shared_table();
    let reopened_table = reopened_table.lock().unwrap();
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Some(other_entry_id)
    );
    drop(reopened_table);
    assert_eq!(
        reopened
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-1"
    );
}

#[test]
fn resolving_a_path_touches_the_entry_and_its_ancestors() {
    let mut table = IdTable::new_empty();
    let (folder_entry_id, _) = table
        .assign_entry_id_with_operation(ROOT_ENTRY_ID, "docs")
        .unwrap();
    let (notes_entry_id, _) = table
        .assign_entry_id_with_operation(folder_entry_id, "notes.txt")
        .unwrap();
    let (other_entry_id, _) = table
        .assign_entry_id_with_operation(ROOT_ENTRY_ID, "other.txt")
        .unwrap();
    table.touch_entry(notes_entry_id);
    let folder_stamp = table.use_stamp_by_entry_id[&folder_entry_id];
    let notes_stamp = table.use_stamp_by_entry_id[&notes_entry_id];
    let other_stamp = table.use_stamp_by_entry_id[&other_entry_id];
    assert!(folder_stamp > other_stamp);
    assert!(notes_stamp > other_stamp);
    assert!(notes_stamp != folder_stamp);
    assert_eq!(
        table.get_path_names(notes_entry_id),
        Some(make_path_names(&["docs", "notes.txt"]))
    );
}

#[test]
fn least_recently_used_leaf_skips_entries_with_live_children() {
    let mut table = IdTable::new_empty();
    table.insert_record(2, ROOT_ENTRY_ID, "docs");
    table.insert_record(3, 2, "notes.txt");
    table.insert_record(4, ROOT_ENTRY_ID, "other.txt");
    assert_eq!(
        table.least_recently_used_leaf_id_outside_entry_ancestors(ROOT_ENTRY_ID),
        Some(3)
    );
    table.touch_entry(3);
    assert_eq!(
        table.least_recently_used_leaf_id_outside_entry_ancestors(ROOT_ENTRY_ID),
        Some(4)
    );
}

#[test]
fn least_recently_used_leaf_skips_the_parent_and_its_ancestors() {
    let mut table = IdTable::new_empty();
    table.insert_record(2, ROOT_ENTRY_ID, "docs");
    table.insert_record(3, 2, "notes.txt");
    table.touch_entry(3);
    assert_eq!(
        table.least_recently_used_leaf_id_outside_entry_ancestors(3),
        None
    );
    table.insert_record(4, ROOT_ENTRY_ID, "other.txt");
    assert_eq!(
        table.least_recently_used_leaf_id_outside_entry_ancestors(3),
        Some(4)
    );
}

#[test]
fn moving_an_entry_rejects_a_missing_parent_itself_and_a_descendant() {
    let mut table = IdTable::new_empty();
    table.assign_entry_id(ROOT_ENTRY_ID, "docs");
    let child_id = table.assign_entry_id(2, "notes.txt");
    assert!(table
        .move_entry_id_with_operations(2, 999, "notes.txt")
        .is_none());
    assert!(table
        .move_entry_id_with_operations(2, 2, "notes.txt")
        .is_none());
    assert!(table
        .move_entry_id_with_operations(2, child_id, "notes.txt")
        .is_none());
    assert_eq!(
        table.get_path_names(child_id),
        Some(make_path_names(&["docs", "notes.txt"]))
    );
}

#[test]
fn reopen_rejects_an_insert_of_entry_id_u64_max() {
    let directory = tempfile::tempdir().unwrap();
    let ids_file_path = directory.path().join("ids");
    let snapshot = SnapshotFrame {
        records: vec![SnapshotRecord {
            entry_id: ROOT_ENTRY_ID,
            parent_entry_id: ROOT_ENTRY_ID,
            entry_name: String::new(),
        }],
        served_files: Vec::new(),
        next_entry_id: 2,
    };
    let mut frame_bytes = encode_journal_frame(JournalFrameBody::Snapshot(snapshot)).unwrap();
    let commit_frame = encode_journal_frame(JournalFrameBody::Commit {
        operations: vec![JournalOperation::InsertRecord {
            entry_id: u64::MAX,
            parent_entry_id: ROOT_ENTRY_ID,
            entry_name: "notes.txt".to_string(),
        }],
    })
    .unwrap();
    frame_bytes.extend_from_slice(&commit_frame);
    fs::write(&ids_file_path, frame_bytes).unwrap();
    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("an insert of u64::MAX must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn reopen_rejects_a_snapshot_with_entry_id_u64_max() {
    let directory = tempfile::tempdir().unwrap();
    let ids_file_path = directory.path().join("ids");
    let snapshot = SnapshotFrame {
        records: vec![
            SnapshotRecord {
                entry_id: ROOT_ENTRY_ID,
                parent_entry_id: ROOT_ENTRY_ID,
                entry_name: String::new(),
            },
            SnapshotRecord {
                entry_id: u64::MAX,
                parent_entry_id: ROOT_ENTRY_ID,
                entry_name: "notes.txt".to_string(),
            },
        ],
        served_files: Vec::new(),
        next_entry_id: u64::MAX,
    };
    let snapshot_frame = encode_journal_frame(JournalFrameBody::Snapshot(snapshot)).unwrap();
    fs::write(&ids_file_path, snapshot_frame).unwrap();
    let open_error = match IdTableStore::open(&ids_file_path) {
        Ok(_) => panic!("a snapshot entry of u64::MAX must not open"),
        Err(open_error) => open_error,
    };
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn replacing_with_a_durable_table_keeps_served_versions_of_restored_ids() {
    let mut durable_table = IdTable::new_empty();
    durable_table.insert_record(2, ROOT_ENTRY_ID, "notes.txt");
    let notes_path_names = make_path_names(&["notes.txt"]);
    durable_table
        .record_served_file_with_operation(&notes_path_names, &make_file_attributes("version-1"));
    let mut live_table = IdTable::new_empty();
    let served_differs = live_table.replace_with_durable_table_keeping_served_files(durable_table);
    assert!(!served_differs);
    assert_eq!(
        live_table.find_served_file(&notes_path_names),
        Some(&ServedFile {
            file_version: "version-1".to_string(),
            file_length_bytes: 11,
            unix_mode: 0o644,
        })
    );
}

#[test]
fn replacing_with_a_durable_table_drops_a_served_version_this_table_forgot() {
    let mut durable_table = IdTable::new_empty();
    durable_table.insert_record(2, ROOT_ENTRY_ID, "notes.txt");
    let notes_path_names = make_path_names(&["notes.txt"]);
    durable_table
        .record_served_file_with_operation(&notes_path_names, &make_file_attributes("version-1"));
    let mut live_table = IdTable::new_empty();
    live_table.insert_record(2, ROOT_ENTRY_ID, "notes.txt");
    let served_differs = live_table.replace_with_durable_table_keeping_served_files(durable_table);
    assert!(served_differs);
    assert_eq!(live_table.find_served_file(&notes_path_names), None);
}

#[test]
fn replacing_with_a_durable_table_overlays_a_surviving_served_version() {
    let mut durable_table = IdTable::new_empty();
    durable_table.insert_record(2, ROOT_ENTRY_ID, "notes.txt");
    let notes_path_names = make_path_names(&["notes.txt"]);
    durable_table
        .record_served_file_with_operation(&notes_path_names, &make_file_attributes("version-1"));
    let mut live_table = IdTable::new_empty();
    live_table.insert_record(2, ROOT_ENTRY_ID, "notes.txt");
    live_table
        .record_served_file_with_operation(&notes_path_names, &make_file_attributes("version-2"));
    let served_differs = live_table.replace_with_durable_table_keeping_served_files(durable_table);
    assert!(served_differs);
    assert_eq!(
        live_table
            .find_served_file(&notes_path_names)
            .unwrap()
            .file_version,
        "version-2"
    );
}

#[test]
fn assign_returns_none_for_an_unknown_parent() {
    let mut table = IdTable::new_empty();
    assert!(table
        .assign_entry_id_with_operation(99, "notes.txt")
        .is_none());
}
