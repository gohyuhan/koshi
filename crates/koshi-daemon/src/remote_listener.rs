//! The TLS port this machine serves remote clients on.
//!
//! One port per machine, opened by the router. A remote client opens a TLS
//! stream, presents the secret from a grant, and then either lists the
//! sessions that secret reaches or attaches to one. The router keeps the
//! connection: it opens its own local connection to the session server,
//! presents that session's endpoint token on the client's behalf, and carries
//! the bytes both ways without reading them.
//!
//! The dispatcher answers three questions per connection: what a secret
//! reaches, which sessions a scope reaches, and where one named session
//! listens. Carrying a connection's traffic never reaches the dispatcher.
//!
//! An admitted secret registers the connection with the router, and it stays
//! registered until this listener reports it ended. A revoke shuts a
//! registered connection's socket, attached or not. The router holds at most
//! [`MAX_LIVE_REMOTE_CONNECTION_COUNT`](crate::router::MAX_LIVE_REMOTE_CONNECTION_COUNT)
//! registrations. A caller that would be admitted over that count is refused with
//! [`CONNECTION_LIMIT_MESSAGE`](koshi_ipc::remote_wire::CONNECTION_LIMIT_MESSAGE).
//!
//! The TLS handshake, the frame the caller opens with, and the refusal naming
//! both version ranges finish inside `ADMISSION_WINDOW_DURATION`, counted from
//! the moment the connection's thread starts. Each single read and write inside
//! them is given the time left on that deadline when it starts. Every other
//! refusal replaces that deadline with `REFUSAL_WINDOW_DURATION`. Once the
//! secret is admitted both halves lose their deadline. Each socket read and
//! write then waits at most `ADMITTED_FRAME_TIMEOUT_DURATION`, the Welcome
//! included. Once a bridge carries the connection, each socket write, and each
//! socket read after the client's first byte through the bridge, waits at most
//! the Attach's `link_timeout_ms`. A socket read before that byte waits at most
//! the larger of the two. An Attach that names no `link_timeout_ms` gives the
//! bridge no limit. A read or write that waits longer ends the connection, and
//! its registration with it. Example: with a `link_timeout_ms` of `30000`, a
//! paste that takes two minutes to arrive keeps the connection while each
//! socket read gets a byte inside 30 seconds.
//!
//! A device that has an invite code and no grant opens with
//! [`RedeemInvite`](koshi_ipc::remote_wire::RemoteClientFrame::RedeemInvite).
//! The dispatcher turns the invite into a grant, or gives the reason it does
//! not, and the connection closes after that one answer. The connection is
//! never registered.
//!
//! A Tailscale device that an invite names, and that has no code, opens with
//! [`CollectInvite`](koshi_ipc::remote_wire::RemoteClientFrame::CollectInvite).
//! The connection's thread asks the Tailscale of this machine which device holds
//! the address the connection comes from, and only while an invite for a
//! Tailscale device is in the store. That device gets the code of its invite, or
//! the reason it gets none, and the connection closes. The connection is never
//! registered.
//!
//! Every refusal closes the connection. An admitted caller whose attach
//! arrives while the router is about to restart into a new build is refused
//! with [`ROUTER_RESTARTING_MESSAGE`](koshi_ipc::router::ROUTER_RESTARTING_MESSAGE),
//! whatever its selector names. A caller that opens a transfer, forward or file
//! service connection at that time, and that would be admitted, gets the same
//! refusal. An admitted caller whose attach names a
//! session its secret reaches, and that session cannot be opened, is refused
//! with [`SESSION_NOT_ANSWERING_MESSAGE`](koshi_ipc::remote_wire::SESSION_NOT_ANSWERING_MESSAGE).
//! A caller that opens with the Hello of koshi 0.3.0 or 0.4.0 gets the
//! refusal naming both version ranges, and no secret is read from it. An
//! invite that gives no grant is answered with
//! [`InviteRefused`](koshi_ipc::remote_wire::RemoteServerFrame::InviteRefused),
//! and a Tailscale device that gets no code with
//! [`CollectRefused`](koshi_ipc::remote_wire::RemoteServerFrame::CollectRefused).
//! A caller whose secret could not be checked, whatever that secret is, and a
//! caller that would be admitted and whose connection could not be served, are
//! refused with
//! [`CONNECTION_NOT_SERVED_MESSAGE`](koshi_ipc::remote_wire::CONNECTION_NOT_SERVED_MESSAGE).
//! Every other refusal but the one naming both version ranges is
//! [`REMOTE_REFUSED`](koshi_ipc::remote_wire::REMOTE_REFUSED). The refusal
//! of a secret also carries the remote protocol version settled from the
//! Hello. A wrong secret, a revoked secret, and an expired secret produce the
//! same bytes and the same work. A session that does not exist, a session the
//! secret holds no grant for, and a session another local user started also
//! produce the same bytes and the same work: no caller-supplied name
//! reaches a socket connect, a wait, or a file until the admitted scope has
//! been proven to cover it. Order is `admit_remote_token` → the wait for every
//! unlisted session of this user's to describe itself, whatever the selector
//! names → `resolve_session_selector`, which must name a session of this
//! user's → `is_allowed_for_session` → open.
//!
//! A [`Request`](koshi_ipc::remote_wire::RemoteClientFrame::Request) runs on the
//! connection's own thread, over the sessions the admitted scope covers, and its
//! answer names no other session. A restart of the router that is due waits
//! until the request ends.
//!
//! This listener carries the remote frames and then one session server's own
//! bytes. No path from it reaches the router's control plane, so
//! `koshi invite` is unreachable over a remote connection. A client counts as
//! remote when this listener accepted it: the router marks the Hello it sends
//! the session server on that client's behalf, and puts the identity of the
//! caller's grant in it. The session reads both only from a Hello that
//! presented its token, so neither a remote caller nor another user of this
//! machine sets them.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};
use serde::Deserialize;

use koshi_core::constant::MIN_LINK_TIMEOUT_MS;
use koshi_core::ids::SessionId;
use koshi_core::session_start::SessionStartId;
use koshi_host::tailscale_status::read_tailscale_status;
use koshi_ipc::endpoint::{is_replacing_its_image, EndpointFile};
use koshi_ipc::forward_listen::{StoppableTcpListener, TcpAcceptStop};
use koshi_ipc::forward_stream::{
    ForwardControlAnswer, ForwardControlAskRequest, ForwardLinkEndReason, ForwardRegisterRefusal,
    ForwardStreamEngine,
};
use koshi_ipc::invite_code::InviteCode;
use koshi_ipc::protocol::{
    compute_agreed_protocol_version, ConnectionToken, IpcRequest, IpcRequestKind, RemoteCaller,
};
use koshi_ipc::remote_invites::{CollectRefusal, InviteRedeemRequest, InviteRefusal};
use koshi_ipc::remote_state::CertificateFile;
use koshi_ipc::remote_tokens::{is_token_hash_text, TokenScope};
use koshi_ipc::remote_wire::{
    format_version_refusal, AccessTerm, ForwardCredential, ForwardReturn, RemoteClientFrame,
    RemoteRequest, RemoteRequestAnswer, RemoteServerFrame, RemoteSessionListing,
    CONNECTION_LIMIT_MESSAGE, CONNECTION_NOT_SERVED_MESSAGE, GRANT_CONNECTION_LIMIT_MESSAGE,
    MAX_ADMISSION_COUNT, MAX_LIVE_TRANSFER_CONNECTION_COUNT, MAX_UNADMITTED_ATTEMPT_COUNT,
    MAX_VERSION_REFUSAL_COUNT, MIN_REMOTE_PROTOCOL_VERSION, RATE_WINDOW_DURATION,
    REMOTE_HELLO_MAX_BYTE_COUNT, REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
    SESSION_NOT_ANSWERING_MESSAGE,
};
use koshi_ipc::router::{RemotePort, SessionSelector, ROUTER_RESTARTING_MESSAGE};
use koshi_ipc::tls::{self, TlsReader, TlsWriter};
use koshi_ipc::transport::{
    is_peer_gone_error, Connection, Deadlined, RawReader, RawWriter, ReadCloser,
    CONNECT_WAIT_DURATION, MAX_FRAME_BYTE_COUNT,
};
use koshi_link::ipc_client::RESTART_POLL_INTERVAL_DURATION;
use koshi_observability::repeated_warning::WarningRateLimiter;
use koshi_runtime::executable_watch::ExecutableWatch;

use crate::file_service::write::CommitPermit;
use crate::remote_request::{run_remote_request, RemoteRequestCaller};
use crate::router::{check_router_executable_file, RouterEvent, StartWaiter};
use crate::tailscale_invite::{build_collected_invite_code, find_calling_node_id};

/// How long the connection's thread spends on the TLS handshake, on reading
/// the frame the caller opens with, and on writing every refusal it answers
/// before admission, counted from the moment that thread starts: 10 s. A
/// caller that is not admitted holds its thread and its admission place for no
/// longer than this.
const ADMISSION_WINDOW_DURATION: Duration = Duration::from_secs(10);

/// How many counted addresses ([`compute_counted_address`]) the attempt table
/// counts at once.
const MAX_RATE_TABLE_ENTRY_COUNT: usize = 1024;

/// How long the accept loop pauses after a failed accept before trying again.
const ACCEPT_RETRY_DELAY_DURATION: Duration = Duration::from_millis(100);

/// How long a refusal has to reach the caller it answers, counted from the
/// write. A refusal written before admission is cut short at the admission
/// deadline instead.
const REFUSAL_WINDOW_DURATION: Duration = Duration::from_secs(10);

/// How long one socket read or write on an admitted connection waits before a
/// bridge carries it: 20 s. A read that gets no byte, or a write that takes no
/// byte, for that long ends the connection. A socket read through a bridge
/// before the client's first byte there waits at least this long.
const ADMITTED_FRAME_TIMEOUT_DURATION: Duration = Duration::from_secs(20);

/// When a refusal written inside the admission window must be on the socket:
/// [`REFUSAL_WINDOW_DURATION`] from now, or `admission_deadline`, whichever comes first.
fn compute_refusal_deadline(admission_deadline: Instant) -> Instant {
    admission_deadline.min(Instant::now() + REFUSAL_WINDOW_DURATION)
}

/// One question a connection thread puts to the router's dispatcher.
pub(crate) enum AdmissionAsk {
    /// What a presented secret reaches. A secret that reaches something
    /// registers this connection with the router.
    Admit {
        /// The secret the caller presented.
        connection_token: ConnectionToken,
        /// The connection's socket. A revoke shuts it.
        remote_connection_stream: TcpStream,
        /// Where the answer goes.
        response_sender: Sender<Result<RemoteConnectionAdmission, AdmissionRefusal>>,
    },
    /// Whether a presented secret reaches a grant. Nothing registers, and no
    /// use of the secret is recorded.
    CheckSecret {
        /// The secret the caller presented.
        connection_token: ConnectionToken,
        /// Where the answer goes.
        response_sender: Sender<bool>,
    },
    /// List the sessions an admitted scope reaches.
    ListRows {
        /// How far the admitting grant reaches.
        scope: TokenScope,
        /// Where the answer goes.
        response_sender: Sender<RemoteSessionListing>,
    },
    /// Which session a selector names, when this connection still stands and
    /// the admitted scope covers it. A located session registers the
    /// connection as an attach, which mints its transfer ticket, or as a
    /// transfer connection, as `locate_purpose` names.
    Locate {
        /// How far the admitting grant reaches.
        scope: TokenScope,
        /// The number this connection is registered under.
        remote_connection_id: u64,
        /// The session the caller named.
        session_selector: SessionSelector,
        /// Whether the caller sent an `Attach` or an `OpenTransfer`.
        locate_purpose: RemoteLocatePurpose,
        /// The frame's `link_timeout_ms`. An attach keeps it for the
        /// transfer connections its ticket opens.
        link_timeout_ms: Option<u32>,
        /// Where the answer goes: how to open the session, or why the frame
        /// is refused.
        response_sender: Sender<Result<RemoteSessionOpening, LocateRefusal>>,
    },
    /// Start a session for one [`RemoteRequest::StartSession`] of an admitted
    /// connection.
    StartSession {
        /// The number this connection is registered under.
        remote_connection_id: u64,
        /// The id the viewer made for this start.
        session_start_id: SessionStartId,
        /// The `--profile` name the session opens.
        profile: Option<String>,
        /// Whether the request is sent again.
        is_sent_again: bool,
        /// Where the answer goes: the session, why none started, or why the
        /// frame is refused.
        start_waiter: StartWaiter,
    },
    /// Start one [`RemoteClientFrame::Request`] of an admitted connection.
    StartRequest {
        /// The number this connection is registered under.
        remote_connection_id: u64,
        /// Where the answer goes: what the request needs to run, or why it is
        /// refused.
        response_sender: Sender<Result<RemoteRequestAdmission, LocateRefusal>>,
    },
    /// What a presented transfer ticket reaches. A ticket of a live attach
    /// registers this connection with the router as a transfer connection of
    /// that attach's grant.
    AdmitTransfer {
        /// The ticket the caller presented.
        transfer_ticket: ConnectionToken,
        /// The connection's socket. A revoke, and the end of the attach that
        /// minted the ticket, shut it.
        remote_connection_stream: TcpStream,
        /// Where the answer goes.
        response_sender: Sender<Result<TransferAdmission, AdmissionRefusal>>,
    },
    /// What a presented forward credential reaches. A credential that
    /// reaches a whole-machine grant registers this connection with the
    /// router as a forward connection of that grant.
    AdmitForward {
        /// What admits the connection.
        forward_credential: ForwardCredential,
        /// Present when the client returns after a dropped link.
        forward_return: Option<ForwardReturn>,
        /// The connection's socket. A revoke shuts it.
        remote_connection_stream: TcpStream,
        /// Where the answer goes.
        response_sender: Sender<Result<ForwardAdmission, AdmissionRefusal>>,
    },
    /// What a presented file service secret reaches. A secret that reaches
    /// a whole-machine grant registers this connection with the router as
    /// a file service connection of that grant.
    AdmitFileService {
        /// The secret the caller presented.
        connection_token: ConnectionToken,
        /// The connection's socket. A revoke shuts it.
        remote_connection_stream: TcpStream,
        /// Where the answer goes.
        response_sender: Sender<Result<FileServiceAdmission, AdmissionRefusal>>,
    },
    /// Turn an invite into a grant for the device that uses it. The connection
    /// is not registered.
    RedeemInvite {
        /// What the device sent.
        redeem_request: InviteRedeemRequest,
        /// Where the answer goes: the grant stands, or why it does not.
        response_sender: Sender<Result<(), InviteRefusal>>,
    },
    /// Start the collect of a Tailscale device, before this machine knows which
    /// device asks.
    StartInviteCollect {
        /// Where the answer goes: a permit that keeps a due restart waiting
        /// until it drops, or why the device gets no code.
        response_sender: Sender<Result<CommitPermit, CollectRefusal>>,
    },
    /// Give the invite of one Tailscale device a new one-time secret. The
    /// connection is not registered.
    CollectInvite {
        /// The node id of the device the connection comes from.
        tailscale_node_id: String,
        /// The sha256 of the lasting secret the device holds on this machine,
        /// or `None` when it holds none.
        previous_token_hash: Option<String>,
        /// Where the answer goes: the new secret and the port it is used at, or
        /// why there is none.
        response_sender: Sender<Result<(ConnectionToken, RemotePort), CollectRefusal>>,
    },
    /// A forward connection ended. The listener hands its engine to the
    /// router, which holds it away when `should_keep_away` holds.
    ForwardConnectionEnded {
        /// The number that connection is registered under.
        remote_connection_id: u64,
        /// The stream engine the connection served.
        forward_engine: ForwardStreamEngine,
        /// The hash of the resume token the connection's admitted answer
        /// carried.
        current_resume_token_hash: String,
        /// Whether the link dropped (the engine stays for a return) or the
        /// connection ended on purpose.
        should_keep_away: bool,
    },
    /// Register one forward record, or take a standing record over.
    RegisterForward {
        /// The hash of the asking connection's grant.
        grant_token_hash: String,
        /// The asking connection's engine.
        carrier_engine: ForwardStreamEngine,
        /// Whether the asking grant reaches the whole machine.
        has_whole_machine_grant: bool,
        /// The register ask.
        ask: ForwardControlAskRequest,
        /// Where the answer goes.
        response_sender: Sender<ForwardControlAnswer>,
    },
    /// List the forwards the asking grant may see.
    ListForwards {
        /// The hash of the asking connection's grant.
        grant_token_hash: String,
        /// The asking connection's engine: the rows it carries are marked.
        asking_engine: ForwardStreamEngine,
        /// Where the answer goes.
        response_sender: Sender<ForwardControlAnswer>,
    },
    /// End one forward, or every forward the asking grant may end.
    CloseForward {
        /// The hash of the asking connection's grant.
        grant_token_hash: String,
        /// The forward to end, or `None` for every visible forward.
        forward_id: Option<u64>,
        /// Where the answer goes.
        response_sender: Sender<ForwardControlAnswer>,
    },
    /// Remove one admitted connection that has ended from the router's list.
    RemoveConnection {
        /// The number that connection was registered under.
        remote_connection_id: u64,
    },
}

