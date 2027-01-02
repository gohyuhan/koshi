//! What a remote client and the machine serving it say to each other over the
//! TLS stream, before any session is reached.
//!
//! The client opens with [`Hello`](crate::remote_wire::RemoteClientFrame::Hello),
//! which names the remote protocol versions it speaks, the session protocol
//! versions it speaks, and the secret from a grant. The server settles the
//! remote protocol version from the first pair: the highest both ends speak.
//! The second pair it relays, unread, into the session-plane Hello it sends on
//! the client's behalf; the session server refuses a mismatch there by name.
//! The server answers [`Welcome`](crate::remote_wire::RemoteServerFrame::Welcome)
//! carrying the settled remote protocol version, or
//! [`Refused`](crate::remote_wire::RemoteServerFrame::Refused). After that the
//! client either lists the sessions its secret reaches, or asks to attach to
//! one. [`open_remote_connection`](crate::remote_wire::open_remote_connection)
//! is the dialling side of that opening: it dials, sends the Hello and reads
//! the one frame answering it, all inside one deadline.
//!
//! A client that holds a transfer ticket opens a transfer connection with
//! [`TransferHello`](crate::remote_wire::RemoteClientFrame::TransferHello) in
//! place of the Hello. The server answers it as it answers a Hello, and then
//! carries the stream to the session of the attach that the ticket came from,
//! timed by that attach's `link_timeout_ms`.
//!
//! A client opens a forward connection with
//! [`ForwardHello`](crate::remote_wire::RemoteClientFrame::ForwardHello) in
//! place of the Hello. The hello names the remote protocol versions, a
//! forward credential (a transfer ticket or a grant secret), and, on a
//! return dial, a forward return. The server answers
//! [`ForwardAdmitted`](crate::remote_wire::RemoteServerFrame::ForwardAdmitted)
//! with the settled remote protocol version, a new forward resume token, and
//! on a return the router took back, the router's stream resume: the
//! resume counts of each stream it still holds, and the highest viewer
//! stream id it has seen. The bytes after that answer are the stream frames of
//! `crate::forward_stream`. One refusal sentence answers a credential the
//! server does not admit, as it answers a Hello.
//!
//! A client opens a file service connection with
//! [`FileServiceHello`](crate::remote_wire::RemoteClientFrame::FileServiceHello)
//! in place of the Hello. It names the remote protocol versions and the
//! secret of a whole-machine grant. The server answers
//! [`FileServiceAdmitted`](crate::remote_wire::RemoteServerFrame::FileServiceAdmitted)
//! with the settled remote protocol version. The bytes after that answer are
//! the stream frames of `crate::forward_stream`. A dropped link ends the
//! connection and every call on it. The client dials again and asks again.
//!
//! A device that has an invite code and no grant opens with
//! [`RedeemInvite`](crate::remote_wire::RemoteClientFrame::RedeemInvite) in place
//! of the Hello. The server answers
//! [`InviteRedeemed`](crate::remote_wire::RemoteServerFrame::InviteRedeemed) once
//! the grant is saved, or
//! [`InviteRefused`](crate::remote_wire::RemoteServerFrame::InviteRefused) with
//! the reason, and closes the connection. The device then opens a new
//! connection with a Hello and its own secret.
//!
//! A device that has no code, and that an invite names as a Tailscale device,
//! opens with [`CollectInvite`](crate::remote_wire::RemoteClientFrame::CollectInvite).
//! The server asks its own Tailscale which device the connection comes from. It
//! answers [`InviteCollected`](crate::remote_wire::RemoteServerFrame::InviteCollected)
//! with an invite code, or
//! [`CollectRefused`](crate::remote_wire::RemoteServerFrame::CollectRefused) with
//! the reason, and closes the connection. The device then uses the code with a
//! `RedeemInvite` on a new connection.
//! [`request_invite_collect`](crate::remote_wire::request_invite_collect) is the
//! dialling side of it, and the one dial that can accept a certificate with no
//! fingerprint to compare.
//!
//! Once an [`Attach`](crate::remote_wire::RemoteClientFrame::Attach) or an
//! [`OpenTransfer`](crate::remote_wire::RemoteClientFrame::OpenTransfer) is
//! admitted, the server opens the session and sends one
//! [`Bridged`](crate::remote_wire::RemoteServerFrame::Bridged), which carries
//! the attach's transfer ticket after an `Attach` and no ticket after an
//! `OpenTransfer`. These frames stop there. The next bytes on the stream are
//! the session server's own answer frames, carried through unparsed. From then
//! on the server ends the stream once a socket write to the client takes no
//! byte, or a socket read from the client gets no byte, for the frame's
//! `link_timeout_ms`. A socket read before the client's first byte after the
//! frame waits for the larger of that and 20 seconds. An `Attach` or an
//! `OpenTransfer` that names no session the secret reaches gets one
//! [`SessionNotReached`](crate::remote_wire::RemoteServerFrame::SessionNotReached)
//! with the sessions the secret does reach, and the connection closes.
//!
//! One grant holds at most
//! [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`](crate::remote_wire::MAX_LIVE_TRANSFER_CONNECTION_COUNT)
//! transfer connections, counted across the `TransferHello` connections of
//! all its attaches and its `OpenTransfer` connections. A transfer connection
//! that arrives over that count gets one
//! [`TransferWaiting`](crate::remote_wire::RemoteServerFrame::TransferWaiting)
//! before its `Welcome` or its `Bridged`, and waits until one of them ends.
//!
//! A command typed with `--remote` sends its Hello and one
//! [`Request`](crate::remote_wire::RemoteClientFrame::Request) back to back. The
//! server picks the session, runs the request and answers with one
//! [`RequestAnswer`](crate::remote_wire::RemoteServerFrame::RequestAnswer).
//!
//! Every [`Refused`](crate::remote_wire::RemoteServerFrame::Refused) carries the
//! same sentence,
//! [`REMOTE_REFUSED`](crate::remote_wire::REMOTE_REFUSED), but five: a remote
//! protocol range that does not overlap; an attach or a request that arrives
//! while the router is about to restart into a new build, which carries
//! [`ROUTER_RESTARTING_MESSAGE`](crate::router::ROUTER_RESTARTING_MESSAGE);
//! an attach to a session the secret reaches that does not answer, which
//! carries
//! [`SESSION_NOT_ANSWERING_MESSAGE`](crate::remote_wire::SESSION_NOT_ANSWERING_MESSAGE);
//! a secret that the server admits while it holds as many connections as it
//! can, which carries
//! [`CONNECTION_LIMIT_MESSAGE`](crate::remote_wire::CONNECTION_LIMIT_MESSAGE);
//! and a connection that the server could not check or serve, which carries
//! [`CONNECTION_NOT_SERVED_MESSAGE`](crate::remote_wire::CONNECTION_NOT_SERVED_MESSAGE).

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use koshi_core::command::{CliExitCode, CommandResult, SessionEndReport};
use koshi_core::command_target::{DetachTarget, SessionReference, SessionRequest, SessionTarget};
use koshi_core::discovery::{ServerVersionReport, SessionOverview};
use koshi_core::ids::{ClientId, PaneId, SessionId};
use koshi_core::session_start::SessionStartId;

