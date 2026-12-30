//! Tests for the file service write journal and its replay.

use std::path::{Path, PathBuf};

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

/// The old and the new shape of one in-place commit in a test record.
struct InPlaceShape {
    old_file_length_bytes: u64,
    file_length_bytes: u64,
    written_ranges: Vec<WrittenRange>,
    backed_up_ranges: Vec<WrittenRange>,
}

/// One in-place record for the entry at `path_names`.
fn writing_in_place_step(
    path_names: &[String],
    base_version: &str,
    in_place_shape: InPlaceShape,
) -> JournaledWriteStep {
    let target_stat = stat_of(path_names);
    JournaledWriteStep::WritingInPlace {
        target_path_names: path_names.to_vec(),
        target_identity: RecordedFileIdentity::from_entry_stat(&target_stat),
        base_version: base_version.to_string(),
        old_file_length_bytes: in_place_shape.old_file_length_bytes,
        file_length_bytes: in_place_shape.file_length_bytes,
        written_ranges: in_place_shape.written_ranges,
        backed_up_ranges: in_place_shape.backed_up_ranges,
        mode_change: None,
    }
}

/// The in-place record `write_step` with `recorded_mode_change`.
#[cfg(unix)]
fn with_mode_change(
    mut write_step: JournaledWriteStep,
    recorded_mode_change: RecordedModeChange,
) -> JournaledWriteStep {
    if let JournaledWriteStep::WritingInPlace { mode_change, .. } = &mut write_step {
        *mode_change = Some(recorded_mode_change);
    }
    write_step
}

/// A 10-byte file that keeps its length, written and backed up at
/// (0, 4).
fn same_length_shape_writing_first_four_bytes() -> InPlaceShape {
    InPlaceShape {
        old_file_length_bytes: 10,
        file_length_bytes: 10,
        written_ranges: vec![range_at(0, 4)],
        backed_up_ranges: vec![range_at(0, 4)],
    }
}

/// One range of `byte_count` bytes at `start_offset_byte_count`.
fn range_at(start_offset_byte_count: u64, byte_count: u64) -> WrittenRange {
    WrittenRange {
        start_offset_byte_count,
        byte_count,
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
        source_identity: RecordedFileIdentity::from_entry_stat(&source_stat),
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
    let staging_path = journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"WXYZZZZZabcd").expect("the staging writes");
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                InPlaceShape {
                    old_file_length_bytes: 10,
                    file_length_bytes: 14,
                    written_ranges: vec![range_at(0, 4), range_at(10, 4)],
                    backed_up_ranges: vec![range_at(0, 4)],
                },
            ),
            SyncStrength::Durable,
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!staging_path.exists());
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
    std::fs::write(journal.resolve_staging_path(&write_id), b"efghij").expect("the staging writes");
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                InPlaceShape {
                    old_file_length_bytes: 10,
                    file_length_bytes: 4,
                    written_ranges: Vec::new(),
                    backed_up_ranges: vec![range_at(4, 6)],
                },
            ),
            SyncStrength::Durable,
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
fn replay_leaves_a_shortened_file_untouched_until_the_entire_tail_is_available() {
    let directory = TempDir::new().unwrap();
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"aXYd").unwrap();
    let journal = open_test_journal(directory.path());
    let write_id = journal.create_write_id().unwrap();
    let staging_path = journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"XYbcef").unwrap();
    let step = writing_in_place_step(
        &path_names_of(&file_path, &[]),
        "stale-base-version",
        InPlaceShape {
            old_file_length_bytes: 10,
            file_length_bytes: 4,
            written_ranges: vec![range_at(1, 2)],
            backed_up_ranges: vec![range_at(1, 2), range_at(4, 6)],
        },
    );
    journal
        .record_write_step(&write_id, &step, SyncStrength::Durable)
        .unwrap();
    assert_eq!(journal.replay_write_journal().deferred_record_count, 1);
    assert_eq!(std::fs::read(&file_path).unwrap(), b"aXYd");
    std::fs::write(&staging_path, b"XYbcefghij").unwrap();
    assert_eq!(journal.replay_write_journal().restored_write_count, 1);
    assert_eq!(std::fs::read(&file_path).unwrap(), b"abcdefghij");
}

