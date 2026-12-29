//! The viewer-side state of one session folder: the state folder
//! on disk, one shared file service connection, the kept listings
//! and attributes, the on-disk byte range cache, and the reads ahead
//! of an app that reads a file in order.
//!
//! One `SessionFolder` per saved server owns at most one live
//! connection. The first call that needs desk dials; calls that
//! arrive during the dial wait for the same outcome. After admission
//! the watch stream opens and its reader thread applies each watch
//! record to the kept entries. A dropped link ends the connection
//! and every call on it; the next call dials again.
//!
//! Calls share one deadline across dial, admission and transfer. Changes of
//! one entry run one after the other, as the `running_changes` module states.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{select_readable_execute_bits, CreatedLinkTarget};
use koshi_ipc::file_service::{
    FileEntryKind, FileServiceAttributes, FileServiceEntry, FileServiceRefusal,
    FileServiceWatchRecord, FolderWatchState,
};
use koshi_ipc::forward_stream::StreamSocket;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_wire::is_retryable_refusal;
use koshi_ipc::session_folder::{
    resolve_session_folder_state_path, resolve_session_folder_states_path, ShownEdit, WaitingEdit,
    WaitingEditAnswer, WaitingEditOutcome, WaitingEditState, MAX_SHOWN_RANGE_COUNT,
};
use koshi_ipc::transfer::{format_copy_name, format_marked_name};
use koshi_link::file_service_client::{
    dial_file_service_connection_until, FileRangeAnswer, FileServiceCallError,
    FileServiceConnection, FileServiceDialError, FileServiceStreamWriteError, ListedFolder,
};
use koshi_link::remote_client::{prepare_saved_server, SavedServerHandle};
use serde::{Deserialize, Serialize};

pub(crate) mod change_events;
pub(crate) mod change_queue;
pub(crate) mod id_table;
pub(crate) mod kept_entries;
pub(crate) mod local_store;
pub(crate) mod mount_lifetime;
pub(crate) mod outbox;
pub(crate) mod range_cache;
pub(crate) mod read_ahead;
pub(crate) mod running_changes;
pub(crate) mod spool;
pub(crate) mod write_log;

#[cfg(test)]
mod tests;

use change_events::ChangeEvents;
pub use change_events::{SessionMachineChange, SessionMachineChangeKind};
use change_queue::ChangeQueue;
use id_table::IdTable;
use kept_entries::{KeptEntries, KeptEntryPlan, KeptListPlan, MAX_LISTED_ENTRY_COUNT_ON_MISS};
use koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES;
use local_store::{is_viewer_own_name, LocalStore, LocalStoreError};
use mount_lifetime::SessionFolderMountLifetime;
use outbox::{Outbox, OutboxError};
use range_cache::{RangeCache, MAX_RANGE_CACHE_BYTE_COUNT, RANGE_CACHE_BLOCK_BYTE_COUNT};
use read_ahead::ReadAhead;
use running_changes::{ChangeTicket, ChangeWait, FolderChange, RunningChanges};
use spool::{BaseReplacement, FinishedWrite, Spool, SpoolDescription};
use write_log::{LogSnapshot, SnapshotRange, WriteLog, WriteLogError};

pub use outbox::{OutboxChange, OutboxEntryState, OutboxEntrySummary, SaveRefusalReason};

/// The folder in the state folder that holds the logs
/// [`SessionFolder::collect_uncovered_ranges`] writes.
const WHOLE_EDITS_FOLDER_NAME: &str = "whole-edits";

/// The most bytes of a waiting edit's file read at once.
const WHOLE_EDIT_CHUNK_BYTE_COUNT: u64 = 1024 * 1024;

/// The file of the log one answer to a waiting edit writes. Dropping it
/// deletes the file.
struct WholeEditLogFile {
    file_path: PathBuf,
}

impl Drop for WholeEditLogFile {
    fn drop(&mut self) {
        if let Err(remove_error) = std::fs::remove_file(&self.file_path) {
            tracing::warn!(%remove_error, "the log of an answer to a waiting edit was not removed");
        }
    }
}

/// Every range of an edit's file that the edit's log does not cover.
struct UncoveredWrite {
    finished_write: FinishedWrite,
    /// Holds the file that `finished_write` reads.
    _log_file: WholeEditLogFile,
}

/// What a session folder tells its router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionFolderSignal {
    /// An entry of the outbox changed.
    OutboxChanged {
        /// The change.
        outbox_change: OutboxChange,
    },
    /// The server became reachable or unreachable.
    ReachabilityChanged,
    /// The server saved the edit of the file `path_names`.
    EditSaved {
        /// The file's path on the server.
        path_names: Vec<String>,
    },
    /// The server refused the grant of the saved server.
    GrantRefused,
}

/// Takes each [`SessionFolderSignal`] of one session folder.
pub type SessionFolderSignalListener = Arc<dyn Fn(SessionFolderSignal) + Send + Sync>;

/// A file with an execute bit that a rename moved away from its name.
struct MovedProgram {
    /// The name it had: names from a root.
    path_names: Vec<String>,
    unix_mode: u32,
    moved_at: Instant,
}

/// One rename whose remote call may already have completed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingRename {
    entry_id: u64,
    new_parent_entry_id: u64,
    new_entry_name: String,
    from_path_names: Vec<String>,
    to_path_names: Vec<String>,
    replaced_entry_id: Option<u64>,
    /// What desk gave for the source just before the rename call.
    source_attributes: FileServiceAttributes,
    replaced_spool_file_numbers: Vec<u64>,
    replaced_outbox_entry_numbers: Vec<u64>,
}

impl PendingRename {
    fn build_change(&self) -> FolderChange {
        FolderChange::Rename {
            from_path_names: self.from_path_names.clone(),
            to_path_names: self.to_path_names.clone(),
        }
    }
}

/// The folder of the state folder that holds one file per pending rename,
/// `<change number>.json`.
const PENDING_RENAMES_FOLDER_NAME: &str = "pending-renames";

/// Read every pending rename in `folder_path` with its change number. A file
/// that a stopped write left goes.
fn read_pending_renames(folder_path: &Path) -> io::Result<Vec<(u64, PendingRename)>> {
    let mut pending_renames = Vec::new();
    for folder_entry in std::fs::read_dir(folder_path)? {
        let file_path = folder_entry?.path();
        if file_path
            .extension()
            .is_some_and(|extension| extension == "tmp")
        {
            std::fs::remove_file(&file_path)?;
            continue;
        }
        let change_number = file_path
            .file_stem()
            .and_then(|file_stem| file_stem.to_str())
            .and_then(|number_text| number_text.parse::<u64>().ok());
        let Some(change_number) = change_number else {
            continue;
        };
        let pending_rename = serde_json::from_slice(&std::fs::read(&file_path)?)
            .map_err(|parse_error| io::Error::new(io::ErrorKind::InvalidData, parse_error))?;
        pending_renames.push((change_number, pending_rename));
    }
    Ok(pending_renames)
}

/// Write one pending rename before its remote call.
fn write_pending_rename(path: &Path, pending_rename: &PendingRename) -> io::Result<()> {
    let bytes = serde_json::to_vec(pending_rename)
        .map_err(|encode_error| io::Error::new(io::ErrorKind::InvalidData, encode_error))?;
    let temporary_path = path.with_extension("tmp");
    let mut create_options = std::fs::OpenOptions::new();
    create_options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create_options.mode(0o600);
    }
    let mut temporary_file = create_options.open(&temporary_path)?;
    temporary_file.write_all(&bytes)?;
    temporary_file.sync_all()?;
    drop(temporary_file);
    #[cfg(not(windows))]
    std::fs::rename(&temporary_path, path)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let source: Vec<u16> = temporary_path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let destination: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: Both paths are NUL-terminated and live through the call.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if let Some(parent_path) = path.parent() {
        spool::sync_directory(parent_path)?;
    }
    Ok(())
}

/// Remove the pending rename after local state matches the server.
fn clear_pending_rename(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(remove_error) => return Err(remove_error),
    }
    if let Some(parent_path) = path.parent() {
        spool::sync_directory(parent_path)?;
    }
    Ok(())
}

/// The entry id of the session folder's root.
pub const ROOT_ENTRY_ID: u64 = id_table::ROOT_ENTRY_ID;

/// How long a call whose answer the viewer does not hold waits for
/// desk: 10 seconds from the call's start.
const UNREACHABLE_READ_WAIT_DURATION: Duration = Duration::from_secs(10);

/// How long a new file takes the execute bits of the file that a rename moved
/// away from its name: 15 seconds.
const MOVED_PROGRAM_DURATION: Duration = Duration::from_secs(15);

/// The most moved programs that the folder remembers. The next one takes the
/// place of the oldest.
const MAX_MOVED_PROGRAM_COUNT: usize = 1024;

/// The text of the `format` file in state format 1.
const STATE_FOLDER_FORMAT_TEXT: &str = "1\n";

/// The most blocks of one read-ahead call.
const MAX_READ_AHEAD_CALL_BLOCK_COUNT: usize = 8;

/// The most read-ahead calls that run at one time.
const MAX_READ_AHEAD_CALL_COUNT: usize = 8;

/// The most read-ahead calls that wait for a thread: one full window for each
/// of 8 files.
const MAX_WAITING_READ_AHEAD_CALL_COUNT: usize = 64;

/// One entry a lookup found: its id and its attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundEntry {
    /// The entry id. Ids stay stable across a viewer router
    /// restart while the id table stands.
    pub entry_id: u64,
    /// The entry's attributes.
    pub attributes: FileServiceAttributes,
}

/// One folder listing answer: every entry of the folder with its
/// attributes, plus the names the wire cannot carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderListing {
    /// The folder's entries, sorted by stored name when answered
    /// from kept state.
    pub entries: Vec<koshi_ipc::file_service::FileServiceEntry>,
    /// Names in the folder the wire cannot carry, in read order.
    pub unrepresentable_entry_names: Vec<String>,
}

/// How a session folder call ended.
#[derive(Debug)]
pub enum SessionFolderError {
    /// The saved server carries no certificate fingerprint. No
    /// folder was created.
    NoCertificateFingerprint,
    /// The state folder's `format` file holds text other than
    /// `1\n`. Nothing in the folder changed.
    UnknownStateFormat {
        /// The exact text the `format` file holds.
        found_text: String,
    },
    /// Reading or writing the state folder failed.
    StateFolder(io::Error),
    /// The id left the table, or the table never held it.
    StaleEntryId,
    /// Desk refused the call.
    Refused(FileServiceRefusal),
    /// Desk did not answer inside the wait window, or answered only
    /// refusals that a later dial may not get, or the folder is closed.
    Unreachable,
    /// The server refused the dial itself, with a refusal that is not
    /// [`is_retryable_refusal`]. Every call after the refusal
    /// answers this at once, with no further dial.
    GrantRefused {
        /// The refusal sentence the server sent.
        message: String,
    },
    /// Desk answered with a record shape the call does not expect,
    /// or bytes that do not decode.
    MalformedAnswer {
        /// What the answer held instead.
        error_detail: String,
    },
    /// The viewer's disk holds no space for the spool or the local store.
    NoSpaceOnViewerDisk,
    /// The outbox holds no entry with that number.
    OutboxEntryNotFound,
    /// The edit is streaming to desk, or another answer to it runs.
    OutboxEntrySending,
    /// The answer does not apply to what the edit waits for.
    AnswerNotOffered,
    /// The edit has another revision than the one that was answered. Nothing
    /// changed.
    EditChanged,
    /// An app has the file open with bytes it did not finish, or saved the
    /// file while the answer ran. Nothing changed.
    EditInUse,
    /// The cache does not hold every byte of the file that the edit did not
    /// change, and desk no longer has that version. A rename also gives it when
    /// desk did not take the edit of the renamed file.
    EditIncomplete,
    /// Desk refused the last save of the file. The edit waits in the outbox.
    SaveRefused {
        /// Why desk refused the save.
        refusal_reason: SaveRefusalReason,
    },
    /// The local store holds no file with that path.
    LocalFileNotFound,
}

impl fmt::Display for SessionFolderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionFolderError::NoCertificateFingerprint => {
                write!(
                    formatter,
                    "the saved server carries no certificate fingerprint"
                )
            }
            SessionFolderError::UnknownStateFormat { found_text } => {
                write!(
                    formatter,
                    "the session folder state format is unknown: {found_text:?}"
                )
            }
            SessionFolderError::StateFolder(state_error) => {
                write!(formatter, "the session folder state failed: {state_error}")
            }
            SessionFolderError::StaleEntryId => {
                write!(formatter, "the entry id is no longer held")
            }
            SessionFolderError::Refused(refusal) => {
                write!(formatter, "desk refused the call: {refusal:?}")
            }
            SessionFolderError::Unreachable => write!(formatter, "desk is not reachable"),
            SessionFolderError::GrantRefused { message } => write!(formatter, "{message}"),
            SessionFolderError::MalformedAnswer { error_detail } => {
                write!(
                    formatter,
                    "the file service answer did not decode: {error_detail}"
                )
            }
            SessionFolderError::NoSpaceOnViewerDisk => {
                write!(formatter, "the viewer's disk has no space")
            }
            SessionFolderError::OutboxEntryNotFound => {
                write!(formatter, "the outbox holds no such entry")
            }
            SessionFolderError::OutboxEntrySending => {
                write!(formatter, "the edit is being saved now")
            }
            SessionFolderError::AnswerNotOffered => {
                write!(formatter, "the edit no longer waits for this answer")
            }
            SessionFolderError::EditChanged => {
                write!(
                    formatter,
                    "the file was saved again after this question; answer the new question"
                )
            }
            SessionFolderError::EditInUse => {
                write!(
                    formatter,
                    "an app is still writing the file; close it there and answer again"
                )
            }
            SessionFolderError::EditIncomplete => {
                write!(
                    formatter,
                    "this machine no longer holds the whole file, only the changed parts"
                )
            }
            SessionFolderError::SaveRefused { refusal_reason } => {
                write!(formatter, "{}", refusal_reason.describe())
            }
            SessionFolderError::LocalFileNotFound => {
                write!(formatter, "the local file does not exist")
            }
        }
    }
}

impl std::error::Error for SessionFolderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SessionFolderError::StateFolder(state_error) => Some(state_error),
            _ => None,
        }
    }
}

/// The machine kind learned from `ListRoots` on the first dial.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RootKind {
    /// One root: the root path is the empty name list.
    OneRoot,
    /// The viewer supplies a synthetic parent for drive roots.
    DriveRoots,
}

/// A published connection and its generation.
struct LiveConnection {
    connection: Arc<FileServiceConnection>,
    connection_generation: u64,
}

/// The slot of the one shared connection.
enum ConnectionSlot {
    /// No connection stands.
    Idle,
    /// A dial sequence runs. The slot stays in this state across
    /// its backoff sleeps.
    Dialing,
    /// A connection stands.
    Live {
        connection: Arc<FileServiceConnection>,
        connection_generation: u64,
    },
    /// The server refused the dial, with a refusal that is not
    /// [`is_retryable_refusal`]. Latched until the saved server holds
    /// another secret than `refused_token`, or a pending join.
    GrantRefused {
        message: String,
        refused_token: ConnectionToken,
    },
}

/// One block claimed by a range fetch in flight, by path, version and block index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RangeFetchKey {
    path_names: Vec<String>,
    file_version: String,
    block_index: u64,
}

/// One call to desk for blocks that no app asked for yet: blocks in a row of
/// one file version, each claimed in `in_flight_range_fetches`.
struct ReadAheadCall {
    fetch_keys: Vec<RangeFetchKey>,
    byte_count: u64,
}

/// The read-ahead calls that wait for a thread, and the threads.
#[derive(Default)]
struct ReadAheadCalls {
    waiting_calls: VecDeque<ReadAheadCall>,
    running_thread_count: usize,
    thread_handles: Vec<JoinHandle<()>>,
}

/// The shared state of one `SessionFolder`.
struct SharedSessionFolder {
    saved_server_handle: SavedServerHandle,
    expected_certificate_fingerprint: String,
    /// The secret of the saved server at the last dial.
    connection_token: Mutex<ConnectionToken>,
    connection_slot: Mutex<ConnectionSlot>,
    connection_slot_changed: Condvar,
    connection_generation_counter: Mutex<u64>,
    kept_entries: Mutex<KeptEntries>,
    id_table: Arc<Mutex<IdTable>>,
    id_append_lock: Mutex<Option<std::fs::File>>,
    /// The path of the `ids` file.
    ids_file_path: PathBuf,
    id_state_error: Mutex<Option<String>>,
    range_cache: RangeCache,
    in_flight_range_fetches: Mutex<HashSet<RangeFetchKey>>,
    in_flight_range_fetches_changed: Condvar,
    read_ahead: Mutex<ReadAhead>,
    read_ahead_calls: Mutex<ReadAheadCalls>,
    root_kind: Mutex<Option<RootKind>>,
    watch_reader_handle: Mutex<Option<JoinHandle<()>>>,
    is_closed: AtomicBool,
    state_folder_path: PathBuf,
    running_changes: RunningChanges,
    /// The programs that renames moved in the last [`MOVED_PROGRAM_DURATION`],
    /// oldest first, at most one per name.
    moved_programs: Mutex<VecDeque<MovedProgram>>,
    spool: Spool,
    outbox: Outbox,
    local_store: LocalStore,
    is_sender_closed: AtomicBool,
    sender_wake: Mutex<u64>,
    sender_wake_changed: Condvar,
    sender_thread_handle: Mutex<Option<JoinHandle<()>>>,
    mount_lifetime: Mutex<SessionFolderMountLifetime>,
    change_events: Mutex<ChangeEvents>,
    change_queue: Arc<ChangeQueue>,
    /// Whether the last dial ended with no answer from desk.
    is_server_unreachable: AtomicBool,
    /// Whether a connection ended and no dial followed it yet.
    is_redial_due: AtomicBool,
    signal_listener: OnceLock<SessionFolderSignalListener>,
}

/// Lock a mutex, recovering the value from a poisoned lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// Replace the `from_path_names` prefix of `path_names` with
/// `to_path_names`.
pub(super) fn map_path_under(
    path_names: &[String],
    from_path_names: &[String],
    to_path_names: &[String],
) -> Vec<String> {
    let mut mapped = to_path_names.to_vec();
    mapped.extend_from_slice(&path_names[from_path_names.len()..]);
    mapped
}

/// Delete the folder `folder_path` with everything in it. A missing folder
/// changes nothing.
fn remove_folder_if_present(folder_path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(folder_path) {
        Err(remove_error) if remove_error.kind() != io::ErrorKind::NotFound => Err(remove_error),
        _ => Ok(()),
    }
}

/// Write `file_bytes` to `file_path` in a new file mode 0600 on Unix.
fn write_private_file(file_path: &Path, file_bytes: &[u8]) -> io::Result<()> {
    let mut create_options = std::fs::OpenOptions::new();
    create_options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create_options.mode(0o600);
    }
    let mut created_file = create_options.open(file_path)?;
    created_file.write_all(file_bytes)
}

/// The synthetic attributes of a drive machine's root: a folder
/// with length 0, an empty version and mode 0555.
fn synthetic_drive_root_attributes() -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::Directory,
        file_length_bytes: 0,
        file_version: String::new(),
        entry_identity_key: String::new(),
        unix_mode: 0o555,
        modified_time_unix_ns: 0,
    }
}

/// The stored path of an entry whose attributes answer carries
/// `answer_entry_name`: the requested path with its last name
/// replaced, or the requested path itself when the answer names
/// the root with an empty name.
fn stored_entry_path_names(
    requested_path_names: &[String],
    answer_entry_name: &str,
) -> Vec<String> {
    if answer_entry_name.is_empty() || requested_path_names.is_empty() {
        return requested_path_names.to_vec();
    }
    let mut stored_path_names = requested_path_names[..requested_path_names.len() - 1].to_vec();
    stored_path_names.push(answer_entry_name.to_string());
    stored_path_names
}

/// Build the drive-machine root listing from per-drive attributes.
/// `None` when a drive in `drive_path_name_lists` holds no
/// attributes in the map.
fn build_drive_root_listing(
    drive_path_name_lists: &[Vec<String>],
    attributes_by_drive_name: &HashMap<String, FileServiceAttributes>,
) -> Option<FolderListing> {
    let mut entries: Vec<koshi_ipc::file_service::FileServiceEntry> = Vec::new();
    for drive_path_names in drive_path_name_lists {
        let drive_name = drive_path_names.first()?;
        let drive_attributes = attributes_by_drive_name.get(drive_name)?;
        entries.push(koshi_ipc::file_service::FileServiceEntry {
            entry_name: drive_name.clone(),
            attributes: drive_attributes.clone(),
        });
    }
    Some(FolderListing {
        entries,
        unrepresentable_entry_names: Vec::new(),
    })
}

impl SharedSessionFolder {
    /// End the live connection of `connection_generation`: the
    /// slot returns to `Idle`, every folder goes `CheckedAtUse`,
    /// and the taken connection closes outside every lock. A call
    /// for any other generation changes nothing.
    fn mark_connection_ended(&self, connection_generation: u64, end_reason: &str) {
        let taken_connection = {
            let mut connection_slot = lock(&self.connection_slot);
            let is_connection_live = matches!(
                &*connection_slot,
                ConnectionSlot::Live {
                    connection_generation: standing_generation,
                    ..
                } if *standing_generation == connection_generation
            );
            if !is_connection_live {
                return;
            }
            lock(&self.kept_entries).set_current_connection_generation(0);
            let previous_slot = std::mem::replace(&mut *connection_slot, ConnectionSlot::Idle);
            drop(connection_slot);
            self.connection_slot_changed.notify_all();
            match previous_slot {
                ConnectionSlot::Live { connection, .. } => Some(connection),
                _ => None,
            }
        };
        let Some(taken_connection) = taken_connection else {
            return;
        };
        taken_connection.close();
        tracing::info!("the file service connection ended: {end_reason}");
        self.is_redial_due.store(true, Ordering::SeqCst);
        self.wake_outbox_sender();
    }

    /// Hand `session_folder_signal` to the listener, when one is set.
    fn send_signal(&self, session_folder_signal: SessionFolderSignal) {
        if let Some(signal_listener) = self.signal_listener.get() {
            signal_listener(session_folder_signal);
        }
    }

    /// Record whether desk answered the last dial. A change sends
    /// [`SessionFolderSignal::ReachabilityChanged`].
    fn set_server_unreachable(&self, is_server_unreachable: bool) {
        let was_server_unreachable = self
            .is_server_unreachable
            .swap(is_server_unreachable, Ordering::SeqCst);
        if was_server_unreachable != is_server_unreachable {
            self.send_signal(SessionFolderSignal::ReachabilityChanged);
        }
    }

