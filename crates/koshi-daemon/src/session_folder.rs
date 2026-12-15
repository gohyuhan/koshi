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
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes, FileServiceRefusal};
use koshi_ipc::forward_stream::StreamSocket;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_link::file_service_client::{
    dial_file_service_connection_until, FileRangeAnswer, FileServiceCallError,
    FileServiceConnection, FileServiceDialError, ListedFolder,
};

use crate::file_service::write_journal::compute_fnv1a_64_hex;

pub(crate) mod id_table;
pub(crate) mod kept_entries;
pub(crate) mod range_cache;

#[cfg(test)]
mod tests;

use id_table::IdTable;
use kept_entries::{KeptEntries, KeptEntryPlan, KeptListPlan};
use range_cache::{RangeCache, MAX_RANGE_CACHE_BYTE_COUNT, RANGE_CACHE_BLOCK_BYTE_COUNT};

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
    /// Desk did not answer inside the wait window, or the folder
    /// is closed.
    Unreachable,
    /// The server refused the dial itself. Every call after the refusal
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
    /// The server refused the dial. Latched for this folder.
    GrantRefused { message: String },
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
    server_address: String,
    expected_certificate_fingerprint: String,
    connection_token: ConnectionToken,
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
}

/// Lock a mutex, recovering the value from a poisoned lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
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
        Ok(SessionFolder {
            state_lease: std::sync::RwLock::new(Some(lease)),
            shared: Arc::new(SharedSessionFolder {
                server_address: saved_server.server_address.clone(),
                expected_certificate_fingerprint: certificate_fingerprint.to_string(),
                connection_token: saved_server.connection_token.clone(),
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
            }),
        })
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
        Ok(FoundEntry {
            entry_id,
            attributes,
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
        self.read_entry_attributes_at(entry_id, Instant::now())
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
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let call_start = Instant::now();
        let folder_path_names = self.resolve_entry_path_names(folder_entry_id)?;
        loop {
            if self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            if folder_entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
                return self.drive_root_listing(call_start);
            }
            let plan = lock(&self.shared.kept_entries).plan_list_folder(&folder_path_names);
            if let KeptListPlan::Answered(known_listing) = plan {
                return Ok(FolderListing {
                    entries: known_listing.entries,
                    unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                });
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.ensure_live_connection(call_start)?;
            if folder_entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
                return self.drive_root_listing(call_start);
            }
            let started = lock(&self.shared.kept_entries).read_stamp();
            let answer = connection.list_folder_until(
                &folder_path_names,
                self.is_drive_root_kind(),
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
                    let requested_folder = listed_folders.remove(0);
                    return Ok(FolderListing {
                        entries: requested_folder.entries,
                        unrepresentable_entry_names: requested_folder.unrepresentable_entry_names,
                    });
                }
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    kept.remove_entry(&folder_path_names);
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    drop(kept);
                    if let Some(session_error) =
                        self.handle_call_error(call_error, connection_generation, &connection)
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
    /// non-file entry, and the refused and connection errors of
    /// the module rules.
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
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let call_start = Instant::now();
        let path_names = self.resolve_entry_path_names(entry_id)?;
        if entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
            return Err(SessionFolderError::Refused(FileServiceRefusal::NotLink));
        }
        loop {
            if self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let LiveConnection {
                connection,
                connection_generation,
            } = self.ensure_live_connection(call_start)?;
            match connection.read_link_target_names_until(
                &path_names,
                call_start + UNREACHABLE_READ_WAIT_DURATION,
            ) {
                Ok(link_target_names) => return Ok(link_target_names),
                Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                Err(call_error) => {
                    if let Some(session_error) =
                        self.handle_call_error(call_error, connection_generation, &connection)
                    {
                        return Err(session_error);
                    }
                }
            }
        }
    }

    /// Stop admission, interrupt calls, and drain readers before releasing the state folder.
    pub fn close(&self) {
        let mut slot = lock(&self.shared.connection_slot);
        if self.shared.is_closed.swap(true, Ordering::SeqCst) {
            return;
        }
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
        let mut lease = self
            .state_lease
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        self.shared.join_watch_reader();
        lock(&self.shared.id_append_lock).take();
        if lock(&self.shared.id_state_error).is_some() {
            tracing::warn!("the session folder ids remain untouched after a failed restore");
            lease.take();
            return;
        }
        let (snapshot, _) = lock(&self.shared.id_table).render_rewrite_text();
        if let Err(write_error) =
            id_table::write_rewritten_ids_file(&self.shared.ids_file_path, &snapshot)
        {
            tracing::warn!("the session folder ids did not compact: {write_error}");
        }
        lease.take();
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

    /// The latched grant refusal, when the slot holds one. A
    /// latched refusal answers every call at once and serves no
    /// kept state.
    fn grant_refusal_error(&self) -> Option<SessionFolderError> {
        let connection_slot = lock(&self.shared.connection_slot);
        match &*connection_slot {
            ConnectionSlot::GrantRefused { message } => Some(SessionFolderError::GrantRefused {
                message: message.clone(),
            }),
            _ => None,
        }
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
                self.shared
                    .mark_connection_ended(connection_generation, "call ended");
                None
            }
        }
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
        self.check_id_state()?;
        let mut writer = lock(&self.shared.id_append_lock);
        {
            let mut table = lock(&self.shared.id_table);
            if let Some(entry_id) = table.find_entry_id(parent_entry_id, entry_name) {
                table.touch_entry(entry_id);
                return Ok(entry_id);
            }
            if !table.can_assign(parent_entry_id) {
                return Err(SessionFolderError::StaleEntryId);
            }
        }
        if writer.is_none() {
            *writer = Some(
                id_table::open_append_file(&self.shared.ids_file_path)
                    .map_err(SessionFolderError::StateFolder)?,
            );
        }
        let mut table = lock(&self.shared.id_table);
        if let Some(entry_id) = table.find_entry_id(parent_entry_id, entry_name) {
            table.touch_entry(entry_id);
            return Ok(entry_id);
        }
        if !table.can_assign(parent_entry_id) {
            return Err(SessionFolderError::StaleEntryId);
        }
        let entry_id = table.assign_entry_id(parent_entry_id, entry_name);
        let lines = table.take_pending_append_lines();
        drop(table);
        let append_file = writer.as_mut().expect("the id append file is open");
        let append_result = append_file
            .write_all(lines.concat().as_bytes())
            .and_then(|()| append_file.sync_data());
        let mut table = lock(&self.shared.id_table);
        let needs_rewrite = append_result.is_ok() && table.note_lines_appended(lines.len());
        if append_result.is_err() || needs_rewrite {
            let (snapshot, line_count) = table.render_rewrite_text();
            drop(table);
            let previous_writer = writer.take();
            let rewrite_result =
                id_table::write_rewritten_ids_file(&self.shared.ids_file_path, &snapshot);
            if rewrite_result.is_ok() {
                lock(&self.shared.id_table).note_rewritten(line_count);
            } else if append_result.is_err() {
                match IdTable::open(&self.shared.ids_file_path) {
                    Ok(durable_table) => *lock(&self.shared.id_table) = durable_table,
                    Err(restore_error) => {
                        let detail = format!(
                            "the id table could not be restored after append and rewrite failures: {restore_error}"
                        );
                        tracing::error!("{detail}");
                        *lock(&self.shared.id_state_error) = Some(detail.clone());
                        return Err(SessionFolderError::StateFolder(io::Error::other(detail)));
                    }
                }
            }
            if append_result.is_ok() || rewrite_result.is_ok() {
                if let Ok(append_file) = id_table::open_append_file(&self.shared.ids_file_path) {
                    *writer = Some(append_file);
                }
            }
            if let Err(append_error) = append_result {
                if rewrite_result.is_err() {
                    *writer = previous_writer;
                    return Err(SessionFolderError::StateFolder(append_error));
                }
            }
        }
        Ok(entry_id)
    }

    /// The root kind learned on the first dial, when learned.
    fn root_kind_snapshot(&self) -> Option<RootKind> {
        lock(&self.shared.root_kind).clone()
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
        *lock(&self.shared.root_kind) = Some(kind);
        Ok(())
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

    /// Ensure one live connection for a call that started at
    /// `call_start`.
    fn ensure_live_connection(
        &self,
        call_start: Instant,
    ) -> Result<LiveConnection, SessionFolderError> {
        let deadline = call_start + UNREACHABLE_READ_WAIT_DURATION;
        let mut slot = lock(&self.shared.connection_slot);
        loop {
            if self.shared.is_closed.load(Ordering::SeqCst) {
                return Err(SessionFolderError::Unreachable);
            }
            if let ConnectionSlot::GrantRefused { message } = &*slot {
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
                        .shared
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
        *lock(&self.shared.connection_slot) = ConnectionSlot::Idle;
        self.shared.connection_slot_changed.notify_all();
    }

    /// Dial one connection for the caller that holds `Dialing`:
    /// dial, learn roots, open the watch, publish `Live`, with
    /// backoff inside the call's wait window.
    fn dial_as_dialer(
        &self,
        call_start: Instant,
        deadline: Instant,
    ) -> Result<LiveConnection, SessionFolderError> {
        let mut backoff_seconds: u64 = 1;
        loop {
            let dial_outcome = dial_file_service_connection_until(
                &self.shared.server_address,
                &self.shared.expected_certificate_fingerprint,
                &self.shared.connection_token,
                deadline,
            );
            let admitted_connection = match dial_outcome {
                Ok(connection) => {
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
                Err(FileServiceDialError::Refused { message }) => {
                    *lock(&self.shared.connection_slot) = ConnectionSlot::GrantRefused {
                        message: message.clone(),
                    };
                    self.shared.connection_slot_changed.notify_all();
                    tracing::info!("the file service dial was refused");
                    return Err(SessionFolderError::GrantRefused { message });
                }
                Err(_) => None,
            };
            let Some(admitted_connection) = admitted_connection else {
                if self.shared.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start)
                {
                    self.set_slot_idle();
                    return Err(SessionFolderError::Unreachable);
                }
                let sleep_duration =
                    Duration::from_secs(backoff_seconds).min(self.remaining_wait(call_start));
                drop(
                    self.shared
                        .connection_slot_changed
                        .wait_timeout_while(
                            lock(&self.shared.connection_slot),
                            sleep_duration,
                            |_| !self.shared.is_closed.load(Ordering::SeqCst),
                        )
                        .unwrap_or_else(|poison| poison.into_inner()),
                );
                backoff_seconds = (backoff_seconds * 2).min(8);
                if self.shared.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start)
                {
                    self.set_slot_idle();
                    return Err(SessionFolderError::Unreachable);
                }
                continue;
            };
            // The reader and the published connection share one generation.
            let connection_generation = {
                let mut generation_counter = lock(&self.shared.connection_generation_counter);
                *generation_counter += 1;
                *generation_counter
            };
            self.shared.join_watch_reader();
            let watch = admitted_connection.open_watch_stream();
            let mut connection_slot = lock(&self.shared.connection_slot);
            if self.shared.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start) {
                *connection_slot = ConnectionSlot::Idle;
                drop(connection_slot);
                self.shared.connection_slot_changed.notify_all();
                admitted_connection.close();
                return Err(SessionFolderError::Unreachable);
            }
            lock(&self.shared.kept_entries)
                .set_current_connection_generation(connection_generation);
            match watch {
                Ok(watch_socket) => {
                    let reader_shared = Arc::clone(&self.shared);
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
                            *lock(&self.shared.watch_reader_handle) = Some(reader_handle);
                        }
                        Err(spawn_error) => {
                            lock(&self.shared.kept_entries).end_watch_stream();
                            tracing::warn!("the watch reader thread did not start: {spawn_error}");
                        }
                    }
                }
                Err(_) => {
                    lock(&self.shared.kept_entries).end_watch_stream();
                }
            }
            *connection_slot = ConnectionSlot::Live {
                connection: Arc::clone(&admitted_connection),
                connection_generation,
            };
            drop(connection_slot);
            self.shared.connection_slot_changed.notify_all();
            tracing::info!("the file service connection dialed");
            return Ok(LiveConnection {
                connection: admitted_connection,
                connection_generation,
            });
        }
    }

    /// Read attributes with a shared call start, for
    /// `read_file_range`'s deadline.
    fn read_entry_attributes_at(
        &self,
        entry_id: u64,
        call_start: Instant,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        let path = self.resolve_entry_path_names(entry_id)?;
        self.read_path_attributes(&path, call_start)
            .map(|(_, attributes)| attributes)
    }

    fn read_path_attributes(
        &self,
        path: &[String],
        call_start: Instant,
    ) -> Result<(String, FileServiceAttributes), SessionFolderError> {
        let name = path.last().cloned().unwrap_or_default();
        loop {
            if let Some(refusal) = self.grant_refusal_error() {
                return Err(refusal);
            }
            if path.is_empty() && self.is_drive_root_kind() {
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
            } = self.ensure_live_connection(call_start)?;
            if path.is_empty() && self.is_drive_root_kind() {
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
                    if let Some(session_error) =
                        self.handle_call_error(call_error, connection_generation, &connection)
                    {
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
            } = self.ensure_live_connection(call_start)?;
            let started = lock(&self.shared.kept_entries).read_stamp();
            let deadline = call_start + UNREACHABLE_READ_WAIT_DURATION;
            let drive_path_name_lists = match connection.list_root_path_name_lists_until(deadline) {
                Ok(roots) => roots,
                Err(call_error) => {
                    if let Some(session_error) =
                        self.handle_call_error(call_error, connection_generation, &connection)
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
                        if let Some(session_error) =
                            self.handle_call_error(call_error, connection_generation, &connection)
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
                    change_watch_number: None,
                }],
                connection_generation,
                started,
            );
            return Ok(folder_listing);
        }
    }

    /// Each attempt appends blocks from exactly one file version.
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
        'attempt: loop {
            output_bytes.truncate(original_length);
            if self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            let attributes = self.read_entry_attributes_at(entry_id, call_start)?;
            if attributes.entry_kind != FileEntryKind::RegularFile {
                return Err(SessionFolderError::Refused(
                    FileServiceRefusal::NotRegularFile,
                ));
            }
            let file_length = attributes.file_length_bytes;
            let end_byte = start_offset_byte_count
                .saturating_add(byte_count)
                .min(file_length);
            if start_offset_byte_count >= end_byte {
                return Ok(());
            }
            let version = &attributes.file_version;
            let block_size = RANGE_CACHE_BLOCK_BYTE_COUNT;
            let mut block_index = start_offset_byte_count / block_size;
            let last_block = (end_byte - 1) / block_size;
            while block_index <= last_block {
                if self.shared.is_closed.load(Ordering::SeqCst) || self.is_past_deadline(call_start)
                {
                    return Err(SessionFolderError::Unreachable);
                }
                let offset = block_index * block_size;
                let expected_bytes = block_size.min(file_length - offset);
                if let Some(bytes) = self.shared.range_cache.read_block(
                    &path_names,
                    version,
                    block_index,
                    expected_bytes,
                ) {
                    append_intersection(
                        output_bytes,
                        &bytes,
                        offset,
                        start_offset_byte_count,
                        end_byte,
                    );
                    block_index += 1;
                    continue;
                }
                let mut claims = lock(&self.shared.in_flight_range_fetches);
                let mut keys = Vec::new();
                for fetch_block_index in
                    block_index..=last_block.min(block_index + MAX_BLOCKS_PER_FETCH - 1)
                {
                    let key = RangeFetchKey {
                        path_names: path_names.clone(),
                        file_version: version.clone(),
                        block_index: fetch_block_index,
                    };
                    if claims.contains(&key)
                        || self.shared.range_cache.contains_block(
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
                        file_version: version.clone(),
                        block_index,
                    };
                    if claims.contains(&key) && !self.shared.is_closed.load(Ordering::SeqCst) {
                        drop(
                            self.shared
                                .in_flight_range_fetches_changed
                                .wait_timeout(claims, self.remaining_wait(call_start))
                                .unwrap_or_else(|poison| poison.into_inner()),
                        );
                    }
                    continue;
                }
                drop(claims);
                let count = (keys.len() as u64 * block_size).min(file_length - offset);
                let fetch = self.fetch_missing_run(&keys[0], count, call_start);
                self.finish_range_fetch_blocks(&keys);
                let Some(bytes) = fetch? else {
                    continue 'attempt;
                };
                append_intersection(
                    output_bytes,
                    &bytes,
                    offset,
                    start_offset_byte_count,
                    end_byte,
                );
                block_index += keys.len() as u64;
            }
            return Ok(());
        }
    }

    /// A link loss or a changed version restarts the entire range.
    fn fetch_missing_run(
        &self,
        first: &RangeFetchKey,
        count: u64,
        call_start: Instant,
    ) -> Result<Option<Vec<u8>>, SessionFolderError> {
        let LiveConnection {
            connection,
            connection_generation,
        } = self.ensure_live_connection(call_start)?;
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
            return Ok(None);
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
                    Ok(Some(bytes))
                } else {
                    Ok(None)
                }
            }
            Err(call_error) => {
                match self.handle_call_error(call_error, connection_generation, &connection) {
                    Some(session_error) => Err(session_error),
                    None => Ok(None),
                }
            }
        }
    }
}

/// Append the intersection of one block-aligned byte slice with
/// the wanted interval.
fn append_intersection(
    output_bytes: &mut Vec<u8>,
    aligned_bytes: &[u8],
    aligned_start_byte_count: u64,
    interval_start_byte_count: u64,
    interval_end_byte_count: u64,
) {
    let overlap_start_byte_count = aligned_start_byte_count.max(interval_start_byte_count);
    let overlap_end_byte_count = aligned_start_byte_count
        .saturating_add(aligned_bytes.len() as u64)
        .min(interval_end_byte_count);
    if overlap_start_byte_count >= overlap_end_byte_count {
        return;
    }
    let slice_start = (overlap_start_byte_count - aligned_start_byte_count) as usize;
    let slice_end = (overlap_end_byte_count - aligned_start_byte_count) as usize;
    output_bytes.extend_from_slice(&aligned_bytes[slice_start..slice_end]);
}
