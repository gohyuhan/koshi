//! The dialling side of remote access: reach the sessions on another
//! machine.
//!
//! A user names a server either by an address it listens on, `host:port`, or
//! by the name they saved it under. [`resolve_server`] turns what they typed
//! into one of the two, reading the saved-server store on this machine.
//! A server this machine has not saved also needs the fingerprint of the
//! certificate it must present, from `--certificate-fingerprint`. A saved one
//! carries its own, and a saved one holding none is not dialled.
//!
//! The secret from a grant never arrives as a command-line argument.
//! [`resolve_server_connection_token`] reads it from
//! `KOSHI_REMOTE_SECRET`, or asks for it at the terminal without printing
//! what is typed. A saved server presents the secret it holds, and
//! [`resolve_server`] refuses it when `KOSHI_REMOTE_SECRET` holds a secret no
//! saved server holds. The sweep of every saved server does not read
//! `KOSHI_REMOTE_SECRET`.
//!
//! [`connect_remote_server`] dials every address of the server, opens the TLS
//! stream to the first one whose certificate has the fingerprint it was given,
//! presents the secret there, and hands back a [`RemoteLink`] once the server
//! answers `Welcome`. [`connect_saved_server`] wraps
//! that with the store: a server reached for the first time is saved with the
//! fingerprint it was dialled with, and a saved one has its last-used time
//! stamped. A saved one that holds no name takes the name `--save-as` gives.
//! [`dial_stage`] names the stage a dial is in, which a
//! [`ProgressLine`] draws while a person waits for it.
//!
//! A [`SavedServerHandle`] follows one saved server for as long as a terminal,
//! a forward or a folder uses it, and gives the addresses the store holds at
//! the moment of each dial.
//!
//! From an open link a caller lists the sessions the secret reaches, attaches
//! to one, submits one command to one, or asks one to describe itself.
//! [`list_saved_server_session_rows`] asks every saved server at once and
//! returns, inside one deadline, the sessions of each server that answered.
//!
//! Every TLS and remote-frame detail stays inside this module. Callers name
//! sessions, secrets, addresses and certificate fingerprints, and never a
//! frame.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fs4::{FileExt, TryLockError};

use self::dial_stage::{format_dial_stage_text, DialStage};
use crate::progress_line::ProgressLine;

use koshi_core::action::ActionReference;
use koshi_core::command::{Command, CommandEnvelope, CommandResult, CommandSource};
use koshi_core::discovery::SessionOverview;
use koshi_core::ids::{ClientId, CommandId, SessionId};
use koshi_core::text::{is_refused_character, remove_refused_characters, sanitize_reported_text};
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::{
    ConnectionToken, IncomingResponse, IpcRequest, IpcRequestKind, IpcResult, MIN_PROTOCOL_VERSION,
    PROTOCOL_VERSION,
};
use koshi_ipc::remote_migration::migrate_saved_server_file;
use koshi_ipc::remote_servers::{
    resolve_server_store_lock_path, resolve_server_store_path, SavedServer, SavedServerLookup,
    ServerAddresses, ServerNameTakenError, ServerStore,
};
use koshi_ipc::remote_wire::{
    self, OpenedRemoteConnection, RemoteClientFrame, RemoteServerFrame, RemoteSessionRow,
    MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION, SESSION_NOT_ANSWERING_MESSAGE,
};
use koshi_ipc::router::{SessionSelector, ROUTER_RESTARTING_MESSAGE};
use koshi_ipc::tls::{format_certificate_fingerprint, CERTIFICATE_FINGERPRINT_PREFIX};
use koshi_ipc::transfer::TransferStop;
use koshi_ipc::transport::{parse_answer, FrameReader, FrameWriter};
use koshi_ipc::wire::WireName;
use serde_json::value::RawValue;

use crate::error::CliError;
use crate::ipc_client;
use crate::talk::{self, build_ipc_unavailable_error, build_peer_refusal_error};

/// The environment variable holding the secret from a grant, read before the
/// terminal is asked for one.
const SECRET_ENVIRONMENT_VARIABLE: &str = "KOSHI_REMOTE_SECRET";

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
    "another koshi is changing the saved servers; try again";

/// Which server an invocation talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerReference {
    /// A server this machine has saved, with its secret and the fingerprint
    /// its certificate must have.
    Saved(SavedServer),
    /// A server this machine has not saved, named by the address it listens
    /// on.
    New {
        /// Where the server listens, as `host:port`.
        server_address: String,
        /// The fingerprint the server's certificate must have, as 64
        /// lowercase hex characters.
        certificate_fingerprint: String,
    },
}

impl ServerReference {
    /// How this server is named in a message: its saved name when it has one,
    /// else the address it listens on.
    #[must_use]
    pub fn format_server_label(&self) -> String {
        match self {
            Self::Saved(saved_server) => format_saved_server_label(saved_server),
            Self::New { server_address, .. } => server_address.clone(),
        }
    }
}

/// The sentence that refuses to dial the saved server `saved_server_label`
/// names, which holds no certificate fingerprint.
///
/// Example — `desk` gives ``desk holds no certificate fingerprint, so it is
/// not dialled; run `koshi remote edit desk` and give the fingerprint `koshi
/// share grant` printed on that machine``.
fn format_missing_fingerprint_refusal(saved_server_label: &str) -> String {
    format!(
        "{saved_server_label} holds no certificate fingerprint, so it is not dialled; run \
         `koshi remote edit {saved_server_label}` and give the fingerprint `koshi share grant` \
         printed on that machine"
    )
}

/// How one saved server is named in a message: the name the user chose when
/// they chose one, else its first address, with every character
/// [`remove_refused_characters`] removes taken out. Example — the address
/// `"desk\u{7}.local:7654"` gives `desk.local:7654`.
#[must_use]
pub fn format_saved_server_label(saved_server: &SavedServer) -> String {
    remove_refused_characters(saved_server.get_server_reference())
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
}

