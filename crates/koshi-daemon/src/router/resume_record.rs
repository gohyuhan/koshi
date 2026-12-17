//! The router resume record: the state a router carries across replacing
//! its own process image, in `router.resume` in the runtime directory.
//!
//! The file is an envelope that always parses even when its body does not:
//! the format number, the reading and the writing process ids with their
//! start times, every carried socket, and the body as raw JSON text. On
//! Unix the reader and the writer are one process across the exec. On
//! Windows the reader is the next router the writer spawned, and it waits
//! for the writer to exit. The reader checks the envelope first: the
//! reader process id and start time must name the reading process. The socket values in
//! the envelope are then this process's own: inherited descriptors on Unix,
//! where the reader and the writer are one process across the exec, and
//! duplicated handles and protocol information on Windows. The reader deletes the file
//! whatever the outcome, and only then decodes the body. A body that
//! cannot be read, a format this build does not read, or an import that
//! fails closes every carried socket the envelope lists and starts the
//! router with no forward.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use koshi_core::compat::ROUTER_RESUME_FORMAT;
use koshi_ipc::forward_listen::{
    BoundForwardListener, ForwardListenerSignal, PendingAcceptedSocket,
};
use koshi_ipc::forward_stream::{
    CarriedForwardConnection, CarriedForwardStream, CarriedHeldForward, CarriedSocket,
    CarriedStreamOpenState, ForwardConnectEnd, ForwardDirection, ForwardListenEnd,
    ForwardStreamEngine, ForwardStreamRole,
};
use koshi_ipc::remote_tokens::{TokenScope, TokenStore};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::forward_service::{
    connect_forward_end, spawn_router_accept_threads_from_sources, AwayForwardConnection,
    CarriedRouterListeners, ForwardConnectionRegistry, ForwardRecord, ForwardRecordRegistry,
    RouterListenerShared,
};

/// The record file name in the runtime directory.
pub(super) const ROUTER_RESUME_FILE_NAME: &str = "router.resume";

/// One carried socket as the record reader holds it: owned, so dropping it
/// closes what it names in this process — a Unix descriptor, or a Windows
/// pipe handle duplicated into this process. Windows TCP protocol
/// information holds no reference to close.
#[derive(Debug)]
struct OwnedCarriedSocket {
    /// The carried socket, while this holder still owns it.
    socket: Option<CarriedSocket>,
}

impl OwnedCarriedSocket {
    /// The socket itself, ownership given up: the caller wraps it and
    /// closes nothing here.
    fn into_carried_socket(mut self) -> Option<CarriedSocket> {
        self.socket.take()
    }
}

impl Drop for OwnedCarriedSocket {
    fn drop(&mut self) {
        if let Some(carried_socket) = &self.socket {
            koshi_ipc::forward_stream::close_carried_socket(carried_socket);
        }
    }
}

/// The record as it is written: the envelope and its decoded body in one
/// serialization.
#[derive(Debug, Serialize)]
pub(super) struct RouterResumeFile {
    /// The body format this file is written in.
    pub(super) format: u32,
    /// The process that reads the record and owns its carried sockets:
    /// the writing process itself on Unix (the exec keeps the id), the
    /// spawned next router on Windows (the duplication target).
    pub(super) reader_process_id: u32,
    /// When the reading process started, milliseconds since the Unix
    /// epoch. Together with the process id it names one process: an exec
    /// keeps the start time, and a recycled process id does not.
    pub(super) reader_process_start_time_unix_millis: u64,
    /// The router process that wrote the record.
    pub(super) writer_process_id: u32,
    /// When the writing router started, milliseconds since the Unix epoch.
    pub(super) writer_process_start_time_unix_millis: u64,
    /// Every carried socket, streams first, then listeners. Body entries
    /// name theirs by index into this list.
    pub(super) carried_sockets: Vec<CarriedSocket>,
    /// The records, connections and listeners.
    pub(super) body: RouterResumeBody,
}

/// The envelope as it is read: the carried sockets decoded as plain
/// descriptions that own nothing, the body left as raw JSON text.
#[derive(Debug, Deserialize)]
struct RouterResumeEnvelope {
    format: u32,
    reader_process_id: u32,
    reader_process_start_time_unix_millis: u64,
    #[cfg(windows)]
    writer_process_id: u32,
    #[cfg(windows)]
    writer_process_start_time_unix_millis: u64,
    carried_sockets: Vec<CarriedSocket>,
    body: Box<RawValue>,
}

