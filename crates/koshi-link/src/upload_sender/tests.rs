//! Tests for the sender that opens an upload and moves an inventory's bytes
//! on a connection, against a stand-in receiver that answers as the
//! session's upload receiver does.

use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread::JoinHandle;

use koshi_ipc::protocol::{IncomingRequest, IpcResponse};
use koshi_ipc::transfer::{
    decode_transfer_chunk_frame, RelativePathError, Sha256Digest, TransferEntry,
    TransferEntryError, TransferEntryKind, TransferReceiverFrame, TransferSenderFrame,
    MAX_TRANSFER_CHUNK_BYTE_COUNT,
};
use koshi_ipc::transport::{Connection, ReceivedFrame};
use koshi_ipc::wire::MaybeKnown;
use koshi_runtime::transfer_inventory::{
    build_held_bytes_inventory, build_transfer_inventory, TransferInventoryError,
};
use koshi_runtime::transfer_sender::{TransferSendError, MAX_UNANSWERED_CHUNK_COUNT};
use koshi_test_support::fixtures::connect_test_socket_pair;
use sha2::Digest;

use super::*;

/// `byte_count` bytes that differ from one position to the next.
fn build_test_file_bytes(byte_count: usize, seed: u8) -> Vec<u8> {
    (0..byte_count)
        .map(|byte_index| (byte_index as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// The SHA-256 of `file_bytes`.
fn compute_sha256(file_bytes: &[u8]) -> Sha256Digest {
    let mut hasher = sha2::Sha256::new();
    hasher.update(file_bytes);
    Sha256Digest::from_hasher(hasher)
}

/// The paths of `upload_inventory`'s entries, each with its kind and size.
#[derive(Clone)]
struct ReceiverScript {
    /// The answer to the `OpenUpload`.
    open_answer: IpcResult,
    /// The entry whose first `EntryDone` is answered `EntriesRestarted`.
    restarted_entry_index: Option<u32>,
    /// The number of chunks taken, unanswered, before `TransferFailed` goes out.
    failing_after_chunk_count: Option<usize>,
    /// The final paths `UploadFinished` names.
    remote_paths: Vec<String>,
}

/// What the stand-in receiver saw.
#[derive(Debug, Default, PartialEq, Eq)]
struct ReceivedUpload {
    /// The entries the `OpenUpload` named.
    transfer_entries: Vec<TransferEntry>,
    /// Each chunk as `(entry index, byte offset, byte count, is last)`.
    chunk_rows: Vec<(u32, u64, usize, bool)>,
    /// The bytes each entry received after its last restart, by entry index.
    received_bytes_by_entry: std::collections::BTreeMap<u32, Vec<u8>>,
    /// Each `EntryDone` as `(entry index, SHA-256)`.
    entry_done_rows: Vec<(u32, Sha256Digest)>,
    /// The failure each `SendFailed` carried.
    send_failures: Vec<TransferFailure>,
}

/// Run the stand-in receiver on `connection` under `receiver_script`, on a
/// thread, until the sender hangs up.
fn spawn_fake_receiver(
    mut connection: Connection,
    receiver_script: ReceiverScript,
) -> JoinHandle<ReceivedUpload> {
    std::thread::spawn(move || {
        let mut received_upload = ReceivedUpload::default();
        let Ok(open_request) = connection.recv::<IncomingRequest>() else {
            return received_upload;
        };
        assert_eq!(open_request.request_id, 2);
        let MaybeKnown::Known(IpcRequestKind::OpenUpload {
            transfer_entries, ..
        }) = open_request.request_kind
        else {
            panic!("the first request is an OpenUpload");
        };
        received_upload.transfer_entries = transfer_entries;
        let open_answer_result = connection.send(&IpcResponse {
            request_id: Some(2),
            answer_result: receiver_script.open_answer.clone(),
        });
        if open_answer_result.is_err() {
            return received_upload;
        }
        let mut has_restarted = false;
        let mut unanswered_chunk_count = 0;
        loop {
            let Ok(received_frame) = connection.recv_message_or_binary::<TransferSenderFrame>()
            else {
                return received_upload;
            };
            match received_frame {
                ReceivedFrame::Binary(frame_payload) => {
                    let chunk_frame =
                        decode_transfer_chunk_frame(frame_payload).expect("a chunk frame");
                    let entry_bytes = received_upload
                        .received_bytes_by_entry
                        .entry(chunk_frame.get_entry_index())
                        .or_default();
                    entry_bytes.extend_from_slice(chunk_frame.get_chunk_bytes());
                    received_upload.chunk_rows.push((
                        chunk_frame.get_entry_index(),
                        chunk_frame.get_byte_offset(),
                        chunk_frame.get_chunk_bytes().len(),
                        chunk_frame.is_last_chunk(),
                    ));
                    unanswered_chunk_count += 1;
                    if Some(unanswered_chunk_count) == receiver_script.failing_after_chunk_count {
                        let _ = connection.send(&TransferReceiverFrame::TransferFailed {
                            transfer_failure: TransferFailure::WriteFailed {
                                error_detail: "disk full".to_string(),
                            },
                        });
                        continue;
                    }
                    if receiver_script.failing_after_chunk_count.is_some() {
                        continue;
                    }
                    let held_byte_count =
                        chunk_frame.get_byte_offset() + chunk_frame.get_chunk_bytes().len() as u64;
                    let chunk_answer = TransferReceiverFrame::ChunkTaken {
                        entry_index: chunk_frame.get_entry_index(),
                        held_byte_count,
                    };
                    if connection.send(&chunk_answer).is_err() {
                        if let Ok(ReceivedFrame::Message(TransferSenderFrame::SendFailed {
                            transfer_failure,
                        })) = connection.recv_message_or_binary::<TransferSenderFrame>()
                        {
                            received_upload.send_failures.push(transfer_failure);
                        }
                        return received_upload;
                    }
                }
                ReceivedFrame::Message(TransferSenderFrame::SendFailed { transfer_failure }) => {
                    received_upload.send_failures.push(transfer_failure);
                    return received_upload;
                }
                ReceivedFrame::Message(TransferSenderFrame::EntryDone {
                    entry_index,
                    sha256,
                }) => {
                    received_upload.entry_done_rows.push((entry_index, sha256));
                    if receiver_script.restarted_entry_index == Some(entry_index) && !has_restarted
                    {
                        has_restarted = true;
                        received_upload.received_bytes_by_entry.remove(&entry_index);
                        connection
                            .send(&TransferReceiverFrame::EntriesRestarted {
                                entry_indexes: vec![entry_index],
                            })
                            .expect("restart the entry");
                        continue;
                    }
                    let file_entry_count = received_upload
                        .transfer_entries
                        .iter()
                        .filter(|transfer_entry| {
                            transfer_entry.entry_kind == TransferEntryKind::File
                        })
                        .count();
                    let done_entry_indexes: HashSet<u32> = received_upload
                        .entry_done_rows
                        .iter()
                        .map(|(done_entry_index, _)| *done_entry_index)
                        .collect();
                    let is_restart_answered = receiver_script.restarted_entry_index.is_none()
                        || received_upload
                            .entry_done_rows
                            .iter()
                            .filter(|(done_entry_index, _)| {
                                Some(*done_entry_index) == receiver_script.restarted_entry_index
                            })
                            .count()
                            == 2;
                    if done_entry_indexes.len() == file_entry_count && is_restart_answered {
                        connection
                            .send(&TransferReceiverFrame::UploadFinished {
                                remote_paths: receiver_script.remote_paths.clone(),
                            })
                            .expect("finish the upload");
                    }
                }
                ReceivedFrame::Message(TransferSenderFrame::HeldBytesAccepted { .. }) => {
                    panic!("an uploader writes no HeldBytesAccepted");
                }
            }
        }
    })
}

/// A script that opens a fresh upload of `entry_count` entries and finishes
/// it with the one path `/home/user/uploads/x/shot.png`.
fn build_fresh_receiver_script(entry_count: usize) -> ReceiverScript {
    ReceiverScript {
        open_answer: IpcResult::UploadOpened {
            held_byte_count_by_entry: vec![0; entry_count],
        },
        restarted_entry_index: None,
        failing_after_chunk_count: None,
        remote_paths: vec!["/home/user/uploads/x/shot.png".to_string()],
    }
}

/// Send `upload_inventory` to a stand-in receiver run under
/// `receiver_script`, under a [`TransferStop`] holding the sender's
/// connection and stopped first when `is_stopped` is true, and hand back the sender's result,
/// every held count it reported, and what the receiver saw.
fn run_upload_against_fake_receiver(
    upload_inventory: &TransferInventory,
    receiver_script: ReceiverScript,
    is_stopped: bool,
) -> (
    Result<Vec<String>, UploadSendError>,
    Vec<u64>,
    ReceivedUpload,
) {
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let receiver_thread = spawn_fake_receiver(receiver_connection, receiver_script);
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_connection_closer(
        sender_connection
            .create_connection_closer()
            .expect("take the connection closer"),
    );
    if is_stopped {
        transfer_stop.stop();
    }
    let (mut frame_reader, frame_writer) = sender_connection.split();
    let mut reported_held_byte_counts = Vec::new();
    let send_result = send_upload(
        &mut frame_reader,
        frame_writer,
        TransferId::from_bytes([7; 32]),
        upload_inventory,
        None,
        &transfer_stop,
        |held_byte_count| reported_held_byte_counts.push(held_byte_count),
    );
    transfer_stop.clear_attempt_connection();
    drop(frame_reader);
    let received_upload = receiver_thread.join().expect("the receiver thread ends");
    (send_result, reported_held_byte_counts, received_upload)
}

/// A drop of one file holding `file_bytes`, written under `drop_root`.
fn build_single_file_inventory(drop_root: &Path, file_bytes: &[u8]) -> TransferInventory {
    let file_path = drop_root.join("shot.png");
    std::fs::write(&file_path, file_bytes).expect("write shot.png");
    build_transfer_inventory(
        &[file_path],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed")
}

#[test]
fn a_fresh_upload_sends_every_byte_in_chunks_and_hands_back_the_final_paths() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let big_bytes = build_test_file_bytes(2 * MAX_TRANSFER_CHUNK_BYTE_COUNT + 5, 1);
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir(&docs_folder).expect("make docs");
    std::fs::write(docs_folder.join("empty.txt"), b"").expect("write empty.txt");
    let big_path = drop_root.path().join("big.bin");
    std::fs::write(&big_path, &big_bytes).expect("write big.bin");
    let upload_inventory = build_transfer_inventory(
        &[big_path, docs_folder],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed");

    let (send_result, reported_held_byte_counts, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, build_fresh_receiver_script(3), false);

    assert_eq!(
        send_result,
        Ok(vec!["/home/user/uploads/x/shot.png".to_string()])
    );
    assert_eq!(
        received_upload.transfer_entries,
        upload_inventory.list_transfer_entries()
    );
    assert_eq!(
        received_upload.chunk_rows,
        vec![
            (0, 0, MAX_TRANSFER_CHUNK_BYTE_COUNT, false),
            (
                0,
                MAX_TRANSFER_CHUNK_BYTE_COUNT as u64,
                MAX_TRANSFER_CHUNK_BYTE_COUNT,
                false
            ),
            (0, 2 * MAX_TRANSFER_CHUNK_BYTE_COUNT as u64, 5, true),
        ]
    );
    assert_eq!(received_upload.received_bytes_by_entry[&0], big_bytes);
    assert_eq!(
        received_upload.entry_done_rows,
        vec![(0, compute_sha256(&big_bytes)), (2, compute_sha256(b""))]
    );
    let big_byte_count = big_bytes.len() as u64;
    assert_eq!(
        reported_held_byte_counts,
        vec![
            0,
            MAX_TRANSFER_CHUNK_BYTE_COUNT as u64,
            2 * MAX_TRANSFER_CHUNK_BYTE_COUNT as u64,
            big_byte_count
        ]
    );
}

#[test]
fn held_bytes_go_up_as_one_file_and_a_name_that_is_no_file_name_is_refused() {
    let file_bytes = build_test_file_bytes(MAX_TRANSFER_CHUNK_BYTE_COUNT + 3, 4);
    let upload_inventory =
        build_held_bytes_inventory("clipboard-20261127T100000Z.png", file_bytes.clone())
            .expect("a plain file name");

    let (send_result, _, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, build_fresh_receiver_script(1), false);

    assert_eq!(
        send_result,
        Ok(vec!["/home/user/uploads/x/shot.png".to_string()])
    );
    assert_eq!(
        received_upload.transfer_entries,
        vec![TransferEntry {
            relative_path: "clipboard-20261127T100000Z.png".to_string(),
            entry_kind: TransferEntryKind::File,
            byte_count: file_bytes.len() as u64,
            is_owner_executable: false,
            modified_unix_ms: None,
        }]
    );
    assert_eq!(received_upload.received_bytes_by_entry[&0], file_bytes);
    assert_eq!(
        received_upload.entry_done_rows,
        vec![(0, compute_sha256(&file_bytes))]
    );
    assert_eq!(
        build_held_bytes_inventory("..", Vec::new()).map(|_| ()),
        Err(TransferInventoryError::PathRefused {
            relative_path: "..".to_string(),
            path_error: RelativePathError::DotComponent,
        })
    );
    assert_eq!(
        build_held_bytes_inventory("a/b", Vec::new()).map(|_| ()),
        Err(TransferInventoryError::InvalidEntries {
            entry_error: TransferEntryError::ParentNotListed { entry_index: 0 },
        })
    );
}

#[test]
fn a_resumed_upload_hashes_the_held_bytes_and_sends_from_the_held_count() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let file_bytes = build_test_file_bytes(MAX_TRANSFER_CHUNK_BYTE_COUNT + 100, 2);
    let upload_inventory = build_single_file_inventory(drop_root.path(), &file_bytes);
    let held_byte_count = MAX_TRANSFER_CHUNK_BYTE_COUNT as u64 + 40;
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.open_answer = IpcResult::UploadOpened {
        held_byte_count_by_entry: vec![held_byte_count],
    };

    let (send_result, reported_held_byte_counts, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Ok(vec!["/home/user/uploads/x/shot.png".to_string()])
    );
    assert_eq!(
        received_upload.chunk_rows,
        vec![(0, held_byte_count, 60, true)]
    );
    assert_eq!(
        received_upload.received_bytes_by_entry[&0],
        file_bytes[held_byte_count as usize..]
    );
    assert_eq!(
        received_upload.entry_done_rows,
        vec![(0, compute_sha256(&file_bytes))]
    );
    assert_eq!(
        reported_held_byte_counts,
        vec![held_byte_count, file_bytes.len() as u64]
    );
}

#[test]
fn a_fully_held_file_sends_no_chunk_and_only_its_entry_done() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let file_bytes = build_test_file_bytes(300, 3);
    let upload_inventory = build_single_file_inventory(drop_root.path(), &file_bytes);
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.open_answer = IpcResult::UploadOpened {
        held_byte_count_by_entry: vec![300],
    };

    let (send_result, _, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Ok(vec!["/home/user/uploads/x/shot.png".to_string()])
    );
    assert_eq!(received_upload.chunk_rows, Vec::new());
    assert_eq!(
        received_upload.entry_done_rows,
        vec![(0, compute_sha256(&file_bytes))]
    );
}

#[test]
fn a_restarted_file_is_sent_again_from_byte_zero() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let file_bytes = build_test_file_bytes(500, 4);
    let upload_inventory = build_single_file_inventory(drop_root.path(), &file_bytes);
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.restarted_entry_index = Some(0);

    let (send_result, reported_held_byte_counts, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Ok(vec!["/home/user/uploads/x/shot.png".to_string()])
    );
    assert_eq!(
        received_upload.chunk_rows,
        vec![(0, 0, 500, true), (0, 0, 500, true)]
    );
    assert_eq!(received_upload.received_bytes_by_entry[&0], file_bytes);
    assert_eq!(reported_held_byte_counts, vec![0, 500, 0, 500]);
}

#[test]
fn a_refused_upload_hands_back_the_refusal() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let upload_inventory = build_single_file_inventory(drop_root.path(), b"x");
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.open_answer = IpcResult::UploadRefused {
        upload_refusal: UploadRefusal::EntriesChanged,
    };

    let (send_result, reported_held_byte_counts, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Err(UploadSendError::Refused {
            upload_refusal: UploadRefusal::EntriesChanged,
        })
    );
    assert_eq!(reported_held_byte_counts, Vec::<u64>::new());
    assert_eq!(received_upload.chunk_rows, Vec::new());
}

