//! The router process: one per user, owning the list of running sessions.
//!
//! [`run_router`](crate::router::run_router) takes the advisory lock on the
//! router lock file, binds the router's control socket, writes the endpoint
//! file advertising it, asks every session already running to describe
//! itself, and then serves control-plane requests until no session is left.
//!
//! The router is the parent of every session server it starts. It hands a
//! caller a session's control-socket address and steps out: pane traffic runs
//! between the caller and that session server directly, never through here.
//!
//! One thread accepts connections, serves only this user's own, and gives each
//! its own serving thread. A serving thread holds only a channel sender: the
//! session list has one owner, the dispatcher loop on the main thread.
//!
//! The dispatcher never waits on a session. Every connection to a session
//! runs on a thread of its own and reports back as an event: a probe that
//! connects and closes, a description that asks the session for its overview,
//! and the read of a new session server's ready line. A request that needs one
//! of those answers waits in `RouterSessions` with a deadline, and the
//! dispatcher serves every other event meanwhile.
//!
//! A session that dies leaves the list four ways: its reaper thread reports
//! the exit of a session server this router started; on Unix, a watcher thread
//! reports the exit of a session registered from its endpoint file whose
//! server is a child of this process; a probe every 30 seconds finds nothing
//! listening at the address of a session no thread watches; or a lookup's
//! probe finds nothing listening at its address. A reported exit removes the
//! session only when its probe finds nothing listening. Example: on Windows, a
//! session that replaces its image serves on from a new process at the same
//! address after its old process exits, and it stays listed. Each removal
//! takes the entry and, for a session this user started, the files it left
//! behind, the socket file it bound in the shared directory included. On
//! macOS a refused connect also comes from a session whose listen queue is
//! full: a session whose process still runs as the one that wrote its endpoint
//! file is kept, and a probe or a description connects again for up to 1
//! second while that process runs.
//!
//! The address probed is the one the session's endpoint file names at that
//! moment: a session that restarts can bind a new address, such as the shared
//! directory once `allow-other-users` is on. A probe that found nothing
//! listening removes the session only when the endpoint file still holds what
//! the probe read: every bind writes a new connection token. A session whose
//! endpoint file exists and cannot be read is never removed.
//!
//! A session the list does not hold yet, this user's or one another local
//! user started, is asked to describe itself when it is found: at startup and
//! on every lookup. A lookup by an id the list holds reads no folder of the
//! shared directory. Neither does a lookup by a name that a session of this
//! user's carries. A lookup by another id reads only that id's path in each
//! user's folder, and asks no session of another user's but the one it names.
//! A session of this user's that is between two process images is recorded as
//! restarting and is not asked. At most 16 descriptions of other users'
//! sessions run at once, and each description ends 5 seconds after its
//! session was asked. A lookup waits up to 5 seconds for the answer. A remote
//! listing of the sessions waits for none. An answer that arrives after the
//! wait registers the session then. An answer that a thread sent before a
//! wait ended is applied before that wait ends.
//!
//! A lookup by a name that matches one session another local user started is
//! refused while another session did not answer, or while a directory of
//! sessions could not be read. The refusal reads ``cannot tell whether
//! `quiet-lake` is unique (1 running session did not answer)``. A session id
//! that two sockets in the shared directory advertise is never asked, and a
//! lookup of it is refused naming their owners.
//!
//! A restart comes due in two ways: the router writes the `Restarting` reply
//! to a `Restart` request, or a check of its program file finds another koshi
//! version. Each connection the router or its remote listener accepts runs
//! that check, as `check_router_executable_file` states, and so does each
//! Hello refused for its protocol version. Once a restart is due, the router
//! lets every request already waiting finish, a starting session server
//! included, then restarts into its program file. Until then it answers every
//! request that needs no wait, and refuses every new one that would wait with
//! [`ROUTER_RESTARTING_MESSAGE`](koshi_ipc::router::ROUTER_RESTARTING_MESSAGE).
//! Once no request waits, it refuses every request but a `Restart` with that
//! sentence, answers each event already queued, and waits up to 2 seconds for
//! every connection it serves to end. Then it serves no connection, and
//! restarts. On Unix it removes its program file and replaces its own running
//! image, and keeps the same process id. On Windows it starts the new koshi,
//! which waits for the router lock, writes `router.resume`, runs its own
//! shutdown, and waits until the new router imported every carried socket.
//! Then it exits. The new router binds its socket only after that exit.
//! A restart that fails writes the exec or spawn error to the router log at
//! warn level and resumes serving under the same endpoint file and token,
//! still ignoring the SIGPIPE signal on Unix, and the first check 30 seconds
//! or more after the failure reads the program file again. Every serving
//! thread blocks SIGPIPE on its own mask; a write to a peer that hung up
//! returns an error in every disposition state.
//!
//! The router log is `koshi-log-router.log` in the log directory. The router
//! writes it only while the `logging` section of `koshi.kdl` turns logging on,
//! at the level and format that section names. The image that a restart starts
//! reads `koshi.kdl` again and takes its log settings from that read.
//!
//! With no session left and no remote port open, the dispatcher waits one idle
//! window for a request. A window that passes with no connection open ends the router, and a
//! connection that arrives after that is closed before its Hello is answered.
//! A caller that needs the router again starts it: connect, and on failure
//! spawn the router and retry.
//!
//! The router also opens the machine's TLS port for remote clients, when
//! `koshi.kdl` names an address and the operator has switched remote access
//! on. The remote listener holds those connections and asks the dispatcher
//! what each caller's secret reaches. The dispatcher keeps the socket of every
//! connection it admitted: a revoked or replaced secret ends its connections
//! at once.

use koshi_core::notification::end_sentence;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use fs4::{FileExt, TryLockError};
use koshi_config::layer::{merge_server, PartialKoshiConfig};
use koshi_config::types::ServerConfig;
use koshi_core::client::sanitize_client_label;
use koshi_core::discovery::SessionOverview;
use koshi_core::ids::SessionId;
use koshi_core::naming::{generate_name, NameKind};
use koshi_core::session_start::{SessionStartId, SessionStartRecord};
use koshi_core::text::sanitize_reported_text;
use koshi_host::address_watch::{is_address_usable, AddressNotice};
use koshi_host::tailscale_status::{read_tailscale_status, TailscaleStatus, TailscaleStatusError};
use koshi_ipc::endpoint::{
    compute_socket_address, delete_socket_file, is_refusal_from_live_session,
    is_replacing_its_image, remove_viewer_tool_directories, resolve_resume_file_path, EndpointFile,
    ServerProgramFile,
};
use koshi_ipc::error::{IpcError, RemoteFile};
use koshi_ipc::forward_stream::{
    ForwardControlAnswer, ForwardControlAskRequest, ForwardRegisterRefusal, ForwardStreamEngine,
    ForwardStreamRole,
};
use koshi_ipc::plane::{self, RequestDisposition};
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload, RemoteCaller};
use koshi_ipc::remote_invites::InviteRequest;
use koshi_ipc::remote_migration::migrate_remote_listener_files;
use koshi_ipc::remote_state::{
    is_remote_access_enabled, CertificateFile, RemoteAccessRecord, CERTIFICATE_FILE_FORMAT,
    REMOTE_ACCESS_RECORD_FILE_FORMAT,
};
use koshi_ipc::remote_tokens::{
    hash_connection_token, is_token_hash_matching, resolve_token_store_lock_path,
    resolve_token_store_path, AdmittedGrant, GrantPeriod, TokenScope, TokenStore,
};
use koshi_ipc::remote_wire::{
    ForwardCredential, ForwardReturn, RemoteSessionListing, RemoteSessionRow, SessionStartRefusal,
    StartedSession, MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT, MAX_LIVE_TRANSFER_CONNECTION_COUNT,
};
use koshi_ipc::router::{
    compute_router_socket_address, is_bound_to_configured_address, resolve_router_endpoint_path,
    resolve_router_lock_path, resolve_router_program_file_path, ControlPlane, RemoteAddressSave,
    RemoteListenSetting, RemotePort, RemotePortClosedReason, RouterConfigFile, RouterHandshake,
    RouterRequestKind, RouterResponse, RouterResult, SessionAddress, SessionSelector,
    SessionServerReady, SessionServerStartDetails, DEFAULT_REMOTE_LISTEN_PORT,
    ROUTER_PROTOCOL_VERSION, ROUTER_RESTARTING_MESSAGE,
};
use koshi_ipc::session_folder::SessionFolderChange;
use koshi_ipc::tls;
use koshi_ipc::transport::{self, Connection, ConnectionCloser, Listener};
use koshi_ipc::validate::{reclaim_stale_socket, validate_socket_address};

use koshi_link::config::{
    add_remote_listen_to_config, load_remote_listen_setting, APP_CONFIG_FILE_NAME,
};
use koshi_link::discovery::repeat_while_live_session_refuses;
use koshi_link::error::CliError;
use koshi_link::ipc_client::{self, DuplicatedForeignSession, ForeignSessionListing, UnreadPath};
use koshi_link::remote_client::{acquire_store_lock, STORE_LOCK_TIMEOUT_DURATION};
use koshi_link::router_client::{ROUTER_SUBCOMMAND, RUNTIME_DIRECTORY_FLAG, WAIT_FOR_LOCK_FLAG};
use koshi_observability::logging::{initialize_tracing, LogFileOwner};
use koshi_observability::repeated_warning::WarningRateLimiter;
use koshi_pty::working_directory::get_local_hostname;
use koshi_runtime::executable_watch::ExecutableWatch;
use koshi_runtime::server::is_binary_runnable;

use crate::file_service::write::CommitPermit;
use crate::forward_service::{
    connect_forward_end, AwayForwardConnection, ForwardConnectionRegistry, ForwardRecordRegistry,
    ForwardRecordVisibility,
};
#[cfg(unix)]
use crate::login_environment::{find_login_account, read_login_environment};
#[cfg(unix)]
use crate::process;
use crate::remote_listener::{
    self, AdmissionAsk, AdmissionLimits, AdmissionRefusal, BoundRemoteListener,
    FileServiceAdmission, ForwardAdmission, LocateRefusal, LocatedSession,
    RemoteConnectionAdmission, RemoteListenerIdentity, RemoteLocatePurpose, RemoteRequestAdmission,
    RemoteSessionOpening, ServingRemoteListener, TransferAdmission,
};
#[cfg(unix)]
use crate::runtime_file_keeper::RuntimeFileKeeper;
use crate::session_server::{
    ALLOW_OTHER_USERS_FLAG, SESSION_SERVER_SUBCOMMAND, START_DETAILS_STDIN_FLAG,
};
use crate::tailscale_invite::find_invited_device;
use crate::upload_cleanup::UploadCleaner;

mod invites;
mod remote_port;
mod request_gate;
mod resume_record;
mod token_use_writer;

use invites::InviteRunClock;
use remote_port::{
    build_closed_reason, open_or_close_remote_port, serve_address_notice, take_remote_port,
    update_remote_port, AddressWatchState, RemotePortState,
};
use request_gate::{AdmittedRouterConnection, RouterRequestGate};
use token_use_writer::TokenUseWriter;

#[cfg(test)]
mod tests;

/// The version of the binary this router is, reported in its Hello answer.
const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long the dispatcher waits for a request while no session is running.
/// A window that passes with the list still empty and no connection open ends
/// the router.
const ROUTER_IDLE_TIMEOUT_DURATION: Duration = Duration::from_secs(30);

/// How long a newly started session server has to report the address it
/// bound. A slower start is treated as a failed start.
const SESSION_SERVER_READY_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// How long the login shell of the account has to give the environment of a
/// session started from another machine.
pub(crate) const LOGIN_ENVIRONMENT_TIME_LIMIT_DURATION: Duration = Duration::from_secs(5);

/// How long a session has to describe itself, counted from the moment it is
/// asked, and how long a lookup or a remote attach waits for the descriptions
/// it started. A request never waits on one description past this long after
/// that session was asked.
const SESSION_DISCOVERY_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// How often the dispatcher probes the sessions no thread watches, through
/// [`start_unwatched_session_probes`]. While every listed session has an exit
/// watcher, nothing is probed.
const SESSION_LIVENESS_CHECK_INTERVAL_DURATION: Duration = Duration::from_secs(30);

/// The most descriptions of sessions other local users started that run at
/// once. A session asked past it is not asked, and records
/// [`UnansweredSessionReason::TooManyOtherUserDescriptions`].
const MAX_OTHER_USER_DESCRIPTIONS_IN_FLIGHT: usize = 16;

/// The most changes of a session folder that wait for one follower to read
/// them. One more closes the follower's connection.
const MAX_QUEUED_FOLDER_CHANGE_COUNT: usize = 64;

/// The refusal of a session folder request on a machine with no koshi data
/// directory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const NO_DATA_DIRECTORY_MESSAGE: &str = "this machine has no data directory";

/// The refusal of a session folder request on a system koshi mounts no session
/// folder on.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const NO_SESSION_FOLDER_MESSAGE: &str = "session folders are not available on this machine";

/// How long the accept loop pauses after a failed accept before trying
/// again.
const ACCEPT_RETRY_DELAY_DURATION: Duration = Duration::from_millis(100);

/// How long a replacement router waits for the previous router to release the
/// router lock. The operating system releases that lock if the previous router
/// dies.
const LOCK_HANDOVER_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// How long the lock wait pauses between attempts on the router lock.
const LOCK_HANDOVER_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(100);

/// How long a restart waits for every connection the router admitted to end
/// before the router restarts: 2 seconds.
const CONNECTION_DRAIN_TIMEOUT_DURATION: Duration = Duration::from_secs(2);

/// The flag carrying a `--profile` name to the session server the router
/// starts. The session opens that profile's tabs and panes.
const PROFILE_FLAG: &str = "--profile";

/// The refusal of a grant or an invite whose end the clock cannot represent.
const GRANT_END_NOT_REPRESENTABLE_MESSAGE: &str =
    "the expiry is further ahead than this machine's clock can represent";

/// The error detail of a token store lock that another koshi still held at
/// the deadline.
const TOKEN_STORE_HELD_DETAIL: &str =
    "Another koshi is changing the remote access tokens. Try again.";

/// The Win32 `CREATE_NO_WINDOW` creation flag: the started process gets a
/// console with no window on screen.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The running sessions, keyed by id. Owned by the dispatcher loop alone.
type SessionRegistry = HashMap<SessionId, SessionRecord>;

/// What the router knows about one running session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionRecord {
    /// The session's generated display name.
    session_name: String,
    /// The session's control-socket address: a socket-file path on Unix, a
    /// bare pipe name on Windows.
    socket_address: String,
    /// The process id of the session server serving that socket, and `0` for
    /// a session another local user started, whose process this router does
    /// not own.
    process_id: u32,
    /// Whether the exit of the session server's process still reaches the
    /// dispatcher: a thread waits on the process and reports its exit as
    /// [`RouterEvent::ChildExited`] or, on Unix,
    /// `RouterEvent::ChildProcessReaped`. The dispatcher sets it to `false`
    /// when it takes that report. A session with none is probed every
    /// [`SESSION_LIVENESS_CHECK_INTERVAL_DURATION`].
    has_exit_watcher: bool,
    /// The start of the session from another machine, as the session
    /// describes it. `None` for a session started on this machine, and for one
    /// another local user started.
    session_start: Option<SessionStartRecord>,
}

/// What the dispatcher holds about sessions: the list, the connections to
/// sessions it started and has not heard back from, and the requests waiting
/// on them. Owned by the dispatcher loop alone. A thread that connects to a
/// session reads files and sockets only, and reports back as a
/// [`RouterEvent`].
struct RouterSessions {
    /// The running sessions the router knows.
    session_registry: SessionRegistry,
    /// Each description [`start_session_description`] started whose answer
    /// is not applied, by the session asked. A session here is not asked
    /// again.
    description_in_flight_by_session_id: BTreeMap<SessionId, DescriptionInFlight>,
    /// The listed sessions a probe thread is connecting to. A session here is
    /// not probed again until its [`RouterEvent::SessionProbed`] arrives.
    probing_session_ids: BTreeSet<SessionId>,
    /// Why each advertised session left out of the list stayed out, from its
    /// last description or the last read of its endpoint file. Asking the
    /// session again clears its entry.
    unanswered_reason_by_session_id: BTreeMap<SessionId, UnansweredSessionReason>,
    /// The attach lookups waiting for a description or a probe, in arrival
    /// order.
    waiting_attach_lookups: Vec<WaitingAttachLookup>,
    /// The remote attaches waiting for a description, in arrival order.
    waiting_remote_locates: Vec<WaitingRemoteLocate>,
    /// The starts from another machine that are not yet creations, in arrival
    /// order.
    preparing_remote_starts: Vec<PreparingRemoteStart>,
    /// The session creations waiting to start their session server, in
    /// arrival order.
    queued_session_creations: Vec<QueuedSessionCreation>,
    /// The session servers started and not yet reported, in start order.
    starting_session_servers: Vec<StartingSessionServer>,
    /// Whether a [`RouterEvent::RestartDue`] arrived and the restart waits for
    /// the waiting requests to finish.
    is_restart_pending: bool,
    /// The children an earlier image of this process started that a thread of
    /// this image waits on, from [`adopt_inherited_children`] until their
    /// [`RouterEvent::ChildProcessReaped`] arrives.
    #[cfg(unix)]
    inherited_child_process_ids: BTreeSet<u32>,
    /// The children of this process that no thread waits on. The
    /// waiting thread failed to start for each one.
    /// [`reap_unwaited_children`] reaps each one once it has exited.
    #[cfg(unix)]
    unwaited_child_process_ids: BTreeSet<u32>,
}

impl RouterSessions {
    /// The sessions `session_registry` holds, with nothing asked and nothing
    /// waiting.
    fn from_session_registry(session_registry: SessionRegistry) -> RouterSessions {
        RouterSessions {
            session_registry,
            description_in_flight_by_session_id: BTreeMap::new(),
            probing_session_ids: BTreeSet::new(),
            unanswered_reason_by_session_id: BTreeMap::new(),
            waiting_attach_lookups: Vec::new(),
            waiting_remote_locates: Vec::new(),
            preparing_remote_starts: Vec::new(),
            queued_session_creations: Vec::new(),
            starting_session_servers: Vec::new(),
            is_restart_pending: false,
            #[cfg(unix)]
            inherited_child_process_ids: BTreeSet::new(),
            #[cfg(unix)]
            unwaited_child_process_ids: BTreeSet::new(),
        }
    }

    /// Whether a request waits: an attach lookup, a remote attach, a remote
    /// start, a queued creation, or a starting session server.
    fn has_waiting_request(&self) -> bool {
        !self.waiting_attach_lookups.is_empty()
            || !self.waiting_remote_locates.is_empty()
            || !self.preparing_remote_starts.is_empty()
            || !self.queued_session_creations.is_empty()
            || !self.starting_session_servers.is_empty()
    }
}

/// A description [`start_session_description`] started whose answer the
/// dispatcher has not applied.
struct DescriptionInFlight {
    /// When the session was asked.
    asked_at: Instant,
    /// Whether the session is one another local user started.
    is_other_user_session: bool,
    /// Set by the describing thread just before it sends its answer.
    is_answer_sent: Arc<AtomicBool>,
}

impl DescriptionInFlight {
    /// The moment a request waiting for this description is looked at again,
    /// while the description is still due at `now`: `now` once its answer is
    /// sent, and [`SESSION_DISCOVERY_TIMEOUT_DURATION`] after the session was
    /// asked before that. `None` once that moment is reached with no answer
    /// sent.
    fn find_due_at(&self, now: Instant) -> Option<Instant> {
        if self.is_answer_sent.load(Ordering::SeqCst) {
            return Some(now);
        }
        let due_at = self.asked_at + SESSION_DISCOVERY_TIMEOUT_DURATION;
        (due_at > now).then_some(due_at)
    }
}

/// An attach lookup waiting for the descriptions it started, or for the probe
/// of the session it found.
struct WaitingAttachLookup {
    /// The session the caller named.
    session_selector: SessionSelector,
    /// The advertised sessions found unlisted when the lookup arrived whose
    /// answers can change its answer: for a [`SessionSelector::SessionId`],
    /// that session alone, when it was among them; for a
    /// [`SessionSelector::SessionName`], all of them. Each was asked to
    /// describe itself, or has a reason recorded, such as an endpoint file that
    /// cannot be read.
    awaited_session_ids: BTreeSet<SessionId>,
    /// How many sessions the shared directory held past its caps when the
    /// lookup arrived, as
    /// [`ForeignSessionListing::unlisted_session_count`](ipc_client::ForeignSessionListing::unlisted_session_count)
    /// counts them. Each counts as a session that did not answer. Always `0`
    /// for a [`SessionSelector::SessionId`].
    unlisted_session_count: usize,
    /// Each path a listing of sessions could not read when the lookup arrived,
    /// each once: `runtime_directory` when this user's sessions cannot be
    /// listed, and the
    /// [`ForeignSessionListing::unread_path`](ipc_client::ForeignSessionListing::unread_path)
    /// of the shared listing. The sessions under each one are unknown.
    unread_paths: Vec<UnreadPath>,
    /// [`SESSION_DISCOVERY_TIMEOUT_DURATION`] after the lookup arrived. The
    /// lookup waits for no description past it.
    answer_deadline: Instant,
    /// The listed session the selector named, while the probe the lookup
    /// waits for runs. `None` before the selector names a listed session.
    probed_session_id: Option<SessionId>,
    /// Where the answer goes.
    response_sender: Sender<RouterResult>,
}

/// A remote attach waiting for the descriptions it started.
struct WaitingRemoteLocate {
    /// What the caller's secret reaches.
    scope: TokenScope,
    /// The number the caller's connection is registered under.
    remote_connection_id: u64,
    /// The session the caller named.
    session_selector: SessionSelector,
    /// Whether the caller sent an `Attach` or an `OpenTransfer`.
    locate_purpose: RemoteLocatePurpose,
    /// The frame's `link_timeout_ms`.
    link_timeout_ms: Option<u32>,
    /// Every advertised session of this user's found unlisted when the request
    /// arrived, whatever the selector names.
    awaited_session_ids: BTreeSet<SessionId>,
    /// [`SESSION_DISCOVERY_TIMEOUT_DURATION`] after the request arrived.
    answer_deadline: Instant,
    /// Where the session opening, or the refusal, goes.
    response_sender: Sender<Result<RemoteSessionOpening, LocateRefusal>>,
}

/// Where the answer to one request for a session start of another machine
/// goes.
pub(crate) type StartWaiter = Sender<Result<RemoteStartOutcome, LocateRefusal>>;

/// The session a remote start gave, or why it gave none.
pub(crate) type RemoteStartOutcome = Result<StartedSession, SessionStartRefusal>;

/// The environment a new session server starts with.
enum SessionEnvironment {
    /// The router's own.
    Router,
    /// The router's own, for a login shell that gave none. The session says so
    /// in a notification.
    #[cfg(unix)]
    LoginShellUnread {
        /// The login shell that gave none.
        login_shell: PathBuf,
    },
    /// These variables and no others: the ones a login gives, or the ones of
    /// the command that asked.
    Variables(Vec<(OsString, OsString)>),
}

/// Who a session creation answers.
enum SessionRequester {
    /// A program on this machine.
    LocalProgram(Sender<RouterResult>),
    /// The requests of one device on another machine with one start id.
    RemoteDevice {
        /// What the session keeps about the start.
        session_start: SessionStartRecord,
        /// Where each request's answer goes.
        start_waiters: Vec<StartWaiter>,
    },
}

impl SessionRequester {
    /// The start record of a creation another machine asked for.
    fn find_session_start(&self) -> Option<&SessionStartRecord> {
        match self {
            SessionRequester::LocalProgram(_) => None,
            SessionRequester::RemoteDevice { session_start, .. } => Some(session_start),
        }
    }

    /// Tell every waiter that no session started, for `refusal_message`.
    fn refuse(self, refusal_message: String) {
        match self {
            SessionRequester::LocalProgram(response_sender) => {
                let _ = response_sender.send(build_refused_result(refusal_message));
            }
            SessionRequester::RemoteDevice { start_waiters, .. } => answer_start_waiters(
                start_waiters,
                Ok(Err(SessionStartRefusal::NotStarted {
                    reason: refusal_message,
                })),
            ),
        }
    }

    /// Tell every waiter where the new session is.
    fn answer_created(self, session_address: SessionAddress) {
        match self {
            SessionRequester::LocalProgram(response_sender) => {
                let _ = response_sender.send(RouterResult::Created(session_address));
            }
            SessionRequester::RemoteDevice {
                session_start,
                start_waiters,
            } => {
                tracing::info!(
                    session_name = session_address.session_name,
                    granted_identity = session_start.granted_identity,
                    "a session started for another machine"
                );
                answer_start_waiters(
                    start_waiters,
                    Ok(Ok(StartedSession {
                        session_id: session_address.session_id,
                        session_name: session_address.session_name,
                    })),
                );
            }
        }
    }
}

/// Send `start_answer` to each of `start_waiters`. A waiter whose connection
/// ended gets nothing.
fn answer_start_waiters(
    start_waiters: Vec<StartWaiter>,
    start_answer: Result<RemoteStartOutcome, LocateRefusal>,
) {
    for start_waiter in start_waiters {
        let _ = start_waiter.send(start_answer.clone());
    }
}

/// A start from another machine that is not yet a session creation. It waits
/// for the descriptions of sessions first, when the request is sent again, then
/// for the thread that reads the home folder and the environment.
struct PreparingRemoteStart {
    /// What the session keeps about the start.
    session_start: SessionStartRecord,
    /// The `--profile` name the session opens.
    profile: Option<String>,
    /// Where each request's answer goes.
    start_waiters: Vec<StartWaiter>,
    /// The sessions asked to describe themselves for this start, and when the
    /// wait for them ends. `None` once the preparation thread runs.
    awaited_descriptions: Option<(BTreeSet<SessionId>, Instant)>,
}

/// What the preparation thread of a remote start read.
pub(crate) struct SessionStartPreparation {
    /// The home folder of the account, which the session starts in.
    home_directory: PathBuf,
    /// The environment the session starts with.
    environment: SessionEnvironment,
}

/// A session creation waiting to start its session server. It starts its
/// session server once no description asked less than
/// [`SESSION_DISCOVERY_TIMEOUT_DURATION`] ago is unanswered.
struct QueuedSessionCreation {
    /// The `--profile` name the new session opens.
    profile: Option<String>,
    /// The directory the new session's first shell opens in.
    working_directory: Option<PathBuf>,
    /// `Some(true)` starts the session under [`ALLOW_OTHER_USERS_FLAG`].
    is_other_user_access_allowed: Option<bool>,
    /// The environment the session server starts with.
    environment: SessionEnvironment,
    /// Where the answer goes.
    session_requester: SessionRequester,
}

/// A session server this router started that has not reported its socket.
struct StartingSessionServer {
    /// The id the session server was started with.
    session_id: SessionId,
    /// The name the session server was started with.
    session_name: String,
    /// The session server's process.
    child_process: Child,
    /// [`SESSION_SERVER_READY_TIMEOUT_DURATION`] after the start. A session
    /// server whose ready report is not sent by then is killed.
    ready_deadline: Instant,
    /// Set by the thread reading the ready line just before it sends its
    /// report.
    is_ready_report_sent: Arc<AtomicBool>,
    /// Where the answer to its creation goes.
    session_requester: SessionRequester,
}

impl StartingSessionServer {
    /// The moment this session server is looked at again, while it is still
    /// waited for at `now`: `now` once its ready report is sent, and
    /// [`StartingSessionServer::ready_deadline`] before that. `None` once the
    /// deadline is reached with no report sent.
    fn find_ready_due_at(&self, now: Instant) -> Option<Instant> {
        if self.is_ready_report_sent.load(Ordering::SeqCst) {
            return Some(now);
        }
        (self.ready_deadline > now).then_some(self.ready_deadline)
    }
}

/// Where a description asks a session to describe itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DescribedSessionOrigin {
    /// A session this user started. Its endpoint file in the runtime directory
    /// names its address and its connection token.
    ThisUser,
    /// A session another local user started, at the address the shared
    /// directory names, asked with the empty token.
    OtherUser {
        /// The address the shared directory names.
        socket_address: String,
    },
}

/// What one probe of a session's address found.
#[derive(Debug)]
pub(crate) enum SessionProbeOutcome {
    /// A connection to the address was accepted, and closed again.
    Listening,
    /// Nothing listens at the address.
    NoListener,
    /// The connect failed another way, such as a Windows pipe whose instances
    /// are all busy for [`CONNECT_WAIT_DURATION`](transport::CONNECT_WAIT_DURATION):
    /// something is there.
    Unreachable {
        /// The failure the connect ended in.
        connect_error: IpcError,
    },
    /// The session's endpoint file exists and cannot be read. Nothing was
    /// probed.
    EndpointFileUnreadable {
        /// The failure reading the endpoint file ended in.
        endpoint_file_error: IpcError,
    },
}

/// Which listed session a selector names, as [`resolve_session_selector`]
/// finds it.
#[derive(Debug, PartialEq, Eq)]
enum SessionSelection {
    /// A session of this user's.
    ThisUser(SessionId),
    /// The one session another local user started that the selector names,
    /// while it names no session of this user's.
    OtherUser(SessionId),
    /// A name that several sessions other local users started carry, while no
    /// session of this user's carries it.
    AmbiguousName {
        /// The ids of those sessions, lowest first.
        session_ids: Vec<SessionId>,
    },
    /// No listed session.
    NotListed,
}

/// What applying one probe did to the list, as [`apply_session_probe`] hands
/// it to the lookups waiting on that probe.
#[derive(Debug, PartialEq, Eq)]
enum SessionProbeVerdict {
    /// The session listens. Its record holds the address the probe reached.
    Listening,
    /// Nothing listened at the address probed, and
    /// [`remove_session_from_registry`] did this.
    NothingListening(SessionRemoval),
    /// The connect failed another way, with this sentence.
    Unreachable {
        /// The connect failure, as text.
        connect_error_text: String,
    },
    /// The endpoint file exists and the probe could not read it, with this
    /// sentence.
    EndpointFileUnreadable {
        /// The read failure, as text.
        endpoint_file_error_text: String,
    },
    /// The session was not in the list when the probe's answer arrived.
    NotListed,
}

/// What [`remove_session_from_registry`] did with one session.
#[derive(Debug, PartialEq, Eq)]
enum SessionRemoval {
    /// The session left the list, and every file it left was removed.
    Removed,
    /// Nothing changed: the session is replacing its image.
    ReplacingItsImage,
    /// Nothing changed: the endpoint file no longer holds what the caller
    /// read, or cannot be read. The session bound again since, such as a new
    /// image that wrote a new connection token.
    Rebound,
    /// Nothing changed: [`is_refusal_from_live_session`] accepts the process
    /// its endpoint file names.
    ProcessStillRunning {
        /// The process id the endpoint file names.
        process_id: u32,
    },
}

/// Why a session advertised in the runtime directory or the shared directory
/// is not in the session list: it listens and did not answer, its endpoint
/// file cannot be read, it is replacing its image, its process runs and
/// accepts no connection, it was not asked, or more than one socket advertises
/// its id.
///
/// The text is the reason a lookup refusal names: `NoAnswerInTime` reads
/// `it did not answer within 5 seconds`, `ReplacingItsImage` reads
/// `it is restarting`, and `ProcessStillRunning` for process `5000` reads
/// `process 5000 runs but accepts no connection`.
#[derive(Debug)]
enum UnansweredSessionReason {
    /// The session did not describe itself within
    /// [`SESSION_DISCOVERY_TIMEOUT_DURATION`].
    NoAnswerInTime,
    /// Asking the session failed while something listens at its address, such
    /// as a refused Hello or a protocol version outside this build's range.
    DescriptionFailed {
        /// The failure asking the session ended in.
        description_error: CliError,
    },
    /// The session's endpoint file exists and cannot be read, such as one a
    /// newer build wrote. Nothing of the session is removed.
    EndpointFileUnreadable {
        /// The failure reading the endpoint file ended in.
        endpoint_file_error: IpcError,
    },
    /// Nothing listens at the session's address, and its resume file is
    /// younger than [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION),
    /// or the session refused the description with `Restarting`.
    ReplacingItsImage,
    /// Nothing accepts a connection at the session's address, and
    /// [`is_refusal_from_live_session`] accepts the process its endpoint file
    /// names.
    ProcessStillRunning {
        /// The process id the endpoint file names.
        process_id: u32,
    },
    /// The session is another local user's, and
    /// [`MAX_OTHER_USER_DESCRIPTIONS_IN_FLIGHT`] descriptions of such sessions
    /// already ran when it was found, so it was not asked.
    TooManyOtherUserDescriptions,
    /// More than one socket in the shared directory advertises the session's
    /// id, so none of them is asked.
    AdvertisedMoreThanOnce {
        /// The id, how many sockets advertise it, and their owners.
        duplicated_session: DuplicatedForeignSession,
    },
}

impl fmt::Display for UnansweredSessionReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnansweredSessionReason::NoAnswerInTime => write!(
                formatter,
                "it did not answer within {} seconds",
                SESSION_DISCOVERY_TIMEOUT_DURATION.as_secs()
            ),
            UnansweredSessionReason::DescriptionFailed { description_error } => {
                write!(formatter, "{description_error}")
            }
            UnansweredSessionReason::EndpointFileUnreadable {
                endpoint_file_error,
            } => write!(formatter, "{endpoint_file_error}"),
            UnansweredSessionReason::ReplacingItsImage => write!(formatter, "it is restarting"),
            UnansweredSessionReason::ProcessStillRunning { process_id } => write!(
                formatter,
                "process {process_id} runs but accepts no connection"
            ),
            UnansweredSessionReason::TooManyOtherUserDescriptions => write!(
                formatter,
                "{MAX_OTHER_USER_DESCRIPTIONS_IN_FLIGHT} sessions other local users started are already being asked. Run the command again."
            ),
            UnansweredSessionReason::AdvertisedMoreThanOnce { duplicated_session } => {
                write!(formatter, "{duplicated_session}")
            }
        }
    }
}

/// One thing for the dispatcher to do.
pub(crate) enum RouterEvent {
    /// The preparation thread of the remote start with this id and grant
    /// read what a session starts with, or why it cannot start.
    RemoteStartPrepared {
        session_start_id: SessionStartId,
        grant_token_hash: String,
        preparation: Result<SessionStartPreparation, String>,
    },
    /// A request read off a connection, with the channel its answer goes back
    /// on.
    Request {
        /// What is being asked.
        request_kind: RouterRequestKind,
        /// The machine-wide directory the sessions of other local users are
        /// advertised in, read from `koshi.kdl` for an `AttachLookup`. `None`
        /// when that file does not turn `allow-other-users` on, on Windows, and
        /// for every other request.
        shared_sessions_base_directory: Option<PathBuf>,
        /// Where the answer goes.
        response_sender: Sender<RouterResult>,
    },
    /// Open the remote port, or move it, for one
    /// [`RouterRequestKind::OpenConfiguredRemotePort`], as
    /// [`open_remote_port_from_config`] states.
    OpenRemotePort {
        /// The address the router's `koshi.kdl` names, `None` when it has no
        /// `remote-listen` line, or why the file names none that can be used.
        named_address: Result<Option<SocketAddr>, String>,
        /// Whether the operator said yes to a port on every IPv4 address.
        is_default_port_approved: bool,
        /// Where the open port goes, or the answer of a request that left no
        /// port open where `koshi.kdl` names it.
        response_sender: Sender<Result<OpenedRemotePort, RouterResult>>,
    },
    /// Keep a due restart waiting while a connection thread serves a request.
    HoldRestart {
        /// Where the permit goes. The restart waits until it drops. A router
        /// whose restart is due sends the refusal
        /// [`ROUTER_RESTARTING_MESSAGE`].
        response_sender: Sender<Result<CommitPermit, RouterResult>>,
    },
    /// End a session that a `CreateSession` with `is_claim_required`
    /// `Some(true)` started, whose connection closed before a
    /// `ClaimSession`, as [`start_unclaimed_session_end`] states.
    EndUnclaimedSession {
        /// The session to end.
        session_id: SessionId,
        /// Keeps a due restart waiting until the end returns.
        restart_hold: CommitPermit,
    },
    /// A session server that is a child of this process has exited.
    ChildExited(SessionId),
    /// A child process has exited and the router has reaped it.
    #[cfg(unix)]
    ChildProcessReaped {
        /// The process id of the child.
        process_id: u32,
    },
    /// A session asked through [`start_session_description`] has answered,
    /// or the asking failed.
    SessionDescribed {
        /// The session asked.
        session_id: SessionId,
        /// Where it was asked.
        described_session_origin: DescribedSessionOrigin,
        /// The endpoint file the description read and connected through, or
        /// `None` when there was none to read, and for another user's session.
        described_endpoint_file: Option<EndpointFile>,
        /// The session's overview, or the failure asking it ended in.
        description_answer: Result<SessionOverview, CliError>,
    },
    /// A probe that [`start_session_probe`] started has connected, or failed
    /// to.
    SessionProbed {
        /// The session probed.
        session_id: SessionId,
        /// The endpoint file the probe read before it connected, or `None`
        /// when there was none, and for another user's session.
        probed_endpoint_file: Option<EndpointFile>,
        /// What the probe found.
        session_probe_outcome: SessionProbeOutcome,
    },
    /// A session server that [`start_session_server`] started has printed its
    /// ready line, or its output ended without one.
    SessionServerReported {
        /// The id the session server was started with.
        session_id: SessionId,
        /// The report it printed, or `None` for nothing readable.
        ready_report: Option<SessionServerReady>,
    },
    /// The router restarts next: a `Restarting` reply has been written to its
    /// connection, or the program file the router started from holds another
    /// koshi version.
    RestartDue,
    /// The last running file service commit ended while the gate is closed.
    FileServiceCommitsEnded,
    /// A change of the address of the remote port, as
    /// [`remote_port::serve_address_notice`] states.
    AddressNotice {
        /// The number of the watch that sent it.
        watch_number: u64,
        /// What changed.
        address_notice: AddressNotice,
    },
    /// A question from a remote connection the listener is holding.
    Admission(AdmissionAsk),
    /// A session folder finished opening on its worker thread.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    SessionFolderOpened {
        /// The folder name under `~/koshi`.
        mount_key: String,
        /// The mounted folder, or why the mount failed.
        outcome: Result<crate::session_folder_mount::MountedSessionFolder, String>,
    },
    /// A mounted session folder changed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    SessionFolderSignalled {
        /// The stable identity of the folder's saved server.
        server_identity: String,
        /// What changed.
        session_folder_signal: crate::session_folder::SessionFolderSignal,
    },
    /// A connection asks to follow a session folder.
    FollowSessionFolder {
        /// The saved server, by name or address.
        server_reference: String,
        /// Takes the folder's state at once, and again after each change.
        change_sender: SyncSender<SessionFolderChange>,
        /// Closes the connection when it leaves `change_sender` full.
        connection_closer: ConnectionCloser,
        /// Receives the follower's number once, or the refusal.
        response_sender: Sender<Result<u64, RouterResult>>,
    },
    /// The connection of a follower ended.
    SessionFolderFollowEnded {
        /// The number the follow was answered with.
        follower_number: u64,
    },
}

