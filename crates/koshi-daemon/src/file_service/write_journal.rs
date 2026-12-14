//! The file service write journal of one router: a private folder of
//! journal records and staging files, and the replay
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
//! (the record) and `<id>.staging` (the received bytes, then the old
//! bytes of an in-place write).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
    /// An in-place commit writes into the target. `<id>.staging`
    /// holds the bytes of `written_ranges` one after another in range
    /// order from offset 0, then the old bytes of `backed_up_ranges`
    /// the same way. `base_version` is the target version at the
    /// backup. The write sets the length `file_length_bytes`.
    WritingInPlace {
        target_path_names: Vec<String>,
        target_identity: RecordedFileIdentity,
        base_version: String,
        old_file_length_bytes: u64,
        file_length_bytes: u64,
        written_ranges: Vec<WrittenRange>,
        backed_up_ranges: Vec<WrittenRange>,
    },
    /// A no-replace rename links the source entry to the destination
    /// name, then removes the source name.
    RenamingByLink {
        from_path_names: Vec<String>,
        to_path_names: Vec<String>,
        source_identity: RecordedFileIdentity,
    },
}

/// The identity a journal record names one file by: its volume
/// number, its file number, and its birth time where the file system
/// reports one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedFileIdentity {
    pub(crate) volume_number: String,
    pub(crate) file_number: String,
    pub(crate) birth_time: Option<(i64, u32)>,
}

impl RecordedFileIdentity {
    /// The recorded identity of one entry stat.
    pub(crate) fn from_entry_stat(entry_stat: &EntryStat) -> RecordedFileIdentity {
        RecordedFileIdentity {
            volume_number: entry_stat.volume_number.clone(),
            file_number: entry_stat.file_number.clone(),
            birth_time: entry_stat.birth_time,
        }
    }

    /// Whether `entry_stat` is the recorded file. With a recorded birth
    /// time, the file number and the birth time decide. With none, the
    /// volume number and the file number decide.
    pub(crate) fn matches_entry_stat(&self, entry_stat: &EntryStat) -> bool {
        if entry_stat.file_number != self.file_number {
            return false;
        }
        match self.birth_time {
            Some(recorded_birth_time) => entry_stat.birth_time == Some(recorded_birth_time),
            None => entry_stat.volume_number == self.volume_number,
        }
    }

    /// The key one restore hold stands under:
    /// `<file number>:<birth seconds>.<birth nanoseconds>` with a birth
    /// time, `<volume number>:<file number>:-` with none.
    pub(crate) fn restore_hold_key(&self) -> String {
        match self.birth_time {
            Some((birth_seconds, birth_nanoseconds)) => {
                format!("{}:{birth_seconds}.{birth_nanoseconds}", self.file_number)
            }
            None => format!("{}:{}:-", self.volume_number, self.file_number),
        }
    }
}

/// One record that a replay deferred, with the key its
/// target holds under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeferredRestoreHold {
    pub(crate) hold_key: String,
    pub(crate) record_path: PathBuf,
}

