//! The viewer-side state of one session folder: the state folder
//! on disk, one shared file service connection, the kept listings
//! and attributes, the on-disk byte range cache, and the reads ahead
//! of an app that reads a file in order.
//!
//! One `SessionFolder` per saved server owns at most one live
//! connection. The first call that needs desk dials; calls that
//! arrive during the dial wait for the same outcome. After admission
//! the watch stream opens and its reader thread applies each watch
//! record to the kept entries. A dropped link ends the connection, and
//! a call on it runs again on the next connection.
//!
//! A call that waits on desk makes the connection check the link, as
//! `ForwardStreamEngine::check_waiting_link` states. A connection that desk
//! went silent on ends, and counts desk as unreachable at once: a call that
//! needs desk then does not wait, and a change of a file goes into the outbox.
//!
//! Calls share one deadline across dial, admission and transfer. After a dial
//! that desk did not answer, a call that needs desk ends at once, and the outbox
//! sender alone dials until desk answers. While no connection stands, the last
//! known state of the kept entries and the cached byte ranges answer, and a
//! change of a file goes into the outbox, as the `waiting_names` module states.
//! With nothing kept, as after a restart, the id table, the cached byte ranges,
//! the spool and the outbox answer: an entry has the attributes of its cached
//! blocks or of its waiting edit, and a folder lists the names that they hold.
//! Such a listing is partial: it can lack names. A folder with no such name
//! and a range with no cached block are errors. On macOS, a folder with no
//! whole listing shows no read permission while desk does not answer.
//!
//! Changes of one entry run one after the other, as the `running_changes`
//! module states.
//!
//! A call for blocks, small files or a listing that no app asked for yet is a
//! background call: desk sends its answer only while no foreground answer has
//! bytes to send. A read that waits for a block that such a call fetches raises
//! that call to foreground. One such call brings the blocks that the last one
//! moved in 500 ms, as the `read_ahead` module states. A read fetches its
//! block alone, on a foreground call, when the blocks that come before it in
//! the answer of the call that fetches it have more bytes than the block plus
//! the bytes that the link moves in one round trip. Example: on a link of
//! 16 KiB/s with a round trip of 100 ms, a read of a 4-byte file behind
//! 200 KiB of other files in one call fetches its 4 bytes alone, in one round
//! trip. A read of a 4-byte file behind 8 bytes waits for the call.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::file_service::{
    CreateRequestId, CreatedLinkTarget, EntryTimes, FileEntryKind, FileServiceAttributes,
    FileServiceEntry, FileServiceRefusal, FileServiceWatchRecord, FolderWatchState,
    SmallFilesOfFolder, MAX_CALL_RECORD_BYTE_COUNT, MAX_SUBFOLDER_ENTRY_COUNT,
};
use koshi_ipc::forward_stream::StreamSocket;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::session_folder::{
    resolve_session_folder_state_path, resolve_session_folder_states_path, HiddenNames,
    SentWaitingEdit, ShownEdit, WaitingEdit, WaitingEditAnswer, WaitingEditOutcome,
    WaitingEditState, MAX_SHOWN_RANGE_COUNT,
};
use koshi_ipc::transfer::{format_copy_name, format_marked_name};
use koshi_link::error::CliError;
use koshi_link::file_service_client::{
    dial_file_service_connection_until, CallNotSentReason, CallUrgency, FileRangeAnswer,
    FileServiceCallError, FileServiceConnection, FileServiceDialError, FileServiceStreamWriteError,
    ListedFolder,
};
use koshi_link::remote_client::{prepare_saved_server, SavedServerHandle};
use koshi_observability::repeated_warning::WarningRateLimiter;
use koshi_paths::file_lock::LockedFile;
use koshi_storage::disk_sync::{sync_file, SyncStrength};
use serde::{Deserialize, Serialize};

pub(crate) mod change_events;
pub(crate) mod change_queue;
pub(crate) mod folder_walk;
pub(crate) mod id_table;
pub(crate) mod kept_entries;
pub(crate) mod local_store;
pub(crate) mod mount_lifetime;
pub(crate) mod outbox;
pub(crate) mod range_cache;
pub(crate) mod read_ahead;
pub(crate) mod running_changes;
pub(crate) mod small_file_walk;
pub(crate) mod spool;
mod waiting_names;
pub(crate) mod write_log;

#[cfg(test)]
mod tests;

use change_events::ChangeEvents;
pub use change_events::{SessionMachineChange, SessionMachineChangeKind};
use change_queue::ChangeQueue;
use folder_walk::FolderWalks;
use id_table::{IdTable, ServedFile};
use kept_entries::{
    KeptEntries, KeptEntryPlan, KeptListPlan, SmallFile, MAX_LISTED_ENTRY_COUNT_ON_MISS,
};
use koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES;
use local_store::{is_viewer_own_name, LocalStore, LocalStoreError};
use mount_lifetime::SessionFolderMountLifetime;
use outbox::{Outbox, OutboxError, SavedEdit, WaitingName};
use range_cache::{
    HeldFileAttributes, RangeCache, MAX_RANGE_CACHE_BYTE_COUNT, RANGE_CACHE_BLOCK_BYTE_COUNT,
};
use read_ahead::{ReadAhead, MAX_CALL_BLOCK_COUNT};
use running_changes::{ChangeTicket, ChangeWait, FolderChange, RunningChanges};
use small_file_walk::{SmallFileWalks, MAX_SMALL_FILE_CALL_BYTE_COUNT};
use spool::{BaseReplacement, FinishedWrite, Spool, SpoolDescription};
use waiting_names::ChangeRoute;
use write_log::{LogSnapshot, SnapshotRange, WriteLog, WriteLogError};

pub use outbox::{
    OutboxChange, OutboxEntryKind, OutboxEntryState, OutboxEntrySummary, SaveRefusalReason,
};

/// The folder in the state folder that holds the logs
/// [`SharedSessionFolder::collect_uncovered_ranges`] writes.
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
    /// The server did not delete a file that this machine deleted, and the folder
    /// shows the file again.
    DeletionRefused {
        /// The file's path on the server.
        path_names: Vec<String>,
        /// Why, such as `no write permission`.
        reason_text: String,
    },
    /// A program listed a folder with entries that this machine cannot show.
    NamesHidden {
        /// The names.
        hidden_names: HiddenNames,
    },
    /// The server refused the grant of the saved server.
    GrantRefused,
}

/// Takes each [`SessionFolderSignal`] of one session folder.
pub type SessionFolderSignalListener = Arc<dyn Fn(SessionFolderSignal) + Send + Sync>;

/// One rename whose remote call may already have completed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingRename {
    entry_id: u64,
    new_parent_entry_id: u64,
    new_entry_name: String,
    from_path_names: Vec<String>,
    to_path_names: Vec<String>,
    replaced_entry_id: Option<u64>,
    /// The attributes of the entry that the rename call names as the source.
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
    replace_state_file(path, &bytes)
}

/// Put `file_bytes` at `path` in one step, mode 0600 on Unix: write them to
/// `path` with the extension `tmp`, sync that file, rename it over `path`,
/// and sync the folder.
fn replace_state_file(path: &Path, file_bytes: &[u8]) -> io::Result<()> {
    let temporary_path = path.with_extension("tmp");
    let mut create_options = std::fs::OpenOptions::new();
    create_options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create_options.mode(0o600);
    }
    let mut temporary_file = create_options.open(&temporary_path)?;
    temporary_file.write_all(file_bytes)?;
    sync_file(&temporary_file, SyncStrength::Ordered)?;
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
        spool::sync_directory(parent_path, SyncStrength::Durable)?;
    }
    Ok(())
}

/// The file of the state folder that names the spooled writes that no app
/// owns.
const UNOWNED_SPOOL_WRITES_FILE_NAME: &str = "unowned-spool-writes.json";

/// The spooled writes that no app owns, as
/// [`UNOWNED_SPOOL_WRITES_FILE_NAME`] holds them.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnownedSpoolWrites {
    /// Each file whose write waits for a rename to be settled before it
    /// enters the outbox.
    paths_held_for_rename: Vec<Vec<String>>,
    /// The entry id of each file whose edit finishes once its quiet time
    /// ends.
    quiet_entry_ids: Vec<u64>,
}

/// The spooled writes that no app owns, as the state folder at
/// `state_folder_path` holds them. A state folder with no
/// [`UNOWNED_SPOOL_WRITES_FILE_NAME`] holds none.
fn read_unowned_spool_writes(state_folder_path: &Path) -> io::Result<UnownedSpoolWrites> {
    match std::fs::read(state_folder_path.join(UNOWNED_SPOOL_WRITES_FILE_NAME)) {
        Ok(file_bytes) => serde_json::from_slice(&file_bytes)
            .map_err(|parse_error| io::Error::new(io::ErrorKind::InvalidData, parse_error)),
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
            Ok(UnownedSpoolWrites::default())
        }
        Err(read_error) => Err(read_error),
    }
}

/// Remove the pending rename after local state matches the server.
fn clear_pending_rename(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(remove_error) => return Err(remove_error),
    }
    if let Some(parent_path) = path.parent() {
        spool::sync_directory(parent_path, SyncStrength::Ordered)?;
    }
    Ok(())
}

/// The entry id of the session folder's root.
pub const ROOT_ENTRY_ID: u64 = id_table::ROOT_ENTRY_ID;

/// How long a call whose answer the viewer does not hold waits for
/// desk: 10 seconds from the call's start. A call does not wait after a dial that
/// desk did not answer.
const UNREACHABLE_READ_WAIT_DURATION: Duration = Duration::from_secs(10);

/// How long the outbox sender waits between two dials of a desk that does not
/// answer.
const REDIAL_WAIT_DURATION: Duration = Duration::from_secs(2);

/// How long the outbox sender waits after a dial that desk refused with the
/// answer that the releases of the two machines cannot connect.
const RELEASE_REFUSED_REDIAL_WAIT_DURATION: Duration = Duration::from_secs(60);

/// The most bytes of one save that the cache keeps.
const MAX_CACHED_SAVE_BYTE_COUNT: u64 = 64 * 1024 * 1024;

/// How long a file of [`SessionFolder::finish_file_when_quiet`] waits for
/// another write.
const QUIET_FINISH_DURATION: Duration = Duration::from_secs(1);

/// How long the sender waits after it could not finish such a file.
const QUIET_FINISH_RETRY_DURATION: Duration = Duration::from_secs(10);

/// The text of the `format` file in state format 1.
const STATE_FOLDER_FORMAT_TEXT: &str = "1\n";

/// The most read-ahead calls that run at one time.
const MAX_READ_AHEAD_CALL_COUNT: usize = 8;

/// The most read-ahead calls that wait for a thread.
const MAX_WAITING_READ_AHEAD_CALL_COUNT: usize = 64;

/// The most folders of one mount that [`SessionFolderSignal::NamesHidden`]
/// names.
const MAX_HIDDEN_NAME_FOLDER_COUNT: usize = 20;

/// The most names of one folder that [`SessionFolderSignal::NamesHidden`]
/// carries.
const MAX_SENT_HIDDEN_NAME_COUNT: usize = 3;

/// The bytes that a call record of small files holds beside the names of one
/// folder and its files, at most.
const SMALL_FILES_RECORD_FRAME_BYTE_COUNT: usize = 128;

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
    /// Whether the folder can hold names beside `entries`: the listing of a
    /// folder that desk does not give and that the viewer keeps no listing of.
    pub is_partial: bool,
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
    /// The server refused the dial itself, with a refusal that
    /// [`FileServiceDialError::is_lasting_refusal`] accepts. Every call after the refusal
    /// answers this at once, with no further dial. After a refusal that
    /// says that one of the two machines runs an older release, the outbox
    /// sender dials again, and a call before that answers
    /// [`Unreachable`](Self::Unreachable).
    GrantRefused {
        /// Why, with the step that ends it when koshi knows one.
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

/// Write one input/output error of the mounted folder to the log: the call
/// `call_name` and the cause, with no file name and no path.
pub(crate) fn log_input_output_error(call_name: &str, folder_error: &SessionFolderError) {
    let cause = match folder_error {
        SessionFolderError::StateFolder(io_error) => format!(
            "the state folder failed: {}, OS error {:?}",
            io_error.kind(),
            io_error.raw_os_error()
        ),
        SessionFolderError::MalformedAnswer { .. } => {
            "desk answered with a record that koshi does not read".to_string()
        }
        SessionFolderError::Refused(FileServiceRefusal::IoError { error_detail }) => {
            format!("desk failed: {}", sanitize_reported_text(error_detail))
        }
        other_error => other_error.to_string(),
    };
    tracing::error!(
        call_name,
        "the session folder gave an input/output error: {cause}"
    );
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
                    "The file was saved again after this question. Answer the new question."
                )
            }
            SessionFolderError::EditInUse => {
                write!(
                    formatter,
                    "An app is still writing the file. Close it there and answer again."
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
    /// The server refused the dial, with a refusal that
    /// [`FileServiceDialError::is_lasting_refusal`] accepts and that names no
    /// older release. Latched until the saved server holds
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

/// The claim of one block by the call that fetches it.
#[derive(Debug, Clone)]
struct RangeFetchClaim {
    /// The number of the call, from `next_range_fetch_call_number`. Every block
    /// of one call has the same number.
    call_number: u64,
    call_urgency: CallUrgency,
    /// The offset of the block's bytes in the answer of the call.
    answer_byte_offset: u64,
    /// The file bytes of the block.
    block_byte_count: u64,
}

/// What a read of a block that another call fetches does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimedBlockWait {
    /// The read fetches the block alone, on a foreground call.
    FetchAlone,
    /// The wait ended. The read looks for the block again.
    Ended,
}

/// One call to desk for things that no app asked for yet. Each block of the call
/// is claimed in `in_flight_range_fetches` with the call's `call_urgency`, a
/// background urgency that a read of one of its blocks raises. The answer of a
/// call brings at most [`ReadAhead::get_call_block_count`] blocks of file
/// bytes.
#[derive(Debug)]
enum ReadAheadCall {
    /// Blocks in a row of one file version.
    FileBlocks {
        fetch_keys: Vec<RangeFetchKey>,
        byte_count: u64,
        call_urgency: CallUrgency,
    },
    /// Whole small files, in the order of the call.
    SmallFiles {
        small_files: Vec<SmallFile>,
        call_urgency: CallUrgency,
    },
    /// The listing of one folder with its subfolders, as a background call.
    FolderListing { folder_path_names: Vec<String> },
}

impl ReadAheadCall {
    /// The blocks that the call claims.
    fn list_fetch_keys(&self) -> Vec<RangeFetchKey> {
        match self {
            ReadAheadCall::FileBlocks { fetch_keys, .. } => fetch_keys.clone(),
            ReadAheadCall::SmallFiles { small_files, .. } => {
                small_files.iter().map(build_small_file_key).collect()
            }
            ReadAheadCall::FolderListing { .. } => Vec::new(),
        }
    }
}

/// The key of the one block of `small_file`.
fn build_small_file_key(small_file: &SmallFile) -> RangeFetchKey {
    RangeFetchKey {
        path_names: small_file.path_names.clone(),
        file_version: small_file.file_version.clone(),
        block_index: 0,
    }
}

/// Split `small_files` into calls, in the same order, each with its own
/// background urgency. One call holds at most `max_answer_byte_count` file
/// bytes, or one file when that file alone holds more, and
/// [`MAX_SMALL_FILE_CALL_BYTE_COUNT`] bytes of the cache. Its record fits
/// [`MAX_CALL_RECORD_BYTE_COUNT`].
fn split_small_files_into_calls(
    small_files: Vec<SmallFile>,
    max_answer_byte_count: u64,
) -> Vec<ReadAheadCall> {
    let measure_json_byte_count = |names: &[String]| {
        serde_json::to_vec(names).map_or(usize::MAX / 4, |json_bytes| json_bytes.len())
    };
    let mut calls: Vec<Vec<SmallFile>> = Vec::new();
    let mut answer_byte_count = 0;
    let mut cache_byte_count = 0;
    let mut record_byte_count = 0;
    for small_file in small_files {
        let (folder_path_names, file_name) = small_file
            .path_names
            .split_at(small_file.path_names.len() - 1);
        let last_file = calls.last().and_then(|call_files| call_files.last());
        let is_same_folder = last_file.is_some_and(|last_file| {
            last_file.path_names[..last_file.path_names.len() - 1] == *folder_path_names
        });
        let file_name_byte_count = measure_json_byte_count(file_name);
        let folder_byte_count =
            SMALL_FILES_RECORD_FRAME_BYTE_COUNT + measure_json_byte_count(folder_path_names);
        let added_record_byte_count = if is_same_folder {
            file_name_byte_count
        } else {
            file_name_byte_count + folder_byte_count
        };
        let should_extend_last_call = !calls.is_empty()
            && answer_byte_count + small_file.byte_count <= max_answer_byte_count
            && cache_byte_count + small_file.get_cache_byte_count()
                <= MAX_SMALL_FILE_CALL_BYTE_COUNT
            && record_byte_count + added_record_byte_count <= MAX_CALL_RECORD_BYTE_COUNT as usize;
        if should_extend_last_call {
            answer_byte_count += small_file.byte_count;
            cache_byte_count += small_file.get_cache_byte_count();
            record_byte_count += added_record_byte_count;
        } else {
            answer_byte_count = small_file.byte_count;
            cache_byte_count = small_file.get_cache_byte_count();
            record_byte_count =
                SMALL_FILES_RECORD_FRAME_BYTE_COUNT + folder_byte_count + file_name_byte_count;
            calls.push(Vec::new());
        }
        if let Some(call_files) = calls.last_mut() {
            call_files.push(small_file);
        }
    }
    calls
        .into_iter()
        .map(|small_files| ReadAheadCall::SmallFiles {
            small_files,
            call_urgency: CallUrgency::background(),
        })
        .collect()
}

/// The files of `small_files` as a call names them: by folder, in the same order.
fn group_small_files_by_folder(small_files: &[SmallFile]) -> Vec<SmallFilesOfFolder> {
    let mut folders: Vec<SmallFilesOfFolder> = Vec::new();
    for small_file in small_files {
        let Some((file_name, folder_path_names)) = small_file.path_names.split_last() else {
            continue;
        };
        match folders.last_mut() {
            Some(last_folder) if last_folder.folder_path_names == folder_path_names => {
                last_folder.file_names.push(file_name.clone());
            }
            _ => folders.push(SmallFilesOfFolder {
                folder_path_names: folder_path_names.to_vec(),
                file_names: vec![file_name.clone()],
            }),
        }
    }
    folders
}

/// The read-ahead calls that wait for a thread, and the threads.
#[derive(Default)]
struct ReadAheadCalls {
    waiting_calls: VecDeque<ReadAheadCall>,
    running_thread_count: usize,
    /// How many of the running threads fetch the blocks of a call. Each other
    /// one is about to take a waiting call.
    fetching_thread_count: usize,
    thread_handles: Vec<JoinHandle<()>>,
}

/// The append side of the `served-versions` file.
struct ServedVersionsWriter {
    /// The append handle, or `None` before the first append and after a
    /// rewrite or a failed write.
    append_file: Option<std::fs::File>,
    /// Whether the file misses a line that a failed write dropped. The next
    /// write then rewrites the file whole.
    is_file_behind: bool,
    /// The limit on warnings about failed writes.
    write_failure_warning: WarningRateLimiter,
}

/// Mark the served versions file behind and log the failed write at most once
/// per warning interval.
fn record_served_write_failure(writer: &mut ServedVersionsWriter, write_error: io::Error) {
    writer.is_file_behind = true;
    writer.append_file = None;
    if writer
        .write_failure_warning
        .record_warning_if_due(Instant::now())
    {
        tracing::warn!(%write_error, "the session folder served versions were not written");
    }
}

/// The append handles and lock of the `ids` and `served-versions` files.
struct IdFileWriters {
    /// The append handle of the `ids` file, or `None` before the first append
    /// and after a failed write or a rewrite.
    ids_append_file: Option<std::fs::File>,
    served_versions: ServedVersionsWriter,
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
    /// Serializes changes of the id table and the served versions with their
    /// file writes.
    id_file_writers: Mutex<IdFileWriters>,
    /// The path of the `ids` file.
    ids_file_path: PathBuf,
    /// The path of the `served-versions` file.
    served_versions_file_path: PathBuf,
    id_state_error: Mutex<Option<String>>,
    range_cache: RangeCache,
    /// Each block that a call fetches, with the claim of that call.
    in_flight_range_fetches: Mutex<HashMap<RangeFetchKey, RangeFetchClaim>>,
    /// The number of the next call that claims blocks.
    next_range_fetch_call_number: AtomicU64,
    in_flight_range_fetches_changed: Condvar,
    read_ahead: Mutex<ReadAhead>,
    small_file_walks: Mutex<SmallFileWalks>,
    folder_walks: Mutex<FolderWalks>,
    read_ahead_calls: Mutex<ReadAheadCalls>,
    root_kind: Mutex<Option<RootKind>>,
    watch_reader_handle: Mutex<Option<JoinHandle<()>>>,
    is_closed: AtomicBool,
    state_folder_path: PathBuf,
    running_changes: RunningChanges,
    spool: Spool,
    /// Each file whose spooled write waits for a rename to be settled before it
    /// enters the outbox. [`UNOWNED_SPOOL_WRITES_FILE_NAME`] keeps it.
    paths_left_in_spool: Mutex<Vec<Vec<String>>>,
    /// Held while [`SharedSessionFolder::save_unowned_spool_writes`] runs.
    unowned_spool_writes_save: Mutex<()>,
    outbox: Outbox,
    local_store: LocalStore,
    is_sender_closed: AtomicBool,
    sender_wake: Mutex<u64>,
    sender_wake_changed: Condvar,
    /// When the sender finishes the edit of each file of
    /// [`SessionFolder::finish_file_when_quiet`], by entry id. An entry leaves
    /// the map under the path guard of its file.
    /// [`UNOWNED_SPOOL_WRITES_FILE_NAME`] keeps its entry ids.
    quiet_finish_time_by_entry_id: Mutex<BTreeMap<u64, Instant>>,
    sender_thread_handle: Mutex<Option<JoinHandle<()>>>,
    mount_lifetime: Mutex<SessionFolderMountLifetime>,
    change_events: Mutex<ChangeEvents>,
    change_queue: Arc<ChangeQueue>,
    /// Whether the last dial ended with no answer from desk.
    is_server_unreachable: AtomicBool,
    /// Whether a connection ended and no dial followed it yet.
    is_redial_due: AtomicBool,
    /// Whether a dial attempt failed since the last connection stood.
    has_dial_attempt_failed_since_connection: AtomicBool,
    /// When the outbox sender dials again after a dial that desk refused for
    /// its release, or `None` when the last dial got another answer.
    release_refused_redial_at: Mutex<Option<Instant>>,
    /// The path of each folder that a [`SessionFolderSignal::NamesHidden`]
    /// named.
    hidden_name_folders: Mutex<BTreeSet<Vec<String>>>,
    signal_listener: OnceLock<SessionFolderSignalListener>,
}

/// Lock a mutex, recovering the value from a poisoned lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// Replace the `from_path_names` prefix of `path_names` with
/// `to_path_names`. A path without that prefix stays.
pub(super) fn map_path_under(
    path_names: &[String],
    from_path_names: &[String],
    to_path_names: &[String],
) -> Vec<String> {
    match path_names.strip_prefix(from_path_names) {
        Some(names_under) => [to_path_names, names_under].concat(),
        None => path_names.to_vec(),
    }
}

/// Whether `answered_attributes` has the length and the modified time of
/// `source_attributes`: a file that desk renamed with no change of its bytes.
fn has_same_file_content(
    source_attributes: &FileServiceAttributes,
    answered_attributes: &FileServiceAttributes,
) -> bool {
    answered_attributes.file_length_bytes == source_attributes.file_length_bytes
        && answered_attributes.modified_time_unix_ns == source_attributes.modified_time_unix_ns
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

/// The synthetic attributes of a folder that is known only from the files that
/// the state folder holds under it: length 0, an empty version and mode 0700.
fn synthetic_held_folder_attributes() -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::Directory,
        file_length_bytes: 0,
        file_version: String::new(),
        entry_identity_key: String::new(),
        unix_mode: 0o700,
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
        is_partial: false,
        entries,
        unrepresentable_entry_names: Vec::new(),
    })
}