/// Why one dial did not hand back a connection.
#[derive(Debug)]
pub enum DialError {
    /// The path to the server failed, and dialling again can succeed.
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
        /// The address the connection opened on, or `None` when it is the one
        /// the dial started with.
        newly_reached_address: Option<String>,
        /// The sessions, in the order the server sent them.
        session_rows: Vec<RemoteSessionRow>,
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

/// Save each of `reached_addresses` as the last reached address of the server
/// that holds it, with the current time as its last-used time
/// ([`ServerStore::mark_server_used`]), in the store under
/// `private_data_directory`.
///
/// Waits for no other koshi: when one holds the store's lock, nothing is saved.
/// A store that is not updated is one debug log line.
fn save_reached_addresses(private_data_directory: &Path, reached_addresses: &[String]) {
    let store_update_result = update_saved_server_store_in_directory(
        private_data_directory,
        Duration::ZERO,
        |saved_server_store| {
            for reached_address in reached_addresses {
                saved_server_store.mark_server_used(reached_address, SystemTime::now());
            }
            Ok(())
        },
    );
    if let Err(store_update_error) = store_update_result {
        tracing::debug!(%store_update_error, "the reached address was not saved");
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
/// reports; a lock still held at the deadline reads
/// `another koshi is changing the saved servers; try again`.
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

/// The server selector names: a saved record whose name or one of whose
/// addresses matches the selector, or a server this machine has not saved when
/// the selector is an address.
///
/// `certificate_fingerprint_text` is the value given with
/// `--certificate-fingerprint`, such as `sha256:` followed by 64 lowercase hex
/// characters, or `None` when none was given. A server this machine has not
/// saved needs it. A saved one takes it when it names the fingerprint the
/// record holds, and refuses any other.
///
/// A saved one is refused when `KOSHI_REMOTE_SECRET`, with its surrounding
/// whitespace trimmed, holds a secret that no saved server holds, or bytes that
/// are not UTF-8. An unset variable, an empty value, and a value any saved
/// server holds pass, and the saved one presents the secret it holds.
///
/// Example — `work` matches the record the user named `work`, and
/// `laptop.local:7654` with no matching record and a fingerprint given is
/// [`ServerReference::New`].
///
/// A selector that matches more than one record is refused, and no dial is
/// made.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the selector matches no record and is not an
/// address, when it matches more than one, when it matches a saved server and
/// a fingerprint other than the one that record holds is given, when it
/// matches a saved server and `KOSHI_REMOTE_SECRET` holds a secret no saved
/// server holds, when a given fingerprint fails
/// [`parse_certificate_fingerprint`], and when it is an address no record holds
/// and the fingerprint is missing.
/// [`CliError::IpcUnavailable`] when the saved-server store cannot be read.
pub fn resolve_server(
    server_selector_text: &str,
    certificate_fingerprint_text: Option<&str>,
) -> Result<ServerReference, CliError> {
    let (_, saved_server_store) = load_saved_server_store()?;
    let server_reference = resolve_server_reference(
        saved_server_store.find_saved_server(server_selector_text),
        server_selector_text,
        certificate_fingerprint_text,
    )?;
    if let ServerReference::Saved(saved_server) = &server_reference {
        validate_environment_secret(
            &saved_server_store.saved_servers,
            saved_server,
            std::env::var_os(SECRET_ENVIRONMENT_VARIABLE).as_deref(),
        )?;
    }
    Ok(server_reference)
}

/// The saved server that a row of [`list_saved_server_session_rows`] names by
/// `server_label`, its saved name or else its first address, as
/// [`resolve_server`] resolves it with no `--certificate-fingerprint`.
/// `KOSHI_REMOTE_SECRET` is not read.
///
/// # Errors
/// [`CliError::InvalidArgs`] when no single saved server answers to
/// `server_label`. [`CliError::IpcUnavailable`] when the saved-server store
/// cannot be read.
pub fn resolve_listed_server(server_label: &str) -> Result<ServerReference, CliError> {
    let (_, saved_server_store) = load_saved_server_store()?;
    resolve_server_reference(
        saved_server_store.find_saved_server(server_label),
        server_label,
        None,
    )
}

/// Why [`SavedServerHandle::refresh_saved_server`] found no single saved server.
/// The text names what happened.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SavedServerAtAddressError {
    /// The saved-server store holds no server at any of `server_addresses`: it
    /// was forgotten, or saved under another address.
    #[error(
        "no saved server is at {server_addresses} any more: it was forgotten, or saved under \
         another address"
    )]
    NotSaved {
        /// The addresses looked up.
        server_addresses: ServerAddresses,
    },
    /// More than one server in the saved-server store holds one of
    /// `server_addresses`.
    #[error("more than one saved server is at {server_addresses}")]
    SavedMoreThanOnce {
        /// The addresses looked up.
        server_addresses: ServerAddresses,
    },
    /// The saved-server store could not be read.
    #[error("the saved servers could not be read: {store_error_detail}")]
    StoreUnreadable {
        /// What reading the store reported, such as `another koshi is
        /// changing the saved servers; try again`.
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
/// the user can change its record: the store that holds it, and the addresses
/// its record held at the last look. Every clone shares those addresses.
#[derive(Debug, Clone)]
pub struct SavedServerHandle {
    /// The private data directory the saved-server store is under.
    private_data_directory: PathBuf,
    /// The addresses the record held when it was last found.
    known_addresses: Arc<Mutex<ServerAddresses>>,
}

impl SavedServerHandle {
    /// The handle of the saved server at `server_addresses`, in the store under
    /// `private_data_directory`. Reads no file.
    #[must_use]
    pub fn from_store_directory(
        private_data_directory: PathBuf,
        server_addresses: ServerAddresses,
    ) -> SavedServerHandle {
        SavedServerHandle {
            private_data_directory,
            known_addresses: Arc::new(Mutex::new(server_addresses)),
        }
    }

    /// The handle of the saved server at `server_addresses`, in the store of
    /// this machine's user. Reads no file.
    ///
    /// # Errors
    /// [`CliError::IpcUnavailable`] when the machine has no data directory.
    pub fn from_user_store(server_addresses: ServerAddresses) -> Result<Self, CliError> {
        Ok(SavedServerHandle::from_store_directory(
            resolve_private_data_directory()?,
            server_addresses,
        ))
    }

    /// The addresses the record held when it was last found.
    #[must_use]
    pub fn list_known_addresses(&self) -> ServerAddresses {
        self.known_addresses
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone()
    }

    /// The server the store holds now at one of the known addresses, read as
    /// [`load_saved_server_store_from_directory`] reads it. Its addresses
    /// become the known ones. `KOSHI_REMOTE_SECRET` is not read.
    ///
    /// One call at a time reads the store: a call on any clone waits for the one
    /// ahead of it, then reads the store as it is after that. The known
    /// addresses are the ones of the latest read.
    ///
    /// Example — `desk` was at `192.0.2.20:7654`. The user adds
    /// `100.101.102.103:7654`, and one call later removes `192.0.2.20:7654`. The
    /// next call finds `desk` at `100.101.102.103:7654`. Once `desk` is
    /// forgotten, a call gives [`SavedServerAtAddressError::NotSaved`].
    ///
    /// # Errors
    /// [`SavedServerAtAddressError::NotSaved`] when no saved server holds a
    /// known address, [`SavedServerAtAddressError::SavedMoreThanOnce`] when more
    /// than one does, [`SavedServerAtAddressError::StoreFromNewerKoshi`] when a
    /// newer koshi wrote the store, and
    /// [`SavedServerAtAddressError::StoreUnreadable`] carrying the reason when
    /// the store cannot be read otherwise. The known addresses
    /// stay as they were.
    pub fn refresh_saved_server(&self) -> Result<SavedServer, SavedServerAtAddressError> {
        let mut known_addresses = self
            .known_addresses
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        let saved_server_store =
            load_saved_server_store_from_directory(&self.private_data_directory)?;
        let mut servers_at_known_addresses =
            saved_server_store
                .saved_servers
                .into_iter()
                .filter(|saved_server| {
                    saved_server
                        .server_addresses
                        .has_address_in_common(&known_addresses)
                });
        let Some(saved_server) = servers_at_known_addresses.next() else {
            return Err(SavedServerAtAddressError::NotSaved {
                server_addresses: known_addresses.clone(),
            });
        };
        if servers_at_known_addresses.next().is_some() {
            return Err(SavedServerAtAddressError::SavedMoreThanOnce {
                server_addresses: known_addresses.clone(),
            });
        }
        drop(servers_at_known_addresses);
        known_addresses.clone_from(&saved_server.server_addresses);
        Ok(saved_server)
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
    /// single saved server holds it, and when another koshi holds the store's
    /// lock.
    ///
    /// Example — `desk` is at `192.0.2.20:7654` and `100.101.102.103:7654`, and
    /// a forward opens on the second one. The next dial starts with
    /// `100.101.102.103:7654`.
    pub fn save_reached_address(&self, dial_addresses: &[String], reached_address: &str) {
        if dial_addresses[0] != reached_address {
            save_reached_addresses(&self.private_data_directory, &[reached_address.to_string()]);
        }
    }
}

/// Refuse a dial to `saved_server` when `environment_secret`, the value of
/// `KOSHI_REMOTE_SECRET`, holds a secret that no server in `saved_servers`
/// holds.
///
/// The value is compared with its surrounding whitespace trimmed. An unset
/// variable, and a value that is empty once trimmed, give no secret, and pass.
/// A value that is not UTF-8 is refused.
///
/// Example — with `work` holding `aaaa` and `desk` holding `bbbb`, the values
/// `aaaa`, `bbbb`, and `aaaa` followed by a line break pass for `work`, and
/// `cccc` is refused.
///
/// # Errors
/// [`CliError::InvalidArgs`] naming `saved_server` and `koshi remote
/// set-secret` when the value holds a secret no saved server holds.
fn validate_environment_secret(
    saved_servers: &[SavedServer],
    saved_server: &SavedServer,
    environment_secret: Option<&OsStr>,
) -> Result<(), CliError> {
    let Some(environment_secret) = environment_secret else {
        return Ok(());
    };
    if let Some(environment_secret_text) = environment_secret.to_str() {
        let trimmed_secret_text = environment_secret_text.trim();
        if trimmed_secret_text.is_empty() {
            return Ok(());
        }
        let environment_token = ConnectionToken::from_secret(trimmed_secret_text);
        if saved_servers
            .iter()
            .any(|listed_server| listed_server.connection_token == environment_token)
        {
            return Ok(());
        }
    }
    let saved_server_label = format_saved_server_label(saved_server);
    Err(CliError::InvalidArgs {
        detail: format!(
            "{saved_server_label} holds a saved secret, and {SECRET_ENVIRONMENT_VARIABLE} gives \
             one that no saved server holds; run `koshi remote set-secret {saved_server_label}` \
             to replace the saved secret with it, or unset {SECRET_ENVIRONMENT_VARIABLE} to dial \
             with the saved one"
        ),
    })
}

/// Which server the selector names, given what the store said about it and
/// the text given with `--certificate-fingerprint`.
///
/// [`SavedServerLookup::Saved`] dials with the fingerprint that record holds.
/// It takes a `certificate_fingerprint_text` naming that fingerprint, and
/// refuses another one. A record holding no fingerprint takes any well-formed
/// `certificate_fingerprint_text`, and the dial refuses that record.
/// [`SavedServerLookup::NotSaved`] with an address shape dials with the
/// fingerprint `certificate_fingerprint_text` names, and refuses to go on
/// without one.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the selector names nothing and is not an
/// address, when it names more than one saved server, when it names a saved
/// server that holds a fingerprint other than the one
/// `certificate_fingerprint_text` names, when `certificate_fingerprint_text`
/// is `Some` and fails [`parse_certificate_fingerprint`], and when it is an
/// address nothing is saved under and `certificate_fingerprint_text` is
/// `None`.
fn resolve_server_reference(
    server_lookup: SavedServerLookup<'_>,
    server_selector_text: &str,
    certificate_fingerprint_text: Option<&str>,
) -> Result<ServerReference, CliError> {
    match server_lookup {
        SavedServerLookup::Saved(saved_server) => {
            let Some(certificate_fingerprint_text) = certificate_fingerprint_text else {
                return Ok(ServerReference::Saved(saved_server.clone()));
            };
            let certificate_fingerprint =
                parse_certificate_fingerprint(certificate_fingerprint_text)?;
            match saved_server.certificate_fingerprint.as_deref() {
                Some(saved_certificate_fingerprint)
                    if saved_certificate_fingerprint != certificate_fingerprint =>
                {
                    let saved_server_label = format_saved_server_label(saved_server);
                    Err(CliError::InvalidArgs {
                        detail: format!(
                            "{saved_server_label} expects the certificate fingerprint {}, and \
                             --certificate-fingerprint gives {}; run `koshi remote edit \
                             {saved_server_label}` to change the fingerprint it expects",
                            format_certificate_fingerprint(saved_certificate_fingerprint),
                            format_certificate_fingerprint(&certificate_fingerprint)
                        ),
                    })
                }
                // The fingerprint the record holds, or a record that holds none,
                // which the dial refuses.
                _ => Ok(ServerReference::Saved(saved_server.clone())),
            }
        }
        SavedServerLookup::Ambiguous => {
            Err(build_ambiguous_saved_server_error(server_selector_text))
        }
        SavedServerLookup::NotSaved if is_server_address(server_selector_text) => {
            let Some(certificate_fingerprint_text) = certificate_fingerprint_text else {
                return Err(CliError::InvalidArgs {
                    detail: format!(
                        "{server_selector_text} is not saved, so the fingerprint of its \
                         certificate is needed: add `--certificate-fingerprint <FINGERPRINT>` \
                         with the fingerprint `koshi share grant` printed on that machine"
                    ),
                });
            };
            Ok(ServerReference::New {
                server_address: server_selector_text.to_string(),
                certificate_fingerprint: parse_certificate_fingerprint(
                    certificate_fingerprint_text,
                )?,
            })
        }
        SavedServerLookup::NotSaved => {
            Err(build_saved_server_not_found_error(server_selector_text))
        }
    }
}

/// The refusal of `server_reference`, a word typed to name a saved server,
/// that no saved server answers to. A word that is 64 lowercase hex
/// characters once its surrounding whitespace is trimmed, the shape of a
/// secret, is not repeated.
///
/// Example — `work` gives ``no saved server is named work; run `koshi remote
/// list` ``.
#[must_use]
pub fn build_saved_server_not_found_error(server_reference: &str) -> CliError {
    let detail = if is_secret_shaped(server_reference) {
        "no saved server is named by the 64 hex characters given, the shape of a secret, and a \
         secret is never given here; run `koshi remote list`"
            .to_string()
    } else {
        format!("no saved server is named {server_reference}; run `koshi remote list`")
    };
    CliError::InvalidArgs { detail }
}

/// The refusal of `server_reference`, a word typed to name a saved server,
/// that more than one saved server answers to. A word that is 64 lowercase
/// hex characters once its surrounding whitespace is trimmed, the shape of a
/// secret, is not repeated.
///
/// Example — `work` gives ``work is the name of one saved server and the
/// address of another; run `koshi remote list` and name the one you mean``.
#[must_use]
pub fn build_ambiguous_saved_server_error(server_reference: &str) -> CliError {
    let detail = if is_secret_shaped(server_reference) {
        "the 64 hex characters given are the name of one saved server and the address of \
         another; run `koshi remote list` and name the one you mean"
            .to_string()
    } else {
        format!(
            "{server_reference} is the name of one saved server and the address of another; run \
             `koshi remote list` and name the one you mean"
        )
    };
    CliError::InvalidArgs { detail }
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

/// The 64 lowercase hex characters of the certificate fingerprint
/// `certificate_fingerprint_text` names, typed as `sha256:` followed by them,
/// the shape `koshi share grant` prints.
///
/// A refusal never repeats `certificate_fingerprint_text`. The refusal of a
/// text that is 64 lowercase hex characters once its surrounding whitespace
/// is trimmed says that this is the shape of a secret.
///
/// Example — `sha256:` followed by 64 `a` characters gives the 64 `a`
/// characters. 64 `a` characters alone, `SHA256:` followed by 64 `a`
/// characters, and `sha256:` followed by 63 `a` characters are refused.
///
/// # Errors
/// [`CliError::InvalidArgs`] naming the shape.
pub fn parse_certificate_fingerprint(
    certificate_fingerprint_text: &str,
) -> Result<String, CliError> {
    if let Some(certificate_fingerprint) =
        certificate_fingerprint_text.strip_prefix(CERTIFICATE_FINGERPRINT_PREFIX)
    {
        if is_32_byte_lowercase_hex(certificate_fingerprint) {
            return Ok(certificate_fingerprint.to_string());
        }
    }
    let shape_sentence = "a certificate fingerprint is sha256: followed by 64 lowercase hex \
                          characters, as `koshi share grant` prints it on the machine that serves";
    let refusal_detail = if is_secret_shaped(certificate_fingerprint_text) {
        format!(
            "{shape_sentence}. 64 hex characters alone is the shape of a secret, and a secret is \
             never given here"
        )
    } else {
        shape_sentence.to_string()
    };
    Err(CliError::InvalidArgs {
        detail: refusal_detail,
    })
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

/// Refuse a saved name that another saved server already answers to, by its
/// own name or one of its addresses
/// ([`ServerStore::find_other_server_holding_name`]). The server at
/// `server_addresses` may keep a name it holds. Reads the store.
///
/// # Errors
/// [`CliError::InvalidArgs`] when another server already answers to the saved
/// name. [`CliError::IpcUnavailable`] when the store cannot be read.
fn validate_save_as_is_free(
    saved_server_name: &str,
    server_addresses: &ServerAddresses,
) -> Result<(), CliError> {
    let (_, saved_server_store) = load_saved_server_store()?;
    match saved_server_store.find_other_server_holding_name(saved_server_name, server_addresses) {
        Some(name_holding_server) => Err(CliError::InvalidArgs {
            detail: ServerNameTakenError {
                server_name: saved_server_name.to_string(),
                server_addresses: name_holding_server.server_addresses.clone(),
            }
            .to_string(),
        }),
        None => Ok(()),
    }
}

/// The secret to present to the server at `server_address`.
///
/// `KOSHI_REMOTE_SECRET` is read first. With it unset, or holding bytes that
/// are not UTF-8, the terminal is asked for the secret and what is typed is
/// not printed. Surrounding whitespace is trimmed.
///
/// # Errors
/// [`CliError::InvalidArgs`] when nothing was given, and when the terminal
/// could not be read.
pub fn resolve_server_connection_token(server_address: &str) -> Result<ConnectionToken, CliError> {
    let secret_text = match std::env::var(SECRET_ENVIRONMENT_VARIABLE) {
        Ok(environment_secret_text) => environment_secret_text,
        Err(_) => read_terminal_secret(&format!("secret for {server_address}: "))?,
    };
    let trimmed_secret_text = secret_text.trim();
    if trimmed_secret_text.is_empty() {
        return Err(CliError::InvalidArgs {
            detail: format!(
                "no secret was given; set {SECRET_ENVIRONMENT_VARIABLE} or paste it when asked"
            ),
        });
    }
    Ok(ConnectionToken::from_secret(trimmed_secret_text))
}

/// Print `prompt` on standard error, then read one secret from the terminal
/// without printing what is typed, with surrounding whitespace trimmed. The
/// answer can be empty.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, when the
/// entry was interrupted with `0x03`, and when the input ended before an
/// answer arrived.
pub fn prompt_secret(prompt: &str) -> Result<String, CliError> {
    Ok(read_terminal_secret(prompt)?.trim().to_string())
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

/// Print `prompt` on standard error, then read one secret from the terminal
/// without printing what is typed.
///
/// The terminal is put in raw mode while the secret is typed, and a line break
/// follows on standard error once the secret is read. A terminal that cannot
/// be put in raw mode reads one plain line instead, which the terminal echoes.
fn read_terminal_secret(prompt: &str) -> Result<String, CliError> {
    eprint!("{prompt}");
    if crossterm::terminal::enable_raw_mode().is_err() {
        return read_terminal_line();
    }
    let hidden_line_read = read_hidden_terminal_line(&mut io::stdin().lock());
    let _ = crossterm::terminal::disable_raw_mode();
    eprintln!();
    hidden_line_read.map_err(build_prompt_error)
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
            0x03 => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the entry was interrupted",
                ))
            }
            0x7f | 0x08 => {
                entered_bytes.pop();
            }
            entered_byte => entered_bytes.push(entered_byte),
        }
    }
    Ok(String::from_utf8_lossy(&entered_bytes).into_owned())
}

/// A terminal that could not be printed to or read from.
fn build_prompt_error(io_error: io::Error) -> CliError {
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
/// whose secret `connection_token` is, or `None` for a secret given to this
/// dial. When the server does not admit the secret, the last step of the
/// refusal names `koshi remote set-secret <saved_server_label>`. With `None`
/// it names `koshi remote set-secret` for a saved server, or the secret given
/// when the next dial asks.
///
/// `expected_certificate_fingerprint` is the fingerprint the server's
/// certificate must have. An address presenting another certificate is refused
/// before `connection_token` is sent. The last step of that refusal names
/// `koshi remote edit <saved_server_label>`. With `None` it names
/// `--certificate-fingerprint`, or `koshi remote edit` for a saved server.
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
/// [`DialError::Unreachable`] when the connection could not be opened or the
/// exchange ran out of time. [`DialError::Refused`] when every address
/// presented a certificate that is not the expected one, the server did not
/// admit the secret, the remote protocol version it settled on is one this
/// build does not speak, or it answered something else.
#[allow(clippy::too_many_arguments)]
pub fn connect_remote_server(
    server_addresses: &[String],
    connection_token: &ConnectionToken,
    saved_server_label: Option<&str>,
    expected_certificate_fingerprint: &str,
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
    let opened_connection = remote_wire::open_remote_connection(
        server_addresses,
        expected_certificate_fingerprint,
        &remote_hello,
        dial_timeout,
        reply_timeout,
        transfer_stop,
        report_tls_handshake_done,
    )
    .map_err(|ipc_error| classify_dial_failure(ipc_error, saved_server_label))?;
    validate_remote_server_answer(
        &opened_connection.reached_address,
        saved_server_label,
        &opened_connection.opening_answer,
    )?;
    Ok(RemoteLink {
        frame_reader: opened_connection.frame_reader,
        frame_writer: opened_connection.frame_writer,
        server_address: opened_connection.reached_address,
    })
}

/// How one dial's transport failure classifies. A certificate that is not the
/// expected one, at every address dialled, is [`DialError::Refused`]. Every
/// other transport failure is [`DialError::Unreachable`], a dial where one
/// address presented another certificate and one did not answer included.
///
/// A message that names `koshi remote edit` names `saved_server_label` as the
/// saved server whose fingerprint it changes. The message is
/// [`build_ipc_unavailable_error`]'s either way.
fn classify_dial_failure(ipc_error: IpcError, saved_server_label: Option<&str>) -> DialError {
    match ipc_error {
        IpcError::CertificateMismatch {
            server_address,
            expected_certificate_fingerprint,
            presented_certificate_fingerprint,
            ..
        } => DialError::Refused(build_ipc_unavailable_error(IpcError::CertificateMismatch {
            server_address,
            expected_certificate_fingerprint,
            presented_certificate_fingerprint,
            saved_server_label: saved_server_label.map(str::to_string),
        })),
        IpcError::NoServerAddressAnswered {
            address_failures, ..
        } => {
            let is_every_certificate_refused = address_failures.iter().all(|address_failure| {
                matches!(
                    address_failure.address_error,
                    IpcError::CertificateMismatch { .. }
                )
            });
            let dial_failure = build_ipc_unavailable_error(IpcError::NoServerAddressAnswered {
                server_label: saved_server_label.map(str::to_string),
                address_failures,
            });
            if is_every_certificate_refused {
                DialError::Refused(dial_failure)
            } else {
                DialError::Unreachable(dial_failure)
            }
        }
        _ => DialError::Unreachable(build_ipc_unavailable_error(ipc_error)),
    }
}

/// `Ok(())` when `remote_server_frame` is a `Welcome` carrying a remote
/// protocol version between [`MIN_REMOTE_PROTOCOL_VERSION`] and
/// [`REMOTE_PROTOCOL_VERSION`], else the [`DialError::Refused`] to report.
///
/// A `Refused` frame carrying
/// [`REMOTE_REFUSED`](koshi_ipc::remote_wire::REMOTE_REFUSED) gives a refusal
/// that names these causes, in this order, and the steps for them:
///
/// - The token expired, was revoked, or was never granted on that machine, or
///   that machine already serves as many remote connections as it admits:
///   `koshi share list` there shows when each grant expires or was revoked.
///   Run `koshi share grant` there, then store the new secret with `koshi
///   remote set-secret <saved_server_label>` when `saved_server_label` is
///   `Some`. With `None` the step reads: store the new secret with `koshi
///   remote set-secret` for a saved server, or give it when the next dial
///   asks.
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
/// The refusal of a server that runs a newer release carries
/// [`CliError::OutdatedKoshi`], and of one that runs an older release
/// [`CliError::OutdatedServer`]. Every other refusal built here carries
/// [`CliError::Runtime`].
///
/// Example — a `Refused` frame carrying `"the session is gone"` from
/// `desk.local:7654` reads `"the session is gone (server desk.local:7654)"`.
/// A frame carrying `"\u{1b}[2Jgone"` reads `"gone (server desk.local:7654)"`.
fn validate_remote_server_answer(
    server_address: &str,
    saved_server_label: Option<&str>,
    remote_server_frame: &RemoteServerFrame,
) -> Result<(), DialError> {
    match remote_server_frame {
        RemoteServerFrame::Welcome {
            remote_protocol_version,
        } if (MIN_REMOTE_PROTOCOL_VERSION..=REMOTE_PROTOCOL_VERSION)
            .contains(remote_protocol_version) =>
        {
            Ok(())
        }
        RemoteServerFrame::Welcome {
            remote_protocol_version,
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
                    "the token expired, was revoked, or was never granted on that machine, or \
                     that machine already serves as many remote connections as it admits",
                    "",
                ),
                None => (
                    "the token expired, was revoked, or was never granted on that machine, that \
                     machine already serves as many remote connections as it admits, or it runs \
                     koshi 0.3.0 or 0.4.0, which cannot read this koshi's request",
                    ". if that machine runs koshi 0.3.0 or 0.4.0, update koshi there",
                ),
            };
            let new_secret_step = match saved_server_label {
                Some(saved_server_label) => {
                    format!("`koshi remote set-secret {saved_server_label}`")
                }
                None => "`koshi remote set-secret` for a saved server, or give it when the next \
                         dial asks"
                    .to_string(),
            };
            Err(DialError::Refused(CliError::Runtime {
                detail: format!(
                    "the server {server_address} did not admit the connection: {refusal_causes}. \
                     `koshi share list` on that machine shows when each grant expires or was \
                     revoked. to replace the token, run `koshi share grant` there, then store \
                     the new secret with {new_secret_step}{previous_release_step}"
                ),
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
        RemoteServerFrame::Sessions { .. } => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(server_address, "Sessions"),
        })),
        RemoteServerFrame::Bridged { .. } => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(server_address, "Bridged"),
        })),
        RemoteServerFrame::TransferWaiting { .. } => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(server_address, "TransferWaiting"),
        })),
        RemoteServerFrame::ForwardAdmitted { .. } => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(server_address, "ForwardAdmitted"),
        })),
        RemoteServerFrame::FileServiceAdmitted { .. } => {
            Err(DialError::Refused(CliError::Runtime {
                detail: format_unexpected_remote_answer(server_address, "FileServiceAdmitted"),
            }))
        }
        RemoteServerFrame::InviteRedeemed { .. } => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(server_address, "InviteRedeemed"),
        })),
        RemoteServerFrame::InviteRefused { .. } => Err(DialError::Refused(CliError::Runtime {
            detail: format_unexpected_remote_answer(server_address, "InviteRefused"),
        })),
    }
}

