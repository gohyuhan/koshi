//! The dialling side of remote access: reach the sessions on another
//! machine.
//!
//! A user names a saved server by its name or by an address it listens on,
//! `host:port`. [`resolve_server`] finds its record in the saved-server store on
//! this machine. The record carries the secret to present and the fingerprint of
//! the certificate the server must present, and a record holding no fingerprint
//! is not dialled.
//!
//! [`connect_remote_server`] dials every address of the server, opens the TLS
//! stream to the first one whose certificate has the fingerprint it was given,
//! presents the secret there, and hands back a [`RemoteLink`] once the server
//! answers `Welcome`. [`connect_saved_server`] wraps
//! that with the store: a pending join is finished first, and the record has its
//! last-used time stamped.
//! [`dial_stage`] names the stage a dial is in, which a
//! [`ProgressLine`] draws while a person waits for it.
//!
//! A [`SavedServerHandle`] follows one saved server for as long as a terminal,
//! a forward or a folder uses it, and gives the addresses the store holds at
//! the moment of each dial.
//!
//! [`find_tailscale_server`] finds a server that is not saved among the devices of
//! the Tailscale on this machine, and [`collect_tailscale_invite`] gets the invite
//! that waits there for this machine.
//!
//! From an open link a caller lists the sessions the secret reaches, attaches
//! to one, submits one command to one, or asks one to describe itself.
//! [`list_saved_server_session_rows`] asks every saved server at once and
//! returns, inside one deadline, the sessions of each server that answered.
//!
//! Every TLS and remote-frame detail stays inside this module. Callers name
//! sessions, secrets, addresses and certificate fingerprints, and never a
//! frame.

use std::fs::File;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use fs4::{FileExt, TryLockError};

#[cfg(windows)]
use self::console_key_reader::ConsoleKeyReader;
use self::dial_stage::{format_dial_stage_text, DialStage};
use self::pending_join::{request_join, JoinRequestError, JoinRequestOutcome};
use crate::progress_line::ProgressLine;

use koshi_core::command::SessionEndReport;
use koshi_core::discovery::{ServerBuild, SessionOverview};
use koshi_core::text::{is_refused_character, remove_refused_characters, sanitize_reported_text};
use koshi_ipc::error::IpcError;
use koshi_ipc::invite_code::{parse_invite_code, InviteCode, InviteCodeError, INVITE_CODE_PREFIX};
use koshi_ipc::protocol::{
    ConnectionToken, IncomingResponse, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use koshi_ipc::remote_migration::migrate_saved_server_file;
use koshi_ipc::remote_servers::{
    resolve_server_store_lock_path, resolve_server_store_path, AccessEnd, InviteAnswer,
    JoinSettlement, SavedServer, SavedServerLookup, ServerAddresses, ServerStore,
};
use koshi_ipc::remote_wire::{
    self, AccessTerm, OpenedRemoteConnection, RemoteClientFrame, RemoteRequest,
    RemoteRequestAnswer, RemoteRequestFailure, RemoteServerFrame, RemoteSessionListing,
    RemoteSessionRow, SessionStartRefusal, StartedSession, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION, SESSION_NOT_ANSWERING_MESSAGE,
};
use koshi_ipc::router::{SessionSelector, ROUTER_RESTARTING_MESSAGE};
use koshi_ipc::transfer::TransferStop;
use koshi_ipc::transport::{parse_answer, FrameReader, FrameWriter};
use serde_json::value::RawValue;

use crate::error::{format_running_session_names, CliError};
use crate::talk::{self, build_ipc_unavailable_error};

/// How long one dial has to open: the name lookup aside, the connect, the TLS
/// handshake and the secret exchange share it.
pub const DIAL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// How long a wait for a server that is restarting pauses between dials. Each
/// dial runs the whole admission — TLS, the secret, and the scope check.
pub const REMOTE_RESTART_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(250);

/// How long each of the two parts of a join of a client to a session on
/// another machine has to finish. The first part runs from the open connection
/// to the session's `Prepared`: the Attach, the session's Hello carried back
/// through the bridge, and the answer to the `Prepare`. The second part runs
/// from the `Commit` to the answer that names the client.
///
/// The deadline is taken off once the client is joined.
pub const JOIN_TIMEOUT_DURATION: Duration = Duration::from_secs(20);

/// How long one command sent to a session on another machine has to come back,
/// counted from the moment the connection opens.
///
/// The dial before it has [`DIAL_TIMEOUT_DURATION`] of its own, so one request takes at most
/// `DIAL_TIMEOUT_DURATION + REPLY_TIMEOUT_DURATION`. A client that joins a session as a viewer
/// passes [`JOIN_TIMEOUT_DURATION`] instead.
pub const REPLY_TIMEOUT_DURATION: Duration = Duration::from_secs(20);

/// How long a server has to answer one request of a command, from the moment it
/// admits the connection: 60 seconds. The server spends up to 30 s of it on a
/// session that restarts, and up to 20 s on the session's answer.
pub const REMOTE_REQUEST_TIMEOUT_DURATION: Duration = Duration::from_secs(60);

/// How many saved servers [`reach_all_saved_servers`] asks at once, one thread each. Records
/// past this count are not asked; [`reach_all_saved_servers`] names how many on stderr.
const MAX_CONCURRENT_REACH_COUNT: usize = 16;

/// How long [`reach_all_saved_servers`] waits for every saved server together, one deadline
/// over the whole sweep.
const REACH_TIMEOUT_DURATION: Duration = Duration::from_secs(2);

/// How long a change to a store under `remote/` — the saved servers or the
/// remote access tokens — waits for another koshi to finish its own change
/// before it gives up. The operating system releases the lock if that koshi
/// dies.
pub const STORE_LOCK_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// How long the wait for a store lock pauses between attempts on the lock.
const STORE_LOCK_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(20);

/// The error detail of a saved-server store lock that another koshi still held
/// at the deadline.
const SAVED_SERVER_STORE_HELD_DETAIL: &str =
    "Another koshi is changing the saved servers. Try again.";

/// The sentence that refuses to dial the saved server `saved_server_label`
/// names, which holds no certificate fingerprint.
///
/// Example — `desk` gives ``desk holds no certificate fingerprint, so it is not
/// dialled. Run `koshi invite` on that machine, then `koshi join --invite` on
/// this one.``.
fn format_missing_fingerprint_refusal(saved_server_label: &str) -> String {
    format!(
        "{saved_server_label} holds no certificate fingerprint, so it is not dialled. Run `koshi invite` on that machine, then `koshi join --invite` on this one."
    )
}

/// [`CliError::InvalidArgs`] for the saved server `saved_server_label` names,
/// which holds no certificate fingerprint: ``desk holds no certificate
/// fingerprint, so it is not dialled. Run `koshi invite` on that machine, then
/// `koshi join --invite` on this one.``.
#[must_use]
pub fn build_missing_fingerprint_error(saved_server_label: &str) -> CliError {
    CliError::InvalidArgs {
        detail: format_missing_fingerprint_refusal(saved_server_label),
    }
}

/// How one saved server is named in a message: the name the user chose when
/// they chose one, else its first address, with every character
/// [`remove_refused_characters`] removes taken out. Example — the address
/// `"desk\u{7}.local:7654"` gives `desk.local:7654`.
#[must_use]
pub fn format_saved_server_label(saved_server: &SavedServer) -> String {
    remove_refused_characters(saved_server.get_server_reference())
}

/// The words after `koshi join --remote` in a command that a message prints:
/// `server_reference`, then `session_argument` when the person named a session.
/// Every character [`remove_refused_characters`] removes is taken out.
///
/// Example: `desk` with no session gives `desk`, and `desk` with `web` gives
/// `desk web`.
#[must_use]
pub fn format_join_arguments(server_reference: &str, session_argument: Option<&str>) -> String {
    let server_word = remove_refused_characters(server_reference);
    match session_argument {
        Some(session_argument) => {
            format!(
                "{server_word} {}",
                remove_refused_characters(session_argument)
            )
        }
        None => server_word,
    }
}

/// An open connection to a server, past the secret exchange.
#[derive(Debug)]
pub struct RemoteLink {
    /// The frames the server sends.
    pub frame_reader: FrameReader,
    /// The frames this client sends.
    pub frame_writer: FrameWriter,
    /// The address the connection opened on, as `host:port`.
    pub server_address: String,
    /// The address of this machine that the connection leaves from.
    pub local_address: SocketAddr,
    /// How long the server said the secret still works, or `None` for a secret
    /// with no end.
    pub access_term: Option<AccessTerm>,
}

/// Why one dial did not hand back a connection.
#[derive(Debug)]
pub enum DialError {
    /// The path to the server failed, or the server cannot take the connection
    /// at this moment, and dialling again can succeed.
    Unreachable(CliError),
    /// The server's router answered that it is restarting into a new build,
    /// or the session refused the request with `Restarting` while it replaces
    /// its process image, and a dial after the restart can succeed.
    Restarting(CliError),
    /// The server — or the certificate check — answered, and every
    /// identical dial after it gets the same answer.
    Refused(CliError),
}

impl DialError {
    /// The [`DialError`] for `session_refusal`, an answer of the session that
    /// ends a dial: [`DialError::Restarting`] for
    /// [`CliError::SessionRestarting`], which the session answers while it
    /// replaces its process image, and [`DialError::Refused`] for every other
    /// answer.
    #[must_use]
    pub fn from_session_refusal(session_refusal: CliError) -> DialError {
        match session_refusal {
            session_restarting @ CliError::SessionRestarting { .. } => {
                DialError::Restarting(session_restarting)
            }
            session_refusal => DialError::Refused(session_refusal),
        }
    }
}

/// The [`CliError`] the variant carries, unchanged.
impl From<DialError> for CliError {
    fn from(dial_error: DialError) -> Self {
        match dial_error {
            DialError::Unreachable(cli_error)
            | DialError::Restarting(cli_error)
            | DialError::Refused(cli_error) => cli_error,
        }
    }
}

/// What asking one saved server for its sessions produced.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reach {
    /// The server answered with the sessions this machine's secret reaches.
    Reached {
        /// The server's name when it has one, else its first address.
        server_label: String,
        /// What the server answered.
        remote_session_listing: RemoteSessionListing,
    },
    /// The dial or the listing failed before the deadline: the server refused
    /// the secret or the listing, presented a certificate other than the one
    /// its record holds the fingerprint of, refused or closed the connection,
    /// or answered a frame the request cannot produce.
    Failed {
        /// The server's name when it has one, else its first address.
        server_label: String,
        /// The failure in the words a dial to that server prints for it: the
        /// `Display` of its [`CliError`].
        failure_message: String,
    },
    /// Nothing answered before the deadline: the dial or the listing was
    /// still running when it passed, or failed at or after it.
    Unanswered {
        /// The server's name when it has one, else its first address.
        server_label: String,
    },
    /// The record holds no certificate fingerprint, and the sweep did not
    /// dial it.
    Unchecked {
        /// The server's name when it has one, else its first address.
        server_label: String,
    },
}

/// The saved-server store and the path it came from, under the private data
/// directory, read under its lock.
///
/// A store of format 1 or 2 is converted first. A saved name that is 64
/// lowercase hex characters once its surrounding whitespace is trimmed, the
/// shape of a secret, is dropped, and the store is written back once.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the machine has no data directory or
/// the store lock, migration, read, or write-back fails.
pub fn load_saved_server_store() -> Result<(PathBuf, ServerStore), CliError> {
    let private_data_directory = resolve_private_data_directory()?;
    let saved_server_store = load_saved_server_store_under_lock(&private_data_directory)?;
    Ok((
        resolve_server_store_path(&private_data_directory),
        saved_server_store,
    ))
}

/// The saved-server store under `private_data_directory`.
///
/// A store at the current format is read with no lock: every write replaces the
/// whole file. A store of format 1 or 2 is converted under its lock first.
///
/// # Errors
/// [`SavedServerAtAddressError::StoreFromNewerKoshi`] for a store of a format
/// newer than this build reads, with no lock taken.
/// [`SavedServerAtAddressError::StoreUnreadable`] when the read fails, and when
/// the lock or the conversion fails.
pub fn load_saved_server_store_from_directory(
    private_data_directory: &Path,
) -> Result<ServerStore, SavedServerAtAddressError> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(private_data_directory))
        .or_else(|load_error| match load_error {
            IpcError::RemoteFileFromNewerKoshi { .. } => {
                Err(build_saved_server_store_error(load_error))
            }
            _ => load_saved_server_store_under_lock(private_data_directory),
        })
        .map_err(|store_error| match store_error {
            CliError::OutdatedKoshi { detail } => SavedServerAtAddressError::StoreFromNewerKoshi {
                store_error_detail: detail,
            },
            CliError::IpcUnavailable { detail } => SavedServerAtAddressError::StoreUnreadable {
                store_error_detail: detail,
            },
            other_error => SavedServerAtAddressError::StoreUnreadable {
                store_error_detail: other_error.to_string(),
            },
        })
}

/// The saved-server store under `private_data_directory`, read under its lock as
/// [`load_locked_saved_server_store`] reads it.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the lock cannot be taken, and what
/// [`load_locked_saved_server_store`] gives.
fn load_saved_server_store_under_lock(
    private_data_directory: &Path,
) -> Result<ServerStore, CliError> {
    let store_lock_file =
        acquire_saved_server_store_lock(private_data_directory, STORE_LOCK_TIMEOUT_DURATION)?;
    let saved_server_store =
        load_locked_saved_server_store(&resolve_server_store_path(private_data_directory))?;
    drop(store_lock_file);
    Ok(saved_server_store)
}

/// Read the saved-server store at `saved_server_store_path`, whose lock the
/// caller holds.
///
/// A store of format 1 or 2 is converted first. Then every saved name that is
/// 64 lowercase hex characters once its surrounding whitespace is trimmed, the
/// shape of a secret, and every saved name that holds a character
/// [`is_refused_character`] names, is dropped, and the store is written back
/// once. The server keeps its addresses, its secret, its fingerprint and its
/// times. A store holding no such name is not written.
///
/// Example — a saved server named with 64 `a` characters at
/// `desk.local:7654` comes back with no name, and every message names it
/// `desk.local:7654`.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the migration, the read, or the
/// write-back fails.
fn load_locked_saved_server_store(saved_server_store_path: &Path) -> Result<ServerStore, CliError> {
    migrate_saved_server_file(saved_server_store_path).map_err(build_saved_server_store_error)?;
    let mut saved_server_store = ServerStore::load_server_store_from_path(saved_server_store_path)
        .map_err(build_saved_server_store_error)?;
    let mut has_dropped_server_name = false;
    for saved_server in &mut saved_server_store.saved_servers {
        if saved_server
            .server_name
            .as_deref()
            .is_some_and(|server_name| {
                is_secret_shaped(server_name) || server_name.chars().any(is_refused_character)
            })
        {
            saved_server.server_name = None;
            has_dropped_server_name = true;
        }
    }
    if has_dropped_server_name {
        saved_server_store
            .write_server_store_to_path(saved_server_store_path)
            .map_err(build_saved_server_store_error)?;
    }
    Ok(saved_server_store)
}

/// The private data directory this machine keeps koshi's files in.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the machine has no such directory.
fn resolve_private_data_directory() -> Result<PathBuf, CliError> {
    koshi_paths::resolve_data_directory().ok_or_else(|| CliError::IpcUnavailable {
        detail: "no data directory found".to_string(),
    })
}

