//! Tests for the file service write journal and its replay.

use std::path::Path;

use tempfile::TempDir;

use super::super::write::{find_entry_in_change_folder, open_change_folder};
use super::*;
use crate::file_service::tests::path_names_of;

fn identity_of(path_names: &[String]) -> String {
    let parent_names = super::super::parent_path_names(path_names);
    let change_folder = open_change_folder(&parent_names).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name");
    find_entry_in_change_folder(&change_folder, entry_name)
        .expect("the entry stats")
        .identity_key
}

fn open_test_journal(state_directory: &Path) -> WriteJournal {
    WriteJournal::open_write_journal(state_directory).expect("the journal opens")
}

#[test]
fn a_replacing_record_removes_a_leftover_temporary_file_and_keeps_the_target_whole() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"old-bytes").expect("the fixture writes");
    let temporary_path = directory
        .path()
        .join(".notes.txt.koshi-save-0123456789abcdef");
    std::fs::write(&temporary_path, b"partial").expect("the temporary writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::Replacing {
                target_path_names: path_names_of(&file_path, &[]),
                temporary_entry_name: ".notes.txt.koshi-save-0123456789abcdef".to_string(),
                replaced_backup_entry_name: None,
            },
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(counts.discarded_record_count, 0);
    assert_eq!(counts.kept_unreadable_record_count, 0);
    assert!(!temporary_path.exists());
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"old-bytes"
    );
    assert!(!journal.resolve_record_path(&write_id).exists());
}

#[test]
fn a_replacing_record_with_no_temporary_file_only_deletes_the_record() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"new-bytes").expect("the fixture writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::Replacing {
                target_path_names: path_names_of(&file_path, &[]),
                temporary_entry_name: ".notes.txt.koshi-save-0123456789abcdef".to_string(),
                replaced_backup_entry_name: None,
            },
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"new-bytes"
    );
    assert!(!journal.resolve_record_path(&write_id).exists());
}

#[test]
fn an_in_place_record_restores_the_old_bytes_and_the_old_length_when_growing() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghijZZZZ").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let backup_path = journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"abcd").expect("the backup writes");
    let backup_file_name = backup_path
        .file_name()
        .expect("the name")
        .to_string_lossy()
        .into_owned();
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names_of(&file_path, &[]),
                target_identity_key: identity_of(&path_names_of(&file_path, &[])),
                backup_file_name,
                old_file_length_bytes: 10,
                backed_up_ranges: vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            },
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!backup_path.exists());
    assert!(!journal.resolve_record_path(&write_id).exists());
}

#[test]
fn an_in_place_record_restores_the_old_bytes_when_shrinking() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"abcd").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let backup_path = journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"efghij").expect("the backup writes");
    let backup_file_name = backup_path
        .file_name()
        .expect("the name")
        .to_string_lossy()
        .into_owned();
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names_of(&file_path, &[]),
                target_identity_key: identity_of(&path_names_of(&file_path, &[])),
                backup_file_name,
                old_file_length_bytes: 10,
                backed_up_ranges: vec![WrittenRange {
                    start_offset_byte_count: 4,
                    byte_count: 6,
                }],
            },
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

#[test]
fn an_in_place_record_with_another_identity_leaves_the_target_untouched_and_deletes_record_and_backup(
) {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"old-bytes!").expect("the fixture writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let backup_path = journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"old-").expect("the backup writes");
    let backup_file_name = backup_path
        .file_name()
        .expect("the name")
        .to_string_lossy()
        .into_owned();
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names_of(&file_path, &[]),
                target_identity_key: "0:0".to_string(),
                backup_file_name,
                old_file_length_bytes: 10,
                backed_up_ranges: vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            },
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 0);
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"old-bytes!"
    );
    assert!(!backup_path.exists());
    assert!(!journal.resolve_record_path(&write_id).exists());
}

#[test]
fn replay_sweeps_staging_files_and_orphan_backups() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    std::fs::write(journal.resolve_staging_path("aaaaaaaaaaaaaaaa"), b"x")
        .expect("the staging writes");
    std::fs::write(journal.resolve_backup_path("bbbbbbbbbbbbbbbb"), b"x")
        .expect("the backup writes");
    let _counts = journal.replay_write_journal();
    assert!(!journal.resolve_staging_path("aaaaaaaaaaaaaaaa").exists());
    assert!(!journal.resolve_backup_path("bbbbbbbbbbbbbbbb").exists());
}

#[test]
fn an_unreadable_record_stays_and_is_counted() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    let record_path = journal.resolve_record_path("cccccccccccccccc");
    std::fs::write(&record_path, b"not json").expect("the bad record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.kept_unreadable_record_count, 1);
    assert_eq!(counts.restored_write_count, 0);
    assert!(record_path.exists());
}

