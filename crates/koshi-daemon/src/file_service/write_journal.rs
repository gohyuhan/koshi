//! The file service write journal of one router: a private folder of
//! journal records, staging files and backup files, and the replay
//! that puts a half-committed target back whole at the next router
//! start.
//!
//! The folder is `file-service-writes/<owner key>` under the state
//! directory. The owner key names the router's runtime directory, so
//! two routers with two runtime directories hold two folders. Each
//! folder holds `journal.lock`: its router holds it exclusively from
//! its start until it ends. At start, a router replays its own folder,
//! then every other folder whose lock it can take.
//!
//! One write commit names its files by its write id: `<id>.journal`
//! (the record), `<id>.staging` (the received bytes) and `<id>.backup`
//! (the old bytes of an in-place write).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use fs4::{FileExt, TryLockError};
use koshi_ipc::file_service::{FileServiceRefusal, WrittenRange};
use serde::{Deserialize, Serialize};

use super::write::{
    find_entry_in_change_folder, open_change_folder, remove_entry_in_change_folder,
    restore_backed_up_bytes,
};
use super::*;

#[cfg(test)]
mod tests;

/// The folder name of all write journals under the state directory.
pub(crate) const FILE_SERVICE_WRITE_JOURNAL_FOLDER_NAME: &str = "file-service-writes";

/// The lock file name inside one journal folder.
const JOURNAL_LOCK_FILE_NAME: &str = "journal.lock";

/// The format number of one journal record.
const WRITE_JOURNAL_FORMAT_VERSION: u32 = 1;

/// One journal record file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WriteJournalRecord {
    journal_format: u32,
    write_step: JournaledWriteStep,
}

/// One journaled write step of a running commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum JournaledWriteStep {
    /// A replace commit writes its temporary entry beside the target.
    /// The backup name stands on Windows only: `ReplaceFileW` moves
    /// the old file there.
    Replacing {
        target_path_names: Vec<String>,
        temporary_entry_name: String,
        replaced_backup_entry_name: Option<String>,
    },
    /// An in-place commit writes into the target. `<id>.backup` holds
    /// the bytes of `backed_up_ranges`, one after another in range
    /// order from offset 0.
    WritingInPlace {
        target_path_names: Vec<String>,
        target_identity_key: String,
        old_file_length_bytes: u64,
        backed_up_ranges: Vec<WrittenRange>,
    },
    /// A no-replace rename links the source entry to the destination
    /// name, then removes the source name.
    RenamingByLink {
        from_path_names: Vec<String>,
        to_path_names: Vec<String>,
        source_identity_key: String,
    },
}

/// The counts of one journal replay.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WriteJournalReplayCounts {
    pub(crate) restored_write_count: usize,
    pub(crate) discarded_record_count: usize,
    pub(crate) kept_unreadable_record_count: usize,
    pub(crate) deferred_record_count: usize,
}

impl WriteJournalReplayCounts {
    fn add_counts(&mut self, other_counts: WriteJournalReplayCounts) {
        self.restored_write_count += other_counts.restored_write_count;
        self.discarded_record_count += other_counts.discarded_record_count;
        self.kept_unreadable_record_count += other_counts.kept_unreadable_record_count;
        self.deferred_record_count += other_counts.deferred_record_count;
    }
}

/// How one journal record replay ended.
enum ReplayOutcome {
    /// The restore or cleanup finished. The record goes, then the
    /// backup.
    Restored,
    /// The target is proven missing or proven another file. The record
    /// goes, then the backup.
    Discarded,
    /// The folder or the target cannot be reached, or a step failed.
    /// The record and the backup stay for the next start.
    Deferred,
}

/// The write journal folder of one router, with its held lock.
pub(crate) struct WriteJournal {
    journal_folder: PathBuf,
    journal_lock_file: File,
}