/// Change the saved-server store, holding it against every other koshi from
/// the read to the write.
///
/// Takes the store's lock file, reads the store as
/// [`load_saved_server_store`] reads it, hands it to `update_store`, and writes
/// it back when `update_store` changed it. The lock is released when
/// this returns, either way. An
/// `update_store` that refuses stops its write, so the store on disk keeps
/// what the read left in it.
///
/// The lock is taken again every 20 milliseconds for up to 5 seconds. A wait
/// that runs out returns an error naming the other koshi, and writes nothing.
///
/// Nothing inside `update_store` may ask the user a question: every other
/// koshi that changes the store waits for this one to finish.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the machine has no data directory, when
/// the lock could not be taken, when the store could not be read, and when it
/// could not be written. Whatever `update_store` reports, with nothing written.
pub fn update_saved_server_store<UpdateOutcome>(
    update_store: impl FnOnce(&mut ServerStore) -> Result<UpdateOutcome, CliError>,
) -> Result<UpdateOutcome, CliError> {
    update_saved_server_store_in_directory(
        &resolve_private_data_directory()?,
        STORE_LOCK_TIMEOUT_DURATION,
        update_store,
    )
}

/// [`update_saved_server_store`] for the store under `private_data_directory`,
/// trying to take its lock for up to `lock_wait_duration`. With
/// [`Duration::ZERO`] it tries once.
///
/// # Errors
/// What [`update_saved_server_store`] gives, a missing data directory aside.
fn update_saved_server_store_in_directory<UpdateOutcome>(
    private_data_directory: &Path,
    lock_wait_duration: Duration,
    update_store: impl FnOnce(&mut ServerStore) -> Result<UpdateOutcome, CliError>,
) -> Result<UpdateOutcome, CliError> {
    let saved_server_store_path = resolve_server_store_path(private_data_directory);
    let store_lock_file =
        acquire_saved_server_store_lock(private_data_directory, lock_wait_duration)?;
    let stored_server_store = load_locked_saved_server_store(&saved_server_store_path)?;
    let mut updated_server_store = stored_server_store.clone();
    let store_update_outcome = update_store(&mut updated_server_store)?;
    if updated_server_store != stored_server_store {
        updated_server_store
            .write_server_store_to_path(&saved_server_store_path)
            .map_err(build_saved_server_store_error)?;
    }
    drop(store_lock_file);
    Ok(store_update_outcome)
}

/// Change the store under `private_data_directory` with `update_store`.
///
/// Waits for no other koshi: when one holds the store's lock, nothing is saved.
/// A store that is not updated is one debug log line.
fn update_store_without_waiting(
    private_data_directory: &Path,
    update_store: impl FnOnce(&mut ServerStore),
) {
    let store_update_result = update_saved_server_store_in_directory(
        private_data_directory,
        Duration::ZERO,
        |saved_server_store| {
            update_store(saved_server_store);
            Ok(())
        },
    );
    if let Err(store_update_error) = store_update_result {
        tracing::debug!(%store_update_error, "the saved servers were not updated");
    }
}

/// Take the advisory lock on the file at `lock_file_path`, creating the file and the
/// directory holding it when they are missing.
///
/// Both are restricted to the owning user on Unix: mode `0700` on the
/// directory, set whether or not this call made it, and mode `0600` on a lock
/// file this call creates. On Windows both take the data directory's
/// owner-scoped ACLs.
///
/// The attempt is repeated every 20 ms for up to `lock_wait_duration`. Dropping
/// the returned file releases the lock, and so does the operating system when
/// the process holding it dies.
///
/// # Errors
/// The error detail: `held_lock_detail` when another process still held the
/// lock at the deadline, else the path and the operating system error of the
/// step that failed — making the directory, making it private, opening the
/// file, or attempting the lock.
pub fn acquire_store_lock(
    lock_file_path: &Path,
    lock_wait_duration: Duration,
    held_lock_detail: &str,
) -> Result<File, String> {
    if let Some(parent_directory) = lock_file_path.parent() {
        std::fs::create_dir_all(parent_directory).map_err(|io_error| {
            format!(
                "{} could not be made: {io_error}",
                parent_directory.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent_directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|io_error| {
                    format!(
                        "{} could not be made private: {io_error}",
                        parent_directory.display()
                    )
                })?;
        }
    }
    let mut lock_file_options = File::options();
    lock_file_options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_file_options.mode(0o600);
    }
    let lock_file = lock_file_options.open(lock_file_path).map_err(|io_error| {
        format!(
            "{} could not be opened: {io_error}",
            lock_file_path.display()
        )
    })?;
    match wait_for_file_lock(&lock_file, lock_wait_duration, held_lock_detail) {
        Ok(()) => Ok(lock_file),
        Err(FileLockError::Held(held_lock_detail)) => Err(held_lock_detail),
        Err(FileLockError::Failed(io_error)) => Err(format!(
            "{} could not be locked: {io_error}",
            lock_file_path.display()
        )),
    }
}

/// Why [`wait_for_file_lock`] took no lock.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FileLockError {
    /// Another process still held the lock at the deadline. Carries the
    /// `held_lock_detail` of the call.
    #[error("{0}")]
    Held(String),
    /// The operating system refused the lock.
    #[error("{0}")]
    Failed(io::Error),
}

/// Take the exclusive advisory lock on `lock_file`, trying every 20 ms for up
/// to `lock_wait_duration`. `held_lock_detail` is the text of
/// [`FileLockError::Held`].
///
/// # Errors
/// [`FileLockError::Held`] at the deadline, and [`FileLockError::Failed`] for
/// an attempt that fails with another error than a held lock.
pub(crate) fn wait_for_file_lock(
    lock_file: &File,
    lock_wait_duration: Duration,
    held_lock_detail: &str,
) -> Result<(), FileLockError> {
    let lock_deadline = Instant::now() + lock_wait_duration;
    loop {
        match FileExt::try_lock(lock_file) {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= lock_deadline {
                    return Err(FileLockError::Held(held_lock_detail.to_string()));
                }
                std::thread::sleep(STORE_LOCK_POLL_INTERVAL_DURATION);
            }
            Err(TryLockError::Error(io_error)) => return Err(FileLockError::Failed(io_error)),
        }
    }
}

/// The saved-server store lock under `private_data_directory`, taken through
/// [`acquire_store_lock`] with `lock_wait_duration`.
///
/// # Errors
/// [`CliError::IpcUnavailable`] carrying the detail [`acquire_store_lock`]
/// reports; a lock still held at the deadline reads `Another koshi is changing
/// the saved servers. Try again.`.
fn acquire_saved_server_store_lock(
    private_data_directory: &Path,
    lock_wait_duration: Duration,
) -> Result<File, CliError> {
    acquire_store_lock(
        &resolve_server_store_lock_path(private_data_directory),
        lock_wait_duration,
        SAVED_SERVER_STORE_HELD_DETAIL,
    )
    .map_err(|error_detail| CliError::IpcUnavailable {
        detail: error_detail,
    })
}

/// A saved-server store that could not be read or written:
/// [`CliError::OutdatedKoshi`] for [`IpcError::RemoteFileFromNewerKoshi`], else
/// [`CliError::IpcUnavailable`]. Both carry the message of `ipc_error`.
fn build_saved_server_store_error(ipc_error: IpcError) -> CliError {
    let detail = ipc_error.to_string();
    match ipc_error {
        IpcError::RemoteFileFromNewerKoshi { .. } => CliError::OutdatedKoshi { detail },
        _ => CliError::IpcUnavailable { detail },
    }
}

/// The saved server that `server_selector_text` names, by its name or by one of
/// its addresses.
///
/// Example — `work` matches the record the user named `work`.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the selector matches no record or more than
/// one. [`CliError::IpcUnavailable`] when the saved-server store cannot be read.
pub fn resolve_server(server_selector_text: &str) -> Result<SavedServer, CliError> {
    find_saved_server(server_selector_text)?
        .ok_or_else(|| build_saved_server_not_found_error(server_selector_text))
}

/// The saved server that `server_selector_text` names, as [`resolve_server`]
/// states, or `None` when it matches no record.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the selector matches more than one record.
/// [`CliError::IpcUnavailable`] when the saved-server store cannot be read.
pub fn find_saved_server(server_selector_text: &str) -> Result<Option<SavedServer>, CliError> {
    let (_, saved_server_store) = load_saved_server_store()?;
    match saved_server_store.find_saved_server(server_selector_text) {
        SavedServerLookup::Saved(saved_server) => Ok(Some(saved_server.clone())),
        SavedServerLookup::Ambiguous => {
            Err(build_ambiguous_saved_server_error(server_selector_text))
        }
        SavedServerLookup::NotSaved => Ok(None),
    }
}

/// Why [`SavedServerHandle::refresh_saved_server`] found no single saved server.
/// The text names what happened.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SavedServerAtAddressError {
    /// The saved-server store holds no server at any of `server_addresses` with
    /// the known certificate fingerprint: the server was forgotten, saved under
    /// another address, or another machine is saved at its address.
    #[error(
        "the server at {server_addresses} is not saved any more: it was forgotten, saved under \
         another address, or replaced by another machine"
    )]
    NotSaved {
        /// The addresses looked up.
        server_addresses: ServerAddresses,
    },
    /// More than one server in the saved-server store holds one of
    /// `server_addresses` with the known certificate fingerprint, or with any
    /// when none is known.
    #[error("more than one saved server is at {server_addresses}")]
    SavedMoreThanOnce {
        /// The addresses looked up.
        server_addresses: ServerAddresses,
    },
    /// The saved-server store could not be read.
    #[error("the saved servers could not be read: {store_error_detail}")]
    StoreUnreadable {
        /// What reading the store reported, such as `Another koshi is changing
        /// the saved servers. Try again.`.
        store_error_detail: String,
    },
    /// A newer koshi wrote the saved-server store, in a format this build does
    /// not read.
    #[error("{store_error_detail}")]
    StoreFromNewerKoshi {
        /// The message of [`IpcError::RemoteFileFromNewerKoshi`].
        store_error_detail: String,
    },
}

/// [`SavedServerAtAddressError::StoreFromNewerKoshi`] is
/// [`CliError::OutdatedKoshi`], and every other lookup error is
/// [`CliError::Runtime`]. Both carry the message of the lookup error.
impl From<SavedServerAtAddressError> for CliError {
    fn from(lookup_error: SavedServerAtAddressError) -> Self {
        let detail = lookup_error.to_string();
        match lookup_error {
            SavedServerAtAddressError::StoreFromNewerKoshi { .. } => {
                CliError::OutdatedKoshi { detail }
            }
            _ => CliError::Runtime { detail },
        }
    }
}

/// One saved server that a terminal, a forward or a folder keeps using while
/// the user can change its record: the store that holds it, and what its record
/// held at the last look. Every clone shares that.
#[derive(Debug, Clone)]
pub struct SavedServerHandle {
    /// The private data directory the saved-server store is under.
    private_data_directory: PathBuf,
    /// What the record held when it was last found.
    known_server: Arc<Mutex<KnownServer>>,
}

/// What tells a [`SavedServerHandle`] which record is its server.
#[derive(Debug)]
struct KnownServer {
    /// The addresses of the server.
    server_addresses: ServerAddresses,
    /// The certificate fingerprint of the server, as 64 lowercase hex
    /// characters, or `None` when it is not known.
    certificate_fingerprint: Option<String>,
}

impl SavedServerHandle {
    /// The handle of the saved server at `server_addresses` that presents
    /// `certificate_fingerprint`, in the store under `private_data_directory`.
    /// Reads no file.
    #[must_use]
    pub fn from_store_directory(
        private_data_directory: PathBuf,
        server_addresses: ServerAddresses,
        certificate_fingerprint: Option<String>,
    ) -> SavedServerHandle {
        SavedServerHandle {
            private_data_directory,
            known_server: Arc::new(Mutex::new(KnownServer {
                server_addresses,
                certificate_fingerprint,
            })),
        }
    }

    /// The handle [`from_store_directory`](Self::from_store_directory) gives for
    /// the store of this machine's user. Reads no file.
    ///
    /// # Errors
    /// [`CliError::IpcUnavailable`] when the machine has no data directory.
    pub fn from_user_store(
        server_addresses: ServerAddresses,
        certificate_fingerprint: Option<String>,
    ) -> Result<Self, CliError> {
        Ok(SavedServerHandle::from_store_directory(
            resolve_private_data_directory()?,
            server_addresses,
            certificate_fingerprint,
        ))
    }

    /// The lock on what the record held when it was last found.
    fn lock_known_server(&self) -> MutexGuard<'_, KnownServer> {
        self.known_server
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    /// The addresses the record held when it was last found.
    #[must_use]
    pub fn list_known_addresses(&self) -> ServerAddresses {
        self.lock_known_server().server_addresses.clone()
    }

    /// The certificate fingerprint the record held when it was last found, or
    /// `None` when it is not known.
    #[must_use]
    pub fn find_known_certificate_fingerprint(&self) -> Option<String> {
        self.lock_known_server().certificate_fingerprint.clone()
    }

    /// The server the store holds now at one of the known addresses, read as
    /// [`load_saved_server_store_from_directory`] reads it. While a certificate
    /// fingerprint is known, only a server that holds it is found. While none is
    /// known, a server is found by its address alone, and one with no fingerprint
    /// is found among several. The addresses and the fingerprint of the server
    /// become the known ones.
    ///
    /// One call at a time reads the store: a call on any clone waits for the one
    /// ahead of it, then reads the store as it is after that. The known
    /// addresses are the ones of the latest read.
    ///
    /// Example — `desk` was at `192.0.2.20:7654`. The user adds
    /// `100.101.102.103:7654`, and one call later removes `192.0.2.20:7654`. The
    /// next call finds `desk` at `100.101.102.103:7654`. Once `desk` is
    /// forgotten, a call gives [`SavedServerAtAddressError::NotSaved`], also
    /// when another machine is saved at `100.101.102.103:7654` then.
    ///
    /// # Errors
    /// [`SavedServerAtAddressError::NotSaved`] when no saved server holds a
    /// known address and the known fingerprint,
    /// [`SavedServerAtAddressError::SavedMoreThanOnce`] when more than one does,
    /// and when more than one holds a known address while no fingerprint is known
    /// and not exactly one of them holds none,
    /// [`SavedServerAtAddressError::StoreFromNewerKoshi`] when a
    /// newer koshi wrote the store, and
    /// [`SavedServerAtAddressError::StoreUnreadable`] carrying the reason when
    /// the store cannot be read otherwise. The known addresses
    /// stay as they were.
    pub fn refresh_saved_server(&self) -> Result<SavedServer, SavedServerAtAddressError> {
        let mut known_server = self.lock_known_server();
        let saved_server_store =
            load_saved_server_store_from_directory(&self.private_data_directory)?;
        let mut servers_at_known_addresses = saved_server_store.saved_servers;
        servers_at_known_addresses.retain(|saved_server| {
            let has_known_fingerprint = known_server.certificate_fingerprint.is_none()
                || saved_server.certificate_fingerprint == known_server.certificate_fingerprint;
            has_known_fingerprint
                && saved_server
                    .server_addresses
                    .has_address_in_common(&known_server.server_addresses)
        });
        if servers_at_known_addresses.is_empty() {
            return Err(SavedServerAtAddressError::NotSaved {
                server_addresses: known_server.server_addresses.clone(),
            });
        }
        if servers_at_known_addresses.len() > 1 && known_server.certificate_fingerprint.is_none() {
            servers_at_known_addresses
                .retain(|saved_server| saved_server.certificate_fingerprint.is_none());
        }
        let [saved_server] = servers_at_known_addresses.as_slice() else {
            return Err(SavedServerAtAddressError::SavedMoreThanOnce {
                server_addresses: known_server.server_addresses.clone(),
            });
        };
        known_server
            .server_addresses
            .clone_from(&saved_server.server_addresses);
        known_server
            .certificate_fingerprint
            .clone_from(&saved_server.certificate_fingerprint);
        Ok(saved_server.clone())
    }

