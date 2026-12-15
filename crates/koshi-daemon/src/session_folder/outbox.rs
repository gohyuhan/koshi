//! The outbox: finished writes that wait for desk. An entry stays until
//! a save succeeds or the person discards it. The outbox has no byte
//! limit and survives unmount.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::spool::FinishedWrite;
use super::write_log::{WriteLog, WriteLogError};

/// What an outbox entry waits for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum OutboxEntryState {
    /// The sender may send the entry.
    WaitingToSend,
    /// The next attach asks `[Send] [Discard] [Show]`.
    NeedsChoice,
    /// Desk's file changed since the base version: ask whether to
    /// overwrite it, save this copy under another name, or discard.
    ChangedOnDesk,
    /// Desk's file is gone: ask whether to create it again, keep it on
    /// this machine, or discard.
    GoneFromDesk,
    /// Desk refused the save with a reason. The entry stays in the
    /// outbox.
    Refused {
        /// The reason sentence shown to the person.
        reason_text: String,
    },
}

/// The stored metadata of one outbox entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OutboxMeta {
    pub path_names: Vec<String>,
    pub base_version: String,
    pub file_length_bytes: u64,
    pub state: OutboxEntryState,
}

/// A point-in-time copy of one outbox entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboxSnapshot {
    pub entry_number: u64,
    pub meta: OutboxMeta,
    pub revision: u64,
    pub finished_write: FinishedWrite,
}

/// The summary of one outbox entry shown to a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntrySummary {
    pub entry_number: u64,
    pub path_names: Vec<String>,
    pub base_version: String,
    pub file_length_bytes: u64,
    pub state: OutboxEntryState,
}

/// Why an outbox operation failed.
#[derive(Debug)]
pub(crate) enum OutboxError {
    /// The requested entry number is not held.
    NotFound,
    /// The filesystem operation failed.
    Io(io::Error),
    /// The entry log could not take the bytes.
    WriteLog(WriteLogError),
}

impl From<io::Error> for OutboxError {
    fn from(io_error: io::Error) -> Self {
        OutboxError::Io(io_error)
    }
}

impl From<WriteLogError> for OutboxError {
    fn from(write_log_error: WriteLogError) -> Self {
        match write_log_error {
            WriteLogError::Io(io_error) => OutboxError::Io(io_error),
            WriteLogError::NoSpace => OutboxError::WriteLog(WriteLogError::NoSpace),
        }
    }
}

struct OutboxEntry {
    entry_number: u64,
    meta: Mutex<OutboxMeta>,
    log: Mutex<WriteLog>,
    revision: AtomicU64,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

/// The outbox of one session folder.
pub(crate) struct Outbox {
    folder_path: PathBuf,
    entries_by_number: Mutex<BTreeMap<u64, Arc<OutboxEntry>>>,
    creation_lock: Mutex<()>,
    next_entry_number: Mutex<u64>,
}

impl Outbox {
    /// Open the outbox in `folder_path`, creating the folder mode 0700.
    pub(crate) fn open(folder_path: &Path) -> io::Result<Outbox> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut entries_by_number = BTreeMap::new();
        let mut highest_entry_number = 0u64;
        for folder_entry in std::fs::read_dir(folder_path)? {
            let folder_entry = folder_entry?;
            let file_name = folder_entry.file_name();
            let file_name_text = file_name.to_string_lossy();
            let Some(number_text) = file_name_text.strip_suffix(".meta") else {
                continue;
            };
            let Ok(entry_number) = number_text.parse::<u64>() else {
                continue;
            };
            highest_entry_number = highest_entry_number.max(entry_number);
            let meta_file_path = folder_path.join(format!("{entry_number}.meta"));
            let data_file_path = folder_path.join(format!("{entry_number}.data"));
            let meta = match read_outbox_meta_file(&meta_file_path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let log = match WriteLog::open(data_file_path.clone()) {
                Ok(log) => log,
                Err(_) => continue,
            };
            entries_by_number.insert(
                entry_number,
                Arc::new(OutboxEntry {
                    entry_number,
                    meta: Mutex::new(meta),
                    log: Mutex::new(log),
                    revision: AtomicU64::new(1),
                    meta_file_path,
                    data_file_path,
                }),
            );
        }
        Ok(Outbox {
            folder_path: folder_path.to_path_buf(),
            entries_by_number: Mutex::new(entries_by_number),
            creation_lock: Mutex::new(()),
            next_entry_number: Mutex::new(highest_entry_number + 1),
        })
    }