#[test]
fn an_upload_that_finished_before_hands_back_its_paths_and_sends_no_byte() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let upload_inventory = build_single_file_inventory(drop_root.path(), b"abc");
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.open_answer = IpcResult::UploadAlreadyFinished {
        remote_paths: vec!["/home/user/uploads/y/shot.png".to_string()],
    };

    let (send_result, reported_held_byte_counts, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Ok(vec!["/home/user/uploads/y/shot.png".to_string()])
    );
    assert_eq!(reported_held_byte_counts, vec![3]);
    assert_eq!(received_upload.chunk_rows, Vec::new());
    assert_eq!(received_upload.entry_done_rows, Vec::new());
}

#[test]
fn held_counts_that_do_not_fit_the_file_list_end_the_upload_before_any_byte() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let upload_inventory = build_single_file_inventory(drop_root.path(), b"abc");
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.open_answer = IpcResult::UploadOpened {
        held_byte_count_by_entry: vec![4],
    };

    let (send_result, _, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Err(UploadSendError::Sending(TransferSendError::Failed {
            transfer_failure: TransferFailure::MalformedFrame {
                error_detail: "the session named held byte counts that do not fit the file list"
                    .to_string(),
            },
        }))
    );
    assert_eq!(received_upload.chunk_rows, Vec::new());
}

