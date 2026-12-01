//! The router's deletion of old uploads from the uploads folder of this
//! machine.
//!
//! A pass deletes each finished upload folder whose arrival stamp is
//! `upload-cleanup-days` old, and each staging folder that no connection locks
//! and whose record is 1 day old. It hands back the time of the next pass: the
//! earliest due time of what it kept, and at most
//! `min(upload-cleanup-days, 1 day)` after the pass.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use fs4::{FileExt, TryLockError};
use koshi_ipc::transfer::TransferId;
use koshi_runtime::upload_receiver::{
    format_staging_folder_name, format_staging_record_name, parse_upload_folder_name,
    UploadFolderName,
};

/// How long a staging folder that no connection locks stays after its record
/// was written: 1 day.
pub(crate) const STAGING_FOLDER_LIFETIME_DURATION: Duration = Duration::from_secs(86_400);

/// The seconds in one day of `upload-cleanup-days`.
const SECONDS_PER_DAY: u64 = 86_400;

/// The thread that runs [`run_upload_cleanup_pass`] at each time a pass hands
/// back. Dropping it ends the thread and waits for a running pass to finish.
pub(crate) struct UploadCleaner {
    /// Sends the message that ends the cleaner thread.
    stop_sender: Sender<()>,
    /// The cleaner thread.
    cleaner_thread: Option<JoinHandle<()>>,
}

impl UploadCleaner {
    /// Start the thread that runs a pass over `uploads_directory` with
    /// `upload_cleanup_days` at once, then again at the time each pass hands
    /// back. `None` when the OS starts no thread, after a warning.
    pub(crate) fn start(
        uploads_directory: PathBuf,
        upload_cleanup_days: Option<u32>,
    ) -> Option<UploadCleaner> {
        let (stop_sender, stop_receiver) = mpsc::channel::<()>();
        let spawn_result = std::thread::Builder::new()
            .name("koshi-upload-cleaner".to_string())
            .spawn(move || loop {
                let next_pass_at = run_upload_cleanup_pass(
                    &uploads_directory,
                    upload_cleanup_days,
                    SystemTime::now(),
                );
                let wait_duration = next_pass_at
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                if stop_receiver.recv_timeout(wait_duration) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
            });
        match spawn_result {
            Ok(cleaner_thread) => Some(UploadCleaner {
                stop_sender,
                cleaner_thread: Some(cleaner_thread),
            }),
            Err(spawn_error) => {
                tracing::warn!(
                    %spawn_error,
                    "the upload cleaner could not start; no old upload is deleted until the router starts again"
                );
                None
            }
        }
    }
}

impl Drop for UploadCleaner {
    fn drop(&mut self) {
        let _ = self.stop_sender.send(());
        if let Some(cleaner_thread) = self.cleaner_thread.take() {
            let _ = cleaner_thread.join();
        }
    }
}

/// Delete what is due in `uploads_directory` at `current_time`, and hand back
/// the time the next pass runs.
///
/// 1. A finished upload folder whose arrival stamp plus `upload_cleanup_days`
///    is at or before `current_time` is deleted with `remove_dir_all`, which
///    removes a symbolic link itself. `None` keeps every finished upload.
/// 2. A staging folder, or a staging record with no folder, whose record no
///    connection locks and was written at least
///    [`STAGING_FOLDER_LIFETIME_DURATION`] before `current_time` is deleted:
///    the folder first, then the record. A staging folder with no record ages
///    from its own modification time.
/// 3. Every other name is left alone.
///
/// The next pass runs at the earliest due time of what the pass kept, and at
/// most `min(upload_cleanup_days, 1 day)` after `current_time`. An entry that
/// is due but cannot be deleted, such as a Windows file another program holds
/// open, is tried again at that next pass.
pub(crate) fn run_upload_cleanup_pass(
    uploads_directory: &Path,
    upload_cleanup_days: Option<u32>,
    current_time: SystemTime,
) -> SystemTime {
    let finished_upload_lifetime = upload_cleanup_days
        .map(|cleanup_days| Duration::from_secs(u64::from(cleanup_days) * SECONDS_PER_DAY));
    let longest_wait_duration = match finished_upload_lifetime {
        Some(finished_upload_lifetime) => {
            finished_upload_lifetime.min(STAGING_FOLDER_LIFETIME_DURATION)
        }
        None => STAGING_FOLDER_LIFETIME_DURATION,
    };
    let mut next_pass_at = current_time + longest_wait_duration;
    let directory_entries = match std::fs::read_dir(uploads_directory) {
        Ok(directory_entries) => directory_entries,
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => return next_pass_at,
        Err(read_error) => {
            tracing::warn!(
                %read_error,
                "the uploads folder could not be read; the next cleanup pass tries again"
            );
            return next_pass_at;
        }
    };
    let mut staged_upload_ids = BTreeSet::new();
    for directory_entry in directory_entries.flatten() {
        let entry_file_name = directory_entry.file_name();
        let Some(upload_folder_name) = entry_file_name.to_str().and_then(parse_upload_folder_name)
        else {
            continue;
        };
        match upload_folder_name {
            UploadFolderName::Finished { arrived_at } => {
                let Some(due_at) = finished_upload_lifetime.and_then(|finished_upload_lifetime| {
                    arrived_at.checked_add(finished_upload_lifetime)
                }) else {
                    continue;
                };
                if due_at > current_time {
                    next_pass_at = next_pass_at.min(due_at);
                } else {
                    delete_finished_upload(&directory_entry.path());
                }
            }
            UploadFolderName::Staging { upload_id }
            | UploadFolderName::StagingRecord { upload_id } => {
                staged_upload_ids.insert(upload_id);
            }
        }
    }
    for upload_id in staged_upload_ids {
        if let Some(due_at) = clean_staged_upload(uploads_directory, upload_id, current_time) {
            next_pass_at = next_pass_at.min(due_at);
        }
    }
    next_pass_at
}

