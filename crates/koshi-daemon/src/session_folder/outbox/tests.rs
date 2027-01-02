//! Tests for the outbox.

use koshi_ipc::file_service::EntryTimes;

use super::*;
use crate::session_folder::spool::{Spool, SpoolMeta};
use crate::session_folder::write_log::{LogSnapshot, SnapshotRange};

fn finished_write_at(folder_path: &Path, path_names: Vec<String>) -> FinishedWrite {
    static NEXT_NUMBER: AtomicU64 = AtomicU64::new(0);
    let data_file_path = folder_path.join(format!(
        "test-data-{}",
        NEXT_NUMBER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(&data_file_path, b"hi").expect("the source data writes");
    let data_file = std::fs::File::open(&data_file_path).expect("the source data opens");
    FinishedWrite {
        path_names,
        base_version: "version-1".to_string(),
        base_file_length_bytes: 10,
        base_unix_mode: Some(0o644),
        file_length_bytes: 12,
        snapshot: LogSnapshot {
            ranges: vec![SnapshotRange {
                start_offset_byte_count: 10,
                byte_count: 2,
                data_offset_in_log: Some(0),
            }],
            entry_times: EntryTimes::default(),
        },
        data_file,
    }
}

fn finished_write(folder_path: &Path) -> FinishedWrite {
    finished_write_at(
        folder_path,
        vec![
            "home".to_string(),
            "user".to_string(),
            "report.pdf".to_string(),
        ],
    )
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

    let outbox_claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::NeedsChoice)
        .expect("the entry claims");
    assert!(outbox
        .set_claimed_entry_state_if_revision(
            outbox_claim,
            summaries[0].revision,
            OutboxEntryState::ChangedOnDesk
        )
        .expect("the state changes"));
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
        .finish_save(
            entry_number,
            snapshot.revision,
            &SavedEdit {
                file_version: "version-2",
                file_length_bytes: 12,
                changed_unix_mode: None,
                is_mode_saved: true,
            },
        )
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
fn open_deletes_a_data_file_with_no_meta() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox_folder = temp_directory.path().join("outbox");
    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    assert_eq!(entry_number, 1);
    drop(outbox);
    let meta_file_path = outbox_folder.join("1.meta");
    let data_file_path = outbox_folder.join("1.data");
    std::fs::remove_file(&meta_file_path).expect("the meta file removes");
    let outbox = Outbox::open(&outbox_folder).expect("the outbox reopens");
    assert!(outbox.is_empty());
    assert_eq!(outbox.list_entries(), Vec::<OutboxEntrySummary>::new());
    assert!(!data_file_path.exists());
    assert_eq!(
        std::fs::read_dir(&outbox_folder)
            .expect("the outbox folder reads")
            .count(),
        0
    );
}

#[test]
fn open_deletes_an_unreadable_meta_with_no_data() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox_folder = temp_directory.path().join("outbox");
    std::fs::create_dir_all(&outbox_folder).expect("the outbox folder makes");
    let meta_file_path = outbox_folder.join("1.meta");
    let reason_text = "the spool data could not be read: a passing I/O error".to_string();
    let outbox_meta = OutboxMeta {
        entry_kind: OutboxEntryKind::Edit,
        new_unix_mode: None,
        moved_from: None,
        replaced_entry_number: None,
        desk_may_hold: None,
        desk_may_lack: false,
        path_names: vec!["notes.txt".to_string()],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 10,
        base_unix_mode: Some(0o644),
        file_length_bytes: 0,
        outbox_state: OutboxEntryState::Unreadable {
            reason_text: reason_text.clone(),
        },
    };
    write_meta_file(&meta_file_path, &outbox_meta).expect("the outbox meta writes");
    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens");
    assert!(outbox.is_empty());
    assert_eq!(outbox.list_entries(), Vec::<OutboxEntrySummary>::new());
    assert!(!meta_file_path.exists());
    assert_eq!(
        std::fs::read_dir(&outbox_folder)
            .expect("the outbox folder reads")
            .count(),
        0
    );
}