/// Open a connection to the server argument, saving what the next
/// connection needs.
///
/// A saved server presents the secret its record holds and expects the
/// fingerprint its record holds. Its last-used time and the address the
/// connection opened on are stamped once the connection opens. A record holding
/// no fingerprint is refused, and nothing is dialled. A store that will not
/// take the stamp leaves a log line and the connection stands.
///
/// A server reached for the first time asks for its secret ([`resolve_server_connection_token`]),
/// expects the fingerprint its [`ServerReference::New`] carries, and is saved
/// with that fingerprint under `save_as` once it admits the connection. A store
/// that will not take that record fails the call.
///
/// `save_as` is the name the server is saved under. A `save_as` that
/// [`validate_saved_server_name`] refuses is refused first, whatever the
/// server holds, and nothing is dialled. A saved server that holds
/// no name takes it once it admits the connection, and the stamp goes into the
/// same write. A store that will not take that
/// name fails the call. A saved server that holds `save_as` already is dialled
/// as with no `save_as`. A saved server that holds another name refuses
/// `save_as`, and nothing is dialled.
///
/// `reply_timeout` and `transfer_stop` are passed straight to
/// [`connect_remote_server`].
///
/// `dial_progress_line`, when given, draws
/// [`DialStage::Connecting`] with
/// the server's saved name, else its first address, right before the dial, after
/// any secret was asked for, and
/// [`DialStage::Authenticating`]
/// once the TLS handshake ends.
///
/// The saved record comes back alongside the connection.
///
/// # Errors
/// Whatever [`connect_remote_server`] reports. [`DialError::Refused`] carrying
/// [`CliError::InvalidArgs`] when [`validate_saved_server_name`] refuses
/// `save_as`, when `save_as` differs from the name a saved
/// server holds, when a saved server holds no fingerprint, when the name cannot be
/// given to that address, when the saved server changed while the connection
/// opened, and when no secret was given; carrying
/// [`CliError::IpcUnavailable`] when the record could not be saved.
pub fn connect_saved_server(
    server_reference: &ServerReference,
    save_as: Option<&str>,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    mut dial_progress_line: Option<&mut ProgressLine>,
) -> Result<(RemoteLink, SavedServer), DialError> {
    if let Some(save_as_name) = save_as {
        validate_saved_server_name(save_as_name).map_err(DialError::Refused)?;
    }
    match server_reference {
        ServerReference::Saved(saved_server_record) => {
            let server_name_to_give = match (save_as, saved_server_record.server_name.as_deref()) {
                (Some(save_as_name), None) => {
                    validate_save_as_is_free(save_as_name, &saved_server_record.server_addresses)
                        .map_err(DialError::Refused)?;
                    Some(save_as_name)
                }
                (Some(save_as_name), Some(saved_server_name))
                    if save_as_name != saved_server_name =>
                {
                    return Err(DialError::Refused(CliError::InvalidArgs {
                        detail: format!(
                            "{} is already saved as {saved_server_name}; run `koshi remote \
                                 edit {saved_server_name}` to rename it to {save_as_name}",
                            saved_server_record.server_addresses
                        ),
                    }));
                }
                // No `save_as`, or `save_as` names the name the record holds.
                _ => None,
            };
            if let Some(dial_progress_line) = dial_progress_line.as_deref_mut() {
                dial_progress_line.show_text(&format_dial_stage_text(DialStage::Connecting {
                    server_label: &format_saved_server_label(saved_server_record),
                }));
            }
            let remote_link =
                dial_saved_server(saved_server_record, reply_timeout, transfer_stop, || {
                    show_authenticating_stage(dial_progress_line);
                })?;
            let connection_opened_at = SystemTime::now();
            if let Some(save_as_name) = server_name_to_give {
                let named_saved_server = update_saved_server_store(|saved_server_store| {
                    name_saved_server(
                        saved_server_store,
                        &remote_link.server_address,
                        save_as_name,
                        connection_opened_at,
                    )
                })
                .map_err(DialError::Refused)?;
                return Ok((remote_link, named_saved_server));
            }
            let store_update_result = update_saved_server_store(|saved_server_store| {
                saved_server_store
                    .mark_server_used(&remote_link.server_address, connection_opened_at);
                Ok(())
            });
            if let Err(store_update_error) = store_update_result {
                tracing::warn!(%store_update_error, "the record was not updated");
            }
            let mut updated_saved_server = saved_server_record.clone();
            updated_saved_server.last_used_at = Some(connection_opened_at);
            updated_saved_server.last_reached_address = Some(remote_link.server_address.clone());
            Ok((remote_link, updated_saved_server))
        }
        ServerReference::New {
            server_address,
            certificate_fingerprint,
        } => {
            let server_addresses = ServerAddresses::from_single_address(server_address.clone());
            if let Some(save_as_name) = save_as {
                validate_save_as_is_free(save_as_name, &server_addresses)
                    .map_err(DialError::Refused)?;
            }
            let connection_token =
                resolve_server_connection_token(server_address).map_err(DialError::Refused)?;
            if let Some(dial_progress_line) = dial_progress_line.as_deref_mut() {
                dial_progress_line.show_text(&format_dial_stage_text(DialStage::Connecting {
                    server_label: server_address,
                }));
            }
            let remote_link = connect_remote_server(
                server_addresses.list_addresses(),
                &connection_token,
                None,
                certificate_fingerprint,
                DIAL_TIMEOUT_DURATION,
                reply_timeout,
                transfer_stop,
                || show_authenticating_stage(dial_progress_line),
            )?;
            let connection_opened_at = SystemTime::now();
            let new_saved_server = SavedServer {
                server_name: save_as.map(str::to_string),
                server_addresses,
                last_reached_address: Some(remote_link.server_address.clone()),
                connection_token,
                certificate_fingerprint: Some(certificate_fingerprint.clone()),
                added_at: connection_opened_at,
                last_used_at: Some(connection_opened_at),
            };
            update_saved_server_store(|saved_server_store| {
                saved_server_store
                    .save_server(new_saved_server.clone())
                    .map_err(|taken_server_address| CliError::InvalidArgs {
                        detail: taken_server_address.to_string(),
                    })
            })
            .map_err(DialError::Refused)?;
            Ok((remote_link, new_saved_server))
        }
    }
}