impl SharedSessionFolder {
    /// End the live connection of `connection_generation`: the
    /// slot returns to `Idle`, every folder goes `CheckedAtUse`,
    /// and the taken connection closes outside every lock. A call
    /// for any other generation changes nothing. A connection whose link went
    /// silent counts desk as unreachable.
    fn mark_connection_ended(&self, connection_generation: u64, end_reason: &str) {
        let (taken_connection, became_unreachable) = {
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
            lock(&self.kept_entries).set_current_connection(0, Arc::default());
            let previous_slot = std::mem::replace(&mut *connection_slot, ConnectionSlot::Idle);
            let ConnectionSlot::Live { connection, .. } = previous_slot else {
                return;
            };
            // A silent desk counts as unreachable before any caller sees the
            // idle slot.
            let became_unreachable = connection.is_link_silent()
                && !self.is_closed.load(Ordering::SeqCst)
                && !self.is_server_unreachable.swap(true, Ordering::SeqCst);
            drop(connection_slot);
            self.connection_slot_changed.notify_all();
            (connection, became_unreachable)
        };
        if became_unreachable {
            self.send_signal(SessionFolderSignal::ReachabilityChanged);
        }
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

    /// Send [`SessionFolderSignal::NamesHidden`] for the folder
    /// `folder_path_names` that a program listed, when `hidden_names` holds a
    /// name and a terminal is attached. Each folder gets one signal per mount,
    /// up to [`MAX_HIDDEN_NAME_FOLDER_COUNT`] folders.
    fn tell_hidden_names(&self, folder_path_names: &[String], hidden_names: &[String]) {
        if hidden_names.is_empty() || !lock(&self.mount_lifetime).has_attached_terminal() {
            return;
        }
        {
            let mut hidden_name_folders = lock(&self.hidden_name_folders);
            if hidden_name_folders.len() == MAX_HIDDEN_NAME_FOLDER_COUNT
                || !hidden_name_folders.insert(folder_path_names.to_vec())
            {
                return;
            }
        }
        self.send_signal(SessionFolderSignal::NamesHidden {
            hidden_names: HiddenNames {
                folder_path: self.format_server_path(folder_path_names),
                hidden_name_count: hidden_names.len(),
                first_hidden_names: hidden_names
                    .iter()
                    .take(MAX_SENT_HIDDEN_NAME_COUNT)
                    .cloned()
                    .collect(),
            },
        });
    }

    /// `path_names` as a path of the server: `/home/user/proj`, or
    /// `C:\Users\user` on a machine with drive roots.
    fn format_server_path(&self, path_names: &[String]) -> String {
        match path_names.split_first() {
            Some((drive_name, names_below)) if self.is_drive_root_kind() => {
                format!("{drive_name}:\\{}", names_below.join("\\"))
            }
            _ => format!("/{}", path_names.join("/")),
        }
    }

    /// Record whether desk answered the last dial. A change wakes the outbox
    /// sender and sends [`SessionFolderSignal::ReachabilityChanged`].
    fn set_server_unreachable(&self, is_server_unreachable: bool) {
        let was_server_unreachable = self
            .is_server_unreachable
            .swap(is_server_unreachable, Ordering::SeqCst);
        if was_server_unreachable != is_server_unreachable {
            self.wake_outbox_sender();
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

    /// The path of the entry `entry_id` with its guard. While the guard stands,
    /// the entry keeps that path and does not go. Waits for a delete of the
    /// entry, and for a rename over it.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and the errors of
    /// [`wait_for_changes`](Self::wait_for_changes).
    fn lock_present_path(
        self: &Arc<Self>,
        entry_id: u64,
        call_start: Instant,
    ) -> Result<(Vec<String>, MutexGuard<'_, ()>), SessionFolderError> {
        loop {
            let path_names = self.resolve_entry_path_names(entry_id)?;
            self.wait_for_changes(|change| change.is_ending_entry(&path_names), call_start)?;
            let path_guard = self.spool.path_guard(&path_names);
            let is_present_path = lock(&self.id_table).get_path_names(entry_id).as_ref()
                == Some(&path_names)
                && !self
                    .running_changes
                    .has_change(|change| change.is_ending_entry(&path_names));
            if is_present_path {
                return Ok((path_names, path_guard));
            }
        }
    }

    /// Move the spooled bytes of the file `path_names` into the outbox. The
    /// caller holds the path guard. Returns whether the spool held the file.
    fn move_spooled_edit_to_outbox(
        &self,
        path_names: &[String],
    ) -> Result<bool, SessionFolderError> {
        self.spool
            .finish_path(path_names, |finished_write| {
                if !finished_write.has_new_content()
                    && finished_write.snapshot.entry_times.is_empty()
                {
                    return Ok(());
                }
                self.outbox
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

    /// Move each file of the local store whose name is not one of the viewer's
    /// own system ([`is_viewer_own_name`]) into the outbox, then remove it from
    /// the local store. The outbox entry is a new file at the same path with
    /// the same bytes and mode. An outbox entry that the path already has takes
    /// the bytes as an edit. Example: `desktop.ini` that a Linux viewer held in
    /// the local store becomes a new file that waits to be sent to desk.
    ///
    /// # Errors
    /// A local store, outbox or spool file that cannot be read or written. The
    /// local file stays in the local store then.
    fn move_local_files_of_desk_names_to_outbox(&self) -> Result<(), SessionFolderError> {
        for path_names in self.local_store.list_file_paths() {
            if path_names
                .last()
                .is_some_and(|entry_name| is_viewer_own_name(entry_name))
            {
                continue;
            }
            let Some(local_attributes) = self.local_store.lookup(&path_names) else {
                continue;
            };
            let mut file_bytes = Vec::new();
            self.local_store
                .read(
                    &path_names,
                    0,
                    local_attributes.file_length_bytes,
                    &mut file_bytes,
                )
                .map_err(local_store_error_to_session)?;
            let _path_guard = self.spool.path_guard(&path_names);
            if self.outbox.entry_meta_for_path(&path_names).is_none() {
                let _reservation = self
                    .outbox
                    .reserve_files(&[&path_names])
                    .map_err(outbox_error_to_session)?;
                self.outbox
                    .create_file(
                        &path_names,
                        local_attributes.unix_mode,
                        waiting_names::read_unix_time(),
                        None,
                    )
                    .map_err(outbox_error_to_session)?;
            }
            let queued = self
                .outbox
                .entry_meta_for_path(&path_names)
                .ok_or(SessionFolderError::LocalFileNotFound)?;
            self.spool
                .write(
                    &path_names,
                    &queued.base_version,
                    queued.file_length_bytes,
                    queued.base_unix_mode,
                    0,
                    &file_bytes,
                )
                .map_err(write_log_error_to_session)?;
            self.spool
                .truncate(
                    &path_names,
                    &queued.base_version,
                    queued.file_length_bytes,
                    queued.base_unix_mode,
                    file_bytes.len() as u64,
                )
                .map_err(write_log_error_to_session)?;
            self.move_spooled_edit_to_outbox(&path_names)?;
            self.local_store
                .remove(&path_names)
                .map_err(local_store_error_to_session)?;
        }
        Ok(())
    }

    /// Remove the local file at `path_names`, for a name that desk has an
    /// entry of. A file that cannot be removed stays, and a warning is logged.
    fn remove_local_file_that_desk_has(&self, path_names: &[String]) {
        match self.local_store.remove(path_names) {
            Ok(()) | Err(LocalStoreError::NotFound) => {}
            Err(remove_error) => {
                tracing::warn!(
                    ?remove_error,
                    "the viewer's own file was not removed for the file of desk"
                );
            }
        }
    }

    /// Let the sender finish the edit of the file `entry_id` after
    /// [`QUIET_FINISH_DURATION`]. The caller holds the path guard.
    ///
    /// # Errors
    /// The errors of [`save_unowned_spool_writes`](Self::save_unowned_spool_writes).
    fn start_quiet_time(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        lock(&self.quiet_finish_time_by_entry_id)
            .insert(entry_id, Instant::now() + QUIET_FINISH_DURATION);
        self.save_unowned_spool_writes()?;
        self.wake_outbox_sender();
        Ok(())
    }

    /// End the quiet time of the file `entry_id`, and save the change when the
    /// file had one.
    ///
    /// # Errors
    /// The errors of [`save_unowned_spool_writes`](Self::save_unowned_spool_writes).
    fn end_quiet_time(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let has_quiet_time = lock(&self.quiet_finish_time_by_entry_id)
            .remove(&entry_id)
            .is_some();
        if has_quiet_time {
            self.save_unowned_spool_writes()?;
        }
        Ok(())
    }

    /// Write the files of `paths_left_in_spool` and the entry ids of
    /// `quiet_finish_time_by_entry_id` to [`UNOWNED_SPOOL_WRITES_FILE_NAME`],
    /// as they are when the save starts. Saves run one at a time, so the file
    /// holds the state of the last one.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when the file cannot be written.
    fn save_unowned_spool_writes(&self) -> Result<(), SessionFolderError> {
        let _save_guard = lock(&self.unowned_spool_writes_save);
        let unowned_spool_writes = UnownedSpoolWrites {
            paths_held_for_rename: lock(&self.paths_left_in_spool).clone(),
            quiet_entry_ids: lock(&self.quiet_finish_time_by_entry_id)
                .keys()
                .copied()
                .collect(),
        };
        let file_bytes = serde_json::to_vec(&unowned_spool_writes).map_err(|encode_error| {
            SessionFolderError::StateFolder(io::Error::new(
                io::ErrorKind::InvalidData,
                encode_error,
            ))
        })?;
        replace_state_file(
            &self.state_folder_path.join(UNOWNED_SPOOL_WRITES_FILE_NAME),
            &file_bytes,
        )
        .map_err(SessionFolderError::StateFolder)
    }

    /// Take back the spooled writes that no app owned when the router before
    /// this one stopped, as [`UNOWNED_SPOOL_WRITES_FILE_NAME`] names them. A
    /// write held behind a rename that is settled now enters the outbox, asking
    /// the person before it sends, and every other one waits for its rename
    /// again. Each file that waited for its quiet time waits
    /// [`QUIET_FINISH_DURATION`] from now.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when the file cannot be read or
    /// written, and the errors of a move into the outbox.
    fn resume_unowned_spool_writes(&self) -> Result<(), SessionFolderError> {
        let UnownedSpoolWrites {
            paths_held_for_rename,
            quiet_entry_ids,
        } = read_unowned_spool_writes(&self.state_folder_path)
            .map_err(SessionFolderError::StateFolder)?;
        let (still_held_paths, settled_paths): (Vec<Vec<String>>, Vec<Vec<String>>) =
            paths_held_for_rename.into_iter().partition(|path_names| {
                self.running_changes
                    .has_change(|change| change.is_holding_edit(path_names))
            });
        if !settled_paths.is_empty() {
            self.flush_spooled_writes(|path_names| {
                settled_paths
                    .iter()
                    .any(|settled_path_names| settled_path_names.as_slice() == path_names)
            })?;
        }
        *lock(&self.paths_left_in_spool) = still_held_paths;
        let quiet_finish_time = Instant::now() + QUIET_FINISH_DURATION;
        lock(&self.quiet_finish_time_by_entry_id).extend(
            quiet_entry_ids
                .into_iter()
                .map(|entry_id| (entry_id, quiet_finish_time)),
        );
        self.save_unowned_spool_writes()
    }

    /// Finish the edit of each file whose time in
    /// `quiet_finish_time_by_entry_id` is `latest_finish_time` or before.
    /// Returns the earliest time that is left. An edit that cannot be moved into
    /// the outbox stays, and its next time is [`QUIET_FINISH_RETRY_DURATION`]
    /// from now.
    fn finish_quiet_files(self: &Arc<Self>, latest_finish_time: Instant) -> Option<Instant> {
        let due_entry_ids: Vec<u64> = lock(&self.quiet_finish_time_by_entry_id)
            .iter()
            .filter(|(_, finish_time)| **finish_time <= latest_finish_time)
            .map(|(entry_id, _)| *entry_id)
            .collect();
        let has_due_entry = !due_entry_ids.is_empty();
        for entry_id in due_entry_ids {
            let finish_result = self.finish_quiet_file(entry_id);
            let mut finish_times = lock(&self.quiet_finish_time_by_entry_id);
            match finish_result {
                Ok(()) => {}
                Err(SessionFolderError::StaleEntryId) => {
                    finish_times.remove(&entry_id);
                }
                Err(finish_error) => {
                    tracing::warn!(
                        "the edit of a file that an app left is not sent: {finish_error}"
                    );
                    finish_times.insert(entry_id, Instant::now() + QUIET_FINISH_RETRY_DURATION);
                }
            }
        }
        if has_due_entry {
            if let Err(save_error) = self.save_unowned_spool_writes() {
                tracing::warn!(
                    "the files that wait for their quiet time are not saved: {save_error}"
                );
            }
        }
        lock(&self.quiet_finish_time_by_entry_id)
            .values()
            .min()
            .copied()
    }

    /// Finish the edit of each file that waits for its quiet time to end. An
    /// edit that has to wait for a change of its file stays.
    fn finish_every_quiet_file(self: &Arc<Self>) {
        running_changes::run_without_change_wait(|| {
            self.finish_quiet_files(Instant::now() + QUIET_FINISH_DURATION)
        });
    }

    /// Move the edit of the file `entry_id` into the outbox, unless an app
    /// wrote to the file or finished it since its time ended.
    fn finish_quiet_file(self: &Arc<Self>, entry_id: u64) -> Result<(), SessionFolderError> {
        let (path_names, _path_guard) = self.lock_present_path(entry_id, Instant::now())?;
        let is_quiet = lock(&self.quiet_finish_time_by_entry_id)
            .remove(&entry_id)
            .is_some();
        if is_quiet {
            self.move_spooled_edit_to_outbox(&path_names)?;
        }
        Ok(())
    }

    /// Move every spooled write into the outbox, asking the person
    /// before it sends. A write to a file of a rename with no answer yet stays
    /// in the spool until the rename is settled, and
    /// [`UNOWNED_SPOOL_WRITES_FILE_NAME`] names it.
    fn flush_spool_into_outbox(&self) -> Result<(), SessionFolderError> {
        self.flush_spooled_writes(|path_names| {
            let is_of_unsettled_rename = self
                .running_changes
                .has_change(|change| change.is_holding_edit(path_names));
            if is_of_unsettled_rename {
                lock(&self.paths_left_in_spool).push(path_names.to_vec());
            }
            !is_of_unsettled_rename
        })?;
        self.save_unowned_spool_writes()
    }

    /// Move each spooled write that `should_flush` takes by its path into the
    /// outbox, asking the person before it sends.
    fn flush_spooled_writes(
        &self,
        should_flush: impl FnMut(&[String]) -> bool,
    ) -> Result<(), SessionFolderError> {
        self.spool
            .drain(should_flush, |finished_write| {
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

    /// Move into the outbox each write that
    /// [`flush_spool_into_outbox`](Self::flush_spool_into_outbox) left in the
    /// spool for the settled rename of `from_path_names` to `to_path_names`,
    /// then drop those files from `paths_left_in_spool` and save it. A move
    /// that fails keeps them there.
    fn flush_writes_left_in_spool(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Result<(), SessionFolderError> {
        let is_of_rename = |path_names: &[String]| {
            path_names.starts_with(from_path_names) || path_names.starts_with(to_path_names)
        };
        let has_left_write = lock(&self.paths_left_in_spool)
            .iter()
            .any(|path_names| is_of_rename(path_names));
        if !has_left_write {
            return Ok(());
        }
        self.flush_spooled_writes(is_of_rename)?;
        lock(&self.paths_left_in_spool).retain(|path_names| !is_of_rename(path_names));
        self.save_unowned_spool_writes()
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
        for state_file_path in [
            self.ids_file_path.clone(),
            self.served_versions_file_path.clone(),
            self.state_folder_path.join(UNOWNED_SPOOL_WRITES_FILE_NAME),
        ] {
            match std::fs::remove_file(&state_file_path) {
                Ok(()) => {}
                Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => {}
                Err(io_error) => return Err(SessionFolderError::StateFolder(io_error)),
            }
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
    /// connection and return `None` to retry the call on the next
    /// connection. A timed-out or stream-limited call fails alone and
    /// the connection stands.
    fn handle_call_error(
        &self,
        call_error: FileServiceCallError,
        connection_generation: u64,
    ) -> Option<SessionFolderError> {
        match classify_call_failure(call_error) {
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

    /// Start a new send of each edit under `path_names` whose last send failed.
    fn retry_failed_sends_under(&self, path_names: &[String]) {
        if self.outbox.clear_failed_sends_under(path_names) {
            self.wake_outbox_sender();
        }
    }

    /// The attributes of the entry `path_names`, when the viewer holds them and
    /// no change of the entry on desk is known since.
    fn find_kept_attributes(&self, path_names: &[String]) -> Option<FileServiceAttributes> {
        match lock(&self.kept_entries).plan_change_entry(path_names) {
            KeptEntryPlan::Answered(attributes) => Some(attributes),
            KeptEntryPlan::NotFound | KeptEntryPlan::AskDesk | KeptEntryPlan::ListParentFolder => {
                None
            }
        }
    }

    /// The entries at the two paths of a rename, when the viewer holds what
    /// stands at both.
    fn find_kept_rename_ends(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Option<RenameEnds> {
        let source_attributes = self.find_kept_attributes(from_path_names)?;
        let replaced_attributes = match lock(&self.kept_entries).plan_change_entry(to_path_names) {
            KeptEntryPlan::Answered(attributes) => Some(attributes),
            KeptEntryPlan::NotFound => None,
            KeptEntryPlan::AskDesk | KeptEntryPlan::ListParentFolder => return None,
        };
        Some(RenameEnds {
            source_attributes,
            replaced_attributes,
        })
    }

    /// Whether a rename over the file `to_path_names` replaces a version other
    /// than the served version of the file ([`IdTable::find_served_file`]).
    /// `replaced_attributes` is the file that stands there, and `None` without
    /// one. A replaced file with the identity of `source_attributes` is the
    /// renamed file itself, and gives `false`. Example: an app reads
    /// `notes.txt` at `version-1`, desk then holds `version-2`, and the app
    /// renames `notes.txt.new` over `notes.txt`: `true`.
    fn is_replaced_file_changed_since_served(
        &self,
        to_path_names: &[String],
        source_attributes: &FileServiceAttributes,
        replaced_attributes: Option<&FileServiceAttributes>,
    ) -> bool {
        let Some(replaced_attributes) = replaced_attributes else {
            return false;
        };
        let is_renamed_file = !source_attributes.entry_identity_key.is_empty()
            && replaced_attributes.entry_identity_key == source_attributes.entry_identity_key;
        if is_renamed_file {
            return false;
        }
        self.find_served_file(to_path_names)
            .is_some_and(|served_file| served_file.file_version != replaced_attributes.file_version)
    }

    /// The connection to desk that stands now, or `None` while none stands.
    fn find_live_connection(&self) -> Option<LiveConnection> {
        match &*lock(&self.connection_slot) {
            ConnectionSlot::Live {
                connection,
                connection_generation,
            } => Some(LiveConnection {
                connection: Arc::clone(connection),
                connection_generation: *connection_generation,
            }),
            _ => None,
        }
    }

    /// Whether no connection to desk stands.
    fn is_link_down(&self) -> bool {
        !matches!(&*lock(&self.connection_slot), ConnectionSlot::Live { .. })
    }

    /// Ensure one live connection for a call that started at
    /// `call_start`: the one that stands, or the one that a dial inside the
    /// call's wait window gives. After a dial that desk did not answer, the call
    /// ends at once with [`SessionFolderError::Unreachable`] until the outbox
    /// sender reaches desk again.
    fn ensure_live_connection(
        self: &Arc<Self>,
        call_start: Instant,
    ) -> Result<LiveConnection, SessionFolderError> {
        self.wait_for_connection(call_start, false, false)
    }

    /// [`ensure_live_connection`](Self::ensure_live_connection) for a call that
    /// the state folder can answer. Ends at once with
    /// [`SessionFolderError::Unreachable`] while no connection stands and a dial
    /// attempt failed since the last connection. A dial of this call ends at its
    /// first failed attempt, and the outbox sender dials on. Example: after a
    /// restart with no network, the first read of the folder root gets
    /// `Unreachable` as soon as the connect fails, not after the wait window.
    fn ensure_live_connection_for_held_answer(
        self: &Arc<Self>,
        call_start: Instant,
    ) -> Result<LiveConnection, SessionFolderError> {
        self.wait_for_connection(call_start, false, true)
    }

    /// [`ensure_live_connection`](Self::ensure_live_connection), which with
    /// `should_dial_unreachable` dials a desk that did not answer the last dial,
    /// and with `has_held_answer` waits as
    /// [`ensure_live_connection_for_held_answer`](Self::ensure_live_connection_for_held_answer)
    /// does.
    fn wait_for_connection(
        self: &Arc<Self>,
        call_start: Instant,
        should_dial_unreachable: bool,
        has_held_answer: bool,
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
                ConnectionSlot::Idle | ConnectionSlot::Dialing
                    if has_held_answer
                        && self
                            .has_dial_attempt_failed_since_connection
                            .load(Ordering::SeqCst) =>
                {
                    return Err(SessionFolderError::Unreachable);
                }
                ConnectionSlot::Idle | ConnectionSlot::Dialing
                    if !should_dial_unreachable
                        && self.is_server_unreachable.load(Ordering::SeqCst) =>
                {
                    return Err(SessionFolderError::Unreachable);
                }
                ConnectionSlot::Idle => {
                    if Instant::now() >= deadline {
                        return Err(SessionFolderError::Unreachable);
                    }
                    *slot = ConnectionSlot::Dialing;
                    drop(slot);
                    return self.dial_as_dialer(call_start, deadline, has_held_answer);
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
        let file_attributes = self.find_held_file_attributes(path_names, file_version);
        for (block_offset, block_slice) in fetched_bytes.chunks(block_byte_count).enumerate() {
            let block_index = first_block_index + block_offset as u64;
            if let Err(store_error) = self.range_cache.put_block(
                path_names,
                file_version,
                block_index,
                block_slice,
                file_attributes,
                || self.read_edit_base_change_count(),
                |path_names, file_version| self.is_edit_base(path_names, file_version),
            ) {
                tracing::warn!("a range cache block did not store: {store_error}");
            }
        }
    }

    /// The attributes that the kept entries have of the file `path_names` at
    /// `file_version`.
    fn find_held_file_attributes(
        &self,
        path_names: &[String],
        file_version: &str,
    ) -> Option<HeldFileAttributes> {
        lock(&self.kept_entries)
            .find_attributes(path_names)
            .filter(|attributes| attributes.file_version == file_version)
            .map(|attributes| HeldFileAttributes {
                file_length_bytes: attributes.file_length_bytes,
                unix_mode: attributes.unix_mode,
                modified_time_unix_ns: attributes.modified_time_unix_ns,
            })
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
        let covered_blocks: BTreeSet<u64> =
            saved_write.map(list_covered_blocks).unwrap_or_default();
        let mut moved_blocks = covered_blocks.clone();
        moved_blocks.extend(
            self.range_cache
                .list_block_indexes(old_version.path_names, old_version.file_version),
        );
        let new_attributes =
            self.find_held_file_attributes(new_version.path_names, new_version.file_version);
        for block_index in moved_blocks {
            let old_byte_count = old_version.compute_block_byte_count(block_index);
            let new_byte_count = new_version.compute_block_byte_count(block_index);
            let block_start = block_index * RANGE_CACHE_BLOCK_BYTE_COUNT;
            let has_saved_bytes = saved_write.is_some_and(|saved_write| {
                saved_write
                    .snapshot
                    .has_bytes_between(block_start, block_start + new_byte_count)
            });
            if old_byte_count == new_byte_count && !has_saved_bytes {
                if let Err(move_error) = self.range_cache.move_block(
                    old_version,
                    new_version,
                    block_index,
                    new_attributes,
                    || self.read_edit_base_change_count(),
                    |path_names, file_version| self.is_edit_base(path_names, file_version),
                ) {
                    tracing::warn!("a range cache block did not move: {move_error}");
                }
                continue;
            }
            let cached_bytes = self.range_cache.read_block(
                old_version.path_names,
                old_version.file_version,
                block_index,
                old_byte_count,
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
            block_bytes.resize(new_byte_count as usize, 0);
            let overlay_result = saved_write.map_or(Ok(()), |saved_write| {
                saved_write.snapshot.overlay_into(
                    &saved_write.data_file,
                    block_start,
                    &mut block_bytes,
                )
            });
            let store_result = overlay_result.and_then(|()| {
                self.range_cache.put_block(
                    new_version.path_names,
                    new_version.file_version,
                    block_index,
                    &block_bytes,
                    new_attributes,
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

    /// Fetch `count` bytes at the first key's block with one call at
    /// `call_urgency`. With `call_deadline`, the call ends at that time; with
    /// `None`, each read of the call has a separate idle timeout. A lost link
    /// generation or a changed path stamp returns `LinkChanged`. A
    /// different file version or an incomplete range returns
    /// `VersionChanged`.
    fn fetch_missing_run(
        self: &Arc<Self>,
        first: &RangeFetchKey,
        count: u64,
        call_start: Instant,
        call_deadline: Option<Instant>,
        call_urgency: &CallUrgency,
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
            call_deadline,
            call_urgency,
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
            Err(call_error) => match self.handle_call_error(call_error, connection_generation) {
                Some(session_error) => Err(session_error),
                None => Ok(RangeFetchOutcome::LinkChanged),
            },
        }
    }

    /// Note that an app reads `read_blocks` of one file version, and start the
    /// calls for the blocks that [`ReadAhead`] names. A block that the cache
    /// holds or that another call fetches gets no call.
    fn start_read_ahead(
        self: &Arc<Self>,
        path_names: &[String],
        file_version: &str,
        file_length_bytes: u64,
        read_blocks: std::ops::Range<u64>,
    ) {
        let (window, call_block_count) = {
            let mut read_ahead = lock(&self.read_ahead);
            let window = read_ahead.note_read(
                path_names,
                file_version,
                read_blocks,
                file_length_bytes.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT),
            );
            (window, read_ahead.get_call_block_count())
        };
        let mut new_calls: Vec<ReadAheadCall> = Vec::new();
        let mut call_number = 0;
        for block_index in window {
            let fetch_key = RangeFetchKey {
                path_names: path_names.to_vec(),
                file_version: file_version.to_string(),
                block_index,
            };
            let block_byte_count = RANGE_CACHE_BLOCK_BYTE_COUNT
                .min(file_length_bytes - block_index * RANGE_CACHE_BLOCK_BYTE_COUNT);
            match new_calls.last_mut() {
                Some(ReadAheadCall::FileBlocks {
                    fetch_keys,
                    byte_count,
                    call_urgency,
                }) if (fetch_keys.len() as u64) < call_block_count
                    && fetch_keys
                        .last()
                        .is_some_and(|last_key| last_key.block_index + 1 == block_index) =>
                {
                    let claim = RangeFetchClaim {
                        call_number,
                        call_urgency: call_urgency.clone(),
                        answer_byte_offset: *byte_count,
                        block_byte_count,
                    };
                    if self.claim_block_ahead(&fetch_key, claim) {
                        fetch_keys.push(fetch_key);
                        *byte_count += block_byte_count;
                    }
                }
                _ => {
                    let call_urgency = CallUrgency::background();
                    call_number = self.take_range_fetch_call_number();
                    let claim = RangeFetchClaim {
                        call_number,
                        call_urgency: call_urgency.clone(),
                        answer_byte_offset: 0,
                        block_byte_count,
                    };
                    if self.claim_block_ahead(&fetch_key, claim) {
                        new_calls.push(ReadAheadCall::FileBlocks {
                            fetch_keys: vec![fetch_key],
                            byte_count: block_byte_count,
                            call_urgency,
                        });
                    }
                }
            }
        }
        self.queue_read_ahead_calls(new_calls);
    }

    /// Note that an app reads the small file at `path_names`, and start the calls
    /// for what [`SmallFileWalks`] names. A file that the cache holds or that
    /// another call fetches gets no call. Does nothing while no connection
    /// stands.
    fn start_small_file_read_ahead(self: &Arc<Self>, path_names: &[String]) {
        if self.is_link_down() {
            return;
        }
        let (is_link_slow, call_block_count) = {
            let read_ahead = lock(&self.read_ahead);
            (read_ahead.is_link_slow(), read_ahead.get_call_block_count())
        };
        let window_files = {
            let mut small_file_walks = lock(&self.small_file_walks);
            let kept_entries = lock(&self.kept_entries);
            small_file_walks.note_read(&kept_entries, path_names, is_link_slow)
        };
        let mut new_calls = split_small_files_into_calls(
            window_files,
            call_block_count * RANGE_CACHE_BLOCK_BYTE_COUNT,
        );
        for read_ahead_call in &mut new_calls {
            if let ReadAheadCall::SmallFiles {
                small_files,
                call_urgency,
            } = read_ahead_call
            {
                let call_number = self.take_range_fetch_call_number();
                let mut answer_byte_offset = 0;
                small_files.retain(|small_file| {
                    let claim = RangeFetchClaim {
                        call_number,
                        call_urgency: call_urgency.clone(),
                        answer_byte_offset,
                        block_byte_count: small_file.byte_count,
                    };
                    let is_claimed =
                        self.claim_block_ahead(&build_small_file_key(small_file), claim);
                    if is_claimed {
                        answer_byte_offset += small_file.byte_count;
                    }
                    is_claimed
                });
            }
        }
        new_calls.retain(|read_ahead_call| match read_ahead_call {
            ReadAheadCall::SmallFiles { small_files, .. } => !small_files.is_empty(),
            ReadAheadCall::FileBlocks { .. } | ReadAheadCall::FolderListing { .. } => true,
        });
        self.queue_read_ahead_calls(new_calls);
    }

    /// Note that an app looks into the folder at `folder_path_names`, and start the
    /// listing that [`FolderWalks`] names. Does nothing for a folder whose listing
    /// is kept, for the folders of a root, and while no connection stands.
    fn note_folder_look(self: &Arc<Self>, folder_path_names: &[String]) {
        if self.is_link_down() || lock(&self.kept_entries).is_folder_listed(folder_path_names) {
            return;
        }
        let walked_parent =
            lock(&self.folder_walks).note_unlisted_folder(folder_path_names, Instant::now());
        if let Some(folder_path_names) = walked_parent {
            if !self.is_root_path(&folder_path_names) {
                self.queue_read_ahead_calls(vec![ReadAheadCall::FolderListing {
                    folder_path_names,
                }]);
            }
        }
    }

    /// Return a new call number for [`RangeFetchClaim::call_number`].
    fn take_range_fetch_call_number(&self) -> u64 {
        self.next_range_fetch_call_number
            .fetch_add(1, Ordering::Relaxed)
    }

    /// Claim the block `fetch_key` for the read-ahead call of `claim`.
    /// Returns `false` for a block that the cache holds or that another call
    /// fetches. A block that the cache holds is then the last one to leave it.
    fn claim_block_ahead(&self, fetch_key: &RangeFetchKey, claim: RangeFetchClaim) -> bool {
        let mut claims = lock(&self.in_flight_range_fetches);
        if claims.contains_key(fetch_key)
            || self.range_cache.mark_block_used(
                &fetch_key.path_names,
                &fetch_key.file_version,
                fetch_key.block_index,
            )
        {
            return false;
        }
        claims.insert(fetch_key.clone(), claim);
        true
    }

    /// Queue `new_calls`, and start one thread for each waiting call that no
    /// running thread is about to take, up to [`MAX_READ_AHEAD_CALL_COUNT`]
    /// threads. When more than
    /// [`MAX_WAITING_READ_AHEAD_CALL_COUNT`] calls wait, the oldest ones go, and
    /// their blocks are free for another call.
    fn queue_read_ahead_calls(self: &Arc<Self>, new_calls: Vec<ReadAheadCall>) {
        if new_calls.is_empty() {
            return;
        }
        let mut read_ahead_calls = lock(&self.read_ahead_calls);
        read_ahead_calls.waiting_calls.extend(new_calls);
        let dropped_call_count = read_ahead_calls
            .waiting_calls
            .len()
            .saturating_sub(MAX_WAITING_READ_AHEAD_CALL_COUNT);
        for dropped_call in read_ahead_calls.waiting_calls.drain(..dropped_call_count) {
            self.finish_range_fetch_blocks(&dropped_call.list_fetch_keys());
        }
        read_ahead_calls
            .thread_handles
            .retain(|thread_handle| !thread_handle.is_finished());
        while read_ahead_calls.running_thread_count < MAX_READ_AHEAD_CALL_COUNT
            && read_ahead_calls.running_thread_count - read_ahead_calls.fetching_thread_count
                < read_ahead_calls.waiting_calls.len()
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
            for unstarted_call in std::mem::take(&mut read_ahead_calls.waiting_calls) {
                self.finish_range_fetch_blocks(&unstarted_call.list_fetch_keys());
            }
        }
    }

    /// Run the waiting read-ahead calls until none is left.
    fn run_read_ahead_calls(self: &Arc<Self>) {
        loop {
            let read_ahead_call = {
                let mut read_ahead_calls = lock(&self.read_ahead_calls);
                let Some(read_ahead_call) = read_ahead_calls.waiting_calls.pop_front() else {
                    read_ahead_calls.running_thread_count -= 1;
                    return;
                };
                read_ahead_calls.fetching_thread_count += 1;
                read_ahead_call
            };
            self.run_read_ahead_call(&read_ahead_call, Instant::now());
            lock(&self.read_ahead_calls).fetching_thread_count -= 1;
        }
    }

    /// Fetch what `read_ahead_call` names at its urgency. A connection that
    /// does not stand is dialed inside the wait window that began at
    /// `call_start`. The call runs only while a connection stands and the
    /// folder is open. Each read of a block or small files call has a separate
    /// idle timeout, and a folder listing ends with the wait window. A failed
    /// call leaves its blocks for the read that needs them.
    fn run_read_ahead_call(self: &Arc<Self>, read_ahead_call: &ReadAheadCall, call_start: Instant) {
        if !self.is_link_down() && !self.is_closed.load(Ordering::SeqCst) {
            let fetch_start = Instant::now();
            let answer_byte_count = match read_ahead_call {
                ReadAheadCall::FileBlocks {
                    fetch_keys,
                    byte_count,
                    call_urgency,
                } => {
                    let fetch_outcome = self.fetch_missing_run(
                        &fetch_keys[0],
                        *byte_count,
                        call_start,
                        None,
                        call_urgency,
                    );
                    match fetch_outcome {
                        Ok(RangeFetchOutcome::Fetched(fetched_bytes)) => {
                            Some(fetched_bytes.len() as u64)
                        }
                        _ => Some(0),
                    }
                }
                ReadAheadCall::SmallFiles {
                    small_files,
                    call_urgency,
                } => Some(self.fetch_small_files(small_files, call_start, call_urgency)),
                ReadAheadCall::FolderListing { folder_path_names } => {
                    self.list_folder_ahead(folder_path_names, call_start);
                    None
                }
            };
            if let Some(answer_byte_count) = answer_byte_count {
                lock(&self.read_ahead).note_call(answer_byte_count, fetch_start.elapsed());
            }
        }
        self.finish_range_fetch_blocks(&read_ahead_call.list_fetch_keys());
    }

    /// Fetch `small_files` with one call at `call_urgency`. Each file that
    /// arrives whole at its version goes into the cache, and its block is free
    /// at once. Returns the file bytes that the answer brought, 0 when no
    /// connection stands.
    fn fetch_small_files(
        self: &Arc<Self>,
        small_files: &[SmallFile],
        call_start: Instant,
        call_urgency: &CallUrgency,
    ) -> u64 {
        let Ok(LiveConnection {
            connection,
            connection_generation,
        }) = self.ensure_live_connection(call_start)
        else {
            return 0;
        };
        let start_stamp = lock(&self.kept_entries).read_stamp();
        let mut remaining_files = small_files.iter();
        let mut answer_byte_count = 0;
        let call_result = connection.read_small_files(
            &group_small_files_by_folder(small_files),
            call_urgency,
            |path_names, file_answer| {
                let Some(small_file) = remaining_files.next() else {
                    return;
                };
                let can_apply = lock(&self.kept_entries).can_apply(
                    path_names,
                    connection_generation,
                    start_stamp,
                );
                if let Ok((_, file_bytes)) = &file_answer {
                    answer_byte_count += file_bytes.len() as u64;
                }
                if let (true, Ok((range_answer, file_bytes))) = (can_apply, file_answer) {
                    self.cache_fetched_range_if_whole(
                        path_names,
                        &small_file.file_version,
                        &range_answer,
                        small_file.byte_count,
                        0,
                        file_bytes,
                    );
                }
                self.finish_range_fetch_blocks(&[build_small_file_key(small_file)]);
            },
        );
        if let Err(call_error) = call_result {
            let _ = self.handle_call_error(call_error, connection_generation);
        }
        answer_byte_count
    }

    /// List the folder at `folder_path_names` with its subfolders, and keep the
    /// answer. Desk does not list a folder of more than
    /// [`MAX_SUBFOLDER_ENTRY_COUNT`] entries.
    fn list_folder_ahead(self: &Arc<Self>, folder_path_names: &[String], call_start: Instant) {
        let Ok(LiveConnection {
            connection,
            connection_generation,
        }) = self.ensure_live_connection(call_start)
        else {
            return;
        };
        let started = lock(&self.kept_entries).read_stamp();
        let answer = connection.list_folder_until(
            folder_path_names,
            self.is_drive_root_kind(),
            Some(MAX_SUBFOLDER_ENTRY_COUNT as u64),
            true,
            call_start + UNREACHABLE_READ_WAIT_DURATION,
            &CallUrgency::background(),
        );
        match answer {
            Ok(listed_folders) => lock(&self.kept_entries).store_listing_answer(
                &listed_folders,
                connection_generation,
                started,
            ),
            Err(call_error) => {
                let _ = self.handle_call_error(call_error, connection_generation);
            }
        }
    }

    /// Take the read-ahead call that holds the block `fetch_key` when that call
    /// still waits for a thread. A call for blocks of one file runs on this
    /// thread. A call for small files gives the one file up. Returns whether
    /// there was such a call.
    fn take_from_waiting_read_ahead_call(
        self: &Arc<Self>,
        fetch_key: &RangeFetchKey,
        call_start: Instant,
    ) -> bool {
        let file_blocks_call = {
            let mut read_ahead_calls = lock(&self.read_ahead_calls);
            let call_index = read_ahead_calls
                .waiting_calls
                .iter()
                .position(|waiting_call| waiting_call.list_fetch_keys().contains(fetch_key));
            let Some(call_index) = call_index else {
                return false;
            };
            match &mut read_ahead_calls.waiting_calls[call_index] {
                ReadAheadCall::SmallFiles { small_files, .. } => {
                    small_files.retain(|small_file| build_small_file_key(small_file) != *fetch_key);
                    if small_files.is_empty() {
                        read_ahead_calls.waiting_calls.remove(call_index);
                    }
                    None
                }
                _ => read_ahead_calls.waiting_calls.remove(call_index),
            }
        };
        match file_blocks_call {
            Some(read_ahead_call) => self.run_read_ahead_call(&read_ahead_call, call_start),
            None => self.finish_range_fetch_blocks(std::slice::from_ref(fetch_key)),
        }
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
    /// publish `Live`, with backoff inside the call's wait window. Each failed
    /// attempt sets `has_dial_attempt_failed_since_connection` and wakes the
    /// waiters. With `should_end_at_failed_attempt`, the first failed attempt
    /// returns the slot to `Idle`, wakes the outbox sender to dial, and ends
    /// the call with [`SessionFolderError::Unreachable`].
    fn dial_as_dialer(
        self: &Arc<Self>,
        call_start: Instant,
        deadline: Instant,
        should_end_at_failed_attempt: bool,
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
            let is_release_refused = matches!(
                dial_outcome,
                Err(FileServiceDialError::NotAdmitted(
                    CliError::OutdatedServer { .. } | CliError::OutdatedKoshi { .. }
                ))
            );
            *lock(&self.release_refused_redial_at) =
                is_release_refused.then(|| Instant::now() + RELEASE_REFUSED_REDIAL_WAIT_DURATION);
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
                Err(FileServiceDialError::NotAdmitted(
                    release_refusal @ (CliError::OutdatedServer { .. }
                    | CliError::OutdatedKoshi { .. }),
                )) => {
                    self.end_unanswered_dial();
                    return Err(SessionFolderError::GrantRefused {
                        message: release_refusal.to_string(),
                    });
                }
                Err(dial_refusal) if dial_refusal.is_lasting_refusal() => {
                    let message = dial_refusal.to_string();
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
                self.has_dial_attempt_failed_since_connection
                    .store(true, Ordering::SeqCst);
                self.connection_slot_changed.notify_all();
                if should_end_at_failed_attempt && !self.is_closed.load(Ordering::SeqCst) {
                    self.set_slot_idle();
                    self.is_redial_due.store(true, Ordering::SeqCst);
                    self.wake_outbox_sender();
                    return Err(SessionFolderError::Unreachable);
                }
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
            lock(&self.kept_entries).set_current_connection(
                connection_generation,
                admitted_connection.share_last_answer_number(),
            );
            lock(&self.folder_walks).clear();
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
            self.has_dial_attempt_failed_since_connection
                .store(false, Ordering::SeqCst);
            drop(connection_slot);
            self.connection_slot_changed.notify_all();
            tracing::info!("the file service connection dialed");
            self.set_server_unreachable(false);
            self.retry_failed_sends_under(&[]);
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
    /// The connection ended; the caller retries on a fresh dial
    /// inside its wait window.
    EndConnection,
}

/// Classify one failed call. A connection that ended, before or after the
/// request was written, ends the connection. A timeout, a slot wait that
/// timed out, or the stream limit fails that call alone.
fn classify_call_failure(call_error: FileServiceCallError) -> CallFailure {
    match call_error {
        FileServiceCallError::Refused(refusal) => {
            CallFailure::FailCall(SessionFolderError::Refused(refusal))
        }
        FileServiceCallError::MalformedAnswer { error_detail } => {
            CallFailure::FailCall(SessionFolderError::MalformedAnswer { error_detail })
        }
        FileServiceCallError::CallTimedOut
        | FileServiceCallError::NotSent(
            CallNotSentReason::SlotWaitTimedOut
            | CallNotSentReason::StreamLimitReached
            | CallNotSentReason::SendWaitTimedOut
            | CallNotSentReason::StreamRefused(_),
        ) => CallFailure::FailCall(SessionFolderError::Unreachable),
        FileServiceCallError::ConnectionEnded
        | FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded) => {
            CallFailure::EndConnection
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
        FileServiceCallError::CallTimedOut
        | FileServiceCallError::NotSent(
            CallNotSentReason::SlotWaitTimedOut
            | CallNotSentReason::StreamLimitReached
            | CallNotSentReason::SendWaitTimedOut
            | CallNotSentReason::StreamRefused(_),
        ) => RootKindFailure::EndDial(SessionFolderError::Unreachable),
        FileServiceCallError::ConnectionEnded
        | FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded) => {
            RootKindFailure::RetryDial
        }
    }
}

/// Apply `watch_record` to the kept entries, and hand its change to the change
/// events. A record about a name that the viewer's own running change holds waits
/// for the end of that change ([`OwnNameChange`]). `connection_slot` stays locked
/// until the kept entries hold it. A record with a folder path that breaks a name
/// rule changes nothing.
fn take_watch_record(
    shared: &SharedSessionFolder,
    connection_slot: MutexGuard<'_, ConnectionSlot>,
    watch_record: FileServiceWatchRecord,
) {
    let Some(watch_record) = watch_record.into_valid_record() else {
        return;
    };
    let mut kept_entries = lock(&shared.kept_entries);
    let due_records = kept_entries.hold_watch_record(watch_record);
    let reported_changes = apply_watch_records(&mut kept_entries, &due_records);
    drop(kept_entries);
    drop(connection_slot);
    for reported_change in reported_changes {
        send_reported_change(shared, reported_change);
    }
}

/// A change that a watch record reported.
struct ReportedChange {
    change: SessionMachineChange,
    /// The version of the entry after the change.
    file_version: Option<String>,
    /// Whether the viewer keeps the listing of the folder of the entry.
    is_folder_kept: bool,
}

/// Apply `watch_records` to `kept_entries`, in order. Gives the changes that they
/// report.
fn apply_watch_records(
    kept_entries: &mut KeptEntries,
    watch_records: &[FileServiceWatchRecord],
) -> Vec<ReportedChange> {
    watch_records
        .iter()
        .filter_map(|watch_record| apply_watch_record(kept_entries, watch_record))
        .collect()
}

/// Apply `watch_record` to `kept_entries`. Gives the change that it reports.
fn apply_watch_record(
    kept_entries: &mut KeptEntries,
    watch_record: &FileServiceWatchRecord,
) -> Option<ReportedChange> {
    let described_change = kept_entries.describe_change(watch_record);
    let reported_change = described_change.map(|(change, file_version)| {
        let is_folder_kept = change
            .path_names
            .split_last()
            .is_some_and(|(_, folder_path_names)| kept_entries.is_folder_kept(folder_path_names));
        ReportedChange {
            change,
            file_version,
            is_folder_kept,
        }
    });
    kept_entries.apply_watch_record(watch_record);
    reported_change
}

/// Hand `reported_change` to the change events. The folder of the change gets an
/// id when the viewer keeps its listing.
fn send_reported_change(shared: &SharedSessionFolder, reported_change: ReportedChange) {
    let ReportedChange {
        change,
        file_version,
        is_folder_kept,
    } = reported_change;
    if is_folder_kept {
        shared.assign_parent_folder_id(&change.path_names);
    }
    let is_desk_entry_present =
        !matches!(change.change_kind, SessionMachineChangeKind::Removed { .. });
    if is_desk_entry_present && shared.local_store.lookup(&change.path_names).is_some() {
        shared.remove_local_file_that_desk_has(&change.path_names);
    }
    let mut change_events = lock(&shared.change_events);
    let has_unsent_edit = shared
        .outbox
        .entry_meta_for_path(&change.path_names)
        .is_some()
        || shared.spool.describe(&change.path_names).is_some();
    change_events.note_reported_change(change, file_version, has_unsent_edit);
}

/// A change of the viewer's own that runs and gives names an entry, takes one from
/// them, or sets the mode or the times of the entry that they name. Dropping it
/// ends the change: the watch records that arrived about those names meanwhile are
/// applied, and each change that is not the viewer's own goes to the change events.
/// The thread that drops it holds no lock of the folder.
struct OwnNameChange {
    shared: Arc<SharedSessionFolder>,
    paths: Vec<Vec<String>>,
}

impl OwnNameChange {
    /// Begin the change of the names `paths`, before its first call to desk.
    fn begin(shared: &Arc<SharedSessionFolder>, paths: Vec<Vec<String>>) -> Self {
        lock(&shared.kept_entries).begin_own_name_change(&paths);
        OwnNameChange {
            shared: Arc::clone(shared),
            paths,
        }
    }
}

impl Drop for OwnNameChange {
    fn drop(&mut self) {
        let mut kept_entries = lock(&self.shared.kept_entries);
        let ended_records = kept_entries.end_own_name_change(&self.paths);
        let reported_changes = apply_watch_records(&mut kept_entries, &ended_records);
        drop(kept_entries);
        for reported_change in reported_changes {
            send_reported_change(&self.shared, reported_change);
        }
    }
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

/// How a session folder opens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    /// Each unfinished write enters the outbox, each waiting entry asks the
    /// person, and the outbox sender starts.
    Fresh,
    /// The spool and every entry keep their state, the spooled writes that
    /// no app owned come back ([`UNOWNED_SPOOL_WRITES_FILE_NAME`]), and the
    /// outbox sender starts.
    Resumed,
    /// Each unfinished write enters the outbox, and no sender starts.
    ToKeepCopies,
}

/// The copy of one waiting edit on this machine.
#[derive(Debug)]
pub struct KeptWaitingCopy {
    /// The file's path on the server.
    pub path_names: Vec<String>,
    /// Where the copy is, or why there is none.
    pub copy_result: Result<PathBuf, String>,
}

/// One session folder: the viewer-side state of one saved server.
pub struct SessionFolder {
    state_lease: std::sync::RwLock<Option<LockedFile>>,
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
            OpenMode::Fresh,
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
            OpenMode::Fresh,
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
            OpenMode::Resumed,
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
            OpenMode::Resumed,
            session_folder_idle_minutes,
        )
    }

    fn open_with_mode(
        state_directory: &Path,
        saved_server: &SavedServer,
        open_mode: OpenMode,
        session_folder_idle_minutes: u32,
    ) -> Result<SessionFolder, SessionFolderError> {
        let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref() else {
            return Err(SessionFolderError::NoCertificateFingerprint);
        };
        let state_folder_path =
            resolve_session_folder_state_path(state_directory, certificate_fingerprint);
        koshi_paths::ensure_private_directory(&resolve_session_folder_states_path(state_directory))
            .map_err(SessionFolderError::StateFolder)?;
        let lease = take_state_folder_lock(&state_folder_path.with_extension("lock"))
            .map_err(SessionFolderError::StateFolder)?;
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
        let served_versions_file_path = id_table::resolve_served_versions_file_path(&ids_file_path);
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
            id_file_writers: Mutex::new(IdFileWriters {
                ids_append_file: Some(ids_append_file),
                served_versions: ServedVersionsWriter {
                    append_file: None,
                    is_file_behind: false,
                    write_failure_warning: WarningRateLimiter::new(),
                },
            }),
            ids_file_path,
            served_versions_file_path,
            id_state_error: Mutex::new(None),
            range_cache,
            in_flight_range_fetches: Mutex::new(HashMap::new()),
            next_range_fetch_call_number: AtomicU64::new(0),
            in_flight_range_fetches_changed: Condvar::new(),
            read_ahead: Mutex::new(ReadAhead::default()),
            small_file_walks: Mutex::new(SmallFileWalks::default()),
            folder_walks: Mutex::new(FolderWalks::default()),
            read_ahead_calls: Mutex::new(ReadAheadCalls::default()),
            root_kind: Mutex::new(None),
            watch_reader_handle: Mutex::new(None),
            is_closed: AtomicBool::new(false),
            state_folder_path: state_folder_path.clone(),
            running_changes: RunningChanges::from_pending_renames(pending_renames),
            spool,
            paths_left_in_spool: Mutex::new(Vec::new()),
            unowned_spool_writes_save: Mutex::new(()),
            outbox,
            local_store,
            is_sender_closed: AtomicBool::new(false),
            sender_wake: Mutex::new(0),
            sender_wake_changed: Condvar::new(),
            quiet_finish_time_by_entry_id: Mutex::new(BTreeMap::new()),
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
            has_dial_attempt_failed_since_connection: AtomicBool::new(false),
            release_refused_redial_at: Mutex::new(None),
            hidden_name_folders: Mutex::new(BTreeSet::new()),
            signal_listener: OnceLock::new(),
        });
        let folder = SessionFolder {
            state_lease: std::sync::RwLock::new(Some(lease)),
            shared,
        };
        folder.shared.finish_queued_renames()?;
        folder.shared.move_local_files_of_desk_names_to_outbox()?;
        if open_mode == OpenMode::Resumed {
            folder.shared.resume_unowned_spool_writes()?;
        } else {
            folder.shared.flush_spool_into_outbox()?;
        }
        if open_mode == OpenMode::ToKeepCopies {
            return Ok(folder);
        }
        if open_mode == OpenMode::Fresh {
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
        match self.shared.wait_for_changes(&is_blocking, call_start) {
            // A rename with a lost answer stays unsettled while no connection
            // stands, and the names answer as they were before it.
            Err(SessionFolderError::Unreachable) if self.shared.is_link_down() => {
                return read_names();
            }
            waited => waited?,
        };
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
    /// each open, as `read_entry_attributes` does. With `is_opened_to_read`,
    /// a file with bytes of which the viewer holds none opens only while a
    /// connection stands.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn open_file(
        &self,
        entry_id: u64,
        is_opened_to_read: bool,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let call_start = Instant::now();
        let attributes = self.read_entry_attributes(entry_id)?;
        if is_opened_to_read
            && attributes.file_length_bytes > 0
            && self.shared.is_link_down()
            && !self.holds_file_bytes(entry_id, &attributes.file_version)?
        {
            let _lease = self.begin_call()?;
            self.shared.ensure_live_connection(call_start)?;
        }
        Ok(attributes)
    }

    /// Whether the viewer holds a byte of the version `file_version` of the file
    /// `entry_id`: in the viewer's own store, in an edit, or in the cache.
    fn holds_file_bytes(
        &self,
        entry_id: u64,
        file_version: &str,
    ) -> Result<bool, SessionFolderError> {
        let path_names = self.shared.resolve_entry_path_names(entry_id)?;
        Ok(self.shared.local_store.lookup(&path_names).is_some()
            || self.shared.describe_local_edits(&path_names).is_some()
            || !self
                .shared
                .range_cache
                .list_block_indexes(&path_names, file_version)
                .is_empty())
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
            let folder_listing = self.read_between_changes(
                |change| change.is_moving_name_in(folder_path_names),
                call_start,
                || self.list_folder_at(folder_entry_id, folder_path_names, call_start),
            )?;
            self.shared.tell_hidden_names(
                folder_path_names,
                &folder_listing.unrepresentable_entry_names,
            );
            Ok(folder_listing)
        })
    }

    /// List the folder `folder_entry_id`, which stands at `folder_path_names`.
    /// While desk is not reachable and no listing of the folder is kept, the
    /// names that lead to files of the state folder answer, as a partial
    /// listing.
    ///
    /// # Errors
    /// [`SessionFolderError::Unreachable`] for such a folder with no name to
    /// show,
    /// and the refused and connection errors of the module rules.
    fn list_folder_at(
        &self,
        folder_entry_id: u64,
        folder_path_names: &[String],
        call_start: Instant,
    ) -> Result<FolderListing, SessionFolderError> {
        match self.list_reachable_folder_at(folder_entry_id, folder_path_names, call_start) {
            Err(SessionFolderError::Unreachable) => self
                .present_held_listing(folder_path_names, self.list_held_names(folder_path_names)),
            desk_answer => desk_answer,
        }
    }

    /// The partial listing of the folder `folder_path_names` from `held_names`,
    /// the names that lead to files of the state folder.
    ///
    /// # Errors
    /// [`SessionFolderError::Unreachable`] when the listing shows no name.
    fn present_held_listing(
        &self,
        folder_path_names: &[String],
        held_names: Vec<FileServiceEntry>,
    ) -> Result<FolderListing, SessionFolderError> {
        let held_listing = self.present_listing(
            folder_path_names,
            FolderListing {
                entries: held_names,
                unrepresentable_entry_names: Vec::new(),
                is_partial: true,
            },
        );
        if held_listing.entries.is_empty() {
            return Err(SessionFolderError::Unreachable);
        }
        Ok(held_listing)
    }

    /// The listing of the folder `folder_entry_id`, from the kept entries or
    /// from desk. While no connection stands, the names that lead to files of
    /// the state folder answer once a dial attempt fails
    /// ([`SharedSessionFolder::ensure_live_connection_for_held_answer`]).
    ///
    /// # Errors
    /// The refused and connection errors of the module rules.
    fn list_reachable_folder_at(
        &self,
        folder_entry_id: u64,
        folder_path_names: &[String],
        call_start: Instant,
    ) -> Result<FolderListing, SessionFolderError> {
        loop {
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let is_drive_root =
                folder_entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind();
            if is_drive_root && !self.shared.is_link_down() {
                return self.drive_root_listing(call_start);
            }
            let plan = lock(&self.shared.kept_entries).plan_list_folder(folder_path_names);
            if let KeptListPlan::Answered(known_listing) = plan {
                return Ok(self.present_listing(
                    folder_path_names,
                    FolderListing {
                        entries: known_listing.entries,
                        unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                        is_partial: false,
                    },
                ));
            }
            let held_names = if self.shared.is_link_down() {
                self.list_held_names(folder_path_names)
            } else {
                Vec::new()
            };
            let connect_result = if held_names.is_empty() {
                self.shared.ensure_live_connection(call_start)
            } else {
                self.shared
                    .ensure_live_connection_for_held_answer(call_start)
            };
            let LiveConnection {
                connection,
                connection_generation,
            } = match connect_result {
                Ok(live_connection) => live_connection,
                Err(SessionFolderError::Unreachable) if !held_names.is_empty() => {
                    return self.present_held_listing(folder_path_names, held_names);
                }
                Err(connect_error) => return Err(connect_error),
            };
            if folder_entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind() {
                return self.drive_root_listing(call_start);
            }
            self.shared.note_folder_look(folder_path_names);
            let started = lock(&self.shared.kept_entries).read_stamp();
            let answer = connection.list_folder_until(
                folder_path_names,
                self.shared.is_drive_root_kind(),
                None,
                false,
                call_start + UNREACHABLE_READ_WAIT_DURATION,
                &CallUrgency::FOREGROUND,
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
                            is_partial: false,
                        },
                        KeptListPlan::AskDesk => {
                            let requested_folder = listed_folders.swap_remove(0);
                            FolderListing {
                                entries: requested_folder.entries,
                                unrepresentable_entry_names: requested_folder
                                    .unrepresentable_entry_names,
                                is_partial: false,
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
                    if let Some(session_error) = self
                        .shared
                        .handle_call_error(call_error, connection_generation)
                    {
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
        if self.shared.local_store.lookup(path_names).is_some() {
            return Err(SessionFolderError::Refused(FileServiceRefusal::NotLink));
        }
        if entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind() {
            return Err(SessionFolderError::Refused(FileServiceRefusal::NotLink));
        }
        loop {
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let last_known_target =
                lock(&self.shared.kept_entries).find_last_known_link_target(path_names);
            if let Some(target_names) = last_known_target {
                return Ok(Some(target_names));
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.shared.ensure_live_connection(call_start)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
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
                        Some(contained_names) => {
                            lock(&self.shared.kept_entries).store_link_target(
                                path_names,
                                contained_names.clone(),
                                connection_generation,
                                started,
                            );
                            Ok(Some(contained_names))
                        }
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
                    if let Some(session_error) = self
                        .shared
                        .handle_call_error(call_error, connection_generation)
                    {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Stop admission, interrupt calls, and drain readers before releasing the state folder.
    pub fn close(&self) {
        self.shared.finish_every_quiet_file();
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

    /// Join background threads and compact the `served-versions` file and the
    /// id file. The caller holds the state lease write guard.
    fn finish_stopping_handles(&self) {
        self.shared.join_watch_reader();
        self.shared.join_read_ahead_threads();
        if let Some(sender_handle) = lock(&self.shared.sender_thread_handle).take() {
            let _ = sender_handle.join();
        }
        let mut id_file_writers = lock(&self.shared.id_file_writers);
        if let Err(write_error) = self
            .shared
            .rewrite_served_versions_file(&mut id_file_writers.served_versions)
        {
            tracing::warn!("the session folder served versions did not compact: {write_error}");
        }
        id_file_writers.ids_append_file = None;
        if lock(&self.shared.id_state_error).is_some() {
            tracing::warn!("the session folder ids remain untouched after a failed restore");
            return;
        }
        let (snapshot, _) = lock(&self.shared.id_table).render_rewrite_text();
        if let Err(write_error) =
            id_table::write_rewritten_file(&self.shared.ids_file_path, &snapshot)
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

    /// [`write_file_range`](Self::write_file_range), for a client that hears of
    /// a refused save only from a write.
    ///
    /// # Errors
    /// [`SessionFolderError::SaveRefused`] for the first write after desk refused
    /// the last save of the file. Its bytes are taken then too, and
    /// [`finish_file_when_quiet`](Self::finish_file_when_quiet) sends them when
    /// no other write follows. The errors of
    /// [`write_file_range`](Self::write_file_range) otherwise.
    pub fn write_file_range_and_report_refusal(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), SessionFolderError> {
        let mut earlier_refusal_reason = None;
        self.write_file_range_then(entry_id, start_offset_byte_count, bytes, |path_names| {
            earlier_refusal_reason = self.shared.outbox.take_refusal_reason(path_names);
            if earlier_refusal_reason.is_some() {
                self.shared.start_quiet_time(entry_id)?;
            }
            Ok(())
        })?;
        report_earlier_refusal(earlier_refusal_reason)
    }

    /// [`write_file_range`](Self::write_file_range), then
    /// [`sync_file`](Self::sync_file), under one path guard. A call that has to
    /// wait for a change of the file waits before it writes.
    ///
    /// # Errors
    /// [`SessionFolderError::SaveRefused`] as
    /// [`write_file_range_and_report_refusal`](Self::write_file_range_and_report_refusal)
    /// gives it, with the send started. The errors of both calls otherwise.
    pub fn write_and_sync_file_range(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), SessionFolderError> {
        let mut earlier_refusal_reason = None;
        self.write_file_range_then(entry_id, start_offset_byte_count, bytes, |path_names| {
            earlier_refusal_reason = self.shared.outbox.take_refusal_reason(path_names);
            self.shared
                .move_spooled_edit_to_outbox(path_names)
                .map(|_| ())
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
                self.shared.end_quiet_time(entry_id)?;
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

    /// Finish the edit of the file `entry_id` after `QUIET_FINISH_DURATION`,
    /// for a file whose app gives no sign that it is done, such as one that was
    /// only cut. A write or a [`sync_file`](Self::sync_file) of the file before
    /// then ends the wait. A file with no unfinished edit changes nothing.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id.
    pub fn finish_file_when_quiet(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _path_guard) = self.shared.lock_present_path(entry_id, Instant::now())?;
        if self.shared.spool.describe(&path_names).is_some() {
            self.shared.start_quiet_time(entry_id)?;
        }
        Ok(())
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

    /// Run [`sync_file`](Self::sync_file), and give the reason with which desk
    /// had refused the last save of the file before this call.
    fn finish_file_write(
        &self,
        entry_id: u64,
    ) -> Result<Option<SaveRefusalReason>, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, path_guard) = self.shared.lock_present_path(entry_id, Instant::now())?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            return Ok(None);
        }
        self.shared.end_quiet_time(entry_id)?;
        let earlier_refusal_reason = self.shared.outbox.find_refusal_reason(&path_names);
        let has_finished_write = self.shared.move_spooled_edit_to_outbox(&path_names)?;
        drop(path_guard);
        if has_finished_write {
            self.shared.wake_outbox_sender();
        }
        Ok(earlier_refusal_reason)
    }

    /// Set the permission bits, the times, or both of the entry `entry_id`
    /// names, and give the attributes that the folder shows for it then. An edit
    /// that desk does not have stays unsent, and the cached blocks of the file
    /// that it started from stay readable. The times of a file with such an edit
    /// become part of the edit, and desk gets them with its bytes. While a send of
    /// the entry runs, a call for a mode, or for the times of an entry with no
    /// edit, waits for `send_wait_limit` at most. `None` waits with no limit.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntrySending`] when `send_wait_limit`
    ///   passes.
    /// - The errors of [`Self::create_file`].
    pub fn set_attributes(
        &self,
        entry_id: u64,
        unix_mode: Option<u32>,
        entry_times: EntryTimes,
        send_wait_limit: Option<Duration>,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let desk_times = if self.add_times_to_edit(entry_id, entry_times)? {
            EntryTimes::default()
        } else {
            entry_times
        };
        if unix_mode.is_none() && desk_times.is_empty() {
            return self.read_entry_attributes(entry_id);
        }
        self.run_after_sends(send_wait_limit, |change_turn| {
            self.set_unclaimed_entry_attributes(entry_id, unix_mode, desk_times, change_turn)
        })
    }

    /// Make `entry_times` part of the edit of the file `entry_id` that desk does
    /// not have. An edit that waits in the outbox starts a new send. Returns
    /// `false`, with nothing changed, for empty times and for an entry with no
    /// such edit.
    fn add_times_to_edit(
        &self,
        entry_id: u64,
        entry_times: EntryTimes,
    ) -> Result<bool, SessionFolderError> {
        if entry_times.is_empty() {
            return Ok(false);
        }
        let _lease = self.begin_call()?;
        let (path_names, path_guard) = self.shared.lock_present_path(entry_id, Instant::now())?;
        let Some(edit) = self.shared.describe_local_edits(&path_names) else {
            return Ok(false);
        };
        let is_edit_finished = self.shared.spool.describe(&path_names).is_none();
        let base_length_bytes = if is_edit_finished {
            edit.logical_length_bytes
        } else {
            edit.base_file_length_bytes
        };
        self.shared
            .spool
            .set_times(
                &path_names,
                &edit.base_version,
                base_length_bytes,
                edit.base_unix_mode,
                entry_times,
            )
            .map_err(write_log_error_to_session)?;
        if is_edit_finished {
            self.shared.move_spooled_edit_to_outbox(&path_names)?;
        }
        drop(path_guard);
        if is_edit_finished {
            self.shared.wake_outbox_sender();
        }
        Ok(true)
    }

    /// Set the mode and the times on desk, with no wait: gives
    /// [`SessionFolderError::OutboxEntrySending`] while a send of the entry runs.
    /// Those of a file go into the outbox as [`waiting_names`] states.
    fn set_unclaimed_entry_attributes(
        &self,
        entry_id: u64,
        unix_mode: Option<u32>,
        entry_times: EntryTimes,
        change_turn: ChangeTurn,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let _lease = self.begin_call()?;
        let (path_names, _change_ticket) =
            self.start_entry_change(entry_id, change_turn, |path_names| {
                FolderChange::SetAttributes { path_names }
            })?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            if let Some(unix_mode) = unix_mode {
                self.shared
                    .local_store
                    .set_unix_mode(&path_names, unix_mode)
                    .map_err(local_store_error_to_session)?;
            }
            self.shared
                .local_store
                .set_times(&path_names, entry_times)
                .map_err(local_store_error_to_session)?;
            return self
                .shared
                .local_store
                .lookup(&path_names)
                .ok_or(SessionFolderError::LocalFileNotFound);
        }
        let queue_attributes = || self.queue_file_attributes(&path_names, unix_mode, entry_times);
        let call_start = Instant::now();
        loop {
            let change_route =
                self.shared
                    .route_change(&[&path_names], call_start, queue_attributes)?;
            let LiveConnection {
                connection,
                connection_generation,
            } = match change_route {
                ChangeRoute::Outbox(attributes) => {
                    return Ok(self.present_attributes(&path_names, attributes));
                }
                ChangeRoute::Desk(live_connection) => live_connection,
            };
            let _own_name_change = OwnNameChange::begin(&self.shared, vec![path_names.clone()]);
            let started = lock(&self.shared.kept_entries).read_stamp();
            let outbox_reservation = self
                .shared
                .outbox
                .reserve_entry(&path_names)
                .map_err(outbox_error_to_session)?;
            let answer = match connection.set_attributes(&path_names, None, unix_mode, entry_times)
            {
                Ok(answer) => answer,
                Err(FileServiceCallError::Refused(refusal)) => {
                    lock(&self.shared.kept_entries).mark_attributes_unknown(&path_names);
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    drop(outbox_reservation);
                    let session_error = self
                        .shared
                        .handle_call_error(call_error, connection_generation);
                    if matches!(session_error, Some(SessionFolderError::Unreachable)) {
                        if let Some(attributes) = queue_attributes()? {
                            return Ok(self.present_attributes(&path_names, attributes));
                        }
                    }
                    if let Some(session_error) = session_error {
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
            lock(&self.shared.kept_entries).settle_own_change(
                &path_names,
                Some(&answer.attributes),
                connection_generation,
                started,
            );
            if let Some(replaced_version) = &answer.replaced_version {
                self.shared.record_served_file_if_served_at(
                    &path_names,
                    &answer.attributes,
                    replaced_version,
                );
            }
            drop(path_guard);
            return Ok(self.present_attributes(&path_names, answer.attributes));
        }
    }

    /// Create an empty regular file in row `parent_entry_id`.
    /// A name of the viewer's own system, such as `.DS_Store` on macOS, is
    /// created in the local store while desk has no entry of that name.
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
        if self.is_kept_on_viewer(&path_names, Instant::now())? {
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
        let attributes = self.create_named_file(&path_names, unix_mode)?;
        let entry_id = self.shared.assign_entry_id(parent_entry_id, entry_name)?;
        if self
            .shared
            .outbox
            .entry_meta_for_path(&path_names)
            .is_none()
        {
            self.shared.record_served_file(&path_names, &attributes);
        }
        Ok(FoundEntry {
            entry_id,
            attributes: self.present_attributes(&path_names, attributes),
        })
    }

    /// Create the empty file `path_names` with `unix_mode`: on desk, or in the
    /// outbox as [`waiting_names`] states. A call whose connection ended before
    /// its answer goes into the outbox too. Waits for a send of the name.
    ///
    /// # Errors
    /// The errors of [`Self::create_file`].
    fn create_named_file(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        self.run_after_sends(None, |_| {
            self.create_server_entry(
                path_names,
                |live_connection, _, create_request_id| {
                    live_connection
                        .connection
                        .create_file(path_names, unix_mode, create_request_id)
                },
                |unanswered_create_request_id| {
                    self.queue_file_creation(path_names, unix_mode, unanswered_create_request_id)
                },
            )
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
        let attributes = self.create_server_entry(
            &path_names,
            |live_connection, _, create_request_id| {
                live_connection
                    .connection
                    .create_link(&path_names, link_target, create_request_id)
            },
            |_| Ok(None),
        )?;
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
        self.create_server_entry(
            path_names,
            |live_connection, _, create_request_id| {
                live_connection
                    .connection
                    .create_file(path_names, unix_mode, create_request_id)
            },
            |_| Ok(None),
        )
    }

    /// Create an empty folder at `path_names` on desk. Keeps its empty listing
    /// when desk watches it.
    fn create_server_folder(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        self.create_server_entry(
            path_names,
            |live_connection, started, create_request_id| {
                let folder = live_connection.connection.create_folder(
                    path_names,
                    unix_mode,
                    create_request_id,
                )?;
                let folder_attributes = folder.folder_attributes.clone();
                if folder.change_watch_number.is_some() {
                    lock(&self.shared.kept_entries).store_listing_answer(
                        &[ListedFolder {
                            folder_path_names: path_names.to_vec(),
                            entries: Vec::new(),
                            folder,
                            unrepresentable_entry_names: Vec::new(),
                        }],
                        live_connection.connection_generation,
                        started,
                    );
                }
                Ok(folder_attributes)
            },
            |_| Ok(None),
        )
    }

    /// Run `create_entry`, which creates `path_names` on desk, and keep the
    /// attributes it answers. Each run of the call carries one create request
    /// id, which this call picks. A call whose connection ended runs again on
    /// the next connection, inside one wait window, and desk answers the entry
    /// that an earlier run made
    /// ([`FileServiceCall::CreateFile`](koshi_ipc::file_service::FileServiceCall::CreateFile)).
    /// Any other entry that stands there answers `Exists`.
    ///
    /// `create_entry` takes the connection, the stamp of the kept entries
    /// before the call, and the create request id.
    ///
    /// `queue_entry` creates the entry in the outbox, or gives `None`. It runs
    /// as [`SharedSessionFolder::route_change`] states, and after a call that
    /// gave no answer. Its argument is the create request id once such a call
    /// ran, and `None` before.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when no create request id can be
    /// made, and the errors of [`Self::create_file`].
    fn create_server_entry(
        &self,
        path_names: &[String],
        create_entry: impl Fn(
            &LiveConnection,
            u64,
            CreateRequestId,
        ) -> Result<FileServiceAttributes, FileServiceCallError>,
        queue_entry: impl Fn(
            Option<CreateRequestId>,
        ) -> Result<Option<FileServiceAttributes>, SessionFolderError>,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let create_request_id = waiting_names::generate_create_request_id()?;
        let call_start = Instant::now();
        let mut has_lost_answer = false;
        loop {
            let unanswered_create_request_id = has_lost_answer.then_some(create_request_id);
            let live_connection =
                match self.shared.route_change(&[path_names], call_start, || {
                    queue_entry(unanswered_create_request_id)
                })? {
                    ChangeRoute::Outbox(attributes) => return Ok(attributes),
                    ChangeRoute::Desk(live_connection) => live_connection,
                };
            let started = lock(&self.shared.kept_entries).read_stamp();
            let create_result = create_entry(&live_connection, started, create_request_id);
            match create_result {
                Ok(attributes) => {
                    lock(&self.shared.kept_entries).settle_own_change(
                        path_names,
                        Some(&attributes),
                        live_connection.connection_generation,
                        started,
                    );
                    return Ok(attributes);
                }
                Err(FileServiceCallError::Refused(refusal)) => {
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    has_lost_answer |= !call_error.is_unsent();
                    let session_error = self
                        .shared
                        .handle_call_error(call_error, live_connection.connection_generation);
                    if matches!(session_error, Some(SessionFolderError::Unreachable)) {
                        let unanswered_create_request_id =
                            has_lost_answer.then_some(create_request_id);
                        if let Some(attributes) = queue_entry(unanswered_create_request_id)? {
                            return Ok(attributes);
                        }
                    }
                    if let Some(session_error) = session_error {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Delete the entry `entry_id` names. The delete of a folder waits until desk
    /// has each change of a name in it, for `send_wait_limit` at most. `None`
    /// waits with no limit of its own.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntrySending`] when `send_wait_limit`
    ///   passes.
    /// - [`SessionFolderError::EditIncomplete`] when a send of such a change
    ///   failed after the delete began.
    /// - [`SessionFolderError::Refused`] with `NotEmpty` for a folder with a file
    ///   that desk does not have.
    /// - The other errors of [`Self::create_file`].
    pub fn delete_entry(
        &self,
        entry_id: u64,
        send_wait_limit: Option<Duration>,
    ) -> Result<(), SessionFolderError> {
        self.retry_failed_sends_of_entry(entry_id)?;
        self.run_after_sends(send_wait_limit, |change_turn| {
            self.delete_unclaimed_entry(entry_id, change_turn)
        })
    }

    /// [`delete_entry`](Self::delete_entry), with no wait: gives
    /// [`SessionFolderError::OutboxEntrySending`] while a send of the entry runs.
    /// The version comes from what the viewer holds, and from desk when desk
    /// refuses that one or when the viewer holds none. A delete whose connection
    /// ended before its answer asks again. An entry that desk no longer has then
    /// is deleted. The delete of a file goes into
    /// the outbox as [`waiting_names`] states, and after a call that gave no
    /// answer.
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
        let call_start = Instant::now();
        let mut is_delete_sent = false;
        let mut should_ask_desk = false;
        loop {
            let change_route = self.shared.route_change(&[&path_names], call_start, || {
                let is_deletion_queued =
                    self.queue_file_deletion(entry_id, &path_names, is_delete_sent)?;
                Ok(is_deletion_queued.then_some(()))
            })?;
            let LiveConnection {
                connection,
                connection_generation,
            } = match change_route {
                ChangeRoute::Outbox(()) => return Ok(()),
                ChangeRoute::Desk(live_connection) => live_connection,
            };
            let waiting_names = self.shared.outbox.list_waiting_names_in(&path_names);
            let has_new_file = waiting_names
                .iter()
                .any(|(_, waiting_name)| matches!(waiting_name, WaitingName::File(_)));
            if has_new_file {
                return Err(SessionFolderError::Refused(FileServiceRefusal::NotEmpty));
            }
            if !waiting_names.is_empty() {
                self.shared.check_changes_sent_under(&path_names)?;
            }
            let outbox_reservation = self
                .shared
                .outbox
                .reserve_remove_subtree(&path_names)
                .map_err(outbox_error_to_session)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
            let is_earlier_delete_sent = is_delete_sent;
            let kept_attributes = if should_ask_desk {
                None
            } else {
                self.shared.find_kept_attributes(&path_names)
            };
            let has_kept_attributes = kept_attributes.is_some();
            let delete_result = match kept_attributes {
                Some(attributes) => Ok(attributes),
                None => connection
                    .read_entry_attributes(&path_names)
                    .map(|answer| answer.attributes),
            }
            .and_then(|attributes| {
                is_delete_sent = true;
                let is_folder = attributes.entry_kind == FileEntryKind::Directory;
                let deleted_version = (!is_folder).then_some(attributes.file_version.as_str());
                connection.delete_entry(&path_names, deleted_version)
            });
            match delete_result {
                Ok(()) => {}
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound))
                    if is_earlier_delete_sent => {}
                Err(FileServiceCallError::Refused(
                    FileServiceRefusal::Changed
                    | FileServiceRefusal::NotFound
                    | FileServiceRefusal::NotFolder,
                )) if has_kept_attributes => {
                    is_delete_sent = is_earlier_delete_sent;
                    should_ask_desk = true;
                    continue;
                }
                Err(FileServiceCallError::Refused(refusal)) => {
                    return Err(SessionFolderError::Refused(refusal));
                }
                Err(call_error) => {
                    drop(outbox_reservation);
                    let session_error = self
                        .shared
                        .handle_call_error(call_error, connection_generation);
                    if matches!(session_error, Some(SessionFolderError::Unreachable))
                        && self.queue_file_deletion(entry_id, &path_names, is_delete_sent)?
                    {
                        return Ok(());
                    }
                    if let Some(session_error) = session_error {
                        return Err(session_error);
                    }
                    continue;
                }
            }
            let _path_guards = self.shared.spool.lock_all_path_guards();
            lock(&self.shared.kept_entries).settle_own_change(
                &path_names,
                None,
                connection_generation,
                started,
            );
            self.shared.forget_served_file(&path_names);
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
    /// desk is not reachable. The rename succeeds at once, and the outbox holds
    /// one edit of `notes.txt` with the bytes of `notes.txt.new`.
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
    /// - [`SessionFolderError::Unreachable`] when desk does not answer and the
    ///   rename does not go into the outbox.
    /// - The errors of [`Self::create_file`].
    pub fn rename_entry(
        &self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
        send_wait_limit: Option<Duration>,
    ) -> Result<FoundEntry, SessionFolderError> {
        self.sync_file(entry_id)?;
        self.retry_failed_sends_of_entry(entry_id)?;
        self.run_after_sends(send_wait_limit, |change_turn| {
            self.rename_sent_entry(entry_id, new_parent_entry_id, new_entry_name, change_turn)
        })
    }

    /// Start a new send of each edit under the entry `entry_id` whose last send
    /// failed, while a connection stands.
    fn retry_failed_sends_of_entry(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        if !self.shared.is_link_down() {
            let path_names = self.shared.resolve_entry_path_names(entry_id)?;
            self.shared.retry_failed_sends_under(&path_names);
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
            if self.shared.local_store.lookup(&from_path_names).is_some()
                || self.is_kept_on_viewer(&to_path_names, Instant::now())?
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
            let is_queued_first = self
                .shared
                .should_queue_change(&[&from_path_names, &to_path_names]);
            if !is_queued_first {
                self.shared.check_changes_sent_under(&from_path_names)?;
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
            let rename_ids = RenameIds {
                entry_id,
                new_parent_entry_id,
                replaced_entry_id,
            };
            let mut sent_rename = None;
            let rename_result = self.run_rename(
                &change_ticket,
                rename_ids,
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
    /// `change_ticket`, then in the local state. The rename of a file goes into
    /// the outbox as [`waiting_names`] states, and after a call that gave no
    /// answer. `sent_rename` holds the rename from its call until desk answers
    /// it, and a rename whose answer was lost until this call ends.
    ///
    /// The call names the two entries as the viewer holds them, and as desk
    /// gives them when desk refuses that call or when the viewer does not hold
    /// them.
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
        let queue_rename = |sent_rename: &mut Option<PendingRename>, is_unanswered: bool| {
            let queued_attributes =
                self.queue_file_rename(rename_ids, from_path_names, to_path_names, is_unanswered)?;
            if queued_attributes.is_some() {
                clear_pending_rename(&pending_rename_path)
                    .map_err(SessionFolderError::StateFolder)?;
                *sent_rename = None;
            }
            Ok(queued_attributes)
        };
        let call_start = Instant::now();
        let mut has_lost_answer = false;
        let mut should_ask_desk = false;
        loop {
            let change_route =
                shared.route_change(&[from_path_names, to_path_names], call_start, || {
                    queue_rename(sent_rename, has_lost_answer)
                })?;
            let LiveConnection {
                connection,
                connection_generation,
            } = match change_route {
                ChangeRoute::Outbox(attributes) => return Ok(attributes),
                ChangeRoute::Desk(live_connection) => live_connection,
            };
            shared.check_changes_sent_under(from_path_names)?;
            let started = lock(&shared.kept_entries).read_stamp();
            let kept_ends = if should_ask_desk {
                None
            } else {
                shared.find_kept_rename_ends(from_path_names, to_path_names)
            };
            let has_kept_ends = kept_ends.is_some();
            let rename_ends = match kept_ends {
                Some(rename_ends) => Ok(rename_ends),
                None => read_rename_ends(&connection, from_path_names, to_path_names),
            };
            let RenameEnds {
                source_attributes,
                replaced_attributes,
            } = match rename_ends {
                Ok(rename_ends) => rename_ends,
                Err(FileServiceCallError::Refused(refusal)) => {
                    return shared.resolve_refused_rename(
                        change_ticket,
                        sent_rename.as_ref(),
                        refusal,
                    );
                }
                Err(call_error) => {
                    let session_error = shared.handle_call_error(call_error, connection_generation);
                    if matches!(session_error, Some(SessionFolderError::Unreachable)) {
                        if let Some(attributes) = queue_rename(sent_rename, has_lost_answer)? {
                            return Ok(attributes);
                        }
                    }
                    if let Some(session_error) = session_error {
                        return Err(session_error);
                    }
                    continue;
                }
            };
            if shared.is_replaced_file_changed_since_served(
                to_path_names,
                &source_attributes,
                replaced_attributes.as_ref(),
            ) {
                let Some(attributes) = queue_rename(sent_rename, has_lost_answer)? else {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::Changed));
                };
                shared.wake_outbox_sender();
                return Ok(attributes);
            }
            let path_guards = shared.spool.lock_all_path_guards();
            if shared
                .local_store
                .has_rename_collision(from_path_names, to_path_names)
            {
                return Err(SessionFolderError::Refused(FileServiceRefusal::Exists));
            }
            shared.check_changes_sent_under(from_path_names)?;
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
                Some(&pending_rename.source_attributes.entry_identity_key),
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
                    let is_about_an_end = matches!(
                        refusal,
                        FileServiceRefusal::Changed
                            | FileServiceRefusal::Exists
                            | FileServiceRefusal::NotFound
                    );
                    if has_kept_ends && is_about_an_end {
                        should_ask_desk = true;
                        continue;
                    }
                    return shared.resolve_refused_rename(
                        change_ticket,
                        sent_rename.as_ref(),
                        refusal,
                    );
                }
                Err(call_error) => {
                    drop(outbox_reservation);
                    has_lost_answer |= !call_error.is_unsent();
                    let session_error = shared.handle_call_error(call_error, connection_generation);
                    if let Some(attributes) = queue_rename(sent_rename, has_lost_answer)? {
                        return Ok(attributes);
                    }
                    if let Some(session_error) = session_error {
                        return Err(session_error);
                    }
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

    /// The server's refusal of the grant and the count of edits that wait, for
    /// a folder with such edits. The call dials the server. `None` with no
    /// waiting edit, and for a server that admits the grant or does not answer.
    pub fn find_refused_grant_with_waiting_edits(&self) -> Option<(String, usize)> {
        let waiting_edit_count = self.list_outbox_entries().len();
        if waiting_edit_count == 0 {
            return None;
        }
        let dial_error = self.shared.ensure_live_connection(Instant::now()).err()?;
        if !self.has_refused_grant() {
            return None;
        }
        Some((dial_error.to_string(), waiting_edit_count))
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
    /// An entry that is gone, that waits to be sent, or that another answer
    /// holds gives [`WaitingEditOutcome::AnsweredElsewhere`], and nothing
    /// changes.
    ///
    /// # Errors
    /// - [`SessionFolderError::OutboxEntryNotFound`] when the entry of that
    ///   number has another path.
    /// - [`SessionFolderError::EditChanged`] when the entry has another
    ///   revision.
    /// - [`SessionFolderError::AnswerNotOffered`] when the entry's state does
    ///   not offer the answer.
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
        let answer_result = self.apply_waiting_edit_answer(
            entry_number,
            path_names,
            edit_revision,
            waiting_edit_answer,
            copy_label,
        );
        match answer_result {
            // Another answer holds the entry.
            Err(SessionFolderError::OutboxEntrySending) => {
                Ok(WaitingEditOutcome::AnsweredElsewhere)
            }
            answer_result => answer_result,
        }
    }

    /// [`answer_waiting_edit`](Self::answer_waiting_edit), which gives
    /// [`SessionFolderError::OutboxEntrySending`] while a save or another answer
    /// holds the entry.
    fn apply_waiting_edit_answer(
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
        let Some(outbox_entry) = outbox
            .list_entries()
            .into_iter()
            .find(|outbox_entry| outbox_entry.entry_number == entry_number)
        else {
            return Ok(WaitingEditOutcome::AnsweredElsewhere);
        };
        if outbox_entry.path_names != path_names {
            return Err(SessionFolderError::OutboxEntryNotFound);
        }
        if outbox_entry.outbox_state == OutboxEntryState::WaitingToSend {
            return Ok(WaitingEditOutcome::AnsweredElsewhere);
        }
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
                let moved_path_names = outbox
                    .remove_entry(entry_number)
                    .map_err(outbox_error_to_session)?;
                self.shared
                    .note_dropped_entry(&outbox_entry, moved_path_names);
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

    /// Send each of `sent_edits`, an entry number with the revision that the
    /// person saw, that still asks whether to send a saved file. Every other
    /// entry stays as it is: one with a newer save, one that another answer
    /// ended, and a deletion. The outbox sender then sends each file at the
    /// version its edit started from, and an entry whose file changed on desk
    /// asks its own question.
    ///
    /// # Errors
    /// The state folder errors of the module rules. The entries before the
    /// failed one wait to be sent.
    pub fn send_waiting_edits(
        &self,
        sent_edits: &[SentWaitingEdit],
    ) -> Result<WaitingEditOutcome, SessionFolderError> {
        let _lease = self.begin_call()?;
        let revision_by_entry_number: HashMap<u64, u64> = sent_edits
            .iter()
            .map(|sent_edit| (sent_edit.entry_number, sent_edit.edit_revision))
            .collect();
        let outbox = &self.shared.outbox;
        for outbox_entry in outbox.list_entries() {
            let is_asked_to_send = revision_by_entry_number.get(&outbox_entry.entry_number)
                == Some(&outbox_entry.revision)
                && outbox_entry.outbox_state == OutboxEntryState::NeedsChoice
                && !matches!(outbox_entry.entry_kind, OutboxEntryKind::Deletion { .. });
            if !is_asked_to_send {
                continue;
            }
            match outbox.mark_entry_waiting_to_send(outbox_entry.entry_number) {
                Ok(()) | Err(OutboxError::NotFound | OutboxError::WrongState) => {}
                Err(mark_error) => return Err(outbox_error_to_session(mark_error)),
            }
            self.shared.wake_outbox_sender();
        }
        Ok(WaitingEditOutcome::Applied)
    }

    /// Open the state folder of `saved_server` under `state_directory` for
    /// [`keep_waiting_copies`](Self::keep_waiting_copies). No entry is sent.
    ///
    /// # Errors
    /// Those of [`open`](Self::open), among them a state folder that a mounted
    /// folder holds.
    pub fn open_to_keep_copies(
        state_directory: &Path,
        saved_server: &SavedServer,
    ) -> Result<SessionFolder, SessionFolderError> {
        Self::open_with_mode(
            state_directory,
            saved_server,
            OpenMode::ToKeepCopies,
            DEFAULT_SESSION_FOLDER_IDLE_MINUTES,
        )
    }

    /// Write the whole file of each waiting edit and new file into
    /// `download_directory`, under the first free name of
    /// [`format_copy_name`]. Every entry stays in the outbox. A file with a
    /// byte that this machine does not hold, and that desk does not give, has
    /// no copy.
    pub fn keep_waiting_copies(&self, download_directory: &Path) -> Vec<KeptWaitingCopy> {
        self.shared
            .outbox
            .list_entries()
            .into_iter()
            .filter(|outbox_entry| {
                !matches!(outbox_entry.entry_kind, OutboxEntryKind::Deletion { .. })
            })
            .map(|outbox_entry| KeptWaitingCopy {
                copy_result: self
                    .keep_waiting_copy(&outbox_entry, download_directory)
                    .map_err(|keep_error| keep_error.to_string()),
                path_names: outbox_entry.path_names,
            })
            .collect()
    }

    /// Write the whole file of `outbox_entry` into `download_directory`. A
    /// failure removes the file again.
    fn keep_waiting_copy(
        &self,
        outbox_entry: &OutboxEntrySummary,
        download_directory: &Path,
    ) -> Result<PathBuf, SessionFolderError> {
        let snapshot = self
            .shared
            .outbox
            .snapshot(outbox_entry.entry_number)
            .map_err(outbox_error_to_session)?;
        let file_name = outbox_entry
            .path_names
            .last()
            .ok_or(SessionFolderError::OutboxEntryNotFound)?;
        self.write_kept_file(&snapshot, download_directory, file_name)
    }

    /// Write the whole file of the edit of `snapshot` into
    /// `download_directory` under the first free name of [`format_copy_name`]
    /// for `file_name`, and give its path. The bytes go to a hidden
    /// `.koshi-partial-<random>` file first, which takes that name once it is
    /// whole and synced. No standing file is replaced. A failure removes the
    /// hidden file, and a process that stops leaves it.
    ///
    /// # Errors
    /// The errors of [`Self::copy_whole_edit`], and
    /// [`SessionFolderError::StateFolder`] for the folder and the move.
    fn write_kept_file(
        &self,
        snapshot: &outbox::OutboxSnapshot,
        download_directory: &Path,
        file_name: &str,
    ) -> Result<PathBuf, SessionFolderError> {
        std::fs::create_dir_all(download_directory).map_err(SessionFolderError::StateFolder)?;
        let mut random_bytes = [0; 16];
        getrandom::fill(&mut random_bytes).map_err(|random_error| {
            SessionFolderError::StateFolder(io::Error::other(random_error.to_string()))
        })?;
        let partial_path = download_directory.join(format!(
            ".koshi-partial-{:032x}",
            u128::from_le_bytes(random_bytes)
        ));
        let mut create_options = std::fs::OpenOptions::new();
        create_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create_options.mode(0o600);
        }
        let mut partial_file = create_options
            .open(&partial_path)
            .map_err(SessionFolderError::StateFolder)?;
        let copy_result = self.copy_whole_edit(snapshot, &mut partial_file);
        drop(partial_file);
        let kept_result = copy_result.and_then(|()| {
            move_to_free_name(&partial_path, download_directory, file_name)
                .map_err(SessionFolderError::StateFolder)
        });
        if kept_result.is_err() {
            if let Err(remove_error) = std::fs::remove_file(&partial_path) {
                tracing::warn!(%remove_error, "an unfinished kept file was not removed");
            }
        }
        kept_result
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
        let uncovered_write = self
            .shared
            .collect_uncovered_ranges(outbox_entry.entry_number, &snapshot)?;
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
        let kept_path = self.write_kept_file(&snapshot, download_directory, file_name)?;
        let remove_result = {
            let _path_guard = self.shared.spool.path_guard(&outbox_entry.path_names);
            self.check_edit_unchanged(outbox_entry).and_then(|()| {
                self.shared
                    .outbox
                    .remove_claimed_entry(&outbox_claim)
                    .map_err(outbox_error_to_session)
            })
        };
        match remove_result {
            Ok(moved_path_names) => {
                self.shared
                    .note_dropped_entry(outbox_entry, moved_path_names);
                Ok(WaitingEditOutcome::KeptOnViewer { kept_path })
            }
            Err(remove_entry_error) => {
                if let Err(remove_error) = std::fs::remove_file(&kept_path) {
                    tracing::warn!(%remove_error, "a kept file of a standing edit was not removed");
                }
                Err(remove_entry_error)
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
        self.shared
            .read_unchanged_chunks(snapshot, |start_offset_byte_count, chunk_bytes| {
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
        self.shared.ensure_live_connection(Instant::now())?;
        let (_, attributes) = self.read_desk_attributes(path_names, Instant::now())?;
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
        if let Err(delete_error) = connection.delete_entry(path_names, Some(file_version)) {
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
        self.shared.finish_every_quiet_file();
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
        // A background thread that settles a rename leaves it settled or
        // unsettled before it ends.
        self.finish_stopping_handles();
        if self.shared.running_changes.has_unsettled_rename() {
            lease.take();
            return Ok(());
        }
        self.shared.flush_spool_into_outbox()?;
        let removal_result = self.shared.remove_mounted_state();
        lease.take();
        removal_result
    }
}

/// Take the lock on the state folder of one server, `lock_file_path`, creating
/// the file when it is missing.
///
/// # Errors
/// [`io::ErrorKind::WouldBlock`] while another open file holds the lock, and
/// the [`io::Error`] of a file that cannot be opened or locked.
fn take_state_folder_lock(lock_file_path: &Path) -> io::Result<LockedFile> {
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_file_path)?;
    lock_file.try_lock()?;
    Ok(LockedFile(lock_file))
}

impl Drop for SessionFolder {
    fn drop(&mut self) {
        self.close();
    }
}

impl SessionFolder {
    fn begin_call(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, Option<LockedFile>>, SessionFolderError> {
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
        self: &Arc<Self>,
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
        self: &Arc<Self>,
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
            self.range_cache.has_block(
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
        self: &Arc<Self>,
        entry_number: u64,
        snapshot: &outbox::OutboxSnapshot,
    ) -> Result<UncoveredWrite, SessionFolderError> {
        let file_length_bytes = snapshot.finished_write.file_length_bytes;
        let base_file_length_bytes = snapshot.meta.base_file_length_bytes;
        let whole_edits_path = self.state_folder_path.join(WHOLE_EDITS_FOLDER_NAME);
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

    /// Write the bytes `version_range` names to the start of `output_slice`,
    /// from the cache, and from desk for each block the cache does not hold. A
    /// block whose wanted bytes all stand in `covered_ranges`, which is sorted
    /// and merged, is not read: its wanted range goes into `skipped_ranges`.
    ///
    /// # Errors
    /// The refused and connection errors of the module rules.
    fn read_version_blocks(
        self: &Arc<Self>,
        version_range: &FileVersionRange<'_>,
        covered_ranges: &[std::ops::Range<u64>],
        output_slice: &mut [u8],
        call_start: Instant,
    ) -> Result<VersionReadOutcome, SessionFolderError> {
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
            if self.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let block_range = block_byte_range(block_index);
            let wanted_range = find_wanted_range(block_index);
            if is_byte_range_covered(covered_ranges, wanted_range.start, wanted_range.end) {
                skipped_ranges.push(wanted_range);
                block_index += 1;
                continue;
            }
            if let Some(block_bytes) = self.range_cache.read_block(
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
                self.range_cache
                    .has_block(path_names, file_version, block_index);
            let mut fetch_keys = Vec::new();
            let call_number = self.take_range_fetch_call_number();
            let mut answer_byte_offset = 0;
            let mut claims = lock(&self.in_flight_range_fetches);
            for fetch_block_index in
                block_index..end_block_index.min(block_index + MAX_CALL_BLOCK_COUNT)
            {
                let fetch_wanted_range = find_wanted_range(fetch_block_index);
                let fetch_key = build_fetch_key(fetch_block_index);
                if is_byte_range_covered(
                    covered_ranges,
                    fetch_wanted_range.start,
                    fetch_wanted_range.end,
                ) || claims.contains_key(&fetch_key)
                    || ((fetch_block_index != block_index || !is_cached_block_unreadable)
                        && self
                            .range_cache
                            .has_block(path_names, file_version, fetch_block_index))
                {
                    break;
                }
                let fetch_block_range = block_byte_range(fetch_block_index);
                let block_byte_count = fetch_block_range.end - fetch_block_range.start;
                claims.insert(
                    fetch_key.clone(),
                    RangeFetchClaim {
                        call_number,
                        call_urgency: CallUrgency::FOREGROUND,
                        answer_byte_offset,
                        block_byte_count,
                    },
                );
                answer_byte_offset += block_byte_count;
                fetch_keys.push(fetch_key);
            }
            drop(claims);
            let fetched_block_count = if fetch_keys.is_empty() {
                match self.wait_for_claimed_block(&build_fetch_key(block_index), call_start) {
                    ClaimedBlockWait::FetchAlone => 1,
                    ClaimedBlockWait::Ended => continue,
                }
            } else {
                fetch_keys.len() as u64
            };
            let last_block_range = block_byte_range(block_index + fetched_block_count - 1);
            let fetch_outcome = self.fetch_missing_run(
                &build_fetch_key(block_index),
                last_block_range.end - block_range.start,
                call_start,
                Some(call_start + UNREACHABLE_READ_WAIT_DURATION),
                &CallUrgency::FOREGROUND,
            );
            if !fetch_keys.is_empty() {
                self.finish_range_fetch_blocks(&fetch_keys);
            }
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
            block_index += fetched_block_count;
        }
        Ok(VersionReadOutcome::Read { skipped_ranges })
    }

    /// Choose how a read gets the block `fetch_key` that another call claims.
    /// Returns `FetchAlone` when the claimed blocks before it in the answer of
    /// that call have more bytes than the block plus the bytes that the link
    /// moves in one round trip, at the rate of the last read-ahead call and the
    /// round trip of the live connection. With no live connection, no measured
    /// round trip or no measured rate, the read waits. Otherwise raises that call to
    /// foreground, then waits until a call ends, until the wait window that
    /// began at `call_start` ends at most, and returns `Ended`. A read-ahead
    /// call that still waits for a thread runs on this thread instead, or gives
    /// the block up when it is a small file. A running call keeps its claim.
    /// Returns `Ended` at once for a block that no call fetches, and in a closed
    /// folder.
    ///
    /// Example: a link that moves 1 MiB per second with a round trip of 100 ms
    /// moves 104857 bytes in one round trip. A call of small files claims `a` of
    /// 200 KiB, then `b` of 4 bytes. A read of `b` returns `FetchAlone`. A call
    /// that claims `a` of 8 bytes, then `b` of 4 bytes, makes a read of `b`
    /// raise the call and wait.
    fn wait_for_claimed_block(
        self: &Arc<Self>,
        fetch_key: &RangeFetchKey,
        call_start: Instant,
    ) -> ClaimedBlockWait {
        let round_trip_duration = match &*lock(&self.connection_slot) {
            ConnectionSlot::Live { connection, .. } => connection.find_round_trip_duration(),
            _ => None,
        };
        let round_trip_byte_count = round_trip_duration.and_then(|round_trip_duration| {
            lock(&self.read_ahead).compute_round_trip_byte_count(round_trip_duration)
        });
        let call_urgency = {
            let claims = lock(&self.in_flight_range_fetches);
            let Some(claim) = claims.get(fetch_key) else {
                return ClaimedBlockWait::Ended;
            };
            let byte_count_before_block: u64 = claims
                .values()
                .filter(|other_claim| {
                    other_claim.call_number == claim.call_number
                        && other_claim.answer_byte_offset < claim.answer_byte_offset
                })
                .map(|other_claim| other_claim.block_byte_count)
                .sum();
            let is_fetch_alone_sooner =
                round_trip_byte_count.is_some_and(|round_trip_byte_count| {
                    byte_count_before_block
                        > claim.block_byte_count.saturating_add(round_trip_byte_count)
                });
            if is_fetch_alone_sooner {
                return ClaimedBlockWait::FetchAlone;
            }
            claim.call_urgency.clone()
        };
        call_urgency.raise();
        if self.take_from_waiting_read_ahead_call(fetch_key, call_start) {
            return ClaimedBlockWait::Ended;
        }
        let claims = lock(&self.in_flight_range_fetches);
        if !claims.contains_key(fetch_key) || self.is_closed.load(Ordering::SeqCst) {
            return ClaimedBlockWait::Ended;
        }
        drop(
            self.in_flight_range_fetches_changed
                .wait_timeout(claims, self.remaining_wait(call_start))
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        ClaimedBlockWait::Ended
    }

    /// End each pending rename of an earlier run that is in the outbox already, and
    /// give its entry the new path.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when the state folder cannot be
    /// written.
    fn finish_queued_renames(self: &Arc<Self>) -> Result<(), SessionFolderError> {
        let mut last_change_number = 0;
        while let Some((change_ticket, pending_rename)) =
            self.take_unsettled_rename(last_change_number)
        {
            last_change_number = change_ticket.get_change_number();
            let is_queued = self
                .outbox
                .find_entry_meta(&pending_rename.to_path_names)
                .and_then(|(_, outbox_meta)| outbox_meta.moved_from)
                .is_some_and(|moved_file| moved_file.path_names == pending_rename.from_path_names);
            if !is_queued {
                change_ticket.leave_unsettled(pending_rename);
                continue;
            }
            match self.move_entry_id(
                pending_rename.entry_id,
                pending_rename.new_parent_entry_id,
                &pending_rename.new_entry_name,
                pending_rename.replaced_entry_id,
            ) {
                Ok(()) | Err(SessionFolderError::StaleEntryId) => {}
                Err(move_error) => return Err(move_error),
            }
            clear_pending_rename(&self.find_pending_rename_path(last_change_number))
                .map_err(SessionFolderError::StateFolder)?;
        }
        Ok(())
    }

    /// Tell the apps what the folder shows after the person ended
    /// `outbox_entry`. `moved_path_names` is the path at which desk still has the
    /// file of the entry.
    fn note_dropped_entry(
        &self,
        outbox_entry: &OutboxEntrySummary,
        moved_path_names: Option<Vec<String>>,
    ) {
        if let OutboxEntryKind::Deletion { .. } = outbox_entry.entry_kind {
            self.send_shown_again(&outbox_entry.path_names);
        } else {
            lock(&self.change_events).note_dropped_edit(&outbox_entry.path_names);
        }
        if let Some(moved_path_names) = moved_path_names {
            self.send_shown_again(&moved_path_names);
        }
    }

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
        let changed_names = change.list_changed_names();
        let mut change_ticket = self.queue_change(change);
        loop {
            match change_ticket.wait_for_turn(change_turn.wait_deadline) {
                ChangeWait::Free { .. } => {
                    change_ticket.hold_watch_records_of(changed_names);
                    return Ok(change_ticket);
                }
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

    /// Check that no change under `path_names` waits to be sent.
    ///
    /// # Errors
    /// - [`SessionFolderError::EditIncomplete`] when one waits and its last send
    ///   failed.
    /// - [`SessionFolderError::OutboxEntrySending`] when one waits otherwise.
    fn check_changes_sent_under(&self, path_names: &[String]) -> Result<(), SessionFolderError> {
        if !self.outbox.has_entry_to_send_under(path_names) {
            return Ok(());
        }
        if self.outbox.has_failed_send_under(path_names) {
            return Err(SessionFolderError::EditIncomplete);
        }
        Err(SessionFolderError::OutboxEntrySending)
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
            Ok(_) => self.flush_writes_left_in_spool(
                &pending_rename.from_path_names,
                &pending_rename.to_path_names,
            ),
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
                        self.handle_call_error(call_error, connection_generation)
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
        let mut id_file_writers = lock(&self.id_file_writers);
        let removed_entry_ids = lock(&self.id_table).remove_entry_subtree(entry_id);
        if removed_entry_ids.is_empty() {
            return Err(SessionFolderError::StaleEntryId);
        }
        for removed_entry_id in removed_entry_ids {
            self.remove_exclusive_create_verifier(removed_entry_id);
        }
        self.persist_pending_id_lines_locked(&mut id_file_writers)
    }

    /// Apply one remote-completed rename to the kept entries and local state.
    /// An edit of the renamed file moves to the version that the file has now
    /// when it started from the version that the rename moved. Any other edit
    /// under the source keeps its base. The cached blocks of the renamed file,
    /// and of each base, go to the new path. An app that waits for a path guard
    /// finds the new path.
    fn apply_completed_rename(
        &self,
        pending_rename: &PendingRename,
        attributes: &FileServiceAttributes,
        connection_generation: u64,
        started: u64,
        outbox_reservation: outbox::OutboxSubtreeReservation,
    ) -> Result<(), SessionFolderError> {
        let source_attributes = &pending_rename.source_attributes;
        let has_same_content = has_same_file_content(source_attributes, attributes);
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
        self.move_cached_file_versions(pending_rename, new_version);
        {
            let mut kept = lock(&self.kept_entries);
            kept.remove_subtree_units(&pending_rename.to_path_names);
            kept.settle_own_change(
                &pending_rename.to_path_names,
                Some(attributes),
                connection_generation,
                started,
            );
            kept.settle_own_change(
                &pending_rename.from_path_names,
                None,
                connection_generation,
                started,
            );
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
        )?;
        self.settle_renamed_served_file(
            &pending_rename.to_path_names,
            source_attributes,
            attributes,
        );
        Ok(())
    }

    /// Move the cached blocks of the file that `pending_rename` moved to its new
    /// path and to `new_version`. Move the blocks that every other version of an
    /// edit under the source started from to the edit's new path, at the same
    /// version.
    fn move_cached_file_versions(&self, pending_rename: &PendingRename, new_version: &str) {
        let from_path_names = &pending_rename.from_path_names;
        let source_attributes = &pending_rename.source_attributes;
        let source_version = DeskFileVersion {
            path_names: from_path_names,
            file_version: &source_attributes.file_version,
            file_length_bytes: source_attributes.file_length_bytes,
        };
        self.move_cached_blocks(
            &source_version,
            &DeskFileVersion {
                path_names: &pending_rename.to_path_names,
                file_version: new_version,
                ..source_version
            },
            None,
        );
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
            let base_version = DeskFileVersion {
                path_names: edited_path,
                file_version: &edit.base_version,
                file_length_bytes: edit.base_file_length_bytes,
            };
            let new_path_names =
                map_path_under(edited_path, from_path_names, &pending_rename.to_path_names);
            self.move_cached_blocks(
                &base_version,
                &DeskFileVersion {
                    path_names: &new_path_names,
                    ..base_version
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
        let mut id_file_writers = lock(&self.id_file_writers);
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
        self.persist_pending_id_lines_locked(&mut id_file_writers)
    }

    /// The served version of the file at `path_names`
    /// ([`IdTable::find_served_file`]).
    fn find_served_file(&self, path_names: &[String]) -> Option<ServedFile> {
        lock(&self.id_table).find_served_file(path_names).cloned()
    }

    /// Keep `attributes` as the served version of the file at `path_names`
    /// ([`IdTable::record_served_file`]), and write the change to the
    /// `served-versions` file ([`persist_served_lines_locked`](Self::persist_served_lines_locked)).
    fn record_served_file(&self, path_names: &[String], attributes: &FileServiceAttributes) {
        let mut id_file_writers = lock(&self.id_file_writers);
        lock(&self.id_table).record_served_file(path_names, attributes);
        self.persist_served_lines_locked(&mut id_file_writers);
    }

    /// Keep `attributes` as the served version of the file at `path_names`
    /// only when its served version is `served_version`
    /// ([`IdTable::record_served_file_if_served_at`]), and write the change to
    /// the `served-versions` file.
    fn record_served_file_if_served_at(
        &self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
        served_version: &str,
    ) {
        let mut id_file_writers = lock(&self.id_file_writers);
        lock(&self.id_table).record_served_file_if_served_at(
            path_names,
            attributes,
            served_version,
        );
        self.persist_served_lines_locked(&mut id_file_writers);
    }

    /// Forget the served version of the file at `path_names`
    /// ([`IdTable::forget_served_file`]), and write the change to the
    /// `served-versions` file.
    fn forget_served_file(&self, path_names: &[String]) {
        let mut id_file_writers = lock(&self.id_file_writers);
        lock(&self.id_table).forget_served_file(path_names);
        self.persist_served_lines_locked(&mut id_file_writers);
    }

    /// Settle the served version of the file that the viewer's own rename put
    /// at `to_path_names`, which desk answered with `attributes`. The served
    /// version moves to `attributes` only when it is the version the rename
    /// started from, `source_attributes`, and the renamed file kept the length
    /// and the modified time of that version ([`has_same_file_content`]).
    /// Every other served version stays.
    ///
    /// Example: an app read `notes.txt` at `version-1`, desk then holds
    /// `version-2`, and the app renames `notes.txt` to `notes.bak`: the
    /// served version of `notes.bak` stays `version-1`, so the app's next save
    /// finds the file changed on desk.
    fn settle_renamed_served_file(
        &self,
        to_path_names: &[String],
        source_attributes: &FileServiceAttributes,
        attributes: &FileServiceAttributes,
    ) {
        if has_same_file_content(source_attributes, attributes) {
            self.record_served_file_if_served_at(
                to_path_names,
                attributes,
                &source_attributes.file_version,
            );
        }
    }

    /// Append the queued lines of the `served-versions` file, with no disk
    /// sync, and rewrite the file whole when it grows past its limit or when a
    /// failed write left it behind. The caller holds `id_file_writers`. A
    /// failed write goes to the log at most once per warning interval. The
    /// served versions stay in memory, and the next write rewrites the file
    /// whole.
    fn persist_served_lines_locked(&self, id_file_writers: &mut IdFileWriters) {
        let lines = lock(&self.id_table).take_pending_served_lines();
        let writer = &mut id_file_writers.served_versions;
        if lines.is_empty() && !writer.is_file_behind {
            return;
        }
        if let Err(write_error) = self.write_served_lines(writer, &lines) {
            record_served_write_failure(writer, write_error);
        }
    }

    /// Append `lines` to the `served-versions` file through `writer`, or
    /// rewrite the file whole when it is behind or grows past its limit.
    ///
    /// # Errors
    /// The `io` error of opening, writing or rewriting the file.
    fn write_served_lines(
        &self,
        writer: &mut ServedVersionsWriter,
        lines: &[String],
    ) -> io::Result<()> {
        if !writer.is_file_behind {
            if writer.append_file.is_none() {
                writer.append_file =
                    Some(id_table::open_append_file(&self.served_versions_file_path)?);
            }
            let append_file = writer
                .append_file
                .as_mut()
                .expect("the served versions append file is open");
            append_file.write_all(lines.concat().as_bytes())?;
            let needs_rewrite = lock(&self.id_table).note_served_lines_appended(lines.len());
            if !needs_rewrite {
                return Ok(());
            }
        }
        self.rewrite_served_versions_file(writer)
    }

    /// Rewrite the `served-versions` file whole from the served versions in
    /// the id table ([`IdTable::render_served_rewrite_text`]). The next append
    /// opens the new file.
    ///
    /// # Errors
    /// The `io` error of writing or renaming the file.
    fn rewrite_served_versions_file(&self, writer: &mut ServedVersionsWriter) -> io::Result<()> {
        writer.append_file = None;
        let (file_text, line_count) = lock(&self.id_table).render_served_rewrite_text();
        id_table::write_rewritten_file(&self.served_versions_file_path, &file_text)?;
        lock(&self.id_table).note_served_rewritten(line_count);
        writer.is_file_behind = false;
        Ok(())
    }

    /// Restore the id table from the durable file after a failed id write,
    /// keep the served versions of entry ids that the durable table still
    /// holds, and write them to the `served-versions` file.
    fn restore_id_table_after_write_failure(
        &self,
        id_file_writers: &mut IdFileWriters,
    ) -> Result<(), SessionFolderError> {
        match IdTable::open(&self.ids_file_path) {
            Ok(durable_table) => {
                lock(&self.id_table).replace_with_durable_table_keeping_served_files(durable_table);
                if let Err(write_error) =
                    self.rewrite_served_versions_file(&mut id_file_writers.served_versions)
                {
                    record_served_write_failure(&mut id_file_writers.served_versions, write_error);
                }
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

    /// Append `lines` through the `ids` writer and compact when the file
    /// grows past its limit. Restores the id table and keeps the previous
    /// writer when the id file cannot be written. The caller holds
    /// `id_file_writers`.
    fn write_id_lines(
        &self,
        id_file_writers: &mut IdFileWriters,
        lines: Vec<String>,
    ) -> Result<(), SessionFolderError> {
        if id_file_writers.ids_append_file.is_none() {
            match id_table::open_append_file(&self.ids_file_path) {
                Ok(append_file) => id_file_writers.ids_append_file = Some(append_file),
                Err(open_error) => {
                    self.restore_id_table_after_write_failure(id_file_writers)?;
                    return Err(SessionFolderError::StateFolder(open_error));
                }
            }
        }
        let append_file = id_file_writers
            .ids_append_file
            .as_mut()
            .expect("the id append file is open");
        let append_result = append_file
            .write_all(lines.concat().as_bytes())
            .and_then(|()| sync_file(append_file, SyncStrength::Ordered));
        let mut table = lock(&self.id_table);
        let needs_rewrite = append_result.is_ok() && table.note_lines_appended(lines.len());
        if append_result.is_ok() && !needs_rewrite {
            return Ok(());
        }
        let (snapshot, line_count) = table.render_rewrite_text();
        drop(table);
        let previous_writer = id_file_writers.ids_append_file.take();
        let rewrite_result = id_table::write_rewritten_file(&self.ids_file_path, &snapshot);
        if rewrite_result.is_ok() {
            lock(&self.id_table).note_rewritten(line_count);
            return Ok(());
        }
        if append_result.is_err() {
            self.restore_id_table_after_write_failure(id_file_writers)?;
        }
        if append_result.is_ok() {
            if let Ok(append_file) = id_table::open_append_file(&self.ids_file_path) {
                id_file_writers.ids_append_file = Some(append_file);
            }
            return Ok(());
        }
        id_file_writers.ids_append_file = previous_writer;
        Err(SessionFolderError::StateFolder(io::Error::other(
            "the id table could not be written",
        )))
    }

    /// Persist queued id lines while the caller holds `id_file_writers`.
    fn persist_pending_id_lines_locked(
        &self,
        id_file_writers: &mut IdFileWriters,
    ) -> Result<(), SessionFolderError> {
        let lines = lock(&self.id_table).take_pending_append_lines();
        if lines.is_empty() {
            return Ok(());
        }
        self.write_id_lines(id_file_writers, lines)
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
        let mut id_file_writers = lock(&self.id_file_writers);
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
        if id_file_writers.ids_append_file.is_none() {
            match id_table::open_append_file(&self.ids_file_path) {
                Ok(append_file) => id_file_writers.ids_append_file = Some(append_file),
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
            self.write_id_lines(&mut id_file_writers, lines)?;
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

/// The entries at the two paths of one rename.
struct RenameEnds {
    source_attributes: FileServiceAttributes,
    /// The entry that the rename replaces, or `None` without one.
    replaced_attributes: Option<FileServiceAttributes>,
}

/// The entries that stand on desk at the two paths of a rename.
fn read_rename_ends(
    connection: &FileServiceConnection,
    from_path_names: &[String],
    to_path_names: &[String],
) -> Result<RenameEnds, FileServiceCallError> {
    let replaced_attributes = read_standing_attributes(connection, to_path_names)?;
    let source_answer = connection.read_entry_attributes(from_path_names)?;
    Ok(RenameEnds {
        source_attributes: source_answer.attributes,
        replaced_attributes,
    })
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
    /// Edit the file `entry_id`: with `edit_local_file` when it is a file of the
    /// viewer's own, and with `edit_spool` otherwise, which takes the path, the
    /// base version, the base length and the base mode of the edit. The base is
    /// selected and the edit committed under one path guard. A desk lookup runs
    /// without the guard and must still be current on return.
    ///
    /// The base is the edit that waits for the file, else the served version of
    /// the file ([`IdTable::find_served_file`]), else the version on desk.
    /// Example: an app reads `version-1`, desk then holds `version-2`, and the
    /// app writes: the edit starts from `version-1`, and its send finds the file
    /// changed on desk.
    fn edit_file(
        &self,
        entry_id: u64,
        edit_local_file: impl FnOnce(&[String]) -> Result<(), LocalStoreError>,
        edit_spool: impl FnOnce(&[String], &str, u64, Option<u32>) -> Result<(), SessionFolderError>,
    ) -> Result<(), SessionFolderError> {
        let call_start = Instant::now();
        let mut desk_base: Option<(u64, Vec<String>, FileServiceAttributes)> = None;
        loop {
            let (path_names, path_guard) = self.shared.lock_present_path(entry_id, call_start)?;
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
                    let served_file = self.shared.find_served_file(&path_names);
                    return match served_file {
                        Some(served_file) => edit_spool(
                            &path_names,
                            &served_file.file_version,
                            served_file.file_length_bytes,
                            Some(served_file.unix_mode),
                        ),
                        None => edit_spool(
                            &path_names,
                            &attributes.file_version,
                            attributes.file_length_bytes,
                            Some(attributes.unix_mode),
                        ),
                    };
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

    /// Whether the file at `path_names` is one that the viewer keeps in its local
    /// store: a name of the viewer's own system ([`is_viewer_own_name`]) that
    /// the local store holds, that no entry has on desk or in the outbox, or
    /// that the viewer cannot look up while desk is unreachable. Example on
    /// macOS: `.DS_Store` in a folder of desk that has none gives `true`, and
    /// in a folder whose `.DS_Store` git tracks gives `false`.
    ///
    /// # Errors
    /// The errors of [`Self::read_path_attributes`] other than `NotFound` and
    /// [`SessionFolderError::Unreachable`].
    fn is_kept_on_viewer(
        &self,
        path_names: &[String],
        call_start: Instant,
    ) -> Result<bool, SessionFolderError> {
        let is_own_name = path_names
            .last()
            .is_some_and(|entry_name| is_viewer_own_name(entry_name));
        if !is_own_name {
            return Ok(false);
        }
        if self.shared.local_store.lookup(path_names).is_some() {
            return Ok(true);
        }
        match self.read_path_attributes(path_names, call_start) {
            Ok(_) => Ok(false),
            Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
            | Err(SessionFolderError::Unreachable) => Ok(true),
            Err(folder_error) => Err(folder_error),
        }
    }

    /// The stored name and the attributes of the entry at `path`: a file of the
    /// viewer's own, a name that the outbox changes, or else the entry on desk.
    /// While no connection stands, the last known state of the entry answers.
    ///
    /// # Errors
    /// [`SessionFolderError::Refused`] with `NotFound` for a name that no entry
    /// has, and the errors of [`Self::read_desk_attributes`].
    fn read_path_attributes(
        &self,
        path: &[String],
        call_start: Instant,
    ) -> Result<(String, FileServiceAttributes), SessionFolderError> {
        let name = path.last().cloned().unwrap_or_default();
        if let Some(local_attributes) = self.shared.local_store.lookup(path) {
            return Ok((name, local_attributes));
        }
        if let Some(refusal) = self.shared.grant_refusal_error() {
            return Err(refusal);
        }
        match self.shared.outbox.find_waiting_name(path) {
            Some(WaitingName::File(attributes)) => Ok((name, attributes)),
            Some(WaitingName::Gone) => {
                Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
            }
            None => self.read_desk_attributes(path, call_start),
        }
    }

    /// The stored name and the attributes of the entry at `path` on desk, from
    /// what the viewer holds when that answers. While no connection stands, a
    /// file that the viewer does not know answers from its waiting edit. While
    /// desk is not reachable, a file that the viewer holds bytes of answers, and
    /// so does each folder above such a file.
    ///
    /// # Errors
    /// The refused and connection errors of the module rules.
    fn read_desk_attributes(
        &self,
        path: &[String],
        call_start: Instant,
    ) -> Result<(String, FileServiceAttributes), SessionFolderError> {
        match self.read_reachable_desk_attributes(path, call_start) {
            Err(SessionFolderError::Unreachable) => self
                .find_held_attributes(path)
                .map(|attributes| (path.last().cloned().unwrap_or_default(), attributes))
                .ok_or(SessionFolderError::Unreachable),
            desk_answer => desk_answer,
        }
    }

    /// The attributes of the entry at `path` as the state folder alone tells
    /// them: a file that it holds bytes of, or a folder with such a file under
    /// it. `None` for every other path.
    fn find_held_attributes(&self, path: &[String]) -> Option<FileServiceAttributes> {
        let mut held_files = self.list_held_files(path);
        if let Some(file_attributes) = held_files.remove(path) {
            return Some(file_attributes);
        }
        (!held_files.is_empty()).then(synthetic_held_folder_attributes)
    }

    /// Each file at `folder_path_names` or under it that the state folder holds
    /// bytes of: a waiting edit or new file, an unfinished write, and a file of
    /// the id table with a cached block.
    fn list_held_files(
        &self,
        folder_path_names: &[String],
    ) -> BTreeMap<Vec<String>, FileServiceAttributes> {
        let mut attributes_by_path: BTreeMap<Vec<String>, FileServiceAttributes> = self
            .shared
            .range_cache
            .list_held_files(folder_path_names)
            .into_iter()
            .filter(|(path_names, _, _)| self.known_entry_id_for_path(path_names).is_some())
            .map(|(path_names, file_version, file_attributes)| {
                let attributes = FileServiceAttributes {
                    entry_kind: FileEntryKind::RegularFile,
                    file_length_bytes: file_attributes.file_length_bytes,
                    file_version,
                    entry_identity_key: String::new(),
                    unix_mode: file_attributes.unix_mode,
                    modified_time_unix_ns: file_attributes.modified_time_unix_ns,
                };
                (path_names, attributes)
            })
            .collect();
        for path_names in self.shared.spool.list_paths_under(folder_path_names) {
            if let Some(spooled_write) = self.shared.spool.describe(&path_names) {
                attributes_by_path
                    .entry(path_names)
                    .or_insert_with(|| FileServiceAttributes {
                        entry_kind: FileEntryKind::RegularFile,
                        file_length_bytes: spooled_write.base_file_length_bytes,
                        file_version: spooled_write.base_version,
                        entry_identity_key: String::new(),
                        unix_mode: 0o600,
                        modified_time_unix_ns: 0,
                    });
            }
        }
        for outbox_entry in self.shared.outbox.list_entries() {
            if !outbox_entry.path_names.starts_with(folder_path_names) {
                continue;
            }
            if let Some(base_attributes) = self
                .shared
                .outbox
                .describe_base_file(&outbox_entry.path_names)
            {
                attributes_by_path.insert(outbox_entry.path_names, base_attributes);
            }
        }
        attributes_by_path
    }

    /// Each name in the folder `folder_path_names` that leads to a file of
    /// [`list_held_files`](Self::list_held_files), with what stands there.
    fn list_held_names(&self, folder_path_names: &[String]) -> Vec<FileServiceEntry> {
        let mut attributes_by_name = BTreeMap::new();
        for (path_names, attributes) in self.list_held_files(folder_path_names) {
            let Some((entry_name, names_below)) =
                path_names[folder_path_names.len()..].split_first()
            else {
                continue;
            };
            let attributes = if names_below.is_empty() {
                attributes
            } else {
                synthetic_held_folder_attributes()
            };
            attributes_by_name.insert(entry_name.clone(), attributes);
        }
        attributes_by_name
            .into_iter()
            .map(|(entry_name, attributes)| FileServiceEntry {
                entry_name,
                attributes,
            })
            .collect()
    }

    /// The stored name and the attributes of the entry at `path`, from the kept
    /// entries, a waiting edit, or desk. While no connection stands, the state
    /// folder answers a path that it holds once a dial attempt fails
    /// ([`SharedSessionFolder::ensure_live_connection_for_held_answer`]).
    ///
    /// # Errors
    /// The refused and connection errors of the module rules.
    fn read_reachable_desk_attributes(
        &self,
        path: &[String],
        call_start: Instant,
    ) -> Result<(String, FileServiceAttributes), SessionFolderError> {
        let name = path.last().cloned().unwrap_or_default();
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
                        self.shared.note_folder_look(&path[..path.len() - 1]);
                        self.list_folder_on_miss(&path[..path.len() - 1], call_start)?;
                        continue;
                    }
                    KeptEntryPlan::AskDesk => {
                        self.shared
                            .note_folder_look(&path[..path.len().saturating_sub(1)]);
                    }
                }
            }
            let mut held_attributes = None;
            if self.shared.is_link_down() {
                if let Some(base_attributes) = self.shared.outbox.describe_base_file(path) {
                    return Ok((name, base_attributes));
                }
                held_attributes = self.find_held_attributes(path);
            }
            let connect_result = match &held_attributes {
                Some(_) => self
                    .shared
                    .ensure_live_connection_for_held_answer(call_start),
                None => self.shared.ensure_live_connection(call_start),
            };
            let LiveConnection {
                connection,
                connection_generation,
            } = match (connect_result, held_attributes) {
                (Ok(live_connection), _) => live_connection,
                (Err(SessionFolderError::Unreachable), Some(held_attributes)) => {
                    return Ok((name, held_attributes));
                }
                (Err(connect_error), _) => return Err(connect_error),
            };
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
                    if let Some(session_error) = self
                        .shared
                        .handle_call_error(call_error, connection_generation)
                    {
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
            false,
            call_start + UNREACHABLE_READ_WAIT_DURATION,
            &CallUrgency::FOREGROUND,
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
                .handle_call_error(call_error, connection_generation)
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
                    if let Some(session_error) = self
                        .shared
                        .handle_call_error(call_error, connection_generation)
                    {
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
                        if let Some(session_error) = self
                            .shared
                            .handle_call_error(call_error, connection_generation)
                        {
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

    /// Present the length, the mode and the modification time that an unsent edit
    /// gives. A folder in which the outbox changes a name has the time of the last
    /// such change when that is later than its own.
    fn present_attributes(
        &self,
        path_names: &[String],
        mut attributes: FileServiceAttributes,
    ) -> FileServiceAttributes {
        let _path_guard = self.shared.spool.path_guard(path_names);
        if let Some(edit) = self.shared.describe_local_edits(path_names) {
            attributes.file_length_bytes = edit.logical_length_bytes;
            let edit_modified_time = self
                .shared
                .spool
                .find_modified_time(path_names)
                .or_else(|| self.shared.outbox.find_modified_time(path_names));
            if let Some(modified_time_unix_ns) = edit_modified_time {
                attributes.modified_time_unix_ns = modified_time_unix_ns;
            }
            let edit_mode = self
                .shared
                .outbox
                .entry_meta_for_path(path_names)
                .and_then(|outbox_meta| outbox_meta.new_unix_mode);
            attributes.unix_mode = edit_mode.unwrap_or(attributes.unix_mode);
        }
        if attributes.entry_kind == FileEntryKind::Directory {
            let last_name_time = self.shared.outbox.find_last_name_time_in(path_names);
            attributes.modified_time_unix_ns = last_name_time
                .map_or(attributes.modified_time_unix_ns, |name_time_unix_ns| {
                    attributes.modified_time_unix_ns.max(name_time_unix_ns)
                });
            let mut kept = lock(&self.shared.kept_entries);
            kept.mark_folder_time(path_names, &mut attributes);
            // The programs of macOS take a folder read that fails as the end of
            // the folder. A folder with no whole listing does not open there.
            if cfg!(target_os = "macos")
                && self.shared.is_server_unreachable.load(Ordering::SeqCst)
                && !matches!(kept.plan_list_folder(path_names), KeptListPlan::Answered(_))
            {
                attributes.unix_mode &= !0o444;
            }
        }
        attributes
    }

    /// Present a folder listing with the viewer's own files merged in, and with
    /// each name as the outbox leaves it. A file of the local store whose name
    /// the listing or the outbox has leaves the local store, and the listing
    /// shows that entry instead.
    fn present_listing(
        &self,
        folder_path_names: &[String],
        listing: FolderListing,
    ) -> FolderListing {
        let waiting_names = self.shared.outbox.list_waiting_names_in(folder_path_names);
        let waiting_files = waiting_names
            .iter()
            .filter_map(|(entry_name, waiting_name)| match waiting_name {
                WaitingName::File(attributes) => Some(FileServiceEntry {
                    entry_name: entry_name.clone(),
                    attributes: attributes.clone(),
                }),
                WaitingName::Gone => None,
            });
        let mut entries: Vec<FileServiceEntry> = listing
            .entries
            .into_iter()
            .filter(|folder_entry| {
                !waiting_names
                    .iter()
                    .any(|(entry_name, _)| *entry_name == folder_entry.entry_name)
            })
            .chain(waiting_files)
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
            let has_desk_entry = entries
                .iter()
                .any(|folder_entry| folder_entry.entry_name == local_entry.entry_name);
            if has_desk_entry {
                self.shared.remove_local_file_that_desk_has(&entry_path);
                continue;
            }
            local_entry.attributes = self.present_attributes(&entry_path, local_entry.attributes);
            entries.push(local_entry);
        }
        entries.sort_by(|left, right| left.entry_name.as_bytes().cmp(right.entry_name.as_bytes()));
        FolderListing {
            entries,
            unrepresentable_entry_names: listing.unrepresentable_entry_names,
            is_partial: listing.is_partial,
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
            let mut served_attributes: Option<FileServiceAttributes> = None;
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
                    self.shared.forget_served_file(path_names);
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
                    let base_version = attributes.file_version.clone();
                    let logical_length = attributes.file_length_bytes;
                    served_attributes = Some(attributes);
                    (None, base_length, base_version, logical_length)
                }
            };
            let end_byte = start_offset_byte_count
                .saturating_add(byte_count)
                .min(logical_length);
            if start_offset_byte_count >= end_byte {
                self.record_served_read(path_names, served_attributes.as_ref());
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
                if base_length <= RANGE_CACHE_BLOCK_BYTE_COUNT {
                    self.shared.start_small_file_read_ahead(path_names);
                } else {
                    self.shared.start_read_ahead(
                        path_names,
                        version,
                        base_length,
                        start_offset_byte_count / RANGE_CACHE_BLOCK_BYTE_COUNT
                            ..base_end_byte.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT),
                    );
                }
            }
            let read_outcome = self.shared.read_version_blocks(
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
            self.record_served_read(path_names, served_attributes.as_ref());
            return Ok(());
        }
    }

    /// Keep `served_attributes` as the served version of the file at
    /// `path_names` ([`IdTable::record_served_file`]): the version whose
    /// bytes a read that used no local edit gave. `None` keeps nothing.
    fn record_served_read(
        &self,
        path_names: &[String],
        served_attributes: Option<&FileServiceAttributes>,
    ) {
        if let Some(served_attributes) = served_attributes {
            self.shared
                .record_served_file(path_names, served_attributes);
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
                &CallUrgency::FOREGROUND,
            );
            let call_error = match answer {
                Ok(range_answer) => {
                    output_bytes.truncate(original_length + range_answer.byte_count_read as usize);
                    return Ok(());
                }
                Err(call_error) => call_error,
            };
            output_bytes.truncate(original_length);
            if let Some(session_error) = self
                .shared
                .handle_call_error(call_error, connection_generation)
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

/// The index of each cache block of the file of `finished_write` whose every
/// byte `finished_write` holds.
fn list_covered_blocks(finished_write: &FinishedWrite) -> BTreeSet<u64> {
    let file_length_bytes = finished_write.file_length_bytes;
    let mut covered_blocks = BTreeSet::new();
    for written_range in finished_write.snapshot.written_ranges() {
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
        OutboxEntryState::NeedsChoice
            if matches!(outbox_entry.entry_kind, OutboxEntryKind::Deletion { .. }) =>
        {
            WaitingEditState::DeletionNeedsChoice
        }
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

/// Move the file at `partial_path` to the first name of [`format_copy_name`]
/// for `file_name` that nothing in `download_directory` has, and sync the
/// folder. Gives the path the file then has.
fn move_to_free_name(
    partial_path: &Path,
    download_directory: &Path,
    file_name: &str,
) -> io::Result<PathBuf> {
    let mut copy_number = 1;
    loop {
        let kept_path = download_directory.join(format_copy_name(file_name, copy_number));
        match koshi_paths::rename_without_replacing(partial_path, &kept_path) {
            Ok(()) => {
                spool::sync_directory(download_directory, SyncStrength::Durable)?;
                return Ok(kept_path);
            }
            Err(move_error) if move_error.kind() == io::ErrorKind::AlreadyExists => {
                copy_number += 1;
            }
            Err(move_error) => return Err(move_error),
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

/// The body of the outbox sender thread. Each pass finishes the files whose quiet
/// time ended, dials desk again when a connection ended since the last pass or
/// when desk did not answer the last dial, then sends every entry that waits to
/// be sent, in entry-number order. A connection that ends stops the sends of the
/// pass, and counts as a failed send of every entry that waits. The next pass
/// starts [`REDIAL_WAIT_DURATION`] after a dial that desk did not answer, and
/// dials [`RELEASE_REFUSED_REDIAL_WAIT_DURATION`] after a dial that desk
/// refused for its release.
fn run_outbox_sender(shared: Arc<SharedSessionFolder>) {
    let mut watched_generation = *lock(&shared.sender_wake);
    loop {
        if shared.is_closed.load(Ordering::SeqCst) || shared.is_sender_closed.load(Ordering::SeqCst)
        {
            break;
        }
        let next_quiet_finish_time = shared.finish_quiet_files(Instant::now());
        let release_refused_redial_at = *lock(&shared.release_refused_redial_at);
        let is_dial_due = shared.is_redial_due.swap(false, Ordering::SeqCst)
            || (shared.is_server_unreachable.load(Ordering::SeqCst)
                && release_refused_redial_at.is_none_or(|redial_at| redial_at <= Instant::now()));
        if is_dial_due {
            if let Err(dial_error) = shared.wait_for_connection(Instant::now(), true, false) {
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
                if shared.is_link_down() {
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
        let is_unwoken = |generation: &mut u64| {
            *generation == watched_generation
                && !shared.is_closed.load(Ordering::SeqCst)
                && !shared.is_sender_closed.load(Ordering::SeqCst)
        };
        let next_work_time = if shared.is_server_unreachable.load(Ordering::SeqCst) {
            let release_refused_redial_at = *lock(&shared.release_refused_redial_at);
            Some(
                release_refused_redial_at
                    .filter(|redial_at| *redial_at > Instant::now())
                    .unwrap_or_else(|| Instant::now() + REDIAL_WAIT_DURATION),
            )
        } else {
            has_waiting_entry.then(|| Instant::now() + Duration::from_millis(500))
        };
        let next_pass_time = [next_work_time, next_quiet_finish_time]
            .into_iter()
            .flatten()
            .min();
        let wake_guard = match next_pass_time {
            Some(next_pass_time) => {
                let wait_duration = next_pass_time.saturating_duration_since(Instant::now());
                shared
                    .sender_wake_changed
                    .wait_timeout_while(wake_guard, wait_duration, is_unwoken)
                    .unwrap_or_else(|poison| poison.into_inner())
                    .0
            }
            None => shared
                .sender_wake_changed
                .wait_while(wake_guard, is_unwoken)
                .unwrap_or_else(|poison| poison.into_inner()),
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

/// One file as desk gave it in the answer to a call.
struct AnsweredFile {
    attributes: FileServiceAttributes,
    connection_generation: u64,
    /// The stamp of the kept entries before the call.
    started: u64,
}

/// Take the save of `snapshot`, after which desk holds `saved_file`. `None` for
/// an edit that left the file at its base version, or at one that desk did not
/// give. An edit that an app made during the save moves to the new version. With
/// `is_saved_over_base`, the save replaced the version that the edit started
/// from: the cached blocks of that version move too, and the cache takes the
/// saved bytes. Without a newer edit it takes at most
/// [`MAX_CACHED_SAVE_BYTE_COUNT`]. Without `is_saved_over_base`, desk already
/// held the bytes of the edit in another version of the file, and no block
/// moves. Without `is_mode_saved`, desk has the bytes and not the mode of the
/// edit: the entry stays, and starts from the new version.
fn finish_outbox_save(
    shared: &SharedSessionFolder,
    entry_number: u64,
    snapshot: &outbox::OutboxSnapshot,
    saved_file: Option<&AnsweredFile>,
    is_saved_over_base: bool,
    is_mode_saved: bool,
) -> Result<(), SessionFolderError> {
    let path = &snapshot.meta.path_names;
    let _path_guard = shared.spool.path_guard(path);
    let new_version = match saved_file {
        Some(saved_file) => {
            lock(&shared.kept_entries).settle_own_change(
                path,
                Some(&saved_file.attributes),
                saved_file.connection_generation,
                saved_file.started,
            );
            shared.record_served_file(path, &saved_file.attributes);
            saved_file.attributes.file_version.as_str()
        }
        None => {
            lock(&shared.kept_entries).mark_attributes_unknown(path);
            snapshot.meta.base_version.as_str()
        }
    };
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
            &SavedEdit {
                file_version: new_version,
                file_length_bytes: snapshot.finished_write.file_length_bytes,
                changed_unix_mode: snapshot.meta.find_changed_mode(),
                is_mode_saved,
            },
        )
        .map_err(outbox_error_to_session)?;
    let has_newer_edit = !is_done || shared.spool.describe(path).is_some();
    let saved_byte_count: u64 = snapshot
        .finished_write
        .snapshot
        .ranges
        .iter()
        .map(|saved_range| saved_range.byte_count)
        .sum();
    if is_saved_over_base && (has_newer_edit || saved_byte_count <= MAX_CACHED_SAVE_BYTE_COUNT) {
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

/// The state in which an entry waits after desk refused it with `refusal`.
fn build_refused_entry_state(refusal: FileServiceRefusal) -> OutboxEntryState {
    match refusal {
        FileServiceRefusal::Changed => OutboxEntryState::ChangedOnDesk,
        FileServiceRefusal::NotFound => OutboxEntryState::GoneFromDesk,
        refusal => OutboxEntryState::Refused {
            refusal_reason: SaveRefusalReason::from_refusal(refusal),
        },
    }
}

/// How the call that gives a file on desk the mode and the times of an edit
/// ended.
enum EditAttributesOutcome {
    /// Desk has them, or the edit has neither. Holds the file as it is then,
    /// when desk changed it and it held the expected version before.
    Saved(Option<AnsweredFile>),
    /// Desk did not take them.
    Refused(FileServiceRefusal),
}

/// Give the file of `snapshot` on desk the mode and the times of the edit, when
/// it is the one that `expected_version` names. A file whose bytes changed since
/// that version takes them too.
///
/// # Errors
/// The connection errors of the module rules.
fn send_edit_attributes(
    shared: &Arc<SharedSessionFolder>,
    snapshot: &outbox::OutboxSnapshot,
    entry_times: EntryTimes,
    expected_version: &str,
    call_start: Instant,
) -> Result<EditAttributesOutcome, SessionFolderError> {
    let path_names = &snapshot.meta.path_names;
    let new_unix_mode = snapshot.meta.find_changed_mode();
    if new_unix_mode.is_none() && entry_times.is_empty() {
        return Ok(EditAttributesOutcome::Saved(None));
    }
    loop {
        if shared.is_closed.load(Ordering::SeqCst) || shared.is_past_deadline(call_start) {
            return Err(SessionFolderError::Unreachable);
        }
        if let Some(grant_refusal) = shared.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let LiveConnection {
            connection,
            connection_generation,
        } = shared.ensure_live_connection(call_start)?;
        let started = lock(&shared.kept_entries).read_stamp();
        match connection.set_attributes(
            path_names,
            Some(expected_version),
            new_unix_mode,
            entry_times,
        ) {
            Ok(answer) => {
                let is_expected_version =
                    answer.replaced_version.as_deref() == Some(expected_version);
                return Ok(EditAttributesOutcome::Saved(is_expected_version.then_some(
                    AnsweredFile {
                        attributes: answer.attributes,
                        connection_generation,
                        started,
                    },
                )));
            }
            Err(FileServiceCallError::Refused(refusal)) => {
                return Ok(EditAttributesOutcome::Refused(refusal));
            }
            Err(call_error) => {
                if let Some(session_error) =
                    shared.handle_call_error(call_error, connection_generation)
                {
                    return Err(session_error);
                }
            }
        }
    }
}

/// Take the save of `snapshot`, whose bytes desk has in `written_file`, as
/// [`finish_outbox_save`] states. `attributes_outcome` is how the call for the
/// mode and the times ended. A mode that desk refused stays in the entry, which
/// waits in the state `Refused`. When another file or no file stands at the path
/// by then, the next pass looks at desk again.
///
/// # Errors
/// The state folder errors of the module rules.
fn settle_written_edit(
    shared: &Arc<SharedSessionFolder>,
    send_claim: outbox::OutboxClaim,
    snapshot: &outbox::OutboxSnapshot,
    written_file: AnsweredFile,
    attributes_outcome: EditAttributesOutcome,
    is_saved_over_base: bool,
) -> Result<(), SessionFolderError> {
    let entry_number = send_claim.get_entry_number();
    match attributes_outcome {
        EditAttributesOutcome::Saved(changed_file) => finish_outbox_save(
            shared,
            entry_number,
            snapshot,
            Some(&changed_file.unwrap_or(written_file)),
            is_saved_over_base,
            true,
        ),
        EditAttributesOutcome::Refused(
            FileServiceRefusal::Changed | FileServiceRefusal::NotFound,
        ) => {
            lock(&shared.kept_entries).mark_attributes_unknown(&snapshot.meta.path_names);
            shared.wake_outbox_sender();
            Ok(())
        }
        EditAttributesOutcome::Refused(refusal) => {
            finish_outbox_save(
                shared,
                entry_number,
                snapshot,
                Some(&written_file),
                is_saved_over_base,
                false,
            )?;
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                build_refused_entry_state(refusal),
            )
        }
    }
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
    match snapshot.meta.entry_kind {
        OutboxEntryKind::Edit => {}
        OutboxEntryKind::NewFile { .. } => {
            return waiting_names::send_new_file(
                shared,
                entry_number,
                send_claim,
                &snapshot,
                call_start,
            )
        }
        OutboxEntryKind::Deletion { .. } => {
            return waiting_names::send_deletion(shared, &send_claim, &snapshot, call_start)
        }
    }
    let edit_times = snapshot.finished_write.snapshot.entry_times;
    if !snapshot.finished_write.has_new_content() {
        let attributes_outcome = send_edit_attributes(
            shared,
            &snapshot,
            edit_times,
            &snapshot.meta.base_version,
            call_start,
        )?;
        return match attributes_outcome {
            EditAttributesOutcome::Saved(changed_file) => finish_outbox_save(
                shared,
                entry_number,
                &snapshot,
                changed_file.as_ref(),
                true,
                true,
            ),
            EditAttributesOutcome::Refused(refusal) => {
                lock(&shared.kept_entries).mark_attributes_unknown(&path_names);
                set_outbox_entry_state_if_revision(
                    shared,
                    send_claim,
                    snapshot.revision,
                    build_refused_entry_state(refusal),
                )
            }
        };
    }
    let is_renamed_by_desk = snapshot
        .meta
        .moved_from
        .as_ref()
        .is_some_and(|moved_file| moved_file.desk_move == outbox::DeskMove::Rename);
    let is_known_at_base_version = !is_renamed_by_desk
        && shared
            .find_kept_attributes(&path_names)
            .is_some_and(|attributes| attributes.file_version == snapshot.meta.base_version);
    if !is_known_at_base_version {
        let desk_file = loop {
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
            let answer = connection.read_entry_attributes_until(
                &path_names,
                call_start + UNREACHABLE_READ_WAIT_DURATION,
            );
            let mut kept = lock(&shared.kept_entries);
            if !kept.can_apply(&path_names, connection_generation, started) {
                drop(kept);
                continue;
            }
            match answer {
                Ok(answer) => {
                    kept.store_changed_attributes(&path_names, answer.attributes.clone());
                    drop(kept);
                    break Some(AnsweredFile {
                        attributes: answer.attributes,
                        connection_generation,
                        started,
                    });
                }
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    kept.remove_entry(&path_names);
                    drop(kept);
                    break None;
                }
                Err(call_error) => {
                    drop(kept);
                    if let Some(session_error) =
                        shared.handle_call_error(call_error, connection_generation)
                    {
                        return Err(session_error);
                    }
                }
            }
        };
        let Some(desk_file) = desk_file else {
            if snapshot.meta.desk_may_lack {
                shared
                    .outbox
                    .mark_file_absent(entry_number, waiting_names::read_unix_time())
                    .map_err(outbox_error_to_session)?;
                shared.wake_outbox_sender();
                return Ok(());
            }
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                OutboxEntryState::GoneFromDesk,
            )?;
            return Ok(());
        };
        let desk_attributes = &desk_file.attributes;
        let renamed_file = snapshot.meta.moved_from.as_ref().filter(|moved_file| {
            moved_file.desk_move == outbox::DeskMove::Rename
                && waiting_names::is_moved_entry(moved_file, desk_attributes)
        });
        if let Some(moved_file) = renamed_file {
            waiting_names::settle_moved_file(
                shared,
                entry_number,
                &snapshot,
                moved_file,
                desk_attributes,
            )?;
            shared.wake_outbox_sender();
            return Ok(());
        }
        if desk_attributes.file_version != snapshot.meta.base_version {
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
            match compare_rebased_write_content(shared, &snapshot, &path_names, desk_attributes)? {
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
            let attributes_outcome = send_edit_attributes(
                shared,
                &snapshot,
                edit_times,
                &desk_attributes.file_version,
                call_start,
            )?;
            return settle_written_edit(
                shared,
                send_claim,
                &snapshot,
                desk_file,
                attributes_outcome,
                false,
            );
        }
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
    let started = lock(&shared.kept_entries).read_stamp();
    let write_result = connection.write_session_file_streamed(
        &path_names,
        &snapshot.meta.base_version,
        snapshot.finished_write.file_length_bytes,
        &wire_written_ranges,
        snapshot.finished_write.snapshot.entry_times,
        |chunk| source.read(chunk),
    );
    match write_result {
        Ok(attributes) => {
            lock(&shared.change_events).note_saved_edit(
                &path_names,
                &attributes.file_version,
                false,
            );
            let written_file = AnsweredFile {
                attributes,
                connection_generation,
                started,
            };
            let attributes_outcome = send_edit_attributes(
                shared,
                &snapshot,
                EntryTimes::default(),
                &written_file.attributes.file_version,
                call_start,
            )?;
            settle_written_edit(
                shared,
                send_claim,
                &snapshot,
                written_file,
                attributes_outcome,
                true,
            )
        }
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(
            FileServiceRefusal::Changed | FileServiceRefusal::NotFound,
        ))) if is_known_at_base_version => {
            lock(&shared.kept_entries).mark_attributes_unknown(&path_names);
            shared.wake_outbox_sender();
            Ok(())
        }
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(refusal))) => {
            set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                build_refused_entry_state(refusal),
            )
        }
        Err(FileServiceStreamWriteError::Undone {
            refusal,
            restored_attributes,
        }) => {
            let path_guard = shared.spool.path_guard(&path_names);
            lock(&shared.kept_entries).mark_attributes_unknown(&path_names);
            shared.move_edits_to_version(
                &path_names,
                &snapshot.meta.base_version,
                &restored_attributes,
            )?;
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
            if let Some(session_error) = shared.handle_call_error(call_error, connection_generation)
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
            &CallUrgency::FOREGROUND,
        );
        if let Some(local_error) = comparison.local_error.take() {
            return Err(SessionFolderError::StateFolder(local_error));
        }
        let outcome = comparison
            .check_answer(answer, &desk_attributes.file_version, range.byte_count)
            .map_err(|call_error| {
                shared
                    .handle_call_error(call_error, connection_generation)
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

/// `target_names`, the link target that desk answered for a link in the
/// folder `parent_path_names`, when every `..` in it stands before its first
/// name and the `..` entries climb at most to the session folder root. `None`
/// for every other target, and for a target with an empty name, a `.`, or a
/// name that holds `/`, `\` or NUL. Example: parent names `["esc"]` with
/// `["..", "lib", "x"]` answer the same names, and `["d", "up", "..", "x"]`
/// answers `None`.
fn contained_viewer_link_target_names(
    parent_path_names: &[String],
    target_names: &[String],
) -> Option<Vec<String>> {
    let mut climb_count = 0usize;
    let mut has_name = false;
    for name in target_names {
        if name.is_empty()
            || name == "."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return None;
        }
        if name != ".." {
            has_name = true;
            continue;
        }
        if has_name {
            return None;
        }
        climb_count += 1;
        if climb_count > parent_path_names.len() {
            return None;
        }
    }
    Some(target_names.to_vec())
}
