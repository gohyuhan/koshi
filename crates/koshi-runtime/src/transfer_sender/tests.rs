//! Tests for the held prefixes a resumed download keeps, for the restart
//! frame that names several files, and for the receiver failure a sender
//! reads after a write fails.

use std::time::{Duration, Instant};

use koshi_ipc::transfer::decode_transfer_chunk_frame;
use koshi_ipc::transport::ReceivedFrame;
use sha2::Digest;

use super::*;
use crate::transfer_inventory::{build_held_bytes_inventory, build_transfer_inventory};

/// The prefix of the entry `entry_index` whose bytes are `prefix_bytes`.
fn build_held_prefix(entry_index: u32, prefix_bytes: &[u8]) -> HeldPrefix {
    HeldPrefix {
        entry_index,
        held_byte_count: prefix_bytes.len() as u64,
        prefix_sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(prefix_bytes)),
    }
}

#[test]
fn a_held_prefix_counts_only_when_its_bytes_match_the_file() {
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"report".to_vec()).expect("an inventory");

    let cases: [(Vec<HeldPrefix>, Vec<u64>); 8] = [
        (vec![build_held_prefix(0, b"rep")], vec![3]),
        (vec![build_held_prefix(0, b"report")], vec![6]),
        (vec![build_held_prefix(0, b"")], vec![0]),
        (vec![build_held_prefix(0, b"xyz")], vec![0]),
        (vec![build_held_prefix(0, b"report!")], vec![0]),
        (vec![build_held_prefix(1, b"rep")], vec![0]),
        (
            vec![build_held_prefix(0, b"xyz"), build_held_prefix(0, b"rep")],
            vec![0],
        ),
        (
            vec![build_held_prefix(1, b"rep"), build_held_prefix(0, b"rep")],
            vec![3],
        ),
    ];
    for (held_prefixes, expected_held_byte_counts) in cases {
        assert_eq!(
            compute_held_byte_count_by_entry(
                &transfer_inventory,
                &held_prefixes,
                &WorkProgress::default()
            ),
            expected_held_byte_counts,
            "{held_prefixes:?}"
        );
    }
}

#[test]
fn a_folder_or_a_file_that_shrank_after_the_walk_holds_nothing() {
    let source_folder = tempfile::tempdir().expect("a temporary folder");
    let docs_folder = source_folder.path().join("docs");
    std::fs::create_dir(&docs_folder).expect("make docs");
    std::fs::write(docs_folder.join("a.txt"), b"abcdef").expect("write a.txt");
    let transfer_inventory = build_transfer_inventory(
        std::slice::from_ref(&docs_folder),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("an inventory");
    std::fs::write(docs_folder.join("a.txt"), b"ab").expect("shrink a.txt");

    assert_eq!(
        compute_held_byte_count_by_entry(
            &transfer_inventory,
            &[build_held_prefix(0, b""), build_held_prefix(1, b"abc"),],
            &WorkProgress::default(),
        ),
        vec![0, 0]
    );
    std::fs::write(docs_folder.join("a.txt"), b"abcdef").expect("restore a.txt");
    assert_eq!(
        compute_held_byte_count_by_entry(
            &transfer_inventory,
            &[build_held_prefix(1, b"abc")],
            &WorkProgress::default(),
        ),
        vec![0, 3]
    );
}

#[test]
fn the_check_and_the_send_of_held_bytes_record_a_step_for_each_block_read() {
    let file_bytes = vec![7u8; MAX_TRANSFER_CHUNK_BYTE_COUNT * 5 / 2];
    let transfer_inventory =
        build_held_bytes_inventory("report.bin", file_bytes.clone()).expect("an inventory");
    let check_progress = WorkProgress::default();

    let held_byte_count_by_entry = compute_held_byte_count_by_entry(
        &transfer_inventory,
        &[build_held_prefix(0, &file_bytes)],
        &check_progress,
    );

    assert_eq!(held_byte_count_by_entry, vec![file_bytes.len() as u64]);
    assert_eq!(check_progress.get_finished_step_count(), 3);
    let (mut receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    receiver_connection
        .send(&TransferReceiverFrame::DownloadFinished {
            saved_names: vec!["report.bin".to_string()],
        })
        .expect("write the finish frame");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    let send_progress = WorkProgress::default();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        held_byte_count_by_entry,
        &AtomicBool::new(false),
        &send_progress,
        |_| {},
    );

    assert_eq!(
        send_result,
        Ok(FinishedTransfer::Download {
            saved_names: vec!["report.bin".to_string()]
        })
    );
    assert_eq!(send_progress.get_finished_step_count(), 3);
}

/// Run [`send_transfer_files`] for the files `a.log` (`ab`) and `b.log`
/// (`cd`) against a receiver that answers each chunk and, once both
/// `EntryDone` frames arrived, writes `restarted_frame`, then answers each
/// chunk again and writes `UploadFinished`. Hands back the send result and
/// the entry index of every chunk the receiver read, in order.
fn run_send_with_restart(
    restarted_frame: TransferReceiverFrame,
) -> (Result<FinishedTransfer, TransferSendError>, Vec<u32>) {
    let source_folder = tempfile::tempdir().expect("a temporary folder");
    let first_path = source_folder.path().join("a.log");
    let second_path = source_folder.path().join("b.log");
    std::fs::write(&first_path, b"ab").expect("write a.log");
    std::fs::write(&second_path, b"cd").expect("write b.log");
    let transfer_inventory = build_transfer_inventory(
        &[first_path, second_path],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("an inventory");
    let (receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let receiving_thread = std::thread::spawn(move || {
        let (mut receiver_reader, mut receiver_writer) = receiver_connection.split();
        receiver_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(10)));
        let mut chunk_entry_indexes = Vec::new();
        let mut entry_done_count = 0;
        let mut is_restart_sent = false;
        loop {
            let Ok(sender_frame) = receiver_reader.recv_message_or_binary::<TransferSenderFrame>()
            else {
                return chunk_entry_indexes;
            };
            match sender_frame {
                ReceivedFrame::Binary(frame_payload) => {
                    let chunk_frame =
                        decode_transfer_chunk_frame(frame_payload).expect("a chunk frame");
                    chunk_entry_indexes.push(chunk_frame.get_entry_index());
                    receiver_writer
                        .send(&TransferReceiverFrame::ChunkTaken {
                            entry_index: chunk_frame.get_entry_index(),
                            held_byte_count: 2,
                        })
                        .expect("answer the chunk");
                }
                ReceivedFrame::Message(TransferSenderFrame::EntryDone { .. }) => {
                    entry_done_count += 1;
                    if entry_done_count == 2 && !is_restart_sent {
                        is_restart_sent = true;
                        entry_done_count = 0;
                        receiver_writer
                            .send(&restarted_frame)
                            .expect("write the restart");
                    } else if entry_done_count == 2 {
                        let _ = receiver_writer.send(&TransferReceiverFrame::UploadFinished {
                            remote_paths: vec!["/home/user/a.log".to_string()],
                        });
                    }
                }
                ReceivedFrame::Message(_) => return chunk_entry_indexes,
            }
        }
    });
    let (mut frame_reader, mut frame_writer) = sender_connection.split();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0, 0],
        &AtomicBool::new(false),
        &WorkProgress::default(),
        |_| {},
    );
    drop(frame_writer);
    drop(frame_reader);
    (
        send_result,
        receiving_thread.join().expect("the receiver ends"),
    )
}