use crate::error::IpcError;
use crate::invite_code::InviteCode;
use crate::protocol::ConnectionToken;
use crate::remote_invites::{CollectRefusal, InviteRefusal};
use crate::router::{SessionSelector, ROUTER_RESTARTING_MESSAGE};
use crate::tls::{self, ReachedTlsStream, TlsReader};
use crate::transfer::TransferStop;
use crate::transport::{build_frame_halves, read_message, write_message, FrameReader, FrameWriter};

/// The highest remote protocol version this build speaks, and the one it uses
/// when the caller speaks it too.
///
/// The value and the rule it follows live in
/// [`koshi_core::compat::REMOTE_PROTOCOL`].
pub const REMOTE_PROTOCOL_VERSION: u32 = koshi_core::compat::REMOTE_PROTOCOL.maximum_version;

/// The lowest remote protocol version this build serves. A caller whose
/// highest is below it is refused.
pub const MIN_REMOTE_PROTOCOL_VERSION: u32 = koshi_core::compat::REMOTE_PROTOCOL.minimum_version;

/// How many transfer connections one grant holds at once: 4. A transfer
/// connection is one that a [`RemoteClientFrame::TransferHello`] or a
/// [`RemoteClientFrame::OpenTransfer`] opened.
pub const MAX_LIVE_TRANSFER_CONNECTION_COUNT: u32 = 4;

/// The largest first frame the server accepts before a connection is
/// admitted: 32 KiB.
///
/// The cap covers the first frame of every remote connection.
///
/// A `ForwardHello` that returns carries up to 256 resume counts. One count
/// at the largest values is 125 bytes:
/// `{"stream_id":4294967295,"written_byte_count":18446744073709551615,"received_byte_count":18446744073709551615,"is_open":false}`.
/// 256 counts with their separators are 32255 bytes. The credential, the
/// resume token, the highest seen stream id, and the frame keys add under
/// 400 bytes. A test pins the exact encoded size of the largest such hello.
pub const REMOTE_HELLO_MAX_BYTE_COUNT: u32 = 32 * 1024;

/// How long the server counts one address's connection attempts over: 60 s.
pub const RATE_WINDOW_DURATION: Duration = Duration::from_secs(60);

/// How many connections from one address may be refused for speaking no
/// common remote protocol version, inside [`RATE_WINDOW_DURATION`], before the
/// server closes the rest of that address before their TLS handshake: 60. An
/// address with more than 60 such refusals is closed, whatever it presents.
///
/// Such a refusal does not count against [`MAX_UNADMITTED_ATTEMPT_COUNT`]. A
/// refused connection whose secret reaches a grant counts as a verified
/// caller, and not as such a refusal.
pub const MAX_VERSION_REFUSAL_COUNT: u32 = 60;

/// How many connections from one address may be inside the admission window,
/// an IPv6 address counting as its /64 network,
/// or have left it without being admitted, inside [`RATE_WINDOW_DURATION`]
/// before the server closes the rest before their TLS handshake: 10.
///
/// A connection whose secret, ticket or invite is accepted leaves the count of
/// its address, and so does every connection from that address that sent
/// nothing: one still open, or one the caller closed. That holds when the
/// server then refuses the connection with [`CONNECTION_LIMIT_MESSAGE`], with
/// [`ROUTER_RESTARTING_MESSAGE`], or with [`CONNECTION_NOT_SERVED_MESSAGE`]
/// because it could not make what serves the connection. A connection refused
/// for its remote protocol version leaves the count too, and is counted against
/// [`MAX_VERSION_REFUSAL_COUNT`]. Every other connection
/// that sent something stays counted until the window passes, one whose secret
/// the server could not check included.
pub const MAX_UNADMITTED_ATTEMPT_COUNT: u32 = 10;

/// How many connections may be inside the server's admission window at once,
/// across every address: 64.
///
/// A connection is counted from the moment the server accepts it until its
/// secret is admitted or it goes away. When one arrives over this count, the
/// server closes the oldest waiting connection of the address that holds the
/// most, an IPv6 address counting as its /64 network, without a handshake. An
/// admitted connection is not counted here; the server's limits on live remote
/// connections count it instead.
pub const MAX_ADMISSION_COUNT: usize = 64;

/// The one sentence every refusal carries: a wrong secret, a revoked one, an
/// expired one, a session that does not exist, and a session the secret holds
/// no grant for all carry it.
///
/// The refusal of a Hello whose remote protocol version the server settled
/// also carries that version in
/// [`RemoteServerFrame::Refused::remote_protocol_version`]. That refusal is the
/// same for every secret the server does not admit.
///
/// A remote protocol range that does not overlap carries
/// [`format_version_refusal`] instead, an attach that arrives while the
/// router is about to restart carries
/// [`ROUTER_RESTARTING_MESSAGE`],
/// an attach to a session that does not answer carries
/// [`SESSION_NOT_ANSWERING_MESSAGE`], an admitted secret on a full server
/// carries [`CONNECTION_LIMIT_MESSAGE`], an admitted secret whose grant holds
/// [`MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT`] connections carries
/// [`GRANT_CONNECTION_LIMIT_MESSAGE`], and a connection that the server could
/// not check or serve carries [`CONNECTION_NOT_SERVED_MESSAGE`].
pub const REMOTE_REFUSED: &str = "this server did not admit the connection";

