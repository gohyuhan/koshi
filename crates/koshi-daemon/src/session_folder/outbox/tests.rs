//! Tests for the outbox.

use super::*;

fn finished_write() -> FinishedWrite {
    FinishedWrite {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "report.pdf".to_string(),
        ],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 10,
        file_length_bytes: 12,
        written_ranges: vec![koshi_ipc::file_service::WrittenRange {
            start_offset_byte_count: 10,
            byte_count: 2,
        }],
        range_bytes: b"hi".to_vec(),
    }
}

#[test]
fn outbox_keeps_entries_across_reopen_and_state_changes() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let entry_number = {
        let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
        let (entry_number, _) = outbox
            .merge_finished_write(finished_write(), OutboxEntryState::WaitingToSend)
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
    assert_eq!(snapshot.finished_write.file_length_bytes, 12);
    assert_eq!(snapshot.finished_write.range_bytes, b"hi");
    assert_eq!(snapshot.meta.path_names, finished_write().path_names);

    outbox
        .remove_entry(entry_number)
        .expect("the entry is discarded");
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
        .merge_finished_write(finished_write(), OutboxEntryState::WaitingToSend)
        .expect("the entry lands");
    let snapshot = outbox.snapshot(entry_number).expect("the snapshot reads");
    assert!(outbox
        .finish_save(entry_number, snapshot.revision, 12, "version-2")
        .expect("the save finishes"));
    assert!(outbox.is_empty());

    let (first_number, _) = outbox
        .merge_finished_write(finished_write(), OutboxEntryState::WaitingToSend)
        .expect("the entry lands");
    let (second_number, _) = outbox
        .merge_finished_write(finished_write(), OutboxEntryState::WaitingToSend)
        .expect("the entry merges");
    assert_eq!(first_number, second_number);
    assert_eq!(outbox.list_entries().len(), 1);
}