/// The key one deferred record holds under, from its recorded
/// identity.
fn hold_key_of_record(write_step: &JournaledWriteStep) -> String {
    match write_step {
        JournaledWriteStep::WritingInPlace {
            target_identity, ..
        } => target_identity.restore_hold_key(),
        JournaledWriteStep::RenamingByLink {
            source_identity, ..
        } => source_identity.restore_hold_key(),
    }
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
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplayOutcome {
    /// The restore or cleanup finished. The record goes, then the
    /// staging file.
    Restored,
    /// The record leaves the target as it is: the target is missing,
    /// is another file, stands at its base version, holds a byte the
    /// commit neither backed up nor wrote, or the staging file is
    /// missing. The record goes, then the staging file.
    Discarded,
    /// The folder or the target cannot be reached, or a step failed.
    /// The record and the staging file stay for the next start.
    Deferred,
}

/// The write journal folder of one router, with its held lock.
pub(crate) struct WriteJournal {
    journal_folder: PathBuf,
    journal_lock_file: File,
    deferred_restore_holds: Mutex<Vec<DeferredRestoreHold>>,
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
            deferred_restore_holds: Mutex::new(Vec::new()),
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

    /// Whether the record of one write id stands in this journal.
    pub(crate) fn has_write_record(&self, write_id: &str) -> bool {
        resolve_record_path(&self.journal_folder, write_id).exists()
    }

    /// Replay this router's journal folder, then every other journal
    /// folder whose lock this router can take. Unreadable records stay
    /// on disk, and so does the staging file of their write
    /// id. A record a replay defers stands in
    /// [`Self::deferred_restore_holds`]. A record deferred in another
    /// folder moves into this router's folder with its staging
    /// file. If the move fails, the hold names the record in
    /// the other folder.
    pub(crate) fn replay_write_journal(&self) -> WriteJournalReplayCounts {
        let (mut counts, mut deferred_holds) = replay_journal_folder(&self.journal_folder);
        let Some(journals_folder) = self.journal_folder.parent() else {
            *self
                .deferred_restore_holds
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner()) = deferred_holds;
            return counts;
        };
        let Ok(journal_folder_entries) = std::fs::read_dir(journals_folder) else {
            *self
                .deferred_restore_holds
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner()) = deferred_holds;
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
                Ok(()) => {
                    let (other_counts, other_holds) = replay_journal_folder(&other_journal_folder);
                    counts.add_counts(other_counts);
                    for other_hold in other_holds {
                        deferred_holds.push(self.take_deferred_record(other_hold));
                    }
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(lock_error)) => {
                    tracing::warn!(%lock_error, "a write journal lock cannot be taken");
                }
            }
        }
        *self
            .deferred_restore_holds
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = deferred_holds;
        counts
    }

    /// Move one deferred record of another journal folder into this
    /// journal's folder: its staging file first, then the
    /// record. Answers the hold at its new path. A failed move puts
    /// back every file it moved and answers the hold unchanged.
    fn take_deferred_record(&self, deferred_hold: DeferredRestoreHold) -> DeferredRestoreHold {
        let Some(write_id) = deferred_hold
            .record_path
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .and_then(|file_name| file_name.strip_suffix(".journal"))
            .map(str::to_string)
        else {
            return deferred_hold;
        };
        let Some(other_journal_folder) = deferred_hold.record_path.parent() else {
            return deferred_hold;
        };
        let mut moved_file_names: Vec<String> = Vec::new();
        for file_name in [format!("{write_id}.staging"), format!("{write_id}.journal")] {
            let from_path = other_journal_folder.join(&file_name);
            let to_path = self.journal_folder.join(&file_name);
            if !from_path.exists() {
                continue;
            }
            if to_path.exists() || std::fs::rename(&from_path, &to_path).is_err() {
                for moved_file_name in &moved_file_names {
                    let _ = std::fs::rename(
                        self.journal_folder.join(moved_file_name),
                        other_journal_folder.join(moved_file_name),
                    );
                }
                tracing::warn!("a deferred write journal record could not move into this router's journal folder");
                return deferred_hold;
            }
            moved_file_names.push(file_name);
        }
        #[cfg(unix)]
        {
            let _ = File::open(&self.journal_folder).and_then(|folder_file| folder_file.sync_all());
            let _ = File::open(other_journal_folder).and_then(|folder_file| folder_file.sync_all());
        }
        DeferredRestoreHold {
            hold_key: deferred_hold.hold_key,
            record_path: resolve_record_path(&self.journal_folder, &write_id),
        }
    }

    /// The holds the last replay of this journal left.
    pub(crate) fn deferred_restore_holds(&self) -> Vec<DeferredRestoreHold> {
        self.deferred_restore_holds
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone()
    }

    /// Replay the record at `record_path`. A finished replay deletes
    /// the record, then its staging file. A record that
    /// no longer stands answers `Discarded`: another replay finished
    /// it.
    pub(crate) fn replay_record_file(&self, record_path: &Path) -> ReplayOutcome {
        let Some(journal_folder_path) = record_path.parent() else {
            return ReplayOutcome::Deferred;
        };
        let Some(write_id) = record_path
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .and_then(|file_name| file_name.strip_suffix(".journal"))
        else {
            return ReplayOutcome::Deferred;
        };
        if !record_path.exists() {
            return ReplayOutcome::Discarded;
        }
        let Some(record) = read_journal_record(record_path) else {
            return ReplayOutcome::Deferred;
        };
        let replay_outcome = replay_record_step(&record.write_step, journal_folder_path, write_id);
        if matches!(
            replay_outcome,
            ReplayOutcome::Restored | ReplayOutcome::Discarded
        ) && delete_record_file(journal_folder_path, write_id).is_ok()
        {
            delete_staging_file_of_record(journal_folder_path, write_id);
        } else if matches!(replay_outcome, ReplayOutcome::Deferred) {
            return ReplayOutcome::Deferred;
        }
        replay_outcome
    }
}