/// The sentence a caller gets when its secret is admitted and the server
/// already holds as many remote connections as it can. A caller whose secret is
/// not admitted gets [`REMOTE_REFUSED`] from a full server too.
pub const CONNECTION_LIMIT_MESSAGE: &str =
    "this server holds as many remote connections as it can; try again when one of them ends";

/// How many remote connections the server holds admitted at once under one
/// grant: 32. Attach, transfer, forward, file service and waiting connections
/// all count.
pub const MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT: usize = 32;

/// The sentence a caller gets when its secret is admitted and the server
/// already holds [`MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT`] connections
/// under the same grant.
pub const GRANT_CONNECTION_LIMIT_MESSAGE: &str =
    "this server holds 32 remote connections for this invite; try again when one of them ends";

/// The sentence a caller gets when the server could not read its grants, could
/// not make what serves the connection, or is stopping. It says nothing about the
/// secret.
pub const CONNECTION_NOT_SERVED_MESSAGE: &str =
    "this server could not check or serve the connection; try again";

/// Whether `refusal_message` is a refusal that says nothing against the secret, and
/// that the same dial may not get again: [`CONNECTION_LIMIT_MESSAGE`],
/// [`GRANT_CONNECTION_LIMIT_MESSAGE`], [`CONNECTION_NOT_SERVED_MESSAGE`] and
/// [`ROUTER_RESTARTING_MESSAGE`].
///
/// [`REMOTE_REFUSED`] gives `false`.
#[must_use]
pub fn is_retryable_refusal(refusal_message: &str) -> bool {
    [
        CONNECTION_LIMIT_MESSAGE,
        GRANT_CONNECTION_LIMIT_MESSAGE,
        CONNECTION_NOT_SERVED_MESSAGE,
        ROUTER_RESTARTING_MESSAGE,
    ]
    .contains(&refusal_message)
}

/// The sentence an admitted caller gets when the session its Attach names,
/// which its secret reaches, cannot be opened: the session's endpoint file
/// cannot be read, its socket cannot be reached, another OS user serves it,
/// or the Hello sent on the caller's behalf cannot be written.
pub const SESSION_NOT_ANSWERING_MESSAGE: &str = "the session did not answer";

/// The refusal a caller gets when no remote protocol version suits both ends,
/// naming this server's range, then the caller's, then the next step.
///
/// Example — a caller speaking 2 to 2 against a build speaking 4 to 4 reads
/// `"this server speaks remote protocol versions 4 to 4 and your koshi speaks
/// 2 to 2. Install the same koshi version on both machines."`.
#[must_use]
pub fn format_version_refusal(
    caller_minimum_remote_version: u32,
    caller_maximum_remote_version: u32,
) -> String {
    format!(
        "this server speaks remote protocol versions {MIN_REMOTE_PROTOCOL_VERSION} to \
         {REMOTE_PROTOCOL_VERSION} and your koshi speaks {caller_minimum_remote_version} to \
         {caller_maximum_remote_version}. Install the same koshi version on both machines."
    )
}

