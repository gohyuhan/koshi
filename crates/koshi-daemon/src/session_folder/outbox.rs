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
//! to desk; discard refuses during that claim. The change listener runs after
//! each change of an entry once the folder opened.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{FileServiceRefusal, NotWritableReason};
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
    /// Each attached terminal asks `[Send] [Discard] [Show]`.
    NeedsChoice,
    /// Desk's file changed since the base version: ask whether to
    /// overwrite it, discard this copy, or save it under another name.
    ChangedOnDesk,
    /// Desk's file is gone: ask whether to create it again, discard this
    /// copy, or keep it on this machine.
    GoneFromDesk,
    /// Desk refused the save with a reason. The entry stays in the
    /// outbox. A `WaitingEditAnswer::Send` moves the entry back to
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
    /// The reason that stands for `refusal`.
    pub fn from_refusal(refusal: FileServiceRefusal) -> SaveRefusalReason {
        match refusal {
            FileServiceRefusal::NotWritable { reason } => match reason {
                NotWritableReason::NoWriteAccess => SaveRefusalReason::NoWriteAccess,
                NotWritableReason::ReadOnlyFileSystem => SaveRefusalReason::ReadOnlyFileSystem,
                NotWritableReason::NoSpace => SaveRefusalReason::NoSpace,
                NotWritableReason::HeldOpenByAnotherProgram => {
                    SaveRefusalReason::HeldOpenByAnotherProgram
                }
                NotWritableReason::RestorePending => SaveRefusalReason::RestorePending,
            },
            FileServiceRefusal::PermissionDenied => SaveRefusalReason::PermissionDenied,
            FileServiceRefusal::InvalidWrittenRanges => SaveRefusalReason::TooLargeForOneRequest,
            _ => SaveRefusalReason::OtherRefusal,
        }
    }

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
            SaveRefusalReason::OtherRefusal => "the server refused the save",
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
    WrongState,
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
    /// Whether the last send of the entry failed, and no rename asked for
    /// another one since.
    has_failed_send: AtomicBool,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

/// One claim of an outbox entry, for a send or for an answer that reads the
/// whole file. The claim holds `is_claimed` true until it drops.
pub(crate) struct OutboxClaim {
    outbox_entry: Arc<OutboxEntry>,
    claim_end_counter: Arc<ClaimEndCounter>,
}

impl Drop for OutboxClaim {
    fn drop(&mut self) {
        self.outbox_entry.is_claimed.store(false, Ordering::SeqCst);
        self.claim_end_counter.count_claim_end();
    }
}

/// Counts the claims and reservations that ended, and wakes the threads that
/// wait for the next one.
#[derive(Default)]
struct ClaimEndCounter {
    claim_end_count: Mutex<u64>,
    claim_ended: Condvar,
}

impl ClaimEndCounter {
    fn count_claim_end(&self) {
        *lock(&self.claim_end_count) += 1;
        self.claim_ended.notify_all();
    }
}

/// A reservation over the outbox entries a folder change touches.
/// The reservation holds `is_claimed` true on each entry until it drops.
pub(crate) struct OutboxSubtreeReservation {
    entries: Vec<Arc<OutboxEntry>>,
    claim_end_counter: Arc<ClaimEndCounter>,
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
        self.claim_end_counter.count_claim_end();
    }
}

#[derive(Default)]
struct OutboxIndex {
    entries_by_number: BTreeMap<u64, Arc<OutboxEntry>>,
    number_by_path: BTreeMap<Vec<String>, u64>,
}

/// Takes every entry of the outbox after a change.
pub(crate) type OutboxChangeListener = Box<dyn Fn(Vec<OutboxEntrySummary>) + Send + Sync>;

/// The outbox of one session folder.
pub(crate) struct Outbox {
    folder_path: PathBuf,
    index: Mutex<OutboxIndex>,
    unreadable_entries: Mutex<Vec<OutboxEntrySummary>>,

