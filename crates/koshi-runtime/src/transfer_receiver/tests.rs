//! Tests for the names a received entry takes, the modification time a
//! received file gets, and the check of a resumed file's held bytes.

use koshi_ipc::transfer::{
    build_transfer_chunk_frame_head, validate_transfer_entries, TransferEntryKind,
};
use koshi_test_support::fixtures::connect_test_socket_pair;
use proptest::prelude::*;

use super::*;

/// A file entry at `relative_path` of `byte_count` bytes, with no
/// modification time.
fn build_file_entry(relative_path: &str, byte_count: u64) -> TransferEntry {
    TransferEntry {
        relative_path: relative_path.to_string(),
        entry_kind: TransferEntryKind::File,
        byte_count,
        is_owner_executable: false,
        modified_unix_ms: None,
    }
}

/// A folder entry at `relative_path`.
fn build_folder_entry(relative_path: &str) -> TransferEntry {
    TransferEntry {
        relative_path: relative_path.to_string(),
        entry_kind: TransferEntryKind::Folder,
        byte_count: 0,
        is_owner_executable: false,
        modified_unix_ms: None,
    }
}

#[test]
fn compute_received_relative_paths_numbers_a_name_another_entry_took_in_any_case() {
    let transfer_entries = vec![
        build_file_entry("a.png", 0),
        build_file_entry("A.PNG", 0),
        build_folder_entry("d"),
        build_folder_entry("D"),
        build_file_entry("D/f.txt", 0),
    ];

    assert_eq!(
        compute_received_relative_paths(&transfer_entries, OsFamily::Posix),
        vec!["a.png", "A (2).PNG", "d", "D (2)", "D (2)/f.txt"]
    );
}

#[test]
fn compute_received_relative_paths_replaces_the_characters_windows_refuses() {
    let transfer_entries = vec![
        build_folder_entry("Docs"),
        build_file_entry("Docs/x?.txt", 0),
    ];

    assert_eq!(
        compute_received_relative_paths(&transfer_entries, OsFamily::Windows),
        vec!["Docs", "Docs/x_.txt"]
    );
    assert_eq!(
        compute_received_relative_paths(&transfer_entries, OsFamily::Posix),
        vec!["Docs", "Docs/x?.txt"]
    );
}

#[test]
fn compute_modified_time_counts_back_from_the_epoch_for_a_negative_count() {
    assert_eq!(
        compute_modified_time(1_500),
        Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1_500))
    );
    assert_eq!(
        compute_modified_time(-1_500),
        Some(SystemTime::UNIX_EPOCH - Duration::from_millis(1_500))
    );
}

#[test]
fn compute_modified_time_gives_none_for_a_time_this_system_cannot_hold_and_never_panics() {
    let far_before = compute_modified_time(i64::MIN);
    let far_after = compute_modified_time(i64::MAX);

    if cfg!(windows) {
        assert_eq!(far_before, None);
        assert_eq!(far_after, None);
    } else {
        assert_eq!(
            far_before,
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_millis(i64::MIN.unsigned_abs()))
        );
        assert_eq!(
            far_after,
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(i64::MAX.unsigned_abs()))
        );
    }
}

/// A receiving state for entry `0` over a fresh empty file in
/// `temporary_directory`.
fn build_receiving_files(temporary_directory: &tempfile::TempDir) -> HashMap<u32, ReceivingFile> {
    let file_path = temporary_directory.path().join("report.log");
    std::fs::write(&file_path, b"").expect("a fresh file");
    HashMap::from([(
        0,
        ReceivingFile::from_path(file_path, 0, &WorkProgress::default()).expect("an empty file"),
    )])
}

#[test]
fn a_send_failure_after_a_chunk_reaches_the_receiver_when_the_sender_already_left() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let mut receiving_file_by_entry_index = build_receiving_files(&temporary_directory);
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (sender_reader, mut sender_writer) = sender_connection.split();
    sender_writer
        .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, false), b"ab")
        .expect("a chunk");
    sender_writer
        .send(&TransferSenderFrame::SendFailed {
            transfer_failure: TransferFailure::SourceChanged {
                relative_path: "report.log".to_string(),
            },
        })
        .expect("the failure");
    drop(sender_writer);
    drop(sender_reader);
    let (mut frame_reader, mut frame_writer) = receiver_connection.split();

    let receive_result = receive_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &[build_file_entry("report.log", 4)],
        &mut receiving_file_by_entry_index,
        &WorkProgress::default(),
        |_| {},
    );

    assert_eq!(
        receive_result,
        Err(TransferReceiveEnd::SenderFailed(
            TransferFailure::SourceChanged {
                relative_path: "report.log".to_string(),
            }
        ))
    );
}