/// The session a remote attach reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocatedSession {
    /// The directory that holds the session's endpoint file and resume file.
    pub(crate) runtime_directory: PathBuf,
    /// The session the attach named.
    pub(crate) session_id: SessionId,
}

/// What an admitted connection asked a session for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteLocatePurpose {
    /// A [`RemoteClientFrame::Attach`]: the connection becomes an attach,
    /// and the router mints its transfer ticket.
    Attach,
    /// A [`RemoteClientFrame::OpenTransfer`]: the connection becomes a
    /// transfer connection of its grant, with no ticket.
    OpenTransfer,
}

/// How a connection opens the session the dispatcher located for it.
#[derive(Debug)]
pub(crate) struct RemoteSessionOpening {
    /// The session to open.
    pub(crate) located_session: LocatedSession,
    /// The caller, as the session-plane Hello names it.
    pub(crate) remote_caller: RemoteCaller,
    /// `None` when the connection may open the session at once. A transfer
    /// connection that arrived while its grant held
    /// [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`] transfer connections gets a
    /// receiver that yields once a place is free, and errs when the
    /// connection is dropped before that.
    pub(crate) transfer_place_wait: Option<Receiver<()>>,
}

/// What one [`RemoteClientFrame::Request`] needs to run.
pub(crate) struct RemoteRequestAdmission {
    /// The directory that holds the endpoint files of this user's sessions.
    pub(crate) runtime_directory: PathBuf,
    /// The caller, as the session-plane Hello names it.
    pub(crate) remote_caller: RemoteCaller,
    /// Keeps a due restart of the router waiting until it drops.
    pub(crate) _restart_hold: CommitPermit,
}

/// What a presented transfer ticket reached.
#[derive(Debug)]
pub(crate) struct TransferAdmission {
    /// The number this connection is registered under.
    pub(crate) remote_connection_id: u64,
    /// How to open the session of the attach that minted the ticket.
    pub(crate) remote_session_opening: RemoteSessionOpening,
    /// How long the grant of that attach still works, or `None` for a grant
    /// with no end.
    pub(crate) access_term: Option<AccessTerm>,
    /// The `link_timeout_ms` of the attach that minted the ticket.
    pub(crate) link_timeout_ms: Option<u32>,
}

/// What a presented forward credential reached.
pub(crate) struct ForwardAdmission {
    /// The number this connection is registered under.
    pub(crate) remote_connection_id: u64,
    /// The hash of the resume token in `forward_resume_token`.
    pub(crate) current_resume_token_hash: String,
    /// The new resume token for the next return. The router keeps only its
    /// hash.
    pub(crate) forward_resume_token: ConnectionToken,
    /// The stream engine to serve, taken from the away table or from a live
    /// connection on a return, fresh on a first dial.
    pub(crate) forward_engine: ForwardStreamEngine,
    /// The link generation this admission claimed on `forward_engine`.
    /// Only this generation prepares a resume and attaches.
    pub(crate) claimed_link_generation: u64,
    /// Whether the presented resume token matched an away or a live entry
    /// of the same grant.
    pub(crate) has_matching_resume_entry: bool,
    /// The hash of the grant the connection was admitted under.
    pub(crate) grant_token_hash: String,
    /// Whether the admitted grant reaches the whole machine. Admission
    /// requires it, so this stands `true` on every admission.
    pub(crate) has_whole_machine_grant: bool,
}

/// What a presented file service secret reached.
pub(crate) struct FileServiceAdmission {
    /// The number this connection is registered under.
    pub(crate) remote_connection_id: u64,
    /// The stream engine to serve, fresh on every admission.
    pub(crate) file_service_engine: ForwardStreamEngine,
    /// The link generation this admission claimed on
    /// `file_service_engine`. Only this generation attaches.
    pub(crate) claimed_link_generation: u64,
}

/// Why the dispatcher admitted no connection for a presented secret, transfer
/// ticket or forward credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionRefusal {
    /// The secret, ticket or credential reaches nothing that this kind of
    /// connection needs. The caller gets [`REMOTE_REFUSED`].
    NotAdmitted,
    /// The grants could not be read, or the dispatcher is gone. The secret,
    /// ticket or credential was not checked. The caller gets
    /// [`CONNECTION_NOT_SERVED_MESSAGE`].
    NotChecked,
    /// The caller would be admitted, and the router holds
    /// [`MAX_LIVE_REMOTE_CONNECTION_COUNT`](crate::router::MAX_LIVE_REMOTE_CONNECTION_COUNT)
    /// connections. The caller gets [`CONNECTION_LIMIT_MESSAGE`].
    ConnectionLimitReached,
    /// The caller would be admitted, and the router holds
    /// [`MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT`](koshi_ipc::remote_wire::MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT) connections under its
    /// grant. The caller gets [`GRANT_CONNECTION_LIMIT_MESSAGE`].
    GrantConnectionLimitReached,
    /// The caller would be admitted, and what serves the connection could not be
    /// made. The caller gets [`CONNECTION_NOT_SERVED_MESSAGE`].
    NotServed,
    /// The caller would be admitted, and the router has decided to restart into
    /// a new build. The caller gets [`ROUTER_RESTARTING_MESSAGE`].
    RouterRestarting,
}

impl AdmissionRefusal {
    /// Whether the secret, ticket or credential was checked and reaches what
    /// this kind of connection needs.
    fn is_caller_verified(self) -> bool {
        match self {
            AdmissionRefusal::NotAdmitted | AdmissionRefusal::NotChecked => false,
            AdmissionRefusal::ConnectionLimitReached
            | AdmissionRefusal::GrantConnectionLimitReached
            | AdmissionRefusal::NotServed
            | AdmissionRefusal::RouterRestarting => true,
        }
    }
}

/// Why the dispatcher refused a remote attach or a remote request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocateRefusal {
    /// A revoke dropped the connection. The caller gets [`REMOTE_REFUSED`].
    ConnectionDropped,
    /// The token store could not be read, so the grant of the caller could not
    /// be checked. The caller gets [`CONNECTION_NOT_SERVED_MESSAGE`].
    GrantNotChecked,
    /// The selector names no session of this user's, or the scope does not
    /// cover that session. The caller gets a
    /// [`RemoteServerFrame::SessionNotReached`] with the sessions its scope
    /// covers.
    SessionNotReached(RemoteSessionListing),
    /// The router has decided to restart into a new build, and it attaches
    /// nothing and runs no request until it has. The caller gets
    /// [`ROUTER_RESTARTING_MESSAGE`].
    RouterRestarting,
}

/// What a presented secret reached.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RemoteConnectionAdmission {
    /// How far the grant behind that secret reaches.
    pub scope: TokenScope,
    /// The identity the grant behind that secret was handed to, as
    /// [`sanitize_client_label`](koshi_core::client::sanitize_client_label)
    /// gives it: the label text the session names this caller's client with.
    pub granted_identity: String,
    /// The number this connection is registered under, named again when it
    /// attaches and when it ends.
    pub remote_connection_id: u64,
    /// How long the grant behind that secret still works, or `None` for a
    /// grant with no end.
    pub access_term: Option<AccessTerm>,
}

/// What a TLS port presents to the clients that connect to it.
#[derive(Clone)]
pub(crate) struct RemoteListenerIdentity {
    /// The TLS configuration, holding the certificate and its private key.
    tls_config: Arc<ServerConfig>,
    /// The fingerprint of that certificate, as 64 lowercase hex characters.
    pub(crate) certificate_fingerprint: String,
}

impl RemoteListenerIdentity {
    /// The identity of `certificate_file`, whose fingerprint is
    /// `certificate_fingerprint`.
    ///
    /// # Errors
    /// The certificate that could not be turned into a TLS configuration.
    pub(crate) fn from_certificate_file(
        certificate_file: &CertificateFile,
        certificate_fingerprint: String,
    ) -> io::Result<RemoteListenerIdentity> {
        Ok(RemoteListenerIdentity {
            tls_config: Arc::new(build_remote_server_tls_config(certificate_file)?),
            certificate_fingerprint,
        })
    }
}

/// A TLS port this machine holds and is not yet serving on.
///
/// Dropping this without calling [`BoundRemoteListener::start_serving`] gives the port back.
pub(crate) struct BoundRemoteListener {
    /// The address that was asked for, with the port the OS bound.
    listen_address: SocketAddr,
    /// What the port presents.
    identity: RemoteListenerIdentity,
    /// Sends the accept loop what it needs to start: the sender of the
    /// router's dispatcher, the router's watch of its program file, and the
    /// limits of the router. Dropping this without sending ends the waiting
    /// thread. Fields drop in the order they are declared, so this drops before
    /// `accept_thread` joins that thread.
    dispatcher_sender: Sender<(Sender<RouterEvent>, Arc<ExecutableWatch>, AdmissionLimits)>,
    /// The accept thread, which holds the port.
    accept_thread: RemoteAcceptThread,
}

/// The thread that holds one TLS port and accepts its connections.
///
/// Dropping this ends the thread and gives the port back. The port is free
/// once the drop returns. Every connection accepted before goes on.
struct RemoteAcceptThread {
    /// Ends the thread's accepts.
    accept_stop: TcpAcceptStop,
    /// The thread. `None` once the drop joined it.
    thread_handle: Option<JoinHandle<()>>,
}

impl Drop for RemoteAcceptThread {
    fn drop(&mut self) {
        self.accept_stop.stop_accepting();
        if let Some(thread_handle) = self.thread_handle.take() {
            let _ = thread_handle.join();
        }
    }
}

/// The TLS port this machine serves remote clients on.
///
/// Dropping this stops the accepts and gives the port back. The port is free
/// once the drop returns. Every connection accepted before goes on.
pub(crate) struct ServingRemoteListener {
    /// The address that was asked for, with the port the OS bound.
    pub(crate) listen_address: SocketAddr,
    /// What the port presents.
    pub(crate) identity: RemoteListenerIdentity,
    /// The accept thread, which holds the port.
    _accept_thread: RemoteAcceptThread,
}

/// Take the TLS port at `remote_listen_address`, presenting `identity`, without
/// serving on it yet. Port `0` takes a free port.
///
/// Binds `remote_listen_address` and starts the accept thread. That thread
/// holds the port and accepts nobody until
/// [`BoundRemoteListener::start_serving`] sends it the dispatcher's events
/// sender. Dropping the [`BoundRemoteListener`] first ends the thread and
/// releases the port.
///
/// # Errors
/// The address that could not be bound, or the accept thread that could not
/// start. An address and port that another socket holds is
/// [`io::ErrorKind::AddrInUse`].
pub(crate) fn bind_remote_listener(
    remote_listen_address: SocketAddr,
    identity: RemoteListenerIdentity,
) -> io::Result<BoundRemoteListener> {
    let tls_config = Arc::clone(&identity.tls_config);
    let tcp_listener = TcpListener::bind(remote_listen_address)?;
    let mut listen_address = remote_listen_address;
    listen_address.set_port(tcp_listener.local_addr()?.port());
    let (listener, accept_stop) = StoppableTcpListener::from_tcp_listener(tcp_listener)?;
    let (dispatcher_sender, dispatcher_receiver) =
        mpsc::channel::<(Sender<RouterEvent>, Arc<ExecutableWatch>, AdmissionLimits)>();
    let thread_handle = std::thread::Builder::new()
        .name("koshi-remote-accept".to_string())
        .spawn(move || {
            let Ok((dispatcher_events_sender, executable_watch, admission_limits)) =
                dispatcher_receiver.recv()
            else {
                return;
            };
            run_remote_accept_loop(
                &listener,
                &tls_config,
                &dispatcher_events_sender,
                &executable_watch,
                &admission_limits,
            );
        })?;
    Ok(BoundRemoteListener {
        listen_address,
        identity,
        dispatcher_sender,
        accept_thread: RemoteAcceptThread {
            accept_stop,
            thread_handle: Some(thread_handle),
        },
    })
}

impl BoundRemoteListener {
    /// Start serving on this port. The thread [`bind_remote_listener`] started
    /// begins accepting connections and gives each its own thread;
    /// `dispatcher_events_sender` carries those threads' questions to the
    /// router's dispatcher, and each connection served runs a check of
    /// `executable_watch`, as [`check_router_executable_file`] states. The
    /// connections count in `admission_limits`.
    ///
    /// Cannot fail.
    pub(crate) fn start_serving(
        self,
        dispatcher_events_sender: Sender<RouterEvent>,
        executable_watch: Arc<ExecutableWatch>,
        admission_limits: AdmissionLimits,
    ) -> ServingRemoteListener {
        let _ = self.dispatcher_sender.send((
            dispatcher_events_sender,
            executable_watch,
            admission_limits,
        ));
        ServingRemoteListener {
            listen_address: self.listen_address,
            identity: self.identity,
            _accept_thread: self.accept_thread,
        }
    }
}