    /// The word that names the server in a file name or a request
    /// ([`SavedServer::get_server_reference`]): its name, else its first
    /// address, as [`refresh_saved_server`](Self::refresh_saved_server) finds it
    /// in the store now. The first known address when that finds no server.
    #[must_use]
    pub fn refresh_server_reference(&self) -> String {
        match self.refresh_saved_server() {
            Ok(saved_server) => saved_server.get_server_reference().to_string(),
            Err(_) => self.list_known_addresses().get_first_address().to_string(),
        }
    }

    /// The addresses to dial, in dial order: the ones
    /// [`refresh_saved_server`](Self::refresh_saved_server) finds in the store
    /// now ([`SavedServer::list_addresses_in_dial_order`]), or the known ones
    /// when that finds no server.
    #[must_use]
    pub fn refresh_dial_addresses(&self) -> Vec<String> {
        match self.refresh_saved_server() {
            Ok(saved_server) => saved_server.list_addresses_in_dial_order(),
            Err(lookup_error) => {
                tracing::debug!(%lookup_error, "dialling the addresses known before");
                self.list_known_addresses().into()
            }
        }
    }

    /// Save `reached_address`, where a dial of `dial_addresses` was admitted, as
    /// the address the next dial of the server starts with. The store is left
    /// alone when `reached_address` is the first of `dial_addresses`, when no
    /// saved server holds it with the known certificate fingerprint, and when
    /// another koshi holds the store's lock.
    ///
    /// Example — `desk` is at `192.0.2.20:7654` and `100.101.102.103:7654`, and
    /// a forward opens on the second one. The next dial starts with
    /// `100.101.102.103:7654`.
    pub fn save_reached_address(&self, dial_addresses: &[String], reached_address: &str) {
        if dial_addresses[0] == reached_address {
            return;
        }
        if let Some(certificate_fingerprint) = self.find_known_certificate_fingerprint() {
            update_store_without_waiting(&self.private_data_directory, |saved_server_store| {
                saved_server_store.mark_server_used(
                    &certificate_fingerprint,
                    reached_address,
                    SystemTime::now(),
                );
            });
        }
    }
}

/// The refusal of `server_reference`, a word typed to name a saved server,
/// that no saved server answers to. A word that is 64 lowercase hex
/// characters once its surrounding whitespace is trimmed, the shape of a
/// secret, is not repeated.
///
/// Example — `work` gives ``No saved server is named work. Run `koshi remote
/// list`. ``, and `192.0.2.20:7654` gives ``192.0.2.20:7654 is not saved. Run
/// `koshi invite` on that machine, then `koshi join --invite` on this one.``.
#[must_use]
pub fn build_saved_server_not_found_error(server_reference: &str) -> CliError {
    let detail = if is_server_address(server_reference) {
        format!(
            "{server_reference} is not saved. Run `koshi invite` on that machine, then `koshi join --invite` on this one."
        )
    } else if is_secret_shaped(server_reference) {
        "No saved server is named by the 64 hex characters given, the shape of a secret, and a secret is never given here. Run `koshi remote list`."
            .to_string()
    } else {
        format!("No saved server is named {server_reference}. Run `koshi remote list`.")
    };
    CliError::InvalidArgs { detail }
}

/// The refusal of `server_reference`, a word typed to name a saved server,
/// that more than one saved server answers to. A word that is 64 lowercase
/// hex characters once its surrounding whitespace is trimmed, the shape of a
/// secret, is not repeated.
///
/// Example — `192.0.2.20:7654` gives ``More than one saved server answers to
/// 192.0.2.20:7654. Run `koshi remote list` and name the one you mean.``.
#[must_use]
pub fn build_ambiguous_saved_server_error(server_reference: &str) -> CliError {
    let server_words = if is_secret_shaped(server_reference) {
        "the 64 hex characters given"
    } else {
        server_reference
    };
    CliError::InvalidArgs {
        detail: format!(
            "More than one saved server answers to {server_words}. Run `koshi remote list` and name the one you mean."
        ),
    }
}

/// Whether the selector has the `host:port` shape: a host before the last colon, and
/// a port of decimal digits after it.
///
/// A host holding a colon of its own must be bracketed: a bare IPv6 literal is
/// not an address. The port is digits alone: no sign and no spaces.
///
/// Example — `laptop.local:7654` and `[::1]:22` are addresses; `work`,
/// `laptop.local`, `laptop.local:door`, `2001:db8::1` and `desk.local:+7654` are
/// not.
#[must_use]
pub fn is_server_address(server_selector_text: &str) -> bool {
    let Some((host_text, port_text)) = server_selector_text.rsplit_once(':') else {
        return false;
    };
    if host_text.is_empty() || port_text.is_empty() {
        return false;
    }
    let is_host_shaped =
        !host_text.contains(':') || (host_text.starts_with('[') && host_text.ends_with(']'));
    is_host_shaped
        && port_text
            .bytes()
            .all(|port_byte| port_byte.is_ascii_digit())
        && port_text.parse::<u16>().is_ok()
}

/// Refuse a saved name that is empty, that has the shape of a secret, that
/// holds a character [`is_refused_character`] names, or that has the
/// `host:port` shape. The refusal of a refused character does not repeat the
/// name.
///
/// A name has the shape of a secret when it is 64 lowercase hex characters
/// once its surrounding whitespace is trimmed. Its refusal does not repeat it.
///
/// # Errors
/// [`CliError::InvalidArgs`] naming the shape, and for an empty name.
pub fn validate_saved_server_name(saved_server_name: &str) -> Result<(), CliError> {
    if saved_server_name.is_empty() {
        return Err(CliError::InvalidArgs {
            detail: "a saved name must not be empty. Pick a plain name.".to_string(),
        });
    }
    if is_secret_shaped(saved_server_name) {
        return Err(CliError::InvalidArgs {
            detail: "a saved name must not be 64 hex characters, the shape of a secret. Pick a \
                     plain name."
                .to_string(),
        });
    }
    if saved_server_name.chars().any(is_refused_character) {
        return Err(CliError::InvalidArgs {
            detail: "a saved name must not hold a control character or an invisible \
                     formatting character. Pick a plain name."
                .to_string(),
        });
    }
    if is_server_address(saved_server_name) {
        return Err(CliError::InvalidArgs {
            detail: format!(
                "{saved_server_name} is the shape of an address, and a saved name must not be: \
                 a lookup would take it for the server listening there. Pick a plain name."
            ),
        });
    }
    Ok(())
}