#[test]
fn adopt_writes_the_outbox_meta_before_it_moves_the_data() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let spool_folder = temp_directory.path().join("spool");
    let outbox_folder = temp_directory.path().join("outbox");
    std::fs::create_dir_all(&spool_folder).expect("the spool folder makes");
    let spool_meta_path = spool_folder.join("1.meta");
    let spool_data_path = spool_folder.join("1.data");
    std::fs::write(&spool_meta_path, b"not json").expect("the spool meta writes");
    let data_bytes = b"damaged spool log bytes".to_vec();
    std::fs::write(&spool_data_path, &data_bytes).expect("the spool data writes");
    let reason_text = "the spool meta could not be read: invalid json".to_string();
    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens");
    outbox
        .adopt_unreadable_spool_files(vec![UnreadableSpoolFile {
            meta_file_path: spool_meta_path.clone(),
            data_file_path: spool_data_path.clone(),
            spool_meta: None,
            reason_text: reason_text.clone(),
        }])
        .expect("the spool file adopts");
    assert_eq!(
        outbox.list_entries(),
        vec![OutboxEntrySummary {
            entry_kind: OutboxEntryKind::Edit,
            entry_number: 1,
            path_names: Vec::new(),
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    let outbox_meta_path = outbox_folder.join("1.meta");
    let outbox_data_path = outbox_folder.join("1.data");
    assert_eq!(
        read_outbox_meta_file(&outbox_meta_path).expect("the outbox meta reads"),
        OutboxMeta {
            entry_kind: OutboxEntryKind::Edit,
            new_unix_mode: None,
            moved_from: None,
            replaced_entry_number: None,
            desk_may_hold: None,
            desk_may_lack: false,
            path_names: Vec::new(),
            base_version: String::new(),
            base_file_length_bytes: 0,
            base_unix_mode: None,
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }
    );
    assert_eq!(
        std::fs::read(&outbox_data_path).expect("the outbox data reads"),
        data_bytes
    );
    assert!(!spool_meta_path.exists());
    assert!(!spool_data_path.exists());
    assert_eq!(
        std::fs::read_dir(&spool_folder)
            .expect("the spool folder reads")
            .count(),
        0
    );
    let mut outbox_file_names: Vec<String> = std::fs::read_dir(&outbox_folder)
        .expect("the outbox folder reads")
        .map(|folder_entry| {
            folder_entry
                .expect("the outbox entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    outbox_file_names.sort();
    assert_eq!(outbox_file_names, ["1.data", "1.meta"]);
}

#[test]
fn adopt_moves_an_unreadable_spool_file_into_an_unreadable_entry() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let spool_folder = temp_directory.path().join("spool");
    let outbox_folder = temp_directory.path().join("outbox");
    let path_names = vec![
        "home".to_string(),
        "user".to_string(),
        "report.pdf".to_string(),
    ];
    let (spool, unreadable_spool_files) = Spool::open(&spool_folder).expect("the spool opens");
    assert!(unreadable_spool_files.is_empty());
    spool
        .write(&path_names, "version-1", 10, Some(0o644), 0, b"hi")
        .expect("the spool write lands");
    spool
        .write(&path_names, "version-1", 10, Some(0o644), 2, b"!!")
        .expect("the second spool write lands");
    let spool_meta_path = spool_folder.join("1.meta");
    let spool_data_path = spool_folder.join("1.data");
    assert!(spool_meta_path.exists());
    assert!(spool_data_path.exists());
    drop(spool);
    let mut log_bytes = std::fs::read(&spool_data_path).expect("the spool log reads");
    log_bytes[0] = b'X';
    std::fs::write(&spool_data_path, log_bytes).expect("the damaged spool log writes");
    let (spool, unreadable_spool_files) = Spool::open(&spool_folder).expect("the spool opens");
    assert_eq!(unreadable_spool_files.len(), 1);
    let reason_text = unreadable_spool_files[0].reason_text.clone();
    assert_eq!(spool.describe(&path_names), None);
    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens");
    outbox
        .adopt_unreadable_spool_files(unreadable_spool_files)
        .expect("the spool file adopts");
    assert_eq!(
        outbox.list_entries(),
        vec![OutboxEntrySummary {
            entry_kind: OutboxEntryKind::Edit,
            entry_number: 1,
            path_names: path_names.clone(),
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    let outbox_meta_path = outbox_folder.join("1.meta");
    let outbox_data_path = outbox_folder.join("1.data");
    assert!(outbox_meta_path.exists());
    assert!(outbox_data_path.exists());
    assert!(!spool_meta_path.exists());
    assert!(!spool_data_path.exists());
    assert_eq!(
        read_outbox_meta_file(&outbox_meta_path).expect("the outbox meta reads"),
        OutboxMeta {
            entry_kind: OutboxEntryKind::Edit,
            new_unix_mode: None,
            moved_from: None,
            replaced_entry_number: None,
            desk_may_hold: None,
            desk_may_lack: false,
            path_names: path_names.clone(),
            base_version: "version-1".to_string(),
            base_file_length_bytes: 10,
            base_unix_mode: Some(0o644),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }
    );
    drop(outbox);
    let outbox = Outbox::open(&outbox_folder).expect("the outbox reopens");
    assert_eq!(
        outbox.list_entries(),
        vec![OutboxEntrySummary {
            entry_kind: OutboxEntryKind::Edit,
            entry_number: 1,
            path_names: path_names.clone(),
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    assert_eq!(outbox.entry_meta_for_path(&path_names), None);
    outbox
        .remove_entry(1)
        .expect("the unreadable entry discards");
    assert!(!outbox_meta_path.exists());
    assert!(!outbox_data_path.exists());
    assert!(outbox.is_empty());
    assert_eq!(outbox.list_entries(), Vec::<OutboxEntrySummary>::new());
}

#[test]
fn open_keeps_an_adopted_unreadable_entry_unreadable_when_its_log_opens() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let spool_folder = temp_directory.path().join("spool");
    let outbox_folder = temp_directory.path().join("outbox");
    let path_names = vec![
        "home".to_string(),
        "user".to_string(),
        "report.pdf".to_string(),
    ];
    let spool_meta = SpoolMeta {
        path_names: path_names.clone(),
        base_version: "version-1".to_string(),
        base_file_length_bytes: 10,
        base_unix_mode: Some(0o644),
    };
    let spool_meta_path = spool_folder.join("1.meta");
    let spool_data_path = spool_folder.join("1.data");
    std::fs::create_dir_all(&spool_folder).expect("the spool folder makes");
    write_meta_file(&spool_meta_path, &spool_meta).expect("the spool meta writes");
    let log = WriteLog::create(spool_data_path.clone()).expect("the spool log makes");
    drop(log);
    let reason_text = "the spool data could not be read: a passing I/O error".to_string();
    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens");
    outbox
        .adopt_unreadable_spool_files(vec![UnreadableSpoolFile {
            meta_file_path: spool_meta_path.clone(),
            data_file_path: spool_data_path.clone(),
            spool_meta: Some(spool_meta),
            reason_text: reason_text.clone(),
        }])
        .expect("the spool file adopts");
    assert_eq!(
        outbox.list_entries(),
        vec![OutboxEntrySummary {
            entry_kind: OutboxEntryKind::Edit,
            entry_number: 1,
            path_names: path_names.clone(),
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    drop(outbox);
    let outbox = Outbox::open(&outbox_folder).expect("the outbox reopens");
    assert_eq!(
        outbox.list_entries(),
        vec![OutboxEntrySummary {
            entry_kind: OutboxEntryKind::Edit,
            entry_number: 1,
            path_names: path_names.clone(),
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    assert_eq!(outbox.entry_meta_for_path(&path_names), None);
    assert!(!spool_meta_path.exists());
    assert!(!spool_data_path.exists());
    assert!(outbox_folder.join("1.meta").exists());
    assert!(outbox_folder.join("1.data").exists());
}

#[test]
fn an_entry_that_shows_its_new_state_can_be_claimed_at_once() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox =
        std::sync::Arc::new(Outbox::open(temp_directory.path()).expect("the outbox opens"));
    let (entry_number, revision) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let send_claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the send claims the entry");
    let answering_outbox = std::sync::Arc::clone(&outbox);
    let answer_thread = std::thread::spawn(move || {
        while answering_outbox.list_entries()[0].outbox_state != OutboxEntryState::ChangedOnDesk {
            std::hint::spin_loop();
        }
        answering_outbox
            .claim_entry(entry_number, &OutboxEntryState::ChangedOnDesk)
            .is_ok()
    });
    assert!(outbox
        .set_claimed_entry_state_if_revision(send_claim, revision, OutboxEntryState::ChangedOnDesk)
        .expect("the state changes"));
    assert!(answer_thread.join().expect("the answer thread ends"));
}

#[test]
fn a_wait_for_a_claim_end_ends_with_the_claim_a_wake_or_its_deadline() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox =
        std::sync::Arc::new(Outbox::open(temp_directory.path()).expect("the outbox opens"));
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let send_claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the claim stands");
    let first_count = outbox.read_claim_end_count();
    assert!(!outbox.wait_for_claim_end(first_count, Some(Instant::now())));
    let start_waiter = |seen_claim_end_count| {
        let waiting_outbox = std::sync::Arc::clone(&outbox);
        std::thread::spawn(move || waiting_outbox.wait_for_claim_end(seen_claim_end_count, None))
    };

    let claim_waiter = start_waiter(first_count);
    drop(send_claim);
    assert!(claim_waiter.join().expect("the waiter ends"));

    let close_waiter = start_waiter(outbox.read_claim_end_count());
    outbox.wake_claim_waiters();
    assert!(close_waiter.join().expect("the waiter ends"));
    assert!(outbox.wait_for_claim_end(first_count, None));
}

#[test]
fn remove_entry_refuses_while_a_send_is_claimed() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let send_claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the claim stands");
    match outbox.remove_entry(entry_number) {
        Err(OutboxError::Sending) => {}
        other => panic!("expected Sending, got {other:?}"),
    }
    assert!(temp_directory
        .path()
        .join(format!("{entry_number}.meta"))
        .exists());
    assert!(temp_directory
        .path()
        .join(format!("{entry_number}.data"))
        .exists());
    assert_eq!(outbox.list_entries().len(), 1);
    drop(send_claim);
}

#[test]
fn remove_entry_succeeds_after_the_send_claim_drops() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let send_claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the claim stands");
    drop(send_claim);
    outbox
        .remove_entry(entry_number)
        .expect("the entry discards");
    assert!(outbox.is_empty());
    assert_eq!(outbox.list_entries(), Vec::<OutboxEntrySummary>::new());
    assert!(!temp_directory
        .path()
        .join(format!("{entry_number}.meta"))
        .exists());
    assert!(!temp_directory
        .path()
        .join(format!("{entry_number}.data"))
        .exists());
}

#[test]
fn claim_entry_refuses_a_removed_entry() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    outbox
        .remove_entry(entry_number)
        .expect("the entry discards");
    match outbox.claim_entry(entry_number, &OutboxEntryState::WaitingToSend) {
        Err(OutboxError::NotFound) => {}
        _ => panic!("expected NotFound"),
    }
}

#[test]
fn claim_entry_refuses_another_state() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::NeedsChoice,
        )
        .expect("the entry lands");
    assert!(matches!(
        outbox.claim_entry(entry_number, &OutboxEntryState::WaitingToSend),
        Err(OutboxError::WrongState)
    ));
}

#[test]
fn send_answer_moves_a_no_space_refusal_back_to_waiting() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::Refused {
                refusal_reason: SaveRefusalReason::NoSpace,
            },
        )
        .expect("the entry lands");
    outbox
        .mark_entry_waiting_to_send(entry_number)
        .expect("the entry waits to send again");
    assert_eq!(
        outbox
            .snapshot(entry_number)
            .expect("the snapshot reads")
            .meta
            .outbox_state,
        OutboxEntryState::WaitingToSend
    );
    drop(outbox);
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox reopens");
    assert_eq!(
        outbox
            .snapshot(entry_number)
            .expect("the snapshot reads")
            .meta
            .outbox_state,
        OutboxEntryState::WaitingToSend
    );
}

#[test]
fn send_answer_refuses_a_too_large_refusal() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let too_large_state = OutboxEntryState::Refused {
        refusal_reason: SaveRefusalReason::TooLargeForOneRequest,
    };
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            too_large_state.clone(),
        )
        .expect("the entry lands");
    assert!(matches!(
        outbox.mark_entry_waiting_to_send(entry_number),
        Err(OutboxError::WrongState)
    ));
    assert_eq!(
        outbox
            .snapshot(entry_number)
            .expect("the snapshot reads")
            .meta
            .outbox_state,
        too_large_state
    );
}

#[test]
fn send_answer_refuses_changed_on_desk() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::ChangedOnDesk,
        )
        .expect("the entry lands");
    assert!(matches!(
        outbox.mark_entry_waiting_to_send(entry_number),
        Err(OutboxError::WrongState)
    ));
    assert_eq!(
        outbox
            .snapshot(entry_number)
            .expect("the snapshot reads")
            .meta
            .outbox_state,
        OutboxEntryState::ChangedOnDesk
    );
}

#[test]
fn save_refusal_reason_describes_every_variant() {
    let cases = vec![
        (SaveRefusalReason::NoWriteAccess, "no write permission"),
        (
            SaveRefusalReason::ReadOnlyFileSystem,
            "read-only file system",
        ),
        (SaveRefusalReason::NoSpace, "no space left on device"),
        (
            SaveRefusalReason::HeldOpenByAnotherProgram,
            "held open by another program",
        ),
        (
            SaveRefusalReason::RestorePending,
            "an earlier save is still being restored",
        ),
        (SaveRefusalReason::PermissionDenied, "permission denied"),
        (
            SaveRefusalReason::TooLargeForOneRequest,
            "the edit cannot fit in one file service request",
        ),
        (
            SaveRefusalReason::OtherRefusal,
            "the server refused the save",
        ),
    ];
    for (refusal_reason, expected_text) in &cases {
        assert_eq!(refusal_reason.describe(), *expected_text);
    }
    for (refusal_reason, _) in &cases {
        assert_eq!(
            refusal_reason.can_succeed_when_sent_again(),
            *refusal_reason != SaveRefusalReason::TooLargeForOneRequest
        );
    }
}

#[test]
fn an_entry_readable_again_after_a_newer_entry_took_its_path_lists_as_unreadable_and_opens() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox_folder = temp_directory.path().join("outbox");
    let path_names = finished_write(temp_directory.path()).path_names;
    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens");
    let (older_entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    drop(outbox);
    let data_file_path = outbox_folder.join(format!("{older_entry_number}.data"));
    let moved_data_file_path = temp_directory.path().join("moved.data");
    std::fs::rename(&data_file_path, &moved_data_file_path).expect("the data moves away");
    std::fs::create_dir(&data_file_path).expect("a folder takes the data name");

    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens without the data");
    let unreadable_entries = outbox.list_entries();
    assert_eq!(unreadable_entries.len(), 1);
    assert_eq!(unreadable_entries[0].entry_number, older_entry_number);
    assert_eq!(unreadable_entries[0].path_names, path_names);
    assert!(matches!(
        &unreadable_entries[0].outbox_state,
        OutboxEntryState::Unreadable { reason_text }
            if reason_text.starts_with("the outbox entry data could not be read: ")
    ));
    let (newer_entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the newer entry lands");
    assert_eq!(newer_entry_number, older_entry_number + 1);
    drop(outbox);
    std::fs::remove_dir(&data_file_path).expect("the folder goes");
    std::fs::rename(&moved_data_file_path, &data_file_path).expect("the data comes back");

    let outbox = Outbox::open(&outbox_folder).expect("the outbox opens with both entries");
    let listed_entries: Vec<(u64, Vec<String>, OutboxEntryState)> = outbox
        .list_entries()
        .into_iter()
        .map(|summary| {
            (
                summary.entry_number,
                summary.path_names,
                summary.outbox_state,
            )
        })
        .collect();
    assert_eq!(
        listed_entries,
        vec![
            (
                older_entry_number,
                path_names.clone(),
                OutboxEntryState::Unreadable {
                    reason_text: "a newer edit of this file waits in the outbox".to_string(),
                },
            ),
            (
                newer_entry_number,
                path_names.clone(),
                OutboxEntryState::WaitingToSend,
            ),
        ]
    );
    assert_eq!(
        outbox
            .find_entry_by_path(&path_names)
            .map(|outbox_entry| outbox_entry.entry_number),
        Some(newer_entry_number)
    );
    outbox
        .remove_entry(newer_entry_number)
        .expect("the newer entry is discarded");
    drop(outbox);

    let outbox = Outbox::open(&outbox_folder).expect("the outbox reopens");
    let listed_entries: Vec<(u64, OutboxEntryState)> = outbox
        .list_entries()
        .into_iter()
        .map(|summary| (summary.entry_number, summary.outbox_state))
        .collect();
    assert_eq!(
        listed_entries,
        vec![(older_entry_number, OutboxEntryState::WaitingToSend)]
    );
    assert_eq!(
        outbox
            .snapshot(older_entry_number)
            .expect("the older entry reads")
            .finished_write
            .range_bytes()
            .expect("its bytes read"),
        b"hi"
    );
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

#[test]
fn outbox_reserved_rename_replaces_destination_and_reopens() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let source_path = vec![
        "home".to_string(),
        "user".to_string(),
        "report.pdf".to_string(),
    ];
    let destination_path = vec![
        "home".to_string(),
        "user".to_string(),
        "notes.txt".to_string(),
    ];
    let (source_entry, _) = outbox
        .merge_finished_write(
            finished_write_at(temp_directory.path(), source_path.clone()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the source entry lands");
    let (destination_entry, _) = outbox
        .merge_finished_write(
            finished_write_at(temp_directory.path(), destination_path.clone()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the destination entry lands");
    let reservation = outbox
        .reserve_rename(&source_path, &destination_path)
        .expect("the rename reserves");
    assert!(matches!(
        outbox.claim_entry(source_entry, &OutboxEntryState::WaitingToSend),
        Err(OutboxError::Sending)
    ));
    assert!(matches!(
        outbox.remove_entry(source_entry),
        Err(OutboxError::Sending)
    ));
    let replaced_entry_numbers =
        reservation.destination_entry_numbers(&source_path, &destination_path);
    outbox
        .apply_reserved_rename(
            reservation,
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "version-1",
                new_version: "v9",
                new_unix_mode: 0o600,
            },
            &replaced_entry_numbers,
        )
        .expect("the rename applies");
    assert_eq!(
        outbox
            .snapshot(source_entry)
            .expect("the source entry remains")
            .meta
            .path_names,
        destination_path
    );
    assert!(matches!(
        outbox.snapshot(destination_entry),
        Err(OutboxError::NotFound)
    ));
    assert_eq!(outbox.list_entries().len(), 1);
    let retry_reservation = outbox
        .reserve_rename(&source_path, &destination_path)
        .expect("the retry reserves");
    outbox
        .apply_reserved_rename(
            retry_reservation,
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "version-1",
                new_version: "v9",
                new_unix_mode: 0o600,
            },
            &replaced_entry_numbers,
        )
        .expect("the retry applies");
    assert_eq!(outbox.list_entries().len(), 1);
    drop(outbox);

    let reopened = Outbox::open(temp_directory.path()).expect("the outbox reopens");
    assert_eq!(reopened.list_entries().len(), 1);
    assert!(reopened.entry_meta_for_path(&source_path).is_none());
    assert_eq!(
        reopened
            .entry_meta_for_path(&destination_path)
            .expect("the moved entry remains")
            .path_names,
        destination_path
    );
    assert!(reopened.snapshot(source_entry).is_ok());
}

#[test]
fn outbox_reserved_rename_keeps_child_base_versions() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let source_folder = vec!["home".to_string(), "user".to_string(), "d".to_string()];
    let destination_folder = vec!["home".to_string(), "user".to_string(), "e".to_string()];
    let mut child_path = source_folder.clone();
    child_path.push("note.txt".to_string());
    let mut moved_child_path = destination_folder.clone();
    moved_child_path.push("note.txt".to_string());
    let (source_entry, _) = outbox
        .merge_finished_write(
            finished_write_at(temp_directory.path(), source_folder.clone()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the source entry lands");
    let mut child_write = finished_write_at(temp_directory.path(), child_path.clone());
    child_write.base_version = "child-version".to_string();
    let (child_entry, _) = outbox
        .merge_finished_write(child_write, OutboxEntryState::WaitingToSend)
        .expect("the child entry lands");
    let reservation = outbox
        .reserve_rename(&source_folder, &destination_folder)
        .expect("the rename reserves");
    outbox
        .apply_reserved_rename(
            reservation,
            &source_folder,
            &destination_folder,
            &BaseReplacement {
                replaced_version: "version-1",
                new_version: "renamed-version",
                new_unix_mode: 0o600,
            },
            &[],
        )
        .expect("the rename applies");
    assert_eq!(
        outbox
            .snapshot(source_entry)
            .expect("the renamed folder entry remains")
            .meta
            .base_version,
        "renamed-version"
    );
    assert_eq!(
        outbox
            .snapshot(child_entry)
            .expect("the child entry remains")
            .meta
            .base_version,
        "child-version"
    );
    assert_eq!(
        outbox
            .entry_meta_for_path(&moved_child_path)
            .expect("the child path remains")
            .base_version,
        "child-version"
    );
}

#[test]
fn outbox_reservation_refuses_while_an_entry_claim_sends() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let path = vec![
        "home".to_string(),
        "user".to_string(),
        "report.pdf".to_string(),
    ];
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write(temp_directory.path()),
            OutboxEntryState::WaitingToSend,
        )
        .expect("the entry lands");
    let claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the entry claims");
    assert!(matches!(
        outbox.reserve_remove_subtree(&path),
        Err(OutboxError::Sending)
    ));
    assert!(matches!(
        outbox.claim_entry(entry_number, &OutboxEntryState::WaitingToSend),
        Err(OutboxError::Sending)
    ));
    drop(claim);
    let reservation = outbox
        .reserve_remove_subtree(&path)
        .expect("the removal reserves after the claim drops");
    outbox
        .apply_reserved_removal(reservation)
        .expect("the removal applies");
    assert!(outbox.is_empty());
}

#[test]
fn a_failed_send_wakes_the_waiters_and_stands_until_a_rename_asks_again() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox =
        std::sync::Arc::new(Outbox::open(temp_directory.path()).expect("the outbox opens"));
    let finished_write = finished_write(temp_directory.path());
    let path_names = finished_write.path_names.clone();
    let (entry_number, _) = outbox
        .merge_finished_write(finished_write, OutboxEntryState::WaitingToSend)
        .expect("the entry lands");
    let other_path = vec!["another file".to_string()];
    assert!(!outbox.has_failed_send_under(&path_names));
    assert!(!outbox.clear_failed_sends_under(&path_names));

    for note_failure in [
        (|outbox, entry_number| Outbox::note_failed_send(outbox, entry_number)) as fn(&Outbox, u64),
        |outbox, _| outbox.note_every_send_failed(),
    ] {
        let seen_claim_end_count = outbox.read_claim_end_count();
        let waiting_outbox = std::sync::Arc::clone(&outbox);
        let waiter = std::thread::spawn(move || {
            waiting_outbox.wait_for_claim_end(seen_claim_end_count, None)
        });
        note_failure(&outbox, entry_number);
        assert!(waiter.join().expect("the waiter ends"));
        assert!(outbox.has_failed_send_under(&path_names));
        assert!(outbox.has_failed_send_under(&[]));
        assert!(!outbox.has_failed_send_under(&other_path));
        assert!(!outbox.clear_failed_sends_under(&other_path));
        assert!(outbox.clear_failed_sends_under(&path_names));
        assert!(!outbox.has_failed_send_under(&path_names));
    }

    let state_claim = outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the claim stands");
    let revision = outbox
        .snapshot(entry_number)
        .expect("the entry reads")
        .revision;
    assert!(outbox
        .set_claimed_entry_state_if_revision(state_claim, revision, OutboxEntryState::ChangedOnDesk)
        .expect("the state is set"));
    outbox.note_every_send_failed();
    assert!(!outbox.has_failed_send_under(&path_names));
}

#[test]
fn outbox_reserved_rename_keeps_the_base_of_an_edit_that_started_from_another_version() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let source_path = vec!["report.pdf".to_string()];
    let destination_path = vec!["notes.txt".to_string()];
    outbox
        .merge_finished_write(
            finished_write_at(temp_directory.path(), source_path.clone()),
            OutboxEntryState::ChangedOnDesk,
        )
        .expect("the entry lands");
    let reservation = outbox
        .reserve_rename(&source_path, &destination_path)
        .expect("the rename reserves");
    outbox
        .apply_reserved_rename(
            reservation,
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "version-2",
                new_version: "version-3",
                new_unix_mode: 0o600,
            },
            &[],
        )
        .expect("the rename applies");
    assert_eq!(
        outbox
            .entry_meta_for_path(&destination_path)
            .expect("the moved entry remains")
            .base_version,
        "version-1"
    );
}

#[test]
fn every_save_and_every_open_give_an_entry_a_revision_it_did_not_have() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let save_test_edit = |outbox: &Outbox| {
        outbox
            .merge_finished_write(
                finished_write(temp_directory.path()),
                OutboxEntryState::NeedsChoice,
            )
            .expect("the entry lands")
    };
    let (entry_number, first_revision) = save_test_edit(&outbox);
    let (saved_entry_number, second_revision) = save_test_edit(&outbox);
    assert_eq!(saved_entry_number, entry_number);
    assert_eq!(second_revision, first_revision + 1);
    assert_eq!(outbox.list_entries()[0].revision, second_revision);
    assert!(!outbox.is_entry_at_revision(entry_number, first_revision));
    assert!(outbox.is_entry_at_revision(entry_number, second_revision));
    drop(outbox);

    let outbox = Outbox::open(temp_directory.path()).expect("the outbox reopens");
    let reopened_revision = outbox.list_entries()[0].revision;
    assert!(![first_revision, second_revision].contains(&reopened_revision));
}