/// What the accept loops of one router count, across every listener that it
/// opens. Clones share the counts.
#[derive(Clone)]
pub(crate) struct AdmissionLimits {
    /// The attempts of each counted address ([`compute_counted_address`]).
    counted_address_rate_table: Arc<Mutex<CountedAddressRateTable>>,
    /// The connections that wait to present a secret.
    waiting_admissions: Arc<Mutex<WaitingAdmissions>>,
}

impl AdmissionLimits {
    /// Limits that count nothing yet.
    pub(crate) fn new() -> AdmissionLimits {
        AdmissionLimits {
            counted_address_rate_table: Arc::new(Mutex::new(CountedAddressRateTable::new())),
            waiting_admissions: Arc::new(Mutex::new(WaitingAdmissions::default())),
        }
    }
}

/// The address that the attempt table and the admission window count for a
/// connection from `peer_ip_address`: an IPv4 address itself, an IPv4-mapped
/// IPv6 address as its IPv4 address, and every other IPv6 address as its /64
/// network, with the low 64 bits zero.
///
/// Example: `2001:db8:1:2:aaaa::1` and `2001:db8:1:2:bbbb::9` both count as
/// `2001:db8:1:2::`.
fn compute_counted_address(peer_ip_address: IpAddr) -> IpAddr {
    match peer_ip_address {
        IpAddr::V4(ipv4_address) => IpAddr::V4(ipv4_address),
        IpAddr::V6(ipv6_address) => match ipv6_address.to_ipv4_mapped() {
            Some(ipv4_address) => IpAddr::V4(ipv4_address),
            None => {
                let [first_segment, second_segment, third_segment, fourth_segment, ..] =
                    ipv6_address.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(
                    first_segment,
                    second_segment,
                    third_segment,
                    fourth_segment,
                    0,
                    0,
                    0,
                    0,
                ))
            }
        },
    }
}

/// The TLS configuration this machine serves with: TLS 1.3 only,
/// `X25519MLKEM768` as the only key exchange group
/// ([`koshi_ipc::tls::build_remote_crypto_provider`]), `certificate_file`'s
/// certificate and private key, and no client certificate asked for.
fn build_remote_server_tls_config(certificate_file: &CertificateFile) -> io::Result<ServerConfig> {
    let certificate_chain = vec![CertificateDer::from(certificate_file.cert_der.clone())];
    let private_key =
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certificate_file.key_der.clone()));
    ServerConfig::builder_with_provider(koshi_ipc::tls::build_remote_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(certificate_chain, private_key)
        .map_err(|certificate_error| io::Error::other(certificate_error.to_string()))
}

/// Accept connections until the listener's stop runs, and give each its own
/// thread, dropping the ones from a counted address
/// ([`compute_counted_address`]) that already counts
/// [`MAX_UNADMITTED_ATTEMPT_COUNT`] connections with no verified caller, or
/// more than [`MAX_VERSION_REFUSAL_COUNT`] version refusals, inside
/// [`RATE_WINDOW_DURATION`]. A served connection enters the admission window
/// ([`AdmissionSlot::enter_admission`]): while [`MAX_ADMISSION_COUNT`]
/// connections already wait to present a secret, the oldest connection of the
/// counted address that holds the most of them is closed, with a warning at
/// most once per warning interval. A socket that cannot be copied for the
/// window is closed, with a warning at most once per warning interval. A failed
/// accept is reported at most once inside
/// [`LOG_WINDOW_DURATION`](koshi_observability::repeated_warning::LOG_WINDOW_DURATION),
/// waits [`ACCEPT_RETRY_DELAY_DURATION`], and retries.
/// Each accepted socket gets `TCP_NODELAY`: each write goes out at once,
/// without waiting for the peer to acknowledge the write before it. A socket
/// that refuses it is closed and not counted, with a warning at most once per
/// warning interval ([`WarningRateLimiter`]).
/// Each connection given a thread runs a check of `executable_watch` first. The
/// connections of every listener that shares `admission_limits` count together.
fn run_remote_accept_loop(
    listener: &StoppableTcpListener,
    tls_config: &Arc<ServerConfig>,
    dispatcher_events_sender: &Sender<RouterEvent>,
    executable_watch: &Arc<ExecutableWatch>,
    admission_limits: &AdmissionLimits,
) {
    let AdmissionLimits {
        counted_address_rate_table,
        waiting_admissions,
    } = admission_limits;
    let mut full_admission_warning = WarningRateLimiter::new();
    let mut socket_copy_warning = WarningRateLimiter::new();
    let mut accept_failure_warning = WarningRateLimiter::new();
    let mut nodelay_failure_warning = WarningRateLimiter::new();
    loop {
        let (tcp_stream, peer_address) = match listener.accept() {
            Ok(Some(accepted_connection)) => accepted_connection,
            Ok(None) => return,
            Err(accept_error) => {
                if accept_failure_warning.record_warning_if_due(Instant::now()) {
                    tracing::warn!(
                        %accept_error,
                        "the remote port could not accept a connection; \
                         retrying every {ACCEPT_RETRY_DELAY_DURATION:?}"
                    );
                }
                std::thread::sleep(ACCEPT_RETRY_DELAY_DURATION);
                continue;
            }
        };
        if let Err(nodelay_error) = tcp_stream.set_nodelay(true) {
            if nodelay_failure_warning.record_warning_if_due(Instant::now()) {
                tracing::warn!(
                    %nodelay_error,
                    "a remote connection was closed: TCP_NODELAY could not be set on its socket"
                );
            }
            drop(tcp_stream);
            continue;
        }
        let current_time = Instant::now();
        let counted_address = compute_counted_address(peer_address.ip());
        let attempt_decision = counted_address_rate_table
            .lock()
            .expect("counted address rate table")
            .decide_attempt(counted_address, current_time);
        let (window_started_at, verified_connection_count) = match attempt_decision {
            CountedAddressAttemptDecision::Serve {
                window_started_at,
                verified_connection_count,
            } => (window_started_at, verified_connection_count),
            CountedAddressAttemptDecision::DropAndSay => {
                tracing::warn!(
                    %counted_address,
                    "within {RATE_WINDOW_DURATION:?}, {MAX_UNADMITTED_ATTEMPT_COUNT} remote \
                     connections from {counted_address} were not admitted, or more than \
                     {MAX_VERSION_REFUSAL_COUNT} spoke no common remote protocol version; dropping the \
                     rest until the window passes"
                );
                drop(tcp_stream);
                continue;
            }
            CountedAddressAttemptDecision::DropInSilence => {
                drop(tcp_stream);
                continue;
            }
        };
        let admission_slot = match AdmissionSlot::enter_admission(
            waiting_admissions,
            counted_address,
            &tcp_stream,
        ) {
            Ok(AdmissionEntry {
                admission_slot,
                closed_counted_address,
            }) => {
                if let Some(closed_counted_address) = closed_counted_address {
                    if full_admission_warning.record_warning_if_due(current_time) {
                        tracing::warn!(
                            %closed_counted_address,
                            "{MAX_ADMISSION_COUNT} remote connections are waiting to present a \
                             secret; closing the one from {closed_counted_address} that waited \
                             longest"
                        );
                    }
                }
                admission_slot
            }
            Err(copy_error) => {
                if socket_copy_warning.record_warning_if_due(current_time) {
                    tracing::warn!(
                        %copy_error,
                        "a remote connection was closed: its socket could not be copied"
                    );
                }
                counted_address_rate_table
                    .lock()
                    .expect("counted address rate table")
                    .mark_attempt_failed(
                        counted_address,
                        window_started_at,
                        verified_connection_count,
                    );
                drop(tcp_stream);
                continue;
            }
        };
        let counted_attempt = CountedAttempt {
            counted_address_rate_table: Arc::clone(counted_address_rate_table),
            counted_address,
            window_started_at,
            verified_connection_count,
        };
        check_router_executable_file(executable_watch, dispatcher_events_sender);
        let tls_config = Arc::clone(tls_config);
        let dispatcher_events_sender = dispatcher_events_sender.clone();
        let _ = std::thread::Builder::new()
            .name("koshi-remote".to_string())
            .spawn(move || {
                serve_remote_connection(
                    tcp_stream,
                    &tls_config,
                    &dispatcher_events_sender,
                    admission_slot,
                    counted_attempt,
                )
            });
    }
}

/// One connection counted in its address's window of the
/// [`CountedAddressRateTable`] from the moment it is served. It counts as silent
/// until [`mark_failed`](Self::mark_failed) runs.
struct CountedAttempt {
    /// The table the connection is counted in.
    counted_address_rate_table: Arc<Mutex<CountedAddressRateTable>>,
    /// The address the connection came from.
    counted_address: IpAddr,
    /// When the window the connection is counted in opened.
    window_started_at: Instant,
    /// How many verified callers that window had when this one was served.
    verified_connection_count: u32,
}

impl CountedAttempt {
    /// Count this connection as failed, as
    /// [`CountedAddressRateTable::mark_attempt_failed`] states. Called at most once
    /// per connection.
    fn mark_failed(&self) {
        self.counted_address_rate_table
            .lock()
            .expect("counted address rate table")
            .mark_attempt_failed(
                self.counted_address,
                self.window_started_at,
                self.verified_connection_count,
            );
    }

    /// Count this connection, which [`mark_failed`](Self::mark_failed) counted,
    /// as a version refusal, as
    /// [`CountedAddressRateTable::mark_version_refused`] states.
    fn mark_version_refused(self) {
        self.counted_address_rate_table
            .lock()
            .expect("counted address rate table")
            .mark_version_refused(self.counted_address, self.window_started_at);
    }

    /// Take this connection, which [`mark_failed`](Self::mark_failed) counted,
    /// out of the count once its caller is verified, as
    /// [`CountedAddressRateTable::record_verified_caller`] states.
    fn record_verified_caller(self) {
        self.counted_address_rate_table
            .lock()
            .expect("counted address rate table")
            .record_verified_caller(self.counted_address, self.window_started_at);
    }
}

/// One connection inside the admission window.
struct WaitingConnection {
    /// The number the connection took when it entered.
    admission_number: u64,
    /// Its counted address ([`compute_counted_address`]).
    counted_address: IpAddr,
    /// A copy of its socket, which a shutdown closes for its thread too.
    tcp_stream: TcpStream,
}

/// The connections inside the admission window.
#[derive(Default)]
struct WaitingAdmissions {
    /// Each connection inside the window, the one that entered first first. At
    /// most [`MAX_ADMISSION_COUNT`] long.
    waiting_connections: Vec<WaitingConnection>,
    /// The number the next connection takes.
    next_admission_number: u64,
}

impl WaitingAdmissions {
    /// The index of the connection that leaves the full window first: the
    /// oldest connection of the counted address that holds the most
    /// connections. Of two such addresses, the one whose oldest connection
    /// entered first. `None` while the window is empty.
    ///
    /// Example: `2001:db8:1:2::` holds 40 connections and `192.0.2.7` holds 1
    /// that entered first. The oldest connection of `2001:db8:1:2::` leaves.
    fn find_leaving_connection_index(&self) -> Option<usize> {
        let mut connection_count_by_address: HashMap<IpAddr, usize> = HashMap::new();
        for waiting_connection in &self.waiting_connections {
            *connection_count_by_address
                .entry(waiting_connection.counted_address)
                .or_default() += 1;
        }
        let highest_connection_count = connection_count_by_address.values().copied().max()?;
        self.waiting_connections
            .iter()
            .position(|waiting_connection| {
                connection_count_by_address[&waiting_connection.counted_address]
                    == highest_connection_count
            })
    }
}

/// A connection that entered the admission window, and the counted address of
/// the connection that was closed to make room for it, if one was.
struct AdmissionEntry {
    /// The place of the connection inside the window.
    admission_slot: AdmissionSlot,
    /// The counted address of the connection that was closed, or `None` when
    /// the window had room.
    closed_counted_address: Option<IpAddr>,
}

/// One connection inside the admission window, counted while it is there.
///
/// The connection leaves the window when this is dropped, whichever way it
/// left: admitted, refused, timed out, hung up, or closed for a newer
/// connection.
struct AdmissionSlot {
    /// The window.
    waiting_admissions: Arc<Mutex<WaitingAdmissions>>,
    /// The number the connection took when it entered.
    admission_number: u64,
}

impl AdmissionSlot {
    /// Enter the connection of `tcp_stream`, from `counted_address`, into the
    /// admission window. While [`MAX_ADMISSION_COUNT`] connections are inside,
    /// the connection of [`WaitingAdmissions::find_leaving_connection_index`]
    /// leaves the window first, and its socket is shut down in both directions.
    ///
    /// # Errors
    /// The error of the copy of `tcp_stream`. The window stays as it was.
    fn enter_admission(
        waiting_admissions: &Arc<Mutex<WaitingAdmissions>>,
        counted_address: IpAddr,
        tcp_stream: &TcpStream,
    ) -> io::Result<AdmissionEntry> {
        let copied_tcp_stream = tcp_stream.try_clone()?;
        let mut admissions = waiting_admissions
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        let mut closed_counted_address = None;
        if admissions.waiting_connections.len() >= MAX_ADMISSION_COUNT {
            if let Some(leaving_index) = admissions.find_leaving_connection_index() {
                let leaving_connection = admissions.waiting_connections.remove(leaving_index);
                let _ = leaving_connection.tcp_stream.shutdown(Shutdown::Both);
                closed_counted_address = Some(leaving_connection.counted_address);
            }
        }
        let admission_number = admissions.next_admission_number;
        admissions.next_admission_number += 1;
        admissions.waiting_connections.push(WaitingConnection {
            admission_number,
            counted_address,
            tcp_stream: copied_tcp_stream,
        });
        Ok(AdmissionEntry {
            admission_slot: AdmissionSlot {
                waiting_admissions: Arc::clone(waiting_admissions),
                admission_number,
            },
            closed_counted_address,
        })
    }
}

impl Drop for AdmissionSlot {
    fn drop(&mut self) {
        self.waiting_admissions
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .waiting_connections
            .retain(|waiting_connection| {
                waiting_connection.admission_number != self.admission_number
            });
    }
}

/// What the rate table says to do with one connection attempt.
#[derive(Debug, PartialEq, Eq)]
enum CountedAddressAttemptDecision {
    /// Serve it: this address is inside its limit. The attempt is counted in
    /// the window that opened at `window_started_at`.
    Serve {
        /// When the window the attempt is counted in opened.
        window_started_at: Instant,
        /// How many verified callers that window has.
        verified_connection_count: u32,
    },
    /// Drop it, and log that the address crossed its limit. This is the first
    /// attempt over the limit in this window.
    DropAndSay,
    /// Drop it without logging. This address crossed its limit earlier in the
    /// same window.
    DropInSilence,
}