/// Whether `hex_text` is 64 lowercase hex characters: 32 bytes written as
/// [`format_hex`](koshi_ipc::bytes::format_hex) writes them, the shape of a
/// secret and of a certificate fingerprint.
///
/// Example — 64 `a` characters are; 64 `A` characters, 63 `a` characters,
/// and 64 `g` characters are not.
fn is_32_byte_lowercase_hex(hex_text: &str) -> bool {
    hex_text.len() == 64
        && hex_text
            .bytes()
            .all(|hex_byte| matches!(hex_byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `typed_text` has the shape of a secret: 64 lowercase hex
/// characters once its surrounding whitespace is trimmed.
///
/// Example — 64 `a` characters, alone or with a space before them or a line
/// break after them, are; 64 `A` characters and 64 `a` characters followed by
/// ` b` are not.
fn is_secret_shaped(typed_text: &str) -> bool {
    is_32_byte_lowercase_hex(typed_text.trim())
}

/// The most bytes of standard input that [`read_piped_invite_code`] reads:
/// 64 KiB. The longest invite code is under 8 KiB.
const MAX_PIPED_CODE_BYTE_COUNT: u64 = 64 * 1024;

/// Print `prompt` on standard error, then read an invite code from the terminal
/// without printing what is typed.
///
/// A code can come over several lines, as a program that breaks long lines
/// copies it. After each line that does not finish a code, one line on standard
/// error asks for the rest of it or for the whole code again. A line that starts
/// a code again drops what came before it. The terminal is in raw mode from
/// before the prompt is printed until the code is read. A terminal that cannot be
/// put in raw mode echoes the lines.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before a whole code. [`CliError::Runtime`] when the entry was
/// interrupted with `0x03`, and for a code of another format.
pub fn prompt_invite_code(prompt: &str) -> Result<InviteCode, CliError> {
    let is_raw_mode_on = crossterm::terminal::enable_raw_mode().is_ok();
    #[cfg(unix)]
    let mut hidden_input = io::stdin();
    #[cfg(windows)]
    let mut hidden_input = ConsoleKeyReader::from_standard_input();
    eprint!("{prompt}");
    let code_reading = read_invite_code_lines(
        || {
            if is_raw_mode_on {
                read_hidden_terminal_line(&mut hidden_input).map_err(build_prompt_error)
            } else {
                read_terminal_line()
            }
        },
        |question| eprint!("\r\n{question}"),
    );
    if is_raw_mode_on {
        let _ = crossterm::terminal::disable_raw_mode();
        eprintln!();
    }
    code_reading
}

/// Read lines with `read_line` until they hold one whole invite code. Each line
/// that does not finish a code calls `ask_for_rest` with the next question.
///
/// Example — `koshi-invite/1:AAAA` then `BBBB` is read as the code
/// `koshi-invite/1:AAAABBBB`.
fn read_invite_code_lines(
    mut read_line: impl FnMut() -> Result<String, CliError>,
    mut ask_for_rest: impl FnMut(&str),
) -> Result<InviteCode, CliError> {
    let mut code_text = String::new();
    loop {
        code_text.extend(
            read_line()?
                .chars()
                .filter(|character| !character.is_whitespace()),
        );
        if let Some(code_start) = code_text.rfind(INVITE_CODE_PREFIX) {
            code_text.drain(..code_start);
        }
        match parse_invite_code(&code_text) {
            Err(InviteCodeError::NotWhole) => ask_for_rest(
                "This is not a whole koshi invite code. Paste the rest of it, or the whole code \
                 again: ",
            ),
            code_reading => return code_reading.map_err(build_invite_code_error),
        }
    }
}

/// Read an invite code from all of `input_reader`, at most
/// 64 KiB of it.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `input_reader` could not be read.
/// [`CliError::Runtime`] when it holds no whole code of the format this build
/// reads.
pub fn read_piped_invite_code(input_reader: impl Read) -> Result<InviteCode, CliError> {
    let mut input_bytes = Vec::new();
    input_reader
        .take(MAX_PIPED_CODE_BYTE_COUNT)
        .read_to_end(&mut input_bytes)
        .map_err(build_prompt_error)?;
    parse_invite_code(&String::from_utf8_lossy(&input_bytes)).map_err(build_invite_code_error)
}

/// An invite code that this build does not read.
fn build_invite_code_error(invite_code_error: InviteCodeError) -> CliError {
    CliError::Runtime {
        detail: invite_code_error.to_string(),
    }
}

/// Print `prompt` on standard error, then read one line from the terminal,
/// which the terminal echoes, without its line ending. Every other character
/// stays: a space and Enter give `" "`. The answer can be empty.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before a line arrived.
pub fn prompt_line(prompt: &str) -> Result<String, CliError> {
    eprint!("{prompt}");
    Ok(read_terminal_line()?
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

/// Read one line from standard input, as the terminal echoes it.
///
/// # Errors
/// [`CliError::InvalidArgs`] when standard input could not be read, and when
/// it ended before a line arrived.
fn read_terminal_line() -> Result<String, CliError> {
    let mut entered_line = String::new();
    match io::stdin()
        .read_line(&mut entered_line)
        .map_err(build_prompt_error)?
    {
        0 => Err(build_input_ended_error()),
        _ => Ok(entered_line),
    }
}

/// Read from the input reader until the Enter key, with none of it printed.
///
/// Ends at `\r`, `\n` or `0x04`. Backspace — `0x7f` or `0x08` — removes the
/// last byte. `0x03` is [`io::ErrorKind::Interrupted`]. End of stream ends the
/// entry where it stands, and is [`io::ErrorKind::UnexpectedEof`] when nothing
/// was typed. Invalid UTF-8 is replaced.
fn read_hidden_terminal_line(input_reader: &mut impl Read) -> io::Result<String> {
    let mut entered_bytes: Vec<u8> = Vec::new();
    let mut input_byte_buffer = [0u8; 1];
    loop {
        if input_reader.read(&mut input_byte_buffer)? == 0 {
            if entered_bytes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the entry ended",
                ));
            }
            break;
        }
        match input_byte_buffer[0] {
            b'\r' | b'\n' | 0x04 => break,
            0x03 => return Err(io::ErrorKind::Interrupted.into()),
            0x7f | 0x08 => {
                entered_bytes.pop();
            }
            entered_byte => entered_bytes.push(entered_byte),
        }
    }
    Ok(String::from_utf8_lossy(&entered_bytes).into_owned())
}

/// A terminal that could not be printed to or read from, or
/// [`CliError::Runtime`] for an entry that `0x03` interrupted.
fn build_prompt_error(io_error: io::Error) -> CliError {
    if io_error.kind() == io::ErrorKind::Interrupted {
        return CliError::Runtime {
            detail: "Stopped. Nothing was saved.".to_string(),
        };
    }
    CliError::InvalidArgs {
        detail: format!("the answer could not be read: {io_error}"),
    }
}

/// Input that ended before the answer arrived.
fn build_input_ended_error() -> CliError {
    CliError::InvalidArgs {
        detail: "the input ended before the answer arrived".to_string(),
    }
}

/// Open a connection to the first of `server_addresses` that presents the
/// expected certificate, and present `connection_token` there.
///
/// `server_addresses` holds at least one `host:port`. They are dialled in that
/// order, each one 250 ms or less after the one before it, or at once when a
/// dial fails ([`koshi_ipc::tls::connect_first_tls_stream`]).
/// `connection_token` goes to one address alone.
///
/// `saved_server_label` is the name, else the first address, of the saved server
/// whose secret `connection_token` is.
///
/// `expected_certificate_fingerprint` is the fingerprint the server's
/// certificate must have. An address presenting another certificate is refused
/// before `connection_token` is sent, and the refusal names `koshi remote forget
/// <saved_server_label>` as the first step.
///
/// `request_frame`, when given, is written right after `connection_token`, before
/// the server's answer to it.
///
/// `dial_timeout` bounds the name lookups, the dials of every address and the
/// secret exchange together. `reply_timeout` bounds the reply after the
/// connection opens when it is `Some`.
///
/// `transfer_stop`, when given, keeps a handle on the connection's socket
/// from the moment the TLS handshake ends
/// ([`TransferStop::register_attempt_socket`]).
///
/// `report_tls_handshake_done` runs once the TLS handshake ends and the
/// certificate passed the check, before `connection_token` is sent.
///
/// # Errors
/// [`DialError::Unreachable`] when the connection could not be opened, when the
/// exchange ran out of time, and for a refusal that a later dial may not get
/// ([`remote_wire::is_retryable_refusal`]). [`DialError::Refused`] when every address
/// presented a certificate that is not the expected one, the server did not
/// admit the secret, the remote protocol version it settled on is one this
/// build does not speak, or it answered something else.
#[allow(clippy::too_many_arguments)]
pub fn connect_remote_server(
    server_addresses: &[String],
    connection_token: &ConnectionToken,
    saved_server_label: &str,
    expected_certificate_fingerprint: &str,
    request_frame: Option<&RemoteClientFrame>,
    dial_timeout: Duration,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    report_tls_handshake_done: impl FnOnce(),
) -> Result<RemoteLink, DialError> {
    let remote_hello = RemoteClientFrame::Hello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        minimum_protocol_version: MIN_PROTOCOL_VERSION,
        maximum_protocol_version: PROTOCOL_VERSION,
        connection_token: connection_token.clone(),
    };
    let opened_connection = remote_wire::open_remote_connection_with_request(
        server_addresses,
        expected_certificate_fingerprint,
        &remote_hello,
        request_frame,
        dial_timeout,
        reply_timeout,
        transfer_stop,
        report_tls_handshake_done,
    )
    .map_err(|ipc_error| classify_dial_failure(ipc_error, saved_server_label))?;
    let access_term = parse_remote_welcome(
        &opened_connection.reached_address,
        &opened_connection.opening_answer,
    )?;
    Ok(RemoteLink {
        frame_reader: opened_connection.frame_reader,
        frame_writer: opened_connection.frame_writer,
        server_address: opened_connection.reached_address,
        local_address: opened_connection.local_address,
        access_term,
    })
}

/// How one dial's transport failure classifies. A request sent with the Hello
/// that got no answer is [`DialError::Refused`] carrying
/// [`CliError::RemoteRequestUnanswered`]. A certificate that is not the
/// expected one, at every address dialled, is [`DialError::Refused`] carrying
/// [`CliError::ServerCertificateMismatch`]. Every
/// other transport failure is [`DialError::Unreachable`], a dial where one
/// address presented another certificate and one did not answer included.
///
/// The message is [`IpcError::render_sanitized_message`]'s. A message about another
/// certificate names `saved_server_label` as the saved server to forget.
fn classify_dial_failure(ipc_error: IpcError, saved_server_label: &str) -> DialError {
    match ipc_error {
        IpcError::RequestUnanswered { request_failure } => {
            DialError::Refused(CliError::RemoteRequestUnanswered {
                server_label: saved_server_label.to_string(),
                detail: request_failure.render_sanitized_message(),
            })
        }
        IpcError::CertificateMismatch {
            server_address,
            expected_certificate_fingerprint,
            presented_certificate_fingerprint,
            ..
        } => DialError::Refused(CliError::ServerCertificateMismatch {
            detail: IpcError::CertificateMismatch {
                server_address,
                expected_certificate_fingerprint,
                presented_certificate_fingerprint,
                saved_server_label: Some(saved_server_label.to_string()),
            }
            .render_sanitized_message(),
        }),
        IpcError::NoServerAddressAnswered {
            address_failures, ..
        } => {
            let is_every_certificate_refused = address_failures.iter().all(|address_failure| {
                matches!(
                    address_failure.address_error,
                    IpcError::CertificateMismatch { .. }
                )
            });
            let dial_failure = IpcError::NoServerAddressAnswered {
                server_label: Some(saved_server_label.to_string()),
                address_failures,
            };
            if is_every_certificate_refused {
                DialError::Refused(CliError::ServerCertificateMismatch {
                    detail: dial_failure.render_sanitized_message(),
                })
            } else {
                DialError::Unreachable(build_ipc_unavailable_error(dial_failure))
            }
        }
        _ => DialError::Unreachable(build_ipc_unavailable_error(ipc_error)),
    }
}

/// The `access_term` of `remote_server_frame` when it is a `Welcome` carrying a
/// remote protocol version between [`MIN_REMOTE_PROTOCOL_VERSION`] and
/// [`REMOTE_PROTOCOL_VERSION`], else the [`DialError`] to report:
/// [`DialError::Unreachable`] for a refusal that a later dial may not get
/// ([`remote_wire::is_retryable_refusal`]), and [`DialError::Refused`] for every
/// other frame.
///
/// A `Refused` frame carrying
/// [`REMOTE_REFUSED`](koshi_ipc::remote_wire::REMOTE_REFUSED) gives a refusal
/// that names these causes, in this order, and the steps for them:
///
/// - The token expired, was revoked, or was never granted on that machine:
///   `koshi invite --list` there shows when each grant expires or was revoked.
///   Run `koshi invite` there, then `koshi join --invite` on this machine.
/// - Only when the frame carries no `remote_protocol_version`: that machine
///   runs koshi 0.3.0 or 0.4.0, which cannot read this koshi's request.
///   Update koshi there.
///
/// A `Refused` frame carrying `server_remote_protocol_versions` gives the
/// refusal that names `server_address`, this build's version, and the step:
/// update the older machine.
///
/// A `Refused` frame from a server that writes no
/// `server_remote_protocol_versions` and whose message starts with
/// `the caller speaks remote protocol versions ` gives a refusal that names
/// `server_address`, this build's version, and the same step.
///
/// Any other refusal message is the server's own sentence, filtered by
/// [`sanitize_reported_text`], with `server_address` after it.
///
/// A `Refused` frame carrying `REMOTE_REFUSED` gives [`CliError::AccessRefused`].
/// The refusal of a server that runs a newer release carries
/// [`CliError::OutdatedKoshi`], and of one that runs an older release
/// [`CliError::OutdatedServer`]. Every other refusal built here carries
/// [`CliError::Runtime`].
///
/// Example — a `Refused` frame carrying `"the session is gone"` from
/// `desk.local:7654` reads `"the session is gone (server desk.local:7654)"`.
/// A frame carrying `"\u{1b}[2Jgone"` reads `"[2Jgone (server desk.local:7654)"`.
fn parse_remote_welcome(
    server_address: &str,
    remote_server_frame: &RemoteServerFrame,
) -> Result<Option<AccessTerm>, DialError> {
    match remote_server_frame {
        RemoteServerFrame::Welcome {
            remote_protocol_version,
            access_term,
        } if (MIN_REMOTE_PROTOCOL_VERSION..=REMOTE_PROTOCOL_VERSION)
            .contains(remote_protocol_version) =>
        {
            Ok(*access_term)
        }
        RemoteServerFrame::Welcome {
            remote_protocol_version,
            ..
        } => Err(DialError::Refused(CliError::Runtime {
            detail: format!(
                "server {server_address} settled on remote protocol version \
                 {remote_protocol_version}, which this koshi does not speak: it speaks \
                 {MIN_REMOTE_PROTOCOL_VERSION} to {REMOTE_PROTOCOL_VERSION}"
            ),
        })),
        RemoteServerFrame::Refused {
            message: refusal_message,
            remote_protocol_version,
            ..
        } if refusal_message == remote_wire::REMOTE_REFUSED => {
            let (refusal_causes, previous_release_step) = match remote_protocol_version {
                Some(_) => (
                    "the token expired, was revoked, or was never granted on that machine",
                    "",
                ),
                None => (
                    "the token expired, was revoked, or was never granted on that machine, or \
                     that machine runs koshi 0.3.0 or 0.4.0, which cannot read this koshi's request",
                    ". if that machine runs koshi 0.3.0 or 0.4.0, update koshi there",
                ),
            };
            Err(DialError::Refused(CliError::AccessRefused {
                detail: format!(
                    "the server {server_address} did not admit the connection: {refusal_causes}. \
                     `koshi invite --list` on that machine shows when each grant expires or was \
                     revoked. to get access again, run `koshi invite` there, then `koshi join --invite` \
                     on this machine{previous_release_step}"
                ),
            }))
        }
        RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        } if remote_wire::is_retryable_refusal(refusal_message) => {
            Err(DialError::Unreachable(CliError::Runtime {
                detail: format!("{refusal_message} (server {server_address})"),
            }))
        }
        RemoteServerFrame::Refused {
            server_remote_protocol_versions: Some((_, server_maximum_remote_version)),
            ..
        } if *server_maximum_remote_version < MIN_REMOTE_PROTOCOL_VERSION => {
            Err(DialError::Refused(CliError::OutdatedServer {
                detail: format!(
                    "the koshi on {server_address} runs an older release than this koshi {}, so \
                     the two cannot connect. update koshi on {server_address} to {}",
                    env!("CARGO_PKG_VERSION"),
                    env!("CARGO_PKG_VERSION"),
                ),
            }))
        }
        RemoteServerFrame::Refused {
            server_remote_protocol_versions: Some((server_minimum_remote_version, _)),
            ..
        } if *server_minimum_remote_version > REMOTE_PROTOCOL_VERSION => {
            Err(DialError::Refused(CliError::OutdatedKoshi {
                detail: format!(
                    "the koshi on {server_address} runs a newer release than this koshi {}, so \
                     the two cannot connect. update koshi on this machine to the release \
                     {server_address} runs",
                    env!("CARGO_PKG_VERSION"),
                ),
            }))
        }
        RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        } if refusal_message.starts_with("the caller speaks remote protocol versions ") => {
            Err(DialError::Refused(CliError::OutdatedServer {
                detail: format!(
                    "the koshi on {server_address} runs an older release than this koshi {}, so \
                     the two cannot connect. update koshi on {server_address} to {}",
                    env!("CARGO_PKG_VERSION"),
                    env!("CARGO_PKG_VERSION"),
                ),
            }))
        }
        RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        } => Err(DialError::Refused(CliError::Runtime {
            detail: format!(
                "{} (server {server_address})",
                sanitize_reported_text(refusal_message.as_str())
            ),
        })),
        unexpected_frame => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(
                server_address,
                unexpected_frame.get_wire_name(),
            ),
        })),
    }
}

/// The error of a server at `server_address` whose `opening_answer` refuses a
/// forward connection or a file service connection, when every such dial with
/// the same secret and the same two releases gets that answer. `None` for every
/// other answer.
///
/// - A `Refused` frame carrying [`remote_wire::REMOTE_REFUSED`] and no
///   `remote_protocol_version` gives [`CliError::OutdatedServer`]: `the koshi
///   on desk:7654 cannot read this request: it runs an older release than this
///   koshi 0.8.0. update koshi on desk:7654`.
/// - One carrying [`remote_wire::REMOTE_REFUSED`] and a
///   `remote_protocol_version` gives [`CliError::AccessRefused`], which names
///   what can be wrong with the token, a token of one session among them, and
///   the commands that give a new one.
/// - One that names the versions of another release gives the
///   [`CliError::OutdatedServer`] or [`CliError::OutdatedKoshi`] of
///   [`parse_remote_welcome`].
pub(crate) fn find_lasting_refusal(
    server_address: &str,
    opening_answer: &RemoteServerFrame,
) -> Option<CliError> {
    match opening_answer {
        RemoteServerFrame::Refused {
            message,
            remote_protocol_version: None,
            ..
        } if message == remote_wire::REMOTE_REFUSED => Some(CliError::OutdatedServer {
            detail: format!(
                "the koshi on {server_address} cannot read this request: it runs an older release \
                 than this koshi {}. update koshi on {server_address}",
                env!("CARGO_PKG_VERSION")
            ),
        }),
        RemoteServerFrame::Refused { message, .. } if message == remote_wire::REMOTE_REFUSED => {
            Some(CliError::AccessRefused {
                detail: format!(
                    "the server {server_address} did not admit the connection: the token expired, \
                     was revoked, was never granted on that machine, or opens one session only. \
                     `koshi invite --list` on that machine shows when each grant expires or was \
                     revoked. for access to the whole machine, run `koshi invite` there, then \
                     `koshi join --invite` on this machine"
                ),
            })
        }
        _ => match parse_remote_welcome(server_address, opening_answer) {
            Err(DialError::Refused(
                release_refusal
                @ (CliError::OutdatedServer { .. } | CliError::OutdatedKoshi { .. }),
            )) => Some(release_refusal),
            _ => None,
        },
    }
}

/// Open a connection to `saved_server`, and stamp its record with the time and
/// the address the connection opened on, and with the end of its access.
///
/// The connection presents the secret the record holds and expects the
/// fingerprint the record holds. A join that is pending in the record is
/// finished first ([`prepare_saved_server`]). A record holding no fingerprint is
/// refused, and nothing is dialled. A store that will not take the stamp leaves a
/// log line and the connection stands.
///
/// `reply_timeout` and `transfer_stop` are passed straight to
/// [`connect_remote_server`].
///
/// `dial_progress_line`, when given, draws [`DialStage::Connecting`] with the
/// server's saved name, else its first address, right before the dial, and
/// [`DialStage::Authenticating`] once the TLS handshake ends.
///
/// The saved record comes back alongside the connection.
///
/// # Errors
/// Whatever [`prepare_saved_server`] and [`connect_remote_server`] report.
/// [`DialError::Refused`] carrying [`CliError::InvalidArgs`] when the record
/// holds no fingerprint.
pub fn connect_saved_server(
    saved_server: &SavedServer,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    dial_progress_line: Option<&mut ProgressLine>,
) -> Result<(RemoteLink, SavedServer), DialError> {
    connect_saved_server_with_request(
        saved_server,
        None,
        reply_timeout,
        transfer_stop,
        dial_progress_line,
    )
}