    fn join_watch_reader(&self) {
        let handle = lock(&self.watch_reader_handle).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Wake the outbox sender so it looks at the outbox now.
    fn wake_outbox_sender(&self) {
        let mut sender_wake_generation = lock(&self.sender_wake);
        *sender_wake_generation = sender_wake_generation.wrapping_add(1);
        self.sender_wake_changed.notify_all();
    }

    /// Move every spooled write into the outbox, asking the person
    /// before it sends.
    fn flush_spool_into_outbox(&self) -> Result<(), SessionFolderError> {
        self.spool
            .drain(|finished_write| {
                self.outbox
                    .merge_finished_write(finished_write, OutboxEntryState::NeedsChoice)
                    .map(|_| ())
                    .map_err(outbox_error_to_session)
            })
            .map_err(|finish_error| match finish_error {
                spool::SpoolFinishError::Snapshot(io_error) => {
                    SessionFolderError::StateFolder(io_error)
                }
                spool::SpoolFinishError::Finish(session_error) => session_error,
            })
    }

    /// Whether an edit that desk does not have started from `file_version` of
    /// the file `path_names`.
    fn is_edit_base(&self, path_names: &[String], file_version: &str) -> bool {
        self.outbox.is_base_version(path_names, file_version)
            || self.spool.is_base_version(path_names, file_version)
    }

    /// How many times the answer of [`is_edit_base`](Self::is_edit_base) can have
    /// become `false` for a file version since the folder opened.
    fn read_edit_base_change_count(&self) -> u64 {
        self.outbox.read_base_change_count() + self.spool.read_base_change_count()
    }

    /// Delete the whole state but the outbox, the cached blocks that its edits
    /// started from, the format file and the lock file.
    fn remove_mounted_state(&self) -> Result<(), SessionFolderError> {
        self.local_store.clear();
        match std::fs::remove_file(&self.ids_file_path) {
            Ok(()) => {}
            Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => {}
            Err(io_error) => return Err(SessionFolderError::StateFolder(io_error)),
        }
        let has_edit_base_block =
            self.range_cache
                .remove_blocks_without_edit(|path_names, file_version| {
                    self.is_edit_base(path_names, file_version)
                });
        if !has_edit_base_block {
            remove_folder_if_present(&self.state_folder_path.join("cache"))
                .map_err(SessionFolderError::StateFolder)?;
        }
        for folder_name in [
            "spool",
            "local-store",
            "nfs-create-verifiers",
            WHOLE_EDITS_FOLDER_NAME,
            PENDING_RENAMES_FOLDER_NAME,
        ] {
            remove_folder_if_present(&self.state_folder_path.join(folder_name))
                .map_err(SessionFolderError::StateFolder)?;
        }
        lock(&self.mount_lifetime).note_unmounted();
        Ok(())
    }

    /// The latched grant refusal, when the slot holds one. A
    /// latched refusal answers every call at once and serves no
    /// kept state.
    fn grant_refusal_error(&self) -> Option<SessionFolderError> {
        self.release_refusal_of_replaced_secret();
        let connection_slot = lock(&self.connection_slot);
        match &*connection_slot {
            ConnectionSlot::GrantRefused { message, .. } => {
                Some(SessionFolderError::GrantRefused {
                    message: message.clone(),
                })
            }
            _ => None,
        }
    }

    /// Return the slot from `GrantRefused` to `Idle` when the saved server
    /// holds another secret than the refused one, or a pending join. The next
    /// call then dials again. The store is read only while a refusal is
    /// latched, and with the slot unlocked. A slot that changed during the read
    /// stays as it is.
    fn release_refusal_of_replaced_secret(&self) {
        let latched_token = match &*lock(&self.connection_slot) {
            ConnectionSlot::GrantRefused { refused_token, .. } => refused_token.clone(),
            _ => return,
        };
        let has_replaced_secret =
            self.saved_server_handle
                .refresh_saved_server()
                .is_ok_and(|saved_server| {
                    saved_server.connection_token != latched_token
                        || saved_server.pending_join.is_some()
                });
        if !has_replaced_secret {
            return;
        }
        let mut connection_slot = lock(&self.connection_slot);
        let is_same_refusal = matches!(
            &*connection_slot,
            ConnectionSlot::GrantRefused { refused_token, .. } if *refused_token == latched_token
        );
        if is_same_refusal {
            *connection_slot = ConnectionSlot::Idle;
            self.connection_slot_changed.notify_all();
        }
    }

    /// The secret to dial with: the one the saved server holds now, once a join
    /// that is pending in it is finished. The secret of the last dial when the
    /// server is not found, and when the pending join was not finished by
    /// `deadline`.
    fn refresh_connection_token(&self, deadline: Instant) -> ConnectionToken {
        let prepared_server = self
            .saved_server_handle
            .refresh_saved_server()
            .ok()
            .and_then(|saved_server| prepare_saved_server(&saved_server, Some(deadline)).ok());
        let mut connection_token = lock(&self.connection_token);
        if let Some(prepared_server) = prepared_server {
            *connection_token = prepared_server.connection_token;
        }
        connection_token.clone()
    }

    /// Whether the call that started at `call_start` spent its
    /// wait window.
    fn is_past_deadline(&self, call_start: Instant) -> bool {
        call_start.elapsed() >= UNREACHABLE_READ_WAIT_DURATION
    }

    /// The still-unspent part of the wait window of a call that
    /// started at `call_start`.
    fn remaining_wait(&self, call_start: Instant) -> Duration {
        UNREACHABLE_READ_WAIT_DURATION
            .checked_sub(call_start.elapsed())
            .unwrap_or(Duration::ZERO)
    }

    /// Map one failed call onto a terminal error, or end its
    /// connection and return `None` to retry the call. Only a
    /// connection that ended while its engine link stands dead
    /// ends the connection; a timed-out or stream-limited call
    /// fails alone and the connection stands.
    fn handle_call_error(
        &self,
        call_error: FileServiceCallError,
        connection_generation: u64,
        connection: &FileServiceConnection,
    ) -> Option<SessionFolderError> {
        match classify_call_failure(call_error, connection.get_engine().is_link_live()) {
            CallFailure::FailCall(session_error) => Some(session_error),
            CallFailure::EndConnection => {
                self.mark_connection_ended(connection_generation, "call ended");
                None
            }
        }
    }

    /// The root kind learned on the first dial, when learned.
    fn root_kind_snapshot(&self) -> Option<RootKind> {
        lock(&self.root_kind).clone()
    }

    /// Whether the learned machine kind names drive roots.
    fn is_drive_root_kind(&self) -> bool {
        matches!(self.root_kind_snapshot(), Some(RootKind::DriveRoots))
    }

    /// Whether `path` names a root of desk: the empty path, or one drive of a
    /// machine with drive roots.
    fn is_root_path(&self, path: &[String]) -> bool {
        path.is_empty() || (path.len() == 1 && self.is_drive_root_kind())
    }

    fn learn_root_kind(
        &self,
        connection: &FileServiceConnection,
        deadline: Instant,
    ) -> Result<(), FileServiceCallError> {
        let roots = connection.list_root_path_name_lists_until(deadline)?;
        let kind = if roots.len() == 1 && roots[0].is_empty() {
            RootKind::OneRoot
        } else {
            RootKind::DriveRoots
        };
        *lock(&self.root_kind) = Some(kind);
        Ok(())
    }

    /// Ensure one live connection for a call that started at
    /// `call_start`.
    fn ensure_live_connection(
        self: &Arc<Self>,
        call_start: Instant,
    ) -> Result<LiveConnection, SessionFolderError> {
        let deadline = call_start + UNREACHABLE_READ_WAIT_DURATION;
        self.release_refusal_of_replaced_secret();
        let mut slot = lock(&self.connection_slot);
        loop {
            if self.is_closed.load(Ordering::SeqCst) {
                return Err(SessionFolderError::Unreachable);
            }
            if let ConnectionSlot::GrantRefused { message, .. } = &*slot {
                return Err(SessionFolderError::GrantRefused {
                    message: message.clone(),
                });
            }
            match &*slot {
                ConnectionSlot::Live {
                    connection,
                    connection_generation,
                } => {
                    return Ok(LiveConnection {
                        connection: Arc::clone(connection),
                        connection_generation: *connection_generation,
                    })
                }
                ConnectionSlot::GrantRefused { .. } => unreachable!(),
                ConnectionSlot::Idle => {
                    if Instant::now() >= deadline {
                        return Err(SessionFolderError::Unreachable);
                    }
                    *slot = ConnectionSlot::Dialing;
                    drop(slot);
                    return self.dial_as_dialer(call_start, deadline);
                }
                ConnectionSlot::Dialing => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(SessionFolderError::Unreachable);
                    }
                    slot = self
                        .connection_slot_changed
                        .wait_timeout(slot, remaining)
                        .unwrap_or_else(|poison| poison.into_inner())
                        .0;
                }
            }
        }
    }

    /// Hand one finished range fetch: when the head version is the
    /// version used, the trailer agrees, and the byte count is the
    /// run's, cache the blocks and return `true`. Otherwise mark
    /// the entry's attributes unknown and return `false`.
    fn cache_fetched_range_if_whole(
        &self,
        path_names: &[String],
        version_used: &str,
        range_answer: &FileRangeAnswer,
        expected_byte_count: u64,
        first_block_index: u64,
        fetched_bytes: &[u8],
    ) -> bool {
        let is_whole = range_answer.head_file_version == version_used
            && range_answer.trailer_file_version == range_answer.head_file_version
            && range_answer.byte_count_read == expected_byte_count;
        if is_whole {
            self.store_fetched_range_blocks(
                path_names,
                &range_answer.head_file_version,
                first_block_index,
                fetched_bytes,
            );
            true
        } else {
            lock(&self.kept_entries).mark_attributes_unknown(path_names);
            false
        }
    }

    /// Slice fetched bytes at block boundaries and store each
    /// block. A failed write logs at warn and stores nothing; the
    /// caller still holds the bytes.
    fn store_fetched_range_blocks(
        &self,
        path_names: &[String],
        file_version: &str,
        first_block_index: u64,
        fetched_bytes: &[u8],
    ) {
        let block_byte_count = RANGE_CACHE_BLOCK_BYTE_COUNT as usize;
        for (block_offset, block_slice) in fetched_bytes.chunks(block_byte_count).enumerate() {
            let block_index = first_block_index + block_offset as u64;
            if let Err(store_error) = self.range_cache.put_block(
                path_names,
                file_version,
                block_index,
                block_slice,
                || self.read_edit_base_change_count(),
                |path_names, file_version| self.is_edit_base(path_names, file_version),
            ) {
                tracing::warn!("a range cache block did not store: {store_error}");
            }
        }
    }

    /// Move the cached blocks of `old_version` to `new_version`, which has the
    /// same bytes with `saved_write` in them. A block that `saved_write` covers
    /// is stored too when the cache does not hold it. A block that does not
    /// store goes to the log at warn level, and its next read asks desk. The
    /// caller holds the path guard of both files.
    ///
    /// Example: the cache holds `bbbb` of `notes.txt` at `v1`, and the save of
    /// `X` at byte 1 gave `v2`. It then holds `bXbb` at `v2`, and nothing at
    /// `v1`.
    fn move_cached_blocks(
        &self,
        old_version: &DeskFileVersion<'_>,
        new_version: &DeskFileVersion<'_>,
        saved_write: Option<&FinishedWrite>,
    ) {
        let is_same_version = old_version.path_names == new_version.path_names
            && old_version.file_version == new_version.file_version;
        if is_same_version {
            return;
        }
        let covered_blocks: BTreeSet<u64> = saved_write
            .map(|saved_write| list_covered_blocks(&saved_write.snapshot))
            .unwrap_or_default();
        let mut moved_blocks = covered_blocks.clone();
        moved_blocks.extend(
            self.range_cache
                .list_block_indexes(old_version.path_names, old_version.file_version),
        );
        for block_index in moved_blocks {
            let cached_bytes = self.range_cache.read_block(
                old_version.path_names,
                old_version.file_version,
                block_index,
                old_version.compute_block_byte_count(block_index),
            );
            self.range_cache.remove_block(
                old_version.path_names,
                old_version.file_version,
                block_index,
            );
            let mut block_bytes = match cached_bytes {
                Some(cached_bytes) => cached_bytes,
                None if covered_blocks.contains(&block_index) => Vec::new(),
                None => continue,
            };
            block_bytes.resize(
                new_version.compute_block_byte_count(block_index) as usize,
                0,
            );
            let overlay_result = saved_write.map_or(Ok(()), |saved_write| {
                saved_write.snapshot.overlay_into(
                    &saved_write.data_file,
                    block_index * RANGE_CACHE_BLOCK_BYTE_COUNT,
                    &mut block_bytes,
                )
            });
            let store_result = overlay_result.and_then(|()| {
                self.range_cache.put_block(
                    new_version.path_names,
                    new_version.file_version,
                    block_index,
                    &block_bytes,
                    || self.read_edit_base_change_count(),
                    |path_names, file_version| self.is_edit_base(path_names, file_version),
                )
            });
            if let Err(store_error) = store_result {
                tracing::warn!("a range cache block did not move: {store_error}");
            }
        }
    }

    /// Remove one in-flight fetch and wake its waiters.
    fn finish_range_fetch_blocks(&self, fetch_keys: &[RangeFetchKey]) {
        {
            let mut in_flight_range_fetches = lock(&self.in_flight_range_fetches);
            for fetch_key in fetch_keys {
                in_flight_range_fetches.remove(fetch_key);
            }
        }
        self.in_flight_range_fetches_changed.notify_all();
    }

    /// Fetch `count` bytes at the first key's block. A lost link
    /// generation or a changed path stamp returns `LinkChanged`. A
    /// different file version or an incomplete range returns
    /// `VersionChanged`.
    fn fetch_missing_run(
        self: &Arc<Self>,
        first: &RangeFetchKey,
        count: u64,
        call_start: Instant,
    ) -> Result<RangeFetchOutcome, SessionFolderError> {
        let LiveConnection {
            connection,
            connection_generation,
        } = self.ensure_live_connection(call_start)?;
        let mut bytes = Vec::with_capacity(count as usize);
        let start_stamp = lock(&self.kept_entries).read_stamp();
        let answer = connection.read_byte_range_until(
            &first.path_names,
            first.block_index * RANGE_CACHE_BLOCK_BYTE_COUNT,
            count,
            &mut bytes,
            Some(call_start + UNREACHABLE_READ_WAIT_DURATION),
        );
        if !lock(&self.kept_entries).can_apply(
            &first.path_names,
            connection_generation,
            start_stamp,
        ) {
            return Ok(RangeFetchOutcome::LinkChanged);
        }
        match answer {
            Ok(range_answer) => {
                if self.cache_fetched_range_if_whole(
                    &first.path_names,
                    &first.file_version,
                    &range_answer,
                    count,
                    first.block_index,
                    &bytes,
                ) {
                    Ok(RangeFetchOutcome::Fetched(bytes))
                } else {
                    Ok(RangeFetchOutcome::VersionChanged)
                }
            }
            Err(call_error) => {
                match self.handle_call_error(call_error, connection_generation, &connection) {
                    Some(session_error) => Err(session_error),
                    None => Ok(RangeFetchOutcome::LinkChanged),
                }
            }
        }
    }

    /// Note that an app reads `read_blocks` of one file version, and start the
    /// calls for the blocks that [`ReadAhead`] names. A block that the cache
    /// holds or that another call fetches gets no call. When more than
    /// [`MAX_WAITING_READ_AHEAD_CALL_COUNT`] calls wait, the oldest ones go,
    /// and their blocks are free for another call.
    fn start_read_ahead(
        self: &Arc<Self>,
        path_names: &[String],
        file_version: &str,
        file_length_bytes: u64,
        read_blocks: std::ops::Range<u64>,
    ) {
        let window = lock(&self.read_ahead).note_read(
            path_names,
            file_version,
            read_blocks,
            file_length_bytes.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT),
        );
        if window.is_empty() {
            return;
        }
        let mut waiting_calls: Vec<ReadAheadCall> = Vec::new();
        let mut read_ahead_calls = lock(&self.read_ahead_calls);
        {
            let mut claims = lock(&self.in_flight_range_fetches);
            for block_index in window {
                let fetch_key = RangeFetchKey {
                    path_names: path_names.to_vec(),
                    file_version: file_version.to_string(),
                    block_index,
                };
                if claims.contains(&fetch_key)
                    || self
                        .range_cache
                        .has_block(path_names, file_version, block_index)
                {
                    continue;
                }
                claims.insert(fetch_key.clone());
                let block_byte_count = RANGE_CACHE_BLOCK_BYTE_COUNT
                    .min(file_length_bytes - block_index * RANGE_CACHE_BLOCK_BYTE_COUNT);
                match waiting_calls.last_mut() {
                    Some(waiting_call)
                        if waiting_call.fetch_keys.len() < MAX_READ_AHEAD_CALL_BLOCK_COUNT
                            && waiting_call.fetch_keys.last().is_some_and(|last_key| {
                                last_key.block_index + 1 == block_index
                            }) =>
                    {
                        waiting_call.fetch_keys.push(fetch_key);
                        waiting_call.byte_count += block_byte_count;
                    }
                    _ => waiting_calls.push(ReadAheadCall {
                        fetch_keys: vec![fetch_key],
                        byte_count: block_byte_count,
                    }),
                }
            }
        }
        read_ahead_calls.waiting_calls.extend(waiting_calls);
        let dropped_call_count = read_ahead_calls
            .waiting_calls
            .len()
            .saturating_sub(MAX_WAITING_READ_AHEAD_CALL_COUNT);
        for dropped_call in read_ahead_calls.waiting_calls.drain(..dropped_call_count) {
            self.finish_range_fetch_blocks(&dropped_call.fetch_keys);
        }
        read_ahead_calls
            .thread_handles
            .retain(|thread_handle| !thread_handle.is_finished());
        while read_ahead_calls.running_thread_count < MAX_READ_AHEAD_CALL_COUNT
            && read_ahead_calls.running_thread_count < read_ahead_calls.waiting_calls.len()
        {
            let shared = Arc::clone(self);
            let spawn_result = std::thread::Builder::new()
                .name("koshi-session-folder-read-ahead".to_string())
                .spawn(move || shared.run_read_ahead_calls());
            match spawn_result {
                Ok(thread_handle) => {
                    read_ahead_calls.running_thread_count += 1;
                    read_ahead_calls.thread_handles.push(thread_handle);
                }
                Err(spawn_error) => {
                    tracing::warn!("a read-ahead thread did not start: {spawn_error}");
                    break;
                }
            }
        }
        if read_ahead_calls.running_thread_count == 0 {
            let unstarted_calls = std::mem::take(&mut read_ahead_calls.waiting_calls);
            drop(read_ahead_calls);
            for unstarted_call in unstarted_calls {
                self.finish_range_fetch_blocks(&unstarted_call.fetch_keys);
            }
        }
    }

    /// Run the waiting read-ahead calls until none is left.
    fn run_read_ahead_calls(self: &Arc<Self>) {
        loop {
            let read_ahead_call = {
                let mut read_ahead_calls = lock(&self.read_ahead_calls);
                match read_ahead_calls.waiting_calls.pop_front() {
                    Some(read_ahead_call) => read_ahead_call,
                    None => {
                        read_ahead_calls.running_thread_count -= 1;
                        return;
                    }
                }
            };
            self.run_read_ahead_call(&read_ahead_call, Instant::now());
        }
    }

    /// Fetch the blocks of `read_ahead_call` into the cache, inside the wait
    /// window that began at `call_start`. The call runs only while a connection
    /// stands and the folder is open. A failed call leaves its blocks for the
    /// read that needs them.
    fn run_read_ahead_call(self: &Arc<Self>, read_ahead_call: &ReadAheadCall, call_start: Instant) {
        let has_live_connection =
            matches!(&*lock(&self.connection_slot), ConnectionSlot::Live { .. });
        if has_live_connection && !self.is_closed.load(Ordering::SeqCst) {
            let fetch_start = Instant::now();
            let _ = self.fetch_missing_run(
                &read_ahead_call.fetch_keys[0],
                read_ahead_call.byte_count,
                call_start,
            );
            lock(&self.read_ahead).note_call_duration(fetch_start.elapsed());
        }
        self.finish_range_fetch_blocks(&read_ahead_call.fetch_keys);
    }

    /// Run the read-ahead call that holds the block `fetch_key` on this thread,
    /// when that call still waits for a thread. Returns whether it did.
    fn run_waiting_read_ahead_call(
        self: &Arc<Self>,
        fetch_key: &RangeFetchKey,
        call_start: Instant,
    ) -> bool {
        let read_ahead_call = {
            let mut read_ahead_calls = lock(&self.read_ahead_calls);
            let call_index = read_ahead_calls
                .waiting_calls
                .iter()
                .position(|waiting_call| waiting_call.fetch_keys.contains(fetch_key));
            call_index.and_then(|call_index| read_ahead_calls.waiting_calls.remove(call_index))
        };
        let Some(read_ahead_call) = read_ahead_call else {
            return false;
        };
        self.run_read_ahead_call(&read_ahead_call, call_start);
        true
    }

    /// Join every read-ahead thread. The caller closed the folder.
    fn join_read_ahead_threads(&self) {
        let thread_handles = std::mem::take(&mut lock(&self.read_ahead_calls).thread_handles);
        for thread_handle in thread_handles {
            let _ = thread_handle.join();
        }
    }

    /// Return the slot from `Dialing` to `Idle` and wake waiters.
    fn set_slot_idle(&self) {
        *lock(&self.connection_slot) = ConnectionSlot::Idle;
        self.connection_slot_changed.notify_all();
    }

    /// End a dial that desk did not answer: the slot returns to `Idle`, and an
    /// open folder counts desk as unreachable. Returns the error of the call.
    fn end_unanswered_dial(&self) -> SessionFolderError {
        self.set_slot_idle();
        if !self.is_closed.load(Ordering::SeqCst) {
            self.set_server_unreachable(true);
        }
        SessionFolderError::Unreachable
    }

    /// Dial one connection for the caller that holds `Dialing`:
    /// dial, save the reached address, learn roots, open the watch,
    /// publish `Live`, with backoff inside the call's wait window.
    fn dial_as_dialer(
        self: &Arc<Self>,
        call_start: Instant,
        deadline: Instant,
    ) -> Result<LiveConnection, SessionFolderError> {
        let mut backoff_seconds: u64 = 1;
        loop {
            let connection_token = self.refresh_connection_token(deadline);
            let dial_addresses = self.saved_server_handle.refresh_dial_addresses();
            let dial_outcome = dial_file_service_connection_until(
                &dial_addresses,
                &self.expected_certificate_fingerprint,
                &connection_token,
                deadline,
            );
            let admitted_connection = match dial_outcome {
                Ok(connection) => {
                    self.saved_server_handle
                        .save_reached_address(&dial_addresses, connection.get_reached_address());
                    let admitted_connection = Arc::new(connection);
                    match self.learn_root_kind(&admitted_connection, deadline) {
                        Ok(()) => Some(admitted_connection),
                        Err(root_kind_error) => {
                            admitted_connection.close();
                            if let RootKindFailure::EndDial(session_error) =
                                classify_root_kind_failure(&root_kind_error)
                            {
                                self.set_slot_idle();
                                return Err(session_error);
                            }
                            None
                        }
                    }
                }
                Err(FileServiceDialError::Refused { message })
                    if !is_retryable_refusal(&message) =>
                {
                    *lock(&self.connection_slot) = ConnectionSlot::GrantRefused {
                        message: message.clone(),
                        refused_token: connection_token,
                    };
                    self.connection_slot_changed.notify_all();
                    tracing::info!("the file service dial was refused");
                    self.set_server_unreachable(false);
                    self.send_signal(SessionFolderSignal::GrantRefused);
                    return Err(SessionFolderError::GrantRefused { message });
                }
                Err(_) => None,
            };
            let Some(admitted_connection) = admitted_connection else {
                if self.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start) {
                    return Err(self.end_unanswered_dial());
                }
                let sleep_duration =
                    Duration::from_secs(backoff_seconds).min(self.remaining_wait(call_start));
                drop(
                    self.connection_slot_changed
                        .wait_timeout_while(lock(&self.connection_slot), sleep_duration, |_| {
                            !self.is_closed.load(Ordering::SeqCst)
                        })
                        .unwrap_or_else(|poison| poison.into_inner()),
                );
                backoff_seconds = (backoff_seconds * 2).min(8);
                if self.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start) {
                    return Err(self.end_unanswered_dial());
                }
                continue;
            };
            // The reader and the published connection share one generation.
            let connection_generation = {
                let mut generation_counter = lock(&self.connection_generation_counter);
                *generation_counter += 1;
                *generation_counter
            };
            self.join_watch_reader();
            let watch = admitted_connection.open_watch_stream();
            let mut connection_slot = lock(&self.connection_slot);
            if self.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start) {
                *connection_slot = ConnectionSlot::Idle;
                drop(connection_slot);
                self.connection_slot_changed.notify_all();
                admitted_connection.close();
                return Err(SessionFolderError::Unreachable);
            }
            lock(&self.kept_entries).set_current_connection_generation(connection_generation);
            match watch {
                Ok(watch_socket) => {
                    let reader_shared: Arc<SharedSessionFolder> = Arc::clone(self);
                    let reader_connection = Arc::clone(&admitted_connection);
                    match std::thread::Builder::new()
                        .name("koshi-session-folder-watch".to_string())
                        .spawn(move || {
                            run_watch_reader(
                                reader_shared,
                                reader_connection,
                                watch_socket,
                                connection_generation,
                            );
                        }) {
                        Ok(reader_handle) => {
                            *lock(&self.watch_reader_handle) = Some(reader_handle);
                        }
                        Err(spawn_error) => {
                            lock(&self.kept_entries).end_watch_stream();
                            tracing::warn!("the watch reader thread did not start: {spawn_error}");
                        }
                    }
                }
                Err(_) => {
                    lock(&self.kept_entries).end_watch_stream();
                }
            }
            *connection_slot = ConnectionSlot::Live {
                connection: Arc::clone(&admitted_connection),
                connection_generation,
            };
            drop(connection_slot);
            self.connection_slot_changed.notify_all();
            tracing::info!("the file service connection dialed");
            self.set_server_unreachable(false);
            return Ok(LiveConnection {
                connection: admitted_connection,
                connection_generation,
            });
        }
    }
}

/// How one failed call lands: the call alone fails, or its
/// connection ends.
enum CallFailure {
    /// The call fails with this error; the connection stands.
    FailCall(SessionFolderError),
    /// The connection ended with its link; the caller retries on
    /// a fresh dial inside its wait window.
    EndConnection,
}

/// Classify one failed call. Only `ConnectionEnded` on a dead
/// engine link ends the connection. A timeout or the stream
/// limit fails that call alone.
fn classify_call_failure(
    call_error: FileServiceCallError,
    is_engine_link_live: bool,
) -> CallFailure {
    match call_error {
        FileServiceCallError::Refused(refusal) => {
            CallFailure::FailCall(SessionFolderError::Refused(refusal))
        }
        FileServiceCallError::MalformedAnswer { error_detail } => {
            CallFailure::FailCall(SessionFolderError::MalformedAnswer { error_detail })
        }
        FileServiceCallError::CallTimedOut | FileServiceCallError::StreamLimitReached => {
            CallFailure::FailCall(SessionFolderError::Unreachable)
        }
        FileServiceCallError::ConnectionEnded => {
            if is_engine_link_live {
                CallFailure::FailCall(SessionFolderError::Unreachable)
            } else {
                CallFailure::EndConnection
            }
        }
    }
}

/// How learning the root kind lands when its call fails.
enum RootKindFailure {
    /// The dial sequence ends at once with this error.
    EndDial(SessionFolderError),
    /// The dial counts as failed; backoff repeats it.
    RetryDial,
}

/// Classify one failed `ListRoots` call. Only a connection that
/// ended counts as a failed dial.
fn classify_root_kind_failure(call_error: &FileServiceCallError) -> RootKindFailure {
    match call_error {
        FileServiceCallError::Refused(refusal) => {
            RootKindFailure::EndDial(SessionFolderError::Refused(refusal.clone()))
        }
        FileServiceCallError::MalformedAnswer { error_detail } => {
            RootKindFailure::EndDial(SessionFolderError::MalformedAnswer {
                error_detail: error_detail.clone(),
            })
        }
        FileServiceCallError::CallTimedOut | FileServiceCallError::StreamLimitReached => {
            RootKindFailure::EndDial(SessionFolderError::Unreachable)
        }
        FileServiceCallError::ConnectionEnded => RootKindFailure::RetryDial,
    }
}

/// Apply `watch_record` to the kept entries, and hand its change to the change
/// events. `connection_slot` stays locked until the kept entries hold it. The
/// folder of the change gets an id when the viewer keeps its listing. A record
/// with a folder path that breaks a name rule changes nothing.
fn take_watch_record(
    shared: &SharedSessionFolder,
    connection_slot: MutexGuard<'_, ConnectionSlot>,
    watch_record: FileServiceWatchRecord,
) {
    let Some(watch_record) = watch_record.into_valid_record() else {
        return;
    };
    let mut kept_entries = lock(&shared.kept_entries);
    let described_change = kept_entries.describe_change(&watch_record);
    let is_folder_kept = described_change.as_ref().is_some_and(|(change, _)| {
        change
            .path_names
            .split_last()
            .is_some_and(|(_, folder_path_names)| kept_entries.is_folder_kept(folder_path_names))
    });
    kept_entries.apply_watch_record(&watch_record);
    drop(kept_entries);
    drop(connection_slot);
    let Some((change, file_version)) = described_change else {
        return;
    };
    if is_folder_kept {
        shared.assign_parent_folder_id(&change.path_names);
    }
    let mut change_events = lock(&shared.change_events);
    let has_unsent_edit = shared
        .outbox
        .entry_meta_for_path(&change.path_names)
        .is_some()
        || shared.spool.describe(&change.path_names).is_some();
    change_events.note_reported_change(change, file_version, has_unsent_edit);
}

/// The watch reader loop of one connection: read watch records, apply each to
/// the kept entries, and hand the change to the change events. The cached
/// blocks of every version stay. The watch socket holds no read timeout. The
/// engine closes it when the link ends, and the reader ends at EOF.
fn run_watch_reader(
    shared: Arc<SharedSessionFolder>,
    connection: Arc<FileServiceConnection>,
    mut watch_socket: StreamSocket,
    connection_generation: u64,
) {
    loop {
        if shared.is_closed.load(Ordering::SeqCst) {
            return;
        }
        let watch_record = match koshi_ipc::file_service::read_file_service_record::<
            FileServiceWatchRecord,
        >(&mut watch_socket)
        {
            Ok(watch_record) => watch_record,
            // The watch socket holds no read timeout: the engine
            // closes it when the link ends, so the reader ends at
            // EOF.
            Err(_) => break,
        };
        let slot = lock(&shared.connection_slot);
        if !matches!(
            &*slot,
            ConnectionSlot::Live { connection_generation: current, .. }
                if *current == connection_generation
        ) {
            return;
        }
        take_watch_record(&shared, slot, watch_record);
    }
    let slot = lock(&shared.connection_slot);
    if !matches!(
        &*slot,
        ConnectionSlot::Live { connection_generation: current, .. }
            if *current == connection_generation
    ) {
        return;
    }
    if connection.get_engine().is_link_live() {
        lock(&shared.kept_entries).end_watch_stream();
    } else {
        drop(slot);
        shared.mark_connection_ended(connection_generation, "link dropped");
    }
}

