//! The session's side of an upload: the staging folder an `OpenUpload` makes
//! or resumes in the uploads folder, the chunks written into it, the check of
//! each file's SHA-256, and the move of the finished folder to its final name.
//!
//! # Uploads folder layout
//!
//! ```text
//! <uploads folder>/
//!   20261127T100000Z-3f9a0c1d/      a finished upload: <arrival stamp>-<first 8 hex of the id>
//!     shot.png
//!   .staging-<64 hex upload id>/    an upload whose bytes still arrive
//!     shot.png
//!   .staging-<64 hex upload id>.record   the upload's record, locked while a
//!                                          connection opens it or moves its bytes
//! ```
//!
//! While the bytes arrive, the record holds the credential that started the
//! upload, its entry list, and the name each entry has in the staging folder.
//! Once the upload finished, it holds the credential, the entry list, the
//! finished folder's name, and the final path of each top-level entry. A
//! record is deleted only by the holder of its lock, before the lock is
//! released ([`delete_upload_record`]).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use fs4::FileExt;
use koshi_core::utc_time::{format_utc_basic_stamp, parse_utc_basic_stamp};
use koshi_ipc::transfer::{
    validate_transfer_entries, OsFamily, TransferEntry, TransferEntryKind, TransferFailure,
    TransferId, TransferReceiverFrame, UploadRefusal,
};
use koshi_ipc::transport::{FrameReader, FrameWriter, WorkProgress};
use serde::{Deserialize, Serialize};

use crate::transfer_receiver::{
    compute_received_relative_paths, format_io_error_detail, receive_transfer_files,
    send_transfer_failure, ReceivingFile, TransferReceiveEnd,
};

/// The name of a staging folder, before its 64 hex characters.
const STAGING_FOLDER_NAME_PREFIX: &str = ".staging-";

/// The end of a staging record's name, after the name of its staging folder.
const STAGING_RECORD_NAME_SUFFIX: &str = ".record";

/// What one name in the uploads folder is, as the uploads folder format
/// writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadFolderName {
    /// A finished upload, `<arrival stamp>-<8 hex>`, that arrived at
    /// `arrived_at`.
    Finished {
        /// The moment the arrival stamp names.
        arrived_at: SystemTime,
    },
    /// The staging folder `.staging-<64 hex>` of the upload `upload_id`.
    Staging {
        /// The upload the folder holds.
        upload_id: TransferId,
    },
    /// The record `.staging-<64 hex>.record` of the upload `upload_id`.
    StagingRecord {
        /// The upload the record describes.
        upload_id: TransferId,
    },
}

/// How long a staging folder that no connection locks stays after its record
/// was written: 1 day.
pub const STAGING_FOLDER_LIFETIME_DURATION: Duration = Duration::from_secs(86_400);

/// What `entry_name` is in the uploads folder, or `None` for a name the
/// uploads folder format does not write.
///
/// - `20261127T100000Z-3f9a0c1d` → [`UploadFolderName::Finished`] at
///   2026-11-27 10:00:00 UTC
/// - `.staging-<64 hex>` → [`UploadFolderName::Staging`]
/// - `.staging-<64 hex>.record` → [`UploadFolderName::StagingRecord`]
/// - `notes.txt`, `20261127T100000Z-3F9A0C1D` → `None`
#[must_use]
pub fn parse_upload_folder_name(entry_name: &str) -> Option<UploadFolderName> {
    if let Some(staging_hex) = entry_name.strip_prefix(STAGING_FOLDER_NAME_PREFIX) {
        if let Some(record_hex) = staging_hex.strip_suffix(STAGING_RECORD_NAME_SUFFIX) {
            return TransferId::parse_hex(record_hex)
                .map(|upload_id| UploadFolderName::StagingRecord { upload_id });
        }
        return TransferId::parse_hex(staging_hex)
            .map(|upload_id| UploadFolderName::Staging { upload_id });
    }
    let (stamp_text, short_hex) = entry_name.split_once('-')?;
    let is_short_hex = short_hex.len() == 8
        && short_hex
            .bytes()
            .all(|hex_byte| matches!(hex_byte, b'0'..=b'9' | b'a'..=b'f'));
    if !is_short_hex {
        return None;
    }
    parse_utc_basic_stamp(stamp_text).map(|arrived_at| UploadFolderName::Finished { arrived_at })
}

