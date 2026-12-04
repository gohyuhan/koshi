//! Tests for the pure steps of the download requests: the walk of the offered
//! paths, the held byte counts an `OpenDownload` may name, the failure an
//! offer ends with when its paths changed, how a sending result ends a
//! download, and a stop that ends a download whose chunk write waits.

use std::io::Read as _;
use std::time::{Duration, Instant};

use koshi_ipc::transfer::MAX_TRANSFER_CHUNK_BYTE_COUNT;

use super::*;
use crate::transfer_inventory::build_held_bytes_inventory;

/// A folder holding `report.pdf` (6 bytes) and the folder `docs` with
/// `a.txt` (1 byte), and the absolute paths of `report.pdf` and `docs`.
fn create_offered_paths() -> (tempfile::TempDir, Vec<String>) {
    let source_folder = tempfile::tempdir().expect("a temporary folder");
    std::fs::write(source_folder.path().join("report.pdf"), b"report").expect("write report.pdf");
    std::fs::create_dir(source_folder.path().join("docs")).expect("make docs");
    std::fs::write(source_folder.path().join("docs").join("a.txt"), b"a").expect("write a.txt");
    let source_paths = ["report.pdf", "docs"]
        .iter()
        .map(|name| source_folder.path().join(name).display().to_string())
        .collect();
    (source_folder, source_paths)
}

#[test]
fn walk_offered_paths_names_the_first_entry_and_counts_each_named_path() {
    let (_source_folder, source_paths) = create_offered_paths();

    let (transfer_inventory, offer_summary) =
        walk_offered_paths(&source_paths, &WorkProgress::default()).expect("the paths walk");

    assert_eq!(
        offer_summary,
        DownloadOfferSummary {
            first_entry_name: "report.pdf".to_string(),
            top_level_entry_count: 2,
            total_byte_count: 7,
        }
    );
    assert_eq!(transfer_inventory.list_transfer_entries().len(), 3);
}

#[test]
fn walk_offered_paths_refuses_a_relative_path_and_no_path() {
    assert_eq!(
        walk_offered_paths(&["docs/report.pdf".to_string()], &WorkProgress::default()).map(|_| ()),
        Err(DownloadPathsError::NotAbsolute {
            source_path: "docs/report.pdf".to_string(),
        })
    );
    assert_eq!(
        walk_offered_paths(&[], &WorkProgress::default()).map(|_| ()),
        Err(DownloadPathsError::Walk(
            TransferInventoryError::InvalidEntries {
                entry_error: koshi_ipc::transfer::TransferEntryError::NoEntries,
            }
        ))
    );
}

#[test]
fn validate_held_byte_counts_takes_empty_as_zero_and_refuses_counts_that_do_not_fit() {
    let (_source_folder, source_paths) = create_offered_paths();
    let (transfer_inventory, _) =
        walk_offered_paths(&source_paths, &WorkProgress::default()).expect("the paths walk");
    let file_or_folder_counts: Vec<(TransferEntryKind, u64)> = transfer_inventory
        .list_transfer_entries()
        .iter()
        .map(|transfer_entry| (transfer_entry.entry_kind, transfer_entry.byte_count))
        .collect();
    assert_eq!(
        file_or_folder_counts,
        vec![
            (TransferEntryKind::File, 6),
            (TransferEntryKind::Folder, 0),
            (TransferEntryKind::File, 1),
        ]
    );

    assert_eq!(
        validate_held_byte_counts(&transfer_inventory, Vec::new()),
        Some(vec![0, 0, 0])
    );
    assert_eq!(
        validate_held_byte_counts(&transfer_inventory, vec![6, 0, 1]),
        Some(vec![6, 0, 1])
    );
    for refused_counts in [vec![7, 0, 0], vec![0, 1, 0], vec![0, 0], vec![0, 0, 0, 0]] {
        assert_eq!(
            validate_held_byte_counts(&transfer_inventory, refused_counts.clone()),
            None,
            "{refused_counts:?}"
        );
    }
}

#[test]
fn compute_changed_paths_failure_names_the_path_the_error_names() {
    let source_paths = vec!["/home/user/report.pdf".to_string()];

    assert_eq!(
        DownloadPathsError::Walk(TransferInventoryError::Unreadable {
            local_path: "/home/user/report.pdf".to_string(),
            error_detail: "Permission denied (os error 13)".to_string(),
        })
        .compute_changed_paths_failure(&source_paths),
        TransferFailure::SourceUnreadable {
            relative_path: "/home/user/report.pdf".to_string(),
            error_detail: "Permission denied (os error 13)".to_string(),
        }
    );
    assert_eq!(
        DownloadPathsError::Walk(TransferInventoryError::NotFileOrFolder {
            local_path: "/home/user/report.pdf".to_string(),
        })
        .compute_changed_paths_failure(&source_paths),
        TransferFailure::SourceChanged {
            relative_path: "/home/user/report.pdf".to_string(),
        }
    );
    assert_eq!(
        DownloadPathsError::Walk(TransferInventoryError::TooManyEntries)
            .compute_changed_paths_failure(&source_paths),
        TransferFailure::SourceChanged {
            relative_path: "/home/user/report.pdf".to_string(),
        }
    );
}