/// One remote connection this machine has admitted, and the grant that
/// admitted it.
struct AdmittedRemoteConnection {
    /// The sha256 of the secret that admitted this connection, or that
    /// admitted the attach whose ticket admitted it.
    token_hash: String,
    /// The connection's socket, held so a revoke can end it.
    tcp_stream: TcpStream,
    /// The number this connection is registered under, which the listener
    /// reports when the connection ends.
    remote_connection_id: u64,
    /// The identity the grant was handed to, as [`sanitize_client_label`]
    /// gives it.
    granted_identity: String,
    /// Whether the grant reaches every session of this machine.
    has_whole_machine_grant: bool,
    /// From when to when the grant works.
    grant_period: GrantPeriod,
    /// What the connection is for, as far as it got.
    connection_role: RemoteConnectionRole,
}

impl AdmittedRemoteConnection {
    /// The caller of this connection, as the session-plane Hello names it, with
    /// `transfer_ticket` for an attach.
    fn build_remote_caller(&self, transfer_ticket: Option<ConnectionToken>) -> RemoteCaller {
        RemoteCaller {
            granted_identity: self.granted_identity.clone(),
            grant_token_hash: self.token_hash.clone(),
            has_whole_machine_grant: self.has_whole_machine_grant,
            transfer_ticket,
            grant_expires_at: self.grant_period.expires_at,
        }
    }
}

/// What one admitted remote connection is for.
enum RemoteConnectionRole {
    /// Admitted by its secret, and attached to nothing yet.
    Admitted,
    /// Attached to a session, holding the transfer ticket the router minted
    /// for it.
    Attached(AttachTicket),
    /// A transfer connection that holds one of its grant's places.
    Transfer {
        /// The number of the attach whose ticket opened it, or `None` for a
        /// connection an `OpenTransfer` opened.
        ticket_attach_connection_id: Option<u64>,
    },
    /// A forward connection: streams to ends on this machine, by grant.
    Forward {
        /// The stream engine serving the connection.
        forward_engine: ForwardStreamEngine,
        /// The hash of the resume token the last admitted answer carried.
        current_resume_token_hash: String,
        /// The hash carried before that one, when it stands.
        previous_resume_token_hash: Option<String>,
    },
    /// A file service connection: calls to this machine's files, by grant.
    FileService {
        /// The stream engine serving the connection.
        file_service_engine: ForwardStreamEngine,
    },
    /// A transfer connection waiting for one of its grant's places.
    WaitingForTransferPlace {
        /// The number of the attach whose ticket opened it, or `None` for a
        /// connection an `OpenTransfer` opened.
        ticket_attach_connection_id: Option<u64>,
        /// Yields once to hand the place over. Dropping it tells the waiting
        /// connection it will get no place.
        transfer_place_sender: Sender<()>,
    },
}

/// The transfer ticket of one attach, and what its transfer connections open.
struct AttachTicket {
    /// The ticket the attach's transfer connections present.
    transfer_ticket: ConnectionToken,
    /// The session the attach reached.
    located_session: LocatedSession,
    /// The attach's `link_timeout_ms`.
    link_timeout_ms: Option<u32>,
}

impl RemoteConnectionRole {
    /// Whether this role counts against its grant's
    /// [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`]: a transfer connection that
    /// holds its place.
    fn is_transfer_place_held(&self) -> bool {
        matches!(self, RemoteConnectionRole::Transfer { .. })
    }

    /// The number of the attach whose ticket opened this transfer connection,
    /// or `None` for any other role and for a connection an `OpenTransfer`
    /// opened.
    fn find_ticket_attach_connection_id(&self) -> Option<u64> {
        match self {
            RemoteConnectionRole::Transfer {
                ticket_attach_connection_id,
            }
            | RemoteConnectionRole::WaitingForTransferPlace {
                ticket_attach_connection_id,
                ..
            } => *ticket_attach_connection_id,
            RemoteConnectionRole::Admitted
            | RemoteConnectionRole::Attached(_)
            | RemoteConnectionRole::Forward { .. }
            | RemoteConnectionRole::FileService { .. } => None,
        }
    }
}

/// How many remote connections this machine holds admitted at once.
///
/// Each one keeps a socket handle in [`RemoteState::admitted_remote_connections`] and a thread in
/// the listener. A caller that would be admitted over this count is refused with
/// [`CONNECTION_LIMIT_MESSAGE`](koshi_ipc::remote_wire::CONNECTION_LIMIT_MESSAGE), and nothing
/// is registered for it.
pub(crate) const MAX_LIVE_REMOTE_CONNECTION_COUNT: usize = 128;

/// What the router holds for remote clients: where the listener binds, the
/// certificate it serves while it is open, and the connections it has
/// admitted.
///
/// Owned by the dispatcher loop alone, as the session list is.
struct RemoteState {
    /// Whether the remote port is off, closed or open, and its address.
    remote_port_state: RemotePortState,
    /// The watch of the address of the remote port.
    address_watch_state: AddressWatchState,
    /// The number of the next address watch.
    next_address_watch_number: u64,
    /// What the accept loops of every remote listener count.
    admission_limits: AdmissionLimits,
    /// The koshi data directory holding the certificate and the record of the
    /// operator's yes, or `None` when this machine has none.
    data_directory: Option<PathBuf>,
    /// The remote connections this machine has admitted, whether they have
    /// attached to a session or not. Never longer than [`MAX_LIVE_REMOTE_CONNECTION_COUNT`].
    admitted_remote_connections: Vec<AdmittedRemoteConnection>,
    /// The token hashes of the grants that a revoke or a replacement ended since
    /// the dispatcher last ended their remote starts.
    ended_grant_token_hashes: Vec<String>,
    /// The number the next admitted connection is registered under.
    next_remote_connection_id: u64,
    /// The warning written when the list is full.
    full_capacity_warning: WarningRateLimiter,
    /// The thread that writes the last-used time of each admitted grant, or
    /// `None` when this machine has no token store or the thread could not
    /// start.
    token_use_writer: Option<TokenUseWriter>,
    /// How long each waiting invite has waited, in router run time.
    invite_run_clock: InviteRunClock,
    /// The forward connections that are away, by grant and resume token.
    forward_registry: ForwardConnectionRegistry,
    /// The forward records this router holds.
    forward_records: ForwardRecordRegistry,
    /// The router-wide file service watch registry.
    file_service_watch_registry: Arc<crate::file_service::watch::FileServiceWatchRegistry>,
    /// The router-wide file service write context.
    file_service_write_context: Arc<crate::file_service::write::FileServiceWriteContext>,
    /// The mounted session folders of saved servers.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    session_folder_service: crate::session_folder_service::SessionFolderService,
}

impl RemoteState {
    /// End every admitted connection a secret in `token_hashes` opened, and drop it
    /// from the list.
    ///
    /// Each connection's socket is shut down in both directions, ending the
    /// thread reading it and its two bridge threads when it has attached. A
    /// new attach on a dropped record is refused.
    ///
    /// Called on a revoke and on a grant that replaces a standing one. An
    /// expiry calls nothing.
    fn close_connections_for_token_hashes(&mut self, token_hashes: &[String]) {
        self.ended_grant_token_hashes
            .extend_from_slice(token_hashes);
        self.forward_registry
            .end_away_connections_for_token_hashes(token_hashes);
        self.forward_records.end_records_of_grants(token_hashes);
        self.admitted_remote_connections
            .retain(|remote_connection| {
                if !token_hashes.contains(&remote_connection.token_hash) {
                    return true;
                }
                if let RemoteConnectionRole::FileService {
                    file_service_engine,
                } = &remote_connection.connection_role
                {
                    file_service_engine.close_all();
                }
                koshi_ipc::tls::shut_down_tcp_stream(&remote_connection.tcp_stream);
                false
            });
    }

    /// Drop the connection numbered `remote_connection_id`, which the
    /// listener reported ended.
    ///
    /// An attach that ends takes its ticket with it: every transfer connection
    /// that ticket opened is shut in both directions and dropped, and each one
    /// still waiting for a place gets none. A transfer connection that ends
    /// frees its place, which goes to the next connection of its grant waiting
    /// for one.
    fn remove_remote_connection(&mut self, remote_connection_id: u64) {
        let Some(connection_index) =
            self.admitted_remote_connections
                .iter()
                .position(|remote_connection| {
                    remote_connection.remote_connection_id == remote_connection_id
                })
        else {
            return;
        };
        let removed_connection = self.admitted_remote_connections.remove(connection_index);
        if matches!(
            removed_connection.connection_role,
            RemoteConnectionRole::Attached(_)
        ) {
            self.admitted_remote_connections
                .retain(|remote_connection| {
                    let is_opened_by_removed_ticket = remote_connection
                        .connection_role
                        .find_ticket_attach_connection_id()
                        == Some(remote_connection_id);
                    if is_opened_by_removed_ticket {
                        koshi_ipc::tls::shut_down_tcp_stream(&remote_connection.tcp_stream);
                    }
                    !is_opened_by_removed_ticket
                });
        }
        self.hand_over_free_transfer_places(&removed_connection.token_hash);
    }

    /// How many transfer connections of the grant whose secret hashes to
    /// `token_hash` hold a place.
    fn count_held_transfer_places(&self, token_hash: &str) -> usize {
        self.admitted_remote_connections
            .iter()
            .filter(|remote_connection| {
                remote_connection.token_hash == token_hash
                    && remote_connection.connection_role.is_transfer_place_held()
            })
            .count()
    }

    /// Hand each free place of the grant whose secret hashes to `token_hash`
    /// to its connections waiting for one, oldest registration first, until
    /// the grant holds [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`] places or none
    /// waits.
    fn hand_over_free_transfer_places(&mut self, token_hash: &str) {
        let place_limit = MAX_LIVE_TRANSFER_CONNECTION_COUNT as usize;
        let mut held_place_count = self.count_held_transfer_places(token_hash);
        for remote_connection in &mut self.admitted_remote_connections {
            if held_place_count >= place_limit {
                return;
            }
            if remote_connection.token_hash != token_hash {
                continue;
            }
            let RemoteConnectionRole::WaitingForTransferPlace {
                ticket_attach_connection_id,
                transfer_place_sender,
            } = &remote_connection.connection_role
            else {
                continue;
            };
            let _ = transfer_place_sender.send(());
            remote_connection.connection_role = RemoteConnectionRole::Transfer {
                ticket_attach_connection_id: *ticket_attach_connection_id,
            };
            held_place_count += 1;
        }
    }

    /// The role a new transfer connection of the grant whose secret hashes to
    /// `token_hash` takes, and the receiver its listener thread waits on:
    /// [`RemoteConnectionRole::Transfer`] and no receiver while the grant
    /// holds fewer than [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`] places and none
    /// of its connections waits, else
    /// [`RemoteConnectionRole::WaitingForTransferPlace`] and its receiver.
    fn assign_transfer_role(
        &self,
        token_hash: &str,
        ticket_attach_connection_id: Option<u64>,
    ) -> (RemoteConnectionRole, Option<Receiver<()>>) {
        let is_any_waiting = self
            .admitted_remote_connections
            .iter()
            .any(|remote_connection| {
                remote_connection.token_hash == token_hash
                    && matches!(
                        remote_connection.connection_role,
                        RemoteConnectionRole::WaitingForTransferPlace { .. }
                    )
            });
        if !is_any_waiting
            && self.count_held_transfer_places(token_hash)
                < MAX_LIVE_TRANSFER_CONNECTION_COUNT as usize
        {
            return (
                RemoteConnectionRole::Transfer {
                    ticket_attach_connection_id,
                },
                None,
            );
        }
        let (transfer_place_sender, transfer_place_receiver) = mpsc::channel();
        (
            RemoteConnectionRole::WaitingForTransferPlace {
                ticket_attach_connection_id,
                transfer_place_sender,
            },
            Some(transfer_place_receiver),
        )
    }

    /// Register the located session of the connection numbered
    /// `remote_connection_id` for `locate_purpose`, and say how the
    /// connection opens it.
    ///
    /// An attach mints its transfer ticket with [`ConnectionToken::generate`]
    /// and keeps it, with the session and `link_timeout_ms`, until it ends. An
    /// `OpenTransfer` takes a transfer role, as [`Self::assign_transfer_role`]
    /// gives it.
    ///
    /// `None` when no connection is registered under `remote_connection_id`:
    /// a revoke dropped it while the session was looked up.
    fn open_remote_session(
        &mut self,
        remote_connection_id: u64,
        located_session: LocatedSession,
        locate_purpose: RemoteLocatePurpose,
        link_timeout_ms: Option<u32>,
    ) -> Option<RemoteSessionOpening> {
        let connection_index =
            self.admitted_remote_connections
                .iter()
                .position(|remote_connection| {
                    remote_connection.remote_connection_id == remote_connection_id
                })?;
        let (connection_role, transfer_ticket, transfer_place_wait) = match locate_purpose {
            RemoteLocatePurpose::Attach => {
                let transfer_ticket = ConnectionToken::generate();
                (
                    RemoteConnectionRole::Attached(AttachTicket {
                        transfer_ticket: transfer_ticket.clone(),
                        located_session: located_session.clone(),
                        link_timeout_ms,
                    }),
                    Some(transfer_ticket),
                    None,
                )
            }
            RemoteLocatePurpose::OpenTransfer => {
                let token_hash = &self.admitted_remote_connections[connection_index].token_hash;
                let (connection_role, transfer_place_wait) =
                    self.assign_transfer_role(token_hash, None);
                (connection_role, None, transfer_place_wait)
            }
        };
        let remote_connection = &mut self.admitted_remote_connections[connection_index];
        remote_connection.connection_role = connection_role;
        Some(RemoteSessionOpening {
            located_session,
            remote_caller: remote_connection.build_remote_caller(transfer_ticket),
            transfer_place_wait,
        })
    }

    /// Whether the connection of a verified caller can register.
    ///
    /// # Errors
    /// [`AdmissionRefusal::RouterRestarting`] with `is_restart_pending`.
    /// [`AdmissionRefusal::GrantConnectionLimitReached`] while the router holds
    /// [`MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT`] connections under
    /// `token_hash`. [`AdmissionRefusal::ConnectionLimitReached`] while the
    /// router holds [`MAX_LIVE_REMOTE_CONNECTION_COUNT`] connections. The log
    /// gets a warning when `full_capacity_warning` allows one.
    fn check_can_register(
        &mut self,
        is_restart_pending: bool,
        token_hash: &str,
    ) -> Result<(), AdmissionRefusal> {
        if is_restart_pending {
            return Err(AdmissionRefusal::RouterRestarting);
        }
        let grant_connection_count = self
            .admitted_remote_connections
            .iter()
            .filter(|remote_connection| remote_connection.token_hash == token_hash)
            .count();
        if grant_connection_count >= MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT {
            return Err(AdmissionRefusal::GrantConnectionLimitReached);
        }
        if self.admitted_remote_connections.len() < MAX_LIVE_REMOTE_CONNECTION_COUNT {
            return Ok(());
        }
        if self
            .full_capacity_warning
            .record_warning_if_due(Instant::now())
        {
            tracing::warn!(
                "{MAX_LIVE_REMOTE_CONNECTION_COUNT} remote connections are already admitted; \
                 refusing the ones that arrive until some of them end"
            );
        }
        Err(AdmissionRefusal::ConnectionLimitReached)
    }

    /// The hash of `connection_token` and the grant it reaches, for a connection
    /// that can register. With `is_whole_machine_required`, a grant of one session
    /// counts as none.
    ///
    /// The store is read and not written. The use goes to the token use writer,
    /// which stamps the record's last-used time off this thread
    /// ([`TokenUseWriter::record_token_use`]). A refused secret records no use.
    ///
    /// # Errors
    /// [`AdmissionRefusal::NotChecked`] for a store that cannot be read, with the
    /// reason in the log. [`AdmissionRefusal::NotAdmitted`] for a secret that
    /// reaches no grant. What [`Self::check_can_register`] gives with
    /// `is_restart_pending` for a secret that reaches one.
    fn admit_grant_secret(
        &mut self,
        token_store_path: Option<&Path>,
        connection_token: &ConnectionToken,
        is_whole_machine_required: bool,
        is_restart_pending: bool,
    ) -> Result<(String, AdmittedGrant), AdmissionRefusal> {
        let used_at = SystemTime::now();
        let admitted_grant = find_secret_grant(token_store_path, connection_token, used_at)
            .and_then(|admitted_grant| {
                let is_scope_enough = !is_whole_machine_required
                    || admitted_grant.token_scope == TokenScope::HostWide;
                if is_scope_enough {
                    Ok(admitted_grant)
                } else {
                    Err(AdmissionRefusal::NotAdmitted)
                }
            })?;
        let token_hash = hash_connection_token(connection_token);
        self.check_can_register(is_restart_pending, &token_hash)?;
        if let Some(token_use_writer) = &self.token_use_writer {
            token_use_writer.record_token_use(token_hash.clone(), used_at);
        }
        Ok((token_hash, admitted_grant))
    }

    /// Admit a connection that presented `transfer_ticket` as a transfer
    /// connection of the attach holding that ticket.
    ///
    /// The ticket is compared against the ticket of every live attach, each
    /// compare running through the last byte, and every attach is compared
    /// whatever matched before it. A match registers the connection under the
    /// attach's grant and takes a transfer role, as
    /// [`Self::assign_transfer_role`] gives it.
    ///
    /// # Errors
    /// [`AdmissionRefusal::NotAdmitted`] when no live attach holds the ticket or
    /// the grant of that attach reached its end time, and what
    /// [`Self::check_can_register`] gives with `is_restart_pending` for a
    /// ticket that one holds.
    fn admit_transfer_ticket(
        &mut self,
        is_restart_pending: bool,
        transfer_ticket: &ConnectionToken,
        remote_connection_stream: TcpStream,
    ) -> Result<TransferAdmission, AdmissionRefusal> {
        let mut matched_attach: Option<(&AdmittedRemoteConnection, &AttachTicket)> = None;
        for remote_connection in &self.admitted_remote_connections {
            if let RemoteConnectionRole::Attached(attach_ticket) =
                &remote_connection.connection_role
            {
                if attach_ticket.transfer_ticket == *transfer_ticket {
                    matched_attach = Some((remote_connection, attach_ticket));
                }
            }
        }
        let (ticket_attach, attach_ticket) = matched_attach.ok_or(AdmissionRefusal::NotAdmitted)?;
        if ticket_attach.grant_period.has_ended_at(SystemTime::now()) {
            return Err(AdmissionRefusal::NotAdmitted);
        }
        let located_session = attach_ticket.located_session.clone();
        let link_timeout_ms = attach_ticket.link_timeout_ms;
        let token_hash = ticket_attach.token_hash.clone();
        let granted_identity = ticket_attach.granted_identity.clone();
        let has_whole_machine_grant = ticket_attach.has_whole_machine_grant;
        let grant_period = ticket_attach.grant_period;
        let ticket_attach_connection_id = ticket_attach.remote_connection_id;
        self.check_can_register(is_restart_pending, &token_hash)?;
        let (connection_role, transfer_place_wait) =
            self.assign_transfer_role(&token_hash, Some(ticket_attach_connection_id));
        let remote_connection_id = self.next_remote_connection_id;
        self.next_remote_connection_id += 1;
        self.admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash: token_hash.clone(),
                tcp_stream: remote_connection_stream,
                remote_connection_id,
                granted_identity: granted_identity.clone(),
                has_whole_machine_grant,
                grant_period,
                connection_role,
            });
        Ok(TransferAdmission {
            remote_connection_id,
            remote_session_opening: RemoteSessionOpening {
                located_session,
                remote_caller: RemoteCaller {
                    granted_identity,
                    grant_token_hash: token_hash,
                    has_whole_machine_grant,
                    transfer_ticket: Some(transfer_ticket.clone()),
                    grant_expires_at: grant_period.expires_at,
                },
                transfer_place_wait,
            },
            access_term: grant_period.compute_access_term(SystemTime::now()),
            link_timeout_ms,
        })
    }

    /// Admit a connection that presented `forward_credential` as a forward
    /// connection of its grant.
    ///
    /// A grant secret admits only with a whole-machine scope. A transfer
    /// ticket admits only from a live attach whose grant is whole-machine and
    /// has not reached its end time.
    /// A return token that matches an away or a live entry of the same grant
    /// takes that entry's engine back; anything else is a first dial with a
    /// fresh engine. Every admission mints a new resume token. The
    /// previous hash of the new registration is the hash the client
    /// presented. Every admission claims the next link generation of its
    /// engine. A matched engine that is closed matches nothing: the
    /// admission takes a fresh engine as a first dial.
    ///
    /// # Errors
    /// What [`Self::admit_grant_secret`] gives for a grant secret.
    /// [`AdmissionRefusal::NotAdmitted`] for a ticket that reaches nothing the
    /// router admits, what [`Self::check_can_register`] gives with
    /// `is_restart_pending` for one that does, and
    /// [`AdmissionRefusal::NotServed`] when no engine could be made.
    fn admit_forward_connection(
        &mut self,
        is_restart_pending: bool,
        token_store_path: Option<&Path>,
        forward_credential: ForwardCredential,
        forward_return: Option<ForwardReturn>,
        remote_connection_stream: TcpStream,
    ) -> Result<ForwardAdmission, AdmissionRefusal> {
        let (grant_token_hash, granted_identity, grant_period) = match &forward_credential {
            ForwardCredential::GrantSecret(connection_token) => {
                let (grant_token_hash, admitted_grant) = self.admit_grant_secret(
                    token_store_path,
                    connection_token,
                    true,
                    is_restart_pending,
                )?;
                (
                    grant_token_hash,
                    sanitize_client_label(&admitted_grant.granted_identity),
                    admitted_grant.grant_period,
                )
            }
            ForwardCredential::TransferTicket(transfer_ticket) => {
                let mut matched_attach: Option<&AdmittedRemoteConnection> = None;
                for remote_connection in &self.admitted_remote_connections {
                    if let RemoteConnectionRole::Attached(attach_ticket) =
                        &remote_connection.connection_role
                    {
                        if attach_ticket.transfer_ticket == *transfer_ticket {
                            matched_attach = Some(remote_connection);
                        }
                    }
                }
                let Some(ticket_attach) = matched_attach else {
                    return Err(AdmissionRefusal::NotAdmitted);
                };
                if !ticket_attach.has_whole_machine_grant
                    || ticket_attach.grant_period.has_ended_at(SystemTime::now())
                {
                    return Err(AdmissionRefusal::NotAdmitted);
                }
                let granted = (
                    ticket_attach.token_hash.clone(),
                    ticket_attach.granted_identity.clone(),
                    ticket_attach.grant_period,
                );
                self.check_can_register(is_restart_pending, &granted.0)?;
                granted
            }
        };
        let presented_resume_token_hash = forward_return
            .as_ref()
            .map(|forward_return| hash_connection_token(&forward_return.forward_resume_token));
        let mut forward_engine: Option<ForwardStreamEngine> = None;
        let mut previous_resume_token_hash: Option<String> = None;
        let mut has_matching_resume_entry = false;
        if let Some(presented_resume_token_hash) = &presented_resume_token_hash {
            if let Some(returned_away_connection) = self
                .forward_registry
                .take_away_for_return(&grant_token_hash, presented_resume_token_hash)
            {
                previous_resume_token_hash = Some(presented_resume_token_hash.clone());
                forward_engine = Some(returned_away_connection.engine);
                has_matching_resume_entry = true;
            } else {
                let mut matched_live_index: Option<usize> = None;
                for (connection_index, remote_connection) in
                    self.admitted_remote_connections.iter().enumerate()
                {
                    if remote_connection.token_hash != grant_token_hash {
                        continue;
                    }
                    if let RemoteConnectionRole::Forward {
                        current_resume_token_hash,
                        previous_resume_token_hash: live_previous_resume_token_hash,
                        ..
                    } = &remote_connection.connection_role
                    {
                        let is_current_matching = is_token_hash_matching(
                            current_resume_token_hash,
                            presented_resume_token_hash,
                        );
                        let is_previous_matching: bool = live_previous_resume_token_hash
                            .as_deref()
                            .is_some_and(|previous_hash| {
                                is_token_hash_matching(previous_hash, presented_resume_token_hash)
                            });
                        if is_current_matching || is_previous_matching {
                            matched_live_index = Some(connection_index);
                        }
                    }
                }
                if let Some(connection_index) = matched_live_index {
                    let taken_connection =
                        self.admitted_remote_connections.remove(connection_index);
                    if let RemoteConnectionRole::Forward {
                        forward_engine: live_engine,
                        ..
                    } = &taken_connection.connection_role
                    {
                        forward_engine = Some(live_engine.clone());
                    }
                    koshi_ipc::tls::shut_down_tcp_stream(&taken_connection.tcp_stream);
                    previous_resume_token_hash = Some(presented_resume_token_hash.clone());
                    has_matching_resume_entry = true;
                }
            }
        }
        let claim_fresh_engine = || {
            let fresh_engine = match ForwardStreamEngine::try_new(
                ForwardStreamRole::Router,
                connect_forward_end,
            ) {
                Ok(fresh_engine) => fresh_engine,
                Err(engine_error) => {
                    tracing::warn!(
                        %engine_error,
                        "a forward connection engine could not be created; the forward is refused"
                    );
                    return None;
                }
            };
            fresh_engine
                .claim_link_generation()
                .map(|claimed_link_generation| (fresh_engine, claimed_link_generation))
        };
        let (forward_engine, claimed_link_generation) = match forward_engine {
            Some(matched_engine) => match matched_engine.claim_link_generation() {
                Some(claimed_link_generation) => (matched_engine, claimed_link_generation),
                None => {
                    has_matching_resume_entry = false;
                    previous_resume_token_hash = None;
                    match claim_fresh_engine() {
                        Some(fresh_claim) => fresh_claim,
                        None => return Err(AdmissionRefusal::NotServed),
                    }
                }
            },
            None => match claim_fresh_engine() {
                Some(fresh_claim) => fresh_claim,
                None => return Err(AdmissionRefusal::NotServed),
            },
        };
        let forward_resume_token = ConnectionToken::generate();
        let current_resume_token_hash = hash_connection_token(&forward_resume_token);
        let remote_connection_id = self.next_remote_connection_id;
        self.next_remote_connection_id += 1;
        self.admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash: grant_token_hash.clone(),
                tcp_stream: remote_connection_stream,
                remote_connection_id,
                granted_identity,
                has_whole_machine_grant: true,
                grant_period,
                connection_role: RemoteConnectionRole::Forward {
                    forward_engine: forward_engine.clone(),
                    current_resume_token_hash: current_resume_token_hash.clone(),
                    previous_resume_token_hash,
                },
            });
        self.forward_records.mark_engine_active(&forward_engine);
        Ok(ForwardAdmission {
            remote_connection_id,
            current_resume_token_hash,
            forward_resume_token,
            forward_engine: forward_engine.clone(),
            claimed_link_generation,
            has_matching_resume_entry,
            grant_token_hash: grant_token_hash.clone(),
            has_whole_machine_grant: true,
        })
    }

    /// Register the forward that `ask` names on `carrier_engine` for the grant
    /// `grant_token_hash`, as [`ForwardRecordRegistry::register_forward`] does. A
    /// grant with a connection whose grant reached its end time gets
    /// [`ForwardRegisterRefusal::AccessEnded`], and no record.
    fn register_forward(
        &mut self,
        grant_token_hash: &str,
        carrier_engine: &ForwardStreamEngine,
        has_whole_machine_grant: bool,
        ask: ForwardControlAskRequest,
    ) -> ForwardControlAnswer {
        let current_time = SystemTime::now();
        let has_access_ended = self
            .admitted_remote_connections
            .iter()
            .any(|remote_connection| {
                remote_connection.token_hash == grant_token_hash
                    && remote_connection.grant_period.has_ended_at(current_time)
            });
        if has_access_ended {
            return ForwardControlAnswer::RegisterRefused(ForwardRegisterRefusal::AccessEnded);
        }
        self.forward_records.register_forward(
            grant_token_hash,
            carrier_engine,
            has_whole_machine_grant,
            ask,
        )
    }

    /// Admit a file service connection under a whole-machine grant.
    ///
    /// A standing file service connection of the same grant ends: the
    /// socket of the standing connection shuts down, and its registration
    /// leaves the list. The new connection registers under the grant's
    /// token hash with a fresh engine. The connection holds no transfer
    /// place.
    ///
    /// # Errors
    /// What [`Self::admit_grant_secret`] gives with `is_restart_pending`, and
    /// [`AdmissionRefusal::NotServed`] when no engine could be made.
    fn admit_file_service_connection(
        &mut self,
        is_restart_pending: bool,
        token_store_path: Option<&Path>,
        connection_token: ConnectionToken,
        remote_connection_stream: TcpStream,
    ) -> Result<FileServiceAdmission, AdmissionRefusal> {
        let (grant_token_hash, admitted_grant) = self.admit_grant_secret(
            token_store_path,
            &connection_token,
            true,
            is_restart_pending,
        )?;
        let standing_connection_ids: Vec<u64> = self
            .admitted_remote_connections
            .iter()
            .filter(|remote_connection| {
                remote_connection.token_hash == grant_token_hash
                    && matches!(
                        remote_connection.connection_role,
                        RemoteConnectionRole::FileService { .. }
                    )
            })
            .map(|remote_connection| remote_connection.remote_connection_id)
            .collect();
        for standing_connection_id in standing_connection_ids {
            if let Some(connection_index) =
                self.admitted_remote_connections
                    .iter()
                    .position(|remote_connection| {
                        remote_connection.remote_connection_id == standing_connection_id
                    })
            {
                let standing_connection = self.admitted_remote_connections.remove(connection_index);
                if let RemoteConnectionRole::FileService {
                    file_service_engine,
                } = &standing_connection.connection_role
                {
                    file_service_engine.close_all();
                }
                koshi_ipc::tls::shut_down_tcp_stream(&standing_connection.tcp_stream);
            }
        }
        let call_server = crate::file_service::create_call_server(
            &self.file_service_watch_registry,
            &self.file_service_write_context,
        );
        let file_service_engine = match ForwardStreamEngine::try_new_file_service(
            ForwardStreamRole::Router,
            Some(crate::file_service::call_stream_handler_for(&call_server)),
        ) {
            Ok(file_service_engine) => file_service_engine,
            Err(engine_error) => {
                tracing::warn!(
                    %engine_error,
                    "a file service connection engine could not be created; the connection is refused"
                );
                return Err(AdmissionRefusal::NotServed);
            }
        };
        let Some(claimed_link_generation) = file_service_engine.claim_link_generation() else {
            file_service_engine.close_all();
            return Err(AdmissionRefusal::NotServed);
        };
        let remote_connection_id = self.next_remote_connection_id;
        self.next_remote_connection_id += 1;
        self.admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash: grant_token_hash,
                tcp_stream: remote_connection_stream,
                remote_connection_id,
                granted_identity: sanitize_client_label(&admitted_grant.granted_identity),
                has_whole_machine_grant: true,
                grant_period: admitted_grant.grant_period,
                connection_role: RemoteConnectionRole::FileService {
                    file_service_engine: file_service_engine.clone(),
                },
            });
        Ok(FileServiceAdmission {
            remote_connection_id,
            file_service_engine,
            claimed_link_generation,
        })
    }

    /// Hold or end the engine of the forward connection numbered
    /// `remote_connection_id`, which the listener reported ended.
    ///
    /// A dropped link (`should_keep_away`) holds the engine away under its grant
    /// and token hashes. Any other end closes it. A registration that is
    /// gone (a revoke landed first, or a return took the engine over)
    /// changes nothing when another entry holds the same engine; otherwise
    /// the engine closes.
    fn handle_forward_connection_ended(
        &mut self,
        remote_connection_id: u64,
        forward_engine: ForwardStreamEngine,
        current_resume_token_hash: String,
        should_keep_away: bool,
    ) {
        let Some(connection_index) =
            self.admitted_remote_connections
                .iter()
                .position(|remote_connection| {
                    remote_connection.remote_connection_id == remote_connection_id
                })
        else {
            if !self.is_forward_engine_in_use(&forward_engine) {
                self.forward_records.end_records_of_engine(&forward_engine);
                forward_engine.close_all();
            }
            return;
        };
        let removed_connection = self.admitted_remote_connections.remove(connection_index);
        let is_current_forward = matches!(
            &removed_connection.connection_role,
            RemoteConnectionRole::Forward {
                current_resume_token_hash: registered_resume_token_hash,
                ..
            } if *registered_resume_token_hash == current_resume_token_hash
        );
        if should_keep_away && is_current_forward {
            let previous_resume_token_hash = match &removed_connection.connection_role {
                RemoteConnectionRole::Forward {
                    previous_resume_token_hash,
                    ..
                } => previous_resume_token_hash.clone(),
                _ => None,
            };
            self.forward_registry
                .insert_away_connection(AwayForwardConnection {
                    grant_token_hash: removed_connection.token_hash.clone(),
                    current_resume_token_hash,
                    previous_resume_token_hash,
                    engine: forward_engine.clone(),
                    went_away_at: Instant::now(),
                });
            self.forward_records
                .mark_engine_away(&forward_engine, Instant::now());
        } else if !self.is_forward_engine_in_use(&forward_engine) {
            self.forward_records.end_records_of_engine(&forward_engine);
            forward_engine.close_all();
        }
    }

    /// Whether a live forward connection stands registered.
    fn has_live_forward_connection(&self) -> bool {
        self.admitted_remote_connections
            .iter()
            .any(|remote_connection| {
                matches!(
                    remote_connection.connection_role,
                    RemoteConnectionRole::Forward { .. }
                )
            })
    }

    /// Whether a live file service connection stands registered.
    fn has_live_file_service_connection(&self) -> bool {
        self.admitted_remote_connections
            .iter()
            .any(|remote_connection| {
                matches!(
                    remote_connection.connection_role,
                    RemoteConnectionRole::FileService { .. }
                )
            })
    }

    /// Whether a live forward role or an away entry holds `forward_engine`.
    fn is_forward_engine_in_use(&self, forward_engine: &ForwardStreamEngine) -> bool {
        let is_live = self
            .admitted_remote_connections
            .iter()
            .any(|remote_connection| {
                matches!(
                    &remote_connection.connection_role,
                    RemoteConnectionRole::Forward { forward_engine: live_engine, .. }
                        if live_engine == forward_engine
                )
            });
        is_live
            || self
                .forward_registry
                .is_engine_held_by_away_connection(forward_engine)
    }
}

/// Why the dispatcher loop ended.
#[derive(Debug, PartialEq, Eq)]
enum RouterExit {
    /// No session is running, no remote port is open and the idle window
    /// passed, or the events channel closed.
    Idle,
    /// A [`RouterEvent::RestartDue`] arrived and no request waits. The router
    /// restarts into its program file.
    Restart,
    /// A `waitpid` on a child that no thread of this process waits on failed.
    /// [`run_router`] returns the error.
    #[cfg(unix)]
    ChildReaperFailed(ChildReapError),
}

/// A `waitpid` on the child `process_id` failed with an error other than
/// `EINTR` or `ECHILD`.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct ChildReapError {
    /// The process id of the child the `waitpid` named.
    process_id: u32,
    /// The `errno` value the `waitpid` set.
    wait_error_code: i32,
}

#[cfg(unix)]
impl fmt::Display for ChildReapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "child process {} could not be reaped: {}",
            self.process_id,
            std::io::Error::from_raw_os_error(self.wait_error_code)
        )
    }
}

#[cfg(unix)]
impl std::error::Error for ChildReapError {}

