//! The forward shapes both protocol ends name: which machine listens,
//! the end a forward listens on, the end a stream connects to, and one
//! forward record as a listing shows it. These types are wire shapes
//! with no behavior attached.

use serde::{Deserialize, Serialize};

use crate::ids::PaneId;

/// One end a stream connects to, on the machine that connects: the
/// router's machine for a `ViewerListen` forward, the viewer machine for a
/// `RouterListen` one. The wire names the end in no machine's own form: a
/// path is a list of names from a root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardConnectEnd {
    /// A TCP address: a host name or IP literal, and a port.
    Tcp {
        /// The host name or IP literal to connect to.
        host: String,
        /// The port to connect to.
        port: u16,
    },
    /// A Unix socket, as a list of names from the root: `/run/app.sock`
    /// is `["run", "app.sock"]`. A name is never
    /// empty, `.`, or `..`, and never holds `/` or a NUL character.
    UnixSocket {
        /// The socket path names, first name nearest the root.
        socket_path_names: Vec<String>,
    },
    /// A named pipe: the part after `\\.\pipe\`.
    NamedPipe {
        /// The pipe name after `\\.\pipe\`.
        pipe_name: String,
    },
}

/// Which machine listens for a forward. `-L` listens on the viewer
/// machine; `-R` listens on the router's machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardDirection {
    /// The viewer machine listens (`-L`).
    ViewerListen,
    /// The router's machine listens (`-R`).
    RouterListen,
}

/// The end a forward listens on, in no machine's own form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardListenEnd {
    /// A TCP port. With no bind address the listener stands on
    /// loopback on both families and admits the owner's account alone;
    /// an explicit address admits every connection that reaches it.
    Tcp {
        /// The bind address text, or `None` for loopback. `"*"` binds
        /// every address.
        bind_address: Option<String>,
        /// The port, or 0 for a free port the listener reports back.
        port: u16,
    },
    /// A Unix socket as names from the root: `/tmp/app.sock` is
    /// `["tmp", "app.sock"]`. Unix only.
    UnixSocket {
        /// The socket path names, first name nearest the root.
        socket_path_names: Vec<String>,
    },
    /// A named pipe: the part after `\\.\pipe\`. Windows only.
    NamedPipe {
        /// The pipe name after `\\.\pipe\`.
        pipe_name: String,
    },
}

/// One TCP port of a pane, as the session sends it to a terminal that may
/// receive automatic forwards: a port a program under the pane listens on, or
/// a port the pane printed in a loopback address that the session's account
/// listens on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneListeningPort {
    /// The pane whose program listens, or the pane that printed the port.
    pub pane_id: PaneId,
    /// The port that is listened on.
    pub port: u16,
    /// The host a connection through the forward dials on the session
    /// machine: an IP literal, such as `127.0.0.1`.
    pub connect_host: String,
    /// The file name of the listening program, such as `vite`. Empty
    /// for a printed port, and when the system did not tell the session the
    /// name.
    pub program_name: String,
}

/// Whether a record's carrying client is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardRecordState {
    /// The carrying client is connected.
    Active,
    /// The carrying client reconnects.
    Away,
}

/// One forward record as a listing shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardRecordRow {
    /// The record's id.
    pub forward_id: u64,
    /// Which machine listens.
    pub direction: ForwardDirection,
    /// The listen end with its bound port filled in.
    pub bound_listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    pub connect_end: ForwardConnectEnd,
    /// Whether the carrying client is connected.
    pub state: ForwardRecordState,
    /// `true` when the listen end names a bind address other than
    /// `localhost` or a loopback address.
    pub is_open_to_other_machines: bool,
    /// `true` when the forward connection that asked for this listing
    /// carries the record. `false` in a listing from the control plane.
    pub is_carried_by_this_connection: bool,
}

/// Why a registration was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardRegisterRefusal {
    /// The listen port is taken on the machine that would listen.
    ListenPortTaken {
        /// The port that is taken.
        port: u16,
    },
    /// The listen path is taken.
    ListenPathTaken {
        /// The socket path names that are taken.
        socket_path_names: Vec<String>,
    },
    /// A caller without a whole-machine grant named an explicit bind
    /// address.
    BindAddressNotAllowed,
    /// This operating system has no such listen end.
    EndKindNotSupported,
    /// The listen end breaks the name rules for its kind.
    InvalidListenEnd,
    /// This account may not listen on the port.
    ListenPermissionDenied {
        /// The port that was refused.
        port: u16,
    },
    /// The named pipe is taken on this machine.
    PipeTaken {
        /// The pipe name that is taken.
        pipe_name: String,
    },
    /// The record ended while its registration was answered: a close
    /// from another connection ran between the record's creation and
    /// the answer.
    RecordEndedDuringRegistration,
    /// The grant of the forward connection reached its end time. The
    /// forwards it registered before that stay.
    AccessEnded,
}