#[test]
fn replay_defers_a_staging_length_overflow_before_comparing_target_bytes() {
    let directory = TempDir::new().unwrap();
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"abcdefghij").unwrap();
    let journal = open_test_journal(directory.path());
    let write_id = journal.create_write_id().unwrap();
    let staging_path = journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"WXYZ").unwrap();
    let step = writing_in_place_step(
        &path_names_of(&file_path, &[]),
        "stale-base-version",
        InPlaceShape {
            old_file_length_bytes: 10,
            file_length_bytes: u64::MAX,
            written_ranges: vec![range_at(0, u64::MAX)],
            backed_up_ranges: vec![range_at(0, 10)],
        },
    );
    journal
        .record_write_step(&write_id, &step, SyncStrength::Durable)
        .unwrap();
    assert_eq!(journal.replay_write_journal().deferred_record_count, 1);
    assert_eq!(std::fs::read(&file_path).unwrap(), b"abcdefghij");
    assert_eq!(std::fs::read(&staging_path).unwrap(), b"WXYZ");
}

#[test]
fn replay_checks_packed_ranges_across_the_old_end_and_a_gap() {
    let directory = TempDir::new().unwrap();
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"aXcdYZ1\0\0Q").unwrap();
    let journal = open_test_journal(directory.path());
    let write_id = journal.create_write_id().unwrap();
    std::fs::write(journal.resolve_staging_path(&write_id), b"XYZ1Qbef").unwrap();
    let step = writing_in_place_step(
        &path_names_of(&file_path, &[]),
        "stale-base-version",
        InPlaceShape {
            old_file_length_bytes: 6,
            file_length_bytes: 10,
            written_ranges: vec![range_at(1, 1), range_at(4, 3), range_at(9, 1)],
            backed_up_ranges: vec![range_at(1, 1), range_at(4, 2)],
        },
    );
    journal
        .record_write_step(&write_id, &step, SyncStrength::Durable)
        .unwrap();
    assert_eq!(journal.replay_write_journal().restored_write_count, 1);
    assert_eq!(std::fs::read(&file_path).unwrap(), b"abcdef");
}

#[test]
fn replay_rejects_overflowing_ranges_and_mismatched_backups_before_touching_the_target() {
    let directory = TempDir::new().unwrap();
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").unwrap();
    let journal = open_test_journal(directory.path());
    for written_range in [range_at(u64::MAX, 2), range_at(2, 4)] {
        let write_id = journal.create_write_id().unwrap();
        std::fs::write(journal.resolve_staging_path(&write_id), b"WXYZabcd").unwrap();
        let step = writing_in_place_step(
            &path_names_of(&file_path, &[]),
            "stale-base-version",
            InPlaceShape {
                written_ranges: vec![written_range],
                ..same_length_shape_writing_first_four_bytes()
            },
        );
        journal
            .record_write_step(&write_id, &step, SyncStrength::Durable)
            .unwrap();
    }
    assert_eq!(
        journal.replay_write_journal(),
        WriteJournalReplayCounts {
            kept_unreadable_record_count: 2,
            ..Default::default()
        }
    );
    assert_eq!(std::fs::read(&file_path).unwrap(), b"WXYZefghij");
}

#[test]
fn replay_discards_a_record_whose_file_was_replaced() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"old-bytes!").expect("the fixture writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    let staging_path = journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"WXYZold-").expect("the staging writes");
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names_of(&file_path, &[]),
                target_identity: RecordedFileIdentity {
                    volume_number: "0".to_string(),
                    file_number: "0".to_string(),
                    birth_time: None,
                },
                base_version: "stale-base-version".to_string(),
                old_file_length_bytes: 10,
                file_length_bytes: 10,
                written_ranges: vec![range_at(0, 4)],
                backed_up_ranges: vec![range_at(0, 4)],
                mode_change: None,
            },
            SyncStrength::Durable,
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 0);
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"old-bytes!"
    );
    assert!(!staging_path.exists());
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
}