fn resolve_record_path(journal_folder: &Path, write_id: &str) -> PathBuf {
    journal_folder.join(format!("{write_id}.journal"))
}

/// Delete the staging file of one write id.
fn delete_staging_file_of_record(journal_folder: &Path, write_id: &str) {
    let _ = std::fs::remove_file(journal_folder.join(format!("{write_id}.staging")));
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

/// Read one journal record file as the current format. `None` for a
/// missing, malformed or older-format record.
fn read_journal_record(record_path: &Path) -> Option<WriteJournalRecord> {
    let record_bytes = std::fs::read(record_path).ok()?;
    let record: WriteJournalRecord = serde_json::from_slice(&record_bytes).ok()?;
    if record.journal_format != WRITE_JOURNAL_FORMAT_VERSION {
        return None;
    }
    Some(record)
}

/// Replay one recorded step of write id `write_id` in
/// `journal_folder`.
fn replay_record_step(
    write_step: &JournaledWriteStep,
    journal_folder: &Path,
    write_id: &str,
) -> ReplayOutcome {
    match write_step {
        JournaledWriteStep::WritingInPlace {
            target_path_names,
            target_identity,
            base_version,
            old_file_length_bytes,
            file_length_bytes,
            written_ranges,
            backed_up_ranges,
        } => replay_writing_in_place_record(&InPlaceRecord {
            target_path_names,
            target_identity,
            base_version,
            old_file_length_bytes: *old_file_length_bytes,
            file_length_bytes: *file_length_bytes,
            written_ranges,
            backed_up_ranges,
            backup_start_offset_byte_count: written_ranges
                .iter()
                .map(|written_range| written_range.byte_count)
                .sum(),
            staging_path: journal_folder.join(format!("{write_id}.staging")),
        }),
        JournaledWriteStep::RenamingByLink {
            from_path_names,
            to_path_names,
            source_identity,
        } => replay_renaming_by_link_record(from_path_names, to_path_names, source_identity),
    }
}

/// Replay every record of one journal folder, then delete every
/// atomic-write staging file (`.tmp` prefix), and every staging file
/// whose write id has no record file. Answers the
/// counts and one hold per deferred record.
fn replay_journal_folder(
    journal_folder: &Path,
) -> (WriteJournalReplayCounts, Vec<DeferredRestoreHold>) {
    let mut counts = WriteJournalReplayCounts::default();
    let mut deferred_holds: Vec<DeferredRestoreHold> = Vec::new();
    let Ok(folder_entries) = std::fs::read_dir(journal_folder) else {
        return (counts, deferred_holds);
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
        let record_path = resolve_record_path(journal_folder, write_id);
        let Some(record) = read_journal_record(&record_path) else {
            counts.kept_unreadable_record_count += 1;
            tracing::warn!("a write journal record cannot be read as format 1");
            continue;
        };
        let replay_outcome = replay_record_step(&record.write_step, journal_folder, write_id);
        match replay_outcome {
            ReplayOutcome::Restored => counts.restored_write_count += 1,
            ReplayOutcome::Discarded => counts.discarded_record_count += 1,
            ReplayOutcome::Deferred => {
                counts.deferred_record_count += 1;
                tracing::warn!("a write journal record is deferred to the next router start");
                deferred_holds.push(DeferredRestoreHold {
                    hold_key: hold_key_of_record(&record.write_step),
                    record_path: record_path.clone(),
                });
                continue;
            }
        }
        if delete_record_file(journal_folder, write_id).is_ok() {
            delete_staging_file_of_record(journal_folder, write_id);
        }
    }
    delete_orphaned_write_files(journal_folder);
    (counts, deferred_holds)
}

fn delete_orphaned_write_files(journal_folder: &Path) {
    let Ok(folder_entries) = std::fs::read_dir(journal_folder) else {
        return;
    };
    for folder_entry in folder_entries.flatten() {
        let entry_file_name = folder_entry.file_name().to_string_lossy().into_owned();
        let write_id_of_file = entry_file_name.strip_suffix(".staging");
        let is_orphaned = if entry_file_name.starts_with(".tmp") {
            true
        } else if let Some(write_id) = write_id_of_file {
            !resolve_record_path(journal_folder, write_id).exists()
        } else {
            false
        };
        if is_orphaned {
            let _ = std::fs::remove_file(folder_entry.path());
        }
    }
}

/// Finish a rename by link: when both names still hold the source
/// entry, remove the source name. A missing name or another entry at
/// either name discards the record.
fn replay_renaming_by_link_record(
    from_path_names: &[String],
    to_path_names: &[String],
    source_identity: &RecordedFileIdentity,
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
            Ok(entry_stat) if source_identity.matches_entry_stat(&entry_stat) => {}
            Ok(_) | Err(FileServiceRefusal::NotFound) => return ReplayOutcome::Discarded,
            Err(_) => return ReplayOutcome::Deferred,
        }
    }
    match remove_entry_in_change_folder(&from_folder, from_entry_name) {
        Ok(()) => ReplayOutcome::Restored,
        Err(_) => ReplayOutcome::Deferred,
    }
}