/// The staging folder name of `upload_id`: `.staging-<64 hex>`.
#[must_use]
pub fn format_staging_folder_name(upload_id: TransferId) -> String {
    format!("{STAGING_FOLDER_NAME_PREFIX}{upload_id}")
}

/// The staging record name of `upload_id`: `.staging-<64 hex>.record`.
#[must_use]
pub fn format_staging_record_name(upload_id: TransferId) -> String {
    format!("{STAGING_FOLDER_NAME_PREFIX}{upload_id}{STAGING_RECORD_NAME_SUFFIX}")
}

/// What an `OpenUpload` request carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UploadRequest {
    /// The id the caller made for the upload.
    pub(crate) upload_id: TransferId,
    /// The files and folders, parents before their children.
    pub(crate) transfer_entries: Vec<TransferEntry>,
    /// The sum of the entries' byte counts, as the caller named it.
    pub(crate) total_byte_count: u64,
}

/// How one received upload ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UploadOutcome {
    /// Every file is saved under its final folder.
    Finished,
    /// The upload ended with a failure the caller was told. The staging
    /// folder stays for a resume.
    Failed(TransferFailure),
    /// The connection ended before the upload finished. The staging folder
    /// stays for a resume.
    Disconnected,
}

/// What an upload's record file holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum UploadRecord {
    /// The upload's bytes arrive into its staging folder.
    Staging(StagingRecord),
    /// The upload finished.
    Finished(FinishedRecord),
}

/// The record of an upload whose bytes arrive into its staging folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StagingRecord {
    /// Who started the upload: the grant's token hash, or the account of this
    /// machine (`Connection::read_peer_account_id`).
    upload_credential: String,
    /// The entry list the upload opened with.
    transfer_entries: Vec<TransferEntry>,
    /// Each entry's path inside the staging folder, in entry order, its
    /// components joined with `/`.
    staged_relative_paths: Vec<String>,
}

/// The record of a finished upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FinishedRecord {
    /// Who started the upload, as [`StagingRecord::upload_credential`].
    upload_credential: String,
    /// The entry list the upload opened with.
    transfer_entries: Vec<TransferEntry>,
    /// The finished folder's name in the uploads folder:
    /// `<arrival stamp>-<first 8 hex of the id>`.
    finished_folder_name: String,
    /// The final path of each top-level entry, in entry order.
    remote_paths: Vec<String>,
}

/// What an `OpenUpload` found.
pub(crate) enum UploadOpening {
    /// The staging folder is open and locked, and the bytes go on.
    Opened(OpenedUpload),
    /// The upload finished on an earlier connection.
    AlreadyFinished {
        /// The final path of each top-level entry, in entry order.
        remote_paths: Vec<String>,
    },
}

/// An upload whose staging folder is open and locked. Dropping it releases
/// the lock and leaves the staging folder for a resume.
pub(crate) struct OpenedUpload {
    /// The staging folder.
    staging_directory: PathBuf,
    /// The record file, holding the lock while the upload is served.
    record_file: File,
    /// What the record holds.
    staging_record: StagingRecord,
    /// The bytes each entry's staged file holds, in entry order.
    held_byte_count_by_entry: Vec<u64>,
}

impl OpenedUpload {
    /// The bytes each entry's staged file holds, in entry order: `0` for a
    /// fresh upload and for each folder.
    pub(crate) fn list_held_byte_counts(&self) -> &[u64] {
        &self.held_byte_count_by_entry
    }
}