#[test]
fn replay_sweeps_orphan_staging_files_and_atomic_write_leftovers() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    std::fs::write(journal.resolve_staging_path("aaaaaaaaaaaaaaaa"), b"x")
        .expect("the staging writes");
    std::fs::write(journal.journal_folder().join(".tmp-bbbbbbbbbbbbbbbb"), b"x")
        .expect("the atomic-write leftover writes");
    let _counts = journal.replay_write_journal();
    assert!(!journal.resolve_staging_path("aaaaaaaaaaaaaaaa").exists());
    assert!(!journal
        .journal_folder()
        .join(".tmp-bbbbbbbbbbbbbbbb")
        .exists());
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
        target_identity: RecordedFileIdentity {
            volume_number: "1".to_string(),
            file_number: "2".to_string(),
            birth_time: Some((3, 4)),
        },
        base_version: "unix:1:2:-:0:0:0:0:10".to_string(),
        old_file_length_bytes: 10,
        file_length_bytes: 10,
        written_ranges: vec![range_at(0, 4)],
        backed_up_ranges: vec![range_at(0, 4)],
        mode_change: Some(RecordedModeChange {
            original_mode: 0o444,
            changed_mode: 0o644,
        }),
    };
    journal
        .record_write_step(write_id, &step, SyncStrength::Durable)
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
    let staging_path = journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"WXYZabcd").expect("the staging writes");
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                same_length_shape_writing_first_four_bytes(),
            ),
            SyncStrength::Durable,
        )
        .expect("the record writes");
    let away_folder = directory.path().join("sub-away");
    std::fs::rename(&subfolder, &away_folder).expect("the subfolder moves away");
    let first_counts = journal.replay_write_journal();
    assert_eq!(first_counts.deferred_record_count, 1);
    assert_eq!(first_counts.restored_write_count, 0);
    assert!(resolve_record_path(journal.journal_folder(), &write_id).exists());
    assert!(staging_path.exists());
    std::fs::rename(&away_folder, &subfolder).expect("the subfolder returns");
    let second_counts = journal.replay_write_journal();
    assert_eq!(second_counts.restored_write_count, 1);
    assert_eq!(second_counts.deferred_record_count, 0);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
    assert!(!staging_path.exists());
}

#[test]
fn an_unreadable_record_keeps_the_staging_file_of_its_write_id() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    let record_path = resolve_record_path(journal.journal_folder(), "eeeeeeeeeeeeeeee");
    std::fs::write(&record_path, b"not json").expect("the bad record writes");
    let staging_path = journal.resolve_staging_path("eeeeeeeeeeeeeeee");
    std::fs::write(&staging_path, b"old-bytes").expect("the staging writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.kept_unreadable_record_count, 1);
    assert_eq!(
        std::fs::read(&staging_path).expect("the staging reads"),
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
    let staging_path = first_journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"WXYZabcd").expect("the staging writes");
    first_journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                same_length_shape_writing_first_four_bytes(),
            ),
            SyncStrength::Durable,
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
    assert!(!staging_path.exists());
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
            SyncStrength::Durable,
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
            SyncStrength::Durable,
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
    let staging_path = journal.resolve_staging_path(&write_id);
    std::fs::write(&staging_path, b"WXYZabcd").expect("the staging writes");
    let current_version = stat_of(&path_names_of(&file_path, &[])).file_version;
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(&file_path, &[]),
                &current_version,
                same_length_shape_writing_first_four_bytes(),
            ),
            SyncStrength::Durable,
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 0);
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!staging_path.exists());
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
}

/// Record one in-place write of the first four bytes of the 10-byte
/// file at `file_path`, with `staging_bytes` as its staging file.
fn record_first_four_bytes_write(
    journal: &WriteJournal,
    file_path: &Path,
    staging_bytes: &[u8],
) -> String {
    let write_id = journal.create_write_id().expect("the id makes");
    std::fs::write(journal.resolve_staging_path(&write_id), staging_bytes)
        .expect("the staging writes");
    journal
        .record_write_step(
            &write_id,
            &writing_in_place_step(
                &path_names_of(file_path, &[]),
                "stale-base-version",
                same_length_shape_writing_first_four_bytes(),
            ),
            SyncStrength::Durable,
        )
        .expect("the record writes");
    write_id
}

#[test]
fn replay_restores_a_target_holding_part_of_the_written_bytes() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXcdefghij").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = record_first_four_bytes_write(&journal, &file_path, b"WXYZabcd");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!journal.resolve_staging_path(&write_id).exists());
}