#[test]
fn a_chunk_past_the_declared_size_fails_the_transfer_and_tells_the_sender() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let mut receiving_file_by_entry_index = build_receiving_files(&temporary_directory);
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (mut sender_reader, mut sender_writer) = sender_connection.split();
    sender_writer
        .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, false), b"abcde")
        .expect("a chunk");
    let (mut frame_reader, mut frame_writer) = receiver_connection.split();

    let receive_result = receive_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &[build_file_entry("report.log", 4)],
        &mut receiving_file_by_entry_index,
        &WorkProgress::default(),
        |_| {},
    );

    let byte_count_failure = TransferFailure::ByteCountExceeded {
        entry_index: 0,
        byte_count: 4,
    };
    assert_eq!(
        receive_result,
        Err(TransferReceiveEnd::Failed(byte_count_failure.clone()))
    );
    assert_eq!(
        sender_reader
            .recv::<TransferReceiverFrame>()
            .expect("the failure frame"),
        TransferReceiverFrame::TransferFailed {
            transfer_failure: byte_count_failure
        }
    );
    assert_eq!(
        std::fs::read(temporary_directory.path().join("report.log")).expect("the file"),
        Vec::<u8>::new()
    );
}

#[test]
fn reset_for_resume_keeps_equal_bytes_empties_on_zero_and_refuses_other_counts() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let file_path = temporary_directory.path().join("report.log");
    std::fs::write(&file_path, b"abcdef").expect("a file");
    let mut receiving_file =
        ReceivingFile::from_path(file_path.clone(), 6, &WorkProgress::default()).expect("held");
    let held_sha256 = receiving_file.compute_held_sha256();

    receiving_file.reset_for_resume(6).expect("an equal count");
    assert_eq!(receiving_file.get_held_byte_count(), 6);
    assert_eq!(receiving_file.compute_held_sha256(), held_sha256);
    assert_eq!(
        receiving_file
            .reset_for_resume(3)
            .expect_err("a count between")
            .to_string(),
        "a resumed held count fits no held bytes of a received file"
    );

    receiving_file.reset_for_resume(0).expect("a zero count");
    assert_eq!(receiving_file.get_held_byte_count(), 0);
    assert_eq!(
        receiving_file.compute_held_sha256(),
        ReceivingFile::from_path(file_path.clone(), 0, &WorkProgress::default())
            .expect("an empty prefix")
            .compute_held_sha256()
    );
    assert_eq!(std::fs::read(&file_path).expect("the file"), b"");
}

#[test]
fn a_wrong_hash_restarts_the_file_once_and_a_second_wrong_hash_fails() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let mut receiving_file_by_entry_index = build_receiving_files(&temporary_directory);
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (mut sender_reader, mut sender_writer) = sender_connection.split();
    let wrong_sha256 = Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"wrong"));
    let receiving_thread = std::thread::spawn(move || {
        let (mut frame_reader, mut frame_writer) = receiver_connection.split();
        let mut reported_byte_counts = Vec::new();
        let receive_result = receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[build_file_entry("report.log", 2)],
            &mut receiving_file_by_entry_index,
            &WorkProgress::default(),
            |held_byte_count| reported_byte_counts.push(held_byte_count),
        );
        (receive_result, reported_byte_counts)
    });

    let expected_entry_ends = [
        TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![0],
        },
        TransferReceiverFrame::TransferFailed {
            transfer_failure: TransferFailure::HashMismatch { entry_index: 0 },
        },
    ];
    for expected_entry_end in expected_entry_ends {
        sender_writer
            .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, true), b"ab")
            .expect("a chunk");
        assert_eq!(
            sender_reader
                .recv::<TransferReceiverFrame>()
                .expect("the answer"),
            TransferReceiverFrame::ChunkTaken {
                entry_index: 0,
                held_byte_count: 2
            }
        );
        sender_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index: 0,
                sha256: wrong_sha256,
            })
            .expect("the entry end");
        assert_eq!(
            sender_reader
                .recv::<TransferReceiverFrame>()
                .expect("the entry's answer"),
            expected_entry_end
        );
    }
    assert_eq!(
        receiving_thread.join().expect("the receiver ends"),
        (
            Err(TransferReceiveEnd::Failed(TransferFailure::HashMismatch {
                entry_index: 0
            })),
            vec![0, 2, 0, 2]
        )
    );
}