/// One session folder: the viewer-side state of one saved server.
pub struct SessionFolder {
    state_lease: std::sync::RwLock<Option<std::fs::File>>,
    shared: Arc<SharedSessionFolder>,
}

impl SessionFolder {
    /// Open the state folder of `saved_server` under
    /// `state_directory`, creating it mode 0700 with its `format`
    /// file, `ids` file and `cache` folder. Opens no connection.
    ///
    /// # Errors
    /// [`SessionFolderError::NoCertificateFingerprint`] when the
    /// saved server holds no fingerprint,
    /// [`SessionFolderError::UnknownStateFormat`] when the `format`
    /// file holds other than `1\n`, and
    /// [`SessionFolderError::StateFolder`] for every other state
    /// failure.
    pub fn open(
        state_directory: &Path,
        saved_server: &SavedServer,
    ) -> Result<SessionFolder, SessionFolderError> {
        Self::open_with_mode(
            state_directory,
            saved_server,
            false,
            DEFAULT_SESSION_FOLDER_IDLE_MINUTES,
        )
    }

    /// Open with the idle minutes that come before an idle unmount.
    pub fn open_with_idle_minutes(
        state_directory: &Path,
        saved_server: &SavedServer,
        session_folder_idle_minutes: u32,
    ) -> Result<SessionFolder, SessionFolderError> {
        Self::open_with_mode(
            state_directory,
            saved_server,
            false,
            session_folder_idle_minutes,
        )
    }

    /// Open the folder after a router restart: the spool and every
    /// outbox entry keep their state and bytes from the running router.
    pub fn open_resumed(
        state_directory: &Path,
        saved_server: &SavedServer,
    ) -> Result<SessionFolder, SessionFolderError> {
        Self::open_with_mode(
            state_directory,
            saved_server,
            true,
            DEFAULT_SESSION_FOLDER_IDLE_MINUTES,
        )
    }

    /// Open the folder after a router restart with an idle deadline.
    pub fn open_resumed_with_idle_minutes(
        state_directory: &Path,
        saved_server: &SavedServer,
        session_folder_idle_minutes: u32,
    ) -> Result<SessionFolder, SessionFolderError> {
        Self::open_with_mode(
            state_directory,
            saved_server,
            true,
            session_folder_idle_minutes,
        )
    }