/// What one address has done inside the window it opened.
struct CountedAddressRateWindow {
    /// How many connections from that address were served since its last
    /// verified caller, or since `window_started_at` when there was none, and are
    /// not failed. Each one is still open with nothing read from it, or hung up
    /// before it sent anything.
    silent_attempt_count: u32,
    /// How many connections from that address sent something, timed out or broke
    /// the TLS handshake since `window_started_at`, and whose caller was not
    /// verified. A verified caller leaves the other ones counted.
    failed_attempt_count: u32,
    /// How many connections from that address came from a verified caller since
    /// `window_started_at`: admitted, given or collecting an invite, or refused
    /// for a reason that says nothing against the caller
    /// ([`AdmissionRefusal::is_caller_verified`]).
    verified_connection_count: u32,
    /// How many connections from that address were refused since
    /// `window_started_at` for speaking no common remote protocol version.
    /// No secret of such a connection is checked.
    version_refusal_count: u32,
    /// Whether a dropped attempt from that address was logged inside this
    /// window.
    is_limit_reported: bool,
    /// When the first of them arrived.
    window_started_at: Instant,
}

/// How many connections each address has opened lately whose caller is not
/// verified.
///
/// Bounded at [`MAX_RATE_TABLE_ENTRY_COUNT`]. Every check first drops the
/// addresses whose window has passed; a check that still finds the table full
/// drops the address whose window opened first.
struct CountedAddressRateTable {
    /// One window per address.
    window_by_counted_address: HashMap<IpAddr, CountedAddressRateWindow>,
}

impl CountedAddressRateTable {
    /// An empty table.
    fn new() -> CountedAddressRateTable {
        CountedAddressRateTable {
            window_by_counted_address: HashMap::new(),
        }
    }

    /// Say what to do with one connection from `counted_address` at
    /// `current_time`, and count it when it is served.
    ///
    /// A connection is served while its address counts fewer than
    /// [`MAX_UNADMITTED_ATTEMPT_COUNT`] connections, silent and failed ones
    /// together, and at most [`MAX_VERSION_REFUSAL_COUNT`] version refusals.
    /// It is counted as silent. A dropped connection is not counted.
    /// An address is logged once per window, on the first
    /// connection dropped in it; every other one dropped in that window is
    /// dropped in silence.
    ///
    /// Example — with [`MAX_UNADMITTED_ATTEMPT_COUNT`] at 10 and no
    /// verified caller, attempts 1 to 10 from one address are
    /// [`CountedAddressAttemptDecision::Serve`], attempt 11 is
    /// [`CountedAddressAttemptDecision::DropAndSay`], and attempts 12 onward are
    /// [`CountedAddressAttemptDecision::DropInSilence`] until the window passes
    /// or [`record_verified_caller`](Self::record_verified_caller) lowers the count.
    fn decide_attempt(
        &mut self,
        counted_address: IpAddr,
        current_time: Instant,
    ) -> CountedAddressAttemptDecision {
        self.window_by_counted_address
            .retain(|_, counted_address_rate_window| {
                current_time.duration_since(counted_address_rate_window.window_started_at)
                    < RATE_WINDOW_DURATION
            });
        if self.window_by_counted_address.len() >= MAX_RATE_TABLE_ENTRY_COUNT
            && !self
                .window_by_counted_address
                .contains_key(&counted_address)
        {
            let oldest_counted_address = self
                .window_by_counted_address
                .iter()
                .min_by_key(|(_, counted_address_rate_window)| {
                    counted_address_rate_window.window_started_at
                })
                .map(|(counted_address, _)| *counted_address);
            if let Some(oldest_counted_address) = oldest_counted_address {
                self.window_by_counted_address
                    .remove(&oldest_counted_address);
            }
        }
        let counted_address_rate_window = self
            .window_by_counted_address
            .entry(counted_address)
            .or_insert(CountedAddressRateWindow {
                silent_attempt_count: 0,
                failed_attempt_count: 0,
                verified_connection_count: 0,
                version_refusal_count: 0,
                is_limit_reported: false,
                window_started_at: current_time,
            });
        let unadmitted_attempt_count = counted_address_rate_window.silent_attempt_count
            + counted_address_rate_window.failed_attempt_count;
        if unadmitted_attempt_count < MAX_UNADMITTED_ATTEMPT_COUNT
            && counted_address_rate_window.version_refusal_count <= MAX_VERSION_REFUSAL_COUNT
        {
            counted_address_rate_window.silent_attempt_count += 1;
            return CountedAddressAttemptDecision::Serve {
                window_started_at: counted_address_rate_window.window_started_at,
                verified_connection_count: counted_address_rate_window.verified_connection_count,
            };
        }
        if counted_address_rate_window.is_limit_reported {
            return CountedAddressAttemptDecision::DropInSilence;
        }
        counted_address_rate_window.is_limit_reported = true;
        CountedAddressAttemptDecision::DropAndSay
    }

    /// Count one served connection from `counted_address` as failed instead of
    /// silent. `window_started_at` and `verified_connection_count` are the ones
    /// [`CountedAddressAttemptDecision::Serve`] gave it. A connection served before
    /// the last verified caller already left the silent count, and joins the
    /// failed one alone. Nothing changes when the window it was counted in has passed.
    fn mark_attempt_failed(
        &mut self,
        counted_address: IpAddr,
        window_started_at: Instant,
        verified_connection_count: u32,
    ) {
        let Some(counted_address_rate_window) =
            self.find_window_mut(counted_address, window_started_at)
        else {
            return;
        };
        if counted_address_rate_window.verified_connection_count == verified_connection_count {
            counted_address_rate_window.silent_attempt_count -= 1;
        }
        counted_address_rate_window.failed_attempt_count += 1;
    }

    /// Count one connection from `counted_address`, which
    /// [`mark_attempt_failed`](Self::mark_attempt_failed) counted, as a version
    /// refusal instead of a failed attempt. Nothing changes when the window
    /// opened at `window_started_at` has passed.
    fn mark_version_refused(&mut self, counted_address: IpAddr, window_started_at: Instant) {
        let Some(counted_address_rate_window) =
            self.find_window_mut(counted_address, window_started_at)
        else {
            return;
        };
        counted_address_rate_window.failed_attempt_count -= 1;
        counted_address_rate_window.version_refusal_count += 1;
    }

    /// Take one connection of a verified caller from `counted_address` out of the
    /// failed count, where [`mark_attempt_failed`](Self::mark_attempt_failed) put it,
    /// and set the silent count of that address to zero. Every other failed
    /// connection stays counted. Nothing changes when the window opened at
    /// `window_started_at` has passed.
    ///
    /// Example — a client that dials two addresses of this machine closes one
    /// connection and is admitted on the other. Both leave the count. A
    /// connection refused with [`CONNECTION_LIMIT_MESSAGE`] leaves it too. A
    /// connection from the same address that presented a wrong secret stays in
    /// it.
    fn record_verified_caller(&mut self, counted_address: IpAddr, window_started_at: Instant) {
        let Some(counted_address_rate_window) =
            self.find_window_mut(counted_address, window_started_at)
        else {
            return;
        };
        counted_address_rate_window.failed_attempt_count -= 1;
        counted_address_rate_window.silent_attempt_count = 0;
        counted_address_rate_window.verified_connection_count += 1;
    }

    /// The window of `counted_address` that opened at `window_started_at`, or
    /// `None` when that address holds no window or a later one.
    fn find_window_mut(
        &mut self,
        counted_address: IpAddr,
        window_started_at: Instant,
    ) -> Option<&mut CountedAddressRateWindow> {
        self.window_by_counted_address
            .get_mut(&counted_address)
            .filter(|counted_address_rate_window| {
                counted_address_rate_window.window_started_at == window_started_at
            })
    }
}

/// What the frame a caller sends turned out to be.
#[derive(Debug, PartialEq, Eq)]
enum RemoteClientFrameRead {
    /// A readable frame.
    Frame(RemoteClientFrame),
    /// The Hello that koshi 0.3.0 and 0.4.0 open with, which speaks remote
    /// protocol version 1. Carries the remote protocol range it names.
    PreviousReleaseHello {
        minimum_remote_version: u32,
        maximum_remote_version: u32,
    },
    /// Bytes that are not a readable frame. The caller is refused.
    Unreadable,
    /// The caller hung up before it sent a byte. Nothing is written back.
    HungUp,
    /// A length prefix past the cap, a stream that ended inside a frame, or one
    /// that timed out. Nothing is written back.
    Closed,
}

/// The Hello that koshi 0.3.0 and 0.4.0 open with, read as far as the remote
/// protocol range it names. The fields it also carries are not read.
///
/// Example — `{"Hello":{"min_remote_version":1,"max_remote_version":1,
/// "min_protocol_version":2,"max_protocol_version":3,"token":"k7QxSecret"}}`
/// reads as the range 1 to 1.
#[derive(Deserialize)]
enum PreviousReleaseRemoteClientFrame {
    Hello {
        /// The lowest remote protocol version the client speaks.
        #[serde(rename = "min_remote_version")]
        minimum_remote_version: u32,
        /// The highest remote protocol version the client speaks.
        #[serde(rename = "max_remote_version")]
        maximum_remote_version: u32,
    },
}

/// Serve one remote connection: the TLS handshake, the secret, and then either
/// the sessions that secret reaches or a bridge to one of them.
///
/// The TLS handshake and the frame the caller opens with finish inside
/// [`ADMISSION_WINDOW_DURATION`], counted from the moment this thread starts. A
/// refusal written by [`send_refusal`] gets [`REFUSAL_WINDOW_DURATION`]
/// instead. Once the caller is admitted both halves lose their deadlines, and
/// each socket read and write waits at most [`ADMITTED_FRAME_TIMEOUT_DURATION`]
/// for a byte until a bridge carries the connection.
///
/// Admission registers the connection with the router, attached or not. The
/// registration is dropped when the connection finishes, whichever step it
/// finished at.
///
/// `admission_slot` holds this connection's place in the admission window and
/// is dropped the moment the secret is admitted. `counted_attempt` counts this
/// connection against its address. A caller that hangs up before it sends a
/// byte stays silent in that count. Every other caller is marked failed before
/// it is answered, and leaves the count the moment it is verified, admitted or
/// not ([`CountedAddressRateTable::record_verified_caller`]). A caller refused for
/// its remote protocol version leaves that count for the count of version
/// refusals ([`CountedAddressRateTable::mark_version_refused`]); no secret of it
/// is checked.
///
/// On Unix the thread blocks SIGPIPE on its own signal mask; a write to a peer
/// that hung up returns an error whatever the process-wide disposition is.
fn serve_remote_connection(
    mut tcp_stream: TcpStream,
    tls_config: &Arc<ServerConfig>,
    dispatcher_events_sender: &Sender<RouterEvent>,
    admission_slot: AdmissionSlot,
    counted_attempt: CountedAttempt,
) {
    #[cfg(unix)]
    crate::process::block_sigpipe_on_this_thread();

    let admission_deadline = Instant::now() + ADMISSION_WINDOW_DURATION;
    let Ok(control_stream) = tcp_stream.try_clone() else {
        return;
    };
    let Ok(server_connection) = ServerConnection::new(Arc::clone(tls_config)) else {
        return;
    };
    let mut tls_connection = rustls::Connection::Server(server_connection);
    if let Err(handshake_error) =
        tls::run_tls_handshake(&mut tls_connection, &mut tcp_stream, admission_deadline)
    {
        if !is_peer_gone_error(&handshake_error) {
            counted_attempt.mark_failed();
        }
        return;
    }
    let Ok((mut reader, mut writer)) = tls::split_tls_stream(tls_connection, tcp_stream) else {
        return;
    };

    reader.set_deadline(Some(admission_deadline));
    writer.set_deadline(Some(admission_deadline));
    let opening_frame_read = read_client_frame(&mut reader, REMOTE_HELLO_MAX_BYTE_COUNT);
    if opening_frame_read != RemoteClientFrameRead::HungUp {
        counted_attempt.mark_failed();
    }
    let (
        (minimum_remote_version, maximum_remote_version),
        session_protocol_versions,
        connection_token,
    ) = match opening_frame_read {
        RemoteClientFrameRead::Frame(RemoteClientFrame::Hello {
            minimum_remote_version,
            maximum_remote_version,
            minimum_protocol_version,
            maximum_protocol_version,
            connection_token,
        }) => (
            (minimum_remote_version, maximum_remote_version),
            (minimum_protocol_version, maximum_protocol_version),
            connection_token,
        ),
        RemoteClientFrameRead::Frame(RemoteClientFrame::TransferHello {
            minimum_remote_version,
            maximum_remote_version,
            minimum_protocol_version,
            maximum_protocol_version,
            transfer_ticket,
        }) => {
            serve_transfer_hello(
                reader,
                writer,
                control_stream,
                TransferHelloOpening {
                    remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
                    session_protocol_versions: (minimum_protocol_version, maximum_protocol_version),
                    transfer_ticket,
                    admission_deadline,
                },
                dispatcher_events_sender,
                admission_slot,
                counted_attempt,
            );
            return;
        }
        RemoteClientFrameRead::Frame(RemoteClientFrame::ForwardHello {
            minimum_remote_version,
            maximum_remote_version,
            forward_credential,
            forward_return,
        }) => {
            serve_forward_hello(
                reader,
                writer,
                control_stream,
                ForwardHelloOpening {
                    remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
                    forward_credential,
                    forward_return,
                    admission_deadline,
                },
                dispatcher_events_sender,
                admission_slot,
                counted_attempt,
            );
            return;
        }
        RemoteClientFrameRead::Frame(RemoteClientFrame::FileServiceHello {
            minimum_remote_version,
            maximum_remote_version,
            connection_token,
        }) => {
            serve_file_service_hello(
                reader,
                writer,
                control_stream,
                FileServiceHelloOpening {
                    remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
                    connection_token,
                    admission_deadline,
                },
                dispatcher_events_sender,
                admission_slot,
                counted_attempt,
            );
            return;
        }
        RemoteClientFrameRead::Frame(RemoteClientFrame::RedeemInvite {
            minimum_remote_version,
            maximum_remote_version,
            invite_secret,
            device_name,
            granted_token_hash,
            previous_token_hash,
        }) => {
            serve_redeem_invite(
                writer,
                RedeemInviteOpening {
                    remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
                    redeem_request: InviteRedeemRequest {
                        invite_secret,
                        device_name,
                        granted_token_hash,
                        previous_token_hash,
                    },
                    admission_deadline,
                },
                dispatcher_events_sender,
                admission_slot,
                counted_attempt,
            );
            return;
        }
        RemoteClientFrameRead::Frame(RemoteClientFrame::CollectInvite {
            minimum_remote_version,
            maximum_remote_version,
            previous_token_hash,
        }) => {
            serve_collect_invite(
                writer,
                &control_stream,
                CollectInviteOpening {
                    remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
                    previous_token_hash,
                    admission_deadline,
                },
                dispatcher_events_sender,
                admission_slot,
                counted_attempt,
            );
            return;
        }
        RemoteClientFrameRead::PreviousReleaseHello {
            minimum_remote_version,
            maximum_remote_version,
        } => {
            send_version_refusal(
                &mut writer,
                counted_attempt,
                minimum_remote_version,
                maximum_remote_version,
                admission_deadline,
            );
            return;
        }
        RemoteClientFrameRead::Frame(_) | RemoteClientFrameRead::Unreadable => {
            send_refusal_with_deadline(&mut writer, compute_refusal_deadline(admission_deadline));
            return;
        }
        RemoteClientFrameRead::HungUp | RemoteClientFrameRead::Closed => return,
    };

    // The version is checked before the secret is admitted. The version refusal
    // names both version ranges. A refused caller whose secret reaches a grant
    // counts as a verified caller, and every other one as a version refusal.
    let Some(agreed_remote_protocol_version) = compute_agreed_protocol_version(
        minimum_remote_version,
        maximum_remote_version,
        MIN_REMOTE_PROTOCOL_VERSION,
        REMOTE_PROTOCOL_VERSION,
    ) else {
        let is_granted_secret =
            ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
                AdmissionAsk::CheckSecret {
                    connection_token,
                    response_sender,
                }
            })
            .unwrap_or(false);
        if is_granted_secret {
            counted_attempt.record_verified_caller();
        } else {
            counted_attempt.mark_version_refused();
        }
        write_version_refusal(
            &mut writer,
            minimum_remote_version,
            maximum_remote_version,
            admission_deadline,
        );
        return;
    };

    let Ok(registered_stream) = control_stream.try_clone() else {
        return;
    };
    let admission_response = ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::Admit {
            connection_token,
            remote_connection_stream: registered_stream,
            response_sender,
        }
    })
    .unwrap_or(Err(AdmissionRefusal::NotChecked));
    let admitted_connection = match admission_response {
        Ok(admitted_connection) => admitted_connection,
        Err(admission_refusal) => {
            send_admission_refusal(
                &mut writer,
                counted_attempt,
                admission_refusal,
                agreed_remote_protocol_version,
                compute_refusal_deadline(admission_deadline),
            );
            return;
        }
    };

    // The caller leaves the admission window and the count of its address, and
    // the silent connections of that address leave the count with it.
    drop(admission_slot);
    counted_attempt.record_verified_caller();

    // Both halves lose their deadlines. Each socket read and write then waits
    // at most ADMITTED_FRAME_TIMEOUT_DURATION for a byte.
    reader.set_deadline(None);
    writer.set_deadline(None);
    reader.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    writer.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    if send_remote_frame(
        &mut writer,
        &RemoteServerFrame::Welcome {
            remote_protocol_version: agreed_remote_protocol_version,
            access_term: admitted_connection.access_term,
        },
    )
    .is_err()
    {
        report_remote_connection_ended(
            dispatcher_events_sender,
            admitted_connection.remote_connection_id,
        );
        return;
    }

    serve_admitted_remote_connection(
        reader,
        writer,
        control_stream,
        admitted_connection,
        session_protocol_versions,
        dispatcher_events_sender,
    );
}

