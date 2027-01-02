//! The outbox: the changes of files that wait for desk. Each entry holds what
//! one name ends in: an edit, a new file or a deletion. A rename leaves an entry
//! for the new name and a deletion of the old one, and an open ends a rename that
//! stopped halfway. An entry stays until desk has the change or the person
//! discards it. The outbox has no byte
//! limit and survives unmount. Each entry stores metadata in `<n>.meta`
//! and log bytes in `<n>.data`. Open deletes a data file with no meta
//! file. Open deletes a meta file with no data file when its stored
//! state is `Unreadable`. Every other meta file with no data file lists
//! as `Unreadable`. An unreadable spool file pair enters the outbox as
//! an `Unreadable` entry: adoption writes `<n>.meta`, renames the spool
//! data file to `<n>.data`, then removes the spool meta file. An entry
//! whose stored state is `Unreadable` lists with its stored path names
//! and opens no log. Of two entries that name the same path, the entry
//! with the higher number holds the path, and the other lists as
//! `Unreadable`. A send claim holds an entry while its bytes stream
//! to desk; discard refuses during that claim. The change listener takes
//! each change of an entry once the folder opened.
//!
//! Each entry has a revision, which every save of an app raises by one. Each
//! open of the outbox picks a random number as the first revision of its
//! entries, so a revision that an earlier open gave names no entry.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{
    CreateRequestId, EntryTime, EntryTimes, FileEntryKind, FileServiceAttributes,
    FileServiceRefusal, NotWritableReason,
};
use koshi_storage::disk_sync::SyncStrength;
use serde::{Deserialize, Serialize};

use super::lock;
use super::spool::{
    list_pair_file_numbers, sync_directory, write_meta_file, BaseReplacement, FinishedWrite,
    UnreadableSpoolFile,
};
use super::write_log::{LogCommit, WriteLog, WriteLogError};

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

/// The base version of a file that the viewer created and desk does not have.
/// Such a base holds no byte.
pub(crate) const NEW_FILE_BASE_VERSION: &str = "";

/// What desk has to do for one outbox entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum OutboxEntryKind {
    /// The file at the entry's path gets the bytes, the mode and the times of
    /// the edit.
    Edit,
    /// Desk has no entry at the entry's path, and gets the file there.
    NewFile {
        /// When the viewer gave the file this name, in nanoseconds since the
        /// Unix epoch.
        name_time_unix_ns: i64,
    },
    /// The file at the entry's path goes. The base of the entry describes it.
    Deletion {
        /// When the viewer deleted or renamed the file, in nanoseconds since the
        /// Unix epoch.
        name_time_unix_ns: i64,
    },
}

/// A file of the viewer that desk can hold at the path of a new file or of its
/// deletion, after a change that went to desk and got no answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum DeskMayHold {
    /// The empty file that the create `create_request_id` makes. Desk finds
    /// it by that id ([`FileServiceCall::FindCreatedFile`](koshi_ipc::file_service::FileServiceCall::FindCreatedFile)).
    CreatedFile {
        /// The id that the create carried.
        create_request_id: CreateRequestId,
    },
    /// The file that a rename moves to the path.
    MovedFile {
        /// The file's identity on desk.
        entry_identity_key: String,
    },
}

/// The file on desk that a rename moved to the path of an entry on the viewer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MovedFile {
    /// Where the file is on desk.
    pub path_names: Vec<String>,
    /// Its last known attributes there.
    pub attributes: FileServiceAttributes,
    /// How desk moves the file to the entry's path.
    pub desk_move: DeskMove,
}

/// How desk moves the file of a [`MovedFile`] to the path of its entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum DeskMove {
    /// Desk renames the file.
    Rename,
    /// Desk refused the rename, such as across two disks. The entry sends its
    /// whole file to its path, and the `Deletion` of the old path waits until
    /// the entry leaves the outbox: desk saved the whole file, the person
    /// ended the edit, or an app deleted the file. Example: `/home/user/a.txt` moved to
    /// `/dev/shm/a.txt` stays on desk until desk has all of `/dev/shm/a.txt`.
    Copy,
}

/// The name of one file as the waiting entries leave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaitingName {
    /// The viewer has a file there that desk does not have. The length and the
    /// times of its edits are not in the attributes.
    File(FileServiceAttributes),
    /// The viewer has no file there.
    Gone,
}

/// The file on desk that a waiting rename replaces.
pub(crate) struct ReplacedFile<'a> {
    pub file_version: &'a str,
    pub file_length_bytes: u64,
    pub unix_mode: Option<u32>,
    /// Every range of the renamed file that its own entry does not cover.
    pub uncovered_write: &'a FinishedWrite,
}

/// The stored metadata of one outbox entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OutboxMeta {
    pub path_names: Vec<String>,
    pub entry_kind: OutboxEntryKind,
    pub base_version: String,
    pub base_file_length_bytes: u64,
    /// The permission bits of the file at the base version. `None` when they
    /// are not known.
    pub base_unix_mode: Option<u32>,
    /// The permission bits that an app gave the file. `None` keeps the mode of
    /// the base.
    pub new_unix_mode: Option<u32>,
    pub file_length_bytes: u64,
    pub outbox_state: OutboxEntryState,
    /// Where desk has the file whose bytes this entry holds, when a rename on the
    /// viewer moved it here. The outbox holds a `Deletion` of that path, and the
    /// `Deletion` waits for this entry.
    pub moved_from: Option<MovedFile>,
    /// The entry that had this path until a rename of this open of the outbox moved
    /// this entry over it. The next open removes that entry when it still has the
    /// path, and clears this number.
    pub replaced_entry_number: Option<u64>,
    /// The file that desk can hold at the path of a `NewFile`, or of the
    /// `Deletion` of one.
    pub desk_may_hold: Option<DeskMayHold>,
    /// Whether a delete or a rename of the path went to desk and got no
    /// answer. Desk can then have no file at the path of a `Deletion`, or of
    /// the edit that a new file there made of it.
    pub desk_may_lack: bool,
}

impl OutboxMeta {
    /// The file at the entry's path as an edit of the version it started from.
    fn from_finished_write(finished_write: &FinishedWrite, outbox_state: OutboxEntryState) -> Self {
        OutboxMeta {
            path_names: finished_write.path_names.clone(),
            entry_kind: OutboxEntryKind::Edit,
            base_version: finished_write.base_version.clone(),
            base_file_length_bytes: finished_write.base_file_length_bytes,
            base_unix_mode: finished_write.base_unix_mode,
            new_unix_mode: None,
            file_length_bytes: finished_write.file_length_bytes,
            outbox_state,
            moved_from: None,
            replaced_entry_number: None,
            desk_may_hold: None,
            desk_may_lack: false,
        }
    }

    /// An entry of `entry_kind` that waits to be sent and changes nothing of the
    /// file at `path_names`, which has `base_attributes`.
    fn from_base(
        path_names: &[String],
        entry_kind: OutboxEntryKind,
        base_attributes: &FileServiceAttributes,
    ) -> Self {
        OutboxMeta {
            path_names: path_names.to_vec(),
            entry_kind,
            base_version: base_attributes.file_version.clone(),
            base_file_length_bytes: base_attributes.file_length_bytes,
            base_unix_mode: Some(base_attributes.unix_mode),
            new_unix_mode: None,
            file_length_bytes: base_attributes.file_length_bytes,
            outbox_state: OutboxEntryState::WaitingToSend,
            moved_from: None,
            replaced_entry_number: None,
            desk_may_hold: None,
            desk_may_lack: false,
        }
    }

    /// Whether the file of the entry is under `path_names`, on the viewer or on
    /// desk.
    fn has_path_under(&self, path_names: &[String]) -> bool {
        self.path_names.starts_with(path_names)
            || self
                .moved_from
                .as_ref()
                .is_some_and(|moved_file| moved_file.path_names.starts_with(path_names))
    }

    fn is_deletion(&self) -> bool {
        matches!(self.entry_kind, OutboxEntryKind::Deletion { .. })
    }

    /// The mode that the file has on the viewer. `None` when it is not known.
    pub(crate) fn get_shown_mode(&self) -> Option<u32> {
        self.new_unix_mode.or(self.base_unix_mode)
    }

    /// The mode that desk has to give the file: the one an app gave it, when the
    /// base has another one.
    pub(crate) fn find_changed_mode(&self) -> Option<u32> {
        self.new_unix_mode
            .filter(|new_unix_mode| Some(*new_unix_mode) != self.base_unix_mode)
    }