    fn find_entry(&self, entry_number: u64) -> Option<Arc<OutboxEntry>> {
        self.entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&entry_number)
            .cloned()
    }

    fn find_entry_number_by_path(&self, path_names: &[String]) -> Option<u64> {
        self.entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .find(|(_, entry)| {
                entry
                    .meta
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .path_names
                    == path_names
            })
            .map(|(entry_number, _)| *entry_number)
    }

    /// Add a finished write to the outbox. An entry for the same path
    /// keeps its number; its bytes and file length become the new
    /// resulting file. Returns the entry number and its revision.
    pub(crate) fn merge_finished_write(
        &self,
        finished_write: FinishedWrite,
        state: OutboxEntryState,
    ) -> Result<(u64, u64), OutboxError> {
        let existing_entry_number = self.find_entry_number_by_path(&finished_write.path_names);
        if let Some(entry_number) = existing_entry_number {
            let entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
            self.append_finished_write_to_entry(&entry, &finished_write, state)?;
            let revision = entry.revision.fetch_add(1, Ordering::SeqCst) + 1;
            return Ok((entry_number, revision));
        }
        let _creation_guard = self
            .creation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry_number) = self.find_entry_number_by_path(&finished_write.path_names) {
            let entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
            self.append_finished_write_to_entry(&entry, &finished_write, state)?;
            let revision = entry.revision.fetch_add(1, Ordering::SeqCst) + 1;
            return Ok((entry_number, revision));
        }
        let entry_number = {
            let mut next_entry_number = self
                .next_entry_number
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let entry_number = *next_entry_number;
            *next_entry_number += 1;
            entry_number
        };
        let meta_file_path = self.folder_path.join(format!("{entry_number}.meta"));
        let data_file_path = self.folder_path.join(format!("{entry_number}.data"));
        let log = WriteLog::create(data_file_path.clone())?;
        let entry = Arc::new(OutboxEntry {
            entry_number,
            meta: Mutex::new(OutboxMeta {
                path_names: finished_write.path_names.clone(),
                base_version: finished_write.base_version.clone(),
                file_length_bytes: finished_write.file_length_bytes,
                state: state.clone(),
            }),
            log: Mutex::new(log),
            revision: AtomicU64::new(1),
            meta_file_path,
            data_file_path,
        });
        self.append_finished_write_to_entry(&entry, &finished_write, state)?;
        write_outbox_meta_file(
            &entry.meta_file_path,
            &entry
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        )?;
        self.entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(entry_number, entry);
        Ok((entry_number, 1))
    }

    fn append_finished_write_to_entry(
        &self,
        entry: &OutboxEntry,
        finished_write: &FinishedWrite,
        state: OutboxEntryState,
    ) -> Result<(), OutboxError> {
        let mut log = entry
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.append_truncate(finished_write.file_length_bytes, &self.folder_path)?;
        let mut range_bytes_offset = 0usize;
        for written_range in &finished_write.written_ranges {
            let byte_count = usize::try_from(written_range.byte_count).map_err(|_| {
                OutboxError::WriteLog(WriteLogError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the outbox range is too large",
                )))
            })?;
            let range_slice =
                &finished_write.range_bytes[range_bytes_offset..range_bytes_offset + byte_count];
            log.append_write(
                written_range.start_offset_byte_count,
                range_slice,
                &self.folder_path,
            )?;
            range_bytes_offset += byte_count;
        }
        let mut meta = entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        meta.base_version = finished_write.base_version.clone();
        meta.file_length_bytes = finished_write.file_length_bytes;
        meta.state = state;
        write_outbox_meta_file(&entry.meta_file_path, &meta)?;
        Ok(())
    }

    /// Every outbox entry, ordered by entry number.
    pub(crate) fn list_entries(&self) -> Vec<OutboxEntrySummary> {
        let entries: Vec<Arc<OutboxEntry>> = self
            .entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        entries
            .into_iter()
            .map(|entry| {
                let meta = entry
                    .meta
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone();
                OutboxEntrySummary {
                    entry_number: entry.entry_number,
                    path_names: meta.path_names,
                    base_version: meta.base_version,
                    file_length_bytes: meta.file_length_bytes,
                    state: meta.state,
                }
            })
            .collect()
    }

    /// Whether the outbox holds no entry.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty()
    }

    /// Take a snapshot of one entry.
    pub(crate) fn snapshot(&self, entry_number: u64) -> Result<OutboxSnapshot, OutboxError> {
        let entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let meta = entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let log = entry
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let file_length_bytes = log.file_length_bytes();
        let (written_ranges, range_bytes) = log.snapshot_ranges_and_bytes()?;
        Ok(OutboxSnapshot {
            entry_number,
            meta: meta.clone(),
            revision: entry.revision.load(Ordering::SeqCst),
            finished_write: FinishedWrite {
                path_names: meta.path_names,
                base_version: meta.base_version,
                base_file_length_bytes: 0,
                file_length_bytes,
                written_ranges,
                range_bytes,
            },
        })
    }

    /// Set one entry's state.
    pub(crate) fn set_state(
        &self,
        entry_number: u64,
        state: OutboxEntryState,
    ) -> Result<(), OutboxError> {
        let entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let mut meta = entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        meta.state = state;
        write_outbox_meta_file(&entry.meta_file_path, &meta)?;
        Ok(())
    }

    /// Record a successful save. When no edit arrived during the send,
    /// removes the entry and returns `true`. Otherwise moves the base
    /// to `new_version`, keeps the entry waiting to send, and returns
    /// `false`.
    pub(crate) fn finish_save(
        &self,
        entry_number: u64,
        sent_revision: u64,
        new_version: &str,
    ) -> Result<bool, OutboxError> {
        let entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        if entry.revision.load(Ordering::SeqCst) == sent_revision {
            self.remove_entry(entry_number)?;
            return Ok(true);
        }
        {
            let mut meta = entry
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            meta.base_version = new_version.to_string();
            meta.state = OutboxEntryState::WaitingToSend;
            write_outbox_meta_file(&entry.meta_file_path, &meta)?;
        }
        Ok(false)
    }

    /// Mark every waiting entry as needing the person's choice.
    pub(crate) fn mark_waiting_as_needing_choice(&self) -> Result<(), OutboxError> {
        let entry_numbers: Vec<u64> = self
            .entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .keys()
            .copied()
            .collect();
        for entry_number in entry_numbers {
            let entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
            let mut meta = entry
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if meta.state == OutboxEntryState::WaitingToSend {
                meta.state = OutboxEntryState::NeedsChoice;
                write_outbox_meta_file(&entry.meta_file_path, &meta)?;
            }
        }
        Ok(())
    }

    /// Remove one entry and its files.
    pub(crate) fn remove_entry(&self, entry_number: u64) -> Result<(), OutboxError> {
        let removed_entry = self
            .entries_by_number
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&entry_number);
        let entry = removed_entry.ok_or(OutboxError::NotFound)?;
        let _ = std::fs::remove_file(&entry.meta_file_path);
        let _ = std::fs::remove_file(&entry.data_file_path);
        Ok(())
    }
}

fn read_outbox_meta_file(meta_file_path: &Path) -> io::Result<OutboxMeta> {
    let meta_bytes = std::fs::read(meta_file_path)?;
    serde_json::from_slice(&meta_bytes).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the outbox meta did not decode: {json_error}"),
        )
    })
}

fn write_outbox_meta_file(meta_file_path: &Path, meta: &OutboxMeta) -> io::Result<()> {
    let meta_bytes = serde_json::to_vec(meta).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the outbox meta did not encode: {json_error}"),
        )
    })?;
    let new_meta_path = meta_file_path.with_extension("meta.new");
    let mut open_options = OpenOptions::new();
    open_options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    let mut meta_file = open_options.open(&new_meta_path)?;
    meta_file.write_all(&meta_bytes)?;
    meta_file.sync_all()?;
    std::fs::rename(&new_meta_path, meta_file_path)
}

#[cfg(test)]
mod tests;