/// Receive the bytes of the upload `upload_request` names, whose staging
/// folder `opened_upload` holds open inside `uploads_directory`, on the
/// halves `frame_reader` and `frame_writer`, after the caller wrote the
/// `UploadOpened` answer.
///
/// 1. Every staged file is opened at its held count, and the chunks and
///    `EntryDone` frames are read until every file matched and the settle
///    pass checked and synced it ([`receive_transfer_files`]).
/// 2. Once every file is settled, the staging folder moves to
///    `<arrival stamp>-<first 8 hex of the id>`, the record names the
///    finished folder and the final paths ([`finish_upload`]), and
///    [`TransferReceiverFrame::UploadFinished`] names the final path of each
///    top-level entry.
///
/// A failure of this side is answered with
/// [`TransferReceiverFrame::TransferFailed`]. A `SendFailed` from the caller
/// and a connection that ends are answered with nothing. Each one leaves the
/// staging folder for a resume.
///
/// `work_progress` gets the steps of the hashing of held bytes and of the
/// settle pass.
pub(crate) fn receive_upload(
    mut frame_reader: FrameReader,
    mut frame_writer: FrameWriter,
    upload_request: &UploadRequest,
    uploads_directory: &Path,
    opened_upload: OpenedUpload,
    work_progress: &WorkProgress,
) -> UploadOutcome {
    let mut receiving_file_by_entry_index =
        match open_receiving_files(&opened_upload, work_progress) {
            Ok(receiving_file_by_entry_index) => receiving_file_by_entry_index,
            Err(transfer_failure) => {
                return build_upload_outcome(send_transfer_failure(
                    &mut frame_writer,
                    transfer_failure,
                ));
            }
        };
    if let Err(transfer_receive_end) = receive_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &upload_request.transfer_entries,
        &mut receiving_file_by_entry_index,
        work_progress,
        |_| {},
    ) {
        return build_upload_outcome(transfer_receive_end);
    }
    drop(receiving_file_by_entry_index);
    match finish_upload(upload_request, uploads_directory, opened_upload) {
        Ok(remote_paths) => {
            if frame_writer
                .send(&TransferReceiverFrame::UploadFinished { remote_paths })
                .is_err()
            {
                return UploadOutcome::Disconnected;
            }
            UploadOutcome::Finished
        }
        Err(transfer_failure) => {
            build_upload_outcome(send_transfer_failure(&mut frame_writer, transfer_failure))
        }
    }
}

/// The outcome that `transfer_receive_end` gives: a failure of either side
/// is [`UploadOutcome::Failed`], and an ended connection is
/// [`UploadOutcome::Disconnected`].
fn build_upload_outcome(transfer_receive_end: TransferReceiveEnd) -> UploadOutcome {
    match transfer_receive_end {
        TransferReceiveEnd::Failed(transfer_failure)
        | TransferReceiveEnd::SenderFailed(transfer_failure) => {
            UploadOutcome::Failed(transfer_failure)
        }
        TransferReceiveEnd::Disconnected => UploadOutcome::Disconnected,
    }
}