#[test]
fn the_listener_takes_the_one_entry_that_changed_and_the_number_of_one_that_left() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let (change_sender, change_receiver) = std::sync::mpsc::channel();
    outbox.set_change_listener(Box::new(move |outbox_change| {
        let _ = change_sender.send(outbox_change);
    }));
    for file_name in ["first.txt", "second.txt"] {
        outbox
            .merge_finished_write(
                finished_write_at(temp_directory.path(), vec![file_name.to_string()]),
                OutboxEntryState::NeedsChoice,
            )
            .expect("the entry lands");
    }
    let outbox_entries = outbox.list_entries();
    outbox
        .remove_entry(outbox_entries[0].entry_number)
        .expect("the entry goes");

    assert_eq!(
        change_receiver.try_iter().collect::<Vec<_>>(),
        vec![
            OutboxChange::EntriesChanged {
                outbox_entries: vec![outbox_entries[0].clone()],
            },
            OutboxChange::EntriesChanged {
                outbox_entries: vec![outbox_entries[1].clone()],
            },
            OutboxChange::EntryRemoved {
                entry_number: outbox_entries[0].entry_number,
            },
        ]
    );
}

#[test]
fn a_rename_that_stops_halfway_reports_each_entry_that_moved() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let source_folder = vec!["drafts".to_string()];
    let destination_folder = vec!["papers".to_string()];
    let mut entry_numbers = Vec::new();
    for file_name in ["first.txt", "second.txt"] {
        let path_names = vec!["drafts".to_string(), file_name.to_string()];
        let (entry_number, _) = outbox
            .merge_finished_write(
                finished_write_at(temp_directory.path(), path_names),
                OutboxEntryState::NeedsChoice,
            )
            .expect("the entry lands");
        entry_numbers.push(entry_number);
    }
    let blocked_meta_path = temp_directory
        .path()
        .join(format!("{}.meta", entry_numbers[1]));
    std::fs::remove_file(&blocked_meta_path).expect("the meta file goes");
    std::fs::create_dir(&blocked_meta_path).expect("a folder takes its place");
    let (change_sender, change_receiver) = std::sync::mpsc::channel();
    outbox.set_change_listener(Box::new(move |outbox_change| {
        let _ = change_sender.send(outbox_change);
    }));
    let reservation = outbox
        .reserve_rename(&source_folder, &destination_folder)
        .expect("the rename reserves");

    let rename_result = outbox.apply_reserved_rename(
        reservation,
        &source_folder,
        &destination_folder,
        &BaseReplacement {
            replaced_version: "version-1",
            new_version: "version-2",
            new_unix_mode: 0o600,
        },
        &[],
    );

    assert!(matches!(rename_result, Err(OutboxError::Io(_))));
    let outbox_entries = outbox.list_entries();
    assert_eq!(outbox_entries[0].path_names, ["papers", "first.txt"]);
    assert_eq!(outbox_entries[1].path_names, ["drafts", "second.txt"]);
    assert_eq!(
        change_receiver.try_iter().collect::<Vec<_>>(),
        vec![OutboxChange::EntriesChanged {
            outbox_entries: vec![outbox_entries[0].clone()],
        }]
    );
}

