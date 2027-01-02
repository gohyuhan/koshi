//! The control-plane protocol: how a client asks the router to create or find
//! sessions, and to restart the router itself.
//!
//! The router is one process per user. It owns the list of running sessions
//! and nothing else: a caller asks it for a session's control-socket address,
//! then connects to that session directly. No pane traffic passes through
//! the router. An exchange is one
//! [`RouterRequest`](crate::router::RouterRequest) and the
//! [`RouterResponse`](crate::router::RouterResponse) answering it, framed by
//! [`transport`](crate::transport) exactly like the session protocol. A
//! [`FollowSessionFolder`](crate::router::RouterRequestKind::FollowSessionFolder)
//! is answered once at once and once per change, until either end closes the
//! connection.
//!
//! Every connection opens with
//! [`Hello`](crate::router::RouterRequestKind::Hello), checked by
//! [`RouterHandshake`](crate::router::RouterHandshake). It names the range of
//! versions the caller speaks, and the two sides settle on the highest they
//! both have. That range is
//! [`MIN_ROUTER_PROTOCOL_VERSION`](crate::router::MIN_ROUTER_PROTOCOL_VERSION)
//! to [`ROUTER_PROTOCOL_VERSION`](crate::router::ROUTER_PROTOCOL_VERSION),
//! which counts separately from the session protocol's
//! [`PROTOCOL_VERSION`](crate::protocol::PROTOCOL_VERSION).
//!
//! A session server is a router client too, so a command issued inside one
//! session that targets another travels the same way.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use koshi_core::compat::CONTROL_PROTOCOL;
use koshi_core::ids::SessionId;
use koshi_core::session_start::SessionStartRecord;
use koshi_host::program_path::resolve_program_path;
use serde::{Deserialize, Serialize};

use crate::handshake::{GateWords, VersionGate};
use crate::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload, ProcessImageId};
use crate::remote_tokens::{TokenEntry, TokenScope};
use crate::session_folder::{
    SentWaitingEdit, SessionFolderChange, WaitingEdit, WaitingEditAnswer, WaitingEditOutcome,
};
use crate::wire::{Answer, Envelope, MaybeKnown, WireName, WireVariants};

/// The highest control-plane protocol version this build speaks, and the one
/// it uses when the peer speaks it too.
///
/// The value and the rule it follows live in
/// [`koshi_core::compat::CONTROL_PROTOCOL`].
///
/// On version 3 a session the router does not have is refused with
/// [`NotFound`](crate::protocol::IpcErrorCode::NotFound).
pub const ROUTER_PROTOCOL_VERSION: u32 = CONTROL_PROTOCOL.maximum_version;

/// The lowest control-plane protocol version this build speaks. A peer whose
/// highest is below this one is refused with
/// [`UnsupportedVersion`](crate::protocol::IpcErrorCode::UnsupportedVersion).
///
/// The floor is 3. Raising it drops support for every build below it.
pub const MIN_ROUTER_PROTOCOL_VERSION: u32 = CONTROL_PROTOCOL.minimum_version;

/// The sentence a router refuses a request with between deciding to restart
/// into a new build and the restart: a session lookup, a session creation, a
/// remote attach, an open of the remote port and a search for a Tailscale device
/// from the decision on, and every request but a `Restart` once no request
/// waits. The same router answers again once it has restarted.
pub const ROUTER_RESTARTING_MESSAGE: &str =
    "the router is restarting into a new build; run the command again";

/// The port the router listens on for other machines when `koshi.kdl` names no
/// listen address.
pub const DEFAULT_REMOTE_LISTEN_PORT: u16 = 7654;

/// An open remote port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePort {
    /// The IP address and port remote clients are served on, such as
    /// `192.0.2.20:7654`.
    pub remote_listen_address: SocketAddr,
    /// The fingerprint of the certificate the port presents, as 64 lowercase
    /// hex characters.
    pub certificate_fingerprint: String,
}

/// What the `remote-listen` line of one `koshi.kdl` says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteListenSetting {
    /// The file has no `remote-listen` line, or there is no file.
    Unset,
    /// The line names this IP address and port. Port `0` takes a free port
    /// each time the port opens.
    Address(SocketAddr),
    /// The file cannot be read, is not a valid `koshi.kdl`, or has a
    /// `remote-listen` line that names no IP address and port.
    Invalid {
        /// What is wrong, with no closing period, such as `it cannot be read:
        /// Permission denied (os error 13)`.
        config_error: String,
    },
}

/// Why the remote port of a router is closed while remote access is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemotePortClosedReason {
    /// The `koshi.kdl` of the router does not name the address of the port, or
    /// cannot be read.
    AddressNotNamed,
    /// This machine does not have the IP address of the port.
    AddressAbsent,
    /// The port could not be opened for another cause.
    OpenFailed {
        /// The cause, with no closing period, such as `Address already in use (os
        /// error 48)`.
        open_error: String,
    },
}

