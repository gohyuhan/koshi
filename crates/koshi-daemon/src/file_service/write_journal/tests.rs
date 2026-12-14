//! Tests for the file service write journal and its replay.

use std::path::Path;

use tempfile::TempDir;

use super::super::write::{find_entry_in_change_folder, open_change_folder};
use super::*;
use crate::file_service::tests::path_names_of;

fn stat_of(path_names: &[String]) -> EntryStat {
    let parent_names = super::super::parent_path_names(path_names);
    let change_folder = open_change_folder(&parent_names).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name");
    find_entry_in_change_folder(&change_folder, entry_name).expect("the entry stats")
}

/// One in-place record for the entry at `path_names`.
fn writing_in_place_step(
    path_names: &[String],
    base_version: &str,
    old_file_length_bytes: u64,
    backed_up_ranges: Vec<WrittenRange>,
) -> JournaledWriteStep {
    let target_stat = stat_of(path_names);
    JournaledWriteStep::WritingInPlace {
        target_path_names: path_names.to_vec(),
        target_file_number: target_stat.file_number.clone(),
        target_birth_time: target_stat.birth_time,
        base_version: base_version.to_string(),
        old_file_length_bytes,
        backed_up_ranges,
    }
}

/// One rename-by-link record between the two paths.
fn renaming_by_link_step(
    from_path_names: &[String],
    to_path_names: &[String],
) -> JournaledWriteStep {
    let source_stat = stat_of(from_path_names);
    JournaledWriteStep::RenamingByLink {
        from_path_names: from_path_names.to_vec(),
        to_path_names: to_path_names.to_vec(),
        source_file_number: source_stat.file_number.clone(),
        source_birth_time: source_stat.birth_time,
    }
}

fn open_test_journal(state_directory: &Path) -> WriteJournal {
    WriteJournal::open_write_journal(state_directory, &state_directory.join("run"))
        .expect("the journal opens")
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
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                10,
                vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            ),
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!backup_path.exists());
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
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
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                10,
                vec![WrittenRange {
                    start_offset_byte_count: 4,
                    byte_count: 6,
                }],
            ),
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
fn replay_discards_a_record_whose_file_was_replaced() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"old-bytes!").expect("the fixture writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let backup_path = journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"old-").expect("the backup writes");
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names_of(&file_path, &[]),
                target_file_number: "0".to_string(),
                target_birth_time: None,
                base_version: "stale-base-version".to_string(),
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
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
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
    let record_path = resolve_record_path(journal.journal_folder(), "cccccccccccccccc");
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
        target_file_number: "2".to_string(),
        target_birth_time: Some((3, 4)),
        base_version: "unix:1:2:-:0:0:0:0:10".to_string(),
        old_file_length_bytes: 10,
        backed_up_ranges: vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4,
        }],
    };
    journal
        .record_write_step(write_id, &step)
        .expect("the record writes");
    let record_bytes = std::fs::read(resolve_record_path(journal.journal_folder(), write_id))
        .expect("the record reads");
    let record: WriteJournalRecord =
        serde_json::from_slice(&record_bytes).expect("the record parses");
    assert_eq!(record.journal_format, 1);
    assert_eq!(record.write_step, step);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(resolve_record_path(journal.journal_folder(), write_id))
            .expect("the metadata reads")
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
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
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                10,
                vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            ),
        )
        .expect("the record writes");
    let away_folder = directory.path().join("sub-away");
    std::fs::rename(&subfolder, &away_folder).expect("the subfolder moves away");
    let first_counts = journal.replay_write_journal();
    assert_eq!(first_counts.deferred_record_count, 1);
    assert_eq!(first_counts.restored_write_count, 0);
    assert!(resolve_record_path(journal.journal_folder(), &write_id).exists());
    assert!(backup_path.exists());
    std::fs::rename(&away_folder, &subfolder).expect("the subfolder returns");
    let second_counts = journal.replay_write_journal();
    assert_eq!(second_counts.restored_write_count, 1);
    assert_eq!(second_counts.deferred_record_count, 0);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
    assert!(!backup_path.exists());
}

#[test]
fn an_unreadable_record_keeps_the_backup_of_its_write_id() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    let record_path = resolve_record_path(journal.journal_folder(), "eeeeeeeeeeeeeeee");
    std::fs::write(&record_path, b"not json").expect("the bad record writes");
    let backup_path = journal.resolve_backup_path("eeeeeeeeeeeeeeee");
    std::fs::write(&backup_path, b"old-bytes").expect("the backup writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.kept_unreadable_record_count, 1);
    assert_eq!(
        std::fs::read(&backup_path).expect("the backup reads"),
        b"old-bytes"
    );
}

