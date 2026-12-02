//! Tests for the session's side of an upload: opening and resuming a staging
//! folder, receiving chunks, checking each file's SHA-256, and the move to the
//! final folder.

use super::*;

use std::thread::JoinHandle;

use koshi_core::utc_time::parse_utc_basic_stamp;
use std::time::Duration;

use koshi_ipc::transfer::{
    build_transfer_chunk_frame_head, decode_transfer_chunk_frame, Sha256Digest, TransferEntryError,
    TransferSenderFrame,
};
use koshi_ipc::transport::{FrameReader, FrameWriter};
use koshi_test_support::fixtures::connect_test_socket_pair;
use sha2::Digest;
use tempfile::TempDir;

/// The credential every test upload opens with, unless a test names another.
const TEST_UPLOAD_CREDENTIAL: &str = "uid:5000";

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

/// An upload of `transfer_entries` under the id of 32 bytes `7`, whose total is
/// the sum of the entries' byte counts.
fn build_upload_request(transfer_entries: Vec<TransferEntry>) -> UploadRequest {
    let total_byte_count = transfer_entries
        .iter()
        .map(|transfer_entry| transfer_entry.byte_count)
        .sum();
    UploadRequest {
        upload_id: TransferId::from_bytes([7; 32]),
        transfer_entries,
        total_byte_count,
    }
}

/// The SHA-256 of `file_bytes`.
fn compute_test_sha256(file_bytes: &[u8]) -> Sha256Digest {
    let mut hasher = sha2::Sha256::new();
    hasher.update(file_bytes);
    Sha256Digest::from_hasher(hasher)
}

/// The refusal `open_upload` gives, panicking when it opens the upload.
fn open_upload_refusal(
    upload_request: &UploadRequest,
    upload_credential: &str,
    uploads_directory: &Path,
) -> UploadRefusal {
    match open_upload(
        upload_request,
        upload_credential,
        uploads_directory,
        &WorkProgress::default(),
    ) {
        Ok(_) => panic!("the upload opened"),
        Err(upload_refusal) => upload_refusal,
    }
}

/// The staging folder `open_upload` opens, panicking when it refuses the
/// upload or reports it finished.
fn open_staging_upload(
    upload_request: &UploadRequest,
    upload_credential: &str,
    uploads_directory: &Path,
) -> OpenedUpload {
    match open_upload(
        upload_request,
        upload_credential,
        uploads_directory,
        &WorkProgress::default(),
    ) {
        Ok(UploadOpening::Opened(opened_upload)) => opened_upload,
        Ok(UploadOpening::AlreadyFinished { remote_paths }) => {
            panic!("the upload finished before: {remote_paths:?}")
        }
        Err(upload_refusal) => panic!("the upload was refused: {upload_refusal:?}"),
    }
}