/// One in-place write record, with the path of its staging file and
/// the offset of the old bytes in it.
struct InPlaceRecord<'record> {
    target_path_names: &'record [String],
    target_identity: &'record RecordedFileIdentity,
    base_version: &'record str,
    old_file_length_bytes: u64,
    file_length_bytes: u64,
    written_ranges: &'record [WrittenRange],
    backed_up_ranges: &'record [WrittenRange],
    backup_start_offset_byte_count: u64,
    staging_path: PathBuf,
}

/// Put the backed-up bytes of an in-place commit back into the
/// target. The record is discarded with no write when the target name
/// is missing or names another file, when the target stands at the
/// recorded base version (compared without its volume field), when
/// the staging file is missing, or when the target holds a byte that
/// is neither its old byte nor a byte this commit wrote. A folder or
/// target that cannot be read, or a failed restore, defers the record.
fn replay_writing_in_place_record(in_place_record: &InPlaceRecord<'_>) -> ReplayOutcome {
    let Some(entry_name) = in_place_record.target_path_names.last() else {
        return ReplayOutcome::Discarded;
    };
    let change_folder =
        match open_change_folder(&parent_path_names(in_place_record.target_path_names)) {
            Ok(change_folder) => change_folder,
            Err(_) => return ReplayOutcome::Deferred,
        };
    let entry_stat = match find_entry_in_change_folder(&change_folder, entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(FileServiceRefusal::NotFound) => return ReplayOutcome::Discarded,
        Err(_) => return ReplayOutcome::Deferred,
    };
    if !in_place_record
        .target_identity
        .matches_entry_stat(&entry_stat)
    {
        tracing::warn!("a write journal target identity differs at replay");
        return ReplayOutcome::Discarded;
    }
    if file_version_without_volume(&entry_stat.file_version)
        == file_version_without_volume(in_place_record.base_version)
    {
        return ReplayOutcome::Discarded;
    }
    if !in_place_record.staging_path.exists() {
        tracing::warn!("a write journal record has no staging file; the target stays as it is");
        return ReplayOutcome::Discarded;
    }
    let mut target_file = match open_verified_regular_file_at(
        &change_folder.folder,
        entry_name,
        &entry_stat.identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok((target_file, _metadata)) => target_file,
        Err(_) => return ReplayOutcome::Deferred,
    };
    match is_target_holding_old_or_written_bytes(&mut target_file, in_place_record) {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("a write journal target holds bytes this write did not write; the target stays as it is");
            return ReplayOutcome::Discarded;
        }
        Err(_) => return ReplayOutcome::Deferred,
    }
    match restore_backed_up_bytes(
        &mut target_file,
        in_place_record.old_file_length_bytes,
        &in_place_record.staging_path,
        in_place_record.backup_start_offset_byte_count,
        in_place_record.backed_up_ranges,
    ) {
        Ok(()) => ReplayOutcome::Restored,
        Err(_) => ReplayOutcome::Deferred,
    }
}