/// A receiving of the 6-byte file `report.log` whose receiving resumed from
/// its first 3 bytes `abc`, after the disk bytes became `disk_bytes`, on a
/// thread of its own. Hands back the folder, the file's path, the sender's
/// halves and the receiving thread.
fn start_resumed_receive(
    disk_bytes: &[u8],
) -> (
    tempfile::TempDir,
    PathBuf,
    FrameReader,
    FrameWriter,
    std::thread::JoinHandle<Result<(), TransferReceiveEnd>>,
) {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let file_path = temporary_directory.path().join("report.log");
    std::fs::write(&file_path, b"abc").expect("the held bytes");
    let mut receiving_file_by_entry_index = HashMap::from([(
        0,
        ReceivingFile::from_path(file_path.clone(), 3, &WorkProgress::default())
            .expect("a resumed file"),
    )]);
    std::fs::write(&file_path, disk_bytes).expect("the disk bytes");
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (sender_reader, sender_writer) = sender_connection.split();
    let receiving_thread = std::thread::spawn(move || {
        let (mut frame_reader, mut frame_writer) = receiver_connection.split();
        receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[build_file_entry("report.log", 6)],
            &mut receiving_file_by_entry_index,
            &WorkProgress::default(),
            |_| {},
        )
    });
    (
        temporary_directory,
        file_path,
        sender_reader,
        sender_writer,
        receiving_thread,
    )
}

/// Send `chunk_bytes` from `byte_offset` as the last chunk of entry `0`,
/// and check that the receiver holds 6 bytes.
fn send_last_chunk(
    sender_reader: &mut FrameReader,
    sender_writer: &mut FrameWriter,
    byte_offset: u64,
    chunk_bytes: &[u8],
) {
    sender_writer
        .send_binary_with_head(
            &build_transfer_chunk_frame_head(0, byte_offset, true),
            chunk_bytes,
        )
        .expect("a chunk");
    assert_eq!(
        sender_reader
            .recv::<TransferReceiverFrame>()
            .expect("the chunk's answer"),
        TransferReceiverFrame::ChunkTaken {
            entry_index: 0,
            held_byte_count: 6
        }
    );
}

/// Send the `EntryDone` of entry `0` holding `abcdef`.
fn send_entry_done(sender_writer: &mut FrameWriter) {
    sender_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index: 0,
            sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"abcdef")),
        })
        .expect("the entry end");
}

/// Send `chunk_bytes` from `byte_offset` as the last chunk of entry `0`,
/// check that the receiver holds 6 bytes, and send the `EntryDone` of
/// `abcdef`.
fn send_last_chunk_and_entry_done(
    sender_reader: &mut FrameReader,
    sender_writer: &mut FrameWriter,
    byte_offset: u64,
    chunk_bytes: &[u8],
) {
    send_last_chunk(sender_reader, sender_writer, byte_offset, chunk_bytes);
    send_entry_done(sender_writer);
}

#[test]
fn a_resumed_prefix_whose_disk_bytes_changed_or_shrank_restarts_the_file() {
    for disk_bytes in [&b"xyz"[..], &b"ab"[..]] {
        let (
            _temporary_directory,
            file_path,
            mut sender_reader,
            mut sender_writer,
            receiving_thread,
        ) = start_resumed_receive(disk_bytes);

        send_last_chunk_and_entry_done(&mut sender_reader, &mut sender_writer, 3, b"def");
        let first_entry_end = sender_reader
            .recv::<TransferReceiverFrame>()
            .expect("the entry's answer");
        send_last_chunk_and_entry_done(&mut sender_reader, &mut sender_writer, 0, b"abcdef");

        assert_eq!(
            first_entry_end,
            TransferReceiverFrame::EntriesRestarted {
                entry_indexes: vec![0]
            },
            "{disk_bytes:?}"
        );
        assert_eq!(
            receiving_thread.join().expect("the receiver ends"),
            Ok(()),
            "{disk_bytes:?}"
        );
        assert_eq!(
            std::fs::read(&file_path).expect("the file"),
            b"abcdef",
            "{disk_bytes:?}"
        );
    }
}