/// The names in `directory`, sorted.
fn list_directory_names(directory: &Path) -> Vec<String> {
    let mut directory_names: Vec<String> = std::fs::read_dir(directory)
        .expect("read the folder")
        .map(|directory_entry| {
            directory_entry
                .expect("read a folder entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    directory_names.sort();
    directory_names
}

/// Open `upload_request` in `uploads_directory` under
/// [`TEST_UPLOAD_CREDENTIAL`], and receive it on a thread. Hands back the
/// sender's halves of the connection and the receiving thread.
fn start_receiving_upload(
    upload_request: &UploadRequest,
    uploads_directory: &Path,
) -> (FrameReader, FrameWriter, JoinHandle<UploadOutcome>) {
    let opened_upload =
        open_staging_upload(upload_request, TEST_UPLOAD_CREDENTIAL, uploads_directory);
    let (sender_connection, receiver_connection) = connect_test_socket_pair();
    let thread_upload_request = upload_request.clone();
    let thread_uploads_directory = uploads_directory.to_path_buf();
    let receiving_thread = std::thread::spawn(move || {
        let (receiver_reader, receiver_writer) = receiver_connection.split();
        receive_upload(
            receiver_reader,
            receiver_writer,
            &thread_upload_request,
            &thread_uploads_directory,
            opened_upload,
            &WorkProgress::default(),
        )
    });
    let (frame_reader, frame_writer) = sender_connection.split();
    (frame_reader, frame_writer, receiving_thread)
}

/// Send `chunk_bytes` as the chunk of entry `entry_index` at `byte_offset`.
fn send_test_chunk(
    frame_writer: &mut FrameWriter,
    entry_index: u32,
    byte_offset: u64,
    is_last_chunk: bool,
    chunk_bytes: &[u8],
) {
    frame_writer
        .send_binary_with_head(
            &build_transfer_chunk_frame_head(entry_index, byte_offset, is_last_chunk),
            chunk_bytes,
        )
        .expect("send the chunk");
}

/// Send the whole of `file_bytes` as entry `entry_index` in one last chunk,
/// read its `ChunkTaken`, and send its `EntryDone` with the SHA-256 of
/// `file_bytes`.
fn send_whole_test_file(
    frame_reader: &mut FrameReader,
    frame_writer: &mut FrameWriter,
    entry_index: u32,
    file_bytes: &[u8],
) {
    send_test_chunk(frame_writer, entry_index, 0, true, file_bytes);
    assert_eq!(
        frame_reader
            .recv::<TransferReceiverFrame>()
            .expect("read the answer"),
        TransferReceiverFrame::ChunkTaken {
            entry_index,
            held_byte_count: file_bytes.len() as u64,
        }
    );
    frame_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index,
            sha256: compute_test_sha256(file_bytes),
        })
        .expect("send the entry end");
}

/// Read the next frame, which must be `TransferFailed` with
/// `expected_failure`, and join the receiving thread, which must end with the
/// same failure.
fn expect_upload_failure(
    frame_reader: &mut FrameReader,
    receiving_thread: JoinHandle<UploadOutcome>,
    expected_failure: TransferFailure,
) {
    assert_eq!(
        frame_reader
            .recv::<TransferReceiverFrame>()
            .expect("read the answer"),
        TransferReceiverFrame::TransferFailed {
            transfer_failure: expected_failure.clone(),
        }
    );
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Failed(expected_failure)
    );
}

/// The one finished upload folder in `uploads_directory`, after a check that
/// its name is `<arrival stamp>-07070707` and that only the record of the
/// upload of id 32 bytes `7` sits beside it.
fn find_finished_upload_directory(uploads_directory: &Path) -> PathBuf {
    let directory_names = list_directory_names(uploads_directory);
    assert_eq!(directory_names.len(), 2, "{directory_names:?}");
    assert_eq!(
        directory_names[0],
        format_staging_record_name(TransferId::from_bytes([7; 32]))
    );
    let finished_name = &directory_names[1];
    assert_eq!(finished_name.len(), 25, "{finished_name}");
    assert!(
        parse_utc_basic_stamp(&finished_name[..16]).is_some(),
        "{finished_name}"
    );
    assert_eq!(&finished_name[16..], "-07070707");
    uploads_directory.join(finished_name)
}

#[test]
fn a_fresh_upload_writes_each_file_and_moves_the_folder_to_its_final_name() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![
        build_folder_entry("Docs"),
        build_file_entry("Docs/a.txt", 5),
        build_file_entry("shot.png", 3),
    ]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_whole_test_file(&mut frame_reader, &mut frame_writer, 1, b"hello");
    send_whole_test_file(&mut frame_reader, &mut frame_writer, 2, b"png");

    let finished_answer = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );
    let finished_directory = find_finished_upload_directory(&uploads_directory);
    assert_eq!(
        finished_answer,
        TransferReceiverFrame::UploadFinished {
            remote_paths: vec![
                finished_directory
                    .join("Docs")
                    .to_string_lossy()
                    .into_owned(),
                finished_directory
                    .join("shot.png")
                    .to_string_lossy()
                    .into_owned(),
            ],
        }
    );
    assert_eq!(
        std::fs::read(finished_directory.join("Docs").join("a.txt")).expect("read a.txt"),
        b"hello"
    );
    assert_eq!(
        std::fs::read(finished_directory.join("shot.png")).expect("read shot.png"),
        b"png"
    );
}