/// One message from a remote client to the machine serving it.
///
/// A field this build does not know is ignored. A client that adds one still
/// decodes here. Every field below but `link_timeout_ms` is required: a
/// misspelled name is the missing-field error for the name it displaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteClientFrame {
    /// Opens the stream: names the remote protocol versions and the session
    /// protocol versions the client speaks, and presents the secret from a
    /// grant. Sent before any other frame.
    ///
    /// The server settles the remote protocol version from
    /// `minimum_remote_version` and `maximum_remote_version`. It carries
    /// `minimum_protocol_version` and `maximum_protocol_version` into the
    /// session-plane Hello it sends for this client, and never reads them
    /// itself.
    Hello {
        /// The lowest remote protocol version the client speaks.
        minimum_remote_version: u32,
        /// The highest remote protocol version the client speaks.
        maximum_remote_version: u32,
        /// The lowest session protocol version the client speaks.
        minimum_protocol_version: u32,
        /// The highest session protocol version the client speaks.
        maximum_protocol_version: u32,
        /// The secret the operator handed out with a grant.
        connection_token: ConnectionToken,
    },
    /// List the sessions this secret reaches.
    List,
    /// Opens a transfer connection: names the remote protocol versions and the
    /// session protocol versions the client speaks, and presents the transfer
    /// ticket a [`RemoteServerFrame::Bridged`] handed this client. Sent in
    /// place of a [`Hello`](Self::Hello), before any other frame. The server
    /// carries the stream to the session of the attach that minted the
    /// ticket, while that attach lives.
    TransferHello {
        /// The lowest remote protocol version the client speaks.
        minimum_remote_version: u32,
        /// The highest remote protocol version the client speaks.
        maximum_remote_version: u32,
        /// The lowest session protocol version the client speaks.
        minimum_protocol_version: u32,
        /// The highest session protocol version the client speaks.
        maximum_protocol_version: u32,
        /// The ticket from the attach's `Bridged`.
        transfer_ticket: ConnectionToken,
    },
    /// Opens a forward connection: names the remote protocol versions the
    /// client speaks, presents what admits the connection, and, on a return
    /// after a dropped link, presents the last resume token with the resume
    /// count of each stream the client still holds. Sent in place of a
    /// [`Hello`](Self::Hello), before any other frame. The server answers
    /// [`ForwardAdmitted`](RemoteServerFrame::ForwardAdmitted), and the
    /// connection then carries stream frames only.
    ForwardHello {
        /// The lowest remote protocol version the client speaks.
        minimum_remote_version: u32,
        /// The highest remote protocol version the client speaks.
        maximum_remote_version: u32,
        /// What admits the connection.
        forward_credential: ForwardCredential,
        /// Present when the client returns after a dropped link; absent on a
        /// first dial. Left off the wire when `None`; absent, it reads as
        /// `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forward_return: Option<ForwardReturn>,
    },
    /// Opens a file service connection: names the remote protocol versions
    /// the client speaks and the secret of a whole-machine grant. Sent in
    /// place of a [`Hello`](Self::Hello), before any other frame. The server
    /// answers [`FileServiceAdmitted`](RemoteServerFrame::FileServiceAdmitted),
    /// and the connection then carries stream frames only.
    FileServiceHello {
        /// The lowest remote protocol version the client speaks.
        minimum_remote_version: u32,
        /// The highest remote protocol version the client speaks.
        maximum_remote_version: u32,
        /// The secret of a whole-machine grant of a saved server.
        connection_token: ConnectionToken,
    },
    /// Uses an invite: names the remote protocol versions the device speaks,
    /// presents the one-time secret of the invite code, and hands over the hash
    /// of the lasting secret the device made. Sent in place of a
    /// [`Hello`](Self::Hello), before any other frame. A device that got no
    /// answer sends the same frame again, and gets the same grant.
    RedeemInvite {
        /// The lowest remote protocol version the device speaks.
        minimum_remote_version: u32,
        /// The highest remote protocol version the device speaks.
        maximum_remote_version: u32,
        /// The one-time secret of the invite code.
        invite_secret: ConnectionToken,
        /// The host name of the device. The server names the grant after it
        /// when the invite carries no name.
        device_name: String,
        /// The sha256 of the lasting secret the device made, as 64 lowercase
        /// hex characters. The secret itself is not sent.
        granted_token_hash: String,
        /// The sha256 of the lasting secret the device already held on this
        /// server, or `None` when it held none. The new grant takes the place
        /// of that one. Left off the wire when `None`; absent, it reads as
        /// `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_token_hash: Option<String>,
    },
    /// Asks for the invite that waits for this Tailscale device. The frame names
    /// no device: the server learns it from its own Tailscale. Sent in place of a
    /// [`Hello`](Self::Hello), before any other frame. Each answer that carries
    /// a code ends the code of the answer before it.
    CollectInvite {
        /// The lowest remote protocol version the device speaks.
        minimum_remote_version: u32,
        /// The highest remote protocol version the device speaks.
        maximum_remote_version: u32,
        /// The sha256 of the lasting secret the device holds on this server, as
        /// 64 lowercase hex characters, or `None` when it holds none. Left off
        /// the wire when `None`; absent, it reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_token_hash: Option<String>,
    },
    /// Open a transfer connection to one session, with no attach and no
    /// ticket: the connection a script's `koshi download --remote` and
    /// `koshi upload --remote` move files over.
    OpenTransfer {
        /// Which session to open.
        session_selector: SessionSelector,
        /// The client's link timeout, in milliseconds, with the meaning the
        /// same field of [`Attach`](Self::Attach) has. Left off the wire when
        /// `None`; absent, it reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_timeout_ms: Option<u32>,
    },
    /// Run one request of a command typed on the caller's machine. The server
    /// picks the session it names, among the sessions the secret reaches, and
    /// answers with one [`RequestAnswer`](RemoteServerFrame::RequestAnswer).
    /// A caller may send it right after its Hello, before the `Welcome`
    /// arrives.
    Request(Box<RemoteRequest>),
    /// Attach to one session.
    Attach {
        /// Which session to attach to.
        session_selector: SessionSelector,
        /// The client's link timeout, in milliseconds. Once the server
        /// carries the stream to the session, each socket write to the client
        /// waits at most this long for the client to take a byte. Each socket
        /// read from the client waits at most the larger of this and 20
        /// seconds for the client's first byte, and at most this long after
        /// it. A wait past it ends the stream. A value below `1000` is refused.
        /// `None` sets no limit. Left off the wire when `None`; absent, it
        /// reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_timeout_ms: Option<u32>,
    },
}

/// What one command typed with `--remote` asks the server to do.
///
/// A secret of one session reaches that session alone: every other session of
/// the machine is answered as one that does not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteRequest {
    /// Run an action verb in the session `session_target` picks.
    RunInSession {
        /// The flags that choose the session.
        session_target: SessionTarget,
        /// The client that rides on the command's source, for a command that
        /// carries no client of its own.
        source_client_id: Option<ClientId>,
        /// What the session runs.
        session_request: SessionRequest,
    },
    /// List the TCP ports that the processes under a pane listen on.
    ListPaneListeningPorts {
        /// The session that holds the pane, or `None` to find it by the pane.
        session_reference: Option<SessionReference>,
        /// The pane.
        pane_id: PaneId,
    },
    /// Describe the sessions a `--session` flag names, or every session for
    /// `None`.
    DescribeSessions {
        /// The session to describe.
        session_reference: Option<SessionReference>,
    },
    /// Detach clients of a session.
    Detach {
        /// The clients to detach.
        detach_target: DetachTarget,
    },
    /// End a session with every process under it.
    KillSession {
        /// The session to end, or `None` for the only running session.
        session_reference: Option<SessionReference>,
    },
    /// List the koshi build each koshi server of the machine runs.
    ListServerVersions {
        /// The session to ask, or `None` for the router and every session.
        session_reference: Option<SessionReference>,
    },
    /// Start a session, or give the one that an earlier request with the same
    /// `session_start_id` and the same grant started. A grant of one session
    /// is refused.
    StartSession {
        /// The id the viewer made for this start.
        session_start_id: SessionStartId,
        /// The `--profile` name the session opens, read on the server.
        profile: Option<String>,
        /// Whether this request is sent again after an answer that did not
        /// arrive. Such a request starts no session while a session of the
        /// server does not answer.
        is_sent_again: bool,
    },
}