/// The owner key of one runtime directory: the 64-bit FNV-1a hash of
/// its path, as 16 lowercase hex characters. The path's bytes are its
/// raw bytes on Unix and its UTF-16 code units, little-endian, on
/// Windows.
pub(crate) fn compute_journal_owner_key(runtime_directory: &Path) -> String {
    #[cfg(unix)]
    let path_bytes: Vec<u8> = {
        use std::os::unix::ffi::OsStrExt;
        runtime_directory.as_os_str().as_bytes().to_vec()
    };
    #[cfg(windows)]
    let path_bytes: Vec<u8> = {
        use std::os::windows::ffi::OsStrExt;
        runtime_directory
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    #[cfg(not(any(unix, windows)))]
    let path_bytes: Vec<u8> = runtime_directory.to_string_lossy().as_bytes().to_vec();
    let mut path_hash: u64 = 0xcbf2_9ce4_8422_2325;
    for path_byte in path_bytes {
        path_hash ^= u64::from(path_byte);
        path_hash = path_hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{path_hash:016x}")
}

/// Open the lock file of one journal folder.
fn open_journal_lock_file(journal_folder: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(journal_folder.join(JOURNAL_LOCK_FILE_NAME))
}

impl WriteJournal {
    /// Open the journal of the router that serves `runtime_directory`,
    /// creating its folder as a private directory, and take its lock.
    /// The call waits while another router holds the lock: a router that
    /// replays this folder, or the router that served the same runtime
    /// folder before a restart, until it releases the lock.
    pub(crate) fn open_write_journal(
        state_directory: &Path,
        runtime_directory: &Path,
    ) -> io::Result<WriteJournal> {
        let journal_folder = state_directory
            .join(FILE_SERVICE_WRITE_JOURNAL_FOLDER_NAME)
            .join(compute_journal_owner_key(runtime_directory));
        koshi_paths::ensure_private_directory(&journal_folder)?;
        let journal_lock_file = open_journal_lock_file(&journal_folder)?;
        FileExt::lock(&journal_lock_file)?;
        Ok(WriteJournal {
            journal_folder,
            journal_lock_file,
        })
    }

    /// Release the lock of this router's journal folder, which the next
    /// router that serves the same runtime folder takes. The caller
    /// starts no write commit after this call. A failed release is
    /// logged.
    pub(crate) fn release_journal_lock(&self) {
        if let Err(unlock_error) = FileExt::unlock(&self.journal_lock_file) {
            tracing::error!(%unlock_error, "the write journal lock could not be released");
        }
    }

    /// The journal folder path.
    pub(crate) fn journal_folder(&self) -> &Path {
        &self.journal_folder
    }

    /// One new write id: 8 random bytes as 16 lowercase hex characters.
    pub(crate) fn create_write_id(&self) -> Result<String, getrandom::Error> {
        let mut id_bytes = [0u8; 8];
        getrandom::fill(&mut id_bytes)?;
        Ok(id_bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// The staging file path of one write id.
    pub(crate) fn resolve_staging_path(&self, write_id: &str) -> PathBuf {
        self.journal_folder.join(format!("{write_id}.staging"))
    }

    /// The backup file path of one write id.
    pub(crate) fn resolve_backup_path(&self, write_id: &str) -> PathBuf {
        self.journal_folder.join(format!("{write_id}.backup"))
    }

    /// Record one write step of one commit.
    pub(crate) fn record_write_step(
        &self,
        write_id: &str,
        write_step: &JournaledWriteStep,
    ) -> io::Result<()> {
        let record = WriteJournalRecord {
            journal_format: WRITE_JOURNAL_FORMAT_VERSION,
            write_step: write_step.clone(),
        };
        let record_bytes = serde_json::to_vec(&record)
            .map_err(|encode_error| io::Error::new(io::ErrorKind::InvalidData, encode_error))?;
        koshi_storage::atomic::write_atomic(
            &resolve_record_path(&self.journal_folder, write_id),
            &record_bytes,
        )
        .map_err(|storage_error| io::Error::other(storage_error.to_string()))
    }

    /// Delete one write record and sync the journal folder on Unix.
    pub(crate) fn delete_write_record(&self, write_id: &str) -> io::Result<()> {
        delete_record_file(&self.journal_folder, write_id)
    }

    /// Replay this router's journal folder, then every other journal
    /// folder whose lock this router can take. Unreadable records stay
    /// on disk, and so does the backup of their write id.
    pub(crate) fn replay_write_journal(&self) -> WriteJournalReplayCounts {
        let mut counts = replay_journal_folder(&self.journal_folder);
        let Some(journals_folder) = self.journal_folder.parent() else {
            return counts;
        };
        let Ok(journal_folder_entries) = std::fs::read_dir(journals_folder) else {
            return counts;
        };
        for journal_folder_entry in journal_folder_entries.flatten() {
            let other_journal_folder = journal_folder_entry.path();
            if other_journal_folder == self.journal_folder || !other_journal_folder.is_dir() {
                continue;
            }
            let Ok(other_lock_file) = open_journal_lock_file(&other_journal_folder) else {
                continue;
            };
            match FileExt::try_lock(&other_lock_file) {
                Ok(()) => counts.add_counts(replay_journal_folder(&other_journal_folder)),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(lock_error)) => {
                    tracing::warn!(%lock_error, "a write journal lock cannot be taken");
                }
            }
        }
        counts
    }
}

fn resolve_record_path(journal_folder: &Path, write_id: &str) -> PathBuf {
    journal_folder.join(format!("{write_id}.journal"))
}

fn delete_record_file(journal_folder: &Path, write_id: &str) -> io::Result<()> {
    match std::fs::remove_file(resolve_record_path(journal_folder, write_id)) {
        Ok(()) => {}
        Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => {}
        Err(remove_error) => return Err(remove_error),
    }
    #[cfg(unix)]
    {
        File::open(journal_folder)?.sync_all()?;
    }
    Ok(())
}

/// Replay every record of one journal folder, then delete every
/// staging file, every atomic-write staging file (`.tmp` prefix), and
/// every backup whose write id has no record file.
fn replay_journal_folder(journal_folder: &Path) -> WriteJournalReplayCounts {
    let mut counts = WriteJournalReplayCounts::default();
    let Ok(folder_entries) = std::fs::read_dir(journal_folder) else {
        return counts;
    };
    let mut record_write_ids: Vec<String> = folder_entries
        .flatten()
        .filter_map(|folder_entry| {
            let entry_file_name = folder_entry.file_name().to_string_lossy().into_owned();
            entry_file_name.strip_suffix(".journal").map(str::to_string)
        })
        .collect();
    record_write_ids.sort();
    for write_id in &record_write_ids {
        let record = std::fs::read(resolve_record_path(journal_folder, write_id))
            .ok()
            .and_then(|record_bytes| {
                serde_json::from_slice::<WriteJournalRecord>(&record_bytes).ok()
            })
            .filter(|record| record.journal_format == WRITE_JOURNAL_FORMAT_VERSION);
        let Some(record) = record else {
            counts.kept_unreadable_record_count += 1;
            tracing::warn!("a write journal record cannot be read as format 1");
            continue;
        };
        let backup_path = journal_folder.join(format!("{write_id}.backup"));
        let replay_outcome = match &record.write_step {
            JournaledWriteStep::Replacing {
                target_path_names,
                temporary_entry_name,
                replaced_backup_entry_name,
            } => replay_replacing_record(
                target_path_names,
                temporary_entry_name,
                replaced_backup_entry_name.as_deref(),
            ),
            JournaledWriteStep::WritingInPlace {
                target_path_names,
                target_identity_key,
                old_file_length_bytes,
                backed_up_ranges,
            } => replay_writing_in_place_record(
                target_path_names,
                target_identity_key,
                &backup_path,
                *old_file_length_bytes,
                backed_up_ranges,
            ),
            JournaledWriteStep::RenamingByLink {
                from_path_names,
                to_path_names,
                source_identity_key,
            } => {
                replay_renaming_by_link_record(from_path_names, to_path_names, source_identity_key)
            }
        };
        match replay_outcome {
            ReplayOutcome::Restored => counts.restored_write_count += 1,
            ReplayOutcome::Discarded => counts.discarded_record_count += 1,
            ReplayOutcome::Deferred => {
                counts.deferred_record_count += 1;
                tracing::warn!("a write journal record is deferred to the next router start");
                continue;
            }
        }
        if delete_record_file(journal_folder, write_id).is_ok() {
            let _ = std::fs::remove_file(&backup_path);
        }
    }
    delete_orphaned_write_files(journal_folder);
    counts
}

fn delete_orphaned_write_files(journal_folder: &Path) {
    let Ok(folder_entries) = std::fs::read_dir(journal_folder) else {
        return;
    };
    for folder_entry in folder_entries.flatten() {
        let entry_file_name = folder_entry.file_name().to_string_lossy().into_owned();
        let is_orphaned =
            if entry_file_name.ends_with(".staging") || entry_file_name.starts_with(".tmp") {
                true
            } else if let Some(write_id) = entry_file_name.strip_suffix(".backup") {
                !resolve_record_path(journal_folder, write_id).exists()
            } else {
                false
            };
        if is_orphaned {
            let _ = std::fs::remove_file(folder_entry.path());
        }
    }
}

/// Remove the temporary entry of a replace commit. On Windows, put the
/// backup back under the target name when the target name is free, and
/// remove the backup when the target stands.
fn replay_replacing_record(
    target_path_names: &[String],
    temporary_entry_name: &str,
    replaced_backup_entry_name: Option<&str>,
) -> ReplayOutcome {
    let Some(target_entry_name) = target_path_names.last() else {
        return ReplayOutcome::Discarded;
    };
    let change_folder = match open_change_folder(&parent_path_names(target_path_names)) {
        Ok(change_folder) => change_folder,
        Err(_) => return ReplayOutcome::Deferred,
    };
    match remove_entry_in_change_folder(&change_folder, temporary_entry_name) {
        Ok(()) | Err(FileServiceRefusal::NotFound) => {}
        Err(_) => return ReplayOutcome::Deferred,
    }
    let Some(backup_entry_name) = replaced_backup_entry_name else {
        return ReplayOutcome::Restored;
    };
    let target_stands = find_entry_in_change_folder(&change_folder, target_entry_name).is_ok();
    let backup_stands = find_entry_in_change_folder(&change_folder, backup_entry_name).is_ok();
    if !backup_stands {
        return ReplayOutcome::Restored;
    }
    if target_stands {
        return match remove_entry_in_change_folder(&change_folder, backup_entry_name) {
            Ok(()) => ReplayOutcome::Restored,
            Err(_) => ReplayOutcome::Deferred,
        };
    }
    #[cfg(windows)]
    {
        match super::write::rename_entry_in_change_folder_windows(
            &change_folder.folder,
            backup_entry_name,
            target_entry_name,
        ) {
            Ok(()) => ReplayOutcome::Restored,
            Err(_) => ReplayOutcome::Deferred,
        }
    }
    #[cfg(not(windows))]
    {
        ReplayOutcome::Deferred
    }
}

/// Finish a rename by link: when both names still hold the source
/// entry, remove the source name. A missing name or another entry at
/// either name discards the record.
fn replay_renaming_by_link_record(
    from_path_names: &[String],
    to_path_names: &[String],
    source_identity_key: &str,
) -> ReplayOutcome {
    let (Some(from_entry_name), Some(to_entry_name)) =
        (from_path_names.last(), to_path_names.last())
    else {
        return ReplayOutcome::Discarded;
    };
    let from_folder = match open_change_folder(&parent_path_names(from_path_names)) {
        Ok(change_folder) => change_folder,
        Err(FileServiceRefusal::NotFound) => return ReplayOutcome::Discarded,
        Err(_) => return ReplayOutcome::Deferred,
    };
    let to_folder = match open_change_folder(&parent_path_names(to_path_names)) {
        Ok(change_folder) => change_folder,
        Err(FileServiceRefusal::NotFound) => return ReplayOutcome::Discarded,
        Err(_) => return ReplayOutcome::Deferred,
    };
    for (change_folder, entry_name) in
        [(&from_folder, from_entry_name), (&to_folder, to_entry_name)]
    {
        match find_entry_in_change_folder(change_folder, entry_name) {
            Ok(entry_stat) if entry_stat.identity_key == source_identity_key => {}
            Ok(_) | Err(FileServiceRefusal::NotFound) => return ReplayOutcome::Discarded,
            Err(_) => return ReplayOutcome::Deferred,
        }
    }
    match remove_entry_in_change_folder(&from_folder, from_entry_name) {
        Ok(()) => ReplayOutcome::Restored,
        Err(_) => ReplayOutcome::Deferred,
    }
}

/// Put the backed-up bytes of an in-place commit back into the target,
/// when the target still holds `target_identity_key`.
fn replay_writing_in_place_record(
    target_path_names: &[String],
    target_identity_key: &str,
    backup_path: &Path,
    old_file_length_bytes: u64,
    backed_up_ranges: &[WrittenRange],
) -> ReplayOutcome {
    let Some(entry_name) = target_path_names.last() else {
        return ReplayOutcome::Discarded;
    };
    let change_folder = match open_change_folder(&parent_path_names(target_path_names)) {
        Ok(change_folder) => change_folder,
        Err(_) => return ReplayOutcome::Deferred,
    };
    let entry_stat = match find_entry_in_change_folder(&change_folder, entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(FileServiceRefusal::NotFound) => return ReplayOutcome::Discarded,
        Err(_) => return ReplayOutcome::Deferred,
    };
    if entry_stat.identity_key != target_identity_key {
        tracing::warn!("a write journal target identity differs at replay");
        return ReplayOutcome::Discarded;
    }
    let mut target_file = match open_verified_regular_file_at(
        &change_folder.folder,
        entry_name,
        target_identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok((target_file, _metadata)) => target_file,
        Err(_) => return ReplayOutcome::Deferred,
    };
    match restore_backed_up_bytes(
        &mut target_file,
        old_file_length_bytes,
        backup_path,
        backed_up_ranges,
    ) {
        Ok(()) => ReplayOutcome::Restored,
        Err(_) => ReplayOutcome::Deferred,
    }
}