#[test]
fn an_upload_of_only_folders_finishes_without_a_chunk() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_folder_entry("Empty")]);
    let (mut frame_reader, _frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    let finished_answer = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );
    let finished_directory = find_finished_upload_directory(&uploads_directory);
    assert_eq!(
        finished_answer,
        TransferReceiverFrame::UploadFinished {
            remote_paths: vec![finished_directory
                .join("Empty")
                .to_string_lossy()
                .into_owned()],
        }
    );
    assert!(finished_directory.join("Empty").is_dir());
}

#[test]
fn a_resumed_upload_hands_back_the_bytes_each_file_holds_and_finishes_from_there() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 5)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);
    send_test_chunk(&mut frame_writer, 0, 0, false, b"he");
    assert_eq!(
        frame_reader
            .recv::<TransferReceiverFrame>()
            .expect("read the answer"),
        TransferReceiverFrame::ChunkTaken {
            entry_index: 0,
            held_byte_count: 2,
        }
    );
    drop(frame_writer);
    drop(frame_reader);
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Disconnected
    );

    let reopened_upload =
        open_staging_upload(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory);
    assert_eq!(reopened_upload.list_held_byte_counts(), &[2]);
    drop(reopened_upload);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);
    send_test_chunk(&mut frame_writer, 0, 2, true, b"llo");
    assert_eq!(
        frame_reader
            .recv::<TransferReceiverFrame>()
            .expect("read the answer"),
        TransferReceiverFrame::ChunkTaken {
            entry_index: 0,
            held_byte_count: 5,
        }
    );
    frame_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index: 0,
            sha256: compute_test_sha256(b"hello"),
        })
        .expect("send the entry end");
    let _finished_answer = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );
    let finished_directory = find_finished_upload_directory(&uploads_directory);
    assert_eq!(
        std::fs::read(finished_directory.join("a.txt")).expect("read a.txt"),
        b"hello"
    );
}

#[test]
fn opening_a_fresh_upload_and_resuming_it_record_a_step_for_each_entry() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![
        build_folder_entry("docs"),
        build_file_entry("docs/a.txt", 1),
        build_file_entry("b.txt", 1),
    ]);

    for opening_number in 1..=2 {
        let work_progress = WorkProgress::default();
        let upload_opening = open_upload(
            &upload_request,
            TEST_UPLOAD_CREDENTIAL,
            &uploads_directory,
            &work_progress,
        )
        .expect("the upload opens");
        let UploadOpening::Opened(opened_upload) = upload_opening else {
            panic!("opening {opening_number} did not open the staging folder");
        };
        assert_eq!(
            work_progress.get_finished_step_count(),
            3,
            "opening {opening_number}"
        );
        drop(opened_upload);
    }
}

#[test]
fn a_resume_empties_a_staged_file_longer_than_its_entry() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    drop(open_staging_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
    ));
    let staged_path = uploads_directory
        .join(format!(".staging-{}", upload_request.upload_id))
        .join("a.txt");
    std::fs::write(&staged_path, b"too long").expect("write the staged file");

    let reopened_upload =
        open_staging_upload(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory);

    assert_eq!(reopened_upload.list_held_byte_counts(), &[0]);
    assert_eq!(
        std::fs::read(&staged_path).expect("read the staged file"),
        b""
    );
}

#[test]
fn a_record_that_does_not_read_starts_the_upload_again() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    drop(open_staging_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
    ));
    let staging_name = format!(".staging-{}", upload_request.upload_id);
    std::fs::write(uploads_directory.join(&staging_name).join("a.txt"), b"x")
        .expect("write the staged file");
    std::fs::write(
        uploads_directory.join(format!("{staging_name}.record")),
        b"{",
    )
    .expect("damage the record");

    let reopened_upload =
        open_staging_upload(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory);

    assert_eq!(reopened_upload.list_held_byte_counts(), &[0]);
    assert_eq!(
        std::fs::read(uploads_directory.join(&staging_name).join("a.txt"))
            .expect("read the staged file"),
        b""
    );
}

#[test]
fn an_upload_resumed_by_another_credential_is_refused() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    drop(open_staging_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
    ));

    assert_eq!(
        open_upload_refusal(&upload_request, "uid:5001", &uploads_directory),
        UploadRefusal::CredentialMismatch
    );
}

