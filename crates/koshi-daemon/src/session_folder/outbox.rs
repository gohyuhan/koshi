//! The outbox: finished writes that wait for desk. An entry stays until
//! a save succeeds or the person discards it. The outbox has no byte
//! limit and survives unmount. Each entry stores metadata in `<n>.meta`
//! and log bytes in `<n>.data`. Open deletes a data file with no meta
//! file. Open deletes a meta file with no data file when its stored
//! state is `Unreadable`. Every other meta file with no data file lists
//! as `Unreadable`. An unreadable spool file pair enters the outbox as
//! an `Unreadable` entry: adoption writes `<n>.meta`, renames the spool
//! data file to `<n>.data`, then removes the spool meta file. An entry
//! whose stored state is `Unreadable` lists with its stored path names
//! and opens no log. A send claim holds an entry while its bytes stream
//! to desk; discard refuses during that claim.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::lock;
use super::spool::{
    list_pair_file_numbers, sync_directory, write_meta_file, FinishedWrite, UnreadableSpoolFile,
};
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
    /// outbox. An `OutboxAnswer::Send` moves the entry back to
    /// `WaitingToSend` when `refusal_reason.can_succeed_when_sent_again()`
    /// is true.
    Refused {
        /// The typed reason desk refused the save.
        refusal_reason: SaveRefusalReason,
    },
    /// The stored files could not be read. The files stay untouched.
    Unreadable {
        /// Why the entry could not be read.
        reason_text: String,
    },
}

/// Why desk refused a save of an outbox entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SaveRefusalReason {
    /// The account holds no write access to the entry.
    NoWriteAccess,
    /// The entry stands on a read-only file system.
    ReadOnlyFileSystem,
    /// The volume holds no free space for the save.
    NoSpace,
    /// Another program holds the entry open against the save.
    HeldOpenByAnotherProgram,
    /// The router holds an unfinished restore of an earlier save.
    RestorePending,
    /// The serving account may not save the entry.
    PermissionDenied,
    /// The edit does not fit in one file service request.
    TooLargeForOneRequest,
    /// Covers the `FileServiceRefusal` variants `InvalidName`,
    /// `NotFolder`, `NotRegularFile`, `NotLink`, `Exists`, `NotEmpty`,
    /// `CrossDevice`, `RenameUnsupportedByFileSystem`,
    /// `LinkTargetNotContained`, and `IoError`.
    OtherRefusal,
}

impl SaveRefusalReason {
    /// The reason sentence shown to the person.
    pub fn describe(self) -> &'static str {
        match self {
            SaveRefusalReason::NoWriteAccess => "no write permission",
            SaveRefusalReason::ReadOnlyFileSystem => "read-only file system",
            SaveRefusalReason::NoSpace => "no space left on device",
            SaveRefusalReason::HeldOpenByAnotherProgram => "held open by another program",
            SaveRefusalReason::RestorePending => "an earlier save is still being restored",
            SaveRefusalReason::PermissionDenied => "permission denied",
            SaveRefusalReason::TooLargeForOneRequest => {
                "the edit cannot fit in one file service request"
            }
            SaveRefusalReason::OtherRefusal => "desk refused the save",
        }
    }

    /// Whether sending the entry again can succeed. `false` for
    /// `TooLargeForOneRequest` only.
    pub fn can_succeed_when_sent_again(self) -> bool {
        self != SaveRefusalReason::TooLargeForOneRequest
    }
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
    /// The entry is claimed by a send or a reservation and cannot be changed.
    Sending,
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
    is_claimed: AtomicBool,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

/// One send claim of an outbox entry. The claim holds `is_claimed`
/// true until it drops.
pub(crate) struct OutboxSendClaim {
    outbox_entry: Arc<OutboxEntry>,
}

impl Drop for OutboxSendClaim {
    fn drop(&mut self) {
        self.outbox_entry.is_claimed.store(false, Ordering::SeqCst);
    }
}

/// A reservation over the outbox entries a folder change touches.
/// The reservation holds `is_claimed` true on each entry until it drops.
pub(crate) struct OutboxSubtreeReservation {
    entries: Vec<Arc<OutboxEntry>>,
}