#[test]
fn each_change_of_a_base_and_each_removal_raises_the_base_change_count() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let outbox = Outbox::open(temp_directory.path()).expect("the outbox opens");
    let path_names = vec!["notes.txt".to_string()];
    let new_path_names = vec!["papers.txt".to_string()];
    let (entry_number, _) = outbox
        .merge_finished_write(
            finished_write_at(temp_directory.path(), path_names.clone()),
            OutboxEntryState::NeedsChoice,
        )
        .expect("the entry lands");
    let count_after_save = outbox.read_base_change_count();

    outbox
        .replace_base_version(
            &path_names,
            &BaseReplacement {
                replaced_version: "version-1",
                new_version: "version-2",
                new_unix_mode: 0o600,
            },
        )
        .expect("the base changes");
    let count_after_replacement = outbox.read_base_change_count();
    let reservation = outbox
        .reserve_rename(&path_names, &new_path_names)
        .expect("the rename reserves");
    outbox
        .apply_reserved_rename(
            reservation,
            &path_names,
            &new_path_names,
            &BaseReplacement {
                replaced_version: "version-2",
                new_version: "version-3",
                new_unix_mode: 0o600,
            },
            &[],
        )
        .expect("the entry moves");
    let count_after_rename = outbox.read_base_change_count();
    outbox.remove_entry(entry_number).expect("the entry goes");

    assert_eq!(count_after_replacement, count_after_save + 1);
    assert_eq!(count_after_rename, count_after_replacement + 1);
    assert_eq!(outbox.read_base_change_count(), count_after_rename + 1);
}