#[test]
fn an_upload_resumed_with_another_entry_list_is_refused() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    drop(open_staging_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
    ));
    let changed_request = build_upload_request(vec![build_file_entry("a.txt", 3)]);

    assert_eq!(
        open_upload_refusal(&changed_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory),
        UploadRefusal::EntriesChanged
    );
}

#[test]
fn a_second_open_waits_for_the_connection_that_holds_the_upload_then_resumes_it() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    let held_upload =
        open_staging_upload(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory);
    let (opened_sender, opened_receiver) = std::sync::mpsc::channel();
    let thread_upload_request = upload_request.clone();
    let thread_uploads_directory = uploads_directory.clone();
    let waiting_thread = std::thread::spawn(move || {
        let held_byte_counts = open_staging_upload(
            &thread_upload_request,
            TEST_UPLOAD_CREDENTIAL,
            &thread_uploads_directory,
        )
        .list_held_byte_counts()
        .to_vec();
        opened_sender
            .send(held_byte_counts)
            .expect("report the open");
    });

    assert_eq!(
        opened_receiver.recv_timeout(Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    drop(held_upload);
    assert_eq!(
        opened_receiver.recv().expect("the second open returns"),
        vec![0]
    );
    waiting_thread.join().expect("the waiting thread ends");
}

#[test]
fn an_open_that_waited_for_a_record_deleted_meanwhile_opens_a_new_record() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    std::fs::create_dir(&uploads_directory).expect("make the uploads folder");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    let record_path = uploads_directory.join(format_staging_record_name(upload_request.upload_id));
    let mut deleted_record = lock_upload_record(&record_path).expect("lock the record");
    let other_staging_record = UploadRecord::Staging(StagingRecord {
        upload_credential: "uid:5001".to_string(),
        transfer_entries: upload_request.transfer_entries.clone(),
        staged_relative_paths: vec!["a.txt".to_string()],
    });
    write_upload_record(&mut deleted_record, &other_staging_record).expect("write the record");
    let thread_upload_request = upload_request.clone();
    let thread_uploads_directory = uploads_directory.clone();
    let waiting_thread = std::thread::spawn(move || {
        open_staging_upload(
            &thread_upload_request,
            TEST_UPLOAD_CREDENTIAL,
            &thread_uploads_directory,
        )
        .list_held_byte_counts()
        .to_vec()
    });
    std::thread::sleep(Duration::from_millis(200));

    delete_upload_record(deleted_record, &record_path).expect("delete the record");

    assert_eq!(
        waiting_thread.join().expect("the waiting thread ends"),
        vec![0]
    );
    let record_bytes = std::fs::read(&record_path).expect("read the new record");
    let Some(UploadRecord::Staging(staging_record)) = parse_upload_record(&record_bytes) else {
        panic!("{}", String::from_utf8_lossy(&record_bytes));
    };
    assert_eq!(staging_record.upload_credential, TEST_UPLOAD_CREDENTIAL);
}

#[test]
fn a_finished_upload_opened_again_hands_back_its_final_paths() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);
    send_whole_test_file(&mut frame_reader, &mut frame_writer, 0, b"hi");
    let finished_frame = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );
    let finished_directory = find_finished_upload_directory(&uploads_directory);
    let finished_paths = vec![finished_directory
        .join("a.txt")
        .to_string_lossy()
        .into_owned()];
    assert_eq!(
        finished_frame,
        TransferReceiverFrame::UploadFinished {
            remote_paths: finished_paths.clone(),
        }
    );

    let Ok(UploadOpening::AlreadyFinished { remote_paths }) = open_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
        &WorkProgress::default(),
    ) else {
        panic!("the finished upload opened as another state");
    };
    assert_eq!(remote_paths, finished_paths);
    assert_eq!(
        open_upload_refusal(&upload_request, "uid:5001", &uploads_directory),
        UploadRefusal::CredentialMismatch
    );
    let changed_request = build_upload_request(vec![build_file_entry("a.txt", 3)]);
    assert_eq!(
        open_upload_refusal(&changed_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory),
        UploadRefusal::EntriesChanged
    );
    assert_eq!(
        find_finished_folder_name(
            &std::fs::read(
                uploads_directory.join(format_staging_record_name(upload_request.upload_id))
            )
            .expect("read the record")
        ),
        finished_directory
            .file_name()
            .map(|finished_name| finished_name.to_string_lossy().into_owned())
    );
}