/// What the server answers to one [`RemoteRequest`] that ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteRequestAnswer {
    /// The result of a `RunInSession` or a `Detach`: applied, or rejected by
    /// the session.
    CommandResult(CommandResult),
    /// The ports of a `ListPaneListeningPorts`.
    PaneListeningPorts {
        /// The ports, as the session reports them.
        ports: Vec<u16>,
    },
    /// The sessions of a `DescribeSessions`.
    Sessions {
        /// The sessions that answered, sorted by name and then by id.
        session_overviews: Vec<SessionOverview>,
        /// How many running sessions did not answer.
        unasked_session_count: usize,
        /// How many paths the listing of sessions could not read.
        unread_path_count: usize,
    },
    /// How a `KillSession` ended the session.
    SessionEnded(SessionEndReport),
    /// The builds of a `ListServerVersions`.
    ServerVersions(ServerVersionReport),
    /// The session of a `StartSession`.
    SessionStarted(StartedSession),
    /// Why a `StartSession` started no session.
    SessionNotStarted(SessionStartRefusal),
}

/// A new id for one start of a session: a random UUID.
///
/// # Panics
/// When the system gives no random bytes.
#[must_use]
pub fn generate_session_start_id() -> SessionStartId {
    let mut random_bytes = [0u8; 16];
    getrandom::fill(&mut random_bytes)
        .expect("every supported platform provides the system random source");
    SessionStartId(uuid::Builder::from_random_bytes(random_bytes).into_uuid())
}

/// The session a `StartSession` started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedSession {
    /// The session's stable id.
    pub session_id: SessionId,
    /// The session's generated display name.
    pub session_name: String,
}

/// Why a server started no session for a `StartSession`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStartRefusal {
    /// The grant of the caller reaches one session.
    OneSessionGrant,
    /// The session did not start. The text says why.
    NotStarted {
        /// The reason, as the server words it.
        reason: String,
    },
}

impl RemoteRequest {
    /// Whether this request changes nothing on the server: it lists or describes.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        match self {
            RemoteRequest::ListPaneListeningPorts { .. }
            | RemoteRequest::DescribeSessions { .. }
            | RemoteRequest::ListServerVersions { .. } => true,
            RemoteRequest::RunInSession { .. }
            | RemoteRequest::Detach { .. }
            | RemoteRequest::KillSession { .. }
            | RemoteRequest::StartSession { .. } => false,
        }
    }
}

impl RemoteRequestAnswer {
    /// The name of this answer's variant, such as `CommandResult`.
    #[must_use]
    pub fn get_wire_name(&self) -> &'static str {
        match self {
            RemoteRequestAnswer::CommandResult(_) => "CommandResult",
            RemoteRequestAnswer::PaneListeningPorts { .. } => "PaneListeningPorts",
            RemoteRequestAnswer::Sessions { .. } => "Sessions",
            RemoteRequestAnswer::SessionEnded(_) => "SessionEnded",
            RemoteRequestAnswer::ServerVersions(_) => "ServerVersions",
            RemoteRequestAnswer::SessionStarted(_) => "SessionStarted",
            RemoteRequestAnswer::SessionNotStarted(_) => "SessionNotStarted",
        }
    }
}

/// The sessions that the secret of one connection reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionListing {
    /// The sessions, in name then session id order.
    pub session_rows: Vec<RemoteSessionRow>,
    /// Whether the secret reaches every session of the user who gave it.
    /// `false` for a secret of one session.
    pub has_whole_machine_grant: bool,
    /// How many sessions the secret reaches run and have not said their name,
    /// so `session_rows` leaves them out. On a `SessionNotReached` that
    /// answers a session id, only the session with that id counts.
    pub unanswered_session_count: usize,
}

/// Why one [`RemoteRequest`] did not run, or gave no result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRequestFailure {
    /// The code the command exits with.
    pub exit_code: CliExitCode,
    /// The failure, as the same command typed on the server prints it after
    /// `koshi: `.
    pub message: String,
}

/// What admits a forward connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardCredential {
    /// The transfer ticket a `Bridged` frame handed an attached terminal.
    TransferTicket(ConnectionToken),
    /// The secret of a saved server's grant, for a command the person runs
    /// on the viewer machine.
    GrantSecret(ConnectionToken),
}

/// What a returning client presents: the token the last `ForwardAdmitted`
/// carried, and the client's stream resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardReturn {
    /// The token the last `ForwardAdmitted` carried.
    pub forward_resume_token: ConnectionToken,
    /// The streams the client still holds, and the highest router stream
    /// id the client has seen.
    pub stream_resume: StreamResume,
}

/// One side's stream resume of a forward connection: the resume counts of
/// each stream it still holds, and the highest stream id the other side
/// opened that it has seen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamResume {
    /// For each stream this side still holds: its resume counts.
    pub stream_resume_counts: Vec<StreamResumeCount>,
    /// The highest stream id the other side opened that this side has
    /// seen an `OpenStream` for, or `0` when it has seen none. A stream
    /// the other side opened with a higher id never reached this side.
    pub highest_seen_peer_stream_id: u32,
}

/// The resume counts of one stream, from one side of a forward connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamResumeCount {
    /// The stream the counts belong to.
    pub stream_id: u32,
    /// How many bytes this side wrote to its own socket for the stream.
    pub written_byte_count: u64,
    /// How many bytes this side received off the link for the stream: the
    /// written count plus the bytes still queued for the socket.
    pub received_byte_count: u64,
    /// Whether both ends of the stream stand connected on this side.
    /// `false` while this side waits for the other side's answer to its
    /// open, or still connects a stream the other side opened.
    pub is_open: bool,
}