fn name_file(file_name: &str) -> Vec<String> {
    vec!["home".to_string(), file_name.to_string()]
}

fn make_file_attributes(file_version: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 10,
        file_version: file_version.to_string(),
        entry_identity_key: String::new(),
        unix_mode: 0o600,
        modified_time_unix_ns: 42,
    }
}

/// The first 10 bytes, which the edit of [`finished_write_at`] does not cover.
fn uncovered_write_at(folder_path: &Path, path_names: Vec<String>) -> FinishedWrite {
    let mut uncovered_write = finished_write_at(folder_path, path_names);
    uncovered_write.snapshot.ranges = vec![SnapshotRange {
        start_offset_byte_count: 0,
        byte_count: 10,
        data_offset_in_log: None,
    }];
    uncovered_write
}

/// Rename the file `draft.md` of `draft_length_bytes` over the file `notes.md`, of
/// which desk has version `notes-1` with 40 bytes.
fn rename_draft_over_notes(outbox: &Outbox, source_folder: &Path, draft_length_bytes: u64) {
    let mut uncovered_write = uncovered_write_at(source_folder, name_file("draft.md"));
    uncovered_write.file_length_bytes = draft_length_bytes;
    outbox
        .rename_file(
            &name_file("draft.md"),
            &name_file("notes.md"),
            &make_file_attributes("version-1"),
            Some(&ReplacedFile {
                file_version: "notes-1",
                file_length_bytes: 40,
                unix_mode: Some(0o640),
                uncovered_write: &uncovered_write,
            }),
            7,
            false,
        )
        .expect("the rename is stored");
}