    mutation_lock: Mutex<()>,
    next_entry_number: Mutex<u64>,
    change_listener: OnceLock<OutboxChangeListener>,
    claim_end_counter: Arc<ClaimEndCounter>,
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
                    has_failed_send: AtomicBool::new(false),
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
            change_listener: OnceLock::new(),
            claim_end_counter: Arc::default(),
        })
    }

    /// Hand every entry to `change_listener` after each change of an entry
    /// from here on. A second call changes nothing.
    pub(crate) fn set_change_listener(&self, change_listener: OutboxChangeListener) {
        let _ = self.change_listener.set(change_listener);
    }

    /// Hand every entry to the change listener, when one is set. The caller
    /// holds `mutation_lock` and no other lock, so the listener gets one list
    /// per change, in the order of the changes.
    fn report_change(&self) {
        if let Some(change_listener) = self.change_listener.get() {
            change_listener(self.list_entries());
        }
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

    /// Every entry whose files read, in entry-number order.
    fn list_readable_entries(&self) -> Vec<Arc<OutboxEntry>> {
        lock(&self.index)
            .entries_by_number
            .values()
            .cloned()
            .collect()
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
            self.report_change();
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
            has_failed_send: AtomicBool::new(false),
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
        self.report_change();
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
        let mut summaries: Vec<OutboxEntrySummary> = self
            .list_readable_entries()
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

    /// Set the state of the claimed entry when its revision is still
    /// `expected_revision`, and end the claim. A caller that sees the new state
    /// can claim the entry at once. Returns whether the state changed.
    pub(crate) fn set_claimed_entry_state_if_revision(
        &self,
        outbox_claim: OutboxClaim,
        expected_revision: u64,
        outbox_state: OutboxEntryState,
    ) -> Result<bool, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(outbox_entry) = self.find_entry(outbox_claim.outbox_entry.entry_number) else {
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
        drop(meta);
        drop(outbox_claim);
        sync_directory(&self.folder_path)?;
        self.report_change();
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
            return Err(OutboxError::WrongState);
        }
        let mut updated_meta = meta.clone();
        updated_meta.outbox_state = OutboxEntryState::WaitingToSend;
        write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
        *meta = updated_meta;
        drop(meta);
        sync_directory(&self.folder_path)?;
        self.report_change();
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
        self.report_change();
        Ok(false)
    }

    /// Give one claimed entry the file `new_path_names`, whose version is
    /// `new_base_version` and whose length is `new_base_file_length_bytes`:
    /// add the ranges of `uncovered_write` to its log and mark it waiting to
    /// send. `uncovered_write` holds every range of the edit's file that the
    /// log does not cover, so the entry covers its whole file afterwards. The
    /// caller holds the path guards.
    ///
    /// # Errors
    /// [`OutboxError::NotFound`] for an unknown entry number, and a log or a
    /// meta file that cannot be written.
    pub(crate) fn move_whole_edit_to_base(
        &self,
        entry_number: u64,
        uncovered_write: &FinishedWrite,
        new_path_names: &[String],
        new_base_version: &str,
        new_base_file_length_bytes: u64,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let previous_meta = lock(&outbox_entry.meta).clone();
        let updated_meta = OutboxMeta {
            path_names: new_path_names.to_vec(),
            base_version: new_base_version.to_string(),
            base_file_length_bytes: new_base_file_length_bytes,
            file_length_bytes: previous_meta.file_length_bytes,
            outbox_state: OutboxEntryState::WaitingToSend,
        };
        lock(&outbox_entry.log).commit_append(
            |log| {
                uncovered_write.snapshot.copy_into_write_log(
                    &uncovered_write.data_file,
                    log,
                    &self.folder_path,
                )
            },
            || write_meta_file(&outbox_entry.meta_file_path, &updated_meta),
        )?;
        *lock(&outbox_entry.meta) = updated_meta;
        let mut index = lock(&self.index);
        index.number_by_path.remove(&previous_meta.path_names);
        index
            .number_by_path
            .insert(new_path_names.to_vec(), entry_number);
        drop(index);
        sync_directory(&self.folder_path)?;
        self.report_change();
        Ok(())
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

    /// Claim one entry in the state `expected_state`. Returns
    /// [`OutboxError::NotFound`] for an unknown entry number,
    /// [`OutboxError::WrongState`] when the entry is in another state, and
    /// [`OutboxError::Sending`] when another claim or reservation holds the
    /// entry. The claim clears `is_claimed` when it drops.
    pub(crate) fn claim_entry(
        &self,
        entry_number: u64,
        expected_state: &OutboxEntryState,
    ) -> Result<OutboxClaim, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        {
            let meta = lock(&outbox_entry.meta);
            if meta.outbox_state != *expected_state {
                return Err(OutboxError::WrongState);
            }
        }
        if outbox_entry.is_claimed.swap(true, Ordering::SeqCst) {
            return Err(OutboxError::Sending);
        }
        Ok(OutboxClaim {
            outbox_entry,
            claim_end_counter: Arc::clone(&self.claim_end_counter),
        })
    }

    /// The number of claims and reservations that ended, for
    /// [`wait_for_claim_end`](Self::wait_for_claim_end).
    pub(crate) fn read_claim_end_count(&self) -> u64 {
        *lock(&self.claim_end_counter.claim_end_count)
    }

    /// Wait until a claim or reservation ends after
    /// [`read_claim_end_count`](Self::read_claim_end_count) gave
    /// `seen_claim_end_count`. Returns `false` when `wait_deadline` passes first.
    pub(crate) fn wait_for_claim_end(
        &self,
        seen_claim_end_count: u64,
        wait_deadline: Option<Instant>,
    ) -> bool {
        let mut claim_end_count = lock(&self.claim_end_counter.claim_end_count);
        while *claim_end_count == seen_claim_end_count {
            let wait_duration = match wait_deadline {
                Some(wait_deadline) => wait_deadline.saturating_duration_since(Instant::now()),
                None => Duration::MAX,
            };
            if wait_duration.is_zero() {
                return false;
            }
            claim_end_count = self
                .claim_end_counter
                .claim_ended
                .wait_timeout(claim_end_count, wait_duration)
                .unwrap_or_else(|poison| poison.into_inner())
                .0;
        }
        true
    }

    /// Make each [`wait_for_claim_end`](Self::wait_for_claim_end) that runs
    /// return `true`.
    pub(crate) fn wake_claim_waiters(&self) {
        self.claim_end_counter.count_claim_end();
    }

    /// The states of the entries under `path_names`.
    pub(crate) fn list_states_under(&self, path_names: &[String]) -> Vec<OutboxEntryState> {
        self.list_entries()
            .into_iter()
            .filter(|outbox_entry| outbox_entry.path_names.starts_with(path_names))
            .map(|outbox_entry| outbox_entry.outbox_state)
            .collect()
    }

    /// Whether the entry `entry_number` stands and took no save since
    /// `revision`.
    pub(crate) fn is_entry_at_revision(&self, entry_number: u64, revision: u64) -> bool {
        self.find_entry(entry_number)
            .is_some_and(|outbox_entry| outbox_entry.revision.load(Ordering::SeqCst) == revision)
    }

    /// Whether an entry waits to be sent, or a claim or reservation holds one.
    pub(crate) fn has_unsent_entry(&self) -> bool {
        self.list_readable_entries().iter().any(|outbox_entry| {
            outbox_entry.is_claimed.load(Ordering::SeqCst)
                || lock(&outbox_entry.meta).outbox_state == OutboxEntryState::WaitingToSend
        })
    }

    /// Record that the last send of the entry `entry_number` failed, and wake
    /// each [`wait_for_claim_end`](Self::wait_for_claim_end) that runs.
    pub(crate) fn note_failed_send(&self, entry_number: u64) {
        if let Some(outbox_entry) = self.find_entry(entry_number) {
            outbox_entry.has_failed_send.store(true, Ordering::SeqCst);
        }
        self.wake_claim_waiters();
    }

    /// [`note_failed_send`](Self::note_failed_send) of each entry that waits to
    /// be sent.
    pub(crate) fn note_every_send_failed(&self) {
        for outbox_entry in self.list_readable_entries() {
            if lock(&outbox_entry.meta).outbox_state == OutboxEntryState::WaitingToSend {
                outbox_entry.has_failed_send.store(true, Ordering::SeqCst);
            }
        }
        self.wake_claim_waiters();
    }

    /// Whether the last send of an entry under `path_names` failed.
    pub(crate) fn has_failed_send_under(&self, path_names: &[String]) -> bool {
        self.list_readable_entries().iter().any(|outbox_entry| {
            outbox_entry.has_failed_send.load(Ordering::SeqCst)
                && lock(&outbox_entry.meta).path_names.starts_with(path_names)
        })
    }

    /// Forget each failed send of an entry under `path_names`. Returns whether
    /// there was one.
    pub(crate) fn clear_failed_sends_under(&self, path_names: &[String]) -> bool {
        let mut has_cleared_failure = false;
        for outbox_entry in self.list_readable_entries() {
            if lock(&outbox_entry.meta).path_names.starts_with(path_names) {
                has_cleared_failure |= outbox_entry.has_failed_send.swap(false, Ordering::SeqCst);
            }
        }
        has_cleared_failure
    }

    /// Remove the entry that `outbox_claim` holds, and its files.
    pub(crate) fn remove_claimed_entry(
        &self,
        outbox_claim: &OutboxClaim,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        self.remove_entry_unlocked(outbox_claim.outbox_entry.entry_number)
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

    /// Reserve the outbox entry of the file `path_names` against sends. Returns
    /// [`OutboxError::Sending`] when it already has a claim or reservation.
    pub(crate) fn reserve_entry(
        &self,
        path_names: &[String],
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        self.reserve_entries(|entry_path_names| entry_path_names == path_names)
    }

    /// Move each reserved edit that started from `replaced_version` to
    /// `new_version`, which has the same bytes.
    pub(crate) fn replace_reserved_base_version(
        &self,
        reservation: &OutboxSubtreeReservation,
        replaced_version: &str,
        new_version: &str,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        for outbox_entry in &reservation.entries {
            let mut meta = lock(&outbox_entry.meta);
            if meta.base_version != replaced_version {
                continue;
            }
            let mut updated_meta = meta.clone();
            updated_meta.base_version = new_version.to_string();
            write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
            *meta = updated_meta;
            drop(meta);
            sync_directory(&self.folder_path)?;
            self.report_change();
        }
        Ok(())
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
    /// `to_path_names` and remove reserved destination entries. The entry of
    /// `from_path_names` itself moves to `new_version` when it started from
    /// `replaced_version`, and keeps its base otherwise. The reservation keeps
    /// every touched entry claimed until this method and the caller release
    /// it.
    pub(crate) fn apply_reserved_rename(
        &self,
        reservation: OutboxSubtreeReservation,
        from_path_names: &[String],
        to_path_names: &[String],
        replaced_version: &str,
        new_version: &str,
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
            if old_path_names.as_slice() == from_path_names
                && updated_meta.base_version == replaced_version
            {
                updated_meta.base_version = new_version.to_string();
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
        self.report_change();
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
            claim_end_counter: Arc::clone(&self.claim_end_counter),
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
            drop(index);
            drop(meta);
            self.report_change();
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
        self.report_change();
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