/// Draw [`DialStage::Authenticating`] on `dial_progress_line` when it is
/// given.
fn show_authenticating_stage(dial_progress_line: Option<&mut ProgressLine>) {
    if let Some(dial_progress_line) = dial_progress_line {
        dial_progress_line.show_text(&format_dial_stage_text(DialStage::Authenticating));
    }
}

/// Give the saved server that holds `reached_address` the name `server_name`,
/// the last-used time `last_used_at` and the last reached address
/// `reached_address`, and return that server as `server_store` now holds it.
///
/// The server must hold no name, or `server_name` already. Its secret, its
/// fingerprint and its added time stay as `server_store` holds them. It moves
/// to the end of `saved_servers`, as [`ServerStore::save_server`] places every
/// server it saves. A refusal leaves `server_store` as it was.
///
/// The store is not written; the caller does that.
///
/// # Errors
/// [`CliError::InvalidArgs`] when no single saved server is at `reached_address`,
/// when that server holds another name, and when another saved server answers
/// to `server_name`.
fn name_saved_server(
    server_store: &mut ServerStore,
    reached_address: &str,
    server_name: &str,
    last_used_at: SystemTime,
) -> Result<SavedServer, CliError> {
    let changed_server_error = CliError::InvalidArgs {
        detail: format!(
            "{reached_address} changed while this connection opened, so it was not named \
             {server_name}; run the command again"
        ),
    };
    let SavedServerLookup::Saved(stored_saved_server) =
        server_store.find_saved_server(reached_address)
    else {
        return Err(changed_server_error);
    };
    if stored_saved_server
        .server_name
        .as_deref()
        .is_some_and(|stored_server_name| stored_server_name != server_name)
    {
        return Err(changed_server_error);
    }
    let named_saved_server = SavedServer {
        server_name: Some(server_name.to_string()),
        last_used_at: Some(last_used_at),
        last_reached_address: Some(reached_address.to_string()),
        ..stored_saved_server.clone()
    };
    server_store
        .save_server(named_saved_server.clone())
        .map_err(|name_taken_error| CliError::InvalidArgs {
            detail: name_taken_error.to_string(),
        })?;
    Ok(named_saved_server)
}