/// The record body: what the next image rebuilds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RouterResumeBody {
    /// The id the next registered forward takes.
    pub(super) next_forward_id: u64,
    /// Every forward record.
    pub(super) records: Vec<RecordedForwardRecord>,
    /// Every carried forward connection.
    pub(super) connections: Vec<RecordedForwardConnection>,
    /// Every carried router listener.
    pub(super) listeners: Vec<RecordedRouterListener>,
    /// Every carried session folder mount, with its descriptor socket.
    pub(super) session_folders: Vec<RecordedSessionFolder>,
}

/// One session folder mount the viewer's router keeps across a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedSessionFolder {
    /// The state folder key: 16 lowercase hex characters of FNV-1a over the
    /// saved server's certificate fingerprint.
    pub(super) state_folder_key: String,
    /// The saved server the folder mounts: its name, or its address.
    pub(super) server_reference: String,
    /// The folder name under `~/koshi` at mount time.
    #[serde(default)]
    pub(super) mount_key: String,
    /// The configured idle minutes of the folder.
    #[serde(default)]
    pub(super) idle_minutes: u32,
    /// The mount kind and its carried descriptor socket.
    pub(super) mount: RecordedSessionFolderMount,
}

/// The mount kind of one session folder and the socket index of its carried
/// descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub(super) enum RecordedSessionFolderMount {
    /// Linux FUSE, carrying the FUSE descriptor.
    Fuse {
        /// Index into the envelope's carried sockets.
        socket_index: usize,
    },
    /// macOS NFSv3, carrying the NFS listening socket.
    Nfs {
        /// Index into the envelope's carried sockets.
        socket_index: usize,
    },
}

/// One session folder input to the record builder.
pub(super) struct RouterResumeSessionFolderInput {
    /// The state folder key.
    pub(super) state_folder_key: String,
    /// The saved server reference.
    pub(super) server_reference: String,
    /// The folder name under `~/koshi` at mount time.
    pub(super) mount_key: String,
    /// The configured idle minutes of the folder.
    pub(super) idle_minutes: u32,
    /// The mount kind.
    pub(super) mount_kind: SessionFolderMountKind,
    /// The carried descriptor socket.
    pub(super) carried_socket: CarriedSocket,
}

/// The mount kind of a session folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionFolderMountKind {
    /// Linux FUSE.
    Fuse,
    /// macOS NFSv3.
    Nfs,
}

/// One session folder taken from a parsed record, with its descriptor socket.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct RebuiltSessionFolder {
    /// The state folder key.
    pub(super) state_folder_key: String,
    /// The saved server reference.
    pub(super) server_reference: String,
    /// The folder name under `~/koshi` at mount time.
    pub(super) mount_key: String,
    /// The configured idle minutes of the folder.
    pub(super) idle_minutes: u32,
    /// The mount kind.
    pub(super) mount_kind: SessionFolderMountKind,
    /// The carried descriptor socket.
    pub(super) carried_socket: CarriedSocket,
}

/// One forward record as the record carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedForwardRecord {
    /// The record's id.
    pub(super) forward_id: u64,
    /// Which machine listens.
    pub(super) direction: ForwardDirection,
    /// The listen end with its bound port filled in.
    pub(super) bound_listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    pub(super) connect_end: ForwardConnectEnd,
    /// The hash of the grant the carrying client was admitted under.
    pub(super) grant_token_hash: String,
    /// How long the record stood away when the record was written,
    /// milliseconds; 0 for a live record, which the next image also holds
    /// away until its client returns.
    pub(super) away_elapsed_ms: u64,
    /// Which connection in `connections` carries this record, by index.
    pub(super) connection_index: usize,
}

/// One carried forward connection as the record carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedForwardConnection {
    /// The hash of the grant the connection was admitted under.
    pub(super) grant_token_hash: String,
    /// The hash of the resume token the last admitted answer carried.
    pub(super) current_resume_token_hash: String,
    /// The hash carried before that one, when it stands.
    pub(super) previous_resume_token_hash: Option<String>,
    /// How long the connection stood away when the record was written,
    /// milliseconds; 0 for a live connection.
    pub(super) away_elapsed_ms: u64,
    /// Which side of the connection its engine serves.
    pub(super) role: ForwardStreamRole,
    /// The link generation its engine holds.
    pub(super) link_generation: u64,
    /// The next viewer stream identifier.
    pub(super) next_viewer_stream_id: u64,
    /// The next router stream identifier.
    pub(super) next_router_stream_id: u64,
    /// The highest viewer stream identifier opened.
    pub(super) highest_viewer_open_stream_id: u32,
    /// The highest router stream identifier opened.
    pub(super) highest_router_open_stream_id: u32,
    /// The forward records its engine holds, with their standing.
    pub(super) held_forwards: Vec<RecordedHeldForward>,
    /// Every open stream.
    pub(super) streams: Vec<RecordedCarriedStream>,
}