    fn open_with_mode(
        state_directory: &Path,
        saved_server: &SavedServer,
        is_resumed: bool,
        session_folder_idle_minutes: u32,
    ) -> Result<SessionFolder, SessionFolderError> {
        let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref() else {
            return Err(SessionFolderError::NoCertificateFingerprint);
        };
        let state_folder_path =
            resolve_session_folder_state_path(state_directory, certificate_fingerprint);
        koshi_paths::ensure_private_directory(&resolve_session_folder_states_path(state_directory))
            .map_err(SessionFolderError::StateFolder)?;
        let lease = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(state_folder_path.with_extension("lock"))
            .map_err(SessionFolderError::StateFolder)?;
        lease
            .try_lock()
            .map_err(|lock_error| SessionFolderError::StateFolder(lock_error.into()))?;
        let format_file_path = state_folder_path.join("format");
        match std::fs::read(&format_file_path) {
            Ok(format_file_bytes) => {
                let found_text = String::from_utf8_lossy(&format_file_bytes).into_owned();
                if found_text != STATE_FOLDER_FORMAT_TEXT {
                    return Err(SessionFolderError::UnknownStateFormat { found_text });
                }
            }
            Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
                koshi_paths::ensure_private_directory(&state_folder_path)
                    .map_err(SessionFolderError::StateFolder)?;
                let new_format = format_file_path.with_extension("new");
                write_private_file(&new_format, STATE_FOLDER_FORMAT_TEXT.as_bytes())
                    .and_then(|()| std::fs::rename(new_format, &format_file_path))
                    .map_err(SessionFolderError::StateFolder)?;
            }
            Err(read_error) => return Err(SessionFolderError::StateFolder(read_error)),
        }
        koshi_paths::ensure_private_directory(&state_folder_path)
            .map_err(SessionFolderError::StateFolder)?;
        remove_folder_if_present(&state_folder_path.join(WHOLE_EDITS_FOLDER_NAME))
            .map_err(SessionFolderError::StateFolder)?;
        let ids_file_path = state_folder_path.join("ids");
        let id_table = IdTable::open(&ids_file_path).map_err(SessionFolderError::StateFolder)?;
        let ids_append_file =
            id_table::open_append_file(&ids_file_path).map_err(SessionFolderError::StateFolder)?;
        let range_cache =
            RangeCache::open(&state_folder_path.join("cache"), MAX_RANGE_CACHE_BYTE_COUNT)
                .map_err(SessionFolderError::StateFolder)?;
        let (spool, unreadable_spool_files) = Spool::open(&state_folder_path.join("spool"))
            .map_err(SessionFolderError::StateFolder)?;
        let outbox = Outbox::open(&state_folder_path.join("outbox"))
            .map_err(SessionFolderError::StateFolder)?;
        outbox
            .adopt_unreadable_spool_files(unreadable_spool_files)
            .map_err(outbox_error_to_session)?;
        let local_store = LocalStore::open(&state_folder_path.join("local-store"))
            .map_err(SessionFolderError::StateFolder)?;
        let pending_renames_folder_path = state_folder_path.join(PENDING_RENAMES_FOLDER_NAME);
        koshi_paths::ensure_private_directory(&pending_renames_folder_path)
            .map_err(SessionFolderError::StateFolder)?;
        let pending_renames = read_pending_renames(&pending_renames_folder_path)
            .map_err(SessionFolderError::StateFolder)?;
        let id_table = Arc::new(Mutex::new(id_table));
        let change_queue = Arc::new(ChangeQueue::from_id_table(Arc::clone(&id_table)));
        let shared = Arc::new(SharedSessionFolder {
            saved_server_handle: SavedServerHandle::from_store_directory(
                state_directory.to_path_buf(),
                saved_server.server_addresses.clone(),
                saved_server.certificate_fingerprint.clone(),
            ),
            expected_certificate_fingerprint: certificate_fingerprint.to_string(),
            connection_token: Mutex::new(saved_server.connection_token.clone()),
            connection_slot: Mutex::new(ConnectionSlot::Idle),
            connection_slot_changed: Condvar::new(),
            connection_generation_counter: Mutex::new(0),
            kept_entries: Mutex::new(KeptEntries::new()),
            id_table: Arc::clone(&id_table),
            id_append_lock: Mutex::new(Some(ids_append_file)),
            ids_file_path,
            id_state_error: Mutex::new(None),
            range_cache,
            in_flight_range_fetches: Mutex::new(HashSet::new()),
            in_flight_range_fetches_changed: Condvar::new(),
            read_ahead: Mutex::new(ReadAhead::default()),
            read_ahead_calls: Mutex::new(ReadAheadCalls::default()),
            root_kind: Mutex::new(None),
            watch_reader_handle: Mutex::new(None),
            is_closed: AtomicBool::new(false),
            state_folder_path: state_folder_path.clone(),
            running_changes: RunningChanges::from_pending_renames(pending_renames),
            moved_programs: Mutex::default(),
            spool,
            outbox,
            local_store,
            is_sender_closed: AtomicBool::new(false),
            sender_wake: Mutex::new(0),
            sender_wake_changed: Condvar::new(),
            sender_thread_handle: Mutex::new(None),
            mount_lifetime: Mutex::new(SessionFolderMountLifetime::new(
                session_folder_idle_minutes,
            )),
            change_events: Mutex::new(ChangeEvents::from_change_queue(
                Arc::clone(&change_queue),
                id_table,
            )),
            change_queue,
            is_server_unreachable: AtomicBool::new(false),
            is_redial_due: AtomicBool::new(false),
            signal_listener: OnceLock::new(),
        });
        let folder = SessionFolder {
            state_lease: std::sync::RwLock::new(Some(lease)),
            shared,
        };
        if !is_resumed {
            while let Some((change_ticket, pending_rename)) = folder.shared.take_unsettled_rename(0)
            {
                folder.shared.settle_rename(change_ticket, pending_rename)?;
            }
            folder.shared.flush_spool_into_outbox()?;
            folder
                .shared
                .outbox
                .mark_waiting_as_needing_choice()
                .map_err(outbox_error_to_session)?;
        }
        let sender_shared = Arc::clone(&folder.shared);
        let sender_handle = std::thread::Builder::new()
            .name("koshi-session-folder-outbox".to_string())
            .spawn(move || run_outbox_sender(sender_shared))
            .map_err(SessionFolderError::StateFolder)?;
        *lock(&folder.shared.sender_thread_handle) = Some(sender_handle);
        Ok(folder)
    }

    /// Hand each later signal of this folder to `signal_listener`. A second
    /// call changes nothing. The listener runs on the thread that made the
    /// change, and it must not call back into this folder.
    pub fn set_signal_listener(&self, signal_listener: SessionFolderSignalListener) {
        let outbox_signal_listener = Arc::clone(&signal_listener);
        self.shared
            .outbox
            .set_change_listener(Box::new(move |outbox_change| {
                outbox_signal_listener(SessionFolderSignal::OutboxChanged { outbox_change });
            }));
        let _ = self.shared.signal_listener.set(signal_listener);
    }

    /// Wait for the next change on the session machine that apps hear, and take
    /// it. `None` once the folder closes.
    pub fn wait_for_next_change(&self) -> Option<SessionMachineChange> {
        self.shared.change_queue.wait_for_next_change()
    }

    /// The state folder of this mounted folder.
    pub fn state_folder_path(&self) -> &Path {
        &self.shared.state_folder_path
    }

    /// Store the verifier of an NFS EXCLUSIVE create for `entry_id`.
    pub fn store_exclusive_create_verifier(
        &self,
        entry_id: u64,
        verifier: u64,
    ) -> std::io::Result<()> {
        let verifier_path = self.shared.exclusive_create_verifier_path(entry_id);
        if let Some(verifier_directory) = verifier_path.parent() {
            std::fs::create_dir_all(verifier_directory)?;
        }
        std::fs::write(verifier_path, verifier.to_be_bytes())
    }

    /// Whether `verifier` is the stored EXCLUSIVE create verifier of `entry_id`.
    pub fn is_exclusive_create_verifier(&self, entry_id: u64, verifier: u64) -> bool {
        match std::fs::read(self.shared.exclusive_create_verifier_path(entry_id)) {
            Ok(bytes) => bytes.len() == 8 && bytes == verifier.to_be_bytes(),
            Err(_) => false,
        }
    }

    /// Return the known id of the entry `path_names` names, without a desk call.
    pub fn known_entry_id_for_path(&self, path_names: &[String]) -> Option<u64> {
        lock(&self.shared.id_table).find_entry_id_by_path(path_names)
    }

    /// Return the parent id of `entry_id`, when the table holds one.
    pub fn parent_entry_id(&self, entry_id: u64) -> Option<u64> {
        lock(&self.shared.id_table).parent_entry_id(entry_id)
    }

    /// Whether desk watches the folder `folder_entry_id` now, so its names
    /// answer with no desk call. `false` for an unknown id.
    pub fn is_folder_watched(&self, folder_entry_id: u64) -> bool {
        let folder_path_names = lock(&self.shared.id_table).get_path_names(folder_entry_id);
        folder_path_names.is_some_and(|folder_path_names| {
            lock(&self.shared.kept_entries).is_folder_watched(&folder_path_names)
        })
    }

    /// Return the ids of the listed entries in `folder_entry_id`,
    /// assigning an id to each entry without one.
    pub fn assign_listed_entry_ids(
        &self,
        folder_entry_id: u64,
        entry_names: &[String],
    ) -> Result<Vec<u64>, SessionFolderError> {
        self.shared.assign_entry_ids(folder_entry_id, entry_names)
    }

    /// Look up `entry_name` in the folder `parent_entry_id` names.
    /// Assigns an id to a found entry and touches the id chain.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown parent,
    /// [`SessionFolderError::Refused`] with `NotFound` when no
    /// entry stands under that stored name, and the connection
    /// errors of the class rules in the module documentation.
    pub fn lookup_entry(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
    ) -> Result<FoundEntry, SessionFolderError> {
        let _lease = self.begin_call()?;
        let call_start = Instant::now();
        self.read_at_present_path(parent_entry_id, call_start, |parent_path_names| {
            let mut path = parent_path_names.to_vec();
            path.push(entry_name.to_string());
            koshi_ipc::file_service::validate_path_names(&path, false)
                .map_err(SessionFolderError::Refused)?;
            let (stored_name, attributes) = self.read_between_changes(
                |change| change.is_moving_name(&path),
                call_start,
                || self.read_path_attributes(&path, call_start),
            )?;
            let entry_id = self.shared.assign_entry_id(parent_entry_id, &stored_name)?;
            let stored_path = stored_entry_path_names(&path, &stored_name);
            Ok(FoundEntry {
                entry_id,
                attributes: self.present_attributes(&stored_path, attributes),
            })
        })
    }

    /// Give `read_entry` the path of the entry `entry_id`. Run it again when a
    /// rename gave the entry another path meanwhile, and when it finds nothing
    /// while a rename of the entry runs, after that rename.
    ///
    /// Example: `docs/a.txt` is read while `docs` becomes `papers`. Desk has no
    /// `docs/a.txt` any more, and the second read asks for `papers/a.txt`.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, the errors of
    /// `read_entry`, and the errors of [`SharedSessionFolder::wait_for_changes`].
    fn read_at_present_path<Answer>(
        &self,
        entry_id: u64,
        call_start: Instant,
        mut read_entry: impl FnMut(&[String]) -> Result<Answer, SessionFolderError>,
    ) -> Result<Answer, SessionFolderError> {
        loop {
            let path_names = self.shared.resolve_entry_path_names(entry_id)?;
            let read_result = read_entry(&path_names);
            let is_missing = matches!(
                read_result,
                Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
            );
            let has_waited = is_missing
                && self
                    .shared
                    .wait_for_changes(|change| change.is_moving_entry(&path_names), call_start)?;
            let present_path_names = lock(&self.shared.id_table).get_path_names(entry_id);
            let has_moved = present_path_names.is_some_and(|present| present != path_names);
            if !has_waited && !has_moved {
                return read_result;
            }
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
        }
    }

    /// Run `read_names` while no change that matches `is_blocking` runs. A
    /// change that starts beside it makes it run again, once at most. The
    /// answer comes after each such change ended.
    fn read_between_changes<Answer>(
        &self,
        is_blocking: impl Fn(&FolderChange) -> bool,
        call_start: Instant,
        mut read_names: impl FnMut() -> Result<Answer, SessionFolderError>,
    ) -> Result<Answer, SessionFolderError> {
        self.shared.wait_for_changes(&is_blocking, call_start)?;
        let first_result = read_names();
        if !self.shared.running_changes.has_change(&is_blocking) {
            return first_result;
        }
        self.shared.wait_for_changes(&is_blocking, call_start)?;
        let second_result = read_names();
        self.shared.wait_for_changes(&is_blocking, call_start)?;
        second_result
    }

    /// Read the attributes of the entry `entry_id` names.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn read_entry_attributes(
        &self,
        entry_id: u64,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let _lease = self.begin_call()?;
        let call_start = Instant::now();
        self.read_at_present_path(entry_id, call_start, |path_names| {
            let (_, attributes) = self.read_path_attributes(path_names, call_start)?;
            Ok(self.present_attributes(path_names, attributes))
        })
    }

    /// Answer the attributes check an app open makes for the entry
    /// `entry_id` names. In a folder with no watch it asks desk at
    /// each open, as `read_entry_attributes` does.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn open_file(&self, entry_id: u64) -> Result<FileServiceAttributes, SessionFolderError> {
        self.read_entry_attributes(entry_id)
    }

    /// List the folder `folder_entry_id` names.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn list_folder(&self, folder_entry_id: u64) -> Result<FolderListing, SessionFolderError> {
        let _lease = self.begin_call()?;
        if let Some(grant_refusal) = self.shared.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let call_start = Instant::now();
        self.read_at_present_path(folder_entry_id, call_start, |folder_path_names| {
            self.read_between_changes(
                |change| change.is_moving_name_in(folder_path_names),
                call_start,
                || self.list_folder_at(folder_entry_id, folder_path_names, call_start),
            )
        })
    }

    /// List the folder `folder_entry_id`, which stands at `folder_path_names`.
    fn list_folder_at(
        &self,
        folder_entry_id: u64,
        folder_path_names: &[String],
        call_start: Instant,
    ) -> Result<FolderListing, SessionFolderError> {
        loop {
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            if folder_entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind() {
                return self.drive_root_listing(call_start);
            }
            let plan = lock(&self.shared.kept_entries).plan_list_folder(folder_path_names);
            if let KeptListPlan::Answered(known_listing) = plan {
                return Ok(self.present_listing(
                    folder_path_names,
                    FolderListing {
                        entries: known_listing.entries,
                        unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                    },
                ));
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            if folder_entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind() {
                return self.drive_root_listing(call_start);
            }
            let started = lock(&self.shared.kept_entries).read_stamp();
            let answer = connection.list_folder_until(
                folder_path_names,
                self.shared.is_drive_root_kind(),
                None,
                call_start + UNREACHABLE_READ_WAIT_DURATION,
            );
            match answer {
                Ok(mut listed_folders) => {
                    if listed_folders.is_empty() {
                        return Err(SessionFolderError::MalformedAnswer {
                            error_detail: "the listing answer holds no folder".to_string(),
                        });
                    }
                    let settled_plan = {
                        let mut kept = lock(&self.shared.kept_entries);
                        kept.store_listing_answer(&listed_folders, connection_generation, started);
                        kept.plan_list_folder(folder_path_names)
                    };
                    let folder_listing = match settled_plan {
                        KeptListPlan::Answered(known_listing) => FolderListing {
                            entries: known_listing.entries,
                            unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                        },
                        KeptListPlan::AskDesk => {
                            let requested_folder = listed_folders.swap_remove(0);
                            FolderListing {
                                entries: requested_folder.entries,
                                unrepresentable_entry_names: requested_folder
                                    .unrepresentable_entry_names,
                            }
                        }
                    };
                    return Ok(self.present_listing(folder_path_names, folder_listing));
                }
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    let mut kept = lock(&self.shared.kept_entries);
                    if kept.can_apply(folder_path_names, connection_generation, started) {
                        kept.remove_entry(folder_path_names);
                    }
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Append the wanted bytes of the file `entry_id` names to
    /// `output_bytes`, starting at `start_offset_byte_count`.
    /// Bytes past the file length are not returned. An error leaves the buffer unchanged.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id,
    /// [`SessionFolderError::Refused`] with `NotRegularFile` for a
    /// non-file entry, [`SessionFolderError::Refused`] with `Changed`
    /// when a range not covered by local edits needs base bytes that
    /// desk no longer serves and the cache does not hold, and the refused
    /// and connection errors of the module rules.
    pub fn read_file_range(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        byte_count: u64,
        output_bytes: &mut Vec<u8>,
    ) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let original_length = output_bytes.len();
        let call_start = Instant::now();
        let outcome = self.read_at_present_path(entry_id, call_start, |path_names| {
            output_bytes.truncate(original_length);
            self.read_path_range_at(
                path_names,
                start_offset_byte_count,
                byte_count,
                output_bytes,
                call_start,
            )
        });
        if outcome.is_err() {
            output_bytes.truncate(original_length);
        }
        outcome
    }

    /// Read the contained target names of the link `entry_id`
    /// names. `None` names no place inside the session folder
    /// space.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn read_link(&self, entry_id: u64) -> Result<Option<Vec<String>>, SessionFolderError> {
        let _lease = self.begin_call()?;
        if let Some(grant_refusal) = self.shared.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let call_start = Instant::now();
        self.read_at_present_path(entry_id, call_start, |path_names| {
            self.read_link_at(entry_id, path_names, call_start)
        })
    }

    /// [`read_link`](Self::read_link) of the link `entry_id`, which stands at
    /// `path_names`.
    fn read_link_at(
        &self,
        entry_id: u64,
        path_names: &[String],
        call_start: Instant,
    ) -> Result<Option<Vec<String>>, SessionFolderError> {
        if self.shared.local_store.lookup(path_names).is_some()
            || path_names
                .last()
                .is_some_and(|last_name| is_viewer_own_name(last_name))
        {
            return Err(SessionFolderError::Refused(FileServiceRefusal::NotLink));
        }
        if entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind() {
            return Err(SessionFolderError::Refused(FileServiceRefusal::NotLink));
        }
        loop {
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            match connection.read_link_target_names_until(
                path_names,
                call_start + UNREACHABLE_READ_WAIT_DURATION,
            ) {
                Ok(Some(link_target_names)) => {
                    let link_parent_names = &path_names[..path_names.len().saturating_sub(1)];
                    return match contained_viewer_link_target_names(
                        link_parent_names,
                        &link_target_names,
                    ) {
                        Some(contained_names) => Ok(Some(contained_names)),
                        None => Err(SessionFolderError::Refused(
                            FileServiceRefusal::LinkTargetNotContained,
                        )),
                    };
                }
                Ok(None) => return Ok(None),
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Stop admission, interrupt calls, and drain readers before releasing the state folder.
    pub fn close(&self) {
        if self.shared.is_closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel_open_handles();
        let mut lease = self
            .state_lease
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        self.finish_stopping_handles();
        lease.take();
    }

    /// Stop admission and interrupt blocked calls before the lease write guard is taken.
    fn cancel_open_handles(&self) {
        let mut slot = lock(&self.shared.connection_slot);
        let connection = match std::mem::replace(&mut *slot, ConnectionSlot::Idle) {
            ConnectionSlot::Live { connection, .. } => Some(connection),
            _ => None,
        };
        drop(slot);
        self.shared.connection_slot_changed.notify_all();
        drop(lock(&self.shared.in_flight_range_fetches));
        self.shared.in_flight_range_fetches_changed.notify_all();
        if let Some(connection) = connection {
            connection.close();
        }
        self.shared.is_sender_closed.store(true, Ordering::SeqCst);
        self.shared.wake_outbox_sender();
        self.shared.outbox.wake_claim_waiters();
        self.shared.running_changes.close();
        self.shared.change_queue.close();
    }

    /// Join background threads and compact the id file. The caller holds the state lease write guard.
    fn finish_stopping_handles(&self) {
        self.shared.join_watch_reader();
        self.shared.join_read_ahead_threads();
        if let Some(sender_handle) = lock(&self.shared.sender_thread_handle).take() {
            let _ = sender_handle.join();
        }
        lock(&self.shared.id_append_lock).take();
        if lock(&self.shared.id_state_error).is_some() {
            tracing::warn!("the session folder ids remain untouched after a failed restore");
            return;
        }
        let (snapshot, _) = lock(&self.shared.id_table).render_rewrite_text();
        if let Err(write_error) =
            id_table::write_rewritten_ids_file(&self.shared.ids_file_path, &snapshot)
        {
            tracing::warn!("the session folder ids did not compact: {write_error}");
        }
    }
    /// Append app bytes to the spool of the file `entry_id` names.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id,
    /// [`SessionFolderError::NoSpaceOnViewerDisk`] when the spool
    /// cannot grow, and the refused and connection errors of the
    /// module rules.
    pub fn write_file_range(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), SessionFolderError> {
        self.write_file_range_then(entry_id, start_offset_byte_count, bytes, |_| Ok(()))
    }

    /// [`write_file_range`](Self::write_file_range), then
    /// [`confirm_file_sync`](Self::confirm_file_sync), under one path guard. A
    /// call that has to wait for a change of the file waits before it writes.
    ///
    /// # Errors
    /// The errors of both.
    pub fn write_and_sync_file_range(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), SessionFolderError> {
        let mut earlier_refusal_reason = None;
        self.write_file_range_then(entry_id, start_offset_byte_count, bytes, |path_names| {
            earlier_refusal_reason = self.shared.outbox.find_refusal_reason(path_names);
            self.move_spooled_edit_to_outbox(path_names).map(|_| ())
        })?;
        self.shared.wake_outbox_sender();
        report_earlier_refusal(earlier_refusal_reason)
    }

    /// Append `bytes` to the spool of the file `entry_id`, then run
    /// `finish_write` with its path under the same path guard. A file of the
    /// viewer's own gets the bytes alone.
    fn write_file_range_then(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        bytes: &[u8],
        finish_write: impl FnOnce(&[String]) -> Result<(), SessionFolderError>,
    ) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        self.edit_file(
            entry_id,
            |path_names| {
                self.shared
                    .local_store
                    .write(path_names, start_offset_byte_count, bytes)
            },
            |path_names, base_version, base_length, base_unix_mode| {
                self.shared
                    .spool
                    .write(
                        path_names,
                        base_version,
                        base_length,
                        base_unix_mode,
                        start_offset_byte_count,
                        bytes,
                    )
                    .map_err(write_log_error_to_session)?;
                finish_write(path_names)
            },
        )
    }

    /// Set the spooled length of the file `entry_id` names.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id,
    /// [`SessionFolderError::NoSpaceOnViewerDisk`] when the spool
    /// cannot grow, and the refused and connection errors of the
    /// module rules.
    pub fn truncate_file(
        &self,
        entry_id: u64,
        new_length_bytes: u64,
    ) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        self.edit_file(
            entry_id,
            |path_names| {
                self.shared
                    .local_store
                    .truncate(path_names, new_length_bytes)
            },
            |path_names, base_version, base_length, base_unix_mode| {
                self.shared
                    .spool
                    .truncate(
                        path_names,
                        base_version,
                        base_length,
                        base_unix_mode,
                        new_length_bytes,
                    )
                    .map_err(write_log_error_to_session)
            },
        )
    }

    /// Finish the app's write to `entry_id`: move the spooled bytes
    /// into the outbox and start the send.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id and
    /// [`SessionFolderError::StateFolder`] when the outbox or spool
    /// cannot hold the write.
    pub fn sync_file(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        self.finish_file_write(entry_id).map(|_| ())
    }

    /// [`sync_file`](Self::sync_file), for an app that asks whether its bytes
    /// are safe. The call does not wait for desk.
    ///
    /// # Errors
    /// [`SessionFolderError::SaveRefused`] when desk had refused the last save
    /// of the file before this call. The bytes of this call are in the outbox
    /// then too, and a new send starts. The errors of
    /// [`sync_file`](Self::sync_file) otherwise.
    pub fn confirm_file_sync(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        report_earlier_refusal(self.finish_file_write(entry_id)?)
    }

    /// Check that desk did not refuse the last save of the file `entry_id`. The
    /// call changes nothing.
    ///
    /// # Errors
    /// [`SessionFolderError::SaveRefused`] when it did, and
    /// [`SessionFolderError::StaleEntryId`] for an unknown id.
    pub fn check_last_save(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _path_guard) = self.lock_present_path(entry_id, Instant::now())?;
        report_earlier_refusal(self.shared.outbox.find_refusal_reason(&path_names))
    }

    /// Run [`sync_file`](Self::sync_file), and give the reason with which desk
    /// had refused the last save of the file before this call.
    fn finish_file_write(
        &self,
        entry_id: u64,
    ) -> Result<Option<SaveRefusalReason>, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, path_guard) = self.lock_present_path(entry_id, Instant::now())?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            return Ok(None);
        }
        let earlier_refusal_reason = self.shared.outbox.find_refusal_reason(&path_names);
        let has_finished_write = self.move_spooled_edit_to_outbox(&path_names)?;
        drop(path_guard);
        if has_finished_write {
            self.shared.wake_outbox_sender();
        }
        Ok(earlier_refusal_reason)
    }

    /// Move the spooled bytes of the file `path_names` into the outbox. The
    /// caller holds the path guard. Returns whether the spool held the file.
    fn move_spooled_edit_to_outbox(
        &self,
        path_names: &[String],
    ) -> Result<bool, SessionFolderError> {
        self.shared
            .spool
            .finish_path(path_names, |finished_write| {
                if finished_write.snapshot.ranges.is_empty()
                    && finished_write.file_length_bytes == finished_write.base_file_length_bytes
                {
                    return Ok(());
                }
                self.shared
                    .outbox
                    .merge_finished_write(finished_write, OutboxEntryState::WaitingToSend)
                    .map(|_| ())
                    .map_err(outbox_error_to_session)
            })
            .map_err(|finish_error| match finish_error {
                spool::SpoolFinishError::Snapshot(io_error) => {
                    SessionFolderError::StateFolder(io_error)
                }
                spool::SpoolFinishError::Finish(session_error) => session_error,
            })
    }

    /// Set the permission bits of the file or folder `entry_id` names, and give
    /// the attributes that the folder shows for it then. An edit
    /// that desk does not have stays unsent, and the cached blocks of the file
    /// that it started from stay readable. While a send of
    /// the entry runs, the call waits for `send_wait_limit` at most. `None`
    /// waits with no limit.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntrySending`] when `send_wait_limit`
    ///   passes.
    /// - The errors of [`Self::create_file`].
    pub fn set_unix_mode(
        &self,
        entry_id: u64,
        unix_mode: u32,
        send_wait_limit: Option<Duration>,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        self.run_after_sends(send_wait_limit, |change_turn| {
            self.set_unclaimed_entry_mode(entry_id, unix_mode, change_turn)
        })
    }

    /// [`set_unix_mode`](Self::set_unix_mode), with no wait: gives
    /// [`SessionFolderError::OutboxEntrySending`] while a send of the entry runs.
    fn set_unclaimed_entry_mode(
        &self,
        entry_id: u64,
        unix_mode: u32,
        change_turn: ChangeTurn,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _change_ticket) =
            self.start_entry_change(entry_id, change_turn, |path_names| FolderChange::SetMode {
                path_names,
            })?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            self.shared
                .local_store
                .set_unix_mode(&path_names, unix_mode)
                .map_err(local_store_error_to_session)?;
            return self
                .shared
                .local_store
                .lookup(&path_names)
                .ok_or(SessionFolderError::LocalFileNotFound);
        }
        let call_start = Instant::now();
        loop {
            if let Some(grant_refusal) = self.shared.grant_refusal_error() {
                return Err(grant_refusal);
            }
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
            let outbox_reservation = self
                .shared
                .outbox
                .reserve_entry(&path_names)
                .map_err(outbox_error_to_session)?;
            let answer = match connection.set_unix_mode(&path_names, unix_mode) {
                Ok(answer) => answer,
                Err(FileServiceCallError::Refused(refusal)) => {
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    drop(outbox_reservation);
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                    continue;
                }
            };
            let path_guard = self.shared.spool.path_guard(&path_names);
            if let Some(replaced_version) = &answer.replaced_version {
                self.shared.move_edits_to_version(
                    &path_names,
                    replaced_version,
                    &answer.attributes,
                )?;
            }
            let mut kept = lock(&self.shared.kept_entries);
            let can_apply = kept.can_apply(&path_names, connection_generation, started);
            kept.mark_attributes_unknown(&path_names);
            if can_apply {
                kept.store_entry_attributes(&path_names, answer.attributes.clone());
            }
            drop(kept);
            drop(path_guard);
            return Ok(self.present_attributes(&path_names, answer.attributes));
        }
    }

    /// Create an empty regular file in row `parent_entry_id`.
    /// Viewer-own names such as `.DS_Store` are created in the
    /// local store.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown parent,
    /// [`SessionFolderError::Refused`] for a name or a refusal desk
    /// answers, and the connection errors of the module rules.
    pub fn create_file(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
        unix_mode: u32,
    ) -> Result<FoundEntry, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _change_ticket) = self.start_create(parent_entry_id, entry_name)?;
        if is_viewer_own_name(entry_name) {
            if self.shared.local_store.lookup(&path_names).is_some() {
                return Err(SessionFolderError::Refused(FileServiceRefusal::Exists));
            }
            let attributes = self
                .shared
                .local_store
                .create(&path_names, unix_mode)
                .map_err(local_store_error_to_session)?;
            let entry_id = self.shared.assign_entry_id(parent_entry_id, entry_name)?;
            return Ok(FoundEntry {
                entry_id,
                attributes: self.present_attributes(&path_names, attributes),
            });
        }
        let created_mode = unix_mode | self.find_moved_execute_bits(&path_names, unix_mode);
        let attributes = self.create_server_file(&path_names, created_mode)?;
        let entry_id = self.shared.assign_entry_id(parent_entry_id, entry_name)?;
        Ok(FoundEntry {
            entry_id,
            attributes: self.present_attributes(&path_names, attributes),
        })
    }

    /// The execute bits a new file `path_names` with `unix_mode` takes from the
    /// file that a rename moved away from that name in the last
    /// [`MOVED_PROGRAM_DURATION`]: each one whose read bit `unix_mode` holds.
    /// 0 without such a file.
    fn find_moved_execute_bits(&self, path_names: &[String], unix_mode: u32) -> u32 {
        lock(&self.shared.moved_programs)
            .iter()
            .find(|moved_program| {
                moved_program.path_names == path_names
                    && moved_program.moved_at.elapsed() < MOVED_PROGRAM_DURATION
            })
            .map_or(0, |moved_program| {
                select_readable_execute_bits(moved_program.unix_mode, unix_mode)
            })
    }

    /// Start the create of the name `entry_name` in the folder
    /// `parent_entry_id`, after each earlier change of the name. Gives the
    /// path, which stays the same until the ticket drops.
    ///
    /// # Errors
    /// [`SessionFolderError::Refused`] for a name that no entry can have, and
    /// the errors of [`Self::start_entry_change`].
    fn start_create(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
    ) -> Result<(Vec<String>, ChangeTicket), SessionFolderError> {
        let build_path = |mut parent_path_names: Vec<String>| {
            parent_path_names.push(entry_name.to_string());
            parent_path_names
        };
        let (parent_path_names, change_ticket) = self.start_entry_change(
            parent_entry_id,
            ChangeTurn::from_wait_limit(None),
            |parent_path_names| FolderChange::Create {
                path_names: build_path(parent_path_names),
            },
        )?;
        let path_names = build_path(parent_path_names);
        koshi_ipc::file_service::validate_path_names(&path_names, false)
            .map_err(SessionFolderError::Refused)?;
        Ok((path_names, change_ticket))
    }

    /// Start the change that `build_change` gives for the path of the entry
    /// `entry_id`. Gives the path, which stays the same until the ticket drops.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and the errors of
    /// [`SharedSessionFolder::start_change`].
    fn start_entry_change(
        &self,
        entry_id: u64,
        change_turn: ChangeTurn,
        build_change: impl Fn(Vec<String>) -> FolderChange,
    ) -> Result<(Vec<String>, ChangeTicket), SessionFolderError> {
        loop {
            let path_names = self.shared.resolve_entry_path_names(entry_id)?;
            let change_ticket = self
                .shared
                .start_change(build_change(path_names.clone()), change_turn)?;
            if self.shared.resolve_entry_path_names(entry_id)? == path_names {
                return Ok((path_names, change_ticket));
            }
        }
    }

    /// Create an empty folder in row `parent_entry_id`.
    ///
    /// # Errors
    /// The errors of [`Self::create_file`].
    pub fn create_folder(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
        unix_mode: u32,
    ) -> Result<FoundEntry, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _change_ticket) = self.start_create(parent_entry_id, entry_name)?;
        if is_viewer_own_name(entry_name) {
            return Err(SessionFolderError::Refused(
                FileServiceRefusal::PermissionDenied,
            ));
        }
        let attributes = self.create_server_folder(&path_names, unix_mode)?;
        let entry_id = self.shared.assign_entry_id(parent_entry_id, entry_name)?;
        Ok(FoundEntry {
            entry_id,
            attributes: self.present_attributes(&path_names, attributes),
        })
    }

    /// Create a symbolic link in row `parent_entry_id`.
    ///
    /// # Errors
    /// The errors of [`Self::create_file`].
    pub fn create_link(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
        link_target: &CreatedLinkTarget,
    ) -> Result<FoundEntry, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _change_ticket) = self.start_create(parent_entry_id, entry_name)?;
        if is_viewer_own_name(entry_name) {
            return Err(SessionFolderError::Refused(
                FileServiceRefusal::PermissionDenied,
            ));
        }
        let attributes = self.create_server_entry(&path_names, |connection| {
            connection.create_link(&path_names, link_target)
        })?;
        let entry_id = self.shared.assign_entry_id(parent_entry_id, entry_name)?;
        Ok(FoundEntry {
            entry_id,
            attributes: self.present_attributes(&path_names, attributes),
        })
    }

    /// Create an empty regular file at `path_names` on desk.
    fn create_server_file(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        self.create_server_entry(path_names, |connection| {
            connection.create_file(path_names, unix_mode)
        })
    }

    /// Create an empty folder at `path_names` on desk.
    fn create_server_folder(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        self.create_server_entry(path_names, |connection| {
            connection.create_folder(path_names, unix_mode)
        })
    }

    /// Run `create_entry`, which creates `path_names` on desk, and keep the
    /// attributes it answers. A call whose connection ended runs again on the
    /// next connection, inside one wait window.
    fn create_server_entry(
        &self,
        path_names: &[String],
        create_entry: impl Fn(
            &FileServiceConnection,
        ) -> Result<FileServiceAttributes, FileServiceCallError>,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let call_start = Instant::now();
        loop {
            if let Some(grant_refusal) = self.shared.grant_refusal_error() {
                return Err(grant_refusal);
            }
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
            match create_entry(&connection) {
                Ok(attributes) => {
                    let mut kept = lock(&self.shared.kept_entries);
                    if kept.can_apply(path_names, connection_generation, started) {
                        kept.store_entry_attributes(path_names, attributes.clone());
                    }
                    return Ok(attributes);
                }
                Err(FileServiceCallError::Refused(refusal)) => {
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Delete the entry `entry_id` names.
    ///
    /// # Errors
    /// The errors of [`Self::create_file`].
    pub fn delete_entry(
        &self,
        entry_id: u64,
        send_wait_limit: Option<Duration>,
    ) -> Result<(), SessionFolderError> {
        self.run_after_sends(send_wait_limit, |change_turn| {
            self.delete_unclaimed_entry(entry_id, change_turn)
        })
    }

    /// [`delete_entry`](Self::delete_entry), with no wait: gives
    /// [`SessionFolderError::OutboxEntrySending`] while a send of the entry runs.
    /// A delete whose connection ended before its answer asks again. An entry
    /// that desk no longer has then is deleted.
    fn delete_unclaimed_entry(
        &self,
        entry_id: u64,
        change_turn: ChangeTurn,
    ) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _change_ticket) =
            self.start_entry_change(entry_id, change_turn, |path_names| FolderChange::Delete {
                path_names,
            })?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            let _path_guard = self.shared.spool.path_guard(&path_names);
            self.shared
                .local_store
                .remove(&path_names)
                .map_err(local_store_error_to_session)?;
            self.shared.remove_entry_subtree_id(entry_id)?;
            lock(&self.shared.kept_entries).remove_entry(&path_names);
            return Ok(());
        }
        let outbox_reservation = self
            .shared
            .outbox
            .reserve_remove_subtree(&path_names)
            .map_err(outbox_error_to_session)?;
        let call_start = Instant::now();
        let mut is_delete_sent = false;
        loop {
            if let Some(grant_refusal) = self.shared.grant_refusal_error() {
                return Err(grant_refusal);
            }
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
            let was_delete_sent = is_delete_sent;
            let delete_result = connection
                .read_entry_attributes(&path_names)
                .and_then(|answer| {
                    is_delete_sent = true;
                    connection.delete_entry(&path_names, &answer.attributes.file_version)
                });
            match delete_result {
                Ok(()) => {}
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound))
                    if was_delete_sent => {}
                Err(FileServiceCallError::Refused(refusal)) => {
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                    continue;
                }
            }
            let _path_guards = self.shared.spool.lock_all_path_guards();
            {
                let mut kept = lock(&self.shared.kept_entries);
                if kept.can_apply(&path_names, connection_generation, started) {
                    kept.remove_entry(&path_names);
                }
            }
            self.shared
                .spool
                .remove_subtree(&path_names)
                .map_err(SessionFolderError::StateFolder)?;
            self.shared
                .outbox
                .apply_reserved_removal(outbox_reservation)
                .map_err(outbox_error_to_session)?;
            self.shared
                .local_store
                .remove_subtree(&path_names)
                .map_err(local_store_error_to_session)?;
            return self.shared.remove_entry_subtree_id(entry_id);
        }
    }

    /// Run `change_entry`, and run it again after each end of a claim while it
    /// gives [`SessionFolderError::OutboxEntrySending`], for
    /// `send_wait_limit` at most. `None` waits with no limit. A folder that
    /// closes ends the wait.
    fn run_after_sends<ChangedEntry>(
        &self,
        send_wait_limit: Option<Duration>,
        change_entry: impl Fn(ChangeTurn) -> Result<ChangedEntry, SessionFolderError>,
    ) -> Result<ChangedEntry, SessionFolderError> {
        let wait_deadline = send_wait_limit.map(|send_wait_limit| Instant::now() + send_wait_limit);
        let outbox = &self.shared.outbox;
        loop {
            let seen_claim_end_count = outbox.read_claim_end_count();
            let change_turn = ChangeTurn::from_wait_limit(
                wait_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
            );
            let change_result = change_entry(change_turn);
            let is_sending = matches!(change_result, Err(SessionFolderError::OutboxEntrySending));
            if !is_sending
                || self.shared.is_sender_closed.load(Ordering::SeqCst)
                || !outbox.wait_for_claim_end(seen_claim_end_count, wait_deadline)
            {
                return change_result;
            }
        }
    }

    /// Rename the entry `entry_id` names into `new_parent_entry_id` under
    /// `new_entry_name`. An edit of the entry that desk does not have is sent
    /// first, and the rename waits for the end of that send, for
    /// `send_wait_limit` at most. `None` waits with no limit of its own. The
    /// edit of a failed send stays in the outbox.
    ///
    /// Example: an app saves `notes.txt.new` and renames it to `notes.txt` while
    /// desk is not reachable. The dial ends after 10 seconds, and the rename
    /// gives `EditIncomplete`.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntrySending`] when `send_wait_limit`
    ///   passes.
    /// - [`SessionFolderError::EditIncomplete`] when a send of an edit of the
    ///   entry failed after the rename began, and when the rename replaces a
    ///   file and desk did not take an edit of the entry.
    /// - [`SessionFolderError::SaveRefused`] when the entry is a file and desk
    ///   refused its edit. A folder that holds such a file is renamed, and the
    ///   edit moves with it.
    /// - [`SessionFolderError::Unreachable`] when an earlier send of an edit of
    ///   the entry failed and desk still does not answer.
    /// - The errors of [`Self::create_file`].
    pub fn rename_entry(
        &self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
        send_wait_limit: Option<Duration>,
    ) -> Result<FoundEntry, SessionFolderError> {
        self.sync_file(entry_id)?;
        self.retry_failed_sends(entry_id)?;
        self.run_after_sends(send_wait_limit, |change_turn| {
            let rename_result =
                self.rename_sent_entry(entry_id, new_parent_entry_id, new_entry_name, change_turn);
            let has_failed_send =
                matches!(rename_result, Err(SessionFolderError::OutboxEntrySending))
                    && self
                        .shared
                        .outbox
                        .has_failed_send_under(&self.shared.resolve_entry_path_names(entry_id)?);
            if has_failed_send {
                return Err(SessionFolderError::EditIncomplete);
            }
            rename_result
        })
    }

    /// Start a new send of each edit under the entry `entry_id` whose last send
    /// failed, once desk answers.
    ///
    /// # Errors
    /// The connection errors of the module rules.
    fn retry_failed_sends(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let path_names = self.shared.resolve_entry_path_names(entry_id)?;
        if self.shared.outbox.clear_failed_sends_under(&path_names) {
            self.shared.ensure_live_connection(Instant::now())?;
            self.shared.wake_outbox_sender();
        }
        Ok(())
    }

    /// [`rename_entry`](Self::rename_entry), with no wait: gives
    /// [`SessionFolderError::OutboxEntrySending`] while desk does not have an
    /// edit of the entry.
    fn rename_sent_entry(
        &self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
        change_turn: ChangeTurn,
    ) -> Result<FoundEntry, SessionFolderError> {
        let _lease = self.begin_call()?;
        loop {
            let from_path_names = self.shared.resolve_entry_path_names(entry_id)?;
            let mut to_path_names = self.shared.resolve_entry_path_names(new_parent_entry_id)?;
            to_path_names.push(new_entry_name.to_string());
            koshi_ipc::file_service::validate_path_names(&to_path_names, false)
                .map_err(SessionFolderError::Refused)?;
            if is_viewer_own_name(new_entry_name)
                || from_path_names
                    .last()
                    .is_some_and(|entry_name| is_viewer_own_name(entry_name))
            {
                return Err(SessionFolderError::Refused(
                    FileServiceRefusal::PermissionDenied,
                ));
            }
            if from_path_names == to_path_names {
                let (_, attributes) =
                    self.read_path_attributes(&from_path_names, Instant::now())?;
                return Ok(FoundEntry {
                    entry_id,
                    attributes: self.present_attributes(&from_path_names, attributes),
                });
            }
            if self.shared.has_edit_to_send_under(&from_path_names) {
                return Err(SessionFolderError::OutboxEntrySending);
            }
            let change_ticket = self.shared.start_change(
                FolderChange::Rename {
                    from_path_names: from_path_names.clone(),
                    to_path_names: to_path_names.clone(),
                },
                change_turn,
            )?;
            let parent_path_names = self.shared.resolve_entry_path_names(new_parent_entry_id)?;
            let has_both_paths = self.shared.resolve_entry_path_names(entry_id)? == from_path_names
                && to_path_names[..to_path_names.len() - 1] == parent_path_names;
            if !has_both_paths {
                continue;
            }
            let replaced_entry_id =
                lock(&self.shared.id_table).find_entry_id(new_parent_entry_id, new_entry_name);
            let mut sent_rename = None;
            let rename_result = self.run_rename(
                &change_ticket,
                RenameIds {
                    entry_id,
                    new_parent_entry_id,
                    replaced_entry_id,
                },
                &from_path_names,
                &to_path_names,
                &mut sent_rename,
            );
            if let (Err(_), Some(pending_rename)) = (&rename_result, sent_rename) {
                change_ticket.leave_unsettled(Box::new(pending_rename));
                self.shared.wake_outbox_sender();
            }
            return Ok(FoundEntry {
                entry_id,
                attributes: self.present_attributes(&to_path_names, rename_result?),
            });
        }
    }

    /// Rename `from_path_names` to `to_path_names` on desk under
    /// `change_ticket`, then in the local state. `sent_rename` holds the rename
    /// from its call until desk answers it, and a rename whose answer was lost
    /// until this call ends.
    ///
    /// # Errors
    /// The errors of [`Self::rename_sent_entry`].
    fn run_rename(
        &self,
        change_ticket: &ChangeTicket,
        rename_ids: RenameIds,
        from_path_names: &[String],
        to_path_names: &[String],
        sent_rename: &mut Option<PendingRename>,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let shared = &self.shared;
        let pending_rename_path =
            shared.find_pending_rename_path(change_ticket.get_change_number());
        let call_start = Instant::now();
        let mut has_lost_answer = false;
        loop {
            if let Some(grant_refusal) = shared.grant_refusal_error() {
                return Err(grant_refusal);
            }
            if shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = shared.ensure_live_connection(call_start)?;
            let started = lock(&shared.kept_entries).read_stamp();
            let end_answers = read_standing_attributes(&connection, to_path_names).and_then(
                |replaced_attributes| {
                    let source_answer = connection.read_entry_attributes(from_path_names)?;
                    Ok((replaced_attributes, source_answer.attributes))
                },
            );
            let (replaced_attributes, source_attributes) = match end_answers {
                Ok(end_attributes) => end_attributes,
                Err(FileServiceCallError::Refused(refusal)) => {
                    return shared.resolve_refused_rename(
                        change_ticket,
                        sent_rename.as_ref(),
                        refusal,
                    );
                }
                Err(call_error) => {
                    if let Some(session_error) =
                        shared.handle_call_error(call_error, connection_generation, &connection)
                    {
                        return Err(session_error);
                    }
                    continue;
                }
            };
            let path_guards = shared.spool.lock_all_path_guards();
            if shared
                .local_store
                .has_rename_collision(from_path_names, to_path_names)
            {
                return Err(SessionFolderError::Refused(FileServiceRefusal::Exists));
            }
            if shared.has_edit_to_send_under(from_path_names) {
                return Err(SessionFolderError::OutboxEntrySending);
            }
            report_earlier_refusal(shared.outbox.find_refusal_reason(from_path_names))?;
            let has_unsent_edit = !shared.outbox.list_states_under(from_path_names).is_empty();
            if replaced_attributes.is_some() && has_unsent_edit {
                return Err(SessionFolderError::EditIncomplete);
            }
            let outbox_reservation = shared
                .outbox
                .reserve_rename(from_path_names, to_path_names)
                .map_err(outbox_error_to_session)?;
            let pending_rename = PendingRename {
                entry_id: rename_ids.entry_id,
                new_parent_entry_id: rename_ids.new_parent_entry_id,
                new_entry_name: to_path_names.last().cloned().unwrap_or_default(),
                from_path_names: from_path_names.to_vec(),
                to_path_names: to_path_names.to_vec(),
                replaced_entry_id: rename_ids.replaced_entry_id,
                source_attributes,
                replaced_spool_file_numbers: shared
                    .spool
                    .destination_file_numbers(from_path_names, to_path_names),
                replaced_outbox_entry_numbers: outbox_reservation
                    .destination_entry_numbers(from_path_names, to_path_names),
            };
            drop(path_guards);
            write_pending_rename(&pending_rename_path, &pending_rename)
                .map_err(SessionFolderError::StateFolder)?;
            *sent_rename = Some(pending_rename.clone());
            let rename_result = connection.rename_entry(
                from_path_names,
                to_path_names,
                replaced_attributes
                    .as_ref()
                    .map(|attributes| attributes.file_version.as_str()),
            );
            match rename_result {
                Ok(attributes) => {
                    shared.apply_completed_rename(
                        &pending_rename,
                        &attributes,
                        connection_generation,
                        started,
                        outbox_reservation,
                    )?;
                    clear_pending_rename(&pending_rename_path)
                        .map_err(SessionFolderError::StateFolder)?;
                    return Ok(attributes);
                }
                Err(FileServiceCallError::Refused(refusal)) => {
                    drop(outbox_reservation);
                    clear_pending_rename(&pending_rename_path)
                        .map_err(SessionFolderError::StateFolder)?;
                    if !has_lost_answer {
                        *sent_rename = None;
                    }
                    return shared.resolve_refused_rename(
                        change_ticket,
                        sent_rename.as_ref(),
                        refusal,
                    );
                }
                Err(call_error) => {
                    drop(outbox_reservation);
                    if let Some(session_error) =
                        shared.handle_call_error(call_error, connection_generation, &connection)
                    {
                        return Err(session_error);
                    }
                    has_lost_answer = true;
                    if let Some(attributes) =
                        shared.find_rename_outcome(change_ticket, &pending_rename)?
                    {
                        return Ok(attributes);
                    }
                }
            }
        }
    }

    /// List every entry of the outbox, in entry-number order.
    pub fn list_outbox_entries(&self) -> Vec<OutboxEntrySummary> {
        self.shared.outbox.list_entries()
    }

    /// Whether desk answered the last dial, or no dial ran yet.
    pub fn is_server_reachable(&self) -> bool {
        !self.shared.is_server_unreachable.load(Ordering::SeqCst)
    }

    /// Whether desk refused the grant of the saved server, and the saved server
    /// still holds the refused secret.
    pub fn has_refused_grant(&self) -> bool {
        self.shared.grant_refusal_error().is_some()
    }

    /// Apply `waiting_edit_answer` to the outbox entry `entry_number`, which
    /// must name `path_names` and be at `edit_revision`. `copy_label` is the one
    /// [`build_waiting_edits`] took.
    ///
    /// `Overwrite`, `SaveCopy`, `CreateAgain` and `KeepOnViewer` need the
    /// whole file, as it was when the answer began: they read each byte that
    /// the edit did not change from the cache, or from desk while it still has
    /// the version the edit started from. The first three then wait for the
    /// outbox sender.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntryNotFound`] when no entry has that
    ///   number and that path.
    /// - [`SessionFolderError::EditChanged`] when the entry has another
    ///   revision.
    /// - [`SessionFolderError::AnswerNotOffered`] when the entry's state does
    ///   not offer the answer.
    /// - [`SessionFolderError::OutboxEntrySending`] while a save or another
    ///   answer holds the entry.
    /// - [`SessionFolderError::EditInUse`] when an app has unfinished writes to
    ///   the file, or saved it while this ran. `Send` and `Show` do not give
    ///   it. Nothing changed on either machine.
    /// - [`SessionFolderError::EditIncomplete`] when a byte the edit did not
    ///   change is held nowhere.
    /// - The refused, connection and state folder errors of the module rules.
    pub fn answer_waiting_edit(
        &self,
        entry_number: u64,
        path_names: &[String],
        edit_revision: u64,
        waiting_edit_answer: &WaitingEditAnswer,
        copy_label: &str,
    ) -> Result<WaitingEditOutcome, SessionFolderError> {
        let _lease = self.begin_call()?;
        self.shared
            .wait_for_changes(|change| change.is_holding_edit(path_names), Instant::now())?;
        let outbox = &self.shared.outbox;
        let path_guard = self.shared.spool.path_guard(path_names);
        let outbox_entry = outbox
            .list_entries()
            .into_iter()
            .find(|outbox_entry| {
                outbox_entry.entry_number == entry_number && outbox_entry.path_names == path_names
            })
            .ok_or(SessionFolderError::OutboxEntryNotFound)?;
        if outbox_entry.revision != edit_revision {
            return Err(SessionFolderError::EditChanged);
        }
        match waiting_edit_answer {
            WaitingEditAnswer::Send => {
                outbox
                    .mark_entry_waiting_to_send(entry_number)
                    .map_err(outbox_error_to_session)?;
                self.shared.wake_outbox_sender();
                Ok(WaitingEditOutcome::Applied)
            }
            WaitingEditAnswer::Discard => {
                let is_readable = !matches!(
                    outbox_entry.outbox_state,
                    OutboxEntryState::Unreadable { .. }
                );
                if is_readable && self.shared.spool.describe(path_names).is_some() {
                    return Err(SessionFolderError::EditInUse);
                }
                outbox
                    .remove_entry(entry_number)
                    .map_err(outbox_error_to_session)?;
                lock(&self.shared.change_events).note_dropped_edit(path_names);
                Ok(WaitingEditOutcome::Applied)
            }
            WaitingEditAnswer::Show => {
                if matches!(
                    outbox_entry.outbox_state,
                    OutboxEntryState::Unreadable { .. }
                ) {
                    return Err(SessionFolderError::AnswerNotOffered);
                }
                let snapshot = outbox
                    .snapshot(entry_number)
                    .map_err(outbox_error_to_session)?;
                let mut written_ranges = snapshot.finished_write.snapshot.written_ranges();
                let written_range_count = written_ranges.len();
                written_ranges.truncate(MAX_SHOWN_RANGE_COUNT);
                Ok(WaitingEditOutcome::Shown(ShownEdit {
                    path_names: snapshot.meta.path_names,
                    file_length_bytes: snapshot.finished_write.file_length_bytes,
                    first_written_ranges: written_ranges,
                    written_range_count,
                }))
            }
            WaitingEditAnswer::Overwrite | WaitingEditAnswer::SaveCopy => {
                drop(path_guard);
                if outbox_entry.outbox_state != OutboxEntryState::ChangedOnDesk {
                    return Err(SessionFolderError::AnswerNotOffered);
                }
                self.send_whole_edit(&outbox_entry, waiting_edit_answer, copy_label)
            }
            WaitingEditAnswer::CreateAgain => {
                drop(path_guard);
                if outbox_entry.outbox_state != OutboxEntryState::GoneFromDesk {
                    return Err(SessionFolderError::AnswerNotOffered);
                }
                self.send_whole_edit(&outbox_entry, waiting_edit_answer, copy_label)
            }
            WaitingEditAnswer::KeepOnViewer { download_directory } => {
                drop(path_guard);
                if !matches!(
                    outbox_entry.outbox_state,
                    OutboxEntryState::GoneFromDesk | OutboxEntryState::Refused { .. }
                ) {
                    return Err(SessionFolderError::AnswerNotOffered);
                }
                self.keep_whole_edit(&outbox_entry, download_directory)
            }
        }
    }

    /// Claim `outbox_entry` and take a snapshot of it, at its revision and with
    /// no spooled write of its file waiting.
    ///
    /// # Errors
    /// The errors of [`Self::check_edit_unchanged`] and of a claim that another
    /// one keeps out.
    fn claim_finished_edit(
        &self,
        outbox_entry: &OutboxEntrySummary,
    ) -> Result<(outbox::OutboxClaim, outbox::OutboxSnapshot), SessionFolderError> {
        let _path_guard = self.shared.spool.path_guard(&outbox_entry.path_names);
        self.check_edit_unchanged(outbox_entry)?;
        let outbox_claim = self
            .shared
            .outbox
            .claim_entry(outbox_entry.entry_number, &outbox_entry.outbox_state)
            .map_err(outbox_error_to_session)?;
        let snapshot = self
            .shared
            .outbox
            .snapshot(outbox_entry.entry_number)
            .map_err(outbox_error_to_session)?;
        Ok((outbox_claim, snapshot))
    }

    /// Check that no app wrote to the file of `outbox_entry` after the entry had
    /// its revision. The caller holds the path guard.
    ///
    /// # Errors
    /// [`SessionFolderError::EditInUse`] when a spooled write of the file waits,
    /// and when the entry took another save.
    fn check_edit_unchanged(
        &self,
        outbox_entry: &OutboxEntrySummary,
    ) -> Result<(), SessionFolderError> {
        let has_spooled_write = self
            .shared
            .spool
            .describe(&outbox_entry.path_names)
            .is_some();
        if has_spooled_write
            || !self
                .shared
                .outbox
                .is_entry_at_revision(outbox_entry.entry_number, outbox_entry.revision)
        {
            return Err(SessionFolderError::EditInUse);
        }
        Ok(())
    }

    /// Give `outbox_entry` its whole file, base it on the file that
    /// `waiting_edit_answer` names, and wake the sender: the changed file for
    /// `Overwrite`, a new file beside it for `SaveCopy`, and a new file at the
    /// same path for `CreateAgain`. An `Overwrite` of a file that is gone moves
    /// the entry to `GoneFromDesk`, and a `CreateAgain` of a file that is there
    /// again moves it to `ChangedOnDesk`.
    ///
    /// No path guard stands during a call to desk. The edit is checked before
    /// the first call, and again under the guards that hold until the entry has
    /// its new base. A created file goes again when the entry cannot take it as
    /// its base, except a copy that an app already edits.
    fn send_whole_edit(
        &self,
        outbox_entry: &OutboxEntrySummary,
        waiting_edit_answer: &WaitingEditAnswer,
        copy_label: &str,
    ) -> Result<WaitingEditOutcome, SessionFolderError> {
        let (outbox_claim, snapshot) = self.claim_finished_edit(outbox_entry)?;
        let uncovered_write =
            self.collect_uncovered_ranges(outbox_entry.entry_number, &snapshot)?;
        let path_names = &outbox_entry.path_names;
        {
            let _path_guard = self.shared.spool.path_guard(path_names);
            self.check_edit_unchanged(outbox_entry)?;
        }
        let base_unix_mode = compute_new_file_mode(snapshot.meta.base_unix_mode);
        let new_base_result = match waiting_edit_answer {
            WaitingEditAnswer::SaveCopy => {
                let copy_unix_mode = self.find_copy_mode(path_names, base_unix_mode)?;
                self.create_copy_file(path_names, copy_label, copy_unix_mode)
            }
            WaitingEditAnswer::CreateAgain => self
                .create_missing_file(path_names, base_unix_mode)
                .map(|attributes| (path_names.clone(), attributes)),
            _ => self
                .read_changed_file_attributes(path_names)
                .map(|attributes| (path_names.clone(), attributes)),
        };
        let current_state = match (&new_base_result, waiting_edit_answer) {
            (
                Err(SessionFolderError::Refused(FileServiceRefusal::NotFound)),
                WaitingEditAnswer::Overwrite,
            ) => Some(OutboxEntryState::GoneFromDesk),
            (
                Err(SessionFolderError::Refused(FileServiceRefusal::Exists)),
                WaitingEditAnswer::CreateAgain,
            ) => Some(OutboxEntryState::ChangedOnDesk),
            _ => None,
        };
        if let Some(current_state) = current_state {
            set_outbox_entry_state_if_revision(
                &self.shared,
                outbox_claim,
                snapshot.revision,
                current_state,
            )?;
            return Ok(WaitingEditOutcome::Applied);
        }
        let (new_path_names, new_base_attributes) = new_base_result?;
        let path_guards = self
            .shared
            .spool
            .lock_two_path_guards(path_names, &new_path_names);
        let is_app_editing_copy = new_path_names != *path_names
            && self.shared.describe_local_edits(&new_path_names).is_some();
        if is_app_editing_copy {
            return Err(SessionFolderError::EditInUse);
        }
        let move_result = self.check_edit_unchanged(outbox_entry).and_then(|()| {
            self.shared
                .outbox
                .move_whole_edit_to_base(
                    outbox_entry.entry_number,
                    &uncovered_write.finished_write,
                    &new_path_names,
                    &new_base_attributes,
                )
                .map_err(outbox_error_to_session)
        });
        drop(path_guards);
        if let Err(move_error) = move_result {
            if !matches!(waiting_edit_answer, WaitingEditAnswer::Overwrite) {
                self.delete_created_file(&new_path_names, &new_base_attributes.file_version);
            }
            return Err(move_error);
        }
        drop(outbox_claim);
        if new_path_names != *path_names {
            lock(&self.shared.change_events).note_dropped_edit(path_names);
        }
        self.shared.wake_outbox_sender();
        Ok(WaitingEditOutcome::Applied)
    }

    /// Write the whole file of `outbox_entry` into `download_directory` under
    /// the first free name of [`format_copy_name`], then remove the entry.
    /// A failure removes the file again.
    fn keep_whole_edit(
        &self,
        outbox_entry: &OutboxEntrySummary,
        download_directory: &Path,
    ) -> Result<WaitingEditOutcome, SessionFolderError> {
        let (outbox_claim, snapshot) = self.claim_finished_edit(outbox_entry)?;
        let file_name = outbox_entry
            .path_names
            .last()
            .ok_or(SessionFolderError::OutboxEntryNotFound)?;
        let (kept_path, mut kept_file) = create_kept_file(download_directory, file_name)
            .map_err(SessionFolderError::StateFolder)?;
        let keep_result = self
            .copy_whole_edit(&snapshot, &mut kept_file)
            .and_then(|()| {
                let _path_guard = self.shared.spool.path_guard(&outbox_entry.path_names);
                self.check_edit_unchanged(outbox_entry)?;
                self.shared
                    .outbox
                    .remove_claimed_entry(&outbox_claim)
                    .map_err(outbox_error_to_session)
            });
        drop(kept_file);
        match keep_result {
            Ok(()) => {
                lock(&self.shared.change_events).note_dropped_edit(&outbox_entry.path_names);
                Ok(WaitingEditOutcome::KeptOnViewer { kept_path })
            }
            Err(keep_error) => {
                if let Err(remove_error) = std::fs::remove_file(&kept_path) {
                    tracing::warn!(%remove_error, "an unfinished kept file was not removed");
                }
                Err(keep_error)
            }
        }
    }

    /// Write the whole file of the edit of `snapshot` to the empty file
    /// `kept_file`, and sync it.
    ///
    /// # Errors
    /// The errors of [`Self::read_unchanged_chunks`], and a failed write.
    fn copy_whole_edit(
        &self,
        snapshot: &outbox::OutboxSnapshot,
        kept_file: &mut std::fs::File,
    ) -> Result<(), SessionFolderError> {
        let edited_file = &snapshot.finished_write;
        kept_file
            .set_len(edited_file.file_length_bytes)
            .map_err(build_viewer_disk_error)?;
        self.read_unchanged_chunks(snapshot, |start_offset_byte_count, chunk_bytes| {
            kept_file
                .seek(SeekFrom::Start(start_offset_byte_count))
                .and_then(|_| kept_file.write_all(chunk_bytes))
                .map_err(build_viewer_disk_error)
        })?;
        for changed_range in &edited_file.snapshot.ranges {
            let mut changed_bytes =
                RangeSource::new(&edited_file.data_file, std::slice::from_ref(changed_range));
            kept_file
                .seek(SeekFrom::Start(changed_range.start_offset_byte_count))
                .and_then(|_| io::copy(&mut changed_bytes, kept_file))
                .map_err(build_viewer_disk_error)?;
        }
        kept_file.sync_all().map_err(build_viewer_disk_error)
    }

    /// Give `take_chunk` each byte that the file of `snapshot` has from the
    /// version its edit started from: the offset of a chunk, and its bytes, at
    /// most [`WHOLE_EDIT_CHUNK_BYTE_COUNT`]. A range past the length of that
    /// version gives nothing.
    ///
    /// # Errors
    /// [`SessionFolderError::EditIncomplete`] when desk no longer has that
    /// version and the cache does not hold the bytes, the connection errors of
    /// the module rules, and the errors of `take_chunk`.
    fn read_unchanged_chunks(
        &self,
        snapshot: &outbox::OutboxSnapshot,
        mut take_chunk: impl FnMut(u64, &[u8]) -> Result<(), SessionFolderError>,
    ) -> Result<(), SessionFolderError> {
        let base_file_length_bytes = snapshot.meta.base_file_length_bytes;
        let mut chunk_bytes = Vec::new();
        for unchanged_range in list_unchanged_ranges(snapshot) {
            let read_end = unchanged_range.end.min(base_file_length_bytes);
            let mut chunk_start = unchanged_range.start;
            while chunk_start < read_end {
                let chunk_end = read_end.min(chunk_start + WHOLE_EDIT_CHUNK_BYTE_COUNT);
                chunk_bytes.resize((chunk_end - chunk_start) as usize, 0);
                self.read_base_version_range(
                    &snapshot.meta,
                    chunk_start..chunk_end,
                    &mut chunk_bytes,
                )?;
                take_chunk(chunk_start, &chunk_bytes)?;
                chunk_start = chunk_end;
            }
        }
        Ok(())
    }

    /// Write the bytes `byte_range` of the version that the edit of
    /// `outbox_meta` started from to `output_slice`, inside one wait window. No
    /// local edit goes into them.
    ///
    /// # Errors
    /// The errors of [`Self::read_unchanged_chunks`].
    fn read_base_version_range(
        &self,
        outbox_meta: &outbox::OutboxMeta,
        byte_range: std::ops::Range<u64>,
        output_slice: &mut [u8],
    ) -> Result<(), SessionFolderError> {
        let call_start = Instant::now();
        let version_range = FileVersionRange {
            path_names: &outbox_meta.path_names,
            file_version: &outbox_meta.base_version,
            file_length_bytes: outbox_meta.base_file_length_bytes,
            byte_range,
        };
        loop {
            match self.read_version_blocks(&version_range, &[], output_slice, call_start) {
                Ok(VersionReadOutcome::Read { .. }) => return Ok(()),
                Ok(VersionReadOutcome::LinkChanged) => {}
                Ok(VersionReadOutcome::VersionChanged)
                | Err(SessionFolderError::Refused(FileServiceRefusal::NotFound)) => {
                    return Err(self.find_missing_base_error(&version_range))
                }
                Err(read_error) => return Err(read_error),
            }
        }
    }

    /// Why the bytes that `version_range` names, which desk no longer has, did
    /// not read: [`SessionFolderError::StateFolder`] when the cache holds each
    /// block of them, and [`SessionFolderError::EditIncomplete`] otherwise.
    fn find_missing_base_error(&self, version_range: &FileVersionRange<'_>) -> SessionFolderError {
        let byte_range = &version_range.byte_range;
        let mut block_indexes = byte_range.start / RANGE_CACHE_BLOCK_BYTE_COUNT
            ..byte_range.end.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT);
        let has_each_block = block_indexes.all(|block_index| {
            self.shared.range_cache.has_block(
                version_range.path_names,
                version_range.file_version,
                block_index,
            )
        });
        if has_each_block {
            SessionFolderError::StateFolder(io::Error::other(
                "a cached block of the file could not be read",
            ))
        } else {
            SessionFolderError::EditIncomplete
        }
    }

    /// Every range of the file of `snapshot` that its log does not cover, in a
    /// log of its own under `whole-edits` in the state folder. A range past the
    /// length the edit started from holds zeros. The log's file goes with the
    /// answer.
    fn collect_uncovered_ranges(
        &self,
        entry_number: u64,
        snapshot: &outbox::OutboxSnapshot,
    ) -> Result<UncoveredWrite, SessionFolderError> {
        let file_length_bytes = snapshot.finished_write.file_length_bytes;
        let base_file_length_bytes = snapshot.meta.base_file_length_bytes;
        let whole_edits_path = self.shared.state_folder_path.join(WHOLE_EDITS_FOLDER_NAME);
        koshi_paths::ensure_private_directory(&whole_edits_path)
            .map_err(SessionFolderError::StateFolder)?;
        let log_file = WholeEditLogFile {
            file_path: whole_edits_path.join(format!("{entry_number}.data")),
        };
        let mut uncovered_log = WriteLog::create(log_file.file_path.clone())
            .map_err(SessionFolderError::StateFolder)?;
        self.read_unchanged_chunks(snapshot, |start_offset_byte_count, chunk_bytes| {
            uncovered_log
                .commit_append(
                    |log| {
                        log.append_write(
                            start_offset_byte_count,
                            chunk_bytes,
                            file_length_bytes,
                            &whole_edits_path,
                        )
                    },
                    || Ok(()),
                )
                .map_err(write_log_error_to_session)
        })?;
        for unchanged_range in list_unchanged_ranges(snapshot) {
            let zero_start = unchanged_range.start.max(base_file_length_bytes);
            if zero_start >= unchanged_range.end {
                continue;
            }
            uncovered_log
                .commit_append(
                    |log| {
                        log.append_zero_range(
                            zero_start,
                            unchanged_range.end - zero_start,
                            &whole_edits_path,
                        )
                    },
                    || Ok(()),
                )
                .map_err(write_log_error_to_session)?;
        }
        Ok(UncoveredWrite {
            finished_write: FinishedWrite {
                path_names: snapshot.meta.path_names.clone(),
                base_version: snapshot.meta.base_version.clone(),
                base_file_length_bytes,
                base_unix_mode: snapshot.meta.base_unix_mode,
                file_length_bytes,
                snapshot: uncovered_log.snapshot(),
                data_file: uncovered_log
                    .try_clone_data_file()
                    .map_err(SessionFolderError::StateFolder)?,
            },
            _log_file: log_file,
        })
    }

    /// The mode of a copy that stands beside the file `path_names`: the bits
    /// that both `base_unix_mode` and the file on desk have now, and the
    /// owner's read and write bits. `base_unix_mode` when desk refuses to tell.
    ///
    /// # Errors
    /// The connection errors of the module rules.
    fn find_copy_mode(
        &self,
        path_names: &[String],
        base_unix_mode: u32,
    ) -> Result<u32, SessionFolderError> {
        match self.read_changed_file_attributes(path_names) {
            Ok(attributes) => Ok(compute_new_file_mode(Some(
                base_unix_mode & attributes.unix_mode,
            ))),
            Err(SessionFolderError::Refused(_)) => Ok(base_unix_mode),
            Err(read_error) => Err(read_error),
        }
    }

    /// Create an empty file with `copy_unix_mode` beside the file
    /// `path_names`, under the first name of [`format_copy_file_name`] that
    /// neither desk nor the outbox holds. Returns its path and attributes.
    fn create_copy_file(
        &self,
        path_names: &[String],
        copy_label: &str,
        copy_unix_mode: u32,
    ) -> Result<(Vec<String>, FileServiceAttributes), SessionFolderError> {
        let Some((file_name, folder_path_names)) = path_names.split_last() else {
            return Err(SessionFolderError::OutboxEntryNotFound);
        };
        let mut copy_number = 1;
        loop {
            let mut copy_path_names = folder_path_names.to_vec();
            copy_path_names.push(format_copy_file_name(file_name, copy_label, copy_number));
            copy_number += 1;
            if self
                .shared
                .outbox
                .entry_meta_for_path(&copy_path_names)
                .is_some()
            {
                continue;
            }
            match self.create_server_file(&copy_path_names, copy_unix_mode) {
                Ok(attributes) => {
                    self.send_created_entry(&copy_path_names, FileEntryKind::RegularFile);
                    return Ok((copy_path_names, attributes));
                }
                Err(SessionFolderError::Refused(FileServiceRefusal::Exists)) => {}
                Err(create_error) => return Err(create_error),
            }
        }
    }

    /// The attributes desk gives now for the regular file `path_names`.
    fn read_changed_file_attributes(
        &self,
        path_names: &[String],
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        lock(&self.shared.kept_entries).mark_attributes_unknown(path_names);
        let (_, attributes) = self.read_path_attributes(path_names, Instant::now())?;
        if attributes.entry_kind != FileEntryKind::RegularFile {
            return Err(SessionFolderError::Refused(
                FileServiceRefusal::NotRegularFile,
            ));
        }
        Ok(attributes)
    }

    /// Delete the file that an answer created at `path_names` on desk, while it
    /// still has `file_version`. A delete that fails goes to the log at warn
    /// level.
    fn delete_created_file(&self, path_names: &[String], file_version: &str) {
        let LiveConnection { connection, .. } = match self
            .shared
            .ensure_live_connection(Instant::now())
        {
            Ok(live_connection) => live_connection,
            Err(dial_error) => {
                tracing::warn!("a file that an answer created stays on the server: {dial_error}");
                return;
            }
        };
        if let Err(delete_error) = connection.delete_entry(path_names, file_version) {
            tracing::warn!("a file that an answer created stays on the server: {delete_error}");
        }
    }

    /// Create an empty file with `unix_mode` at `path_names` on desk, and each
    /// folder above it that is missing.
    fn create_missing_file(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let mut create_result = self.create_server_file(path_names, unix_mode);
        if matches!(
            create_result,
            Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
        ) {
            for folder_name_count in 1..path_names.len() {
                let folder_path_names = &path_names[..folder_name_count];
                if self.shared.is_root_path(folder_path_names) {
                    continue;
                }
                match self.create_server_folder(folder_path_names, NEW_FOLDER_UNIX_MODE) {
                    Ok(_) => self.send_created_entry(folder_path_names, FileEntryKind::Directory),
                    Err(SessionFolderError::Refused(FileServiceRefusal::Exists)) => {}
                    Err(create_error) => return Err(create_error),
                }
            }
            create_result = self.create_server_file(path_names, unix_mode);
        }
        if create_result.is_ok() {
            self.send_created_entry(path_names, FileEntryKind::RegularFile);
        }
        create_result
    }

    /// Send the change of an entry that this folder made at `path_names` with
    /// no call of an app.
    fn send_created_entry(&self, path_names: &[String], entry_kind: FileEntryKind) {
        self.shared.assign_parent_folder_id(path_names);
        lock(&self.shared.change_events).send_change(SessionMachineChange {
            path_names: path_names.to_vec(),
            change_kind: SessionMachineChangeKind::Created { entry_kind },
        });
    }

    /// Whether the folder is mounted.
    pub fn is_mounted(&self) -> bool {
        lock(&self.shared.mount_lifetime).is_mounted()
    }

    /// Mark the folder mounted at its first use.
    pub fn note_mounted(&self, now: Instant) {
        let mut mount_lifetime = lock(&self.shared.mount_lifetime);
        mount_lifetime.note_first_use(now);
    }

    /// Record that `attached_terminal_count` terminals are attached to the
    /// folder's server.
    pub fn set_attached_terminal_count(&self, attached_terminal_count: usize, now: Instant) {
        lock(&self.shared.mount_lifetime).set_attached_terminal_count(attached_terminal_count, now);
    }

    /// The configured idle minutes of this folder.
    pub fn idle_minutes(&self) -> u32 {
        lock(&self.shared.mount_lifetime).idle_minutes()
    }

    /// The next idle-unmount deadline, when the folder is mounted with no
    /// attached terminal and an empty outbox.
    pub fn next_idle_unmount_at(&self) -> Option<Instant> {
        lock(&self.shared.mount_lifetime).next_idle_unmount_at(self.shared.outbox.is_empty())
    }

    /// Whether the folder may unmount at `now`.
    pub fn should_attempt_idle_unmount(&self, now: Instant) -> bool {
        lock(&self.shared.mount_lifetime).should_attempt_unmount(now, self.shared.outbox.is_empty())
    }

    /// Record that the system refused the unmount at `now`. The next
    /// attempt comes after one more idle period.
    pub fn note_idle_unmount_refused(&self, now: Instant) {
        lock(&self.shared.mount_lifetime).note_unmount_refused(now);
    }

    /// Unmount after the system unmounted the folder: move every spool
    /// into the outbox, close the folder and delete the id table, the
    /// local store and the cache. The outbox stays, and so does each
    /// cached block of a file version that an edit in it started from. A
    /// pending rename keeps the whole cache, the id table, the local store
    /// and the spool until a later open recovers it.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when the state folder
    /// cannot be cleaned.
    pub fn unmount(&self) -> Result<(), SessionFolderError> {
        if !self.shared.is_closed.swap(true, Ordering::SeqCst) {
            self.cancel_open_handles();
        }
        let mut lease = self
            .state_lease
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if lease.is_none() {
            return Ok(());
        }
        if self.shared.running_changes.has_unsettled_rename() {
            self.finish_stopping_handles();
            lease.take();
            return Ok(());
        }
        self.shared.flush_spool_into_outbox()?;
        self.finish_stopping_handles();
        let removal_result = self.shared.remove_mounted_state();
        lease.take();
        removal_result
    }
}