fn list_kinds(outbox: &Outbox) -> Vec<(Vec<String>, bool)> {
    let mut kinds: Vec<_> = outbox
        .list_entries()
        .into_iter()
        .map(|outbox_entry| {
            (
                outbox_entry.path_names,
                matches!(outbox_entry.entry_kind, OutboxEntryKind::Deletion { .. }),
            )
        })
        .collect();
    kinds.sort();
    kinds
}

#[test]
fn a_rename_over_a_longer_file_gives_that_file_exactly_the_renamed_bytes() {
    for (is_edited, renamed_bytes) in [
        (true, &b"\0\0\0\0\0\0\0\0\0\0hi"[..]),
        (false, &b"\0\0\0\0\0\0\0\0\0\0"[..]),
    ] {
        let source_folder = tempfile::tempdir().expect("the source folder makes");
        let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
        let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
        if is_edited {
            outbox
                .merge_finished_write(
                    finished_write_at(source_folder.path(), name_file("draft.md")),
                    OutboxEntryState::WaitingToSend,
                )
                .expect("the entry lands");
        } else {
            outbox
                .set_file_attributes(
                    &name_file("draft.md"),
                    &make_file_attributes("version-1"),
                    Some(0o644),
                    EntryTimes::default(),
                )
                .expect("the entry lands");
        }

        rename_draft_over_notes(&outbox, source_folder.path(), renamed_bytes.len() as u64);

        let (entry_number, outbox_meta) = outbox
            .find_entry_meta(&name_file("notes.md"))
            .expect("the renamed file waits");
        assert_eq!(outbox_meta.base_version, "notes-1");
        assert_eq!(outbox_meta.new_unix_mode, Some(0o644));
        let snapshot = outbox.snapshot(entry_number).expect("the entry reads");
        assert_eq!(
            snapshot.finished_write.file_length_bytes,
            renamed_bytes.len() as u64
        );
        assert_eq!(
            snapshot
                .finished_write
                .range_bytes()
                .expect("the bytes read"),
            renamed_bytes
        );
    }
}

/// The bytes of the files `<entry_number>.meta` and `<entry_number>.data`.
fn read_entry_files(folder_path: &Path, entry_number: u64) -> [(PathBuf, Vec<u8>); 2] {
    ["meta", "data"].map(|file_extension| {
        let file_path = folder_path.join(format!("{entry_number}.{file_extension}"));
        let file_bytes = std::fs::read(&file_path).expect("the entry file reads");
        (file_path, file_bytes)
    })
}

fn write_entry_files(entry_files: [(PathBuf, Vec<u8>); 2]) {
    for (file_path, file_bytes) in entry_files {
        std::fs::write(file_path, file_bytes).expect("the entry file writes");
    }
}