/// Open a connection as [`connect_saved_server`] does, and write
/// `request_frame`, when given, right after the Hello.
///
/// # Errors
/// What [`connect_saved_server`] reports.
fn connect_saved_server_with_request(
    saved_server: &SavedServer,
    request_frame: Option<&RemoteClientFrame>,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    mut dial_progress_line: Option<&mut ProgressLine>,
) -> Result<(RemoteLink, SavedServer), DialError> {
    if let Some(dial_progress_line) = dial_progress_line.as_deref_mut() {
        dial_progress_line.show_text(&format_dial_stage_text(DialStage::Connecting {
            server_label: &format_saved_server_label(saved_server),
        }));
    }
    let mut saved_server = prepare_saved_server(saved_server, None)?;
    let Some(saved_certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref()
    else {
        return Err(DialError::Refused(build_missing_fingerprint_error(
            &format_saved_server_label(&saved_server),
        )));
    };
    let remote_link = connect_remote_server(
        &saved_server.list_addresses_in_dial_order(),
        &saved_server.connection_token,
        &format_saved_server_label(&saved_server),
        saved_certificate_fingerprint,
        request_frame,
        DIAL_TIMEOUT_DURATION,
        reply_timeout,
        transfer_stop,
        || show_authenticating_stage(dial_progress_line),
    )?;
    let connection_opened_at = SystemTime::now();
    let access_end = AccessEnd::from_access_term(remote_link.access_term, connection_opened_at);
    let store_update_result = update_saved_server_store(|saved_server_store| {
        if let Some(certificate_fingerprint) = &saved_server.certificate_fingerprint {
            saved_server_store.mark_server_used(
                certificate_fingerprint,
                &remote_link.server_address,
                connection_opened_at,
            );
        }
        saved_server_store.set_access_end(&saved_server.connection_token, access_end);
        Ok(())
    });
    if let Err(store_update_error) = store_update_result {
        tracing::warn!(%store_update_error, "the record was not updated");
    }
    saved_server.last_used_at = Some(connection_opened_at);
    saved_server.last_reached_address = Some(remote_link.server_address.clone());
    saved_server.access_end = Some(access_end);
    Ok((remote_link, saved_server))
}

/// Draw [`DialStage::Authenticating`] on `dial_progress_line` when it is
/// given.
fn show_authenticating_stage(dial_progress_line: Option<&mut ProgressLine>) {
    if let Some(dial_progress_line) = dial_progress_line {
        dial_progress_line.show_text(&format_dial_stage_text(DialStage::Authenticating));
    }
}

/// The sessions this connection's secret reaches, in the order the server
/// holds them, each name carrying the bytes the server sent.
///
/// # Errors
/// [`DialError::Unreachable`] carrying [`CliError::IpcUnavailable`] when the
/// request could not be written or the answer could not be read.
/// [`DialError::Refused`] carrying [`CliError::Runtime`] when the server
/// refused the request, with the server's own sentence filtered by
/// [`sanitize_reported_text`], and carrying [`CliError::IpcUnavailable`]
/// when the server answered something else.
pub fn list_remote_sessions(
    remote_link: &mut RemoteLink,
) -> Result<RemoteSessionListing, DialError> {
    remote_link
        .frame_writer
        .send(&RemoteClientFrame::List)
        .map_err(build_listing_link_failure)?;
    read_session_listing(&mut remote_link.frame_reader)
}

/// The failure of a listing whose frame was not written or not read.
fn build_listing_link_failure(ipc_error: IpcError) -> DialError {
    DialError::Unreachable(build_ipc_unavailable_error(ipc_error))
}

/// The sessions the secret of `saved_server` reaches, as
/// [`list_remote_sessions`] gives them, asked for on a new connection. The Hello
/// and the listing request go out back to back.
///
/// # Errors
/// What [`connect_saved_server`] and [`list_remote_sessions`] report.
pub fn list_saved_server_sessions(
    saved_server: &SavedServer,
) -> Result<RemoteSessionListing, CliError> {
    let (mut remote_link, _) = connect_saved_server_with_request(
        saved_server,
        Some(&RemoteClientFrame::List),
        Some(REPLY_TIMEOUT_DURATION),
        None,
        None,
    )
    .map_err(|dial_error| build_lost_read_error(dial_error.into()))?;
    Ok(read_session_listing(&mut remote_link.frame_reader)?)
}

/// The sessions of the listing that `frame_reader` gives next.
///
/// # Errors
/// What [`list_remote_sessions`] reports for the answer.
fn read_session_listing(frame_reader: &mut FrameReader) -> Result<RemoteSessionListing, DialError> {
    match frame_reader
        .recv::<RemoteServerFrame>()
        .map_err(build_listing_link_failure)?
    {
        RemoteServerFrame::Sessions(remote_session_listing) => Ok(remote_session_listing),
        RemoteServerFrame::Refused { message, .. } => Err(DialError::Refused(CliError::Runtime {
            detail: sanitize_reported_text(&message),
        })),
        unexpected_frame => Err(DialError::Refused(CliError::IpcUnavailable {
            detail: format_unexpected_remote_answer("the server", unexpected_frame.get_wire_name()),
        })),
    }
}

/// What one saved server answered to [`read_saved_server_overview`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedServerOverview {
    /// The sessions the secret reaches that described themselves, with their
    /// texts filtered by [`sanitize_reported_text`].
    pub session_overviews: Vec<SessionOverview>,
    /// How many sessions the secret reaches run and did not describe
    /// themselves.
    pub unanswered_session_count: usize,
    /// Whether the secret reaches every session of the user who gave it, which
    /// lets its holder start one.
    pub has_whole_machine_grant: bool,
}

/// The sessions, tabs and panes that the secret of `saved_server` reaches, read
/// on one new connection. The Hello, the listing request and the description
/// request go out without waiting for an answer between the last two. Asks the
/// person nothing and writes no file.
///
/// Each connect, read and write waits at most `time_limit`, and
/// `transfer_stop` ends the dial and the read at once.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the record holds no certificate
/// fingerprint. Otherwise what [`connect_remote_server`] and
/// [`list_remote_sessions`] report, and [`CliError::RemoteRequestFailed`] or
/// [`CliError::IpcUnavailable`] for a description the server did not give.
pub fn read_saved_server_overview(
    saved_server: &SavedServer,
    time_limit: Duration,
    transfer_stop: &TransferStop,
) -> Result<SavedServerOverview, CliError> {
    let server_label = format_saved_server_label(saved_server);
    let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref() else {
        return Err(build_missing_fingerprint_error(&server_label));
    };
    let mut remote_link = connect_remote_server(
        &saved_server.list_addresses_in_dial_order(),
        &saved_server.connection_token,
        &server_label,
        certificate_fingerprint,
        Some(&RemoteClientFrame::List),
        time_limit,
        Some(time_limit),
        Some(transfer_stop),
        || {},
    )?;
    let describe_request = RemoteRequest::DescribeSessions {
        session_reference: None,
    };
    remote_link
        .frame_writer
        .send(&RemoteClientFrame::Request(Box::new(describe_request)))
        .map_err(build_listing_link_failure)?;
    let remote_session_listing = read_session_listing(&mut remote_link.frame_reader)?;
    let mut saved_server_overview = SavedServerOverview {
        session_overviews: Vec::new(),
        unanswered_session_count: remote_session_listing.unanswered_session_count,
        has_whole_machine_grant: remote_session_listing.has_whole_machine_grant,
    };
    if remote_session_listing.session_rows.is_empty() {
        return Ok(saved_server_overview);
    }
    let (_, request_result) = read_request_answer(&mut remote_link.frame_reader, &server_label)?;
    let request_answer =
        request_result.map_err(|request_failure| CliError::RemoteRequestFailed {
            exit_code: request_failure.exit_code,
            detail: filter_failure_message(&request_failure.message),
        })?;
    match filter_request_answer_text(*request_answer) {
        RemoteRequestAnswer::Sessions {
            session_overviews,
            unasked_session_count,
            ..
        } => {
            saved_server_overview.session_overviews = session_overviews;
            saved_server_overview.unanswered_session_count = unasked_session_count;
            Ok(saved_server_overview)
        }
        other_answer => Err(build_unexpected_request_answer_error(&other_answer)),
    }
}

/// Ask to attach to `session_selector` and hand the connection's two halves
/// back.
///
/// The bytes after this belong to that session's own server. The machine
/// serving it sends the session-plane Hello carrying that session's endpoint
/// token and the versions this build named. The next frame the caller reads
/// is that session server's Hello answer.
///
/// `link_timeout` goes up in the Attach as `link_timeout_ms`, in whole
/// milliseconds: the serving machine ends the connection once a socket write
/// to this caller takes no byte, or a socket read from this caller gets no
/// byte, for that long. A socket read before this caller's first byte after
/// the Attach waits for the larger of that and 20 seconds. A timeout past
/// `u32::MAX` milliseconds goes up as `u32::MAX`.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the request could not be sent.
pub fn attach_remote_session(
    remote_link: RemoteLink,
    session_selector: SessionSelector,
    link_timeout: Duration,
) -> Result<(FrameReader, FrameWriter), CliError> {
    let RemoteLink {
        frame_reader,
        mut frame_writer,
        ..
    } = remote_link;
    let link_timeout_ms = u32::try_from(link_timeout.as_millis()).unwrap_or(u32::MAX);
    frame_writer
        .send(&RemoteClientFrame::Attach {
            session_selector,
            link_timeout_ms: Some(link_timeout_ms),
        })
        .map_err(build_ipc_unavailable_error)?;
    Ok((frame_reader, frame_writer))
}

/// What the serving machine and the session wrote after an Attach: the
/// session server's answer to the Hello written on the caller's behalf, and
/// the transfer ticket of the attach.
#[derive(Debug)]
pub struct ForwardedHelloAnswer {
    /// The session server's answer to the Hello.
    pub hello_response: IncomingResponse,
    /// The ticket the serving machine's `Bridged` carried: the secret this
    /// attach opens transfer connections with while it lives.
    pub transfer_ticket: Option<ConnectionToken>,
}

/// Open a transfer connection to the session `session_selector` names on
/// `remote_link`, a link the server welcomed: the
/// connection one `koshi download --remote` or `koshi upload --remote` moves
/// files over, with no attach and no ticket.
///
/// 1. A [`RemoteClientFrame::OpenTransfer`] goes out, naming `link_timeout`
///    as [`attach_remote_session`] names it, and its first answer comes back
///    under [`JOIN_TIMEOUT_DURATION`].
/// 2. Each [`RemoteServerFrame::TransferWaiting`] calls
///    `report_transfer_wait` with the live transfer connection count of the
///    grant, and the frame after it is read with no deadline.
/// 3. A `Bridged` is followed by the session's answer to the Hello the server
///    writes on this connection's behalf, read under
///    [`JOIN_TIMEOUT_DURATION`] and checked by
///    [`talk::parse_session_hello_answer`].
///
/// The halves come back with no deadline, each socket read and write waiting
/// at most `link_timeout` for a byte.
///
/// # Errors
/// [`DialError::Unreachable`] when a frame could not be written or read.
/// For a refusal and for a server that runs no such session, what
/// [`read_forwarded_hello_answer`] gives an Attach.
/// [`DialError::Refused`] for any other first frame, and
/// [`DialError::from_session_refusal`] of a Hello answer that refuses the
/// connection.
pub fn open_remote_transfer(
    remote_link: RemoteLink,
    server_label: &str,
    session_selector: &SessionSelector,
    link_timeout: Duration,
    mut report_transfer_wait: impl FnMut(u32),
) -> Result<(FrameReader, FrameWriter), DialError> {
    let RemoteLink {
        mut frame_reader,
        mut frame_writer,
        server_address: _,
        local_address: _,
        access_term: _,
    } = remote_link;
    let build_link_failure =
        |ipc_error| DialError::Unreachable(build_ipc_unavailable_error(ipc_error));
    let link_timeout_ms = u32::try_from(link_timeout.as_millis()).unwrap_or(u32::MAX);
    frame_writer
        .send(&RemoteClientFrame::OpenTransfer {
            session_selector: session_selector.clone(),
            link_timeout_ms: Some(link_timeout_ms),
        })
        .map_err(build_link_failure)?;
    frame_reader.set_deadline(Some(Instant::now() + JOIN_TIMEOUT_DURATION));
    let bridged_frame: Box<RawValue> = loop {
        let server_frame: Box<RawValue> = frame_reader.recv().map_err(build_link_failure)?;
        match serde_json::from_str(server_frame.get()) {
            Ok(RemoteServerFrame::TransferWaiting {
                live_transfer_connection_count,
            }) => {
                report_transfer_wait(live_transfer_connection_count);
                frame_reader.set_deadline(None);
            }
            _ => break server_frame,
        }
    };
    match serde_json::from_str(bridged_frame.get()) {
        Ok(RemoteServerFrame::Bridged { .. }) => {}
        Ok(RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        }) => {
            return Err(build_forwarded_attach_refusal(
                &refusal_message,
                server_label,
                session_selector,
            ));
        }
        Ok(RemoteServerFrame::SessionNotReached(remote_session_listing)) => {
            return Err(build_session_not_reached_error(
                server_label,
                session_selector,
                &remote_session_listing,
            ));
        }
        _ => {
            return Err(DialError::Refused(CliError::IpcUnavailable {
                detail: "the server answered the transfer connection with a frame this koshi \
                         cannot read"
                    .to_string(),
            }));
        }
    }
    frame_reader.set_deadline(Some(Instant::now() + JOIN_TIMEOUT_DURATION));
    let hello_answer_frame: Box<RawValue> = frame_reader.recv().map_err(build_link_failure)?;
    let hello_response = parse_forwarded_hello_answer(&hello_answer_frame, session_selector)?;
    talk::parse_session_hello_answer(hello_response).map_err(DialError::from_session_refusal)?;
    frame_reader.set_deadline(None);
    frame_writer.set_deadline(None);
    frame_reader.set_idle_timeout(Some(link_timeout));
    frame_writer.set_idle_timeout(Some(link_timeout));
    Ok((frame_reader, frame_writer))
}

/// Read the frames that answer an Attach for `session_selector`: the serving
/// machine's `Bridged`, then the session server's answer to the Hello the
/// serving machine wrote on this caller's behalf.
///
/// `server_label` is the saved name of the server, else its first address.
/// Every refusal read here names it.
///
/// Two senders write the first frame: the serving machine writes a refusal
/// or a `SessionNotReached` when it does not attach the caller, and otherwise
/// its `Bridged`. The frame
/// after `Bridged` is the session server's own answer, arriving unread through
/// the bridge. Each frame is held as its JSON text and parsed as a remote
/// frame first, then as an [`IncomingResponse`].
///
/// Example — a `Refused` frame carrying [`ROUTER_RESTARTING_MESSAGE`] is
/// [`DialError::Restarting`]. One carrying [`SESSION_NOT_ANSWERING_MESSAGE`]
/// from `desk` for the selector `quiet-lake` is [`DialError::Refused`] reading
/// `session quiet-lake did not answer on desk`, and one carrying `<sentence>`
/// reads `desk did not open session quiet-lake: <sentence>`. A
/// `SessionNotReached` gives the error [`build_no_session_error`] states. An
/// answer from a koshi 0.4.0 Session `quiet-lake` is [`DialError::Refused`]
/// reading `session quiet-lake answered in the format of koshi 0.4.0 or older,
/// which this koshi cannot talk to. On the machine that serves it, the user who
/// started it runs: koshi restart-servers`.
///
/// # Errors
/// [`DialError::Unreachable`] when the frame could not be read at all, and for
/// a `SessionNotReached` that counts a session with no answer.
/// [`DialError::Restarting`] for a refusal carrying
/// [`ROUTER_RESTARTING_MESSAGE`]. [`DialError::Refused`] for every other
/// refusal, for a first frame that is neither a refusal nor a `Bridged`, for
/// an answer from a session that koshi 0.1.0 to 0.4.0 started, and for an
/// answer that parses as neither, carrying the parse error filtered by
/// [`sanitize_reported_text`].
pub fn read_forwarded_hello_answer(
    frame_reader: &mut FrameReader,
    server_label: &str,
    session_selector: &SessionSelector,
) -> Result<ForwardedHelloAnswer, DialError> {
    let first_frame: Box<RawValue> = frame_reader
        .recv()
        .map_err(|ipc_error| DialError::Unreachable(build_ipc_unavailable_error(ipc_error)))?;
    let transfer_ticket = match serde_json::from_str(first_frame.get()) {
        Ok(RemoteServerFrame::Bridged { transfer_ticket }) => transfer_ticket,
        Ok(RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        }) => {
            return Err(build_forwarded_attach_refusal(
                &refusal_message,
                server_label,
                session_selector,
            ))
        }
        Ok(RemoteServerFrame::SessionNotReached(remote_session_listing)) => {
            return Err(build_session_not_reached_error(
                server_label,
                session_selector,
                &remote_session_listing,
            ))
        }
        _ => {
            return Err(DialError::Refused(CliError::IpcUnavailable {
                detail: "the server answered the attach with a frame this attach cannot read"
                    .to_string(),
            }))
        }
    };
    let hello_answer_frame: Box<RawValue> = frame_reader
        .recv()
        .map_err(|ipc_error| DialError::Unreachable(build_ipc_unavailable_error(ipc_error)))?;
    let hello_response = parse_forwarded_hello_answer(&hello_answer_frame, session_selector)?;
    Ok(ForwardedHelloAnswer {
        hello_response,
        transfer_ticket,
    })
}

