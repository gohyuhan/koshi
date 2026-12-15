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
//! Calls run in parallel up to the connection's running-call gate.
//! No lock stands across a network call or a range cache disk
//! operation.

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
    dial_file_service_connection, FileRangeAnswer, FileServiceCallError, FileServiceConnection,
    FileServiceDialError, ListedFolder,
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
    /// One root per drive: each listed name list is one drive path,
    /// and the session folder root is a viewer-made folder holding
    /// the drive names.
    DriveRoots {
        /// One single-name list per drive, as desk answered them.
        drive_path_name_lists: Vec<Vec<String>>,
    },
}

/// Whether a call's answer stands unheld, or the call only checks
/// what the viewer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeskNeedClass {
    /// The answer is not held. The call keeps dialing inside its
    /// wait window, then answers `Unreachable`.
    AnswerNotHeld,
    /// The call checks held state. One dial attempt when idle;
    /// a failed attempt answers from what is held.
    CheckHeldOnly,
}

/// The outcome of ensuring a live connection.
enum EnsureOutcome {
    /// A live connection stands, with its generation.
    Live {
        connection: Arc<FileServiceConnection>,
        connection_generation: u64,
    },
    /// The one dial attempt is spent. The caller answers from
    /// kept state.
    FallbackToHeld,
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

/// One range fetch in flight, by path, version and first block.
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
    /// The append handle of the `ids` file. Lines flush and
    /// rewrites write under this lock alone (I2).
    id_append_lock: Mutex<std::fs::File>,
    /// The path of the `ids` file.
    ids_file_path: PathBuf,
    range_cache: RangeCache,
    in_flight_range_fetches: Mutex<HashSet<RangeFetchKey>>,
    in_flight_range_fetches_changed: Condvar,
    root_kind: Mutex<Option<RootKind>>,
    watch_reader_handle: Mutex<Option<(u64, JoinHandle<()>)>>,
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
            let stands_live = matches!(
                &*connection_slot,
                ConnectionSlot::Live {
                    connection_generation: standing_generation,
                    ..
                } if *standing_generation == connection_generation
            );
            if !stands_live {
                return;
            }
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
        lock(&self.kept_entries).invalidate_all_folders();
        taken_connection.close();
        tracing::info!("the file service connection ended: {end_reason}");
    }

    /// Join the watch reader of `connection_generation` (`None`:
    /// whichever reader stands). Called outside the watch reader
    /// thread itself.
    fn join_watch_reader(&self, connection_generation: Option<u64>) {
        let taken_handle = {
            let mut watch_reader_handle = lock(&self.watch_reader_handle);
            let should_take = match (&*watch_reader_handle, connection_generation) {
                (Some((standing_generation, _)), Some(wanted_generation)) => {
                    *standing_generation == wanted_generation
                }
                (Some(_), None) => true,
                _ => false,
            };
            if should_take {
                watch_reader_handle.take()
            } else {
                None
            }
        };
        if let Some((_, reader_handle)) = taken_handle {
            let _ = reader_handle.join();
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
            let mut kept_entries = lock(&shared.kept_entries);
            kept_entries.apply_watch_record(&watch_record)
        };
        for block_drop_path in block_drop_paths {
            shared.range_cache.delete_path_blocks(&block_drop_path);
        }
    }
    let slot_is_live_generation = matches!(
        &*lock(&shared.connection_slot),
        ConnectionSlot::Live {
            connection_generation: standing_generation,
            ..
        } if *standing_generation == connection_generation
    );
    if !slot_is_live_generation {
        return;
    }
    if connection.get_engine().is_link_live() {
        // The watch stream ended while its link stands: every
        // folder is checked at next use, and the connection stays.
        lock(&shared.kept_entries).invalidate_all_folders();
        tracing::debug!("the watch stream ended while the file service link stands");
    } else {
        shared.mark_connection_ended(connection_generation, "link dropped");
    }
}

