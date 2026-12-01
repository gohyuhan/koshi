//! Tests for the names a received entry takes, and for the modification time
//! a received file gets.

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
        SystemTime::UNIX_EPOCH + Duration::from_millis(1_500)
    );
    assert_eq!(
        compute_modified_time(-1_500),
        SystemTime::UNIX_EPOCH - Duration::from_millis(1_500)
    );
}

/// A receiving state for entry `0` over a fresh empty file in
/// `temporary_directory`.
fn build_receiving_files(temporary_directory: &tempfile::TempDir) -> HashMap<u32, ReceivingFile> {
    let file_path = temporary_directory.path().join("report.log");
    std::fs::write(&file_path, b"").expect("a fresh file");
    HashMap::from([(
        0,
        ReceivingFile::from_path(file_path, 0).expect("an empty file"),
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
    let mut receiving_file = ReceivingFile::from_path(file_path.clone(), 6).expect("held");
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
        ReceivingFile::from_path(file_path.clone(), 0)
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
            |held_byte_count| reported_byte_counts.push(held_byte_count),
        );
        (receive_result, reported_byte_counts)
    });

    let expected_entry_ends = [
        TransferReceiverFrame::EntryRestarted { entry_index: 0 },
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
fn a_received_file_is_open_only_from_its_first_chunk_until_its_entry_done() {
    let temporary_directory = tempfile::tempdir().expect("a temporary folder");
    let first_path = temporary_directory.path().join("a.log");
    let second_path = temporary_directory.path().join("b.log");
    std::fs::write(&first_path, b"").expect("a fresh file");
    std::fs::write(&second_path, b"").expect("a fresh file");
    let mut receiving_file_by_entry_index = HashMap::from([
        (
            0,
            ReceivingFile::from_path(first_path.clone(), 0).expect("an empty file"),
        ),
        (
            1,
            ReceivingFile::from_path(second_path.clone(), 0).expect("an empty file"),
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
    assert!(receiving_file_by_entry_index[&0].is_done);
    assert!(receiving_file_by_entry_index[&1].open_file.is_none());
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
        |_| {},
    );

    assert_eq!(receive_result, Ok(()));
    assert_eq!(
        std::fs::read(temporary_directory.path().join("report.log")).expect("the file"),
        b"ab"
    );
    assert!(receiving_file_by_entry_index[&0].is_done);
}