/// What a [`RemoteClientFrame::TransferHello`] named, and when its admission
/// window ends.
struct TransferHelloOpening {
    /// The remote protocol range the caller speaks, as `(minimum, maximum)`.
    remote_protocol_versions: (u32, u32),
    /// The session protocol range the caller speaks, as `(minimum, maximum)`.
    session_protocol_versions: (u32, u32),
    /// The ticket the caller presented.
    transfer_ticket: ConnectionToken,
    /// When the admission window of this connection ends.
    admission_deadline: Instant,
}

/// Serve a connection that opened with a [`RemoteClientFrame::TransferHello`]:
/// check its remote protocol range, admit its ticket, and carry it to the
/// session of the attach that minted the ticket.
///
/// A range that does not overlap gets the refusal naming both ranges. A ticket
/// no live attach holds gets the refusal an unknown secret gets: the same
/// sentence, [`REMOTE_REFUSED`], and the settled version. Every other refusal
/// gets the sentence that [`AdmissionRefusal`] names.
///
/// An admitted ticket leaves the admission window and the count of its address,
/// as an admitted secret does ([`CountedAddressRateTable::record_verified_caller`]). A
/// connection over its grant's [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`] gets one
/// [`RemoteServerFrame::TransferWaiting`] and waits for a free place. Then the
/// `Welcome` goes out, and the bridge carries the connection, timed by the
/// attach's `link_timeout_ms`.
fn serve_transfer_hello(
    reader: TlsReader,
    mut writer: TlsWriter,
    control_stream: TcpStream,
    transfer_hello_opening: TransferHelloOpening,
    dispatcher_events_sender: &Sender<RouterEvent>,
    admission_slot: AdmissionSlot,
    counted_attempt: CountedAttempt,
) {
    let TransferHelloOpening {
        remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
        session_protocol_versions,
        transfer_ticket,
        admission_deadline,
    } = transfer_hello_opening;
    let Some(agreed_remote_protocol_version) = compute_agreed_protocol_version(
        minimum_remote_version,
        maximum_remote_version,
        MIN_REMOTE_PROTOCOL_VERSION,
        REMOTE_PROTOCOL_VERSION,
    ) else {
        send_version_refusal(
            &mut writer,
            counted_attempt,
            minimum_remote_version,
            maximum_remote_version,
            admission_deadline,
        );
        return;
    };
    let Ok(registered_stream) = control_stream.try_clone() else {
        return;
    };
    let admission_response = ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::AdmitTransfer {
            transfer_ticket,
            remote_connection_stream: registered_stream,
            response_sender,
        }
    })
    .unwrap_or(Err(AdmissionRefusal::NotChecked));
    let transfer_admission = match admission_response {
        Ok(transfer_admission) => transfer_admission,
        Err(admission_refusal) => {
            send_admission_refusal(
                &mut writer,
                counted_attempt,
                admission_refusal,
                agreed_remote_protocol_version,
                compute_refusal_deadline(admission_deadline),
            );
            return;
        }
    };
    drop(admission_slot);
    counted_attempt.record_verified_caller();

    let mut reader = reader;
    reader.set_deadline(None);
    writer.set_deadline(None);
    reader.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    writer.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    let TransferAdmission {
        remote_connection_id,
        remote_session_opening,
        access_term,
        link_timeout_ms,
    } = transfer_admission;
    let RemoteSessionOpening {
        located_session,
        remote_caller,
        transfer_place_wait,
    } = remote_session_opening;
    let is_place_held = wait_for_transfer_place(
        &mut writer,
        transfer_place_wait,
        &control_stream,
        dispatcher_events_sender,
        remote_connection_id,
    );
    if !is_place_held
        || send_remote_frame(
            &mut writer,
            &RemoteServerFrame::Welcome {
                remote_protocol_version: agreed_remote_protocol_version,
                access_term,
            },
        )
        .is_err()
    {
        report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
        return;
    }
    bridge_remote_connection_to_session(
        reader,
        writer,
        control_stream,
        SessionBridge {
            located_session: &located_session,
            remote_connection_id,
            session_protocol_versions,
            remote_caller: &remote_caller,
            bridged_frame: None,
            link_timeout: link_timeout_ms
                .map(|link_timeout_ms| Duration::from_millis(u64::from(link_timeout_ms))),
        },
        dispatcher_events_sender,
    );
}

/// What a [`RemoteClientFrame::ForwardHello`] named, and when its admission
/// window ends.
struct ForwardHelloOpening {
    /// The remote protocol range the caller speaks, as `(minimum, maximum)`.
    remote_protocol_versions: (u32, u32),
    /// What admits the connection.
    forward_credential: ForwardCredential,
    /// Present when the client returns after a dropped link.
    forward_return: Option<ForwardReturn>,
    /// When the admission window of this connection ends.
    admission_deadline: Instant,
}

/// Install the handler that answers register, list and close asks of
/// one forward connection by asking the dispatcher, which owns the
/// forward records. The handler runs on the connection's link reader
/// thread and blocks it until the dispatcher answers. It holds no engine:
/// the engine hands itself to each call.
fn install_forward_control_handler(
    dispatcher_events_sender: &Sender<RouterEvent>,
    forward_engine: &ForwardStreamEngine,
    grant_token_hash: String,
    has_whole_machine_grant: bool,
) {
    let handler_dispatcher_sender = dispatcher_events_sender.clone();
    forward_engine.set_forward_control_handler(std::sync::Arc::new(move |asking_engine, ask| {
        let answer =
            ask_router_dispatcher(&handler_dispatcher_sender, |response_sender| match &ask {
                ForwardControlAskRequest::Register { .. } => AdmissionAsk::RegisterForward {
                    grant_token_hash: grant_token_hash.clone(),
                    carrier_engine: asking_engine.clone(),
                    has_whole_machine_grant,
                    ask: ask.clone(),
                    response_sender,
                },
                ForwardControlAskRequest::List => AdmissionAsk::ListForwards {
                    grant_token_hash: grant_token_hash.clone(),
                    asking_engine: asking_engine.clone(),
                    response_sender,
                },
                ForwardControlAskRequest::Close(forward_id) => AdmissionAsk::CloseForward {
                    grant_token_hash: grant_token_hash.clone(),
                    forward_id: *forward_id,
                    response_sender,
                },
            });
        answer.unwrap_or_else(|| match ask {
            ForwardControlAskRequest::Register { .. } => {
                ForwardControlAnswer::RegisterRefused(ForwardRegisterRefusal::EndKindNotSupported)
            }
            ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
            ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
        })
    }));
}

/// Serve a connection that opened with a [`RemoteClientFrame::ForwardHello`]:
/// check its remote protocol range, admit its credential, prepare a return
/// when one matched, answer `ForwardAdmitted`, and serve the stream engine
/// until the link ends.
///
/// A range that does not overlap gets the refusal naming both ranges. A
/// credential that reaches no whole-machine grant gets the refusal an
/// unknown secret gets: the same sentence, [`REMOTE_REFUSED`], and the
/// settled version. Every other refusal gets the sentence that
/// [`AdmissionRefusal`] names.
///
/// When serving ends, the engine goes back to the dispatcher on
/// [`AdmissionAsk::ForwardConnectionEnded`] before the ended report: the
/// dispatcher holds it away on a dropped link and ends it on any other end.
/// A return whose peer counts break their range ends the connection before
/// any `ForwardAdmitted` goes out.
fn serve_forward_hello(
    mut reader: TlsReader,
    mut writer: TlsWriter,
    control_stream: TcpStream,
    forward_hello_opening: ForwardHelloOpening,
    dispatcher_events_sender: &Sender<RouterEvent>,
    admission_slot: AdmissionSlot,
    counted_attempt: CountedAttempt,
) {
    let ForwardHelloOpening {
        remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
        forward_credential,
        forward_return,
        admission_deadline,
    } = forward_hello_opening;
    let peer_stream_resume = forward_return
        .as_ref()
        .map(|forward_return| forward_return.stream_resume.clone())
        .unwrap_or_default();
    let Some(agreed_remote_protocol_version) = compute_agreed_protocol_version(
        minimum_remote_version,
        maximum_remote_version,
        MIN_REMOTE_PROTOCOL_VERSION,
        REMOTE_PROTOCOL_VERSION,
    ) else {
        send_version_refusal(
            &mut writer,
            counted_attempt,
            minimum_remote_version,
            maximum_remote_version,
            admission_deadline,
        );
        return;
    };
    let Ok(registered_stream) = control_stream.try_clone() else {
        return;
    };
    let admission_response = ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::AdmitForward {
            forward_credential,
            forward_return,
            remote_connection_stream: registered_stream,
            response_sender,
        }
    })
    .unwrap_or(Err(AdmissionRefusal::NotChecked));
    let forward_admission = match admission_response {
        Ok(forward_admission) => forward_admission,
        Err(admission_refusal) => {
            send_admission_refusal(
                &mut writer,
                counted_attempt,
                admission_refusal,
                agreed_remote_protocol_version,
                compute_refusal_deadline(admission_deadline),
            );
            return;
        }
    };
    drop(admission_slot);
    counted_attempt.record_verified_caller();

    reader.set_deadline(None);
    writer.set_deadline(None);
    reader.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    writer.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    let ForwardAdmission {
        remote_connection_id,
        current_resume_token_hash,
        forward_resume_token,
        forward_engine,
        claimed_link_generation,
        has_matching_resume_entry,
        grant_token_hash,
        has_whole_machine_grant,
    } = forward_admission;
    install_forward_control_handler(
        dispatcher_events_sender,
        &forward_engine,
        grant_token_hash,
        has_whole_machine_grant,
    );
    let resumed_streams = if has_matching_resume_entry {
        let resume_outcome = forward_engine
            .prepare_resume(claimed_link_generation, &peer_stream_resume)
            .and_then(|()| forward_engine.take_stream_resume(claimed_link_generation));
        match resume_outcome {
            Ok(own_stream_resume) => Some(own_stream_resume),
            Err(_) => {
                report_forward_connection_ended(
                    dispatcher_events_sender,
                    remote_connection_id,
                    forward_engine.clone(),
                    current_resume_token_hash,
                    false,
                );
                report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
                return;
            }
        }
    } else {
        None
    };
    if send_remote_frame(
        &mut writer,
        &RemoteServerFrame::ForwardAdmitted {
            remote_protocol_version: agreed_remote_protocol_version,
            forward_resume_token,
            resumed_streams,
        },
    )
    .is_err()
    {
        report_forward_connection_ended(
            dispatcher_events_sender,
            remote_connection_id,
            forward_engine.clone(),
            current_resume_token_hash,
            true,
        );
        report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
        return;
    }
    let (frame_reader, frame_writer) =
        koshi_ipc::transport::build_frame_halves(Box::new(reader), Box::new(writer));
    let Some(link_generation) =
        forward_engine.attach_link(claimed_link_generation, frame_reader, frame_writer)
    else {
        let should_keep_away = forward_engine
            .is_claimed_link_generation_current(claimed_link_generation)
            && !forward_engine.is_closed();
        report_forward_connection_ended(
            dispatcher_events_sender,
            remote_connection_id,
            forward_engine.clone(),
            current_resume_token_hash,
            should_keep_away,
        );
        report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
        return;
    };
    forward_engine.wait_for_link_drop(link_generation);
    let should_keep_away = matches!(
        forward_engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::Dropped)
    );
    report_forward_connection_ended(
        dispatcher_events_sender,
        remote_connection_id,
        forward_engine,
        current_resume_token_hash,
        should_keep_away,
    );
    report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
}

/// What a [`RemoteClientFrame::FileServiceHello`] named, and when its
/// admission window ends.
struct FileServiceHelloOpening {
    /// The remote protocol range the caller speaks, as `(minimum, maximum)`.
    remote_protocol_versions: (u32, u32),
    /// The secret the caller presented.
    connection_token: ConnectionToken,
    /// When the admission window of this connection ends.
    admission_deadline: Instant,
}