#[test]
fn a_resumed_file_cut_shorter_than_its_prefix_before_its_entry_done_restarts() {
    let (_temporary_directory, file_path, mut sender_reader, mut sender_writer, receiving_thread) =
        start_resumed_receive(b"abc");

    send_last_chunk(&mut sender_reader, &mut sender_writer, 3, b"def");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file_path)
        .expect("the file")
        .set_len(2)
        .expect("the file is cut short");
    send_entry_done(&mut sender_writer);
    let first_entry_end = sender_reader
        .recv::<TransferReceiverFrame>()
        .expect("the entry's answer");
    send_last_chunk_and_entry_done(&mut sender_reader, &mut sender_writer, 0, b"abcdef");

    assert_eq!(
        first_entry_end,
        TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![0]
        }
    );
    assert_eq!(receiving_thread.join().expect("the receiver ends"), Ok(()));
    assert_eq!(std::fs::read(&file_path).expect("the file"), b"abcdef");
}

#[test]
fn a_resumed_prefix_whose_disk_bytes_are_unchanged_finishes_without_a_restart() {
    let (_temporary_directory, file_path, mut sender_reader, mut sender_writer, receiving_thread) =
        start_resumed_receive(b"abcd");

    send_last_chunk_and_entry_done(&mut sender_reader, &mut sender_writer, 3, b"def");

    assert_eq!(receiving_thread.join().expect("the receiver ends"), Ok(()));
    assert_eq!(std::fs::read(&file_path).expect("the file"), b"abcdef");
}

proptest! {
    #[test]
    fn a_received_path_keeps_one_plain_component_per_sent_component_on_each_family(
        folder_name in "[a.\\\\:<>|?* ]{1,6}|\\PC{1,12}",
        file_names in proptest::collection::vec("[a.\\\\:<>|?* ]{1,6}|\\PC{1,12}", 1..4),
    ) {
        let mut transfer_entries = vec![build_folder_entry(&folder_name)];
        for file_name in &file_names {
            transfer_entries.push(build_file_entry(&format!("{folder_name}/{file_name}"), 1));
        }
        prop_assume!(validate_transfer_entries(&transfer_entries).is_ok());

        for receiver_os_family in [OsFamily::Posix, OsFamily::Windows] {
            let received_paths =
                compute_received_relative_paths(&transfer_entries, receiver_os_family);
            prop_assert_eq!(received_paths.len(), transfer_entries.len());
            for (received_path, transfer_entry) in received_paths.iter().zip(&transfer_entries) {
                let received_components: Vec<&str> = received_path.split('/').collect();
                prop_assert_eq!(
                    received_components.len(),
                    transfer_entry.relative_path.split('/').count()
                );
                for received_component in received_components {
                    prop_assert!(!received_component.is_empty());
                    prop_assert!(received_component != "." && received_component != "..");
                    prop_assert!(!received_component.chars().any(char::is_control));
                    if receiver_os_family == OsFamily::Windows {
                        prop_assert!(!received_component.contains(['\\', ':']));
                    }
                }
            }
            let host_family = if cfg!(windows) { OsFamily::Windows } else { OsFamily::Posix };
            if receiver_os_family == host_family {
                for received_path in &received_paths {
                    let joined_path = std::path::Path::new("base").join(received_path);
                    prop_assert!(joined_path.starts_with("base"));
                    prop_assert!(joined_path.components().all(|path_component| matches!(
                        path_component,
                        std::path::Component::Normal(_)
                    )));
                }
            }
        }
    }
}