/// One run of target bytes a replay compares: its target offset and
/// length, the staging file offset of its old bytes when the commit
/// backed them up, and the staging file offset of its written bytes
/// when the commit wrote them. A run with neither holds
/// bytes past the old length that the commit did not write: they read
/// as zero.
struct ComparedRun {
    start_offset_byte_count: u64,
    byte_count: u64,
    backup_offset_byte_count: Option<u64>,
    staging_offset_byte_count: Option<u64>,
}

/// Whether the target holds only bytes the in-place commit leaves:
/// its length lies between the old and the new length, each byte of a
/// backed-up range equals its old byte or its written byte, and each
/// byte past the old length equals its written byte, or zero where the
/// commit wrote none.
///
/// Example: old `abcdefghij`, written range (0, 4) with `QRST`. The
/// target `QRcdefghij` gives `true`; `ABCDEFGHIJKL` gives `false`.
///
/// # Errors
/// The first failed read of the target or the staging file.
fn is_target_holding_old_or_written_bytes(
    target_file: &mut File,
    in_place_record: &InPlaceRecord<'_>,
) -> io::Result<bool> {
    let current_length_bytes = target_file.metadata()?.len();
    let shortest_length_bytes = in_place_record
        .old_file_length_bytes
        .min(in_place_record.file_length_bytes);
    let longest_length_bytes = in_place_record
        .old_file_length_bytes
        .max(in_place_record.file_length_bytes);
    if current_length_bytes < shortest_length_bytes || current_length_bytes > longest_length_bytes {
        return Ok(false);
    }
    let compared_runs = list_compared_runs(in_place_record, current_length_bytes);
    let mut staging_file = File::open(&in_place_record.staging_path)?;
    for compared_run in &compared_runs {
        let mut compared_byte_count: u64 = 0;
        while compared_byte_count < compared_run.byte_count {
            let chunk_byte_count =
                (compared_run.byte_count - compared_byte_count).min(COMPARED_CHUNK_BYTE_COUNT);
            let target_bytes = read_bytes_at(
                target_file,
                compared_run.start_offset_byte_count + compared_byte_count,
                chunk_byte_count,
            )?;
            let backup_bytes = match compared_run.backup_offset_byte_count {
                Some(backup_offset_byte_count) => Some(read_bytes_at(
                    &mut staging_file,
                    backup_offset_byte_count + compared_byte_count,
                    chunk_byte_count,
                )?),
                None => None,
            };
            let staging_bytes = match compared_run.staging_offset_byte_count {
                Some(staging_offset_byte_count) => Some(read_bytes_at(
                    &mut staging_file,
                    staging_offset_byte_count + compared_byte_count,
                    chunk_byte_count,
                )?),
                None => None,
            };
            for (byte_index, target_byte) in target_bytes.iter().enumerate() {
                let is_old_byte = backup_bytes
                    .as_ref()
                    .is_some_and(|backup_bytes| backup_bytes[byte_index] == *target_byte);
                let is_written_byte = staging_bytes
                    .as_ref()
                    .is_some_and(|staging_bytes| staging_bytes[byte_index] == *target_byte);
                let is_unwritten_zero =
                    backup_bytes.is_none() && staging_bytes.is_none() && *target_byte == 0;
                if !is_old_byte && !is_written_byte && !is_unwritten_zero {
                    return Ok(false);
                }
            }
            compared_byte_count += chunk_byte_count;
        }
    }
    Ok(true)
}

/// The byte count one compare step reads from each file.
const COMPARED_CHUNK_BYTE_COUNT: u64 = 64 * 1024;