/// Serve a connection that opened with a
/// [`RemoteClientFrame::FileServiceHello`]: check its remote protocol
/// range, admit its secret, answer `FileServiceAdmitted`, and serve the
/// stream engine until the link ends.
///
/// A range that does not overlap gets the refusal naming both ranges. A
/// secret that reaches no whole-machine grant gets the refusal an unknown
/// secret gets: the same sentence, [`REMOTE_REFUSED`], and the settled
/// version. Every other refusal gets the sentence that [`AdmissionRefusal`]
/// names.
///
/// A dropped link ends the connection. No engine goes back to the
/// dispatcher.
fn serve_file_service_hello(
    mut reader: TlsReader,
    mut writer: TlsWriter,
    control_stream: TcpStream,
    file_service_hello_opening: FileServiceHelloOpening,
    dispatcher_events_sender: &Sender<RouterEvent>,
    admission_slot: AdmissionSlot,
    counted_attempt: CountedAttempt,
) {
    let FileServiceHelloOpening {
        remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
        connection_token,
        admission_deadline,
    } = file_service_hello_opening;
    let Some(agreed_remote_protocol_version) = compute_agreed_protocol_version(
        minimum_remote_version,
        maximum_remote_version,
        MIN_REMOTE_PROTOCOL_VERSION,
        REMOTE_PROTOCOL_VERSION,
    ) else {
        send_version_refusal(
            &mut writer,
            counted_attempt,
            minimum_remote_version,
            maximum_remote_version,
            admission_deadline,
        );
        return;
    };
    let Ok(registered_stream) = control_stream.try_clone() else {
        return;
    };
    let admission_response = ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::AdmitFileService {
            connection_token,
            remote_connection_stream: registered_stream,
            response_sender,
        }
    })
    .unwrap_or(Err(AdmissionRefusal::NotChecked));
    let file_service_admission = match admission_response {
        Ok(file_service_admission) => file_service_admission,
        Err(admission_refusal) => {
            send_admission_refusal(
                &mut writer,
                counted_attempt,
                admission_refusal,
                agreed_remote_protocol_version,
                compute_refusal_deadline(admission_deadline),
            );
            return;
        }
    };
    drop(admission_slot);
    counted_attempt.record_verified_caller();

    reader.set_deadline(None);
    writer.set_deadline(None);
    reader.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    writer.set_idle_timeout(Some(ADMITTED_FRAME_TIMEOUT_DURATION));
    let FileServiceAdmission {
        remote_connection_id,
        file_service_engine,
        claimed_link_generation,
    } = file_service_admission;
    if send_remote_frame(
        &mut writer,
        &RemoteServerFrame::FileServiceAdmitted {
            remote_protocol_version: agreed_remote_protocol_version,
        },
    )
    .is_err()
    {
        end_file_service_connection(
            &file_service_engine,
            dispatcher_events_sender,
            remote_connection_id,
        );
        return;
    }
    let (frame_reader, frame_writer) =
        koshi_ipc::transport::build_frame_halves(Box::new(reader), Box::new(writer));
    let Some(link_generation) =
        file_service_engine.attach_link(claimed_link_generation, frame_reader, frame_writer)
    else {
        end_file_service_connection(
            &file_service_engine,
            dispatcher_events_sender,
            remote_connection_id,
        );
        return;
    };
    file_service_engine.wait_for_link_drop(link_generation);
    end_file_service_connection(
        &file_service_engine,
        dispatcher_events_sender,
        remote_connection_id,
    );
}

/// What a [`RemoteClientFrame::RedeemInvite`] named, and when its admission
/// window ends.
struct RedeemInviteOpening {
    /// The remote protocol range the caller speaks, as `(minimum, maximum)`.
    remote_protocol_versions: (u32, u32),
    /// The invite and the device that uses it.
    redeem_request: InviteRedeemRequest,
    /// When the admission window of this connection ends.
    admission_deadline: Instant,
}

/// Serve a connection that opened with a
/// [`RemoteClientFrame::RedeemInvite`]: check its remote protocol range, turn
/// the invite into a grant, and answer `InviteRedeemed` or `InviteRefused`. The
/// connection closes after the answer.
///
/// A range that does not overlap gets the refusal naming both ranges. A hash
/// that is not 64 lowercase hex characters gets [`REMOTE_REFUSED`], and a gone
/// dispatcher gives [`CONNECTION_NOT_SERVED_MESSAGE`]. A redeemed invite takes
/// this connection out of the count of its address, and a refused one stays
/// counted as a failed attempt.
fn serve_redeem_invite(
    mut writer: TlsWriter,
    redeem_invite_opening: RedeemInviteOpening,
    dispatcher_events_sender: &Sender<RouterEvent>,
    admission_slot: AdmissionSlot,
    counted_attempt: CountedAttempt,
) {
    let RedeemInviteOpening {
        remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
        redeem_request,
        admission_deadline,
    } = redeem_invite_opening;
    let Some(agreed_remote_protocol_version) = compute_agreed_protocol_version(
        minimum_remote_version,
        maximum_remote_version,
        MIN_REMOTE_PROTOCOL_VERSION,
        REMOTE_PROTOCOL_VERSION,
    ) else {
        send_version_refusal(
            &mut writer,
            counted_attempt,
            minimum_remote_version,
            maximum_remote_version,
            admission_deadline,
        );
        return;
    };
    let has_valid_hashes = is_token_hash_text(&redeem_request.granted_token_hash)
        && redeem_request
            .previous_token_hash
            .as_deref()
            .is_none_or(is_token_hash_text);
    if !has_valid_hashes {
        send_admission_refusal(
            &mut writer,
            counted_attempt,
            AdmissionRefusal::NotAdmitted,
            agreed_remote_protocol_version,
            compute_refusal_deadline(admission_deadline),
        );
        return;
    }
    let redeem_answer = ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::RedeemInvite {
            redeem_request,
            response_sender,
        }
    });
    match redeem_answer {
        Some(Ok(())) => {
            drop(admission_slot);
            counted_attempt.record_verified_caller();
            writer.set_deadline(Some(Instant::now() + REFUSAL_WINDOW_DURATION));
            let _ = send_remote_frame(
                &mut writer,
                &RemoteServerFrame::InviteRedeemed {
                    remote_protocol_version: agreed_remote_protocol_version,
                },
            );
        }
        Some(Err(invite_refusal)) => {
            writer.set_deadline(Some(compute_refusal_deadline(admission_deadline)));
            let _ = send_remote_frame(
                &mut writer,
                &RemoteServerFrame::InviteRefused { invite_refusal },
            );
        }
        None => send_admission_refusal(
            &mut writer,
            counted_attempt,
            AdmissionRefusal::NotChecked,
            agreed_remote_protocol_version,
            compute_refusal_deadline(admission_deadline),
        ),
    }
}

/// What a [`RemoteClientFrame::CollectInvite`] named, and when its admission
/// window ends.
struct CollectInviteOpening {
    /// The remote protocol range the caller speaks, as `(minimum, maximum)`.
    remote_protocol_versions: (u32, u32),
    /// The sha256 of the lasting secret the device holds on this machine, or
    /// `None` when it holds none.
    previous_token_hash: Option<String>,
    /// When the admission window of this connection ends.
    admission_deadline: Instant,
}

/// Serve a connection that opened with a
/// [`RemoteClientFrame::CollectInvite`]: check its remote protocol range, find
/// the invite of the Tailscale device it comes from ([`collect_invite_code`]), and
/// answer `InviteCollected` or `CollectRefused`. The connection closes after the
/// answer.
///
/// A range that does not overlap gets the refusal naming both ranges. A hash
/// that is not 64 lowercase hex characters gets [`REMOTE_REFUSED`]. A collected
/// invite takes this connection out of the count of its address, and a refused
/// one stays counted as a failed attempt.
fn serve_collect_invite(
    mut writer: TlsWriter,
    control_stream: &TcpStream,
    collect_invite_opening: CollectInviteOpening,
    dispatcher_events_sender: &Sender<RouterEvent>,
    admission_slot: AdmissionSlot,
    counted_attempt: CountedAttempt,
) {
    let CollectInviteOpening {
        remote_protocol_versions: (minimum_remote_version, maximum_remote_version),
        previous_token_hash,
        admission_deadline,
    } = collect_invite_opening;
    let Some(agreed_remote_protocol_version) = compute_agreed_protocol_version(
        minimum_remote_version,
        maximum_remote_version,
        MIN_REMOTE_PROTOCOL_VERSION,
        REMOTE_PROTOCOL_VERSION,
    ) else {
        send_version_refusal(
            &mut writer,
            counted_attempt,
            minimum_remote_version,
            maximum_remote_version,
            admission_deadline,
        );
        return;
    };
    let has_valid_hash = previous_token_hash
        .as_deref()
        .is_none_or(is_token_hash_text);
    let collect_answer = if has_valid_hash {
        collect_invite_code(
            control_stream,
            previous_token_hash,
            dispatcher_events_sender,
        )
    } else {
        None
    };
    match collect_answer {
        Some(Ok((invite_code, _restart_hold))) => {
            drop(admission_slot);
            counted_attempt.record_verified_caller();
            writer.set_deadline(Some(Instant::now() + REFUSAL_WINDOW_DURATION));
            let _ = send_remote_frame(
                &mut writer,
                &RemoteServerFrame::InviteCollected { invite_code },
            );
        }
        Some(Err(collect_refusal)) => {
            writer.set_deadline(Some(compute_refusal_deadline(admission_deadline)));
            let _ = send_remote_frame(
                &mut writer,
                &RemoteServerFrame::CollectRefused { collect_refusal },
            );
        }
        None => send_refusal_message(
            &mut writer,
            REMOTE_REFUSED,
            Some(agreed_remote_protocol_version),
            compute_refusal_deadline(admission_deadline),
        ),
    }
}

/// The code of the invite that waits for the Tailscale device at the other end of
/// `control_stream`, or `None` when the dispatcher is gone. The permit beside the
/// code keeps a due restart waiting until it drops.
///
/// 1. The dispatcher gives the permit. With no invite for a Tailscale device in
///    the store, the answer is [`CollectRefusal::NoInvite`], and Tailscale is not
///    asked.
/// 2. This thread reads the status of Tailscale and finds the device
///    ([`find_calling_node_id`]).
/// 3. The dispatcher gives the invite of that device a new secret.
/// 4. This thread builds the code ([`build_collected_invite_code`]).
///
/// # Errors
/// The [`CollectRefusal`] of the step that failed. A code that cannot be built,
/// and a socket whose addresses cannot be read, are
/// [`CollectRefusal::CodeNotMade`].
fn collect_invite_code(
    control_stream: &TcpStream,
    previous_token_hash: Option<String>,
    dispatcher_events_sender: &Sender<RouterEvent>,
) -> Option<Result<(InviteCode, CommitPermit), CollectRefusal>> {
    let restart_hold = match ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::StartInviteCollect { response_sender }
    })? {
        Ok(restart_hold) => restart_hold,
        Err(collect_refusal) => return Some(Err(collect_refusal)),
    };
    let (Ok(local_address), Ok(remote_address)) =
        (control_stream.local_addr(), control_stream.peer_addr())
    else {
        return Some(Err(CollectRefusal::CodeNotMade));
    };
    let tailscale_node_id = match find_calling_node_id(
        read_tailscale_status(),
        local_address.ip(),
        remote_address.ip(),
    ) {
        Ok(tailscale_node_id) => tailscale_node_id,
        Err(collect_refusal) => return Some(Err(collect_refusal)),
    };
    let collect_answer = ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
        AdmissionAsk::CollectInvite {
            tailscale_node_id,
            previous_token_hash,
            response_sender,
        }
    })?;
    Some(collect_answer.and_then(|(invite_secret, remote_port)| {
        build_collected_invite_code(invite_secret, remote_port, local_address.ip())
            .map(|invite_code| (invite_code, restart_hold))
            .map_err(|address_error| {
                tracing::warn!(%address_error, "a Tailscale device could not collect its invite");
                CollectRefusal::CodeNotMade
            })
    }))
}

/// End one file service connection: close its engine, which closes every
/// call stream socket so each running call handler returns, then report the
/// end to the dispatcher.
fn end_file_service_connection(
    file_service_engine: &ForwardStreamEngine,
    dispatcher_events_sender: &Sender<RouterEvent>,
    remote_connection_id: u64,
) {
    file_service_engine.close_all();
    report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
}

/// Tell the dispatcher that one forward connection ended, with its engine.
fn report_forward_connection_ended(
    dispatcher_events_sender: &Sender<RouterEvent>,
    remote_connection_id: u64,
    forward_engine: ForwardStreamEngine,
    current_resume_token_hash: String,
    should_keep_away: bool,
) {
    let _ = dispatcher_events_sender.send(RouterEvent::Admission(
        AdmissionAsk::ForwardConnectionEnded {
            remote_connection_id,
            forward_engine,
            current_resume_token_hash,
            should_keep_away,
        },
    ));
}

/// Wait for a free place among the transfer connections of this connection's
/// grant, when `transfer_place_wait` is `Some`: write one
/// [`RemoteServerFrame::TransferWaiting`] to `writer`, then block until the
/// dispatcher hands the place over.
///
/// While the connection waits, a thread waits on `control_stream` with no
/// time limit ([`tls::wait_for_socket_byte`]). The end of the stream, a read
/// error, or a byte the client
/// sends before the wait ends reports the connection numbered
/// `remote_connection_id` ended, and the dispatcher drops it, which ends the
/// wait. After the wait ends, that thread reports nothing and ends at the
/// next byte or at the end of the stream.
///
/// `true` once the connection holds its place: at once for `None`, and when
/// the receiver yields. `false` when the frame cannot be written, the
/// peeking thread cannot start, or the dispatcher dropped the connection
/// while it waited: a revoke, the end of the attach whose ticket opened it,
/// or a client that left.
fn wait_for_transfer_place(
    writer: &mut impl Write,
    transfer_place_wait: Option<Receiver<()>>,
    control_stream: &TcpStream,
    dispatcher_events_sender: &Sender<RouterEvent>,
    remote_connection_id: u64,
) -> bool {
    let Some(transfer_place_receiver) = transfer_place_wait else {
        return true;
    };
    if send_remote_frame(
        writer,
        &RemoteServerFrame::TransferWaiting {
            live_transfer_connection_count: MAX_LIVE_TRANSFER_CONNECTION_COUNT,
        },
    )
    .is_err()
    {
        return false;
    }
    let Ok(watched_stream) = control_stream.try_clone() else {
        return false;
    };
    let is_wait_over = Arc::new(AtomicBool::new(false));
    let watcher_wait_over = Arc::clone(&is_wait_over);
    let watcher_events_sender = dispatcher_events_sender.clone();
    let spawn_result = std::thread::Builder::new()
        .name("koshi-transfer-wait".to_string())
        .spawn(move || {
            let _ = tls::wait_for_socket_byte(&watched_stream);
            if !watcher_wait_over.load(Ordering::SeqCst) {
                report_remote_connection_ended(&watcher_events_sender, remote_connection_id);
            }
        });
    if spawn_result.is_err() {
        return false;
    }
    let is_place_held = transfer_place_receiver.recv().is_ok();
    is_wait_over.store(true, Ordering::SeqCst);
    is_place_held
}