impl Drop for SessionFolder {
    fn drop(&mut self) {
        self.close();
    }
}

impl SessionFolder {
    fn begin_call(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, Option<std::fs::File>>, SessionFolderError> {
        let lease = self
            .state_lease
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.shared.is_closed.load(Ordering::SeqCst) {
            return Err(SessionFolderError::Unreachable);
        }
        Ok(lease)
    }
}

impl SharedSessionFolder {
    /// The file that holds the pending rename of the change `change_number`.
    fn find_pending_rename_path(&self, change_number: u64) -> PathBuf {
        self.state_folder_path
            .join(PENDING_RENAMES_FOLDER_NAME)
            .join(format!("{change_number}.json"))
    }

    /// Queue `change`, settle each unsettled rename that it overlaps, and wait
    /// for each earlier change that it overlaps.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntrySending`] at the end of a wait that the
    ///   caller limited, and instead of a wait in
    ///   [`running_changes::run_without_change_wait`].
    /// - [`SessionFolderError::Unreachable`] at the end of any other wait, and in
    ///   a folder that closes.
    /// - The errors of [`Self::settle_rename`].
    fn start_change(
        self: &Arc<Self>,
        change: FolderChange,
        change_turn: ChangeTurn,
    ) -> Result<ChangeTicket, SessionFolderError> {
        let change_ticket = self.queue_change(change);
        loop {
            match change_ticket.wait_for_turn(change_turn.wait_deadline) {
                ChangeWait::Free { .. } => return Ok(change_ticket),
                ChangeWait::Unsettled(rename_ticket, pending_rename) => {
                    self.settle_rename(rename_ticket, pending_rename)?;
                }
                ChangeWait::Refused => return Err(SessionFolderError::OutboxEntrySending),
                ChangeWait::TimedOut if change_turn.is_limited_by_caller => {
                    return Err(SessionFolderError::OutboxEntrySending)
                }
                ChangeWait::TimedOut => return Err(SessionFolderError::Unreachable),
                ChangeWait::Closed => return Err(SessionFolderError::Unreachable),
            }
        }
    }