/// Make, resume, or report the finished upload of `upload_request` in
/// `uploads_directory` for `upload_credential`, with its record locked
/// ([`lock_upload_record`]).
///
/// A fresh upload creates the staging folder, every folder entry, and every
/// file entry empty, under the names [`compute_received_relative_paths`]
/// gives, then writes the record. A resume reads the record and each staged
/// file's length: a file that is missing is created empty, and a file longer
/// than its entry is emptied. A finished upload hands back the final paths its
/// record names ([`UploadOpening::AlreadyFinished`]). When its staging folder
/// still exists and its finished folder does not, the staging folder moves to
/// the finished folder's name first.
///
/// # Errors
/// - [`UploadRefusal::InvalidEntries`] and
///   [`UploadRefusal::TotalByteCountMismatch`] for an entry list that breaks
///   its rules, before anything is written;
/// - [`UploadRefusal::UploadsFolderUnavailable`] when the uploads folder
///   cannot be made private, its path is not UTF-8, the record cannot be
///   opened or locked, or a staging file cannot be created, read, or moved;
/// - [`UploadRefusal::CredentialMismatch`] and
///   [`UploadRefusal::EntriesChanged`] for a record another credential or
///   another entry list wrote;
/// - [`UploadRefusal::NotEnoughSpace`] when the file system holds fewer free
///   bytes than the upload still needs.
///
/// A fresh upload that is refused leaves no staging folder and no record.
///
/// `work_progress` gets a step for each entry created or read.
pub(crate) fn open_upload(
    upload_request: &UploadRequest,
    upload_credential: &str,
    uploads_directory: &Path,
    work_progress: &WorkProgress,
) -> Result<UploadOpening, UploadRefusal> {
    let entry_byte_count = validate_transfer_entries(&upload_request.transfer_entries)
        .map_err(|entry_error| UploadRefusal::InvalidEntries { entry_error })?;
    if entry_byte_count != upload_request.total_byte_count {
        return Err(UploadRefusal::TotalByteCountMismatch {
            declared_byte_count: upload_request.total_byte_count,
            entry_byte_count,
        });
    }
    let refuse_unavailable = |io_error: io::Error| UploadRefusal::UploadsFolderUnavailable {
        error_detail: format_io_error_detail(&io_error),
    };
    if uploads_directory.to_str().is_none() {
        return Err(UploadRefusal::UploadsFolderUnavailable {
            error_detail: "the uploads folder's path is not UTF-8".to_string(),
        });
    }
    koshi_paths::ensure_private_directory(uploads_directory).map_err(refuse_unavailable)?;
    let staging_directory =
        uploads_directory.join(format_staging_folder_name(upload_request.upload_id));
    let record_path = uploads_directory.join(format_staging_record_name(upload_request.upload_id));
    let mut record_file = lock_upload_record(&record_path).map_err(refuse_unavailable)?;
    let mut record_bytes = Vec::new();
    record_file
        .read_to_end(&mut record_bytes)
        .map_err(refuse_unavailable)?;
    match parse_upload_record(&record_bytes) {
        Some(UploadRecord::Staging(staging_record)) => {
            validate_record_match(
                &staging_record.upload_credential,
                &staging_record.transfer_entries,
                upload_credential,
                upload_request,
            )?;
            let held_byte_count_by_entry =
                read_held_byte_counts(&staging_directory, &staging_record, work_progress)
                    .map_err(refuse_unavailable)?;
            let held_byte_count: u64 = held_byte_count_by_entry.iter().sum();
            let needed_byte_count = entry_byte_count - held_byte_count;
            let free_byte_count =
                fs4::available_space(uploads_directory).map_err(refuse_unavailable)?;
            if free_byte_count < needed_byte_count {
                return Err(UploadRefusal::NotEnoughSpace {
                    free_byte_count,
                    needed_byte_count,
                });
            }
            Ok(UploadOpening::Opened(OpenedUpload {
                staging_directory,
                record_file,
                staging_record,
                held_byte_count_by_entry,
            }))
        }
        Some(UploadRecord::Finished(finished_record)) => {
            validate_record_match(
                &finished_record.upload_credential,
                &finished_record.transfer_entries,
                upload_credential,
                upload_request,
            )?;
            let finished_directory = uploads_directory.join(&finished_record.finished_folder_name);
            if finished_directory.symlink_metadata().is_err()
                && staging_directory.symlink_metadata().is_ok()
            {
                std::fs::rename(&staging_directory, &finished_directory)
                    .map_err(refuse_unavailable)?;
            }
            Ok(UploadOpening::AlreadyFinished {
                remote_paths: finished_record.remote_paths,
            })
        }
        None => {
            let free_byte_count =
                fs4::available_space(uploads_directory).map_err(refuse_unavailable)?;
            match create_staging_folder(
                upload_request,
                upload_credential,
                &staging_directory,
                &mut record_file,
                free_byte_count,
                work_progress,
            ) {
                Ok((staging_record, held_byte_count_by_entry)) => {
                    Ok(UploadOpening::Opened(OpenedUpload {
                        staging_directory,
                        record_file,
                        staging_record,
                        held_byte_count_by_entry,
                    }))
                }
                Err(upload_refusal) => {
                    let _ = std::fs::remove_dir_all(&staging_directory);
                    let _ = delete_upload_record(record_file, &record_path);
                    Err(upload_refusal)
                }
            }
        }
    }
}