/// One held forward's standing as the record carries it. `connect_end` is
/// `None` when this side listens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedHeldForward {
    /// The forward record's id.
    pub(super) forward_id: u64,
    /// The end each of its streams connects to, when this side connects.
    pub(super) connect_end: Option<ForwardConnectEnd>,
}

/// One stream as the record carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedCarriedStream {
    /// The stream identifier.
    pub(super) stream_id: u32,
    /// The forward record the stream belongs to.
    pub(super) forward_id: u64,
    /// Where the stream stands in its open, with its socket.
    pub(super) open_state: RecordedStreamOpenState,
    /// Bytes read from the socket and not yet covered by the peer's
    /// grant, base64.
    pub(super) kept_bytes_base64: String,
    /// The peer's last written count for the outgoing direction.
    pub(super) granted_byte_count: u64,
    /// Bytes read from the socket.
    pub(super) read_byte_count: u64,
    /// The socket read returned end of input.
    pub(super) has_seen_end_of_input: bool,
    /// Received, unwritten bytes, base64.
    pub(super) queued_bytes_base64: String,
    /// Bytes written to the socket.
    pub(super) written_byte_count: u64,
    /// The last count a grant named.
    pub(super) last_granted_byte_count: u64,
    /// The total bytes the peer sends in this direction, once its end
    /// frame arrived.
    pub(super) peer_end_byte_count: Option<u64>,
    /// The socket write half shut down at the peer end count.
    pub(super) has_delivered_end: bool,
}

/// Where one recorded stream stands in its open. A socket is named by its
/// index into the envelope's carried sockets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum RecordedStreamOpenState {
    /// This router opened the stream, and the viewer's answer is pending.
    PendingOpen {
        /// The stream's socket.
        socket_index: usize,
    },
    /// The viewer opened the stream, and this router's connect is pending:
    /// the reading router connects it again. No socket.
    Connecting,
    /// Both ends of the stream are connected.
    Open {
        /// The stream's socket.
        socket_index: usize,
    },
}

/// One router listener as the record carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedRouterListener {
    /// The record the listener belongs to.
    pub(super) forward_id: u64,
    /// Its bound sockets, by index into the envelope's carried sockets.
    pub(super) socket_indices: Vec<usize>,
    /// Its pending connections: stream sockets, by index into the same
    /// list, offered first by the next image.
    pub(super) pending_socket_indices: Vec<usize>,
}

/// One connection input to [`build_router_resume_file`]: an exported
/// carried connection and the registry words it rebuilds under.
pub(super) struct RouterResumeConnectionInput {
    /// The hash of the grant the connection was admitted under.
    pub(super) grant_token_hash: String,
    /// The hash of the resume token the last admitted answer carried.
    pub(super) current_resume_token_hash: String,
    /// The hash carried before that one, when it stands.
    pub(super) previous_resume_token_hash: Option<String>,
    /// How long the connection stood away, milliseconds; 0 when live.
    pub(super) away_elapsed_ms: u64,
    /// The exported connection.
    pub(super) carried: CarriedForwardConnection,
}

/// What reading `router.resume` gave.
pub(super) struct RouterResumeRead {
    /// What the read found.
    pub(super) outcome: RouterResumeReadOutcome,
    /// The router process that wrote a record naming this process as its
    /// reader, when the writer is another process. `None` when no such
    /// record stood.
    #[cfg(windows)]
    pub(super) previous_router_process: Option<RouterProcessIdentity>,
}

impl RouterResumeRead {
    /// A read with `outcome` and no previous router.
    fn from_outcome(outcome: RouterResumeReadOutcome) -> RouterResumeRead {
        RouterResumeRead {
            outcome,
            #[cfg(windows)]
            previous_router_process: None,
        }
    }
}

/// One process, named by its id and its start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RouterProcessIdentity {
    /// The process id.
    pub(super) process_id: u32,
    /// When the process started, milliseconds since the Unix epoch.
    pub(super) start_time_unix_millis: u64,
}

impl RouterProcessIdentity {
    /// The process `process_id` names now, with its start time. `None`
    /// when the process cannot be read.
    pub(super) fn find(process_id: u32) -> Option<RouterProcessIdentity> {
        Some(RouterProcessIdentity {
            process_id,
            start_time_unix_millis: process_start_unix_millis(process_id)?,
        })
    }
}