impl RemotePortClosedReason {
    /// This reason for a port on `listen_address`, with no closing period.
    ///
    /// Example: `192.0.2.20:7654` gives `192.0.2.20 is not an address of this
    /// machine now`, or `the remote listener could not open 192.0.2.20:7654:
    /// Address already in use (os error 48)`.
    #[must_use]
    pub fn format_with_address(&self, listen_address: SocketAddr) -> String {
        match self {
            RemotePortClosedReason::AddressNotNamed => {
                format!("the koshi.kdl of the router does not name {listen_address} now")
            }
            RemotePortClosedReason::AddressAbsent => format!(
                "{} is not an address of this machine now",
                listen_address.ip()
            ),
            RemotePortClosedReason::OpenFailed { open_error } => {
                format!("the remote listener could not open {listen_address}: {open_error}")
            }
        }
    }
}

/// The `koshi.kdl` a router reads, once it served one
/// [`RouterRequestKind::OpenConfiguredRemotePort`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterConfigFile {
    /// The absolute path of the file. The file can be absent.
    #[serde(with = "crate::local_path")]
    pub config_file_path: PathBuf,
    /// Whether the request wrote the `remote-listen` line of the file.
    pub address_save: RemoteAddressSave,
}

/// Whether one [`RouterRequestKind::OpenConfiguredRemotePort`] wrote the
/// `remote-listen` line of the router's `koshi.kdl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteAddressSave {
    /// Nothing was written: the request opened no port, or the file has the
    /// line. Carries what the line says once the request is served.
    Unneeded(RemoteListenSetting),
    /// The file has a new `remote-listen` line that names the open address.
    Saved,
    /// The line could not be written.
    Failed {
        /// Why, such as `write /home/user/.config/koshi/koshi.kdl: disk full`.
        save_error: String,
    },
}

/// Whether a listener bound to `bound_address` is where `configured_address`
/// puts it: the same IP address, IPv6 scope and port, or any port when
/// `configured_address` names port `0`.
///
/// Example: a listener bound to `127.0.0.1:49152` matches the configured
/// `127.0.0.1:0`, and one bound to `[fe80::1%3]:7654` does not match the
/// configured `[fe80::1%2]:7654`.
#[must_use]
pub fn is_bound_to_configured_address(
    bound_address: SocketAddr,
    configured_address: SocketAddr,
) -> bool {
    let mut expected_address = configured_address;
    if configured_address.port() == 0 {
        expected_address.set_port(bound_address.port());
    }
    expected_address == bound_address
}

/// Which session a request means: the id, or the generated display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionSelector {
    /// The session's stable id.
    SessionId(SessionId),
    /// The session's generated display name, e.g. `"quiet-lake"`.
    SessionName(String),
}

/// One message from a caller to the router.
///
/// The envelope's own fields are fixed: decoding rejects any field it does not
/// know, so a misspelled `request_id` is an error.
///
/// `RequestKind` is the request kind. A sender uses `RouterRequest`, where
/// `RequestKind` is
/// [`RouterRequestKind`]. The router reads
/// `RouterRequest<MaybeKnown<RouterRequestKind>>`, where a kind this build
/// does not have arrives as [`MaybeKnown::Unknown`].
pub type RouterRequest<RequestKind = RouterRequestKind> = Envelope<RequestKind>;

/// The environment variables of the command that asks for a session, names
/// and values as the system holds them. `Debug` prints their count and no name
/// or value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionVariables(pub Vec<(OsString, OsString)>);

impl std::fmt::Debug for SessionVariables {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "SessionVariables({} variables)", self.0.len())
    }
}