/// The record `record_bytes` hold, or `None` for bytes that are no record:
/// empty bytes, bytes that do not parse, and a finished record whose folder
/// name is not a finished upload's name ([`parse_upload_folder_name`]).
fn parse_upload_record(record_bytes: &[u8]) -> Option<UploadRecord> {
    let upload_record = serde_json::from_slice::<UploadRecord>(record_bytes).ok()?;
    if let UploadRecord::Finished(finished_record) = &upload_record {
        let is_finished_name = matches!(
            parse_upload_folder_name(&finished_record.finished_folder_name),
            Some(UploadFolderName::Finished { .. })
        );
        if !is_finished_name {
            return None;
        }
    }
    Some(upload_record)
}

/// The finished folder's name that the record `record_bytes` names, or
/// `None` for the record of an upload whose bytes still arrive and for
/// bytes that are no record: empty bytes, bytes that do not parse, and a
/// finished record whose folder name is not a finished upload's name.
///
/// Example: the record of an upload that finished into
/// `20261127T100000Z-3f9a0c1d` gives `Some("20261127T100000Z-3f9a0c1d")`.
#[must_use]
pub fn find_finished_folder_name(record_bytes: &[u8]) -> Option<String> {
    match parse_upload_record(record_bytes)? {
        UploadRecord::Finished(finished_record) => Some(finished_record.finished_folder_name),
        UploadRecord::Staging(_) => None,
    }
}

/// Check that a record whose upload `record_credential` started with
/// `record_entries` is the upload `upload_request` names for
/// `upload_credential`.
///
/// # Errors
/// [`UploadRefusal::CredentialMismatch`] for another credential, then
/// [`UploadRefusal::EntriesChanged`] for another entry list.
fn validate_record_match(
    record_credential: &str,
    record_entries: &[TransferEntry],
    upload_credential: &str,
    upload_request: &UploadRequest,
) -> Result<(), UploadRefusal> {
    if record_credential != upload_credential {
        return Err(UploadRefusal::CredentialMismatch);
    }
    if record_entries != upload_request.transfer_entries.as_slice() {
        return Err(UploadRefusal::EntriesChanged);
    }
    Ok(())
}

/// Open the record file at `record_path`, created empty with mode `0600` on
/// Unix when it is missing, and lock it. The lock waits while another
/// connection or the router's cleanup holds it. A record that was deleted
/// while this call waited ([`koshi_paths::is_file_deleted`]) is opened again
/// from its path.
///
/// # Errors
/// The error of the open, the lock, or the check.
fn lock_upload_record(record_path: &Path) -> io::Result<File> {
    let mut record_options = OpenOptions::new();
    record_options.read(true).write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut record_options, 0o600);
    loop {
        let record_file = record_options.open(record_path)?;
        FileExt::lock(&record_file)?;
        if !koshi_paths::is_file_deleted(&record_file)? {
            return Ok(record_file);
        }
    }
}

/// Delete the record file at `record_path`, whose lock `record_file` holds:
/// the path is removed, then the file closes, which releases the lock.
///
/// # Errors
/// The error of the removal. The file closes in every case.
pub fn delete_upload_record(record_file: File, record_path: &Path) -> io::Result<()> {
    let delete_result = std::fs::remove_file(record_path);
    drop(record_file);
    delete_result
}

/// Write `upload_record` over the whole of `record_file`, and sync it.
///
/// # Errors
/// The error of the encode, the truncate, the seek, the write, or the sync.
fn write_upload_record(record_file: &mut File, upload_record: &UploadRecord) -> io::Result<()> {
    let record_bytes = serde_json::to_vec(upload_record).map_err(io::Error::other)?;
    record_file.set_len(0)?;
    record_file.seek(SeekFrom::Start(0))?;
    record_file.write_all(&record_bytes)?;
    record_file.sync_all()
}