/// One message from the machine serving a remote client back to it.
///
/// A field this build does not know is ignored. A server that adds one still
/// decodes here. Every field below but `remote_protocol_version` and
/// `server_remote_protocol_versions` on `Refused`, and `resumed_streams`
/// on `ForwardAdmitted`, is required: a misspelled
/// name is the missing-field error for the name it displaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteServerFrame {
    /// Answers [`RemoteClientFrame::Hello`]: the stream is open.
    Welcome {
        /// The remote protocol version both ends settled on: the highest they
        /// both speak.
        remote_protocol_version: u32,
        /// How long the grant that admitted this connection still works, or
        /// `None` for a grant with no end. A revoke can end the grant before
        /// it.
        #[serde(deserialize_with = "Option::deserialize")]
        access_term: Option<AccessTerm>,
    },
    /// The stream is not open, or the frame is not served.
    Refused {
        /// [`REMOTE_REFUSED`]; the sentence [`format_version_refusal`] builds
        /// when no remote protocol version suits both ends;
        /// [`ROUTER_RESTARTING_MESSAGE`]
        /// for an attach that arrives while the router is about to restart;
        /// [`SESSION_NOT_ANSWERING_MESSAGE`] for an attach to a session that
        /// does not answer; [`CONNECTION_LIMIT_MESSAGE`] for an admitted secret
        /// on a full server; [`GRANT_CONNECTION_LIMIT_MESSAGE`] for an admitted
        /// secret whose grant holds as many connections as it may; or
        /// [`CONNECTION_NOT_SERVED_MESSAGE`] for a
        /// connection that the server could not check or serve.
        message: String,
        /// The remote protocol version the server settled from the Hello
        /// before it refused the secret, or `None` on every other refusal.
        /// koshi 0.3.0, 0.4.0 and 0.5.0 never send it. Left off the wire when
        /// `None`; absent, it reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_protocol_version: Option<u32>,
        /// The lowest and the highest remote protocol version this server
        /// speaks, on the refusal of a Hello whose versions this server does
        /// not speak, or `None` on every other refusal. koshi 0.6.0, older
        /// releases, and the v0.7.0 pre-releases leave it out. Left off the
        /// wire when `None`; absent, it reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_remote_protocol_versions: Option<(u32, u32)>,
    },
    /// Answers [`RemoteClientFrame::List`]: the sessions this secret reaches.
    Sessions(RemoteSessionListing),
    /// Answers an admitted [`RemoteClientFrame::Attach`] or
    /// [`RemoteClientFrame::OpenTransfer`] whose selector names no session
    /// this secret reaches: the sessions it does reach. A session that runs
    /// outside the grant gets the same answer as one that does not run. The
    /// connection closes after it.
    SessionNotReached(RemoteSessionListing),
    /// Sent once after an admitted [`RemoteClientFrame::Attach`] or
    /// [`RemoteClientFrame::OpenTransfer`] reached its session, right before
    /// the session's own frames.
    Bridged {
        /// After an `Attach`, the 256-bit ticket this client opens transfer
        /// connections with, as 64 lowercase hex characters. The ticket works
        /// while this attach connection lives. `None` after an
        /// `OpenTransfer`.
        transfer_ticket: Option<ConnectionToken>,
    },
    /// Answers [`RemoteClientFrame::ForwardHello`]: the forward connection
    /// is open, and the stream frames of `crate::forward_stream` follow.
    ForwardAdmitted {
        /// The remote protocol version both ends settled on: the highest they
        /// both speak.
        remote_protocol_version: u32,
        /// A new token for the next return. The router keeps only its hash.
        forward_resume_token: ConnectionToken,
        /// Present when the router took the connection back: the router's
        /// stream resume, with the streams it still holds and the highest
        /// viewer stream id it has seen.
        /// Absent on a first dial, and when the router holds nothing for the
        /// presented token: every stream the client held has ended. Left off
        /// the wire when `None`; absent, it reads as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resumed_streams: Option<StreamResume>,
    },
    /// Answers [`RemoteClientFrame::FileServiceHello`]: the file service
    /// connection is open, and the stream frames of `crate::forward_stream`
    /// follow.
    FileServiceAdmitted {
        /// The remote protocol version both ends settled on: the highest they
        /// both speak.
        remote_protocol_version: u32,
    },
    /// Answers [`RemoteClientFrame::RedeemInvite`]: the grant of the device
    /// stands. The connection closes after it.
    InviteRedeemed {
        /// The remote protocol version both ends settled on: the highest they
        /// both speak.
        remote_protocol_version: u32,
    },
    /// Answers [`RemoteClientFrame::RedeemInvite`]: the device got no grant.
    /// The connection closes after it.
    InviteRefused {
        /// Why.
        invite_refusal: InviteRefusal,
    },
    /// Answers [`RemoteClientFrame::CollectInvite`]: the invite of the device.
    /// The connection closes after it.
    InviteCollected {
        /// The code of the invite, as its text on the wire. It holds the
        /// fingerprint of the certificate that this server presents.
        invite_code: InviteCode,
    },
    /// Answers [`RemoteClientFrame::CollectInvite`]: the device gets no invite.
    /// The connection closes after it.
    CollectRefused {
        /// Why.
        collect_refusal: CollectRefusal,
    },
    /// Answers one [`RemoteClientFrame::Request`].
    RequestAnswer {
        /// One line for each session that did not answer and each part of a
        /// listing that was not asked, in the order found.
        gap_notes: Vec<String>,
        /// The answer, or why there is none.
        request_result: Result<Box<RemoteRequestAnswer>, RemoteRequestFailure>,
    },
    /// Sent once to a transfer connection that arrived while its grant already
    /// held [`MAX_LIVE_TRANSFER_CONNECTION_COUNT`] transfer connections,
    /// before the `Welcome` that answers a `TransferHello` or the `Bridged`
    /// that answers an `OpenTransfer`. The connection waits until one of them
    /// ends, then goes on as it would have. A client that closes the
    /// connection, or sends a byte, while it waits is dropped.
    TransferWaiting {
        /// How many transfer connections the grant holds: `4`.
        live_transfer_connection_count: u32,
    },
}

impl RemoteServerFrame {
    /// The name of this frame's variant, such as `Welcome`.
    #[must_use]
    pub fn get_wire_name(&self) -> &'static str {
        match self {
            RemoteServerFrame::Welcome { .. } => "Welcome",
            RemoteServerFrame::Refused { .. } => "Refused",
            RemoteServerFrame::Sessions(_) => "Sessions",
            RemoteServerFrame::SessionNotReached(_) => "SessionNotReached",
            RemoteServerFrame::Bridged { .. } => "Bridged",
            RemoteServerFrame::ForwardAdmitted { .. } => "ForwardAdmitted",
            RemoteServerFrame::FileServiceAdmitted { .. } => "FileServiceAdmitted",
            RemoteServerFrame::InviteRedeemed { .. } => "InviteRedeemed",
            RemoteServerFrame::InviteRefused { .. } => "InviteRefused",
            RemoteServerFrame::InviteCollected { .. } => "InviteCollected",
            RemoteServerFrame::CollectRefused { .. } => "CollectRefused",
            RemoteServerFrame::RequestAnswer { .. } => "RequestAnswer",
            RemoteServerFrame::TransferWaiting { .. } => "TransferWaiting",
        }
    }
}