#[test]
fn a_finished_record_whose_folder_keeps_the_staging_name_moves_it_and_reports_it_finished() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    drop(open_staging_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
    ));
    let staging_directory =
        uploads_directory.join(format_staging_folder_name(upload_request.upload_id));
    std::fs::write(staging_directory.join("a.txt"), b"hi").expect("write the staged file");
    let finished_directory = uploads_directory.join("20261127T100000Z-07070707");
    let finished_paths = vec![finished_directory
        .join("a.txt")
        .to_string_lossy()
        .into_owned()];
    let record_path = uploads_directory.join(format_staging_record_name(upload_request.upload_id));
    let mut record_file = lock_upload_record(&record_path).expect("lock the record");
    write_upload_record(
        &mut record_file,
        &UploadRecord::Finished(FinishedRecord {
            upload_credential: TEST_UPLOAD_CREDENTIAL.to_string(),
            transfer_entries: upload_request.transfer_entries.clone(),
            finished_folder_name: "20261127T100000Z-07070707".to_string(),
            remote_paths: finished_paths.clone(),
        }),
    )
    .expect("write the finished record");
    drop(record_file);

    let Ok(UploadOpening::AlreadyFinished { remote_paths }) = open_upload(
        &upload_request,
        TEST_UPLOAD_CREDENTIAL,
        &uploads_directory,
        &WorkProgress::default(),
    ) else {
        panic!("the finished upload opened as another state");
    };

    assert_eq!(remote_paths, finished_paths);
    assert_eq!(
        std::fs::read(finished_directory.join("a.txt")).expect("read a.txt"),
        b"hi"
    );
    assert!(staging_directory.symlink_metadata().is_err());
}

#[test]
fn a_finish_whose_move_fails_writes_the_staging_record_back() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    let opened_upload =
        open_staging_upload(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory);
    let staging_record = opened_upload.staging_record.clone();
    std::fs::remove_dir_all(
        uploads_directory.join(format_staging_folder_name(upload_request.upload_id)),
    )
    .expect("remove the staging folder");

    let finish_result = finish_upload(&upload_request, &uploads_directory, opened_upload);

    assert!(
        matches!(finish_result, Err(TransferFailure::WriteFailed { .. })),
        "{finish_result:?}"
    );
    let record_bytes =
        std::fs::read(uploads_directory.join(format_staging_record_name(upload_request.upload_id)))
            .expect("read the record");
    assert_eq!(
        parse_upload_record(&record_bytes),
        Some(UploadRecord::Staging(staging_record))
    );
}

#[test]
fn an_entry_list_that_breaks_its_rules_is_refused_before_the_uploads_folder_is_made() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("Docs/a.txt", 2)]);

    assert_eq!(
        open_upload_refusal(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory),
        UploadRefusal::InvalidEntries {
            entry_error: TransferEntryError::ParentNotListed { entry_index: 0 },
        }
    );
    assert!(!uploads_directory.exists());
}

#[test]
fn a_total_that_is_not_the_sum_of_the_entries_is_refused_before_the_uploads_folder_is_made() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let mut upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    upload_request.total_byte_count = 3;

    assert_eq!(
        open_upload_refusal(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory),
        UploadRefusal::TotalByteCountMismatch {
            declared_byte_count: 3,
            entry_byte_count: 2,
        }
    );
    assert!(!uploads_directory.exists());
}

#[test]
fn an_upload_larger_than_the_free_space_is_refused_and_leaves_no_staging_folder() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("huge.bin", 1 << 62)]);

    let upload_refusal =
        open_upload_refusal(&upload_request, TEST_UPLOAD_CREDENTIAL, &uploads_directory);

    let UploadRefusal::NotEnoughSpace {
        free_byte_count,
        needed_byte_count,
    } = upload_refusal
    else {
        panic!("{upload_refusal:?}");
    };
    assert_eq!(needed_byte_count, 1 << 62);
    assert!(free_byte_count < needed_byte_count);
    assert_eq!(
        list_directory_names(&uploads_directory),
        Vec::<String>::new()
    );
}

