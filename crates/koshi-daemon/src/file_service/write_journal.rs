//! The file service write journal: one record file per running
//! write commit in `file-service-writes`, and the replay that puts
//! a half-committed target back whole at the next router start.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use koshi_ipc::file_service::{FileServiceRefusal, WrittenRange};
use serde::{Deserialize, Serialize};

use super::write::{
    find_entry_in_change_folder, open_change_folder, remove_entry_in_change_folder,
};
use super::*;

#[cfg(test)]
mod tests;

/// The folder name of the write journal under the state directory.
pub(crate) const FILE_SERVICE_WRITE_JOURNAL_FOLDER_NAME: &str = "file-service-writes";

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
    /// A replace commit recorded its temporary entry. The backup
    /// name stands on Windows only, from the replace backup.
    Replacing {
        target_path_names: Vec<String>,
        temporary_entry_name: String,
        replaced_backup_entry_name: Option<String>,
    },
    /// An in-place commit recorded its backup file. The backup file
    /// holds the backed-up range bytes concatenated in range order.
    WritingInPlace {
        target_path_names: Vec<String>,
        target_identity_key: String,
        backup_file_name: String,
        old_file_length_bytes: u64,
        backed_up_ranges: Vec<WrittenRange>,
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

/// How one journal record replay ended.
enum ReplayOutcome {
    /// The restore or cleanup finished. The record goes.
    Restored,
    /// The target is proven missing or proven another file. The
    /// record and the backup go.
    Discarded,
    /// The folder or the target cannot be reached, or a copy or
    /// sync failed. The record and the backup stay for the next start.
    Deferred,
}

/// The write journal folder of one router.
pub(crate) struct WriteJournal {
    journal_folder: PathBuf,
}

impl WriteJournal {
    /// Open the write journal under `state_directory`, creating the
    /// folder as a private directory.
    pub(crate) fn open_write_journal(state_directory: &Path) -> io::Result<WriteJournal> {
        let journal_folder = state_directory.join(FILE_SERVICE_WRITE_JOURNAL_FOLDER_NAME);
        koshi_paths::ensure_private_directory(&journal_folder)?;
        Ok(WriteJournal { journal_folder })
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

    fn resolve_record_path(&self, write_id: &str) -> PathBuf {
        self.journal_folder.join(format!("{write_id}.journal"))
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
        koshi_storage::atomic::write_atomic(&self.resolve_record_path(write_id), &record_bytes)
            .map_err(|storage_error| io::Error::other(storage_error.to_string()))
    }

    /// Delete one write record and sync the journal folder on Unix.
    pub(crate) fn delete_write_record(&self, write_id: &str) -> io::Result<()> {
        match std::fs::remove_file(self.resolve_record_path(write_id)) {
            Ok(()) => {}
            Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => {}
            Err(remove_error) => return Err(remove_error),
        }
        #[cfg(unix)]
        {
            File::open(&self.journal_folder)?.sync_all()?;
        }
        Ok(())
    }

    /// Replay every journal record at router start. Unreadable
    /// records stay on disk. Staging and backup files no record
    /// names are deleted after the records.
    pub(crate) fn replay_write_journal(&self) -> WriteJournalReplayCounts {
        let mut counts = WriteJournalReplayCounts::default();
        let folder_entries = match std::fs::read_dir(&self.journal_folder) {
            Ok(folder_entries) => folder_entries,
            Err(_) => return counts,
        };
        let mut record_file_names: Vec<String> = Vec::new();
        for folder_entry in folder_entries.flatten() {
            let entry_file_name = folder_entry.file_name().to_string_lossy().into_owned();
            if entry_file_name.ends_with(".journal") {
                record_file_names.push(entry_file_name);
            }
        }
        record_file_names.sort();
        let mut named_backup_file_names: Vec<String> = Vec::new();
        for record_file_name in &record_file_names {
            let record_path = self.journal_folder.join(record_file_name);
            let record_bytes = match std::fs::read(&record_path) {
                Ok(record_bytes) => record_bytes,
                Err(_) => {
                    counts.kept_unreadable_record_count += 1;
                    tracing::warn!("a write journal record cannot be read");
                    continue;
                }
            };
            let record: WriteJournalRecord =
                match serde_json::from_slice::<WriteJournalRecord>(&record_bytes) {
                    Ok(record) if record.journal_format == WRITE_JOURNAL_FORMAT_VERSION => record,
                    _ => {
                        counts.kept_unreadable_record_count += 1;
                        tracing::warn!("a write journal record cannot be read as format 1");
                        continue;
                    }
                };
            let write_id = record_file_name.trim_end_matches(".journal").to_string();
            match &record.write_step {
                JournaledWriteStep::WritingInPlace {
                    backup_file_name, ..
                } => {
                    named_backup_file_names.push(backup_file_name.clone());
                }
                JournaledWriteStep::Replacing { .. } => {}
            }
            match self.replay_one_record(&write_id, &record.write_step) {
                ReplayOutcome::Restored => {
                    counts.restored_write_count += 1;
                    let _ = self.delete_write_record(&write_id);
                }
                ReplayOutcome::Discarded => {
                    counts.discarded_record_count += 1;
                    let _ = self.delete_write_record(&write_id);
                }
                ReplayOutcome::Deferred => {
                    counts.deferred_record_count += 1;
                    tracing::warn!("a write journal record is deferred to the next router start");
                }
            }
        }
        self.delete_orphaned_write_files(&named_backup_file_names);
        counts
    }

    fn delete_orphaned_write_files(&self, named_backup_file_names: &[String]) {
        let folder_entries = match std::fs::read_dir(&self.journal_folder) {
            Ok(folder_entries) => folder_entries,
            Err(_) => return,
        };
        for folder_entry in folder_entries.flatten() {
            let entry_file_name = folder_entry.file_name().to_string_lossy().into_owned();
            let is_staging_file = entry_file_name.ends_with(".staging");
            let is_backup_file = entry_file_name.ends_with(".backup");
            let is_atomic_staging_file = entry_file_name.starts_with(".tmp");
            let is_named_backup = named_backup_file_names
                .iter()
                .any(|name| name == &entry_file_name);
            if (is_staging_file || is_atomic_staging_file || (is_backup_file && !is_named_backup))
                && !entry_file_name.is_empty()
            {
                let _ = std::fs::remove_file(folder_entry.path());
            }
        }
    }

    fn replay_one_record(&self, write_id: &str, write_step: &JournaledWriteStep) -> ReplayOutcome {
        match write_step {
            JournaledWriteStep::Replacing {
                target_path_names,
                temporary_entry_name,
                replaced_backup_entry_name,
            } => self.replay_replacing_record(
                write_id,
                target_path_names,
                temporary_entry_name,
                replaced_backup_entry_name.as_deref(),
            ),
            JournaledWriteStep::WritingInPlace {
                target_path_names,
                target_identity_key,
                backup_file_name,
                old_file_length_bytes,
                backed_up_ranges,
            } => self.replay_writing_in_place_record(
                write_id,
                target_path_names,
                target_identity_key,
                backup_file_name,
                *old_file_length_bytes,
                backed_up_ranges,
            ),
        }
    }

    fn replay_replacing_record(
        &self,
        _write_id: &str,
        target_path_names: &[String],
        temporary_entry_name: &str,
        replaced_backup_entry_name: Option<&str>,
    ) -> ReplayOutcome {
        let parent_names = parent_path_names(target_path_names);
        let change_folder = match open_change_folder(&parent_names) {
            Ok(change_folder) => change_folder,
            Err(_) => return ReplayOutcome::Deferred,
        };
        if let Ok(temporary_stat) =
            find_entry_in_change_folder(&change_folder, temporary_entry_name)
        {
            if temporary_stat.entry_kind == FileEntryKind::RegularFile {
                remove_entry_in_change_folder(&change_folder, temporary_entry_name);
            }
        }
        #[cfg(windows)]
        {
            if let Some(backup_entry_name) = replaced_backup_entry_name {
                let Some(target_entry_name) = target_path_names.last() else {
                    return ReplayOutcome::Discarded;
                };
                let target_stands =
                    find_entry_in_change_folder(&change_folder, target_entry_name).is_ok();
                let backup_stands =
                    find_entry_in_change_folder(&change_folder, backup_entry_name).is_ok();
                if !target_stands && backup_stands {
                    if super::write::rename_entry_in_change_folder_windows(
                        &change_folder.folder,
                        backup_entry_name,
                        target_entry_name,
                    )
                    .is_err()
                    {
                        return ReplayOutcome::Deferred;
                    }
                } else if target_stands && backup_stands {
                    remove_entry_in_change_folder(&change_folder, backup_entry_name);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = replaced_backup_entry_name;
        }
        ReplayOutcome::Restored
    }

    fn replay_writing_in_place_record(
        &self,
        _write_id: &str,
        target_path_names: &[String],
        target_identity_key: &str,
        backup_file_name: &str,
        old_file_length_bytes: u64,
        backed_up_ranges: &[WrittenRange],
    ) -> ReplayOutcome {
        let parent_names = parent_path_names(target_path_names);
        let change_folder = match open_change_folder(&parent_names) {
            Ok(change_folder) => change_folder,
            Err(_) => return ReplayOutcome::Deferred,
        };
        let Some(entry_name) = target_path_names.last().cloned() else {
            return ReplayOutcome::Discarded;
        };
        let entry_stat = match find_entry_in_change_folder(&change_folder, &entry_name) {
            Ok(entry_stat) => entry_stat,
            Err(FileServiceRefusal::NotFound) => {
                let _ = std::fs::remove_file(self.journal_folder.join(backup_file_name));
                return ReplayOutcome::Discarded;
            }
            Err(_) => return ReplayOutcome::Deferred,
        };
        if entry_stat.identity_key != target_identity_key {
            tracing::warn!("a write journal target identity differs at replay");
            let _ = std::fs::remove_file(self.journal_folder.join(backup_file_name));
            return ReplayOutcome::Discarded;
        }
        let (mut target_file, _metadata) = match open_verified_regular_file_at(
            &change_folder.folder,
            &entry_name,
            target_identity_key,
            FileOpenAccess::ReadWrite,
        ) {
            Ok(opened) => opened,
            Err(_) => return ReplayOutcome::Deferred,
        };
        let backup_path = self.journal_folder.join(backup_file_name);
        let mut backup_file = match File::open(&backup_path) {
            Ok(backup_file) => backup_file,
            Err(_) => return ReplayOutcome::Deferred,
        };
        let mut backup_offset_byte_count: u64 = 0;
        for backed_up_range in backed_up_ranges {
            if copy_backup_range(
                &mut backup_file,
                backup_offset_byte_count,
                backed_up_range,
                &mut target_file,
            )
            .is_err()
            {
                return ReplayOutcome::Deferred;
            }
            backup_offset_byte_count += backed_up_range.byte_count;
        }
        if target_file.set_len(old_file_length_bytes).is_err() || target_file.sync_all().is_err() {
            return ReplayOutcome::Deferred;
        }
        drop(backup_file);
        drop(target_file);
        let _ = std::fs::remove_file(&backup_path);
        ReplayOutcome::Restored
    }
}

fn copy_backup_range(
    backup_file: &mut File,
    backup_offset_byte_count: u64,
    backed_up_range: &WrittenRange,
    target_file: &mut File,
) -> io::Result<()> {
    backup_file.seek(SeekFrom::Start(backup_offset_byte_count))?;
    target_file.seek(SeekFrom::Start(backed_up_range.start_offset_byte_count))?;
    let mut remaining_byte_count = backed_up_range.byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = backup_file.read(&mut transfer_buffer[..wanted_byte_count])?;
        if read_byte_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the backup ended inside a range",
            ));
        }
        target_file.write_all(&transfer_buffer[..read_byte_count])?;
        remaining_byte_count -= read_byte_count as u64;
    }
    Ok(())
}