#[test]
fn a_record_reads_back_equal_and_writes_mode_0600_on_unix() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    let write_id = "dddddddddddddddd";
    let step = JournaledWriteStep::WritingInPlace {
        target_path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "notes.txt".to_string(),
        ],
        target_identity_key: "1:2".to_string(),
        backup_file_name: "dddddddddddddddd.backup".to_string(),
        old_file_length_bytes: 10,
        backed_up_ranges: vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4,
        }],
    };
    journal
        .record_write_step(write_id, &step)
        .expect("the record writes");
    let record_bytes =
        std::fs::read(journal.resolve_record_path(write_id)).expect("the record reads");
    let record: WriteJournalRecord =
        serde_json::from_slice(&record_bytes).expect("the record parses");
    assert_eq!(record.journal_format, 1);
    assert_eq!(record.write_step, step);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(journal.resolve_record_path(write_id))
            .expect("the metadata reads")
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[cfg(windows)]
#[test]
fn a_replacing_record_on_windows_restores_the_backup_when_the_target_is_missing() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    let backup_path = directory
        .path()
        .join(".notes.txt.koshi-replaced-0123456789abcdef");
    std::fs::write(&backup_path, b"old-bytes").expect("the backup writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::Replacing {
                target_path_names: path_names_of(&file_path, &[]),
                temporary_entry_name: ".notes.txt.koshi-save-0123456789abcdef".to_string(),
                replaced_backup_entry_name: Some(
                    ".notes.txt.koshi-replaced-0123456789abcdef".to_string(),
                ),
            },
        )
        .expect("the record writes");
    let _counts = journal.replay_write_journal();
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"old-bytes"
    );
}

#[test]
fn a_record_with_a_missing_target_folder_is_deferred_then_restored_when_the_folder_returns() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let subfolder = directory.path().join("sub");
    std::fs::create_dir(&subfolder).expect("the subfolder makes");
    let file_path = subfolder.join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let backup_path = journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"abcd").expect("the backup writes");
    let backup_file_name = backup_path
        .file_name()
        .expect("the name")
        .to_string_lossy()
        .into_owned();
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names_of(&file_path, &[]),
                target_identity_key: identity_of(&path_names_of(&file_path, &[])),
                backup_file_name,
                old_file_length_bytes: 10,
                backed_up_ranges: vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            },
        )
        .expect("the record writes");
    let away_folder = directory.path().join("sub-away");
    std::fs::rename(&subfolder, &away_folder).expect("the subfolder moves away");
    let first_counts = journal.replay_write_journal();
    assert_eq!(first_counts.deferred_record_count, 1);
    assert_eq!(first_counts.restored_write_count, 0);
    assert!(journal.resolve_record_path(&write_id).exists());
    assert!(backup_path.exists());
    std::fs::rename(&away_folder, &subfolder).expect("the subfolder returns");
    let second_counts = journal.replay_write_journal();
    assert_eq!(second_counts.restored_write_count, 1);
    assert_eq!(second_counts.deferred_record_count, 0);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!journal.resolve_record_path(&write_id).exists());
    assert!(!backup_path.exists());
}

#[test]
fn a_replacing_record_with_a_missing_folder_is_deferred_then_removes_the_temp_file() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let subfolder = directory.path().join("sub");
    std::fs::create_dir(&subfolder).expect("the subfolder makes");
    let file_path = subfolder.join("notes.txt");
    std::fs::write(&file_path, b"old-bytes").expect("the fixture writes");
    let temporary_path = subfolder.join(".notes.txt.koshi-save-0123456789abcdef");
    std::fs::write(&temporary_path, b"partial").expect("the temporary writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::Replacing {
                target_path_names: path_names_of(&file_path, &[]),
                temporary_entry_name: ".notes.txt.koshi-save-0123456789abcdef".to_string(),
                replaced_backup_entry_name: None,
            },
        )
        .expect("the record writes");
    let away_folder = directory.path().join("sub-away");
    std::fs::rename(&subfolder, &away_folder).expect("the subfolder moves away");
    let first_counts = journal.replay_write_journal();
    assert_eq!(first_counts.deferred_record_count, 1);
    assert!(journal.resolve_record_path(&write_id).exists());
    std::fs::rename(&away_folder, &subfolder).expect("the subfolder returns");
    let second_counts = journal.replay_write_journal();
    assert_eq!(second_counts.restored_write_count, 1);
    assert!(!temporary_path.exists());
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"old-bytes"
    );
    assert!(!journal.resolve_record_path(&write_id).exists());
}