#[test]
fn a_chunk_past_the_entry_size_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 3)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_test_chunk(&mut frame_writer, 0, 0, false, b"four");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::ByteCountExceeded {
            entry_index: 0,
            byte_count: 3,
        },
    );
}

#[test]
fn a_chunk_that_does_not_start_at_the_held_count_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 3)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_test_chunk(&mut frame_writer, 0, 1, false, b"b");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::UnexpectedByteOffset {
            entry_index: 0,
            expected_byte_offset: 0,
            received_byte_offset: 1,
        },
    );
}

#[test]
fn a_last_chunk_that_ends_before_the_entry_size_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 3)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_test_chunk(&mut frame_writer, 0, 0, true, b"ab");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::EntryIncomplete {
            entry_index: 0,
            held_byte_count: 2,
            byte_count: 3,
        },
    );
}

#[test]
fn an_entry_done_before_every_byte_arrived_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 3)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    frame_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index: 0,
            sha256: compute_test_sha256(b""),
        })
        .expect("send the entry end");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::EntryIncomplete {
            entry_index: 0,
            held_byte_count: 0,
            byte_count: 3,
        },
    );
}

#[test]
fn a_chunk_naming_a_folder_entry_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![
        build_folder_entry("Docs"),
        build_file_entry("Docs/a.txt", 1),
    ]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_test_chunk(&mut frame_writer, 0, 0, true, b"");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::InvalidEntryIndex { entry_index: 0 },
    );
}

#[test]
fn a_chunk_naming_an_entry_past_the_list_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 1)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_test_chunk(&mut frame_writer, 9, 0, true, b"x");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::InvalidEntryIndex { entry_index: 9 },
    );
}

#[test]
fn a_chunk_for_a_file_already_done_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![
        build_file_entry("a.txt", 1),
        build_file_entry("b.txt", 1),
    ]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);
    send_whole_test_file(&mut frame_reader, &mut frame_writer, 0, b"a");

    send_test_chunk(&mut frame_writer, 0, 1, true, b"");

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::InvalidEntryIndex { entry_index: 0 },
    );
}

#[test]
fn a_binary_frame_that_is_not_a_transfer_chunk_fails_the_upload() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 1)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    frame_writer
        .send_binary(&[1, 0, 0])
        .expect("send the binary frame");

    let malformed_detail = decode_transfer_chunk_frame(vec![1, 0, 0])
        .expect_err("the frame does not decode")
        .to_string();
    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::MalformedFrame {
            error_detail: malformed_detail,
        },
    );
}

#[test]
fn a_first_hash_mismatch_restarts_the_file_and_the_resend_finishes() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);
    send_test_chunk(&mut frame_writer, 0, 0, true, b"xx");
    let _chunk_taken = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    frame_writer
        .send(&TransferSenderFrame::EntryDone {
            entry_index: 0,
            sha256: compute_test_sha256(b"ok"),
        })
        .expect("send the entry end");

    assert_eq!(
        frame_reader
            .recv::<TransferReceiverFrame>()
            .expect("read the answer"),
        TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![0]
        }
    );
    send_whole_test_file(&mut frame_reader, &mut frame_writer, 0, b"ok");
    let _finished_answer = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );
    let finished_directory = find_finished_upload_directory(&uploads_directory);
    assert_eq!(
        std::fs::read(finished_directory.join("a.txt")).expect("read a.txt"),
        b"ok"
    );
}