    /// Wait inside the wait window of the call that started at `call_start`
    /// while a change that runs matches `is_blocking`. An unsettled one is
    /// settled. Returns whether there was one.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntrySending`] instead of a wait in
    ///   [`running_changes::run_without_change_wait`].
    /// - [`SessionFolderError::Unreachable`] at the end of the window and in a
    ///   folder that closes.
    /// - The errors of [`Self::settle_rename`].
    fn wait_for_changes(
        self: &Arc<Self>,
        is_blocking: impl Fn(&FolderChange) -> bool,
        call_start: Instant,
    ) -> Result<bool, SessionFolderError> {
        let mut has_settled = false;
        loop {
            let change_wait = self.wait_for_blocking_change(
                &is_blocking,
                call_start + UNREACHABLE_READ_WAIT_DURATION,
            );
            match change_wait {
                ChangeWait::Free { has_waited } => return Ok(has_settled || has_waited),
                ChangeWait::Unsettled(rename_ticket, pending_rename) => {
                    self.settle_rename(rename_ticket, pending_rename)?;
                    has_settled = true;
                }
                ChangeWait::Refused => return Err(SessionFolderError::OutboxEntrySending),
                ChangeWait::TimedOut | ChangeWait::Closed => {
                    return Err(SessionFolderError::Unreachable)
                }
            }
        }
    }

    /// Whether an edit of an entry under `path_names` waits to be sent.
    fn has_edit_to_send_under(&self, path_names: &[String]) -> bool {
        self.outbox
            .list_states_under(path_names)
            .contains(&OutboxEntryState::WaitingToSend)
    }

    /// Learn from desk whether `pending_rename` took place, and end its change.
    /// On an error it stays unsettled.
    ///
    /// # Errors
    /// The errors of [`Self::find_rename_outcome`].
    fn settle_rename(
        self: &Arc<Self>,
        change_ticket: ChangeTicket,
        pending_rename: Box<PendingRename>,
    ) -> Result<(), SessionFolderError> {
        match self.find_rename_outcome(&change_ticket, &pending_rename) {
            Ok(_) => Ok(()),
            Err(settle_error) => {
                change_ticket.leave_unsettled(pending_rename);
                Err(settle_error)
            }
        }
    }

    /// The end of a rename that desk refused with `refusal`. `sent_rename` is an
    /// earlier call of the same rename whose answer was lost. When desk ran that
    /// call, the rename took place.
    ///
    /// # Errors
    /// [`SessionFolderError::Refused`] with `refusal` for a rename that did not
    /// take place, and the errors of [`Self::find_rename_outcome`].
    fn resolve_refused_rename(
        self: &Arc<Self>,
        change_ticket: &ChangeTicket,
        sent_rename: Option<&PendingRename>,
        refusal: FileServiceRefusal,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        if refusal == FileServiceRefusal::NotFound {
            if let Some(sent_rename) = sent_rename {
                if let Some(attributes) = self.find_rename_outcome(change_ticket, sent_rename)? {
                    return Ok(attributes);
                }
            }
        }
        Err(SessionFolderError::Refused(refusal))
    }

    /// Ask desk where the entry of `pending_rename` stands. When the rename took
    /// place, apply it to the local state and return the entry's attributes.
    /// The file of the pending rename goes in both cases.
    ///
    /// # Errors
    /// The refused, connection and state folder errors of the module rules.
    fn find_rename_outcome(
        self: &Arc<Self>,
        change_ticket: &ChangeTicket,
        pending_rename: &PendingRename,
    ) -> Result<Option<FileServiceAttributes>, SessionFolderError> {
        let pending_rename_path = self.find_pending_rename_path(change_ticket.get_change_number());
        let call_start = Instant::now();
        loop {
            if let Some(grant_refusal) = self.grant_refusal_error() {
                return Err(grant_refusal);
            }
            if self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.ensure_live_connection(call_start)?;
            let started = lock(&self.kept_entries).read_stamp();
            let end_answers =
                read_standing_attributes(&connection, &pending_rename.from_path_names).and_then(
                    |source_attributes| {
                        let destination_attributes =
                            read_standing_attributes(&connection, &pending_rename.to_path_names)?;
                        Ok((source_attributes, destination_attributes))
                    },
                );
            let (source_attributes, destination_attributes) = match end_answers {
                Ok(end_attributes) => end_attributes,
                Err(FileServiceCallError::Refused(refusal)) => {
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    if let Some(session_error) =
                        self.handle_call_error(call_error, connection_generation, &connection)
                    {
                        return Err(session_error);
                    }
                    continue;
                }
            };
            let is_renamed_entry = |attributes: &FileServiceAttributes| {
                attributes.entry_identity_key == pending_rename.source_attributes.entry_identity_key
            };
            let completed_attributes = destination_attributes.filter(|attributes| {
                is_renamed_entry(attributes)
                    && !source_attributes.as_ref().is_some_and(is_renamed_entry)
            });
            if let Some(attributes) = &completed_attributes {
                let outbox_reservation = self
                    .outbox
                    .reserve_rename(
                        &pending_rename.from_path_names,
                        &pending_rename.to_path_names,
                    )
                    .map_err(outbox_error_to_session)?;
                self.apply_completed_rename(
                    pending_rename,
                    attributes,
                    connection_generation,
                    started,
                    outbox_reservation,
                )?;
            }
            clear_pending_rename(&pending_rename_path).map_err(SessionFolderError::StateFolder)?;
            return Ok(completed_attributes);
        }
    }

    /// Remove `entry_id` and every descendant from the id table, delete
    /// their exclusive-create verifiers, and persist the leave lines.
    fn remove_entry_subtree_id(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        self.check_id_state()?;
        let mut writer = lock(&self.id_append_lock);
        let removed_entry_ids = lock(&self.id_table).remove_entry_subtree(entry_id);
        if removed_entry_ids.is_empty() {
            return Err(SessionFolderError::StaleEntryId);
        }
        for removed_entry_id in removed_entry_ids {
            self.remove_exclusive_create_verifier(removed_entry_id);
        }
        self.persist_pending_id_lines_locked(&mut writer)
    }

    /// Apply one remote-completed rename to the kept entries and local state.
    /// An edit of the renamed file moves to the version that the file has now
    /// when it started from the version that the rename moved. Any other edit
    /// under the source keeps its base. The cached blocks of each base go with
    /// its edit. An app that waits for a path guard finds the new path.
    fn apply_completed_rename(
        &self,
        pending_rename: &PendingRename,
        attributes: &FileServiceAttributes,
        connection_generation: u64,
        started: u64,
        outbox_reservation: outbox::OutboxSubtreeReservation,
    ) -> Result<(), SessionFolderError> {
        if attributes.entry_kind == FileEntryKind::RegularFile && attributes.unix_mode & 0o111 != 0
        {
            self.note_moved_program(&pending_rename.from_path_names, attributes.unix_mode);
        }
        let source_attributes = &pending_rename.source_attributes;
        let has_same_content = attributes.file_length_bytes == source_attributes.file_length_bytes
            && attributes.modified_time_unix_ns == source_attributes.modified_time_unix_ns;
        let replaced_version = &source_attributes.file_version;
        let new_version = if has_same_content {
            &attributes.file_version
        } else {
            replaced_version
        };
        let base_replacement = BaseReplacement {
            replaced_version,
            new_version,
            new_unix_mode: attributes.unix_mode,
        };
        let _path_guards = self.spool.lock_all_path_guards();
        self.move_cached_edit_bases(pending_rename, replaced_version, new_version);
        {
            let mut kept = lock(&self.kept_entries);
            if kept.can_apply(
                &pending_rename.from_path_names,
                connection_generation,
                started,
            ) {
                kept.remove_entry(&pending_rename.from_path_names);
                kept.remove_entry(&pending_rename.to_path_names);
                kept.store_entry_attributes(&pending_rename.to_path_names, attributes.clone());
            }
        }
        self.spool
            .rename_subtree(
                &pending_rename.from_path_names,
                &pending_rename.to_path_names,
                &base_replacement,
                &pending_rename.replaced_spool_file_numbers,
            )
            .map_err(SessionFolderError::StateFolder)?;
        self.outbox
            .apply_reserved_rename(
                outbox_reservation,
                &pending_rename.from_path_names,
                &pending_rename.to_path_names,
                &base_replacement,
                &pending_rename.replaced_outbox_entry_numbers,
            )
            .map_err(outbox_error_to_session)?;
        self.local_store
            .rename_subtree(
                &pending_rename.from_path_names,
                &pending_rename.to_path_names,
            )
            .map_err(local_store_error_to_session)?;
        self.move_entry_id(
            pending_rename.entry_id,
            pending_rename.new_parent_entry_id,
            &pending_rename.new_entry_name,
            pending_rename.replaced_entry_id,
        )
    }

    /// Move the cached blocks that each edit under the source of
    /// `pending_rename` started from to the edit's new path. The blocks of the
    /// source itself move from `replaced_version` to `new_version`.
    fn move_cached_edit_bases(
        &self,
        pending_rename: &PendingRename,
        replaced_version: &str,
        new_version: &str,
    ) {
        let from_path_names = &pending_rename.from_path_names;
        let mut edited_paths: BTreeSet<Vec<String>> = self
            .spool
            .list_paths_under(from_path_names)
            .into_iter()
            .collect();
        edited_paths.extend(
            self.outbox
                .list_entries()
                .into_iter()
                .map(|outbox_entry| outbox_entry.path_names)
                .filter(|edited_path| edited_path.starts_with(from_path_names)),
        );
        for edited_path in &edited_paths {
            let Some(edit) = self.describe_local_edits(edited_path) else {
                continue;
            };
            let is_renamed_file = edited_path == from_path_names;
            let moved_base_version = if is_renamed_file && edit.base_version == replaced_version {
                new_version
            } else {
                &edit.base_version
            };
            self.move_cached_blocks(
                &DeskFileVersion {
                    path_names: edited_path,
                    file_version: &edit.base_version,
                    file_length_bytes: edit.base_file_length_bytes,
                },
                &DeskFileVersion {
                    path_names: &map_path_under(
                        edited_path,
                        from_path_names,
                        &pending_rename.to_path_names,
                    ),
                    file_version: moved_base_version,
                    file_length_bytes: edit.base_file_length_bytes,
                },
                None,
            );
        }
    }

    /// Move `entry_id` in the id table, remove a replaced id with its
    /// descendants, delete their exclusive-create verifiers, and persist
    /// the lines.
    fn move_entry_id(
        &self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
        replaced_entry_id: Option<u64>,
    ) -> Result<(), SessionFolderError> {
        self.check_id_state()?;
        let mut writer = lock(&self.id_append_lock);
        let removed_entry_ids = {
            let mut table = lock(&self.id_table);
            if table.find_entry_id(new_parent_entry_id, new_entry_name) == Some(entry_id) {
                return Ok(());
            }
            let mut removed_entry_ids = match replaced_entry_id {
                Some(replaced) if replaced != entry_id => table.remove_entry_subtree(replaced),
                _ => Vec::new(),
            };
            let Some(standing_replaced_entry_ids) =
                table.move_entry_id(entry_id, new_parent_entry_id, new_entry_name)
            else {
                return Err(SessionFolderError::StaleEntryId);
            };
            removed_entry_ids.extend(standing_replaced_entry_ids);
            removed_entry_ids
        };
        for removed_entry_id in removed_entry_ids {
            self.remove_exclusive_create_verifier(removed_entry_id);
        }
        self.persist_pending_id_lines_locked(&mut writer)
    }

    /// Restore the id table from the durable file after a failed id write.
    fn restore_id_table_after_write_failure(&self) -> Result<(), SessionFolderError> {
        match IdTable::open(&self.ids_file_path) {
            Ok(durable_table) => {
                *lock(&self.id_table) = durable_table;
                Ok(())
            }
            Err(restore_error) => {
                let detail = format!(
                    "the id table could not be restored after append and rewrite failures: {restore_error}"
                );
                tracing::error!("{detail}");
                *lock(&self.id_state_error) = Some(detail.clone());
                Err(SessionFolderError::StateFolder(io::Error::other(detail)))
            }
        }
    }

    /// Append `lines` through `writer` and compact when the file grows past
    /// its limit. Restores the id table and keeps the previous writer when
    /// the id file cannot be written.
    fn write_id_lines(
        &self,
        writer: &mut Option<std::fs::File>,
        lines: Vec<String>,
    ) -> Result<(), SessionFolderError> {
        if writer.is_none() {
            match id_table::open_append_file(&self.ids_file_path) {
                Ok(append_file) => *writer = Some(append_file),
                Err(open_error) => {
                    self.restore_id_table_after_write_failure()?;
                    return Err(SessionFolderError::StateFolder(open_error));
                }
            }
        }
        let append_file = writer.as_mut().expect("the id append file is open");
        let append_result = append_file
            .write_all(lines.concat().as_bytes())
            .and_then(|()| append_file.sync_data());
        let mut table = lock(&self.id_table);
        let needs_rewrite = append_result.is_ok() && table.note_lines_appended(lines.len());
        if append_result.is_ok() && !needs_rewrite {
            return Ok(());
        }
        let (snapshot, line_count) = table.render_rewrite_text();
        drop(table);
        let previous_writer = writer.take();
        let rewrite_result = id_table::write_rewritten_ids_file(&self.ids_file_path, &snapshot);
        if rewrite_result.is_ok() {
            lock(&self.id_table).note_rewritten(line_count);
            return Ok(());
        }
        if append_result.is_err() {
            self.restore_id_table_after_write_failure()?;
        }
        if append_result.is_ok() {
            if let Ok(append_file) = id_table::open_append_file(&self.ids_file_path) {
                *writer = Some(append_file);
            }
            return Ok(());
        }
        *writer = previous_writer;
        Err(SessionFolderError::StateFolder(io::Error::other(
            "the id table could not be written",
        )))
    }

    /// Persist queued id lines while the caller holds the id append lock.
    fn persist_pending_id_lines_locked(
        &self,
        writer: &mut Option<std::fs::File>,
    ) -> Result<(), SessionFolderError> {
        let lines = lock(&self.id_table).take_pending_append_lines();
        if lines.is_empty() {
            return Ok(());
        }
        self.write_id_lines(writer, lines)
    }

    /// Resolve `entry_id` to its path names, touching the id and
    /// every ancestor.
    fn check_id_state(&self) -> Result<(), SessionFolderError> {
        match lock(&self.id_state_error).as_deref() {
            Some(error_detail) => Err(SessionFolderError::StateFolder(io::Error::other(
                error_detail.to_owned(),
            ))),
            None => Ok(()),
        }
    }

    /// Resolve `entry_id` to its path names, touching the id and
    /// every ancestor.
    fn resolve_entry_path_names(&self, entry_id: u64) -> Result<Vec<String>, SessionFolderError> {
        self.check_id_state()?;
        let mut id_table = lock(&self.id_table);
        let path_names = id_table.get_path_names(entry_id);
        if path_names.is_some() {
            id_table.touch_entry(entry_id);
        }
        path_names.ok_or(SessionFolderError::StaleEntryId)
    }

    /// Publish an id only after the complete assignment reaches the file.
    fn assign_entry_id(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
    ) -> Result<u64, SessionFolderError> {
        let entry_ids = self.assign_entry_ids(parent_entry_id, &[entry_name.to_string()])?;
        entry_ids
            .first()
            .copied()
            .ok_or(SessionFolderError::StaleEntryId)
    }

    /// Give an id to each folder above the entry `path_names` that has none. A
    /// failure goes to the log at debug level.
    fn assign_parent_folder_id(&self, path_names: &[String]) {
        let folder_path_names = &path_names[..path_names.len().saturating_sub(1)];
        let has_folder_id = lock(&self.id_table)
            .find_entry_id_by_path(folder_path_names)
            .is_some();
        if has_folder_id {
            return;
        }
        let assign_result = folder_path_names
            .iter()
            .try_fold(ROOT_ENTRY_ID, |parent_entry_id, folder_name| {
                self.assign_entry_id(parent_entry_id, folder_name)
            });
        if let Err(assign_error) = assign_result {
            tracing::debug!(%assign_error, "a changed folder got no id");
        }
    }

    fn assign_entry_ids(
        &self,
        parent_entry_id: u64,
        entry_names: &[String],
    ) -> Result<Vec<u64>, SessionFolderError> {
        self.check_id_state()?;
        let mut writer = lock(&self.id_append_lock);
        {
            let mut table = lock(&self.id_table);
            let has_new_entry = entry_names
                .iter()
                .any(|entry_name| table.find_entry_id(parent_entry_id, entry_name).is_none());
            if has_new_entry && !table.can_assign(parent_entry_id) {
                return Err(SessionFolderError::StaleEntryId);
            }
            if !has_new_entry {
                let mut entry_ids = Vec::with_capacity(entry_names.len());
                for entry_name in entry_names {
                    entry_ids.push(table.assign_entry_id(parent_entry_id, entry_name));
                }
                return Ok(entry_ids);
            }
        }
        if writer.is_none() {
            match id_table::open_append_file(&self.ids_file_path) {
                Ok(append_file) => *writer = Some(append_file),
                Err(open_error) => return Err(SessionFolderError::StateFolder(open_error)),
            }
        }
        let (entry_ids, lines) = {
            let mut table = lock(&self.id_table);
            if !table.can_assign(parent_entry_id) {
                return Err(SessionFolderError::StaleEntryId);
            }
            let mut entry_ids = Vec::with_capacity(entry_names.len());
            for entry_name in entry_names {
                entry_ids.push(table.assign_entry_id(parent_entry_id, entry_name));
            }
            (entry_ids, table.take_pending_append_lines())
        };
        if !lines.is_empty() {
            self.write_id_lines(&mut writer, lines)?;
        }
        Ok(entry_ids)
    }

    fn exclusive_create_verifier_path(&self, entry_id: u64) -> PathBuf {
        self.state_folder_path
            .join("nfs-create-verifiers")
            .join(entry_id.to_string())
    }

    /// Remove the stored EXCLUSIVE create verifier of `entry_id`.
    fn remove_exclusive_create_verifier(&self, entry_id: u64) {
        let _ = std::fs::remove_file(self.exclusive_create_verifier_path(entry_id));
    }

    /// Remember that a rename moved a program of mode `unix_mode` away from the
    /// name `path_names`, for [`MOVED_PROGRAM_DURATION`].
    fn note_moved_program(&self, path_names: &[String], unix_mode: u32) {
        let mut moved_programs = lock(&self.moved_programs);
        moved_programs.retain(|moved_program| {
            moved_program.path_names != path_names
                && moved_program.moved_at.elapsed() < MOVED_PROGRAM_DURATION
        });
        if moved_programs.len() == MAX_MOVED_PROGRAM_COUNT {
            moved_programs.pop_front();
        }
        moved_programs.push_back(MovedProgram {
            path_names: path_names.to_vec(),
            unix_mode,
            moved_at: Instant::now(),
        });
    }

    /// Move the edits of the file `path_names` that started from
    /// `replaced_version` to the version of `new_attributes`, which holds the same
    /// bytes, and move the cached blocks with them. The caller holds the path
    /// guard.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when an edit cannot be stored.
    fn move_edits_to_version(
        &self,
        path_names: &[String],
        replaced_version: &str,
        new_attributes: &FileServiceAttributes,
    ) -> Result<(), SessionFolderError> {
        let new_version = new_attributes.file_version.as_str();
        let base_replacement = BaseReplacement {
            replaced_version,
            new_version,
            new_unix_mode: new_attributes.unix_mode,
        };
        self.spool
            .replace_base_version(path_names, &base_replacement)
            .map_err(SessionFolderError::StateFolder)?;
        self.outbox
            .replace_base_version(path_names, &base_replacement)
            .map_err(outbox_error_to_session)?;
        let Some(moved_edit) = self
            .describe_local_edits(path_names)
            .filter(|edit| edit.base_version == new_version)
        else {
            return Ok(());
        };
        let build_file_version = |file_version| DeskFileVersion {
            path_names,
            file_version,
            file_length_bytes: moved_edit.base_file_length_bytes,
        };
        self.move_cached_blocks(
            &build_file_version(replaced_version),
            &build_file_version(new_version),
            None,
        );
        Ok(())
    }

    /// The caller holds the path guard. The spool sets the visible length.
    /// The oldest pending edit identifies the bytes to read from desk.
    fn describe_local_edits(&self, path: &[String]) -> Option<SpoolDescription> {
        let spooled = self.spool.describe(path);
        let Some(queued) = self.outbox.entry_meta_for_path(path) else {
            return spooled;
        };
        Some(SpoolDescription {
            base_version: queued.base_version,
            base_file_length_bytes: queued.base_file_length_bytes,
            base_unix_mode: queued.base_unix_mode,
            logical_length_bytes: spooled
                .map_or(queued.file_length_bytes, |edit| edit.logical_length_bytes),
        })
    }
}

/// The attributes of the entry `path_names` on desk, or `None` without one.
fn read_standing_attributes(
    connection: &FileServiceConnection,
    path_names: &[String],
) -> Result<Option<FileServiceAttributes>, FileServiceCallError> {
    match connection.read_entry_attributes(path_names) {
        Ok(answer) => Ok(Some(answer.attributes)),
        Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => Ok(None),
        Err(call_error) => Err(call_error),
    }
}

impl SessionFolder {
    /// The path of the entry `entry_id` with its guard. While the guard stands,
    /// the entry keeps that path and does not go. Waits for a delete of the
    /// entry, and for a rename over it.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and the errors of
    /// [`SharedSessionFolder::wait_for_changes`].
    fn lock_present_path(
        &self,
        entry_id: u64,
        call_start: Instant,
    ) -> Result<(Vec<String>, MutexGuard<'_, ()>), SessionFolderError> {
        loop {
            let path_names = self.shared.resolve_entry_path_names(entry_id)?;
            self.shared
                .wait_for_changes(|change| change.is_ending_entry(&path_names), call_start)?;
            let path_guard = self.shared.spool.path_guard(&path_names);
            let is_present_path = lock(&self.shared.id_table)
                .get_path_names(entry_id)
                .as_ref()
                == Some(&path_names)
                && !self
                    .shared
                    .running_changes
                    .has_change(|change| change.is_ending_entry(&path_names));
            if is_present_path {
                return Ok((path_names, path_guard));
            }
        }
    }

    /// Edit the file `entry_id`: with `edit_local_file` when it is a file of the
    /// viewer's own, and with `edit_spool` otherwise, which takes the path, the
    /// base version, the base length and the base mode of the edit. The base is
    /// selected and the edit committed under one path guard. A desk lookup runs
    /// without the guard and must still be current on return.
    fn edit_file(
        &self,
        entry_id: u64,
        edit_local_file: impl FnOnce(&[String]) -> Result<(), LocalStoreError>,
        edit_spool: impl FnOnce(&[String], &str, u64, Option<u32>) -> Result<(), SessionFolderError>,
    ) -> Result<(), SessionFolderError> {
        let call_start = Instant::now();
        let mut desk_base: Option<(u64, Vec<String>, FileServiceAttributes)> = None;
        loop {
            let (path_names, path_guard) = self.lock_present_path(entry_id, call_start)?;
            if self.shared.local_store.lookup(&path_names).is_some() {
                return edit_local_file(&path_names).map_err(local_store_error_to_session);
            }
            if let Some(spooled) = self.shared.spool.describe(&path_names) {
                return edit_spool(
                    &path_names,
                    &spooled.base_version,
                    spooled.base_file_length_bytes,
                    spooled.base_unix_mode,
                );
            }
            if let Some(queued) = self.shared.outbox.entry_meta_for_path(&path_names) {
                return edit_spool(
                    &path_names,
                    &queued.base_version,
                    queued.file_length_bytes,
                    queued.base_unix_mode,
                );
            }
            if let Some((started, read_path_names, attributes)) = desk_base.take() {
                let is_current = read_path_names == path_names
                    && lock(&self.shared.kept_entries).is_path_unchanged(&path_names, started);
                if is_current {
                    return edit_spool(
                        &path_names,
                        &attributes.file_version,
                        attributes.file_length_bytes,
                        Some(attributes.unix_mode),
                    );
                }
            }
            drop(path_guard);
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            desk_base = Some(
                self.read_at_present_path(entry_id, call_start, |path_names| {
                    let started = lock(&self.shared.kept_entries).read_stamp();
                    let (_, attributes) = self.read_path_attributes(path_names, call_start)?;
                    Ok((started, path_names.to_vec(), attributes))
                })?,
            );
            let is_regular_file = desk_base.as_ref().is_some_and(|(_, _, attributes)| {
                attributes.entry_kind == FileEntryKind::RegularFile
            });
            if !is_regular_file {
                return Err(SessionFolderError::Refused(
                    FileServiceRefusal::NotRegularFile,
                ));
            }
        }
    }