/// One session folder: the viewer-side state of one saved server.
pub struct SessionFolder {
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
        koshi_paths::ensure_private_directory(&state_folder_path)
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
                write_private_file(&format_file_path, STATE_FOLDER_FORMAT_TEXT.as_bytes())
                    .map_err(SessionFolderError::StateFolder)?;
            }
            Err(read_error) => return Err(SessionFolderError::StateFolder(read_error)),
        }
        let ids_file_path = state_folder_path.join("ids");
        let id_table = IdTable::open(&ids_file_path).map_err(SessionFolderError::StateFolder)?;
        let ids_append_file =
            id_table::open_append_file(&ids_file_path).map_err(SessionFolderError::StateFolder)?;
        let range_cache =
            RangeCache::open(&state_folder_path.join("cache"), MAX_RANGE_CACHE_BYTE_COUNT)
                .map_err(SessionFolderError::StateFolder)?;
        Ok(SessionFolder {
            shared: Arc::new(SharedSessionFolder {
                server_address: saved_server.server_address.clone(),
                expected_certificate_fingerprint: certificate_fingerprint.to_string(),
                connection_token: saved_server.connection_token.clone(),
                connection_slot: Mutex::new(ConnectionSlot::Idle),
                connection_slot_changed: Condvar::new(),
                connection_generation_counter: Mutex::new(0),
                kept_entries: Mutex::new(KeptEntries::new()),
                id_table: Mutex::new(id_table),
                id_append_lock: Mutex::new(ids_append_file),
                ids_file_path,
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
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let call_start = Instant::now();
        let parent_path_names = self.resolve_entry_path_names(parent_entry_id)?;
        let mut requested_child_path_names = parent_path_names.clone();
        requested_child_path_names.push(entry_name.to_string());
        loop {
            let plan = {
                lock(&self.shared.kept_entries).plan_lookup_entry(&parent_path_names, entry_name)
            };
            match plan {
                KeptEntryPlan::Answered(attributes) => {
                    let entry_id = self.assign_entry_id(parent_entry_id, entry_name);
                    return Ok(FoundEntry {
                        entry_id,
                        attributes,
                    });
                }
                KeptEntryPlan::NotFound => {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                KeptEntryPlan::AskDesk => {}
            }
            let need_class = if lock(&self.shared.kept_entries)
                .has_kept_attributes(&requested_child_path_names)
            {
                DeskNeedClass::CheckHeldOnly
            } else {
                DeskNeedClass::AnswerNotHeld
            };
            if need_class == DeskNeedClass::AnswerNotHeld && self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            match self.ensure_live_connection(need_class, call_start)? {
                EnsureOutcome::FallbackToHeld => {
                    return match lock(&self.shared.kept_entries)
                        .get_kept_attributes(&requested_child_path_names)
                    {
                        Some(attributes) => Ok(FoundEntry {
                            entry_id: self.assign_entry_id(parent_entry_id, entry_name),
                            attributes,
                        }),
                        None => Err(SessionFolderError::Unreachable),
                    };
                }
                EnsureOutcome::Live {
                    connection,
                    connection_generation,
                } => match connection.read_entry_attributes(&requested_child_path_names) {
                    Ok(attributes_answer) => {
                        let stored_path_names = stored_entry_path_names(
                            &requested_child_path_names,
                            &attributes_answer.entry_name,
                        );
                        lock(&self.shared.kept_entries).store_entry_attributes(
                            &stored_path_names,
                            attributes_answer.attributes.clone(),
                        );
                        let entry_id =
                            self.assign_entry_id(parent_entry_id, &attributes_answer.entry_name);
                        return Ok(FoundEntry {
                            entry_id,
                            attributes: attributes_answer.attributes,
                        });
                    }
                    Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                        lock(&self.shared.kept_entries).remove_entry(&requested_child_path_names);
                        return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                    }
                    Err(call_error) => {
                        if let Some(session_error) =
                            self.handle_call_error(call_error, connection_generation, &connection)
                        {
                            return Err(session_error);
                        }
                    }
                },
            }
        }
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
        self.read_entry_attributes_at(entry_id, Instant::now())
    }

    /// List the folder `folder_entry_id` names.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn list_folder(&self, folder_entry_id: u64) -> Result<FolderListing, SessionFolderError> {
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let call_start = Instant::now();
        let folder_path_names = self.resolve_entry_path_names(folder_entry_id)?;
        loop {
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
            let need_class = if lock(&self.shared.kept_entries).has_listing(&folder_path_names) {
                DeskNeedClass::CheckHeldOnly
            } else {
                DeskNeedClass::AnswerNotHeld
            };
            if need_class == DeskNeedClass::AnswerNotHeld && self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            match self.ensure_live_connection(need_class, call_start)? {
                EnsureOutcome::FallbackToHeld => {
                    return match lock(&self.shared.kept_entries)
                        .get_listing_all_attributes_present(&folder_path_names)
                    {
                        Some(known_listing) => Ok(FolderListing {
                            entries: known_listing.entries,
                            unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                        }),
                        None => Err(SessionFolderError::Unreachable),
                    };
                }
                EnsureOutcome::Live {
                    connection,
                    connection_generation,
                } => {
                    if folder_entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
                        return self.drive_root_listing(call_start);
                    }
                    match connection.list_folder(&folder_path_names) {
                        Ok(listed_folders) => {
                            let Some(requested_folder) = listed_folders.first() else {
                                return Err(SessionFolderError::MalformedAnswer {
                                    error_detail: "the listing answer holds no folder".to_string(),
                                });
                            };
                            let folder_listing = FolderListing {
                                entries: requested_folder.entries.clone(),
                                unrepresentable_entry_names: requested_folder
                                    .unrepresentable_entry_names
                                    .clone(),
                            };
                            lock(&self.shared.kept_entries)
                                .store_listing_answer(&listed_folders, connection_generation);
                            return Ok(folder_listing);
                        }
                        Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                            lock(&self.shared.kept_entries).remove_entry(&folder_path_names);
                            return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                        }
                        Err(call_error) => {
                            if let Some(session_error) = self.handle_call_error(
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
        }
    }

    /// Append the wanted bytes of the file `entry_id` names to
    /// `output_bytes`, starting at `start_offset_byte_count`.
    /// Bytes past the file length are not returned. On `Err` the
    /// vec holds the bytes appended before the error, and the
    /// caller discards them.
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
        self.read_file_range_at(
            entry_id,
            start_offset_byte_count,
            byte_count,
            output_bytes,
            Instant::now(),
        )
    }

    /// Read the contained target names of the link `entry_id`
    /// names. `None` names no place inside the session folder
    /// space.
    ///
    /// # Errors
    /// [`SessionFolderError::StaleEntryId`] for an unknown id, and
    /// the refused and connection errors of the module rules.
    pub fn read_link(&self, entry_id: u64) -> Result<Option<Vec<String>>, SessionFolderError> {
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
            match self.ensure_live_connection(DeskNeedClass::AnswerNotHeld, call_start)? {
                EnsureOutcome::Live {
                    connection,
                    connection_generation,
                } => match connection.read_link_target_names(&path_names) {
                    Ok(link_target_names) => return Ok(link_target_names),
                    Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                        lock(&self.shared.kept_entries).remove_entry(&path_names);
                        return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                    }
                    Err(call_error) => {
                        if let Some(session_error) =
                            self.handle_call_error(call_error, connection_generation, &connection)
                        {
                            return Err(session_error);
                        }
                        continue;
                    }
                },
                EnsureOutcome::FallbackToHeld => return Err(SessionFolderError::Unreachable),
            }
        }
    }

    /// Close the folder: send the goodbye, close the connection,
    /// join the watch reader, and rewrite the id table file whole
    /// in use order. A second close changes nothing.
    pub fn close(&self) {
        if self.shared.is_closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shared.connection_slot_changed.notify_all();
        let taken_connection = {
            let mut connection_slot = lock(&self.shared.connection_slot);
            match std::mem::replace(&mut *connection_slot, ConnectionSlot::Idle) {
                ConnectionSlot::Live { connection, .. } => Some(connection),
                other_slot => {
                    *connection_slot = other_slot;
                    None
                }
            }
        };
        if let Some(taken_connection) = taken_connection {
            taken_connection.close();
        }
        self.shared.join_watch_reader(None);
        let mut append_file = lock(&self.shared.id_append_lock);
        let (pending_lines, rewrite_snapshot) = {
            let mut id_table = lock(&self.shared.id_table);
            let taken_lines = id_table.take_pending_append_lines();
            let snapshot = id_table.render_rewrite_text();
            (taken_lines, snapshot)
        };
        for pending_line in &pending_lines {
            if let Err(write_error) = append_file.write_all(pending_line.as_bytes()) {
                tracing::warn!("the session folder id lines did not write: {write_error}");
                break;
            }
        }
        if self.write_ids_rewrite(&mut append_file, &rewrite_snapshot.0) {
            lock(&self.shared.id_table).note_rewritten(rewrite_snapshot.1);
        }
    }
}

impl SessionFolder {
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
    fn resolve_entry_path_names(&self, entry_id: u64) -> Result<Vec<String>, SessionFolderError> {
        let mut id_table = lock(&self.shared.id_table);
        let path_names = id_table.get_path_names(entry_id);
        if path_names.is_some() {
            id_table.touch_entry(entry_id);
        }
        path_names.ok_or(SessionFolderError::StaleEntryId)
    }

    /// Assign (or re-find) the id of one pair. A pair that holds an
    /// id answers under the id lock alone and takes no append lock.
    /// A new id flushes the queued `ids` lines under the append lock
    /// alone, outside the id lock. A rewrite snapshot is taken under
    /// the id lock and written and renamed under the append lock;
    /// new ids queue behind the append lock, so no line can land
    /// between the snapshot and the rename.
    fn assign_entry_id(&self, parent_entry_id: u64, entry_name: &str) -> u64 {
        {
            let mut id_table = lock(&self.shared.id_table);
            if let Some(standing_entry_id) = id_table.find_entry_id(parent_entry_id, entry_name) {
                id_table.touch_entry(standing_entry_id);
                return standing_entry_id;
            }
        }
        let mut append_file = lock(&self.shared.id_append_lock);
        let (entry_id, pending_lines) = {
            let mut id_table = lock(&self.shared.id_table);
            let assigned_entry_id = id_table.assign_entry_id(parent_entry_id, entry_name);
            let taken_lines = id_table.take_pending_append_lines();
            (assigned_entry_id, taken_lines)
        };
        if !pending_lines.is_empty() {
            for pending_line in &pending_lines {
                if let Err(write_error) = append_file.write_all(pending_line.as_bytes()) {
                    tracing::warn!("the session folder id lines did not write: {write_error}");
                    break;
                }
            }
            let rewrite_snapshot = {
                let mut id_table = lock(&self.shared.id_table);
                if id_table.note_lines_appended(pending_lines.len()) {
                    Some(id_table.render_rewrite_text())
                } else {
                    None
                }
            };
            if let Some((rewrite_text, rewrite_line_count)) = rewrite_snapshot {
                if self.write_ids_rewrite(&mut append_file, &rewrite_text) {
                    lock(&self.shared.id_table).note_rewritten(rewrite_line_count);
                }
            }
        }
        entry_id
    }

    /// Write and rename one rewrite snapshot under the append
    /// lock, then reopen the append handle. Answers whether the
    /// rename landed.
    fn write_ids_rewrite(&self, append_file: &mut std::fs::File, rewrite_text: &str) -> bool {
        match id_table::write_rewritten_ids_file(&self.shared.ids_file_path, rewrite_text) {
            Ok(()) => match id_table::open_append_file(&self.shared.ids_file_path) {
                Ok(reopened_file) => {
                    *append_file = reopened_file;
                    true
                }
                Err(reopen_error) => {
                    tracing::warn!("the session folder ids file did not reopen: {reopen_error}");
                    false
                }
            },
            Err(rewrite_error) => {
                tracing::warn!("the session folder id table did not rewrite: {rewrite_error}");
                false
            }
        }
    }

    /// The root kind learned on the first dial, when learned.
    fn root_kind_snapshot(&self) -> Option<RootKind> {
        lock(&self.shared.root_kind).clone()
    }

    /// Whether the learned machine kind names drive roots.
    fn is_drive_root_kind(&self) -> bool {
        matches!(self.root_kind_snapshot(), Some(RootKind::DriveRoots { .. }))
    }

    /// Learn the root kind from one `ListRoots` call on
    /// `connection`, kept for the life of the folder.
    fn learn_root_kind(
        &self,
        connection: &FileServiceConnection,
    ) -> Result<(), FileServiceCallError> {
        if self.root_kind_snapshot().is_some() {
            return Ok(());
        }
        let root_path_name_lists = connection.list_root_path_name_lists()?;
        let root_kind = if root_path_name_lists.len() == 1 && root_path_name_lists[0].is_empty() {
            RootKind::OneRoot
        } else {
            RootKind::DriveRoots {
                drive_path_name_lists: root_path_name_lists,
            }
        };
        *lock(&self.shared.root_kind) = Some(root_kind);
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

    /// Ensure one live connection for a call of `need_class` that
    /// started at `call_start`.
    fn ensure_live_connection(
        &self,
        need_class: DeskNeedClass,
        call_start: Instant,
    ) -> Result<EnsureOutcome, SessionFolderError> {
        let mut has_attempted_or_waited = false;
        loop {
            enum SlotAction {
                DialNow,
                Wait,
                ClosedFallback,
            }
            let slot_action = {
                let mut connection_slot = lock(&self.shared.connection_slot);
                match &mut *connection_slot {
                    ConnectionSlot::GrantRefused { message } => {
                        return Err(SessionFolderError::GrantRefused {
                            message: message.clone(),
                        });
                    }
                    ConnectionSlot::Live {
                        connection,
                        connection_generation,
                    } => {
                        return Ok(EnsureOutcome::Live {
                            connection: Arc::clone(connection),
                            connection_generation: *connection_generation,
                        });
                    }
                    ConnectionSlot::Dialing => SlotAction::Wait,
                    ConnectionSlot::Idle => {
                        if self.shared.is_closed.load(Ordering::SeqCst) {
                            SlotAction::ClosedFallback
                        } else if need_class == DeskNeedClass::CheckHeldOnly
                            && has_attempted_or_waited
                        {
                            return Ok(EnsureOutcome::FallbackToHeld);
                        } else {
                            *connection_slot = ConnectionSlot::Dialing;
                            SlotAction::DialNow
                        }
                    }
                }
            };
            match slot_action {
                SlotAction::DialNow => {
                    return self.dial_as_dialer(need_class, call_start);
                }
                SlotAction::ClosedFallback => {
                    return match need_class {
                        DeskNeedClass::CheckHeldOnly => Ok(EnsureOutcome::FallbackToHeld),
                        DeskNeedClass::AnswerNotHeld => Err(SessionFolderError::Unreachable),
                    };
                }
                SlotAction::Wait => {
                    has_attempted_or_waited = true;
                    let remaining_wait = self.remaining_wait(call_start);
                    if remaining_wait.is_zero() {
                        return match need_class {
                            DeskNeedClass::CheckHeldOnly => Ok(EnsureOutcome::FallbackToHeld),
                            DeskNeedClass::AnswerNotHeld => Err(SessionFolderError::Unreachable),
                        };
                    }
                    let connection_slot = lock(&self.shared.connection_slot);
                    if !matches!(&*connection_slot, ConnectionSlot::Dialing) {
                        continue;
                    }
                    let (_waited_slot, wait_outcome) = self
                        .shared
                        .connection_slot_changed
                        .wait_timeout(connection_slot, remaining_wait)
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    if wait_outcome.timed_out() && self.is_past_deadline(call_start) {
                        return match need_class {
                            DeskNeedClass::CheckHeldOnly => Ok(EnsureOutcome::FallbackToHeld),
                            DeskNeedClass::AnswerNotHeld => Err(SessionFolderError::Unreachable),
                        };
                    }
                }
            }
        }
    }

    /// Return the slot from `Dialing` to `Idle` and wake waiters.
    fn set_slot_idle(&self) {
        *lock(&self.shared.connection_slot) = ConnectionSlot::Idle;
        self.shared.connection_slot_changed.notify_all();
    }

    /// The outcome of one dial sequence for the caller that holds
    /// the `Dialing` slot: dial, learn roots, open the watch,
    /// publish `Live`, with backoff inside the call's wait window.
    fn dial_as_dialer(
        &self,
        need_class: DeskNeedClass,
        call_start: Instant,
    ) -> Result<EnsureOutcome, SessionFolderError> {
        let mut backoff_seconds: u64 = 1;
        loop {
            let dial_outcome = dial_file_service_connection(
                &self.shared.server_address,
                &self.shared.expected_certificate_fingerprint,
                &self.shared.connection_token,
            );
            let admitted_connection = match dial_outcome {
                Ok(connection) => {
                    let admitted_connection = Arc::new(connection);
                    match self.learn_root_kind(&admitted_connection) {
                        Ok(()) => Some(admitted_connection),
                        Err(root_kind_error) => {
                            admitted_connection.close();
                            match classify_root_kind_failure(&root_kind_error) {
                                RootKindFailure::EndDial(session_error) => {
                                    self.set_slot_idle();
                                    return Err(session_error);
                                }
                                RootKindFailure::RetryDial => None,
                            }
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
                if self.shared.is_closed.load(Ordering::SeqCst) {
                    self.set_slot_idle();
                    return match need_class {
                        DeskNeedClass::CheckHeldOnly => Ok(EnsureOutcome::FallbackToHeld),
                        DeskNeedClass::AnswerNotHeld => Err(SessionFolderError::Unreachable),
                    };
                }
                match need_class {
                    DeskNeedClass::CheckHeldOnly => {
                        self.set_slot_idle();
                        return Ok(EnsureOutcome::FallbackToHeld);
                    }
                    DeskNeedClass::AnswerNotHeld => {
                        if self.is_past_deadline(call_start) {
                            self.set_slot_idle();
                            return Err(SessionFolderError::Unreachable);
                        }
                        let sleep_duration = Duration::from_secs(backoff_seconds)
                            .min(self.remaining_wait(call_start));
                        std::thread::sleep(sleep_duration);
                        backoff_seconds = (backoff_seconds * 2).min(8);
                        if self.shared.is_closed.load(Ordering::SeqCst) {
                            self.set_slot_idle();
                            return Err(SessionFolderError::Unreachable);
                        }
                        if self.is_past_deadline(call_start) {
                            self.set_slot_idle();
                            return Err(SessionFolderError::Unreachable);
                        }
                        continue;
                    }
                }
            };
            // A new generation starts before the watch reader
            // spawns, so no record of this connection can land on
            // a listing of an earlier generation (Q13 in the plan).
            let connection_generation = {
                let mut generation_counter = lock(&self.shared.connection_generation_counter);
                *generation_counter += 1;
                *generation_counter
            };
            lock(&self.shared.kept_entries)
                .set_current_connection_generation(connection_generation);
            self.shared.join_watch_reader(None);
            match admitted_connection.open_watch_stream() {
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
                            *lock(&self.shared.watch_reader_handle) =
                                Some((connection_generation, reader_handle));
                        }
                        Err(spawn_error) => {
                            tracing::warn!("the watch reader thread did not start: {spawn_error}");
                        }
                    }
                }
                Err(_) => {
                    tracing::debug!("the watch stream did not open; folders are checked at use");
                }
            }
            if self.shared.is_closed.load(Ordering::SeqCst) {
                admitted_connection.close();
                self.set_slot_idle();
                return match need_class {
                    DeskNeedClass::CheckHeldOnly => Ok(EnsureOutcome::FallbackToHeld),
                    DeskNeedClass::AnswerNotHeld => Err(SessionFolderError::Unreachable),
                };
            }
            {
                let mut connection_slot = lock(&self.shared.connection_slot);
                *connection_slot = ConnectionSlot::Live {
                    connection: Arc::clone(&admitted_connection),
                    connection_generation,
                };
            }
            self.shared.connection_slot_changed.notify_all();
            tracing::info!("the file service connection dialed");
            return Ok(EnsureOutcome::Live {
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
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let path_names = self.resolve_entry_path_names(entry_id)?;
        if entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
            return Ok(synthetic_drive_root_attributes());
        }
        loop {
            let plan = lock(&self.shared.kept_entries).plan_read_entry_attributes(&path_names);
            match plan {
                KeptEntryPlan::Answered(attributes) => return Ok(attributes),
                KeptEntryPlan::NotFound => {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                KeptEntryPlan::AskDesk => {}
            }
            let need_class = if lock(&self.shared.kept_entries).has_kept_attributes(&path_names) {
                DeskNeedClass::CheckHeldOnly
            } else {
                DeskNeedClass::AnswerNotHeld
            };
            if need_class == DeskNeedClass::AnswerNotHeld && self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            match self.ensure_live_connection(need_class, call_start)? {
                EnsureOutcome::FallbackToHeld => {
                    return match lock(&self.shared.kept_entries).get_kept_attributes(&path_names) {
                        Some(attributes) => Ok(attributes),
                        None => Err(SessionFolderError::Unreachable),
                    };
                }
                EnsureOutcome::Live {
                    connection,
                    connection_generation,
                } => {
                    if entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
                        return Ok(synthetic_drive_root_attributes());
                    }
                    match connection.read_entry_attributes(&path_names) {
                        Ok(attributes_answer) => {
                            let stored_path_names =
                                stored_entry_path_names(&path_names, &attributes_answer.entry_name);
                            lock(&self.shared.kept_entries).store_entry_attributes(
                                &stored_path_names,
                                attributes_answer.attributes.clone(),
                            );
                            return Ok(attributes_answer.attributes);
                        }
                        Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                            lock(&self.shared.kept_entries).remove_entry(&path_names);
                            return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                        }
                        Err(call_error) => {
                            if let Some(session_error) = self.handle_call_error(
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
        }
    }

    /// Read attributes for a range read: kept attributes answer
    /// under any coverage, so a `CheckedAtUse` folder costs one
    /// round trip per open, not per read.
    fn read_attributes_for_range_at(
        &self,
        entry_id: u64,
        call_start: Instant,
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        if entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
            return Ok(synthetic_drive_root_attributes());
        }
        let path_names = self.resolve_entry_path_names(entry_id)?;
        loop {
            let plan = lock(&self.shared.kept_entries).plan_read_file_attributes(&path_names);
            match plan {
                KeptEntryPlan::Answered(attributes) => return Ok(attributes),
                KeptEntryPlan::NotFound => {
                    return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                }
                KeptEntryPlan::AskDesk => {}
            }
            let need_class = if lock(&self.shared.kept_entries).has_kept_attributes(&path_names) {
                DeskNeedClass::CheckHeldOnly
            } else {
                DeskNeedClass::AnswerNotHeld
            };
            if need_class == DeskNeedClass::AnswerNotHeld && self.is_past_deadline(call_start) {
                return Err(SessionFolderError::Unreachable);
            }
            match self.ensure_live_connection(need_class, call_start)? {
                EnsureOutcome::FallbackToHeld => {
                    return match lock(&self.shared.kept_entries).get_kept_attributes(&path_names) {
                        Some(attributes) => Ok(attributes),
                        None => Err(SessionFolderError::Unreachable),
                    };
                }
                EnsureOutcome::Live {
                    connection,
                    connection_generation,
                } => {
                    if entry_id == ROOT_ENTRY_ID && self.is_drive_root_kind() {
                        return Ok(synthetic_drive_root_attributes());
                    }
                    match connection.read_entry_attributes(&path_names) {
                        Ok(attributes_answer) => {
                            let stored_path_names =
                                stored_entry_path_names(&path_names, &attributes_answer.entry_name);
                            lock(&self.shared.kept_entries).store_entry_attributes(
                                &stored_path_names,
                                attributes_answer.attributes.clone(),
                            );
                            return Ok(attributes_answer.attributes);
                        }
                        Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                            lock(&self.shared.kept_entries).remove_entry(&path_names);
                            return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                        }
                        Err(call_error) => {
                            if let Some(session_error) = self.handle_call_error(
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
        }
    }

    /// Build the drive-machine root listing: one `ReadAttributes`
    /// per drive, stored as the `[]` listing at `CheckedAtUse`.
    fn drive_root_listing(&self, call_start: Instant) -> Result<FolderListing, SessionFolderError> {
        let drive_path_name_lists = match self.root_kind_snapshot() {
            Some(RootKind::DriveRoots {
                drive_path_name_lists,
            }) => drive_path_name_lists,
            _ => return Err(SessionFolderError::Unreachable),
        };
        loop {
            if self.is_past_deadline(call_start) {
                return match lock(&self.shared.kept_entries).get_listing_all_attributes_present(&[])
                {
                    Some(known_listing) => Ok(FolderListing {
                        entries: known_listing.entries,
                        unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                    }),
                    None => Err(SessionFolderError::Unreachable),
                };
            }
            let need_class = if lock(&self.shared.kept_entries).has_listing(&[]) {
                DeskNeedClass::CheckHeldOnly
            } else {
                DeskNeedClass::AnswerNotHeld
            };
            match self.ensure_live_connection(need_class, call_start)? {
                EnsureOutcome::FallbackToHeld => {
                    return match lock(&self.shared.kept_entries)
                        .get_listing_all_attributes_present(&[])
                    {
                        Some(known_listing) => Ok(FolderListing {
                            entries: known_listing.entries,
                            unrepresentable_entry_names: known_listing.unrepresentable_entry_names,
                        }),
                        None => Err(SessionFolderError::Unreachable),
                    };
                }
                EnsureOutcome::Live {
                    connection,
                    connection_generation,
                } => {
                    let mut attributes_by_drive_name: HashMap<String, FileServiceAttributes> =
                        HashMap::new();
                    let mut call_ended = false;
                    for drive_path_names in &drive_path_name_lists {
                        match connection.read_entry_attributes(drive_path_names) {
                            Ok(attributes_answer) => {
                                let drive_name =
                                    drive_path_names.first().cloned().unwrap_or_default();
                                attributes_by_drive_name
                                    .insert(drive_name, attributes_answer.attributes);
                            }
                            Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                                continue;
                            }
                            Err(call_error) => {
                                if let Some(session_error) = self.handle_call_error(
                                    call_error,
                                    connection_generation,
                                    &connection,
                                ) {
                                    return Err(session_error);
                                }
                                call_ended = true;
                                break;
                            }
                        }
                    }
                    if call_ended {
                        continue;
                    }
                    let present_drive_lists: Vec<Vec<String>> = drive_path_name_lists
                        .iter()
                        .filter(|drive_path_names| {
                            drive_path_names.first().is_some_and(|drive_name| {
                                attributes_by_drive_name.contains_key(drive_name)
                            })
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
                    );
                    return Ok(folder_listing);
                }
            }
        }
    }

    /// Read a range under a shared call start, for the restart
    /// after a dropped link with nothing appended yet.
    fn read_file_range_at(
        &self,
        entry_id: u64,
        start_offset_byte_count: u64,
        byte_count: u64,
        output_bytes: &mut Vec<u8>,
        call_start: Instant,
    ) -> Result<(), SessionFolderError> {
        let path_names = self.resolve_entry_path_names(entry_id)?;
        let entry_attributes = self.read_attributes_for_range_at(entry_id, call_start)?;
        if entry_attributes.entry_kind != FileEntryKind::RegularFile {
            return Err(SessionFolderError::Refused(
                FileServiceRefusal::NotRegularFile,
            ));
        }
        let file_version = entry_attributes.file_version.clone();
        let file_length_bytes = entry_attributes.file_length_bytes;
        let initial_output_byte_count = output_bytes.len();
        let interval_start_byte_count = start_offset_byte_count.min(file_length_bytes);
        let interval_end_byte_count = start_offset_byte_count
            .saturating_add(byte_count)
            .min(file_length_bytes);
        if interval_start_byte_count >= interval_end_byte_count {
            return Ok(());
        }
        let block_byte_count = RANGE_CACHE_BLOCK_BYTE_COUNT;
        let first_block_index = interval_start_byte_count / block_byte_count;
        let last_block_index = (interval_end_byte_count - 1) / block_byte_count;
        let expected_block_byte_count = |block_index: u64| -> u64 {
            let block_start_byte_count = block_index.saturating_mul(block_byte_count);
            block_byte_count.min(file_length_bytes - block_start_byte_count.min(file_length_bytes))
        };
        let mut cached_blocks: Vec<Option<Vec<u8>>> = Vec::new();
        let mut block_index = first_block_index;
        loop {
            cached_blocks.push(self.shared.range_cache.read_block(
                &path_names,
                &file_version,
                block_index,
                expected_block_byte_count(block_index),
            ));
            if block_index == last_block_index {
                break;
            }
            block_index += 1;
        }
        let mut block_position = 0usize;
        let mut may_use_cache = true;
        let mut force_fetch_remaining = false;
        while block_position < cached_blocks.len() {
            let current_block_index = first_block_index + block_position as u64;
            let is_cache_hit = !force_fetch_remaining && cached_blocks[block_position].is_some();
            if is_cache_hit {
                let cached_block_bytes = cached_blocks[block_position]
                    .as_ref()
                    .expect("the hit stands");
                append_intersection(
                    output_bytes,
                    cached_block_bytes,
                    current_block_index.saturating_mul(block_byte_count),
                    interval_start_byte_count,
                    interval_end_byte_count,
                );
                block_position += 1;
                continue;
            }
            // One run of missing blocks, expanded to whole blocks.
            let run_first_block_index = current_block_index;
            let mut run_last_block_index = current_block_index;
            while block_position + 1 < cached_blocks.len()
                && (force_fetch_remaining || cached_blocks[block_position + 1].is_none())
            {
                block_position += 1;
                run_last_block_index = first_block_index + block_position as u64;
            }
            block_position += 1;
            let fetched_outcome = self.fetch_missing_run(
                &path_names,
                &file_version,
                &expected_block_byte_count,
                run_first_block_index,
                run_last_block_index,
                interval_start_byte_count,
                interval_end_byte_count,
                output_bytes,
                initial_output_byte_count,
                call_start,
                may_use_cache,
            )?;
            match fetched_outcome {
                RunFetchOutcome::Fetched => {}
                RunFetchOutcome::Torn => {
                    // The version is no longer proven: remaining
                    // blocks come from desk and are not cached.
                    may_use_cache = false;
                    force_fetch_remaining = true;
                }
                RunFetchOutcome::Restart => {
                    return self.read_file_range_at(
                        entry_id,
                        start_offset_byte_count,
                        byte_count,
                        output_bytes,
                        call_start,
                    );
                }
            }
        }
        Ok(())
    }

    /// Fetch one expanded run of missing blocks. Claims are per
    /// block: the caller claims every block it fetches under one
    /// lock acquisition, fetches its claimed blocks in contiguous
    /// sub-runs, and waits for blocks another caller holds.
    /// Bytes append only when the run resolves: whole, or torn
    /// with the bytes desk sent. With `may_use_cache` false the
    /// run reads no cache blocks and stores none.
    #[allow(clippy::too_many_arguments)]
    fn fetch_missing_run(
        &self,
        path_names: &[String],
        file_version: &str,
        expected_block_byte_count: &impl Fn(u64) -> u64,
        run_first_block_index: u64,
        run_last_block_index: u64,
        interval_start_byte_count: u64,
        interval_end_byte_count: u64,
        output_bytes: &mut Vec<u8>,
        initial_output_byte_count: usize,
        call_start: Instant,
        may_use_cache: bool,
    ) -> Result<RunFetchOutcome, SessionFolderError> {
        let block_byte_count = RANGE_CACHE_BLOCK_BYTE_COUNT;
        let mut resolved_blocks: std::collections::BTreeMap<u64, Vec<u8>> =
            std::collections::BTreeMap::new();
        let run_block_count = run_last_block_index - run_first_block_index + 1;
        loop {
            if may_use_cache {
                for block_index in run_first_block_index..=run_last_block_index {
                    if let std::collections::btree_map::Entry::Vacant(vacant_block) =
                        resolved_blocks.entry(block_index)
                    {
                        if let Some(cached_block_bytes) = self.shared.range_cache.read_block(
                            path_names,
                            file_version,
                            block_index,
                            expected_block_byte_count(block_index),
                        ) {
                            vacant_block.insert(cached_block_bytes);
                        }
                    }
                }
            }
            if resolved_blocks.len() as u64 == run_block_count {
                for (block_index, block_bytes) in &resolved_blocks {
                    append_intersection(
                        output_bytes,
                        block_bytes,
                        block_index.saturating_mul(block_byte_count),
                        interval_start_byte_count,
                        interval_end_byte_count,
                    );
                }
                return Ok(RunFetchOutcome::Fetched);
            }
            let missing_block_indices: Vec<u64> = (run_first_block_index..=run_last_block_index)
                .filter(|block_index| !resolved_blocks.contains_key(block_index))
                .collect();
            let (claimed_block_indices, claimed_fetch_keys) = {
                let mut in_flight_range_fetches = lock(&self.shared.in_flight_range_fetches);
                let (claimed_blocks, _held_blocks) = partition_range_claims(
                    &in_flight_range_fetches,
                    path_names,
                    file_version,
                    &missing_block_indices,
                );
                let mut claimed_fetch_keys: Vec<RangeFetchKey> = Vec::new();
                for claimed_block_index in &claimed_blocks {
                    let fetch_key = RangeFetchKey {
                        path_names: path_names.to_vec(),
                        file_version: file_version.to_string(),
                        block_index: *claimed_block_index,
                    };
                    in_flight_range_fetches.insert(fetch_key.clone());
                    claimed_fetch_keys.push(fetch_key);
                }
                (claimed_blocks, claimed_fetch_keys)
            };
            if claimed_block_indices.is_empty() {
                let remaining_wait = self.remaining_wait(call_start);
                if remaining_wait.is_zero() || self.is_past_deadline(call_start) {
                    return Err(SessionFolderError::Unreachable);
                }
                let in_flight_range_fetches = lock(&self.shared.in_flight_range_fetches);
                let (_waited_in_flight, _) = self
                    .shared
                    .in_flight_range_fetches_changed
                    .wait_timeout(in_flight_range_fetches, remaining_wait)
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
                continue;
            }
            let mut has_torn_sub_run = false;
            for sub_run_blocks in contiguous_block_groups(&claimed_block_indices) {
                let sub_run_first_block_index = sub_run_blocks[0];
                let sub_run_start_byte_count =
                    sub_run_first_block_index.saturating_mul(block_byte_count);
                let sub_run_byte_count: u64 = sub_run_blocks
                    .iter()
                    .map(|block_index| expected_block_byte_count(*block_index))
                    .sum();
                let sub_run_fetch_keys: Vec<RangeFetchKey> = sub_run_blocks
                    .iter()
                    .map(|block_index| RangeFetchKey {
                        path_names: path_names.to_vec(),
                        file_version: file_version.to_string(),
                        block_index: *block_index,
                    })
                    .collect();
                let connection_outcome =
                    self.ensure_live_connection(DeskNeedClass::AnswerNotHeld, call_start);
                let (connection, connection_generation) = match connection_outcome {
                    Ok(EnsureOutcome::Live {
                        connection,
                        connection_generation,
                    }) => (connection, connection_generation),
                    Ok(EnsureOutcome::FallbackToHeld) => {
                        self.finish_range_fetch_blocks(&claimed_fetch_keys);
                        return Err(SessionFolderError::Unreachable);
                    }
                    Err(ensure_error) => {
                        self.finish_range_fetch_blocks(&claimed_fetch_keys);
                        return Err(ensure_error);
                    }
                };
                let mut fetched_sub_run_bytes: Vec<u8> = Vec::new();
                let range_result = connection.read_byte_range(
                    path_names,
                    sub_run_start_byte_count,
                    sub_run_byte_count,
                    &mut fetched_sub_run_bytes,
                );
                match range_result {
                    Ok(range_answer) => {
                        let is_whole_answer = if may_use_cache {
                            self.cache_fetched_range_if_whole(
                                path_names,
                                file_version,
                                &range_answer,
                                sub_run_byte_count,
                                sub_run_first_block_index,
                                &fetched_sub_run_bytes,
                            )
                        } else {
                            range_answer.head_file_version == file_version
                                && range_answer.trailer_file_version
                                    == range_answer.head_file_version
                                && range_answer.byte_count_read == sub_run_byte_count
                        };
                        for (block_offset, block_slice) in fetched_sub_run_bytes
                            .chunks(block_byte_count as usize)
                            .enumerate()
                        {
                            resolved_blocks.insert(
                                sub_run_first_block_index + block_offset as u64,
                                block_slice.to_vec(),
                            );
                        }
                        if !is_whole_answer {
                            has_torn_sub_run = true;
                        }
                        self.finish_range_fetch_blocks(&sub_run_fetch_keys);
                    }
                    Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                        self.finish_range_fetch_blocks(&claimed_fetch_keys);
                        lock(&self.shared.kept_entries).remove_entry(path_names);
                        return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound));
                    }
                    Err(FileServiceCallError::Refused(refusal)) => {
                        self.finish_range_fetch_blocks(&claimed_fetch_keys);
                        return Err(SessionFolderError::Refused(refusal));
                    }
                    Err(FileServiceCallError::MalformedAnswer { error_detail }) => {
                        self.finish_range_fetch_blocks(&claimed_fetch_keys);
                        return Err(SessionFolderError::MalformedAnswer { error_detail });
                    }
                    Err(call_error) => {
                        self.finish_range_fetch_blocks(&claimed_fetch_keys);
                        match classify_call_failure(
                            call_error,
                            connection.get_engine().is_link_live(),
                        ) {
                            CallFailure::FailCall(session_error) => {
                                return Err(session_error);
                            }
                            CallFailure::EndConnection => {
                                self.shared
                                    .mark_connection_ended(connection_generation, "call ended");
                                if output_bytes.len() > initial_output_byte_count {
                                    return Err(SessionFolderError::Unreachable);
                                }
                                return Ok(RunFetchOutcome::Restart);
                            }
                        }
                    }
                }
            }
            if has_torn_sub_run {
                for (block_index, block_bytes) in &resolved_blocks {
                    append_intersection(
                        output_bytes,
                        block_bytes,
                        block_index.saturating_mul(block_byte_count),
                        interval_start_byte_count,
                        interval_end_byte_count,
                    );
                }
                return Ok(RunFetchOutcome::Torn);
            }
        }
    }
}

/// Partition missing block indices into the blocks the caller
/// claims now and the blocks another caller already holds.
fn partition_range_claims(
    in_flight_range_fetches: &HashSet<RangeFetchKey>,
    path_names: &[String],
    file_version: &str,
    missing_block_indices: &[u64],
) -> (Vec<u64>, Vec<u64>) {
    let mut claimed_block_indices: Vec<u64> = Vec::new();
    let mut held_block_indices: Vec<u64> = Vec::new();
    for block_index in missing_block_indices {
        let fetch_key = RangeFetchKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_string(),
            block_index: *block_index,
        };
        if in_flight_range_fetches.contains(&fetch_key) {
            held_block_indices.push(*block_index);
        } else {
            claimed_block_indices.push(*block_index);
        }
    }
    (claimed_block_indices, held_block_indices)
}

/// Group ascending block indices into contiguous runs.
fn contiguous_block_groups(block_indices: &[u64]) -> Vec<Vec<u64>> {
    let mut block_groups: Vec<Vec<u64>> = Vec::new();
    for block_index in block_indices {
        match block_groups.last_mut() {
            Some(current_group)
                if current_group
                    .last()
                    .is_some_and(|last_block_index| *last_block_index + 1 == *block_index) =>
            {
                current_group.push(*block_index);
            }
            _ => block_groups.push(vec![*block_index]),
        }
    }
    block_groups
}

/// How one missing-run fetch ended.
enum RunFetchOutcome {
    /// The run's bytes stand appended.
    Fetched,
    /// A sub-run tore: its bytes stand appended, and the caller
    /// continues with the remaining blocks uncached.
    Torn,
    /// The link dropped with nothing appended: the caller starts
    /// its read again inside the same wait window.
    Restart,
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