#[test]
fn the_sender_waits_once_sixteen_chunks_are_unanswered() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let file_bytes = build_test_file_bytes(20 * MAX_TRANSFER_CHUNK_BYTE_COUNT, 5);
    let upload_inventory = build_single_file_inventory(drop_root.path(), &file_bytes);
    let mut receiver_script = build_fresh_receiver_script(1);
    receiver_script.failing_after_chunk_count = Some(MAX_UNANSWERED_CHUNK_COUNT);

    let (send_result, _, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, receiver_script, false);

    assert_eq!(
        send_result,
        Err(UploadSendError::Sending(TransferSendError::Failed {
            transfer_failure: TransferFailure::WriteFailed {
                error_detail: "disk full".to_string(),
            },
        }))
    );
    assert_eq!(received_upload.chunk_rows.len(), MAX_UNANSWERED_CHUNK_COUNT);
}

#[test]
fn a_stop_before_the_upload_ends_its_connection_before_the_open_request_goes_out() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let upload_inventory = build_single_file_inventory(drop_root.path(), b"abc");

    let (send_result, _, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, build_fresh_receiver_script(1), true);

    assert_eq!(
        send_result,
        Err(UploadSendError::Sending(TransferSendError::Stopped))
    );
    assert_eq!(received_upload, ReceivedUpload::default());
}