/// Open a transfer connection to the server `saved_server_handle` follows, with
/// the ticket `transfer_ticket` that the server handed the attach to
/// `session_selector`, and read the session's answer to the Hello the
/// server writes on this connection's behalf.
///
/// 1. The saved server's record names the addresses to dial and the certificate
///    fingerprint the server must present. A server with no saved fingerprint
///    is refused, and nothing is dialled.
/// 2. A [`RemoteClientFrame::TransferHello`] goes out, and its first answer
///    comes back, under [`JOIN_TIMEOUT_DURATION`].
/// 3. Each [`RemoteServerFrame::TransferWaiting`] calls
///    `report_transfer_wait` with the live transfer connection count of the
///    grant, and the frame after it is read with no deadline. The `Welcome`
///    is checked as [`connect_remote_server`] checks it, and the session's
///    Hello answer after it is read under [`JOIN_TIMEOUT_DURATION`].
///
/// An admitted connection saves the address it opened on
/// ([`SavedServerHandle::save_reached_address`]).
///
/// The halves come back with no deadline, each socket read and write waiting
/// at most `link_timeout` for a byte. `transfer_stop`, when given, keeps a
/// handle on the connection's socket, so a stop ends the wait for a free
/// place at once ([`TransferStop::stop`]).
///
/// # Errors
/// [`DialError::Unreachable`] when the connection could not be opened.
/// [`DialError::Restarting`] for a refusal carrying
/// [`ROUTER_RESTARTING_MESSAGE`]. [`DialError::Refused`] when
/// [`SavedServerHandle::refresh_saved_server`] finds no server, when it holds no
/// fingerprint, for every other refusal, for a `Welcome` naming a version this
/// build does not speak, for any other frame, and for a Hello answer that
/// refuses the connection.
pub fn open_ticket_transfer_connection(
    saved_server_handle: &SavedServerHandle,
    session_selector: &SessionSelector,
    transfer_ticket: &ConnectionToken,
    link_timeout: Duration,
    transfer_stop: Option<&TransferStop>,
    report_transfer_wait: impl FnMut(u32),
) -> Result<(FrameReader, FrameWriter), DialError> {
    let saved_server = saved_server_handle
        .refresh_saved_server()
        .map_err(|lookup_error| DialError::Refused(lookup_error.into()))?;
    let saved_server_label = format_saved_server_label(&saved_server);
    let Some(expected_certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref()
    else {
        return Err(DialError::Refused(build_missing_fingerprint_error(
            &saved_server_label,
        )));
    };
    let transfer_hello = RemoteClientFrame::TransferHello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        minimum_protocol_version: MIN_PROTOCOL_VERSION,
        maximum_protocol_version: PROTOCOL_VERSION,
        transfer_ticket: transfer_ticket.clone(),
    };
    let dial_addresses = saved_server.list_addresses_in_dial_order();
    let OpenedRemoteConnection {
        mut frame_reader,
        mut frame_writer,
        opening_answer,
        reached_address,
        local_address: _,
    } = remote_wire::open_remote_connection(
        &dial_addresses,
        expected_certificate_fingerprint,
        &transfer_hello,
        JOIN_TIMEOUT_DURATION,
        None,
        transfer_stop,
        || {},
    )
    .map_err(|ipc_error| classify_dial_failure(ipc_error, &saved_server_label))?;
    read_transfer_connection_answers(
        &mut frame_reader,
        opening_answer,
        &reached_address,
        &saved_server_label,
        session_selector,
        report_transfer_wait,
    )?;
    saved_server_handle.save_reached_address(&dial_addresses, &reached_address);
    frame_reader.set_idle_timeout(Some(link_timeout));
    frame_writer.set_idle_timeout(Some(link_timeout));
    Ok((frame_reader, frame_writer))
}

/// Read what the server at `server_address` answers a
/// [`RemoteClientFrame::TransferHello`] with, from `first_server_frame` on.
///
/// 1. Each [`RemoteServerFrame::TransferWaiting`] calls
///    `report_transfer_wait` with the live transfer connection count of the
///    grant. The frame after it is read with no deadline.
/// 2. A `Welcome` is checked as [`connect_remote_server`] checks it.
/// 3. The frame after the `Welcome` is read under
///    [`JOIN_TIMEOUT_DURATION`]: a refusal reads as
///    [`read_forwarded_hello_answer`] reads one, and the session's Hello
///    answer is checked by [`talk::parse_session_hello_answer`]. The deadline
///    is taken off after it.
///
/// Example — a `Refused` frame carrying [`remote_wire::REMOTE_REFUSED`] from
/// the server labelled `desk` reads `desk did not admit the transfer
/// connection: the attach that holds its ticket has ended`.
///
/// # Errors
/// [`DialError::Unreachable`] when a frame could not be read, and for a refusal of
/// a server that is full or could not serve the connection.
/// [`DialError::Restarting`] for a refusal carrying
/// [`ROUTER_RESTARTING_MESSAGE`]. [`DialError::Refused`] for every other
/// refusal, a `Welcome` naming a version this build does not speak, any other
/// frame, and a Hello answer that refuses the connection.
fn read_transfer_connection_answers(
    frame_reader: &mut FrameReader,
    first_server_frame: RemoteServerFrame,
    server_address: &str,
    server_label: &str,
    session_selector: &SessionSelector,
    mut report_transfer_wait: impl FnMut(u32),
) -> Result<(), DialError> {
    let build_link_failure =
        |ipc_error| DialError::Unreachable(build_ipc_unavailable_error(ipc_error));
    let mut server_frame = first_server_frame;
    while let RemoteServerFrame::TransferWaiting {
        live_transfer_connection_count,
    } = server_frame
    {
        report_transfer_wait(live_transfer_connection_count);
        server_frame = frame_reader.recv().map_err(build_link_failure)?;
    }
    match &server_frame {
        RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        } if refusal_message == ROUTER_RESTARTING_MESSAGE => {
            return Err(DialError::Restarting(CliError::IpcUnavailable {
                detail: refusal_message.clone(),
            }));
        }
        RemoteServerFrame::Refused {
            message: refusal_message,
            ..
        } if refusal_message == remote_wire::REMOTE_REFUSED => {
            return Err(DialError::Refused(CliError::Runtime {
                detail: format!(
                    "{server_label} did not admit the transfer connection: the attach that \
                     holds its ticket has ended"
                ),
            }));
        }
        _ => {
            parse_remote_welcome(server_address, &server_frame)?;
        }
    }
    frame_reader.set_deadline(Some(Instant::now() + JOIN_TIMEOUT_DURATION));
    let hello_answer_frame: Box<RawValue> = frame_reader.recv().map_err(build_link_failure)?;
    if let Ok(RemoteServerFrame::Refused {
        message: refusal_message,
        ..
    }) = serde_json::from_str(hello_answer_frame.get())
    {
        return Err(build_forwarded_attach_refusal(
            &refusal_message,
            server_label,
            session_selector,
        ));
    }
    let hello_response = parse_forwarded_hello_answer(&hello_answer_frame, session_selector)?;
    talk::parse_session_hello_answer(hello_response).map_err(DialError::Refused)?;
    frame_reader.set_deadline(None);
    Ok(())
}

/// The error a refusal frame carrying `refusal_message` gives an Attach for
/// `session_selector` on the server labelled `server_label`, as
/// [`read_forwarded_hello_answer`] states.
fn build_forwarded_attach_refusal(
    refusal_message: &str,
    server_label: &str,
    session_selector: &SessionSelector,
) -> DialError {
    if refusal_message == ROUTER_RESTARTING_MESSAGE {
        return DialError::Restarting(CliError::IpcUnavailable {
            detail: refusal_message.to_string(),
        });
    }
    if refusal_message == SESSION_NOT_ANSWERING_MESSAGE {
        return DialError::Refused(CliError::Runtime {
            detail: format!(
                "session {} did not answer on {server_label}",
                format_session_selector_name(session_selector)
            ),
        });
    }
    DialError::Refused(CliError::Runtime {
        detail: format!(
            "{server_label} did not open session {}: {}",
            format_session_selector_name(session_selector),
            sanitize_reported_text(refusal_message)
        ),
    })
}

/// The error of an Attach or an OpenTransfer for `session_selector` that the
/// server answered with `remote_session_listing`: [`DialError::Unreachable`]
/// when a session gave no answer, and [`DialError::Refused`] otherwise, each
/// carrying what [`build_no_session_error`] gives.
fn build_session_not_reached_error(
    server_label: &str,
    session_selector: &SessionSelector,
    remote_session_listing: &RemoteSessionListing,
) -> DialError {
    let session_name = format_session_selector_name(session_selector);
    let no_session_error =
        build_no_session_error(server_label, Some(&session_name), remote_session_listing);
    if remote_session_listing.unanswered_session_count > 0 {
        DialError::Unreachable(no_session_error)
    } else {
        DialError::Refused(no_session_error)
    }
}

/// The error for the server labelled `server_label` that runs no session this
/// machine can open: none named `session_name`, or none at all for `None`.
/// `remote_session_listing` is what the server answered.
///
/// For `desk` and `Some("work")`, checked in this order:
///
/// 1. One session gave no answer: `Cannot tell whether desk runs session work:
///    1 session there did not answer. Try again in a moment.`.
/// 2. Other sessions run: `desk runs no session work. Running sessions:
///    amber-fox, blue-owl`, with at most 10 names. A secret that reaches every
///    session adds ``. `koshi --remote desk` starts a new one.``.
/// 3. The secret reaches every session: ``desk runs no session work, and no
///    other session; `koshi --remote desk` starts one``.
/// 4. The secret reaches one session: ``desk runs no session work. This machine
///    can open one session there, and it ended. For new access, run `koshi
///    invite` on desk, then `koshi join --invite` here.``.
///
/// With `None`, the name and `, and no other session` are left out: ``desk runs
/// no session; `koshi --remote desk` starts one``.
///
/// The first gives [`CliError::Runtime`], and the others give
/// [`CliError::RemoteSessionNotRunning`].
#[must_use]
pub fn build_no_session_error(
    server_label: &str,
    session_name: Option<&str>,
    remote_session_listing: &RemoteSessionListing,
) -> CliError {
    let unanswered_session_count = remote_session_listing.unanswered_session_count;
    if unanswered_session_count > 0 {
        let sought_session = match session_name {
            Some(session_name) => format!("session {session_name}"),
            None => "a session".to_string(),
        };
        let unanswered_sessions = match unanswered_session_count {
            1 => "1 session".to_string(),
            _ => format!("{unanswered_session_count} sessions"),
        };
        return CliError::Runtime {
            detail: format!(
                "Cannot tell whether {server_label} runs {sought_session}: {unanswered_sessions} there did not answer. Try again in a moment."
            ),
        };
    }
    let missing_session = match session_name {
        Some(session_name) => format!("{server_label} runs no session {session_name}"),
        None => format!("{server_label} runs no session"),
    };
    let mut running_session_names: Vec<String> = remote_session_listing
        .session_rows
        .iter()
        .map(|remote_session_row| sanitize_reported_text(&remote_session_row.session_name))
        .collect();
    running_session_names.dedup();
    let start_command = format!(
        "`koshi --remote {}`",
        format_join_arguments(server_label, None)
    );
    let detail = if !running_session_names.is_empty() {
        let start_step = if remote_session_listing.has_whole_machine_grant {
            format!(". {start_command} starts a new one.")
        } else {
            String::new()
        };
        format!(
            "{missing_session}. Running sessions: {}{start_step}",
            format_running_session_names(&running_session_names)
        )
    } else if remote_session_listing.has_whole_machine_grant {
        let no_other_session = match session_name {
            Some(_) => ", and no other session",
            None => "",
        };
        format!("{missing_session}{no_other_session}. {start_command} starts one.")
    } else {
        format!(
            "{missing_session}. This machine can open one session there, and it ended. For new access, run `koshi invite` on {server_label}, then `koshi join --invite` here."
        )
    };
    CliError::RemoteSessionNotRunning { detail }
}

/// The line that says `unanswered_session_count` sessions of the server labelled
/// `server_label` are missing from a listing, or `None` for `0`: `desk: 1 session
/// did not answer, so it is not listed`.
#[must_use]
pub fn format_unanswered_session_note(
    server_label: &str,
    unanswered_session_count: usize,
) -> Option<String> {
    match unanswered_session_count {
        0 => None,
        1 => Some(format!(
            "{server_label}: 1 session did not answer, so it is not listed"
        )),
        _ => Some(format!(
            "{server_label}: {unanswered_session_count} sessions did not answer, so they are not \
             listed"
        )),
    }
}

/// The session server's answer to the Hello, read from `hello_answer_frame`,
/// as [`read_forwarded_hello_answer`] states.
fn parse_forwarded_hello_answer(
    hello_answer_frame: &RawValue,
    session_selector: &SessionSelector,
) -> Result<IncomingResponse, DialError> {
    match parse_answer(hello_answer_frame.get().as_bytes()) {
        Ok(incoming_response) => Ok(incoming_response),
        Err(IpcError::PreviousReleaseAnswer) => Err(DialError::Refused(CliError::Runtime {
            detail: format!(
                "Session {} answered in the format of koshi 0.4.0 or older, which this koshi cannot talk to. On the machine that serves it, the user who started it runs: koshi restart-servers",
                format_session_selector_name(session_selector)
            ),
        })),
        Err(IpcError::MalformedFrame { error_detail }) => {
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: format!(
                    "the server answered with a frame this attach cannot read: {}",
                    sanitize_reported_text(&error_detail)
                ),
            }))
        }
        Err(answer_parse_error) => Err(DialError::Refused(build_ipc_unavailable_error(
            answer_parse_error,
        ))),
    }
}

/// How a selector reads in a message: the id itself, or the display name.
fn format_session_selector_name(session_selector: &SessionSelector) -> String {
    match session_selector {
        SessionSelector::SessionId(session_id) => session_id.to_string(),
        SessionSelector::SessionName(session_name) => session_name.clone(),
    }
}

/// Run `dial_connection`, and dial again while the server's router or the
/// session restarts.
///
/// A first dial that is not [`DialError::Restarting`] is the answer. After
/// one, the pause of [`REMOTE_RESTART_POLL_INTERVAL_DURATION`] comes before
/// each dial, and a dial that is [`DialError::Restarting`] or
/// [`DialError::Unreachable`] is dialed again until `restart_window_duration`
/// has passed since that first answer. A dial while the restarting router's
/// port is closed is [`DialError::Unreachable`].
///
/// Example — a remote `koshi join work` whose router answers restarting
/// pauses 250 ms, finds the port closed, pauses again, and joins `work` once
/// the restarted router answers.
///
/// # Errors
/// The first answer that is neither of the two, or the last dial's answer once
/// the window has passed.
pub fn dial_through_router_restart<Joined>(
    restart_window_duration: Duration,
    mut dial_connection: impl FnMut() -> Result<Joined, DialError>,
) -> Result<Joined, DialError> {
    let first_dial_result = dial_connection();
    if !matches!(first_dial_result, Err(DialError::Restarting(_))) {
        return first_dial_result;
    }
    let restart_deadline = Instant::now() + restart_window_duration;
    loop {
        std::thread::sleep(REMOTE_RESTART_POLL_INTERVAL_DURATION);
        match dial_connection() {
            Err(DialError::Restarting(_) | DialError::Unreachable(_))
                if Instant::now() < restart_deadline => {}
            dial_result => return dial_result,
        }
    }
}