    /// What the entry makes of its name on the viewer. `None` for an edit, which
    /// leaves the name as desk has it.
    fn find_waiting_name(&self) -> Option<WaitingName> {
        match self.entry_kind {
            OutboxEntryKind::Edit => None,
            OutboxEntryKind::Deletion { .. } => Some(WaitingName::Gone),
            OutboxEntryKind::NewFile { name_time_unix_ns } => {
                Some(WaitingName::File(FileServiceAttributes {
                    entry_kind: FileEntryKind::RegularFile,
                    file_length_bytes: self.base_file_length_bytes,
                    file_version: self.base_version.clone(),
                    entry_identity_key: String::new(),
                    unix_mode: self.get_shown_mode().unwrap_or(0o600),
                    modified_time_unix_ns: self
                        .moved_from
                        .as_ref()
                        .map_or(name_time_unix_ns, |moved_file| {
                            moved_file.attributes.modified_time_unix_ns
                        }),
                }))
            }
        }
    }

    fn find_name_time(&self) -> Option<i64> {
        match self.entry_kind {
            OutboxEntryKind::Edit => None,
            OutboxEntryKind::NewFile { name_time_unix_ns }
            | OutboxEntryKind::Deletion { name_time_unix_ns } => Some(name_time_unix_ns),
        }
    }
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
    /// The revision of the entry's bytes. 0 for an unreadable entry, whose
    /// bytes never change.
    pub revision: u64,
    pub path_names: Vec<String>,
    /// What desk has to do for the entry. `Edit` for an unreadable entry.
    pub entry_kind: OutboxEntryKind,
    pub base_version: String,
    pub file_length_bytes: u64,
    pub outbox_state: OutboxEntryState,
}

/// One change of the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxChange {
    /// These entries are new or changed. Each one is as it is after the change.
    EntriesChanged {
        /// The entries.
        outbox_entries: Vec<OutboxEntrySummary>,
    },
    /// This entry is gone.
    EntryRemoved {
        /// The number it had.
        entry_number: u64,
    },
}

/// What desk has of an edit after a save of it.
pub(crate) struct SavedEdit<'a> {
    /// The version of the file on desk.
    pub file_version: &'a str,
    pub file_length_bytes: u64,
    /// The permission bits that the edit gives the file. `None` keeps the mode of
    /// the base.
    pub changed_unix_mode: Option<u32>,
    /// Whether the file on desk has `changed_unix_mode`.
    pub is_mode_saved: bool,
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
    /// Whether the last send of the entry failed, and neither a rename nor a new
    /// connection asked for another one since.
    has_failed_send: AtomicBool,
    /// Whether an app got the refusal that the entry stands with.
    is_refusal_reported: AtomicBool,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

impl OutboxEntry {
    /// Delete the files of the entry that stand.
    fn remove_files(&self) -> io::Result<()> {
        remove_file_if_present(&self.meta_file_path)?;
        remove_file_if_present(&self.data_file_path)
    }
}

impl OutboxEntry {
    fn build_summary(&self) -> OutboxEntrySummary {
        let meta = lock(&self.meta).clone();
        OutboxEntrySummary {
            entry_number: self.entry_number,
            revision: self.revision.load(Ordering::SeqCst),
            path_names: meta.path_names,
            entry_kind: meta.entry_kind,
            base_version: meta.base_version,
            file_length_bytes: meta.file_length_bytes,
            outbox_state: meta.outbox_state,
        }
    }
}

/// One claim of an outbox entry, for a send or for an answer that reads the
/// whole file. The claim holds `is_claimed` true until it drops.
pub(crate) struct OutboxClaim {
    outbox_entry: Arc<OutboxEntry>,
    claim_end_counter: Arc<ClaimEndCounter>,
}

impl OutboxClaim {
    /// The number of the claimed entry.
    pub(crate) fn get_entry_number(&self) -> u64 {
        self.outbox_entry.entry_number
    }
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

impl OutboxIndex {
    /// Remove each entry, and its files, that a rename replaced and that still has
    /// the path of the renamed entry. No entry names a replaced one afterwards.
    fn remove_replaced_entries(&mut self) -> io::Result<()> {
        let renamed_entries: Vec<(Arc<OutboxEntry>, u64)> = self
            .entries_by_number
            .values()
            .filter_map(|outbox_entry| {
                let replaced_entry_number = lock(&outbox_entry.meta).replaced_entry_number?;
                Some((Arc::clone(outbox_entry), replaced_entry_number))
            })
            .collect();
        for (renamed_entry, replaced_entry_number) in renamed_entries {
            let mut updated_meta = lock(&renamed_entry.meta).clone();
            let is_path_shared = self
                .entries_by_number
                .get(&replaced_entry_number)
                .is_some_and(|replaced_entry| {
                    lock(&replaced_entry.meta).path_names == updated_meta.path_names
                });
            if is_path_shared {
                if let Some(replaced_entry) = self.entries_by_number.remove(&replaced_entry_number)
                {
                    replaced_entry.remove_files()?;
                }
            }
            updated_meta.replaced_entry_number = None;
            write_meta_file(&renamed_entry.meta_file_path, &updated_meta)?;
            *lock(&renamed_entry.meta) = updated_meta;
        }
        Ok(())
    }

    /// Remove each `Deletion`, and its files, whose path another entry has: the
    /// rename that stored it did not take place.
    fn remove_deletions_of_standing_files(&mut self) -> io::Result<()> {
        let is_deletion = |outbox_entry: &OutboxEntry| lock(&outbox_entry.meta).is_deletion();
        let standing_paths: BTreeSet<Vec<String>> = self
            .entries_by_number
            .values()
            .filter(|outbox_entry| !is_deletion(outbox_entry))
            .map(|outbox_entry| lock(&outbox_entry.meta).path_names.clone())
            .collect();
        let unused_deletions: Vec<Arc<OutboxEntry>> = self
            .entries_by_number
            .values()
            .filter(|outbox_entry| {
                is_deletion(outbox_entry)
                    && standing_paths.contains(&lock(&outbox_entry.meta).path_names)
            })
            .cloned()
            .collect();
        for unused_deletion in unused_deletions {
            unused_deletion.remove_files()?;
            self.entries_by_number.remove(&unused_deletion.entry_number);
        }
        Ok(())
    }

    /// Give each path the entry with the highest number that names it. Each
    /// other entry that names the same path leaves the index, and the return
    /// value holds it, lowest number first. Its files stay untouched.
    ///
    /// Example: entries `1` and `2` both name `notes.txt`. The path gives
    /// entry `2`, and entry `1` is returned.
    fn build_number_by_path(&mut self) -> Vec<Arc<OutboxEntry>> {
        let mut older_entry_numbers = Vec::new();
        for (entry_number, outbox_entry) in &self.entries_by_number {
            let path_names = lock(&outbox_entry.meta).path_names.clone();
            if let Some(older_entry_number) = self.number_by_path.insert(path_names, *entry_number)
            {
                older_entry_numbers.push(older_entry_number);
            }
        }
        older_entry_numbers
            .into_iter()
            .filter_map(|older_entry_number| self.entries_by_number.remove(&older_entry_number))
            .collect()
    }
}

/// Takes each change of the outbox.
pub(crate) type OutboxChangeListener = Box<dyn Fn(OutboxChange) + Send + Sync>;

/// The outbox of one session folder.
pub(crate) struct Outbox {
    folder_path: PathBuf,
    index: Mutex<OutboxIndex>,
    unreadable_entries: Mutex<Vec<OutboxEntrySummary>>,