#[test]
fn a_received_file_is_open_only_from_its_first_chunk_until_its_entry_done_and_then_waits_for_the_settle_pass(
) {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let first_path = temporary_directory.path().join("a.log");
    let second_path = temporary_directory.path().join("b.log");
    std::fs::write(&first_path, b"").expect("a fresh file");
    std::fs::write(&second_path, b"").expect("a fresh file");
    let mut receiving_file_by_entry_index = HashMap::from([
        (
            0,
            ReceivingFile::from_path(first_path.clone(), 0, &WorkProgress::default())
                .expect("an empty file"),
        ),
        (
            1,
            ReceivingFile::from_path(second_path.clone(), 0, &WorkProgress::default())
                .expect("an empty file"),
        ),
    ]);
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (_sender_reader, mut sender_writer) = sender_connection.split();
    sender_writer
        .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, true), b"ab")
        .expect("a chunk");
    sender_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index: 0,
            sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"ab")),
        })
        .expect("the entry done");
    sender_writer
        .send(&TransferSenderFrame::SendFailed {
            transfer_failure: TransferFailure::SourceChanged {
                relative_path: "b.log".to_string(),
            },
        })
        .expect("the failure");
    drop(sender_writer);
    let (mut frame_reader, mut frame_writer) = receiver_connection.split();

    let receive_result = receive_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &[build_file_entry("a.log", 2), build_file_entry("b.log", 2)],
        &mut receiving_file_by_entry_index,
        &WorkProgress::default(),
        |_| {},
    );

    assert_eq!(
        receive_result,
        Err(TransferReceiveEnd::SenderFailed(
            TransferFailure::SourceChanged {
                relative_path: "b.log".to_string(),
            }
        ))
    );
    assert_eq!(std::fs::read(&first_path).expect("the file"), b"ab");
    assert!(receiving_file_by_entry_index[&0].open_file.is_none());
    assert_eq!(
        receiving_file_by_entry_index[&0].receiving_stage,
        ReceivingStage::AwaitingSettle
    );
    assert!(receiving_file_by_entry_index[&1].open_file.is_none());
    assert_eq!(
        receiving_file_by_entry_index[&1].receiving_stage,
        ReceivingStage::AwaitingBytes
    );
}

#[test]
fn the_receive_ends_after_the_last_entry_done_while_the_sender_keeps_the_connection_open() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let mut receiving_file_by_entry_index = build_receiving_files(&temporary_directory);
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (_sender_reader, mut sender_writer) = sender_connection.split();
    sender_writer
        .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, true), b"ab")
        .expect("a chunk");
    sender_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index: 0,
            sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"ab")),
        })
        .expect("the entry done");
    let (mut frame_reader, mut frame_writer) = receiver_connection.split();
    frame_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(5)));

    let receive_result = receive_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &[build_file_entry("report.log", 2)],
        &mut receiving_file_by_entry_index,
        &WorkProgress::default(),
        |_| {},
    );

    assert_eq!(receive_result, Ok(()));
    assert_eq!(
        std::fs::read(temporary_directory.path().join("report.log")).expect("the file"),
        b"ab"
    );
    assert_eq!(
        receiving_file_by_entry_index[&0].receiving_stage,
        ReceivingStage::Settled
    );
    assert!(receiving_file_by_entry_index[&0].open_file.is_none());
}

#[test]
fn the_check_of_a_resumed_prefix_waits_until_every_entry_done_arrived_and_its_restart_follows_the_pass(
) {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let first_path = temporary_directory.path().join("a.log");
    let second_path = temporary_directory.path().join("b.log");
    std::fs::write(&first_path, b"abc").expect("the held bytes");
    std::fs::write(&second_path, b"").expect("a fresh file");
    let mut receiving_file_by_entry_index = HashMap::from([
        (
            0,
            ReceivingFile::from_path(first_path.clone(), 3, &WorkProgress::default())
                .expect("a resumed file"),
        ),
        (
            1,
            ReceivingFile::from_path(second_path.clone(), 0, &WorkProgress::default())
                .expect("an empty file"),
        ),
    ]);
    std::fs::write(&first_path, b"xyz").expect("the disk bytes change");
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (mut sender_reader, mut sender_writer) = sender_connection.split();
    sender_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(10)));
    let settle_progress = WorkProgress::default();
    let thread_settle_progress = settle_progress.clone();
    let receiving_thread = std::thread::spawn(move || {
        let (mut frame_reader, mut frame_writer) = receiver_connection.split();
        receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[build_file_entry("a.log", 6), build_file_entry("b.log", 2)],
            &mut receiving_file_by_entry_index,
            &thread_settle_progress,
            |_| {},
        )
    });
    let send_entry = |sender_writer: &mut FrameWriter,
                      entry_index: u32,
                      byte_offset: u64,
                      chunk_bytes: &[u8],
                      file_bytes: &[u8]| {
        sender_writer
            .send_binary_with_head(
                &build_transfer_chunk_frame_head(entry_index, byte_offset, true),
                chunk_bytes,
            )
            .expect("a chunk");
        sender_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index,
                sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(file_bytes)),
            })
            .expect("the entry done");
    };

    send_entry(&mut sender_writer, 0, 3, b"def", b"abcdef");
    send_entry(&mut sender_writer, 1, 0, b"gh", b"gh");
    let mut receiver_frames = Vec::new();
    for _ in 0..3 {
        receiver_frames.push(
            sender_reader
                .recv::<TransferReceiverFrame>()
                .expect("a receiver frame"),
        );
    }
    send_entry(&mut sender_writer, 0, 0, b"abcdef", b"abcdef");
    receiver_frames.push(
        sender_reader
            .recv::<TransferReceiverFrame>()
            .expect("the restarted chunk's answer"),
    );

    assert_eq!(
        receiver_frames,
        vec![
            TransferReceiverFrame::ChunkTaken {
                entry_index: 0,
                held_byte_count: 6
            },
            TransferReceiverFrame::ChunkTaken {
                entry_index: 1,
                held_byte_count: 2
            },
            TransferReceiverFrame::EntriesRestarted {
                entry_indexes: vec![0]
            },
            TransferReceiverFrame::ChunkTaken {
                entry_index: 0,
                held_byte_count: 6
            },
        ]
    );
    assert_eq!(receiving_thread.join().expect("the receiver ends"), Ok(()));
    assert_eq!(std::fs::read(&first_path).expect("the file"), b"abcdef");
    assert_eq!(std::fs::read(&second_path).expect("the file"), b"gh");
    assert_eq!(settle_progress.get_finished_step_count(), 3);
}