/// What reading `router.resume` found.
pub(super) enum RouterResumeReadOutcome {
    /// No record stands: the router starts with no forward.
    Absent,
    /// A record for this process, parsed whole and deleted from disk. Its
    /// sockets stand open in this process until rebuilt or dropped.
    Parsed(Box<ParsedRouterResume>),
    /// A record stood and was rejected — another process's, a format this
    /// build does not read, or a body it cannot decode — and was deleted.
    /// Sockets a rejected record named for this process were closed;
    /// another process's numbers were never touched.
    Rejected,
}

/// A parsed record, ready to rebuild from.
pub(super) struct ParsedRouterResume {
    /// Every carried socket, owned. `None` once a socket is taken.
    carried_sockets: Vec<Option<OwnedCarriedSocket>>,
    /// The decoded body.
    body: RouterResumeBody,
}

impl ParsedRouterResume {
    /// Take every session folder descriptor and its carried socket. An entry
    /// whose socket index names no socket is dropped with a warning.
    pub(super) fn take_session_folders(&mut self) -> Vec<RebuiltSessionFolder> {
        let mut session_folders: Vec<RebuiltSessionFolder> = Vec::new();
        for recorded_folder in std::mem::take(&mut self.body.session_folders) {
            let (mount_kind, socket_index) = match recorded_folder.mount {
                RecordedSessionFolderMount::Fuse { socket_index } => {
                    (SessionFolderMountKind::Fuse, socket_index)
                }
                RecordedSessionFolderMount::Nfs { socket_index } => {
                    (SessionFolderMountKind::Nfs, socket_index)
                }
            };
            match take_carried_socket(&mut self.carried_sockets, socket_index) {
                Some(carried_socket) => session_folders.push(RebuiltSessionFolder {
                    state_folder_key: recorded_folder.state_folder_key,
                    server_reference: recorded_folder.server_reference,
                    mount_key: recorded_folder.mount_key,
                    idle_minutes: recorded_folder.idle_minutes,
                    mount_kind,
                    carried_socket,
                }),
                None => tracing::warn!(
                    "a carried session folder {} names no socket; the folder is dropped",
                    recorded_folder.state_folder_key
                ),
            }
        }
        session_folders
    }
}

/// Take the carried socket at `socket_index`, ownership given up. `None`
/// when the index names no socket or it was taken already.
fn take_carried_socket(
    carried_sockets: &mut [Option<OwnedCarriedSocket>],
    socket_index: usize,
) -> Option<CarriedSocket> {
    carried_sockets
        .get_mut(socket_index)?
        .take()
        .and_then(OwnedCarriedSocket::into_carried_socket)
}

/// Write `file` to `record_path` atomically, streamed.
///
/// # Errors
/// The failure text of the atomic write.
pub(super) fn write_router_resume_file(
    record_path: &Path,
    file: &RouterResumeFile,
) -> Result<(), String> {
    koshi_storage::atomic::write_atomic_streamed(record_path, |file_writer| {
        serde_json::to_writer(file_writer, file).map_err(std::io::Error::other)
    })
    .map_err(|storage_error| storage_error.to_string())
}