/// An outbox with an edit of `draft.md` and an edit of `notes.md`, and their
/// entry numbers.
fn open_with_two_edits(outbox_folder: &Path, source_folder: &Path) -> (Outbox, [u64; 2]) {
    let outbox = Outbox::open(outbox_folder).expect("the outbox opens");
    let entry_numbers = ["draft.md", "notes.md"].map(|file_name| {
        let (entry_number, _) = outbox
            .merge_finished_write(
                finished_write_at(source_folder, name_file(file_name)),
                OutboxEntryState::WaitingToSend,
            )
            .expect("the entry lands");
        entry_number
    });
    (outbox, entry_numbers)
}

#[test]
fn an_open_after_a_rename_that_stopped_halfway_finds_the_old_names_or_the_new_ones() {
    let source_folder = tempfile::tempdir().expect("the source folder makes");
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let (outbox, [draft_number, notes_number]) =
        open_with_two_edits(outbox_folder.path(), source_folder.path());
    let kinds_before_rename = [
        (name_file("draft.md"), false),
        (name_file("notes.md"), false),
    ];
    let kinds_after_rename = [
        (name_file("draft.md"), true),
        (name_file("notes.md"), false),
    ];
    assert_eq!(list_kinds(&outbox), kinds_before_rename);
    let old_draft_files = read_entry_files(outbox_folder.path(), draft_number);
    let old_notes_files = read_entry_files(outbox_folder.path(), notes_number);
    rename_draft_over_notes(&outbox, source_folder.path(), 12);
    assert_eq!(list_kinds(&outbox), kinds_after_rename);
    drop(outbox);

    write_entry_files(old_notes_files.clone());
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens again");
    assert_eq!(list_kinds(&outbox), kinds_after_rename);
    let (entry_number, renamed_meta) = outbox
        .find_entry_meta(&name_file("notes.md"))
        .expect("the renamed file waits");
    assert_eq!(entry_number, draft_number);
    assert_eq!(renamed_meta.replaced_entry_number, None);
    drop(outbox);

    write_entry_files(old_notes_files);
    write_entry_files(old_draft_files);
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens again");
    assert_eq!(list_kinds(&outbox), kinds_before_rename);
    drop(outbox);
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens again");
    assert_eq!(list_kinds(&outbox), kinds_before_rename);
}

#[test]
fn a_rename_that_cannot_be_stored_changes_no_name() {
    let source_folder = tempfile::tempdir().expect("the source folder makes");
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let (outbox, [draft_number, _]) =
        open_with_two_edits(outbox_folder.path(), source_folder.path());
    let kinds_before_rename = list_kinds(&outbox);
    let files_before_rename = list_folder_names(outbox_folder.path());
    let mut uncovered_write = uncovered_write_at(source_folder.path(), name_file("draft.md"));
    uncovered_write.snapshot.ranges = vec![SnapshotRange {
        start_offset_byte_count: 0,
        byte_count: 10,
        data_offset_in_log: Some(0),
    }];

    let rename_result = outbox.rename_file(
        &name_file("draft.md"),
        &name_file("notes.md"),
        &make_file_attributes("version-1"),
        Some(&ReplacedFile {
            file_version: "notes-1",
            file_length_bytes: 40,
            unix_mode: Some(0o640),
            uncovered_write: &uncovered_write,
        }),
        7,
        false,
    );

    assert!(
        matches!(
            &rename_result,
            Err(OutboxError::Io(copy_error)) if copy_error.kind() == io::ErrorKind::UnexpectedEof
        ),
        "{rename_result:?}"
    );
    assert_eq!(list_kinds(&outbox), kinds_before_rename);
    assert_eq!(list_folder_names(outbox_folder.path()), files_before_rename);
    let snapshot = outbox.snapshot(draft_number).expect("the edit reads");
    assert_eq!(
        snapshot
            .finished_write
            .range_bytes()
            .expect("the bytes read"),
        b"hi"
    );
}

/// The names in `folder_path`, sorted.
fn list_folder_names(folder_path: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(folder_path)
        .expect("the folder lists")
        .map(|folder_entry| folder_entry.expect("the entry lists").file_name())
        .collect();
    names.sort();
    names
}

/// Move `draft.md`, whose desk file has 10 bytes, to `other/moved.md`, where
/// desk refused the rename, and give the copy its whole file on desk at
/// `moved-1`. Returns the entry number of the copy.
fn copy_draft_to_other_folder(outbox: &Outbox, source_folder: &Path) -> u64 {
    let moved_path_names = vec!["other".to_string(), "moved.md".to_string()];
    outbox
        .set_file_attributes(
            &name_file("draft.md"),
            &make_file_attributes("version-1"),
            None,
            EntryTimes::default(),
        )
        .expect("the entry lands");
    outbox
        .rename_file(
            &name_file("draft.md"),
            &moved_path_names,
            &make_file_attributes("version-1"),
            None,
            7,
            false,
        )
        .expect("the rename is stored");
    let (copy_number, _) = outbox
        .find_entry_meta(&moved_path_names)
        .expect("the moved file waits");
    outbox
        .mark_moved_file_copied(copy_number)
        .expect("the copy is marked");
    outbox
        .move_whole_edit_to_base(
            copy_number,
            &uncovered_write_at(source_folder, moved_path_names.clone()),
            &moved_path_names,
            &make_file_attributes("moved-1"),
        )
        .expect("the copy gets its file");
    copy_number
}

#[test]
fn a_copied_file_keeps_the_deletion_of_its_old_path_waiting_until_desk_saved_it() {
    let source_folder = tempfile::tempdir().expect("the source folder makes");
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    let copy_number = copy_draft_to_other_folder(&outbox, source_folder.path());

    let copy_snapshot = outbox.snapshot(copy_number).expect("the copy reads");
    assert_eq!(copy_snapshot.meta.entry_kind, OutboxEntryKind::Edit);
    assert_eq!(copy_snapshot.meta.base_version, "moved-1");
    assert_eq!(
        copy_snapshot
            .meta
            .moved_from
            .map(|moved_file| (moved_file.path_names, moved_file.desk_move)),
        Some((name_file("draft.md"), DeskMove::Copy))
    );
    assert!(outbox.is_moved_away(&name_file("draft.md")));

    let is_copy_done = outbox
        .finish_save(
            copy_number,
            copy_snapshot.revision,
            &SavedEdit {
                file_version: "moved-2",
                file_length_bytes: 12,
                changed_unix_mode: None,
                is_mode_saved: true,
            },
        )
        .expect("the save finishes");

    assert!(is_copy_done);
    assert!(!outbox.is_moved_away(&name_file("draft.md")));
    assert_eq!(list_kinds(&outbox), [(name_file("draft.md"), true)]);
}