/// Run the router until no session is left and no remote port is open.
///
/// Takes the advisory lock first: another router already holding it means
/// this call returns `Ok(())` having bound nothing, and the caller connects
/// to that router instead. `should_wait_for_lock` waits up to `LOCK_HANDOVER_TIMEOUT_DURATION`
/// for that router to release it, and yields the same way once the wait runs
/// out. A router that restarted in place waits the same way, as
/// `is_restarted_router_image` states. With the lock held, format 1 remote
/// files are converted, the socket is bound, the endpoint file is written,
/// every session already running is asked to describe itself through
/// `create_router_sessions`, and the dispatcher serves requests until an idle
/// window passes with no session running and no remote port open.
///
/// Once the lock is held, the router's program file is written beside its
/// endpoint file, and every connection runs a check of that program file, as
/// `check_router_executable_file` states. A due restart ends the dispatcher
/// and restarts this router into the program file at the path
/// [`resolve_program_path`](koshi_host::program_path::resolve_program_path)
/// gives. A restart that fails logs the exec error, or on Windows the spawn
/// error, at warn level with the program file's path, writes the program file
/// again, calls [`ExecutableWatch::schedule_restart_retry`], and resumes the
/// dispatcher with everything the router holds untouched: the same socket,
/// endpoint file and connection token. The router removes its program
/// file and its endpoint file when it ends.
///
/// On Unix, from the program file's write until the files are removed, the
/// router holds a shared `flock` on `runtime_directory`, and every hour sets
/// the access time of `router.json`, `router.program`, `router.sock` and
/// `router.lock` to 30 days after the clock. A restart that fails sets them
/// again once the program file is written again.
///
/// On Unix, once the lock is held and before anything is bound, every child
/// process of this one is listed and adopted: a thread waits on each one and
/// reaps it once it exits. After a restart in place, those are the processes
/// the previous image started. A router started with `should_wait_for_lock`
/// lists none: the router it takes over from started it. A listing that fails
/// starts the next router with `--wait-for-lock`, and this call returns
/// `Ok(())` having bound nothing. The children of this process then pass to
/// init, which reaps each one. If the next router cannot start, this router
/// serves and adopts no child: a child it could not list stays unreaped until
/// this router ends.
///
/// A child process the dispatcher cannot reap ends the router with that error,
/// after the cleanup every other end runs.
///
/// Every connection is admitted through the router's request gate and counts
/// as open until its serving thread ends. The router ends idle only when no
/// connection is open, and closes the gate first: a connection that arrives
/// after that is closed before its Hello is answered. A due restart refuses
/// every request read from then on but a `Restart`, which is answered
/// `Restarting`, waits up to 2 seconds for every open connection to end, and
/// closes the gate. A restart that fails opens the gate again. A child
/// process that cannot be reaped closes the gate at once.
///
/// `app_config_layer` is the `koshi.kdl` layer the caller read at this
/// process's start: the router takes its log settings, `remote-listen` and the
/// shared directory it starts with from it. `None` starts on the built-in
/// defaults. Before anything else, the router installs its tracing subscriber
/// from that layer's `logging` section: with logging on, every line it writes
/// goes to `koshi-log-router.log` in the log directory. `config_directory`
/// holds the `koshi.kdl` the router reads again on every attach lookup for the
/// shared directory, on every open of the remote port for its address, and on
/// every open of a session folder for its idle minutes. An open of the remote
/// port with no `remote-listen` line adds one to that file. Every remote status
/// answer names that file. A `config_directory` of `None` reads no file.
///
/// `config_migration_error` is the failure of the config migration that ran
/// before this call, or `None` when it did not fail. Once this router holds the
/// router lock, the failure is written to the router log at warn level.
pub fn run_router(
    runtime_directory: &Path,
    config_directory: Option<&Path>,
    app_config_layer: Option<PartialKoshiConfig>,
    should_wait_for_lock: bool,
    config_migration_error: Option<&CliError>,
    original_soft_open_file_limit: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    koshi_host::open_file_limit::raise_open_file_limit(original_soft_open_file_limit);
    let _ = initialize_tracing(koshi_link::config::build_logging_parameters(
        app_config_layer.as_ref(),
        LogFileOwner::Router,
    ));
    koshi_paths::ensure_private_directory(runtime_directory)?;

    // The path of the program this router runs, as
    // `koshi_host::program_path::resolve_program_path` reads it at its first
    // call, here. A restart and every session server it starts run the binary
    // at this path. The watch takes the file at that path, as it is now, as the
    // one this router runs.
    let executable_path = koshi_host::program_path::resolve_program_path()?;
    let executable_watch = Arc::new(ExecutableWatch::from_executable_path(
        executable_path.clone(),
        BUILD_VERSION,
    ));

    // Where this machine's remote access tokens live, resolved once here. A
    // machine with no resolvable data directory has no store and holds no
    // remote access token.
    let data_directory = koshi_paths::resolve_data_directory();
    let token_store_path = data_directory.as_deref().map(resolve_token_store_path);

    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(resolve_router_lock_path(runtime_directory))?;
    if !take_router_lock(
        &lock_file,
        should_wait_for_lock || is_restarted_router_image(runtime_directory),
    )? {
        return Ok(());
    }
    // A resume record the previous image wrote stands read and deleted here,
    // before anything is bound: its carried sockets are this process's own
    // inherited descriptors (Unix) or handles duplicated into it (Windows).
    // It rebuilds into the registries below, before the router socket is
    // bound; no forward admission reaches them until `RemoteState` holds
    // them.
    let router_resume_read = resume_record::read_router_resume_record(
        &resolve_router_resume_record_path(runtime_directory),
    );
    let write_journal = koshi_paths::resolve_state_directory()
        .and_then(|state_directory| match crate::file_service::write_journal::WriteJournal::open_write_journal(&state_directory, runtime_directory) {
            Ok(write_journal) => {
                let replay_counts = write_journal.replay_write_journal();
                if replay_counts.restored_write_count > 0
                    || replay_counts.discarded_record_count > 0
                    || replay_counts.kept_unreadable_record_count > 0
                    || replay_counts.deferred_record_count > 0
                {
                    tracing::info!(
                        restored_write_count = replay_counts.restored_write_count,
                        discarded_record_count = replay_counts.discarded_record_count,
                        kept_unreadable_record_count = replay_counts.kept_unreadable_record_count,
                        deferred_record_count = replay_counts.deferred_record_count,
                        "the file service write journal replayed"
                    );
                } else {
                    tracing::debug!("the file service write journal replayed with no records");
                }
                Some(write_journal)
            }
            Err(journal_error) => {
                tracing::warn!(%journal_error, "the file service write journal folder is not available");
                None
            }
        });
    if let Some(config_migration_error) = config_migration_error {
        tracing::warn!(
            %config_migration_error,
            "the config files could not be migrated; the router starts with them as they are"
        );
    }
    #[cfg(unix)]
    let inherited_child_process_ids = if should_wait_for_lock {
        Vec::new()
    } else {
        match process::list_child_process_ids() {
            Ok(child_process_ids) => child_process_ids,
            Err(child_process_list_error) => {
                tracing::warn!(
                    %child_process_list_error,
                    "the children of this process could not be listed; the next router takes over"
                );
                match hand_over_router_to_next_process(&executable_path, runtime_directory) {
                    Ok(_new_router_child) => return Ok(()),
                    Err(handover_error) => {
                        tracing::error!(
                            %handover_error,
                            "the next router could not start; this router serves, and each child it could not list stays unreaped until it ends"
                        );
                        Vec::new()
                    }
                }
            }
        }
    };

    if let Some(data_directory) = data_directory.as_deref() {
        for migration_error in migrate_remote_listener_files(data_directory) {
            tracing::warn!(%migration_error, "remote access files could not be migrated");
        }
    }

    let (forward_registry, forward_records, carried_session_folders) = match router_resume_read
        .outcome
    {
        resume_record::RouterResumeReadOutcome::Parsed(mut parsed_router_resume) => {
            let carried_session_folders = parsed_router_resume.take_session_folders();
            let (forward_registry, forward_records) = resume_record::rebuild_registries_from_resume(
                *parsed_router_resume,
                Instant::now(),
                token_store_path.as_deref(),
            );
            (forward_registry, forward_records, carried_session_folders)
        }
        resume_record::RouterResumeReadOutcome::Absent
        | resume_record::RouterResumeReadOutcome::Rejected => (
            ForwardConnectionRegistry::new(),
            ForwardRecordRegistry::new(),
            Vec::new(),
        ),
    };
    // On Windows this router opens the previous router the record names,
    // signals the resume event once every carried socket is imported, and
    // waits until the previous router exits. Only then does it bind the
    // router socket and the remote listener.
    #[cfg(windows)]
    {
        let previous_router_process = router_resume_read
            .previous_router_process
            .and_then(open_previous_router_process);
        let _ = koshi_ipc::transport::signal_named_event(&format!(
            "Local\\koshi-router-resume-{}",
            std::process::id()
        ));
        if let Some(previous_router_process) = previous_router_process {
            if let Err(wait_error) =
                koshi_ipc::transport::wait_for_process_exit(&previous_router_process)
            {
                tracing::warn!(
                    %wait_error,
                    "the wait for the previous router to exit failed; this router binds at once"
                );
            }
        }
    }

    // Trust order: the address is checked against the private directory
    // before anything at it is touched.
    let router_socket_address = compute_router_socket_address(runtime_directory);
    validate_socket_address(&router_socket_address, runtime_directory)?;
    reclaim_stale_socket(&router_socket_address)?;
    let listener = Listener::bind(&router_socket_address)?;

    let router_connection_token = ConnectionToken::generate();
    let endpoint_path = resolve_router_endpoint_path(runtime_directory);
    let router_endpoint_file = EndpointFile {
        socket_address: router_socket_address.clone(),
        connection_token: router_connection_token.clone(),
        process_id: std::process::id(),
    };
    if let Err(endpoint_write_error) = router_endpoint_file.write_to_path(&endpoint_path) {
        drop(listener);
        delete_socket_file(&router_socket_address);
        return Err(endpoint_write_error.into());
    }
    let program_file_path = resolve_router_program_file_path(runtime_directory);
    if let Err(program_file_write_error) = executable_watch
        .build_server_program_file()
        .write_to_path(&program_file_path)
    {
        let _ = std::fs::remove_file(&endpoint_path);
        drop(listener);
        delete_socket_file(&router_socket_address);
        return Err(program_file_write_error.into());
    }
    #[cfg(unix)]
    let mut runtime_file_keeper = start_router_file_keeper(runtime_directory);

    let startup_server_config = merge_server(
        ServerConfig::default(),
        app_config_layer.into_iter().collect(),
    );
    let upload_cleaner = koshi_paths::resolve_uploads_directory().and_then(|uploads_directory| {
        UploadCleaner::start(uploads_directory, config_directory.map(Path::to_path_buf))
    });
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let mut router_sessions = create_router_sessions(
        runtime_directory,
        koshi_link::config::compute_shared_sessions_base_directory(&startup_server_config)
            .as_deref(),
        &router_events_sender,
    );
    #[cfg(unix)]
    adopt_inherited_children(
        inherited_child_process_ids,
        &mut router_sessions,
        &router_events_sender,
    );

    let is_shutting_down = Arc::new(AtomicBool::new(false));
    let router_request_gate = Arc::new(RouterRequestGate::default());
    let router_config_access =
        Arc::new(RouterConfigAccess::from_config_directory(config_directory));
    let accept_thread = match start_router_accept_thread(
        listener,
        router_connection_token,
        router_events_sender.clone(),
        &is_shutting_down,
        Arc::clone(&executable_watch),
        Arc::clone(&router_request_gate),
        router_config_access,
    ) {
        Ok(accept_thread_handle) => accept_thread_handle,
        Err(accept_thread_error) => {
            let _ = std::fs::remove_file(&program_file_path);
            let _ = std::fs::remove_file(&endpoint_path);
            delete_socket_file(&router_socket_address);
            return Err(accept_thread_error.into());
        }
    };

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut restored_session_folder_service =
        crate::session_folder_service::SessionFolderService::default();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(data_directory) = data_directory.as_deref() {
        let carried_session_folders = carried_session_folders
            .into_iter()
            .map(|session_folder| {
                tracing::info!(
                    state_folder_key = %session_folder.state_folder_key,
                    server_reference = %session_folder.server_reference,
                    mount_kind = ?session_folder.mount_kind,
                    "a session folder descriptor was carried across the restart"
                );
                crate::session_folder_service::CarriedSessionFolder {
                    state_folder_key: session_folder.state_folder_key,
                    server_reference: session_folder.server_reference,
                    mount_key: session_folder.mount_key,
                    idle_minutes: session_folder.idle_minutes,
                    carried_socket: session_folder.carried_socket,
                }
            })
            .collect();
        restored_session_folder_service.restore_carried_session_folders(
            data_directory,
            carried_session_folders,
            &router_events_sender,
        );
        restored_session_folder_service.open_folders_with_waiting_edits(
            data_directory,
            config_directory,
            &router_events_sender,
        );
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = carried_session_folders;

    let mut remote_state = RemoteState {
        ended_grant_token_hashes: Vec::new(),
        remote_port_state: RemotePortState::Off {
            named_address: startup_server_config.remote_listen_address,
        },
        address_watch_state: AddressWatchState::Unneeded,
        next_address_watch_number: 0,
        admission_limits: AdmissionLimits::new(),
        data_directory,
        admitted_remote_connections: Vec::new(),
        next_remote_connection_id: 0,
        full_capacity_warning: WarningRateLimiter::new(),
        token_use_writer: token_store_path.clone().and_then(TokenUseWriter::start),
        invite_run_clock: InviteRunClock::from_router_start(Instant::now()),
        forward_registry,
        forward_records,
        file_service_watch_registry: crate::file_service::watch::create_watch_registry(),
        file_service_write_context: crate::file_service::write::create_write_context(
            write_journal,
            router_events_sender.clone(),
        ),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        session_folder_service: restored_session_folder_service,
    };
    start_remote_port(&mut remote_state, &executable_watch, &router_events_sender);

    #[cfg(windows)]
    let mut windows_resume_wait: Option<WindowsResumeWait> = None;
    let router_end: Result<(), Box<dyn std::error::Error>> = loop {
        match run_dispatch_loop(
            runtime_directory,
            config_directory,
            &executable_watch,
            token_store_path.as_deref(),
            &router_events_sender,
            &router_events_receiver,
            &router_request_gate,
            ROUTER_IDLE_TIMEOUT_DURATION,
            SESSION_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut remote_state,
        ) {
            RouterExit::Idle => break Ok(()),
            #[cfg(unix)]
            RouterExit::ChildReaperFailed(child_reap_error) => {
                // A deadline of now closes the intake at once, whatever is open.
                router_request_gate.close_once_connections_end(Instant::now());
                break Err(child_reap_error.into());
            }
            RouterExit::Restart => {
                let open_connection_count = router_request_gate
                    .close_once_connections_end(Instant::now() + CONNECTION_DRAIN_TIMEOUT_DURATION);
                if open_connection_count > 0 {
                    tracing::warn!(
                        open_connection_count,
                        "connections are still open when the router restarts"
                    );
                }
                if let Some(token_use_writer) = remote_state.token_use_writer.take() {
                    token_use_writer.finish();
                }
                #[cfg(unix)]
                {
                    // Carry every forward into the next image: pause each
                    // connection's stream I/O, shut its TLS link, export it,
                    // and write `router.resume`. The program file is removed
                    // before the exec: the image that follows writes its own.
                    // The exec call returns only when it failed, having put
                    // the SIGPIPE ignore back. A record that cannot be
                    // written, or an exec that fails, rolls the carry back.
                    // A start time that cannot be read runs no restart. The
                    // failure is logged, and the loop serves on with the
                    // program file written again below.
                    let resume_record_path = resolve_router_resume_record_path(runtime_directory);
                    let built_resume =
                        build_router_resume_for_restart(&remote_state, std::process::id());
                    if let Some(resume_file) = &built_resume.resume_file {
                        match resume_record::write_router_resume_file(
                            &resume_record_path,
                            resume_file,
                        ) {
                            Ok(()) => {
                                let _ = std::fs::remove_file(&program_file_path);
                                let exec_error =
                                    restart_by_exec(&executable_path, runtime_directory);
                                tracing::warn!(
                                    executable_path = %executable_path.display(),
                                    %exec_error,
                                    "the router could not restart into its program file; it keeps serving its build"
                                );
                            }
                            Err(write_error) => {
                                tracing::warn!(
                                    "the router resume record could not be written ({write_error}); \
                                     the forwards keep serving on this build"
                                );
                            }
                        }
                        roll_back_router_carry(
                            &resume_file.carried_sockets,
                            &resume_record_path,
                            &built_resume.kept_engines,
                        );
                    }
                    remote_state.forward_records.resume_all_router_accepting();
                    if let Err(program_file_write_error) = executable_watch
                        .build_server_program_file()
                        .write_to_path(&program_file_path)
                    {
                        tracing::error!(
                            %program_file_write_error,
                            "the router program file could not be written again"
                        );
                    }
                    runtime_file_keeper = start_router_file_keeper(runtime_directory);
                }
                #[cfg(windows)]
                match hand_over_router_to_next_process(&executable_path, runtime_directory) {
                    Ok(mut new_router_child) => {
                        // The new router waits for the lock this one drops
                        // last. A carry that cannot complete stops that
                        // waiting router, resumes every forward here, and
                        // keeps this router serving its build.
                        match prepare_windows_handover(
                            &remote_state,
                            runtime_directory,
                            new_router_child.id(),
                        ) {
                            Some(resume_wait) => {
                                windows_resume_wait = Some(resume_wait);
                                break Ok(());
                            }
                            None => {
                                if let Err(kill_error) = new_router_child.kill() {
                                    tracing::warn!(
                                        %kill_error,
                                        "the waiting next router could not be stopped"
                                    );
                                }
                                let _ = new_router_child.wait();
                                remote_state.forward_records.resume_all_router_accepting();
                            }
                        }
                    }
                    Err(handover_error) => tracing::warn!(
                        executable_path = %executable_path.display(),
                        %handover_error,
                        "the next router could not start; this router keeps serving its build"
                    ),
                }
                remote_state.token_use_writer =
                    token_store_path.clone().and_then(TokenUseWriter::start);
                router_request_gate.reopen_intake();
                remote_state
                    .file_service_write_context
                    .commit_gate
                    .open_to_new_commits();
                update_remote_port(
                    &mut remote_state,
                    config_directory,
                    &executable_watch,
                    &router_events_sender,
                );
                executable_watch.schedule_restart_retry();
            }
        }
    };

    if let Some(token_use_writer) = remote_state.token_use_writer.take() {
        token_use_writer.finish();
    }

    is_shutting_down.store(true, Ordering::SeqCst);
    // The accept loop sits blocked in `accept`. A bare connection wakes it,
    // and it reads the flag. The connection stays open until the join
    // returns.
    if let Ok(wake_connection) = Connection::connect(&router_socket_address) {
        let _ = accept_thread.join();
        drop(wake_connection);
    }
    #[cfg(unix)]
    drop(runtime_file_keeper);
    drop(upload_cleaner);
    let _ = std::fs::remove_file(&program_file_path);
    // A router that failed leaves its endpoint file. Its sessions read that file
    // as a router that ended, and one of them starts the next router.
    if router_end.is_ok() {
        let _ = std::fs::remove_file(&endpoint_path);
    }
    delete_socket_file(&router_socket_address);
    if let Some(write_journal) = &remote_state.file_service_write_context.write_journal {
        write_journal.release_journal_lock();
    }
    drop(lock_file);
    #[cfg(windows)]
    if let Some(resume_wait) = windows_resume_wait.take() {
        // The lock stands dropped. The wait ends when the next router
        // signals that it imported every carried socket, or when it exits.
        // The event handle stays open through the wait. Then this image
        // closes its own handles, by ending.
        let _ = koshi_ipc::transport::wait_for_event_or_process_exit(
            &resume_wait.event_handle,
            resume_wait.new_router_process_id,
        );
        drop(resume_wait);
    }
    router_end
}

/// Start the keeper of the router's runtime files in `runtime_directory`:
/// `router.json`, `router.program`, `router.sock` and `router.lock`, as
/// [`RuntimeFileKeeper::start`] states.
#[cfg(unix)]
fn start_router_file_keeper(runtime_directory: &Path) -> RuntimeFileKeeper {
    RuntimeFileKeeper::start(vec![
        resolve_router_endpoint_path(runtime_directory),
        resolve_router_program_file_path(runtime_directory),
        PathBuf::from(compute_router_socket_address(runtime_directory)),
        resolve_router_lock_path(runtime_directory),
    ])
}

/// Whether this process is a router that restarted in place: the endpoint file
/// of `runtime_directory` names this process id. The system can hold the router
/// lock of the image that ended for some milliseconds after the new image
/// starts.
fn is_restarted_router_image(runtime_directory: &Path) -> bool {
    EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory))
        .is_ok_and(|router_endpoint| router_endpoint.process_id == std::process::id())
}

/// Take the router lock. `true` means this process holds it, and `false` that
/// another router does.
///
/// Without `should_wait_for_lock` one attempt decides it. With `should_wait_for_lock` the
/// attempt is repeated every [`LOCK_HANDOVER_POLL_INTERVAL_DURATION`] for up to
/// [`LOCK_HANDOVER_TIMEOUT_DURATION`], and a wait that runs out reads as another router
/// holding it.
fn take_router_lock(lock_file: &File, should_wait_for_lock: bool) -> std::io::Result<bool> {
    let lock_wait_deadline = Instant::now() + LOCK_HANDOVER_TIMEOUT_DURATION;
    loop {
        match FileExt::try_lock(lock_file) {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => {
                if !should_wait_for_lock || Instant::now() >= lock_wait_deadline {
                    return Ok(false);
                }
                std::thread::sleep(LOCK_HANDOVER_POLL_INTERVAL_DURATION);
            }
            Err(TryLockError::Error(lock_error)) => return Err(lock_error),
        }
    }
}

/// Follow the address `koshi.kdl` names and open the remote port on it, when
/// the operator has switched remote access on. The watch of the address starts
/// before the port is tried.
///
/// An address alone opens nothing. The port opens the first time the operator
/// runs `koshi invite`, which writes the record beside the certificate, and on
/// every start after that.
///
/// A port that does not open is reported and stays
/// [`RemotePortState::Closed`]. Local clients are served whatever the remote
/// setting does.
fn start_remote_port(
    remote_state: &mut RemoteState,
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) {
    let RemotePortState::Off {
        named_address: Some(listen_address),
    } = remote_state.remote_port_state
    else {
        return;
    };
    let Some(data_directory) = remote_state
        .data_directory
        .clone()
        .filter(|data_directory| is_remote_access_enabled(data_directory))
    else {
        tracing::info!(
            "remote listen address {listen_address} is set, but remote access was never switched on; \
             run `koshi invite` to switch it on"
        );
        return;
    };
    remote_state.address_watch_state =
        remote_state.start_address_watch(listen_address, router_events_sender);
    remote_state.remote_port_state = open_or_close_remote_port(
        remote_state,
        &data_directory,
        listen_address,
        executable_watch,
        router_events_sender,
    );
    if let RemotePortState::Closed { closed_reason, .. } = &remote_state.remote_port_state {
        tracing::warn!(
            "{}; local clients are unaffected",
            closed_reason.format_with_address(listen_address)
        );
    }
}

/// What a remote port presents: this machine's certificate from
/// `data_directory` ([`load_or_create_certificate`]).
///
/// # Errors
/// The certificate that could not be read, generated or written, or that could
/// not be turned into a TLS configuration.
fn load_remote_listener_identity(data_directory: &Path) -> Result<RemoteListenerIdentity, String> {
    let (certificate_file, certificate_fingerprint) = load_or_create_certificate(data_directory)
        .map_err(|certificate_error| certificate_error.to_string())?;
    RemoteListenerIdentity::from_certificate_file(&certificate_file, certificate_fingerprint)
        .map_err(|identity_error| identity_error.to_string())
}

/// This machine's certificate and its fingerprint, generating one when there is
/// none to read.
///
/// The certificate koshi generates names `koshi`. A dialling client checks the
/// fingerprint of the certificate it is shown and nothing else about it.
///
/// # Errors
/// [`IpcError::RemoteFileUnreadable`] for an existing certificate that cannot
/// be read. [`IpcError::RemoteFileWrite`] names a certificate that could not
/// be generated or written.
fn load_or_create_certificate(
    data_directory: &Path,
) -> Result<(CertificateFile, String), IpcError> {
    let certificate_file_path = CertificateFile::resolve_certificate_file_path(data_directory);
    match std::fs::symlink_metadata(&certificate_file_path) {
        Ok(_) => {
            let certificate_file = CertificateFile::load_from_path(&certificate_file_path)?;
            let certificate_fingerprint =
                tls::compute_certificate_fingerprint(&certificate_file.cert_der);
            return Ok((certificate_file, certificate_fingerprint));
        }
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => {}
        Err(read_error) => {
            return Err(IpcError::RemoteFileUnreadable {
                remote_file: RemoteFile::Certificate,
                remote_file_path: certificate_file_path.display().to_string(),
                error_detail: read_error.to_string(),
            });
        }
    }
    let generated_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .map_err(|certificate_generation_error| IpcError::RemoteFileWrite {
            remote_file: RemoteFile::Certificate,
            remote_file_path: certificate_file_path.display().to_string(),
            error_detail: format!(
                "the certificate could not be generated: {certificate_generation_error}"
            ),
        })?;
    let certificate_file = CertificateFile {
        file_format: CERTIFICATE_FILE_FORMAT,
        cert_der: generated_certificate.cert.der().to_vec(),
        key_der: generated_certificate.signing_key.serialize_der(),
    };
    certificate_file.write_to_path(&certificate_file_path)?;
    let certificate_fingerprint = tls::compute_certificate_fingerprint(&certificate_file.cert_der);
    Ok((certificate_file, certificate_fingerprint))
}

/// Replace this process's running image with the binary at `executable_path`, serving the
/// same runtime directory. The call returns only when the exec failed, and
/// hands back that error, on the terms
/// [`exec_and_keep_ignoring_sigpipe`](koshi_link::process::exec_and_keep_ignoring_sigpipe)
/// states.
///
/// A successful exec closes the router lock file with every other descriptor
/// the standard library opened close-on-exec. The new image's [`run_router`]
/// then waits for the lock and takes it, reclaims the socket path, binds, writes a fresh
/// endpoint file, and asks every running session to describe itself — under
/// the same process id.
#[cfg(unix)]
fn restart_by_exec(executable_path: &Path, runtime_directory: &Path) -> std::io::Error {
    let mut restart_command = std::process::Command::new(executable_path);
    restart_command
        .arg(ROUTER_SUBCOMMAND)
        .arg(RUNTIME_DIRECTORY_FLAG)
        .arg(runtime_directory);
    if let Some(original_soft_limit) = koshi_host::open_file_limit::get_original_open_file_limit() {
        restart_command
            .arg("--original-soft-nofile")
            .arg(original_soft_limit.to_string());
    }
    koshi_link::process::exec_and_keep_ignoring_sigpipe(&mut restart_command)
}

/// Start the binary at `executable_path` as a new router over the same runtime directory,
/// waiting for the lock this router still holds.
///
/// The new router is detached as
/// [`koshi_host::detached_process::configure_detached_process`] sets it. An
/// error means nothing was started.
fn hand_over_router_to_next_process(
    executable_path: &Path,
    runtime_directory: &Path,
) -> std::io::Result<std::process::Child> {
    let mut next_router_command = std::process::Command::new(executable_path);
    koshi_host::detached_process::configure_detached_process(&mut next_router_command)
        .arg(ROUTER_SUBCOMMAND)
        .arg(RUNTIME_DIRECTORY_FLAG)
        .arg(runtime_directory)
        .arg(WAIT_FOR_LOCK_FLAG)
        .spawn()
}

/// Where the router resume record lives: `router.resume` directly inside
/// `runtime_directory`, beside the endpoint and program files.
fn resolve_router_resume_record_path(runtime_directory: &Path) -> PathBuf {
    runtime_directory.join(resume_record::ROUTER_RESUME_FILE_NAME)
}

/// Undo a carry whose restart did not complete: put close-on-exec back on
/// every Unix descriptor of `carried_sockets`, delete the record at
/// `resume_record_path` when it stands, and resume stream I/O on every
/// engine of `kept_engines`. Router listeners resume through
/// `ForwardRecordRegistry::resume_all_router_accepting`.
fn roll_back_router_carry(
    carried_sockets: &[koshi_ipc::forward_stream::CarriedSocket],
    resume_record_path: &Path,
    kept_engines: &[ForwardStreamEngine],
) {
    #[cfg(unix)]
    for carried_socket in carried_sockets {
        for descriptor in carried_socket.list_unix_descriptors() {
            let _ = koshi_ipc::forward_stream::set_descriptor_close_on_exec(descriptor, true);
        }
    }
    #[cfg(not(unix))]
    let _ = carried_sockets;
    let _ = std::fs::remove_file(resume_record_path);
    for engine in kept_engines {
        engine.resume_stream_socket_io();
    }
}

/// Open the previous router that `previous_router_process` names, for a
/// wait on its exit. `None`, with a warning, when that process is gone:
/// it cannot be opened, or the process with its id started at another
/// time.
#[cfg(windows)]
fn open_previous_router_process(
    previous_router_process: resume_record::RouterProcessIdentity,
) -> Option<std::os::windows::io::OwnedHandle> {
    let process_handle = match koshi_ipc::transport::open_process_for_exit_wait(
        previous_router_process.process_id,
    ) {
        Ok(process_handle) => process_handle,
        Err(open_error) => {
            tracing::warn!(
                %open_error,
                "the previous router could not be opened; this router binds at once"
            );
            return None;
        }
    };
    let is_previous_router =
        resume_record::RouterProcessIdentity::find(previous_router_process.process_id)
            == Some(previous_router_process);
    if !is_previous_router {
        tracing::warn!(
            "the previous router exited and its process id names another process; \
             this router binds at once"
        );
        return None;
    }
    Some(process_handle)
}

/// What the old Windows router waits on after its lock drops: the named
/// event the next router signals once it imported every carried socket,
/// held open through the wait, and the next router's process id.
#[cfg(windows)]
struct WindowsResumeWait {
    /// This router's handle on the resume event.
    event_handle: std::os::windows::io::OwnedHandle,
    /// The process id of the next router.
    new_router_process_id: u32,
}

/// Prepare the handover to the next Windows router `new_router_process_id`:
/// create the resume event `Local\koshi-router-resume-<id>`, build the
/// record, and write it in `runtime_directory`, also when nothing stands to
/// carry. `None` when the event, a start time or the record write failed:
/// every failure is logged, a failure after the build rolls the carry back,
/// and this router keeps serving.
#[cfg(windows)]
fn prepare_windows_handover(
    remote_state: &RemoteState,
    runtime_directory: &Path,
    new_router_process_id: u32,
) -> Option<WindowsResumeWait> {
    let event_name = format!("Local\\koshi-router-resume-{new_router_process_id}");
    let event_handle = match koshi_ipc::transport::create_named_event_for_current_user(&event_name)
    {
        Ok(event_handle) => event_handle,
        Err(event_error) => {
            tracing::warn!(
                %event_error,
                "the router resume event could not be created; this router keeps serving its build"
            );
            return None;
        }
    };
    let built_resume = build_router_resume_for_restart(remote_state, new_router_process_id);
    let resume_file = built_resume.resume_file?;
    let resume_record_path = resolve_router_resume_record_path(runtime_directory);
    if let Err(write_error) =
        resume_record::write_router_resume_file(&resume_record_path, &resume_file)
    {
        tracing::warn!(
            "the router resume record could not be written ({write_error}); \
             this router keeps serving its build"
        );
        roll_back_router_carry(
            &resume_file.carried_sockets,
            &resume_record_path,
            &built_resume.kept_engines,
        );
        return None;
    }
    Some(WindowsResumeWait {
        event_handle,
        new_router_process_id,
    })
}

/// What [`build_router_resume_for_restart`] gathered.
struct BuiltRouterResumeForRestart {
    /// The record ready to write, also when nothing stands to carry.
    /// `None` when the start time of the reading or the writing process
    /// could not be read: nothing was paused, and the restart does not run.
    resume_file: Option<Box<resume_record::RouterResumeFile>>,
    /// The engines whose connections exported whole and stand paused: a
    /// restart that does not complete resumes exactly these.
    kept_engines: Vec<ForwardStreamEngine>,
}

/// Pause and export every live and away forward connection of
/// `remote_state` into one resume record that the router process
/// `reader_process_id` reads, on the dispatcher thread that owns the
/// registries. Every file service connection ends first: its engine
/// closes and its socket shuts down. The pause ends each forward
/// connection's link. This process stands
/// in the record as its writer. A live connection's TLS link shuts after
/// its pause. A connection whose export fails is closed and dropped with a
/// warning, and its records leave with it; every other connection stands
/// paused in the returned engines. Router listeners pause accepting
/// first, and their sources and pending connections carry with the
/// record.
fn build_router_resume_for_restart(
    remote_state: &RemoteState,
    reader_process_id: u32,
) -> BuiltRouterResumeForRestart {
    struct ResumeConnectionTarget {
        engine: ForwardStreamEngine,
        tcp_stream: Option<std::net::TcpStream>,
        grant_token_hash: String,
        current_resume_token_hash: String,
        previous_resume_token_hash: Option<String>,
        away_elapsed_ms: u64,
    }
    let now = Instant::now();
    let writer_process = resume_record::RouterProcessIdentity::find(std::process::id());
    let reader_process = if reader_process_id == std::process::id() {
        writer_process
    } else {
        resume_record::RouterProcessIdentity::find(reader_process_id)
    };
    let (Some(writer_process), Some(reader_process)) = (writer_process, reader_process) else {
        tracing::warn!(
            "the start time of the writing or the reading router could not be read; \
             the router does not restart"
        );
        return BuiltRouterResumeForRestart {
            resume_file: None,
            kept_engines: Vec::new(),
        };
    };
    remote_state.forward_records.pause_all_router_accepting();
    remote_state
        .forward_records
        .wait_until_router_accepting_paused();
    // Accepting stands paused from here to the exec or the resume below:
    // every listener source and pending connection sits in its shared
    // listener state.
    // Every file service connection ends here: its engine closes and its
    // socket shuts down. The restarted router carries none of them.
    for admitted_connection in &remote_state.admitted_remote_connections {
        if let RemoteConnectionRole::FileService {
            file_service_engine,
        } = &admitted_connection.connection_role
        {
            file_service_engine.close_all();
            koshi_ipc::tls::shut_down_tcp_stream(&admitted_connection.tcp_stream);
        }
    }
    let mut targets: Vec<ResumeConnectionTarget> = Vec::new();
    for admitted_connection in &remote_state.admitted_remote_connections {
        if let RemoteConnectionRole::Forward {
            forward_engine,
            current_resume_token_hash,
            previous_resume_token_hash,
        } = &admitted_connection.connection_role
        {
            targets.push(ResumeConnectionTarget {
                engine: forward_engine.clone(),
                tcp_stream: admitted_connection.tcp_stream.try_clone().ok(),
                grant_token_hash: admitted_connection.token_hash.clone(),
                current_resume_token_hash: current_resume_token_hash.clone(),
                previous_resume_token_hash: previous_resume_token_hash.clone(),
                away_elapsed_ms: 0,
            });
        }
    }
    for away_snapshot in remote_state.forward_registry.list_away_connections() {
        targets.push(ResumeConnectionTarget {
            engine: away_snapshot.engine.clone(),
            tcp_stream: None,
            grant_token_hash: away_snapshot.grant_token_hash.clone(),
            current_resume_token_hash: away_snapshot.current_resume_token_hash.clone(),
            previous_resume_token_hash: away_snapshot.previous_resume_token_hash.clone(),
            away_elapsed_ms: now
                .saturating_duration_since(away_snapshot.went_away_at)
                .as_millis() as u64,
        });
    }
    let record_snapshots = remote_state.forward_records.list_records_for_carrying(now);

    let mut connection_inputs: Vec<resume_record::RouterResumeConnectionInput> = Vec::new();
    let mut connection_index_by_engine: HashMap<ForwardStreamEngine, usize> = HashMap::new();
    let mut kept_engines: Vec<ForwardStreamEngine> = Vec::new();
    for target in &targets {
        target.engine.pause_stream_socket_io();
        if let Some(tcp_stream) = &target.tcp_stream {
            koshi_ipc::tls::shut_down_tcp_stream(tcp_stream);
        }
        match target.engine.export_carried_connection(reader_process_id) {
            Ok(carried_connection) => {
                if !carried_connection.dropped_stream_ids.is_empty() {
                    tracing::warn!(
                        "carried streams {:?} of a forward connection could not be exported; \
                         those streams end",
                        carried_connection.dropped_stream_ids
                    );
                }
                connection_index_by_engine.insert(target.engine.clone(), connection_inputs.len());
                kept_engines.push(target.engine.clone());
                connection_inputs.push(resume_record::RouterResumeConnectionInput {
                    grant_token_hash: target.grant_token_hash.clone(),
                    current_resume_token_hash: target.current_resume_token_hash.clone(),
                    previous_resume_token_hash: target.previous_resume_token_hash.clone(),
                    away_elapsed_ms: target.away_elapsed_ms,
                    carried: carried_connection,
                });
            }
            Err(export_error) => {
                tracing::warn!(
                    "a forward connection could not be exported ({export_error:?}); it ends"
                );
                target.engine.close_all();
            }
        }
    }

    let mut recorded_records: Vec<resume_record::RecordedForwardRecord> = Vec::new();
    for record_snapshot in &record_snapshots {
        let Some(connection_index) = connection_index_by_engine
            .get(&record_snapshot.carrier_engine)
            .copied()
        else {
            continue;
        };
        recorded_records.push(resume_record::RecordedForwardRecord {
            forward_id: record_snapshot.forward_id,
            direction: record_snapshot.direction,
            bound_listen_end: record_snapshot.bound_listen_end.clone(),
            connect_end: record_snapshot.connect_end.clone(),
            grant_token_hash: record_snapshot.grant_token_hash.clone(),
            away_elapsed_ms: record_snapshot.away_elapsed_ms,
            connection_index,
        });
    }
    let kept_record_ids: HashSet<u64> = recorded_records
        .iter()
        .map(|record| record.forward_id)
        .collect();
    let carried_router_listeners = remote_state
        .forward_records
        .list_carried_router_listeners(reader_process_id, &kept_record_ids);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let carried_session_folder_inputs: Vec<resume_record::RouterResumeSessionFolderInput> =
        remote_state
            .session_folder_service
            .export_carried_session_folders(reader_process_id)
            .into_iter()
            .map(
                |session_folder_export| resume_record::RouterResumeSessionFolderInput {
                    state_folder_key: session_folder_export.state_folder_key,
                    server_reference: session_folder_export.server_reference,
                    mount_key: session_folder_export.mount_key,
                    idle_minutes: session_folder_export.idle_minutes,
                    mount_kind: if cfg!(target_os = "linux") {
                        resume_record::SessionFolderMountKind::Fuse
                    } else {
                        resume_record::SessionFolderMountKind::Nfs
                    },
                    carried_socket: session_folder_export.carried_socket,
                },
            )
            .collect();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let carried_session_folder_inputs: Vec<resume_record::RouterResumeSessionFolderInput> =
        Vec::new();
    BuiltRouterResumeForRestart {
        resume_file: Some(Box::new(resume_record::build_router_resume_file(
            reader_process,
            writer_process,
            remote_state.forward_records.get_next_forward_id(),
            recorded_records,
            connection_inputs,
            carried_router_listeners,
            carried_session_folder_inputs,
        ))),
        kept_engines,
    }
}