/// The runs of the target below `current_length_bytes` that a replay
/// compares: each backed-up range, then the part past the old length,
/// split at every written range.
fn list_compared_runs(
    in_place_record: &InPlaceRecord<'_>,
    current_length_bytes: u64,
) -> Vec<ComparedRun> {
    let mut staging_offset_by_range_index: Vec<u64> = Vec::new();
    let mut staging_offset_byte_count: u64 = 0;
    for written_range in in_place_record.written_ranges {
        staging_offset_by_range_index.push(staging_offset_byte_count);
        staging_offset_byte_count += written_range.byte_count;
    }
    let find_staging_offset = |target_offset_byte_count: u64| -> Option<u64> {
        in_place_record
            .written_ranges
            .iter()
            .zip(&staging_offset_by_range_index)
            .find(|(written_range, _staging_offset)| {
                target_offset_byte_count >= written_range.start_offset_byte_count
                    && target_offset_byte_count
                        < written_range.start_offset_byte_count + written_range.byte_count
            })
            .map(|(written_range, staging_offset)| {
                staging_offset + (target_offset_byte_count - written_range.start_offset_byte_count)
            })
    };
    let mut compared_runs: Vec<ComparedRun> = Vec::new();
    let mut backup_offset_byte_count = in_place_record.backup_start_offset_byte_count;
    for backed_up_range in in_place_record.backed_up_ranges {
        let run_end_byte_count = (backed_up_range.start_offset_byte_count
            + backed_up_range.byte_count)
            .min(current_length_bytes);
        if run_end_byte_count > backed_up_range.start_offset_byte_count {
            compared_runs.push(ComparedRun {
                start_offset_byte_count: backed_up_range.start_offset_byte_count,
                byte_count: run_end_byte_count - backed_up_range.start_offset_byte_count,
                backup_offset_byte_count: Some(backup_offset_byte_count),
                staging_offset_byte_count: find_staging_offset(
                    backed_up_range.start_offset_byte_count,
                ),
            });
        }
        backup_offset_byte_count += backed_up_range.byte_count;
    }
    let mut growth_offset_byte_count = in_place_record.old_file_length_bytes;
    for written_range in in_place_record.written_ranges {
        let written_end_byte_count =
            written_range.start_offset_byte_count + written_range.byte_count;
        if written_end_byte_count <= growth_offset_byte_count
            || growth_offset_byte_count >= current_length_bytes
        {
            continue;
        }
        let written_start_byte_count = written_range
            .start_offset_byte_count
            .max(growth_offset_byte_count);
        if written_start_byte_count > growth_offset_byte_count {
            compared_runs.push(ComparedRun {
                start_offset_byte_count: growth_offset_byte_count,
                byte_count: written_start_byte_count.min(current_length_bytes)
                    - growth_offset_byte_count,
                backup_offset_byte_count: None,
                staging_offset_byte_count: None,
            });
        }
        let written_run_end_byte_count = written_end_byte_count.min(current_length_bytes);
        if written_run_end_byte_count > written_start_byte_count {
            compared_runs.push(ComparedRun {
                start_offset_byte_count: written_start_byte_count,
                byte_count: written_run_end_byte_count - written_start_byte_count,
                backup_offset_byte_count: None,
                staging_offset_byte_count: find_staging_offset(written_start_byte_count),
            });
        }
        growth_offset_byte_count = written_end_byte_count;
    }
    if growth_offset_byte_count < current_length_bytes {
        compared_runs.push(ComparedRun {
            start_offset_byte_count: growth_offset_byte_count,
            byte_count: current_length_bytes - growth_offset_byte_count,
            backup_offset_byte_count: None,
            staging_offset_byte_count: None,
        });
    }
    compared_runs
}

/// Read `byte_count` bytes of `source_file` from `start_offset_byte_count`.
///
/// # Errors
/// The failed seek, or a read that ends before `byte_count` bytes.
fn read_bytes_at(
    source_file: &mut File,
    start_offset_byte_count: u64,
    byte_count: u64,
) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    source_file.seek(SeekFrom::Start(start_offset_byte_count))?;
    let mut read_bytes = vec![0u8; usize::try_from(byte_count).unwrap_or(usize::MAX)];
    source_file.read_exact(&mut read_bytes)?;
    Ok(read_bytes)
}