impl OutboxSubtreeReservation {
    /// The entry numbers in the reservation under `to_path_names` that
    /// do not also lie under `from_path_names`.
    pub(crate) fn destination_entry_numbers(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Vec<u64> {
        self.entries
            .iter()
            .filter(|outbox_entry| {
                let meta = outbox_entry
                    .meta
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                meta.path_names.starts_with(to_path_names)
                    && !meta.path_names.starts_with(from_path_names)
            })
            .map(|outbox_entry| outbox_entry.entry_number)
            .collect()
    }
}

impl Drop for OutboxSubtreeReservation {
    fn drop(&mut self) {
        for outbox_entry in &self.entries {
            outbox_entry.is_claimed.store(false, Ordering::SeqCst);
        }
    }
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
    /// Open scans entry numbers from both `.meta` and `.data` names. Open
    /// deletes a `.data` file with no `.meta` file. Open deletes a `.meta`
    /// file with no `.data` file when its stored state is `Unreadable`.
    /// Every other `.meta` file with no `.data` file lists as `Unreadable`.
    /// An entry whose files cannot be read stays untouched and is listed
    /// as `Unreadable`.
    pub(crate) fn open(folder_path: &Path) -> io::Result<Outbox> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut index = OutboxIndex::default();
        let mut unreadable_entries = Vec::new();
        let mut highest_entry_number = 0u64;
        for entry_number in list_pair_file_numbers(folder_path)? {
            highest_entry_number = highest_entry_number.max(entry_number);
            let meta_file_path = folder_path.join(format!("{entry_number}.meta"));
            let data_file_path = folder_path.join(format!("{entry_number}.data"));
            let has_meta = meta_file_path.try_exists()?;
            let has_data = data_file_path.try_exists()?;
            if !has_meta && !has_data {
                continue;
            }
            if has_data && !has_meta {
                std::fs::remove_file(&data_file_path)?;
                tracing::warn!(
                    "the outbox deleted a data file with no meta file: entry number {entry_number}"
                );
                continue;
            }
            let meta = match read_outbox_meta_file(&meta_file_path) {
                Ok(meta) => meta,
                Err(read_error) => {
                    unreadable_entries.push(unreadable_summary(
                        entry_number,
                        Vec::new(),
                        format!("the outbox entry metadata could not be read: {read_error}"),
                    ));
                    continue;
                }
            };
            if let OutboxEntryState::Unreadable { reason_text } = meta.outbox_state {
                if !has_data {
                    std::fs::remove_file(&meta_file_path)?;
                    tracing::warn!(
                        "the outbox deleted an unreadable meta file with no data file: entry number {entry_number}"
                    );
                    continue;
                }
                unreadable_entries.push(unreadable_summary(
                    entry_number,
                    meta.path_names,
                    reason_text,
                ));
                continue;
            }
            let log = match WriteLog::open(data_file_path.clone()) {
                Ok(log) => log,
                Err(read_error) => {
                    unreadable_entries.push(unreadable_summary(
                        entry_number,
                        Vec::new(),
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
                    is_claimed: AtomicBool::new(false),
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

    /// Move unreadable spool file pairs into entries that list as
    /// `Unreadable`. Each pair takes the next entry number. For each
    /// pair, this method writes `<n>.meta` with state `Unreadable`,
    /// renames the spool data file to `<n>.data`, then removes the spool
    /// meta file. The meta file takes its path names, base version, and
    /// base file length from the spool meta when it decoded, or holds
    /// empty path names, an empty base version, and length 0. Each step
    /// syncs the touched folders.
    pub(crate) fn adopt_unreadable_spool_files(
        &self,
        files: Vec<UnreadableSpoolFile>,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for unreadable_spool_file in files {
            let UnreadableSpoolFile {
                meta_file_path,
                data_file_path,
                spool_meta,
                reason_text,
            } = unreadable_spool_file;
            let entry_number = {
                let mut next_entry_number = self
                    .next_entry_number
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let entry_number = *next_entry_number;
                *next_entry_number += 1;
                entry_number
            };
            let outbox_meta_path = self.folder_path.join(format!("{entry_number}.meta"));
            let outbox_data_path = self.folder_path.join(format!("{entry_number}.data"));
            let (path_names, base_version, base_file_length_bytes) = match spool_meta {
                Some(spool_meta) => (
                    spool_meta.path_names,
                    spool_meta.base_version,
                    spool_meta.base_file_length_bytes,
                ),
                None => (Vec::new(), String::new(), 0),
            };
            let summary_path_names = path_names.clone();
            let outbox_meta = OutboxMeta {
                path_names,
                base_version,
                base_file_length_bytes,
                file_length_bytes: 0,
                outbox_state: OutboxEntryState::Unreadable {
                    reason_text: reason_text.clone(),
                },
            };
            write_meta_file(&outbox_meta_path, &outbox_meta)?;
            sync_directory(&self.folder_path)?;
            std::fs::rename(&data_file_path, &outbox_data_path)?;
            if let Some(spool_folder_path) = meta_file_path.parent() {
                sync_directory(spool_folder_path)?;
            }
            sync_directory(&self.folder_path)?;
            std::fs::remove_file(&meta_file_path)?;
            if let Some(spool_folder_path) = meta_file_path.parent() {
                sync_directory(spool_folder_path)?;
            }
            self.unreadable_entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(unreadable_summary(
                    entry_number,
                    summary_path_names,
                    reason_text,
                ));
        }
        Ok(())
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
            is_claimed: AtomicBool::new(false),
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

    /// Mark one entry waiting to send. The entry must be `NeedsChoice`
    /// or `Refused` with a reason that can succeed when sent again.
    pub(crate) fn mark_entry_waiting_to_send(&self, entry_number: u64) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let mut meta = outbox_entry
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let can_wait_to_send = match &meta.outbox_state {
            OutboxEntryState::NeedsChoice => true,
            OutboxEntryState::Refused { refusal_reason } => {
                refusal_reason.can_succeed_when_sent_again()
            }
            _ => false,
        };
        if !can_wait_to_send {
            return Err(OutboxError::WrongState {
                current_state: meta.outbox_state.clone(),
            });
        }
        let mut updated_meta = meta.clone();
        updated_meta.outbox_state = OutboxEntryState::WaitingToSend;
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

    /// Claim one waiting entry for a send. Returns [`OutboxError::NotFound`]
    /// for an unknown entry number, [`OutboxError::WrongState`] when the
    /// entry does not wait to send, and [`OutboxError::Sending`] when
    /// another send or reservation holds the entry. The claim clears
    /// `is_claimed` when it drops.
    pub(crate) fn claim_send(&self, entry_number: u64) -> Result<OutboxSendClaim, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        {
            let meta = lock(&outbox_entry.meta);
            if meta.outbox_state != OutboxEntryState::WaitingToSend {
                return Err(OutboxError::WrongState {
                    current_state: meta.outbox_state.clone(),
                });
            }
        }
        if outbox_entry.is_claimed.swap(true, Ordering::SeqCst) {
            return Err(OutboxError::Sending);
        }
        Ok(OutboxSendClaim { outbox_entry })
    }

    /// Remove one entry and its files. Returns [`OutboxError::Sending`]
    /// while a send claim or reservation holds the entry.
    pub(crate) fn remove_entry(&self, entry_number: u64) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(outbox_entry) = self.find_entry(entry_number) {
            if outbox_entry.is_claimed.load(Ordering::SeqCst) {
                return Err(OutboxError::Sending);
            }
        }
        self.remove_entry_unlocked(entry_number)
    }

    /// Reserve every outbox entry under `path_names` against sends.
    /// Returns [`OutboxError::Sending`] when an affected entry already
    /// has a claim or reservation.
    pub(crate) fn reserve_remove_subtree(
        &self,
        path_names: &[String],
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        self.reserve_entries(|entry_path_names| entry_path_names.starts_with(path_names))
    }

    /// Reserve every outbox entry under `from_path_names` or
    /// `to_path_names` against sends. Returns [`OutboxError::Sending`]
    /// when an affected entry already has a claim or reservation.
    pub(crate) fn reserve_rename(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        self.reserve_entries(|entry_path_names| {
            entry_path_names.starts_with(from_path_names)
                || entry_path_names.starts_with(to_path_names)
        })
    }

    /// Move reserved entries under `from_path_names` to
    /// `to_path_names` and remove reserved destination entries. The
    /// reservation keeps every touched entry claimed until this method
    /// and the caller release it.
    pub(crate) fn apply_reserved_rename(
        &self,
        reservation: OutboxSubtreeReservation,
        from_path_names: &[String],
        to_path_names: &[String],
        new_base_version: &str,
        replaced_entry_numbers: &[u64],
    ) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if reservation.entries.is_empty() {
            return Ok(());
        }
        let mut moved_entries = Vec::new();
        for outbox_entry in &reservation.entries {
            let path_names = outbox_entry
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .path_names
                .clone();
            if path_names.starts_with(from_path_names) {
                let new_path_names =
                    super::map_path_under(&path_names, from_path_names, to_path_names);
                moved_entries.push((Arc::clone(outbox_entry), path_names, new_path_names));
            }
        }
        for entry_number in replaced_entry_numbers {
            if let Err(error) = self.remove_entry_unlocked(*entry_number) {
                if !matches!(error, OutboxError::NotFound) {
                    return Err(error);
                }
            }
        }
        for (outbox_entry, old_path_names, new_path_names) in &moved_entries {
            let mut meta = outbox_entry
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut updated_meta = meta.clone();
            updated_meta.path_names = new_path_names.clone();
            if old_path_names.as_slice() == from_path_names {
                updated_meta.base_version = new_base_version.to_string();
            }
            write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
            *meta = updated_meta;
            drop(meta);
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            index.number_by_path.remove(old_path_names);
            index
                .number_by_path
                .insert(new_path_names.clone(), outbox_entry.entry_number);
        }
        sync_directory(&self.folder_path)?;
        Ok(())
    }

    /// Remove every entry in `reservation`.
    pub(crate) fn apply_reserved_removal(
        &self,
        reservation: OutboxSubtreeReservation,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for outbox_entry in &reservation.entries {
            self.remove_entry_unlocked(outbox_entry.entry_number)?;
        }
        Ok(())
    }

    fn reserve_entries(
        &self,
        path_matches: impl Fn(&[String]) -> bool,
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let matching_entries: Vec<Arc<OutboxEntry>> = {
            let index = self
                .index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            index
                .entries_by_number
                .values()
                .filter_map(|outbox_entry| {
                    let matches = path_matches(
                        &outbox_entry
                            .meta
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .path_names,
                    );
                    matches.then(|| Arc::clone(outbox_entry))
                })
                .collect()
        };
        if matching_entries
            .iter()
            .any(|outbox_entry| outbox_entry.is_claimed.load(Ordering::SeqCst))
        {
            return Err(OutboxError::Sending);
        }
        for outbox_entry in &matching_entries {
            outbox_entry.is_claimed.store(true, Ordering::SeqCst);
        }
        Ok(OutboxSubtreeReservation {
            entries: matching_entries,
        })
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

    /// Push the covered ranges of the outbox log for `path_names`
    /// within `[start_offset_byte_count, end_offset_byte_count)`. Does
    /// nothing when no outbox entry exists for the path.
    pub(crate) fn append_covered_ranges(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        covered_ranges: &mut Vec<std::ops::Range<u64>>,
    ) {
        let Some(outbox_entry) = self.find_entry_by_path(path_names) else {
            return;
        };
        let log = outbox_entry
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.append_covered_ranges(
            start_offset_byte_count,
            end_offset_byte_count,
            covered_ranges,
        );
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

fn unreadable_summary(
    entry_number: u64,
    path_names: Vec<String>,
    reason_text: String,
) -> OutboxEntrySummary {
    OutboxEntrySummary {
        entry_number,
        path_names,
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