/// Start the thread that accepts router connections.
fn start_router_accept_thread(
    listener: Listener,
    router_connection_token: ConnectionToken,
    router_events_sender: Sender<RouterEvent>,
    is_shutting_down: &Arc<AtomicBool>,
    executable_watch: Arc<ExecutableWatch>,
    router_request_gate: Arc<RouterRequestGate>,
    router_config_access: Arc<RouterConfigAccess>,
) -> std::io::Result<JoinHandle<()>> {
    let shutdown_flag = Arc::clone(is_shutting_down);
    std::thread::Builder::new()
        .name("koshi-router-accept".to_string())
        .spawn(move || {
            run_router_accept_loop(
                &listener,
                &router_connection_token,
                &router_events_sender,
                &shutdown_flag,
                &executable_watch,
                &router_request_gate,
                &router_config_access,
            )
        })
}

/// Accept connections until the shutdown flag is set, giving each its own
/// serving thread.
///
/// Only this router's own user is served. A connection opened by another user,
/// and one whose user cannot be read, is closed without being served. So is a
/// connection `router_request_gate` does not admit, and one whose serving
/// thread the operating system does not start. Each served connection
/// runs a check of `executable_watch`, as [`check_router_executable_file`]
/// states, and counts as open in `router_request_gate` until its serving
/// thread ends or it starts to follow a session folder. A failed accept is logged at warn level at most once inside
/// [`LOG_WINDOW_DURATION`](koshi_observability::repeated_warning::LOG_WINDOW_DURATION).
fn run_router_accept_loop(
    listener: &Listener,
    router_connection_token: &ConnectionToken,
    router_events_sender: &Sender<RouterEvent>,
    is_shutting_down: &AtomicBool,
    executable_watch: &Arc<ExecutableWatch>,
    router_request_gate: &Arc<RouterRequestGate>,
    router_config_access: &Arc<RouterConfigAccess>,
) {
    let mut accept_failure_warning = WarningRateLimiter::new();
    transport::accept_until_shutdown(
        listener,
        is_shutting_down,
        ACCEPT_RETRY_DELAY_DURATION,
        |accept_error| {
            if accept_failure_warning.record_warning_if_due(Instant::now()) {
                tracing::warn!(
                    %accept_error,
                    "the router could not accept a connection; \
                     retrying every {ACCEPT_RETRY_DELAY_DURATION:?}"
                );
            }
        },
        |connection| {
            // The OS reports which user opened the connection.
            if !matches!(connection.is_peer_same_user(), Ok(true)) {
                return;
            }
            let Some(admitted_connection) = router_request_gate.admit_connection() else {
                return;
            };
            check_router_executable_file(executable_watch, router_events_sender);
            let router_connection_token = router_connection_token.clone();
            let router_events_sender = router_events_sender.clone();
            let executable_watch = Arc::clone(executable_watch);
            let router_config_access = Arc::clone(router_config_access);
            let _ = std::thread::Builder::new()
                .name("koshi-router-connection".to_string())
                .spawn(move || {
                    let session_folder_follow = serve_router_connection(
                        connection,
                        router_connection_token,
                        &router_events_sender,
                        &executable_watch,
                        &admitted_connection,
                        &router_config_access,
                    );
                    drop(admitted_connection);
                    if let Some(session_folder_follow) = session_folder_follow {
                        serve_session_folder_follow(session_folder_follow, &router_events_sender);
                    }
                });
        },
    );
}

/// Run a check of `executable_watch`. When the router's program file holds
/// another koshi version, [`RouterEvent::RestartDue`] goes to the dispatcher
/// on `router_events_sender`, and the version is logged at info level.
pub(crate) fn check_router_executable_file(
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) {
    executable_watch.check_executable_file(build_router_restart_trigger(router_events_sender));
}

/// What a check of the router's program file runs once the file prints another
/// koshi version: log that version at info level and send
/// [`RouterEvent::RestartDue`] on `router_events_sender`.
fn build_router_restart_trigger(
    router_events_sender: &Sender<RouterEvent>,
) -> impl FnOnce(String) + Send + 'static {
    let restart_events_sender = router_events_sender.clone();
    move |installed_version| {
        tracing::info!(
            installed_version,
            "the program file holds another koshi version; the router restarts into it"
        );
        // A send that fails means the dispatcher is gone and the router is
        // already exiting.
        let _ = restart_events_sender.send(RouterEvent::RestartDue);
    }
}

/// A connection that follows one session folder.
struct SessionFolderFollow {
    connection: Connection,
    /// Closes `connection`.
    connection_closer: ConnectionCloser,
    /// The id of the request each change answers.
    request_id: u64,
    /// The number the dispatcher gave the follower.
    follower_number: u64,
    /// Gives each change to send.
    change_receiver: Receiver<SessionFolderChange>,
}

/// Serve one router connection until its peer hangs up, a fault closes it, or
/// it starts to follow a session folder. The connection is closed when this
/// returns `None`. A `FollowSessionFolder` that the dispatcher takes gives the
/// connection back for [`serve_session_folder_follow`]. `admitted_connection`
/// is dropped after this by the caller.
///
/// [`plane::read_next_request`] makes every decision that is the same on every
/// koshi protocol — the framing faults, a request kind this build does not
/// have, and the Hello. What is left is answered as
/// [`answer_connection_request`] states: an answer is written, and no answer closes
/// the connection.
///
/// A `CreateSession` with `is_claim_required` `Some(true)` is answered as
/// [`answer_claimed_create`] states. The session it started ends when this
/// returns before a `ClaimSession` with its id, also when the `Created`
/// answer cannot be written ([`UnclaimedSession`]). A second such create that
/// starts a session ends the one before it that waits for its claim. A
/// `ClaimSession` naming another id is refused.
///
/// A `Restarting` answer that has been written is reported to the dispatcher,
/// and this connection keeps serving until the router ends. A Hello refused for
/// its protocol version runs
/// [`ExecutableWatch::check_executable_file_after_refused_hello`] on
/// `executable_watch`, which sends [`RouterEvent::RestartDue`] when the program
/// file holds another koshi version.
///
/// On Unix the thread blocks SIGPIPE on its own signal mask first; a write to
/// a peer that hung up returns an error whatever the process-wide disposition
/// is.
fn serve_router_connection(
    mut connection: Connection,
    router_connection_token: ConnectionToken,
    router_events_sender: &Sender<RouterEvent>,
    executable_watch: &Arc<ExecutableWatch>,
    admitted_connection: &AdmittedRouterConnection,
    router_config_access: &RouterConfigAccess,
) -> Option<SessionFolderFollow> {
    #[cfg(unix)]
    process::block_sigpipe_on_this_thread();
    let mut router_handshake = RouterHandshake::from_connection_token(router_connection_token);
    let mut unclaimed_session: Option<UnclaimedSession> = None;
    loop {
        let (request_id, request_kind) = match plane::read_next_request::<ControlPlane>(
            &mut connection,
            &mut router_handshake,
            BUILD_VERSION,
            &|| true,
        ) {
            RequestDisposition::Answered => continue,
            RequestDisposition::VersionRefused => {
                executable_watch.check_executable_file_after_refused_hello(
                    build_router_restart_trigger(router_events_sender),
                );
                continue;
            }
            RequestDisposition::Stop => return None,
            RequestDisposition::Dispatch {
                request_id,
                request_kind,
            } => (request_id, request_kind),
        };

        let answer_result = match request_kind {
            RouterRequestKind::FollowSessionFolder { server_reference } => {
                let connection_closer = connection.create_connection_closer().ok()?;
                let follower_connection_closer = connection_closer.clone();
                let (change_sender, change_receiver) =
                    mpsc::sync_channel(MAX_QUEUED_FOLDER_CHANGE_COUNT);
                let follow_answer = admitted_connection.send_to_dispatcher(
                    router_events_sender,
                    Err(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())),
                    |response_sender| RouterEvent::FollowSessionFolder {
                        server_reference,
                        change_sender,
                        connection_closer: follower_connection_closer,
                        response_sender,
                    },
                )?;
                match follow_answer {
                    Ok(follower_number) => {
                        return Some(SessionFolderFollow {
                            connection,
                            connection_closer,
                            request_id,
                            follower_number,
                            change_receiver,
                        });
                    }
                    Err(follow_refusal) => follow_refusal,
                }
            }
            RouterRequestKind::ClaimSession { session_id } => match unclaimed_session.take() {
                Some(claimed_session) if claimed_session.session_id == session_id => {
                    claimed_session.claim();
                    RouterResult::SessionClaimed
                }
                other_unclaimed_session => {
                    unclaimed_session = other_unclaimed_session;
                    build_refused_result(format!(
                        "no session {session_id} waits for a claim on this connection"
                    ))
                }
            },
            create_request @ RouterRequestKind::CreateSession {
                is_claim_required: Some(true),
                ..
            } => {
                let (answer_result, created_unclaimed_session) = answer_claimed_create(
                    router_events_sender,
                    admitted_connection,
                    router_config_access,
                    create_request,
                )?;
                if created_unclaimed_session.is_some() {
                    unclaimed_session = created_unclaimed_session;
                }
                answer_result
            }
            request_kind => answer_connection_request(
                router_events_sender,
                admitted_connection,
                router_config_access,
                request_kind,
            )?,
        };
        let router_response = RouterResponse {
            request_id: Some(request_id),
            answer_result,
        };
        if connection.send(&router_response).is_err() {
            return None;
        }
        if router_response.answer_result == RouterResult::Restarting {
            // A send that fails means the dispatcher is gone and the router is
            // already exiting.
            let _ = router_events_sender.send(RouterEvent::RestartDue);
        }
    }
}

/// A session that a `CreateSession` with `is_claim_required` `Some(true)`
/// started on one connection, not claimed yet. A due restart of the router
/// waits while this lives. A drop before [`UnclaimedSession::claim`] sends
/// [`RouterEvent::EndUnclaimedSession`], which ends the session.
struct UnclaimedSession {
    /// The session the create started.
    session_id: SessionId,
    /// Keeps a due restart waiting. `None` once the session is claimed.
    restart_hold: Option<CommitPermit>,
    /// Where the end of the session is asked for.
    router_events_sender: Sender<RouterEvent>,
}

impl UnclaimedSession {
    /// Keep the session running, and let a due restart go on.
    fn claim(mut self) {
        self.restart_hold = None;
    }
}

impl Drop for UnclaimedSession {
    fn drop(&mut self) {
        if let Some(restart_hold) = self.restart_hold.take() {
            // A send that fails means the dispatcher is gone and the router is
            // already exiting.
            let _ = self
                .router_events_sender
                .send(RouterEvent::EndUnclaimedSession {
                    session_id: self.session_id,
                    restart_hold,
                });
        }
    }
}

/// Answer `create_request`, a `CreateSession` with `is_claim_required`
/// `Some(true)`, as [`answer_connection_request`] does, or give `None` when
/// there is no answer.
///
/// The dispatcher first gives a permit that keeps a due restart waiting. A
/// router whose restart is due refuses with [`ROUTER_RESTARTING_MESSAGE`]
/// and starts nothing. A `Created` answer comes back with the
/// [`UnclaimedSession`] that holds the permit. Every other answer comes back
/// alone, and the permit drops.
fn answer_claimed_create(
    router_events_sender: &Sender<RouterEvent>,
    admitted_connection: &AdmittedRouterConnection,
    router_config_access: &RouterConfigAccess,
    create_request: RouterRequestKind,
) -> Option<(RouterResult, Option<UnclaimedSession>)> {
    let restart_hold = match admitted_connection.send_to_dispatcher(
        router_events_sender,
        Err(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())),
        |response_sender| RouterEvent::HoldRestart { response_sender },
    )? {
        Ok(restart_hold) => restart_hold,
        Err(restarting_refusal) => return Some((restarting_refusal, None)),
    };
    let answer_result = answer_connection_request(
        router_events_sender,
        admitted_connection,
        router_config_access,
        create_request,
    )?;
    let unclaimed_session = match &answer_result {
        RouterResult::Created(session_address) => Some(UnclaimedSession {
            session_id: session_address.session_id,
            restart_hold: Some(restart_hold),
            router_events_sender: router_events_sender.clone(),
        }),
        _ => None,
    };
    Some((answer_result, unclaimed_session))
}

/// End the session `session_id` of `runtime_directory` with
/// [`end_session`](koshi_link::session_end::end_session) on a thread of its
/// own, which holds `restart_hold` until the end returns. A thread that does
/// not start leaves the end to the dispatcher. A session that no longer runs
/// counts as ended. Every other failure is logged at warn level.
fn start_unclaimed_session_end(
    runtime_directory: &Path,
    session_id: SessionId,
    restart_hold: CommitPermit,
) {
    let thread_runtime_directory = runtime_directory.to_path_buf();
    let end_spawn = std::thread::Builder::new()
        .name("koshi-router-unclaimed-session-end".to_string())
        .spawn(move || {
            end_unclaimed_session(&thread_runtime_directory, session_id);
            drop(restart_hold);
        });
    if let Err(spawn_error) = end_spawn {
        tracing::warn!(
            %spawn_error,
            %session_id,
            "an unclaimed session is ended on the dispatcher"
        );
        end_unclaimed_session(runtime_directory, session_id);
    }
}

/// End the session `session_id` of `runtime_directory`, as
/// [`start_unclaimed_session_end`] states.
fn end_unclaimed_session(runtime_directory: &Path, session_id: SessionId) {
    match koshi_link::session_end::end_session(runtime_directory, None, session_id, None) {
        Ok(_) | Err(CliError::SessionNotFound { .. }) => {}
        Err(end_error) => tracing::warn!(
            %session_id,
            %end_error,
            "a session started for a connection that closed before its claim was not ended"
        ),
    }
}

/// Send each change of `session_folder_follow` to its peer until the peer hangs
/// up, sends anything, or reads too slowly for its queue, then tell the
/// dispatcher. The connection closes when this returns. The waiting edits of a
/// change that do not fit in one frame go first, as
/// [`RouterResult::WaitingEditsPart`] answers. The dispatcher closes the
/// connection of a peer that leaves its queue full, which ends a send that
/// waits for the peer.
fn serve_session_folder_follow(
    session_folder_follow: SessionFolderFollow,
    router_events_sender: &Sender<RouterEvent>,
) {
    let SessionFolderFollow {
        connection,
        connection_closer,
        request_id,
        follower_number,
        change_receiver,
    } = session_folder_follow;
    let (mut request_reader, mut response_writer) = connection.split();
    let change_thread = std::thread::Builder::new()
        .name("koshi-session-folder-follow".to_string())
        .spawn(move || {
            #[cfg(unix)]
            process::block_sigpipe_on_this_thread();
            while let Ok(mut folder_change) = change_receiver.recv() {
                let has_sent_change = folder_change
                    .take_waiting_edits_parts()
                    .into_iter()
                    .map(RouterResult::WaitingEditsPart)
                    .chain([RouterResult::SessionFolderChanged(Box::new(folder_change))])
                    .all(|answer_result| {
                        let router_response = RouterResponse {
                            request_id: Some(request_id),
                            answer_result,
                        };
                        response_writer.send(&router_response).is_ok()
                    });
                if !has_sent_change {
                    break;
                }
            }
            connection_closer.close();
        });
    if let Err(spawn_error) = &change_thread {
        tracing::warn!(%spawn_error, "a session folder follow could not start");
    } else {
        let _ = request_reader.recv::<serde::de::IgnoredAny>();
    }
    let _ = router_events_sender.send(RouterEvent::SessionFolderFollowEnded { follower_number });
    if let Ok(change_thread) = change_thread {
        let _ = change_thread.join();
    }
}

/// The answer to `request_kind`, or `None` when there is none, as
/// [`AdmittedRouterConnection::send_to_dispatcher`] states.
///
/// Every read and write of `koshi.kdl` runs here, on the thread of the
/// connection that asks, and the dispatcher serves other requests meanwhile. An
/// `OpenConfiguredRemotePort` goes through
/// [`RouterConfigAccess::serve_open_remote_port`]. A `FindTailscaleDevice` reads
/// the status of Tailscale here too, as [`serve_find_tailscale_device`] states.
/// An `AttachLookup` reads the shared directory first, on Unix. Every other
/// request goes to the dispatcher as it is.
fn answer_connection_request(
    router_events_sender: &Sender<RouterEvent>,
    admitted_connection: &AdmittedRouterConnection,
    router_config_access: &RouterConfigAccess,
    request_kind: RouterRequestKind,
) -> Option<RouterResult> {
    if let RouterRequestKind::OpenConfiguredRemotePort {
        is_default_port_approved,
    } = request_kind
    {
        return router_config_access.serve_open_remote_port(|named_address| {
            admitted_connection.send_to_dispatcher(
                router_events_sender,
                Err(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())),
                |response_sender| RouterEvent::OpenRemotePort {
                    named_address,
                    is_default_port_approved,
                    response_sender,
                },
            )
        });
    }
    if let RouterRequestKind::FindTailscaleDevice { device_word } = &request_kind {
        return serve_find_tailscale_device(
            router_events_sender,
            admitted_connection,
            device_word,
            read_tailscale_status,
        );
    }
    let is_shared_directory_needed =
        cfg!(unix) && matches!(request_kind, RouterRequestKind::AttachLookup { .. });
    let shared_sessions_base_directory = if is_shared_directory_needed {
        koshi_link::config::find_shared_sessions_base_directory(
            router_config_access.config_directory.as_deref(),
        )
    } else {
        None
    };
    admitted_connection.ask_dispatcher(
        router_events_sender,
        request_kind,
        shared_sessions_base_directory,
    )
}

/// Answer one [`RouterRequestKind::FindTailscaleDevice`] for `device_word` on the
/// thread of the connection that asks, or give `None` for no answer, as
/// [`AdmittedRouterConnection::send_to_dispatcher`] states.
///
/// The dispatcher first gives a permit that keeps a due restart waiting until
/// this returns. A router whose restart is due refuses with
/// [`ROUTER_RESTARTING_MESSAGE`]. `read_status` is called only with the permit,
/// and the router passes [`read_tailscale_status`].
fn serve_find_tailscale_device(
    router_events_sender: &Sender<RouterEvent>,
    admitted_connection: &AdmittedRouterConnection,
    device_word: &str,
    read_status: impl FnOnce() -> Result<TailscaleStatus, TailscaleStatusError>,
) -> Option<RouterResult> {
    let _restart_hold = match admitted_connection.send_to_dispatcher(
        router_events_sender,
        Err(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())),
        |response_sender| RouterEvent::HoldRestart { response_sender },
    )? {
        Ok(restart_hold) => restart_hold,
        Err(restarting_refusal) => return Some(restarting_refusal),
    };
    Some(
        match find_invited_device(read_status(), device_word, get_local_hostname().as_deref()) {
            Ok(invited_device) => RouterResult::TailscaleDeviceFound(Box::new(invited_device)),
            Err(device_refusal) => build_refused_result(device_refusal),
        },
    )
}

/// Serve events until the router ends, leaving the session list as it stood.
///
/// Each turn of the loop first runs a liveness round once
/// `liveness_check_interval` has passed since the last one: on Unix it reaps
/// every exited child in [`RouterSessions::unwaited_child_process_ids`]
/// through [`reap_unwaited_children`], and then it starts a probe of every
/// session no thread watches. It then answers every waiting request that can
/// be answered, and waits for the next event:
///
/// - While no session is listed, no request waits, no restart is due, and
///   [`RemoteState::should_remote_port_keep_router_running`] does not hold, it
///   waits `idle_timeout`. A window that passes with no connection open in
///   `router_request_gate` closes the gate and ends the loop with
///   [`RouterExit::Idle`]. A window that passes with a connection open starts
///   the next window. A child process holds no session and keeps no loop
///   running.
/// - Otherwise it waits until the next liveness round, the next moment a
///   waiting request stops waiting for a description, or the next deadline,
///   whichever comes first. The next liveness round counts while a session no
///   thread watches is listed, or while a child waits in
///   [`RouterSessions::unwaited_child_process_ids`]. With none of those due, it
///   waits for the next event.
///
/// A reap that fails ends the loop with [`RouterExit::ChildReaperFailed`].
/// On either idle exit or reap failure the loop closes the file service
/// commit gate and waits for all admitted changes to finish.
///
/// Each event goes through [`serve_router_event`]. Once
/// [`RouterSessions::is_restart_pending`] holds, no request waits, and no
/// file service commit runs,
/// `router_request_gate` refuses every request read from then on, each event
/// already queued is served, and the loop ends with [`RouterExit::Restart`]:
/// the caller restarts this router into the program file `executable_watch`
/// checks.
///
/// `router_events_sender` is the loop's own sender, handed to every thread
/// that reports back. `token_store_path` is the file of the remote access
/// token store every token request is answered against, and `remote_state` is
/// what the router holds for remote clients.
///
/// `config_directory` is the one [`run_router`] was given.
#[allow(clippy::too_many_arguments)]
fn run_dispatch_loop(
    runtime_directory: &Path,
    config_directory: Option<&Path>,
    executable_watch: &Arc<ExecutableWatch>,
    token_store_path: Option<&Path>,
    router_events_sender: &Sender<RouterEvent>,
    router_events_receiver: &Receiver<RouterEvent>,
    router_request_gate: &RouterRequestGate,
    idle_timeout: Duration,
    liveness_check_interval: Duration,
    router_sessions: &mut RouterSessions,
    remote_state: &mut RemoteState,
) -> RouterExit {
    let mut next_liveness_check_at = Instant::now() + liveness_check_interval;
    let router_exit = loop {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        remote_state
            .session_folder_service
            .unmount_idle_folders(Instant::now());
        if Instant::now() >= next_liveness_check_at {
            #[cfg(unix)]
            if let Err(child_reap_error) =
                reap_unwaited_children(&mut router_sessions.unwaited_child_process_ids)
            {
                break RouterExit::ChildReaperFailed(child_reap_error);
            }
            start_unwatched_session_probes(
                runtime_directory,
                router_sessions,
                router_events_sender,
            );
            next_liveness_check_at = Instant::now() + liveness_check_interval;
        }
        remote_state
            .forward_registry
            .expire_away_connections(Instant::now());
        remote_state
            .forward_records
            .expire_away_records(Instant::now());
        let turn_started_at = Instant::now();
        advance_waiting_requests(
            runtime_directory,
            router_sessions,
            remote_state,
            router_events_sender,
            turn_started_at,
        );
        let has_waiting_request = router_sessions.has_waiting_request();
        if router_sessions.is_restart_pending
            && !has_waiting_request
            && !remote_state
                .file_service_write_context
                .commit_gate
                .has_running_commit()
        {
            router_request_gate.start_refusing_requests();
            while let Ok(router_event) = router_events_receiver.try_recv() {
                serve_router_event(
                    runtime_directory,
                    config_directory,
                    executable_watch,
                    token_store_path,
                    router_sessions,
                    remote_state,
                    router_events_sender,
                    router_event,
                );
            }
            router_sessions.is_restart_pending = false;
            return RouterExit::Restart;
        }
        let has_unwatched_session = router_sessions
            .session_registry
            .values()
            .any(|session_record| !session_record.has_exit_watcher);
        #[cfg(unix)]
        let has_unwaited_child = !router_sessions.unwaited_child_process_ids.is_empty();
        #[cfg(not(unix))]
        let has_unwaited_child = false;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let has_active_folders = remote_state.session_folder_service.has_active_folders();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let has_active_folders = false;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let next_session_folder_idle_wake_at =
            remote_state.session_folder_service.next_idle_unmount_at();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let next_session_folder_idle_wake_at = None;
        let next_away_wake_at = remote_state.forward_registry.find_next_away_deadline();
        let next_record_wake_at = remote_state.forward_records.next_record_deadline();
        let next_wake_at = [
            (has_unwatched_session || has_unwaited_child).then_some(next_liveness_check_at),
            has_active_folders.then_some(next_liveness_check_at),
            next_session_folder_idle_wake_at,
            find_next_waiting_request_wake_at(router_sessions, turn_started_at),
            next_away_wake_at,
            next_record_wake_at,
        ]
        .into_iter()
        .flatten()
        .min();
        let received_event = if !router_sessions.is_restart_pending
            && router_sessions.session_registry.is_empty()
            && !has_waiting_request
            && !has_active_folders
            && next_away_wake_at.is_none()
            && next_record_wake_at.is_none()
            && !remote_state.has_live_forward_connection()
            && !remote_state.has_live_file_service_connection()
            && !remote_state.should_remote_port_keep_router_running()
        {
            match router_events_receiver.recv_timeout(idle_timeout) {
                Err(RecvTimeoutError::Timeout) => {
                    if !router_request_gate.close_if_no_connection_is_open() {
                        continue;
                    }
                    None
                }
                receive_outcome => receive_outcome.ok(),
            }
        } else if let Some(next_wake_at) = next_wake_at {
            match router_events_receiver
                .recv_timeout(next_wake_at.saturating_duration_since(Instant::now()))
            {
                Err(RecvTimeoutError::Timeout) => continue,
                receive_outcome => receive_outcome.ok(),
            }
        } else {
            router_events_receiver.recv().ok()
        };
        let Some(router_event) = received_event else {
            break RouterExit::Idle;
        };
        serve_router_event(
            runtime_directory,
            config_directory,
            executable_watch,
            token_store_path,
            router_sessions,
            remote_state,
            router_events_sender,
            router_event,
        );
    };
    remote_state
        .file_service_write_context
        .commit_gate
        .close_and_wait_for_commits();
    router_exit
}

/// Serve one event.
///
/// A [`RouterEvent::ChildExited`] for a listed session sets its
/// `has_exit_watcher` to `false` and starts a probe of it. A report for a
/// session the list does not hold changes nothing. A
/// [`RouterEvent::RestartDue`] sets [`RouterSessions::is_restart_pending`]:
/// [`run_dispatch_loop`] gives [`RouterExit::Restart`] on its first turn with
/// no request waiting.
///
/// `config_directory` is the one [`run_router`] was given.
#[allow(clippy::too_many_arguments)]
fn serve_router_event(
    runtime_directory: &Path,
    config_directory: Option<&Path>,
    executable_watch: &Arc<ExecutableWatch>,
    token_store_path: Option<&Path>,
    router_sessions: &mut RouterSessions,
    remote_state: &mut RemoteState,
    router_events_sender: &Sender<RouterEvent>,
    router_event: RouterEvent,
) {
    match router_event {
        RouterEvent::RemoteStartPrepared {
            session_start_id,
            grant_token_hash,
            preparation,
        } => finish_remote_start_preparation(
            router_sessions,
            session_start_id,
            &grant_token_hash,
            preparation,
        ),
        RouterEvent::Request {
            request_kind,
            shared_sessions_base_directory,
            response_sender,
        } => serve_router_request(
            runtime_directory,
            config_directory,
            executable_watch,
            token_store_path,
            router_sessions,
            remote_state,
            router_events_sender,
            request_kind,
            shared_sessions_base_directory.as_deref(),
            response_sender,
        ),
        RouterEvent::OpenRemotePort {
            named_address,
            is_default_port_approved,
            response_sender,
        } => {
            let _ = response_sender.send(open_remote_port_from_config(
                remote_state,
                config_directory,
                named_address,
                is_default_port_approved,
                executable_watch,
                router_events_sender,
            ));
        }
        RouterEvent::HoldRestart { response_sender } => {
            let _ =
                response_sender
                    .send(hold_restart(remote_state).ok_or_else(|| {
                        build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())
                    }));
        }
        RouterEvent::EndUnclaimedSession {
            session_id,
            restart_hold,
        } => start_unclaimed_session_end(runtime_directory, session_id, restart_hold),
        RouterEvent::ChildExited(session_id) => {
            if let Some(session_record) = router_sessions.session_registry.get_mut(&session_id) {
                session_record.has_exit_watcher = false;
                let _ = start_session_probe(
                    runtime_directory,
                    router_sessions,
                    session_id,
                    router_events_sender,
                );
            }
        }
        #[cfg(unix)]
        RouterEvent::ChildProcessReaped { process_id } => {
            router_sessions
                .inherited_child_process_ids
                .remove(&process_id);
            let exited_session_ids: Vec<SessionId> = router_sessions
                .session_registry
                .iter()
                .filter(|(_, session_record)| session_record.process_id == process_id)
                .map(|(session_id, _)| *session_id)
                .collect();
            for exited_session_id in exited_session_ids {
                if let Some(session_record) =
                    router_sessions.session_registry.get_mut(&exited_session_id)
                {
                    session_record.has_exit_watcher = false;
                }
                let _ = start_session_probe(
                    runtime_directory,
                    router_sessions,
                    exited_session_id,
                    router_events_sender,
                );
            }
        }
        RouterEvent::SessionDescribed {
            session_id,
            described_session_origin,
            described_endpoint_file,
            description_answer,
        } => apply_session_description(
            runtime_directory,
            router_sessions,
            router_events_sender,
            session_id,
            &described_session_origin,
            described_endpoint_file.as_ref(),
            description_answer,
        ),
        RouterEvent::SessionProbed {
            session_id,
            probed_endpoint_file,
            session_probe_outcome,
        } => {
            let session_probe_verdict = apply_session_probe(
                runtime_directory,
                router_sessions,
                session_id,
                probed_endpoint_file.as_ref(),
                session_probe_outcome,
            );
            hand_probe_verdict_to_attach_lookups(
                runtime_directory,
                router_sessions,
                router_events_sender,
                session_id,
                &session_probe_verdict,
            );
        }
        RouterEvent::SessionServerReported {
            session_id,
            ready_report,
        } => finish_session_creation(
            runtime_directory,
            router_sessions,
            router_events_sender,
            session_id,
            ready_report,
        ),
        RouterEvent::RestartDue => {
            router_sessions.is_restart_pending = true;
            remote_state
                .file_service_write_context
                .commit_gate
                .close_to_new_commits();
        }
        RouterEvent::FileServiceCommitsEnded => {}
        RouterEvent::AddressNotice {
            watch_number,
            address_notice,
        } => serve_address_notice(
            remote_state,
            config_directory,
            watch_number,
            address_notice,
            executable_watch,
            router_events_sender,
        ),
        RouterEvent::Admission(admission_question) => {
            serve_remote_admission(
                runtime_directory,
                token_store_path,
                router_sessions,
                remote_state,
                router_events_sender,
                admission_question,
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        RouterEvent::SessionFolderOpened { mount_key, outcome } => {
            finish_session_folder_open(remote_state, &mount_key, outcome);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        RouterEvent::SessionFolderSignalled {
            server_identity,
            session_folder_signal,
        } => remote_state
            .session_folder_service
            .apply_folder_signal(&server_identity, session_folder_signal),
        RouterEvent::FollowSessionFolder {
            server_reference,
            change_sender,
            connection_closer,
            response_sender,
        } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let follow_result = match &remote_state.data_directory {
                Some(data_directory) => remote_state.session_folder_service.add_folder_follower(
                    data_directory,
                    &server_reference,
                    change_sender,
                    connection_closer,
                    Instant::now(),
                ),
                None => Err(NO_DATA_DIRECTORY_MESSAGE.to_string()),
            };
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let follow_result = {
                let _ = (server_reference, change_sender, connection_closer);
                Err(NO_SESSION_FOLDER_MESSAGE.to_string())
            };
            let _ = response_sender.send(follow_result.map_err(build_refused_result));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        RouterEvent::SessionFolderFollowEnded { follower_number } => remote_state
            .session_folder_service
            .remove_folder_follower(follower_number, Instant::now()),
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        RouterEvent::SessionFolderFollowEnded { follower_number } => {
            let _ = follower_number;
        }
    }
}

/// Register a mounted session folder and answer the requests that waited for
/// it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn finish_session_folder_open(
    remote_state: &mut RemoteState,
    mount_key: &str,
    outcome: Result<crate::session_folder_mount::MountedSessionFolder, String>,
) {
    let (open_waiters, close_waiters) = remote_state
        .session_folder_service
        .take_folder_waiters(mount_key);
    match outcome {
        Ok(mut mounted_folder) => {
            let mount_path = mounted_folder.mount_path.clone();
            if close_waiters.is_empty() {
                remote_state
                    .session_folder_service
                    .register_mounted_folder(mount_key.to_string(), mounted_folder);
                let waiting_edit_count = remote_state
                    .session_folder_service
                    .count_waiting_edits(mount_key);
                for response_sender in open_waiters {
                    let _ = response_sender.send(RouterResult::SessionFolderOpened {
                        mount_path: mount_path.clone(),
                        waiting_edit_count,
                    });
                }
                return;
            }
            match mounted_folder.unmount_with_system_command(false) {
                Ok(()) => {
                    let cleanup_result =
                        crate::session_folder_service::end_unmounted_folder(&mut mounted_folder);
                    for response_sender in open_waiters {
                        let _ = response_sender.send(build_refused_result(format!(
                            "the folder {mount_key} was closed while it opened"
                        )));
                    }
                    match cleanup_result {
                        Ok(()) => {
                            for response_sender in close_waiters {
                                let _ = response_sender.send(RouterResult::SessionFolderClosed);
                            }
                        }
                        Err(cleanup_error) => {
                            for response_sender in close_waiters {
                                let _ = response_sender
                                    .send(build_refused_result(cleanup_error.clone()));
                            }
                        }
                    }
                }
                Err(unmount_error) => {
                    mounted_folder
                        .session_folder
                        .note_idle_unmount_refused(Instant::now());
                    remote_state
                        .session_folder_service
                        .register_mounted_folder(mount_key.to_string(), mounted_folder);
                    let waiting_edit_count = remote_state
                        .session_folder_service
                        .count_waiting_edits(mount_key);
                    for response_sender in open_waiters {
                        let _ = response_sender.send(RouterResult::SessionFolderOpened {
                            mount_path: mount_path.clone(),
                            waiting_edit_count,
                        });
                    }
                    for response_sender in close_waiters {
                        let _ = response_sender.send(build_refused_result(format!(
                            "the system refused the unmount: {unmount_error}"
                        )));
                    }
                }
            }
        }
        Err(refusal_message) => {
            for response_sender in open_waiters {
                let _ = response_sender.send(build_refused_result(refusal_message.clone()));
            }
            for response_sender in close_waiters {
                let _ = response_sender.send(RouterResult::SessionFolderClosed);
            }
        }
    }
}

/// Answer one request against the session list, now or once what it waits
/// for arrives.
///
/// An attach lookup goes through [`start_attach_lookup`], and a session
/// creation joins [`RouterSessions::queued_session_creations`]. While
/// [`RouterSessions::is_restart_pending`] holds, both are refused with
/// [`ROUTER_RESTARTING_MESSAGE`] instead. An open session folder request
/// joins the folder open waiters, and a close request joins the close
/// waiters while an open runs. [`finish_session_folder_open`] answers those
/// waiters on [`RouterEvent::SessionFolderOpened`]. Every other request is
/// answered on `response_sender` before this returns. The dispatcher answers
/// one request at a time.
///
/// `config_directory` is the one [`run_router`] was given. A remote status
/// answer names its `koshi.kdl`, and the thread that opens a session folder
/// reads it. `shared_sessions_base_directory` is the one
/// [`RouterEvent::Request`] carries. An answer to a waiting edit runs on a
/// thread of its own ([`start_waiting_edit_answer`]).
#[allow(clippy::too_many_arguments)]
fn serve_router_request(
    runtime_directory: &Path,
    config_directory: Option<&Path>,
    executable_watch: &Arc<ExecutableWatch>,
    token_store_path: Option<&Path>,
    router_sessions: &mut RouterSessions,
    remote_state: &mut RemoteState,
    router_events_sender: &Sender<RouterEvent>,
    request_kind: RouterRequestKind,
    shared_sessions_base_directory: Option<&Path>,
    response_sender: Sender<RouterResult>,
) {
    let router_result = match request_kind {
        RouterRequestKind::Hello { .. } => {
            unreachable!("Hello is answered by the connection thread before dispatch")
        }
        RouterRequestKind::OpenConfiguredRemotePort { .. } => {
            unreachable!("an open is sent as RouterEvent::OpenRemotePort")
        }
        RouterRequestKind::FindTailscaleDevice { .. } => {
            unreachable!("the connection thread finds the device")
        }
        RouterRequestKind::FollowSessionFolder { .. } => {
            unreachable!("a follow is sent as RouterEvent::FollowSessionFolder")
        }
        RouterRequestKind::CreateSession { .. } | RouterRequestKind::AttachLookup { .. }
            if router_sessions.is_restart_pending =>
        {
            build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())
        }
        RouterRequestKind::ClaimSession { .. } => {
            unreachable!("the connection thread answers a claim")
        }
        RouterRequestKind::CreateSession {
            profile,
            working_directory,
            is_other_user_access_allowed,
            environment,
            is_claim_required: _,
        } => {
            router_sessions
                .queued_session_creations
                .push(QueuedSessionCreation {
                    profile,
                    working_directory,
                    is_other_user_access_allowed,
                    environment: environment.map_or(SessionEnvironment::Router, |variables| {
                        SessionEnvironment::Variables(variables.0)
                    }),
                    session_requester: SessionRequester::LocalProgram(response_sender),
                });
            return;
        }
        RouterRequestKind::AttachLookup { session_selector } => {
            #[cfg(unix)]
            let foreign_session_lookup = list_foreign_sessions_for_lookup(
                shared_sessions_base_directory,
                runtime_directory,
                &router_sessions.session_registry,
                &session_selector,
            );
            #[cfg(windows)]
            let foreign_session_lookup: Result<
                ForeignSessionListing,
                ipc_client::ForeignSessionLookupError,
            > = {
                let _ = shared_sessions_base_directory;
                Ok(ForeignSessionListing::default())
            };
            match foreign_session_lookup {
                Ok(foreign_session_listing) => start_attach_lookup(
                    runtime_directory,
                    router_sessions,
                    router_events_sender,
                    foreign_session_listing,
                    session_selector,
                    response_sender,
                ),
                Err(foreign_session_lookup_error) => {
                    let _ = response_sender.send(build_refused_result(
                        foreign_session_lookup_error.to_string(),
                    ));
                }
            }
            return;
        }
        RouterRequestKind::Restart => check_restart_binary(executable_watch.get_executable_path()),
        RouterRequestKind::RevokeToken { identity, scope } => revoke_token(
            runtime_directory,
            token_store_path,
            remote_state,
            &identity,
            scope.as_ref(),
        ),
        RouterRequestKind::ListTokens { scope } => {
            list_token_entries(token_store_path, scope.as_ref())
        }
        RouterRequestKind::CreateInvite {
            invited_identity,
            scope,
            expires_in,
            tailscale_node_id,
        } => invites::create_invite(
            token_store_path,
            &mut remote_state.invite_run_clock,
            InviteRequest {
                invited_identity,
                scope,
                grant_lifetime_duration: expires_in,
                tailscale_node_id,
            },
            SystemTime::now,
            Instant::now(),
        ),
        RouterRequestKind::CancelInvites => invites::cancel_invites(token_store_path),
        RouterRequestKind::RemoteStatus => {
            update_remote_port(
                remote_state,
                config_directory,
                executable_watch,
                router_events_sender,
            );
            build_remote_status_result(remote_state, config_directory)
        }
        RouterRequestKind::ListForwards => RouterResult::ForwardsListed {
            forward_rows: remote_state
                .forward_records
                .list_forward_rows(&ForwardRecordVisibility::All, None),
        },
        RouterRequestKind::CloseForward { forward_id } => {
            let closed_forward_ids = remote_state
                .forward_records
                .close_forwards(&ForwardRecordVisibility::All, forward_id);
            match forward_id {
                Some(forward_id) if closed_forward_ids.is_empty() => {
                    build_refused_result(format!("no forward with id {forward_id}"))
                }
                _ => RouterResult::ForwardsClosed { closed_forward_ids },
            }
        }
        RouterRequestKind::OpenSessionFolder { server_reference } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let Some(data_directory) = remote_state.data_directory.clone() else {
                    let _ = response_sender
                        .send(build_refused_result(NO_DATA_DIRECTORY_MESSAGE.to_string()));
                    return;
                };
                match remote_state
                    .session_folder_service
                    .plan_open_folder(&data_directory, &server_reference)
                {
                    Ok(crate::session_folder_service::FolderOpenPlan::AlreadyMounted {
                        mount_path,
                        waiting_edit_count,
                    }) => {
                        let _ = response_sender.send(RouterResult::SessionFolderOpened {
                            mount_path,
                            waiting_edit_count,
                        });
                    }
                    Ok(crate::session_folder_service::FolderOpenPlan::Start(
                        prepared_folder_mount,
                    )) => remote_state.session_folder_service.start_folder_open(
                        &data_directory,
                        config_directory,
                        prepared_folder_mount,
                        router_events_sender,
                        response_sender,
                    ),
                    Err(refusal_message) => {
                        let _ = response_sender.send(build_refused_result(refusal_message));
                    }
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = server_reference;
                let _ = response_sender
                    .send(build_refused_result(NO_SESSION_FOLDER_MESSAGE.to_string()));
            }
            return;
        }
        RouterRequestKind::CloseSessionFolder { server_reference } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let close_folder_result = match remote_state.data_directory.clone() {
                    Some(data_directory) => {
                        let mount_key_result = remote_state
                            .session_folder_service
                            .resolve_mount_key(&data_directory, &server_reference);
                        match mount_key_result {
                            Ok(mount_key) => {
                                if remote_state
                                    .session_folder_service
                                    .has_open_in_progress(&mount_key)
                                {
                                    remote_state
                                        .session_folder_service
                                        .add_close_waiter(&mount_key, response_sender);
                                    return;
                                }
                                remote_state
                                    .session_folder_service
                                    .unmount_folder(&mount_key, false)
                            }
                            Err(refusal_message) => Err(refusal_message),
                        }
                    }
                    None => Err(NO_DATA_DIRECTORY_MESSAGE.to_string()),
                };
                let _ = response_sender.send(match close_folder_result {
                    Ok(()) => RouterResult::SessionFolderClosed,
                    Err(refusal_message) => build_refused_result(refusal_message),
                });
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = server_reference;
                let _ = response_sender
                    .send(build_refused_result(NO_SESSION_FOLDER_MESSAGE.to_string()));
            }
            return;
        }
        RouterRequestKind::AnswerWaitingEdit {
            server_reference,
            entry_number,
            edit_revision,
            path_names,
            waiting_edit_answer,
        } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let answered_server_reference = server_reference.clone();
                start_waiting_edit_answer(
                    remote_state,
                    server_reference,
                    move |session_folder| {
                        crate::session_folder_service::apply_waiting_edit_answer(
                            session_folder,
                            &answered_server_reference,
                            entry_number,
                            &path_names,
                            edit_revision,
                            &waiting_edit_answer,
                        )
                    },
                    response_sender,
                );
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = (
                    server_reference,
                    entry_number,
                    edit_revision,
                    path_names,
                    waiting_edit_answer,
                );
                let _ = response_sender
                    .send(build_refused_result(NO_SESSION_FOLDER_MESSAGE.to_string()));
            }
            return;
        }
        RouterRequestKind::SendWaitingEdits {
            server_reference,
            sent_edits,
        } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            start_waiting_edit_answer(
                remote_state,
                server_reference,
                move |session_folder| {
                    crate::session_folder_service::send_waiting_edits(session_folder, &sent_edits)
                },
                response_sender,
            );
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = (server_reference, sent_edits);
                let _ = response_sender
                    .send(build_refused_result(NO_SESSION_FOLDER_MESSAGE.to_string()));
            }
            return;
        }
    };
    let _ = response_sender.send(router_result);
}

