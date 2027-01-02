//! Tests for the create records.

use std::sync::Arc;
use std::time::Duration;

use super::*;

/// The attributes of an entry of `entry_kind` with `entry_identity_key` and
/// `file_version`.
fn build_attributes(
    entry_kind: FileEntryKind,
    entry_identity_key: &str,
    file_version: &str,
) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind,
        file_length_bytes: 0,
        file_version: file_version.to_string(),
        entry_identity_key: entry_identity_key.to_string(),
        unix_mode: 0o600,
        modified_time_unix_ns: 0,
    }
}

fn build_path_names(entry_name: &str) -> Vec<String> {
    vec![
        "home".to_string(),
        "user".to_string(),
        entry_name.to_string(),
    ]
}

#[test]
fn a_created_entry_is_the_entry_of_the_same_path_identity_and_version() {
    let made_attributes =
        build_attributes(FileEntryKind::RegularFile, "16:25:7.0", "unix:16:25:7.0:1");
    let created_entry =
        CreatedEntry::from_attributes(&build_path_names("new.txt"), &made_attributes);

    assert!(created_entry.is_entry_of(&build_path_names("new.txt"), &made_attributes));
    assert!(!created_entry.is_entry_of(&build_path_names("other.txt"), &made_attributes));
    assert!(!created_entry.is_entry_of(
        &build_path_names("new.txt"),
        &build_attributes(FileEntryKind::RegularFile, "16:26:7.0", "unix:16:26:7.0:1"),
    ));
    assert!(!created_entry.is_entry_of(
        &build_path_names("new.txt"),
        &build_attributes(FileEntryKind::RegularFile, "16:25:7.0", "unix:16:25:7.0:2"),
    ));
}

#[test]
fn a_created_folder_is_the_entry_of_its_identity_at_any_version() {
    let made_attributes =
        build_attributes(FileEntryKind::Directory, "16:30:7.0", "unix:16:30:7.0:1");
    let created_entry = CreatedEntry::from_attributes(&build_path_names("docs"), &made_attributes);

    assert!(created_entry.is_entry_of(
        &build_path_names("docs"),
        &build_attributes(FileEntryKind::Directory, "16:30:7.0", "unix:16:30:7.0:5"),
    ));
    assert!(!created_entry.is_entry_of(
        &build_path_names("docs"),
        &build_attributes(FileEntryKind::Directory, "16:31:7.0", "unix:16:31:7.0:1"),
    ));
}

#[test]
fn a_created_entry_with_no_identity_key_is_the_entry_of_nothing() {
    let made_attributes = build_attributes(FileEntryKind::RegularFile, "", "unix:1");
    let created_entry =
        CreatedEntry::from_attributes(&build_path_names("new.txt"), &made_attributes);

    assert!(!created_entry.is_entry_of(&build_path_names("new.txt"), &made_attributes));
}

#[test]
fn a_create_records_its_entry_and_a_create_with_no_entry_removes_the_record() {
    let created_entries = CreatedEntries::default();
    let made_attributes =
        build_attributes(FileEntryKind::RegularFile, "16:25:7.0", "unix:16:25:7.0:1");
    let created_entry =
        CreatedEntry::from_attributes(&build_path_names("new.txt"), &made_attributes);

    assert_eq!(created_entries.start_create(CreateRequestId([1; 16])), None);
    created_entries.end_create(CreateRequestId([1; 16]), Some(created_entry.clone()));
    assert_eq!(
        created_entries.find_created_entry(CreateRequestId([1; 16])),
        Some(created_entry.clone())
    );
    assert_eq!(
        created_entries.start_create(CreateRequestId([1; 16])),
        Some(created_entry)
    );
    created_entries.end_create(CreateRequestId([1; 16]), None);
    assert_eq!(
        created_entries.find_created_entry(CreateRequestId([1; 16])),
        None
    );
    assert_eq!(
        created_entries.find_created_entry(CreateRequestId([2; 16])),
        None
    );
}

#[test]
fn a_find_waits_for_the_running_create_of_its_id() {
    let created_entries = Arc::new(CreatedEntries::default());
    let made_attributes =
        build_attributes(FileEntryKind::RegularFile, "16:25:7.0", "unix:16:25:7.0:1");
    let created_entry =
        CreatedEntry::from_attributes(&build_path_names("new.txt"), &made_attributes);
    assert_eq!(created_entries.start_create(CreateRequestId([1; 16])), None);
    let (found_sender, found_receiver) = std::sync::mpsc::channel();
    let finding_entries = Arc::clone(&created_entries);
    let find_thread = std::thread::spawn(move || {
        let found_entry = finding_entries.find_created_entry(CreateRequestId([1; 16]));
        found_sender.send(found_entry).expect("the finding is sent");
    });

    assert_eq!(
        found_receiver.recv_timeout(Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    created_entries.end_create(CreateRequestId([1; 16]), Some(created_entry.clone()));

    assert_eq!(
        found_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(Some(created_entry))
    );
    find_thread.join().expect("the find thread ends");
}

#[test]
fn create_record_4097_drops_the_oldest_record() {
    let created_entries = CreatedEntries::default();
    let made_attributes =
        build_attributes(FileEntryKind::RegularFile, "16:25:7.0", "unix:16:25:7.0:1");
    let created_entry =
        CreatedEntry::from_attributes(&build_path_names("new.txt"), &made_attributes);
    let build_request_id = |record_index: usize| {
        let mut request_id_bytes = [0; 16];
        request_id_bytes[..8].copy_from_slice(&(record_index as u64).to_le_bytes());
        CreateRequestId(request_id_bytes)
    };
    for record_index in 0..=MAX_CREATED_ENTRY_COUNT {
        created_entries.start_create(build_request_id(record_index));
        created_entries.end_create(build_request_id(record_index), Some(created_entry.clone()));
    }

    assert_eq!(
        created_entries.find_created_entry(build_request_id(0)),
        None
    );
    assert_eq!(
        created_entries.find_created_entry(build_request_id(1)),
        Some(created_entry.clone())
    );
    assert_eq!(
        created_entries.find_created_entry(build_request_id(MAX_CREATED_ENTRY_COUNT)),
        Some(created_entry)
    );
}