#[test]
fn an_ended_copy_gives_the_old_path_back_and_keeps_no_deletion() {
    let source_folder = tempfile::tempdir().expect("the source folder makes");
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    let copy_number = copy_draft_to_other_folder(&outbox, source_folder.path());

    let restored_path_names = outbox.remove_entry(copy_number).expect("the copy ends");

    assert_eq!(restored_path_names, Some(name_file("draft.md")));
    assert!(outbox.is_empty());
}

#[test]
fn an_empty_copied_file_on_desk_keeps_the_deletion_of_its_old_path_waiting() {
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    let moved_path_names = vec!["other".to_string(), "moved.md".to_string()];
    outbox
        .set_file_attributes(
            &name_file("draft.md"),
            &make_file_attributes("version-1"),
            None,
            EntryTimes::default(),
        )
        .expect("the entry lands");
    outbox
        .rename_file(
            &name_file("draft.md"),
            &moved_path_names,
            &make_file_attributes("version-1"),
            None,
            7,
            false,
        )
        .expect("the rename is stored");
    let (copy_number, _) = outbox
        .find_entry_meta(&moved_path_names)
        .expect("the moved file waits");
    outbox
        .mark_moved_file_copied(copy_number)
        .expect("the copy is marked");

    outbox
        .mark_file_on_desk(copy_number, "moved-1", 0, 0o600)
        .expect("the copy is on desk");

    let copy_meta = outbox.snapshot(copy_number).expect("the copy reads").meta;
    assert_eq!(copy_meta.entry_kind, OutboxEntryKind::Edit);
    assert_eq!(
        copy_meta.moved_from.map(|moved_file| moved_file.desk_move),
        Some(DeskMove::Copy)
    );
    assert!(outbox.is_moved_away(&name_file("draft.md")));
    assert_eq!(
        list_kinds(&outbox),
        [(name_file("draft.md"), true), (moved_path_names, false)]
    );
}

#[test]
fn a_renamed_file_on_desk_removes_the_deletion_of_its_old_path() {
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    let moved_path_names = vec!["other".to_string(), "moved.md".to_string()];
    outbox
        .set_file_attributes(
            &name_file("draft.md"),
            &make_file_attributes("version-1"),
            None,
            EntryTimes::default(),
        )
        .expect("the entry lands");
    outbox
        .rename_file(
            &name_file("draft.md"),
            &moved_path_names,
            &make_file_attributes("version-1"),
            None,
            7,
            false,
        )
        .expect("the rename is stored");
    let (moved_number, _) = outbox
        .find_entry_meta(&moved_path_names)
        .expect("the moved file waits");

    outbox
        .mark_file_on_desk(moved_number, "version-1", 10, 0o600)
        .expect("the moved file is on desk");

    assert_eq!(
        outbox
            .snapshot(moved_number)
            .expect("it reads")
            .meta
            .moved_from,
        None
    );
    assert_eq!(list_kinds(&outbox), [(moved_path_names, false)]);
}

#[test]
fn a_second_move_of_a_copied_file_keeps_the_deletion_of_the_first_path_waiting() {
    let source_folder = tempfile::tempdir().expect("the source folder makes");
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    let copy_number = copy_draft_to_other_folder(&outbox, source_folder.path());
    let moved_path_names = vec!["other".to_string(), "moved.md".to_string()];
    let again_path_names = vec!["other".to_string(), "again.md".to_string()];

    outbox
        .rename_file(
            &moved_path_names,
            &again_path_names,
            &make_file_attributes("moved-1"),
            None,
            8,
            false,
        )
        .expect("the second rename is stored");

    let again_meta = outbox.snapshot(copy_number).expect("the copy reads").meta;
    assert_eq!(again_meta.path_names, again_path_names);
    assert_eq!(
        again_meta
            .moved_from
            .map(|moved_file| (moved_file.path_names, moved_file.desk_move)),
        Some((name_file("draft.md"), DeskMove::Copy))
    );
    assert!(outbox.is_moved_away(&name_file("draft.md")));
    assert!(!outbox.is_moved_away(&moved_path_names));
    assert_eq!(
        list_kinds(&outbox),
        [
            (name_file("draft.md"), true),
            (again_path_names, false),
            (moved_path_names, true)
        ]
    );
}

#[test]
fn a_deletion_of_a_moved_file_waits_to_be_sent_only_while_the_moved_file_does() {
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    outbox
        .set_file_attributes(
            &name_file("draft.md"),
            &make_file_attributes("version-1"),
            None,
            EntryTimes::default(),
        )
        .expect("the entry lands");
    outbox
        .rename_file(
            &name_file("draft.md"),
            &["other".to_string(), "moved.md".to_string()],
            &make_file_attributes("version-1"),
            None,
            7,
            false,
        )
        .expect("the rename is stored");
    assert!(outbox.has_entry_to_send_under(&["home".to_string()]));
    assert!(outbox.has_entry_to_send_under(&["other".to_string()]));

    let (moved_number, _) = outbox
        .find_entry_meta(&["other".to_string(), "moved.md".to_string()])
        .expect("the moved file waits");
    let moved_revision = outbox.snapshot(moved_number).expect("it reads").revision;
    let outbox_claim = outbox
        .claim_entry(moved_number, &OutboxEntryState::WaitingToSend)
        .expect("the entry claims");
    outbox
        .set_claimed_entry_state_if_revision(
            outbox_claim,
            moved_revision,
            OutboxEntryState::ChangedOnDesk,
        )
        .expect("the state changes");

    assert!(!outbox.has_entry_to_send_under(&["home".to_string()]));
    assert!(!outbox.has_entry_to_send_under(&["other".to_string()]));
}

#[test]
fn a_mode_change_of_a_file_with_no_edit_keeps_its_length() {
    let outbox_folder = tempfile::tempdir().expect("the outbox folder makes");
    let outbox = Outbox::open(outbox_folder.path()).expect("the outbox opens");
    outbox
        .set_file_attributes(
            &name_file("notes.md"),
            &make_file_attributes("version-1"),
            Some(0o755),
            EntryTimes::default(),
        )
        .expect("the entry lands");

    let (entry_number, outbox_meta) = outbox
        .find_entry_meta(&name_file("notes.md"))
        .expect("the entry stands");
    assert_eq!(outbox_meta.find_changed_mode(), Some(0o755));
    let finished_write = outbox
        .snapshot(entry_number)
        .expect("the entry reads")
        .finished_write;
    assert_eq!(finished_write.file_length_bytes, 10);
    assert!(!finished_write.has_new_content());
}