/// Apply `apply_answer`, a person's answer to the waiting edits of the session
/// folder of `server_reference`, on a thread of its own, and send the outcome
/// to `response_sender`. A folder that is not mounted is refused with no
/// thread.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn start_waiting_edit_answer(
    remote_state: &RemoteState,
    server_reference: String,
    apply_answer: impl FnOnce(
            &crate::session_folder::SessionFolder,
        ) -> Result<koshi_ipc::session_folder::WaitingEditOutcome, String>
        + Send
        + 'static,
    response_sender: Sender<RouterResult>,
) {
    let folder_result = match &remote_state.data_directory {
        Some(data_directory) => remote_state
            .session_folder_service
            .find_answered_folder(data_directory, &server_reference),
        None => Err(NO_DATA_DIRECTORY_MESSAGE.to_string()),
    };
    let session_folder = match folder_result {
        Ok(session_folder) => session_folder,
        Err(refusal_message) => {
            let _ = response_sender.send(build_refused_result(refusal_message));
            return;
        }
    };
    let failed_response_sender = response_sender.clone();
    let spawn_result = std::thread::Builder::new()
        .name("koshi-waiting-edit-answer".to_string())
        .spawn(move || {
            let _ = response_sender.send(match apply_answer(&session_folder) {
                Ok(waiting_edit_outcome) => RouterResult::WaitingEditAnswered(waiting_edit_outcome),
                Err(refusal_message) => build_refused_result(refusal_message),
            });
        });
    if let Err(spawn_error) = spawn_result {
        let _ = failed_response_sender.send(build_refused_result(format!(
            "the answer could not start: {spawn_error}"
        )));
    }
}

/// Answer one question from a remote connection the listener is holding.
///
/// A question for the session rows or for one session's address first asks
/// every session of this user's the list does not hold to describe itself,
/// through [`start_unlisted_session_descriptions`]. Sessions other local users
/// started are not asked. The rows are answered at once, from the list as it
/// stands. A question for one session's address
/// joins [`RouterSessions::waiting_remote_locates`] and is answered once the
/// descriptions it started have answered, or
/// [`SESSION_DISCOVERY_TIMEOUT_DURATION`] after it arrived.
///
/// The dispatcher answers one at a time: the list of admitted connections has
/// one owner.
fn serve_remote_admission(
    runtime_directory: &Path,
    token_store_path: Option<&Path>,
    router_sessions: &mut RouterSessions,
    remote_state: &mut RemoteState,
    router_events_sender: &Sender<RouterEvent>,
    admission_question: AdmissionAsk,
) {
    match admission_question {
        AdmissionAsk::Admit {
            connection_token,
            remote_connection_stream,
            response_sender,
        } => {
            let _ = response_sender.send(admit_remote_token(
                token_store_path,
                remote_state,
                &connection_token,
                remote_connection_stream,
            ));
        }
        AdmissionAsk::CheckSecret {
            connection_token,
            response_sender,
        } => {
            let is_granted_secret =
                find_secret_grant(token_store_path, &connection_token, SystemTime::now()).is_ok();
            let _ = response_sender.send(is_granted_secret);
        }
        AdmissionAsk::ListRows {
            scope,
            response_sender,
        } => {
            let asked_session_ids = start_unlisted_session_descriptions(
                runtime_directory,
                router_sessions,
                router_events_sender,
                list_own_sessions_or_none(runtime_directory),
                ForeignSessionListing::default(),
            );
            let _ = response_sender.send(build_remote_session_listing(
                router_sessions,
                &scope,
                &asked_session_ids,
            ));
        }
        AdmissionAsk::Locate {
            scope,
            remote_connection_id,
            session_selector,
            locate_purpose,
            link_timeout_ms,
            response_sender,
        } => {
            if router_sessions.is_restart_pending {
                let _ = response_sender.send(Err(LocateRefusal::RouterRestarting));
                return;
            }
            let awaited_session_ids = start_unlisted_session_descriptions(
                runtime_directory,
                router_sessions,
                router_events_sender,
                list_own_sessions_or_none(runtime_directory),
                ForeignSessionListing::default(),
            );
            router_sessions
                .waiting_remote_locates
                .push(WaitingRemoteLocate {
                    scope,
                    remote_connection_id,
                    session_selector,
                    locate_purpose,
                    link_timeout_ms,
                    awaited_session_ids,
                    answer_deadline: Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
                    response_sender,
                });
        }
        AdmissionAsk::StartSession {
            remote_connection_id,
            session_start_id,
            profile,
            is_sent_again,
            start_waiter,
        } => take_remote_start(
            runtime_directory,
            token_store_path,
            router_sessions,
            remote_state,
            router_events_sender,
            remote_connection_id,
            session_start_id,
            profile,
            is_sent_again,
            start_waiter,
        ),
        AdmissionAsk::StartRequest {
            remote_connection_id,
            response_sender,
        } => {
            let _ = response_sender.send(start_remote_request(
                runtime_directory,
                router_sessions.is_restart_pending,
                remote_state,
                remote_connection_id,
            ));
        }
        AdmissionAsk::AdmitTransfer {
            transfer_ticket,
            remote_connection_stream,
            response_sender,
        } => {
            let _ = response_sender.send(remote_state.admit_transfer_ticket(
                router_sessions.is_restart_pending,
                &transfer_ticket,
                remote_connection_stream,
            ));
        }
        AdmissionAsk::AdmitForward {
            forward_credential,
            forward_return,
            remote_connection_stream,
            response_sender,
        } => {
            let _ = response_sender.send(remote_state.admit_forward_connection(
                router_sessions.is_restart_pending,
                token_store_path,
                forward_credential,
                forward_return,
                remote_connection_stream,
            ));
        }
        AdmissionAsk::AdmitFileService {
            connection_token,
            remote_connection_stream,
            response_sender,
        } => {
            let _ = response_sender.send(remote_state.admit_file_service_connection(
                router_sessions.is_restart_pending,
                token_store_path,
                connection_token,
                remote_connection_stream,
            ));
        }
        AdmissionAsk::RedeemInvite {
            redeem_request,
            response_sender,
        } => {
            let _ = response_sender.send(invites::redeem_invite(
                runtime_directory,
                token_store_path,
                remote_state,
                &redeem_request,
                SystemTime::now,
                Instant::now(),
            ));
        }
        AdmissionAsk::StartInviteCollect { response_sender } => {
            let _ = response_sender.send(invites::start_invite_collect(
                token_store_path,
                remote_state,
                SystemTime::now,
                Instant::now(),
            ));
        }
        AdmissionAsk::CollectInvite {
            tailscale_node_id,
            previous_token_hash,
            response_sender,
        } => {
            let _ = response_sender.send(invites::collect_invite(
                token_store_path,
                remote_state,
                &tailscale_node_id,
                previous_token_hash.as_deref(),
                SystemTime::now,
                Instant::now(),
            ));
        }
        AdmissionAsk::RegisterForward {
            grant_token_hash,
            carrier_engine,
            has_whole_machine_grant,
            ask,
            response_sender,
        } => {
            let _ = response_sender.send(remote_state.register_forward(
                &grant_token_hash,
                &carrier_engine,
                has_whole_machine_grant,
                ask,
            ));
        }
        AdmissionAsk::ListForwards {
            grant_token_hash,
            asking_engine,
            response_sender,
        } => {
            let _ = response_sender.send(koshi_ipc::forward_stream::ForwardControlAnswer::Listed(
                remote_state.forward_records.list_forward_rows(
                    &ForwardRecordVisibility::Grant(grant_token_hash),
                    Some(&asking_engine),
                ),
            ));
        }
        AdmissionAsk::CloseForward {
            grant_token_hash,
            forward_id,
            response_sender,
        } => {
            let closed_forward_ids = remote_state.forward_records.close_forwards(
                &ForwardRecordVisibility::Grant(grant_token_hash),
                forward_id,
            );
            let _ = response_sender.send(koshi_ipc::forward_stream::ForwardControlAnswer::Closed(
                closed_forward_ids,
            ));
        }
        AdmissionAsk::ForwardConnectionEnded {
            remote_connection_id,
            forward_engine,
            current_resume_token_hash,
            should_keep_away,
        } => {
            remote_state.handle_forward_connection_ended(
                remote_connection_id,
                forward_engine,
                current_resume_token_hash,
                should_keep_away,
            );
        }
        AdmissionAsk::RemoveConnection {
            remote_connection_id,
        } => remote_state.remove_remote_connection(remote_connection_id),
    }
}

/// What a presented secret reaches, the label text of the identity its grant
/// was handed to ([`sanitize_client_label`]), and the number the connection
/// presenting it is registered under.
///
/// A secret that reaches something registers the connection against that
/// secret's hash, whether or not it goes on to attach. The registration is
/// dropped when the listener reports the connection ended.
///
/// # Errors
/// What [`RemoteState::admit_grant_secret`] gives with no restart pending: a
/// secret is admitted while a restart waits.
/// The grant that `connection_token` reaches at `used_at` in the token store at
/// `token_store_path`. The store is read and not written, and no use is
/// recorded.
///
/// # Errors
/// [`AdmissionRefusal::NotChecked`] for a store that cannot be read, with the
/// reason in the log, and [`AdmissionRefusal::NotAdmitted`] for a secret that
/// reaches no grant.
fn find_secret_grant(
    token_store_path: Option<&Path>,
    connection_token: &ConnectionToken,
    used_at: SystemTime,
) -> Result<AdmittedGrant, AdmissionRefusal> {
    let token_store = require_token_store_path(token_store_path)
        .and_then(load_token_store)
        .map_err(|refusal_result| {
            tracing::warn!(?refusal_result, "a remote secret could not be checked");
            AdmissionRefusal::NotChecked
        })?;
    token_store
        .find_token_grant(connection_token, used_at)
        .ok_or(AdmissionRefusal::NotAdmitted)
}

fn admit_remote_token(
    token_store_path: Option<&Path>,
    remote_state: &mut RemoteState,
    connection_token: &ConnectionToken,
    remote_connection_stream: TcpStream,
) -> Result<RemoteConnectionAdmission, AdmissionRefusal> {
    let (token_hash, admitted_grant) =
        remote_state.admit_grant_secret(token_store_path, connection_token, false, false)?;
    let remote_connection_id = remote_state.next_remote_connection_id;
    remote_state.next_remote_connection_id += 1;
    let granted_identity = sanitize_client_label(&admitted_grant.granted_identity);
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash,
            tcp_stream: remote_connection_stream,
            remote_connection_id,
            granted_identity: granted_identity.clone(),
            has_whole_machine_grant: admitted_grant.token_scope == TokenScope::HostWide,
            grant_period: admitted_grant.grant_period,
            connection_role: RemoteConnectionRole::Admitted,
        });
    Ok(RemoteConnectionAdmission {
        scope: admitted_grant.token_scope,
        granted_identity,
        remote_connection_id,
        access_term: admitted_grant
            .grant_period
            .compute_access_term(SystemTime::now()),
    })
}

/// Whether the session `session_record` describes is one this user started.
///
/// A session of this user's carries the process id of its session server,
/// which is never `0`. A session another local user started carries
/// `process_id` `0`.
///
/// [`list_remote_session_rows`] and [`resolve_session_selector`] both read
/// this: a remote caller is shown and carried to this user's sessions only.
fn is_session_of_this_user(session_record: &SessionRecord) -> bool {
    session_record.process_id != 0
}

/// The sessions an admitted scope reaches, in name then id order.
///
/// A host-wide scope reaches every session of this user's; a session scope
/// reaches that one session. A session another local user started is left out,
/// on the rule [`is_session_of_this_user`] states. Nothing outside the
/// router's own list is read.
fn list_remote_session_rows(
    session_registry: &SessionRegistry,
    scope: &TokenScope,
) -> Vec<RemoteSessionRow> {
    let mut remote_session_rows: Vec<RemoteSessionRow> = session_registry
        .iter()
        .filter(|(session_id, session_record)| {
            scope.is_allowed_for_session(**session_id) && is_session_of_this_user(session_record)
        })
        .map(|(session_id, session_record)| RemoteSessionRow {
            session_id: *session_id,
            session_name: session_record.session_name.clone(),
            started_by: session_record
                .session_start
                .as_ref()
                .filter(|_| *scope == TokenScope::HostWide)
                .map(|session_start| session_start.granted_identity.clone()),
        })
        .collect();
    remote_session_rows.sort_by(|left_row, right_row| {
        left_row
            .session_name
            .cmp(&right_row.session_name)
            .then(left_row.session_id.cmp(&right_row.session_id))
    });
    remote_session_rows
}

/// The sessions an admitted scope reaches, as [`list_remote_session_rows`]
/// gives them, and how many of `asked_session_ids` the scope reaches and the
/// router's list leaves out for a reason that
/// [`find_unanswered_session_reason`] gives.
fn build_remote_session_listing(
    router_sessions: &RouterSessions,
    scope: &TokenScope,
    asked_session_ids: &BTreeSet<SessionId>,
) -> RemoteSessionListing {
    let unanswered_session_count = asked_session_ids
        .iter()
        .filter(|session_id| {
            scope.is_allowed_for_session(**session_id)
                && find_unanswered_session_reason(router_sessions, **session_id).is_some()
        })
        .count();
    RemoteSessionListing {
        session_rows: list_remote_session_rows(&router_sessions.session_registry, scope),
        has_whole_machine_grant: matches!(scope, TokenScope::HostWide),
        unanswered_session_count,
    }
}

/// The session an admitted client asked for, in `runtime_directory`, when the
/// session is one of this user's and `scope` covers it.
///
/// Checks in this order: [`resolve_session_selector`] names a session of this
/// user's in the router's own in-memory list, and `scope` covers that session.
/// No socket is opened, nothing is waited for, and no file is touched.
///
/// `None` for a session selector naming no session of this user's, and for a
/// session the scope does not cover.
fn locate_remote_session(
    runtime_directory: &Path,
    session_registry: &SessionRegistry,
    scope: &TokenScope,
    session_selector: &SessionSelector,
) -> Option<LocatedSession> {
    let SessionSelection::ThisUser(session_id) =
        resolve_session_selector(session_registry, session_selector)
    else {
        return None;
    };
    if !scope.is_allowed_for_session(session_id) {
        return None;
    }
    Some(LocatedSession {
        runtime_directory: runtime_directory.to_path_buf(),
        session_id,
    })
}

/// What this machine's remote access is set to: the address the remote
/// listener is open on, the path of the `koshi.kdl` in `config_directory`,
/// whether the operator has switched remote access on, whether this router is
/// holding the port right now, the fingerprint of the certificate the open
/// listener presents, and how many connections from another machine this
/// router holds admitted.
///
/// With no listener open, the address is the one of
/// [`RemotePortState::get_listen_address`]. `is_remote_access_enabled` and
/// `is_listening` are separate answers: an operator who said yes on a machine
/// whose address something else holds reads `is_remote_access_enabled: true`
/// and `is_listening: false`, with the reason in `closed_reason`.
/// `address_watch_error` is the error of an address watch that failed.
/// `certificate_fingerprint` is `Some` exactly when `is_listening` is `true`.
/// `config_file_path` is `None` when `config_directory` is `None`.
fn build_remote_status_result(
    remote_state: &RemoteState,
    config_directory: Option<&Path>,
) -> RouterResult {
    let serving_remote_listener = remote_state.remote_port_state.get_open_listener();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let waiting_edit_counts = remote_state
        .session_folder_service
        .list_waiting_edit_counts();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let waiting_edit_counts = Vec::new();
    RouterResult::RemoteStatus {
        remote_listen_address: remote_state.remote_port_state.get_listen_address(),
        config_file_path: config_directory
            .map(|config_directory| config_directory.join(APP_CONFIG_FILE_NAME)),
        is_remote_access_enabled: remote_state
            .data_directory
            .as_deref()
            .is_some_and(is_remote_access_enabled),
        is_listening: serving_remote_listener.is_some(),
        closed_reason: match &remote_state.remote_port_state {
            RemotePortState::Closed { closed_reason, .. } => Some(Box::new(closed_reason.clone())),
            RemotePortState::Off { .. } | RemotePortState::Open(_) => None,
        },
        address_watch_error: match &remote_state.address_watch_state {
            AddressWatchState::Failed { watch_error } => Some(watch_error.as_str().into()),
            AddressWatchState::Unneeded | AddressWatchState::Running { .. } => None,
        },
        certificate_fingerprint: serving_remote_listener.map(|serving_listener| {
            serving_listener
                .identity
                .certificate_fingerprint
                .as_str()
                .into()
        }),
        remote_connection_count: u32::try_from(remote_state.admitted_remote_connections.len())
            .unwrap_or(u32::MAX),
        waiting_edit_counts: Some(waiting_edit_counts.into_boxed_slice()),
    }
}

/// The `koshi.kdl` of this router, as the threads that serve its connections
/// read it and write it. Shared by those threads.
struct RouterConfigAccess {
    /// The directory that holds the file, or `None` when this router has no
    /// config directory.
    config_directory: Option<PathBuf>,
    /// Held by the one thread that serves an `OpenConfiguredRemotePort`, from
    /// its read of the file to its save of the address.
    remote_port_open_turn: Mutex<()>,
}

impl RouterConfigAccess {
    /// The access to the `koshi.kdl` in `config_directory`.
    fn from_config_directory(config_directory: Option<&Path>) -> RouterConfigAccess {
        RouterConfigAccess {
            config_directory: config_directory.map(Path::to_path_buf),
            remote_port_open_turn: Mutex::new(()),
        }
    }

    /// Answer one [`RouterRequestKind::OpenConfiguredRemotePort`]: read the
    /// address from this router's `koshi.kdl`, open the port on it, and save the
    /// address of a port opened with no `remote-listen` line. One request is
    /// served at a time, and the next one reads the line this one saved.
    ///
    /// 1. The `koshi.kdl` is read here, once the request is the one served.
    /// 2. `ask_dispatcher_to_open` carries the address the file names to the
    ///    dispatcher, which opens the port as [`open_remote_port_from_config`]
    ///    states. A file that names no address that can be used goes as the
    ///    refusal `<path> gives no remote listen address that can be used: <config
    ///    error>`. An answer other than an open port is the answer of this call,
    ///    and `None` is no answer.
    /// 3. When the dispatcher opened or moved the port and the file has no
    ///    `remote-listen` line, the file gains one
    ///    ([`add_remote_listen_to_config`]). A line that is already there is
    ///    never changed.
    fn serve_open_remote_port(
        &self,
        ask_dispatcher_to_open: impl FnOnce(
            Result<Option<SocketAddr>, String>,
        ) -> Option<Result<OpenedRemotePort, RouterResult>>,
    ) -> Option<RouterResult> {
        let _remote_port_open_turn = self
            .remote_port_open_turn
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let config_file_path = self
            .config_directory
            .as_deref()
            .map(|config_directory| config_directory.join(APP_CONFIG_FILE_NAME));
        let (router_setting, named_address) = match &config_file_path {
            Some(config_file_path) => {
                let router_setting = load_remote_listen_setting(config_file_path);
                let named_address = resolve_named_address(&router_setting, config_file_path);
                (router_setting, named_address)
            }
            None => (RemoteListenSetting::Unset, Ok(None)),
        };
        let OpenedRemotePort {
            remote_port,
            port_change,
            // Dropped once the address is saved.
            _restart_hold,
        } = match ask_dispatcher_to_open(named_address)? {
            Ok(opened_port) => opened_port,
            Err(router_result) => return Some(router_result),
        };

        let config_file = self.config_directory.as_deref().map(|config_directory| {
            let config_file_path = config_directory.join(APP_CONFIG_FILE_NAME);
            let has_opened_port = port_change != RemotePortChange::Kept;
            let address_save = if has_opened_port && router_setting == RemoteListenSetting::Unset {
                match add_remote_listen_to_config(
                    config_directory,
                    remote_port.remote_listen_address,
                ) {
                    Ok(true) => RemoteAddressSave::Saved,
                    // The line was added after the read above.
                    Ok(false) => {
                        RemoteAddressSave::Unneeded(load_remote_listen_setting(&config_file_path))
                    }
                    Err(config_error) => RemoteAddressSave::Failed {
                        save_error: sanitize_reported_text(&config_error.to_string()),
                    },
                }
            } else {
                RemoteAddressSave::Unneeded(router_setting)
            };
            Box::new(RouterConfigFile {
                config_file_path,
                address_save,
            })
        });
        Some(RouterResult::RemotePortOpen {
            remote_port,
            has_default_port_failed: port_change == RemotePortChange::OpenedOnFreePort,
            config_file,
        })
    }
}

/// The address `remote_listen_setting` names, or `None` for a file with no
/// `remote-listen` line. `config_file_path` is the path of that file.
///
/// # Errors
/// `<config_file_path> gives no remote listen address that can be used: <config
/// error>` for a setting that is not valid.
fn resolve_named_address(
    remote_listen_setting: &RemoteListenSetting,
    config_file_path: &Path,
) -> Result<Option<SocketAddr>, String> {
    match remote_listen_setting {
        RemoteListenSetting::Unset => Ok(None),
        RemoteListenSetting::Address(named_address) => Ok(Some(*named_address)),
        RemoteListenSetting::Invalid { config_error } => Err(format!(
            "{} gives no remote listen address that can be used: {config_error}",
            config_file_path.display()
        )),
    }
}

/// The remote port one [`RouterEvent::OpenRemotePort`] left open.
pub(crate) struct OpenedRemotePort {
    /// Where the port is open.
    remote_port: RemotePort,
    /// What the event did to the port.
    port_change: RemotePortChange,
    /// Keeps a due restart waiting until it drops.
    _restart_hold: CommitPermit,
}

/// What the request of the connection `remote_connection_id` needs to run: the
/// caller, and a permit that keeps a due restart waiting while the request runs.
///
/// # Errors
/// [`LocateRefusal::RouterRestarting`] when a restart is due, and
/// [`LocateRefusal::ConnectionDropped`] when no admitted connection has that
/// number.
fn start_remote_request(
    runtime_directory: &Path,
    is_restart_pending: bool,
    remote_state: &RemoteState,
    remote_connection_id: u64,
) -> Result<RemoteRequestAdmission, LocateRefusal> {
    if is_restart_pending {
        return Err(LocateRefusal::RouterRestarting);
    }
    let restart_hold = hold_restart(remote_state).ok_or(LocateRefusal::RouterRestarting)?;
    let remote_connection = remote_state
        .admitted_remote_connections
        .iter()
        .find(|remote_connection| remote_connection.remote_connection_id == remote_connection_id)
        .ok_or(LocateRefusal::ConnectionDropped)?;
    Ok(RemoteRequestAdmission {
        runtime_directory: runtime_directory.to_path_buf(),
        remote_caller: remote_connection.build_remote_caller(None),
        _restart_hold: restart_hold,
    })
}

/// Take one request to start a session for the connection
/// `remote_connection_id`.
///
/// The grant of the connection is read from the token store now: the request is
/// refused while a restart is due, for a connection the router no longer
/// holds, a store that cannot be read, a grant that no longer stands, and a
/// grant of one session. A start that the same grant already asked for with
/// `session_start_id` answers with that session, or adds `start_waiter` to it.
/// Any other start asks for the home folder and the environment of the
/// account. A request that `is_sent_again` first asks every session this
/// router does not list to describe itself.
#[allow(clippy::too_many_arguments)]
fn take_remote_start(
    runtime_directory: &Path,
    token_store_path: Option<&Path>,
    router_sessions: &mut RouterSessions,
    remote_state: &RemoteState,
    router_events_sender: &Sender<RouterEvent>,
    remote_connection_id: u64,
    session_start_id: SessionStartId,
    profile: Option<String>,
    is_sent_again: bool,
    start_waiter: StartWaiter,
) {
    let session_start = match check_remote_start_grant(
        token_store_path,
        router_sessions.is_restart_pending,
        remote_state,
        remote_connection_id,
        session_start_id,
    ) {
        Ok(Ok(session_start)) => session_start,
        Ok(Err(start_refusal)) => {
            let _ = start_waiter.send(Ok(Err(start_refusal)));
            return;
        }
        Err(locate_refusal) => {
            let _ = start_waiter.send(Err(locate_refusal));
            return;
        }
    };
    if let Some(started_session) =
        find_started_session(&router_sessions.session_registry, &session_start)
    {
        let _ = start_waiter.send(Ok(Ok(started_session)));
        return;
    }
    if let Some(start_waiters) = find_pending_start_waiters(router_sessions, &session_start) {
        start_waiters.push(start_waiter);
        return;
    }
    let awaited_session_ids = if is_sent_again {
        start_unlisted_session_descriptions(
            runtime_directory,
            router_sessions,
            router_events_sender,
            list_own_sessions_or_none(runtime_directory),
            ForeignSessionListing::default(),
        )
    } else {
        BTreeSet::new()
    };
    router_sessions
        .preparing_remote_starts
        .push(PreparingRemoteStart {
            session_start,
            profile,
            start_waiters: vec![start_waiter],
            awaited_descriptions: Some((
                awaited_session_ids,
                Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
            )),
        });
}

/// The start record for the connection `remote_connection_id`, when its grant
/// stands, has not ended, and reaches the whole machine now.
fn check_remote_start_grant(
    token_store_path: Option<&Path>,
    is_restart_pending: bool,
    remote_state: &RemoteState,
    remote_connection_id: u64,
    session_start_id: SessionStartId,
) -> Result<Result<SessionStartRecord, SessionStartRefusal>, LocateRefusal> {
    if is_restart_pending {
        return Err(LocateRefusal::RouterRestarting);
    }
    let remote_connection = remote_state
        .admitted_remote_connections
        .iter()
        .find(|remote_connection| remote_connection.remote_connection_id == remote_connection_id)
        .ok_or(LocateRefusal::ConnectionDropped)?;
    let token_store = require_token_store_path(token_store_path)
        .and_then(load_token_store)
        .map_err(|refusal_result| {
            tracing::warn!(
                ?refusal_result,
                "a grant could not be checked for a session start"
            );
            LocateRefusal::GrantNotChecked
        })?;
    let admitted_grant = token_store
        .find_token_grant_by_hash(&remote_connection.token_hash, SystemTime::now())
        .ok_or(LocateRefusal::ConnectionDropped)?;
    if admitted_grant.token_scope != TokenScope::HostWide {
        return Ok(Err(SessionStartRefusal::OneSessionGrant));
    }
    Ok(Ok(SessionStartRecord {
        session_start_id,
        granted_identity: remote_connection.granted_identity.clone(),
        grant_token_hash: remote_connection.token_hash.clone(),
    }))
}

/// Whether `known_start` is the start `session_start` asks for: the same id,
/// asked for by the same grant.
fn is_same_start(known_start: &SessionStartRecord, session_start: &SessionStartRecord) -> bool {
    known_start.session_start_id == session_start.session_start_id
        && known_start.grant_token_hash == session_start.grant_token_hash
}

/// The listed session that `session_start` already started.
fn find_started_session(
    session_registry: &SessionRegistry,
    session_start: &SessionStartRecord,
) -> Option<StartedSession> {
    session_registry
        .iter()
        .find(|(_, session_record)| {
            session_record
                .session_start
                .as_ref()
                .is_some_and(|known_start| is_same_start(known_start, session_start))
        })
        .map(|(session_id, session_record)| StartedSession {
            session_id: *session_id,
            session_name: session_record.session_name.clone(),
        })
}

/// The waiters of the start that `session_start` asks for while it is not yet
/// a session: preparing, queued, or starting.
fn find_pending_start_waiters<'sessions>(
    router_sessions: &'sessions mut RouterSessions,
    session_start: &SessionStartRecord,
) -> Option<&'sessions mut Vec<StartWaiter>> {
    let preparing_waiters = router_sessions
        .preparing_remote_starts
        .iter_mut()
        .filter(|preparing_start| is_same_start(&preparing_start.session_start, session_start))
        .map(|preparing_start| &mut preparing_start.start_waiters);
    let creation_waiters = router_sessions
        .queued_session_creations
        .iter_mut()
        .map(|queued_creation| &mut queued_creation.session_requester)
        .chain(
            router_sessions
                .starting_session_servers
                .iter_mut()
                .map(|starting_server| &mut starting_server.session_requester),
        )
        .filter_map(|session_requester| match session_requester {
            SessionRequester::RemoteDevice {
                session_start: known_start,
                start_waiters,
            } if is_same_start(known_start, session_start) => Some(start_waiters),
            _ => None,
        });
    preparing_waiters.chain(creation_waiters).next()
}

/// Move every remote start on at `now`. A start whose descriptions are all
/// answered or past their deadline answers with the session it already
/// started, refuses when a session of this machine did not answer, and
/// otherwise starts the thread that reads its home folder and environment.
fn advance_remote_starts(
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    now: Instant,
) {
    for mut preparing_start in std::mem::take(&mut router_sessions.preparing_remote_starts) {
        let Some((awaited_session_ids, answer_deadline)) = &preparing_start.awaited_descriptions
        else {
            router_sessions
                .preparing_remote_starts
                .push(preparing_start);
            continue;
        };
        if find_description_wait_end(router_sessions, awaited_session_ids, *answer_deadline, now)
            .is_some()
        {
            router_sessions
                .preparing_remote_starts
                .push(preparing_start);
            continue;
        }
        if let Some(started_session) = find_started_session(
            &router_sessions.session_registry,
            &preparing_start.session_start,
        ) {
            answer_start_waiters(preparing_start.start_waiters, Ok(Ok(started_session)));
            continue;
        }
        if awaited_session_ids.iter().any(|session_id| {
            find_unanswered_session_reason(router_sessions, *session_id).is_some()
        }) {
            answer_start_waiters(
                preparing_start.start_waiters,
                Ok(Err(SessionStartRefusal::NotStarted {
                    reason: "A session on this machine does not answer, so koshi cannot tell whether it is the one this request started. Try again in a moment."
                        .to_string(),
                })),
            );
            continue;
        }
        preparing_start.awaited_descriptions = None;
        let prepared_events_sender = router_events_sender.clone();
        let session_start_id = preparing_start.session_start.session_start_id;
        let grant_token_hash = preparing_start.session_start.grant_token_hash.clone();
        let preparation_thread = std::thread::Builder::new()
            .name("koshi-router-session-start".to_string())
            .spawn(move || {
                let preparation = prepare_session_start(std::env::home_dir());
                let _ = prepared_events_sender.send(RouterEvent::RemoteStartPrepared {
                    session_start_id,
                    grant_token_hash,
                    preparation,
                });
            });
        match preparation_thread {
            Ok(_) => router_sessions
                .preparing_remote_starts
                .push(preparing_start),
            Err(thread_error) => answer_start_waiters(
                preparing_start.start_waiters,
                Ok(Err(SessionStartRefusal::NotStarted {
                    reason: format!("the session could not be prepared: {thread_error}"),
                })),
            ),
        }
    }
}