/// What a control-plane request asks for.
///
/// A field this build does not know is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouterRequestKind {
    /// Opens the connection: names the control-plane protocol versions the
    /// caller speaks and presents the token read from the router's endpoint
    /// file. Sent before any other kind.
    ///
    /// The two versions are a range, lowest and highest. The router answers
    /// with the one both sides use, or refuses when the ranges do not overlap.
    ///
    /// Sending it again on an open connection is allowed: the versions and
    /// token are checked again, an accepted one settles the version again
    /// from its own range, and a refused one leaves the gate as it was.
    Hello {
        /// The lowest control-plane protocol version the caller speaks.
        minimum_protocol_version: u32,
        /// The highest control-plane protocol version the caller speaks.
        maximum_protocol_version: u32,
        /// The secret read from the router's endpoint file.
        connection_token: ConnectionToken,
    },
    /// Start a new session. The router picks the id and the name, spawns the
    /// session server, and answers once that server's socket is bound.
    CreateSession {
        /// The `--profile` name the new session opens, or `None` for one shell.
        profile: Option<String>,
        /// The directory the caller ran in. The session's first shell opens
        /// here; `None` leaves the session server in the directory it
        /// inherited.
        working_directory: Option<PathBuf>,
        /// `Some(true)` lets the other users of this machine reach the new
        /// session, whatever that session's `koshi.kdl` says. Any other value
        /// leaves the answer to the file.
        is_other_user_access_allowed: Option<bool>,
        /// The environment the new session starts with: the variables of the
        /// command that asks, without the ones a koshi pane adds. `None`, as
        /// a caller of koshi 0.7.0 sends, starts the session with the
        /// environment of the router.
        environment: Option<SessionVariables>,
        /// `Some(true)`: the router ends the new session when this connection
        /// closes before a [`RouterRequestKind::ClaimSession`] for it, also when
        /// the `Created` answer cannot be written. Until then, a due restart of
        /// the router waits. Any other value leaves the session running,
        /// whatever the connection does.
        is_claim_required: Option<bool>,
    },
    /// Keep running the session that a `CreateSession` with
    /// `is_claim_required` `Some(true)` started on this connection.
    ClaimSession {
        /// The id the `Created` answer named.
        session_id: SessionId,
    },
    /// Look up a running session's control-socket address, so the caller can
    /// connect to that session directly.
    AttachLookup {
        /// Which session to look up.
        session_selector: SessionSelector,
    },
    /// Restart the router: it sends its answer, then restarts into the binary
    /// at the path it started from. The session list is rebuilt from the
    /// endpoint files; every running session stays registered.
    Restart,
    /// Stop the remote access grants `identity` holds.
    RevokeToken {
        /// Whose grants stop working.
        identity: String,
        /// The one grant that stops working, or `None` to stop every grant
        /// the identity holds.
        scope: Option<TokenScope>,
    },
    /// List the remote access grants this machine has made.
    ListTokens {
        /// The scope to list the reaching grants of, or `None` to list every
        /// grant on this machine. A session scope lists the host-wide grants
        /// beside the grants scoped to that session; a host-wide scope lists
        /// the host-wide grants alone.
        scope: Option<TokenScope>,
    },
    /// Make an invite: a one-time secret that one device turns into a grant on
    /// `scope`. It ends
    /// [`INVITE_LIFETIME_DURATION`](crate::remote_invites::INVITE_LIFETIME_DURATION)
    /// after the router serves this request.
    ///
    /// Refused while
    /// [`MAX_WAITING_INVITE_COUNT`](crate::remote_invites::MAX_WAITING_INVITE_COUNT)
    /// invites wait, for an `expires_in` longer than
    /// [`MAX_TOKEN_LIFETIME_DURATION`](crate::remote_tokens::MAX_TOKEN_LIFETIME_DURATION),
    /// and for an end of the grant that the clock cannot represent.
    ///
    /// An invite with a `tailscale_node_id` takes the place of each invite for
    /// that device that no device has used.
    CreateInvite {
        /// The name of the grant, in the words the operator typed, or `None`
        /// to take the name of the device that uses the invite.
        invited_identity: Option<String>,
        /// How far the grant reaches.
        scope: TokenScope,
        /// How long the grant works, counted from the use of the invite, or
        /// `None` when it never stops working.
        expires_in: Option<Duration>,
        /// The node id of the one Tailscale device that may collect the invite,
        /// as [`InvitedTailscaleDevice`] gives it, or `None` for an invite that a
        /// code carries. Left off the wire when `None`; absent, it reads as
        /// `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tailscale_node_id: Option<String>,
    },
    /// Find the Tailscale device that a person named for an invite. The router
    /// runs the Tailscale of this machine once. Nothing changes.
    ///
    /// Refused, with a sentence for the person, when Tailscale gives no status or
    /// runs in userspace mode, when the word names no device that may be used,
    /// and when this machine has no name or no address in its tailnet.
    FindTailscaleDevice {
        /// A machine name, a whole DNS name or a Tailscale address.
        device_word: String,
    },
    /// Remove every invite that no device has used, those that ended included.
    CancelInvites,
    /// Report where this machine would serve remote clients, and whether the
    /// operator has switched remote access on.
    RemoteStatus,
    /// Open the remote port and switch remote access on, on the address the
    /// `remote-listen` line of the router's `koshi.kdl` names. The router reads
    /// the line when it serves this request. It reads no other `koshi.kdl`.
    ///
    /// A port that is open on another address moves to the named one, and its
    /// open connections stay. When the named address cannot be opened, the port
    /// stays open where it was, except in one case: both addresses name one
    /// port number, the old port had to close first, and it could not open
    /// again. The answer is then [`RouterResult::RemotePortRefused`] with no
    /// open port, and its sentence names both failures.
    ///
    /// A port that is open stays where it is when the file has no line. With no
    /// line and no port open, the answer is
    /// [`RouterResult::RemotePortQuestion`] until `is_default_port_approved`
    /// is `true`. A line or a file that is not valid is
    /// [`RouterResult::RemotePortRefused`], and a port that is open stays.
    OpenConfiguredRemotePort {
        /// Whether the operator said yes to a port on every IPv4 address:
        /// `0.0.0.0` at [`DEFAULT_REMOTE_LISTEN_PORT`], or at a free port when
        /// that one cannot be opened.
        is_default_port_approved: bool,
    },
    /// List the forward records this router holds.
    ListForwards,
    /// End one forward record, or every forward record with `None`.
    CloseForward {
        /// The forward to end, or `None` for every forward.
        forward_id: Option<u64>,
    },
    /// Mount the session folder of one saved server.
    OpenSessionFolder {
        /// The saved server, by name or address.
        server_reference: String,
    },
    /// Unmount the session folder of one saved server.
    CloseSessionFolder {
        /// The saved server, by name or address.
        server_reference: String,
    },
    /// Report the session folder of one saved server now and after each change,
    /// until either end closes the connection. The connection takes no request
    /// after this one. While it is open, it counts as one terminal attached to
    /// the server, and the folder does not unmount when idle.
    FollowSessionFolder {
        /// The saved server, by name or address.
        server_reference: String,
    },
    /// Apply a person's answer to one edit that waits in the session folder of
    /// one saved server.
    AnswerWaitingEdit {
        /// The saved server, by name or address.
        server_reference: String,
        /// The number of the edit's outbox entry.
        entry_number: u64,
        /// The `edit_revision` of the [`WaitingEdit`] that the person answered.
        /// An entry with another revision refuses the answer.
        edit_revision: u64,
        /// The file's path on the server, as the [`WaitingEdit`] gave it. An
        /// entry that names another path refuses the answer.
        path_names: Vec<String>,
        /// The answer.
        waiting_edit_answer: WaitingEditAnswer,
    },
    /// Send each listed edit of the session folder of one saved server that
    /// still asks whether to send a saved file.
    SendWaitingEdits {
        /// The saved server, by name or address.
        server_reference: String,
        /// The edits that the person saw.
        sent_edits: Vec<SentWaitingEdit>,
    },
}