#[test]
fn replay_keeps_a_target_another_program_changed_inside_a_written_range() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"QQcdefghij").expect("the edited file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = record_first_four_bytes_write(&journal, &file_path, b"WXYZabcd");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 0);
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"QQcdefghij"
    );
    assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
    assert!(!journal.resolve_staging_path(&write_id).exists());
}

#[test]
fn replay_keeps_a_target_whose_length_lies_outside_the_old_and_the_new_length() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghijKL").expect("the grown file writes");
    let journal = open_test_journal(state_directory.path());
    record_first_four_bytes_write(&journal, &file_path, b"WXYZabcd");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghijKL"
    );
}

#[test]
fn replay_keeps_a_target_on_another_volume_when_the_record_has_no_birth_time() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the half-written file writes");
    let path_names = path_names_of(&file_path, &[]);
    let journal = open_test_journal(state_directory.path());
    let write_id = journal.create_write_id().expect("the id makes");
    std::fs::write(journal.resolve_staging_path(&write_id), b"WXYZabcd")
        .expect("the staging writes");
    let in_place_shape = same_length_shape_writing_first_four_bytes();
    journal
        .record_write_step(
            &write_id,
            &JournaledWriteStep::WritingInPlace {
                target_path_names: path_names.clone(),
                target_identity: RecordedFileIdentity {
                    volume_number: "another-volume".to_string(),
                    file_number: stat_of(&path_names).file_number,
                    birth_time: None,
                },
                base_version: "stale-base-version".to_string(),
                old_file_length_bytes: in_place_shape.old_file_length_bytes,
                file_length_bytes: in_place_shape.file_length_bytes,
                written_ranges: in_place_shape.written_ranges,
                backed_up_ranges: in_place_shape.backed_up_ranges,
                mode_change: None,
            },
            SyncStrength::Durable,
        )
        .expect("the record writes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[test]
fn replay_defers_a_record_whose_staging_file_lacks_the_old_bytes() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = record_first_four_bytes_write(&journal, &file_path, b"WXYZ");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.deferred_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    assert!(resolve_record_path(journal.journal_folder(), &write_id).exists());
    assert!(journal.resolve_staging_path(&write_id).exists());
}

#[test]
fn replay_discards_a_record_whose_staging_file_is_missing() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    let write_id = record_first_four_bytes_write(&journal, &file_path, b"WXYZabcd");
    std::fs::remove_file(journal.resolve_staging_path(&write_id)).expect("the staging goes");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.discarded_record_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[test]
fn a_deferred_record_of_an_abandoned_journal_moves_into_the_replaying_journal_folder() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let subfolder = directory.path().join("sub");
    std::fs::create_dir(&subfolder).expect("the subfolder makes");
    let file_path = subfolder.join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the half-written file writes");
    let first_journal = WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("run-first"),
    )
    .expect("the first journal opens");
    let write_id = record_first_four_bytes_write(&first_journal, &file_path, b"WXYZabcd");
    let first_folder = first_journal.journal_folder().to_path_buf();
    drop(first_journal);
    let away_folder = directory.path().join("sub-away");
    std::fs::rename(&subfolder, &away_folder).expect("the subfolder moves away");
    let second_journal = WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("run-second"),
    )
    .expect("the second journal opens");
    let deferred_counts = second_journal.replay_write_journal();
    assert_eq!(deferred_counts.deferred_record_count, 1);
    let moved_record_path = resolve_record_path(second_journal.journal_folder(), &write_id);
    assert_eq!(
        second_journal
            .deferred_restore_holds()
            .into_iter()
            .map(|deferred_hold| deferred_hold.record_path)
            .collect::<Vec<PathBuf>>(),
        vec![moved_record_path.clone()]
    );
    assert!(moved_record_path.exists());
    assert!(second_journal.resolve_staging_path(&write_id).exists());
    assert!(!resolve_record_path(&first_folder, &write_id).exists());
    assert!(!first_folder.join(format!("{write_id}.staging")).exists());
    std::fs::rename(&away_folder, &subfolder).expect("the subfolder returns");
    assert_eq!(
        second_journal.replay_record_file(&moved_record_path),
        ReplayOutcome::Restored
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!moved_record_path.exists());
    assert!(!second_journal.resolve_staging_path(&write_id).exists());
}