/// A session that a server started for this machine, on the connection that
/// asked for it.
#[derive(Debug)]
pub struct RemoteSessionStart {
    /// The open connection, on which the server reads an `Attach` next.
    pub remote_link: RemoteLink,
    /// The saved server that started the session.
    pub saved_server: SavedServer,
    /// The session.
    pub started_session: StartedSession,
}

/// Ask `saved_server` to start a session, with the profile `profile_name` of
/// that server when given. The Hello and the request go out back to back on one
/// connection. `progress_line` names the stage of the dial and then
/// `Starting a session on <server>…`.
///
/// Each call makes one new start id. A request whose answer does not arrive is
/// sent again with the same id, on a new connection, until
/// [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION)
/// has passed since the first failure. A server whose router restarts is
/// dialled again the same way. A server that holds the session of the id gives
/// that session.
///
/// `start_stop`, when given, keeps a handle on the socket of each connection
/// from the moment its TLS handshake ends ([`connect_saved_server`]): a stop
/// ends a dial whose request did not leave, and no request goes out after a
/// stop. A stop after the request left ends the connection once its answer is
/// read, so the answer names the session it started. A request whose answer
/// did not arrive is sent again after a stop too, on a connection that no stop
/// ends.
///
/// # Errors
/// What [`connect_saved_server`] reports for a dial that sent no request.
/// [`DialError::Refused`] carrying [`CliError::Runtime`] for a server that
/// started no session, carrying [`CliError::AccessRefused`] for a grant that
/// ended while the connection stood, and carrying
/// [`CliError::RemoteStartUnanswered`] for every failure after a request left
/// that gave no answer. [`DialError::Refused`]
/// carrying [`CliError::Runtime`] `<server>: the start was stopped` for a stop
/// before any request left.
pub fn start_remote_session(
    saved_server: &SavedServer,
    profile_name: Option<&str>,
    progress_line: &mut ProgressLine,
    start_stop: Option<&TransferStop>,
) -> Result<RemoteSessionStart, DialError> {
    let server_label = format_saved_server_label(saved_server);
    let session_start_id = remote_wire::generate_session_start_id();
    let mut is_sent_again = false;
    let mut retry_deadline = None;
    loop {
        let is_start_stopped =
            start_stop.is_some_and(|start_stop| start_stop.get_stop_flag().load(Ordering::SeqCst));
        let start_result = if is_start_stopped && !is_sent_again {
            Err(DialError::Refused(CliError::Runtime {
                detail: format!("{server_label}: the start was stopped"),
            }))
        } else {
            let start_frame = RemoteClientFrame::Request(Box::new(RemoteRequest::StartSession {
                session_start_id,
                profile: profile_name.map(str::to_string),
                is_sent_again,
            }));
            let attempt_stop = if is_start_stopped { None } else { start_stop };
            dial_session_start(saved_server, &start_frame, attempt_stop, progress_line)
        };
        let dial_error = match start_result {
            Ok(remote_session_start) => return Ok(remote_session_start),
            Err(dial_error) => dial_error,
        };
        let (is_worth_dialling_again, failure_detail) = match &dial_error {
            DialError::Refused(CliError::RemoteRequestUnanswered { detail, .. }) => {
                is_sent_again = true;
                (true, detail.clone())
            }
            DialError::Restarting(restart_error) => (true, restart_error.to_string()),
            DialError::Unreachable(dial_failure) => (is_sent_again, dial_failure.to_string()),
            DialError::Refused(refusal) => (false, refusal.to_string()),
        };
        let deadline = *retry_deadline
            .get_or_insert_with(|| Instant::now() + koshi_ipc::endpoint::RESTART_WINDOW_DURATION);
        if is_worth_dialling_again && Instant::now() < deadline {
            std::thread::sleep(REMOTE_RESTART_POLL_INTERVAL_DURATION);
            continue;
        }
        if !is_sent_again {
            return Err(dial_error);
        }
        return Err(DialError::Refused(CliError::RemoteStartUnanswered {
            join_arguments: format_join_arguments(&server_label, None),
            server_label,
            detail: failure_detail,
        }));
    }
}

/// Dial `saved_server` with `start_frame` behind the Hello, and read the
/// answer. `start_stop` keeps a handle on the connection's socket
/// ([`connect_saved_server`]). A stop after the start frame left ends the
/// connection once the answer is read or the read failed.
fn dial_session_start(
    saved_server: &SavedServer,
    start_frame: &RemoteClientFrame,
    start_stop: Option<&TransferStop>,
    progress_line: &mut ProgressLine,
) -> Result<RemoteSessionStart, DialError> {
    let answer_read = connect_saved_server_with_request(
        saved_server,
        Some(start_frame),
        Some(REMOTE_REQUEST_TIMEOUT_DURATION),
        start_stop,
        Some(&mut *progress_line),
    )
    .map(|(mut remote_link, saved_server)| {
        progress_line.show_text(&format_dial_stage_text(DialStage::StartingSession {
            server_label: &format_saved_server_label(&saved_server),
        }));
        let answer_result = remote_link.frame_reader.recv::<RemoteServerFrame>();
        (remote_link, saved_server, answer_result)
    });
    if let Some(start_stop) = start_stop {
        start_stop.clear_attempt_connection_keep();
    }
    let (remote_link, saved_server, answer_result) = answer_read?;
    let server_label = format_saved_server_label(&saved_server);
    let build_unanswered_error = |detail: String| {
        DialError::Refused(CliError::RemoteRequestUnanswered {
            server_label: server_label.clone(),
            detail,
        })
    };
    let answer_frame = answer_result
        .map_err(|ipc_error| build_unanswered_error(ipc_error.render_sanitized_message()))?;
    let request_result = match &answer_frame {
        RemoteServerFrame::RequestAnswer { request_result, .. } => request_result,
        RemoteServerFrame::Refused { message, .. } if message == ROUTER_RESTARTING_MESSAGE => {
            return Err(DialError::Restarting(CliError::Runtime {
                detail: format!("{server_label}: {message}"),
            }));
        }
        RemoteServerFrame::Refused { .. } => {
            let Err(refusal) = parse_remote_welcome(&remote_link.server_address, &answer_frame)
            else {
                return Err(build_unanswered_error("it refused".to_string()));
            };
            return Err(refusal);
        }
        unexpected_frame => {
            return Err(build_unanswered_error(format!(
                "it answered {}",
                unexpected_frame.get_wire_name()
            )))
        }
    };
    let refuse = |detail: String| {
        Err(DialError::Refused(CliError::Runtime {
            detail: format!("{server_label}: {detail}"),
        }))
    };
    match request_result {
        Ok(request_answer) => match filter_request_answer_text((**request_answer).clone()) {
            RemoteRequestAnswer::SessionStarted(started_session) => Ok(RemoteSessionStart {
                remote_link,
                saved_server,
                started_session,
            }),
            RemoteRequestAnswer::SessionNotStarted(SessionStartRefusal::OneSessionGrant) => {
                Err(DialError::Refused(CliError::Runtime {
                    detail: format!(
                        "this machine can open one session on {server_label} and cannot start one"
                    ),
                }))
            }
            RemoteRequestAnswer::SessionNotStarted(SessionStartRefusal::NotStarted { reason }) => {
                refuse(reason)
            }
            other_answer => Err(DialError::Refused(build_unexpected_request_answer_error(
                &other_answer,
            ))),
        },
        Err(RemoteRequestFailure { message, .. }) => refuse(filter_failure_message(message)),
    }
}

/// Send `remote_request` to the saved server `server_reference` names and hand
/// back its answer, with every text in it filtered by
/// [`sanitize_reported_text`]. Each of the server's gap notes prints on stderr
/// after `koshi: <server>: `.
///
/// `server_reference` is the name this machine saved that server under, or the
/// `host:port` it listens on, as [`resolve_server`] states.
///
/// The Hello and the request go out back to back on one connection, and the
/// answer has [`REMOTE_REQUEST_TIMEOUT_DURATION`] from the moment the server
/// admits the connection. A server whose router is about to restart ran
/// nothing, and is dialled again through [`dial_through_router_restart`] until
/// [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION)
/// has passed.
///
/// # Errors
/// What [`resolve_server`] and [`connect_saved_server`] report, and nothing
/// ran. [`CliError::RemoteRequestFailed`] with the exit code and the message of
/// the server. [`CliError::RemoteRequestUnanswered`] when the connection ended
/// or ran out of time after the request left: the request may have run. For a
/// request that changes nothing ([`RemoteRequest::is_read_only`]), that failure
/// is [`CliError::IpcUnavailable`].
pub fn submit_remote_request(
    server_reference: &str,
    remote_request: RemoteRequest,
) -> Result<RemoteRequestAnswer, CliError> {
    let saved_server = resolve_server(server_reference)?;
    let server_label = format_saved_server_label(&saved_server);
    let (gap_notes, request_result) =
        submit_remote_request_to_server(&saved_server, remote_request)?;
    for gap_note in &gap_notes {
        eprintln!(
            "koshi: {server_label}: {}",
            sanitize_reported_text(gap_note)
        );
    }
    request_result
}

/// Send `remote_request` to `saved_server` as [`submit_remote_request`] does,
/// and hand back the server's gap notes, unfiltered, with the answer or the
/// server's failure, in place of printing them.
///
/// # Errors
/// What [`submit_remote_request`] gives for a dial that failed and for a
/// request that gave no answer.
pub fn submit_remote_request_to_server(
    saved_server: &SavedServer,
    remote_request: RemoteRequest,
) -> Result<(Vec<String>, Result<RemoteRequestAnswer, CliError>), CliError> {
    let server_label = format_saved_server_label(saved_server);
    let is_read_only = remote_request.is_read_only();
    let request_frame = RemoteClientFrame::Request(Box::new(remote_request));
    let (gap_notes, request_result) =
        dial_through_router_restart(koshi_ipc::endpoint::RESTART_WINDOW_DURATION, || {
            let (mut remote_link, _) = connect_saved_server_with_request(
                saved_server,
                Some(&request_frame),
                Some(REMOTE_REQUEST_TIMEOUT_DURATION),
                None,
                None,
            )?;
            read_request_answer(&mut remote_link.frame_reader, &server_label)
        })
        .map_err(|dial_error| match CliError::from(dial_error) {
            request_error if is_read_only => build_lost_read_error(request_error),
            request_error => request_error,
        })?;
    let request_result = match request_result {
        Ok(request_answer) => Ok(filter_request_answer_text(*request_answer)),
        Err(RemoteRequestFailure { exit_code, message }) => Err(CliError::RemoteRequestFailed {
            exit_code,
            detail: format!("{server_label}: {}", filter_failure_message(&message)),
        }),
    };
    Ok((gap_notes, request_result))
}

/// How the session ended, as `request_answer`, the answer to a
/// [`RemoteRequest::KillSession`], says.
///
/// # Errors
/// What [`build_unexpected_request_answer_error`] gives for an answer of
/// another kind.
pub fn read_session_ended_answer(
    request_answer: RemoteRequestAnswer,
) -> Result<SessionEndReport, CliError> {
    match request_answer {
        RemoteRequestAnswer::SessionEnded(session_end_report) => Ok(session_end_report),
        unexpected_answer => Err(build_unexpected_request_answer_error(&unexpected_answer)),
    }
}

/// The failure of a request that changes nothing on the server:
/// [`CliError::IpcUnavailable`] naming the server and the reason for
/// [`CliError::RemoteRequestUnanswered`], and `request_error` itself for every
/// other failure.
fn build_lost_read_error(request_error: CliError) -> CliError {
    match request_error {
        CliError::RemoteRequestUnanswered {
            server_label,
            detail,
        } => CliError::IpcUnavailable {
            detail: format!("{server_label} gave no answer: {detail}"),
        },
        request_error => request_error,
    }
}

/// The first 8 lines of `failure_message`, each filtered by
/// [`sanitize_reported_text`]. A rejection holds its reason on the first line and
/// its hint on the ones after it.
fn filter_failure_message(failure_message: &str) -> String {
    failure_message
        .lines()
        .take(8)
        .map(sanitize_reported_text)
        .collect::<Vec<String>>()
        .join("\n")
}

/// The gap notes and the result of one [`RemoteServerFrame::RequestAnswer`].
type RequestAnswerParts = (
    Vec<String>,
    Result<Box<RemoteRequestAnswer>, RemoteRequestFailure>,
);

/// The gap notes and the result of the [`RemoteServerFrame::RequestAnswer`]
/// that `frame_reader` gives next, from the server `server_label` names.
///
/// # Errors
/// [`DialError::Restarting`] when the server refused the request with
/// [`ROUTER_RESTARTING_MESSAGE`], and it ran nothing. [`DialError::Refused`]
/// carrying [`CliError::Runtime`] for any other refusal, with the server's own
/// sentence, and carrying [`CliError::RemoteRequestUnanswered`] for a read that
/// failed and for any other frame.
fn read_request_answer(
    frame_reader: &mut FrameReader,
    server_label: &str,
) -> Result<RequestAnswerParts, DialError> {
    let build_unanswered_error = |answer_failure: String| {
        DialError::Refused(CliError::RemoteRequestUnanswered {
            server_label: server_label.to_string(),
            detail: answer_failure,
        })
    };
    let answer_frame = frame_reader
        .recv::<RemoteServerFrame>()
        .map_err(|ipc_error| build_unanswered_error(ipc_error.render_sanitized_message()))?;
    match answer_frame {
        RemoteServerFrame::RequestAnswer {
            gap_notes,
            request_result,
        } => Ok((gap_notes, request_result)),
        RemoteServerFrame::Refused { message, .. } => {
            let refusal_error = CliError::Runtime {
                detail: format!("{server_label}: {}", sanitize_reported_text(&message)),
            };
            Err(if message == ROUTER_RESTARTING_MESSAGE {
                DialError::Restarting(refusal_error)
            } else {
                DialError::Refused(refusal_error)
            })
        }
        unexpected_frame => Err(build_unanswered_error(format!(
            "it answered {}",
            unexpected_frame.get_wire_name()
        ))),
    }
}

/// The failure for `request_answer`, an answer that does not belong to the
/// request that was sent.
#[must_use]
pub fn build_unexpected_request_answer_error(request_answer: &RemoteRequestAnswer) -> CliError {
    CliError::IpcUnavailable {
        detail: format_unexpected_remote_answer("the server", request_answer.get_wire_name()),
    }
}

