//! The outbox: finished writes that wait for desk. An entry stays until
//! a save succeeds or the person discards it. The outbox has no byte
//! limit and survives unmount.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::lock;
use super::spool::{sync_directory, write_meta_file, FinishedWrite};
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
    /// The stored files could not be read. The files stay untouched.
    Unreadable {
        /// Why the entry could not be read.
        reason_text: String,
    },
}

/// The stored metadata of one outbox entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OutboxMeta {
    pub path_names: Vec<String>,
    pub base_version: String,
    pub base_file_length_bytes: u64,
    pub file_length_bytes: u64,
    pub outbox_state: OutboxEntryState,
}

/// A point-in-time copy of one outbox entry.
#[derive(Debug)]
pub(crate) struct OutboxSnapshot {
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
    pub outbox_state: OutboxEntryState,
}

/// Why an outbox operation failed.
#[derive(Debug)]
pub(crate) enum OutboxError {
    /// The requested entry number is not held.
    NotFound,
    /// The person's answer does not apply to the entry's state.
    WrongState {
        /// The entry's state when the answer arrived.
        current_state: OutboxEntryState,
    },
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

#[derive(Default)]
struct OutboxIndex {
    entries_by_number: BTreeMap<u64, Arc<OutboxEntry>>,
    number_by_path: BTreeMap<Vec<String>, u64>,
}

/// The outbox of one session folder.
pub(crate) struct Outbox {
    folder_path: PathBuf,
    index: Mutex<OutboxIndex>,
    unreadable_entries: Mutex<Vec<OutboxEntrySummary>>,