#[test]
fn replay_recovers_an_interrupted_transfer_on_either_side_of_the_record_move() {
    for has_moved_record in [false, true] {
        let state_directory = TempDir::new().unwrap();
        let file_path = state_directory.path().join("notes.txt");
        std::fs::write(&file_path, b"WXYZefghij").unwrap();
        let source = open_test_journal(state_directory.path());
        let destination = WriteJournal::open_write_journal(
            state_directory.path(),
            &state_directory.path().join("second"),
        )
        .unwrap();
        let write_id = record_first_four_bytes_write(&source, &file_path, b"WXYZabcd");
        let source_staging = source.resolve_staging_path(&write_id);
        let destination_staging = destination.resolve_staging_path(&write_id);
        publish_staging_file(&source_staging, &destination_staging).unwrap();
        if has_moved_record {
            std::fs::rename(
                resolve_record_path(source.journal_folder(), &write_id),
                resolve_record_path(destination.journal_folder(), &write_id),
            )
            .unwrap();
        }
        drop(source);
        drop(destination);
        let restarted = open_test_journal(state_directory.path());
        assert_eq!(
            restarted.replay_write_journal(),
            WriteJournalReplayCounts {
                restored_write_count: 1,
                ..Default::default()
            }
        );
        assert_eq!(std::fs::read(&file_path).unwrap(), b"abcdefghij");
        assert!(!source_staging.exists());
        assert!(!destination_staging.exists());
        assert_eq!(
            restarted.replay_write_journal(),
            WriteJournalReplayCounts::default()
        );
    }
}

#[test]
fn a_transfer_conflict_keeps_both_journals_and_respects_the_source_lock() {
    let state_directory = TempDir::new().unwrap();
    let file_path = state_directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").unwrap();
    let source = open_test_journal(state_directory.path());
    let destination = WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("second"),
    )
    .unwrap();
    let write_id = record_first_four_bytes_write(&source, &file_path, b"WXYZabcd");
    let record_path = resolve_record_path(source.journal_folder(), &write_id);
    let destination_staging = destination.resolve_staging_path(&write_id);
    std::fs::write(&destination_staging, b"another save").unwrap();
    assert_eq!(
        destination
            .take_deferred_record(&record_path)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read(destination_staging).unwrap(), b"another save");
    assert_eq!(
        destination.replay_record_file(&record_path),
        ReplayOutcome::Deferred
    );
    assert_eq!(std::fs::read(&file_path).unwrap(), b"WXYZefghij");
    drop(source);
    assert_eq!(
        destination.replay_record_file(&record_path),
        ReplayOutcome::Restored
    );
    assert_eq!(std::fs::read(&file_path).unwrap(), b"abcdefghij");
}

#[test]
fn replaying_a_record_that_no_longer_stands_answers_discarded() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    let missing_record_path = resolve_record_path(journal.journal_folder(), "ffffffffffffffff");
    assert_eq!(
        journal.replay_record_file(&missing_record_path),
        ReplayOutcome::Discarded
    );
}

/// The bytes and the mode that a test file starts with, and what replay leaves.
#[cfg(unix)]
struct ModeChangeReplayCase {
    case_name: &'static str,
    /// Whether the record states that the old bytes are in the staging file.
    has_recorded_backup: bool,
    file_bytes: &'static [u8],
    file_mode: u32,
    /// `None` when the staging file does not stand.
    staging_bytes: Option<&'static [u8]>,
    expected_counts: WriteJournalReplayCounts,
    expected_bytes: &'static [u8],
    expected_mode: u32,
}