#[test]
fn a_file_whose_modification_time_is_out_of_range_is_saved_with_its_write_time() {
    for modified_unix_ms in [i64::MAX, i64::MIN] {
        let temporary_directory = tempfile::tempdir().expect("a temporary folder");
        let mut receiving_file_by_entry_index = build_receiving_files(&temporary_directory);
        let (sender_connection, receiver_connection) = connect_test_socket_pair();
        let (_sender_reader, mut sender_writer) = sender_connection.split();
        sender_writer
            .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, true), b"ab")
            .expect("a chunk");
        sender_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index: 0,
                sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"ab")),
            })
            .expect("the entry done");
        let (mut frame_reader, mut frame_writer) = receiver_connection.split();
        frame_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(5)));
        let mut report_entry = build_file_entry("report.log", 2);
        report_entry.modified_unix_ms = Some(modified_unix_ms);

        let receive_result = receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[report_entry],
            &mut receiving_file_by_entry_index,
            &WorkProgress::default(),
            |_| {},
        );

        assert_eq!(receive_result, Ok(()), "{modified_unix_ms}");
        assert_eq!(
            std::fs::read(temporary_directory.path().join("report.log")).expect("the file"),
            b"ab",
            "{modified_unix_ms}"
        );
        assert_eq!(
            receiving_file_by_entry_index[&0].receiving_stage,
            ReceivingStage::Settled,
            "{modified_unix_ms}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_uploaded_file_is_0700_when_its_source_runs_and_0600_otherwise() {
    use std::os::unix::fs::PermissionsExt;

    for (is_owner_executable, expected_mode) in [(true, 0o700), (false, 0o600)] {
        let temporary_directory = tempfile::tempdir().expect("a temporary folder");
        let mut receiving_file_by_entry_index = build_receiving_files(&temporary_directory);
        let (sender_connection, receiver_connection) = connect_test_socket_pair();
        let (_sender_reader, mut sender_writer) = sender_connection.split();
        sender_writer
            .send_binary_with_head(&build_transfer_chunk_frame_head(0, 0, true), b"ab")
            .expect("a chunk");
        sender_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index: 0,
                sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"ab")),
            })
            .expect("the entry done");
        let (mut frame_reader, mut frame_writer) = receiver_connection.split();
        frame_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(5)));
        let mut report_entry = build_file_entry("report.log", 2);
        report_entry.is_owner_executable = is_owner_executable;

        let receive_result = receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[report_entry],
            &mut receiving_file_by_entry_index,
            &WorkProgress::default(),
            |_| {},
        );

        assert_eq!(receive_result, Ok(()), "{is_owner_executable}");
        let saved_mode = std::fs::metadata(temporary_directory.path().join("report.log"))
            .expect("the file")
            .permissions()
            .mode();
        assert_eq!(saved_mode & 0o777, expected_mode, "{is_owner_executable}");
    }
}