#[test]
fn a_stop_while_the_sender_waits_for_the_open_answer_gives_stopped() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let upload_inventory = build_single_file_inventory(drop_root.path(), b"abc");
    let (sender_connection, mut receiver_connection) = connect_test_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_connection_closer(
        sender_connection
            .create_connection_closer()
            .expect("take the connection closer"),
    );
    let (mut frame_reader, frame_writer) = sender_connection.split();

    let send_result = std::thread::scope(|thread_scope| {
        thread_scope.spawn(|| {
            let _: IncomingRequest = receiver_connection.recv().expect("read the OpenUpload");
            transfer_stop.stop();
        });
        send_upload(
            &mut frame_reader,
            frame_writer,
            TransferId::from_bytes([7; 32]),
            &upload_inventory,
            None,
            &transfer_stop,
            |_| {},
        )
    });

    assert_eq!(
        send_result,
        Err(UploadSendError::Sending(TransferSendError::Stopped))
    );
}

#[test]
fn a_file_that_shrinks_or_grows_after_the_drop_ends_the_upload_as_changed() {
    for changed_byte_count in [2_u64, 4] {
        let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
        let upload_inventory = build_single_file_inventory(drop_root.path(), b"abc");
        File::options()
            .write(true)
            .open(drop_root.path().join("shot.png"))
            .expect("open shot.png")
            .set_len(changed_byte_count)
            .expect("change its size");

        let (send_result, _, received_upload) = run_upload_against_fake_receiver(
            &upload_inventory,
            build_fresh_receiver_script(1),
            false,
        );

        assert_eq!(
            send_result,
            Err(UploadSendError::Sending(TransferSendError::SourceChanged {
                relative_path: "shot.png".to_string(),
            })),
            "a file of {changed_byte_count} bytes"
        );
        assert_eq!(received_upload.entry_done_rows, Vec::new());
        assert_eq!(
            received_upload.send_failures,
            vec![TransferFailure::SourceChanged {
                relative_path: "shot.png".to_string(),
            }]
        );
    }
}

#[test]
fn a_file_inside_a_dropped_folder_that_vanished_cannot_be_read() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir(&docs_folder).expect("make docs");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");
    let upload_inventory = build_transfer_inventory(
        std::slice::from_ref(&docs_folder),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed");
    std::fs::remove_file(docs_folder.join("a.txt")).expect("delete a.txt");

    let (send_result, _, received_upload) =
        run_upload_against_fake_receiver(&upload_inventory, build_fresh_receiver_script(2), false);

    let Err(UploadSendError::Sending(TransferSendError::SourceUnreadable {
        relative_path,
        error_detail,
    })) = send_result
    else {
        panic!("expected an unreadable file, got {send_result:?}");
    };
    assert_eq!(relative_path, "docs/a.txt");
    assert_eq!(
        received_upload.send_failures,
        vec![TransferFailure::SourceUnreadable {
            relative_path,
            error_detail
        }]
    );
}