/// Delete the finished upload at `finished_upload_path`: a folder with
/// everything in it, or the symbolic link or file of that name itself. A
/// failure is logged.
fn delete_finished_upload(finished_upload_path: &Path) {
    let is_folder = finished_upload_path
        .symlink_metadata()
        .is_ok_and(|entry_metadata| entry_metadata.is_dir());
    let delete_result = if is_folder {
        std::fs::remove_dir_all(finished_upload_path)
    } else {
        std::fs::remove_file(finished_upload_path)
    };
    if let Err(delete_error) = delete_result {
        tracing::warn!(
            %delete_error,
            "an old upload could not be deleted; the next cleanup pass tries again"
        );
    }
}

/// Delete the staging folder and the record of `upload_id` when no connection
/// locks the record and it was written at least
/// [`STAGING_FOLDER_LIFETIME_DURATION`] before `current_time`, as
/// [`run_upload_cleanup_pass`] states. Returns the time it falls due when it
/// is kept for its age, and `None` once it is deleted, locked, or could not be
/// read.
///
/// A missing record is created and locked for the pass, so no connection
/// resumes the upload while its folder is deleted. A record this pass created
/// is removed again.
fn clean_staged_upload(
    uploads_directory: &Path,
    upload_id: TransferId,
    current_time: SystemTime,
) -> Option<SystemTime> {
    let staging_directory = uploads_directory.join(format_staging_folder_name(upload_id));
    let record_path = uploads_directory.join(format_staging_record_name(upload_id));
    let (record_file, has_created_record) = match open_staging_record(&record_path) {
        Ok(opened_record) => opened_record,
        Err(open_error) => {
            tracing::warn!(
                %open_error,
                "a staging record could not be opened; the next cleanup pass tries again"
            );
            return None;
        }
    };
    match FileExt::try_lock(&record_file) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            if has_created_record {
                drop(record_file);
                let _ = std::fs::remove_file(&record_path);
            }
            return None;
        }
        Err(TryLockError::Error(lock_error)) => {
            tracing::warn!(
                %lock_error,
                "a staging record could not be locked; the next cleanup pass tries again"
            );
            return None;
        }
    }
    let written_at = if has_created_record {
        staging_directory.symlink_metadata()
    } else {
        record_file.metadata()
    }
    .and_then(|age_metadata| age_metadata.modified());
    let due_at = written_at
        .ok()
        .and_then(|written_at| written_at.checked_add(STAGING_FOLDER_LIFETIME_DURATION));
    if let Some(due_at) = due_at {
        if due_at > current_time {
            if has_created_record {
                drop(record_file);
                let _ = std::fs::remove_file(&record_path);
            }
            return Some(due_at);
        }
    }
    match std::fs::remove_dir_all(&staging_directory) {
        Ok(()) => {}
        Err(delete_error) if delete_error.kind() == io::ErrorKind::NotFound => {}
        Err(delete_error) => {
            tracing::warn!(
                %delete_error,
                "an old staging folder could not be deleted; the next cleanup pass tries again"
            );
            return None;
        }
    }
    drop(record_file);
    if let Err(delete_error) = std::fs::remove_file(&record_path) {
        tracing::warn!(
            %delete_error,
            "an old staging record could not be deleted; the next cleanup pass tries again"
        );
    }
    None
}

/// Open the staging record at `record_path` for reading, creating it empty
/// when it is missing. The flag is `true` when this call created it.
fn open_staging_record(record_path: &Path) -> io::Result<(File, bool)> {
    let mut create_options = OpenOptions::new();
    create_options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut create_options, 0o600);
    match create_options.open(record_path) {
        Ok(record_file) => Ok((record_file, true)),
        Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => {
            Ok((File::open(record_path)?, false))
        }
        Err(create_error) => Err(create_error),
    }
}

#[cfg(test)]
mod tests;