#[test]
fn a_second_hash_mismatch_fails_the_upload_and_keeps_the_staging_folder() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let upload_request = build_upload_request(vec![build_file_entry("a.txt", 2)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);
    for send_number in 0..2 {
        send_test_chunk(&mut frame_writer, 0, 0, true, b"xx");
        let _chunk_taken = frame_reader
            .recv::<TransferReceiverFrame>()
            .expect("read the answer");
        frame_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index: 0,
                sha256: compute_test_sha256(b"ok"),
            })
            .expect("send the entry end");
        if send_number == 0 {
            assert_eq!(
                frame_reader
                    .recv::<TransferReceiverFrame>()
                    .expect("read the answer"),
                TransferReceiverFrame::EntriesRestarted {
                    entry_indexes: vec![0]
                }
            );
        }
    }

    expect_upload_failure(
        &mut frame_reader,
        receiving_thread,
        TransferFailure::HashMismatch { entry_index: 0 },
    );
    let staging_name = format!(".staging-{}", upload_request.upload_id);
    assert_eq!(
        list_directory_names(&uploads_directory),
        vec![staging_name.clone(), format!("{staging_name}.record")]
    );
}

#[test]
fn a_finished_file_takes_the_modification_time_its_entry_names() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let mut file_entry = build_file_entry("a.txt", 1);
    file_entry.modified_unix_ms = Some(1_000_000_000_000);
    let upload_request = build_upload_request(vec![file_entry]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_whole_test_file(&mut frame_reader, &mut frame_writer, 0, b"a");
    let _finished_answer = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );

    let finished_directory = find_finished_upload_directory(&uploads_directory);
    let modified_at = std::fs::metadata(finished_directory.join("a.txt"))
        .expect("read a.txt's metadata")
        .modified()
        .expect("read a.txt's modification time");
    assert_eq!(
        modified_at,
        SystemTime::UNIX_EPOCH + Duration::from_millis(1_000_000_000_000)
    );
}

#[cfg(unix)]
#[test]
fn a_finished_file_the_owner_may_run_has_mode_0700_and_any_other_0600() {
    use std::os::unix::fs::PermissionsExt;

    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    let mut program_entry = build_file_entry("run.sh", 1);
    program_entry.is_owner_executable = true;
    let upload_request =
        build_upload_request(vec![program_entry, build_file_entry("notes.txt", 1)]);
    let (mut frame_reader, mut frame_writer, receiving_thread) =
        start_receiving_upload(&upload_request, &uploads_directory);

    send_whole_test_file(&mut frame_reader, &mut frame_writer, 0, b"r");
    send_whole_test_file(&mut frame_reader, &mut frame_writer, 1, b"n");
    let _finished_answer = frame_reader
        .recv::<TransferReceiverFrame>()
        .expect("read the answer");
    assert_eq!(
        receiving_thread.join().expect("the receiving thread ends"),
        UploadOutcome::Finished
    );

    let finished_directory = find_finished_upload_directory(&uploads_directory);
    let read_file_mode = |file_name: &str| {
        std::fs::metadata(finished_directory.join(file_name))
            .expect("read the file's metadata")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(read_file_mode("run.sh"), 0o700);
    assert_eq!(read_file_mode("notes.txt"), 0o600);
}

#[test]
fn parse_upload_folder_name_reads_each_name_the_uploads_folder_format_writes() {
    let upload_id = TransferId::from_bytes([0x3f; 32]);
    assert_eq!(
        parse_upload_folder_name("20261127T100000Z-3f9a0c1d"),
        Some(UploadFolderName::Finished {
            arrived_at: parse_utc_basic_stamp("20261127T100000Z").expect("read the stamp"),
        })
    );
    assert_eq!(
        parse_upload_folder_name(&format_staging_folder_name(upload_id)),
        Some(UploadFolderName::Staging { upload_id })
    );
    assert_eq!(
        parse_upload_folder_name(&format_staging_record_name(upload_id)),
        Some(UploadFolderName::StagingRecord { upload_id })
    );
}

#[test]
fn parse_upload_folder_name_refuses_every_other_name() {
    for other_name in [
        "notes.txt",
        "20261127T100000Z-3F9A0C1D",
        "20261127T100000Z-3f9a0c1",
        "20261127T100000Z-3f9a0c1d0",
        "2026-11-27-3f9a0c1d",
        ".staging-short",
        ".staging-short.record",
        "",
    ] {
        assert_eq!(parse_upload_folder_name(other_name), None, "{other_name}");
    }
}
