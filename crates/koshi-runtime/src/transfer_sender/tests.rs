//! Tests for the held prefixes a resumed download keeps, and for the
//! receiver failure a sender reads after a write fails.

use sha2::Digest;

use super::*;
use crate::transfer_inventory::{build_held_bytes_inventory, build_transfer_inventory};

/// The prefix of `relative_path` whose bytes are `prefix_bytes`.
fn build_held_prefix(relative_path: &str, prefix_bytes: &[u8]) -> HeldPrefix {
    HeldPrefix {
        relative_path: relative_path.to_string(),
        held_byte_count: prefix_bytes.len() as u64,
        prefix_sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(prefix_bytes)),
    }
}

#[test]
fn a_held_prefix_counts_only_when_its_bytes_match_the_file() {
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"report".to_vec()).expect("an inventory");

    let cases: [(Vec<HeldPrefix>, Vec<u64>); 6] = [
        (vec![build_held_prefix("report.pdf", b"rep")], vec![3]),
        (vec![build_held_prefix("report.pdf", b"report")], vec![6]),
        (vec![build_held_prefix("report.pdf", b"")], vec![0]),
        (vec![build_held_prefix("report.pdf", b"xyz")], vec![0]),
        (vec![build_held_prefix("report.pdf", b"report!")], vec![0]),
        (vec![build_held_prefix("other.pdf", b"rep")], vec![0]),
    ];
    for (held_prefixes, expected_held_byte_counts) in cases {
        assert_eq!(
            compute_held_byte_count_by_entry(&transfer_inventory, &held_prefixes),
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
    let transfer_inventory =
        build_transfer_inventory(std::slice::from_ref(&docs_folder), &AtomicBool::new(false))
            .expect("an inventory");
    std::fs::write(docs_folder.join("a.txt"), b"ab").expect("shrink a.txt");

    assert_eq!(
        compute_held_byte_count_by_entry(
            &transfer_inventory,
            &[
                build_held_prefix("docs", b""),
                build_held_prefix("docs/a.txt", b"abc"),
            ],
        ),
        vec![0, 0]
    );
    std::fs::write(docs_folder.join("a.txt"), b"abcdef").expect("restore a.txt");
    assert_eq!(
        compute_held_byte_count_by_entry(
            &transfer_inventory,
            &[build_held_prefix("docs/a.txt", b"abc")],
        ),
        vec![0, 3]
    );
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
        |_| {},
    );

    assert_eq!(
        send_result,
        Err(TransferSendError::Failed {
            transfer_failure: TransferFailure::NoDownloadFolder
        })
    );
}