/// Open a connection to the saved server `saved_server_record` names,
/// presenting the secret its record holds and expecting the fingerprint its
/// record holds, as [`connect_remote_server`] does with the record's name,
/// else its first address, [`DIAL_TIMEOUT_DURATION`], `reply_timeout`,
/// `transfer_stop` and `report_tls_handshake_done`. The saved-server store
/// is not read or written.
///
/// # Errors
/// [`DialError::Refused`] carrying [`CliError::InvalidArgs`] when the record
/// holds no fingerprint, and nothing is dialled. Whatever
/// [`connect_remote_server`] reports.
fn dial_saved_server(
    saved_server_record: &SavedServer,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    report_tls_handshake_done: impl FnOnce(),
) -> Result<RemoteLink, DialError> {
    let Some(saved_certificate_fingerprint) =
        saved_server_record.certificate_fingerprint.as_deref()
    else {
        return Err(DialError::Refused(CliError::InvalidArgs {
            detail: format_missing_fingerprint_refusal(&format_saved_server_label(
                saved_server_record,
            )),
        }));
    };
    connect_remote_server(
        &saved_server_record.list_addresses_in_dial_order(),
        &saved_server_record.connection_token,
        Some(&format_saved_server_label(saved_server_record)),
        saved_certificate_fingerprint,
        DIAL_TIMEOUT_DURATION,
        reply_timeout,
        transfer_stop,
        report_tls_handshake_done,
    )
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
) -> Result<Vec<RemoteSessionRow>, DialError> {
    let build_link_failure =
        |ipc_error| DialError::Unreachable(build_ipc_unavailable_error(ipc_error));
    remote_link
        .frame_writer
        .send(&RemoteClientFrame::List)
        .map_err(build_link_failure)?;
    match remote_link
        .frame_reader
        .recv::<RemoteServerFrame>()
        .map_err(build_link_failure)?
    {
        RemoteServerFrame::Sessions { session_rows } => Ok(session_rows),
        RemoteServerFrame::Refused { message, .. } => Err(DialError::Refused(CliError::Runtime {
            detail: sanitize_reported_text(&message),
        })),
        RemoteServerFrame::Welcome { .. } => Err(DialError::Refused(CliError::IpcUnavailable {
            detail: format_unexpected_remote_answer("the server", "Welcome"),
        })),
        RemoteServerFrame::Bridged { .. } => Err(DialError::Refused(CliError::IpcUnavailable {
            detail: format_unexpected_remote_answer("the server", "Bridged"),
        })),
        RemoteServerFrame::TransferWaiting { .. } => {
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: format_unexpected_remote_answer("the server", "TransferWaiting"),
            }))
        }
        RemoteServerFrame::ForwardAdmitted { .. } => {
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: format_unexpected_remote_answer("the server", "ForwardAdmitted"),
            }))
        }
        RemoteServerFrame::FileServiceAdmitted { .. } => {
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: format_unexpected_remote_answer("the server", "FileServiceAdmitted"),
            }))
        }
        RemoteServerFrame::InviteRedeemed { .. } => {
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: format_unexpected_remote_answer("the server", "InviteRedeemed"),
            }))
        }
        RemoteServerFrame::InviteRefused { .. } => {
            Err(DialError::Refused(CliError::IpcUnavailable {
                detail: format_unexpected_remote_answer("the server", "InviteRefused"),
            }))
        }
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
/// For a refusal, what [`read_forwarded_hello_answer`] gives an Attach.
/// [`DialError::Refused`] for any other first frame, and
/// [`DialError::from_session_refusal`] of a Hello answer that refuses the
/// connection.
pub fn open_remote_transfer(
    remote_link: RemoteLink,
    session_selector: &SessionSelector,
    link_timeout: Duration,
    mut report_transfer_wait: impl FnMut(u32),
) -> Result<(FrameReader, FrameWriter), DialError> {
    let RemoteLink {
        mut frame_reader,
        mut frame_writer,
        server_address,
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
                refusal_message,
                &server_address,
                session_selector,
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
/// `server_address` is the address of the serving machine. Every refusal read
/// here names it.
///
/// Two senders write the first frame: the serving machine writes a refusal
/// when it does not attach the caller, and otherwise its `Bridged`. The frame
/// after `Bridged` is the session server's own answer, arriving unread through
/// the bridge. Each frame is held as its JSON text and parsed as a remote
/// frame first, then as an [`IncomingResponse`].
///
/// Example — a `Refused` frame carrying [`ROUTER_RESTARTING_MESSAGE`] is
/// [`DialError::Restarting`]. One carrying
/// [`SESSION_NOT_ANSWERING_MESSAGE`] from `desk.local:7654` for the selector
/// `quiet-lake` is [`DialError::Refused`] reading `session quiet-lake did not
/// answer on the server desk.local:7654`, and one carrying any other sentence
/// reads `the token saved for the server desk.local:7654 does not reach
/// session quiet-lake`. An answer from a koshi 0.4.0 session
/// `quiet-lake` is [`DialError::Refused`] reading `session quiet-lake answered
/// in the format of koshi 0.4.0 or older, which this koshi cannot talk to; on
/// the machine that serves it, the user who started it runs: koshi
/// restart-servers`.
///
/// # Errors
/// [`DialError::Unreachable`] when the frame could not be read at all.
/// [`DialError::Restarting`] for a refusal carrying
/// [`ROUTER_RESTARTING_MESSAGE`]. [`DialError::Refused`] for every other
/// refusal, for a first frame that is neither a refusal nor a `Bridged`, for
/// an answer from a session that koshi 0.1.0 to 0.4.0 started, and for an
/// answer that parses as neither, carrying the parse error filtered by
/// [`sanitize_reported_text`].
pub fn read_forwarded_hello_answer(
    frame_reader: &mut FrameReader,
    server_address: &str,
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
                refusal_message,
                server_address,
                session_selector,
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
        return Err(DialError::Refused(CliError::InvalidArgs {
            detail: format_missing_fingerprint_refusal(&saved_server_label),
        }));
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
    } = remote_wire::open_remote_connection(
        &dial_addresses,
        expected_certificate_fingerprint,
        &transfer_hello,
        JOIN_TIMEOUT_DURATION,
        None,
        transfer_stop,
        || {},
    )
    .map_err(|ipc_error| classify_dial_failure(ipc_error, Some(&saved_server_label)))?;
    read_transfer_connection_answers(
        &mut frame_reader,
        opening_answer,
        &reached_address,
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
/// `desk.local:7654` reads `the server desk.local:7654 did not admit the
/// transfer connection: the attach that holds its ticket has ended`.
///
/// # Errors
/// [`DialError::Unreachable`] when a frame could not be read.
/// [`DialError::Restarting`] for a refusal carrying
/// [`ROUTER_RESTARTING_MESSAGE`]. [`DialError::Refused`] for every other
/// refusal, a `Welcome` naming a version this build does not speak, any other
/// frame, and a Hello answer that refuses the connection.
fn read_transfer_connection_answers(
    frame_reader: &mut FrameReader,
    first_server_frame: RemoteServerFrame,
    server_address: &str,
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
                    "the server {server_address} did not admit the transfer connection: the \
                     attach that holds its ticket has ended"
                ),
            }));
        }
        _ => validate_remote_server_answer(server_address, None, &server_frame)?,
    }
    frame_reader.set_deadline(Some(Instant::now() + JOIN_TIMEOUT_DURATION));
    let hello_answer_frame: Box<RawValue> = frame_reader.recv().map_err(build_link_failure)?;
    if let Ok(RemoteServerFrame::Refused {
        message: refusal_message,
        ..
    }) = serde_json::from_str(hello_answer_frame.get())
    {
        return Err(build_forwarded_attach_refusal(
            refusal_message,
            server_address,
            session_selector,
        ));
    }
    let hello_response = parse_forwarded_hello_answer(&hello_answer_frame, session_selector)?;
    talk::parse_session_hello_answer(hello_response).map_err(DialError::Refused)?;
    frame_reader.set_deadline(None);
    Ok(())
}