/// Assemble the record file from exported connections, record rows and
/// carried listeners. Socket indices are assigned here, streams first,
/// then listeners and their pending connections. The abandoned sockets of
/// `carried_router_listeners` come last, named by no stream or listener:
/// the reading process closes them.
#[must_use]
pub(super) fn build_router_resume_file(
    reader_process: RouterProcessIdentity,
    writer_process: RouterProcessIdentity,
    next_forward_id: u64,
    records: Vec<RecordedForwardRecord>,
    connections: Vec<RouterResumeConnectionInput>,
    carried_router_listeners: CarriedRouterListeners,
    session_folder_inputs: Vec<RouterResumeSessionFolderInput>,
) -> RouterResumeFile {
    let mut carried_sockets: Vec<CarriedSocket> = Vec::new();
    let mut recorded_connections: Vec<RecordedForwardConnection> =
        Vec::with_capacity(connections.len());
    for connection in connections {
        let carried = connection.carried;
        let mut recorded_streams = Vec::with_capacity(carried.streams.len());
        for stream in carried.streams {
            let open_state = match stream.open_state {
                CarriedStreamOpenState::PendingOpen { socket } => {
                    carried_sockets.push(socket);
                    RecordedStreamOpenState::PendingOpen {
                        socket_index: carried_sockets.len() - 1,
                    }
                }
                CarriedStreamOpenState::Open { socket } => {
                    carried_sockets.push(socket);
                    RecordedStreamOpenState::Open {
                        socket_index: carried_sockets.len() - 1,
                    }
                }
                CarriedStreamOpenState::Connecting => RecordedStreamOpenState::Connecting,
            };
            recorded_streams.push(RecordedCarriedStream {
                stream_id: stream.stream_id,
                forward_id: stream.forward_id,
                open_state,
                kept_bytes_base64: stream.kept_bytes_base64,
                granted_byte_count: stream.granted_byte_count,
                read_byte_count: stream.read_byte_count,
                has_seen_end_of_input: stream.has_seen_end_of_input,
                queued_bytes_base64: stream.queued_bytes_base64,
                written_byte_count: stream.written_byte_count,
                last_granted_byte_count: stream.last_granted_byte_count,
                peer_end_byte_count: stream.peer_end_byte_count,
                has_delivered_end: stream.has_delivered_end,
            });
        }
        recorded_connections.push(RecordedForwardConnection {
            grant_token_hash: connection.grant_token_hash,
            current_resume_token_hash: connection.current_resume_token_hash,
            previous_resume_token_hash: connection.previous_resume_token_hash,
            away_elapsed_ms: connection.away_elapsed_ms,
            role: carried.role,
            link_generation: carried.link_generation,
            next_viewer_stream_id: carried.next_viewer_stream_id,
            next_router_stream_id: carried.next_router_stream_id,
            highest_viewer_open_stream_id: carried.highest_viewer_open_stream_id,
            highest_router_open_stream_id: carried.highest_router_open_stream_id,
            held_forwards: carried
                .held_forwards
                .into_iter()
                .map(|(forward_id, held_forward)| RecordedHeldForward {
                    forward_id,
                    connect_end: match held_forward {
                        CarriedHeldForward::Listens => None,
                        CarriedHeldForward::Connects { connect_end } => Some(connect_end),
                    },
                })
                .collect(),
            streams: recorded_streams,
        });
    }
    let mut recorded_listeners: Vec<RecordedRouterListener> = Vec::new();
    for listener_input in carried_router_listeners.listeners {
        let mut socket_indices: Vec<usize> = Vec::new();
        for carried_socket in listener_input.listener_sockets {
            socket_indices.push(carried_sockets.len());
            carried_sockets.push(carried_socket);
        }
        let mut pending_socket_indices: Vec<usize> = Vec::new();
        for carried_socket in listener_input.pending_sockets {
            pending_socket_indices.push(carried_sockets.len());
            carried_sockets.push(carried_socket);
        }
        if !socket_indices.is_empty() {
            recorded_listeners.push(RecordedRouterListener {
                forward_id: listener_input.forward_id,
                socket_indices,
                pending_socket_indices,
            });
        }
    }
    carried_sockets.extend(carried_router_listeners.abandoned_sockets);
    let mut recorded_session_folders: Vec<RecordedSessionFolder> =
        Vec::with_capacity(session_folder_inputs.len());
    for session_folder_input in session_folder_inputs {
        carried_sockets.push(session_folder_input.carried_socket);
        let socket_index = carried_sockets.len() - 1;
        let mount = match session_folder_input.mount_kind {
            SessionFolderMountKind::Fuse => RecordedSessionFolderMount::Fuse { socket_index },
            SessionFolderMountKind::Nfs => RecordedSessionFolderMount::Nfs { socket_index },
        };
        recorded_session_folders.push(RecordedSessionFolder {
            state_folder_key: session_folder_input.state_folder_key,
            server_reference: session_folder_input.server_reference,
            mount_key: session_folder_input.mount_key,
            idle_minutes: session_folder_input.idle_minutes,
            mount,
        });
    }
    RouterResumeFile {
        format: ROUTER_RESUME_FORMAT.maximum_version,
        reader_process_id: reader_process.process_id,
        reader_process_start_time_unix_millis: reader_process.start_time_unix_millis,
        writer_process_id: writer_process.process_id,
        writer_process_start_time_unix_millis: writer_process.start_time_unix_millis,
        carried_sockets,
        body: RouterResumeBody {
            next_forward_id,
            records,
            connections: recorded_connections,
            listeners: recorded_listeners,
            session_folders: recorded_session_folders,
        },
    }
}

/// When process `process_id` started, in milliseconds since the Unix
/// epoch. `None` when the process cannot be read.
pub(super) fn process_start_unix_millis(process_id: u32) -> Option<u64> {
    koshi_host::process_tree::find_process_record(process_id)
        .and_then(|process_record| {
            process_record
                .started_at
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
        })
        .map(|start_age| start_age.as_millis() as u64)
}