/// An open connection to a server, with the one frame the server answered the
/// Hello with.
#[derive(Debug)]
pub struct OpenedRemoteConnection {
    /// The frames the server sends after its first one.
    pub frame_reader: FrameReader,
    /// The frames this client sends after its Hello.
    pub frame_writer: FrameWriter,
    /// The first frame the server sent.
    pub opening_answer: RemoteServerFrame,
    /// The address the connection reached, one of the addresses dialled.
    pub reached_address: String,
    /// The address of this machine that the connection leaves from.
    pub local_address: SocketAddr,
}

/// The address of this machine that the connection of `tls_reader` to
/// `reached_address` leaves from.
///
/// # Errors
/// [`IpcError::Transport`] naming `reached_address` when the system gives no
/// address.
fn read_local_address(
    tls_reader: &TlsReader,
    reached_address: &str,
) -> Result<SocketAddr, IpcError> {
    tls_reader
        .get_local_address()
        .map_err(|socket_error| IpcError::Transport {
            error_detail: format!(
                "the socket to {reached_address} did not give its address: {socket_error}"
            ),
        })
}

/// Open a TLS stream to the first of `server_addresses` that presents the
/// expected certificate, send `hello_frame` on it, and read the one frame the
/// server answers it with.
///
/// `server_addresses` holds at least one `host:port`, dialled in that order as
/// [`tls::connect_first_tls_stream`] states. `hello_frame` goes to one address
/// alone.
///
/// `expected_certificate_fingerprint` is the fingerprint the server's certificate must have.
/// `hello_frame` is written only after the server presented that certificate.
///
/// `connection_timeout` bounds the name lookup, the connect, the TLS
/// handshake, the Hello and the answer share one deadline. A server that
/// sends its answer one byte at a time is cut off at that deadline.
///
/// `reply_timeout` says how long the halves that come back may block:
///
/// - `None` — they block for as long as it takes.
/// - `Some(wait)` — every read and write on them finishes inside `wait`,
///   counted from when the answer arrives.
///
/// `transfer_stop`, when given, keeps a handle on the stream's socket from
/// the moment the TLS handshake ends
/// ([`TransferStop::register_attempt_socket`]).
///
/// `report_tls_handshake_done` runs once the TLS handshake ends and the
/// certificate passed the check, before the Hello is written.
///
/// # Errors
/// With more than one address, [`IpcError::NoServerAddressAnswered`] when no
/// address gave a TLS stream. With one address:
/// [`IpcError::ConnectRefused`] when nothing accepts the TCP connection,
/// [`IpcError::ConnectTimedOut`] when the connect deadline passes,
/// [`IpcError::TlsHandshakeClosed`] when the connection closes before the
/// handshake finishes, [`IpcError::TlsKeyExchangeRefused`] when the server
/// answers the handshake with the alert `handshake_failure`,
/// [`IpcError::TlsHandshakeFailed`] when the handshake
/// fails for another reason, and
/// [`IpcError::CertificateMismatch`] when the presented certificate does not
/// have `expected_certificate_fingerprint`. [`IpcError::Transport`] naming what failed
/// for the lookup, the stream split, the handle on the socket, the local
/// address, and a Hello or answer that ran out of time. [`IpcError::Disconnected`] when the server hung up,
/// [`IpcError::FrameTooLarge`] when its answer's length prefix is past
/// [`MAX_FRAME_BYTE_COUNT`](crate::transport::MAX_FRAME_BYTE_COUNT), and
/// [`IpcError::MalformedFrame`] when its answer does not decode.
pub fn open_remote_connection(
    server_addresses: &[String],
    expected_certificate_fingerprint: &str,
    hello_frame: &RemoteClientFrame,
    connection_timeout: Duration,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    report_tls_handshake_done: impl FnOnce(),
) -> Result<OpenedRemoteConnection, IpcError> {
    open_remote_connection_with_request(
        server_addresses,
        expected_certificate_fingerprint,
        hello_frame,
        None,
        connection_timeout,
        reply_timeout,
        transfer_stop,
        report_tls_handshake_done,
    )
}