/// Serve an admitted connection: list the sessions its secret reaches, as
/// often as it asks, attach to one or open a transfer connection to one when
/// it asks for that, and report the connection ended when no bridge took it
/// over.
///
/// A connection that is written a `Refused` frame is closed with
/// [`tls::close_tcp_stream_after_last_frame`], reading and dropping its bytes
/// for at most [`REFUSAL_WINDOW_DURATION`], and then reported ended.
///
/// The Attach's `link_timeout_ms` times the bridge, as
/// [`bridge_remote_connection_to_session`] states.
///
/// `session_protocol_versions` is the session protocol range the client named
/// in its opening frame. [`bridge_remote_connection_to_session`] puts it, and
/// the admitted grant's `granted_identity`, in the session-plane Hello it sends
/// for this client.
fn serve_admitted_remote_connection(
    mut reader: TlsReader,
    mut writer: TlsWriter,
    control_stream: TcpStream,
    admitted_connection: RemoteConnectionAdmission,
    session_protocol_versions: (u32, u32),
    dispatcher_events_sender: &Sender<RouterEvent>,
) {
    let frames_end = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        dispatcher_events_sender,
    );
    let (remote_session_opening, link_timeout_ms) = match frames_end {
        AdmittedFramesEnd::SessionReached(remote_session_opening, link_timeout_ms) => {
            (remote_session_opening, link_timeout_ms)
        }
        AdmittedFramesEnd::Refused => {
            tls::close_tcp_stream_after_last_frame(&control_stream, REFUSAL_WINDOW_DURATION);
            report_remote_connection_ended(
                dispatcher_events_sender,
                admitted_connection.remote_connection_id,
            );
            return;
        }
        AdmittedFramesEnd::Ended => {
            report_remote_connection_ended(
                dispatcher_events_sender,
                admitted_connection.remote_connection_id,
            );
            return;
        }
    };
    let RemoteSessionOpening {
        located_session,
        remote_caller,
        transfer_place_wait,
    } = remote_session_opening;
    if !wait_for_transfer_place(
        &mut writer,
        transfer_place_wait,
        &control_stream,
        dispatcher_events_sender,
        admitted_connection.remote_connection_id,
    ) {
        report_remote_connection_ended(
            dispatcher_events_sender,
            admitted_connection.remote_connection_id,
        );
        return;
    }
    let bridged_frame = RemoteServerFrame::Bridged {
        transfer_ticket: remote_caller.transfer_ticket.clone(),
    };
    bridge_remote_connection_to_session(
        reader,
        writer,
        control_stream,
        SessionBridge {
            located_session: &located_session,
            remote_connection_id: admitted_connection.remote_connection_id,
            session_protocol_versions,
            remote_caller: &remote_caller,
            bridged_frame: Some(bridged_frame),
            link_timeout: link_timeout_ms
                .map(|link_timeout_ms| Duration::from_millis(u64::from(link_timeout_ms))),
        },
        dispatcher_events_sender,
    );
}

/// How [`process_admitted_remote_frames`] ended.
enum AdmittedFramesEnd {
    /// An Attach or an OpenTransfer reached a session: how to open it, and
    /// that frame's `link_timeout_ms`.
    SessionReached(RemoteSessionOpening, Option<u32>),
    /// A `Refused` frame was written, and nothing more is written.
    Refused,
    /// The connection hung up, a read or a write failed or ran out of time, or
    /// the dispatcher is gone. Nothing was written for it.
    Ended,
}

/// Read the frames an admitted connection sends until it attaches, opens a
/// transfer connection, or ends.
///
/// A list is answered and the next frame is read, so one connection may list
/// and then attach. [`AdmittedFramesEnd::SessionReached`] is how to open the
/// session an admitted [`RemoteClientFrame::Attach`] or
/// [`RemoteClientFrame::OpenTransfer`] reached, with that frame's
/// `link_timeout_ms`; the bytes after that frame belong to that session's
/// server. [`AdmittedFramesEnd::Refused`] means a `Refused` frame was
/// written: the connection sent something this loop does not serve, or its
/// frame was refused. [`AdmittedFramesEnd::Ended`] means the connection hung
/// up, a read or a write failed or ran out of time, or the dispatcher is gone,
/// and nothing was written for it.
///
/// A frame naming a `link_timeout_ms` below [`MIN_LINK_TIMEOUT_MS`], `1000`,
/// is refused before the dispatcher is asked where its session is.
fn process_admitted_remote_frames(
    reader: &mut impl Read,
    writer: &mut (impl Write + Deadlined),
    admitted_connection: &RemoteConnectionAdmission,
    dispatcher_events_sender: &Sender<RouterEvent>,
) -> AdmittedFramesEnd {
    loop {
        let remote_client_frame = match read_client_frame(reader, MAX_FRAME_BYTE_COUNT) {
            RemoteClientFrameRead::Frame(remote_client_frame) => remote_client_frame,
            RemoteClientFrameRead::PreviousReleaseHello { .. }
            | RemoteClientFrameRead::Unreadable => {
                send_refusal(writer);
                return AdmittedFramesEnd::Refused;
            }
            RemoteClientFrameRead::HungUp | RemoteClientFrameRead::Closed => {
                return AdmittedFramesEnd::Ended
            }
        };
        let (session_selector, link_timeout_ms, locate_purpose) = match remote_client_frame {
            RemoteClientFrame::List => {
                let admitted_token_scope = admitted_connection.scope.clone();
                let Some(remote_session_listing) =
                    ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
                        AdmissionAsk::ListRows {
                            scope: admitted_token_scope,
                            response_sender,
                        }
                    })
                else {
                    return AdmittedFramesEnd::Ended;
                };
                if send_remote_frame(writer, &RemoteServerFrame::Sessions(remote_session_listing))
                    .is_err()
                {
                    return AdmittedFramesEnd::Ended;
                }
                continue;
            }
            RemoteClientFrame::Request(remote_request)
                if matches!(*remote_request, RemoteRequest::StartSession { .. }) =>
            {
                let RemoteRequest::StartSession {
                    session_start_id,
                    profile,
                    is_sent_again,
                } = *remote_request
                else {
                    unreachable!("the arm guard matched a StartSession");
                };
                let remote_connection_id = admitted_connection.remote_connection_id;
                let Some(start_answer) =
                    ask_router_dispatcher(dispatcher_events_sender, |start_waiter| {
                        AdmissionAsk::StartSession {
                            remote_connection_id,
                            session_start_id,
                            profile,
                            is_sent_again,
                            start_waiter,
                        }
                    })
                else {
                    return AdmittedFramesEnd::Ended;
                };
                let request_answer = match start_answer {
                    Ok(Ok(started_session)) => RemoteRequestAnswer::SessionStarted(started_session),
                    Ok(Err(start_refusal)) => RemoteRequestAnswer::SessionNotStarted(start_refusal),
                    Err(locate_refusal) => {
                        send_locate_refusal(writer, locate_refusal);
                        return AdmittedFramesEnd::Refused;
                    }
                };
                let answer_frame = RemoteServerFrame::RequestAnswer {
                    gap_notes: Vec::new(),
                    request_result: Ok(Box::new(request_answer)),
                };
                if send_remote_frame(writer, &answer_frame).is_err() {
                    return AdmittedFramesEnd::Ended;
                }
                continue;
            }
            RemoteClientFrame::Request(remote_request) => {
                let remote_connection_id = admitted_connection.remote_connection_id;
                let Some(request_admission) =
                    ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
                        AdmissionAsk::StartRequest {
                            remote_connection_id,
                            response_sender,
                        }
                    })
                else {
                    return AdmittedFramesEnd::Ended;
                };
                let request_admission = match request_admission {
                    Ok(request_admission) => request_admission,
                    Err(locate_refusal) => {
                        send_locate_refusal(writer, locate_refusal);
                        return AdmittedFramesEnd::Refused;
                    }
                };
                let request_caller = RemoteRequestCaller {
                    runtime_directory: &request_admission.runtime_directory,
                    token_scope: &admitted_connection.scope,
                    remote_caller: &request_admission.remote_caller,
                };
                let request_answer = run_remote_request(&request_caller, *remote_request);
                if send_remote_frame(writer, &request_answer).is_err() {
                    return AdmittedFramesEnd::Ended;
                }
                continue;
            }
            RemoteClientFrame::Attach {
                session_selector,
                link_timeout_ms,
            } => (
                session_selector,
                link_timeout_ms,
                RemoteLocatePurpose::Attach,
            ),
            RemoteClientFrame::OpenTransfer {
                session_selector,
                link_timeout_ms,
            } => (
                session_selector,
                link_timeout_ms,
                RemoteLocatePurpose::OpenTransfer,
            ),
            RemoteClientFrame::Hello { .. }
            | RemoteClientFrame::TransferHello { .. }
            | RemoteClientFrame::ForwardHello { .. }
            | RemoteClientFrame::FileServiceHello { .. }
            | RemoteClientFrame::RedeemInvite { .. }
            | RemoteClientFrame::CollectInvite { .. } => {
                send_refusal(writer);
                return AdmittedFramesEnd::Refused;
            }
        };
        if link_timeout_ms.is_some_and(|link_timeout_ms| link_timeout_ms < MIN_LINK_TIMEOUT_MS) {
            send_refusal(writer);
            return AdmittedFramesEnd::Refused;
        }
        let admitted_token_scope = admitted_connection.scope.clone();
        let remote_connection_id = admitted_connection.remote_connection_id;
        let Some(locate_answer) =
            ask_router_dispatcher(dispatcher_events_sender, |response_sender| {
                AdmissionAsk::Locate {
                    scope: admitted_token_scope,
                    remote_connection_id,
                    session_selector,
                    locate_purpose,
                    link_timeout_ms,
                    response_sender,
                }
            })
        else {
            return AdmittedFramesEnd::Ended;
        };
        return match locate_answer {
            Ok(remote_session_opening) => {
                AdmittedFramesEnd::SessionReached(remote_session_opening, link_timeout_ms)
            }
            Err(locate_refusal) => {
                send_locate_refusal(writer, locate_refusal);
                AdmittedFramesEnd::Refused
            }
        };
    }
}

/// Write the frame of `locate_refusal`: a `Refused` with [`REMOTE_REFUSED`]
/// for [`LocateRefusal::ConnectionDropped`], a `SessionNotReached` for
/// [`LocateRefusal::SessionNotReached`], and a `Refused` with
/// [`ROUTER_RESTARTING_MESSAGE`] for [`LocateRefusal::RouterRestarting`].
fn send_locate_refusal(writer: &mut (impl Write + Deadlined), locate_refusal: LocateRefusal) {
    match locate_refusal {
        LocateRefusal::ConnectionDropped => send_refusal(writer),
        LocateRefusal::GrantNotChecked => send_refusal_message(
            writer,
            CONNECTION_NOT_SERVED_MESSAGE,
            None,
            Instant::now() + REFUSAL_WINDOW_DURATION,
        ),
        LocateRefusal::SessionNotReached(remote_session_listing) => {
            writer.set_deadline(Some(Instant::now() + REFUSAL_WINDOW_DURATION));
            let _ = send_remote_frame(
                writer,
                &RemoteServerFrame::SessionNotReached(remote_session_listing),
            );
        }
        LocateRefusal::RouterRestarting => send_refusal_message(
            writer,
            ROUTER_RESTARTING_MESSAGE,
            None,
            Instant::now() + REFUSAL_WINDOW_DURATION,
        ),
    }
}

/// The Hello the router sends a session server for a caller this listener
/// accepted: `connection_token` from that session's endpoint file, the
/// caller's own version range in `session_protocol_versions` as
/// `(minimum, maximum)`, and `remote_caller`.
///
fn build_bridged_hello(
    connection_token: ConnectionToken,
    session_protocol_versions: (u32, u32),
    remote_caller: &RemoteCaller,
) -> IpcRequest {
    let (minimum_protocol_version, maximum_protocol_version) = session_protocol_versions;
    IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Hello {
            minimum_protocol_version,
            maximum_protocol_version,
            connection_token,
            remote_caller: Some(remote_caller.clone()),
        },
    }
}

/// Open the local connection to the session advertised at
/// `session_endpoint_path` and send it the Hello carrying that session's
/// endpoint token, `session_protocol_versions` and `remote_caller`.
///
/// Hands back the connection's two raw halves and the handle that closes its
/// read direction.
///
/// `None` when the endpoint file cannot be read, its socket cannot be reached
/// or another OS user serves it, the read direction cannot be made closable,
/// or the Hello cannot be sent.
fn open_local_session_bridge(
    session_endpoint_path: &Path,
    session_protocol_versions: (u32, u32),
    remote_caller: &RemoteCaller,
) -> Option<(RawReader, RawWriter, ReadCloser)> {
    let session_endpoint = EndpointFile::load_from_path(session_endpoint_path).ok()?;
    let mut session_connection = Connection::connect_to_own_server_within(
        &session_endpoint.socket_address,
        CONNECT_WAIT_DURATION,
    )
    .ok()?;
    let session_read_closer = session_connection.create_read_closer().ok()?;
    session_connection
        .send(&build_bridged_hello(
            session_endpoint.connection_token,
            session_protocol_versions,
            remote_caller,
        ))
        .ok()?;
    let (session_reader, session_writer) = session_connection.split_raw();
    Some((session_reader, session_writer, session_read_closer))
}

/// Open the local connection to the session `located_session` names, as
/// [`open_local_session_bridge`] opens it. While an open fails and
/// [`is_replacing_its_image`] accepts the session, the open runs again every
/// [`RESTART_POLL_INTERVAL_DURATION`]. Once it no longer accepts the session,
/// one last open runs.
///
/// Example: a session that withdrew its endpoint file to start its new image
/// is opened once the new image advertises its own endpoint file, about one
/// second after the withdrawal.
///
/// `None` when the last open fails.
fn open_local_session_bridge_across_restart(
    located_session: &LocatedSession,
    session_protocol_versions: (u32, u32),
    remote_caller: &RemoteCaller,
) -> Option<(RawReader, RawWriter, ReadCloser)> {
    let session_endpoint_path = EndpointFile::resolve_endpoint_file_path(
        &located_session.runtime_directory,
        located_session.session_id,
    );
    loop {
        if let Some(session_bridge) = open_local_session_bridge(
            &session_endpoint_path,
            session_protocol_versions,
            remote_caller,
        ) {
            return Some(session_bridge);
        }
        if !is_replacing_its_image(
            &located_session.runtime_directory,
            located_session.session_id,
        ) {
            return open_local_session_bridge(
                &session_endpoint_path,
                session_protocol_versions,
                remote_caller,
            );
        }
        std::thread::sleep(RESTART_POLL_INTERVAL_DURATION);
    }
}

/// What [`bridge_remote_connection_to_session`] carries one connection to.
struct SessionBridge<'bridge> {
    /// The session to open.
    located_session: &'bridge LocatedSession,
    /// The number the connection is registered under.
    remote_connection_id: u64,
    /// The session protocol range the caller named, as `(minimum, maximum)`.
    session_protocol_versions: (u32, u32),
    /// The caller, as the session-plane Hello names it.
    remote_caller: &'bridge RemoteCaller,
    /// The frame written to the caller once the session is open and before
    /// its bytes: the [`RemoteServerFrame::Bridged`] that answers an
    /// `Attach` or an `OpenTransfer`, or `None` after a `TransferHello`.
    bridged_frame: Option<RemoteServerFrame>,
    /// The frame's `link_timeout_ms` as a duration. `None` sets no limit.
    link_timeout: Option<Duration>,
}