impl RouterRequestKind {
    /// The Hello this build opens a router connection with: the control-plane
    /// versions from `minimum_protocol_version` to [`ROUTER_PROTOCOL_VERSION`],
    /// and `connection_token` read from the router's endpoint file. A request
    /// that every router this build speaks to can answer passes
    /// [`MIN_ROUTER_PROTOCOL_VERSION`].
    ///
    /// Example: `4` makes a router that speaks only 3 refuse the Hello with
    /// `UnsupportedVersion`.
    #[must_use]
    pub fn build_hello_request(
        minimum_protocol_version: u32,
        connection_token: ConnectionToken,
    ) -> RouterRequestKind {
        RouterRequestKind::Hello {
            minimum_protocol_version,
            maximum_protocol_version: ROUTER_PROTOCOL_VERSION,
            connection_token,
        }
    }

    /// The kind's name, e.g. `"CreateSession"`, with none of its payload: a
    /// Hello's token does not appear in it.
    #[must_use]
    pub fn get_request_kind_name(&self) -> &'static str {
        match self {
            RouterRequestKind::Hello { .. } => "Hello",
            RouterRequestKind::CreateSession { .. } => "CreateSession",
            RouterRequestKind::ClaimSession { .. } => "ClaimSession",
            RouterRequestKind::AttachLookup { .. } => "AttachLookup",
            RouterRequestKind::Restart => "Restart",
            RouterRequestKind::RevokeToken { .. } => "RevokeToken",
            RouterRequestKind::ListTokens { .. } => "ListTokens",
            RouterRequestKind::CreateInvite { .. } => "CreateInvite",
            RouterRequestKind::FindTailscaleDevice { .. } => "FindTailscaleDevice",
            RouterRequestKind::CancelInvites => "CancelInvites",
            RouterRequestKind::RemoteStatus => "RemoteStatus",
            RouterRequestKind::OpenConfiguredRemotePort { .. } => "OpenConfiguredRemotePort",
            RouterRequestKind::ListForwards => "ListForwards",
            RouterRequestKind::CloseForward { .. } => "CloseForward",
            RouterRequestKind::OpenSessionFolder { .. } => "OpenSessionFolder",
            RouterRequestKind::CloseSessionFolder { .. } => "CloseSessionFolder",
            RouterRequestKind::FollowSessionFolder { .. } => "FollowSessionFolder",
            RouterRequestKind::AnswerWaitingEdit { .. } => "AnswerWaitingEdit",
            RouterRequestKind::SendWaitingEdits { .. } => "SendWaitingEdits",
        }
    }
}

/// One message answering a [`RouterRequest`].
///
/// The envelope's own fields are fixed: decoding rejects any field it does not
/// know. An absent `request_id` means the request could not be read, so a
/// misspelled one is an error.
///
/// `Response` is the answer. The router uses `RouterResponse`, where
/// `Response` is
/// [`RouterResult`]. A caller uses [`IncomingRouterResponse`], where a result
/// this build does not have arrives as [`MaybeKnown::Unknown`].
pub type RouterResponse<Response = RouterResult> = Answer<Response>;

/// A control-plane response as a caller reads it: the result may name
/// something this build does not have.
pub type IncomingRouterResponse = RouterResponse<MaybeKnown<RouterResult>>;

/// Where one running session can be reached.
///
/// A field this build does not know is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAddress {
    /// The session's stable id.
    pub session_id: SessionId,
    /// The session's generated display name.
    pub session_name: String,
    /// The session's control-socket address: a socket-file path on Unix, a
    /// bare pipe name on Windows — the string
    /// [`Connection::connect`](crate::transport::Connection::connect) takes.
    pub socket_address: String,
    /// The process id of the session server serving that socket.
    pub process_id: u32,
}

/// The Tailscale device that an invite is for, and how that device names this
/// machine.
///
/// A field this build does not know is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitedTailscaleDevice {
    /// The id that Tailscale gives the device.
    pub tailscale_node_id: String,
    /// The machine name of the device, such as `laptop`, or the address the
    /// person typed for a device with no name.
    pub device_name: String,
    /// The login of the owner of the device, such as `bob@example.com`, or
    /// `None` when Tailscale names none.
    pub owner_login_name: Option<String>,
    /// The name that `koshi join --remote` takes for this machine on that device:
    /// the machine name when one person owns both, else the whole DNS name.
    pub server_name: String,
    /// The addresses of this machine in its tailnet, at least one.
    pub server_ip_addresses: Vec<IpAddr>,
}