/// Create the staging folder of a fresh upload, as [`open_upload`] states,
/// and write its record to `record_file`. Hands back the record and a held
/// count of `0` for every entry. `work_progress` gets a step for each entry
/// created.
///
/// # Errors
/// [`UploadRefusal::NotEnoughSpace`] when `free_byte_count` is below the
/// upload's total, before anything is created, and
/// [`UploadRefusal::UploadsFolderUnavailable`] when a folder, a file or the
/// record cannot be written.
fn create_staging_folder(
    upload_request: &UploadRequest,
    upload_credential: &str,
    staging_directory: &Path,
    record_file: &mut File,
    free_byte_count: u64,
    work_progress: &WorkProgress,
) -> Result<(StagingRecord, Vec<u64>), UploadRefusal> {
    if free_byte_count < upload_request.total_byte_count {
        return Err(UploadRefusal::NotEnoughSpace {
            free_byte_count,
            needed_byte_count: upload_request.total_byte_count,
        });
    }
    let refuse_unavailable = |io_error: io::Error| UploadRefusal::UploadsFolderUnavailable {
        error_detail: format_io_error_detail(&io_error),
    };
    if staging_directory.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(staging_directory).map_err(refuse_unavailable)?;
    }
    std::fs::create_dir(staging_directory).map_err(refuse_unavailable)?;
    let staged_relative_paths =
        compute_received_relative_paths(&upload_request.transfer_entries, OsFamily::get_own());
    for (transfer_entry, staged_relative_path) in upload_request
        .transfer_entries
        .iter()
        .zip(&staged_relative_paths)
    {
        let staged_path = staging_directory.join(staged_relative_path);
        match transfer_entry.entry_kind {
            TransferEntryKind::Folder => {
                std::fs::create_dir(&staged_path).map_err(refuse_unavailable)?;
            }
            TransferEntryKind::File => {
                create_staged_file(&staged_path).map_err(refuse_unavailable)?;
            }
        }
        work_progress.record_step();
    }
    let staging_record = StagingRecord {
        upload_credential: upload_credential.to_string(),
        transfer_entries: upload_request.transfer_entries.clone(),
        staged_relative_paths,
    };
    write_upload_record(record_file, &UploadRecord::Staging(staging_record.clone()))
        .map_err(refuse_unavailable)?;
    let held_byte_count_by_entry = vec![0; upload_request.transfer_entries.len()];
    Ok((staging_record, held_byte_count_by_entry))
}

/// Create the empty file `staged_path`, failing when anything is there. On
/// Unix the file starts with mode `0600`.
fn create_staged_file(staged_path: &Path) -> io::Result<File> {
    let mut file_options = OpenOptions::new();
    file_options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file_options, 0o600);
    file_options.open(staged_path)
}

/// The bytes each staged file of `staging_record` holds, in entry order:
/// `0` for a folder. A missing file is created empty, a missing folder is
/// created, and a file longer than its entry is emptied. `work_progress`
/// gets a step for each entry.
fn read_held_byte_counts(
    staging_directory: &Path,
    staging_record: &StagingRecord,
    work_progress: &WorkProgress,
) -> io::Result<Vec<u64>> {
    if staging_directory.symlink_metadata().is_err() {
        std::fs::create_dir(staging_directory)?;
    }
    let mut held_byte_count_by_entry = Vec::with_capacity(staging_record.transfer_entries.len());
    for (transfer_entry, staged_relative_path) in staging_record
        .transfer_entries
        .iter()
        .zip(&staging_record.staged_relative_paths)
    {
        let staged_path = staging_directory.join(staged_relative_path);
        work_progress.record_step();
        if transfer_entry.entry_kind == TransferEntryKind::Folder {
            if staged_path.symlink_metadata().is_err() {
                std::fs::create_dir(&staged_path)?;
            }
            held_byte_count_by_entry.push(0);
            continue;
        }
        let held_byte_count = match staged_path.symlink_metadata() {
            Ok(staged_metadata) if staged_metadata.is_file() => staged_metadata.len(),
            Ok(_) => {
                return Err(io::Error::other("a staged entry is not a file"));
            }
            Err(_) => {
                create_staged_file(&staged_path)?;
                0
            }
        };
        if held_byte_count > transfer_entry.byte_count {
            OpenOptions::new()
                .write(true)
                .open(&staged_path)?
                .set_len(0)?;
            held_byte_count_by_entry.push(0);
        } else {
            held_byte_count_by_entry.push(held_byte_count);
        }
    }
    Ok(held_byte_count_by_entry)
}