/// The error a refusal frame carrying `refusal_message` gives an Attach for
/// `session_selector` on `server_address`, as
/// [`read_forwarded_hello_answer`] states.
fn build_forwarded_attach_refusal(
    refusal_message: String,
    server_address: &str,
    session_selector: &SessionSelector,
) -> DialError {
    if refusal_message == ROUTER_RESTARTING_MESSAGE {
        return DialError::Restarting(CliError::IpcUnavailable {
            detail: refusal_message,
        });
    }
    if refusal_message == SESSION_NOT_ANSWERING_MESSAGE {
        return DialError::Refused(CliError::Runtime {
            detail: format!(
                "session {} did not answer on the server {server_address}",
                format_session_selector_name(session_selector)
            ),
        });
    }
    DialError::Refused(CliError::Runtime {
        detail: format!(
            "the token saved for the server {server_address} does not reach session {}",
            format_session_selector_name(session_selector)
        ),
    })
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
                "session {} answered in the format of koshi 0.4.0 or older, which this koshi \
                 cannot talk to; on the machine that serves it, the user who started it runs: \
                 koshi restart-servers",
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
/// Example — a remote `koshi attach work` whose router answers restarting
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

/// Submit `command` to the session `session_id` on the saved server
/// `saved_server_record` names, and hand back the dispatcher's result.
///
/// The command's source is [`CommandSource::ExternalCli`] carrying `session_id`
/// and `client_id`. A pane-creating command carrying no working directory
/// keeps none. A rejection's hint is filtered by [`sanitize_reported_text`].
///
/// Naming a `client_id` changes nothing about the exchange: the session's Hello
/// answer settles the version either way, and a session that settled on a
/// version this build does not speak is refused before the command is written.
///
/// The command goes inside a `Prepare`. Once the session answers `Prepared`, a
/// `Commit` runs it, and the `Commit`'s answer has [`REPLY_TIMEOUT_DURATION`]
/// from the moment it is written. Example: a session whose dispatcher stays
/// busy past the reply timeout never runs the command, and this gives
/// [`CliError::IpcUnavailable`].
///
/// A session that refuses the `Prepare` or the `Commit` with `Restarting`
/// did not run the command, and is dialled again through
/// [`dial_through_router_restart`] until
/// [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION)
/// has passed.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the saved record holds no fingerprint, and
/// nothing is dialled. The error inside what [`connect_remote_server`] reports,
/// and [`CliError::IpcUnavailable`] when the exchange failed before the
/// `Commit`, or the `Prepare` got an answer that is neither `Prepared` nor a
/// refusal: the command never runs. [`CliError::CommittedRequestUnanswered`]
/// when the `Commit` got no answer, or an answer that is not the command's
/// result: the command may run. [`CliError::SessionRestarting`] when the
/// session still refuses once the restart window has passed.
pub fn submit_remote_command(
    saved_server_record: &SavedServer,
    session_id: SessionId,
    client_id: Option<ClientId>,
    command: Command,
) -> Result<CommandResult, CliError> {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_external_cli(Some(session_id), client_id),
        command,
    );
    submit_remote_prepared_request(
        saved_server_record,
        session_id,
        IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(command_envelope),
            fired_action: None,
        },
    )
}