/// What this machine's remote access is set to, as the router answers
/// [`RouterRequestKind::RemoteStatus`] in [`RouterResult::RemoteStatus`].
///
/// A field this build does not know is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAccessStatus {
    /// The IP address and port the listener is open on, such as
    /// `192.0.2.20:7654`. While `is_listening` is `false`, the address the
    /// port opens on, which `koshi.kdl` named when this router started or at
    /// the last `koshi invite`, or `None` when this router has none.
    pub remote_listen_address: Option<SocketAddr>,
    /// The `koshi.kdl` this router reads its listen address from, such as
    /// `/home/user/.config/koshi/koshi.kdl`, or `None` when this router has
    /// no config directory. A koshi 0.5.0 router leaves the field out, which
    /// reads as `None`.
    #[serde(default, with = "crate::local_path::optional")]
    pub config_file_path: Option<PathBuf>,
    /// Whether the operator has switched remote access on. This is the answer
    /// they gave, which outlives any one run.
    pub is_remote_access_enabled: bool,
    /// Whether this router is holding the port right now.
    pub is_listening: bool,
    /// Why the port is closed while remote access is on. `None` while the
    /// port is open or off, and from a koshi 0.5.0 to 0.7.0 router, which
    /// leaves the field out.
    pub closed_reason: Option<RemotePortClosedReason>,
    /// Why the port does not follow its address, or `None` when it does or
    /// has no single address. A koshi 0.5.0 to 0.7.0 router leaves the field
    /// out, which reads as `None`.
    pub address_watch_error: Option<String>,
    /// The fingerprint of the certificate the remote listener presents, as 64
    /// lowercase hex characters, or `None` while the listener is not open.
    pub certificate_fingerprint: Option<String>,
    /// How many connections from another machine this router holds admitted
    /// right now, whether they have attached to a session or not.
    pub remote_connection_count: u32,
    /// One item per mounted session folder in which edits wait, in the order
    /// of the folder names. `None` from a koshi 0.5.0 to 0.7.0 router, which
    /// leaves the field out.
    pub waiting_edit_counts: Option<Vec<crate::session_folder::FolderWaitingEditCount>>,
}

/// The answer to a control-plane request.
///
/// A field this build does not know is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouterResult {
    /// Answers [`RouterRequestKind::Hello`]: the ranges overlap and the token
    /// matched, so the connection is open.
    Hello {
        /// The version both sides use on this connection: the highest they
        /// both speak.
        protocol_version: u32,
        /// The build version of the answering router, e.g. `0.3.0`.
        build_version: String,
        /// The id of the answering router's process image, which a restart
        /// into a new image changes. Every router of this build names its
        /// own. A koshi 0.5.0 router leaves the field out, which reads as
        /// `None`.
        process_image_id: Option<ProcessImageId>,
    },
    /// Answers [`RouterRequestKind::CreateSession`]: where the new session
    /// listens.
    Created(SessionAddress),
    /// Answers [`RouterRequestKind::ClaimSession`]: the session keeps running
    /// when this connection closes.
    SessionClaimed,
    /// Answers [`RouterRequestKind::AttachLookup`]: where the named session
    /// listens.
    Found(SessionAddress),
    /// Answers [`RouterRequestKind::Restart`]: the reply is sent, then the
    /// router restarts into the binary now on disk.
    Restarting,
    /// Answers [`RouterRequestKind::RevokeToken`]: the scope of every grant
    /// this call stopped, empty when the identity held none.
    Revoked(Vec<TokenScope>),
    /// Answers [`RouterRequestKind::ListTokens`]: one entry per grant,
    /// narrowed by the request's scope.
    Tokens(Vec<TokenEntry>),
    /// Answers [`RouterRequestKind::CreateInvite`]: the invite waits.
    InviteCreated {
        /// The one-time secret the invite code carries. `ConnectionToken`'s
        /// `Debug` and `Display` write it redacted.
        invite_secret: ConnectionToken,
    },
    /// Answers [`RouterRequestKind::FindTailscaleDevice`].
    TailscaleDeviceFound(Box<InvitedTailscaleDevice>),
    /// Answers [`RouterRequestKind::CancelInvites`]: no invite waits.
    InvitesCancelled {
        /// How many invites this call removed.
        cancelled_invite_count: usize,
    },
    /// Answers [`RouterRequestKind::RemoteStatus`]: what this machine's
    /// remote access is set to.
    RemoteStatus(Box<RemoteAccessStatus>),
    /// Answers [`RouterRequestKind::OpenConfiguredRemotePort`]: the remote port
    /// is open.
    RemotePortOpen {
        /// Where the port is open.
        remote_port: RemotePort,
        /// Whether [`DEFAULT_REMOTE_LISTEN_PORT`] could not be opened and the
        /// router took a free port in its place.
        has_default_port_failed: bool,
        /// The `koshi.kdl` this router reads, or `None` when it has no config
        /// directory.
        config_file: Option<Box<RouterConfigFile>>,
    },
    /// Answers [`RouterRequestKind::OpenConfiguredRemotePort`]: the router's
    /// `koshi.kdl` has no `remote-listen` line, no port is open, and the request
    /// carries no yes. Nothing changed.
    RemotePortQuestion {
        /// The `koshi.kdl` this router reads, or `None` when it has no config
        /// directory.
        #[serde(default, with = "crate::local_path::optional")]
        config_file_path: Option<PathBuf>,
    },
    /// Answers [`RouterRequestKind::OpenConfiguredRemotePort`]: the port did not
    /// open on the address, or `koshi.kdl` names none that can be used.
    /// `koshi.kdl` is unchanged.
    RemotePortRefused {
        /// Why, with no closing period.
        open_refusal: Box<str>,
        /// Whether the operator has switched remote access on.
        is_remote_access_enabled: bool,
        /// The port that is still open, or `None` when none is.
        remote_port: Option<RemotePort>,
        /// The `koshi.kdl` this router reads, or `None` when it has no config
        /// directory.
        #[serde(with = "crate::local_path::optional")]
        config_file_path: Option<PathBuf>,
    },
    /// Answers [`RouterRequestKind::ListForwards`]: every forward record
    /// this router holds.
    ForwardsListed {
        /// One row per record.
        forward_rows: Vec<crate::forward_stream::ForwardRecordRow>,
    },
    /// Answers [`RouterRequestKind::CloseForward`]: the forwards that ended.
    ForwardsClosed {
        /// The ids that ended.
        closed_forward_ids: Vec<u64>,
    },
    /// Answers [`RouterRequestKind::OpenSessionFolder`]: the folder is mounted.
    SessionFolderOpened {
        /// Where the session folder is mounted.
        mount_path: PathBuf,
        /// How many edits of the folder's outbox wait for an answer.
        waiting_edit_count: u32,
    },
    /// Answers [`RouterRequestKind::CloseSessionFolder`]: the folder is unmounted.
    SessionFolderClosed,
    /// Answers [`RouterRequestKind::FollowSessionFolder`], once at once and
    /// once after each change.
    SessionFolderChanged(Box<SessionFolderChange>),
    /// Waiting edits that belong in front of the edits of the next
    /// `SessionFolderChanged` on the same connection.
    WaitingEditsPart(Vec<WaitingEdit>),
    /// Answers [`RouterRequestKind::AnswerWaitingEdit`]: the answer applied.
    WaitingEditAnswered(WaitingEditOutcome),
    /// The request was refused.
    Error(IpcErrorPayload),
}