/// Each case replays a record of the write `WXYZ` over `abcdefghij` with the mode
/// change 0444 to 0644.
#[cfg(unix)]
#[test]
fn replay_of_a_mode_change_restores_the_mode_and_only_the_bytes_that_were_written() {
    use std::os::unix::fs::PermissionsExt;
    let restored = WriteJournalReplayCounts {
        restored_write_count: 1,
        ..Default::default()
    };
    let discarded = WriteJournalReplayCounts {
        discarded_record_count: 1,
        ..Default::default()
    };
    let cases = [
        ModeChangeReplayCase {
            case_name: "stopped before the mode came back",
            has_recorded_backup: false,
            file_bytes: b"abcdefghij",
            file_mode: 0o644,
            staging_bytes: Some(b"WXYZ"),
            expected_counts: restored,
            expected_bytes: b"abcdefghij",
            expected_mode: 0o444,
        },
        ModeChangeReplayCase {
            case_name: "stopped before the mode came back, no staging file",
            has_recorded_backup: false,
            file_bytes: b"abcdefghij",
            file_mode: 0o644,
            staging_bytes: None,
            expected_counts: restored,
            expected_bytes: b"abcdefghij",
            expected_mode: 0o444,
        },
        ModeChangeReplayCase {
            case_name: "stopped during the backup",
            has_recorded_backup: false,
            file_bytes: b"abcdefghij",
            file_mode: 0o444,
            staging_bytes: Some(b"WXYZab"),
            expected_counts: discarded,
            expected_bytes: b"abcdefghij",
            expected_mode: 0o444,
        },
        ModeChangeReplayCase {
            case_name: "the disk lost the bytes of the backup",
            has_recorded_backup: false,
            file_bytes: b"WXYZefghij",
            file_mode: 0o644,
            staging_bytes: Some(b"WXYZ\0\0\0\0"),
            expected_counts: restored,
            expected_bytes: b"WXYZefghij",
            expected_mode: 0o444,
        },
        ModeChangeReplayCase {
            case_name: "the disk lost the mode that came back before the write",
            has_recorded_backup: true,
            file_bytes: b"WXcdefghij",
            file_mode: 0o644,
            staging_bytes: Some(b"WXYZabcd"),
            expected_counts: restored,
            expected_bytes: b"abcdefghij",
            expected_mode: 0o444,
        },
        ModeChangeReplayCase {
            case_name: "stopped during the write",
            has_recorded_backup: true,
            file_bytes: b"WXcdefghij",
            file_mode: 0o444,
            staging_bytes: Some(b"WXYZabcd"),
            expected_counts: restored,
            expected_bytes: b"abcdefghij",
            expected_mode: 0o444,
        },
        ModeChangeReplayCase {
            case_name: "a person set another mode",
            has_recorded_backup: false,
            file_bytes: b"abcdefghij",
            file_mode: 0o640,
            staging_bytes: Some(b"WXYZ"),
            expected_counts: discarded,
            expected_bytes: b"abcdefghij",
            expected_mode: 0o640,
        },
        ModeChangeReplayCase {
            case_name: "another program wrote the file",
            has_recorded_backup: true,
            file_bytes: b"QQcdefghij",
            file_mode: 0o444,
            staging_bytes: Some(b"WXYZabcd"),
            expected_counts: discarded,
            expected_bytes: b"QQcdefghij",
            expected_mode: 0o444,
        },
    ];
    for case in cases {
        let state_directory = TempDir::new().expect("the state makes");
        let directory = TempDir::new().expect("the directory makes");
        let file_path = directory.path().join("notes.txt");
        std::fs::write(&file_path, case.file_bytes).expect("the file writes");
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(case.file_mode))
            .expect("the mode sets");
        let journal = open_test_journal(state_directory.path());
        let write_id = journal.create_write_id().expect("the id makes");
        if let Some(staging_bytes) = case.staging_bytes {
            std::fs::write(journal.resolve_staging_path(&write_id), staging_bytes)
                .expect("the staging writes");
        }
        let path_names = path_names_of(&file_path, &[]);
        let recorded_mode_change = RecordedModeChange {
            original_mode: 0o444,
            changed_mode: 0o644,
        };
        let write_step = if case.has_recorded_backup {
            with_mode_change(
                writing_in_place_step(
                    &path_names,
                    "stale-base-version",
                    same_length_shape_writing_first_four_bytes(),
                ),
                recorded_mode_change,
            )
        } else {
            JournaledWriteStep::OpeningByModeChange {
                target_identity: RecordedFileIdentity::from_entry_stat(&stat_of(&path_names)),
                target_path_names: path_names,
                mode_change: recorded_mode_change,
            }
        };
        journal
            .record_write_step(&write_id, &write_step, SyncStrength::Durable)
            .expect("the record writes");
        assert_eq!(
            journal.replay_write_journal(),
            case.expected_counts,
            "{}",
            case.case_name
        );
        let replayed_mode = std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .permissions()
            .mode();
        assert_eq!(
            replayed_mode & 0o7777,
            case.expected_mode,
            "{}",
            case.case_name
        );
        assert_eq!(
            std::fs::read(&file_path).expect("the file reads"),
            case.expected_bytes,
            "{}",
            case.case_name
        );
        assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
        assert!(!journal.resolve_staging_path(&write_id).exists());
    }
}