/// Read what a session started for another machine begins with: the home folder
/// of the account and, on macOS and Linux, the environment of a login.
///
/// Blocks for up to [`LOGIN_ENVIRONMENT_TIME_LIMIT_DURATION`].
///
/// # Errors
/// A sentence naming the home folder that cannot be opened, or the account that
/// has none.
fn prepare_session_start(
    home_directory: Option<PathBuf>,
) -> Result<SessionStartPreparation, String> {
    let home_directory =
        home_directory.ok_or_else(|| "this account has no home folder".to_string())?;
    std::fs::read_dir(&home_directory).map_err(|open_error| {
        format!(
            "the home folder {} cannot be opened: {open_error}",
            home_directory.display()
        )
    })?;
    #[cfg(unix)]
    let environment = read_session_environment(&home_directory);
    #[cfg(not(unix))]
    let environment = SessionEnvironment::Router;
    Ok(SessionStartPreparation {
        home_directory,
        environment,
    })
}

/// The environment of a login in `home_directory`, or the router's own when
/// the login shell gives none.
#[cfg(unix)]
fn read_session_environment(home_directory: &Path) -> SessionEnvironment {
    let Some(login_account) = find_login_account() else {
        return SessionEnvironment::LoginShellUnread {
            login_shell: PathBuf::from("/bin/sh"),
        };
    };
    let login_environment = koshi_host::program_path::resolve_program_path()
        .ok()
        .and_then(|program_path| {
            read_login_environment(
                &login_account,
                home_directory,
                &program_path,
                std::env::vars_os(),
                LOGIN_ENVIRONMENT_TIME_LIMIT_DURATION,
            )
        });
    match login_environment {
        Some(variables) => SessionEnvironment::Variables(variables),
        None => {
            tracing::warn!(
                login_shell = %login_account.login_shell.display(),
                "the login shell gave no environment"
            );
            SessionEnvironment::LoginShellUnread {
                login_shell: login_account.login_shell,
            }
        }
    }
}

/// Queue the session creation of the remote start that `preparation` belongs
/// to, or refuse it. A start that a revoke ended meanwhile is gone, and
/// `preparation` changes nothing.
fn finish_remote_start_preparation(
    router_sessions: &mut RouterSessions,
    session_start_id: SessionStartId,
    grant_token_hash: &str,
    preparation: Result<SessionStartPreparation, String>,
) {
    let Some(preparing_index) =
        router_sessions
            .preparing_remote_starts
            .iter()
            .position(|preparing_start| {
                preparing_start.session_start.session_start_id == session_start_id
                    && preparing_start.session_start.grant_token_hash == grant_token_hash
            })
    else {
        return;
    };
    let preparing_start = router_sessions
        .preparing_remote_starts
        .remove(preparing_index);
    let session_requester = SessionRequester::RemoteDevice {
        session_start: preparing_start.session_start,
        start_waiters: preparing_start.start_waiters,
    };
    match preparation {
        Ok(preparation) => router_sessions
            .queued_session_creations
            .push(QueuedSessionCreation {
                profile: preparing_start.profile,
                working_directory: Some(preparation.home_directory),
                is_other_user_access_allowed: None,
                environment: preparation.environment,
                session_requester,
            }),
        Err(refusal_message) => session_requester.refuse(refusal_message),
    }
}

/// End every remote start that is not ready and was asked for by a grant whose
/// secret hashes to one of `ended_token_hashes`. A session server that is
/// starting is killed. A session that is ready keeps running.
fn end_remote_starts_of_grants(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    ended_token_hashes: &[String],
) {
    let is_ended = |session_start: &SessionStartRecord| {
        ended_token_hashes.contains(&session_start.grant_token_hash)
    };
    let is_ended_requester = |session_requester: &SessionRequester| {
        session_requester.find_session_start().is_some_and(is_ended)
    };
    for preparing_start in std::mem::take(&mut router_sessions.preparing_remote_starts) {
        if is_ended(&preparing_start.session_start) {
            answer_start_waiters(
                preparing_start.start_waiters,
                Err(LocateRefusal::ConnectionDropped),
            );
        } else {
            router_sessions
                .preparing_remote_starts
                .push(preparing_start);
        }
    }
    for queued_creation in std::mem::take(&mut router_sessions.queued_session_creations) {
        if is_ended_requester(&queued_creation.session_requester) {
            queued_creation
                .session_requester
                .refuse("the access that asked for this session ended".to_string());
        } else {
            router_sessions
                .queued_session_creations
                .push(queued_creation);
        }
    }
    for starting_server in std::mem::take(&mut router_sessions.starting_session_servers) {
        if is_ended_requester(&starting_server.session_requester) {
            refuse_starting_session_server(
                runtime_directory,
                &mut router_sessions.session_registry,
                starting_server,
                "the access that asked for this session ended".to_string(),
            );
        } else {
            router_sessions
                .starting_session_servers
                .push(starting_server);
        }
    }
}

/// A permit that keeps a due restart waiting until it drops, or `None` when a
/// restart is already due.
fn hold_restart(remote_state: &RemoteState) -> Option<CommitPermit> {
    remote_state
        .file_service_write_context
        .commit_gate
        .start_commit(&[])
}

/// Open the remote port on `named_address`, or move it there, as
/// [`open_remote_port`] states.
///
/// With `named_address` `Ok(None)`, a port that is open stays. With none open,
/// `is_default_port_approved` opens the port as
/// [`bind_default_remote_listener`] states.
///
/// # Errors
/// The answer to the request. Nothing opened and nothing moved:
///
/// - [`ROUTER_RESTARTING_MESSAGE`] when a restart is due.
/// - [`RouterResult::RemotePortRefused`] with the error of `named_address`, or
///   with the error of [`open_remote_port`].
/// - [`RouterResult::RemotePortQuestion`] naming the `koshi.kdl` in
///   `config_directory`, when no address is named, no port is open, and
///   `is_default_port_approved` is `false`.
fn open_remote_port_from_config(
    remote_state: &mut RemoteState,
    config_directory: Option<&Path>,
    named_address: Result<Option<SocketAddr>, String>,
    is_default_port_approved: bool,
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) -> Result<OpenedRemotePort, RouterResult> {
    let Some(restart_hold) = hold_restart(remote_state) else {
        return Err(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string()));
    };
    let config_file_path =
        config_directory.map(|config_directory| config_directory.join(APP_CONFIG_FILE_NAME));
    let requested_address = named_address.map_err(|config_refusal| {
        build_remote_port_refused_result(remote_state, config_file_path.clone(), config_refusal)
    })?;
    if requested_address.is_none()
        && remote_state.remote_port_state.get_open_listener().is_none()
        && !is_default_port_approved
    {
        return Err(RouterResult::RemotePortQuestion { config_file_path });
    }
    let (remote_port, port_change) = open_remote_port(
        remote_state,
        requested_address,
        executable_watch,
        router_events_sender,
    )
    .map_err(|open_refusal| {
        build_remote_port_refused_result(remote_state, config_file_path, open_refusal)
    })?;
    Ok(OpenedRemotePort {
        remote_port,
        port_change,
        _restart_hold: restart_hold,
    })
}

/// Where `serving_listener` serves, and the certificate it presents.
fn build_remote_port(serving_listener: &ServingRemoteListener) -> RemotePort {
    RemotePort {
        remote_listen_address: serving_listener.listen_address,
        certificate_fingerprint: serving_listener.identity.certificate_fingerprint.clone(),
    }
}

/// The refusal of an open for `open_refusal`, naming the port `remote_state`
/// still has open and `config_file_path`, the `koshi.kdl` this router reads.
fn build_remote_port_refused_result(
    remote_state: &RemoteState,
    config_file_path: Option<PathBuf>,
    open_refusal: String,
) -> RouterResult {
    RouterResult::RemotePortRefused {
        open_refusal: open_refusal.into_boxed_str(),
        is_remote_access_enabled: remote_state
            .data_directory
            .as_deref()
            .is_some_and(is_remote_access_enabled),
        remote_port: remote_state
            .remote_port_state
            .get_open_listener()
            .map(build_remote_port),
        config_file_path,
    }
}

/// What [`open_remote_port`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemotePortChange {
    /// The open port stays where it was.
    Kept,
    /// A port opened, or moved to another address.
    Opened,
    /// [`DEFAULT_REMOTE_LISTEN_PORT`] could not be opened, and a free port
    /// opened.
    OpenedOnFreePort,
}

/// Open the remote port on `requested_address`, and switch remote access on.
///
/// - With a port open where `requested_address` puts it
///   ([`is_bound_to_configured_address`]), or with `requested_address` `None`,
///   the port stays. The record that opens the port on every start is written
///   when this machine has none. When the watch of the address failed, a new
///   one starts, and the port closes when the machine does not have its
///   address.
/// - With a port open on another address, that record is written first, and the
///   port moves as [`move_remote_listener`] states.
/// - With no port open, the port is taken as [`open_port_on_address`] states, or
///   as [`bind_default_remote_listener`] states for `None`. Then the record is
///   written, and the router serves on the port.
///
/// The watch of a new address starts before the port is tried on it, and
/// replaces the previous watch once the port is open there or closed there.
///
/// Returns where the port is open, and what this call did.
///
/// # Errors
/// A machine with no data directory, a record that cannot be written, and the
/// text of [`format_port_refusal`] for a certificate that cannot be made and a
/// port that cannot be taken. With no port open before, none is open after,
/// and a port that cannot be taken writes no record. When remote access is on,
/// the port is then [`RemotePortState::Closed`], and opens when the machine has
/// its address. With a port open before, it stays open, except for the case
/// [`move_remote_listener`] names, and for a new watch of an address that the
/// machine does not have.
fn open_remote_port(
    remote_state: &mut RemoteState,
    requested_address: Option<SocketAddr>,
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) -> Result<(RemotePort, RemotePortChange), String> {
    let Some(data_directory) = remote_state.data_directory.clone() else {
        return Err(
            "this machine has no data directory, so remote access cannot be switched on"
                .to_string(),
        );
    };
    let admission_limits = remote_state.admission_limits.clone();
    let start_serving = |bound_listener: BoundRemoteListener| {
        bound_listener.start_serving(
            router_events_sender.clone(),
            Arc::clone(executable_watch),
            admission_limits.clone(),
        )
    };
    if let Some(serving_listener) = remote_state.remote_port_state.get_open_listener() {
        let open_address = serving_listener.listen_address;
        write_remote_access_record_if_absent(&data_directory)
            .map_err(|record_write_error| record_write_error.to_string())?;
        let moved_address = requested_address.filter(|requested_address| {
            !is_bound_to_configured_address(open_address, *requested_address)
        });
        if let Some(moved_address) = moved_address {
            return move_open_port(
                remote_state,
                moved_address,
                start_serving,
                router_events_sender,
            );
        }
        let remote_port = build_remote_port(serving_listener);
        if matches!(
            remote_state.address_watch_state,
            AddressWatchState::Failed { .. }
        ) {
            remote_state.address_watch_state =
                remote_state.start_address_watch(open_address, router_events_sender);
            if !is_address_usable(open_address) {
                let closed_reason = RemotePortClosedReason::AddressAbsent;
                let open_refusal = format_port_refusal(open_address, &closed_reason);
                remote_state.remote_port_state = RemotePortState::Closed {
                    listen_address: open_address,
                    closed_reason,
                };
                return Err(open_refusal);
            }
        }
        return Ok((remote_port, RemotePortChange::Kept));
    }

    if let Some(requested_address) = requested_address {
        return open_port_on_address(
            remote_state,
            &data_directory,
            requested_address,
            start_serving,
            router_events_sender,
        )
        .map(|remote_port| (remote_port, RemotePortChange::Opened));
    }
    let default_address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_REMOTE_LISTEN_PORT));
    let identity = load_remote_listener_identity(&data_directory).map_err(|open_error| {
        format_port_refusal(
            default_address,
            &RemotePortClosedReason::OpenFailed { open_error },
        )
    })?;
    let (bound_listener, port_change) = bind_default_remote_listener(default_address, identity)?;
    serve_taken_port(
        remote_state,
        &data_directory,
        bound_listener,
        AddressWatchState::Unneeded,
        start_serving,
    )
    .map(|remote_port| (remote_port, port_change))
}

/// Serve on `bound_listener`, whose address `address_watch_state` follows, once
/// the record that opens the port on every start is in `data_directory`.
///
/// # Errors
/// A record that cannot be written. The port is then given back, and
/// `remote_state` does not change.
fn serve_taken_port(
    remote_state: &mut RemoteState,
    data_directory: &Path,
    bound_listener: BoundRemoteListener,
    address_watch_state: AddressWatchState,
    start_serving: impl Fn(BoundRemoteListener) -> ServingRemoteListener,
) -> Result<RemotePort, String> {
    write_remote_access_record_if_absent(data_directory)
        .map_err(|record_write_error| record_write_error.to_string())?;
    let serving_listener = start_serving(bound_listener);
    let remote_port = build_remote_port(&serving_listener);
    remote_state.address_watch_state = address_watch_state;
    remote_state.remote_port_state = RemotePortState::Open(serving_listener);
    Ok(remote_port)
}

/// Open the port on `requested_address` while none is open, and follow that
/// address. The watch starts before the port is tried, and the record that
/// opens the port on every start is written once the port is taken.
///
/// A closed port that `requested_address` names
/// ([`is_bound_to_configured_address`]) is taken on the address it had. When
/// `requested_address` names port `0` and that address does not open for a cause
/// other than [`RemotePortClosedReason::AddressAbsent`], a free port is taken.
/// Example: `192.0.2.20:0` takes `192.0.2.20:49152` again after that port
/// closed, and a free port while another program holds 49152.
///
/// When remote access is on and no port can be taken, the port is
/// [`RemotePortState::Closed`] on the address tried first, and the watch follows
/// it.
///
/// # Errors
/// The text of [`format_port_refusal`] for a port that cannot be taken, and a
/// record that cannot be written.
fn open_port_on_address(
    remote_state: &mut RemoteState,
    data_directory: &Path,
    requested_address: SocketAddr,
    start_serving: impl Fn(BoundRemoteListener) -> ServingRemoteListener,
    router_events_sender: &Sender<RouterEvent>,
) -> Result<RemotePort, String> {
    let listen_address = match remote_state.remote_port_state {
        RemotePortState::Closed { listen_address, .. }
            if is_bound_to_configured_address(listen_address, requested_address) =>
        {
            listen_address
        }
        _ => requested_address,
    };
    let address_watch_state =
        remote_state.start_address_watch(listen_address, router_events_sender);
    let taken_port = match take_remote_port(data_directory, listen_address) {
        Err(closed_reason @ RemotePortClosedReason::OpenFailed { .. })
            if listen_address != requested_address =>
        {
            take_remote_port(data_directory, requested_address).map_err(|_| closed_reason)
        }
        first_result => first_result,
    };
    match taken_port {
        Ok(bound_listener) => serve_taken_port(
            remote_state,
            data_directory,
            bound_listener,
            address_watch_state,
            start_serving,
        ),
        Err(closed_reason) => {
            let open_refusal = format_port_refusal(listen_address, &closed_reason);
            if is_remote_access_enabled(data_directory) {
                remote_state.address_watch_state = address_watch_state;
                remote_state.remote_port_state = RemotePortState::Closed {
                    listen_address,
                    closed_reason,
                };
            }
            Err(open_refusal)
        }
    }
}

/// Move the open port to `requested_address`, as [`move_remote_listener`]
/// states. When no port is open after a move that failed, the port is
/// [`RemotePortState::Closed`] on `requested_address`.
///
/// # Errors
/// [`RemoteListenerMoveFailure::open_refusal`].
fn move_open_port(
    remote_state: &mut RemoteState,
    requested_address: SocketAddr,
    start_serving: impl Fn(BoundRemoteListener) -> ServingRemoteListener,
    router_events_sender: &Sender<RouterEvent>,
) -> Result<(RemotePort, RemotePortChange), String> {
    let address_watch_state =
        remote_state.start_address_watch(requested_address, router_events_sender);
    let state_while_moving = RemotePortState::Closed {
        listen_address: requested_address,
        closed_reason: RemotePortClosedReason::AddressAbsent,
    };
    let RemotePortState::Open(moving_listener) =
        std::mem::replace(&mut remote_state.remote_port_state, state_while_moving)
    else {
        unreachable!("only an open port moves");
    };
    match move_remote_listener(moving_listener, requested_address, start_serving) {
        Ok(serving_listener) => {
            let remote_port = build_remote_port(&serving_listener);
            remote_state.address_watch_state = address_watch_state;
            remote_state.remote_port_state = RemotePortState::Open(serving_listener);
            Ok((remote_port, RemotePortChange::Opened))
        }
        Err(RemoteListenerMoveFailure {
            open_refusal,
            port_after_move,
        }) => {
            if !matches!(port_after_move, RemotePortState::Open(_)) {
                remote_state.address_watch_state = address_watch_state;
            }
            remote_state.remote_port_state = port_after_move;
            Err(open_refusal)
        }
    }
}

/// Why the port did not open on `requested_address`:
/// [`RemotePortClosedReason::format_with_address`], and the step for an address
/// that the machine does not have.
///
/// Example: `192.0.2.20 is not an address of this machine now. Turn on the
/// network that has it.`.
fn format_port_refusal(
    requested_address: SocketAddr,
    closed_reason: &RemotePortClosedReason,
) -> String {
    let refusal_reason = closed_reason.format_with_address(requested_address);
    match closed_reason {
        RemotePortClosedReason::AddressAbsent => {
            format!("{refusal_reason}. Turn on the network that has it.")
        }
        RemotePortClosedReason::AddressNotNamed | RemotePortClosedReason::OpenFailed { .. } => {
            refusal_reason
        }
    }
}

/// Take `default_address`, or its IP address at a free port when that one
/// cannot be opened.
///
/// # Errors
/// The text of [`format_port_refusal`] for `default_address`, when no free port
/// opens either.
fn bind_default_remote_listener(
    default_address: SocketAddr,
    identity: RemoteListenerIdentity,
) -> Result<(BoundRemoteListener, RemotePortChange), String> {
    let default_port_error =
        match remote_listener::bind_remote_listener(default_address, identity.clone()) {
            Ok(bound_listener) => return Ok((bound_listener, RemotePortChange::Opened)),
            Err(bind_error) => bind_error,
        };
    remote_listener::bind_remote_listener(SocketAddr::new(default_address.ip(), 0), identity)
        .map(|bound_listener| (bound_listener, RemotePortChange::OpenedOnFreePort))
        .map_err(|_| {
            format_port_refusal(default_address, &build_closed_reason(&default_port_error))
        })
}

/// Why [`move_remote_listener`] moved nothing.
struct RemoteListenerMoveFailure {
    /// The text of [`format_port_refusal`] for the requested address. When the
    /// listener that closed could not open again, the failure of that bind
    /// follows as its own sentence.
    open_refusal: String,
    /// The port after the move: [`RemotePortState::Open`] on the address it
    /// had, or [`RemotePortState::Closed`] on the requested address when the
    /// previous listener closed and could not open again.
    port_after_move: RemotePortState,
}

/// Move `previous_listener` to `requested_address`, and hand back the listener
/// that serves there. The new port presents the certificate the previous one
/// presents, and no file is read. The connections accepted before go on.
///
/// The previous listener serves until the new port is taken. It closes first in
/// one case: `requested_address` is in use, and the previous listener can be
/// what holds it ([`can_listener_block_bind`]). The bind then runs once more.
/// Example: `0.0.0.0:7654` closes before `192.0.2.20:7654` opens on Linux,
/// which refuses two listeners whose addresses overlap on one port. When that
/// second bind fails, the previous listener opens again. No listener is open
/// when that fails too, such as when another program took the port in between.
///
/// `start_serving` starts serving on a port that was taken.
fn move_remote_listener(
    previous_listener: ServingRemoteListener,
    requested_address: SocketAddr,
    start_serving: impl Fn(BoundRemoteListener) -> ServingRemoteListener,
) -> Result<ServingRemoteListener, RemoteListenerMoveFailure> {
    let identity = previous_listener.identity.clone();
    let previous_address = previous_listener.listen_address;
    let first_bind_error =
        match remote_listener::bind_remote_listener(requested_address, identity.clone()) {
            Ok(bound_listener) => {
                let serving_listener = start_serving(bound_listener);
                drop(previous_listener);
                return Ok(serving_listener);
            }
            Err(bind_error) => bind_error,
        };
    if !can_listener_block_bind(&first_bind_error, requested_address, previous_address) {
        return Err(RemoteListenerMoveFailure {
            open_refusal: format_port_refusal(
                requested_address,
                &build_closed_reason(&first_bind_error),
            ),
            port_after_move: RemotePortState::Open(previous_listener),
        });
    }
    drop(previous_listener);
    let closed_reason =
        match remote_listener::bind_remote_listener(requested_address, identity.clone()) {
            Ok(bound_listener) => return Ok(start_serving(bound_listener)),
            Err(bind_error) => build_closed_reason(&bind_error),
        };
    let open_refusal = format_port_refusal(requested_address, &closed_reason);
    Err(
        match remote_listener::bind_remote_listener(previous_address, identity) {
            Ok(bound_listener) => RemoteListenerMoveFailure {
                open_refusal,
                port_after_move: RemotePortState::Open(start_serving(bound_listener)),
            },
            Err(reopen_error) => RemoteListenerMoveFailure {
                open_refusal: format!(
                    "{} {}",
                    end_sentence(&open_refusal),
                    build_closed_reason(&reopen_error).format_with_address(previous_address)
                ),
                port_after_move: RemotePortState::Closed {
                    listen_address: requested_address,
                    closed_reason,
                },
            },
        },
    )
}

/// Whether the listener open on `open_address` can be what made a bind of
/// `requested_address` fail with `bind_error`: the address is in use, both
/// name one port, and one IP address covers the other. Another socket can hold
/// `requested_address` too, and `bind_error` does not name the socket.
///
/// `0.0.0.0` and `[::]` cover every address. An IPv4-mapped IPv6 address
/// counts as its IPv4 form.
fn can_listener_block_bind(
    bind_error: &std::io::Error,
    requested_address: SocketAddr,
    open_address: SocketAddr,
) -> bool {
    let requested_ip_address = requested_address.ip().to_canonical();
    let open_ip_address = open_address.ip().to_canonical();
    bind_error.kind() == std::io::ErrorKind::AddrInUse
        && requested_address.port() == open_address.port()
        && (requested_ip_address == open_ip_address
            || requested_ip_address.is_unspecified()
            || open_ip_address.is_unspecified())
}

/// Write the record that says the operator switched remote access on, when
/// `data_directory` holds none.
///
/// # Errors
/// [`IpcError::RemoteFileWrite`] for a record that cannot be written.
fn write_remote_access_record_if_absent(data_directory: &Path) -> Result<(), IpcError> {
    if is_remote_access_enabled(data_directory) {
        return Ok(());
    }
    RemoteAccessRecord {
        file_format: REMOTE_ACCESS_RECORD_FILE_FORMAT,
        enabled_at: SystemTime::now(),
    }
    .write_to_path(&RemoteAccessRecord::resolve_remote_access_record_path(
        data_directory,
    ))
}

/// The path of the remote access token store. `None` means this machine has
/// no data directory to hold a store, and every token request is refused.
fn require_token_store_path(token_store_path: Option<&Path>) -> Result<&Path, RouterResult> {
    token_store_path.ok_or_else(|| {
        build_refused_result(
            "this machine has no data directory, so no remote access token can be stored"
                .to_string(),
        )
    })
}

/// The remote access token store at `token_store_path`, without the grants
/// that stopped working
/// [`TOKEN_RECORD_RETENTION_DURATION`](koshi_ipc::remote_tokens::TOKEN_RECORD_RETENTION_DURATION)
/// or longer ago ([`TokenStore::remove_ended_token_records`]), and without the
/// invites that were used or ended
/// [`INVITE_RECORD_RETENTION_DURATION`](koshi_ipc::remote_invites::INVITE_RECORD_RETENTION_DURATION)
/// or longer ago ([`TokenStore::remove_ended_invite_records`]).
///
/// A store whose bytes cannot be read is refused: every token request is
/// refused, and nothing changes.
fn load_token_store(token_store_path: &Path) -> Result<TokenStore, RouterResult> {
    let mut token_store = TokenStore::load_token_store_from_path(token_store_path).map_err(
        |token_store_read_error| build_refused_result(token_store_read_error.to_string()),
    )?;
    remove_ended_records(&mut token_store, SystemTime::now());
    Ok(token_store)
}

/// Drop every grant and every invite of `token_store` whose retention is over
/// at `current_time` ([`TokenStore::remove_ended_token_records`],
/// [`TokenStore::remove_ended_invite_records`]).
fn remove_ended_records(token_store: &mut TokenStore, current_time: SystemTime) {
    token_store.remove_ended_token_records(current_time);
    token_store.remove_ended_invite_records(current_time);
}

/// Take the lock beside the token store at `token_store_path`, waiting up to
/// [`STORE_LOCK_TIMEOUT_DURATION`] for another koshi to finish its change.
/// The returned file holds the lock until it drops.
///
/// # Errors
/// `Another koshi is changing the remote access tokens. Try again.` for a lock
/// still held at the deadline, else the path and the operating system error
/// that [`acquire_store_lock`] reports.
fn acquire_token_store_lock(token_store_path: &Path) -> Result<File, String> {
    acquire_store_lock(
        &resolve_token_store_lock_path(token_store_path),
        STORE_LOCK_TIMEOUT_DURATION,
        TOKEN_STORE_HELD_DETAIL,
    )
}

/// The path of the remote access token store, the store lock, and the store
/// with every record its file holds, those whose retention is over included.
/// The lock is taken before the read ([`acquire_token_store_lock`]) and held
/// until the returned file drops.
///
/// Refused as [`require_token_store_path`] states, for a store whose bytes
/// cannot be read, and with the error detail of a lock that cannot be taken.
fn load_locked_token_store(
    token_store_path: Option<&Path>,
) -> Result<(&Path, File, TokenStore), RouterResult> {
    let token_store_path = require_token_store_path(token_store_path)?;
    let store_lock_file =
        acquire_token_store_lock(token_store_path).map_err(build_refused_result)?;
    let token_store = TokenStore::load_token_store_from_path(token_store_path).map_err(
        |token_store_read_error| build_refused_result(token_store_read_error.to_string()),
    )?;
    Ok((token_store_path, store_lock_file, token_store))
}

/// Stop the grants `identity` holds, narrowed to one scope when `scope` is
/// given, and write the store back when this call stopped anything. A grant
/// that ran out is stopped too, however long ago that was. The written store
/// holds no record whose retention is over ([`remove_ended_records`]). The
/// store lock is held from the read to the write
/// ([`load_locked_token_store`]).
///
/// Every connection those grants admitted ends once the store is written. A
/// connection that never attached ends with the rest. The revoked hashes are
/// read before the revoke. Every session of this user's in
/// `runtime_directory` is then told the revoked hashes
/// ([`start_remote_grant_end_notice`]).
fn revoke_token(
    runtime_directory: &Path,
    token_store_path: Option<&Path>,
    remote_state: &mut RemoteState,
    identity: &str,
    scope: Option<&TokenScope>,
) -> RouterResult {
    let (token_store_path, _store_lock_file, mut token_store) =
        match load_locked_token_store(token_store_path) {
            Ok(locked_token_store) => locked_token_store,
            Err(refusal_result) => return refusal_result,
        };
    let revoked_token_hashes: Vec<String> = token_store
        .token_records
        .iter()
        .filter(|token_record| {
            token_record.identity == identity
                && token_record.revoked_at.is_none()
                && scope.is_none_or(|requested_scope| *requested_scope == token_record.scope)
        })
        .map(|token_record| token_record.token_hash.clone())
        .collect();
    let current_time = SystemTime::now();
    let revoked_scopes = token_store.revoke_token_grants(identity, scope, current_time);
    if revoked_scopes.is_empty() {
        return RouterResult::Revoked(revoked_scopes);
    }
    remove_ended_records(&mut token_store, current_time);
    if let Err(token_store_write_error) = token_store.write_token_store_to_path(token_store_path) {
        return build_refused_result(token_store_write_error.to_string());
    }
    remote_state.close_connections_for_token_hashes(&revoked_token_hashes);
    start_remote_grant_end_notice(runtime_directory, revoked_token_hashes);
    RouterResult::Revoked(revoked_scopes)
}

/// On a thread of its own, tell every session of this user's in
/// `runtime_directory` ([`list_own_sessions`](ipc_client::list_own_sessions))
/// that the grants whose secrets hash to `ended_token_hashes` were revoked or
/// replaced
/// ([`end_remote_grants_in_session`](ipc_client::end_remote_grants_in_session)).
/// Each session is told in turn, and each exchange ends
/// [`SESSION_DISCOVERY_TIMEOUT_DURATION`] after it starts. A session that
/// does not answer, and a runtime directory that cannot be listed, are logged
/// and skipped. A thread that cannot start is logged, and no session is told.
fn start_remote_grant_end_notice(runtime_directory: &Path, ended_token_hashes: Vec<String>) {
    let notice_runtime_directory = runtime_directory.to_path_buf();
    let notice_thread = std::thread::Builder::new()
        .name("koshi-router-grant-end".to_string())
        .spawn(move || {
            let own_session_ids = match ipc_client::list_own_sessions(&notice_runtime_directory) {
                Ok(own_session_ids) => own_session_ids,
                Err(unread_path) => {
                    tracing::warn!(
                        %unread_path,
                        "the sessions could not be listed to tell them a grant ended"
                    );
                    return;
                }
            };
            for session_id in own_session_ids {
                if let Err(notice_error) = ipc_client::end_remote_grants_in_session(
                    &notice_runtime_directory,
                    session_id,
                    &ended_token_hashes,
                    Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
                ) {
                    tracing::warn!(
                        %session_id,
                        %notice_error,
                        "a session could not be told that a grant ended"
                    );
                }
            }
        });
    if let Err(thread_start_error) = notice_thread {
        tracing::warn!(
            %thread_start_error,
            "the router could not start a thread to tell the sessions a grant ended"
        );
    }
}

/// Every grant this machine has made, except a grant that stopped working
/// [`TOKEN_RECORD_RETENTION_DURATION`](koshi_ipc::remote_tokens::TOKEN_RECORD_RETENTION_DURATION)
/// or longer ago, narrowed to the grants that reach `scope` when one is given.
/// The store is not written.
fn list_token_entries(token_store_path: Option<&Path>, scope: Option<&TokenScope>) -> RouterResult {
    match require_token_store_path(token_store_path).and_then(load_token_store) {
        Ok(token_store) => RouterResult::Tokens(token_store.list_token_entries(scope)),
        Err(refusal_result) => refusal_result,
    }
}

/// Answer a restart request by checking the binary at `executable_path`. A binary that
/// cannot be read is refused; on Unix, one with no execute permission is
/// refused too. Nothing is torn down either way.
fn check_restart_binary(executable_path: &Path) -> RouterResult {
    match is_binary_runnable(executable_path) {
        Ok(()) => RouterResult::Restarting,
        Err(binary_check_error) => build_refused_result(binary_check_error),
    }
}

/// Move every waiting request on at `now`, answering each one that waits for
/// nothing more: attach lookups through [`advance_attach_lookup`], remote
/// attaches through [`advance_remote_locate`], and session creations through
/// [`advance_session_creations`].
fn advance_waiting_requests(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    remote_state: &mut RemoteState,
    router_events_sender: &Sender<RouterEvent>,
    now: Instant,
) {
    if !remote_state.ended_grant_token_hashes.is_empty() {
        let ended_token_hashes = std::mem::take(&mut remote_state.ended_grant_token_hashes);
        end_remote_starts_of_grants(runtime_directory, router_sessions, &ended_token_hashes);
    }
    advance_remote_starts(router_sessions, router_events_sender, now);
    for attach_lookup in std::mem::take(&mut router_sessions.waiting_attach_lookups) {
        if let Some(waiting_attach_lookup) = advance_attach_lookup(
            runtime_directory,
            router_sessions,
            router_events_sender,
            attach_lookup,
            now,
        ) {
            router_sessions
                .waiting_attach_lookups
                .push(waiting_attach_lookup);
        }
    }
    for remote_locate in std::mem::take(&mut router_sessions.waiting_remote_locates) {
        if let Some(waiting_remote_locate) = advance_remote_locate(
            runtime_directory,
            router_sessions,
            remote_state,
            remote_locate,
            now,
        ) {
            router_sessions
                .waiting_remote_locates
                .push(waiting_remote_locate);
        }
    }
    advance_session_creations(
        runtime_directory,
        router_sessions,
        router_events_sender,
        now,
    );
}

/// The next moment a waiting request must be looked at again, at or after
/// `now`: the earliest end of a description wait from
/// [`find_description_wait_end`], and the earliest moment
/// [`StartingSessionServer::find_ready_due_at`] gives. While a creation is
/// queued, the moment [`find_earliest_description_due_at`] gives counts too.
/// `None` when nothing waits on time: a lookup waiting for a probe is answered
/// when the probe reports.
fn find_next_waiting_request_wake_at(
    router_sessions: &RouterSessions,
    now: Instant,
) -> Option<Instant> {
    let attach_lookup_wake_ats = router_sessions
        .waiting_attach_lookups
        .iter()
        .filter(|attach_lookup| attach_lookup.probed_session_id.is_none())
        .filter_map(|attach_lookup| {
            find_description_wait_end(
                router_sessions,
                &attach_lookup.awaited_session_ids,
                attach_lookup.answer_deadline,
                now,
            )
        });
    let remote_locate_wake_ats =
        router_sessions
            .waiting_remote_locates
            .iter()
            .filter_map(|remote_locate| {
                find_description_wait_end(
                    router_sessions,
                    &remote_locate.awaited_session_ids,
                    remote_locate.answer_deadline,
                    now,
                )
            });
    let remote_start_wake_ats = router_sessions
        .preparing_remote_starts
        .iter()
        .filter_map(|preparing_start| preparing_start.awaited_descriptions.as_ref())
        .filter_map(|(awaited_session_ids, answer_deadline)| {
            find_description_wait_end(router_sessions, awaited_session_ids, *answer_deadline, now)
        });
    let ready_due_ats = router_sessions
        .starting_session_servers
        .iter()
        .filter_map(|starting_session_server| starting_session_server.find_ready_due_at(now));
    let queued_creation_wake_at = if router_sessions.queued_session_creations.is_empty() {
        None
    } else {
        find_earliest_description_due_at(router_sessions, now)
    };
    attach_lookup_wake_ats
        .chain(remote_locate_wake_ats)
        .chain(remote_start_wake_ats)
        .chain(ready_due_ats)
        .chain(queued_creation_wake_at)
        .min()
}

/// Move every session creation on at `now`.
///
/// A starting session server that [`StartingSessionServer::find_ready_due_at`]
/// gives `None` for is killed, the files it advertised are removed, and its
/// creation is refused with `the session did not report a bound socket`.
///
/// While [`find_earliest_description_due_at`] gives a moment, every queued
/// creation keeps waiting.
/// Otherwise each queued creation, in arrival order, starts its session server
/// through [`start_session_server`].
fn advance_session_creations(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    now: Instant,
) {
    for starting_session_server in std::mem::take(&mut router_sessions.starting_session_servers) {
        if starting_session_server.find_ready_due_at(now).is_some() {
            router_sessions
                .starting_session_servers
                .push(starting_session_server);
            continue;
        }
        refuse_starting_session_server(
            runtime_directory,
            &mut router_sessions.session_registry,
            starting_session_server,
            "the session did not report a bound socket".to_string(),
        );
    }
    if find_earliest_description_due_at(router_sessions, now).is_some() {
        return;
    }
    for queued_session_creation in std::mem::take(&mut router_sessions.queued_session_creations) {
        if let Some(starting_session_server) = start_session_server(
            runtime_directory,
            router_sessions,
            router_events_sender,
            queued_session_creation,
        ) {
            router_sessions
                .starting_session_servers
                .push(starting_session_server);
        }
    }
}

/// The earliest moment [`DescriptionInFlight::find_due_at`] gives at `now`
/// across every description in flight. `None` when no description is due.
fn find_earliest_description_due_at(
    router_sessions: &RouterSessions,
    now: Instant,
) -> Option<Instant> {
    router_sessions
        .description_in_flight_by_session_id
        .values()
        .filter_map(|description_in_flight| description_in_flight.find_due_at(now))
        .min()
}