/// The one JSON line a session server prints on standard output once its
/// control socket is bound and the router may hand callers its address.
///
/// A field this build does not know is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionServerReady {
    /// The control-plane protocol version the session server speaks.
    pub protocol_version: u32,
    /// The control-socket address the session server bound: a socket-file
    /// path on Unix, a bare pipe name on Windows.
    pub socket_address: String,
}

/// The one JSON line the router writes to the standard input of a session
/// server it starts for a command from another machine, or whose login shell
/// gave no environment. The session server reads it once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionServerStartDetails {
    /// The start from another machine, or `None` for a start on this machine.
    pub session_start: Option<SessionStartRecord>,
    /// The login shell that gave no environment, when the session runs on the
    /// router's own environment for that reason.
    pub unread_login_shell: Option<String>,
}

/// What the control-plane protocol's gate calls itself, and the versions it
/// speaks.
const ROUTER_WORDS: GateWords = GateWords {
    peer: "router",
    token_owner: "the router's",
    caller: "caller",
    versions: "control-plane protocol versions",
    channel: "connection",
    minimum_protocol_version: MIN_ROUTER_PROTOCOL_VERSION,
    maximum_protocol_version: ROUTER_PROTOCOL_VERSION,
};

/// One router connection's handshake gate, held by the router for the
/// connection's lifetime. Starts closed; a [`RouterRequestKind::Hello`] whose
/// version range overlaps this build's and whose token matches opens it, and
/// every other request kind is served only while it is open. The check itself
/// is the gate every koshi protocol shares.
#[derive(Debug)]
pub struct RouterHandshake(VersionGate);

impl RouterHandshake {
    /// A gate for one newly accepted router connection, closed until a Hello
    /// opens it.
    #[must_use]
    pub fn from_connection_token(connection_token: ConnectionToken) -> RouterHandshake {
        RouterHandshake(VersionGate::from_expected_token_and_words(
            connection_token,
            ROUTER_WORDS,
        ))
    }

    /// The control-plane protocol version this connection settled on, or
    /// `None` while no Hello has been accepted.
    ///
    /// The router puts it in [`RouterResult::Hello`]; the caller uses that
    /// version from then on.
    #[must_use]
    pub fn get_agreed_protocol_version(&self) -> Option<u32> {
        self.0.get_agreed_protocol_version()
    }