#[test]
fn a_settle_pass_empties_and_closes_every_file_whose_held_bytes_changed() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let mut receiving_file_by_entry_index = HashMap::new();
    let mut transfer_entries = Vec::new();
    for (entry_index, file_name) in [(0u32, "a.log"), (1, "b.log"), (2, "c.log")] {
        let file_path = temporary_directory.path().join(file_name);
        std::fs::write(&file_path, b"abc").expect("the held bytes");
        let mut receiving_file =
            ReceivingFile::from_path(file_path.clone(), 3, &WorkProgress::default())
                .expect("a resumed file");
        receiving_file.receiving_stage = ReceivingStage::AwaitingSettle;
        receiving_file_by_entry_index.insert(entry_index, receiving_file);
        transfer_entries.push(build_file_entry(file_name, 3));
    }
    std::fs::write(temporary_directory.path().join("a.log"), b"xyz").expect("a changes");
    std::fs::write(temporary_directory.path().join("c.log"), b"ab").expect("c shrinks");

    let restarted_entry_indexes = settle_received_files(
        &transfer_entries,
        &mut receiving_file_by_entry_index,
        &WorkProgress::default(),
    );

    assert_eq!(restarted_entry_indexes, Ok(vec![0, 2]));
    for (entry_index, expected_stage, expected_bytes) in [
        (0u32, ReceivingStage::AwaitingBytes, &b""[..]),
        (1, ReceivingStage::Settled, &b"abc"[..]),
        (2, ReceivingStage::AwaitingBytes, &b""[..]),
    ] {
        let receiving_file = &receiving_file_by_entry_index[&entry_index];
        assert_eq!(
            receiving_file.receiving_stage, expected_stage,
            "{entry_index}"
        );
        assert!(receiving_file.open_file.is_none(), "{entry_index}");
        assert_eq!(
            std::fs::read(&receiving_file.file_path).expect("the file"),
            expected_bytes,
            "{entry_index}"
        );
    }
}

#[test]
fn every_file_one_settle_pass_restarts_is_named_in_one_frame_after_the_pass() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let mut receiving_file_by_entry_index = HashMap::new();
    for (entry_index, file_name) in [(0u32, "a.log"), (1, "b.log")] {
        let file_path = temporary_directory.path().join(file_name);
        std::fs::write(&file_path, b"abc").expect("the held bytes");
        receiving_file_by_entry_index.insert(
            entry_index,
            ReceivingFile::from_path(file_path.clone(), 3, &WorkProgress::default())
                .expect("a resumed file"),
        );
        std::fs::write(&file_path, b"xyz").expect("the disk bytes change");
    }
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let (mut sender_reader, mut sender_writer) = sender_connection.split();
    sender_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(10)));
    let receiving_thread = std::thread::spawn(move || {
        let (mut frame_reader, mut frame_writer) = receiver_connection.split();
        receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[build_file_entry("a.log", 6), build_file_entry("b.log", 6)],
            &mut receiving_file_by_entry_index,
            &WorkProgress::default(),
            |_| {},
        )
    });
    let send_entry = |sender_writer: &mut FrameWriter,
                      entry_index: u32,
                      byte_offset: u64,
                      chunk_bytes: &[u8]| {
        sender_writer
            .send_binary_with_head(
                &build_transfer_chunk_frame_head(entry_index, byte_offset, true),
                chunk_bytes,
            )
            .expect("a chunk");
        sender_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index,
                sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(b"abcdef")),
            })
            .expect("the entry done");
    };

    send_entry(&mut sender_writer, 0, 3, b"def");
    send_entry(&mut sender_writer, 1, 3, b"def");
    let mut receiver_frames = Vec::new();
    for _ in 0..3 {
        receiver_frames.push(
            sender_reader
                .recv::<TransferReceiverFrame>()
                .expect("a receiver frame"),
        );
    }
    send_entry(&mut sender_writer, 0, 0, b"abcdef");
    send_entry(&mut sender_writer, 1, 0, b"abcdef");

    assert_eq!(
        receiver_frames,
        vec![
            TransferReceiverFrame::ChunkTaken {
                entry_index: 0,
                held_byte_count: 6
            },
            TransferReceiverFrame::ChunkTaken {
                entry_index: 1,
                held_byte_count: 6
            },
            TransferReceiverFrame::EntriesRestarted {
                entry_indexes: vec![0, 1]
            },
        ]
    );
    assert_eq!(receiving_thread.join().expect("the receiver ends"), Ok(()));
    for file_name in ["a.log", "b.log"] {
        assert_eq!(
            std::fs::read(temporary_directory.path().join(file_name)).expect("the file"),
            b"abcdef",
            "{file_name}"
        );
    }
}