/// Start the session server `queued_session_creation` asks for, under a fresh
/// session id and a name no listed session and no starting session server
/// carries, and start the thread that reads its ready line.
///
/// The thread reports the line, or `None` for output that ends without a
/// readable one, as [`RouterEvent::SessionServerReported`], and sets
/// [`StartingSessionServer::is_ready_report_sent`] just before. The session
/// server has [`SESSION_SERVER_READY_TIMEOUT_DURATION`] to report.
///
/// Returns `None` once the creation is refused: the process cannot be
/// started, it has no readable output, or the reading thread cannot start. A
/// process that started is killed first.
fn start_session_server(
    runtime_directory: &Path,
    router_sessions: &RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    queued_session_creation: QueuedSessionCreation,
) -> Option<StartingSessionServer> {
    let session_id = SessionId::new();
    let session_name = generate_name(NameKind::Session, |candidate_session_name| {
        is_session_name_taken(router_sessions, candidate_session_name)
    });
    let QueuedSessionCreation {
        profile,
        working_directory,
        is_other_user_access_allowed,
        environment,
        session_requester,
    } = queued_session_creation;
    let start_details = SessionServerStartDetails {
        session_start: session_requester.find_session_start().cloned(),
        unread_login_shell: match &environment {
            #[cfg(unix)]
            SessionEnvironment::LoginShellUnread { login_shell } => {
                Some(login_shell.display().to_string())
            }
            _ => None,
        },
    };
    let has_start_details =
        start_details.session_start.is_some() || start_details.unread_login_shell.is_some();

    let session_server_process = build_session_server_command(
        runtime_directory,
        session_id,
        &session_name,
        profile.as_deref(),
        working_directory.as_deref(),
        is_other_user_access_allowed,
        environment,
    )
    .and_then(|mut session_server_command| {
        if has_start_details {
            session_server_command
                .arg(START_DETAILS_STDIN_FLAG)
                .stdin(Stdio::piped());
        }
        session_server_command.spawn()
    });
    let mut child_process = match session_server_process {
        Ok(child_process) => child_process,
        Err(session_start_error) => {
            session_requester.refuse(format!(
                "the session could not be started: {session_start_error}"
            ));
            return None;
        }
    };
    if let Some(mut session_server_stdin) = child_process.stdin.take() {
        let details_written = serde_json::to_string(&start_details)
            .map_err(std::io::Error::from)
            .and_then(|details_line| writeln!(session_server_stdin, "{details_line}"));
        if let Err(details_write_error) = details_written {
            terminate_child_process(&mut child_process);
            session_requester.refuse(format!(
                "the session server could not be told about the start: {details_write_error}"
            ));
            return None;
        }
    }
    let Some(session_server_stdout) = child_process.stdout.take() else {
        terminate_child_process(&mut child_process);
        session_requester
            .refuse("the session server started without a readable output".to_string());
        return None;
    };
    let ready_events_sender = router_events_sender.clone();
    let is_ready_report_sent = Arc::new(AtomicBool::new(false));
    let is_reader_report_sent = Arc::clone(&is_ready_report_sent);
    let ready_report_reader_thread = std::thread::Builder::new()
        .name("koshi-router-ready".to_string())
        .spawn(move || {
            let ready_report = read_session_server_ready_line(session_server_stdout);
            is_reader_report_sent.store(true, Ordering::SeqCst);
            let _ = ready_events_sender.send(RouterEvent::SessionServerReported {
                session_id,
                ready_report,
            });
        });
    if let Err(ready_report_reader_error) = ready_report_reader_thread {
        terminate_child_process(&mut child_process);
        session_requester.refuse(format!(
            "the session could not be watched for startup: {ready_report_reader_error}"
        ));
        return None;
    }
    Some(StartingSessionServer {
        session_id,
        session_name,
        child_process,
        ready_deadline: Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
        is_ready_report_sent,
        session_requester,
    })
}

/// Register the session a starting session server reported, and answer its
/// creation with where it listens.
///
/// A report [`validate_session_server_ready`] accepts registers the session
/// with a reaper thread on its process, and answers [`RouterResult::Created`].
/// Any other report kills the session server, removes the files it
/// advertised, and refuses the creation with the reason. A report for a
/// session server no longer starting, one whose deadline passed first, changes
/// nothing.
fn finish_session_creation(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    session_id: SessionId,
    ready_report: Option<SessionServerReady>,
) {
    let Some(starting_index) = router_sessions
        .starting_session_servers
        .iter()
        .position(|starting_session_server| starting_session_server.session_id == session_id)
    else {
        return;
    };
    let starting_session_server = router_sessions
        .starting_session_servers
        .remove(starting_index);
    let ready_report = match validate_session_server_ready(ready_report) {
        Ok(ready_report) => ready_report,
        Err(ready_report_error) => {
            refuse_starting_session_server(
                runtime_directory,
                &mut router_sessions.session_registry,
                starting_session_server,
                ready_report_error,
            );
            return;
        }
    };
    let process_id = starting_session_server.child_process.id();
    let has_exit_watcher = start_session_reaper_thread(
        starting_session_server.child_process,
        session_id,
        router_events_sender.clone(),
    );
    #[cfg(unix)]
    if !has_exit_watcher {
        router_sessions
            .unwaited_child_process_ids
            .insert(process_id);
    }
    router_sessions.session_registry.insert(
        session_id,
        SessionRecord {
            session_name: starting_session_server.session_name.clone(),
            socket_address: ready_report.socket_address.clone(),
            process_id,
            has_exit_watcher,
            session_start: starting_session_server
                .session_requester
                .find_session_start()
                .cloned(),
        },
    );
    starting_session_server
        .session_requester
        .answer_created(SessionAddress {
            session_id,
            session_name: starting_session_server.session_name,
            socket_address: ready_report.socket_address,
            process_id,
        });
}

/// Kill a starting session server, remove the files it advertised through
/// [`delete_session_files`], and refuse its creation with `refusal_message`. A
/// session server that bound its socket before it was killed left an endpoint
/// file behind: that file, and what it advertised in the shared directory, are
/// removed.
fn refuse_starting_session_server(
    runtime_directory: &Path,
    session_registry: &mut SessionRegistry,
    mut starting_session_server: StartingSessionServer,
    refusal_message: String,
) {
    terminate_child_process(&mut starting_session_server.child_process);
    let advertised_endpoint_file =
        load_session_endpoint_file(runtime_directory, starting_session_server.session_id)
            .ok()
            .flatten();
    delete_session_files(
        runtime_directory,
        session_registry,
        starting_session_server.session_id,
        advertised_endpoint_file.as_ref(),
    );
    starting_session_server
        .session_requester
        .refuse(refusal_message);
}

/// Take one attach lookup: ask every advertised session the list does not
/// hold to describe itself, through [`start_unlisted_session_descriptions`],
/// and join [`RouterSessions::waiting_attach_lookups`]. The dispatcher moves it
/// on through [`advance_attach_lookup`] on its next turn.
///
/// `foreign_session_listing` holds the sessions other local users started that
/// [`list_foreign_sessions_for_lookup`] found for `session_selector`. Its
/// unlisted count rides on the lookup, and so does each unread path: its own,
/// and `runtime_directory` when this user's sessions cannot be listed. Then
/// no session of this user's is asked.
fn start_attach_lookup(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    foreign_session_listing: ForeignSessionListing,
    session_selector: SessionSelector,
    response_sender: Sender<RouterResult>,
) {
    let unlisted_session_count = foreign_session_listing.unlisted_session_count;
    let mut unread_paths = Vec::new();
    let own_session_ids = match ipc_client::list_own_sessions(runtime_directory) {
        Ok(own_session_ids) => own_session_ids,
        Err(unread_path) => {
            unread_paths.push(unread_path);
            Vec::new()
        }
    };
    if let Some(unread_path) = &foreign_session_listing.unread_path {
        if !unread_paths.contains(unread_path) {
            unread_paths.push(unread_path.clone());
        }
    }
    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory,
        router_sessions,
        router_events_sender,
        own_session_ids,
        foreign_session_listing,
    );
    let awaited_session_ids = match &session_selector {
        SessionSelector::SessionId(selected_session_id) => surveyed_session_ids
            .into_iter()
            .filter(|session_id| session_id == selected_session_id)
            .collect(),
        SessionSelector::SessionName(_) => surveyed_session_ids,
    };
    router_sessions
        .waiting_attach_lookups
        .push(WaitingAttachLookup {
            session_selector,
            awaited_session_ids,
            unlisted_session_count,
            unread_paths,
            answer_deadline: Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
            probed_session_id: None,
            response_sender,
        });
}

/// Move one waiting attach lookup on at `now`.
///
/// - A probe it waits for still runs: it keeps waiting. The probe's answer
///   reaches it through [`hand_probe_verdict_to_attach_lookups`].
/// - Its selector names a session of this user's, through
///   [`resolve_session_selector`]: a probe of that session starts through
///   [`start_session_probe`], and the lookup waits for it. A probe already
///   running is waited for instead. A probe that cannot start refuses the
///   lookup with `the session could not be checked: <failure>`.
/// - Otherwise, while [`find_description_wait_end`] says it waits for a
///   description, it keeps waiting. A session of this user's that answers
///   meanwhile wins over a session another local user started.
/// - Otherwise a selector naming one session another local user started
///   probes that session the same way. A [`SessionSelector::SessionName`]
///   that names it while [`count_unanswered_sessions`] counts any session, or
///   while the lookup holds an unread path, is refused instead: ``cannot tell
///   whether `quiet-lake` is unique (1 running session did not answer)``, with
///   the clause [`format_lookup_gaps`] gives. A name several such sessions carry is refused
///   through [`build_ambiguous_name_result`]. A selector naming no listed
///   session is answered through [`build_unlisted_session_result`].
///
/// Returns the lookup while it still waits, and `None` once it is answered.
fn advance_attach_lookup(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    mut attach_lookup: WaitingAttachLookup,
    now: Instant,
) -> Option<WaitingAttachLookup> {
    if attach_lookup.probed_session_id.is_some() {
        return Some(attach_lookup);
    }
    let session_selection = resolve_session_selector(
        &router_sessions.session_registry,
        &attach_lookup.session_selector,
    );
    let is_waiting_for_description = !matches!(session_selection, SessionSelection::ThisUser(_))
        && find_description_wait_end(
            router_sessions,
            &attach_lookup.awaited_session_ids,
            attach_lookup.answer_deadline,
            now,
        )
        .is_some();
    if is_waiting_for_description {
        return Some(attach_lookup);
    }
    let session_id = match session_selection {
        SessionSelection::ThisUser(session_id) => session_id,
        SessionSelection::OtherUser(session_id) => {
            let unanswered_session_count =
                count_unanswered_sessions(router_sessions, &attach_lookup);
            match &attach_lookup.session_selector {
                SessionSelector::SessionName(session_name)
                    if unanswered_session_count > 0 || !attach_lookup.unread_paths.is_empty() =>
                {
                    let _ = attach_lookup
                        .response_sender
                        .send(build_refused_result(format!(
                            "cannot tell whether `{session_name}` is unique ({})",
                            format_lookup_gaps(
                                unanswered_session_count,
                                &attach_lookup.unread_paths
                            )
                        )));
                    return None;
                }
                _ => session_id,
            }
        }
        SessionSelection::AmbiguousName { session_ids } => {
            let _ = attach_lookup
                .response_sender
                .send(build_ambiguous_name_result(&session_ids));
            return None;
        }
        SessionSelection::NotListed => {
            let _ = attach_lookup
                .response_sender
                .send(build_unlisted_session_result(
                    router_sessions,
                    &attach_lookup,
                ));
            return None;
        }
    };
    if let Err(probe_start_error) = start_session_probe(
        runtime_directory,
        router_sessions,
        session_id,
        router_events_sender,
    ) {
        let _ = attach_lookup
            .response_sender
            .send(build_refused_result(format!(
                "the session could not be checked: {probe_start_error}"
            )));
        return None;
    }
    attach_lookup.probed_session_id = Some(session_id);
    Some(attach_lookup)
}

/// Move one waiting remote attach on at `now`. While
/// [`find_description_wait_end`] says it waits for a description, it keeps
/// waiting, whatever its selector names. Otherwise it is answered:
///
/// 1. [`LocateRefusal::ConnectionDropped`] when a revoke dropped the
///    connection.
/// 2. The opening of the session that [`locate_remote_session`] gives.
/// 3. [`LocateRefusal::SessionNotReached`] when it gives none, with the
///    sessions the scope reaches. For a session id, only the session with that
///    id counts as unanswered.
///
/// Returns the request while it still waits, and `None` once it is answered.
fn advance_remote_locate(
    runtime_directory: &Path,
    router_sessions: &RouterSessions,
    remote_state: &mut RemoteState,
    remote_locate: WaitingRemoteLocate,
    now: Instant,
) -> Option<WaitingRemoteLocate> {
    if find_description_wait_end(
        router_sessions,
        &remote_locate.awaited_session_ids,
        remote_locate.answer_deadline,
        now,
    )
    .is_some()
    {
        return Some(remote_locate);
    }
    let locate_answer = open_located_remote_session(
        runtime_directory,
        router_sessions,
        remote_state,
        &remote_locate,
    );
    let _ = remote_locate.response_sender.send(locate_answer);
    None
}

/// How the connection of `remote_locate` opens the session it names, as
/// [`advance_remote_locate`] states.
fn open_located_remote_session(
    runtime_directory: &Path,
    router_sessions: &RouterSessions,
    remote_state: &mut RemoteState,
    remote_locate: &WaitingRemoteLocate,
) -> Result<RemoteSessionOpening, LocateRefusal> {
    if !remote_state
        .admitted_remote_connections
        .iter()
        .any(|remote_connection| {
            remote_connection.remote_connection_id == remote_locate.remote_connection_id
        })
    {
        return Err(LocateRefusal::ConnectionDropped);
    }
    let Some(located_session) = locate_remote_session(
        runtime_directory,
        &router_sessions.session_registry,
        &remote_locate.scope,
        &remote_locate.session_selector,
    ) else {
        let mut asked_session_ids = remote_locate.awaited_session_ids.clone();
        if let SessionSelector::SessionId(selected_session_id) = &remote_locate.session_selector {
            asked_session_ids.retain(|session_id| session_id == selected_session_id);
        }
        return Err(LocateRefusal::SessionNotReached(
            build_remote_session_listing(router_sessions, &remote_locate.scope, &asked_session_ids),
        ));
    };
    remote_state
        .open_remote_session(
            remote_locate.remote_connection_id,
            located_session,
            remote_locate.locate_purpose,
            remote_locate.link_timeout_ms,
        )
        .ok_or(LocateRefusal::ConnectionDropped)
}

/// The moment a request waiting for the descriptions of `awaited_session_ids`
/// must be looked at again, while one of them is still due at `now`, and
/// `None` once none is.
///
/// Each description's due moment comes from
/// [`DescriptionInFlight::find_due_at`]. An answer that is sent gives `now`,
/// whatever `answer_deadline` is: the request waits until that answer is
/// applied. Otherwise nothing is due at or past `answer_deadline`, and the
/// moment is the earliest due moment, and `answer_deadline` at the latest.
///
/// Example: a lookup arriving 1 second after another lookup asked a stopped
/// session waits 4 seconds for it, not 5.
fn find_description_wait_end(
    router_sessions: &RouterSessions,
    awaited_session_ids: &BTreeSet<SessionId>,
    answer_deadline: Instant,
    now: Instant,
) -> Option<Instant> {
    let earliest_due_at = awaited_session_ids
        .iter()
        .filter_map(|session_id| {
            router_sessions
                .description_in_flight_by_session_id
                .get(session_id)
        })
        .filter_map(|description_in_flight| description_in_flight.find_due_at(now))
        .min()?;
    if earliest_due_at <= now {
        return Some(now);
    }
    if now >= answer_deadline {
        return None;
    }
    Some(earliest_due_at.min(answer_deadline))
}

/// The answer to `attach_lookup`, whose selector names no listed session, once
/// it waits for nothing more.
///
/// - A [`SessionSelector::SessionId`] among its awaited sessions with a
///   reason from [`find_unanswered_session_reason`]: that reason, through
///   [`build_unanswered_session_result`], such as `session session-<uuid> is
///   running but did not answer: it did not answer within 5 seconds`.
/// - A [`SessionSelector::SessionId`] outside them while the lookup holds an
///   unread path: ``cannot tell whether session session-<uuid> is running
///   (<the clause [`format_lookup_gaps`] gives>)``.
/// - A [`SessionSelector::SessionName`] while the lookup holds an unread path:
///   ``no session named `quiet-lake` answered, and the names of some sessions
///   are unknown (<the clause [`format_lookup_gaps`] gives>)``.
/// - A [`SessionSelector::SessionName`] while [`count_unanswered_sessions`]
///   counts `N`: ``No session named `quiet-lake` answered. N running sessions
///   did not answer, so their names are unknown.``. One session reads ``1
///   running session did not answer, so its name is unknown``.
/// - Anything else: [`build_session_not_found_result`].
fn build_unlisted_session_result(
    router_sessions: &RouterSessions,
    attach_lookup: &WaitingAttachLookup,
) -> RouterResult {
    let session_selector = &attach_lookup.session_selector;
    match session_selector {
        SessionSelector::SessionId(session_id) => {
            if !attach_lookup.awaited_session_ids.contains(session_id) {
                if !attach_lookup.unread_paths.is_empty() {
                    return build_refused_result(format!(
                        "cannot tell whether session {session_id} is running ({})",
                        format_lookup_gaps(0, &attach_lookup.unread_paths)
                    ));
                }
                return build_session_not_found_result(session_selector);
            }
            match find_unanswered_session_reason(router_sessions, *session_id) {
                Some(unanswered_session_reason) => {
                    build_unanswered_session_result(session_selector, unanswered_session_reason)
                }
                None => build_session_not_found_result(session_selector),
            }
        }
        SessionSelector::SessionName(session_name) => {
            let unanswered_session_count =
                count_unanswered_sessions(router_sessions, attach_lookup);
            if !attach_lookup.unread_paths.is_empty() {
                return build_refused_result(format!(
                    "no session named `{session_name}` answered, and the names of some sessions \
                     are unknown ({})",
                    format_lookup_gaps(unanswered_session_count, &attach_lookup.unread_paths)
                ));
            }
            match unanswered_session_count {
                0 => build_session_not_found_result(session_selector),
                1 => build_refused_result(format!(
                    "No session named `{session_name}` answered. 1 running session did not answer, so its name is unknown."
                )),
                unanswered_session_count => build_refused_result(format!(
                    "No session named `{session_name}` answered. {unanswered_session_count} running sessions did not answer, so their names are unknown."
                )),
            }
        }
    }
}

/// How many sessions `attach_lookup` cannot see the name of: each of its
/// awaited sessions with a reason from [`find_unanswered_session_reason`], and
/// each of its unlisted sessions.
fn count_unanswered_sessions(
    router_sessions: &RouterSessions,
    attach_lookup: &WaitingAttachLookup,
) -> usize {
    attach_lookup
        .awaited_session_ids
        .iter()
        .filter(|session_id| {
            find_unanswered_session_reason(router_sessions, **session_id).is_some()
        })
        .count()
        + attach_lookup.unlisted_session_count
}

/// What a lookup cannot see, as one clause: `1 running session did not
/// answer`, or `3 running sessions did not answer` for `3`, left out at `0`,
/// then each of `unread_paths`, all joined by `; `.
///
/// Example: `2` and an unread `/tmp/koshi/1002` give `2 running sessions did
/// not answer; /tmp/koshi/1002 could not be read: Input/output error (os error
/// 5)`.
fn format_lookup_gaps(unanswered_session_count: usize, unread_paths: &[UnreadPath]) -> String {
    let mut lookup_gap_clauses = Vec::new();
    match unanswered_session_count {
        0 => {}
        1 => lookup_gap_clauses.push("1 running session did not answer".to_string()),
        unanswered_session_count => lookup_gap_clauses.push(format!(
            "{unanswered_session_count} running sessions did not answer"
        )),
    }
    lookup_gap_clauses.extend(unread_paths.iter().map(UnreadPath::to_string));
    lookup_gap_clauses.join("; ")
}

/// Why the advertised session `session_id` is left out of the list, as the
/// text a lookup refusal names: `it did not answer within 5 seconds` while its
/// description has not answered, and the reason recorded in
/// [`RouterSessions::unanswered_reason_by_session_id`] otherwise. `None` for a
/// session that is listed, and for one with no reason recorded, such as one
/// that is gone.
fn find_unanswered_session_reason(
    router_sessions: &RouterSessions,
    session_id: SessionId,
) -> Option<String> {
    if router_sessions.session_registry.contains_key(&session_id) {
        return None;
    }
    if router_sessions
        .description_in_flight_by_session_id
        .contains_key(&session_id)
    {
        return Some(UnansweredSessionReason::NoAnswerInTime.to_string());
    }
    router_sessions
        .unanswered_reason_by_session_id
        .get(&session_id)
        .map(ToString::to_string)
}

/// Answer every attach lookup waiting on the probe of `session_id`, from what
/// [`apply_session_probe`] made of it.
///
/// - `Listening`: [`RouterResult::Found`] with the session's name, and the
///   address and process id its record holds.
/// - `NothingListening` with [`SessionRemoval::Removed`]:
///   [`build_session_not_found_result`].
/// - `NothingListening` with [`SessionRemoval::ReplacingItsImage`]:
///   [`build_unanswered_session_result`] with `it is restarting`.
/// - `NothingListening` with [`SessionRemoval::ProcessStillRunning`]:
///   [`build_unanswered_session_result`] with `process 5000 runs but accepts
///   no connection`.
/// - `NothingListening` with [`SessionRemoval::Rebound`]: a new probe starts,
///   and the lookup waits for it. A probe that cannot start refuses the lookup
///   with `the session could not be checked: <failure>`.
/// - `Unreachable`: `the session could not be reached: <failure>`.
/// - `EndpointFileUnreadable`: [`build_unanswered_session_result`] with the
///   read failure.
/// - `NotListed`: the lookup stops waiting on the probe, and the dispatcher's
///   next turn resolves its selector again.
fn hand_probe_verdict_to_attach_lookups(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    session_id: SessionId,
    session_probe_verdict: &SessionProbeVerdict,
) {
    for mut attach_lookup in std::mem::take(&mut router_sessions.waiting_attach_lookups) {
        if attach_lookup.probed_session_id != Some(session_id) {
            router_sessions.waiting_attach_lookups.push(attach_lookup);
            continue;
        }
        let router_result = match session_probe_verdict {
            SessionProbeVerdict::Listening => {
                let session_record = &router_sessions.session_registry[&session_id];
                RouterResult::Found(SessionAddress {
                    session_id,
                    session_name: session_record.session_name.clone(),
                    socket_address: session_record.socket_address.clone(),
                    process_id: session_record.process_id,
                })
            }
            SessionProbeVerdict::NothingListening(SessionRemoval::Removed) => {
                build_session_not_found_result(&attach_lookup.session_selector)
            }
            SessionProbeVerdict::NothingListening(SessionRemoval::ReplacingItsImage) => {
                build_unanswered_session_result(
                    &attach_lookup.session_selector,
                    UnansweredSessionReason::ReplacingItsImage,
                )
            }
            SessionProbeVerdict::NothingListening(SessionRemoval::ProcessStillRunning {
                process_id,
            }) => build_unanswered_session_result(
                &attach_lookup.session_selector,
                UnansweredSessionReason::ProcessStillRunning {
                    process_id: *process_id,
                },
            ),
            SessionProbeVerdict::Unreachable { connect_error_text } => build_refused_result(
                format!("the session could not be reached: {connect_error_text}"),
            ),
            SessionProbeVerdict::EndpointFileUnreadable {
                endpoint_file_error_text,
            } => build_unanswered_session_result(
                &attach_lookup.session_selector,
                endpoint_file_error_text,
            ),
            SessionProbeVerdict::NothingListening(SessionRemoval::Rebound) => {
                match start_session_probe(
                    runtime_directory,
                    router_sessions,
                    session_id,
                    router_events_sender,
                ) {
                    Ok(()) => {
                        router_sessions.waiting_attach_lookups.push(attach_lookup);
                        continue;
                    }
                    Err(probe_start_error) => build_refused_result(format!(
                        "the session could not be checked: {probe_start_error}"
                    )),
                }
            }
            SessionProbeVerdict::NotListed => {
                attach_lookup.probed_session_id = None;
                router_sessions.waiting_attach_lookups.push(attach_lookup);
                continue;
            }
        };
        let _ = attach_lookup.response_sender.send(router_result);
    }
}

/// Whether a failed description says the session is gone.
///
/// [`CliError::SessionNotFound`] is the only failure that means nothing is
/// listening on the session's socket. Every other failure —
/// [`CliError::IpcUnavailable`] for a settled protocol version outside this
/// build's range, a refusal, or an endpoint file this build cannot read — comes
/// from a session that is still bound and serving.
fn is_session_gone_error(cli_error: &CliError) -> bool {
    matches!(cli_error, CliError::SessionNotFound { .. })
}

/// The router's sessions at startup: an empty list, with every session already
/// running asked to describe itself.
///
/// [`delete_orphan_resume_files`] runs first. Then every advertised session
/// goes through [`start_unlisted_session_descriptions`]: the sessions this user
/// started, and, while `shared_sessions_base_directory` is given, the sessions
/// other local users started, as
/// [`list_foreign_sessions`](ipc_client::list_foreign_sessions) lists them on
/// Linux and macOS. On Windows `shared_sessions_base_directory` is not read.
/// Nothing is waited for: each answer registers its session once it reaches
/// the dispatcher, and a lookup that arrives first waits for it. A session
/// server that outlived an earlier router is registered this way.
fn create_router_sessions(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    router_events_sender: &Sender<RouterEvent>,
) -> RouterSessions {
    delete_orphan_resume_files(runtime_directory);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    #[cfg(unix)]
    let foreign_session_listing = shared_sessions_base_directory
        .map(|shared_sessions_base_directory| {
            ipc_client::list_foreign_sessions(shared_sessions_base_directory, runtime_directory)
        })
        .unwrap_or_default();
    #[cfg(windows)]
    let foreign_session_listing = {
        let _ = shared_sessions_base_directory;
        ForeignSessionListing::default()
    };
    start_unlisted_session_descriptions(
        runtime_directory,
        &mut router_sessions,
        router_events_sender,
        list_own_sessions_or_none(runtime_directory),
        foreign_session_listing,
    );
    router_sessions
}

/// This user's sessions, as [`list_own_sessions`](ipc_client::list_own_sessions)
/// gives them from `runtime_directory`. A runtime directory that cannot be read
/// gives none, and a warning naming it is logged.
fn list_own_sessions_or_none(runtime_directory: &Path) -> Vec<SessionId> {
    match ipc_client::list_own_sessions(runtime_directory) {
        Ok(own_session_ids) => own_session_ids,
        Err(unread_path) => {
            tracing::warn!(%unread_path, "this user's sessions could not be listed");
            Vec::new()
        }
    }
}

/// The sessions other local users started that an attach lookup of
/// `session_selector` asks, from the shared directory under
/// `shared_sessions_base_directory`. Nothing is read while
/// `shared_sessions_base_directory` is `None`, which it is while
/// `allow-other-users` is off. On Windows an attach lookup asks no other
/// user's session, and this is not called.
///
/// - A [`SessionSelector::SessionId`] the list holds reads nothing.
/// - Any other [`SessionSelector::SessionId`] reads the one path
///   [`find_foreign_session_advertisement`](ipc_client::find_foreign_session_advertisement)
///   looks up, and gives that session when it finds it.
/// - A [`SessionSelector::SessionName`] that [`resolve_session_selector`]
///   resolves to a session of this user's reads nothing: that session wins.
/// - Any other [`SessionSelector::SessionName`] gives every session
///   [`list_foreign_sessions`](ipc_client::list_foreign_sessions) lists.
///
/// Example: `koshi join session-<uuid>` for a listed session reads no folder
/// of the shared directory, and `koshi join quiet-lake` with no listed
/// session of that name reads every one, up to the limits
/// [`list_foreign_sessions`](ipc_client::list_foreign_sessions) states.
///
/// # Errors
/// Each [`find_foreign_session_advertisement`](ipc_client::find_foreign_session_advertisement)
/// failure, such as an id that sockets of two users advertise.
#[cfg(unix)]
fn list_foreign_sessions_for_lookup(
    shared_sessions_base_directory: Option<&Path>,
    runtime_directory: &Path,
    session_registry: &SessionRegistry,
    session_selector: &SessionSelector,
) -> Result<ForeignSessionListing, ipc_client::ForeignSessionLookupError> {
    let Some(shared_sessions_base_directory) = shared_sessions_base_directory else {
        return Ok(ForeignSessionListing::default());
    };
    match session_selector {
        SessionSelector::SessionId(session_id) if session_registry.contains_key(session_id) => {
            Ok(ForeignSessionListing::default())
        }
        SessionSelector::SessionId(session_id) => Ok(ForeignSessionListing {
            foreign_sessions: ipc_client::find_foreign_session_advertisement(
                shared_sessions_base_directory,
                runtime_directory,
                *session_id,
                None,
            )?
            .map(|foreign_session_advertisement| (*session_id, foreign_session_advertisement))
            .into_iter()
            .collect(),
            ..ForeignSessionListing::default()
        }),
        SessionSelector::SessionName(_) => {
            match resolve_session_selector(session_registry, session_selector) {
                SessionSelection::ThisUser(_) => Ok(ForeignSessionListing::default()),
                _ => Ok(ipc_client::list_foreign_sessions(
                    shared_sessions_base_directory,
                    runtime_directory,
                )),
            }
        }
    }
}

/// Ask every advertised session the list does not hold to describe itself,
/// and hand back the ids of the advertised sessions found unlisted.
///
/// The sessions are this user's, `own_session_ids`, as
/// [`list_own_sessions`](ipc_client::list_own_sessions) gives them from
/// `runtime_directory`, and the sessions other local users started that
/// `foreign_session_listing` holds. A session id this user advertises is never
/// taken for another user's. A session a starting session server holds is
/// skipped: its ready line registers it.
///
/// Per session of this user's:
///
/// - Its endpoint file is gone while [`is_replacing_its_image`] accepts it:
///   it is not asked, [`UnansweredSessionReason::ReplacingItsImage`] is
///   recorded for it, and it is handed back.
/// - Its endpoint file is gone otherwise: it is skipped and not handed back.
/// - Its endpoint file is the one a koshi 0.1.0 window writes: it is asked
///   through [`start_session_description`], and
///   [`fetch_own_session_description`] removes that file on the thread that
///   asks when the window is closed.
/// - Its endpoint file exists and cannot be read otherwise, such as one
///   written with fields this build does not know: it is not asked, its files
///   stay, and [`UnansweredSessionReason::EndpointFileUnreadable`] is recorded
///   for it.
/// - Otherwise it is asked through [`start_session_description`].
///
/// Every other user's session is asked through [`start_session_description`]
/// at the address the shared directory names, while fewer than
/// [`MAX_OTHER_USER_DESCRIPTIONS_IN_FLIGHT`] descriptions of such sessions
/// run. One found past that is not asked, records
/// [`UnansweredSessionReason::TooManyOtherUserDescriptions`], and is handed
/// back. Each id more than one socket advertises is not asked, records
/// [`UnansweredSessionReason::AdvertisedMoreThanOnce`], and is handed back.
/// While [`unread_path`](ForeignSessionListing::unread_path) names a path the
/// listing could not read, no other user's session is asked, and none is
/// handed back. Example: a listing that stopped at the 257th user folder holds `session-X`
/// at `/tmp/koshi/1002/session-X.sock`, and `session-X` is not asked.
///
/// A recorded reason is dropped first when its session is in none of these
/// places and no waiting attach lookup or remote locate awaits it.
///
/// The walk is over endpoint files and resume files, which exist on every
/// platform: a Windows pipe with no directory entry of its own is found.
fn start_unlisted_session_descriptions(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    own_session_ids: Vec<SessionId>,
    foreign_session_listing: ForeignSessionListing,
) -> BTreeSet<SessionId> {
    let waiting_attach_lookups = &router_sessions.waiting_attach_lookups;
    let waiting_remote_locates = &router_sessions.waiting_remote_locates;
    router_sessions
        .unanswered_reason_by_session_id
        .retain(|session_id, _| {
            own_session_ids.contains(session_id)
                || foreign_session_listing
                    .foreign_sessions
                    .iter()
                    .any(|(foreign_session_id, _)| foreign_session_id == session_id)
                || foreign_session_listing
                    .duplicated_sessions
                    .iter()
                    .any(|duplicated_session| duplicated_session.session_id == *session_id)
                || waiting_attach_lookups
                    .iter()
                    .any(|attach_lookup| attach_lookup.awaited_session_ids.contains(session_id))
                || waiting_remote_locates
                    .iter()
                    .any(|remote_locate| remote_locate.awaited_session_ids.contains(session_id))
        });
    let mut surveyed_session_ids = BTreeSet::new();
    for session_id in own_session_ids {
        if is_session_listed_or_starting(router_sessions, session_id) {
            continue;
        }
        match load_session_endpoint_file(runtime_directory, session_id) {
            Ok(None) if is_replacing_its_image(runtime_directory, session_id) => {
                router_sessions
                    .unanswered_reason_by_session_id
                    .insert(session_id, UnansweredSessionReason::ReplacingItsImage);
            }
            Ok(None) => continue,
            Ok(Some(_)) | Err(IpcError::Koshi010WindowEndpointFile { .. }) => {
                start_session_description(
                    runtime_directory,
                    router_sessions,
                    router_events_sender,
                    session_id,
                    DescribedSessionOrigin::ThisUser,
                );
            }
            Err(endpoint_file_error) => {
                router_sessions.unanswered_reason_by_session_id.insert(
                    session_id,
                    UnansweredSessionReason::EndpointFileUnreadable {
                        endpoint_file_error,
                    },
                );
            }
        }
        surveyed_session_ids.insert(session_id);
    }
    for duplicated_session in foreign_session_listing.duplicated_sessions {
        if is_session_listed_or_starting(router_sessions, duplicated_session.session_id) {
            continue;
        }
        surveyed_session_ids.insert(duplicated_session.session_id);
        router_sessions.unanswered_reason_by_session_id.insert(
            duplicated_session.session_id,
            UnansweredSessionReason::AdvertisedMoreThanOnce { duplicated_session },
        );
    }
    if foreign_session_listing.unread_path.is_some() {
        return surveyed_session_ids;
    }
    for (foreign_session_id, foreign_session_advertisement) in
        foreign_session_listing.foreign_sessions
    {
        if is_session_listed_or_starting(router_sessions, foreign_session_id) {
            continue;
        }
        surveyed_session_ids.insert(foreign_session_id);
        let other_user_description_count = router_sessions
            .description_in_flight_by_session_id
            .values()
            .filter(|description_in_flight| description_in_flight.is_other_user_session)
            .count();
        if other_user_description_count >= MAX_OTHER_USER_DESCRIPTIONS_IN_FLIGHT
            && !router_sessions
                .description_in_flight_by_session_id
                .contains_key(&foreign_session_id)
        {
            router_sessions.unanswered_reason_by_session_id.insert(
                foreign_session_id,
                UnansweredSessionReason::TooManyOtherUserDescriptions,
            );
            continue;
        }
        start_session_description(
            runtime_directory,
            router_sessions,
            router_events_sender,
            foreign_session_id,
            DescribedSessionOrigin::OtherUser {
                socket_address: foreign_session_advertisement.socket_address,
            },
        );
    }
    surveyed_session_ids
}

/// Whether `session_id` is listed, or held by a session server that started
/// and has not reported.
fn is_session_listed_or_starting(router_sessions: &RouterSessions, session_id: SessionId) -> bool {
    router_sessions.session_registry.contains_key(&session_id)
        || router_sessions
            .starting_session_servers
            .iter()
            .any(|starting_session_server| starting_session_server.session_id == session_id)
}

/// Ask `session_id` to describe itself at `described_session_origin`, on a
/// thread of its own, and record the description in
/// [`RouterSessions::description_in_flight_by_session_id`].
///
/// A session already being asked is not asked again. Asking clears the reason
/// recorded for the session. The thread reports through
/// [`fetch_session_description`] as [`RouterEvent::SessionDescribed`], with an
/// answer deadline [`SESSION_DISCOVERY_TIMEOUT_DURATION`] after the session
/// was asked, and sets [`DescriptionInFlight::is_answer_sent`] just before it
/// sends. A thread that cannot start records
/// [`UnansweredSessionReason::DescriptionFailed`] naming the failure.
///
/// Example: a session stopped with `SIGSTOP` is asked once, and that thread
/// ends with [`CliError::SessionAnswerTimedOut`] 5 seconds after the ask.
fn start_session_description(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    session_id: SessionId,
    described_session_origin: DescribedSessionOrigin,
) {
    if router_sessions
        .description_in_flight_by_session_id
        .contains_key(&session_id)
    {
        return;
    }
    router_sessions
        .unanswered_reason_by_session_id
        .remove(&session_id);
    let asked_at = Instant::now();
    let is_other_user_session = matches!(
        described_session_origin,
        DescribedSessionOrigin::OtherUser { .. }
    );
    let is_answer_sent = Arc::new(AtomicBool::new(false));
    let is_thread_answer_sent = Arc::clone(&is_answer_sent);
    let described_runtime_directory = runtime_directory.to_path_buf();
    let description_events_sender = router_events_sender.clone();
    let describing_thread = std::thread::Builder::new()
        .name("koshi-router-discovery".to_string())
        .spawn(move || {
            let session_described = fetch_session_description(
                &described_runtime_directory,
                session_id,
                described_session_origin,
                asked_at + SESSION_DISCOVERY_TIMEOUT_DURATION,
            );
            is_thread_answer_sent.store(true, Ordering::SeqCst);
            let _ = description_events_sender.send(session_described);
        });
    match describing_thread {
        Ok(_) => {
            router_sessions.description_in_flight_by_session_id.insert(
                session_id,
                DescriptionInFlight {
                    asked_at,
                    is_other_user_session,
                    is_answer_sent,
                },
            );
        }
        Err(thread_start_error) => {
            router_sessions.unanswered_reason_by_session_id.insert(
                session_id,
                UnansweredSessionReason::DescriptionFailed {
                    description_error: CliError::Runtime {
                        detail: format!(
                            "the router could not start a thread to ask it: {thread_start_error}"
                        ),
                    },
                },
            );
        }
    }
}