    /// The refusal for a request kind this build does not have, named `request_kind_name`.
    ///
    /// A closed gate answers
    /// [`HelloRequired`](crate::protocol::IpcErrorCode::HelloRequired), the
    /// same as any other kind arriving before a Hello. An open gate answers
    /// [`UnsupportedKind`](crate::protocol::IpcErrorCode::UnsupportedKind)
    /// naming it, and the connection keeps serving.
    ///
    /// A caller whose highest version is below [`ROUTER_PROTOCOL_VERSION`] runs
    /// an older koshi. An open gate answers it
    /// [`RequestFailed`](crate::protocol::IpcErrorCode::RequestFailed), and the
    /// sentence also names the koshi this router runs. Example: `this router
    /// has no request kind named EnableRemote. It runs koshi 0.8.0 from
    /// /usr/local/bin/koshi, which is newer than the koshi that asked. Use that
    /// koshi for it.`.
    #[must_use]
    pub fn build_unknown_request_kind_error(&self, request_kind_name: &str) -> IpcErrorPayload {
        let unknown_kind_refusal = self.0.build_unknown_request_kind_error(request_kind_name);
        let is_caller_older = self
            .get_agreed_protocol_version()
            .is_some_and(|agreed_version| agreed_version < ROUTER_PROTOCOL_VERSION);
        if !is_caller_older {
            return unknown_kind_refusal;
        }
        let program_location = match resolve_program_path() {
            Ok(program_path) => format!(" from {}", program_path.display()),
            Err(_) => String::new(),
        };
        IpcErrorPayload {
            code: IpcErrorCode::RequestFailed,
            message: format!(
                "{}. It runs koshi {}{program_location}, which is newer than the koshi that asked. Use that koshi for it.",
                unknown_kind_refusal.message,
                env!("CARGO_PKG_VERSION")
            ),
        }
    }

    /// Check one incoming request kind against the connection's state.
    ///
    /// A [`Hello`](RouterRequestKind::Hello) is checked version first, then
    /// token: a caller whose version range does not overlap
    /// [`MIN_ROUTER_PROTOCOL_VERSION`]`..=`[`ROUTER_PROTOCOL_VERSION`] is
    /// refused as
    /// [`UnsupportedVersion`](crate::protocol::IpcErrorCode::UnsupportedVersion)
    /// with both ranges named, a token that does not equal the router's is
    /// refused as [`BadToken`](crate::protocol::IpcErrorCode::BadToken), and a
    /// Hello passing both checks settles the connection's version and opens the
    /// gate. Any other kind is accepted while the gate is open and refused as
    /// [`HelloRequired`](crate::protocol::IpcErrorCode::HelloRequired) while it
    /// is not.
    ///
    /// `Ok(())` means the caller serves the request — a Hello is answered with
    /// [`RouterResult::Hello`] carrying
    /// [`get_agreed_protocol_version`](Self::get_agreed_protocol_version). An `Err` carries the
    /// refusal to send back, and the gate keeps the state it had.
    pub fn validate_request_kind(
        &mut self,
        request_kind: &RouterRequestKind,
    ) -> Result<(), IpcErrorPayload> {
        match request_kind {
            RouterRequestKind::Hello {
                minimum_protocol_version,
                maximum_protocol_version,
                connection_token,
            } => self.0.validate_hello(
                *minimum_protocol_version,
                *maximum_protocol_version,
                connection_token,
            ),
            request_kind => self
                .0
                .validate_non_hello_request_kind(request_kind.get_request_kind_name()),
        }
    }
}

/// The control-socket address of the router serving `runtime_directory`: the string
/// [`Connection::connect`](crate::transport::Connection::connect) takes and
/// the router's [`EndpointFile`](crate::endpoint::EndpointFile) carries. One
/// runtime directory has one address, and two runtime directories on one
/// machine have different ones.
///
/// On Unix this is `router.sock` directly inside `runtime_directory` — the location
/// [`validate_socket_address`](crate::validate::validate_socket_address) accepts.
/// On Windows it is the pipe name `koshi-router-<hash>`, where `<hash>` is
/// the standard library's default hash of `runtime_directory` as 16 lowercase hex
/// characters, inside the `koshi-` namespace that same check requires.
///
/// Callers resolve `runtime_directory` through `koshi_paths::resolve_runtime_directory()`.
#[must_use]
pub fn compute_router_socket_address(runtime_directory: &Path) -> String {
    #[cfg(unix)]
    {
        runtime_directory.join("router.sock").display().to_string()
    }
    #[cfg(windows)]
    {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        runtime_directory.hash(&mut hasher);
        format!("koshi-router-{:016x}", hasher.finish())
    }
}

/// Where the router's endpoint file lives: `router.json` directly inside
/// `runtime_directory`. It names the router's socket and carries the token a
/// connection presents at Hello.
///
/// Callers resolve `runtime_directory` through `koshi_paths::resolve_runtime_directory()`.
#[must_use]
pub fn resolve_router_endpoint_path(runtime_directory: &Path) -> PathBuf {
    runtime_directory.join("router.json")
}

/// Where the router's program file lives: `router.program` directly inside
/// `runtime_directory`. It holds the
/// [`ServerProgramFile`](crate::endpoint::ServerProgramFile) of the running
/// router.
#[must_use]
pub fn resolve_router_program_file_path(runtime_directory: &Path) -> PathBuf {
    runtime_directory.join("router.program")
}

/// Where the router's lock file lives: `router.lock` directly inside
/// `runtime_directory`. Holding the advisory lock on that file is what makes one
/// router the only router.
///
/// Callers resolve `runtime_directory` through `koshi_paths::resolve_runtime_directory()`.
#[must_use]
pub fn resolve_router_lock_path(runtime_directory: &Path) -> PathBuf {
    runtime_directory.join("router.lock")
}