#[cfg(unix)]
#[test]
fn the_journal_owner_key_is_the_fnv_1a_hash_of_the_runtime_directory_path_bytes() {
    assert_eq!(
        compute_journal_owner_key(Path::new("/tmp/koshi-5000")),
        "3069c1fa76a6fbe6"
    );
}

#[cfg(windows)]
#[test]
fn the_journal_owner_key_is_the_fnv_1a_hash_of_the_runtime_directory_path_code_units() {
    assert_eq!(
        compute_journal_owner_key(Path::new("C:\\koshi\\run")),
        "18a606a3d840374b"
    );
}

#[test]
fn a_journal_held_by_a_running_router_is_not_replayed_and_an_abandoned_one_is() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the fixture writes");
    let first_journal = WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("run-first"),
    )
    .expect("the first journal opens");
    let second_journal = WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("run-second"),
    )
    .expect("the second journal opens");
    assert_ne!(
        first_journal.journal_folder(),
        second_journal.journal_folder()
    );
    let write_id = first_journal.create_write_id().expect("the id makes");
    let backup_path = first_journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"abcd").expect("the backup writes");
    first_journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                10,
                vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            ),
        )
        .expect("the record writes");
    let held_counts = second_journal.replay_write_journal();
    assert_eq!(held_counts, WriteJournalReplayCounts::default());
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    let first_record_path = resolve_record_path(first_journal.journal_folder(), &write_id);
    drop(first_journal);
    let abandoned_counts = second_journal.replay_write_journal();
    assert_eq!(abandoned_counts.restored_write_count, 1);
    assert!(!backup_path.exists());
    assert!(!first_record_path.exists());
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

#[test]
fn a_released_journal_lock_lets_the_next_router_of_the_runtime_folder_open_the_journal() {
    let state_directory = TempDir::new().expect("the state directory makes");
    let first_journal = open_test_journal(state_directory.path());
    first_journal.release_journal_lock();
    let (opened_sender, opened_receiver) = std::sync::mpsc::channel();
    let state_path = state_directory.path().to_path_buf();
    std::thread::spawn(move || {
        let second_journal = open_test_journal(&state_path);
        let _ = opened_sender.send(second_journal.journal_folder().to_path_buf());
    });
    assert_eq!(
        opened_receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the second open ends"),
        first_journal.journal_folder()
    );
}

#[cfg(unix)]
#[test]
fn a_renaming_by_link_record_with_both_names_on_the_source_removes_the_source_name() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let from_path = directory.path().join("draft.txt");
    std::fs::write(&from_path, b"draft-bytes").expect("the fixture writes");
    let to_path = directory.path().join("final.txt");
    std::fs::hard_link(&from_path, &to_path).expect("the link makes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    journal
        .record_write_step(
            &write_id,
            &renaming_by_link_step(
                &path_names_of(&from_path, &[]),
                &path_names_of(&to_path, &[]),
            ),
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(counts.discarded_record_count, 0);
    assert!(!from_path.exists());
    assert_eq!(
        std::fs::read(&to_path).expect("the file reads"),
        b"draft-bytes"
    );
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
}

#[test]
fn a_renaming_by_link_record_with_another_file_at_the_destination_changes_nothing() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let from_path = directory.path().join("draft.txt");
    std::fs::write(&from_path, b"draft-bytes").expect("the fixture writes");
    let to_path = directory.path().join("final.txt");
    std::fs::write(&to_path, b"final-bytes").expect("the fixture writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    journal
        .record_write_step(
            &write_id,
            &renaming_by_link_step(
                &path_names_of(&from_path, &[]),
                &path_names_of(&to_path, &[]),
            ),
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 0);
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&from_path).expect("the file reads"),
        b"draft-bytes"
    );
    assert_eq!(
        std::fs::read(&to_path).expect("the file reads"),
        b"final-bytes"
    );
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
}

#[test]
fn replay_drops_a_record_whose_file_never_changed() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"abcdefghij").expect("the fixture writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let backup_path = journal.resolve_backup_path(&write_id);
    std::fs::write(&backup_path, b"abcd").expect("the backup writes");
    let current_version = stat_of(&path_names_of(&file_path, &[])).file_version;
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                &current_version,
                10,
                vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
            ),
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 0);
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!backup_path.exists());
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
}