/// Ask `session_id` to describe itself at `described_session_origin`, and
/// build the [`RouterEvent::SessionDescribed`] that reports the answer.
///
/// For a session of this user's, its endpoint file in `runtime_directory` is
/// read first, and the session is asked at the address and with the token it
/// names, as [`fetch_own_session_description`] states. An endpoint file that
/// is gone answers [`CliError::SessionNotFound`], and so does the removed
/// endpoint file of a closed koshi 0.1.0 window. Every other one that cannot
/// be read answers [`CliError::IpcUnavailable`] naming the failure. A refused
/// connect is made again through
/// [`repeat_while_live_session_refuses`], which reads the endpoint file again
/// each time. Another user's session is asked at the address the origin names.
///
/// Every connect and exchange ends by `answer_deadline`, and so does the
/// recheck of a refused connect. An exchange still unfinished then answers
/// [`CliError::SessionAnswerTimedOut`].
fn fetch_session_description(
    runtime_directory: &Path,
    session_id: SessionId,
    described_session_origin: DescribedSessionOrigin,
    answer_deadline: Instant,
) -> RouterEvent {
    let (described_endpoint_file, description_answer) = match &described_session_origin {
        DescribedSessionOrigin::OtherUser { socket_address } => (
            None,
            ipc_client::fetch_foreign_session_overview(session_id, socket_address, answer_deadline),
        ),
        DescribedSessionOrigin::ThisUser => repeat_while_live_session_refuses(
            runtime_directory,
            session_id,
            Some(answer_deadline),
            || fetch_own_session_description(runtime_directory, session_id, answer_deadline),
            |(_, description_answer)| {
                matches!(description_answer, Err(CliError::SessionNotFound { .. }))
            },
        ),
    };
    RouterEvent::SessionDescribed {
        session_id,
        described_session_origin,
        described_endpoint_file,
        description_answer,
    }
}

/// Read the endpoint file of the session `session_id` of this user's in
/// `runtime_directory`, and ask the session at the address and with the token
/// it names, ending the exchange by `answer_deadline`. A session that refuses
/// that token is asked once more, as
/// [`run_session_exchange_with_token_wait`](ipc_client::run_session_exchange_with_token_wait)
/// states. Hands back the endpoint file the last ask used, and the answer. An
/// endpoint file that is gone answers
/// [`CliError::SessionNotFound`]. The endpoint file a koshi 0.1.0 window wrote
/// is removed while
/// [`is_koshi_0_1_0_window_closed`](ipc_client::is_koshi_0_1_0_window_closed)
/// finds that window closed, and answers [`CliError::SessionNotFound`]. Every
/// other endpoint file that cannot be read, an open koshi 0.1.0 window's
/// included, answers [`CliError::IpcUnavailable`] naming the failure.
fn fetch_own_session_description(
    runtime_directory: &Path,
    session_id: SessionId,
    answer_deadline: Instant,
) -> (Option<EndpointFile>, Result<SessionOverview, CliError>) {
    match load_session_endpoint_file(runtime_directory, session_id) {
        Ok(Some(endpoint_file)) => {
            let (described_endpoint_file, description_answer) =
                ipc_client::run_session_exchange_with_token_wait(
                    runtime_directory,
                    session_id,
                    endpoint_file,
                    Some(answer_deadline),
                    |session_endpoint| {
                        ipc_client::fetch_session_overview_from_endpoint(
                            session_endpoint,
                            session_id,
                            Some(answer_deadline),
                        )
                    },
                );
            (Some(described_endpoint_file), description_answer)
        }
        Ok(None) => (
            None,
            Err(CliError::SessionNotFound {
                session_name: session_id.to_string(),
            }),
        ),
        Err(IpcError::Koshi010WindowEndpointFile { .. })
            if ipc_client::is_koshi_0_1_0_window_closed(runtime_directory, session_id) =>
        {
            let _ = std::fs::remove_file(EndpointFile::resolve_endpoint_file_path(
                runtime_directory,
                session_id,
            ));
            (
                None,
                Err(CliError::SessionNotFound {
                    session_name: session_id.to_string(),
                }),
            )
        }
        Err(endpoint_file_error) => (
            None,
            Err(CliError::IpcUnavailable {
                detail: endpoint_file_error.to_string(),
            }),
        ),
    }
}

/// Apply the answer `session_id` gave to its description to the list.
///
/// The session stops counting as asked first. A session the list holds, and
/// one a starting session server holds, change nothing more. The endpoint file
/// of `session_id` in `runtime_directory` is read again next: one that exists
/// and cannot be read records [`UnansweredSessionReason::EndpointFileUnreadable`]
/// and changes nothing else.
///
/// A session another local user started, asked at the address the shared
/// directory names:
///
/// - This user has an endpoint file of that id: nothing changes. This user's
///   session holds the id.
/// - An overview: the session is registered with that overview's name, that
///   address, process id `0`, and no exit watcher.
/// - A failure [`is_session_gone_error`] accepts: nothing changes. Its files
///   belong to that user.
/// - Any other failure records the reason
///   [`build_description_failure_reason`] gives.
///
/// A session of this user's whose endpoint file is gone, whatever its answer,
/// goes through [`apply_session_removal`] expecting no endpoint file, which
/// removes its resume file and socket file. Otherwise, by answer:
///
/// - An overview: the session is registered with that overview's name and the
///   address and process id its endpoint file names now. On Unix, the record
///   has an exit watcher when that process id is in
///   [`RouterSessions::inherited_child_process_ids`]: the thread
///   [`adopt_inherited_children`] started reports its exit. Any other session
///   has none.
/// - A failure [`is_session_gone_error`] accepts: the session goes through
///   [`apply_session_removal`] expecting `described_endpoint_file`, files
///   included.
/// - Any other failure, such as a refused Hello or a protocol version outside
///   this build's range: its files stay, and the reason
///   [`build_description_failure_reason`] gives is recorded.
#[allow(clippy::too_many_arguments)]
fn apply_session_description(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    session_id: SessionId,
    described_session_origin: &DescribedSessionOrigin,
    described_endpoint_file: Option<&EndpointFile>,
    description_answer: Result<SessionOverview, CliError>,
) {
    router_sessions
        .description_in_flight_by_session_id
        .remove(&session_id);
    if is_session_listed_or_starting(router_sessions, session_id) {
        return;
    }
    let current_endpoint_file = match load_session_endpoint_file(runtime_directory, session_id) {
        Ok(current_endpoint_file) => current_endpoint_file,
        Err(endpoint_file_error) => {
            router_sessions.unanswered_reason_by_session_id.insert(
                session_id,
                UnansweredSessionReason::EndpointFileUnreadable {
                    endpoint_file_error,
                },
            );
            return;
        }
    };
    let unanswered_session_reason = match (described_session_origin, current_endpoint_file) {
        (DescribedSessionOrigin::OtherUser { .. }, Some(_)) => return,
        (DescribedSessionOrigin::ThisUser, None) => {
            let Some(unanswered_session_reason) = apply_session_removal(
                runtime_directory,
                router_sessions,
                router_events_sender,
                session_id,
                None,
            ) else {
                return;
            };
            unanswered_session_reason
        }
        (DescribedSessionOrigin::OtherUser { socket_address }, None) => match description_answer {
            Ok(session_overview) => {
                router_sessions.session_registry.insert(
                    session_id,
                    SessionRecord {
                        session_name: session_overview.session.session_name,
                        socket_address: socket_address.clone(),
                        process_id: 0,
                        has_exit_watcher: false,
                        session_start: None,
                    },
                );
                return;
            }
            Err(description_error) if is_session_gone_error(&description_error) => return,
            Err(description_error) => build_description_failure_reason(description_error),
        },
        (DescribedSessionOrigin::ThisUser, Some(current_endpoint_file)) => match description_answer
        {
            Ok(session_overview) => {
                #[cfg(unix)]
                let has_exit_watcher = router_sessions
                    .inherited_child_process_ids
                    .contains(&current_endpoint_file.process_id);
                #[cfg(not(unix))]
                let has_exit_watcher = false;
                router_sessions.session_registry.insert(
                    session_id,
                    SessionRecord {
                        session_name: session_overview.session.session_name,
                        socket_address: current_endpoint_file.socket_address,
                        process_id: current_endpoint_file.process_id,
                        has_exit_watcher,
                        session_start: session_overview.session_start,
                    },
                );
                return;
            }
            Err(description_error) if is_session_gone_error(&description_error) => {
                let Some(unanswered_session_reason) = apply_session_removal(
                    runtime_directory,
                    router_sessions,
                    router_events_sender,
                    session_id,
                    described_endpoint_file,
                ) else {
                    return;
                };
                unanswered_session_reason
            }
            Err(description_error) => build_description_failure_reason(description_error),
        },
    };
    router_sessions
        .unanswered_reason_by_session_id
        .insert(session_id, unanswered_session_reason);
}

/// Remove the session `session_id` of this user's that nothing answered for
/// through [`remove_session_from_registry`], expecting `expected_endpoint_file`
/// on disk, and hand back the reason a session that removal leaves in place
/// records.
///
/// - [`SessionRemoval::Removed`] gives `None`.
/// - [`SessionRemoval::Rebound`] asks the session again through
///   [`start_session_description`], and gives `None`.
/// - [`SessionRemoval::ReplacingItsImage`] gives
///   [`UnansweredSessionReason::ReplacingItsImage`].
/// - [`SessionRemoval::ProcessStillRunning`] gives
///   [`UnansweredSessionReason::ProcessStillRunning`] with its process id.
fn apply_session_removal(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    session_id: SessionId,
    expected_endpoint_file: Option<&EndpointFile>,
) -> Option<UnansweredSessionReason> {
    match remove_session_from_registry(
        runtime_directory,
        &mut router_sessions.session_registry,
        session_id,
        expected_endpoint_file,
    ) {
        SessionRemoval::Removed => None,
        SessionRemoval::Rebound => {
            start_session_description(
                runtime_directory,
                router_sessions,
                router_events_sender,
                session_id,
                DescribedSessionOrigin::ThisUser,
            );
            None
        }
        SessionRemoval::ReplacingItsImage => Some(UnansweredSessionReason::ReplacingItsImage),
        SessionRemoval::ProcessStillRunning { process_id } => {
            Some(UnansweredSessionReason::ProcessStillRunning { process_id })
        }
    }
}

/// The reason a description that failed with `description_error` records:
/// [`UnansweredSessionReason::NoAnswerInTime`] for
/// [`CliError::SessionAnswerTimedOut`],
/// [`UnansweredSessionReason::ReplacingItsImage`] for
/// [`CliError::SessionRestarting`], and
/// [`UnansweredSessionReason::DescriptionFailed`] naming the failure
/// otherwise.
///
/// Example: a session that accepts the connection and never answers gives
/// `it did not answer within 5 seconds`, the same reason a lookup reports
/// while the description still runs.
fn build_description_failure_reason(description_error: CliError) -> UnansweredSessionReason {
    match description_error {
        CliError::SessionAnswerTimedOut => UnansweredSessionReason::NoAnswerInTime,
        CliError::SessionRestarting { .. } => UnansweredSessionReason::ReplacingItsImage,
        description_error => UnansweredSessionReason::DescriptionFailed { description_error },
    }
}

/// The endpoint file of `session_id` in `runtime_directory`, or `Ok(None)` when
/// there is none.
///
/// # Errors
/// Returns the failure of an endpoint file that exists and cannot be read,
/// such as one written with fields this build does not know.
fn load_session_endpoint_file(
    runtime_directory: &Path,
    session_id: SessionId,
) -> Result<Option<EndpointFile>, IpcError> {
    match EndpointFile::load_from_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    )) {
        Ok(endpoint_file) => Ok(Some(endpoint_file)),
        Err(IpcError::EndpointFileMissing { .. }) => Ok(None),
        Err(endpoint_file_error) => Err(endpoint_file_error),
    }
}

/// Start a probe of every listed session whose `has_exit_watcher` is `false`,
/// through [`start_session_probe`]. A session with an exit watcher is not
/// probed. A probe that cannot start is tried again in the next round.
fn start_unwatched_session_probes(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
) {
    let unwatched_session_ids: Vec<SessionId> = router_sessions
        .session_registry
        .iter()
        .filter(|(_, session_record)| !session_record.has_exit_watcher)
        .map(|(session_id, _)| *session_id)
        .collect();
    for session_id in unwatched_session_ids {
        let _ = start_session_probe(
            runtime_directory,
            router_sessions,
            session_id,
            router_events_sender,
        );
    }
}

/// Probe the address of the listed session `session_id` on a thread of its
/// own, through [`probe_session_address`], which reports as
/// [`RouterEvent::SessionProbed`]. The address handed to the thread is the
/// one the session's record holds. A session already being probed starts
/// nothing.
///
/// # Errors
/// Returns the failure of a thread that could not start. Nothing is recorded.
///
/// # Panics
/// Panics when the list does not hold `session_id`.
fn start_session_probe(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    session_id: SessionId,
    router_events_sender: &Sender<RouterEvent>,
) -> std::io::Result<()> {
    if router_sessions.probing_session_ids.contains(&session_id) {
        return Ok(());
    }
    let listed_socket_address = router_sessions.session_registry[&session_id]
        .socket_address
        .clone();
    let probed_runtime_directory = runtime_directory.to_path_buf();
    let probe_events_sender = router_events_sender.clone();
    std::thread::Builder::new()
        .name("koshi-router-probe".to_string())
        .spawn(move || {
            let _ = probe_events_sender.send(probe_session_address(
                &probed_runtime_directory,
                session_id,
                listed_socket_address,
            ));
        })?;
    router_sessions.probing_session_ids.insert(session_id);
    Ok(())
}

/// Probe the session `session_id`, and build the [`RouterEvent::SessionProbed`]
/// that reports what the probe found.
///
/// The probe goes through [`probe_session_address_once`], and a probe that
/// finds nothing listening is made again through
/// [`repeat_while_live_session_refuses`].
fn probe_session_address(
    runtime_directory: &Path,
    session_id: SessionId,
    listed_socket_address: String,
) -> RouterEvent {
    repeat_while_live_session_refuses(
        runtime_directory,
        session_id,
        None,
        || probe_session_address_once(runtime_directory, session_id, &listed_socket_address),
        |session_probed| {
            matches!(
                session_probed,
                RouterEvent::SessionProbed {
                    session_probe_outcome: SessionProbeOutcome::NoListener,
                    ..
                }
            )
        },
    )
}

/// Probe the session `session_id` once, and build the
/// [`RouterEvent::SessionProbed`] that reports what the probe found.
///
/// The endpoint file of `session_id` in `runtime_directory` is read first, and
/// the address it names is probed. With no endpoint file, as for a session
/// another local user started, `listed_socket_address` is probed. The probe
/// opens one connection, sends nothing, and closes it: the session server's
/// serving thread reads end of stream and returns. An endpoint file that
/// exists and cannot be read reports
/// [`SessionProbeOutcome::EndpointFileUnreadable`], and nothing is probed.
fn probe_session_address_once(
    runtime_directory: &Path,
    session_id: SessionId,
    listed_socket_address: &str,
) -> RouterEvent {
    let probed_endpoint_file = match load_session_endpoint_file(runtime_directory, session_id) {
        Ok(probed_endpoint_file) => probed_endpoint_file,
        Err(endpoint_file_error) => {
            return RouterEvent::SessionProbed {
                session_id,
                probed_endpoint_file: None,
                session_probe_outcome: SessionProbeOutcome::EndpointFileUnreadable {
                    endpoint_file_error,
                },
            }
        }
    };
    let probed_socket_address = match &probed_endpoint_file {
        Some(probed_endpoint_file) => probed_endpoint_file.socket_address.clone(),
        None => listed_socket_address.to_string(),
    };
    let session_probe_outcome = match Connection::connect(&probed_socket_address) {
        Ok(_probe_connection) => SessionProbeOutcome::Listening,
        Err(IpcError::NoListener { .. }) => SessionProbeOutcome::NoListener,
        Err(connect_error) => SessionProbeOutcome::Unreachable { connect_error },
    };
    RouterEvent::SessionProbed {
        session_id,
        probed_endpoint_file,
        session_probe_outcome,
    }
}

/// Apply what one probe of `session_id` found to the list, and hand back the
/// verdict the lookups waiting on that probe answer from.
///
/// The session stops counting as probed first. A session the list does not
/// hold gives [`SessionProbeVerdict::NotListed`]. Otherwise, by outcome:
///
/// - Listening: the record takes the address and process id
///   `probed_endpoint_file` names, when there is one.
/// - Nothing listening: the session goes through
///   [`remove_session_from_registry`] expecting `probed_endpoint_file`, and
///   [`SessionProbeVerdict::NothingListening`] carries what that did.
/// - Any other connect failure, and an endpoint file that cannot be read,
///   change nothing.
///
/// Example: a session listed at `/run/user/1000/koshi/session-<uuid>.sock`
/// restarts with `allow-other-users` turned on, and its endpoint file now names
/// `/srv/koshi-shared/1000/session-<uuid>.sock`. A probe that read the old file
/// and found nothing at the old address gives `NothingListening` with
/// [`SessionRemoval::Rebound`], and nothing is removed.
fn apply_session_probe(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    session_id: SessionId,
    probed_endpoint_file: Option<&EndpointFile>,
    session_probe_outcome: SessionProbeOutcome,
) -> SessionProbeVerdict {
    router_sessions.probing_session_ids.remove(&session_id);
    let Some(session_record) = router_sessions.session_registry.get_mut(&session_id) else {
        return SessionProbeVerdict::NotListed;
    };
    match session_probe_outcome {
        SessionProbeOutcome::Listening => {
            if let Some(probed_endpoint_file) = probed_endpoint_file {
                session_record
                    .socket_address
                    .clone_from(&probed_endpoint_file.socket_address);
                session_record.process_id = probed_endpoint_file.process_id;
            }
            SessionProbeVerdict::Listening
        }
        SessionProbeOutcome::Unreachable { connect_error } => SessionProbeVerdict::Unreachable {
            connect_error_text: connect_error.to_string(),
        },
        SessionProbeOutcome::EndpointFileUnreadable {
            endpoint_file_error,
        } => SessionProbeVerdict::EndpointFileUnreadable {
            endpoint_file_error_text: endpoint_file_error.to_string(),
        },
        SessionProbeOutcome::NoListener => {
            SessionProbeVerdict::NothingListening(remove_session_from_registry(
                runtime_directory,
                &mut router_sessions.session_registry,
                session_id,
                probed_endpoint_file,
            ))
        }
    }
}

/// True when a listed session, or a session server started and not yet
/// reported, already carries `candidate_session_name` as its name.
fn is_session_name_taken(router_sessions: &RouterSessions, candidate_session_name: &str) -> bool {
    router_sessions
        .session_registry
        .values()
        .any(|session_record| session_record.session_name == candidate_session_name)
        || router_sessions
            .starting_session_servers
            .iter()
            .any(|starting_session_server| {
                starting_session_server.session_name == candidate_session_name
            })
}

/// Which listed session `session_selector` names.
///
/// A [`SessionSelector::SessionId`] names that session. A
/// [`SessionSelector::SessionName`] names every session whose name matches in
/// full. Among the sessions named, a session of this user's wins, by the rule
/// [`is_session_of_this_user`] states, and the lowest id wins among several of
/// them. With no session of this user's named, one session another local user
/// started is [`SessionSelection::OtherUser`], and several are
/// [`SessionSelection::AmbiguousName`].
///
/// Example: this user's `S-quiet-lake` and another user's `S-quiet-lake` are
/// both listed. The name gives [`SessionSelection::ThisUser`] with this user's
/// session id.
fn resolve_session_selector(
    session_registry: &SessionRegistry,
    session_selector: &SessionSelector,
) -> SessionSelection {
    let mut this_user_session_ids = Vec::new();
    let mut other_user_session_ids = Vec::new();
    for (session_id, session_record) in session_registry {
        let is_named = match session_selector {
            SessionSelector::SessionId(selected_session_id) => session_id == selected_session_id,
            SessionSelector::SessionName(session_name) => {
                session_record.session_name == *session_name
            }
        };
        if !is_named {
            continue;
        }
        if is_session_of_this_user(session_record) {
            this_user_session_ids.push(*session_id);
        } else {
            other_user_session_ids.push(*session_id);
        }
    }
    if let Some(session_id) = this_user_session_ids.into_iter().min() {
        return SessionSelection::ThisUser(session_id);
    }
    other_user_session_ids.sort();
    match other_user_session_ids.as_slice() {
        [] => SessionSelection::NotListed,
        [session_id] => SessionSelection::OtherUser(*session_id),
        _ => SessionSelection::AmbiguousName {
            session_ids: other_user_session_ids,
        },
    }
}

/// Drop one session that nothing answered for from the list, and remove every
/// file it left through [`delete_session_files`], once nothing says it is
/// still there. `expected_endpoint_file` is the endpoint file the caller read
/// before it found nothing listening, or `None` when there was none.
///
/// Nothing changes, checked in this order:
///
/// 1. A session that is replacing its own process image gives
///    [`SessionRemoval::ReplacingItsImage`]. Its socket is unbound for that
///    moment, and its new image rebinds the socket and rewrites the endpoint
///    file. Past that window its resume file goes with the rest.
/// 2. The endpoint file is read again. One that cannot be read, or that holds
///    anything but `expected_endpoint_file`, gives
///    [`SessionRemoval::Rebound`]. Example: a new image wrote a new connection
///    token after the caller read the old file.
/// 3. A process [`is_refusal_from_live_session`] accepts gives
///    [`SessionRemoval::ProcessStillRunning`]. Example: on macOS a session at
///    process `5000` with a full listen queue refuses a connect, and stays
///    listed.
///
/// Otherwise the session is removed, and this gives [`SessionRemoval::Removed`].
fn remove_session_from_registry(
    runtime_directory: &Path,
    session_registry: &mut SessionRegistry,
    session_id: SessionId,
    expected_endpoint_file: Option<&EndpointFile>,
) -> SessionRemoval {
    if is_replacing_its_image(runtime_directory, session_id) {
        return SessionRemoval::ReplacingItsImage;
    }
    let Ok(current_endpoint_file) = load_session_endpoint_file(runtime_directory, session_id)
    else {
        return SessionRemoval::Rebound;
    };
    if current_endpoint_file.as_ref() != expected_endpoint_file {
        return SessionRemoval::Rebound;
    }
    if let Some(current_endpoint_file) = &current_endpoint_file {
        let endpoint_path = EndpointFile::resolve_endpoint_file_path(runtime_directory, session_id);
        if is_refusal_from_live_session(&endpoint_path, current_endpoint_file.process_id) {
            return SessionRemoval::ProcessStillRunning {
                process_id: current_endpoint_file.process_id,
            };
        }
    }
    delete_session_files(
        runtime_directory,
        session_registry,
        session_id,
        current_endpoint_file.as_ref(),
    );
    SessionRemoval::Removed
}

/// Drop `session_id` from the list and remove every file it left, with no
/// check: its program file, its endpoint file, its resume file, its folder of
/// stand-in viewer tools with every link in it, its old-name clipboard link,
/// and on Unix its socket file
/// in `runtime_directory`. Those five paths come from the id: an entry that was
/// never in the list is cleaned the same way.
///
/// What the session advertised in the shared directory goes through
/// [`delete_shared_session_advertisement`], from the socket address
/// `advertised_endpoint_file` names. A session another local user started has
/// no endpoint file here: nothing of that user's is removed.
fn delete_session_files(
    runtime_directory: &Path,
    session_registry: &mut SessionRegistry,
    session_id: SessionId,
    advertised_endpoint_file: Option<&EndpointFile>,
) {
    session_registry.remove(&session_id);
    let _ = std::fs::remove_file(ServerProgramFile::resolve_session_program_file_path(
        runtime_directory,
        session_id,
    ));
    let _ = std::fs::remove_file(EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    ));
    let _ = std::fs::remove_file(resolve_resume_file_path(runtime_directory, session_id));
    remove_viewer_tool_directories(runtime_directory, session_id);
    delete_socket_file(&compute_socket_address(runtime_directory, session_id));
    if let Some(advertised_endpoint_file) = advertised_endpoint_file {
        delete_shared_session_advertisement(session_id, &advertised_endpoint_file.socket_address);
    }
}

/// The Unix process id for `process_id`, or `None` for `0` and for a value
/// past the range of `pid_t`. Example: `5000` gives `Some(5000)`, and
/// `4294967295` gives `None`.
#[cfg(unix)]
fn convert_to_unix_process_id(process_id: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(process_id)
        .ok()
        .filter(|unix_process_id| *unix_process_id > 0)
}

/// Remove what the session `session_id` of this user's advertised in the
/// shared directory, given the socket address its endpoint file named.
///
/// The socket file at `advertised_socket_address` is removed when its file
/// name is `session-<uuid>.sock` for `session_id`, such as
/// `/tmp/koshi/1000/session-<uuid>.sock`. A file of any other name is left
/// alone. On Windows the address is a pipe name, and nothing is removed.
fn delete_shared_session_advertisement(session_id: SessionId, advertised_socket_address: &str) {
    let advertised_socket_file_name = format!("{session_id}.sock");
    if Path::new(advertised_socket_address)
        .file_name()
        .is_some_and(|socket_file_name| socket_file_name == advertised_socket_file_name.as_str())
    {
        delete_socket_file(advertised_socket_address);
    }
}

/// Remove every resume file in `runtime_directory` that has no endpoint file
/// beside it and is older than
/// [`RESTART_WINDOW_DURATION`](koshi_ipc::endpoint::RESTART_WINDOW_DURATION).
///
/// A swap that never reached its new image leaves the file behind with no
/// endpoint file beside it: the walk over endpoint files does not see it. That
/// happens when the new image is killed before it reads the file, and when the
/// machine loses power mid-swap. A new image that starts removes the file on
/// every way out.
///
/// A file younger than the window belongs to a swap that is still in flight. A
/// file with an endpoint file beside it, readable or not, and a file whose
/// endpoint file cannot be looked up, are left in place. A runtime directory
/// that cannot be read removes nothing.
fn delete_orphan_resume_files(runtime_directory: &Path) {
    let Ok(resumable_session_ids) = ipc_client::list_sessions_with_resume_files(runtime_directory)
    else {
        return;
    };
    for session_id in resumable_session_ids {
        let endpoint_file_lookup = std::fs::symlink_metadata(
            EndpointFile::resolve_endpoint_file_path(runtime_directory, session_id),
        );
        let has_endpoint_file = !matches!(
            &endpoint_file_lookup,
            Err(lookup_error) if lookup_error.kind() == std::io::ErrorKind::NotFound
        );
        if has_endpoint_file || is_replacing_its_image(runtime_directory, session_id) {
            continue;
        }
        let _ = std::fs::remove_file(resolve_resume_file_path(runtime_directory, session_id));
    }
}

/// Build the command that starts one session server: its identity on the
/// command line, its output piped back for the ready report, the directory its
/// first shell opens in, and its environment. Its standard input reads nothing.
///
/// `is_other_user_access_allowed` `Some(true)` adds [`ALLOW_OTHER_USERS_FLAG`]; any other
/// value leaves the session to its own `koshi.kdl`.
///
/// On Windows the server runs with the `CREATE_NO_WINDOW` creation flag: its
/// console has no window on screen.
fn build_session_server_command(
    runtime_directory: &Path,
    session_id: SessionId,
    session_name: &str,
    profile: Option<&str>,
    working_directory: Option<&Path>,
    is_other_user_access_allowed: Option<bool>,
    environment: SessionEnvironment,
) -> std::io::Result<std::process::Command> {
    let mut session_server_command =
        std::process::Command::new(koshi_host::program_path::resolve_program_path()?);
    if let SessionEnvironment::Variables(variables) = environment {
        session_server_command.env_clear().envs(variables);
    }
    session_server_command
        .arg(SESSION_SERVER_SUBCOMMAND)
        .arg(session_id.to_string())
        .arg(session_name)
        .arg(RUNTIME_DIRECTORY_FLAG)
        .arg(runtime_directory);
    if let Some(profile) = profile {
        session_server_command.arg(format!("{PROFILE_FLAG}={profile}"));
    }
    if is_other_user_access_allowed == Some(true) {
        session_server_command.arg(ALLOW_OTHER_USERS_FLAG);
    }
    if let Some(working_directory) = working_directory {
        session_server_command.current_dir(working_directory);
    }
    koshi_host::open_file_limit::restore_open_file_limit_in_child(&mut session_server_command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        session_server_command.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(session_server_command)
}

/// The line a freshly spawned session server printed, or the refusal to answer
/// with.
///
/// `None` is a session server that printed nothing readable before the wait
/// ran out. A report naming another control-plane protocol version is refused
/// with a sentence naming both versions and ending `run: koshi
/// restart-servers`.
fn validate_session_server_ready(
    ready_report: Option<SessionServerReady>,
) -> Result<SessionServerReady, String> {
    let Some(ready_report) = ready_report else {
        return Err("the session did not report a bound socket".to_string());
    };
    if ready_report.protocol_version != ROUTER_PROTOCOL_VERSION {
        return Err(format!(
            "The koshi binary on disk speaks control-plane protocol version {} and this running router speaks {ROUTER_PROTOCOL_VERSION}, so they are different builds. Run: koshi restart-servers",
            ready_report.protocol_version
        ));
    }
    Ok(ready_report)
}

/// Watch one session server until it exits, then report the exit as
/// [`RouterEvent::ChildExited`].
///
/// Returns whether the thread started. A session whose thread could not start
/// has no exit watcher: [`start_unwatched_session_probes`] probes it, and on
/// Unix [`reap_unwaited_children`] reaps its process once it has exited.
fn start_session_reaper_thread(
    mut child_process: Child,
    session_id: SessionId,
    router_events_sender: Sender<RouterEvent>,
) -> bool {
    std::thread::Builder::new()
        .name("koshi-router-child".to_string())
        .spawn(move || {
            let _ = child_process.wait();
            let _ = router_events_sender.send(RouterEvent::ChildExited(session_id));
        })
        .is_ok()
}

/// Wait on every child in `child_process_ids`, each on a thread of its own
/// that reaps the child once it has exited and then sends
/// [`RouterEvent::ChildProcessReaped`] with its process id.
///
/// `child_process_ids` are the children an earlier image of this process
/// started, as [`process::list_child_process_ids`] lists them before this
/// image starts any. A child whose thread starts goes into
/// [`RouterSessions::inherited_child_process_ids`]. A child whose thread
/// cannot start goes into [`RouterSessions::unwaited_child_process_ids`]. An
/// id that [`convert_to_unix_process_id`] gives `None` for, such as `0`, is
/// skipped.
///
/// Before → after: the earlier image started a session server at process
/// `5000`, and that session ended while this image started, after it removed
/// its endpoint file → process `5000` is reaped once it exits, and no zombie
/// stays.
#[cfg(unix)]
fn adopt_inherited_children(
    child_process_ids: Vec<u32>,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
) {
    for child_process_id in child_process_ids {
        let Some(unix_process_id) = convert_to_unix_process_id(child_process_id) else {
            continue;
        };
        let exit_events_sender = router_events_sender.clone();
        let waiter_spawn_result = std::thread::Builder::new()
            .name("koshi-router-inherited-child".to_string())
            .spawn(move || {
                process::wait_for_child_exit(unix_process_id);
                let _ = exit_events_sender.send(RouterEvent::ChildProcessReaped {
                    process_id: child_process_id,
                });
            });
        match waiter_spawn_result {
            Ok(_) => {
                router_sessions
                    .inherited_child_process_ids
                    .insert(child_process_id);
            }
            Err(thread_spawn_error) => {
                tracing::warn!(
                    %thread_spawn_error,
                    process_id = child_process_id,
                    "no thread waits on an inherited child; it is reaped at a liveness check after it exits"
                );
                router_sessions
                    .unwaited_child_process_ids
                    .insert(child_process_id);
            }
        }
    }
}

/// Reap every exited child in `unwaited_child_process_ids` through `waitpid`
/// with `WNOHANG`. A child that still runs stays in the set. A child that is
/// reaped, an id that names no child of this process (`ECHILD`), and an id
/// that [`convert_to_unix_process_id`] gives `None` for leave the set. A
/// `waitpid` that a signal interrupts is made again.
///
/// # Errors
/// A [`ChildReapError`] for the first `waitpid` that fails with any other
/// error. That child, and every child not yet checked, stay in the set.
///
/// Before → after: `{5000, 5001}`, where `5000` has exited and `5001` runs →
/// `5000` is reaped, and the set is `{5001}`.
#[cfg(unix)]
fn reap_unwaited_children(
    unwaited_child_process_ids: &mut BTreeSet<u32>,
) -> Result<(), ChildReapError> {
    let mut child_reap_error = None;
    unwaited_child_process_ids.retain(|child_process_id| {
        if child_reap_error.is_some() {
            return true;
        }
        let Some(unix_process_id) = convert_to_unix_process_id(*child_process_id) else {
            return false;
        };
        loop {
            let mut process_wait_status = 0;
            // SAFETY: `waitpid` writes only to `process_wait_status`, which
            // lives for the call. `WNOHANG` returns at once.
            let waited_process_id =
                unsafe { libc::waitpid(unix_process_id, &mut process_wait_status, libc::WNOHANG) };
            if waited_process_id == 0 {
                return true;
            }
            if waited_process_id > 0 {
                return false;
            }
            let wait_error_code = std::io::Error::last_os_error()
                .raw_os_error()
                .expect("an error from `last_os_error` carries its OS error code");
            match wait_error_code {
                libc::EINTR => continue,
                libc::ECHILD => return false,
                _ => {
                    child_reap_error = Some(ChildReapError {
                        process_id: *child_process_id,
                        wait_error_code,
                    });
                    return true;
                }
            }
        }
    });
    child_reap_error.map_or(Ok(()), Err)
}

/// Read the one ready line a session server prints. End of stream or a line
/// that is not a readable report is `None`.
fn read_session_server_ready_line(
    session_server_stdout: ChildStdout,
) -> Option<SessionServerReady> {
    let mut ready_line = String::new();
    BufReader::new(session_server_stdout)
        .read_line(&mut ready_line)
        .ok()?;
    serde_json::from_str(&ready_line).ok()
}

/// Kill a child that never became a session, and wait for it to exit.
fn terminate_child_process(child_process: &mut Child) {
    let _ = child_process.kill();
    let _ = child_process.wait();
}

/// A refusal carrying `refusal_message`, under
/// [`IpcErrorCode::RequestFailed`].
///
/// Every refusal of a request the router read takes this code except a session
/// it does not have, which goes through [`build_session_not_found_result`].
pub(crate) fn build_refused_result(refusal_message: String) -> RouterResult {
    RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: refusal_message,
    })
}

/// A refusal for a selector naming a session the router does not have, under
/// [`IpcErrorCode::NotFound`].
///
/// The message names the selector. A [`SessionSelector::SessionId`] gives
/// `no session session-<uuid> is running`, and a [`SessionSelector::SessionName`] of
/// `quiet-lake` gives ``no session named `quiet-lake` is running``.
fn build_session_not_found_result(session_selector: &SessionSelector) -> RouterResult {
    RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::NotFound,
        message: match session_selector {
            SessionSelector::SessionId(session_id) => format!("no session {session_id} is running"),
            SessionSelector::SessionName(session_name) => {
                format!("no session named `{session_name}` is running")
            }
        },
    })
}

/// A refusal for a name that several sessions other local users started carry,
/// through [`build_refused_result`]. The message lists their ids in the order
/// given: `2 sessions other local users started carry this name:
/// session-<uuid>, session-<uuid>. Attach by session id.`.
fn build_ambiguous_name_result(session_ids: &[SessionId]) -> RouterResult {
    let session_id_list = session_ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<String>>()
        .join(", ");
    build_refused_result(format!(
        "{} sessions other local users started carry this name: {session_id_list}. Attach by session id.",
        session_ids.len()
    ))
}

/// A refusal for a selector naming a session that is still running and did
/// not answer, through [`build_refused_result`].
///
/// The message names the selector and `unanswered_session_reason`. A
/// [`SessionSelector::SessionId`] gives `session session-<uuid> is running but
/// did not answer: it is restarting`, and a [`SessionSelector::SessionName`]
/// of `quiet-lake` gives ``session named `quiet-lake` is running but did not
/// answer: it is restarting``.
fn build_unanswered_session_result(
    session_selector: &SessionSelector,
    unanswered_session_reason: impl fmt::Display,
) -> RouterResult {
    build_refused_result(match session_selector {
        SessionSelector::SessionId(session_id) => {
            format!(
                "session {session_id} is running but did not answer: {unanswered_session_reason}"
            )
        }
        SessionSelector::SessionName(session_name) => format!(
            "session named `{session_name}` is running but did not answer: \
             {unanswered_session_reason}"
        ),
    })
}