    mutation_lock: Mutex<()>,
    next_entry_number: Mutex<u64>,
}

impl Outbox {
    /// Open the outbox in `folder_path`, creating the folder mode 0700.
    /// An entry whose files cannot be read stays untouched and is
    /// listed as `Unreadable`.
    pub(crate) fn open(folder_path: &Path) -> io::Result<Outbox> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut index = OutboxIndex::default();
        let mut unreadable_entries = Vec::new();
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
                Err(read_error) => {
                    unreadable_entries.push(unreadable_summary(
                        entry_number,
                        format!("the outbox entry metadata could not be read: {read_error}"),
                    ));
                    continue;
                }
            };
            let log = match WriteLog::open(data_file_path.clone()) {
                Ok(log) => log,
                Err(read_error) => {
                    unreadable_entries.push(unreadable_summary(
                        entry_number,
                        format!("the outbox entry data could not be read: {read_error}"),
                    ));
                    continue;
                }
            };
            if index
                .number_by_path
                .insert(meta.path_names.clone(), entry_number)
                .is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "two outbox entries name the same path",
                ));
            }
            index.entries_by_number.insert(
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
            index: Mutex::new(index),
            unreadable_entries: Mutex::new(unreadable_entries),

            mutation_lock: Mutex::new(()),
            next_entry_number: Mutex::new(highest_entry_number + 1),
        })
    }

    fn find_entry(&self, entry_number: u64) -> Option<Arc<OutboxEntry>> {
        lock(&self.index)
            .entries_by_number
            .get(&entry_number)
            .cloned()
    }

    fn find_entry_by_path(&self, path_names: &[String]) -> Option<Arc<OutboxEntry>> {
        let index = lock(&self.index);
        let entry_number = index.number_by_path.get(path_names)?;
        index.entries_by_number.get(entry_number).cloned()
    }

    pub(super) fn entry_path(&self, entry_number: u64) -> Option<Vec<String>> {
        let outbox_entry = self.find_entry(entry_number)?;
        let meta = lock(&outbox_entry.meta);
        Some(meta.path_names.clone())
    }

    /// Add a finished write to the outbox. An entry for the same path
    /// keeps its number; its bytes and file length become the new
    /// resulting file. Returns the entry number and its revision.
    pub(crate) fn merge_finished_write(
        &self,
        finished_write: FinishedWrite,
        outbox_state: OutboxEntryState,
    ) -> Result<(u64, u64), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(outbox_entry) = self.find_entry_by_path(&finished_write.path_names) {
            let revision =
                self.append_finished_write_to_entry(&outbox_entry, &finished_write, outbox_state)?;
            sync_directory(&self.folder_path)?;
            return Ok((outbox_entry.entry_number, revision));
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
        let outbox_entry = Arc::new(OutboxEntry {
            entry_number,
            meta: Mutex::new(OutboxMeta {
                path_names: finished_write.path_names.clone(),
                base_version: finished_write.base_version.clone(),
                base_file_length_bytes: finished_write.base_file_length_bytes,
                file_length_bytes: finished_write.file_length_bytes,
                outbox_state: outbox_state.clone(),
            }),
            log: Mutex::new(log),
            revision: AtomicU64::new(0),
            meta_file_path,
            data_file_path,
        });
        let revision =
            match self.append_finished_write_to_entry(&outbox_entry, &finished_write, outbox_state)
            {
                Ok(revision) => revision,
                Err(append_error) => {
                    std::fs::remove_file(&outbox_entry.data_file_path)?;
                    return Err(append_error);
                }
            };
        let mut index = lock(&self.index);
        index
            .number_by_path
            .insert(finished_write.path_names, entry_number);
        index.entries_by_number.insert(entry_number, outbox_entry);
        drop(index);
        sync_directory(&self.folder_path)?;
        Ok((entry_number, revision))
    }

    fn append_finished_write_to_entry(
        &self,
        outbox_entry: &OutboxEntry,
        finished_write: &FinishedWrite,
        outbox_state: OutboxEntryState,
    ) -> Result<u64, OutboxError> {
        let mut log = lock(&outbox_entry.log);
        let mut updated_meta = lock(&outbox_entry.meta).clone();
        updated_meta.file_length_bytes = finished_write.file_length_bytes;
        updated_meta.outbox_state = outbox_state;
        log.commit_append(
            |log| {
                log.append_truncate(
                    finished_write.file_length_bytes,
                    updated_meta.base_file_length_bytes,
                    &self.folder_path,
                )?;
                finished_write.snapshot.copy_into_write_log(
                    &finished_write.data_file,
                    log,
                    &self.folder_path,
                )
            },
            || write_meta_file(&outbox_entry.meta_file_path, &updated_meta),
        )?;
        *lock(&outbox_entry.meta) = updated_meta;
        Ok(outbox_entry.revision.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Every readable outbox entry, ordered by entry number, plus the
    /// unreadable entries.
    pub(crate) fn list_entries(&self) -> Vec<OutboxEntrySummary> {
        let outbox_entries: Vec<Arc<OutboxEntry>> = lock(&self.index)
            .entries_by_number
            .values()
            .cloned()
            .collect();
        let mut summaries: Vec<OutboxEntrySummary> = outbox_entries
            .into_iter()
            .map(|outbox_entry| {
                let meta = outbox_entry
                    .meta
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone();
                OutboxEntrySummary {
                    entry_number: outbox_entry.entry_number,
                    path_names: meta.path_names,
                    base_version: meta.base_version,
                    file_length_bytes: meta.file_length_bytes,
                    outbox_state: meta.outbox_state,
                }
            })
            .collect();
        summaries.extend(
            self.unreadable_entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .iter()
                .cloned(),
        );
        summaries.sort_by_key(|outbox_summary| outbox_summary.entry_number);
        summaries
    }

    /// Whether the outbox holds no entry.
    pub(crate) fn is_empty(&self) -> bool {
        let entries_empty = lock(&self.index).entries_by_number.is_empty();
        let unreadable_empty = self
            .unreadable_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty();
        entries_empty && unreadable_empty
    }

    /// Take a snapshot of one entry.
    pub(crate) fn snapshot(&self, entry_number: u64) -> Result<OutboxSnapshot, OutboxError> {
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let log = lock(&outbox_entry.log);
        let meta = lock(&outbox_entry.meta).clone();
        let snapshot = log.snapshot();
        let data_file = log.try_clone_data_file()?;
        Ok(OutboxSnapshot {
            meta: meta.clone(),
            revision: outbox_entry.revision.load(Ordering::SeqCst),
            finished_write: FinishedWrite {
                path_names: meta.path_names,
                base_version: meta.base_version,
                base_file_length_bytes: meta.base_file_length_bytes,
                file_length_bytes: snapshot.file_length_bytes,
                snapshot,
                data_file,
            },
        })
    }

    /// Set one entry's state when its revision is still
    /// `expected_revision`. Returns whether the state changed.
    pub(crate) fn set_entry_state_if_revision(
        &self,
        entry_number: u64,
        expected_revision: u64,
        outbox_state: OutboxEntryState,
    ) -> Result<bool, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(outbox_entry) = self.find_entry(entry_number) else {
            return Ok(false);
        };
        if outbox_entry.revision.load(Ordering::SeqCst) != expected_revision {
            return Ok(false);
        }
        let mut meta = outbox_entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut updated_meta = meta.clone();
        updated_meta.outbox_state = outbox_state;
        write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
        *meta = updated_meta;
        sync_directory(&self.folder_path)?;
        Ok(true)
    }

    /// Set one entry's state.
    pub(crate) fn set_entry_state(
        &self,
        entry_number: u64,
        outbox_state: OutboxEntryState,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let mut meta = outbox_entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if outbox_state == OutboxEntryState::WaitingToSend
            && meta.outbox_state != OutboxEntryState::NeedsChoice
        {
            return Err(OutboxError::WrongState {
                current_state: meta.outbox_state.clone(),
            });
        }
        let mut updated_meta = meta.clone();
        updated_meta.outbox_state = outbox_state;
        write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
        *meta = updated_meta;
        sync_directory(&self.folder_path)?;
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
        sent_file_length_bytes: u64,
        new_version: &str,
    ) -> Result<bool, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        if outbox_entry.revision.load(Ordering::SeqCst) == sent_revision {
            self.remove_entry_unlocked(entry_number)?;
            return Ok(true);
        }
        let meta_file_path = outbox_entry.meta_file_path.clone();
        {
            let mut meta = outbox_entry
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut updated_meta = meta.clone();
            updated_meta.base_version = new_version.to_string();
            updated_meta.base_file_length_bytes = sent_file_length_bytes;
            updated_meta.outbox_state = OutboxEntryState::WaitingToSend;
            write_meta_file(&meta_file_path, &updated_meta)?;
            *meta = updated_meta;
        }
        sync_directory(&self.folder_path)?;
        Ok(false)
    }

    /// Mark every waiting entry as needing the person's choice.
    pub(crate) fn mark_waiting_as_needing_choice(&self) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry_numbers: Vec<u64> = lock(&self.index)
            .entries_by_number
            .keys()
            .copied()
            .collect();
        for entry_number in entry_numbers {
            let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
            let meta_file_path = outbox_entry.meta_file_path.clone();
            {
                let mut meta = outbox_entry
                    .meta
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if meta.outbox_state == OutboxEntryState::WaitingToSend {
                    let mut updated_meta = meta.clone();
                    updated_meta.outbox_state = OutboxEntryState::NeedsChoice;
                    write_meta_file(&meta_file_path, &updated_meta)?;
                    *meta = updated_meta;
                }
            }
        }
        sync_directory(&self.folder_path)?;
        Ok(())
    }

    /// Remove one entry and its files.
    pub(crate) fn remove_entry(&self, entry_number: u64) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.remove_entry_unlocked(entry_number)
    }

    fn remove_entry_unlocked(&self, entry_number: u64) -> Result<(), OutboxError> {
        if let Some(outbox_entry) = self.find_entry(entry_number) {
            remove_file_if_present(&outbox_entry.meta_file_path)?;
            remove_file_if_present(&outbox_entry.data_file_path)?;
            sync_directory(&self.folder_path)?;
            let meta = lock(&outbox_entry.meta);
            let mut index = lock(&self.index);
            index.number_by_path.remove(&meta.path_names);
            index.entries_by_number.remove(&entry_number);
            return Ok(());
        }
        let is_unreadable_entry = self
            .unreadable_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .any(|summary| summary.entry_number == entry_number);
        if !is_unreadable_entry {
            return Err(OutboxError::NotFound);
        }
        remove_file_if_present(&self.folder_path.join(format!("{entry_number}.meta")))?;
        remove_file_if_present(&self.folder_path.join(format!("{entry_number}.data")))?;
        sync_directory(&self.folder_path)?;
        self.unreadable_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|summary| summary.entry_number != entry_number);
        Ok(())
    }

    /// The metadata of the outbox entry for `path_names`, when one
    /// exists.
    pub(crate) fn entry_meta_for_path(&self, path_names: &[String]) -> Option<OutboxMeta> {
        let outbox_entry = self.find_entry_by_path(path_names)?;
        let meta = outbox_entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        Some(meta)
    }

    /// Overlay outbox bytes for `path_names` onto `output_slice`.
    pub(crate) fn overlay_into(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        output_slice: &mut [u8],
    ) -> io::Result<()> {
        let Some(outbox_entry) = self.find_entry_by_path(path_names) else {
            return Ok(());
        };
        let log = outbox_entry
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.overlay_into(start_offset_byte_count, end_offset_byte_count, output_slice)
    }
}

fn unreadable_summary(entry_number: u64, reason_text: String) -> OutboxEntrySummary {
    OutboxEntrySummary {
        entry_number,
        path_names: Vec::new(),
        base_version: String::new(),
        file_length_bytes: 0,
        outbox_state: OutboxEntryState::Unreadable { reason_text },
    }
}

fn remove_file_if_present(file_path: &Path) -> io::Result<()> {
    match std::fs::remove_file(file_path) {
        Ok(()) => Ok(()),
        Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(io_error) => Err(io_error),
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

#[cfg(test)]
mod tests;
