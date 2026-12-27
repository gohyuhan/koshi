//! The viewer-side state of one session folder: the state folder
//! on disk, one shared file service connection, the kept listings
//! and attributes, and the on-disk byte range cache.
//!
//! One `SessionFolder` per saved server owns at most one live
//! connection. The first call that needs desk dials; calls that
//! arrive during the dial wait for the same outcome. After admission
//! the watch stream opens and its reader thread applies each watch
//! record to the kept entries. A dropped link ends the connection
//! and every call on it; the next call dials again.
//!
//! Calls share one deadline across dial, admission and transfer.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use koshi_ipc::file_service::CreatedLinkTarget;
use koshi_ipc::file_service::{
    FileEntryKind, FileServiceAttributes, FileServiceEntry, FileServiceRefusal, WrittenRange,
};
use koshi_ipc::forward_stream::StreamSocket;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_wire::is_retryable_refusal;
use koshi_link::file_service_client::{
    dial_file_service_connection_until, FileRangeAnswer, FileServiceCallError,
    FileServiceConnection, FileServiceDialError, FileServiceStreamWriteError, ListedFolder,
};
use koshi_link::remote_client::{prepare_saved_server, SavedServerHandle};
use serde::{Deserialize, Serialize};

use crate::file_service::write_journal::compute_fnv1a_64_hex;

pub(crate) mod id_table;
pub(crate) mod kept_entries;
pub(crate) mod local_store;
pub(crate) mod mount_lifetime;
pub(crate) mod outbox;
pub(crate) mod range_cache;
pub(crate) mod spool;
pub(crate) mod write_log;

#[cfg(test)]
mod tests;

use id_table::IdTable;
use kept_entries::{KeptEntries, KeptEntryPlan, KeptListPlan};
use koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES;
use local_store::{is_viewer_own_name, LocalStore, LocalStoreError};
use mount_lifetime::SessionFolderMountLifetime;
use outbox::{Outbox, OutboxError};
use range_cache::{RangeCache, MAX_RANGE_CACHE_BYTE_COUNT, RANGE_CACHE_BLOCK_BYTE_COUNT};
use spool::{Spool, SpoolDescription};
use write_log::{LogSnapshot, SnapshotRange, WriteLogError};

pub use outbox::{OutboxEntryState, OutboxEntrySummary, SaveRefusalReason};

/// One rename whose remote call may already have completed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingRename {
    entry_id: u64,
    new_parent_entry_id: u64,
    new_entry_name: String,
    from_path_names: Vec<String>,
    to_path_names: Vec<String>,
    replaced_entry_id: Option<u64>,
    source_entry_identity_key: String,
    replaced_spool_file_numbers: Vec<u64>,
    replaced_outbox_entry_numbers: Vec<u64>,
}

/// Read one pending rename, if one is stored.
fn read_pending_rename(path: &Path) -> io::Result<Option<PendingRename>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(read_error) => return Err(read_error),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|parse_error| io::Error::new(io::ErrorKind::InvalidData, parse_error))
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

/// The answer a person gives to an outbox prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxAnswer {
    /// Send the entry to desk now.
    Send,
    /// Discard the entry and its bytes.
    Discard,
    /// Show the entry's stored details. The entry does not change.
    Show,
}

/// One outbox entry shown to a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownOutboxEntry {
    /// The entry's path on desk.
    pub path_names: Vec<String>,
    /// The version of desk's file this edit started from.
    pub base_version: String,
    /// The resulting file length after the edit.
    pub file_length_bytes: u64,
    /// What the entry waits for.
    pub outbox_state: OutboxEntryState,
    /// The changed ranges in offset order.
    pub written_ranges: Vec<WrittenRange>,
}

/// The entry id of the session folder's root.
pub const ROOT_ENTRY_ID: u64 = id_table::ROOT_ENTRY_ID;

/// How long a call whose answer the viewer does not hold waits for
/// desk: 10 seconds from the call's start.
const UNREACHABLE_READ_WAIT_DURATION: Duration = Duration::from_secs(10);