    mutation_lock: Mutex<()>,
    next_entry_number: Mutex<u64>,
    /// The revision that an entry has before its first save after the open.
    first_revision: u64,
    change_listener: OnceLock<OutboxChangeListener>,
    claim_end_counter: Arc<ClaimEndCounter>,
    /// How many changes of entries this outbox reported.
    reported_change_count: AtomicU64,
}

impl Outbox {
    /// Open the outbox in `folder_path`, creating the folder mode 0700.
    /// Open scans entry numbers from both `.meta` and `.data` names. Open
    /// deletes a `.data` file with no `.meta` file. Open deletes a `.meta`
    /// file with no `.data` file when its stored state is `Unreadable`.
    /// Every other `.meta` file with no `.data` file lists as `Unreadable`.
    /// An entry whose files cannot be read stays untouched and is listed
    /// as `Unreadable`, with its stored path names when its `.meta` file
    /// reads. When two readable entries name the same path, the entry with
    /// the higher number takes the path, and the other entry stays untouched
    /// and lists as `Unreadable` with its path names.
    pub(crate) fn open(folder_path: &Path) -> io::Result<Outbox> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut index = OutboxIndex::default();
        let mut unreadable_entries = Vec::new();
        let mut highest_entry_number = 0u64;
        let first_revision = pick_first_revision()?;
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
                        meta.path_names,
                        format!("the outbox entry data could not be read: {read_error}"),
                    ));
                    continue;
                }
            };
            index.entries_by_number.insert(
                entry_number,
                Arc::new(OutboxEntry {
                    entry_number,
                    meta: Mutex::new(meta),
                    log: Mutex::new(log),
                    revision: AtomicU64::new(first_revision),
                    is_claimed: AtomicBool::new(false),
                    has_failed_send: AtomicBool::new(false),
                    is_refusal_reported: AtomicBool::new(false),
                    meta_file_path,
                    data_file_path,
                }),
            );
        }
        index.remove_replaced_entries()?;
        index.remove_deletions_of_standing_files()?;
        for older_entry in index.build_number_by_path() {
            let path_names = lock(&older_entry.meta).path_names.clone();
            tracing::warn!(
                "the outbox lists entry number {} as unreadable: a newer entry names its path",
                older_entry.entry_number
            );
            unreadable_entries.push(unreadable_summary(
                older_entry.entry_number,
                path_names,
                "a newer edit of this file waits in the outbox".to_string(),
            ));
        }
        Ok(Outbox {
            folder_path: folder_path.to_path_buf(),
            index: Mutex::new(index),
            unreadable_entries: Mutex::new(unreadable_entries),

            mutation_lock: Mutex::new(()),
            next_entry_number: Mutex::new(highest_entry_number + 1),
            first_revision,
            change_listener: OnceLock::new(),
            claim_end_counter: Arc::default(),
            reported_change_count: AtomicU64::new(0),
        })
    }

    /// A number that is higher after each change that ends an entry, or gives it
    /// another path or another base version. Other changes of an entry can raise
    /// it too.
    pub(crate) fn read_base_change_count(&self) -> u64 {
        self.reported_change_count.load(Ordering::SeqCst)
    }

    /// Hand each change of an entry from here on to `change_listener`. A
    /// second call changes nothing.
    pub(crate) fn set_change_listener(&self, change_listener: OutboxChangeListener) {
        let _ = self.change_listener.set(change_listener);
    }

    /// Hand `changed_entries` to the change listener, when one is set. The
    /// caller holds `mutation_lock` and no other lock, so the listener gets the
    /// changes in their order.
    fn report_changed_entries(&self, changed_entries: &[Arc<OutboxEntry>]) {
        self.reported_change_count.fetch_add(1, Ordering::SeqCst);
        if let Some(change_listener) = self.change_listener.get() {
            change_listener(OutboxChange::EntriesChanged {
                outbox_entries: changed_entries
                    .iter()
                    .map(|outbox_entry| outbox_entry.build_summary())
                    .collect(),
            });
        }
    }

    /// Tell the change listener that the entry `entry_number` is gone, under
    /// the locks of [`report_changed_entries`](Self::report_changed_entries).
    fn report_removed_entry(&self, entry_number: u64) {
        self.reported_change_count.fetch_add(1, Ordering::SeqCst);
        if let Some(change_listener) = self.change_listener.get() {
            change_listener(OutboxChange::EntryRemoved { entry_number });
        }
    }

    /// Move unreadable spool file pairs into entries that list as
    /// `Unreadable`. Each pair takes the next entry number. For each
    /// pair, this method writes `<n>.meta` with state `Unreadable`,
    /// renames the spool data file to `<n>.data`, then removes the spool
    /// meta file. The meta file takes its path names, base version, base
    /// file length and base mode from the spool meta when it decoded, or
    /// holds empty path names, an empty base version, length 0 and no mode.
    /// Each step syncs the touched folders.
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
            let (path_names, base_version, base_file_length_bytes, base_unix_mode) =
                match spool_meta {
                    Some(spool_meta) => (
                        spool_meta.path_names,
                        spool_meta.base_version,
                        spool_meta.base_file_length_bytes,
                        spool_meta.base_unix_mode,
                    ),
                    None => (Vec::new(), String::new(), 0, None),
                };
            let summary_path_names = path_names.clone();
            let outbox_meta = OutboxMeta {
                path_names,
                entry_kind: OutboxEntryKind::Edit,
                base_version,
                base_file_length_bytes,
                base_unix_mode,
                new_unix_mode: None,
                moved_from: None,
                replaced_entry_number: None,
                desk_may_hold: None,
                desk_may_lack: false,
                file_length_bytes: 0,
                outbox_state: OutboxEntryState::Unreadable {
                    reason_text: reason_text.clone(),
                },
            };
            write_meta_file(&outbox_meta_path, &outbox_meta)?;
            sync_directory(&self.folder_path, SyncStrength::Durable)?;
            std::fs::rename(&data_file_path, &outbox_data_path)?;
            if let Some(spool_folder_path) = meta_file_path.parent() {
                sync_directory(spool_folder_path, SyncStrength::Durable)?;
            }
            sync_directory(&self.folder_path, SyncStrength::Durable)?;
            std::fs::remove_file(&meta_file_path)?;
            if let Some(spool_folder_path) = meta_file_path.parent() {
                sync_directory(spool_folder_path, SyncStrength::Durable)?;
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

    /// The entry of the file `path_names` that holds bytes for it: every entry
    /// but a `Deletion`.
    fn find_edit_by_path(&self, path_names: &[String]) -> Option<Arc<OutboxEntry>> {
        self.find_entry_by_path(path_names)
            .filter(|outbox_entry| !lock(&outbox_entry.meta).is_deletion())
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
            self.report_changed_entries(std::slice::from_ref(&outbox_entry));
            sync_directory(&self.folder_path, SyncStrength::Durable)?;
            return Ok((outbox_entry.entry_number, revision));
        }
        let outbox_meta = OutboxMeta::from_finished_write(&finished_write, outbox_state.clone());
        let (outbox_entry, revision) = self.add_entry_unlocked(outbox_meta, |outbox_entry| {
            self.append_finished_write_to_entry(outbox_entry, &finished_write, outbox_state)
        })?;
        Ok((outbox_entry.entry_number, revision))
    }

    /// [`store_new_entry`](Self::store_new_entry), then take the entry into the
    /// index. An entry whose bytes desk has at the path keeps them as its own
    /// content alone. Returns the entry with the revision that `fill_entry`
    /// gives. The caller holds `mutation_lock`, and no entry has the path.
    ///
    /// # Errors
    /// The errors of [`store_new_entry`](Self::store_new_entry).
    fn add_entry_unlocked(
        &self,
        outbox_meta: OutboxMeta,
        fill_entry: impl FnOnce(&OutboxEntry) -> Result<u64, OutboxError>,
    ) -> Result<(Arc<OutboxEntry>, u64), OutboxError> {
        self.forget_moved_from(&outbox_meta.path_names)?;
        let (outbox_entry, revision) = self.store_new_entry(outbox_meta, fill_entry)?;
        self.index_entry(&outbox_entry);
        Ok((outbox_entry, revision))
    }

    /// Make an entry with `outbox_meta` and an empty log, and let `fill_entry`
    /// write its log and its meta file. The index does not hold the entry.
    /// Returns the entry with the revision that `fill_entry` gives.
    ///
    /// # Errors
    /// The errors of `fill_entry` and of a folder that cannot be synced, after
    /// which no file of the entry is left.
    fn store_new_entry(
        &self,
        outbox_meta: OutboxMeta,
        fill_entry: impl FnOnce(&OutboxEntry) -> Result<u64, OutboxError>,
    ) -> Result<(Arc<OutboxEntry>, u64), OutboxError> {
        let entry_number = {
            let mut next_entry_number = lock(&self.next_entry_number);
            let entry_number = *next_entry_number;
            *next_entry_number += 1;
            entry_number
        };
        let data_file_path = self.folder_path.join(format!("{entry_number}.data"));
        let log = WriteLog::create(data_file_path.clone())?;
        let outbox_entry = Arc::new(OutboxEntry {
            entry_number,
            meta: Mutex::new(outbox_meta),
            log: Mutex::new(log),
            revision: AtomicU64::new(self.first_revision),
            is_claimed: AtomicBool::new(false),
            has_failed_send: AtomicBool::new(false),
            is_refusal_reported: AtomicBool::new(false),
            meta_file_path: self.folder_path.join(format!("{entry_number}.meta")),
            data_file_path,
        });
        let fill_result = fill_entry(&outbox_entry).and_then(|revision| {
            sync_directory(&self.folder_path, SyncStrength::Durable)?;
            Ok(revision)
        });
        match fill_result {
            Ok(revision) => Ok((outbox_entry, revision)),
            Err(fill_error) => {
                outbox_entry.remove_files()?;
                Err(fill_error)
            }
        }
    }

    /// Take `outbox_entry`, whose files stand, into the index, and report it.
    fn index_entry(&self, outbox_entry: &Arc<OutboxEntry>) {
        let path_names = lock(&outbox_entry.meta).path_names.clone();
        let mut index = lock(&self.index);
        index
            .number_by_path
            .insert(path_names, outbox_entry.entry_number);
        index
            .entries_by_number
            .insert(outbox_entry.entry_number, Arc::clone(outbox_entry));
        drop(index);
        self.report_changed_entries(std::slice::from_ref(outbox_entry));
    }

    /// Append to the log of `outbox_entry` with `append`, and store the meta that
    /// `change_meta` leaves, as one step. The entry gets the next revision.
    /// Returns that revision.
    fn store_entry_change(
        &self,
        outbox_entry: &OutboxEntry,
        append: impl FnOnce(&mut LogCommit<'_>) -> Result<(), WriteLogError>,
        change_meta: impl FnOnce(&mut OutboxMeta),
    ) -> Result<u64, OutboxError> {
        let mut log = lock(&outbox_entry.log);
        let mut updated_meta = lock(&outbox_entry.meta).clone();
        change_meta(&mut updated_meta);
        log.commit_append(append, || {
            write_meta_file(&outbox_entry.meta_file_path, &updated_meta)
        })?;
        *lock(&outbox_entry.meta) = updated_meta;
        Ok(outbox_entry.revision.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// [`store_entry_change`](Self::store_entry_change) of an entry of the index,
    /// under the path that `change_meta` leaves. The caller holds
    /// `mutation_lock`.
    fn change_entry_unlocked(
        &self,
        outbox_entry: &Arc<OutboxEntry>,
        append: impl FnOnce(&mut LogCommit<'_>) -> Result<(), WriteLogError>,
        change_meta: impl FnOnce(&mut OutboxMeta),
    ) -> Result<(), OutboxError> {
        let previous_path_names = lock(&outbox_entry.meta).path_names.clone();
        self.store_entry_change(outbox_entry, append, change_meta)?;
        let path_names = lock(&outbox_entry.meta).path_names.clone();
        if path_names != previous_path_names {
            let mut index = lock(&self.index);
            index.number_by_path.remove(&previous_path_names);
            index
                .number_by_path
                .insert(path_names, outbox_entry.entry_number);
        }
        self.report_changed_entries(std::slice::from_ref(outbox_entry));
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        Ok(())
    }

    /// Reserve against sends the entry of each file of `file_paths`, and each
    /// entry whose bytes desk has at one of them.
    ///
    /// # Errors
    /// [`OutboxError::Sending`] when one of them already has a claim or a
    /// reservation.
    pub(crate) fn reserve_files(
        &self,
        file_paths: &[&[String]],
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        self.reserve_entries(|outbox_meta| {
            file_paths.iter().any(|file_path| {
                outbox_meta.path_names == *file_path || is_moved_from(outbox_meta, file_path)
            })
        })
    }

    /// Give the viewer an empty new file with `unix_mode` at `path_names`, at
    /// `name_time_unix_ns`. A file there that the viewer deleted becomes an edit
    /// of desk's file that replaces each byte. A new file over the deletion of a
    /// file that desk can hold stays a new file. `unanswered_create_request_id`
    /// is the id of a create of the path that went to desk and got no answer,
    /// or `None`. The caller reserved the file.
    ///
    /// # Errors
    /// [`OutboxError::WrongState`] when the viewer has a waiting file at the
    /// path, and a log or a meta file that cannot be written.
    pub(crate) fn create_file(
        &self,
        path_names: &[String],
        unix_mode: u32,
        name_time_unix_ns: i64,
        unanswered_create_request_id: Option<CreateRequestId>,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let Some(outbox_entry) = self.find_entry_by_path(path_names) else {
            let outbox_meta = OutboxMeta {
                path_names: path_names.to_vec(),
                entry_kind: OutboxEntryKind::NewFile { name_time_unix_ns },
                base_version: NEW_FILE_BASE_VERSION.to_string(),
                base_file_length_bytes: 0,
                base_unix_mode: Some(unix_mode),
                new_unix_mode: None,
                file_length_bytes: 0,
                outbox_state: OutboxEntryState::WaitingToSend,
                moved_from: None,
                replaced_entry_number: None,
                desk_may_hold: unanswered_create_request_id
                    .map(|create_request_id| DeskMayHold::CreatedFile { create_request_id }),
                desk_may_lack: false,
            };
            self.add_entry_unlocked(outbox_meta, |outbox_entry| {
                self.store_entry_change(
                    outbox_entry,
                    |log| log.append_truncate(0, 0, &self.folder_path),
                    |_| {},
                )
            })?;
            return Ok(());
        };
        let deleted_meta = lock(&outbox_entry.meta).clone();
        if !deleted_meta.is_deletion() {
            return Err(OutboxError::WrongState);
        }
        self.forget_moved_from(path_names)?;
        self.change_entry_unlocked(
            &outbox_entry,
            |log| log.append_truncate(0, deleted_meta.base_file_length_bytes, &self.folder_path),
            |outbox_meta| {
                outbox_meta.entry_kind = if deleted_meta.desk_may_hold.is_some() {
                    OutboxEntryKind::NewFile { name_time_unix_ns }
                } else {
                    OutboxEntryKind::Edit
                };
                outbox_meta.new_unix_mode = Some(unix_mode);
                outbox_meta.file_length_bytes = 0;
                outbox_meta.outbox_state = OutboxEntryState::WaitingToSend;
            },
        )
    }

    /// Delete the viewer's file at `path_names` at `name_time_unix_ns`. A file
    /// that desk does not have and cannot hold at the path leaves no entry. Any
    /// other file leaves
    /// a `Deletion`: of the version that its edit started from, or of
    /// `desk_attributes` when no edit of it waits. `is_delete_unanswered` is
    /// whether a delete of the path went to desk and got no answer. The caller
    /// reserved the file.
    ///
    /// # Errors
    /// [`OutboxError::WrongState`] for a file that is deleted already, and a
    /// meta file that cannot be written.
    pub(crate) fn delete_file(
        &self,
        path_names: &[String],
        desk_attributes: &FileServiceAttributes,
        name_time_unix_ns: i64,
        is_delete_unanswered: bool,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let deletion_kind = OutboxEntryKind::Deletion { name_time_unix_ns };
        let Some(outbox_entry) = self.find_entry_by_path(path_names) else {
            let mut outbox_meta = OutboxMeta::from_base(path_names, deletion_kind, desk_attributes);
            outbox_meta.desk_may_lack = is_delete_unanswered;
            self.add_entry_unlocked(outbox_meta, |outbox_entry| {
                self.store_entry_change(outbox_entry, |_| Ok(()), |_| {})
            })?;
            return Ok(());
        };
        let (entry_kind, can_desk_hold_it) = {
            let outbox_meta = lock(&outbox_entry.meta);
            (outbox_meta.entry_kind, outbox_meta.desk_may_hold.is_some())
        };
        match entry_kind {
            OutboxEntryKind::NewFile { .. } if !can_desk_hold_it => {
                self.remove_entry_unlocked(outbox_entry.entry_number)
            }
            OutboxEntryKind::Deletion { .. } => Err(OutboxError::WrongState),
            OutboxEntryKind::Edit | OutboxEntryKind::NewFile { .. } => self.change_entry_unlocked(
                &outbox_entry,
                |_| Ok(()),
                |outbox_meta| {
                    outbox_meta.entry_kind = deletion_kind;
                    outbox_meta.outbox_state = OutboxEntryState::WaitingToSend;
                    outbox_meta.moved_from = None;
                    outbox_meta.desk_may_lack |= is_delete_unanswered;
                },
            ),
        }
    }

    /// Give the viewer's file at `path_names` the mode `new_unix_mode` and the
    /// times `entry_times`. A file with no waiting edit gets one that starts from
    /// `base_attributes` and changes no byte.
    ///
    /// # Errors
    /// A log or a meta file that cannot be written.
    pub(crate) fn set_file_attributes(
        &self,
        path_names: &[String],
        base_attributes: &FileServiceAttributes,
        new_unix_mode: Option<u32>,
        entry_times: EntryTimes,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let append_times =
            |log: &mut LogCommit<'_>| log.append_times(entry_times, &self.folder_path);
        let set_mode = |outbox_meta: &mut OutboxMeta| {
            outbox_meta.new_unix_mode = new_unix_mode.or(outbox_meta.new_unix_mode);
            outbox_meta.outbox_state = OutboxEntryState::WaitingToSend;
        };
        match self.find_entry_by_path(path_names) {
            Some(outbox_entry) => self.change_entry_unlocked(&outbox_entry, append_times, set_mode),
            None => self
                .add_entry_unlocked(
                    OutboxMeta::from_base(path_names, OutboxEntryKind::Edit, base_attributes),
                    |outbox_entry| self.store_entry_change(outbox_entry, append_times, set_mode),
                )
                .map(|_| ()),
        }
    }

    /// Move the viewer's file at `from_path_names`, which has a waiting entry, to
    /// `to_path_names` at `name_time_unix_ns`. `source_attributes` are the last
    /// known attributes of desk's file at the old path. The caller reserved both
    /// files.
    ///
    /// A file that desk copies from an earlier path ([`DeskMove::Copy`]) keeps
    /// that moved file.
    ///
    /// Where desk has no file at the new path, the entry becomes a `NewFile`.
    /// Where it has `replaced_file`, the entry becomes an edit of that file that
    /// replaces each byte. A file that desk has at the old path gets a
    /// `Deletion`, which is stored first: an open of the outbox removes it while the
    /// entry still has the old path.
    ///
    /// # Errors
    /// [`OutboxError::NotFound`] with no entry at the old path, and a log or a
    /// meta file that cannot be written. No file has another name then.
    pub(crate) fn rename_file(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
        source_attributes: &FileServiceAttributes,
        replaced_file: Option<&ReplacedFile<'_>>,
        name_time_unix_ns: i64,
        is_rename_unanswered: bool,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self
            .find_entry_by_path(from_path_names)
            .ok_or(OutboxError::NotFound)?;
        let source_meta = lock(&outbox_entry.meta).clone();
        let is_source_on_desk = source_meta.entry_kind == OutboxEntryKind::Edit;
        let replaced_entry = self.find_entry_by_path(to_path_names);
        let held_at_new_path = replaced_entry
            .as_ref()
            .and_then(|replaced_entry| lock(&replaced_entry.meta).desk_may_hold.clone());
        let replaced_entry_number =
            replaced_entry.map(|replaced_entry| replaced_entry.entry_number);
        self.forget_moved_from(to_path_names)?;
        let copied_file = find_copied_file(&source_meta);
        let moved_from = if is_source_on_desk && copied_file.is_none() {
            Some(MovedFile {
                path_names: from_path_names.to_vec(),
                attributes: source_attributes.clone(),
                desk_move: DeskMove::Rename,
            })
        } else {
            source_meta.moved_from.clone()
        };
        let entry_kind = match replaced_file {
            Some(_) => OutboxEntryKind::Edit,
            None => OutboxEntryKind::NewFile { name_time_unix_ns },
        };
        let desk_may_hold = match replaced_file {
            Some(_) => None,
            None if is_rename_unanswered && is_source_on_desk => Some(DeskMayHold::MovedFile {
                entry_identity_key: source_attributes.entry_identity_key.clone(),
            }),
            None => held_at_new_path,
        };
        let mut entry_times = lock(&outbox_entry.log).get_entry_times();
        let edit_modified_time = lock(&outbox_entry.log).find_modified_time();
        if edit_modified_time.is_none() {
            entry_times.modified_time = Some(EntryTime::UnixNanoseconds(
                source_attributes.modified_time_unix_ns,
            ));
        }
        let deletion_entry = if is_source_on_desk || source_meta.desk_may_hold.is_some() {
            let deletion_meta = OutboxMeta {
                entry_kind: OutboxEntryKind::Deletion { name_time_unix_ns },
                new_unix_mode: None,
                file_length_bytes: source_meta.base_file_length_bytes,
                outbox_state: OutboxEntryState::WaitingToSend,
                moved_from: None,
                replaced_entry_number: None,
                desk_may_lack: is_rename_unanswered,
                ..source_meta.clone()
            };
            let (deletion_entry, _) = self.store_new_entry(deletion_meta, |outbox_entry| {
                self.store_entry_change(outbox_entry, |_| Ok(()), |_| {})
            })?;
            Some(deletion_entry)
        } else {
            None
        };
        let rename_result = self.change_entry_unlocked(
            &outbox_entry,
            |log| {
                let Some(replaced_file) = replaced_file else {
                    return Ok(());
                };
                self.append_uncovered_write(log, replaced_file.uncovered_write)?;
                log.append_times(entry_times, &self.folder_path)
            },
            |outbox_meta| {
                outbox_meta.path_names = to_path_names.to_vec();
                outbox_meta.entry_kind = entry_kind;
                outbox_meta.outbox_state = OutboxEntryState::WaitingToSend;
                outbox_meta.moved_from = moved_from;
                outbox_meta.replaced_entry_number = replaced_entry_number;
                outbox_meta.desk_may_hold = desk_may_hold;
                outbox_meta.desk_may_lack = false;
                if let Some(replaced_file) = replaced_file {
                    outbox_meta.new_unix_mode = source_meta.get_shown_mode();
                    outbox_meta.base_version = replaced_file.file_version.to_string();
                    outbox_meta.base_file_length_bytes = replaced_file.file_length_bytes;
                    outbox_meta.base_unix_mode = replaced_file.unix_mode;
                }
            },
        );
        if let Some(deletion_entry) = deletion_entry {
            let is_renamed = lock(&outbox_entry.meta).path_names == to_path_names;
            if is_renamed {
                self.index_entry(&deletion_entry);
            } else {
                deletion_entry.remove_files()?;
            }
        }
        rename_result?;
        match replaced_entry_number {
            Some(replaced_entry_number) => self.remove_entry_unlocked(replaced_entry_number),
            None => Ok(()),
        }
    }

    /// Let each entry whose file desk has at `path_names` keep the bytes and the
    /// modification time as its own alone. The caller holds `mutation_lock`.
    fn forget_moved_from(&self, path_names: &[String]) -> Result<(), OutboxError> {
        for outbox_entry in self.list_readable_entries() {
            let is_holding_file = is_moved_from(&lock(&outbox_entry.meta), path_names);
            if is_holding_file {
                self.clear_moved_from_unlocked(&outbox_entry)?;
            }
        }
        Ok(())
    }

    /// Let the claimed entry `entry_number` send the whole file of the rename
    /// that desk refused: its moved file becomes [`DeskMove::Copy`], and the
    /// `Deletion` of the old path keeps waiting for the entry.
    ///
    /// # Errors
    /// [`OutboxError::NotFound`] for an unknown entry, and a meta file that
    /// cannot be written.
    pub(crate) fn mark_moved_file_copied(&self, entry_number: u64) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        self.change_entry_unlocked(
            &outbox_entry,
            |_| Ok(()),
            |outbox_meta| {
                if let Some(moved_file) = &mut outbox_meta.moved_from {
                    moved_file.desk_move = DeskMove::Copy;
                }
            },
        )
    }

    /// Let the claimed entry `entry_number` keep the bytes and the modification
    /// time of the file that a rename moved to it as its own alone. Desk's file
    /// at the old path goes by its `Deletion`.
    pub(crate) fn clear_moved_from(&self, entry_number: u64) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        self.clear_moved_from_unlocked(&outbox_entry)
    }

    fn clear_moved_from_unlocked(
        &self,
        outbox_entry: &Arc<OutboxEntry>,
    ) -> Result<(), OutboxError> {
        let moved_from = lock(&outbox_entry.meta).moved_from.clone();
        let edit_modified_time = lock(&outbox_entry.log).find_modified_time();
        let kept_modified_time = match (edit_modified_time, moved_from) {
            (None, Some(moved_file)) => Some(EntryTime::UnixNanoseconds(
                moved_file.attributes.modified_time_unix_ns,
            )),
            _ => None,
        };
        self.change_entry_unlocked(
            outbox_entry,
            |log| {
                log.append_times(
                    EntryTimes {
                        accessed_time: None,
                        modified_time: kept_modified_time,
                    },
                    &self.folder_path,
                )
            },
            |outbox_meta| outbox_meta.moved_from = None,
        )
    }

    /// Record that the create `create_request_id` of the file of the claimed
    /// new file `entry_number` went to desk and got no answer: desk can hold
    /// the empty file of that create. The meta file takes the record durably,
    /// and the revision of the entry stays as it is. An entry that names a file
    /// that desk can hold stays as it is.
    ///
    /// # Errors
    /// [`OutboxError::NotFound`] for an unknown entry, and a meta file that
    /// cannot be written.
    pub(crate) fn mark_create_unanswered(
        &self,
        entry_number: u64,
        create_request_id: CreateRequestId,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let mut log = lock(&outbox_entry.log);
        let mut updated_meta = lock(&outbox_entry.meta).clone();
        if updated_meta.desk_may_hold.is_some() {
            return Ok(());
        }
        updated_meta.desk_may_hold = Some(DeskMayHold::CreatedFile { create_request_id });
        log.commit_append(
            |_| Ok(()),
            || write_meta_file(&outbox_entry.meta_file_path, &updated_meta),
        )?;
        *lock(&outbox_entry.meta) = updated_meta;
        drop(log);
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        Ok(())
    }

    /// Record that desk has the file of the claimed entry `entry_number` at the
    /// entry's path. The entry becomes an edit that starts from `base_version`
    /// with `base_file_length_bytes` and `base_unix_mode`, and names no file
    /// that desk can hold. The `Deletion` of the path that a rename moved the
    /// file from goes first. A [`DeskMove::Copy`] file keeps its moved file, and
    /// its `Deletion` waits until the entry leaves the outbox.
    pub(crate) fn mark_file_on_desk(
        &self,
        entry_number: u64,
        base_version: &str,
        base_file_length_bytes: u64,
        base_unix_mode: u32,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let copied_file = find_copied_file(&lock(&outbox_entry.meta));
        if copied_file.is_none() {
            self.remove_moved_deletion(&outbox_entry)?;
        }
        self.change_entry_unlocked(
            &outbox_entry,
            |_| Ok(()),
            |outbox_meta| {
                outbox_meta.entry_kind = OutboxEntryKind::Edit;
                outbox_meta.moved_from = copied_file;
                outbox_meta.desk_may_hold = None;
                outbox_meta.base_version = base_version.to_string();
                outbox_meta.base_file_length_bytes = base_file_length_bytes;
                outbox_meta.base_unix_mode = Some(base_unix_mode);
            },
        )
    }

    /// Make the claimed edit `entry_number`, whose file desk does not have, a
    /// new file made at `name_time_unix_ns`. The edit's log holds each byte of
    /// the file.
    pub(crate) fn mark_file_absent(
        &self,
        entry_number: u64,
        name_time_unix_ns: i64,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        self.change_entry_unlocked(
            &outbox_entry,
            |_| Ok(()),
            |outbox_meta| {
                outbox_meta.entry_kind = OutboxEntryKind::NewFile { name_time_unix_ns };
                outbox_meta.base_version = NEW_FILE_BASE_VERSION.to_string();
                outbox_meta.base_file_length_bytes = 0;
                outbox_meta.moved_from = None;
                outbox_meta.desk_may_lack = false;
            },
        )
    }

    /// Remove the `Deletion` of the path that a rename moved the file of
    /// `outbox_entry` from. Returns that path. The caller holds
    /// `mutation_lock`.
    fn remove_moved_deletion(
        &self,
        outbox_entry: &OutboxEntry,
    ) -> Result<Option<Vec<String>>, OutboxError> {
        let moved_from = lock(&outbox_entry.meta).moved_from.clone();
        let Some(MovedFile { path_names, .. }) = moved_from else {
            return Ok(None);
        };
        let Some(source_entry) = self.find_entry_by_path(&path_names) else {
            return Ok(None);
        };
        if !lock(&source_entry.meta).is_deletion() {
            return Ok(None);
        }
        self.remove_entry_unlocked(source_entry.entry_number)?;
        Ok(Some(path_names))
    }

    /// Whether the `Deletion` at `path_names` waits for an entry that took its
    /// file.
    pub(crate) fn is_moved_away(&self, path_names: &[String]) -> bool {
        self.list_readable_entries()
            .iter()
            .any(|outbox_entry| is_moved_from(&lock(&outbox_entry.meta), path_names))
    }

    /// What the waiting entries make of the name `path_names` on the viewer.
    /// `None` for a name that they leave as desk has it.
    pub(crate) fn find_waiting_name(&self, path_names: &[String]) -> Option<WaitingName> {
        let outbox_entry = self.find_entry_by_path(path_names)?;
        let waiting_name = lock(&outbox_entry.meta).find_waiting_name();
        waiting_name
    }

    /// The file `path_names` as the entry that holds bytes for it started from
    /// it. `None` without such an entry, and for an edit of a file that desk no
    /// longer has. The length and the times of the edit are not in the
    /// attributes.
    pub(crate) fn describe_base_file(
        &self,
        path_names: &[String],
    ) -> Option<FileServiceAttributes> {
        let outbox_meta = self.entry_meta_for_path(path_names)?;
        if let Some(WaitingName::File(attributes)) = outbox_meta.find_waiting_name() {
            return Some(attributes);
        }
        if outbox_meta.outbox_state == OutboxEntryState::GoneFromDesk {
            return None;
        }
        Some(FileServiceAttributes {
            entry_kind: FileEntryKind::RegularFile,
            file_length_bytes: outbox_meta.base_file_length_bytes,
            unix_mode: outbox_meta.get_shown_mode().unwrap_or(0o600),
            file_version: outbox_meta.base_version,
            entry_identity_key: String::new(),
            modified_time_unix_ns: 0,
        })
    }

    /// The number and the metadata of the entry of the file `path_names`, of any
    /// kind.
    pub(crate) fn find_entry_meta(&self, path_names: &[String]) -> Option<(u64, OutboxMeta)> {
        let outbox_entry = self.find_entry_by_path(path_names)?;
        let outbox_meta = lock(&outbox_entry.meta).clone();
        Some((outbox_entry.entry_number, outbox_meta))
    }

    /// The entry of each file in the folder `folder_path_names`, in name order.
    fn list_entries_in(&self, folder_path_names: &[String]) -> Vec<Arc<OutboxEntry>> {
        let index = lock(&self.index);
        index
            .number_by_path
            .range(folder_path_names.to_vec()..)
            .take_while(|(path_names, _)| path_names.starts_with(folder_path_names))
            .filter(|(path_names, _)| path_names.len() == folder_path_names.len() + 1)
            .filter_map(|(_, entry_number)| index.entries_by_number.get(entry_number).cloned())
            .collect()
    }

    /// Every name in the folder `folder_path_names` that the waiting entries
    /// change, in name order.
    pub(crate) fn list_waiting_names_in(
        &self,
        folder_path_names: &[String],
    ) -> Vec<(String, WaitingName)> {
        self.list_entries_in(folder_path_names)
            .iter()
            .filter_map(|outbox_entry| {
                let meta = lock(&outbox_entry.meta);
                Some((meta.path_names.last()?.clone(), meta.find_waiting_name()?))
            })
            .collect()
    }

    /// When the viewer last changed a name in the folder `folder_path_names`, of
    /// the changes that desk does not have, in nanoseconds since the Unix epoch.
    pub(crate) fn find_last_name_time_in(&self, folder_path_names: &[String]) -> Option<i64> {
        self.list_entries_in(folder_path_names)
            .iter()
            .filter_map(|outbox_entry| lock(&outbox_entry.meta).find_name_time())
            .max()
    }

    /// Whether the entry of the file `path_names` changes a name, or holds the
    /// bytes of a file that desk has under another name.
    pub(crate) fn has_waiting_name(&self, path_names: &[String]) -> bool {
        self.find_entry_by_path(path_names)
            .is_some_and(|outbox_entry| {
                let meta = lock(&outbox_entry.meta);
                meta.entry_kind != OutboxEntryKind::Edit || meta.moved_from.is_some()
            })
    }

    fn append_finished_write_to_entry(
        &self,
        outbox_entry: &OutboxEntry,
        finished_write: &FinishedWrite,
        outbox_state: OutboxEntryState,
    ) -> Result<u64, OutboxError> {
        let should_set_length =
            lock(&outbox_entry.log).is_empty() || finished_write.has_new_content();
        let base_file_length_bytes = lock(&outbox_entry.meta).base_file_length_bytes;
        self.store_entry_change(
            outbox_entry,
            |log| {
                if should_set_length {
                    log.append_truncate(
                        finished_write.file_length_bytes,
                        base_file_length_bytes,
                        &self.folder_path,
                    )?;
                }
                finished_write.snapshot.copy_into_write_log(
                    &finished_write.data_file,
                    log,
                    &self.folder_path,
                )
            },
            |outbox_meta| {
                outbox_meta.file_length_bytes = finished_write.file_length_bytes;
                outbox_meta.outbox_state = outbox_state;
            },
        )
    }

    /// Every readable outbox entry, ordered by entry number, plus the
    /// unreadable entries.
    pub(crate) fn list_entries(&self) -> Vec<OutboxEntrySummary> {
        let mut summaries: Vec<OutboxEntrySummary> = self
            .list_readable_entries()
            .into_iter()
            .map(|outbox_entry| outbox_entry.build_summary())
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
        let is_index_empty = lock(&self.index).entries_by_number.is_empty();
        let is_unreadable_list_empty = self
            .unreadable_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty();
        is_index_empty && is_unreadable_list_empty
    }

    /// Take a snapshot of one entry.
    pub(crate) fn snapshot(&self, entry_number: u64) -> Result<OutboxSnapshot, OutboxError> {
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let log = lock(&outbox_entry.log);
        let meta = lock(&outbox_entry.meta).clone();
        let data_file = log.try_clone_data_file()?;
        Ok(OutboxSnapshot {
            meta: meta.clone(),
            revision: outbox_entry.revision.load(Ordering::SeqCst),
            finished_write: FinishedWrite {
                path_names: meta.path_names,
                base_version: meta.base_version,
                base_file_length_bytes: meta.base_file_length_bytes,
                base_unix_mode: meta.base_unix_mode,
                file_length_bytes: log.effective_file_length(meta.base_file_length_bytes),
                snapshot: log.snapshot(),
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
        outbox_entry
            .is_refusal_reported
            .store(false, Ordering::SeqCst);
        drop(meta);
        drop(outbox_claim);
        self.report_changed_entries(&[outbox_entry]);
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        Ok(true)
    }

    /// Mark one entry waiting to send, and give it the next revision. The entry
    /// must be `NeedsChoice` or `Refused` with a reason that can succeed when
    /// sent again.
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
        // An answer to the question the entry asked names no entry from here on.
        outbox_entry.revision.fetch_add(1, Ordering::SeqCst);
        self.report_changed_entries(&[outbox_entry]);
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        Ok(())
    }

    /// Record that desk has `saved_edit` of the entry `entry_number` at
    /// `sent_revision`. When it has the whole edit and no edit arrived during the
    /// send, removes the entry and returns `true`. Otherwise moves the base to
    /// the saved file, keeps the entry waiting to send, and returns `false`. A
    /// mode that desk does not have stays a change of the entry.
    pub(crate) fn finish_save(
        &self,
        entry_number: u64,
        sent_revision: u64,
        saved_edit: &SavedEdit<'_>,
    ) -> Result<bool, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let is_sent_revision = outbox_entry.revision.load(Ordering::SeqCst) == sent_revision;
        if is_sent_revision && saved_edit.is_mode_saved {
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
            updated_meta.base_version = saved_edit.file_version.to_string();
            updated_meta.base_file_length_bytes = saved_edit.file_length_bytes;
            if saved_edit.is_mode_saved {
                updated_meta.base_unix_mode =
                    saved_edit.changed_unix_mode.or(updated_meta.base_unix_mode);
            }
            updated_meta.outbox_state = OutboxEntryState::WaitingToSend;
            write_meta_file(&meta_file_path, &updated_meta)?;
            *meta = updated_meta;
        }
        self.report_changed_entries(&[outbox_entry]);
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        Ok(false)
    }

    /// Give one claimed entry the file `new_path_names`, which has
    /// `new_base_attributes` on desk: add the ranges of `uncovered_write` to
    /// its log and mark it waiting to send. `uncovered_write` holds every range
    /// of the edit's file that the log does not cover, so the entry covers its
    /// whole file afterwards. The times of the edit stay, and so does a
    /// [`DeskMove::Copy`] moved file. The caller holds the path guards.
    ///
    /// # Errors
    /// [`OutboxError::NotFound`] for an unknown entry number, and a log or a
    /// meta file that cannot be written.
    pub(crate) fn move_whole_edit_to_base(
        &self,
        entry_number: u64,
        uncovered_write: &FinishedWrite,
        new_path_names: &[String],
        new_base_attributes: &FileServiceAttributes,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let outbox_entry = self.find_entry(entry_number).ok_or(OutboxError::NotFound)?;
        let previous_meta = lock(&outbox_entry.meta).clone();
        let updated_meta = OutboxMeta {
            new_unix_mode: previous_meta.new_unix_mode,
            file_length_bytes: previous_meta.file_length_bytes,
            moved_from: find_copied_file(&previous_meta),
            ..OutboxMeta::from_base(new_path_names, OutboxEntryKind::Edit, new_base_attributes)
        };
        let entry_times = lock(&outbox_entry.log).get_entry_times();
        lock(&outbox_entry.log).commit_append(
            |log| {
                self.append_uncovered_write(log, uncovered_write)?;
                log.append_times(entry_times, &self.folder_path)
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
        self.report_changed_entries(&[outbox_entry]);
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        Ok(())
    }

    /// Add the ranges of `uncovered_write`, which holds every range of a file that
    /// `log` does not cover, and the length of that file. The log then gives the
    /// same file over every base.
    fn append_uncovered_write(
        &self,
        log: &mut LogCommit<'_>,
        uncovered_write: &FinishedWrite,
    ) -> Result<(), WriteLogError> {
        uncovered_write.snapshot.copy_into_write_log(
            &uncovered_write.data_file,
            log,
            &self.folder_path,
        )?;
        let file_length_bytes = uncovered_write.file_length_bytes;
        log.append_truncate(file_length_bytes, file_length_bytes, &self.folder_path)
    }

    /// Mark every waiting entry as needing the person's choice. The choice about
    /// a file that a rename moved holds for the `Deletion` of its old path too,
    /// which stays waiting.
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
            let mut updated_meta = lock(&outbox_entry.meta).clone();
            let is_deletion_of_moved_file =
                updated_meta.is_deletion() && self.is_moved_away(&updated_meta.path_names);
            if updated_meta.outbox_state != OutboxEntryState::WaitingToSend
                || is_deletion_of_moved_file
            {
                continue;
            }
            updated_meta.outbox_state = OutboxEntryState::NeedsChoice;
            write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
            *lock(&outbox_entry.meta) = updated_meta;
        }
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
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

    /// Whether an entry under `path_names` waits to be sent. A `Deletion` that
    /// waits for the entry that took its file does so while that entry waits to be
    /// sent.
    pub(crate) fn has_entry_to_send_under(&self, path_names: &[String]) -> bool {
        let outbox_metas: Vec<OutboxMeta> = self
            .list_readable_entries()
            .iter()
            .map(|outbox_entry| lock(&outbox_entry.meta).clone())
            .collect();
        let is_waiting =
            |outbox_meta: &OutboxMeta| outbox_meta.outbox_state == OutboxEntryState::WaitingToSend;
        outbox_metas
            .iter()
            .filter(|outbox_meta| {
                outbox_meta.path_names.starts_with(path_names) && is_waiting(outbox_meta)
            })
            .any(|outbox_meta| {
                outbox_metas
                    .iter()
                    .find(|holder_meta| {
                        outbox_meta.is_deletion()
                            && is_moved_from(holder_meta, &outbox_meta.path_names)
                    })
                    .is_none_or(is_waiting)
            })
    }

    /// The states of the entries under `path_names`.
    pub(crate) fn list_states_under(&self, path_names: &[String]) -> Vec<OutboxEntryState> {
        self.list_entries()
            .into_iter()
            .filter(|outbox_entry| outbox_entry.path_names.starts_with(path_names))
            .map(|outbox_entry| outbox_entry.outbox_state)
            .collect()
    }

    /// The reason with which desk refused the edit of the file `path_names`.
    /// `None` when no edit of the file stands in the state `Refused`.
    pub(crate) fn find_refusal_reason(&self, path_names: &[String]) -> Option<SaveRefusalReason> {
        match self.entry_meta_for_path(path_names)?.outbox_state {
            OutboxEntryState::Refused { refusal_reason } => Some(refusal_reason),
            _ => None,
        }
    }

    /// [`find_refusal_reason`](Self::find_refusal_reason), once for each
    /// refusal: a second call gives `None` until desk refuses the file again.
    pub(crate) fn take_refusal_reason(&self, path_names: &[String]) -> Option<SaveRefusalReason> {
        let outbox_entry = self.find_entry_by_path(path_names)?;
        let OutboxEntryState::Refused { refusal_reason } =
            lock(&outbox_entry.meta).outbox_state.clone()
        else {
            return None;
        };
        let is_already_reported = outbox_entry
            .is_refusal_reported
            .swap(true, Ordering::SeqCst);
        (!is_already_reported).then_some(refusal_reason)
    }

    /// Whether the entry `entry_number` stands and took no save since
    /// `revision`.
    pub(crate) fn is_entry_at_revision(&self, entry_number: u64, revision: u64) -> bool {
        self.find_entry(entry_number)
            .is_some_and(|outbox_entry| outbox_entry.revision.load(Ordering::SeqCst) == revision)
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

    /// Whether the last send of an entry failed whose file is under `path_names`
    /// on the viewer or on desk.
    pub(crate) fn has_failed_send_under(&self, path_names: &[String]) -> bool {
        self.list_readable_entries().iter().any(|outbox_entry| {
            outbox_entry.has_failed_send.load(Ordering::SeqCst)
                && lock(&outbox_entry.meta).has_path_under(path_names)
        })
    }

    /// Forget each failed send that
    /// [`has_failed_send_under`](Self::has_failed_send_under) finds. Returns
    /// whether there was one.
    pub(crate) fn clear_failed_sends_under(&self, path_names: &[String]) -> bool {
        let mut has_cleared_failure = false;
        for outbox_entry in self.list_readable_entries() {
            if lock(&outbox_entry.meta).has_path_under(path_names) {
                has_cleared_failure |= outbox_entry.has_failed_send.swap(false, Ordering::SeqCst);
            }
        }
        has_cleared_failure
    }

    /// Remove the entry `entry_number`, which the caller reserved, and its files.
    pub(crate) fn remove_reserved_entry(&self, entry_number: u64) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        self.remove_entry_unlocked(entry_number)
    }

    /// Remove the entry that `outbox_claim` holds, and its files, as
    /// [`remove_entry`](Self::remove_entry) states.
    pub(crate) fn remove_claimed_entry(
        &self,
        outbox_claim: &OutboxClaim,
    ) -> Result<Option<Vec<String>>, OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        let moved_path_names = self.remove_moved_deletion(&outbox_claim.outbox_entry)?;
        self.remove_entry_unlocked(outbox_claim.outbox_entry.entry_number)?;
        Ok(moved_path_names)
    }

    /// Remove one entry and its files. When a rename moved its file here from a
    /// path where desk still has it, the `Deletion` of that path goes first, and
    /// the path is returned. When the entry is a `Deletion` itself, the entry that
    /// took its file keeps the bytes as its own.
    ///
    /// # Errors
    /// [`OutboxError::Sending`] while a send claim or reservation holds the
    /// entry.
    pub(crate) fn remove_entry(
        &self,
        entry_number: u64,
    ) -> Result<Option<Vec<String>>, OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut moved_path_names = None;
        if let Some(outbox_entry) = self.find_entry(entry_number) {
            if outbox_entry.is_claimed.load(Ordering::SeqCst) {
                return Err(OutboxError::Sending);
            }
            moved_path_names = self.remove_moved_deletion(&outbox_entry)?;
            let outbox_meta = lock(&outbox_entry.meta).clone();
            if outbox_meta.is_deletion() {
                self.forget_moved_from(&outbox_meta.path_names)?;
            }
        }
        self.remove_entry_unlocked(entry_number)?;
        Ok(moved_path_names)
    }

    /// Reserve the outbox entry of the file `path_names` against sends. Returns
    /// [`OutboxError::Sending`] when it already has a claim or reservation.
    pub(crate) fn reserve_entry(
        &self,
        path_names: &[String],
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        self.reserve_entries(|outbox_meta| outbox_meta.path_names == path_names)
    }

    /// Give the edit of the file `path_names` the new version and mode of
    /// `base_replacement` when it started from its replaced version.
    pub(crate) fn replace_base_version(
        &self,
        path_names: &[String],
        base_replacement: &BaseReplacement<'_>,
    ) -> Result<(), OutboxError> {
        let _mutation_guard = lock(&self.mutation_lock);
        for outbox_entry in self.list_readable_entries() {
            let mut meta = lock(&outbox_entry.meta);
            if meta.path_names != path_names
                || meta.base_version != base_replacement.replaced_version
            {
                continue;
            }
            let mut updated_meta = meta.clone();
            updated_meta.base_version = base_replacement.new_version.to_string();
            updated_meta.base_unix_mode = Some(base_replacement.new_unix_mode);
            write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
            *meta = updated_meta;
            drop(meta);
            self.report_changed_entries(&[outbox_entry]);
            sync_directory(&self.folder_path, SyncStrength::Durable)?;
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
        self.reserve_entries(|outbox_meta| outbox_meta.path_names.starts_with(path_names))
    }

    /// Reserve every outbox entry under `from_path_names` or `to_path_names`,
    /// and each entry whose file desk has under `from_path_names`, against sends.
    /// Returns [`OutboxError::Sending`]
    /// when an affected entry already has a claim or reservation.
    pub(crate) fn reserve_rename(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Result<OutboxSubtreeReservation, OutboxError> {
        self.reserve_entries(|outbox_meta| {
            outbox_meta.has_path_under(from_path_names)
                || outbox_meta.path_names.starts_with(to_path_names)
        })
    }

    /// Move every entry under `from_path_names` to `to_path_names`, with the
    /// paths there that a rename moved files from, and remove the entries
    /// `replaced_entry_numbers`. The entry of
    /// `from_path_names` itself takes `base_replacement` when it started from
    /// its replaced version, and keeps its base otherwise. `reservation`
    /// ends with this method.
    pub(crate) fn apply_reserved_rename(
        &self,
        reservation: OutboxSubtreeReservation,
        from_path_names: &[String],
        to_path_names: &[String],
        base_replacement: &BaseReplacement<'_>,
        replaced_entry_numbers: &[u64],
    ) -> Result<(), OutboxError> {
        let _mutation_guard = self
            .mutation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut moved_entries = Vec::new();
        for outbox_entry in self.list_readable_entries() {
            let outbox_meta = lock(&outbox_entry.meta).clone();
            if !outbox_meta.has_path_under(from_path_names) {
                continue;
            }
            let new_path_names =
                super::map_path_under(&outbox_meta.path_names, from_path_names, to_path_names);
            moved_entries.push((outbox_entry, outbox_meta.path_names, new_path_names));
        }
        if moved_entries.is_empty() && replaced_entry_numbers.is_empty() {
            return Ok(());
        }
        for entry_number in replaced_entry_numbers {
            if let Err(error) = self.remove_entry_unlocked(*entry_number) {
                if !matches!(error, OutboxError::NotFound) {
                    return Err(error);
                }
            }
        }
        let mut renamed_entries = Vec::new();
        let rename_result = moved_entries.into_iter().try_for_each(
            |(outbox_entry, old_path_names, new_path_names)| -> io::Result<()> {
                let mut meta = lock(&outbox_entry.meta);
                let mut updated_meta = meta.clone();
                updated_meta.path_names = new_path_names.clone();
                if let Some(moved_file) = &mut updated_meta.moved_from {
                    moved_file.path_names = super::map_path_under(
                        &moved_file.path_names,
                        from_path_names,
                        to_path_names,
                    );
                }
                if old_path_names == from_path_names
                    && updated_meta.base_version == base_replacement.replaced_version
                {
                    updated_meta.base_version = base_replacement.new_version.to_string();
                    updated_meta.base_unix_mode = Some(base_replacement.new_unix_mode);
                }
                write_meta_file(&outbox_entry.meta_file_path, &updated_meta)?;
                *meta = updated_meta;
                drop(meta);
                let mut index = lock(&self.index);
                index.number_by_path.remove(&old_path_names);
                index
                    .number_by_path
                    .insert(new_path_names, outbox_entry.entry_number);
                drop(index);
                renamed_entries.push(outbox_entry);
                Ok(())
            },
        );
        let sync_result =
            rename_result.and_then(|()| sync_directory(&self.folder_path, SyncStrength::Durable));
        drop(reservation);
        self.report_changed_entries(&renamed_entries);
        Ok(sync_result?)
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
        is_reserved: impl Fn(&OutboxMeta) -> bool,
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
                .filter(|outbox_entry| is_reserved(&lock(&outbox_entry.meta)))
                .cloned()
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
            outbox_entry.remove_files()?;
            sync_directory(&self.folder_path, SyncStrength::Durable)?;
            let meta = lock(&outbox_entry.meta);
            let mut index = lock(&self.index);
            if index.number_by_path.get(&meta.path_names) == Some(&entry_number) {
                index.number_by_path.remove(&meta.path_names);
            }
            index.entries_by_number.remove(&entry_number);
            drop(index);
            drop(meta);
            self.report_removed_entry(entry_number);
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
        sync_directory(&self.folder_path, SyncStrength::Durable)?;
        self.unreadable_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|summary| summary.entry_number != entry_number);
        self.report_removed_entry(entry_number);
        Ok(())
    }

    /// Whether the entry for `path_names` started from `file_version`.
    pub(crate) fn is_base_version(&self, path_names: &[String], file_version: &str) -> bool {
        self.find_edit_by_path(path_names)
            .is_some_and(|outbox_entry| lock(&outbox_entry.meta).base_version == file_version)
    }

    /// The metadata of the outbox entry that holds bytes for the file
    /// `path_names`, when one exists.
    pub(crate) fn entry_meta_for_path(&self, path_names: &[String]) -> Option<OutboxMeta> {
        let outbox_entry = self.find_edit_by_path(path_names)?;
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

    /// The modification time that the outbox entry for `path_names` gives its
    /// file ([`WriteLog::find_modified_time`]).
    pub(crate) fn find_modified_time(&self, path_names: &[String]) -> Option<i64> {
        let outbox_entry = self.find_entry_by_path(path_names)?;
        let modified_time = lock(&outbox_entry.log).find_modified_time();
        modified_time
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

/// Whether a rename on the viewer moved the file of `outbox_meta` from
/// `path_names`, where desk still has it.
fn is_moved_from(outbox_meta: &OutboxMeta, path_names: &[String]) -> bool {
    outbox_meta
        .moved_from
        .as_ref()
        .is_some_and(|moved_file| moved_file.path_names == path_names)
}

/// The moved file of `outbox_meta` when desk copies it to the entry's path
/// ([`DeskMove::Copy`]). `None` for a file that desk renames, and for an entry
/// that no rename moved.
fn find_copied_file(outbox_meta: &OutboxMeta) -> Option<MovedFile> {
    outbox_meta
        .moved_from
        .clone()
        .filter(|moved_file| moved_file.desk_move == DeskMove::Copy)
}

/// A random number for the first revision of each entry of one open outbox.
fn pick_first_revision() -> io::Result<u64> {
    let mut random_bytes = [0; 8];
    getrandom::fill(&mut random_bytes)
        .map_err(|random_error| io::Error::other(random_error.to_string()))?;
    // At least half of the numbers stay above it, one for each save.
    Ok(u64::from_le_bytes(random_bytes) >> 1)
}

fn unreadable_summary(
    entry_number: u64,
    path_names: Vec<String>,
    reason_text: String,
) -> OutboxEntrySummary {
    OutboxEntrySummary {
        entry_number,
        revision: 0,
        path_names,
        entry_kind: OutboxEntryKind::Edit,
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