/// Ask the session `session_id` on the saved server `saved_server_record`
/// names to have the client `client_id` run `action_reference`, a
/// viewer-local action such as `core:toggle-notification-center`, and hand
/// back the answer: `Ok` once that client ran the action, else the rejection
/// that names the cause. With no `client_id`, the session picks its acting
/// client.
///
/// Same exchange, timeouts, restart handling and errors as
/// [`submit_remote_command`], with a `RunClientAction` inside the `Prepare`.
/// The session answers within 5 s of the request, inside
/// [`REPLY_TIMEOUT_DURATION`].
pub fn submit_remote_client_action(
    saved_server_record: &SavedServer,
    session_id: SessionId,
    client_id: Option<ClientId>,
    action_reference: &ActionReference,
) -> Result<CommandResult, CliError> {
    submit_remote_prepared_request(
        saved_server_record,
        session_id,
        IpcRequestKind::RunClientAction {
            command_id: CommandId::new(),
            command_source: CommandSource::from_external_cli(Some(session_id), client_id),
            action_reference: action_reference.clone(),
        },
    )
}

/// The command result the session `session_id` on the saved server
/// `saved_server_record` names answers to `prepared_request_kind`, handed
/// over inside a `Prepare` and run with a `Commit`, as
/// [`submit_remote_command`] states.
fn submit_remote_prepared_request(
    saved_server_record: &SavedServer,
    session_id: SessionId,
    prepared_request_kind: IpcRequestKind,
) -> Result<CommandResult, CliError> {
    let prepare_request = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::Prepare(Box::new(prepared_request_kind)),
    };
    run_remote_session_exchange(
        saved_server_record,
        session_id,
        &prepare_request,
        |frame_reader, frame_writer, prepare_result| {
            let command_ipc_result = ipc_client::commit_after_prepare_answer(
                prepare_result,
                frame_reader,
                frame_writer,
                Some(REPLY_TIMEOUT_DURATION),
            )?;
            match command_ipc_result {
                IpcResult::CommandResult(command_result) => {
                    Ok(talk::filter_rejection_hint(command_result))
                }
                IpcResult::Error(ipc_error_payload) => {
                    Err(build_peer_refusal_error(&ipc_error_payload))
                }
                unexpected_ipc_result => Err(CliError::CommittedRequestUnanswered {
                    detail: talk::SESSION_PEER_WORDS
                        .format_unexpected_reply_detail(unexpected_ipc_result.get_wire_name()),
                }),
            }
        },
    )
}

/// Ask the session `session_id` on the saved server `saved_server_record`
/// names one prepared request and hand back its raw answer, as the
/// prepared command exchange does but without the
/// command-result shape: the forward starts and pane-port lists this
/// row adds answer with their own result variants.
pub fn submit_remote_forward_request(
    saved_server_record: &SavedServer,
    session_id: SessionId,
    prepared_request_kind: IpcRequestKind,
) -> Result<IpcResult, CliError> {
    let prepare_request = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::Prepare(Box::new(prepared_request_kind)),
    };
    run_remote_session_exchange(
        saved_server_record,
        session_id,
        &prepare_request,
        |frame_reader, frame_writer, prepare_result| {
            let ipc_result = ipc_client::commit_after_prepare_answer(
                prepare_result,
                frame_reader,
                frame_writer,
                Some(REPLY_TIMEOUT_DURATION),
            )?;
            match ipc_result {
                IpcResult::Error(ipc_error_payload) => {
                    Err(build_peer_refusal_error(&ipc_error_payload))
                }
                answer_result => Ok(answer_result),
            }
        },
    )
}

/// Ask the session `session_id` on the saved server `saved_server_record`
/// names to describe itself in full: tabs, panes, and attached clients.
///
/// Sends [`IpcRequestKind::Discovery`] over one remote connection of its own.
/// The answer passes through
/// [`filter_session_overview_text`](crate::discovery::filter_session_overview_text) before it
/// is handed back: the session name, the tab names, and each pane's title,
/// working directory and argv are filtered.
///
/// A session that refuses the request with `Restarting` is dialled again
/// through [`dial_through_router_restart`] until
/// [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION)
/// has passed.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the saved record holds no fingerprint, and
/// nothing is dialled. The error inside what [`connect_remote_server`] reports,
/// and [`CliError::IpcUnavailable`] when the exchange failed.
/// [`CliError::SessionRestarting`] when the session still refuses once the
/// restart window has passed.
pub fn fetch_remote_overview(
    saved_server_record: &SavedServer,
    session_id: SessionId,
) -> Result<SessionOverview, CliError> {
    let discovery_request = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::Discovery,
    };
    run_remote_session_exchange(
        saved_server_record,
        session_id,
        &discovery_request,
        |_, _, discovery_result| match discovery_result {
            IpcResult::Overview(mut session_overview) => {
                crate::discovery::filter_session_overview_text(&mut session_overview);
                Ok(session_overview)
            }
            IpcResult::Error(ipc_error_payload) => {
                Err(build_peer_refusal_error(&ipc_error_payload))
            }
            unexpected_ipc_result => {
                Err(talk::SESSION_PEER_WORDS.build_unexpected_reply_error(&unexpected_ipc_result))
            }
        },
    )
}