/// The receiving state of every staged file of `opened_upload` at its held
/// count, with the SHA-256 of its held bytes, keyed by entry index
/// ([`ReceivingFile::from_path`]). `work_progress` gets a step for each
/// block hashed.
///
/// # Errors
/// [`TransferFailure::WriteFailed`] when a staged file cannot be opened or
/// read.
fn open_receiving_files(
    opened_upload: &OpenedUpload,
    work_progress: &WorkProgress,
) -> Result<HashMap<u32, ReceivingFile>, TransferFailure> {
    let fail_write = |io_error: io::Error| TransferFailure::WriteFailed {
        error_detail: format_io_error_detail(&io_error),
    };
    let staging_record = &opened_upload.staging_record;
    let mut receiving_file_by_entry_index = HashMap::new();
    for (entry_index, ((transfer_entry, staged_relative_path), &held_byte_count)) in staging_record
        .transfer_entries
        .iter()
        .zip(&staging_record.staged_relative_paths)
        .zip(&opened_upload.held_byte_count_by_entry)
        .enumerate()
    {
        if transfer_entry.entry_kind == TransferEntryKind::Folder {
            continue;
        }
        let staged_path = opened_upload.staging_directory.join(staged_relative_path);
        let receiving_file = ReceivingFile::from_path(staged_path, held_byte_count, work_progress)
            .map_err(fail_write)?;
        let entry_index =
            u32::try_from(entry_index).map_err(|_| TransferFailure::InvalidEntryIndex {
                entry_index: u32::MAX,
            })?;
        receiving_file_by_entry_index.insert(entry_index, receiving_file);
    }
    Ok(receiving_file_by_entry_index)
}

/// Move the staging folder of a finished upload to
/// `<arrival stamp>-<first 8 hex of the id>` in `uploads_directory`, and
/// hand back the final path of each top-level entry, in entry order.
///
/// 1. The record becomes the finished record ([`FinishedRecord`]), which
///    names the finished folder and the final paths.
/// 2. The staging folder moves to the finished folder's name. A move that
///    fails writes the staging record back.
///
/// # Errors
/// [`TransferFailure::WriteFailed`] when a folder of the final name exists,
/// the record cannot be written, or the move fails. The staging folder then
/// stays.
fn finish_upload(
    upload_request: &UploadRequest,
    uploads_directory: &Path,
    mut opened_upload: OpenedUpload,
) -> Result<Vec<String>, TransferFailure> {
    let fail_write = |io_error: io::Error| TransferFailure::WriteFailed {
        error_detail: format_io_error_detail(&io_error),
    };
    let finished_folder_name = format!(
        "{}-{}",
        format_utc_basic_stamp(SystemTime::now()),
        upload_request.upload_id.format_short_hex()
    );
    let finished_directory = uploads_directory.join(&finished_folder_name);
    if finished_directory.symlink_metadata().is_ok() {
        return Err(TransferFailure::WriteFailed {
            error_detail: "an upload folder of the same name exists".to_string(),
        });
    }
    let staging_record = &opened_upload.staging_record;
    let remote_paths: Vec<String> = staging_record
        .transfer_entries
        .iter()
        .zip(&staging_record.staged_relative_paths)
        .filter(|(transfer_entry, _)| !transfer_entry.relative_path.contains('/'))
        .map(|(_, staged_relative_path)| {
            finished_directory
                .join(staged_relative_path)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let finished_record = UploadRecord::Finished(FinishedRecord {
        upload_credential: staging_record.upload_credential.clone(),
        transfer_entries: staging_record.transfer_entries.clone(),
        finished_folder_name,
        remote_paths: remote_paths.clone(),
    });
    write_upload_record(&mut opened_upload.record_file, &finished_record).map_err(fail_write)?;
    if let Err(rename_error) =
        std::fs::rename(&opened_upload.staging_directory, &finished_directory)
    {
        let _ = write_upload_record(
            &mut opened_upload.record_file,
            &UploadRecord::Staging(opened_upload.staging_record),
        );
        return Err(fail_write(rename_error));
    }
    Ok(remote_paths)
}

#[cfg(test)]
mod tests;