/// Read, check and delete the record at `record_path`.
///
/// The envelope parses first, into socket descriptions that own nothing.
/// An envelope that does not parse, or a reader (process id, start time)
/// other than this process's own, deletes the file, warns, rejects, and
/// closes no descriptor. Only after the reader check do the descriptions
/// become owned sockets. A format outside this build's range, or a body
/// that does not decode, then deletes the file, closes every socket the
/// envelope lists, warns, and rejects.
///
/// On Windows, a record that passes the reader check names its writer as
/// the previous router when the writer is another process, also when the
/// record is then rejected.
///
/// # Panics
/// Never. Every failure is the `Rejected` outcome.
pub(super) fn read_router_resume_record(record_path: &Path) -> RouterResumeRead {
    let record_bytes = match std::fs::read(record_path) {
        Ok(record_bytes) => record_bytes,
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => {
            return RouterResumeRead::from_outcome(RouterResumeReadOutcome::Absent);
        }
        Err(read_error) => {
            tracing::warn!(
                "the router resume record could not be read ({read_error}); \
                 the router starts with no forward"
            );
            return RouterResumeRead::from_outcome(RouterResumeReadOutcome::Rejected);
        }
    };
    let envelope: RouterResumeEnvelope = match serde_json::from_slice(&record_bytes) {
        Ok(envelope) => envelope,
        Err(parse_error) => {
            tracing::warn!(
                "the router resume record could not be read ({parse_error}); \
                 the router starts with no forward"
            );
            let _ = std::fs::remove_file(record_path);
            return RouterResumeRead::from_outcome(RouterResumeReadOutcome::Rejected);
        }
    };
    let is_reader_this_process = envelope.reader_process_id == std::process::id()
        && process_start_unix_millis(std::process::id())
            == Some(envelope.reader_process_start_time_unix_millis);
    if !is_reader_this_process {
        tracing::warn!(
            "a router resume record of process {} (started at {} ms) stands in this \
             runtime directory; it is deleted and touches no descriptor",
            envelope.reader_process_id,
            envelope.reader_process_start_time_unix_millis
        );
        let _ = std::fs::remove_file(record_path);
        return RouterResumeRead::from_outcome(RouterResumeReadOutcome::Rejected);
    }
    let _ = std::fs::remove_file(record_path);
    #[cfg(windows)]
    let previous_router_process =
        (envelope.writer_process_id != std::process::id()).then_some(RouterProcessIdentity {
            process_id: envelope.writer_process_id,
            start_time_unix_millis: envelope.writer_process_start_time_unix_millis,
        });
    let owned_carried_sockets: Vec<OwnedCarriedSocket> = envelope
        .carried_sockets
        .into_iter()
        .map(|carried_socket| OwnedCarriedSocket {
            socket: Some(carried_socket),
        })
        .collect();
    let outcome = if envelope.format < ROUTER_RESUME_FORMAT.minimum_version
        || envelope.format > ROUTER_RESUME_FORMAT.maximum_version
    {
        tracing::warn!(
            "the router resume record writes format {}, which this build does not read; \
             its carried sockets are closed and the router starts with no forward",
            envelope.format
        );
        RouterResumeReadOutcome::Rejected
    } else {
        match serde_json::from_str::<RouterResumeBody>(envelope.body.get()) {
            Ok(body) => RouterResumeReadOutcome::Parsed(Box::new(ParsedRouterResume {
                carried_sockets: owned_carried_sockets.into_iter().map(Some).collect(),
                body,
            })),
            Err(parse_error) => {
                tracing::warn!(
                    "the router resume record body could not be read ({parse_error}); \
                     its carried sockets are closed and the router starts with no forward"
                );
                RouterResumeReadOutcome::Rejected
            }
        }
    };
    RouterResumeRead {
        outcome,
        #[cfg(windows)]
        previous_router_process,
    }
}

/// The instant `elapsed_ms` before `now`, or `now` when that subtraction
/// underflows.
fn instant_before(now: Instant, elapsed_ms: u64) -> Instant {
    now.checked_sub(Duration::from_millis(elapsed_ms))
        .unwrap_or(now)
}

/// The grant hashes a token store still admits: its host-wide records
/// that stand now. Empty when no store path stands or the store cannot
/// be read: a connection is kept only when its grant is positively
/// active in a store that was read.
fn load_active_grant_hashes(token_store_path: Option<&Path>) -> HashSet<String> {
    let Some(token_store_path) = token_store_path else {
        return HashSet::new();
    };
    let Ok(token_store) = TokenStore::load_token_store_from_path(token_store_path) else {
        return HashSet::new();
    };
    let now = SystemTime::now();
    token_store
        .token_records
        .iter()
        .filter(|token_record| {
            token_record.scope == TokenScope::HostWide
                && token_record.build_token_entry().is_active_at(now)
        })
        .map(|token_record| token_record.token_hash.clone())
        .collect()
}