#[test]
fn compute_download_transfer_end_maps_each_sending_result() {
    let source_changed = TransferFailure::SourceChanged {
        relative_path: "report.pdf".to_string(),
    };
    let cases = [
        (
            Ok(FinishedTransfer::Download {
                saved_names: vec!["report (2).pdf".to_string()],
            }),
            DownloadTransferEnd::Saved {
                saved_names: vec!["report (2).pdf".to_string()],
            },
        ),
        (
            Ok(FinishedTransfer::Upload {
                remote_paths: vec!["/home/user/uploads/report.pdf".to_string()],
            }),
            DownloadTransferEnd::Failed {
                transfer_failure: TransferFailure::MalformedFrame {
                    error_detail: "an upload's finish frame ended a download".to_string(),
                },
            },
        ),
        (
            Err(TransferSendError::Failed {
                transfer_failure: TransferFailure::HashMismatch { entry_index: 0 },
            }),
            DownloadTransferEnd::Failed {
                transfer_failure: TransferFailure::HashMismatch { entry_index: 0 },
            },
        ),
        (
            Err(TransferSendError::SourceChanged {
                relative_path: "report.pdf".to_string(),
            }),
            DownloadTransferEnd::Failed {
                transfer_failure: source_changed,
            },
        ),
        (
            Err(TransferSendError::SourceUnreadable {
                relative_path: "report.pdf".to_string(),
                error_detail: "Permission denied (os error 13)".to_string(),
            }),
            DownloadTransferEnd::Failed {
                transfer_failure: TransferFailure::SourceUnreadable {
                    relative_path: "report.pdf".to_string(),
                    error_detail: "Permission denied (os error 13)".to_string(),
                },
            },
        ),
        (
            Err(TransferSendError::LinkEnded {
                error_detail: "the peer disconnected".to_string(),
            }),
            DownloadTransferEnd::LinkEnded,
        ),
        (
            Err(TransferSendError::Stopped),
            DownloadTransferEnd::Stopped,
        ),
    ];
    for (send_result, expected_end) in cases {
        assert_eq!(compute_download_transfer_end(send_result), expected_end);
    }
}

#[test]
fn stopping_an_offer_while_its_chunk_write_waits_ends_the_download_at_once() {
    // 4 MiB, nothing held. The receiver reads the first 4 bytes of the first
    // chunk frame, then reads nothing more.
    let (session_connection, receiver_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let intake = Arc::new(Intake::default());
    let served_connection = intake
        .accept_connection(&session_connection)
        .expect("the intake takes it");
    let transfer_stop = Arc::new(TransferStop::default());
    transfer_stop.register_attempt_connection_closer(served_connection.connection_closer.clone());
    let opened_transfer = OpenedTransfer {
        download_id: TransferId::from_bytes([7; 32]),
        transfer_inventory: Arc::new(
            build_held_bytes_inventory("disk.img", vec![7; 4 * MAX_TRANSFER_CHUNK_BYTE_COUNT])
                .expect("an inventory"),
        ),
        held_byte_count_by_entry: vec![0],
        transfer_stop: Arc::clone(&transfer_stop),
        offer_binding: None,
    };
    let (mut frame_reader, mut frame_writer) = session_connection.split();
    frame_reader.set_idle_timeout(Some(Duration::from_secs(10)));
    frame_writer.set_idle_timeout(Some(Duration::from_secs(10)));
    let (mut receiver_reader, _receiver_writer) = receiver_connection.split_raw();
    let (inbox_sender, _inbox_receiver) = mpsc::channel();

    let send_started_at = Instant::now();
    std::thread::scope(|thread_scope| {
        thread_scope.spawn(|| {
            let mut frame_head_bytes = [0u8; 4];
            receiver_reader
                .read_exact(&mut frame_head_bytes)
                .expect("the first chunk frame starts");
            transfer_stop.stop();
        });
        send_download(
            frame_reader,
            frame_writer,
            &served_connection,
            opened_transfer,
            None,
            &inbox_sender,
            &WorkProgress::default(),
        );
    });
    let send_duration = send_started_at.elapsed();

    assert!(
        send_duration < Duration::from_secs(5),
        "the download returned after {send_duration:?}"
    );
}