/// Open the local connection to the session `located_session` names for an
/// admitted client, as [`open_local_session_bridge_across_restart`] opens it,
/// and carry the bytes both ways.
///
/// The router sends the session-plane Hello carrying the session's endpoint
/// token, the client's version range and the `remote_caller` of
/// `session_bridge`. Once the session is open, the `bridged_frame` goes to the
/// client. The session server's answer to that Hello, and everything after
/// it, travels back through the bridge unread. A session that cannot be
/// opened is refused with [`SESSION_NOT_ANSWERING_MESSAGE`], closed with
/// [`tls::close_tcp_stream_after_last_frame`], and reported ended with nothing
/// bridged.
///
/// `link_timeout` is the Attach's `link_timeout_ms`. Each socket write to the
/// client waits at most `link_timeout` for the client to take a byte. Each
/// socket read from the client waits at most the larger of `link_timeout` and
/// [`ADMITTED_FRAME_TIMEOUT_DURATION`] for a byte until the client's first byte
/// crosses the bridge, and at most `link_timeout` after it. A wait past its
/// limit ends its direction of the bridge. `None` waits with no limit.
/// Example: with a `link_timeout` of 1 second, a client that sends its first
/// request 2 seconds after the session's Hello answer reaches the session, and
/// a client that then sends nothing for 1 second is cut.
///
/// Two threads carry the two directions. Whichever ends first shuts the TCP
/// socket in both directions, ending the thread reading the TLS stream at once,
/// and closes the local connection's read direction. On Unix that ends the
/// thread reading the session at once. A Windows named pipe has no read
/// direction to shut: on Windows that thread ends at the session server's next
/// message or when it hangs up.
///
/// The connection is reported ended once, by whichever direction finishes
/// first.
fn bridge_remote_connection_to_session(
    reader: TlsReader,
    mut writer: TlsWriter,
    control_stream: TcpStream,
    session_bridge: SessionBridge<'_>,
    dispatcher_events_sender: &Sender<RouterEvent>,
) {
    let SessionBridge {
        located_session,
        remote_connection_id,
        session_protocol_versions,
        remote_caller,
        bridged_frame,
        link_timeout,
    } = session_bridge;
    writer.set_idle_timeout(link_timeout);
    let Some((mut session_reader, mut session_writer, session_read_closer)) =
        open_local_session_bridge_across_restart(
            located_session,
            session_protocol_versions,
            remote_caller,
        )
    else {
        send_refusal_message(
            &mut writer,
            SESSION_NOT_ANSWERING_MESSAGE,
            None,
            Instant::now() + REFUSAL_WINDOW_DURATION,
        );
        tls::close_tcp_stream_after_last_frame(&control_stream, REFUSAL_WINDOW_DURATION);
        report_remote_connection_ended(dispatcher_events_sender, remote_connection_id);
        return;
    };
    let remote_connection_end_report =
        Arc::new(RemoteConnectionEndReport::from_sender_and_connection_id(
            dispatcher_events_sender.clone(),
            remote_connection_id,
        ));
    if let Some(bridged_frame) = bridged_frame {
        if send_remote_frame(&mut writer, &bridged_frame).is_err() {
            session_read_closer.close();
            tls::shut_down_tcp_stream(&control_stream);
            remote_connection_end_report.report_once();
            return;
        }
    }

    let Ok(inbound_control_stream) = control_stream.try_clone() else {
        remote_connection_end_report.report_once();
        return;
    };
    let mut remote_reader = reader;
    remote_reader.set_idle_timeout(
        link_timeout.map(|link_timeout| link_timeout.max(ADMITTED_FRAME_TIMEOUT_DURATION)),
    );
    let inbound_end_report = Arc::clone(&remote_connection_end_report);
    let inbound_thread = std::thread::Builder::new()
        .name("koshi-remote-in".to_string())
        .spawn(move || {
            #[cfg(unix)]
            crate::process::block_sigpipe_on_this_thread();
            let mut first_client_byte = [0u8; 1];
            if remote_reader.read_exact(&mut first_client_byte).is_ok()
                && session_writer.write_all(&first_client_byte).is_ok()
            {
                remote_reader.set_idle_timeout(link_timeout);
                let _ = io::copy(&mut remote_reader, &mut session_writer);
            }
            session_read_closer.close();
            tls::shut_down_tcp_stream(&inbound_control_stream);
            inbound_end_report.report_once();
        });
    if inbound_thread.is_err() {
        remote_connection_end_report.report_once();
        return;
    }

    let mut remote_writer = writer;
    // This handle stays here; the thread takes its own clone.
    let Ok(outbound_control_stream) = control_stream.try_clone() else {
        tls::shut_down_tcp_stream(&control_stream);
        remote_connection_end_report.report_once();
        return;
    };
    let outbound_end_report = Arc::clone(&remote_connection_end_report);
    let outbound_thread = std::thread::Builder::new()
        .name("koshi-remote-out".to_string())
        .spawn(move || {
            #[cfg(unix)]
            crate::process::block_sigpipe_on_this_thread();
            let _ = io::copy(&mut session_reader, &mut remote_writer);
            tls::shut_down_tcp_stream(&outbound_control_stream);
            outbound_end_report.report_once();
        });
    if outbound_thread.is_err() {
        // Shutting the socket ends the inbound direction, which is already
        // running.
        tls::shut_down_tcp_stream(&control_stream);
        remote_connection_end_report.report_once();
    }
}

/// Report that one admitted connection has ended. It leaves the router's list
/// of live remote connections.
fn report_remote_connection_ended(
    dispatcher_events_sender: &Sender<RouterEvent>,
    remote_connection_id: u64,
) {
    let _ = dispatcher_events_sender.send(RouterEvent::Admission(AdmissionAsk::RemoveConnection {
        remote_connection_id,
    }));
}

/// Reports one bridged connection ended. The first
/// [`RemoteConnectionEndReport::report_once`] sends; every call after it
/// does nothing.
struct RemoteConnectionEndReport {
    /// Where the report goes.
    dispatcher_events_sender: Sender<RouterEvent>,
    /// The number the connection is registered under.
    remote_connection_id: u64,
    /// Set by the first report. Every report after it does nothing.
    has_reported: std::sync::atomic::AtomicBool,
}

impl RemoteConnectionEndReport {
    /// A report for the connection registered under `remote_connection_id`, not yet made.
    fn from_sender_and_connection_id(
        dispatcher_events_sender: Sender<RouterEvent>,
        remote_connection_id: u64,
    ) -> RemoteConnectionEndReport {
        RemoteConnectionEndReport {
            dispatcher_events_sender,
            remote_connection_id,
            has_reported: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Report the connection ended, unless something already has.
    fn report_once(&self) {
        if self.has_reported.swap(true, Ordering::AcqRel) {
            return;
        }
        report_remote_connection_ended(&self.dispatcher_events_sender, self.remote_connection_id);
    }
}

/// Put one question on the dispatcher's queue and wait for its response.
///
/// `None` when the dispatcher is gone or hung up without answering.
fn ask_router_dispatcher<Response>(
    dispatcher_events_sender: &Sender<RouterEvent>,
    build_admission_question: impl FnOnce(Sender<Response>) -> AdmissionAsk,
) -> Option<Response> {
    let (response_sender, response_receiver) = mpsc::channel();
    dispatcher_events_sender
        .send(RouterEvent::Admission(build_admission_question(
            response_sender,
        )))
        .ok()?;
    response_receiver.recv().ok()
}

/// Write one [`REMOTE_REFUSED`] frame, giving the write until `refusal_deadline`.
///
/// A write that fails is dropped, and so is one whose `refusal_deadline` has
/// already passed.
fn send_refusal_with_deadline(writer: &mut (impl Write + Deadlined), refusal_deadline: Instant) {
    send_refusal_message(writer, REMOTE_REFUSED, None, refusal_deadline);
}

/// Write the [`RemoteServerFrame::Refused`] frame of `admission_refusal`, as
/// [`AdmissionRefusal`] states, giving the write until `refusal_deadline`.
/// [`REMOTE_REFUSED`] goes out with `settled_remote_protocol_version`, and every
/// other sentence without it.
///
/// Before the write, a verified caller
/// ([`AdmissionRefusal::is_caller_verified`]) takes `counted_attempt` out of the
/// count of its address. Every other caller stays counted.
fn send_admission_refusal(
    writer: &mut (impl Write + Deadlined),
    counted_attempt: CountedAttempt,
    admission_refusal: AdmissionRefusal,
    settled_remote_protocol_version: u32,
    refusal_deadline: Instant,
) {
    if admission_refusal.is_caller_verified() {
        counted_attempt.record_verified_caller();
    }
    let (refusal_message, refusal_version) = match admission_refusal {
        AdmissionRefusal::NotAdmitted => (REMOTE_REFUSED, Some(settled_remote_protocol_version)),
        AdmissionRefusal::ConnectionLimitReached => (CONNECTION_LIMIT_MESSAGE, None),
        AdmissionRefusal::GrantConnectionLimitReached => (GRANT_CONNECTION_LIMIT_MESSAGE, None),
        AdmissionRefusal::NotChecked | AdmissionRefusal::NotServed => {
            (CONNECTION_NOT_SERVED_MESSAGE, None)
        }
        AdmissionRefusal::RouterRestarting => (ROUTER_RESTARTING_MESSAGE, None),
    };
    send_refusal_message(writer, refusal_message, refusal_version, refusal_deadline);
}

/// Write one [`RemoteServerFrame::Refused`] frame carrying `refusal_message`
/// and `settled_remote_protocol_version`, giving the write until
/// `refusal_deadline`.
fn send_refusal_message(
    writer: &mut (impl Write + Deadlined),
    refusal_message: &str,
    settled_remote_protocol_version: Option<u32>,
    refusal_deadline: Instant,
) {
    writer.set_deadline(Some(refusal_deadline));
    let _ = send_remote_frame(
        writer,
        &RemoteServerFrame::Refused {
            message: refusal_message.to_string(),
            remote_protocol_version: settled_remote_protocol_version,
            server_remote_protocol_versions: None,
        },
    );
}

/// Count `counted_attempt`, which [`CountedAttempt::mark_failed`] counted, as
/// a version refusal, then [`write_version_refusal`].
fn send_version_refusal(
    writer: &mut (impl Write + Deadlined),
    counted_attempt: CountedAttempt,
    caller_minimum_remote_version: u32,
    caller_maximum_remote_version: u32,
    refusal_deadline: Instant,
) {
    counted_attempt.mark_version_refused();
    write_version_refusal(
        writer,
        caller_minimum_remote_version,
        caller_maximum_remote_version,
        refusal_deadline,
    );
}

/// Write one [`RemoteServerFrame::Refused`] frame carrying
/// [`format_version_refusal`] for the caller's range and this build's range
/// as `server_remote_protocol_versions`, giving the write until
/// `refusal_deadline`.
fn write_version_refusal(
    writer: &mut (impl Write + Deadlined),
    caller_minimum_remote_version: u32,
    caller_maximum_remote_version: u32,
    refusal_deadline: Instant,
) {
    writer.set_deadline(Some(refusal_deadline));
    let _ = send_remote_frame(
        writer,
        &RemoteServerFrame::Refused {
            message: format_version_refusal(
                caller_minimum_remote_version,
                caller_maximum_remote_version,
            ),
            remote_protocol_version: None,
            server_remote_protocol_versions: Some((
                MIN_REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
            )),
        },
    );
}

/// Write one [`REMOTE_REFUSED`] frame, replacing whatever deadline `writer`
/// holds with [`REFUSAL_WINDOW_DURATION`] counted from now.
///
/// For a caller that is already admitted, whose halves carry no deadline. A
/// caller still inside the admission window is refused with
/// [`send_refusal_with_deadline`], which ends the write at that window's end.
fn send_refusal(writer: &mut (impl Write + Deadlined)) {
    send_refusal_with_deadline(writer, Instant::now() + REFUSAL_WINDOW_DURATION);
}

/// Read one frame: a 4-byte big-endian length, then that many bytes of JSON.
///
/// A stream whose peer is gone before the first byte is
/// [`RemoteClientFrameRead::HungUp`]. The length is checked against
/// `maximum_frame_byte_count` before the payload buffer is allocated. Callers pass [`REMOTE_HELLO_MAX_BYTE_COUNT`] before
/// admission and [`MAX_FRAME_BYTE_COUNT`] after it. A length over
/// `maximum_frame_byte_count` is [`RemoteClientFrameRead::Closed`] and reads no
/// payload. A payload that is not a [`RemoteClientFrame`] and reads as a
/// [`PreviousReleaseRemoteClientFrame`] is [`RemoteClientFrameRead::PreviousReleaseHello`].
fn read_client_frame<Reader: Read>(
    reader: &mut Reader,
    maximum_frame_byte_count: u32,
) -> RemoteClientFrameRead {
    let mut length_bytes = [0u8; 4];
    if let Err(read_error) = reader.read_exact(&mut length_bytes[..1]) {
        return if is_peer_gone_error(&read_error) {
            RemoteClientFrameRead::HungUp
        } else {
            RemoteClientFrameRead::Closed
        };
    }
    if reader.read_exact(&mut length_bytes[1..]).is_err() {
        return RemoteClientFrameRead::Closed;
    }
    let payload_byte_count = u32::from_be_bytes(length_bytes);
    if payload_byte_count > maximum_frame_byte_count {
        return RemoteClientFrameRead::Closed;
    }
    let mut payload_bytes = vec![0u8; payload_byte_count as usize];
    if reader.read_exact(&mut payload_bytes).is_err() {
        return RemoteClientFrameRead::Closed;
    }
    if let Ok(remote_client_frame) = serde_json::from_slice(&payload_bytes) {
        return RemoteClientFrameRead::Frame(remote_client_frame);
    }
    match serde_json::from_slice(&payload_bytes) {
        Ok(PreviousReleaseRemoteClientFrame::Hello {
            minimum_remote_version,
            maximum_remote_version,
        }) => RemoteClientFrameRead::PreviousReleaseHello {
            minimum_remote_version,
            maximum_remote_version,
        },
        Err(_) => RemoteClientFrameRead::Unreadable,
    }
}

/// Serialize `remote_server_frame` as one frame and write all its bytes.
///
/// The frame has a 4-byte big-endian length followed by the JSON payload.
///
/// # Errors
/// The JSON encoder's own failure, `the answer is larger than a frame can
/// carry` for a payload past `u32::MAX` bytes, and whatever the writer reports.
fn send_remote_frame<Writer: Write>(
    writer: &mut Writer,
    remote_server_frame: &RemoteServerFrame,
) -> io::Result<()> {
    let payload_bytes = serde_json::to_vec(remote_server_frame)?;
    let frame_byte_count = u32::try_from(payload_bytes.len())
        .map_err(|_| io::Error::other("the answer is larger than a frame can carry"))?;
    let mut frame_bytes = Vec::with_capacity(payload_bytes.len() + 4);
    frame_bytes.extend_from_slice(&frame_byte_count.to_be_bytes());
    frame_bytes.extend_from_slice(&payload_bytes);
    writer.write_all(&frame_bytes)
}

#[cfg(test)]
mod tests;