/// `request_answer` with the texts of the server filtered by
/// [`sanitize_reported_text`]: a rejection's hint, the texts of each session, the
/// failure of a session that did not quit, and the build and failure of each
/// server.
fn filter_request_answer_text(request_answer: RemoteRequestAnswer) -> RemoteRequestAnswer {
    match request_answer {
        RemoteRequestAnswer::CommandResult(command_result) => {
            RemoteRequestAnswer::CommandResult(talk::filter_rejection_hint(command_result))
        }
        RemoteRequestAnswer::Sessions {
            mut session_overviews,
            unasked_session_count,
            unread_path_count,
        } => {
            for session_overview in &mut session_overviews {
                crate::discovery::filter_session_overview_text(session_overview);
            }
            RemoteRequestAnswer::Sessions {
                session_overviews,
                unasked_session_count,
                unread_path_count,
            }
        }
        RemoteRequestAnswer::SessionEnded(SessionEndReport::Stopped {
            kill_session_failure,
            session_process_id,
            stopped_process_count,
        }) => RemoteRequestAnswer::SessionEnded(SessionEndReport::Stopped {
            kill_session_failure: sanitize_reported_text(&kill_session_failure),
            session_process_id,
            stopped_process_count,
        }),
        RemoteRequestAnswer::ServerVersions(mut version_report) => {
            for server_version_row in &mut version_report.server_version_rows {
                match &mut server_version_row.build {
                    ServerBuild::Running {
                        version: build_text,
                    }
                    | ServerBuild::Unreachable { detail: build_text } => {
                        *build_text = sanitize_reported_text(build_text);
                    }
                    ServerBuild::Unnamed | ServerBuild::NotRunning => {}
                }
            }
            RemoteRequestAnswer::ServerVersions(version_report)
        }
        RemoteRequestAnswer::SessionStarted(started_session) => {
            RemoteRequestAnswer::SessionStarted(StartedSession {
                session_name: sanitize_reported_text(&started_session.session_name),
                ..started_session
            })
        }
        RemoteRequestAnswer::SessionNotStarted(SessionStartRefusal::NotStarted { reason }) => {
            RemoteRequestAnswer::SessionNotStarted(SessionStartRefusal::NotStarted {
                reason: sanitize_reported_text(&reason),
            })
        }
        text_free_answer @ (RemoteRequestAnswer::PaneListeningPorts { .. }
        | RemoteRequestAnswer::SessionNotStarted(
            SessionStartRefusal::OneSessionGrant,
        )
        | RemoteRequestAnswer::SessionEnded(SessionEndReport::Quit {
            ..
        })) => text_free_answer,
    }
}

/// What the saved servers answered in one sweep.
#[derive(Debug, Default)]
pub struct SavedServerSessions {
    /// The sessions, each beside the label of the server serving it, in the
    /// order of the server labels.
    pub session_rows: Vec<(String, RemoteSessionRow)>,
    /// The label of each server that answered and lets this machine start a
    /// session, in the same order.
    pub startable_server_labels: Vec<String>,
}

/// The sessions on every saved server that answered within 2 seconds, each
/// beside the label of the server serving it: its saved name, else its first
/// address.
///
/// Each saved server presents the secret it holds.
///
/// At most 16 saved servers are asked, all at once. When the store holds more,
/// one line on standard error names the count, and the rest add no row:
/// ``koshi: asking the first 16 of <count> saved servers. To reach the rest,
/// name one with `--remote <server>`.``.
///
/// A server with sessions that gave it no answer prints the line
/// [`format_unanswered_session_note`] gives, after `koshi: `.
///
/// Every other asked server prints one line on standard error and adds no row:
///
/// - a dial or listing that failed before the deadline: `koshi: <server>: <the
///   failure as a dial to it prints it>. Its sessions are not listed.`;
/// - no answer before the deadline: `koshi: <server> did not answer. Its
///   sessions are not listed.`;
/// - no fingerprint: ``koshi: <server> holds no certificate fingerprint, so it
///   is not dialled. Run `koshi invite` on that machine, then `koshi join
///   --invite` on this one.``.
#[must_use]
pub fn list_saved_server_session_rows() -> SavedServerSessions {
    let mut saved_server_sessions = SavedServerSessions::default();
    for reach in reach_all_saved_servers(REACH_TIMEOUT_DURATION) {
        match reach {
            Reach::Reached {
                server_label,
                remote_session_listing,
            } => {
                if let Some(unanswered_session_note) = format_unanswered_session_note(
                    &server_label,
                    remote_session_listing.unanswered_session_count,
                ) {
                    eprintln!("koshi: {unanswered_session_note}");
                }
                if remote_session_listing.has_whole_machine_grant {
                    saved_server_sessions
                        .startable_server_labels
                        .push(server_label.clone());
                }
                saved_server_sessions.session_rows.extend(
                    remote_session_listing
                        .session_rows
                        .into_iter()
                        .map(|remote_session_row| (server_label.clone(), remote_session_row)),
                );
            }
            Reach::Failed {
                server_label,
                failure_message,
            } => {
                eprintln!("koshi: {server_label}: {failure_message}. Its sessions are not listed.");
            }
            Reach::Unanswered { server_label } => {
                eprintln!("koshi: {server_label} did not answer. Its sessions are not listed.");
            }
            Reach::Unchecked { server_label } => eprintln!(
                "koshi: {}",
                format_missing_fingerprint_refusal(&server_label)
            ),
        }
    }
    saved_server_sessions
}

/// Ask every saved server for its sessions at once, and return inside
/// `reach_timeout` whatever the servers do.
///
/// `reach_timeout` is one deadline over the whole call, not a budget each
/// server gets. Each record is asked on its own thread. A thread still running at
/// the deadline is never joined; it writes no file.
///
/// At most 16 records are asked. The rest are named on stderr and left out.
///
/// A record holding no certificate fingerprint is [`Reach::Unchecked`], and no
/// secret is presented to it. Every other record presents the secret it holds.
///
/// A server whose dial or listing failed before the deadline is
/// [`Reach::Failed`], and a server still unanswered at the deadline is
/// [`Reach::Unanswered`], as [`probe_saved_server`] states. Every
/// record comes back as exactly one entry, sorted by server label. A store that
/// cannot be read reads as no saved servers.
///
/// What the answers change in the store ([`ReachStoreChange`]) is saved in one
/// write, as [`update_store_without_waiting`] writes it. A code whose answer is
/// not saved stays pending.
#[must_use]
fn reach_all_saved_servers(reach_timeout: Duration) -> Vec<Reach> {
    let reach_deadline = Instant::now() + reach_timeout;
    let Ok(private_data_directory) = resolve_private_data_directory() else {
        return Vec::new();
    };
    let Ok(saved_server_store) = load_saved_server_store_under_lock(&private_data_directory) else {
        return Vec::new();
    };

    let saved_server_count = saved_server_store.saved_servers.len();
    if saved_server_count > MAX_CONCURRENT_REACH_COUNT {
        eprintln!(
            "koshi: asking the first {MAX_CONCURRENT_REACH_COUNT} of {saved_server_count} saved servers. To reach the rest, name one with `--remote <server>`."
        );
    }

    let requested_server_labels: Vec<String> = saved_server_store
        .saved_servers
        .iter()
        .take(MAX_CONCURRENT_REACH_COUNT)
        .map(format_saved_server_label)
        .collect();

    let (reach_sender, reach_receiver) = mpsc::channel();
    let mut requested_server_count = 0usize;
    for saved_server_record in saved_server_store
        .saved_servers
        .into_iter()
        .take(MAX_CONCURRENT_REACH_COUNT)
    {
        let reach_sender = reach_sender.clone();
        let spawn_result = std::thread::Builder::new()
            .name("koshi-remote-reach".to_string())
            .spawn(move || {
                let _ = reach_sender.send(probe_saved_server(&saved_server_record, reach_deadline));
            });
        if spawn_result.is_ok() {
            requested_server_count += 1;
        }
    }
    drop(reach_sender);

    let mut received_reaches = Vec::with_capacity(requested_server_count);
    let mut store_changes: Vec<ReachStoreChange> = Vec::new();
    while received_reaches.len() < requested_server_count {
        let remaining_wait_duration = reach_deadline.saturating_duration_since(Instant::now());
        if remaining_wait_duration.is_zero() {
            break;
        }
        match reach_receiver.recv_timeout(remaining_wait_duration) {
            Ok((received_reach, reach_store_changes)) => {
                received_reaches.push(received_reach);
                store_changes.extend(reach_store_changes);
            }
            Err(_) => break,
        }
    }
    if !store_changes.is_empty() {
        update_store_without_waiting(&private_data_directory, |saved_server_store| {
            for store_change in store_changes {
                store_change.apply_to_store(saved_server_store);
            }
        });
    }
    complete_reach_results(received_reaches, requested_server_labels)
}

/// What the answer of one saved server changes in the saved-server store.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReachStoreChange {
    /// The server answered one code of the join that was pending in its record.
    InviteAnswered {
        /// The lasting secret the join asks for.
        granted_token: ConnectionToken,
        /// The code and its answer.
        invite_answer: InviteAnswer,
    },
    /// The server answered at another address than the one its dial started
    /// with.
    AddressReached {
        /// The certificate fingerprint of the server.
        certificate_fingerprint: String,
        /// The address that answered.
        reached_address: String,
    },
}

impl ReachStoreChange {
    /// Put this change in `saved_server_store`, which is not written.
    fn apply_to_store(self, saved_server_store: &mut ServerStore) {
        match self {
            ReachStoreChange::InviteAnswered {
                granted_token,
                invite_answer,
            } => {
                saved_server_store.settle_pending_join(&granted_token, invite_answer);
            }
            ReachStoreChange::AddressReached {
                certificate_fingerprint,
                reached_address,
            } => saved_server_store.mark_server_used(
                &certificate_fingerprint,
                &reached_address,
                SystemTime::now(),
            ),
        }
    }
}

/// The server one [`Reach`] is about, whatever it answered.
fn get_reach_server_label(reach: &Reach) -> &str {
    match reach {
        Reach::Reached { server_label, .. }
        | Reach::Failed { server_label, .. }
        | Reach::Unanswered { server_label }
        | Reach::Unchecked { server_label } => server_label,
    }
}

/// Every requested server as exactly one entry, sorted by server: the answers
/// in `received_reaches`, plus one [`Reach::Unanswered`] per label in
/// `requested_server_labels` that no answer names.
///
/// Example — `received_reaches` naming only `desk` with
/// `requested_server_labels` `["desk", "work"]` gives `desk`'s answer and
/// `Unanswered { server_label: "work" }`, in that order.
fn complete_reach_results(
    mut received_reaches: Vec<Reach>,
    mut requested_server_labels: Vec<String>,
) -> Vec<Reach> {
    for received_reach in &received_reaches {
        if let Some(removal_index) = requested_server_labels
            .iter()
            .position(|server_label| server_label == get_reach_server_label(received_reach))
        {
            requested_server_labels.remove(removal_index);
        }
    }
    received_reaches.extend(
        requested_server_labels
            .into_iter()
            .map(|server_label| Reach::Unanswered { server_label }),
    );
    received_reaches.sort_by(|left_reach, right_reach| {
        get_reach_server_label(left_reach).cmp(get_reach_server_label(right_reach))
    });
    received_reaches
}

/// Ask one saved server for its sessions, presenting the secret its record
/// holds as [`connect_remote_server`] does with the record's name, else its
/// first address. The codes of a join that is pending in the record are sent
/// first ([`request_join`]). When every code is refused, the server is asked with
/// the secret of its earlier grant, if the record holds one.
///
/// Gives the answer, and what it changes in the store. Writes no file.
///
/// A record holding no certificate fingerprint is [`Reach::Unchecked`] and is
/// not dialled. A join, a dial or a listing that fails before `reach_deadline`
/// is [`Reach::Failed`], carrying the `Display` of its [`CliError`]. One that
/// fails at or after `reach_deadline` is [`Reach::Unanswered`].
///
/// Each connection gets the time that is left until `reach_deadline` when it
/// starts, and so does the reply to the listing.
fn probe_saved_server(
    saved_server_record: &SavedServer,
    reach_deadline: Instant,
) -> (Reach, Vec<ReachStoreChange>) {
    let server_label = format_saved_server_label(saved_server_record);
    let Some(saved_certificate_fingerprint) =
        saved_server_record.certificate_fingerprint.as_deref()
    else {
        return (Reach::Unchecked { server_label }, Vec::new());
    };
    let mut store_changes = Vec::new();
    let build_failed_reach = |server_label: String, reach_error: CliError| {
        if Instant::now() >= reach_deadline {
            Reach::Unanswered { server_label }
        } else {
            Reach::Failed {
                server_label,
                failure_message: reach_error.to_string(),
            }
        }
    };
    let mut connection_token = &saved_server_record.connection_token;
    if let Some(pending_join) = &saved_server_record.pending_join {
        let has_earlier_secret = !saved_server_record.is_saved_by_pending_join();
        let remaining_wait_duration = reach_deadline.saturating_duration_since(Instant::now());
        let JoinRequestOutcome {
            invite_answers,
            join_error,
        } = request_join(saved_server_record, pending_join, remaining_wait_duration);
        let is_granted = invite_answers.iter().any(|invite_answer| {
            matches!(
                invite_answer.join_settlement,
                JoinSettlement::Granted { .. }
            )
        });
        if is_granted {
            connection_token = &pending_join.granted_token;
        }
        store_changes.extend(invite_answers.into_iter().map(|invite_answer| {
            ReachStoreChange::InviteAnswered {
                granted_token: pending_join.granted_token.clone(),
                invite_answer,
            }
        }));
        let reach_error = match join_error {
            Some(JoinRequestError::Unanswered(dial_error)) => Some(dial_error.into()),
            Some(JoinRequestError::Refused(refusal)) if !has_earlier_secret => Some(refusal),
            Some(JoinRequestError::Refused(_)) | None => None,
        };
        if let Some(reach_error) = reach_error {
            return (build_failed_reach(server_label, reach_error), store_changes);
        }
    }
    let remaining_wait_duration = reach_deadline.saturating_duration_since(Instant::now());
    let dial_addresses = saved_server_record.list_addresses_in_dial_order();
    let listing_result = connect_remote_server(
        &dial_addresses,
        connection_token,
        &server_label,
        saved_certificate_fingerprint,
        None,
        remaining_wait_duration,
        Some(remaining_wait_duration),
        None,
        || {},
    )
    .and_then(|mut remote_link| {
        let remote_session_listing = list_remote_sessions(&mut remote_link)?;
        Ok((remote_session_listing, remote_link.server_address))
    })
    .map_err(CliError::from);
    let reach = match listing_result {
        Ok((remote_session_listing, reached_address)) => {
            if reached_address != dial_addresses[0] {
                store_changes.push(ReachStoreChange::AddressReached {
                    certificate_fingerprint: saved_certificate_fingerprint.to_string(),
                    reached_address,
                });
            }
            Reach::Reached {
                server_label,
                remote_session_listing,
            }
        }
        Err(listing_error) => build_failed_reach(server_label, listing_error),
    };
    (reach, store_changes)
}

/// The sentence naming a remote frame the request cannot produce, in the
/// words [`talk::PeerWords::build_unexpected_wire_name_error`] uses for a
/// session-plane one.
///
/// `server_address` is the address dialled or `"the server"`;
/// `remote_frame_name` is the [`RemoteServerFrame`] variant that came back. `("desk.local:7654",
/// "Sessions")` gives `desk.local:7654 answered with an unexpected Sessions
/// reply`.
fn format_unexpected_remote_answer(server_address: &str, remote_frame_name: &str) -> String {
    format!("{server_address} answered with an unexpected {remote_frame_name} reply")
}

#[cfg(windows)]
mod console_key_reader;
pub mod dial_stage;
mod pending_join;
mod tailscale_join;

pub use pending_join::{complete_pending_join, prepare_saved_server, PendingJoinError};
pub use tailscale_join::{
    collect_tailscale_invite, find_tailscale_server, find_tailscale_server_of_saved,
    TailscaleServer, TailscaleServerMatch,
};

#[cfg(test)]
mod tests;