/// One request against one remote session on the saved server
/// `saved_server_record` names: dial as [`dial_saved_server`] states, attach,
/// settle the version from the Hello answer the server sent on this caller's
/// behalf, send `ipc_request`, read its result, and hand both halves of the
/// link, which stay open, and that result to `finish_exchange`. Gives what
/// `finish_exchange` gives.
///
/// The Attach names [`REPLY_TIMEOUT_DURATION`] as its link timeout.
///
/// Each dial runs through [`dial_through_router_restart`] with
/// [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION):
/// a server whose router is restarting, and a `finish_exchange` that gives
/// [`CliError::SessionRestarting`] for a session that refused the request
/// while it replaced its process image, are dialed again until the window has
/// passed. A request refused that way did not run.
///
/// # Errors
/// What the last dial gives: what [`dial_saved_server`] reports,
/// [`CliError::IpcUnavailable`] for a write or read that failed before
/// `finish_exchange` ran, and what `finish_exchange` gives.
fn run_remote_session_exchange<ExchangeAnswer>(
    saved_server_record: &SavedServer,
    session_id: SessionId,
    ipc_request: &IpcRequest,
    mut finish_exchange: impl FnMut(
        &mut FrameReader,
        &mut FrameWriter,
        IpcResult,
    ) -> Result<ExchangeAnswer, CliError>,
) -> Result<ExchangeAnswer, CliError> {
    let session_selector = SessionSelector::SessionId(session_id);
    let build_link_failure =
        |ipc_error| DialError::Unreachable(build_ipc_unavailable_error(ipc_error));
    dial_through_router_restart(koshi_ipc::endpoint::RESTART_WINDOW_DURATION, || {
        let remote_link = dial_saved_server(
            saved_server_record,
            Some(REPLY_TIMEOUT_DURATION),
            None,
            || {},
        )?;
        let server_address = remote_link.server_address.clone();
        let (mut frame_reader, mut frame_writer) = attach_remote_session(
            remote_link,
            session_selector.clone(),
            REPLY_TIMEOUT_DURATION,
        )
        .map_err(DialError::Unreachable)?;
        let forwarded_hello_answer =
            read_forwarded_hello_answer(&mut frame_reader, &server_address, &session_selector)?;
        talk::parse_session_hello_answer(forwarded_hello_answer.hello_response)
            .map_err(DialError::Refused)?;
        frame_writer.send(ipc_request).map_err(build_link_failure)?;
        let incoming_response: IncomingResponse =
            frame_reader.recv_answer().map_err(build_link_failure)?;
        let ipc_result = talk::SESSION_PEER_WORDS
            .take_response_result(incoming_response)
            .map_err(DialError::Refused)?;
        finish_exchange(&mut frame_reader, &mut frame_writer, ipc_result)
            .map_err(DialError::from_session_refusal)
    })
    .map_err(CliError::from)
}

/// The sessions on every saved server that answered within 2 seconds, each
/// beside the label of the server serving it: its saved name, else its first
/// address. The rows come in the order of the server labels.
///
/// Each saved server presents the secret it holds. `KOSHI_REMOTE_SECRET` is
/// not read.
///
/// At most 16 saved servers are asked, all at once. When the store holds more,
/// one line on standard error names the count, and the rest add no row:
/// ``koshi: asking the first 16 of <count> saved servers; name one with
/// `--remote <server>` to reach the rest``.
///
/// Every other asked server prints one line on standard error and adds no row:
///
/// - a dial or listing that failed before the deadline: `koshi: <server>:
///   <the failure as a dial to it prints it>; its sessions are not listed`;
/// - no answer before the deadline: `koshi: <server> did not answer; its
///   sessions are not listed`;
/// - no fingerprint: ``koshi: <server> holds no certificate fingerprint, so it
///   is not dialled; run `koshi remote edit <server>` and give the fingerprint
///   `koshi share grant` printed on that machine``.
#[must_use]
pub fn list_saved_server_session_rows() -> Vec<(String, RemoteSessionRow)> {
    let mut saved_server_session_rows = Vec::new();
    for reach in reach_all_saved_servers(REACH_TIMEOUT_DURATION) {
        match reach {
            Reach::Reached {
                server_label,
                session_rows,
                ..
            } => {
                saved_server_session_rows.extend(
                    session_rows
                        .into_iter()
                        .map(|remote_session_row| (server_label.clone(), remote_session_row)),
                );
            }
            Reach::Failed {
                server_label,
                failure_message,
            } => {
                eprintln!("koshi: {server_label}: {failure_message}; its sessions are not listed");
            }
            Reach::Unanswered { server_label } => {
                eprintln!("koshi: {server_label} did not answer; its sessions are not listed");
            }
            Reach::Unchecked { server_label } => eprintln!(
                "koshi: {}",
                format_missing_fingerprint_refusal(&server_label)
            ),
        }
    }
    saved_server_session_rows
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
/// `KOSHI_REMOTE_SECRET` is not read.
///
/// A server whose dial or listing failed before the deadline is
/// [`Reach::Failed`], and a server still unanswered at the deadline is
/// [`Reach::Unanswered`], as [`probe_saved_server`] states. Every
/// record comes back as exactly one entry, sorted by server label. A store that
/// cannot be read reads as no saved servers.
///
/// The address of each server that answered at another address than the one its
/// dial started with is saved, all of them in one write
/// ([`save_reached_addresses`]).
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
            "koshi: asking the first {MAX_CONCURRENT_REACH_COUNT} of {saved_server_count} saved servers; \
             name one with `--remote <server>` to reach the rest"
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
    while received_reaches.len() < requested_server_count {
        let remaining_wait_duration = reach_deadline.saturating_duration_since(Instant::now());
        if remaining_wait_duration.is_zero() {
            break;
        }
        match reach_receiver.recv_timeout(remaining_wait_duration) {
            Ok(received_reach) => received_reaches.push(received_reach),
            Err(_) => break,
        }
    }
    let newly_reached_addresses: Vec<String> = received_reaches
        .iter()
        .filter_map(|received_reach| match received_reach {
            Reach::Reached {
                newly_reached_address,
                ..
            } => newly_reached_address.clone(),
            _ => None,
        })
        .collect();
    if !newly_reached_addresses.is_empty() {
        save_reached_addresses(&private_data_directory, &newly_reached_addresses);
    }
    complete_reach_results(received_reaches, requested_server_labels)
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
/// first address.
///
/// A record holding no certificate fingerprint is [`Reach::Unchecked`] and is
/// not dialled. A dial or listing that fails before `reach_deadline` is
/// [`Reach::Failed`], carrying the `Display` of its [`CliError`]. One that
/// fails at or after `reach_deadline` is [`Reach::Unanswered`].
///
/// The time left until `reach_deadline` is given to the dial and again to the
/// reply: this returns up to twice that after `reach_deadline` passes. Writes no
/// file.
fn probe_saved_server(saved_server_record: &SavedServer, reach_deadline: Instant) -> Reach {
    let server_label = format_saved_server_label(saved_server_record);
    let Some(saved_certificate_fingerprint) =
        saved_server_record.certificate_fingerprint.as_deref()
    else {
        return Reach::Unchecked { server_label };
    };
    let remaining_wait_duration = reach_deadline.saturating_duration_since(Instant::now());
    let dial_addresses = saved_server_record.list_addresses_in_dial_order();
    let listing_result = connect_remote_server(
        &dial_addresses,
        &saved_server_record.connection_token,
        Some(&server_label),
        saved_certificate_fingerprint,
        remaining_wait_duration,
        Some(remaining_wait_duration),
        None,
        || {},
    )
    .and_then(|mut remote_link| {
        let session_rows = list_remote_sessions(&mut remote_link)?;
        Ok((session_rows, remote_link.server_address))
    })
    .map_err(CliError::from);
    match listing_result {
        Ok((session_rows, reached_address)) => Reach::Reached {
            server_label,
            newly_reached_address: (reached_address != dial_addresses[0])
                .then_some(reached_address),
            session_rows,
        },
        Err(_) if Instant::now() >= reach_deadline => Reach::Unanswered { server_label },
        Err(listing_error) => Reach::Failed {
            server_label,
            failure_message: listing_error.to_string(),
        },
    }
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

pub mod dial_stage;

#[cfg(test)]
mod tests;