    fn read_path_attributes(
        &self,
        path: &[String],
        call_start: Instant,
    ) -> Result<(String, FileServiceAttributes), SessionFolderError> {
        let name = path.last().cloned().unwrap_or_default();
        if let Some(local_attributes) = self.shared.local_store.lookup(path) {
            return Ok((name, local_attributes));
        }
        if path
            .last()
            .is_some_and(|last_name| is_viewer_own_name(last_name))
        {
            return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
        }
        loop {
            if let Some(refusal) = self.shared.grant_refusal_error() {
                return Err(refusal);
            }
            if path.is_empty() && self.shared.is_drive_root_kind() {
                return Ok((name, synthetic_drive_root_attributes()));
            }
            {
                let is_root = self.shared.is_root_path(path);
                let mut kept = lock(&self.shared.kept_entries);
                let plan = if is_root {
                    kept.plan_read_root_attributes(path)
                } else {
                    kept.plan_read_entry_attributes(path)
                };
                drop(kept);
                match plan {
                    KeptEntryPlan::Answered(attributes) => return Ok((name, attributes)),
                    KeptEntryPlan::NotFound => {
                        return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
                    }
                    KeptEntryPlan::ListParentFolder => {
                        self.list_folder_on_miss(&path[..path.len() - 1], call_start)?;
                        continue;
                    }
                    KeptEntryPlan::AskDesk => {}
                }
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            if path.is_empty() && self.shared.is_drive_root_kind() {
                return Ok((name, synthetic_drive_root_attributes()));
            }
            let started = lock(&self.shared.kept_entries).read_stamp();
            let answer = connection
                .read_entry_state_until(path, call_start + UNREACHABLE_READ_WAIT_DURATION);
            match answer {
                Ok(answer) => {
                    let (stored_path, attributes) = match answer.entry_attributes_answer {
                        Some(entry_attributes_answer) => (
                            stored_entry_path_names(path, &entry_attributes_answer.entry_name),
                            Some(entry_attributes_answer.attributes),
                        ),
                        None => (path.to_vec(), None),
                    };
                    koshi_ipc::file_service::validate_path_names(&stored_path, false)
                        .map_err(SessionFolderError::Refused)?;
                    let is_root = self.shared.is_root_path(&stored_path);
                    let mut kept = lock(&self.shared.kept_entries);
                    let settled_attributes = if is_root {
                        Some(kept.settle_root_answer(
                            &stored_path,
                            &answer.parent_folder,
                            connection_generation,
                            started,
                        ))
                    } else {
                        kept.settle_entry_answer(
                            &stored_path,
                            attributes,
                            &answer.parent_folder,
                            connection_generation,
                            started,
                        )
                    };
                    drop(kept);
                    let stored_name = stored_path.last().cloned().unwrap_or_default();
                    return match settled_attributes {
                        Some(attributes) => Ok((stored_name, attributes)),
                        None => Err(SessionFolderError::Refused(FileServiceRefusal::NotFound)),
                    };
                }
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Ask desk for the whole folder at `folder_path_names` once, and keep the
    /// answer. Desk is asked for each missing name by itself in a folder that it
    /// refuses to list.
    ///
    /// # Errors
    /// The connection errors of the module rules.
    fn list_folder_on_miss(
        &self,
        folder_path_names: &[String],
        call_start: Instant,
    ) -> Result<(), SessionFolderError> {
        let LiveConnection {
            connection,
            connection_generation,
        } = self.shared.ensure_live_connection(call_start)?;
        let started = lock(&self.shared.kept_entries).read_stamp();
        let answer = connection.list_folder_until(
            folder_path_names,
            self.shared.is_drive_root_kind(),
            Some(MAX_LISTED_ENTRY_COUNT_ON_MISS),
            call_start + UNREACHABLE_READ_WAIT_DURATION,
        );
        match answer {
            Ok(listed_folders) => {
                lock(&self.shared.kept_entries).store_listing_answer(
                    &listed_folders,
                    connection_generation,
                    started,
                );
                Ok(())
            }
            Err(FileServiceCallError::Refused(_)) => {
                lock(&self.shared.kept_entries).note_listing_on_miss_refused(folder_path_names);
                Ok(())
            }
            Err(call_error) => self
                .shared
                .handle_call_error(call_error, connection_generation, &connection)
                .map_or(Ok(()), Err),
        }
    }

    /// Build the drive-machine root listing: one `ReadAttributes`
    fn drive_root_listing(&self, call_start: Instant) -> Result<FolderListing, SessionFolderError> {
        loop {
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
            let deadline = call_start + UNREACHABLE_READ_WAIT_DURATION;
            let drive_path_name_lists = match connection.list_root_path_name_lists_until(deadline) {
                Ok(roots) => roots,
                Err(call_error) => {
                    if let Some(session_error) = self.shared.handle_call_error(
                        call_error,
                        connection_generation,
                        &connection,
                    ) {
                        return Err(session_error);
                    }
                    continue;
                }
            };
            let mut attributes_by_drive_name = HashMap::new();
            let mut has_call_ended = false;
            for drive_path_names in &drive_path_name_lists {
                match connection.read_entry_attributes_until(drive_path_names, deadline) {
                    Ok(attributes_answer) => {
                        let drive_name = drive_path_names.first().cloned().unwrap_or_default();
                        attributes_by_drive_name.insert(drive_name, attributes_answer.attributes);
                    }
                    Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                        continue;
                    }
                    Err(call_error) => {
                        if let Some(session_error) = self.shared.handle_call_error(
                            call_error,
                            connection_generation,
                            &connection,
                        ) {
                            return Err(session_error);
                        }
                        has_call_ended = true;
                        break;
                    }
                }
            }
            if has_call_ended {
                continue;
            }
            let present_drive_lists: Vec<Vec<String>> = drive_path_name_lists
                .iter()
                .filter(|drive_path_names| {
                    drive_path_names
                        .first()
                        .is_some_and(|drive_name| attributes_by_drive_name.contains_key(drive_name))
                })
                .cloned()
                .collect();
            let Some(folder_listing) =
                build_drive_root_listing(&present_drive_lists, &attributes_by_drive_name)
            else {
                return Err(SessionFolderError::Unreachable);
            };
            lock(&self.shared.kept_entries).store_listing_answer(
                &[ListedFolder {
                    folder_path_names: Vec::new(),
                    entries: folder_listing.entries.clone(),
                    unrepresentable_entry_names: Vec::new(),
                    folder: FolderWatchState {
                        folder_attributes: synthetic_drive_root_attributes(),
                        change_watch_number: None,
                    },
                }],
                connection_generation,
                started,
            );
            return Ok(self.present_listing(&[], folder_listing));
        }
    }

    /// Present the pending length and the viewer's permission bits.
    fn present_attributes(
        &self,
        path_names: &[String],
        mut attributes: FileServiceAttributes,
    ) -> FileServiceAttributes {
        let _path_guard = self.shared.spool.path_guard(path_names);
        if let Some(edit) = self.shared.describe_local_edits(path_names) {
            attributes.file_length_bytes = edit.logical_length_bytes;
        }
        if attributes.entry_kind == FileEntryKind::RegularFile {
            attributes.unix_mode &= !0o111;
        }
        if attributes.entry_kind == FileEntryKind::Directory {
            lock(&self.shared.kept_entries).mark_folder_time(path_names, &mut attributes);
        }
        attributes
    }

    /// Present a folder listing with the viewer's own files merged in.
    fn present_listing(
        &self,
        folder_path_names: &[String],
        listing: FolderListing,
    ) -> FolderListing {
        let mut entries: Vec<FileServiceEntry> = listing
            .entries
            .into_iter()
            .filter(|folder_entry| !is_viewer_own_name(&folder_entry.entry_name))
            .map(|mut folder_entry| {
                let mut entry_path = folder_path_names.to_vec();
                entry_path.push(folder_entry.entry_name.clone());
                folder_entry.attributes =
                    self.present_attributes(&entry_path, folder_entry.attributes);
                folder_entry
            })
            .collect();
        for mut local_entry in self.shared.local_store.list_children(folder_path_names) {
            let mut entry_path = folder_path_names.to_vec();
            entry_path.push(local_entry.entry_name.clone());
            local_entry.attributes = self.present_attributes(&entry_path, local_entry.attributes);
            entries.push(local_entry);
        }
        entries.sort_by(|left, right| left.entry_name.as_bytes().cmp(right.entry_name.as_bytes()));
        FolderListing {
            entries,
            unrepresentable_entry_names: listing.unrepresentable_entry_names,
        }
    }

    /// Each attempt reads base blocks from exactly one file version.
    /// Bytes covered by local edits use the edits and skip the base
    /// block read. A file that keeps changing on desk and has no local edit
    /// is read by one call at the version it then has.
    fn read_path_range_at(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        byte_count: u64,
        output_bytes: &mut Vec<u8>,
        call_start: Instant,
    ) -> Result<(), SessionFolderError> {
        const MAX_ONE_VERSION_ATTEMPT_COUNT: u32 = 2;
        let original_length = output_bytes.len();
        if self.shared.local_store.lookup(path_names).is_some() {
            self.shared
                .local_store
                .read(
                    path_names,
                    start_offset_byte_count,
                    byte_count,
                    output_bytes,
                )
                .map_err(local_store_error_to_session)?;
            return Ok(());
        }
        let mut attempt_count = 0;
        'attempt: loop {
            attempt_count += 1;
            output_bytes.truncate(original_length);
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let mut covered_ranges: Vec<std::ops::Range<u64>> = Vec::new();
            let local_edits_from_guard = {
                let _path_guard = self.shared.spool.path_guard(path_names);
                match self.shared.describe_local_edits(path_names) {
                    Some(edit) => {
                        let end_byte_count = start_offset_byte_count
                            .saturating_add(byte_count)
                            .min(edit.logical_length_bytes);
                        if start_offset_byte_count < end_byte_count {
                            self.shared.outbox.append_covered_ranges(
                                path_names,
                                start_offset_byte_count,
                                end_byte_count,
                                &mut covered_ranges,
                            );
                            self.shared.spool.append_covered_ranges(
                                path_names,
                                start_offset_byte_count,
                                end_byte_count,
                                &mut covered_ranges,
                            );
                        }
                        Some((edit, end_byte_count))
                    }
                    None => None,
                }
            };
            let (edits, base_length, base_version, logical_length) = match local_edits_from_guard {
                Some((edit, end_byte_count)) => {
                    if start_offset_byte_count >= end_byte_count {
                        return Ok(());
                    }
                    let base_length = edit.base_file_length_bytes;
                    let base_version = edit.base_version.clone();
                    let logical_length = edit.logical_length_bytes;
                    (Some(edit), base_length, base_version, logical_length)
                }
                None if attempt_count > MAX_ONE_VERSION_ATTEMPT_COUNT => {
                    return self.read_present_range(
                        path_names,
                        start_offset_byte_count,
                        byte_count,
                        output_bytes,
                        call_start,
                    );
                }
                None => {
                    let started = lock(&self.shared.kept_entries).read_stamp();
                    let (_, attributes) = self.read_path_attributes(path_names, call_start)?;
                    if attributes.entry_kind != FileEntryKind::RegularFile {
                        return Err(SessionFolderError::Refused(
                            FileServiceRefusal::NotRegularFile,
                        ));
                    }
                    let edits_appeared = {
                        let _path_guard = self.shared.spool.path_guard(path_names);
                        if !lock(&self.shared.kept_entries).is_path_unchanged(path_names, started) {
                            continue 'attempt;
                        }
                        self.shared.describe_local_edits(path_names).is_some()
                    };
                    if edits_appeared {
                        continue 'attempt;
                    }
                    let base_length = attributes.file_length_bytes;
                    let base_version = attributes.file_version;
                    let logical_length = attributes.file_length_bytes;
                    (None, base_length, base_version, logical_length)
                }
            };
            let end_byte = start_offset_byte_count
                .saturating_add(byte_count)
                .min(logical_length);
            if start_offset_byte_count >= end_byte {
                return Ok(());
            }
            let base_end_byte = end_byte.min(base_length);
            let version = base_version.as_str();
            let merged_covered_ranges = merge_covered_ranges(covered_ranges);
            let desired_byte_count =
                usize::try_from(end_byte - start_offset_byte_count).map_err(|_| {
                    SessionFolderError::StateFolder(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the read range is too large",
                    ))
                })?;
            output_bytes.resize(original_length + desired_byte_count, 0);
            if let (None, true) = (&edits, start_offset_byte_count < base_end_byte) {
                self.shared.start_read_ahead(
                    path_names,
                    version,
                    base_length,
                    start_offset_byte_count / RANGE_CACHE_BLOCK_BYTE_COUNT
                        ..base_end_byte.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT),
                );
            }
            let read_outcome = self.read_version_blocks(
                &FileVersionRange {
                    path_names,
                    file_version: version,
                    file_length_bytes: base_length,
                    byte_range: start_offset_byte_count..base_end_byte,
                },
                &merged_covered_ranges,
                &mut output_bytes[original_length..],
                call_start,
            )?;
            let skipped_ranges = match read_outcome {
                VersionReadOutcome::Read { skipped_ranges } => skipped_ranges,
                VersionReadOutcome::LinkChanged => continue 'attempt,
                VersionReadOutcome::VersionChanged => match &edits {
                    None => continue 'attempt,
                    Some(expected_edits) => {
                        let _path_guard = self.shared.spool.path_guard(path_names);
                        if self.shared.describe_local_edits(path_names).as_ref()
                            == Some(expected_edits)
                        {
                            return Err(SessionFolderError::Refused(FileServiceRefusal::Changed));
                        }
                        continue 'attempt;
                    }
                },
            };
            let skipped_ranges = merge_covered_ranges(skipped_ranges);
            let output_slice =
                &mut output_bytes[original_length..original_length + desired_byte_count];
            if let Some(expected_edits) = edits {
                if !self.overlay_local_edits(
                    path_names,
                    &expected_edits,
                    start_offset_byte_count,
                    end_byte,
                    &skipped_ranges,
                    output_slice,
                )? {
                    continue 'attempt;
                }
            }
            return Ok(());
        }
    }

    /// Write the bytes `version_range` names to the start of `output_slice`,
    /// from the cache, and from desk for each block the cache does not hold. A
    /// block whose wanted bytes all stand in `covered_ranges`, which is sorted
    /// and merged, is not read: its wanted range goes into `skipped_ranges`.
    ///
    /// # Errors
    /// The refused and connection errors of the module rules.
    fn read_version_blocks(
        &self,
        version_range: &FileVersionRange<'_>,
        covered_ranges: &[std::ops::Range<u64>],
        output_slice: &mut [u8],
        call_start: Instant,
    ) -> Result<VersionReadOutcome, SessionFolderError> {
        const MAX_BLOCKS_PER_FETCH: u64 = 16;
        let FileVersionRange {
            path_names,
            file_version,
            file_length_bytes,
            byte_range,
        } = version_range;
        let block_size = RANGE_CACHE_BLOCK_BYTE_COUNT;
        let block_byte_range = |block_index: u64| {
            let block_start = block_index * block_size;
            block_start..(block_start + block_size).min(*file_length_bytes)
        };
        let find_wanted_range = |block_index: u64| {
            let block_range = block_byte_range(block_index);
            block_range.start.max(byte_range.start)..block_range.end.min(byte_range.end)
        };
        let build_fetch_key = |block_index: u64| RangeFetchKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_string(),
            block_index,
        };
        let mut skipped_ranges = Vec::new();
        if byte_range.is_empty() {
            return Ok(VersionReadOutcome::Read { skipped_ranges });
        }
        let mut block_index = byte_range.start / block_size;
        let end_block_index = byte_range.end.div_ceil(block_size);
        while block_index < end_block_index {
            if self.shared.is_closed.load(Ordering::SeqCst)
                || self.shared.is_past_deadline(call_start)
            {
                return Err(SessionFolderError::Unreachable);
            }
            let block_range = block_byte_range(block_index);
            let wanted_range = find_wanted_range(block_index);
            if is_byte_range_covered(covered_ranges, wanted_range.start, wanted_range.end) {
                skipped_ranges.push(wanted_range);
                block_index += 1;
                continue;
            }
            if let Some(block_bytes) = self.shared.range_cache.read_block(
                path_names,
                file_version,
                block_index,
                block_range.end - block_range.start,
            ) {
                copy_block_intersection(
                    output_slice,
                    byte_range.start,
                    &block_bytes,
                    block_range.start,
                    byte_range.start,
                    byte_range.end,
                );
                block_index += 1;
                continue;
            }
            let is_cached_block_unreadable =
                self.shared
                    .range_cache
                    .has_block(path_names, file_version, block_index);
            let mut fetch_keys = Vec::new();
            let mut claims = lock(&self.shared.in_flight_range_fetches);
            for fetch_block_index in
                block_index..end_block_index.min(block_index + MAX_BLOCKS_PER_FETCH)
            {
                let fetch_wanted_range = find_wanted_range(fetch_block_index);
                let fetch_key = build_fetch_key(fetch_block_index);
                if is_byte_range_covered(
                    covered_ranges,
                    fetch_wanted_range.start,
                    fetch_wanted_range.end,
                ) || claims.contains(&fetch_key)
                    || ((fetch_block_index != block_index || !is_cached_block_unreadable)
                        && self.shared.range_cache.has_block(
                            path_names,
                            file_version,
                            fetch_block_index,
                        ))
                {
                    break;
                }
                claims.insert(fetch_key.clone());
                fetch_keys.push(fetch_key);
            }
            drop(claims);
            if fetch_keys.is_empty() {
                self.wait_for_claimed_block(&build_fetch_key(block_index), call_start);
                continue;
            }
            let last_block_range = block_byte_range(block_index + fetch_keys.len() as u64 - 1);
            let fetch_outcome = self.shared.fetch_missing_run(
                &fetch_keys[0],
                last_block_range.end - block_range.start,
                call_start,
            );
            self.shared.finish_range_fetch_blocks(&fetch_keys);
            let fetched_bytes = match fetch_outcome? {
                RangeFetchOutcome::Fetched(fetched_bytes) => fetched_bytes,
                RangeFetchOutcome::LinkChanged => return Ok(VersionReadOutcome::LinkChanged),
                RangeFetchOutcome::VersionChanged => return Ok(VersionReadOutcome::VersionChanged),
            };
            copy_block_intersection(
                output_slice,
                byte_range.start,
                &fetched_bytes,
                block_range.start,
                byte_range.start,
                byte_range.end,
            );
            block_index += fetch_keys.len() as u64;
        }
        Ok(VersionReadOutcome::Read { skipped_ranges })
    }

    /// Wait until the call that fetches the block `fetch_key` ends, until the
    /// wait window that began at `call_start` ends at most. A read-ahead call
    /// that still waits for a thread runs on this thread instead. Returns at
    /// once for a block that no call fetches, and in a closed folder.
    fn wait_for_claimed_block(&self, fetch_key: &RangeFetchKey, call_start: Instant) {
        let is_claimed = lock(&self.shared.in_flight_range_fetches).contains(fetch_key);
        if !is_claimed
            || self
                .shared
                .run_waiting_read_ahead_call(fetch_key, call_start)
        {
            return;
        }
        let claims = lock(&self.shared.in_flight_range_fetches);
        if claims.contains(fetch_key) && !self.shared.is_closed.load(Ordering::SeqCst) {
            drop(
                self.shared
                    .in_flight_range_fetches_changed
                    .wait_timeout(claims, self.shared.remaining_wait(call_start))
                    .unwrap_or_else(|poison| poison.into_inner()),
            );
        }
    }

    /// Append the wanted bytes of the file at `path_names` to `output_bytes`
    /// with one call to desk. Keeps no byte. The file can change during the
    /// call: the bytes are then the ones that desk's own disk gave, and a file
    /// that became shorter gives the bytes up to its new end.
    ///
    /// # Errors
    /// The refused and connection errors of the module rules.
    fn read_present_range(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        byte_count: u64,
        output_bytes: &mut Vec<u8>,
        call_start: Instant,
    ) -> Result<(), SessionFolderError> {
        let original_length = output_bytes.len();
        loop {
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            let answer = connection.read_byte_range_until(
                path_names,
                start_offset_byte_count,
                byte_count,
                output_bytes,
                Some(call_start + UNREACHABLE_READ_WAIT_DURATION),
            );
            let call_error = match answer {
                Ok(range_answer) => {
                    output_bytes.truncate(original_length + range_answer.byte_count_read as usize);
                    return Ok(());
                }
                Err(call_error) => call_error,
            };
            output_bytes.truncate(original_length);
            if let Some(session_error) =
                self.shared
                    .handle_call_error(call_error, connection_generation, &connection)
            {
                return Err(session_error);
            }
        }
    }

    /// Overlay the outbox and spool bytes onto `output_slice`, whose first
    /// byte stands at `start_offset_byte_count`. `skipped_ranges` holds the
    /// byte ranges that `read_path_range_at` did not fetch because local
    /// edits covered them. Collects the covered ranges for
    /// `[start_offset_byte_count, end_offset_byte_count)` from the outbox and
    /// the spool again. Returns `false` when the local edit description
    /// differs from `expected_edits` or when a range in `skipped_ranges` is
    /// no longer covered.
    fn overlay_local_edits(
        &self,
        path_names: &[String],
        expected_edits: &SpoolDescription,
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        skipped_ranges: &[std::ops::Range<u64>],
        output_slice: &mut [u8],
    ) -> Result<bool, SessionFolderError> {
        let _path_guard = self.shared.spool.path_guard(path_names);
        if self.shared.describe_local_edits(path_names).as_ref() != Some(expected_edits) {
            return Ok(false);
        }
        let mut covered_ranges: Vec<std::ops::Range<u64>> = Vec::new();
        self.shared.outbox.append_covered_ranges(
            path_names,
            start_offset_byte_count,
            end_offset_byte_count,
            &mut covered_ranges,
        );
        self.shared.spool.append_covered_ranges(
            path_names,
            start_offset_byte_count,
            end_offset_byte_count,
            &mut covered_ranges,
        );
        let covered_ranges = merge_covered_ranges(covered_ranges);
        for skipped_range in skipped_ranges {
            if !is_byte_range_covered(&covered_ranges, skipped_range.start, skipped_range.end) {
                return Ok(false);
            }
        }
        self.shared
            .outbox
            .overlay_into(
                path_names,
                start_offset_byte_count,
                end_offset_byte_count,
                output_slice,
            )
            .map_err(SessionFolderError::StateFolder)?;
        self.shared
            .spool
            .overlay_into(
                path_names,
                start_offset_byte_count,
                end_offset_byte_count,
                output_slice,
            )
            .map_err(SessionFolderError::StateFolder)?;
        Ok(true)
    }
}

/// The ids of one rename: the entry that moves, the folder that takes it, and
/// the entry that it replaces.
#[derive(Clone, Copy)]
struct RenameIds {
    entry_id: u64,
    new_parent_entry_id: u64,
    replaced_entry_id: Option<u64>,
}

/// How long a change waits for the changes before it.
#[derive(Clone, Copy)]
struct ChangeTurn {
    wait_deadline: Instant,
    /// Whether the caller set the limit of the wait.
    is_limited_by_caller: bool,
}

impl ChangeTurn {
    /// A wait of `send_wait_limit`, and of [`UNREACHABLE_READ_WAIT_DURATION`] at
    /// most.
    fn from_wait_limit(send_wait_limit: Option<Duration>) -> Self {
        let turn_wait_limit = send_wait_limit
            .unwrap_or(UNREACHABLE_READ_WAIT_DURATION)
            .min(UNREACHABLE_READ_WAIT_DURATION);
        ChangeTurn {
            wait_deadline: Instant::now() + turn_wait_limit,
            is_limited_by_caller: send_wait_limit.is_some(),
        }
    }
}

/// One version of a file on desk.
#[derive(Clone, Copy)]
struct DeskFileVersion<'a> {
    path_names: &'a [String],
    file_version: &'a str,
    /// The length of the file at `file_version`.
    file_length_bytes: u64,
}

impl DeskFileVersion<'_> {
    /// How many bytes the block `block_index` holds: 0 past the end.
    fn compute_block_byte_count(&self, block_index: u64) -> u64 {
        self.file_length_bytes
            .saturating_sub(block_index * RANGE_CACHE_BLOCK_BYTE_COUNT)
            .min(RANGE_CACHE_BLOCK_BYTE_COUNT)
    }
}

/// Bytes of one version of a file on desk.
struct FileVersionRange<'a> {
    path_names: &'a [String],
    file_version: &'a str,
    /// The length of the file at `file_version`.
    file_length_bytes: u64,
    /// The wanted bytes. It ends at `file_length_bytes` at the latest.
    byte_range: std::ops::Range<u64>,
}

/// How a read of one version of a file ended.
#[derive(Debug, PartialEq, Eq)]
enum VersionReadOutcome {
    /// Every wanted byte outside `skipped_ranges` is read.
    Read {
        /// The ranges that the covered ranges of the caller hold.
        skipped_ranges: Vec<std::ops::Range<u64>>,
    },
    /// The connection generation or the path stamp changed.
    LinkChanged,
    /// Desk has another version of the file.
    VersionChanged,
}

/// The outcome of one range fetch from desk.
#[derive(Debug, PartialEq, Eq)]
enum RangeFetchOutcome {
    /// Desk answered the whole range under the expected version.
    Fetched(Vec<u8>),
    /// The connection generation or the path stamp changed.
    LinkChanged,
    /// Desk answered a different file version or an incomplete range.
    VersionChanged,
}

/// Sort covered ranges by start offset and merge overlapping or
/// adjacent ranges.
fn merge_covered_ranges(
    mut covered_ranges: Vec<std::ops::Range<u64>>,
) -> Vec<std::ops::Range<u64>> {
    covered_ranges.sort_by_key(|range| range.start);
    let mut merged_ranges: Vec<std::ops::Range<u64>> = Vec::new();
    for range in covered_ranges {
        if let Some(last_range) = merged_ranges.last_mut() {
            if range.start <= last_range.end {
                last_range.end = last_range.end.max(range.end);
                continue;
            }
        }
        merged_ranges.push(range);
    }
    merged_ranges
}

/// The index of each cache block of the file of `snapshot` whose every byte
/// `snapshot` holds.
fn list_covered_blocks(snapshot: &LogSnapshot) -> BTreeSet<u64> {
    let file_length_bytes = snapshot.file_length_bytes;
    let mut covered_blocks = BTreeSet::new();
    for written_range in snapshot.written_ranges() {
        let range_start = written_range.start_offset_byte_count;
        let range_end = range_start + written_range.byte_count;
        let first_block_index = range_start.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT);
        let end_block_index = if range_end >= file_length_bytes {
            file_length_bytes.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT)
        } else {
            range_end / RANGE_CACHE_BLOCK_BYTE_COUNT
        };
        covered_blocks.extend(first_block_index..end_block_index);
    }
    covered_blocks
}

/// Whether every byte of `[start_offset_byte_count, end_offset_byte_count)`
/// stands inside one sorted covered range.
fn is_byte_range_covered(
    covered_ranges: &[std::ops::Range<u64>],
    start_offset_byte_count: u64,
    end_offset_byte_count: u64,
) -> bool {
    if start_offset_byte_count >= end_offset_byte_count {
        return false;
    }
    let candidate_index =
        covered_ranges.partition_point(|range| range.end <= start_offset_byte_count);
    covered_ranges.get(candidate_index).is_some_and(|range| {
        range.start <= start_offset_byte_count && end_offset_byte_count <= range.end
    })
}

/// Copy the intersection of one block-aligned byte slice with the
/// wanted interval into `output_slice`, whose first byte stands at
/// `read_start_offset_byte_count`.
fn copy_block_intersection(
    output_slice: &mut [u8],
    read_start_offset_byte_count: u64,
    aligned_bytes: &[u8],
    aligned_start_offset_byte_count: u64,
    interval_start_offset_byte_count: u64,
    interval_end_offset_byte_count: u64,
) {
    let overlap_start_offset_byte_count =
        aligned_start_offset_byte_count.max(interval_start_offset_byte_count);
    let overlap_end_offset_byte_count = aligned_start_offset_byte_count
        .saturating_add(aligned_bytes.len() as u64)
        .min(interval_end_offset_byte_count);
    if overlap_start_offset_byte_count >= overlap_end_offset_byte_count {
        return;
    }
    let source_start = (overlap_start_offset_byte_count - aligned_start_offset_byte_count) as usize;
    let source_end = (overlap_end_offset_byte_count - aligned_start_offset_byte_count) as usize;
    let output_start = (overlap_start_offset_byte_count - read_start_offset_byte_count) as usize;
    let output_end = (overlap_end_offset_byte_count - read_start_offset_byte_count) as usize;
    output_slice[output_start..output_end]
        .copy_from_slice(&aligned_bytes[source_start..source_end]);
}

