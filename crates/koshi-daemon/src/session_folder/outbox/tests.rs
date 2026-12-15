//! Tests for the outbox.

use super::*;
use crate::session_folder::write_log::{LogSnapshot, SnapshotRange};

fn finished_write(folder_path: &Path) -> FinishedWrite {
    static NEXT_NUMBER: AtomicU64 = AtomicU64::new(0);
    let data_file_path = folder_path.join(format!(
        "test-data-{}",
        NEXT_NUMBER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(&data_file_path, b"hi").expect("the source data writes");
    let data_file = std::fs::File::open(&data_file_path).expect("the source data opens");
    FinishedWrite {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "report.pdf".to_string(),
        ],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 10,
        file_length_bytes: 12,
        snapshot: LogSnapshot {
            file_length_bytes: 12,
            ranges: vec![SnapshotRange {
                start_offset_byte_count: 10,
                byte_count: 2,
                data_offset_in_log: Some(0),
            }],
        },
        data_file,
    }
}

#[test]
fn outbox_keeps_entries_across_reopen_and_state_changes() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let entry_number = {
        let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
        let (entry_number, _) = outbox
            .merge_finished_write(
                finished_write(temp_directory.path()),
                OutboxEntryState::WaitingToSend,
            )
            .expect("the entry lands");
        outbox
            .mark_waiting_as_needing_choice()
            .expect("the state changes");
        entry_number
    };
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox reopens");
    assert!(!outbox.is_empty());
    let summaries = outbox.list_entries();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].entry_number, entry_number);
    assert_eq!(summaries[0].outbox_state, OutboxEntryState::NeedsChoice);

    outbox
        .set_entry_state(entry_number, OutboxEntryState::ChangedOnDesk)
        .expect("the state changes");
    let snapshot = outbox.snapshot(entry_number).expect("the snapshot reads");
    assert_eq!(snapshot.meta.outbox_state, OutboxEntryState::ChangedOnDesk);
    assert_eq!(
        outbox.entry_meta_for_path(&snapshot.meta.path_names),
        Some(snapshot.meta.clone())
    );
    assert_eq!(snapshot.finished_write.file_length_bytes, 12);
    assert_eq!(
        snapshot
            .finished_write
            .range_bytes()
            .expect("the source bytes read"),
        b"hi"
    );
    assert_eq!(
        snapshot.meta.path_names,
        finished_write(temp_directory.path()).path_names
    );

    outbox
        .remove_entry(entry_number)
        .expect("the entry is discarded");
    assert_eq!(outbox.entry_meta_for_path(&snapshot.meta.path_names), None);
    assert!(outbox.is_empty());
    assert!(matches!(
        outbox.snapshot(entry_number),
        Err(OutboxError::NotFound)
    ));
}

#[test]
fn outbox_finish_save_removes_entry_and_merges_new_write_into_same_entry() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let snapshot = outbox.snapshot(entry_number).expect("the snapshot reads");
    assert!(outbox
        .finish_save(entry_number, snapshot.revision, 12, "version-2")
        .expect("the save finishes"));
    assert!(outbox.is_empty());

    let (first_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let (second_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry merges");
    assert_eq!(first_number, second_number);
    assert_eq!(outbox.list_entries().len(), 1);
}

#[test]
fn outbox_failed_copy_keeps_the_index_and_previous_revision_after_reopen() {
    let folder = tempfile::tempdir().unwrap();
    let outbox = Outbox::open(folder.path()).unwrap();
    let original = finished_write(folder.path());
    let path_names = original.path_names.clone();
    let (entry_number, revision) = outbox
        .merge_finished_write(original, OutboxEntryState::NeedsChoice)
        .unwrap();
    let mut broken = finished_write(folder.path());
    broken.file_length_bytes = 11;
    broken.snapshot.file_length_bytes = 11;
    broken.snapshot.ranges[0].byte_count = 1;
    broken.snapshot.ranges[0].data_offset_in_log = Some(2);
    assert!(matches!(
        outbox.merge_finished_write(broken, OutboxEntryState::WaitingToSend),
        Err(OutboxError::Io(copy_error)) if copy_error.kind() == io::ErrorKind::UnexpectedEof
    ));
    assert_eq!(outbox.snapshot(entry_number).unwrap().revision, revision);
    drop(outbox);
    let outbox = Outbox::open(folder.path()).unwrap();
    let recovered = outbox.snapshot(entry_number).unwrap();
    assert_eq!(
        outbox.entry_meta_for_path(&path_names),
        Some(recovered.meta.clone())
    );
    assert_eq!(recovered.meta.outbox_state, OutboxEntryState::NeedsChoice);
    assert_eq!(recovered.finished_write.file_length_bytes, 12);
    assert_eq!(recovered.finished_write.range_bytes().unwrap(), b"hi");
}

#[test]
fn outbox_discards_a_damaged_unreadable_entry() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let meta_file_path = temp_directory.path().join("1.meta");
    let data_file_path = temp_directory.path().join("1.data");
    std::fs::write(&meta_file_path, b"not json").expect("the damaged meta writes");
    std::fs::write(&data_file_path, b"data").expect("the data writes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    assert!(!outbox.is_empty());
    assert_eq!(outbox.list_entries().len(), 1);
    outbox.remove_entry(1).expect("the damaged entry discards");
    assert!(outbox.is_empty());
    assert!(!meta_file_path.exists());
    assert!(!data_file_path.exists());
    assert!(matches!(outbox.remove_entry(1), Err(OutboxError::NotFound)));
}