/// The text of the `format` file in state format 1.
const STATE_FOLDER_FORMAT_TEXT: &str = "1\n";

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
    /// The edit is streaming to desk and cannot be discarded now.
    OutboxEntrySending,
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
                write!(formatter, "the edit is being saved on desk now")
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
    id_table: Mutex<IdTable>,
    id_append_lock: Mutex<Option<std::fs::File>>,
    /// The path of the `ids` file.
    ids_file_path: PathBuf,
    id_state_error: Mutex<Option<String>>,
    range_cache: RangeCache,
    in_flight_range_fetches: Mutex<HashSet<RangeFetchKey>>,
    in_flight_range_fetches_changed: Condvar,
    root_kind: Mutex<Option<RootKind>>,
    watch_reader_handle: Mutex<Option<JoinHandle<()>>>,
    is_closed: AtomicBool,
    state_folder_path: PathBuf,
    pending_rename: Mutex<Option<PendingRename>>,
    rename_operation_lock: Mutex<()>,
    spool: Spool,
    outbox: Outbox,
    local_store: LocalStore,
    is_sender_closed: AtomicBool,
    sender_wake: Mutex<u64>,
    sender_wake_changed: Condvar,
    sender_thread_handle: Mutex<Option<JoinHandle<()>>>,
    mount_lifetime: Mutex<SessionFolderMountLifetime>,
    watch_record_sender: Mutex<Option<Sender<koshi_ipc::file_service::FileServiceWatchRecord>>>,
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
/// with length 0, an empty version and mode 0755.
fn synthetic_drive_root_attributes() -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::Directory,
        file_length_bytes: 0,
        file_version: String::new(),
        entry_identity_key: String::new(),
        unix_mode: 0o755,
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

    /// Delete the cache, the id table, the spool and the local store.
    fn remove_mounted_state(&self) -> Result<(), SessionFolderError> {
        self.local_store.clear();
        match std::fs::remove_file(&self.ids_file_path) {
            Ok(()) => {}
            Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => {}
            Err(io_error) => return Err(SessionFolderError::StateFolder(io_error)),
        }
        for folder_name in ["cache", "spool", "local-store", "nfs-create-verifiers"] {
            let folder_path = self.state_folder_path.join(folder_name);
            match std::fs::remove_dir_all(&folder_path) {
                Ok(()) => {}
                Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => {}
                Err(io_error) => return Err(SessionFolderError::StateFolder(io_error)),
            }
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

    /// Return the slot from `Dialing` to `Idle` and wake waiters.
    fn set_slot_idle(&self) {
        *lock(&self.connection_slot) = ConnectionSlot::Idle;
        self.connection_slot_changed.notify_all();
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
                    return Err(SessionFolderError::GrantRefused { message });
                }
                Err(_) => None,
            };
            let Some(admitted_connection) = admitted_connection else {
                if self.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start) {
                    self.set_slot_idle();
                    return Err(SessionFolderError::Unreachable);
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
                    self.set_slot_idle();
                    return Err(SessionFolderError::Unreachable);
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

/// The watch reader loop of one connection: read watch records
/// and apply each to the kept entries, dropping the cached blocks
/// of every path the record names. The watch socket holds no
/// read timeout; the engine closes it when the link ends, so
/// the reader ends at EOF.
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
            koshi_ipc::file_service::FileServiceWatchRecord,
        >(&mut watch_socket)
        {
            Ok(watch_record) => watch_record,
            // The watch socket holds no read timeout: the engine
            // closes it when the link ends, so the reader ends at
            // EOF.
            Err(_) => break,
        };
        let block_drop_paths = {
            let slot = lock(&shared.connection_slot);
            if !matches!(
                &*slot,
                ConnectionSlot::Live { connection_generation: current, .. }
                    if *current == connection_generation
            ) {
                return;
            }
            lock(&shared.kept_entries).apply_watch_record(&watch_record)
        };
        for block_drop_path in block_drop_paths {
            shared.range_cache.delete_path_blocks(&block_drop_path);
        }
        if let Some(sender) = lock(&shared.watch_record_sender).clone() {
            let _ = sender.send(watch_record);
        }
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
        let server_key = compute_fnv1a_64_hex(certificate_fingerprint.as_bytes());
        let state_folder_path = state_directory.join("session-folders").join(server_key);
        let parent = state_directory.join("session-folders");
        koshi_paths::ensure_private_directory(&parent).map_err(SessionFolderError::StateFolder)?;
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
        let pending_rename = read_pending_rename(&state_folder_path.join("pending-rename.json"))
            .map_err(SessionFolderError::StateFolder)?;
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
            id_table: Mutex::new(id_table),
            id_append_lock: Mutex::new(Some(ids_append_file)),
            ids_file_path,
            id_state_error: Mutex::new(None),
            range_cache,
            in_flight_range_fetches: Mutex::new(HashSet::new()),
            in_flight_range_fetches_changed: Condvar::new(),
            root_kind: Mutex::new(None),
            watch_reader_handle: Mutex::new(None),
            is_closed: AtomicBool::new(false),
            state_folder_path: state_folder_path.clone(),
            pending_rename: Mutex::new(pending_rename),
            rename_operation_lock: Mutex::new(()),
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
            watch_record_sender: Mutex::new(None),
        });
        let folder = SessionFolder {
            state_lease: std::sync::RwLock::new(Some(lease)),
            shared,
        };
        if !is_resumed {
            {
                let _rename_operation_guard = lock(&folder.shared.rename_operation_lock);
                folder.reconcile_pending_rename()?;
            }
            folder
                .shared
                .spool
                .drain(|finished_write| {
                    folder
                        .shared
                        .outbox
                        .merge_finished_write(finished_write, OutboxEntryState::NeedsChoice)
                        .map(|_| ())
                        .map_err(outbox_error_to_session)
                })
                .map_err(|finish_error| match finish_error {
                    spool::SpoolFinishError::Snapshot(io_error) => {
                        SessionFolderError::StateFolder(io_error)
                    }
                    spool::SpoolFinishError::Finish(session_error) => session_error,
                })?;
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

    /// Send each watch record from the change watch stream to `sender`.
    pub fn set_watch_record_sender(
        &self,
        sender: Sender<koshi_ipc::file_service::FileServiceWatchRecord>,
    ) {
        *lock(&self.shared.watch_record_sender) = Some(sender);
    }

    /// Stop sending watch records, closing the watch record channel.
    pub fn clear_watch_record_sender(&self) {
        lock(&self.shared.watch_record_sender).take();
    }

    /// The state folder of this mounted folder.
    pub fn state_folder_path(&self) -> &Path {
        &self.shared.state_folder_path
    }

    fn exclusive_create_verifier_path(&self, entry_id: u64) -> PathBuf {
        self.shared
            .state_folder_path
            .join("nfs-create-verifiers")
            .join(entry_id.to_string())
    }

    /// Store the verifier of an NFS EXCLUSIVE create for `entry_id`.
    pub fn store_exclusive_create_verifier(
        &self,
        entry_id: u64,
        verifier: u64,
    ) -> std::io::Result<()> {
        let verifier_path = self.exclusive_create_verifier_path(entry_id);
        if let Some(verifier_directory) = verifier_path.parent() {
            std::fs::create_dir_all(verifier_directory)?;
        }
        std::fs::write(verifier_path, verifier.to_be_bytes())
    }

    /// Whether `verifier` is the stored EXCLUSIVE create verifier of `entry_id`.
    pub fn is_exclusive_create_verifier(&self, entry_id: u64, verifier: u64) -> bool {
        match std::fs::read(self.exclusive_create_verifier_path(entry_id)) {
            Ok(bytes) => bytes.len() == 8 && bytes == verifier.to_be_bytes(),
            Err(_) => false,
        }
    }

    /// Remove the stored EXCLUSIVE create verifier of `entry_id`.
    pub fn remove_exclusive_create_verifier(&self, entry_id: u64) {
        let _ = std::fs::remove_file(self.exclusive_create_verifier_path(entry_id));
    }

    /// Return the known id of the entry `path_names` names, without a desk call.
    pub fn known_entry_id_for_path(&self, path_names: &[String]) -> Option<u64> {
        let id_table = lock(&self.shared.id_table);
        let mut current_id = ROOT_ENTRY_ID;
        for name in path_names {
            current_id = id_table.find_entry_id(current_id, name)?;
        }
        Some(current_id)
    }

    /// Return the parent id of `entry_id`, when the table holds one.
    pub fn parent_entry_id(&self, entry_id: u64) -> Option<u64> {
        lock(&self.shared.id_table).parent_entry_id(entry_id)
    }

    /// Return the ids of the listed entries in `folder_entry_id`,
    /// assigning an id to each entry without one.
    pub fn assign_listed_entry_ids(
        &self,
        folder_entry_id: u64,
        entry_names: &[String],
    ) -> Result<Vec<u64>, SessionFolderError> {
        self.assign_entry_ids(folder_entry_id, entry_names)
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
        let mut path = self.resolve_entry_path_names(parent_entry_id)?;
        path.push(entry_name.to_string());
        koshi_ipc::file_service::validate_path_names(&path, false)
            .map_err(SessionFolderError::Refused)?;
        let (stored_name, attributes) = self.read_path_attributes(&path, call_start)?;
        let entry_id = self.assign_entry_id(parent_entry_id, &stored_name)?;
        let stored_path = stored_entry_path_names(&path, &stored_name);
        Ok(FoundEntry {
            entry_id,
            attributes: self.present_attributes(&stored_path, attributes),
        })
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
        let path = self.resolve_entry_path_names(entry_id)?;
        let (_, attributes) = self.read_path_attributes(&path, Instant::now())?;
        Ok(self.present_attributes(&path, attributes))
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
        let folder_path_names = self.resolve_entry_path_names(folder_entry_id)?;
        loop {
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            if folder_entry_id == ROOT_ENTRY_ID && self.shared.is_drive_root_kind() {
                return self.drive_root_listing(call_start);
            }
            let plan = lock(&self.shared.kept_entries).plan_list_folder(&folder_path_names);
            if let KeptListPlan::Answered(known_listing) = plan {
                return Ok(self.present_listing(
                    &folder_path_names,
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
                &folder_path_names,
                self.shared.is_drive_root_kind(),
                call_start + UNREACHABLE_READ_WAIT_DURATION,
            );
            let mut kept = lock(&self.shared.kept_entries);
            if !kept.can_apply(&folder_path_names, connection_generation, started) {
                continue;
            }
            match answer {
                Ok(mut listed_folders) => {
                    if listed_folders.is_empty() {
                        return Err(SessionFolderError::MalformedAnswer {
                            error_detail: "the listing answer holds no folder".to_string(),
                        });
                    }
                    kept.store_listing_answer(&listed_folders, connection_generation, started);
                    drop(kept);
                    let requested_folder = listed_folders.remove(0);
                    return Ok(self.present_listing(
                        &folder_path_names,
                        FolderListing {
                            entries: requested_folder.entries,
                            unrepresentable_entry_names: requested_folder
                                .unrepresentable_entry_names,
                        },
                    ));
                }
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    kept.remove_entry(&folder_path_names);
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    drop(kept);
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
        let outcome = self.read_file_range_at(
            entry_id,
            start_offset_byte_count,
            byte_count,
            output_bytes,
            Instant::now(),
        );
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
        let path_names = self.resolve_entry_path_names(entry_id)?;
        if self.shared.local_store.lookup(&path_names).is_some()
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
                &path_names,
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
    }

    /// Join background threads and compact the id file. The caller holds the state lease write guard.
    fn finish_stopping_handles(&self) {
        self.shared.join_watch_reader();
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
        let _lease = self.begin_call()?;
        let mut path_names = self.resolve_entry_path_names(entry_id)?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            return self
                .shared
                .local_store
                .write(&path_names, start_offset_byte_count, bytes)
                .map_err(local_store_error_to_session);
        }
        self.edit_spool(&mut path_names, |path, base_version, base_length| {
            self.shared.spool.write(
                path,
                base_version,
                base_length,
                start_offset_byte_count,
                bytes,
            )
        })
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
        let mut path_names = self.resolve_entry_path_names(entry_id)?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            return self
                .shared
                .local_store
                .truncate(&path_names, new_length_bytes)
                .map_err(local_store_error_to_session);
        }
        self.edit_spool(&mut path_names, |path, base_version, base_length| {
            self.shared
                .spool
                .truncate(path, base_version, base_length, new_length_bytes)
        })
    }

    /// Finish the app's write to `entry_id`: move the spooled bytes
    /// into the outbox and start the send.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id and
    /// [`SessionFolderError::StateFolder`] when the outbox or spool
    /// cannot hold the write.
    pub fn sync_file(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let path_names = self.resolve_entry_path_names(entry_id)?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            return Ok(());
        }
        let has_finished_write = self
            .shared
            .spool
            .finish_path(&path_names, |finished_write| {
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
            })?;
        if has_finished_write {
            self.shared.wake_outbox_sender();
        }
        Ok(())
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
        let mut path_names = self.resolve_entry_path_names(parent_entry_id)?;
        path_names.push(entry_name.to_string());
        koshi_ipc::file_service::validate_path_names(&path_names, false)
            .map_err(SessionFolderError::Refused)?;
        if is_viewer_own_name(entry_name) {
            if self.shared.local_store.lookup(&path_names).is_some() {
                return Err(SessionFolderError::Refused(FileServiceRefusal::Exists));
            }
            let attributes = self
                .shared
                .local_store
                .create(&path_names, unix_mode)
                .map_err(local_store_error_to_session)?;
            let entry_id = self.assign_entry_id(parent_entry_id, entry_name)?;
            return Ok(FoundEntry {
                entry_id,
                attributes: self.present_attributes(&path_names, attributes),
            });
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
            let answer = connection.create_file(&path_names, unix_mode);
            match answer {
                Ok(attributes) => {
                    let mut kept = lock(&self.shared.kept_entries);
                    if kept.can_apply(&path_names, connection_generation, started) {
                        kept.store_entry_attributes(&path_names, attributes.clone());
                    }
                    drop(kept);
                    let presented = self.present_attributes(&path_names, attributes);
                    let entry_id = self.assign_entry_id(parent_entry_id, entry_name)?;
                    return Ok(FoundEntry {
                        entry_id,
                        attributes: presented,
                    });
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
        let mut path_names = self.resolve_entry_path_names(parent_entry_id)?;
        path_names.push(entry_name.to_string());
        koshi_ipc::file_service::validate_path_names(&path_names, false)
            .map_err(SessionFolderError::Refused)?;
        if is_viewer_own_name(entry_name) {
            return Err(SessionFolderError::Refused(
                FileServiceRefusal::PermissionDenied,
            ));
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
            match connection.create_folder(&path_names, unix_mode) {
                Ok(attributes) => {
                    let mut kept = lock(&self.shared.kept_entries);
                    if kept.can_apply(&path_names, connection_generation, started) {
                        kept.store_entry_attributes(&path_names, attributes.clone());
                    }
                    drop(kept);
                    let presented = self.present_attributes(&path_names, attributes);
                    let entry_id = self.assign_entry_id(parent_entry_id, entry_name)?;
                    return Ok(FoundEntry {
                        entry_id,
                        attributes: presented,
                    });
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
        let mut path_names = self.resolve_entry_path_names(parent_entry_id)?;
        path_names.push(entry_name.to_string());
        koshi_ipc::file_service::validate_path_names(&path_names, false)
            .map_err(SessionFolderError::Refused)?;
        if is_viewer_own_name(entry_name) {
            return Err(SessionFolderError::Refused(
                FileServiceRefusal::PermissionDenied,
            ));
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
            match connection.create_link(&path_names, link_target) {
                Ok(attributes) => {
                    let mut kept = lock(&self.shared.kept_entries);
                    if kept.can_apply(&path_names, connection_generation, started) {
                        kept.store_entry_attributes(&path_names, attributes.clone());
                    }
                    drop(kept);
                    let presented = self.present_attributes(&path_names, attributes);
                    let entry_id = self.assign_entry_id(parent_entry_id, entry_name)?;
                    return Ok(FoundEntry {
                        entry_id,
                        attributes: presented,
                    });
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
    pub fn delete_entry(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        let _lease = self.begin_call()?;
        let path_names = self.resolve_entry_path_names(entry_id)?;
        if self.shared.local_store.lookup(&path_names).is_some() {
            let _path_guards = self.shared.spool.lock_all_path_guards();
            self.shared
                .local_store
                .remove(&path_names)
                .map_err(local_store_error_to_session)?;
            self.remove_entry_subtree_id(entry_id)?;
            lock(&self.shared.kept_entries).remove_entry(&path_names);
            return Ok(());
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
            let attributes = match connection.read_entry_attributes(&path_names) {
                Ok(answer) => answer.attributes,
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
            };
            let _path_guards = self.shared.spool.lock_all_path_guards();
            let outbox_reservation = self
                .shared
                .outbox
                .reserve_remove_subtree(&path_names)
                .map_err(outbox_error_to_session)?;
            let delete_result = connection.delete_entry(&path_names, &attributes.file_version);
            match delete_result {
                Ok(()) => {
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
                    self.remove_entry_subtree_id(entry_id)?;
                    return Ok(());
                }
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
                }
            }
        }
    }

    /// Rename the entry `entry_id` names into `new_parent_entry_id` under
    /// `new_entry_name`.
    ///
    /// # Errors
    /// The errors of [`Self::create_file`].
    pub fn rename_entry(
        &self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
    ) -> Result<FoundEntry, SessionFolderError> {
        let _lease = self.acquire_call_lease()?;
        let _rename_operation_guard = lock(&self.shared.rename_operation_lock);
        if let Some((pending_rename, attributes)) = self.reconcile_pending_rename()? {
            if pending_rename.entry_id == entry_id
                && pending_rename.new_parent_entry_id == new_parent_entry_id
                && pending_rename.new_entry_name == new_entry_name
            {
                let presented = self.present_attributes(&pending_rename.to_path_names, attributes);
                return Ok(FoundEntry {
                    entry_id,
                    attributes: presented,
                });
            }
        }
        let from_path_names = self.resolve_entry_path_names(entry_id)?;
        let mut to_path_names = self.resolve_entry_path_names(new_parent_entry_id)?;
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
        let replaced_entry_id =
            lock(&self.shared.id_table).find_entry_id(new_parent_entry_id, new_entry_name);
        let call_start = Instant::now();
        let pending_rename_path = self.shared.state_folder_path.join("pending-rename.json");
        loop {
            if lock(&self.shared.pending_rename).is_some() {
                if let Some((pending_rename, attributes)) = self.reconcile_pending_rename()? {
                    if pending_rename.entry_id == entry_id
                        && pending_rename.new_parent_entry_id == new_parent_entry_id
                        && pending_rename.new_entry_name == new_entry_name
                    {
                        let presented =
                            self.present_attributes(&pending_rename.to_path_names, attributes);
                        return Ok(FoundEntry {
                            entry_id,
                            attributes: presented,
                        });
                    }
                }
            }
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
            let _path_guards = self.shared.spool.lock_all_path_guards();
            let replaced_version = match connection.read_entry_attributes(&to_path_names) {
                Ok(answer) => Some(answer.attributes.file_version.clone()),
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => None,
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
            };
            if self
                .shared
                .local_store
                .has_rename_collision(&from_path_names, &to_path_names)
            {
                return Err(SessionFolderError::Refused(FileServiceRefusal::Exists));
            }
            let outbox_reservation = self
                .shared
                .outbox
                .reserve_rename(&from_path_names, &to_path_names)
                .map_err(outbox_error_to_session)?;
            let replaced_spool_file_numbers = self
                .shared
                .spool
                .destination_file_numbers(&from_path_names, &to_path_names);
            let replaced_outbox_entry_numbers =
                outbox_reservation.destination_entry_numbers(&from_path_names, &to_path_names);
            let source_attributes = match connection.read_entry_attributes(&from_path_names) {
                Ok(answer) => answer.attributes,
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
            let pending_rename = PendingRename {
                entry_id,
                new_parent_entry_id,
                new_entry_name: new_entry_name.to_string(),
                from_path_names: from_path_names.clone(),
                to_path_names: to_path_names.clone(),
                replaced_entry_id,
                source_entry_identity_key: source_attributes.entry_identity_key,
                replaced_spool_file_numbers,
                replaced_outbox_entry_numbers,
            };
            write_pending_rename(&pending_rename_path, &pending_rename)
                .map_err(SessionFolderError::StateFolder)?;
            *lock(&self.shared.pending_rename) = Some(pending_rename.clone());
            let rename_result = connection.rename_entry(
                &from_path_names,
                &to_path_names,
                replaced_version.as_deref(),
            );
            let attributes = match rename_result {
                Ok(attributes) => attributes,
                Err(FileServiceCallError::Refused(refusal)) => {
                    self.clear_pending_rename_state()?;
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
            self.apply_completed_rename(
                &pending_rename,
                &attributes,
                connection_generation,
                started,
                outbox_reservation,
            )?;
            self.clear_pending_rename_state()?;
            drop(_path_guards);
            let presented = self.present_attributes(&to_path_names, attributes);
            return Ok(FoundEntry {
                entry_id,
                attributes: presented,
            });
        }
    }

    /// List the outbox entries in entry-number order.
    pub fn list_outbox_entries(&self) -> Vec<OutboxEntrySummary> {
        self.shared.outbox.list_entries()
    }

    /// Answer one outbox prompt: send, discard, or show the edit.
    ///
    /// # Errors
    /// [`SessionFolderError::OutboxEntryNotFound`] for an unknown number,
    /// [`SessionFolderError::OutboxEntrySending`] for `Discard` while a
    /// save of that entry streams to desk, and
    /// [`SessionFolderError::StateFolder`] when the outbox cannot be
    /// written.
    pub fn answer_outbox_entry(
        &self,
        entry_number: u64,
        answer: OutboxAnswer,
    ) -> Result<Option<ShownOutboxEntry>, SessionFolderError> {
        let _lease = self.begin_call()?;
        match answer {
            OutboxAnswer::Show => {
                let snapshot = self
                    .shared
                    .outbox
                    .snapshot(entry_number)
                    .map_err(outbox_error_to_session)?;
                Ok(Some(ShownOutboxEntry {
                    path_names: snapshot.meta.path_names,
                    base_version: snapshot.meta.base_version,
                    file_length_bytes: snapshot.finished_write.file_length_bytes,
                    outbox_state: snapshot.meta.outbox_state,
                    written_ranges: snapshot.finished_write.snapshot.written_ranges(),
                }))
            }
            OutboxAnswer::Send => {
                self.shared
                    .outbox
                    .mark_entry_waiting_to_send(entry_number)
                    .map_err(outbox_error_to_session)?;
                self.shared.wake_outbox_sender();
                Ok(None)
            }
            OutboxAnswer::Discard => {
                let path = self.shared.outbox.entry_path(entry_number);
                let _path_guard = path
                    .as_deref()
                    .map(|names| self.shared.spool.path_guard(names));
                self.shared
                    .outbox
                    .remove_entry(entry_number)
                    .map_err(outbox_error_to_session)?;
                Ok(None)
            }
        }
    }

    /// Whether the folder is mounted.
    pub fn is_mounted(&self) -> bool {
        lock(&self.shared.mount_lifetime).is_mounted()
    }

    /// The number of attached terminals that hold the folder.
    pub fn attached_terminal_count(&self) -> u32 {
        lock(&self.shared.mount_lifetime).attached_terminal_count()
    }

    /// Mark the folder mounted at its first use.
    pub fn note_mounted(&self, now: Instant) {
        let mut mount_lifetime = lock(&self.shared.mount_lifetime);
        mount_lifetime.note_first_use(now);
    }

    /// Record that one more terminal is attached to the folder.
    pub fn attach_terminal(&self, now: Instant) {
        lock(&self.shared.mount_lifetime).attach_terminal(now);
    }

    /// Record that one attached terminal ended.
    pub fn detach_terminal(&self, now: Instant) {
        lock(&self.shared.mount_lifetime).detach_terminal(now);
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
    /// into the outbox, close the folder and delete the cache, the id
    /// table and the local store. The outbox stays. A pending rename
    /// keeps the cache, the id table, the local store and the spool
    /// until a later open recovers it.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when the state folder
    /// cannot be cleaned.
    pub fn unmount(&self) -> Result<(), SessionFolderError> {
        if !self.shared.is_closed.swap(true, Ordering::SeqCst) {
            self.cancel_open_handles();
        }
        self.clear_watch_record_sender();
        let mut lease = self
            .state_lease
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if lease.is_none() {
            return Ok(());
        }
        if lock(&self.shared.pending_rename).is_some() {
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

    /// Unmount at once when the grant ends. Returns `true` when a
    /// mounted folder unmounted, and `false` when the folder was not
    /// mounted.
    ///
    /// # Errors
    /// [`SessionFolderError::StateFolder`] when the state folder
    /// cannot be cleaned.
    pub fn unmount_on_grant_end(&self) -> Result<bool, SessionFolderError> {
        if !lock(&self.shared.mount_lifetime).should_force_unmount_on_grant_end() {
            return Ok(false);
        }
        if !self.shared.is_closed.swap(true, Ordering::SeqCst) {
            self.cancel_open_handles();
        }
        self.clear_watch_record_sender();
        let mut lease = self
            .state_lease
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if lease.is_none() {
            return Ok(false);
        }
        if lock(&self.shared.pending_rename).is_some() {
            self.finish_stopping_handles();
            lease.take();
            return Ok(true);
        }
        self.shared.flush_spool_into_outbox()?;
        self.finish_stopping_handles();
        let removal_result = self.shared.remove_mounted_state();
        lease.take();
        removal_result?;
        Ok(true)
    }
}

impl Drop for SessionFolder {
    fn drop(&mut self) {
        self.close();
    }
}

impl SessionFolder {
    fn acquire_call_lease(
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

    fn begin_call(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, Option<std::fs::File>>, SessionFolderError> {
        let lease = self.acquire_call_lease()?;
        let _rename_operation_guard = lock(&self.shared.rename_operation_lock);
        self.reconcile_pending_rename()?;
        Ok(lease)
    }

    fn clear_pending_rename_state(&self) -> Result<(), SessionFolderError> {
        let pending_rename_path = self.shared.state_folder_path.join("pending-rename.json");
        clear_pending_rename(&pending_rename_path).map_err(SessionFolderError::StateFolder)?;
        *lock(&self.shared.pending_rename) = None;
        self.shared.wake_outbox_sender();
        Ok(())
    }

    fn reconcile_pending_rename(
        &self,
    ) -> Result<Option<(PendingRename, FileServiceAttributes)>, SessionFolderError> {
        let pending_rename = match lock(&self.shared.pending_rename).clone() {
            Some(pending_rename) => pending_rename,
            None => return Ok(None),
        };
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
            let path_guards = self.shared.spool.lock_all_path_guards();
            let source_answer = connection.read_entry_attributes(&pending_rename.from_path_names);
            let source_attributes = match source_answer {
                Ok(answer) => Some(answer.attributes),
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => None,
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
            };
            let destination_answer =
                connection.read_entry_attributes(&pending_rename.to_path_names);
            let destination_attributes = match destination_answer {
                Ok(answer) => Some(answer.attributes),
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => None,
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
            };
            let source_still_holds_identity =
                source_attributes.as_ref().is_some_and(|attributes| {
                    attributes.entry_identity_key == pending_rename.source_entry_identity_key
                });
            let completed_destination = destination_attributes.filter(|attributes| {
                !source_still_holds_identity
                    && attributes.entry_identity_key == pending_rename.source_entry_identity_key
            });
            if let Some(attributes) = completed_destination {
                let outbox_reservation = self
                    .shared
                    .outbox
                    .reserve_rename(
                        &pending_rename.from_path_names,
                        &pending_rename.to_path_names,
                    )
                    .map_err(outbox_error_to_session)?;
                self.apply_completed_rename(
                    &pending_rename,
                    &attributes,
                    connection_generation,
                    started,
                    outbox_reservation,
                )?;
                drop(path_guards);
                self.clear_pending_rename_state()?;
                return Ok(Some((pending_rename, attributes)));
            }
            drop(path_guards);
            self.clear_pending_rename_state()?;
            return Ok(None);
        }
    }

    /// Remove `entry_id` and every descendant from the id table, delete
    /// their exclusive-create verifiers, and persist the leave lines.
    fn remove_entry_subtree_id(&self, entry_id: u64) -> Result<(), SessionFolderError> {
        self.check_id_state()?;
        let mut writer = lock(&self.shared.id_append_lock);
        let removed_entry_ids = lock(&self.shared.id_table).remove_entry_subtree(entry_id);
        if removed_entry_ids.is_empty() {
            return Err(SessionFolderError::StaleEntryId);
        }
        for removed_entry_id in removed_entry_ids {
            self.remove_exclusive_create_verifier(removed_entry_id);
        }
        self.persist_pending_id_lines_locked(&mut writer)
    }

    /// Apply one remote-completed rename to the kept entries and local state.
    fn apply_completed_rename(
        &self,
        pending_rename: &PendingRename,
        attributes: &FileServiceAttributes,
        connection_generation: u64,
        started: u64,
        outbox_reservation: outbox::OutboxSubtreeReservation,
    ) -> Result<(), SessionFolderError> {
        {
            let mut kept = lock(&self.shared.kept_entries);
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
        self.shared
            .spool
            .rename_subtree(
                &pending_rename.from_path_names,
                &pending_rename.to_path_names,
                &attributes.file_version,
                &pending_rename.replaced_spool_file_numbers,
            )
            .map_err(SessionFolderError::StateFolder)?;
        self.shared
            .outbox
            .apply_reserved_rename(
                outbox_reservation,
                &pending_rename.from_path_names,
                &pending_rename.to_path_names,
                &attributes.file_version,
                &pending_rename.replaced_outbox_entry_numbers,
            )
            .map_err(outbox_error_to_session)?;
        self.shared
            .local_store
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
        let mut writer = lock(&self.shared.id_append_lock);
        let removed_entry_ids = {
            let mut table = lock(&self.shared.id_table);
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
        match IdTable::open(&self.shared.ids_file_path) {
            Ok(durable_table) => {
                *lock(&self.shared.id_table) = durable_table;
                Ok(())
            }
            Err(restore_error) => {
                let detail = format!(
                    "the id table could not be restored after append and rewrite failures: {restore_error}"
                );
                tracing::error!("{detail}");
                *lock(&self.shared.id_state_error) = Some(detail.clone());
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
            match id_table::open_append_file(&self.shared.ids_file_path) {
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
        let mut table = lock(&self.shared.id_table);
        let needs_rewrite = append_result.is_ok() && table.note_lines_appended(lines.len());
        if append_result.is_ok() && !needs_rewrite {
            return Ok(());
        }
        let (snapshot, line_count) = table.render_rewrite_text();
        drop(table);
        let previous_writer = writer.take();
        let rewrite_result =
            id_table::write_rewritten_ids_file(&self.shared.ids_file_path, &snapshot);
        if rewrite_result.is_ok() {
            lock(&self.shared.id_table).note_rewritten(line_count);
            return Ok(());
        }
        if append_result.is_err() {
            self.restore_id_table_after_write_failure()?;
        }
        if append_result.is_ok() {
            if let Ok(append_file) = id_table::open_append_file(&self.shared.ids_file_path) {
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
        let lines = lock(&self.shared.id_table).take_pending_append_lines();
        if lines.is_empty() {
            return Ok(());
        }
        self.write_id_lines(writer, lines)
    }

    /// Resolve `entry_id` to its path names, touching the id and
    /// every ancestor.
    fn check_id_state(&self) -> Result<(), SessionFolderError> {
        match lock(&self.shared.id_state_error).as_deref() {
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
        let mut id_table = lock(&self.shared.id_table);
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

    fn assign_entry_ids(
        &self,
        parent_entry_id: u64,
        entry_names: &[String],
    ) -> Result<Vec<u64>, SessionFolderError> {
        self.check_id_state()?;
        let mut writer = lock(&self.shared.id_append_lock);
        {
            let mut table = lock(&self.shared.id_table);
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
            match id_table::open_append_file(&self.shared.ids_file_path) {
                Ok(append_file) => *writer = Some(append_file),
                Err(open_error) => return Err(SessionFolderError::StateFolder(open_error)),
            }
        }
        let (entry_ids, lines) = {
            let mut table = lock(&self.shared.id_table);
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
            lock(&self.shared.kept_entries).mark_attributes_unknown(path_names);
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
            if let Err(store_error) = self.shared.range_cache.put_block(
                path_names,
                file_version,
                block_index,
                block_slice,
            ) {
                tracing::warn!("a range cache block did not store: {store_error}");
            }
        }
    }

    /// Remove one in-flight fetch and wake its waiters.
    fn finish_range_fetch_blocks(&self, fetch_keys: &[RangeFetchKey]) {
        {
            let mut in_flight_range_fetches = lock(&self.shared.in_flight_range_fetches);
            for fetch_key in fetch_keys {
                in_flight_range_fetches.remove(fetch_key);
            }
        }
        self.shared.in_flight_range_fetches_changed.notify_all();
    }

    /// Read attributes with a shared call start, for
    /// `read_file_range`'s deadline.
    /// Select the current base and commit the edit under the same path guard.
    /// A desk lookup runs without the guard and must still be current on return.
    fn edit_spool(
        &self,
        path_names: &mut [String],
        edit: impl FnOnce(&[String], &str, u64) -> Result<(), WriteLogError>,
    ) -> Result<(), SessionFolderError> {
        let call_start = Instant::now();
        let mut desk_base: Option<(u64, FileServiceAttributes)> = None;
        loop {
            let path_guard = self.shared.spool.path_guard(path_names);
            if let Some(spooled) = self.shared.spool.describe(path_names) {
                return edit(
                    path_names,
                    &spooled.base_version,
                    spooled.base_file_length_bytes,
                )
                .map_err(write_log_error_to_session);
            }
            if let Some(queued) = self.shared.outbox.entry_meta_for_path(path_names) {
                return edit(path_names, &queued.base_version, queued.file_length_bytes)
                    .map_err(write_log_error_to_session);
            }
            if let Some((started, attributes)) = desk_base.take() {
                if lock(&self.shared.kept_entries).is_path_unchanged(path_names, started) {
                    return edit(
                        path_names,
                        &attributes.file_version,
                        attributes.file_length_bytes,
                    )
                    .map_err(write_log_error_to_session);
                }
            }
            drop(path_guard);
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let started = lock(&self.shared.kept_entries).read_stamp();
            let (stored_name, attributes) = self.read_path_attributes(path_names, call_start)?;
            if attributes.entry_kind != FileEntryKind::RegularFile {
                return Err(SessionFolderError::Refused(
                    FileServiceRefusal::NotRegularFile,
                ));
            }
            if let Some(last_name) = path_names.last_mut() {
                *last_name = stored_name;
            }
            desk_base = Some((started, attributes));
        }
    }

    /// The caller holds the path guard. The spool sets the visible length.
    /// The oldest pending edit identifies the bytes to read from desk.
    fn describe_local_edits(&self, path: &[String]) -> Option<SpoolDescription> {
        let spooled = self.shared.spool.describe(path);
        let Some(queued) = self.shared.outbox.entry_meta_for_path(path) else {
            return spooled;
        };
        Some(SpoolDescription {
            base_version: queued.base_version,
            base_file_length_bytes: queued.base_file_length_bytes,
            logical_length_bytes: spooled
                .map_or(queued.file_length_bytes, |edit| edit.logical_length_bytes),
        })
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
                let mut kept = lock(&self.shared.kept_entries);
                match kept.plan_read_entry_attributes(path) {
                    KeptEntryPlan::Answered(attributes) => return Ok((name, attributes)),
                    KeptEntryPlan::NotFound => {
                        return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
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
                .read_entry_attributes_until(path, call_start + UNREACHABLE_READ_WAIT_DURATION);
            let mut kept = lock(&self.shared.kept_entries);
            if !kept.can_apply(path, connection_generation, started) {
                continue;
            }
            match answer {
                Ok(answer) => {
                    let stored_path = stored_entry_path_names(path, &answer.entry_name);
                    koshi_ipc::file_service::validate_path_names(&stored_path, false)
                        .map_err(SessionFolderError::Refused)?;
                    let stored_name = stored_path.last().cloned().unwrap_or_default();
                    kept.store_entry_attributes(&stored_path, answer.attributes.clone());
                    return Ok((stored_name, answer.attributes));
                }
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    kept.remove_entry(path);
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    drop(kept);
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
                    change_watch_number: None,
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
        if let Some(edit) = self.describe_local_edits(path_names) {
            attributes.file_length_bytes = edit.logical_length_bytes;
        }
        if attributes.entry_kind == FileEntryKind::RegularFile {
            attributes.unix_mode &= !0o111;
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
    /// block read.
    fn read_file_range_at(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        byte_count: u64,
        output_bytes: &mut Vec<u8>,
        call_start: Instant,
    ) -> Result<(), SessionFolderError> {
        const MAX_BLOCKS_PER_FETCH: u64 = 16;
        let path_names = self.resolve_entry_path_names(entry_id)?;
        let original_length = output_bytes.len();
        if self.shared.local_store.lookup(&path_names).is_some() {
            self.shared
                .local_store
                .read(
                    &path_names,
                    start_offset_byte_count,
                    byte_count,
                    output_bytes,
                )
                .map_err(local_store_error_to_session)?;
            return Ok(());
        }
        'attempt: loop {
            output_bytes.truncate(original_length);
            if self.shared.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let mut covered_ranges: Vec<std::ops::Range<u64>> = Vec::new();
            let mut skipped_ranges: Vec<std::ops::Range<u64>> = Vec::new();
            let local_edits_from_guard = {
                let _path_guard = self.shared.spool.path_guard(&path_names);
                match self.describe_local_edits(&path_names) {
                    Some(edit) => {
                        let end_byte_count = start_offset_byte_count
                            .saturating_add(byte_count)
                            .min(edit.logical_length_bytes);
                        if start_offset_byte_count < end_byte_count {
                            self.shared.outbox.append_covered_ranges(
                                &path_names,
                                start_offset_byte_count,
                                end_byte_count,
                                &mut covered_ranges,
                            );
                            self.shared.spool.append_covered_ranges(
                                &path_names,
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
                None => {
                    let started = lock(&self.shared.kept_entries).read_stamp();
                    let (_, attributes) = self.read_path_attributes(&path_names, call_start)?;
                    if attributes.entry_kind != FileEntryKind::RegularFile {
                        return Err(SessionFolderError::Refused(
                            FileServiceRefusal::NotRegularFile,
                        ));
                    }
                    let edits_appeared = {
                        let _path_guard = self.shared.spool.path_guard(&path_names);
                        if !lock(&self.shared.kept_entries).is_path_unchanged(&path_names, started)
                        {
                            continue 'attempt;
                        }
                        self.describe_local_edits(&path_names).is_some()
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
            let block_size = RANGE_CACHE_BLOCK_BYTE_COUNT;
            let mut block_index = start_offset_byte_count / block_size;
            let base_last_block = if start_offset_byte_count < base_end_byte {
                Some((base_end_byte - 1) / block_size)
            } else {
                None
            };
            while base_last_block.is_some_and(|last_block| block_index <= last_block) {
                let last_block = base_last_block.unwrap_or(block_index);
                if self.shared.is_closed.load(Ordering::SeqCst)
                    || self.shared.is_past_deadline(call_start)
                {
                    return Err(SessionFolderError::Unreachable);
                }
                let block_start_offset_byte_count = block_index * block_size;
                let expected_bytes = block_size.min(base_length - block_start_offset_byte_count);
                let block_end_offset_byte_count =
                    block_start_offset_byte_count.saturating_add(expected_bytes);
                let needed_start_byte_count =
                    block_start_offset_byte_count.max(start_offset_byte_count);
                let needed_end_byte_count = block_end_offset_byte_count.min(base_end_byte);
                if is_byte_range_covered(
                    &merged_covered_ranges,
                    needed_start_byte_count,
                    needed_end_byte_count,
                ) {
                    skipped_ranges.push(needed_start_byte_count..needed_end_byte_count);
                    block_index += 1;
                    continue;
                }
                if let Some(bytes) = self.shared.range_cache.read_block(
                    &path_names,
                    version,
                    block_index,
                    expected_bytes,
                ) {
                    copy_block_intersection(
                        &mut output_bytes[original_length..],
                        start_offset_byte_count,
                        &bytes,
                        block_start_offset_byte_count,
                        start_offset_byte_count,
                        base_end_byte,
                    );
                    block_index += 1;
                    continue;
                }
                let mut claims = lock(&self.shared.in_flight_range_fetches);
                let mut keys = Vec::new();
                for fetch_block_index in
                    block_index..=last_block.min(block_index + MAX_BLOCKS_PER_FETCH - 1)
                {
                    let fetch_block_start_offset_byte_count = fetch_block_index * block_size;
                    let fetch_block_expected_byte_count =
                        block_size.min(base_length - fetch_block_start_offset_byte_count);
                    let fetch_block_end_offset_byte_count = fetch_block_start_offset_byte_count
                        .saturating_add(fetch_block_expected_byte_count);
                    let fetch_needed_start_byte_count =
                        fetch_block_start_offset_byte_count.max(start_offset_byte_count);
                    let fetch_needed_end_byte_count =
                        fetch_block_end_offset_byte_count.min(base_end_byte);
                    if is_byte_range_covered(
                        &merged_covered_ranges,
                        fetch_needed_start_byte_count,
                        fetch_needed_end_byte_count,
                    ) {
                        break;
                    }
                    let key = RangeFetchKey {
                        path_names: path_names.clone(),
                        file_version: version.to_string(),
                        block_index: fetch_block_index,
                    };
                    if claims.contains(&key)
                        || self.shared.range_cache.has_block(
                            &path_names,
                            version,
                            fetch_block_index,
                        )
                    {
                        break;
                    }
                    claims.insert(key.clone());
                    keys.push(key);
                }
                if keys.is_empty() {
                    let key = RangeFetchKey {
                        path_names: path_names.clone(),
                        file_version: version.to_string(),
                        block_index,
                    };
                    if claims.contains(&key) && !self.shared.is_closed.load(Ordering::SeqCst) {
                        drop(
                            self.shared
                                .in_flight_range_fetches_changed
                                .wait_timeout(claims, self.shared.remaining_wait(call_start))
                                .unwrap_or_else(|poison| poison.into_inner()),
                        );
                    }
                    continue;
                }
                drop(claims);
                let count = (keys.len() as u64 * block_size)
                    .min(base_length - block_start_offset_byte_count);
                let fetch_outcome = self.fetch_missing_run(&keys[0], count, call_start);
                self.finish_range_fetch_blocks(&keys);
                let bytes = match fetch_outcome? {
                    RangeFetchOutcome::Fetched(bytes) => bytes,
                    RangeFetchOutcome::LinkChanged => continue 'attempt,
                    RangeFetchOutcome::VersionChanged => match &edits {
                        None => continue 'attempt,
                        Some(expected_edits) => {
                            let _path_guard = self.shared.spool.path_guard(&path_names);
                            if self.describe_local_edits(&path_names).as_ref()
                                == Some(expected_edits)
                            {
                                return Err(SessionFolderError::Refused(
                                    FileServiceRefusal::Changed,
                                ));
                            }
                            continue 'attempt;
                        }
                    },
                };
                copy_block_intersection(
                    &mut output_bytes[original_length..],
                    start_offset_byte_count,
                    &bytes,
                    block_start_offset_byte_count,
                    start_offset_byte_count,
                    base_end_byte,
                );
                block_index += keys.len() as u64;
            }
            let skipped_ranges = merge_covered_ranges(skipped_ranges);
            let output_slice =
                &mut output_bytes[original_length..original_length + desired_byte_count];
            if let Some(expected_edits) = edits {
                if !self.overlay_local_edits(
                    &path_names,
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

    /// Overlay the outbox and spool bytes onto `output_slice`, whose first
    /// byte stands at `start_offset_byte_count`. `skipped_ranges` holds the
    /// byte ranges that `read_file_range_at` did not fetch because local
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
        if self.describe_local_edits(path_names).as_ref() != Some(expected_edits) {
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

    /// Fetch `count` bytes at the first key's block. A lost link
    /// generation or a changed path stamp returns `LinkChanged`. A
    /// different file version or an incomplete range returns
    /// `VersionChanged`.
    fn fetch_missing_run(
        &self,
        first: &RangeFetchKey,
        count: u64,
        call_start: Instant,
    ) -> Result<RangeFetchOutcome, SessionFolderError> {
        let LiveConnection {
            connection,
            connection_generation,
        } = self.shared.ensure_live_connection(call_start)?;
        let mut bytes = Vec::with_capacity(count as usize);
        let start_stamp = lock(&self.shared.kept_entries).read_stamp();
        let answer = connection.read_byte_range_until(
            &first.path_names,
            first.block_index * RANGE_CACHE_BLOCK_BYTE_COUNT,
            count,
            &mut bytes,
            Some(call_start + UNREACHABLE_READ_WAIT_DURATION),
        );
        if !lock(&self.shared.kept_entries).can_apply(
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
                match self
                    .shared
                    .handle_call_error(call_error, connection_generation, &connection)
                {
                    Some(session_error) => Err(session_error),
                    None => Ok(RangeFetchOutcome::LinkChanged),
                }
            }
        }
    }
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

fn outbox_error_to_session(error: OutboxError) -> SessionFolderError {
    match error {
        OutboxError::NotFound => SessionFolderError::OutboxEntryNotFound,
        OutboxError::WrongState { current_state } => {
            SessionFolderError::StateFolder(io::Error::other(format!(
                "the outbox answer does not apply to {current_state:?}"
            )))
        }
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

fn save_refusal_reason(refusal: FileServiceRefusal) -> SaveRefusalReason {
    match refusal {
        FileServiceRefusal::NotWritable { reason } => match reason {
            koshi_ipc::file_service::NotWritableReason::NoWriteAccess => {
                SaveRefusalReason::NoWriteAccess
            }
            koshi_ipc::file_service::NotWritableReason::ReadOnlyFileSystem => {
                SaveRefusalReason::ReadOnlyFileSystem
            }
            koshi_ipc::file_service::NotWritableReason::NoSpace => SaveRefusalReason::NoSpace,
            koshi_ipc::file_service::NotWritableReason::HeldOpenByAnotherProgram => {
                SaveRefusalReason::HeldOpenByAnotherProgram
            }
            koshi_ipc::file_service::NotWritableReason::RestorePending => {
                SaveRefusalReason::RestorePending
            }
        },
        FileServiceRefusal::PermissionDenied => SaveRefusalReason::PermissionDenied,
        FileServiceRefusal::InvalidWrittenRanges => SaveRefusalReason::TooLargeForOneRequest,
        _ => SaveRefusalReason::OtherRefusal,
    }
}

fn run_outbox_sender(shared: Arc<SharedSessionFolder>) {
    let mut watched_generation = *lock(&shared.sender_wake);
    loop {
        if shared.is_closed.load(Ordering::SeqCst) || shared.is_sender_closed.load(Ordering::SeqCst)
        {
            break;
        }
        let mut has_waiting_entry = false;
        if lock(&shared.pending_rename).is_none() {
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
                }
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

fn set_outbox_entry_state_if_revision(
    shared: &Arc<SharedSessionFolder>,
    entry_number: u64,
    revision: u64,
    outbox_state: OutboxEntryState,
) -> Result<(), SessionFolderError> {
    shared
        .outbox
        .set_entry_state_if_revision(entry_number, revision, outbox_state)
        .map_err(outbox_error_to_session)?;
    Ok(())
}

fn finish_outbox_save(
    shared: &SharedSessionFolder,
    entry_number: u64,
    snapshot: &outbox::OutboxSnapshot,
    new_version: &str,
) -> Result<(), SessionFolderError> {
    let path = &snapshot.meta.path_names;
    let _path_guard = shared.spool.path_guard(path);
    lock(&shared.kept_entries).mark_attributes_unknown(path);
    if shared.outbox.entry_path(entry_number).is_none() {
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
    if !is_done {
        shared.wake_outbox_sender();
    }
    Ok(())
}

fn send_one_outbox_entry(
    shared: &Arc<SharedSessionFolder>,
    entry_number: u64,
) -> Result<(), SessionFolderError> {
    let rename_operation_guard = lock(&shared.rename_operation_lock);
    if lock(&shared.pending_rename).is_some() {
        return Ok(());
    }
    let _send_claim = match shared.outbox.claim_send(entry_number) {
        Ok(claim) => claim,
        Err(OutboxError::NotFound)
        | Err(OutboxError::WrongState { .. })
        | Err(OutboxError::Sending) => return Ok(()),
        Err(other) => return Err(outbox_error_to_session(other)),
    };
    drop(rename_operation_guard);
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
            entry_number,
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
                entry_number,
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
                    entry_number,
                    snapshot.revision,
                    OutboxEntryState::ChangedOnDesk,
                )?;
                return Ok(());
            }
            ContentCompareOutcome::GoneFromDesk => {
                set_outbox_entry_state_if_revision(
                    shared,
                    entry_number,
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
        Ok(new_version) => finish_outbox_save(shared, entry_number, &snapshot, &new_version),
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(
            FileServiceRefusal::Changed,
        ))) => {
            set_outbox_entry_state_if_revision(
                shared,
                entry_number,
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
                entry_number,
                snapshot.revision,
                OutboxEntryState::GoneFromDesk,
            )?;
            Ok(())
        }
        Err(FileServiceStreamWriteError::Call(FileServiceCallError::Refused(
            file_service_refusal,
        ))) => {
            let refusal_reason = save_refusal_reason(file_service_refusal);
            set_outbox_entry_state_if_revision(
                shared,
                entry_number,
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