/// The mode of a folder an answer to a waiting edit creates. The mode of the
/// folder that is gone is not known.
const NEW_FOLDER_UNIX_MODE: u32 = 0o700;

/// The mode of a file an answer to a waiting edit creates, for an edit of a
/// file with `base_unix_mode`: its permission bits, and the owner's read and
/// write bits. `None` gives `0o600`, and `0o4755` gives `0o755`.
fn compute_new_file_mode(base_unix_mode: Option<u32>) -> u32 {
    base_unix_mode.unwrap_or(0) & 0o777 | 0o600
}

/// Each of `outbox_entries` as a terminal takes it. `copy_label` goes into the
/// file name of the copy a `ChangedOnServer` edit offers.
pub fn build_waiting_edits(
    outbox_entries: Vec<OutboxEntrySummary>,
    copy_label: &str,
) -> Vec<WaitingEdit> {
    outbox_entries
        .into_iter()
        .map(|outbox_entry| WaitingEdit {
            entry_number: outbox_entry.entry_number,
            edit_revision: outbox_entry.revision,
            edit_state: build_waiting_edit_state(&outbox_entry, copy_label),
            path_names: outbox_entry.path_names,
        })
        .collect()
}

/// What `outbox_entry` waits for, as a terminal takes it.
fn build_waiting_edit_state(
    outbox_entry: &OutboxEntrySummary,
    copy_label: &str,
) -> WaitingEditState {
    match &outbox_entry.outbox_state {
        OutboxEntryState::WaitingToSend => WaitingEditState::WaitingToSend,
        OutboxEntryState::NeedsChoice => WaitingEditState::NeedsChoice,
        OutboxEntryState::ChangedOnDesk => WaitingEditState::ChangedOnServer {
            copy_file_name: format_copy_file_name(
                outbox_entry.path_names.last().map_or("", String::as_str),
                copy_label,
                1,
            ),
        },
        OutboxEntryState::GoneFromDesk => WaitingEditState::GoneFromServer,
        OutboxEntryState::Refused { refusal_reason } => WaitingEditState::Refused {
            reason_text: refusal_reason.describe().to_string(),
            can_send_again: refusal_reason.can_succeed_when_sent_again(),
        },
        OutboxEntryState::Unreadable { reason_text } => WaitingEditState::Unreadable {
            reason_text: reason_text.clone(),
        },
    }
}

/// The file name of copy number `copy_number` of `file_name`, counted from 1:
/// `report.pdf` with `laptop` gives `report (laptop).pdf`, then
/// `report (laptop 2).pdf`. A long name is shortened as [`format_marked_name`]
/// states.
fn format_copy_file_name(file_name: &str, copy_label: &str, copy_number: u32) -> String {
    match copy_number {
        1 => format_marked_name(file_name, copy_label),
        _ => format_marked_name(file_name, &format!("{copy_label} {copy_number}")),
    }
}

/// Create an empty file in `download_directory`, and that folder when it is
/// missing, under the first name of [`format_copy_name`] that is free. On Unix
/// the file has mode `0600`. Gives its path with the open file.
fn create_kept_file(
    download_directory: &Path,
    file_name: &str,
) -> io::Result<(PathBuf, std::fs::File)> {
    std::fs::create_dir_all(download_directory)?;
    let mut create_options = std::fs::OpenOptions::new();
    create_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create_options.mode(0o600);
    }
    let mut copy_number = 1;
    loop {
        let kept_path = download_directory.join(format_copy_name(file_name, copy_number));
        match create_options.open(&kept_path) {
            Ok(kept_file) => return Ok((kept_path, kept_file)),
            Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => {
                copy_number += 1;
            }
            Err(create_error) => return Err(create_error),
        }
    }
}

/// The error of a write to this machine's disk that failed with `write_error`.
fn build_viewer_disk_error(write_error: io::Error) -> SessionFolderError {
    if write_log::is_no_space_error(&write_error) {
        return SessionFolderError::NoSpaceOnViewerDisk;
    }
    SessionFolderError::StateFolder(write_error)
}

/// The ranges of the file of `snapshot` that its edit did not change, in offset
/// order.
fn list_unchanged_ranges(snapshot: &outbox::OutboxSnapshot) -> Vec<std::ops::Range<u64>> {
    let changed_ranges = snapshot
        .finished_write
        .snapshot
        .written_ranges()
        .into_iter()
        .map(|written_range| {
            written_range.start_offset_byte_count
                ..written_range.start_offset_byte_count + written_range.byte_count
        })
        .collect();
    list_uncovered_ranges(changed_ranges, snapshot.finished_write.file_length_bytes)
}

/// The parts of `0..file_length_bytes` that no range of `covered_ranges`
/// holds, in offset order. `covered_ranges` is in offset order without
/// overlaps. `[2..4]` in a file of 6 bytes gives `[0..2, 4..6]`.
fn list_uncovered_ranges(
    covered_ranges: Vec<std::ops::Range<u64>>,
    file_length_bytes: u64,
) -> Vec<std::ops::Range<u64>> {
    let mut uncovered_ranges = Vec::new();
    let mut covered_end = 0;
    for covered_range in covered_ranges {
        if covered_range.start > covered_end {
            uncovered_ranges.push(covered_end..covered_range.start);
        }
        covered_end = covered_range.end;
    }
    if covered_end < file_length_bytes {
        uncovered_ranges.push(covered_end..file_length_bytes);
    }
    uncovered_ranges
}

fn outbox_error_to_session(error: OutboxError) -> SessionFolderError {
    match error {
        OutboxError::NotFound => SessionFolderError::OutboxEntryNotFound,
        OutboxError::WrongState => SessionFolderError::AnswerNotOffered,
        OutboxError::Sending => SessionFolderError::OutboxEntrySending,
        OutboxError::Io(io_error) => SessionFolderError::StateFolder(io_error),
        OutboxError::WriteLog(WriteLogError::NoSpace) => SessionFolderError::NoSpaceOnViewerDisk,
        OutboxError::WriteLog(WriteLogError::Io(io_error)) => {
            SessionFolderError::StateFolder(io_error)
        }
    }
}

fn local_store_error_to_session(error: LocalStoreError) -> SessionFolderError {
    match error {
        LocalStoreError::AlreadyExists => SessionFolderError::Refused(FileServiceRefusal::Exists),
        LocalStoreError::NotFound => SessionFolderError::LocalFileNotFound,
        LocalStoreError::NoSpace => SessionFolderError::NoSpaceOnViewerDisk,
        LocalStoreError::Io(io_error) => SessionFolderError::StateFolder(io_error),
    }
}

fn write_log_error_to_session(error: WriteLogError) -> SessionFolderError {
    match error {
        WriteLogError::NoSpace => SessionFolderError::NoSpaceOnViewerDisk,
        WriteLogError::Io(io_error) => SessionFolderError::StateFolder(io_error),
    }
}

/// The body of the outbox sender thread. Each pass dials desk again when a
/// connection ended since the last pass, then sends every entry that waits to
/// be sent. A dial that desk does not answer ends the pass, and counts as a
/// failed send of every entry that waits.
fn run_outbox_sender(shared: Arc<SharedSessionFolder>) {
    let mut watched_generation = *lock(&shared.sender_wake);
    loop {
        if shared.is_closed.load(Ordering::SeqCst) || shared.is_sender_closed.load(Ordering::SeqCst)
        {
            break;
        }
        if shared.is_redial_due.swap(false, Ordering::SeqCst) {
            if let Err(dial_error) = shared.ensure_live_connection(Instant::now()) {
                tracing::info!("the file service was not dialed again: {dial_error}");
            }
        }
        let mut has_waiting_entry = false;
        let mut last_change_number = 0;
        while let Some((change_ticket, pending_rename)) =
            shared.take_unsettled_rename(last_change_number)
        {
            last_change_number = change_ticket.get_change_number();
            if let Err(settle_error) = shared.settle_rename(change_ticket, pending_rename) {
                tracing::info!("a rename is not settled: {settle_error}");
                if matches!(settle_error, SessionFolderError::Unreachable) {
                    has_waiting_entry = true;
                    break;
                }
            }
        }
        let outbox_entries = shared.outbox.list_entries();
        for outbox_entry in &outbox_entries {
            if shared.is_closed.load(Ordering::SeqCst)
                || shared.is_sender_closed.load(Ordering::SeqCst)
            {
                break;
            }
            if outbox_entry.outbox_state != OutboxEntryState::WaitingToSend {
                continue;
            }
            has_waiting_entry = true;
            if let Err(error) = send_one_outbox_entry(&shared, outbox_entry.entry_number) {
                if !matches!(
                    error,
                    SessionFolderError::Unreachable | SessionFolderError::GrantRefused { .. }
                ) {
                    tracing::warn!("an outbox send stopped: {error}");
                }
                if shared.is_server_unreachable.load(Ordering::SeqCst) {
                    shared.outbox.note_every_send_failed();
                    break;
                }
                shared.outbox.note_failed_send(outbox_entry.entry_number);
            }
        }
        if shared.is_closed.load(Ordering::SeqCst) || shared.is_sender_closed.load(Ordering::SeqCst)
        {
            break;
        }
        let wake_guard = lock(&shared.sender_wake);
        if *wake_guard != watched_generation {
            watched_generation = *wake_guard;
            continue;
        }
        let wake_guard = if has_waiting_entry {
            shared
                .sender_wake_changed
                .wait_timeout_while(wake_guard, Duration::from_millis(500), |generation| {
                    *generation == watched_generation
                        && !shared.is_closed.load(Ordering::SeqCst)
                        && !shared.is_sender_closed.load(Ordering::SeqCst)
                })
                .unwrap_or_else(|poison| poison.into_inner())
                .0
        } else {
            shared
                .sender_wake_changed
                .wait_while(wake_guard, |generation| {
                    *generation == watched_generation
                        && !shared.is_closed.load(Ordering::SeqCst)
                        && !shared.is_sender_closed.load(Ordering::SeqCst)
                })
                .unwrap_or_else(|poison| poison.into_inner())
        };
        watched_generation = *wake_guard;
    }
}

/// Give the reason with which desk refused an earlier save as an error.
fn report_earlier_refusal(
    earlier_refusal_reason: Option<SaveRefusalReason>,
) -> Result<(), SessionFolderError> {
    match earlier_refusal_reason {
        Some(refusal_reason) => Err(SessionFolderError::SaveRefused { refusal_reason }),
        None => Ok(()),
    }
}

fn set_outbox_entry_state_if_revision(
    shared: &Arc<SharedSessionFolder>,
    outbox_claim: outbox::OutboxClaim,
    revision: u64,
    outbox_state: OutboxEntryState,
) -> Result<(), SessionFolderError> {
    shared
        .outbox
        .set_claimed_entry_state_if_revision(outbox_claim, revision, outbox_state)
        .map_err(outbox_error_to_session)?;
    Ok(())
}

/// Take the save of `snapshot`, which gave the file `new_version`. An edit that
/// an app made during the save moves to `new_version`. With
/// `is_saved_over_base`, the save replaced the version that the edit started
/// from, and the cached blocks of that version move too. Without it, desk
/// already held the bytes of the edit in another version of the file, and no
/// block moves.
fn finish_outbox_save(
    shared: &SharedSessionFolder,
    entry_number: u64,
    snapshot: &outbox::OutboxSnapshot,
    new_version: &str,
    is_saved_over_base: bool,
) -> Result<(), SessionFolderError> {
    let path = &snapshot.meta.path_names;
    let _path_guard = shared.spool.path_guard(path);
    lock(&shared.kept_entries).mark_attributes_unknown(path);
    if shared.outbox.entry_path(entry_number).is_none() {
        lock(&shared.change_events).note_saved_edit(path, new_version, false);
        return Ok(());
    }
    shared
        .spool
        .rebase_after_save(path, new_version)
        .map_err(SessionFolderError::StateFolder)?;
    let is_done = shared
        .outbox
        .finish_save(
            entry_number,
            snapshot.revision,
            snapshot.finished_write.file_length_bytes,
            new_version,
        )
        .map_err(outbox_error_to_session)?;
    let has_newer_edit = !is_done || shared.spool.describe(path).is_some();
    if has_newer_edit && is_saved_over_base {
        shared.move_cached_blocks(
            &DeskFileVersion {
                path_names: path,
                file_version: &snapshot.meta.base_version,
                file_length_bytes: snapshot.meta.base_file_length_bytes,
            },
            &DeskFileVersion {
                path_names: path,
                file_version: new_version,
                file_length_bytes: snapshot.finished_write.file_length_bytes,
            },
            Some(&snapshot.finished_write),
        );
    }
    lock(&shared.change_events).note_saved_edit(path, new_version, is_done);
    if is_done {
        shared.send_signal(SessionFolderSignal::EditSaved {
            path_names: path.clone(),
        });
    } else {
        shared.wake_outbox_sender();
    }
    Ok(())
}

fn send_one_outbox_entry(
    shared: &Arc<SharedSessionFolder>,
    entry_number: u64,
) -> Result<(), SessionFolderError> {
    let is_held = shared
        .outbox
        .entry_path(entry_number)
        .is_some_and(|path_names| {
            shared
                .running_changes
                .has_change(|change| change.is_holding_edit(&path_names))
        });
    if is_held {
        return Ok(());
    }
    let send_claim = match shared
        .outbox
        .claim_entry(entry_number, &OutboxEntryState::WaitingToSend)
    {
        Ok(claim) => claim,
        Err(OutboxError::NotFound) | Err(OutboxError::WrongState) | Err(OutboxError::Sending) => {
            return Ok(())
        }
        Err(other) => return Err(outbox_error_to_session(other)),
    };
    let snapshot = shared
        .outbox
        .snapshot(entry_number)
        .map_err(outbox_error_to_session)?;
    if snapshot.meta.outbox_state != OutboxEntryState::WaitingToSend {
        return Ok(());
    }
    let call_start = Instant::now();
    let path_names = snapshot.meta.path_names.clone();
    let desk_attributes = loop {
        if shared.is_closed.load(Ordering::SeqCst) {
            return Err(SessionFolderError::Unreachable);
        }
        if let Some(grant_refusal) = shared.grant_refusal_error() {
            return Err(grant_refusal);
        }
        if shared.is_past_deadline(call_start) {
            return Err(SessionFolderError::Unreachable);
        }
        let LiveConnection {
            connection,
            connection_generation,
        } = shared.ensure_live_connection(call_start)?;
        let started = lock(&shared.kept_entries).read_stamp();
        let answer = connection
            .read_entry_attributes_until(&path_names, call_start + UNREACHABLE_READ_WAIT_DURATION);
        let mut kept = lock(&shared.kept_entries);
        if !kept.can_apply(&path_names, connection_generation, started) {
            drop(kept);
            continue;
        }
        match answer {
            Ok(answer) => {
                kept.store_entry_attributes(&path_names, answer.attributes.clone());
                drop(kept);
                break Some(answer.attributes);
            }
            Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                kept.remove_entry(&path_names);
                drop(kept);
                break None;
            }
            Err(call_error) => {
                drop(kept);
                if let Some(session_error) =
                    shared.handle_call_error(call_error, connection_generation, &connection)
                {
                    return Err(session_error);
                }
            }
        }
    };
    let Some(desk_attributes) = desk_attributes else {
        set_outbox_entry_state_if_revision(
            shared,
            send_claim,
            snapshot.revision,
            OutboxEntryState::GoneFromDesk,
        )?;
        return Ok(());
    };
    let send_base_version = snapshot.meta.base_version.clone();
    if desk_attributes.file_version != send_base_version {
        if desk_attributes.entry_kind != FileEntryKind::RegularFile
            || desk_attributes.file_length_bytes != snapshot.finished_write.file_length_bytes
        {
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                OutboxEntryState::ChangedOnDesk,
            )?;
            return Ok(());
        }
        match compare_rebased_write_content(shared, &snapshot, &path_names, &desk_attributes)? {
            ContentCompareOutcome::SameContent => {}
            ContentCompareOutcome::ChangedOnDesk => {
                set_outbox_entry_state_if_revision(
                    shared,
                    send_claim,
                    snapshot.revision,
                    OutboxEntryState::ChangedOnDesk,
                )?;
                return Ok(());
            }
            ContentCompareOutcome::GoneFromDesk => {
                set_outbox_entry_state_if_revision(
                    shared,
                    send_claim,
                    snapshot.revision,
                    OutboxEntryState::GoneFromDesk,
                )?;
                return Ok(());
            }
        }
        return finish_outbox_save(
            shared,
            entry_number,
            &snapshot,
            &desk_attributes.file_version,
            false,
        );
    }
    let wire_ranges = build_send_wire_ranges(
        &snapshot.finished_write.snapshot,
        snapshot.finished_write.base_file_length_bytes,
    )?;
    let wire_written_ranges = write_log::merge_file_ranges(&wire_ranges);
    let LiveConnection {
        connection,
        connection_generation,
    } = shared.ensure_live_connection(call_start)?;
    let mut source = RangeSource::new(&snapshot.finished_write.data_file, &wire_ranges);
    let write_result = connection.write_session_file_streamed(
        &path_names,
        &send_base_version,
        snapshot.finished_write.file_length_bytes,
        &wire_written_ranges,
        |chunk| source.read(chunk),
    );
    match write_result {
        Ok(new_version) => finish_outbox_save(shared, entry_number, &snapshot, &new_version, true),
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(
            FileServiceRefusal::Changed,
        ))) => {
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                OutboxEntryState::ChangedOnDesk,
            )?;
            Ok(())
        }
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(
            FileServiceRefusal::NotFound,
        ))) => {
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                OutboxEntryState::GoneFromDesk,
            )?;
            Ok(())
        }
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(
            file_service_refusal,
        ))) => {
            let refusal_reason = SaveRefusalReason::from_refusal(file_service_refusal);
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                OutboxEntryState::Refused { refusal_reason },
            )?;
            Ok(())
        }
        Err(FileServiceStreamWriteError::Undone {
            refusal,
            restored_attributes,
        }) => {
            let path_guard = shared.spool.path_guard(&path_names);
            lock(&shared.kept_entries).mark_attributes_unknown(&path_names);
            shared.move_edits_to_version(&path_names, &send_base_version, &restored_attributes)?;
            lock(&shared.change_events).note_saved_edit(
                &path_names,
                &restored_attributes.file_version,
                false,
            );
            drop(path_guard);
            let refusal_reason = SaveRefusalReason::from_refusal(refusal);
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                OutboxEntryState::Refused { refusal_reason },
            )?;
            Ok(())
        }
        Err(FileServiceStreamWriteError::Call(call_error)) => {
            if let Some(session_error) =
                shared.handle_call_error(call_error, connection_generation, &connection)
            {
                return Err(session_error);
            }
            Ok(())
        }
        Err(FileServiceStreamWriteError::BodyRead(body_error)) => {
            Err(SessionFolderError::StateFolder(body_error))
        }
    }
}

/// One chunk of local bytes compared while desk streams a range.
const COMPARE_CHUNK_BYTE_COUNT: usize = 64 * 1024;

/// How a rebased write's dirty bytes compare with desk's current file.
#[derive(Debug, PartialEq, Eq)]
enum ContentCompareOutcome {
    /// Desk's current bytes equal every dirty byte of the write.
    SameContent,
    /// Desk's current bytes differ from the write or its shape changed.
    ChangedOnDesk,
    /// Desk's file no longer exists.
    GoneFromDesk,
}

/// Build the wire ranges of a write. Zero ranges below the old file
/// length are sent as zeros; zero ranges at or past the old length
/// are omitted because the final file length extends them with zeros.
fn build_send_wire_ranges(
    snapshot: &LogSnapshot,
    base_file_length_bytes: u64,
) -> Result<Vec<SnapshotRange>, SessionFolderError> {
    let mut wire_ranges = Vec::new();
    for dirty_range in &snapshot.ranges {
        if dirty_range.byte_count == 0 {
            continue;
        }
        let range_end = dirty_range
            .start_offset_byte_count
            .checked_add(dirty_range.byte_count)
            .ok_or_else(|| {
                SessionFolderError::StateFolder(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the outbox range end overflows",
                ))
            })?;
        if dirty_range.data_offset_in_log.is_some() {
            wire_ranges.push(dirty_range.clone());
            continue;
        }
        let clipped_end = range_end.min(base_file_length_bytes);
        if clipped_end > dirty_range.start_offset_byte_count {
            wire_ranges.push(SnapshotRange {
                start_offset_byte_count: dirty_range.start_offset_byte_count,
                byte_count: clipped_end - dirty_range.start_offset_byte_count,
                data_offset_in_log: None,
            });
        }
    }
    Ok(wire_ranges)
}

/// Stream file bytes in range order. The log headers never enter the stream.
struct RangeSource<'a> {
    data_file: &'a std::fs::File,
    ranges: &'a [SnapshotRange],
    range_progress_byte_count: u64,
}

impl<'a> RangeSource<'a> {
    fn new(data_file: &'a std::fs::File, ranges: &'a [SnapshotRange]) -> Self {
        Self {
            data_file,
            ranges,
            range_progress_byte_count: 0,
        }
    }
}

impl std::io::Read for RangeSource<'_> {
    fn read(&mut self, chunk: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while let Some(range) = self.ranges.first() {
            if filled == chunk.len() {
                break;
            }
            let remaining = range.byte_count - self.range_progress_byte_count;
            let count = remaining.min((chunk.len() - filled) as u64) as usize;
            range.read_chunk(
                self.data_file,
                self.range_progress_byte_count,
                &mut chunk[filled..filled + count],
            )?;
            filled += count;
            self.range_progress_byte_count += count as u64;
            if self.range_progress_byte_count == range.byte_count {
                self.ranges = &self.ranges[1..];
                self.range_progress_byte_count = 0;
            }
        }
        Ok(filled)
    }
}

/// Compare one contiguous file range across any number of log records.
struct ComparingRangeWriter<'a> {
    source: RangeSource<'a>,
    remaining_byte_count: u64,
    is_changed: bool,
    local_error: Option<io::Error>,
}

impl Write for ComparingRangeWriter<'_> {
    fn write(&mut self, incoming_bytes: &[u8]) -> io::Result<usize> {
        if self.is_changed || self.local_error.is_some() {
            return Ok(incoming_bytes.len());
        }
        let mut incoming_offset = 0usize;
        let mut local_bytes = [0u8; COMPARE_CHUNK_BYTE_COUNT];
        while incoming_offset < incoming_bytes.len() {
            let chunk_byte_count = (incoming_bytes.len() - incoming_offset).min(local_bytes.len());
            if chunk_byte_count as u64 > self.remaining_byte_count {
                self.is_changed = true;
                break;
            }
            if let Err(io_error) = self.source.read_exact(&mut local_bytes[..chunk_byte_count]) {
                self.local_error = Some(io_error);
                return Ok(incoming_bytes.len());
            }
            if incoming_bytes[incoming_offset..incoming_offset + chunk_byte_count]
                != local_bytes[..chunk_byte_count]
            {
                self.is_changed = true;
                break;
            }
            self.remaining_byte_count -= chunk_byte_count as u64;
            incoming_offset += chunk_byte_count;
        }
        Ok(incoming_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Compare every dirty byte of a write with desk's current file in
/// bounded chunks, reading each contiguous dirty range once.
fn compare_rebased_write_content(
    shared: &Arc<SharedSessionFolder>,
    snapshot: &outbox::OutboxSnapshot,
    path_names: &[String],
    desk_attributes: &FileServiceAttributes,
) -> Result<ContentCompareOutcome, SessionFolderError> {
    let finished_write = &snapshot.finished_write;
    let mut comparison = ComparingRangeWriter {
        source: RangeSource::new(&finished_write.data_file, &finished_write.snapshot.ranges),
        remaining_byte_count: 0,
        is_changed: false,
        local_error: None,
    };
    for range in finished_write.snapshot.written_ranges() {
        if shared.is_closed.load(Ordering::SeqCst) {
            return Err(SessionFolderError::Unreachable);
        }
        if let Some(grant_refusal) = shared.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let LiveConnection {
            connection,
            connection_generation,
        } = shared.ensure_live_connection(Instant::now())?;
        let started = lock(&shared.kept_entries).read_stamp();
        comparison.remaining_byte_count = range.byte_count;
        let answer = connection.read_byte_range_until(
            path_names,
            range.start_offset_byte_count,
            range.byte_count,
            &mut comparison,
            None,
        );
        if let Some(local_error) = comparison.local_error.take() {
            return Err(SessionFolderError::StateFolder(local_error));
        }
        let outcome = comparison
            .check_answer(answer, &desk_attributes.file_version, range.byte_count)
            .map_err(|call_error| {
                shared
                    .handle_call_error(call_error, connection_generation, &connection)
                    .unwrap_or(SessionFolderError::Unreachable)
            })?;
        if !lock(&shared.kept_entries).can_apply(path_names, connection_generation, started) {
            return Err(SessionFolderError::Unreachable);
        }
        if !matches!(outcome, ContentCompareOutcome::SameContent) {
            return Ok(outcome);
        }
    }
    Ok(ContentCompareOutcome::SameContent)
}

impl ComparingRangeWriter<'_> {
    fn check_answer(
        &self,
        answer: Result<FileRangeAnswer, FileServiceCallError>,
        expected_version: &str,
        requested_byte_count: u64,
    ) -> Result<ContentCompareOutcome, FileServiceCallError> {
        match answer {
            Ok(reply)
                if reply.head_file_version == expected_version
                    && reply.trailer_file_version == expected_version
                    && reply.byte_count_read == requested_byte_count
                    && !self.is_changed
                    && self.remaining_byte_count == 0 =>
            {
                Ok(ContentCompareOutcome::SameContent)
            }
            Ok(_) => Ok(ContentCompareOutcome::ChangedOnDesk),
            Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                Ok(ContentCompareOutcome::GoneFromDesk)
            }
            Err(call_error) => Err(call_error),
        }
    }
}

fn contained_viewer_link_target_names(
    parent_path_names: &[String],
    target_names: &[String],
) -> Option<Vec<String>> {
    let mut depth = parent_path_names.len() as i64;
    for name in target_names {
        if name.is_empty()
            || name == "."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return None;
        }
        if name == ".." {
            depth -= 1;
            if depth < 0 {
                return None;
            }
        } else {
            depth += 1;
        }
    }
    Some(target_names.to_vec())
}