/// A commit that only adds bytes records its whole write before its staging file is
/// on disk.
#[cfg(unix)]
#[test]
fn replay_of_an_append_with_a_lost_staging_file_restores_the_mode_and_no_byte() {
    use std::os::unix::fs::PermissionsExt;
    for staging_bytes in [None, Some(b"KL".as_slice()), Some(b"\0\0\0\0")] {
        let state_directory = TempDir::new().expect("the state makes");
        let directory = TempDir::new().expect("the directory makes");
        let file_path = directory.path().join("notes.txt");
        std::fs::write(&file_path, b"abcdefghij").expect("the file writes");
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644))
            .expect("the mode sets");
        let journal = open_test_journal(state_directory.path());
        let write_id = journal.create_write_id().expect("the id makes");
        if let Some(staging_bytes) = staging_bytes {
            std::fs::write(journal.resolve_staging_path(&write_id), staging_bytes)
                .expect("the staging writes");
        }
        let write_step = with_mode_change(
            writing_in_place_step(
                &path_names_of(&file_path, &[]),
                "stale-base-version",
                InPlaceShape {
                    old_file_length_bytes: 10,
                    file_length_bytes: 14,
                    written_ranges: vec![range_at(10, 4)],
                    backed_up_ranges: Vec::new(),
                },
            ),
            RecordedModeChange {
                original_mode: 0o444,
                changed_mode: 0o644,
            },
        );
        journal
            .record_write_step(&write_id, &write_step, SyncStrength::Durable)
            .expect("the record writes");
        assert_eq!(
            journal.replay_write_journal().restored_write_count,
            1,
            "{staging_bytes:?}"
        );
        let replayed_mode = std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .permissions()
            .mode();
        assert_eq!(replayed_mode & 0o7777, 0o444, "{staging_bytes:?}");
        assert_eq!(
            std::fs::read(&file_path).expect("the file reads"),
            b"abcdefghij",
            "{staging_bytes:?}"
        );
        assert!(!resolve_record_path(journal.journal_folder(), &write_id).exists());
    }
}

#[test]
fn replay_restores_the_old_bytes_of_a_file_that_became_read_only() {
    let state_directory = TempDir::new().expect("the state makes");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    std::fs::write(&file_path, b"WXYZefghij").expect("the half-written file writes");
    let journal = open_test_journal(state_directory.path());
    record_first_four_bytes_write(&journal, &file_path, b"WXYZabcd");
    let mut permissions = std::fs::metadata(&file_path)
        .expect("the metadata reads")
        .permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file_path, permissions.clone()).expect("the permissions set");
    let counts = journal.replay_write_journal();
    assert_eq!(counts.restored_write_count, 1);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    let replayed_permissions = std::fs::metadata(&file_path)
        .expect("the metadata reads")
        .permissions();
    assert!(replayed_permissions.readonly());
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&file_path, permissions).expect("the permissions set");
}

#[cfg(unix)]
#[test]
fn a_commit_syncs_in_order_only_beside_the_journal_on_one_disk() {
    let state_directory = TempDir::new().expect("the state makes");
    let journal = open_test_journal(state_directory.path());
    let open_folder = |folder_path: &Path| File::open(folder_path).expect("the folder opens");

    assert_eq!(
        journal.find_commit_sync_strength(&open_folder(state_directory.path())),
        SyncStrength::Ordered
    );
    // The device folder is a file system of its own.
    assert_eq!(
        journal.find_commit_sync_strength(&open_folder(Path::new("/dev"))),
        SyncStrength::Durable
    );
}