/// Rebuild both registries from a parsed record at `now`. Every carried
/// connection becomes away under its grant with its imported engine;
/// every record joins away under its connection's engine; a listener
/// rebuilds its accept threads; the next forward id is restored last.
/// A stream whose socket or bytes fail is dropped with a warning naming
/// its forward id; a record whose listener fails, or a router-listen
/// record that carries no listener, is dropped and its engine stops
/// holding it. A connection whose grant is not positively
/// active in a read token store is dropped whole, sockets closed.
pub(super) fn rebuild_registries_from_resume(
    parsed: ParsedRouterResume,
    now: Instant,
    token_store_path: Option<&Path>,
) -> (ForwardConnectionRegistry, ForwardRecordRegistry) {
    let ParsedRouterResume {
        mut carried_sockets,
        body,
    } = parsed;
    let active_grant_hashes = load_active_grant_hashes(token_store_path);
    let mut forward_registry = ForwardConnectionRegistry::new();
    let mut forward_records = ForwardRecordRegistry::new();
    let mut engine_by_connection_index: HashMap<usize, ForwardStreamEngine> = HashMap::new();

    for (connection_index, recorded_connection) in body.connections.iter().enumerate() {
        if !active_grant_hashes.contains(&recorded_connection.grant_token_hash) {
            tracing::warn!(
                "a carried forward connection's grant is not active in the token \
                 store; its sockets are closed"
            );
            continue;
        }
        let mut carried_streams: Vec<CarriedForwardStream> = Vec::new();
        for recorded_stream in &recorded_connection.streams {
            let open_state = match recorded_stream.open_state {
                RecordedStreamOpenState::PendingOpen { socket_index } => {
                    take_carried_socket(&mut carried_sockets, socket_index)
                        .map(|socket| CarriedStreamOpenState::PendingOpen { socket })
                }
                RecordedStreamOpenState::Open { socket_index } => {
                    take_carried_socket(&mut carried_sockets, socket_index)
                        .map(|socket| CarriedStreamOpenState::Open { socket })
                }
                RecordedStreamOpenState::Connecting => Some(CarriedStreamOpenState::Connecting),
            };
            let Some(open_state) = open_state else {
                tracing::warn!(
                    "a carried stream {} of forward {} names no socket; the stream is dropped",
                    recorded_stream.stream_id,
                    recorded_stream.forward_id
                );
                continue;
            };
            carried_streams.push(CarriedForwardStream {
                stream_id: recorded_stream.stream_id,
                forward_id: recorded_stream.forward_id,
                kept_bytes_base64: recorded_stream.kept_bytes_base64.clone(),
                granted_byte_count: recorded_stream.granted_byte_count,
                read_byte_count: recorded_stream.read_byte_count,
                has_seen_end_of_input: recorded_stream.has_seen_end_of_input,
                queued_bytes_base64: recorded_stream.queued_bytes_base64.clone(),
                written_byte_count: recorded_stream.written_byte_count,
                last_granted_byte_count: recorded_stream.last_granted_byte_count,
                peer_end_byte_count: recorded_stream.peer_end_byte_count,
                has_delivered_end: recorded_stream.has_delivered_end,
                open_state,
            });
        }
        let carried_connection = CarriedForwardConnection {
            role: recorded_connection.role,
            link_generation: recorded_connection.link_generation,
            next_viewer_stream_id: recorded_connection.next_viewer_stream_id,
            next_router_stream_id: recorded_connection.next_router_stream_id,
            highest_viewer_open_stream_id: recorded_connection.highest_viewer_open_stream_id,
            highest_router_open_stream_id: recorded_connection.highest_router_open_stream_id,
            held_forwards: recorded_connection
                .held_forwards
                .iter()
                .map(|held_forward| {
                    (
                        held_forward.forward_id,
                        match &held_forward.connect_end {
                            None => CarriedHeldForward::Listens,
                            Some(connect_end) => CarriedHeldForward::Connects {
                                connect_end: connect_end.clone(),
                            },
                        },
                    )
                })
                .collect(),
            streams: carried_streams,
            dropped_stream_ids: Vec::new(),
        };
        let Some(imported) =
            ForwardStreamEngine::import_carried_connection(carried_connection, connect_forward_end)
        else {
            tracing::warn!(
                "a carried forward connection could not be imported; its sockets are closed"
            );
            continue;
        };
        for (dropped_stream_id, dropped_forward_id) in &imported.dropped_streams {
            tracing::warn!(
                "carried stream {dropped_stream_id} of forward {dropped_forward_id} \
                 could not be imported; the stream is dropped"
            );
        }
        forward_registry.insert_carried_away_connection(AwayForwardConnection {
            grant_token_hash: recorded_connection.grant_token_hash.clone(),
            current_resume_token_hash: recorded_connection.current_resume_token_hash.clone(),
            previous_resume_token_hash: recorded_connection.previous_resume_token_hash.clone(),
            engine: imported.engine.clone(),
            went_away_at: instant_before(now, recorded_connection.away_elapsed_ms),
        });
        engine_by_connection_index.insert(connection_index, imported.engine);
    }

    let listener_by_forward_id: HashMap<u64, &RecordedRouterListener> = body
        .listeners
        .iter()
        .map(|listener| (listener.forward_id, listener))
        .collect();

    for recorded_record in &body.records {
        let Some(carrier_engine) = engine_by_connection_index
            .get(&recorded_record.connection_index)
            .cloned()
        else {
            continue;
        };
        let router_listener = if let Some(recorded_listener) =
            listener_by_forward_id.get(&recorded_record.forward_id)
        {
            let mut listener_sockets: Vec<CarriedSocket> = Vec::new();
            let mut has_taken_all_sockets = true;
            for socket_index in &recorded_listener.socket_indices {
                match take_carried_socket(&mut carried_sockets, *socket_index) {
                    Some(carried_socket) => listener_sockets.push(carried_socket),
                    None => {
                        has_taken_all_sockets = false;
                        break;
                    }
                }
            }
            if !has_taken_all_sockets {
                tracing::warn!(
                    "a carried listener of forward {} names no socket; the record is dropped",
                    recorded_record.forward_id
                );
                carrier_engine.end_held_forward(recorded_record.forward_id);
                continue;
            }
            match BoundForwardListener::from_carried_sockets(listener_sockets) {
                Ok(bound_listener) => {
                    let mut pending_sockets: Vec<PendingAcceptedSocket> = Vec::new();
                    for pending_index in &recorded_listener.pending_socket_indices {
                        let Some(pending_carried_socket) =
                            take_carried_socket(&mut carried_sockets, *pending_index)
                        else {
                            tracing::warn!(
                                    "a carried pending connection of forward {} names no socket; it is dropped",
                                    recorded_record.forward_id
                                );
                            continue;
                        };
                        let split_result = pending_carried_socket
                            .wrap_stream_socket()
                            .and_then(koshi_ipc::forward_stream::split_stream_socket);
                        match split_result {
                            Ok(split_socket) => {
                                pending_sockets.push(PendingAcceptedSocket::Split(split_socket));
                            }
                            Err(_) => {
                                tracing::warn!(
                                        "a carried pending connection of forward {} could not be wrapped; it is dropped",
                                        recorded_record.forward_id
                                    );
                            }
                        }
                    }
                    let shared_listener = Arc::new(Mutex::new(RouterListenerShared {
                        forward_id: recorded_record.forward_id,
                        engine: carrier_engine.clone(),
                        signal: ForwardListenerSignal::new(),
                        paused_listener_sources: Vec::new(),
                        paused_pending_sockets: Vec::new(),
                    }));
                    spawn_router_accept_threads_from_sources(
                        &shared_listener,
                        bound_listener.into_accept_sources(),
                        pending_sockets,
                    );
                    Some(shared_listener)
                }
                Err(listener_error) => {
                    tracing::warn!(
                            "the carried listener of forward {} could not be rebuilt ({listener_error}); \
                             the record is dropped",
                            recorded_record.forward_id
                        );
                    carrier_engine.end_held_forward(recorded_record.forward_id);
                    continue;
                }
            }
        } else if recorded_record.direction == ForwardDirection::RouterListen {
            tracing::warn!(
                "forward {} listens on this machine and the record carries no listener for it; \
                 the record is dropped",
                recorded_record.forward_id
            );
            carrier_engine.end_held_forward(recorded_record.forward_id);
            continue;
        } else {
            None
        };
        forward_records.insert_carried_record(ForwardRecord {
            forward_id: recorded_record.forward_id,
            direction: recorded_record.direction,
            bound_listen_end: recorded_record.bound_listen_end.clone(),
            connect_end: recorded_record.connect_end.clone(),
            grant_token_hash: recorded_record.grant_token_hash.clone(),
            carrier_engine,
            away_since: Some(instant_before(now, recorded_record.away_elapsed_ms)),
            router_listener,
        });
    }
    forward_records.set_next_forward_id(body.next_forward_id);
    (forward_registry, forward_records)
}

#[cfg(test)]
mod tests;