#[test]
fn a_restart_frame_naming_two_files_sends_both_again_in_list_order() {
    let (send_result, chunk_entry_indexes) =
        run_send_with_restart(TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![1, 0],
        });

    assert_eq!(
        send_result,
        Ok(FinishedTransfer::Upload {
            remote_paths: vec!["/home/user/a.log".to_string()]
        })
    );
    assert_eq!(chunk_entry_indexes, vec![0, 1, 1, 0]);
}

#[test]
fn a_restart_frame_naming_one_file_twice_fails_as_a_malformed_answer() {
    let (send_result, chunk_entry_indexes) =
        run_send_with_restart(TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![0, 0],
        });

    assert_eq!(
        send_result,
        Err(TransferSendError::Failed {
            transfer_failure: TransferFailure::MalformedFrame {
                error_detail: "the receiver restarted a file that it cannot restart".to_string(),
            }
        })
    );
    assert_eq!(chunk_entry_indexes, vec![0, 1]);
}

#[test]
fn a_receiver_that_failed_and_closed_before_the_chunk_gives_its_failure_not_a_link_end() {
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"abc".to_vec()).expect("an inventory");
    let (mut receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    receiver_connection
        .send(&TransferReceiverFrame::TransferFailed {
            transfer_failure: TransferFailure::NoDownloadFolder,
        })
        .expect("write the failure");
    drop(receiver_connection);
    let (mut frame_reader, mut frame_writer) = sender_connection.split();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &WorkProgress::default(),
        |_| {},
    );

    assert_eq!(
        send_result,
        Err(TransferSendError::Failed {
            transfer_failure: TransferFailure::NoDownloadFolder
        })
    );
}

#[test]
fn two_readers_of_one_held_file_each_read_their_own_bytes() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let file_path = drop_root.path().join("report.log");
    std::fs::write(&file_path, b"abcdef").expect("write the file");
    let transfer_inventory = build_transfer_inventory(
        std::slice::from_ref(&file_path),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the inventory");
    let mut first_reader = open_entry_source(&transfer_inventory.entry_sources[0])
        .expect("the first reader")
        .expect("a file");
    let mut second_reader = open_entry_source(&transfer_inventory.entry_sources[0])
        .expect("the second reader")
        .expect("a file");
    let mut first_bytes = [0; 2];
    let mut second_bytes = [0; 3];
    let mut next_first_bytes = [0; 2];

    first_reader
        .read_exact(&mut first_bytes)
        .expect("read 2 bytes");
    second_reader
        .read_exact(&mut second_bytes)
        .expect("read 3 bytes");
    first_reader
        .read_exact(&mut next_first_bytes)
        .expect("read 2 more bytes");

    assert_eq!(&first_bytes, b"ab");
    assert_eq!(&second_bytes, b"abc");
    assert_eq!(&next_first_bytes, b"cd");
}

#[test]
fn a_chunk_write_that_runs_out_of_time_ends_the_transfer_without_reading_the_receiver() {
    let transfer_inventory = build_held_bytes_inventory("report.bin", vec![7u8; 32 * 1024 * 1024])
        .expect("an inventory");
    let (_receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    frame_writer.set_idle_timeout(Some(Duration::from_millis(300)));
    frame_reader.set_idle_timeout(Some(Duration::from_secs(5)));

    let send_started_at = Instant::now();
    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &WorkProgress::default(),
        |_| {},
    );
    let send_duration = send_started_at.elapsed();

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc transport error: this step ran out of time".to_string(),
        })
    );
    assert!(
        send_duration < Duration::from_secs(2),
        "the send returned after {send_duration:?}"
    );
}