/// Where the log of the ends of the router lives: `router.ends` directly
/// inside `runtime_directory`, in
/// [`ROUTER_END_LOG_FORMAT`](koshi_core::compat::ROUTER_END_LOG_FORMAT).
///
/// Callers resolve `runtime_directory` through `koshi_paths::resolve_runtime_directory()`.
#[must_use]
pub fn resolve_router_end_log_path(runtime_directory: &Path) -> PathBuf {
    runtime_directory.join("router.ends")
}

impl WireVariants for RouterRequestKind {
    /// Every control-plane request kind this build has: one entry per
    /// variant of [`RouterRequestKind`], spelled as
    /// [`RouterRequestKind::get_request_kind_name`] spells it.
    const VARIANTS: &'static [&'static str] = &[
        "Hello",
        "CreateSession",
        "ClaimSession",
        "AttachLookup",
        "Restart",
        "RevokeToken",
        "ListTokens",
        "CreateInvite",
        "FindTailscaleDevice",
        "CancelInvites",
        "RemoteStatus",
        "OpenConfiguredRemotePort",
        "ListForwards",
        "CloseForward",
        "OpenSessionFolder",
        "CloseSessionFolder",
        "FollowSessionFolder",
        "AnswerWaitingEdit",
        "SendWaitingEdits",
    ];
}

impl WireName for RouterRequestKind {
    fn get_wire_name(&self) -> &'static str {
        self.get_request_kind_name()
    }
}

impl WireVariants for RouterResult {
    /// Every control-plane answer this build has: one entry per variant of
    /// [`RouterResult`], spelled as its `get_wire_name` spells it.
    const VARIANTS: &'static [&'static str] = &[
        "Hello",
        "Created",
        "SessionClaimed",
        "Found",
        "Restarting",
        "Revoked",
        "Tokens",
        "InviteCreated",
        "TailscaleDeviceFound",
        "InvitesCancelled",
        "RemoteStatus",
        "RemotePortOpen",
        "RemotePortQuestion",
        "RemotePortRefused",
        "ForwardsListed",
        "ForwardsClosed",
        "SessionFolderOpened",
        "SessionFolderClosed",
        "SessionFolderChanged",
        "WaitingEditsPart",
        "WaitingEditAnswered",
        "Error",
    ];
}

impl WireName for RouterResult {
    fn get_wire_name(&self) -> &'static str {
        match self {
            RouterResult::Hello { .. } => "Hello",
            RouterResult::Created(_) => "Created",
            RouterResult::SessionClaimed => "SessionClaimed",
            RouterResult::Found(_) => "Found",
            RouterResult::Restarting => "Restarting",
            RouterResult::Revoked(_) => "Revoked",
            RouterResult::Tokens(_) => "Tokens",
            RouterResult::InviteCreated { .. } => "InviteCreated",
            RouterResult::TailscaleDeviceFound(_) => "TailscaleDeviceFound",
            RouterResult::InvitesCancelled { .. } => "InvitesCancelled",
            RouterResult::RemoteStatus(_) => "RemoteStatus",
            RouterResult::RemotePortOpen { .. } => "RemotePortOpen",
            RouterResult::RemotePortQuestion { .. } => "RemotePortQuestion",
            RouterResult::RemotePortRefused { .. } => "RemotePortRefused",
            RouterResult::ForwardsListed { .. } => "ForwardsListed",
            RouterResult::ForwardsClosed { .. } => "ForwardsClosed",
            RouterResult::SessionFolderOpened { .. } => "SessionFolderOpened",
            RouterResult::SessionFolderClosed => "SessionFolderClosed",
            RouterResult::SessionFolderChanged(_) => "SessionFolderChanged",
            RouterResult::WaitingEditsPart(_) => "WaitingEditsPart",
            RouterResult::WaitingEditAnswered(_) => "WaitingEditAnswered",
            RouterResult::Error(_) => "Error",
        }
    }
}

/// The control plane, as a serve loop sees it: what the router answers on its
/// own socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlPlane;

impl crate::plane::Plane for ControlPlane {
    type RequestKind = RouterRequestKind;
    type Response = RouterResult;
    type Gate = RouterHandshake;

    fn build_refusal_response(error_payload: IpcErrorPayload) -> RouterResult {
        RouterResult::Error(error_payload)
    }

    fn build_hello_response(agreed_protocol_version: u32, build_version: &str) -> RouterResult {
        RouterResult::Hello {
            protocol_version: agreed_protocol_version,
            build_version: build_version.to_string(),
            process_image_id: Some(ProcessImageId::get_own()),
        }
    }
}

impl crate::plane::Gate for RouterHandshake {
    type RequestKind = RouterRequestKind;

    fn get_agreed_protocol_version(&self) -> Option<u32> {
        RouterHandshake::get_agreed_protocol_version(self)
    }

    fn build_unknown_request_kind_error(&self, request_kind_name: &str) -> IpcErrorPayload {
        RouterHandshake::build_unknown_request_kind_error(self, request_kind_name)
    }

    fn validate_request_kind(
        &mut self,
        request_kind: &RouterRequestKind,
    ) -> Result<(), IpcErrorPayload> {
        RouterHandshake::validate_request_kind(self, request_kind)
    }

    fn is_hello(request_kind: &RouterRequestKind) -> bool {
        matches!(request_kind, RouterRequestKind::Hello { .. })
    }
}

#[cfg(test)]
mod tests;