/// Open a connection as [`open_remote_connection`] does, and write
/// `request_frame`, when given, right after `hello_frame`. The server reads it
/// once it admitted the Hello, and its answer comes after `opening_answer`.
///
/// A `request_frame` that is a [`RemoteClientFrame::Request`] that changes the
/// server ([`RemoteRequest::is_read_only`] is `false`) leaves only while
/// `transfer_stop` is not stopped. Right before it is written,
/// `transfer_stop` keeps the connection
/// ([`TransferStop::keep_attempt_connection_unless_stopped`]): a later stop
/// leaves it open, and the caller reads the answer of a request that may have
/// run. The caller ends the keep
/// ([`TransferStop::clear_attempt_connection_keep`]) once that answer is
/// read or the connection failed.
///
/// # Errors
/// What [`open_remote_connection`] gives, and with a `request_frame`,
/// [`IpcError::RequestUnanswered`] for a failure from the write of that frame
/// to the read of `opening_answer`: the request may have run.
/// [`IpcError::Transport`] reading `the request was stopped before it was
/// written` for a request that changes the server and a `transfer_stop` that
/// stopped first: the request did not leave.
#[allow(clippy::too_many_arguments)]
pub fn open_remote_connection_with_request(
    server_addresses: &[String],
    expected_certificate_fingerprint: &str,
    hello_frame: &RemoteClientFrame,
    request_frame: Option<&RemoteClientFrame>,
    connection_timeout: Duration,
    reply_timeout: Option<Duration>,
    transfer_stop: Option<&TransferStop>,
    report_tls_handshake_done: impl FnOnce(),
) -> Result<OpenedRemoteConnection, IpcError> {
    let ReachedTlsStream {
        mut tls_reader,
        mut tls_writer,
        reached_address,
        certificate_fingerprint: _,
    } = tls::connect_first_checked_tls_stream(
        server_addresses,
        Some(expected_certificate_fingerprint),
        connection_timeout,
        transfer_stop,
    )?;
    if let Some(transfer_stop) = transfer_stop {
        let attempt_socket =
            tls_reader
                .try_clone_socket()
                .map_err(|clone_error| IpcError::Transport {
                    error_detail: format!(
                        "the socket to {reached_address} could not be duplicated: {clone_error}"
                    ),
                })?;
        transfer_stop.register_attempt_socket(attempt_socket);
    }
    let local_address = read_local_address(&tls_reader, &reached_address)?;
    report_tls_handshake_done();
    write_message(&mut tls_writer, hello_frame)?;
    if let (Some(RemoteClientFrame::Request(remote_request)), Some(transfer_stop)) =
        (request_frame, transfer_stop)
    {
        let is_stopped_before_request = !remote_request.is_read_only()
            && !transfer_stop.keep_attempt_connection_unless_stopped();
        if is_stopped_before_request {
            return Err(IpcError::Transport {
                error_detail: "the request was stopped before it was written".to_string(),
            });
        }
    }
    let opening_answer = match request_frame {
        None => read_message::<RemoteServerFrame>(&mut tls_reader, false)?,
        Some(request_frame) => write_message(&mut tls_writer, request_frame)
            .and_then(|_| read_message::<RemoteServerFrame>(&mut tls_reader, false))
            .map_err(|request_failure| IpcError::RequestUnanswered {
                request_failure: Box::new(request_failure),
            })?,
    };
    let reply_deadline = reply_timeout.map(|reply_timeout| Instant::now() + reply_timeout);
    tls_reader.set_deadline(reply_deadline);
    tls_writer.set_deadline(reply_deadline);
    let (frame_reader, frame_writer) =
        build_frame_halves(Box::new(tls_reader), Box::new(tls_writer));
    Ok(OpenedRemoteConnection {
        frame_reader,
        frame_writer,
        opening_answer,
        reached_address,
        local_address,
    })
}

/// The answer to one [`RemoteClientFrame::CollectInvite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteCollectAnswer {
    /// The one frame the server sent.
    pub collect_answer: RemoteServerFrame,
    /// The address the connection reached, one of the addresses dialled.
    pub reached_address: String,
    /// The fingerprint of the certificate that the server presented, as 64
    /// lowercase hex characters.
    pub certificate_fingerprint: String,
}

/// Why a [`RemoteClientFrame::CollectInvite`] got no answer.
#[derive(Debug, thiserror::Error)]
pub enum InviteCollectError {
    /// The connection could not be opened, or it ended before the answer.
    #[error(transparent)]
    Dial(#[from] IpcError),
    /// The connection left this machine from an address that is not one of its
    /// Tailscale addresses. Nothing was sent on it.
    #[error("the connection to {reached_address} did not go through Tailscale")]
    NotOverTailscale {
        /// The address the connection reached.
        reached_address: String,
    },
}

/// Ask the first of `server_addresses` that opens a TLS stream for the invite of
/// this Tailscale device, and read the one frame it answers.
///
/// `server_addresses` holds at least one `host:port`, each with a Tailscale
/// address of one device. `local_ip_addresses` are the Tailscale addresses of this
/// machine. A stream that leaves from another address is closed with nothing sent
/// on it.
///
/// With `None` for `expected_certificate_fingerprint`, the server can present any
/// certificate, and the answer names the one it presented. The frame carries no
/// secret: `previous_token_hash` is the sha256 of the secret this machine holds on
/// the server, or `None` when it holds none.
///
/// `connection_timeout` bounds the dial, the frame and the answer together.
///
/// # Errors
/// [`InviteCollectError::Dial`] with what [`tls::connect_first_tls_stream`] and
/// the exchange of the two frames give, and
/// [`InviteCollectError::NotOverTailscale`].
pub fn request_invite_collect(
    server_addresses: &[String],
    expected_certificate_fingerprint: Option<&str>,
    local_ip_addresses: &[IpAddr],
    previous_token_hash: Option<String>,
    connection_timeout: Duration,
) -> Result<InviteCollectAnswer, InviteCollectError> {
    let ReachedTlsStream {
        mut tls_reader,
        mut tls_writer,
        reached_address,
        certificate_fingerprint,
    } = tls::connect_first_checked_tls_stream(
        server_addresses,
        expected_certificate_fingerprint,
        connection_timeout,
        None,
    )?;
    let local_address = read_local_address(&tls_reader, &reached_address)?;
    if !local_ip_addresses.contains(&local_address.ip().to_canonical()) {
        return Err(InviteCollectError::NotOverTailscale { reached_address });
    }
    write_message(
        &mut tls_writer,
        &RemoteClientFrame::CollectInvite {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            previous_token_hash,
        },
    )?;
    let collect_answer = read_message::<RemoteServerFrame>(&mut tls_reader, false)?;
    Ok(InviteCollectAnswer {
        collect_answer,
        reached_address,
        certificate_fingerprint,
    })
}

/// How long a grant with an end still works, as the machine that made the
/// grant counts it.
///
/// Both numbers are lengths, so the clocks of the two machines do not matter.
///
/// Example: a grant of 24 hours, 23 hours after it was made, has
/// `time_left_ms` 3 600 000 and `lifetime_ms` 86 400 000.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessTerm {
    /// The milliseconds until the grant ends, counted from the moment the
    /// server admitted the connection.
    pub time_left_ms: u64,
    /// The milliseconds from the moment the grant was made to its end.
    pub lifetime_ms: u64,
}

/// One session as a remote client may see it.
///
/// A field this build does not know is ignored. A server that adds one still
/// decodes here. The id and the name are required: a misspelled name is the
/// missing-field error for the name it displaced. An absent `started_by` reads
/// as `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionRow {
    /// The session's stable id.
    pub session_id: SessionId,
    /// The session's generated display name.
    pub session_name: String,
    /// The name of the grant that started the session from another machine.
    /// `None` for a session started on the server, and for every caller whose
    /// grant reaches one session.
    pub started_by: Option<String>,
}

#[cfg(test)]
mod tests;
