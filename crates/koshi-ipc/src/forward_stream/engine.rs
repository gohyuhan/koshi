//! The stream engine: one engine serves a viewer or a router forward
//! connection. It owns the stream table under one mutex. No thread holds
//! the lock across a socket or link call.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use koshi_host::open_file_limit::raise_open_file_limit;

use super::frame::{
    build_forward_data_frame_head, decode_forward_data_frame, ForwardConnectEnd,
    ForwardControlFrame, ForwardDataFrame, ForwardDirection, ForwardListenEnd,
    ForwardRegisterRefusal, StreamRefusal, StreamUrgency, FORWARD_KEEPALIVE_INTERVAL_DURATION,
    FORWARD_LINK_SILENCE_LIMIT_DURATION, MAX_FORWARD_DATA_BYTE_COUNT,
    MAX_STREAM_COUNT_PER_CONNECTION, STREAM_RECEIVE_WINDOW_BYTE_COUNT,
};
use super::link_check::{
    compute_answer_window, LinkCheck, LinkCheckVerdict, CHECK_START_WAIT_DURATION,
};
use super::stream_socket::{
    carried_socket_from_stream_socket, CarriedSocket, PausableStepOutcome, StreamSocket,
    StreamSocketCloser,
};
use crate::error::IpcError;
use crate::file_service::{FileServiceCall, FileServiceStreamKind};
use crate::remote_wire::{StreamResume, StreamResumeCount};
use crate::tls::SendQueueWatch;
use crate::transport::{FrameReader, FrameWriter, ReceivedFrame, WorkProgress};

/// Which side of a forward connection the engine serves. Each side opens
/// the streams of the forward records it listens for, and connects the
/// streams the other side opens for the records it does not listen for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ForwardStreamRole {
    /// The viewer side: this engine opens odd stream identifiers.
    Viewer,
    /// The router side: this engine opens even stream identifiers.
    Router,
}

/// One accepted socket split for its stream's reader and writer threads,
/// before any stream identifier is taken for it.
pub struct SplitStreamSocket {
    reader_socket: StreamSocket,
    writer_socket: StreamSocket,
    socket_closer: StreamSocketCloser,
}

impl SplitStreamSocket {
    /// The carried form of this socket's reader end, for a restart carry.
    /// The split socket itself stays with the holder.
    ///
    /// # Errors
    /// The OS failure of duplicating the socket toward the target process.
    pub fn get_carried_socket(&self, target_process_id: u32) -> io::Result<CarriedSocket> {
        carried_socket_from_stream_socket(&self.reader_socket, target_process_id)
    }

    /// The Unix descriptor of this socket's reader end.
    #[cfg(unix)]
    #[must_use]
    pub fn get_unix_descriptor(&self) -> Option<i32> {
        Some(self.reader_socket.get_descriptor())
    }
}

impl std::fmt::Debug for SplitStreamSocket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SplitStreamSocket")
            .finish_non_exhaustive()
    }
}

/// Split `socket` for its stream's reader and writer threads.
///
/// # Errors
/// The failure of copying the socket's handle.
pub fn split_stream_socket(socket: StreamSocket) -> io::Result<SplitStreamSocket> {
    let (reader_socket, writer_socket, socket_closer) = socket.split_for_workers()?;
    Ok(SplitStreamSocket {
        reader_socket,
        writer_socket,
        socket_closer,
    })
}

/// Why [`ForwardStreamEngine::open_stream`] opened no stream.
#[derive(Debug)]
pub enum StreamOpenRefusal {
    /// No link stands, or this engine does not hold the forward as one it
    /// listens for. The socket comes back, with the engine's change count
    /// at the refusal for [`ForwardStreamEngine::wait_for_change`].
    NotReady {
        /// The socket, still open.
        split_socket: SplitStreamSocket,
        /// The engine's change count at the refusal.
        change_count: u64,
    },
    /// The engine is closed, or its stream identifiers ran out and it
    /// closed. The socket comes back, still open.
    EngineClosed {
        /// The socket, still open.
        split_socket: SplitStreamSocket,
    },
    /// The connection holds [`MAX_STREAM_COUNT_PER_CONNECTION`] streams.
    /// The socket is closed.
    StreamLimitReached,
}

/// What this side does with the streams of one forward record it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HeldForward {
    /// This side listens: it opens the record's streams.
    Listens,
    /// The peer listens: this side connects each stream the peer opens
    /// for the record to `connect_end`.
    Connects {
        /// The end each of the record's streams connects to.
        connect_end: ForwardConnectEnd,
    },
}

impl HeldForward {
    /// What a side of `role` does with a record of `direction` whose
    /// streams connect to `connect_end`: the viewer listens for a
    /// `ViewerListen` record and the router for a `RouterListen` one.
    fn from_role_and_direction(
        role: ForwardStreamRole,
        direction: ForwardDirection,
        connect_end: ForwardConnectEnd,
    ) -> HeldForward {
        match (role, direction) {
            (ForwardStreamRole::Viewer, ForwardDirection::ViewerListen)
            | (ForwardStreamRole::Router, ForwardDirection::RouterListen) => HeldForward::Listens,
            (ForwardStreamRole::Viewer, ForwardDirection::RouterListen)
            | (ForwardStreamRole::Router, ForwardDirection::ViewerListen) => {
                HeldForward::Connects { connect_end }
            }
        }
    }
}

/// One register ask this side sent that the peer has not answered: what
/// the record is once it registers.
#[derive(Debug)]
struct PendingRegistration {
    /// Which machine listens.
    direction: ForwardDirection,
    /// The end a connection through the forward connects to.
    connect_end: ForwardConnectEnd,
}

/// Why a held link ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardLinkEndReason {
    /// A read error, a write error, the silence limit, or a check of a waiting
    /// call that found the link silent: the link dropped and the streams stay
    /// for a return.
    Dropped,
    /// The viewer sent `Goodbye`: every stream ended on purpose.
    Goodbye,
    /// A frame broke the protocol: the connection ended.
    ProtocolViolation,
    /// This side closed the connection.
    Closed,
}

/// Why a resume could not be prepared from the peer's stream resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareResumeError {
    /// A peer count outside
    /// `[granted, peer written, peer received, read]` for its stream.
    /// `stream_id` names the stream.
    PeerCountOutOfRange {
        /// The stream whose peer count broke the range.
        stream_id: u32,
    },
    /// The peer listed one stream twice. `stream_id` names the stream.
    DuplicateStreamCount {
        /// The stream listed twice.
        stream_id: u32,
    },
    /// The peer listed a stream as open while this side still connects
    /// it, or as not open while this side holds the peer's open answer
    /// for a stream this side opened. `stream_id` names the stream.
    OpenStateMismatch {
        /// The stream whose open state the peer contradicted.
        stream_id: u32,
    },
    /// Another admission claimed a newer link generation.
    Superseded,
    /// The connection is closed.
    Closed,
}

/// Connects the end of one stream on this machine: the plain function the
/// engine's connect workers run.
pub type ConnectStreamEndFunction = fn(&ForwardConnectEnd) -> Result<StreamSocket, StreamRefusal>;

/// Serves one call stream, over the socket end the engine's pair
/// made for it. The handler receives the stream kind:
/// [`FileServiceStreamKind::Call`] for a call stream and
/// [`FileServiceStreamKind::Watch`] for the watch stream. Dropping
/// the socket ends the stream. The engine calls the handler on its
/// connect worker before it queues `StreamOpened`. The handler
/// returns promptly and spawns its own thread for long work. The
/// handler answers `true` when it took the stream; `false` refuses
/// the stream.
pub type CallStreamHandler = Arc<dyn Fn(StreamSocket, FileServiceStreamKind) -> bool + Send + Sync>;

/// What the streams a peer opens connect to on this machine. One field
/// stands in the table from construction. No frame changes it.
pub enum StreamService {
    /// Streams connect to the ends forward records name, through the
    /// given function.
    ForwardEnds(ConnectStreamEndFunction),
    /// Streams connect to the call handler. `None` on a viewer side,
    /// which serves no calls.
    FileServiceCalls(Option<CallStreamHandler>),
}

impl StreamService {
    /// Whether this service serves call streams.
    fn is_file_service(&self) -> bool {
        matches!(self, StreamService::FileServiceCalls(_))
    }
}

/// Where one stream stands in its open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamOpenState {
    /// This side opened the stream; the peer's answer is pending.
    PendingOpen,
    /// The peer opened the stream; this side's connect is pending.
    Connecting,
    /// Both ends are connected.
    Open,
}

/// Bytes this side reads from its socket and sends.
#[derive(Debug, Default)]
pub(super) struct OutgoingDirection {
    /// Every byte read and not yet covered by the peer's grant, from the
    /// granted count to the read count.
    pub(super) kept_bytes: VecDeque<u8>,
    /// The peer's last written count.
    pub(super) granted_byte_count: u64,
    /// Bytes handed to the link successfully.
    sent_byte_count: u64,
    /// Bytes read from the socket.
    pub(super) read_byte_count: u64,
    /// The socket read returned end of input.
    has_seen_end_of_input: bool,
    /// The end frame went out on the current link.
    has_announced_end_on_current_link: bool,
}

/// Bytes this side receives and writes to its socket.
#[derive(Debug, Default)]
pub(super) struct IncomingDirection {
    /// Received, unwritten bytes. At most
    /// [`STREAM_RECEIVE_WINDOW_BYTE_COUNT`] bytes.
    pub(super) queued_bytes: VecDeque<u8>,
    /// Bytes written to the socket.
    pub(super) written_byte_count: u64,
    /// The last count a grant named.
    pub(super) last_granted_byte_count: u64,
    /// The total bytes the peer sends in this direction, once its end frame
    /// arrived.
    pub(super) peer_end_byte_count: Option<u64>,
    /// The socket write half shut down at the peer end count.
    pub(super) has_delivered_end: bool,
}

/// Where the open frame of one call stream, which carries its call, stands:
/// still on this side, written whole to the link, or refused by the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDeliveryState {
    /// No write of the open frame to the link finished whole. The peer never
    /// got the call.
    Unsent,
    /// The open frame was written whole to the link. The peer may hold the
    /// call.
    Sent,
    /// The peer refused the stream before its call ran.
    Refused(StreamRefusal),
}

/// The [`CallDeliveryState`] of one call stream that this viewer engine
/// opened. The engine sets it; the caller reads it after the call ends
/// without an answer.
#[derive(Debug, Clone)]
pub struct CallDelivery {
    delivery_state: Arc<Mutex<CallDeliveryState>>,
}

impl CallDelivery {
    fn new() -> CallDelivery {
        CallDelivery {
            delivery_state: Arc::new(Mutex::new(CallDeliveryState::Unsent)),
        }
    }

    /// The state the engine set last.
    #[must_use]
    pub fn get_state(&self) -> CallDeliveryState {
        *self
            .delivery_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    fn set_state(&self, delivery_state: CallDeliveryState) {
        *self
            .delivery_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = delivery_state;
    }

    /// Set [`CallDeliveryState::Sent`] when the state is
    /// [`CallDeliveryState::Unsent`]. A refusal that the reader applied first
    /// stays.
    fn mark_sent(&self) {
        let mut delivery_state = self
            .delivery_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if *delivery_state == CallDeliveryState::Unsent {
            *delivery_state = CallDeliveryState::Sent;
        }
    }
}

/// A control frame that the link writer took off the queue and has not
/// finished writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlFrameInWrite {
    /// The open frame of the call stream `stream_id` that this viewer opened.
    OpenCall { stream_id: u32 },
    /// Any other control frame.
    Other,
}

/// Which outgoing stream an engine opens.
enum OutgoingStreamKind {
    /// A forward stream of one forward record.
    Forward { forward_id: u64 },
    /// A call stream of a file service connection that carries `call`, sent
    /// by the peer at `stream_urgency`. `call_delivery` follows its open frame.
    Call {
        stream_urgency: StreamUrgency,
        call: FileServiceCall,
        call_delivery: CallDelivery,
    },
    /// The watch stream of a file service connection.
    Watch,
}

/// One stream in the table.
pub(super) struct StreamEntry {
    stream_id: u32,
    /// The forward record this stream belongs to. Zero for a call stream.
    pub(super) forward_id: u64,
    pub(super) open_state: StreamOpenState,
    socket_closer: Option<StreamSocketCloser>,
    connect_end: Option<ForwardConnectEnd>,
    pub(super) outgoing: OutgoingDirection,
    pub(super) incoming: IncomingDirection,
    /// This side's socket failed: a reset frame is owed on the link.
    needs_reset_announcement: bool,
    /// The reset frame went out on the current link.
    has_announced_reset_on_current_link: bool,
    /// Whether this stream is the watch stream of the connection.
    pub(super) is_watch_stream: bool,
    /// When the link writer sends this stream's bytes. Every stream but a
    /// call stream opened as [`StreamUrgency::Background`] and not raised is
    /// [`StreamUrgency::Foreground`].
    pub(super) stream_urgency: StreamUrgency,
    /// The call that the open frame of a peer's call stream carried, until a
    /// connect worker hands it to the call handler.
    call: Option<FileServiceCall>,
    /// Where the open frame of a call stream that this viewer opened stands.
    call_delivery: Option<CallDelivery>,
    /// Woken when the peer grant opens window space for the reader.
    reader_condvar: Arc<Condvar>,
    /// Woken when bytes arrive for the writer.
    writer_condvar: Arc<Condvar>,
    /// The reader socket its thread handed back at a pause, while the
    /// pause stands. `None` while no pause stands, or when the reader
    /// thread ended before the pause.
    pub(super) paused_reader_socket: Option<StreamSocket>,
    /// The writer socket its thread handed back at a pause.
    pub(super) paused_writer_socket: Option<StreamSocket>,
}

impl StreamEntry {
    pub(super) fn new(stream_id: u32, open_state: StreamOpenState) -> StreamEntry {
        StreamEntry {
            stream_id,
            forward_id: 0,
            open_state,
            socket_closer: None,
            connect_end: None,
            outgoing: OutgoingDirection::default(),
            incoming: IncomingDirection::default(),
            is_watch_stream: false,
            stream_urgency: StreamUrgency::Foreground,
            call: None,
            call_delivery: None,
            needs_reset_announcement: false,
            has_announced_reset_on_current_link: false,
            reader_condvar: Arc::new(Condvar::new()),
            writer_condvar: Arc::new(Condvar::new()),
            paused_reader_socket: None,
            paused_writer_socket: None,
        }
    }
}

/// Whether a link stands, and in which generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkState {
    NoLink,
    Live(u64),
    Down,
    Resuming,
    Closed,
}

/// Everything the engine threads share, under one lock.
pub(super) struct StreamTable {
    pub(super) stream_by_id: BTreeMap<u32, StreamEntry>,
    pub(super) pending_control_frames: VecDeque<ForwardControlFrame>,
    link_state: LinkState,
    link_generation: u64,
    link_end_reason: Option<ForwardLinkEndReason>,
    /// Whether the last link ended with no byte from the peer, or with its
    /// socket to the peer failing with no close from it.
    is_link_silent: bool,
    /// The reads of the current link that gave bytes.
    received_read_count: Arc<AtomicU64>,
    /// The send queue of the current link's socket, when the system reads it.
    send_queue_watch: Option<Arc<SendQueueWatch>>,
    /// The check that runs on the current link.
    link_check: Option<LinkCheck>,
    next_probe_id: u64,
    /// The probe whose answer measures the round trip, and when it was queued.
    round_trip_probe: Option<(u64, Instant)>,
    /// The last measured round trip of the link.
    round_trip_duration: Duration,
    pub(super) highest_viewer_open_stream_id: u32,
    pub(super) highest_router_open_stream_id: u32,
    last_data_stream_id: u32,
    is_closed: bool,
    role: ForwardStreamRole,
    next_viewer_stream_id: u64,
    next_router_stream_id: u64,
    pub(super) connect_queue: VecDeque<u32>,
    pub(super) running_connect_worker_count: usize,
    /// What the streams a peer opens connect to on this machine.
    stream_service: StreamService,
    /// Answers register, list and close asks from the peer.
    forward_control_handler: Option<ForwardControlHandler>,
    /// Runs when the router ends one forward record.
    forward_record_ended_handler: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Answers of register, list and close asks this side sent.
    control_ask_outcomes: HashMap<u64, ForwardControlAnswer>,
    next_control_request_id: u64,
    /// The control frame the link writer took off the queue and has not
    /// finished writing, or `None` while it writes none.
    control_frame_in_write: Option<ControlFrameInWrite>,
    /// The forward records this side holds, by id. A record is held once
    /// its register answer applies: on the viewer when the answer
    /// arrives, on the router when the answer queues. A stream the peer
    /// opens for a record this side does not hold as
    /// [`HeldForward::Connects`] is refused.
    held_forward_by_id: HashMap<u64, HeldForward>,
    /// The register asks this side sent, by registration id, until their
    /// answers arrive or the link ends.
    pending_registration_by_id: HashMap<u64, PendingRegistration>,
    /// Rises on every change that can let a refused open through: a link
    /// state change, a held record change, a close, and
    /// [`ForwardStreamEngine::wake_waiters`].
    change_count: u64,
    /// Whether stream socket I/O stands paused for a carry: every
    /// reader and writer thread has left, or leaves at its next check,
    /// and its socket stands in its entry.
    pub(super) is_stream_io_paused: bool,
    /// The socket read or write steps running now, one per thread at
    /// most. A pause waits for this count to reach zero.
    running_socket_step_count: usize,
    /// The reader and writer threads running now. A pause waits for this
    /// count to reach zero.
    pub(super) live_stream_worker_count: usize,
    /// The register asks from the peer whose handler runs now.
    pub(super) running_registration_count: usize,
    /// The ids [`ForwardStreamEngine::end_held_forward`] ended while a
    /// register handler ran. A register answer that names one of them is
    /// refused with
    /// [`ForwardRegisterRefusal::RecordEndedDuringRegistration`]. Empty
    /// whenever no register handler runs.
    pub(super) ended_forward_ids_during_registration: HashSet<u64>,
}

/// The handler that answers register, list and close asks from the peer.
/// It receives the engine the ask arrived on.
pub(super) type ForwardControlHandler = Arc<
    dyn Fn(&ForwardStreamEngine, ForwardControlAskRequest) -> ForwardControlAnswer + Send + Sync,
>;

/// What a register, list or close ask from the peer asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardControlAskRequest {
    /// Register one forward record.
    Register {
        /// Which machine listens.
        direction: super::frame::ForwardDirection,
        /// The listen end the record holds.
        listen_end: super::frame::ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: ForwardConnectEnd,
    },
    /// List the records the caller may see.
    List,
    /// End one forward, or every visible forward with `None`.
    Close(Option<u64>),
}

/// The answer to a register, list or close ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardControlAnswer {
    /// The forward registered.
    Registered {
        /// The record's id.
        forward_id: u64,
        /// The listen end with its bound port filled in.
        bound_listen_end: super::frame::ForwardListenEnd,
    },
    /// The registration was refused.
    RegisterRefused(super::frame::ForwardRegisterRefusal),
    /// The records the caller may see.
    Listed(Vec<super::frame::ForwardRecordRow>),
    /// The forwards that ended.
    Closed(Vec<u64>),
}

/// The shared state: the table under one mutex, one condvar for the link
/// writer thread, and one condvar for the engine-level waits (a stream
/// place, an open outcome, a link drop). Each stream holds its own
/// reader and writer condvars.
pub(super) struct SharedStreamTableState {
    table: Mutex<StreamTable>,
    link_writer_condvar: Condvar,
    engine_condvar: Condvar,
    /// The read end every stream thread polls beside its socket. A pause
    /// writes one byte here; threads that leave on the pause do not read
    /// it, so level-triggered readiness wakes every poller in turn.
    wake_read_end: WakeReadEnd,
    /// The write end a pause writes its one byte to.
    wake_write_end: WakeWriteEnd,
}

/// The read end of a wake pair.
#[cfg(unix)]
pub(crate) type WakeReadEnd = std::os::unix::net::UnixStream;
/// The read end of a wake pair.
#[cfg(windows)]
pub(crate) type WakeReadEnd = std::net::TcpStream;
/// The write end of a wake pair.
#[cfg(unix)]
pub(crate) type WakeWriteEnd = std::os::unix::net::UnixStream;
/// The write end of a wake pair.
#[cfg(windows)]
pub(crate) type WakeWriteEnd = std::net::TcpStream;

/// One connected wake pair for an engine or a bound listener: a Unix
/// socket pair on Unix, a loopback TCP pair on Windows. Both ends
/// non-blocking. The pair is close-on-exec (std sets it on Unix) and never
/// carried. On Windows the accepted read end is the connection this
/// process's own write end made: acceptances from any other peer address
/// are dropped.
///
/// # Errors
/// The OS failure of creating, connecting or configuring the pair, such
/// as a process out of descriptors or sockets.
pub(crate) fn create_wake_socket_pair() -> io::Result<(WakeReadEnd, WakeWriteEnd)> {
    #[cfg(unix)]
    {
        let (read_end, write_end) = std::os::unix::net::UnixStream::pair()?;
        read_end.set_nonblocking(true)?;
        write_end.set_nonblocking(true)?;
        Ok((read_end, write_end))
    }
    #[cfg(windows)]
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let listen_address = listener.local_addr()?;
        let write_end = std::net::TcpStream::connect(listen_address)?;
        let write_end_address = write_end.local_addr()?;
        let read_end = loop {
            let (accepted_stream, peer_address) = listener.accept()?;
            if peer_address == write_end_address {
                break accepted_stream;
            }
        };
        read_end.set_nonblocking(true)?;
        write_end.set_nonblocking(true)?;
        Ok((read_end, write_end))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no wake pair on this platform",
        ))
    }
}

/// One pair of connected stream sockets: a Unix socket pair on Unix, a
/// loopback TCP pair on Windows. Both ends block. The accepted end on
/// Windows is the connection this process's own peer end made: any other
/// accepted peer is dropped.
///
/// # Errors
/// The OS failure of creating, connecting or configuring the pair, such
/// as a process out of descriptors or sockets.
pub(crate) fn create_stream_socket_pair() -> io::Result<(StreamSocket, StreamSocket)> {
    let (first_end, second_end) = create_wake_socket_pair()?;
    first_end.set_nonblocking(false)?;
    second_end.set_nonblocking(false)?;
    Ok(stream_sockets_from_pair_ends(first_end, second_end))
}

/// The stream sockets a wake pair's ends make on Unix.
#[cfg(unix)]
fn stream_sockets_from_pair_ends(
    first_end: WakeReadEnd,
    second_end: WakeWriteEnd,
) -> (StreamSocket, StreamSocket) {
    (
        StreamSocket::from_unix_stream(first_end),
        StreamSocket::from_unix_stream(second_end),
    )
}

/// The stream sockets a wake pair's ends make on Windows.
#[cfg(windows)]
fn stream_sockets_from_pair_ends(
    first_end: WakeReadEnd,
    second_end: WakeWriteEnd,
) -> (StreamSocket, StreamSocket) {
    (
        StreamSocket::from_tcp_stream(first_end),
        StreamSocket::from_tcp_stream(second_end),
    )
}

/// Write the one wake byte to `wake_write_end`. A full wake pipe already
/// holds a wake byte, which wakes the same pollers.
pub(crate) fn write_wake_byte(wake_write_end: &WakeWriteEnd) {
    let mut writer = wake_write_end;
    let _ = writer.write_all(&[1]);
}

/// Read one wake byte from `wake_read_end`, when one waits. Only a resume
/// and a thread that woke without a pause awaiting it read here.
pub(crate) fn drain_wake_read_end(wake_read_end: &WakeReadEnd) {
    let mut reader = wake_read_end;
    let mut wake_byte = [0u8; 1];
    let _ = reader.read(&mut wake_byte);
}

impl SharedStreamTableState {
    /// Wake the link writer thread: a control frame waits, data waits, an
    /// end or reset announcement is due, or its generation ended.
    fn notify_link_writer(&self) {
        self.link_writer_condvar.notify_one();
    }

    /// Wake every engine-level waiter: a place may stand free, an open
    /// outcome landed, or the link state changed.
    fn notify_engine_waiters(&self) {
        self.engine_condvar.notify_all();
    }
}

pub(super) type SharedStreamTable = Arc<SharedStreamTableState>;

/// The stream engine: one engine serves a viewer or a router forward
/// connection. It owns the stream table under one mutex. No thread holds
/// the lock across a socket or link call.
#[derive(Clone)]
pub struct ForwardStreamEngine {
    pub(super) shared_table: SharedStreamTable,
}

/// Two engines are equal when they share one stream table.
impl PartialEq for ForwardStreamEngine {
    fn eq(&self, other: &ForwardStreamEngine) -> bool {
        Arc::ptr_eq(&self.shared_table, &other.shared_table)
    }
}

impl Eq for ForwardStreamEngine {}

/// An engine hashes by the address of its stream table.
impl std::hash::Hash for ForwardStreamEngine {
    fn hash<Hasher: std::hash::Hasher>(&self, hasher: &mut Hasher) {
        Arc::as_ptr(&self.shared_table).hash(hasher);
    }
}

pub(super) fn lock_stream_table(shared_table: &SharedStreamTable) -> MutexGuard<'_, StreamTable> {
    shared_table
        .table
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// Queue one control frame, replacing a queued grant for the same stream.
fn enqueue_control_frame_locked(table: &mut StreamTable, control_frame: ForwardControlFrame) {
    if let ForwardControlFrame::GrantWindow { stream_id, .. } = &control_frame {
        let grant_stream_id = *stream_id;
        table.pending_control_frames.retain(|queued_frame| {
            !matches!(
                queued_frame,
                ForwardControlFrame::GrantWindow {
                    stream_id: queued_stream_id,
                    ..
                } if *queued_stream_id == grant_stream_id
            )
        });
    }
    table.pending_control_frames.push_back(control_frame);
}

/// Remove one stream, close its socket workers down, and take it out of
/// the connect queue. Its reader and writer threads wake so they see the
/// stream is gone.
pub(super) fn forget_stream_locked(table: &mut StreamTable, stream_id: u32) -> bool {
    let Some(removed_stream) = table.stream_by_id.remove(&stream_id) else {
        return false;
    };
    if let Some(socket_closer) = &removed_stream.socket_closer {
        socket_closer.close();
    }
    table
        .connect_queue
        .retain(|queued_stream_id| *queued_stream_id != stream_id);
    removed_stream.reader_condvar.notify_all();
    removed_stream.writer_condvar.notify_all();
    true
}

/// Forget a stream whose both directions ended, whose writer shut its
/// socket's write half down at the peer end, and whose kept bytes the peer
/// granted whole. Returns whether the stream left the table.
fn forget_completed_stream_locked(table: &mut StreamTable, stream_id: u32) -> bool {
    let is_completed = table.stream_by_id.get(&stream_id).is_some_and(|stream| {
        stream.open_state == StreamOpenState::Open
            && stream.outgoing.has_seen_end_of_input
            && stream.outgoing.has_announced_end_on_current_link
            && stream.outgoing.granted_byte_count == stream.outgoing.read_byte_count
            && stream.incoming.has_delivered_end
    });
    if is_completed {
        return forget_stream_locked(table, stream_id);
    }
    false
}

/// End the current link generation: clear the pending control frames
/// and the register asks waiting for answers, and raise the change
/// count. A generation that is not current changes nothing.
fn end_link_locked(table: &mut StreamTable, generation: u64, end_reason: ForwardLinkEndReason) {
    if table.link_generation != generation || matches!(table.link_state, LinkState::Closed) {
        return;
    }
    table.link_state = LinkState::Down;
    table.link_end_reason = Some(end_reason);
    table.pending_control_frames.clear();
    table.pending_registration_by_id.clear();
    table.change_count += 1;
}

/// Queue one `LinkProbe` ahead of every queued frame. Its answer measures the
/// round trip when `is_round_trip_measured`: the probe waits behind no byte.
fn queue_link_probe_locked(table: &mut StreamTable, is_round_trip_measured: bool) {
    let probe_id = table.next_probe_id;
    table.next_probe_id += 1;
    table.round_trip_probe = is_round_trip_measured.then(|| (probe_id, Instant::now()));
    table
        .pending_control_frames
        .push_front(ForwardControlFrame::LinkProbe { probe_id });
}

/// End the link of `generation` as a silent link.
fn end_silent_link(shared_table: &SharedStreamTable, generation: u64) {
    {
        let mut table = lock_stream_table(shared_table);
        if table.link_generation == generation {
            table.is_link_silent = true;
        }
    }
    end_link(shared_table, generation, ForwardLinkEndReason::Dropped);
}

/// End the link of `generation` after its socket failed with `link_error`. A
/// failure other than a close from the peer ends it as a silent link.
fn end_failed_link(shared_table: &SharedStreamTable, generation: u64, link_error: &IpcError) {
    if matches!(link_error, IpcError::Transport { .. }) {
        end_silent_link(shared_table, generation);
    } else {
        end_link(shared_table, generation, ForwardLinkEndReason::Dropped);
    }
}

/// End the link of `generation`. A file service engine whose live link
/// ends also closes, as `close_all` does, and keeps the end reason.
fn end_link(shared_table: &SharedStreamTable, generation: u64, end_reason: ForwardLinkEndReason) {
    {
        let mut table = lock_stream_table(shared_table);
        let is_ending_live_link = is_link_generation_live_locked(&table, generation);
        end_link_locked(&mut table, generation, end_reason);
        if is_ending_live_link && table.stream_service.is_file_service() {
            close_engine_locked(&mut table);
        }
    }
    shared_table.notify_link_writer();
    shared_table.notify_engine_waiters();
}

/// Close every stream and forget every held record and handler. The link
/// state becomes `Closed`. Returns whether this call closed the engine:
/// `false` when it stood closed.
fn close_engine_locked(table: &mut StreamTable) -> bool {
    if table.is_closed {
        return false;
    }
    table.is_closed = true;
    table.link_state = LinkState::Closed;
    table.held_forward_by_id.clear();
    table.pending_registration_by_id.clear();
    table.forward_control_handler = None;
    table.forward_record_ended_handler = None;
    table.change_count += 1;
    table.connect_queue.clear();
    while let Some((&stream_id, _)) = table.stream_by_id.first_key_value() {
        forget_stream_locked(table, stream_id);
    }
    true
}

impl ForwardStreamEngine {
    /// An engine with no link. `connect_stream_end` connects the end of
    /// each stream the peer opens, from a connect worker thread. The
    /// function pointer holds no engine.
    ///
    /// # Errors
    /// The OS failure of creating the engine's wake pair, such as a
    /// process out of descriptors or sockets.
    pub fn try_new(
        role: ForwardStreamRole,
        connect_stream_end: ConnectStreamEndFunction,
    ) -> io::Result<ForwardStreamEngine> {
        Self::new_with_stream_service(role, StreamService::ForwardEnds(connect_stream_end))
    }

    /// An engine with no link for a file service connection.
    /// `call_stream_handler` serves each call stream the peer opens. The
    /// router side passes `Some`. The viewer side passes `None`: it
    /// opens call streams and serves none.
    ///
    /// # Errors
    /// The OS failure of creating the engine's wake pair, such as a
    /// process out of descriptors or sockets.
    pub fn try_new_file_service(
        role: ForwardStreamRole,
        call_stream_handler: Option<CallStreamHandler>,
    ) -> io::Result<ForwardStreamEngine> {
        Self::new_with_stream_service(role, StreamService::FileServiceCalls(call_stream_handler))
    }

    /// An engine with no link and the given stream service. It raises the open
    /// file limit of this process ([`raise_open_file_limit`]).
    ///
    /// # Errors
    /// The OS failure of creating the engine's wake pair, such as a
    /// process out of descriptors or sockets.
    fn new_with_stream_service(
        role: ForwardStreamRole,
        stream_service: StreamService,
    ) -> io::Result<ForwardStreamEngine> {
        raise_open_file_limit(None);
        let (wake_read_end, wake_write_end) = create_wake_socket_pair()?;
        Ok(ForwardStreamEngine {
            shared_table: Arc::new(SharedStreamTableState {
                wake_read_end,
                wake_write_end,
                table: Mutex::new(StreamTable {
                    stream_by_id: BTreeMap::new(),
                    pending_control_frames: VecDeque::new(),
                    link_state: LinkState::NoLink,
                    link_generation: 0,
                    link_end_reason: None,
                    is_link_silent: false,
                    received_read_count: Arc::default(),
                    send_queue_watch: None,
                    link_check: None,
                    next_probe_id: 1,
                    round_trip_probe: None,
                    round_trip_duration: Duration::ZERO,
                    highest_viewer_open_stream_id: 0,
                    highest_router_open_stream_id: 0,
                    last_data_stream_id: 0,
                    is_closed: false,
                    role,
                    next_viewer_stream_id: 1,
                    next_router_stream_id: 2,
                    stream_service,
                    forward_control_handler: None,
                    forward_record_ended_handler: None,
                    control_ask_outcomes: HashMap::new(),
                    next_control_request_id: 1,
                    control_frame_in_write: None,
                    held_forward_by_id: HashMap::new(),
                    pending_registration_by_id: HashMap::new(),
                    change_count: 0,
                    is_stream_io_paused: false,
                    running_socket_step_count: 0,
                    live_stream_worker_count: 0,
                    running_registration_count: 0,
                    ended_forward_ids_during_registration: HashSet::new(),
                    connect_queue: VecDeque::new(),
                    running_connect_worker_count: 0,
                }),
                link_writer_condvar: Condvar::new(),
                engine_condvar: Condvar::new(),
            }),
        })
    }

    /// Claim the next link generation for one admission. The claim ends
    /// the generation that stands: the pending control frames and
    /// register asks clear, and the link writer and engine waiters wake.
    /// A stream whose open the peer has not answered stays for the
    /// resume. Only the claimed generation prepares a resume and attaches.
    ///
    /// Returns the claimed generation, or `None` when the engine is
    /// closed.
    pub fn claim_link_generation(&self) -> Option<u64> {
        let claimed_generation = {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed {
                return None;
            }
            table.link_generation += 1;
            let claimed_generation = table.link_generation;
            table.link_state = LinkState::Resuming;
            table.pending_control_frames.clear();
            table.pending_registration_by_id.clear();
            table.change_count += 1;
            claimed_generation
        };
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
        Some(claimed_generation)
    }

    /// Whether `claimed_generation` is the generation the table holds.
    #[must_use]
    pub fn is_claimed_link_generation_current(&self, claimed_generation: u64) -> bool {
        lock_stream_table(&self.shared_table).link_generation == claimed_generation
    }

    /// Attach one link for a claimed generation: the reader half, the
    /// writer half. Returns the claimed generation, or `None` when the
    /// engine is closed, another admission claimed a newer generation, a
    /// link thread does not start, or the keepalive does not start.
    /// Keepalives and the silence limit come from the transport halves.
    pub fn attach_link(
        &self,
        claimed_generation: u64,
        frame_reader: FrameReader,
        frame_writer: FrameWriter,
    ) -> Option<u64> {
        let work_progress = WorkProgress::default();
        let received_read_count = Arc::new(AtomicU64::new(0));
        let mut frame_reader = frame_reader.count_received_reads(Arc::clone(&received_read_count));
        frame_reader.skip_keepalive_frames(&work_progress);
        let send_queue_watch = frame_writer
            .watch_send_queue()
            .filter(|watch| watch.read_sent_byte_counts().is_some())
            .map(Arc::new);
        frame_reader.set_idle_timeout(Some(FORWARD_LINK_SILENCE_LIMIT_DURATION));
        let mut frame_writer = frame_writer;
        frame_writer.set_idle_timeout(Some(FORWARD_LINK_SILENCE_LIMIT_DURATION));
        let frame_writer = match frame_writer
            .start_keepalive(FORWARD_KEEPALIVE_INTERVAL_DURATION, &work_progress)
        {
            Ok(started_writer) => started_writer,
            Err(_) => return None,
        };
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed || table.link_generation != claimed_generation {
                return None;
            }
            table.link_state = LinkState::Live(claimed_generation);
            table.link_end_reason = None;
            table.is_link_silent = false;
            table.received_read_count = received_read_count;
            table.send_queue_watch = send_queue_watch;
            table.link_check = None;
            table.round_trip_probe = None;
            table.change_count += 1;
            for stream in table.stream_by_id.values_mut() {
                stream.outgoing.has_announced_end_on_current_link = false;
                stream.has_announced_reset_on_current_link = false;
            }
        }
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();

        let writer_shared_table = Arc::clone(&self.shared_table);
        let writer_spawn_result = std::thread::Builder::new()
            .name("koshi-forward-link-writer".to_string())
            .spawn(move || run_link_writer(writer_shared_table, claimed_generation, frame_writer));
        let reader_shared_table = Arc::clone(&self.shared_table);
        let reader_spawn_result = std::thread::Builder::new()
            .name("koshi-forward-link-reader".to_string())
            .spawn(move || run_link_reader(reader_shared_table, claimed_generation, frame_reader));
        if writer_spawn_result.is_ok() && reader_spawn_result.is_ok() {
            return Some(claimed_generation);
        }
        end_link(
            &self.shared_table,
            claimed_generation,
            ForwardLinkEndReason::Dropped,
        );
        None
    }

    /// Keep `first_estimate` as the round trip of the link, such as the time the
    /// dial took, and send a `LinkProbe` whose answer replaces it with the
    /// measured round trip.
    pub fn measure_round_trip(&self, first_estimate: Duration) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            table.round_trip_duration = first_estimate;
            queue_link_probe_locked(&mut table, true);
        }
        self.shared_table.notify_link_writer();
    }

    /// The round trip of the link: the first estimate that
    /// [`Self::measure_round_trip`] kept, or the last one that a `LinkProbe`
    /// measured. `None` before either.
    #[must_use]
    pub fn find_round_trip_duration(&self) -> Option<Duration> {
        let round_trip_duration = lock_stream_table(&self.shared_table).round_trip_duration;
        (!round_trip_duration.is_zero()).then_some(round_trip_duration)
    }

    /// Whether the last link ended with no byte from the peer, or with its
    /// socket failing with no close from the peer.
    #[must_use]
    pub fn is_link_silent(&self) -> bool {
        lock_stream_table(&self.shared_table).is_link_silent
    }

    /// Check the link for a caller that waits on an answer of the peer, and
    /// give how long the caller waits before it calls again. `None` when the
    /// link has no check: no live link, or a system that does not read the send
    /// queue of a socket. Such a link ends at
    /// [`FORWARD_LINK_SILENCE_LIMIT_DURATION`].
    ///
    /// `seen_read_count` is `None` on the caller's first call, and holds the
    /// caller's state after that.
    ///
    /// A caller that saw no byte from the peer since its last call starts a
    /// check, or looks at the check that runs: one check runs per link. The
    /// check queues a `LinkProbe`. It ends the link as a silent link when a
    /// whole answer window passes with no byte from the peer, and the peer
    /// acknowledged no byte that was written before the check started. The
    /// window is 1.5 seconds, or twice the round trip when that is longer. The
    /// link ends as [`ForwardLinkEndReason::Dropped`] does, and its socket
    /// shuts down.
    ///
    /// Example: the link goes silent, and a caller waits. The probe goes out
    /// 750 ms later, and the link ends 1.5 seconds after that.
    pub fn check_waiting_link(&self, seen_read_count: &mut Option<u64>) -> Option<Duration> {
        let mut table = lock_stream_table(&self.shared_table);
        let generation = table.link_generation;
        if !is_link_generation_live_locked(&table, generation) {
            return None;
        }
        let send_queue_watch = Arc::clone(table.send_queue_watch.as_ref()?);
        let read_count = table.received_read_count.load(Ordering::SeqCst);
        if seen_read_count.replace(read_count) != Some(read_count) {
            return Some(CHECK_START_WAIT_DURATION);
        }
        let sent_byte_counts = send_queue_watch.read_sent_byte_counts()?;
        let round_trip_duration = table.round_trip_duration;
        let current_time = Instant::now();
        let Some(link_check) = &mut table.link_check else {
            table.link_check = Some(LinkCheck::start(current_time, read_count, sent_byte_counts));
            let is_send_queue_empty =
                sent_byte_counts.acknowledged_byte_count >= sent_byte_counts.written_byte_count;
            queue_link_probe_locked(&mut table, is_send_queue_empty);
            drop(table);
            self.shared_table.notify_link_writer();
            return Some(compute_answer_window(round_trip_duration));
        };
        match link_check.judge(
            current_time,
            read_count,
            sent_byte_counts,
            round_trip_duration,
        ) {
            LinkCheckVerdict::Answered => {
                table.link_check = None;
                Some(CHECK_START_WAIT_DURATION)
            }
            LinkCheckVerdict::Wait(time_left) => Some(time_left),
            LinkCheckVerdict::Silent => {
                drop(table);
                end_silent_link(&self.shared_table, generation);
                send_queue_watch.shut_down();
                None
            }
        }
    }

    /// Queue one control frame for the link writer. A grant for a stream
    /// replaces a queued grant for the same stream.
    pub fn enqueue_control_frame(&self, control_frame: ForwardControlFrame) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed {
                return;
            }
            enqueue_control_frame_locked(&mut table, control_frame);
        }
        self.shared_table.notify_link_writer();
    }

    /// Open one stream of the forward `forward_id` on `split_socket`.
    /// Under one lock: the stream identifier comes from this side's next
    /// identifier, the stream stands pending-open with its socket closer,
    /// and the open frame queues. Identifiers therefore go on the wire in
    /// increasing order. The socket's threads start after the lock.
    ///
    /// Returns the stream identifier.
    ///
    /// # Errors
    /// [`StreamOpenRefusal::NotReady`] while no link stands or this
    /// engine does not hold `forward_id` as a forward it listens for,
    /// [`StreamOpenRefusal::EngineClosed`] on a closed engine or when
    /// this side's identifiers ran out (the engine closes then), and
    /// [`StreamOpenRefusal::StreamLimitReached`] when the connection
    /// holds [`MAX_STREAM_COUNT_PER_CONNECTION`] streams.
    pub fn open_stream(
        &self,
        split_socket: SplitStreamSocket,
        forward_id: u64,
    ) -> Result<u32, StreamOpenRefusal> {
        self.open_outgoing_stream(split_socket, OutgoingStreamKind::Forward { forward_id })
    }

    /// Open one call stream on `split_socket` for `call`. The frame that
    /// opens the stream carries `call`. The same rules as
    /// [`Self::open_stream`] apply, with one readiness difference: this
    /// engine must be a file service engine.
    ///
    /// Returns the stream identifier and the [`CallDelivery`] of its open
    /// frame.
    ///
    /// # Errors
    /// [`StreamOpenRefusal::NotReady`] while no link stands or this
    /// engine is not a file service engine,
    /// [`StreamOpenRefusal::EngineClosed`] on a closed engine or when
    /// this side's identifiers ran out (the engine closes then), and
    /// [`StreamOpenRefusal::StreamLimitReached`] when the connection
    /// holds [`MAX_STREAM_COUNT_PER_CONNECTION`] streams.
    pub fn open_call_stream(
        &self,
        split_socket: SplitStreamSocket,
        stream_urgency: StreamUrgency,
        call: FileServiceCall,
    ) -> Result<(u32, CallDelivery), StreamOpenRefusal> {
        let call_delivery = CallDelivery::new();
        let stream_id = self.open_outgoing_stream(
            split_socket,
            OutgoingStreamKind::Call {
                stream_urgency,
                call,
                call_delivery: call_delivery.clone(),
            },
        )?;
        Ok((stream_id, call_delivery))
    }

    /// Make the call stream `stream_id` that this viewer engine opened a
    /// [`StreamUrgency::Foreground`] stream on both sides: the
    /// [`ForwardControlFrame::RaiseStreamUrgency`] frame queues. Does nothing
    /// for a foreground stream, for a stream that already left the table, and
    /// on a router engine.
    pub fn raise_stream_urgency(&self, stream_id: u32) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.role != ForwardStreamRole::Viewer {
                return;
            }
            let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                return;
            };
            if stream.stream_urgency == StreamUrgency::Foreground {
                return;
            }
            stream.stream_urgency = StreamUrgency::Foreground;
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::RaiseStreamUrgency { stream_id },
            );
        }
        self.shared_table.notify_link_writer();
    }

    /// Settle the delivery of the call stream `stream_id` that this viewer
    /// engine opened with `call_delivery`, for a call that ends without an
    /// answer. An open frame still queued on this side leaves the queue and the
    /// stream leaves the table, under the lock the link writer takes its frames
    /// under. While the link writer writes the open frame, this waits for that
    /// write to end: a write that finished whole gives
    /// [`CallDeliveryState::Sent`], and a failed one leaves
    /// [`CallDeliveryState::Unsent`]. The link write deadline bounds the wait.
    /// Returns the final state: [`CallDeliveryState::Unsent`] means that the
    /// peer never gets the call.
    pub fn settle_unanswered_call_stream(
        &self,
        stream_id: u32,
        call_delivery: &CallDelivery,
    ) -> CallDeliveryState {
        let mut table = lock_stream_table(&self.shared_table);
        while table.control_frame_in_write == Some(ControlFrameInWrite::OpenCall { stream_id }) {
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
        let delivery_state = call_delivery.get_state();
        if delivery_state == CallDeliveryState::Unsent && !table.is_closed {
            table.pending_control_frames.retain(|queued_frame| {
                !matches!(
                    queued_frame,
                    ForwardControlFrame::OpenCallStream {
                        stream_id: queued_stream_id,
                        ..
                    } if *queued_stream_id == stream_id
                )
            });
            forget_stream_locked(&mut table, stream_id);
            drop(table);
            self.shared_table.notify_engine_waiters();
        }
        delivery_state
    }

    /// Open the watch stream on `split_socket`. The same rules as
    /// [`Self::open_call_stream`] apply. The watch stream does not
    /// count toward the running calls.
    ///
    /// Returns the stream identifier.
    ///
    /// # Errors
    /// [`StreamOpenRefusal::NotReady`] while no link stands or this
    /// engine is not a file service engine,
    /// [`StreamOpenRefusal::EngineClosed`] on a closed engine or when
    /// this side's identifiers ran out (the engine closes then), and
    /// [`StreamOpenRefusal::StreamLimitReached`] when the connection
    /// holds [`MAX_STREAM_COUNT_PER_CONNECTION`] streams.
    pub fn open_watch_stream(
        &self,
        split_socket: SplitStreamSocket,
    ) -> Result<u32, StreamOpenRefusal> {
        self.open_outgoing_stream(split_socket, OutgoingStreamKind::Watch)
    }

    /// Open one outgoing stream.
    fn open_outgoing_stream(
        &self,
        split_socket: SplitStreamSocket,
        outgoing_stream_kind: OutgoingStreamKind,
    ) -> Result<u32, StreamOpenRefusal> {
        let (stream_id, published_sockets) = {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed {
                return Err(StreamOpenRefusal::EngineClosed { split_socket });
            }
            let next_stream_id = match table.role {
                ForwardStreamRole::Viewer => table.next_viewer_stream_id,
                ForwardStreamRole::Router => table.next_router_stream_id,
            };
            if next_stream_id > u64::from(u32::MAX) {
                drop(table);
                self.close_all();
                return Err(StreamOpenRefusal::EngineClosed { split_socket });
            }
            let is_ready = matches!(table.link_state, LinkState::Live(_))
                && match outgoing_stream_kind {
                    OutgoingStreamKind::Forward { forward_id } => {
                        matches!(table.stream_service, StreamService::ForwardEnds(_))
                            && table.held_forward_by_id.get(&forward_id)
                                == Some(&HeldForward::Listens)
                    }
                    OutgoingStreamKind::Call { .. } | OutgoingStreamKind::Watch => {
                        table.stream_service.is_file_service()
                    }
                };
            if !is_ready {
                return Err(StreamOpenRefusal::NotReady {
                    split_socket,
                    change_count: table.change_count,
                });
            }
            if table.stream_by_id.len() >= MAX_STREAM_COUNT_PER_CONNECTION {
                return Err(StreamOpenRefusal::StreamLimitReached);
            }
            let SplitStreamSocket {
                reader_socket,
                writer_socket,
                socket_closer,
            } = split_socket;
            let stream_id = next_stream_id as u32;
            match table.role {
                ForwardStreamRole::Viewer => {
                    table.next_viewer_stream_id += 2;
                    table.highest_viewer_open_stream_id = stream_id;
                }
                ForwardStreamRole::Router => {
                    table.next_router_stream_id += 2;
                    table.highest_router_open_stream_id = stream_id;
                }
            }
            let mut stream = StreamEntry::new(stream_id, StreamOpenState::PendingOpen);
            stream.socket_closer = Some(socket_closer);
            if let OutgoingStreamKind::Forward { forward_id } = outgoing_stream_kind {
                stream.forward_id = forward_id;
            }
            match &outgoing_stream_kind {
                OutgoingStreamKind::Watch => stream.is_watch_stream = true,
                OutgoingStreamKind::Call {
                    stream_urgency,
                    call_delivery,
                    ..
                } => {
                    stream.stream_urgency = *stream_urgency;
                    stream.call_delivery = Some(call_delivery.clone());
                }
                OutgoingStreamKind::Forward { .. } => {}
            }
            table.stream_by_id.insert(stream_id, stream);
            enqueue_control_frame_locked(
                &mut table,
                match outgoing_stream_kind {
                    OutgoingStreamKind::Forward { forward_id } => ForwardControlFrame::OpenStream {
                        stream_id,
                        forward_id,
                    },
                    OutgoingStreamKind::Call {
                        stream_urgency,
                        call,
                        ..
                    } => ForwardControlFrame::OpenCallStream {
                        stream_id,
                        stream_urgency,
                        call,
                    },
                    OutgoingStreamKind::Watch => ForwardControlFrame::OpenWatchStream { stream_id },
                },
            );
            let published_sockets =
                publish_stream_sockets_locked(&mut table, stream_id, reader_socket, writer_socket);
            (stream_id, published_sockets)
        };
        self.shared_table.notify_link_writer();
        if let Some((reader_socket, writer_socket)) = published_sockets {
            spawn_stream_socket_threads(
                &self.shared_table,
                stream_id,
                reader_socket,
                writer_socket,
            );
        }
        Ok(stream_id)
    }

    /// Hand a freshly connected socket to a connecting stream: the
    /// socket splits for its workers, the stream opens, and the opened
    /// frame queues. Under the lock that opens the stream: while stream
    /// I/O stands paused, the split sockets go to the stream's entry and
    /// no thread starts; otherwise its socket threads start. A split failure refuses the stream with
    /// [`StreamRefusal::ConnectFailed`] and queues no opened frame. Returns
    /// `false` when the stream did not stand in the table as connecting,
    /// or when a socket thread did not start.
    pub fn set_stream_socket(&self, stream_id: u32, socket: StreamSocket) -> bool {
        self.set_split_stream_socket(stream_id, socket.split_for_workers())
    }

    /// [`Self::set_stream_socket`] with the socket already split, or the
    /// failure of its split.
    fn set_split_stream_socket(
        &self,
        stream_id: u32,
        split_result: io::Result<(StreamSocket, StreamSocket, StreamSocketCloser)>,
    ) -> bool {
        let Some((reader_socket, writer_socket)) =
            store_stream_socket_split(&self.shared_table, stream_id, split_result)
        else {
            return false;
        };
        let published_sockets = {
            let mut table = lock_stream_table(&self.shared_table);
            let is_connecting = table
                .stream_by_id
                .get(&stream_id)
                .is_some_and(|stream| stream.open_state == StreamOpenState::Connecting);
            if !is_connecting {
                return false;
            }
            if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                stream.open_state = StreamOpenState::Open;
            }
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::StreamOpened { stream_id },
            );
            publish_stream_sockets_locked(&mut table, stream_id, reader_socket, writer_socket)
        };
        self.shared_table.notify_link_writer();
        match published_sockets {
            Some((reader_socket, writer_socket)) => spawn_stream_socket_threads(
                &self.shared_table,
                stream_id,
                reader_socket,
                writer_socket,
            ),
            None => true,
        }
    }

    /// Refuse a connecting stream: the stream leaves and the
    /// refusal queues.
    pub fn refuse_stream(&self, stream_id: u32, stream_refusal: StreamRefusal) {
        let mut table = lock_stream_table(&self.shared_table);
        if table
            .stream_by_id
            .get(&stream_id)
            .is_some_and(|stream| stream.open_state == StreamOpenState::Connecting)
        {
            forget_stream_locked(&mut table, stream_id);
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::StreamRefused {
                    stream_id,
                    stream_refusal,
                },
            );
        }
        drop(table);
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
    }

    /// The engine's change count: it rises on every link state change,
    /// held record change, close, and [`Self::wake_waiters`].
    #[must_use]
    pub fn get_change_count(&self) -> u64 {
        lock_stream_table(&self.shared_table).change_count
    }

    /// Raise the change count and wake every [`Self::wait_for_change`]
    /// caller. The raise happens under the table lock, so a waiter that
    /// checked its stop condition before this call sees the raise.
    pub fn wake_waiters(&self) {
        lock_stream_table(&self.shared_table).change_count += 1;
        self.shared_table.notify_engine_waiters();
    }

    /// Block until the change count differs from `seen_change_count`,
    /// the engine closes, or `should_stop` answers `true`.
    /// `should_stop` runs under the table lock; a caller that makes it
    /// answer `true` calls [`Self::wake_waiters`] after.
    pub fn wait_for_change(&self, seen_change_count: u64, should_stop: &dyn Fn() -> bool) {
        let mut table = lock_stream_table(&self.shared_table);
        while table.change_count == seen_change_count && !table.is_closed && !should_stop() {
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Whether this engine holds the forward record `forward_id`.
    #[must_use]
    pub fn is_holding_forward(&self, forward_id: u64) -> bool {
        lock_stream_table(&self.shared_table)
            .held_forward_by_id
            .contains_key(&forward_id)
    }

    /// Stop holding the forward record `forward_id`: every stream of it
    /// resets, and a stream the peer opens for it after this call is
    /// refused. While a register handler runs, the id is noted: the
    /// register answer that names it is refused, and the record is not
    /// held again.
    pub fn end_held_forward(&self, forward_id: u64) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.held_forward_by_id.remove(&forward_id).is_some() {
                table.change_count += 1;
            }
            if table.running_registration_count > 0 {
                table
                    .ended_forward_ids_during_registration
                    .insert(forward_id);
            }
        }
        self.reset_streams_of_forward(forward_id);
    }

    /// Reset every stream of `forward_id`: each stream leaves the table
    /// and a reset frame queues for the peer. Streams of other records
    /// stand.
    pub fn reset_streams_of_forward(&self, forward_id: u64) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            let stream_ids: Vec<u32> = table
                .stream_by_id
                .values()
                .filter(|stream| stream.forward_id == forward_id)
                .map(|stream| stream.stream_id)
                .collect();
            for stream_id in stream_ids {
                forget_stream_locked(&mut table, stream_id);
                enqueue_control_frame_locked(
                    &mut table,
                    ForwardControlFrame::ResetStream { stream_id },
                );
            }
        }
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
    }

    /// Install the handler that answers register, list and close asks
    /// from the peer. Called once before the first link attaches. The
    /// handler runs with no stream-table lock held, receives this engine,
    /// and blocks the link reader until it returns. A `Registered`
    /// answer makes this engine hold the record, under the same lock that
    /// queues the answer frame: no stream of the record is opened before
    /// the peer reads the answer.
    pub fn set_forward_control_handler(&self, handler: ForwardControlHandler) {
        let mut table = lock_stream_table(&self.shared_table);
        table.forward_control_handler = Some(handler);
    }

    /// Install the handler a `ForwardRecordEnded` frame runs, after this
    /// engine stops holding the record. Called once before the first link
    /// attaches.
    pub fn set_forward_record_ended_handler(&self, handler: Arc<dyn Fn(u64) + Send + Sync>) {
        let mut table = lock_stream_table(&self.shared_table);
        table.forward_record_ended_handler = Some(handler);
    }

    /// Queue one register ask and return its registration id. `None`
    /// when the engine is closed or no link stands. When the
    /// `Registered` answer arrives, this engine holds the record before
    /// the link reader applies the next frame.
    pub fn register_forward_entry(
        &self,
        direction: ForwardDirection,
        listen_end: ForwardListenEnd,
        connect_end: ForwardConnectEnd,
    ) -> Option<u64> {
        let registration_id = {
            let mut table = lock_stream_table(&self.shared_table);
            if !matches!(table.stream_service, StreamService::ForwardEnds(_)) {
                return None;
            }
            if table.is_closed || !matches!(table.link_state, LinkState::Live(_)) {
                return None;
            }
            let registration_id = table.next_control_request_id;
            table.next_control_request_id += 1;
            table.pending_registration_by_id.insert(
                registration_id,
                PendingRegistration {
                    direction,
                    connect_end: connect_end.clone(),
                },
            );
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::RegisterForward {
                    registration_id,
                    direction,
                    listen_end,
                    connect_end,
                },
            );
            registration_id
        };
        self.shared_table.notify_link_writer();
        Some(registration_id)
    }

    /// Queue one list or close ask and return its request id. `None`
    /// when the engine is closed or no link stands.
    pub fn ask_forward_control_entry(&self, ask: ForwardControlAskRequest) -> Option<u64> {
        let request_id = {
            let mut table = lock_stream_table(&self.shared_table);
            if !matches!(table.stream_service, StreamService::ForwardEnds(_)) {
                return None;
            }
            if table.is_closed || !matches!(table.link_state, LinkState::Live(_)) {
                return None;
            }
            let request_id = table.next_control_request_id;
            table.next_control_request_id += 1;
            let control_frame = match ask {
                ForwardControlAskRequest::List => ForwardControlFrame::ListForwards { request_id },
                ForwardControlAskRequest::Close(forward_id) => ForwardControlFrame::CloseForward {
                    request_id,
                    forward_id,
                },
                ForwardControlAskRequest::Register { .. } => return None,
            };
            enqueue_control_frame_locked(&mut table, control_frame);
            request_id
        };
        self.shared_table.notify_link_writer();
        Some(request_id)
    }

    /// Wait for the answer to one register, list or close ask. `None`
    /// when the engine closes or the link ends before the answer lands.
    pub fn wait_for_control_answer(&self, request_id: u64) -> Option<ForwardControlAnswer> {
        let mut table = lock_stream_table(&self.shared_table);
        loop {
            if let Some(answer) = table.control_ask_outcomes.remove(&request_id) {
                return Some(answer);
            }
            if table.is_closed || !matches!(table.link_state, LinkState::Live(_)) {
                return None;
            }
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Take this side's stream resume for a claimed link generation, from
    /// one lock: for each stream, how many bytes this side wrote to its own
    /// socket, how many it received off the link, and whether both ends of
    /// the stream stand connected; and the highest stream id the peer
    /// opened that this side has seen. Every queued grant leaves the queue,
    /// and each stream's last granted count becomes its written count: the
    /// counts tell the peer what those grants told it. A grant queued after
    /// this call names a larger count. Every queued `StreamOpened` leaves
    /// the queue: its stream is listed as open. No stream waits on a socket
    /// write for its counts.
    ///
    /// Example — a stream wrote 70000 bytes, holds 2000 more in its queue,
    /// and a grant for 4096 waits in the queue: the call returns written
    /// 70000 and received 72000, and the grant for 4096 never goes out.
    ///
    /// # Errors
    /// [`PrepareResumeError::Superseded`] when another admission claimed a
    /// newer generation, and [`PrepareResumeError::Closed`] on a closed
    /// connection.
    pub fn take_stream_resume(
        &self,
        claimed_generation: u64,
    ) -> Result<StreamResume, PrepareResumeError> {
        let mut table = lock_stream_table(&self.shared_table);
        if table.is_closed {
            return Err(PrepareResumeError::Closed);
        }
        if table.link_generation != claimed_generation {
            return Err(PrepareResumeError::Superseded);
        }
        table.pending_control_frames.retain(|queued_frame| {
            !matches!(
                queued_frame,
                ForwardControlFrame::GrantWindow { .. } | ForwardControlFrame::StreamOpened { .. }
            )
        });
        let stream_resume_counts = table
            .stream_by_id
            .values_mut()
            .map(|stream| {
                stream.incoming.last_granted_byte_count = stream.incoming.written_byte_count;
                StreamResumeCount {
                    stream_id: stream.stream_id,
                    written_byte_count: stream.incoming.written_byte_count,
                    received_byte_count: stream.incoming.written_byte_count
                        + stream.incoming.queued_bytes.len() as u64,
                    is_open: stream.open_state == StreamOpenState::Open,
                }
            })
            .collect();
        let highest_seen_peer_stream_id = match table.role {
            ForwardStreamRole::Viewer => table.highest_router_open_stream_id,
            ForwardStreamRole::Router => table.highest_viewer_open_stream_id,
        };
        Ok(StreamResume {
            stream_resume_counts,
            highest_seen_peer_stream_id,
        })
    }

    /// Prepare a return from the peer's stream resume, for a claimed link
    /// generation. Each stream the peer still holds restarts its outgoing
    /// direction at the peer's written count and its sent count at the
    /// peer's received count; its incoming queue stands. A stream this
    /// side opened and still waits on opens when the peer lists it as
    /// open, and keeps waiting when the peer lists it as connecting.
    ///
    /// A stream the peer does not list ends, with one exception: a stream
    /// this side opened and still waits on, whose id is above the highest
    /// id the peer has seen, has its `OpenStream` and every byte it
    /// read queued again, in id order, unless its socket failed. This side's own resume comes from
    /// [`Self::take_stream_resume`].
    ///
    /// Example — this viewer opened stream `5`, and the link dropped
    /// before the router read the open: the router lists no stream `5` and
    /// has seen viewer streams up to `3`, so `OpenStream` for `5` goes
    /// out first on the new link.
    ///
    /// # Errors
    /// [`PrepareResumeError::PeerCountOutOfRange`] for a count outside
    /// `[granted, peer written, peer received, read]`,
    /// [`PrepareResumeError::DuplicateStreamCount`] for a repeated stream,
    /// [`PrepareResumeError::OpenStateMismatch`] for a stream the peer
    /// lists as open while this side is still connecting it, or as not open
    /// while this side already holds the peer's open answer,
    /// [`PrepareResumeError::Superseded`] when another admission claimed
    /// a newer generation, and [`PrepareResumeError::Closed`] on a closed
    /// connection.
    pub fn prepare_resume(
        &self,
        claimed_generation: u64,
        peer_stream_resume: &StreamResume,
    ) -> Result<(), PrepareResumeError> {
        let mut peer_count_by_stream_id: HashMap<u32, StreamResumeCount> =
            HashMap::with_capacity(peer_stream_resume.stream_resume_counts.len());
        for peer_count in &peer_stream_resume.stream_resume_counts {
            if peer_count_by_stream_id
                .insert(peer_count.stream_id, *peer_count)
                .is_some()
            {
                return Err(PrepareResumeError::DuplicateStreamCount {
                    stream_id: peer_count.stream_id,
                });
            }
        }
        let mut table = lock_stream_table(&self.shared_table);
        if table.is_closed {
            return Err(PrepareResumeError::Closed);
        }
        if table.link_generation != claimed_generation {
            return Err(PrepareResumeError::Superseded);
        }
        let role = table.role;
        let mut reopened_stream_ids: Vec<u32> = Vec::new();
        let stream_ids: Vec<u32> = table.stream_by_id.keys().copied().collect();
        for stream_id in stream_ids {
            let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                continue;
            };
            let Some(peer_count) = peer_count_by_stream_id.get(&stream_id).copied() else {
                let should_send_open_again = stream.open_state == StreamOpenState::PendingOpen
                    && !stream.needs_reset_announcement
                    && stream_id > peer_stream_resume.highest_seen_peer_stream_id;
                if should_send_open_again {
                    stream.outgoing.sent_byte_count = 0;
                    reopened_stream_ids.push(stream_id);
                } else {
                    forget_stream_locked(&mut table, stream_id);
                }
                continue;
            };
            let is_opened_by_this_side = is_stream_opened_by_role(role, stream_id);
            match (stream.open_state, peer_count.is_open) {
                (StreamOpenState::PendingOpen, true) => {
                    stream.open_state = StreamOpenState::Open;
                }
                (StreamOpenState::PendingOpen, false)
                | (StreamOpenState::Connecting, false)
                | (StreamOpenState::Open, true) => {}
                (StreamOpenState::Open, false) if !is_opened_by_this_side => {}
                (StreamOpenState::Open, false) | (StreamOpenState::Connecting, true) => {
                    return Err(PrepareResumeError::OpenStateMismatch { stream_id });
                }
            }
            if peer_count.written_byte_count < stream.outgoing.granted_byte_count
                || peer_count.written_byte_count > peer_count.received_byte_count
                || peer_count.received_byte_count > stream.outgoing.read_byte_count
            {
                return Err(PrepareResumeError::PeerCountOutOfRange { stream_id });
            }
            let dropped_byte_count =
                (peer_count.written_byte_count - stream.outgoing.granted_byte_count) as usize;
            stream.outgoing.kept_bytes.drain(..dropped_byte_count);
            stream.outgoing.granted_byte_count = peer_count.written_byte_count;
            stream.outgoing.sent_byte_count = peer_count.received_byte_count;
            stream.reader_condvar.notify_all();
            stream.writer_condvar.notify_all();
        }
        for reopened_stream_id in reopened_stream_ids {
            let Some(forward_id) = table
                .stream_by_id
                .get(&reopened_stream_id)
                .and_then(|stream| {
                    if table.stream_service.is_file_service() {
                        None
                    } else {
                        Some(stream.forward_id)
                    }
                })
            else {
                continue;
            };
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::OpenStream {
                    stream_id: reopened_stream_id,
                    forward_id,
                },
            );
        }
        drop(table);
        self.shared_table.notify_engine_waiters();
        Ok(())
    }

    /// End the link of generation `link_generation` as a dropped link, with no
    /// wait for its socket. The streams of a forward connection stay for the
    /// resume. A file service engine closes. Changes nothing when that link no
    /// longer stands.
    pub fn drop_link(&self, link_generation: u64) {
        if !is_link_generation_live_locked(&lock_stream_table(&self.shared_table), link_generation)
        {
            return;
        }
        end_link(
            &self.shared_table,
            link_generation,
            ForwardLinkEndReason::Dropped,
        );
    }

    /// Whether a link currently stands.
    #[must_use]
    pub fn is_link_live(&self) -> bool {
        matches!(
            lock_stream_table(&self.shared_table).link_state,
            LinkState::Live(_)
        )
    }

    /// Block until no control frame waits for the link writer, the link
    /// ends, or the engine closes.
    pub fn wait_until_control_queue_empty(&self) {
        let mut table = lock_stream_table(&self.shared_table);
        loop {
            if table.is_closed
                || !matches!(table.link_state, LinkState::Live(_))
                || (table.pending_control_frames.is_empty()
                    && table.control_frame_in_write.is_none())
            {
                return;
            }
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Block until the link of generation `link_generation` ends: the
    /// engine closes, or the link state names no live link of that
    /// generation. Returns at once when that link no longer stands.
    ///
    /// Example — link 1 drops and link 2 attaches before this call wakes:
    /// a wait on generation `1` returns, a wait on generation `2` blocks.
    pub fn wait_for_link_drop(&self, link_generation: u64) {
        let mut table = lock_stream_table(&self.shared_table);
        loop {
            let is_link_live = matches!(
                table.link_state,
                LinkState::Live(live_link_generation) if live_link_generation == link_generation
            );
            if table.is_closed || !is_link_live {
                return;
            }
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Why the held link ended, or `None` while a link stands or stood none.
    #[must_use]
    pub fn get_link_end_reason(&self) -> Option<ForwardLinkEndReason> {
        lock_stream_table(&self.shared_table).link_end_reason
    }

    /// Whether the engine is closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        lock_stream_table(&self.shared_table).is_closed
    }

    /// Close every stream, forget every held record and handler, and end
    /// the link. Idempotent.
    pub fn close_all(&self) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            if !close_engine_locked(&mut table) {
                return;
            }
            table.link_end_reason = Some(ForwardLinkEndReason::Closed);
        }
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
    }
}

/// One side's standing with a forward record, as a carry exports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarriedHeldForward {
    /// This side listens: it opens the record's streams.
    Listens,
    /// The peer listens: this side connects each stream the peer opens
    /// for the record to `connect_end`.
    Connects {
        /// The end each of the record's streams connects to.
        connect_end: ForwardConnectEnd,
    },
}

impl CarriedHeldForward {
    /// The table form of this standing.
    fn into_held_forward(self) -> HeldForward {
        match self {
            CarriedHeldForward::Listens => HeldForward::Listens,
            CarriedHeldForward::Connects { connect_end } => HeldForward::Connects { connect_end },
        }
    }
}

/// One stream as a carry exports it: both directions' counts and bytes,
/// and where it stands in its open, with its socket. `sent_byte_count` is
/// not carried: a return sets it from the peer's received count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedForwardStream {
    /// The stream identifier.
    pub stream_id: u32,
    /// The forward record the stream belongs to.
    pub forward_id: u64,
    /// Bytes read from the socket and not yet covered by the peer's
    /// grant, base64 as the record writes it.
    pub kept_bytes_base64: String,
    /// The peer's last written count for the outgoing direction.
    pub granted_byte_count: u64,
    /// Bytes read from the socket.
    pub read_byte_count: u64,
    /// The socket read returned end of input.
    pub has_seen_end_of_input: bool,
    /// Received, unwritten bytes, base64 as the record writes it.
    pub queued_bytes_base64: String,
    /// Bytes written to the socket.
    pub written_byte_count: u64,
    /// The last count a grant named.
    pub last_granted_byte_count: u64,
    /// The total bytes the peer sends in this direction, once its end
    /// frame arrived.
    pub peer_end_byte_count: Option<u64>,
    /// The socket write half shut down at the peer end count.
    pub has_delivered_end: bool,
    /// Where the stream stands in its open, with its carried socket.
    pub open_state: CarriedStreamOpenState,
}

/// Where one carried stream stands in its open, with its carried socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarriedStreamOpenState {
    /// This side opened the stream, and the peer's answer is pending.
    PendingOpen {
        /// This side's end of the stream.
        socket: CarriedSocket,
    },
    /// The peer opened the stream, and this side's connect is pending. No
    /// socket is carried: the importing engine connects the stream again.
    Connecting,
    /// Both ends of the stream are connected.
    Open {
        /// This side's end of the stream.
        socket: CarriedSocket,
    },
}

impl CarriedStreamOpenState {
    /// The carried socket, or `None` for a connecting stream.
    #[must_use]
    pub fn get_socket(&self) -> Option<&CarriedSocket> {
        match self {
            CarriedStreamOpenState::PendingOpen { socket }
            | CarriedStreamOpenState::Open { socket } => Some(socket),
            CarriedStreamOpenState::Connecting => None,
        }
    }
}

/// One forward connection as a carry exports it, paused and with its link
/// ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedForwardConnection {
    /// Which side of the connection this engine serves.
    pub role: ForwardStreamRole,
    /// The link generation the table holds; a return claims the next.
    pub link_generation: u64,
    /// The next viewer stream identifier.
    pub next_viewer_stream_id: u64,
    /// The next router stream identifier.
    pub next_router_stream_id: u64,
    /// The highest viewer stream identifier opened.
    pub highest_viewer_open_stream_id: u32,
    /// The highest router stream identifier opened.
    pub highest_router_open_stream_id: u32,
    /// The forward records this side holds, with their standing.
    pub held_forwards: Vec<(u64, CarriedHeldForward)>,
    /// Every carried stream.
    pub streams: Vec<CarriedForwardStream>,
    /// Streams an export dropped without carrying: no socket stood for
    /// them, or the socket could not be carried. Their ids only; the
    /// caller warns with them.
    pub dropped_stream_ids: Vec<u32>,
}

/// One imported carried connection: the engine, and the streams import
/// dropped (their socket failed validation or wrapping, or their bytes
/// did not decode), as `(stream_id, forward_id)` pairs for the caller's
/// warning.
pub struct ImportedCarriedConnection {
    /// The engine, in `LinkState::Down` at the carried generation, its
    /// stream threads running.
    pub engine: ForwardStreamEngine,
    /// The streams import dropped, by stream and forward id.
    pub dropped_streams: Vec<(u32, u64)>,
}

/// Why a carried connection could not be exported.
#[derive(Debug)]
pub enum ExportCarriedConnectionError {
    /// The engine is closed.
    EngineClosed,
}

impl ForwardStreamEngine {
    /// Pause every stream reader and writer of this engine: end the
    /// current link generation as a dropped link and move the generation
    /// past every claim on it, set the pause flag, write the wake byte,
    /// wake every stream condvar, and wait until no socket step is marked
    /// running and every stream thread has left, handing its socket back
    /// into its entry. After the call, the link reader applies no frame,
    /// no admission attaches a link, and every byte that left or entered a
    /// socket stands in the table: an export reads a table no thread
    /// changes. Streams in every open state stay.
    ///
    /// A second call while paused returns at once. A closed engine
    /// returns at once.
    pub fn pause_stream_socket_io(&self) {
        let stream_condvars = {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_stream_io_paused || table.is_closed {
                return;
            }
            let ended_link_generation = table.link_generation;
            end_link_locked(
                &mut table,
                ended_link_generation,
                ForwardLinkEndReason::Dropped,
            );
            table.link_generation += 1;
            table.is_stream_io_paused = true;
            table
                .stream_by_id
                .values()
                .map(|stream| (stream.reader_condvar.clone(), stream.writer_condvar.clone()))
                .collect::<Vec<(Arc<Condvar>, Arc<Condvar>)>>()
        };
        #[cfg(windows)]
        {
            let table = lock_stream_table(&self.shared_table);
            let mut pipe_watches: Vec<Arc<crate::transport::PipeDirectionWatch>> = Vec::new();
            for stream in table.stream_by_id.values() {
                if let Some(StreamSocketCloser::NamedPipe {
                    read_pipe_watch,
                    write_pipe_watch,
                }) = &stream.socket_closer
                {
                    pipe_watches.push(read_pipe_watch.clone());
                    pipe_watches.push(write_pipe_watch.clone());
                }
            }
            drop(table);
            for pipe_watch in &pipe_watches {
                pipe_watch.pause_direction();
            }
        }
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
        write_wake_byte(&self.shared_table.wake_write_end);
        for (reader_condvar, writer_condvar) in &stream_condvars {
            reader_condvar.notify_all();
            writer_condvar.notify_all();
        }
        let mut table = lock_stream_table(&self.shared_table);
        while table.running_socket_step_count > 0 || table.live_stream_worker_count > 0 {
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Resume stream socket I/O after a pause that carried nothing: clear
    /// the flag, drain the wake byte, and respawn the reader and writer of
    /// every open stream and every stream whose open waits on the peer,
    /// from the socket its entry holds (its paused reader or writer socket,
    /// else its closer's socket). A stream with no socket anywhere keeps no
    /// threads; its reset announcement, when one is owed, still goes out on
    /// the next link. A connecting stream keeps its connect worker.
    pub fn resume_stream_socket_io(&self) {
        let mut respawns: Vec<(u32, StreamSocket)> = Vec::new();
        {
            let mut table = lock_stream_table(&self.shared_table);
            if !table.is_stream_io_paused {
                return;
            }
            table.is_stream_io_paused = false;
            drain_wake_read_end(&self.shared_table.wake_read_end);
            for stream in table.stream_by_id.values_mut() {
                if stream.open_state == StreamOpenState::Connecting {
                    continue;
                }
                let paused_reader_socket = stream.paused_reader_socket.take();
                let paused_writer_socket = stream.paused_writer_socket.take();
                let socket =
                    paused_reader_socket.or(paused_writer_socket).or_else(|| {
                        match &stream.socket_closer {
                            Some(StreamSocketCloser::Socket(closer_socket)) => {
                                closer_socket.try_clone_socket().ok()
                            }
                            _ => None,
                        }
                    });
                if let Some(socket) = socket {
                    respawns.push((stream.stream_id, socket));
                }
            }
        }
        self.shared_table.notify_engine_waiters();
        for (stream_id, socket) in respawns {
            let split_result = socket.split_for_workers();
            let Ok((reader_socket, writer_socket, socket_closer)) = split_result else {
                mark_stream_for_reset(&self.shared_table, stream_id);
                continue;
            };
            let published_sockets = {
                let mut table = lock_stream_table(&self.shared_table);
                let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                    continue;
                };
                stream.socket_closer = Some(socket_closer);
                publish_stream_sockets_locked(&mut table, stream_id, reader_socket, writer_socket)
            };
            if let Some((reader_socket, writer_socket)) = published_sockets {
                spawn_stream_socket_threads(
                    &self.shared_table,
                    stream_id,
                    reader_socket,
                    writer_socket,
                );
            }
        }
    }

    /// Export this connection for a carry. The pause must stand: it ended
    /// the link. Every stream's open state, counts, and kept and queued
    /// bytes are collected under one lock. A stream that is open, or whose
    /// open waits on the peer, carries its socket, converted where it
    /// stands in its entry: the descriptor number written down stays open
    /// in this process until the exec, so the entry keeps its socket. On
    /// Unix the descriptor's close-on-exec clears once its carried form is
    /// built. A connecting stream carries no socket: the importing engine
    /// connects it again. A stream with no socket standing, or whose
    /// socket cannot be carried toward `target_process_id`, is dropped and
    /// named in `dropped_stream_ids`; the peer's resume ends it there.
    /// `sent_byte_count` is not carried: a return sets it from the peer's
    /// received count.
    ///
    /// # Errors
    /// [`ExportCarriedConnectionError::EngineClosed`] on a closed engine.
    pub fn export_carried_connection(
        &self,
        target_process_id: u32,
    ) -> Result<CarriedForwardConnection, ExportCarriedConnectionError> {
        use base64::Engine;
        let mut dropped_stream_ids: Vec<u32> = Vec::new();
        let mut streams: Vec<CarriedForwardStream> = Vec::new();
        let table = lock_stream_table(&self.shared_table);
        debug_assert!(table.is_stream_io_paused);
        if table.is_closed {
            return Err(ExportCarriedConnectionError::EngineClosed);
        }
        for stream in table.stream_by_id.values() {
            let open_state = match stream.open_state {
                StreamOpenState::Connecting => CarriedStreamOpenState::Connecting,
                StreamOpenState::PendingOpen | StreamOpenState::Open => {
                    let Some(carried_socket) = carry_stream_entry_socket(stream, target_process_id)
                    else {
                        dropped_stream_ids.push(stream.stream_id);
                        continue;
                    };
                    if stream.open_state == StreamOpenState::Open {
                        CarriedStreamOpenState::Open {
                            socket: carried_socket,
                        }
                    } else {
                        CarriedStreamOpenState::PendingOpen {
                            socket: carried_socket,
                        }
                    }
                }
            };
            let kept_bytes = copy_byte_range(
                &stream.outgoing.kept_bytes,
                0..stream.outgoing.kept_bytes.len(),
            );
            let queued_bytes = copy_byte_range(
                &stream.incoming.queued_bytes,
                0..stream.incoming.queued_bytes.len(),
            );
            streams.push(CarriedForwardStream {
                stream_id: stream.stream_id,
                forward_id: stream.forward_id,
                kept_bytes_base64: base64::engine::general_purpose::STANDARD.encode(&kept_bytes),
                granted_byte_count: stream.outgoing.granted_byte_count,
                read_byte_count: stream.outgoing.read_byte_count,
                has_seen_end_of_input: stream.outgoing.has_seen_end_of_input,
                queued_bytes_base64: base64::engine::general_purpose::STANDARD
                    .encode(&queued_bytes),
                written_byte_count: stream.incoming.written_byte_count,
                last_granted_byte_count: stream.incoming.last_granted_byte_count,
                peer_end_byte_count: stream.incoming.peer_end_byte_count,
                has_delivered_end: stream.incoming.has_delivered_end,
                open_state,
            });
        }
        let held_forwards: Vec<(u64, CarriedHeldForward)> = table
            .held_forward_by_id
            .iter()
            .map(|(forward_id, held_forward)| {
                let carried_held_forward = match held_forward {
                    HeldForward::Listens => CarriedHeldForward::Listens,
                    HeldForward::Connects { connect_end } => CarriedHeldForward::Connects {
                        connect_end: connect_end.clone(),
                    },
                };
                (*forward_id, carried_held_forward)
            })
            .collect();
        Ok(CarriedForwardConnection {
            role: table.role,
            link_generation: table.link_generation,
            next_viewer_stream_id: table.next_viewer_stream_id,
            next_router_stream_id: table.next_router_stream_id,
            highest_viewer_open_stream_id: table.highest_viewer_open_stream_id,
            highest_router_open_stream_id: table.highest_router_open_stream_id,
            held_forwards,
            streams,
            dropped_stream_ids,
        })
    }

    /// Build the engine a carried connection resumes into: a fresh engine
    /// in `LinkState::Down` at the carried generation, identifiers and
    /// held forwards restored, and each stream in its carried open state.
    /// An open stream, or one whose open waits on the peer, has its socket
    /// wrapped and its threads spawned; a socket that fails wrapping is
    /// closed and its stream dropped. A connecting stream joins the
    /// connect queue toward the end its held forward names, and connect
    /// workers start; a connecting stream whose forward this side does not
    /// hold as one it connects is dropped. A stream whose kept or queued
    /// bytes do not decode has its socket closed and is dropped. When the
    /// engine's wake pair cannot be created, every carried socket is closed
    /// and the import gives `None`. A return then runs the existing
    /// `claim_link_generation`, `take_stream_resume` and `prepare_resume`
    /// unchanged.
    pub fn import_carried_connection(
        carried: CarriedForwardConnection,
        connect_stream_end: ConnectStreamEndFunction,
    ) -> Option<ImportedCarriedConnection> {
        use base64::Engine;
        let engine = match ForwardStreamEngine::try_new(carried.role, connect_stream_end) {
            Ok(engine) => engine,
            Err(_) => {
                for stream in &carried.streams {
                    if let Some(carried_socket) = stream.open_state.get_socket() {
                        super::stream_socket::close_carried_socket(carried_socket);
                    }
                }
                return None;
            }
        };
        {
            let mut table = lock_stream_table(&engine.shared_table);
            table.link_state = LinkState::Down;
            table.link_generation = carried.link_generation;
            table.next_viewer_stream_id = carried.next_viewer_stream_id;
            table.next_router_stream_id = carried.next_router_stream_id;
            table.highest_viewer_open_stream_id = carried.highest_viewer_open_stream_id;
            table.highest_router_open_stream_id = carried.highest_router_open_stream_id;
            for (forward_id, held_forward) in &carried.held_forwards {
                table
                    .held_forward_by_id
                    .insert(*forward_id, held_forward.clone().into_held_forward());
            }
            table.change_count += 1;
        }
        let mut dropped_streams: Vec<(u32, u64)> = Vec::new();
        let mut spawns: Vec<(u32, StreamSocket, StreamSocket)> = Vec::new();
        let mut connect_worker_start_count: usize = 0;
        for stream in carried.streams {
            let stream_id = stream.stream_id;
            let forward_id = stream.forward_id;
            let kept_bytes =
                base64::engine::general_purpose::STANDARD.decode(&stream.kept_bytes_base64);
            let queued_bytes =
                base64::engine::general_purpose::STANDARD.decode(&stream.queued_bytes_base64);
            let (Ok(kept_bytes), Ok(queued_bytes)) = (kept_bytes, queued_bytes) else {
                if let Some(carried_socket) = stream.open_state.get_socket() {
                    super::stream_socket::close_carried_socket(carried_socket);
                }
                dropped_streams.push((stream_id, forward_id));
                continue;
            };
            let (open_state, carried_socket) = match stream.open_state {
                CarriedStreamOpenState::PendingOpen { socket } => {
                    (StreamOpenState::PendingOpen, Some(socket))
                }
                CarriedStreamOpenState::Open { socket } => (StreamOpenState::Open, Some(socket)),
                CarriedStreamOpenState::Connecting => (StreamOpenState::Connecting, None),
            };
            let mut stream_entry = StreamEntry::new(stream_id, open_state);
            let mut split_sockets: Option<(StreamSocket, StreamSocket)> = None;
            match carried_socket {
                Some(carried_socket) => {
                    let split_result = carried_socket
                        .wrap_stream_socket()
                        .and_then(|wrapped_socket| wrapped_socket.split_for_workers());
                    let Ok((reader_socket, writer_socket, socket_closer)) = split_result else {
                        dropped_streams.push((stream_id, forward_id));
                        continue;
                    };
                    split_sockets = Some((reader_socket, writer_socket));
                    stream_entry.socket_closer = Some(socket_closer);
                }
                None => {
                    let held_connect_end = match lock_stream_table(&engine.shared_table)
                        .held_forward_by_id
                        .get(&forward_id)
                    {
                        Some(HeldForward::Connects { connect_end }) => Some(connect_end.clone()),
                        Some(HeldForward::Listens) | None => None,
                    };
                    let Some(connect_end) = held_connect_end else {
                        dropped_streams.push((stream_id, forward_id));
                        continue;
                    };
                    stream_entry.connect_end = Some(connect_end);
                }
            }
            stream_entry.forward_id = forward_id;
            stream_entry.outgoing.kept_bytes = kept_bytes.into();
            stream_entry.outgoing.granted_byte_count = stream.granted_byte_count;
            stream_entry.outgoing.read_byte_count = stream.read_byte_count;
            stream_entry.outgoing.has_seen_end_of_input = stream.has_seen_end_of_input;
            stream_entry.incoming.queued_bytes = queued_bytes.into();
            stream_entry.incoming.written_byte_count = stream.written_byte_count;
            stream_entry.incoming.last_granted_byte_count = stream.last_granted_byte_count;
            stream_entry.incoming.peer_end_byte_count = stream.peer_end_byte_count;
            stream_entry.incoming.has_delivered_end = stream.has_delivered_end;
            let is_connecting = stream_entry.open_state == StreamOpenState::Connecting;
            let mut table = lock_stream_table(&engine.shared_table);
            table.stream_by_id.insert(stream_id, stream_entry);
            if let Some((reader_socket, writer_socket)) = split_sockets {
                if let Some((reader_socket, writer_socket)) = publish_stream_sockets_locked(
                    &mut table,
                    stream_id,
                    reader_socket,
                    writer_socket,
                ) {
                    spawns.push((stream_id, reader_socket, writer_socket));
                }
            }
            if is_connecting && queue_stream_connect_locked(&mut table, stream_id) {
                connect_worker_start_count += 1;
            }
        }
        for (stream_id, reader_socket, writer_socket) in spawns {
            spawn_stream_socket_threads(
                &engine.shared_table,
                stream_id,
                reader_socket,
                writer_socket,
            );
        }
        for _ in 0..connect_worker_start_count {
            start_counted_connect_worker(&engine.shared_table);
        }
        Some(ImportedCarriedConnection {
            engine,
            dropped_streams,
        })
    }
}

/// The carried form of the socket `stream` holds, toward
/// `target_process_id`: its paused reader socket, else its paused writer
/// socket, else its closer's socket. The entry keeps the socket. On Unix
/// the descriptor's close-on-exec clears after the carried form is built.
/// `None` when the entry holds no socket, the carried form cannot be
/// built, or the flag does not clear.
fn carry_stream_entry_socket(
    stream: &StreamEntry,
    target_process_id: u32,
) -> Option<CarriedSocket> {
    let socket_source = stream
        .paused_reader_socket
        .as_ref()
        .or(stream.paused_writer_socket.as_ref())
        .or(match &stream.socket_closer {
            Some(StreamSocketCloser::Socket(closer_socket)) => Some(closer_socket),
            _ => None,
        })?;
    let carried_socket =
        carried_socket_from_stream_socket(socket_source, target_process_id).ok()?;
    #[cfg(unix)]
    super::stream_socket::set_descriptor_close_on_exec(socket_source.get_descriptor(), false)
        .ok()?;
    Some(carried_socket)
}

/// Store the closer of one split stream socket, or resolve the
/// split failure. On success the stream's closer stands in the table
/// and the reader and writer sockets come back for their threads. On
/// failure the connecting stream is refused with
/// [`StreamRefusal::ConnectFailed`]: no opened frame goes out.
pub(super) fn store_stream_socket_split(
    shared_table: &SharedStreamTable,
    stream_id: u32,
    split_result: io::Result<(StreamSocket, StreamSocket, StreamSocketCloser)>,
) -> Option<(StreamSocket, StreamSocket)> {
    let (reader_socket, writer_socket, socket_closer) = match split_result {
        Ok(split_parts) => split_parts,
        Err(_) => {
            let mut table = lock_stream_table(shared_table);
            let is_connecting = table
                .stream_by_id
                .get(&stream_id)
                .is_some_and(|stream| stream.open_state == StreamOpenState::Connecting);
            if is_connecting {
                forget_stream_locked(&mut table, stream_id);
                enqueue_control_frame_locked(
                    &mut table,
                    ForwardControlFrame::StreamRefused {
                        stream_id,
                        stream_refusal: StreamRefusal::ConnectFailed,
                    },
                );
            }
            drop(table);
            shared_table.notify_link_writer();
            shared_table.notify_engine_waiters();
            return None;
        }
    };
    let mut table = lock_stream_table(shared_table);
    let stream = table.stream_by_id.get_mut(&stream_id)?;
    stream.socket_closer = Some(socket_closer);
    Some((reader_socket, writer_socket))
}

/// Queue `stream_id` for a connect worker. Returns whether a new worker
/// must start: fewer than [`MAX_STREAM_COUNT_PER_CONNECTION`] workers run.
/// The running count already counts that worker.
fn queue_stream_connect_locked(table: &mut StreamTable, stream_id: u32) -> bool {
    table.connect_queue.push_back(stream_id);
    let should_spawn_connect_worker =
        table.running_connect_worker_count < MAX_STREAM_COUNT_PER_CONNECTION;
    if should_spawn_connect_worker {
        table.running_connect_worker_count += 1;
    }
    should_spawn_connect_worker
}

/// Start the connect worker [`queue_stream_connect_locked`] counted. When
/// its thread does not start, the count drops back, and the last missing
/// worker refuses every queued connect.
fn start_counted_connect_worker(shared_table: &SharedStreamTable) {
    if spawn_connect_worker(shared_table) {
        return;
    }
    let mut table = lock_stream_table(shared_table);
    table.running_connect_worker_count -= 1;
    if table.running_connect_worker_count == 0 {
        refuse_queued_connects_locked(&mut table);
    }
    drop(table);
    shared_table.notify_link_writer();
    shared_table.notify_engine_waiters();
}

/// Start one connect worker on the engine. Returns whether the worker
/// thread started.
fn spawn_connect_worker(shared_table: &SharedStreamTable) -> bool {
    let worker_shared_table = Arc::clone(shared_table);
    std::thread::Builder::new()
        .name("koshi-forward-connect".to_string())
        .spawn(move || run_connect_worker(worker_shared_table))
        .is_ok()
}

/// Refuse every stream in the connect queue with
/// [`StreamRefusal::ConnectFailed`]: no connect worker runs.
fn refuse_queued_connects_locked(table: &mut StreamTable) {
    let queued_stream_ids: Vec<u32> = table.connect_queue.drain(..).collect();
    for queued_stream_id in queued_stream_ids {
        let is_connecting = table
            .stream_by_id
            .get(&queued_stream_id)
            .is_some_and(|stream| stream.open_state == StreamOpenState::Connecting);
        if is_connecting {
            forget_stream_locked(table, queued_stream_id);
            enqueue_control_frame_locked(
                table,
                ForwardControlFrame::StreamRefused {
                    stream_id: queued_stream_id,
                    stream_refusal: StreamRefusal::ConnectFailed,
                },
            );
        }
    }
}

/// Connect the ends in the connect queue, one at a time. Pop the next
/// queued stream that still stands connecting, connect its end outside
/// the lock, then hand its socket over or refuse it. An empty queue or
/// a closed engine ends the worker.
fn run_connect_worker(shared_table: SharedStreamTable) {
    loop {
        enum QueuedConnect {
            Forward(ForwardConnectEnd, ConnectStreamEndFunction),
            Call(Option<CallStreamHandler>, Option<FileServiceStreamKind>),
        }
        let (stream_id, queued_connect) = {
            let mut table = lock_stream_table(&shared_table);
            loop {
                if table.is_closed {
                    table.running_connect_worker_count -= 1;
                    return;
                }
                let Some(queued_stream_id) = table.connect_queue.pop_front() else {
                    table.running_connect_worker_count -= 1;
                    return;
                };
                let table_fields = &mut *table;
                let connecting_connect = table_fields
                    .stream_by_id
                    .get_mut(&queued_stream_id)
                    .and_then(|stream| {
                        if stream.open_state != StreamOpenState::Connecting {
                            None
                        } else {
                            match &table_fields.stream_service {
                                StreamService::FileServiceCalls(call_stream_handler) => {
                                    let stream_kind = if stream.is_watch_stream {
                                        Some(FileServiceStreamKind::Watch)
                                    } else {
                                        stream
                                            .call
                                            .take()
                                            .map(|call| FileServiceStreamKind::Call { call })
                                    };
                                    Some(QueuedConnect::Call(
                                        call_stream_handler.clone(),
                                        stream_kind,
                                    ))
                                }
                                StreamService::ForwardEnds(connect_stream_end) => {
                                    stream.connect_end.clone().map(|connect_end| {
                                        QueuedConnect::Forward(connect_end, *connect_stream_end)
                                    })
                                }
                            }
                        }
                    });

                if let Some(queued_connect) = connecting_connect {
                    break (queued_stream_id, queued_connect);
                }
            }
        };
        let engine = ForwardStreamEngine {
            shared_table: Arc::clone(&shared_table),
        };
        match queued_connect {
            QueuedConnect::Forward(connect_end, connect_stream_end) => {
                match connect_stream_end(&connect_end) {
                    Ok(socket) => {
                        engine.set_stream_socket(stream_id, socket);
                    }
                    Err(stream_refusal) => {
                        engine.refuse_stream(stream_id, stream_refusal);
                    }
                }
            }
            QueuedConnect::Call(Some(call_stream_handler), Some(stream_kind)) => {
                // The engine end splits before the handler takes the call. A
                // split failure refuses the stream before the call starts.
                let split_pair =
                    create_stream_socket_pair().and_then(|(engine_end, handler_end)| {
                        Ok((engine_end.split_for_workers()?, handler_end))
                    });
                let Ok((engine_end_parts, handler_end)) = split_pair else {
                    engine.refuse_stream(stream_id, StreamRefusal::ConnectFailed);
                    continue;
                };
                if call_stream_handler(handler_end, stream_kind) {
                    engine.set_split_stream_socket(stream_id, Ok(engine_end_parts));
                } else {
                    engine.refuse_stream(stream_id, StreamRefusal::ConnectFailed);
                }
            }
            QueuedConnect::Call(_, _) => {
                engine.refuse_stream(stream_id, StreamRefusal::ConnectFailed);
            }
        }
    }
}

/// One stream worker thread's ownership of its socket and of its place in
/// `live_stream_worker_count`. Dropping it — on every thread exit path and
/// on a panic — hands the socket back into the stream's entry when a pause
/// stands, settles the count, and wakes a waiting pause.
struct StreamWorkerGuard {
    shared_table: SharedStreamTable,
    stream_id: u32,
    is_reader: bool,
    socket: Option<StreamSocket>,
}

impl StreamWorkerGuard {
    fn new(
        shared_table: SharedStreamTable,
        stream_id: u32,
        is_reader: bool,
        socket: StreamSocket,
    ) -> StreamWorkerGuard {
        StreamWorkerGuard {
            shared_table,
            stream_id,
            is_reader,
            socket: Some(socket),
        }
    }

    /// The socket this thread works on.
    fn get_socket(&self) -> &StreamSocket {
        self.socket.as_ref().expect("the worker holds its socket")
    }

    /// The socket this thread works on, mutably.
    fn get_socket_mut(&mut self) -> &mut StreamSocket {
        self.socket.as_mut().expect("the worker holds its socket")
    }
}

impl Drop for StreamWorkerGuard {
    fn drop(&mut self) {
        let socket = self.socket.take();
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_stream_io_paused {
                if let Some(socket) = socket {
                    if let Some(stream) = table.stream_by_id.get_mut(&self.stream_id) {
                        if self.is_reader {
                            stream.paused_reader_socket = Some(socket);
                        } else {
                            stream.paused_writer_socket = Some(socket);
                        }
                    }
                }
            }
            table.live_stream_worker_count -= 1;
        }
        self.shared_table.notify_engine_waiters();
    }
}

/// One running socket step's place in `running_socket_step_count`.
/// Dropping it — after the step's bytes are recorded, and on a panic —
/// settles the count a pause waits on.
struct RunningSocketStepGuard {
    shared_table: SharedStreamTable,
}

impl Drop for RunningSocketStepGuard {
    fn drop(&mut self) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            table.running_socket_step_count -= 1;
        }
        self.shared_table.notify_engine_waiters();
    }
}

/// Mark one socket step running, unless stream I/O stands paused.
/// Returns `None` when paused: the caller leaves its socket to its worker
/// guard and ends its thread.
fn try_mark_socket_step_running(
    shared_table: &SharedStreamTable,
) -> Option<RunningSocketStepGuard> {
    let mut table = lock_stream_table(shared_table);
    if table.is_stream_io_paused {
        return None;
    }
    table.running_socket_step_count += 1;
    Some(RunningSocketStepGuard {
        shared_table: Arc::clone(shared_table),
    })
}

/// The readiness a stream reader waits for: poll `POLLIN` on Unix,
/// `POLLRDNORM` on Windows.
#[cfg(unix)]
pub(crate) const SOCKET_READ_EVENT: i16 = libc::POLLIN;
/// The readiness a stream reader waits for on Windows.
#[cfg(windows)]
pub(crate) const SOCKET_READ_EVENT: i16 = windows_sys::Win32::Networking::WinSock::POLLRDNORM;
/// The readiness a stream writer waits for: poll `POLLOUT` on Unix,
/// `POLLWRNORM` on Windows.
#[cfg(unix)]
const SOCKET_WRITE_EVENT: i16 = libc::POLLOUT;
/// The readiness a stream writer waits for on Windows.
#[cfg(windows)]
const SOCKET_WRITE_EVENT: i16 = windows_sys::Win32::Networking::WinSock::POLLWRNORM;

/// What a wait for socket-or-wake readiness found.
pub(crate) enum SocketWaitOutcome {
    /// The socket is ready (or is a named pipe, which never waits here).
    SocketReady,
    /// The wake end holds its byte.
    WakeReady,
    /// The wait itself failed.
    Failed,
}

/// The raw socket a readiness wait polls: a descriptor on Unix.
#[cfg(unix)]
pub(crate) type RawSocketValue = std::os::fd::RawFd;
/// The raw socket a readiness wait polls: a `SOCKET` on Windows.
#[cfg(windows)]
pub(crate) type RawSocketValue = std::os::windows::io::RawSocket;

/// Wait until `socket` is ready for `poll_events` or the engine wake byte
/// stands, with no time limit. A named pipe answers `SocketReady` at
/// once. The caller re-checks the pause flag under the lock after every
/// return.
fn wait_for_socket_or_wake(
    shared_table: &SharedStreamTable,
    socket: &StreamSocket,
    poll_events: i16,
) -> SocketWaitOutcome {
    #[cfg(windows)]
    if matches!(socket, StreamSocket::NamedPipe(_)) {
        return SocketWaitOutcome::SocketReady;
    }
    #[cfg(unix)]
    let socket_value = socket.get_descriptor();
    #[cfg(windows)]
    let socket_value = socket.get_socket_value();
    #[cfg(any(unix, windows))]
    {
        wait_for_raw_socket_or_wake(socket_value, poll_events, &shared_table.wake_read_end)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (shared_table, socket, poll_events);
        SocketWaitOutcome::SocketReady
    }
}

/// Wait until `socket_value` is ready for `poll_events` or
/// `wake_read_end` holds a byte, with no time limit: `poll` on Unix,
/// `WSAPoll` on Windows. A wait that a signal interrupts (Unix) or an APC
/// interrupts (Windows) waits again. A listening socket reports a pending
/// connection as read readiness.
#[cfg(any(unix, windows))]
pub(crate) fn wait_for_raw_socket_or_wake(
    socket_value: RawSocketValue,
    poll_events: i16,
    wake_read_end: &WakeReadEnd,
) -> SocketWaitOutcome {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        loop {
            let socket_poll = libc::pollfd {
                fd: socket_value,
                events: poll_events,
                revents: 0,
            };
            let mut wake_poll = libc::pollfd {
                fd: wake_read_end.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let mut polls = [socket_poll, wake_poll];
            // SAFETY: both `pollfd`s are valid and live through the call,
            // and both descriptors are open sockets.
            let ready_count = unsafe { libc::poll(polls.as_mut_ptr(), 2, -1) };
            if ready_count > 0 {
                wake_poll = polls[1];
                if wake_poll.revents & libc::POLLIN != 0 {
                    return SocketWaitOutcome::WakeReady;
                }
                return SocketWaitOutcome::SocketReady;
            }
            if ready_count == 0 {
                continue;
            }
            let poll_error = io::Error::last_os_error();
            if poll_error.kind() != io::ErrorKind::Interrupted {
                return SocketWaitOutcome::Failed;
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawSocket, AsSocket};
        use windows_sys::Win32::Networking::WinSock::{
            WSAGetLastError, WSAPoll, POLLIN, WSAEINTR, WSAPOLLFD,
        };
        loop {
            let mut polls = [
                WSAPOLLFD {
                    fd: socket_value as usize,
                    events: poll_events,
                    revents: 0,
                },
                WSAPOLLFD {
                    fd: wake_read_end.as_socket().as_raw_socket() as usize,
                    events: POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: both `WSAPOLLFD`s are valid and live through the call,
            // and both sockets are open.
            let ready_count = unsafe { WSAPoll(polls.as_mut_ptr(), 2, -1) };
            if ready_count > 0 {
                if polls[1].revents & POLLIN != 0 {
                    return SocketWaitOutcome::WakeReady;
                }
                return SocketWaitOutcome::SocketReady;
            }
            if ready_count == 0 {
                continue;
            }
            // SAFETY: `WSAGetLastError` takes no argument and reads the calling
            // thread's last Winsock error.
            let wait_error_code = unsafe { WSAGetLastError() };
            if wait_error_code != WSAEINTR {
                return SocketWaitOutcome::Failed;
            }
        }
    }
}

/// Publish one stream's split sockets under the table lock that holds the
/// stream's entry. While stream I/O stands paused, the reader socket goes
/// to the entry's `paused_reader_socket`, the writer socket to its
/// `paused_writer_socket`, and `None` comes back: no thread starts, and
/// an export or a resume finds the socket in the entry. Otherwise
/// `live_stream_worker_count` rises by 2 and both sockets come back for
/// [`spawn_stream_socket_threads`]: a pause that starts after the lock
/// drops waits for both threads and finds their sockets in the entry.
/// With no entry for `stream_id`, the sockets close and `None` comes
/// back.
fn publish_stream_sockets_locked(
    table: &mut StreamTable,
    stream_id: u32,
    reader_socket: StreamSocket,
    writer_socket: StreamSocket,
) -> Option<(StreamSocket, StreamSocket)> {
    let is_stream_io_paused = table.is_stream_io_paused;
    let stream = table.stream_by_id.get_mut(&stream_id)?;
    if is_stream_io_paused {
        stream.paused_reader_socket = Some(reader_socket);
        stream.paused_writer_socket = Some(writer_socket);
        return None;
    }
    table.live_stream_worker_count += 2;
    Some((reader_socket, writer_socket))
}

/// Start the reader and writer threads of one stream's split socket,
/// both already counted in `live_stream_worker_count` by
/// [`publish_stream_sockets_locked`]. A thread that does not start
/// leaves the count and marks the stream for a reset announcement.
fn spawn_stream_socket_threads(
    shared_table: &SharedStreamTable,
    stream_id: u32,
    reader_socket: StreamSocket,
    writer_socket: StreamSocket,
) -> bool {
    let has_non_blocking_failed = reader_socket.set_non_blocking(true).is_err()
        || writer_socket.set_non_blocking(true).is_err();
    let reader_shared_table = Arc::clone(shared_table);
    let is_reader_spawned = std::thread::Builder::new()
        .name("koshi-forward-stream-reader".to_string())
        .spawn(move || run_stream_reader(reader_shared_table, stream_id, reader_socket))
        .is_ok();
    let writer_shared_table = Arc::clone(shared_table);
    let is_writer_spawned = std::thread::Builder::new()
        .name("koshi-forward-stream-writer".to_string())
        .spawn(move || run_stream_writer(writer_shared_table, stream_id, writer_socket))
        .is_ok();
    if is_reader_spawned && is_writer_spawned && !has_non_blocking_failed {
        return true;
    }
    {
        let mut table = lock_stream_table(shared_table);
        if !is_reader_spawned {
            table.live_stream_worker_count -= 1;
        }
        if !is_writer_spawned {
            table.live_stream_worker_count -= 1;
        }
    }
    let mut table = lock_stream_table(shared_table);
    let stream_condvars = table.stream_by_id.get_mut(&stream_id).map(|stream| {
        stream.needs_reset_announcement = true;
        (stream.reader_condvar.clone(), stream.writer_condvar.clone())
    });
    drop(table);
    shared_table.notify_link_writer();
    if let Some((reader_condvar, writer_condvar)) = stream_condvars {
        reader_condvar.notify_all();
        writer_condvar.notify_all();
    }
    false
}

/// Read one stream's socket into its kept bytes, under the window rule.
/// Each read is one marked step: the pause waits for the mark, and every
/// byte the step moved is recorded under the lock before the mark clears.
fn run_stream_reader(shared_table: SharedStreamTable, stream_id: u32, socket: StreamSocket) {
    let mut worker_guard =
        StreamWorkerGuard::new(Arc::clone(&shared_table), stream_id, true, socket);
    let mut read_buffer = vec![0u8; MAX_FORWARD_DATA_BYTE_COUNT];
    loop {
        let read_limit_byte_count = {
            let mut table = lock_stream_table(&shared_table);
            loop {
                let Some(stream) = table.stream_by_id.get(&stream_id) else {
                    return;
                };
                if table.is_closed || table.is_stream_io_paused || stream.needs_reset_announcement {
                    return;
                }
                let ungranted_byte_count =
                    stream.outgoing.read_byte_count - stream.outgoing.granted_byte_count;
                if ungranted_byte_count < STREAM_RECEIVE_WINDOW_BYTE_COUNT {
                    break (STREAM_RECEIVE_WINDOW_BYTE_COUNT - ungranted_byte_count)
                        .min(MAX_FORWARD_DATA_BYTE_COUNT as u64)
                        as usize;
                }
                let reader_condvar = stream.reader_condvar.clone();
                table = reader_condvar
                    .wait(table)
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
            }
        };
        match wait_for_socket_or_wake(&shared_table, worker_guard.get_socket(), SOCKET_READ_EVENT) {
            SocketWaitOutcome::WakeReady => {
                {
                    let table = lock_stream_table(&shared_table);
                    if table.is_stream_io_paused {
                        return;
                    }
                }
                drain_wake_read_end(&shared_table.wake_read_end);
            }
            SocketWaitOutcome::SocketReady => {}
            SocketWaitOutcome::Failed => {
                mark_stream_for_reset(&shared_table, stream_id);
                return;
            }
        }
        let Some(step_guard) = try_mark_socket_step_running(&shared_table) else {
            return;
        };
        let step_outcome = worker_guard
            .get_socket_mut()
            .read_pausable(&mut read_buffer[..read_limit_byte_count]);
        match step_outcome {
            PausableStepOutcome::Completed(0) => {
                let mut table = lock_stream_table(&shared_table);
                if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                    stream.outgoing.has_seen_end_of_input = true;
                }
                let is_completed = forget_completed_stream_locked(&mut table, stream_id);
                drop(table);
                drop(step_guard);
                shared_table.notify_link_writer();
                if is_completed {
                    shared_table.notify_engine_waiters();
                }
                return;
            }
            PausableStepOutcome::Completed(read_byte_count) => {
                record_read_bytes(&shared_table, stream_id, &read_buffer[..read_byte_count]);
                drop(step_guard);
            }
            #[cfg(windows)]
            PausableStepOutcome::MovedBeforePause(read_byte_count) => {
                record_read_bytes(&shared_table, stream_id, &read_buffer[..read_byte_count]);
                drop(step_guard);
                return;
            }
            PausableStepOutcome::PausedWhileWaiting => {
                drop(step_guard);
                let table = lock_stream_table(&shared_table);
                if table.is_stream_io_paused {
                    return;
                }
                drop(table);
            }
            PausableStepOutcome::Failed(step_error)
                if step_error.kind() == io::ErrorKind::Interrupted =>
            {
                drop(step_guard);
            }
            PausableStepOutcome::Failed(_) => {
                let mut table = lock_stream_table(&shared_table);
                let writer_condvar = table.stream_by_id.get_mut(&stream_id).map(|stream| {
                    stream.needs_reset_announcement = true;
                    stream.writer_condvar.clone()
                });
                drop(table);
                drop(step_guard);
                shared_table.notify_link_writer();
                if let Some(writer_condvar) = writer_condvar {
                    writer_condvar.notify_all();
                }
                return;
            }
        }
    }
}

/// Append `read_bytes` to the kept bytes of stream `stream_id` and raise its
/// read count, unless the stream owes a reset announcement. Wakes the link
/// writer.
fn record_read_bytes(shared_table: &SharedStreamTable, stream_id: u32, read_bytes: &[u8]) {
    let mut table = lock_stream_table(shared_table);
    if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
        if !stream.needs_reset_announcement {
            stream.outgoing.kept_bytes.extend(read_bytes);
            stream.outgoing.read_byte_count += read_bytes.len() as u64;
        }
    }
    drop(table);
    shared_table.notify_link_writer();
}

/// Remove `written_byte_count` bytes from the incoming queue of stream
/// `stream_id` and raise its written count. A grant frame queues once the
/// queue is empty or 64 KiB stand ungranted. Wakes the stream's writer, the
/// link writer when a grant queued, and the engine waiters when the stream
/// completed and left the table.
fn record_written_bytes(
    shared_table: &SharedStreamTable,
    stream_id: u32,
    written_byte_count: usize,
) {
    let mut table = lock_stream_table(shared_table);
    let mut has_enqueued_grant = false;
    let mut writer_condvar: Option<Arc<Condvar>> = None;
    if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
        writer_condvar = Some(stream.writer_condvar.clone());
        stream.incoming.queued_bytes.drain(..written_byte_count);
        stream.incoming.written_byte_count += written_byte_count as u64;
        if stream.incoming.written_byte_count > stream.incoming.last_granted_byte_count
            && (stream.incoming.queued_bytes.is_empty()
                || stream.incoming.written_byte_count - stream.incoming.last_granted_byte_count
                    >= 64 * 1024)
        {
            stream.incoming.last_granted_byte_count = stream.incoming.written_byte_count;
            has_enqueued_grant = true;
            let grant_frame = ForwardControlFrame::GrantWindow {
                stream_id,
                written_byte_count: stream.incoming.written_byte_count,
            };
            enqueue_control_frame_locked(&mut table, grant_frame);
        }
    }
    let is_completed = forget_completed_stream_locked(&mut table, stream_id);
    drop(table);
    if let Some(writer_condvar) = writer_condvar {
        writer_condvar.notify_all();
    }
    if has_enqueued_grant {
        shared_table.notify_link_writer();
    }
    if is_completed {
        shared_table.notify_engine_waiters();
    }
}

/// Mark one stream for a reset announcement and wake its reader and writer.
fn mark_stream_for_reset(shared_table: &SharedStreamTable, stream_id: u32) {
    let mut table = lock_stream_table(shared_table);
    let stream_condvars = table.stream_by_id.get_mut(&stream_id).map(|stream| {
        stream.needs_reset_announcement = true;
        (stream.reader_condvar.clone(), stream.writer_condvar.clone())
    });
    drop(table);
    shared_table.notify_link_writer();
    if let Some((reader_condvar, writer_condvar)) = stream_condvars {
        reader_condvar.notify_all();
        writer_condvar.notify_all();
    }
}

/// Write one stream's incoming queue to its socket, grant as it drains,
/// and shut the write half down at the peer end count. Each write and the
/// shutdown are marked steps, as the reader's reads are.
fn run_stream_writer(shared_table: SharedStreamTable, stream_id: u32, socket: StreamSocket) {
    enum WriterStep {
        Write(Vec<u8>),
        ShutDownWrite,
    }
    let mut worker_guard =
        StreamWorkerGuard::new(Arc::clone(&shared_table), stream_id, false, socket);
    loop {
        let writer_step = {
            let mut table = lock_stream_table(&shared_table);
            loop {
                if table.is_closed || table.is_stream_io_paused {
                    return;
                }
                let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                    return;
                };
                if stream.needs_reset_announcement {
                    return;
                }
                if stream.incoming.peer_end_byte_count == Some(stream.incoming.written_byte_count)
                    && !stream.incoming.has_delivered_end
                {
                    break WriterStep::ShutDownWrite;
                }
                if stream.incoming.queued_bytes.is_empty() {
                    let writer_condvar = stream.writer_condvar.clone();
                    table = writer_condvar
                        .wait(table)
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    continue;
                }
                let chunk_byte_count = stream
                    .incoming
                    .queued_bytes
                    .len()
                    .min(MAX_FORWARD_DATA_BYTE_COUNT);
                let chunk_bytes =
                    copy_byte_range(&stream.incoming.queued_bytes, 0..chunk_byte_count);
                break WriterStep::Write(chunk_bytes);
            }
        };
        match writer_step {
            WriterStep::ShutDownWrite => {
                let Some(step_guard) = try_mark_socket_step_running(&shared_table) else {
                    return;
                };
                let _ = worker_guard.get_socket().shutdown_write();
                let mut table = lock_stream_table(&shared_table);
                if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                    stream.incoming.has_delivered_end = true;
                }
                let is_completed = forget_completed_stream_locked(&mut table, stream_id);
                drop(table);
                drop(step_guard);
                if is_completed {
                    shared_table.notify_engine_waiters();
                }
            }
            WriterStep::Write(chunk_bytes) => {
                match wait_for_socket_or_wake(
                    &shared_table,
                    worker_guard.get_socket(),
                    SOCKET_WRITE_EVENT,
                ) {
                    SocketWaitOutcome::WakeReady => {
                        {
                            let table = lock_stream_table(&shared_table);
                            if table.is_stream_io_paused {
                                return;
                            }
                        }
                        drain_wake_read_end(&shared_table.wake_read_end);
                        continue;
                    }
                    SocketWaitOutcome::SocketReady => {}
                    SocketWaitOutcome::Failed => {
                        mark_stream_for_reset(&shared_table, stream_id);
                        return;
                    }
                }
                let Some(step_guard) = try_mark_socket_step_running(&shared_table) else {
                    return;
                };
                let step_outcome = worker_guard.get_socket_mut().write_pausable(&chunk_bytes);
                match step_outcome {
                    PausableStepOutcome::Completed(0) => {
                        drop(step_guard);
                        mark_stream_for_reset(&shared_table, stream_id);
                        return;
                    }
                    PausableStepOutcome::Completed(written_byte_count) => {
                        record_written_bytes(&shared_table, stream_id, written_byte_count);
                        drop(step_guard);
                    }
                    #[cfg(windows)]
                    PausableStepOutcome::MovedBeforePause(written_byte_count) => {
                        record_written_bytes(&shared_table, stream_id, written_byte_count);
                        drop(step_guard);
                        return;
                    }
                    PausableStepOutcome::PausedWhileWaiting => {
                        drop(step_guard);
                        let table = lock_stream_table(&shared_table);
                        if table.is_stream_io_paused {
                            return;
                        }
                        drop(table);
                    }
                    PausableStepOutcome::Failed(step_error)
                        if step_error.kind() == io::ErrorKind::Interrupted =>
                    {
                        drop(step_guard);
                        let mut table = lock_stream_table(&shared_table);
                        let writer_condvar = table
                            .stream_by_id
                            .get_mut(&stream_id)
                            .map(|stream| stream.writer_condvar.clone());
                        drop(table);
                        if let Some(writer_condvar) = writer_condvar {
                            writer_condvar.notify_all();
                        }
                    }
                    PausableStepOutcome::Failed(_) => {
                        drop(step_guard);
                        mark_stream_for_reset(&shared_table, stream_id);
                        return;
                    }
                }
            }
        }
    }
}

/// What the link writer sends next.
enum LinkWriterStep {
    Control {
        control_frame: ForwardControlFrame,
        /// The delivery of the call whose open frame this is, or `None` for
        /// every other frame.
        open_call_delivery: Option<CallDelivery>,
        /// The pending queue held no frame after this one popped: an
        /// engine waiter for an empty queue wakes when it goes out.
        is_control_queue_empty_after_pop: bool,
    },
    Data {
        stream_id: u32,
        chunk_bytes: Vec<u8>,
        sent_byte_count_before_chunk: u64,
    },
}

fn run_link_writer(
    shared_table: SharedStreamTable,
    generation: u64,
    mut frame_writer: FrameWriter,
) {
    loop {
        let mut has_forgotten_completed_stream = false;
        let writer_step = {
            let mut table = lock_stream_table(&shared_table);
            loop {
                if table.is_closed
                    || table.link_generation != generation
                    || table.link_state != LinkState::Live(generation)
                {
                    return;
                }
                let mut announcement_frames = Vec::new();
                let mut announced_end_stream_ids = Vec::new();
                for stream in table.stream_by_id.values_mut() {
                    if stream.needs_reset_announcement
                        && !stream.has_announced_reset_on_current_link
                    {
                        stream.has_announced_reset_on_current_link = true;
                        let reset_frame = ForwardControlFrame::ResetStream {
                            stream_id: stream.stream_id,
                        };
                        announcement_frames.push(reset_frame);
                    }
                    if stream.open_state == StreamOpenState::Open
                        && stream.outgoing.has_seen_end_of_input
                        && !stream.outgoing.has_announced_end_on_current_link
                        && stream.outgoing.sent_byte_count == stream.outgoing.read_byte_count
                    {
                        stream.outgoing.has_announced_end_on_current_link = true;
                        let end_frame = ForwardControlFrame::EndStreamDirection {
                            stream_id: stream.stream_id,
                            sent_byte_count: stream.outgoing.read_byte_count,
                        };
                        announcement_frames.push(end_frame);

                        announced_end_stream_ids.push(stream.stream_id);
                    }
                }
                table.pending_control_frames.extend(announcement_frames);
                for announced_stream_id in announced_end_stream_ids {
                    if forget_completed_stream_locked(&mut table, announced_stream_id) {
                        has_forgotten_completed_stream = true;
                    }
                }
                if let Some(control_frame) = table.pending_control_frames.pop_front() {
                    let open_call_delivery = match &control_frame {
                        ForwardControlFrame::OpenCallStream { stream_id, .. } => {
                            table.control_frame_in_write = Some(ControlFrameInWrite::OpenCall {
                                stream_id: *stream_id,
                            });
                            table
                                .stream_by_id
                                .get(stream_id)
                                .and_then(|stream| stream.call_delivery.clone())
                        }
                        _ => {
                            table.control_frame_in_write = Some(ControlFrameInWrite::Other);
                            None
                        }
                    };
                    let is_control_queue_empty_after_pop = table.pending_control_frames.is_empty();
                    break LinkWriterStep::Control {
                        control_frame,
                        open_call_delivery,
                        is_control_queue_empty_after_pop,
                    };
                }
                let data_step = take_next_data_chunk_locked(&mut table);
                if let Some(data_step) = data_step {
                    break data_step;
                }
                table = shared_table
                    .link_writer_condvar
                    .wait(table)
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
            }
        };
        if has_forgotten_completed_stream {
            shared_table.notify_engine_waiters();
        }
        match writer_step {
            LinkWriterStep::Control {
                control_frame,
                open_call_delivery,
                is_control_queue_empty_after_pop,
            } => {
                let reset_stream_id = match &control_frame {
                    ForwardControlFrame::ResetStream { stream_id } => Some(*stream_id),
                    _ => None,
                };
                if let Err(send_error) = frame_writer.send(&control_frame) {
                    {
                        let mut table = lock_stream_table(&shared_table);
                        table.control_frame_in_write = None;
                    }
                    end_failed_link(&shared_table, generation, &send_error);
                    return;
                }
                {
                    let mut table = lock_stream_table(&shared_table);
                    table.control_frame_in_write = None;
                    if let Some(call_delivery) = &open_call_delivery {
                        call_delivery.mark_sent();
                    }
                }
                shared_table.notify_engine_waiters();
                if reset_stream_id.is_none() && is_control_queue_empty_after_pop {
                    shared_table.notify_engine_waiters();
                }
                if let Some(reset_stream_id) = reset_stream_id {
                    let mut table = lock_stream_table(&shared_table);
                    if table.link_generation == generation {
                        forget_stream_locked(&mut table, reset_stream_id);
                    }
                    drop(table);
                    shared_table.notify_engine_waiters();
                }
            }
            LinkWriterStep::Data {
                stream_id,
                chunk_bytes,
                sent_byte_count_before_chunk,
            } => {
                let frame_head = build_forward_data_frame_head(stream_id);
                if let Err(send_error) =
                    frame_writer.send_binary_with_head(&frame_head, &chunk_bytes)
                {
                    end_failed_link(&shared_table, generation, &send_error);
                    return;
                }

                let mut table = lock_stream_table(&shared_table);
                if table.link_generation == generation {
                    if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                        stream.outgoing.sent_byte_count = stream
                            .outgoing
                            .sent_byte_count
                            .max(sent_byte_count_before_chunk + chunk_bytes.len() as u64);
                        table.last_data_stream_id = stream_id;
                    }
                }
                drop(table);
            }
        }
    }
}

/// Copy the bytes of `byte_range` out of `queued_bytes`, one slice at a time.
/// `b"abcdef"` with `1..4` gives `b"bcd"`.
///
/// # Panics
/// When `byte_range` ends past the end of `queued_bytes`.
fn copy_byte_range(queued_bytes: &VecDeque<u8>, byte_range: Range<usize>) -> Vec<u8> {
    let (front_bytes, back_bytes) = queued_bytes.as_slices();
    let front_byte_count = front_bytes.len();
    let front_range = byte_range.start.min(front_byte_count)..byte_range.end.min(front_byte_count);
    let back_range = byte_range.start.saturating_sub(front_byte_count)
        ..byte_range.end.saturating_sub(front_byte_count);
    [&front_bytes[front_range], &back_bytes[back_range]].concat()
}

/// Copy the next data chunk out of the kept bytes, round-robin across the
/// foreground streams that have bytes to send, or, while none has, across the
/// background ones. A stream that this side opened sends behind its open frame,
/// before the peer's answer: the peer queues the bytes until its own end
/// connects, and ignores the bytes of a stream that it refused.
fn take_next_data_chunk_locked(table: &mut StreamTable) -> Option<LinkWriterStep> {
    let sendable_streams: Vec<(u32, StreamUrgency)> = table
        .stream_by_id
        .values()
        .filter(|stream| {
            stream.open_state != StreamOpenState::Connecting
                && !stream.needs_reset_announcement
                && stream.outgoing.sent_byte_count < stream.outgoing.read_byte_count
        })
        .map(|stream| (stream.stream_id, stream.stream_urgency))
        .collect();
    let has_foreground_stream = sendable_streams
        .iter()
        .any(|(_, stream_urgency)| *stream_urgency == StreamUrgency::Foreground);
    let sent_urgency = if has_foreground_stream {
        StreamUrgency::Foreground
    } else {
        StreamUrgency::Background
    };
    let stream_ids: Vec<u32> = sendable_streams
        .into_iter()
        .filter(|(_, stream_urgency)| *stream_urgency == sent_urgency)
        .map(|(stream_id, _)| stream_id)
        .collect();
    if stream_ids.is_empty() {
        return None;
    }
    let start_index = stream_ids
        .iter()
        .position(|stream_id| *stream_id > table.last_data_stream_id)
        .unwrap_or(0);
    let stream_id = stream_ids[start_index];
    let stream = table.stream_by_id.get_mut(&stream_id)?;
    let sent_offset =
        (stream.outgoing.sent_byte_count - stream.outgoing.granted_byte_count) as usize;
    let available_byte_count = stream.outgoing.kept_bytes.len() - sent_offset;
    let chunk_byte_count = available_byte_count.min(MAX_FORWARD_DATA_BYTE_COUNT);
    let chunk_bytes = copy_byte_range(
        &stream.outgoing.kept_bytes,
        sent_offset..sent_offset + chunk_byte_count,
    );
    let sent_byte_count_before_chunk = stream.outgoing.sent_byte_count;
    Some(LinkWriterStep::Data {
        stream_id,
        chunk_bytes,
        sent_byte_count_before_chunk,
    })
}

enum ControlApplyOutcome {
    Applied,
    ProtocolViolation,
    GoodbyeReceived,
}

/// Apply one register, list or close ask from the peer: the installed
/// handler answers it with no stream-table lock held, then, under one
/// lock, the engine's held records follow the answer and the answer frame
/// queues. A `Registered` answer holds the record even when the link
/// ended meanwhile: the record stands on the router, and the viewer's
/// reconcile after its return ends it. A router role answers; the viewer
/// role refuses the frame as a protocol violation. Without a handler the
/// ask is refused in its own kind.
fn apply_forward_control_ask(
    shared_table: &SharedStreamTable,
    generation: u64,
    ask: ForwardControlAskRequest,
    request_id: u64,
) -> ControlApplyOutcome {
    let registration = match &ask {
        ForwardControlAskRequest::Register {
            direction,
            connect_end,
            ..
        } => Some(PendingRegistration {
            direction: *direction,
            connect_end: connect_end.clone(),
        }),
        ForwardControlAskRequest::List | ForwardControlAskRequest::Close(_) => None,
    };
    let handler = {
        let mut table = lock_stream_table(shared_table);
        if !is_link_generation_live_locked(&table, generation) {
            return ControlApplyOutcome::Applied;
        }
        if matches!(table.role, ForwardStreamRole::Viewer) {
            return ControlApplyOutcome::ProtocolViolation;
        }
        if registration.is_some() {
            table.running_registration_count += 1;
        }
        table.forward_control_handler.clone()
    };
    let engine = ForwardStreamEngine {
        shared_table: Arc::clone(shared_table),
    };
    let answer = match handler {
        Some(handler) => handler(&engine, ask),
        None => match ask {
            ForwardControlAskRequest::Register { .. } => {
                ForwardControlAnswer::RegisterRefused(ForwardRegisterRefusal::EndKindNotSupported)
            }
            ForwardControlAskRequest::List => ForwardControlAnswer::Listed(Vec::new()),
            ForwardControlAskRequest::Close(_) => ForwardControlAnswer::Closed(Vec::new()),
        },
    };
    let mut table = lock_stream_table(shared_table);
    let mut answer = answer;
    if registration.is_some() {
        table.running_registration_count -= 1;
        if let ForwardControlAnswer::Registered { forward_id, .. } = &answer {
            if table
                .ended_forward_ids_during_registration
                .contains(forward_id)
            {
                answer = ForwardControlAnswer::RegisterRefused(
                    ForwardRegisterRefusal::RecordEndedDuringRegistration,
                );
            }
        }
        if table.running_registration_count == 0 {
            table.ended_forward_ids_during_registration.clear();
        }
    }
    match (&answer, registration) {
        (ForwardControlAnswer::Registered { forward_id, .. }, Some(registration)) => {
            let held_forward = HeldForward::from_role_and_direction(
                table.role,
                registration.direction,
                registration.connect_end,
            );
            table.held_forward_by_id.insert(*forward_id, held_forward);
            table.change_count += 1;
        }
        (ForwardControlAnswer::Closed(closed_forward_ids), _) => {
            for closed_forward_id in closed_forward_ids {
                table.held_forward_by_id.remove(closed_forward_id);
            }
            table.change_count += 1;
        }
        _ => {}
    }
    let answer_frame = match answer {
        ForwardControlAnswer::Registered {
            forward_id,
            bound_listen_end,
        } => ForwardControlFrame::ForwardRegistered {
            registration_id: request_id,
            forward_id,
            bound_listen_end,
        },
        ForwardControlAnswer::RegisterRefused(refusal) => {
            ForwardControlFrame::ForwardRegisterRefused {
                registration_id: request_id,
                refusal,
            }
        }
        ForwardControlAnswer::Listed(forward_rows) => ForwardControlFrame::ForwardList {
            request_id,
            forward_rows,
        },
        ForwardControlAnswer::Closed(closed_forward_ids) => ForwardControlFrame::ForwardClosed {
            request_id,
            closed_forward_ids,
        },
    };
    if is_link_generation_live_locked(&table, generation) && !table.is_closed {
        enqueue_control_frame_locked(&mut table, answer_frame);
    }
    drop(table);
    shared_table.notify_link_writer();
    shared_table.notify_engine_waiters();
    ControlApplyOutcome::Applied
}

/// Apply one register, list or close answer from the peer: the engine's
/// held records follow it, then it lands in the outcomes a
/// `wait_for_control_answer` caller reads. A `Registered` answer holds
/// the record its register ask named, and a `Closed` answer stops
/// holding each record it names.
fn apply_forward_control_answer(
    shared_table: &SharedStreamTable,
    generation: u64,
    request_id: u64,
    answer: ForwardControlAnswer,
) -> ControlApplyOutcome {
    let mut table = lock_stream_table(shared_table);
    if !is_link_generation_live_locked(&table, generation) {
        return ControlApplyOutcome::Applied;
    }
    if matches!(table.role, ForwardStreamRole::Router) {
        return ControlApplyOutcome::ProtocolViolation;
    }
    let registration = table.pending_registration_by_id.remove(&request_id);
    match (&answer, registration) {
        (ForwardControlAnswer::Registered { forward_id, .. }, Some(registration)) => {
            let held_forward = HeldForward::from_role_and_direction(
                table.role,
                registration.direction,
                registration.connect_end,
            );
            table.held_forward_by_id.insert(*forward_id, held_forward);
            table.change_count += 1;
        }
        (ForwardControlAnswer::Closed(closed_forward_ids), _) => {
            for closed_forward_id in closed_forward_ids {
                table.held_forward_by_id.remove(closed_forward_id);
            }
            table.change_count += 1;
        }
        _ => {}
    }
    table.control_ask_outcomes.insert(request_id, answer);
    drop(table);
    shared_table.notify_engine_waiters();
    ControlApplyOutcome::Applied
}

fn run_link_reader(
    shared_table: SharedStreamTable,
    generation: u64,
    mut frame_reader: FrameReader,
) {
    loop {
        match frame_reader.recv_message_or_binary::<ForwardControlFrame>() {
            Ok(ReceivedFrame::Message(control_frame)) => {
                match apply_control_frame(&shared_table, generation, control_frame) {
                    ControlApplyOutcome::Applied => {}
                    ControlApplyOutcome::ProtocolViolation => {
                        end_link(
                            &shared_table,
                            generation,
                            ForwardLinkEndReason::ProtocolViolation,
                        );
                        return;
                    }
                    ControlApplyOutcome::GoodbyeReceived => {
                        end_link(&shared_table, generation, ForwardLinkEndReason::Goodbye);
                        return;
                    }
                }
            }
            Ok(ReceivedFrame::Binary(frame_payload)) => {
                if frame_payload.is_empty() {
                    continue;
                }
                match decode_forward_data_frame(frame_payload) {
                    Ok(data_frame) => {
                        if !apply_data_frame(&shared_table, generation, &data_frame) {
                            end_link(
                                &shared_table,
                                generation,
                                ForwardLinkEndReason::ProtocolViolation,
                            );
                            return;
                        }
                    }
                    Err(_) => {
                        end_link(
                            &shared_table,
                            generation,
                            ForwardLinkEndReason::ProtocolViolation,
                        );
                        return;
                    }
                }
            }
            Err(receive_error) => {
                end_failed_link(&shared_table, generation, &receive_error);
                return;
            }
        }
    }
}

/// Whether a side of `role` opened `stream_id`: the viewer opens odd
/// identifiers, the router even ones.
fn is_stream_opened_by_role(role: ForwardStreamRole, stream_id: u32) -> bool {
    match role {
        ForwardStreamRole::Viewer => !stream_id.is_multiple_of(2),
        ForwardStreamRole::Router => stream_id.is_multiple_of(2),
    }
}

/// Whether `generation` is the live link generation of the table.
fn is_link_generation_live_locked(table: &StreamTable, generation: u64) -> bool {
    table.link_state == LinkState::Live(generation)
}

/// Whether `stream_id` names a stream this connection opened before and
/// no longer holds, opened by either side: a nonzero identifier at or
/// below the highest identifier its parity's side opened, with no stream
/// in the table under it. Odd identifiers are the viewer's, even ones the
/// router's.
///
/// Example — the viewer opened and reset stream `1`, and the router's
/// data frame for `1` was already on the link: the frame names a closed
/// stream and is dropped.
fn is_closed_stream_id_locked(table: &StreamTable, stream_id: u32) -> bool {
    let highest_open_stream_id = if stream_id.is_multiple_of(2) {
        table.highest_router_open_stream_id
    } else {
        table.highest_viewer_open_stream_id
    };
    stream_id != 0
        && stream_id <= highest_open_stream_id
        && !table.stream_by_id.contains_key(&stream_id)
}

fn apply_data_frame(
    shared_table: &SharedStreamTable,
    generation: u64,
    data_frame: &ForwardDataFrame,
) -> bool {
    let mut table = lock_stream_table(shared_table);
    if !is_link_generation_live_locked(&table, generation) {
        return true;
    }
    let Some(stream) = table.stream_by_id.get_mut(&data_frame.get_stream_id()) else {
        return is_closed_stream_id_locked(&table, data_frame.get_stream_id());
    };
    let queued_byte_count = stream.incoming.queued_bytes.len() + data_frame.get_data_bytes().len();
    if queued_byte_count as u64 > STREAM_RECEIVE_WINDOW_BYTE_COUNT {
        return false;
    }

    stream
        .incoming
        .queued_bytes
        .extend(data_frame.get_data_bytes());
    let writer_condvar = stream.writer_condvar.clone();
    drop(table);
    writer_condvar.notify_all();
    true
}

fn apply_control_frame(
    shared_table: &SharedStreamTable,
    generation: u64,
    control_frame: ForwardControlFrame,
) -> ControlApplyOutcome {
    match control_frame {
        ForwardControlFrame::OpenStream {
            stream_id,
            forward_id,
        } => {
            let should_spawn_connect_worker = {
                let mut table = lock_stream_table(shared_table);
                let is_peer_stream_id = !is_stream_opened_by_role(table.role, stream_id);
                if !is_link_generation_live_locked(&table, generation) {
                    return ControlApplyOutcome::Applied;
                }
                let highest_peer_open_stream_id = match stream_id % 2 {
                    1 => table.highest_viewer_open_stream_id,
                    _ => table.highest_router_open_stream_id,
                };
                if !is_peer_stream_id
                    || stream_id <= highest_peer_open_stream_id
                    || table.stream_by_id.contains_key(&stream_id)
                {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                match stream_id % 2 {
                    1 => table.highest_viewer_open_stream_id = stream_id,
                    _ => table.highest_router_open_stream_id = stream_id,
                }
                let connect_end_or_refusal = if table.stream_service.is_file_service() {
                    Err(StreamRefusal::UnknownForward)
                } else if table.stream_by_id.len() >= MAX_STREAM_COUNT_PER_CONNECTION {
                    Err(StreamRefusal::StreamLimitReached)
                } else {
                    match table.held_forward_by_id.get(&forward_id) {
                        Some(HeldForward::Connects { connect_end }) => Ok(connect_end.clone()),
                        Some(HeldForward::Listens) | None => Err(StreamRefusal::UnknownForward),
                    }
                };
                let connect_end = match connect_end_or_refusal {
                    Ok(connect_end) => connect_end,
                    Err(stream_refusal) => {
                        enqueue_control_frame_locked(
                            &mut table,
                            ForwardControlFrame::StreamRefused {
                                stream_id,
                                stream_refusal,
                            },
                        );
                        drop(table);
                        shared_table.notify_link_writer();
                        return ControlApplyOutcome::Applied;
                    }
                };
                let mut stream = StreamEntry::new(stream_id, StreamOpenState::Connecting);
                stream.forward_id = forward_id;
                stream.connect_end = Some(connect_end);
                table.stream_by_id.insert(stream_id, stream);
                queue_stream_connect_locked(&mut table, stream_id)
            };
            if should_spawn_connect_worker {
                start_counted_connect_worker(shared_table);
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::OpenWatchStream { stream_id } => {
            let should_spawn_connect_worker = {
                let mut table = lock_stream_table(shared_table);
                let is_peer_stream_id = !is_stream_opened_by_role(table.role, stream_id);
                if !is_link_generation_live_locked(&table, generation) {
                    return ControlApplyOutcome::Applied;
                }
                if matches!(table.role, ForwardStreamRole::Viewer) {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                let highest_peer_open_stream_id = match stream_id % 2 {
                    1 => table.highest_viewer_open_stream_id,
                    _ => table.highest_router_open_stream_id,
                };
                if !is_peer_stream_id
                    || stream_id <= highest_peer_open_stream_id
                    || table.stream_by_id.contains_key(&stream_id)
                {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                match stream_id % 2 {
                    1 => table.highest_viewer_open_stream_id = stream_id,
                    _ => table.highest_router_open_stream_id = stream_id,
                }
                let refusal = if matches!(table.stream_service, StreamService::ForwardEnds(_)) {
                    Some(StreamRefusal::UnknownForward)
                } else if table.stream_by_id.len() >= MAX_STREAM_COUNT_PER_CONNECTION {
                    Some(StreamRefusal::StreamLimitReached)
                } else if table
                    .stream_by_id
                    .values()
                    .any(|stream| stream.is_watch_stream)
                {
                    Some(StreamRefusal::WatchStreamStands)
                } else {
                    None
                };
                if let Some(stream_refusal) = refusal {
                    enqueue_control_frame_locked(
                        &mut table,
                        ForwardControlFrame::StreamRefused {
                            stream_id,
                            stream_refusal,
                        },
                    );
                    drop(table);
                    shared_table.notify_link_writer();
                    return ControlApplyOutcome::Applied;
                }
                let mut stream = StreamEntry::new(stream_id, StreamOpenState::Connecting);
                stream.is_watch_stream = true;
                table.stream_by_id.insert(stream_id, stream);
                queue_stream_connect_locked(&mut table, stream_id)
            };
            if should_spawn_connect_worker {
                start_counted_connect_worker(shared_table);
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::OpenCallStream {
            stream_id,
            stream_urgency,
            call,
        } => {
            let should_spawn_connect_worker = {
                let mut table = lock_stream_table(shared_table);
                let is_peer_stream_id = !is_stream_opened_by_role(table.role, stream_id);
                if !is_link_generation_live_locked(&table, generation) {
                    return ControlApplyOutcome::Applied;
                }
                if matches!(table.role, ForwardStreamRole::Viewer) {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                let highest_peer_open_stream_id = match stream_id % 2 {
                    1 => table.highest_viewer_open_stream_id,
                    _ => table.highest_router_open_stream_id,
                };
                if !is_peer_stream_id
                    || stream_id <= highest_peer_open_stream_id
                    || table.stream_by_id.contains_key(&stream_id)
                {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                match stream_id % 2 {
                    1 => table.highest_viewer_open_stream_id = stream_id,
                    _ => table.highest_router_open_stream_id = stream_id,
                }
                let refusal = if matches!(table.stream_service, StreamService::ForwardEnds(_)) {
                    Some(StreamRefusal::UnknownForward)
                } else if table.stream_by_id.len() >= MAX_STREAM_COUNT_PER_CONNECTION {
                    Some(StreamRefusal::StreamLimitReached)
                } else if table
                    .stream_by_id
                    .values()
                    .filter(|stream| {
                        !stream.outgoing.has_seen_end_of_input && !stream.is_watch_stream
                    })
                    .count()
                    >= crate::file_service::MAX_RUNNING_CALL_COUNT as usize
                {
                    Some(StreamRefusal::TooManyRunningCalls)
                } else {
                    None
                };
                if let Some(stream_refusal) = refusal {
                    enqueue_control_frame_locked(
                        &mut table,
                        ForwardControlFrame::StreamRefused {
                            stream_id,
                            stream_refusal,
                        },
                    );
                    drop(table);
                    shared_table.notify_link_writer();
                    return ControlApplyOutcome::Applied;
                }
                let mut stream = StreamEntry::new(stream_id, StreamOpenState::Connecting);
                stream.stream_urgency = stream_urgency;
                stream.call = Some(call);
                table.stream_by_id.insert(stream_id, stream);
                queue_stream_connect_locked(&mut table, stream_id)
            };
            if should_spawn_connect_worker {
                start_counted_connect_worker(shared_table);
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::RaiseStreamUrgency { stream_id } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            if matches!(table.role, ForwardStreamRole::Viewer)
                || is_stream_opened_by_role(table.role, stream_id)
            {
                return ControlApplyOutcome::ProtocolViolation;
            }
            let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                return ControlApplyOutcome::Applied;
            };
            stream.stream_urgency = StreamUrgency::Foreground;
            drop(table);
            shared_table.notify_link_writer();
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::StreamOpened { stream_id } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            let open_state = table
                .stream_by_id
                .get(&stream_id)
                .map(|stream| stream.open_state);
            match open_state {
                None => {
                    if is_closed_stream_id_locked(&table, stream_id) {
                        ControlApplyOutcome::Applied
                    } else {
                        ControlApplyOutcome::ProtocolViolation
                    }
                }
                Some(StreamOpenState::PendingOpen) => {
                    if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                        stream.open_state = StreamOpenState::Open;
                    }
                    drop(table);
                    shared_table.notify_engine_waiters();
                    shared_table.notify_link_writer();
                    ControlApplyOutcome::Applied
                }
                Some(_) => ControlApplyOutcome::ProtocolViolation,
            }
        }
        ForwardControlFrame::StreamRefused {
            stream_id,
            stream_refusal,
        } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            let open_state = table
                .stream_by_id
                .get(&stream_id)
                .map(|stream| stream.open_state);
            match open_state {
                None => {
                    if is_closed_stream_id_locked(&table, stream_id) {
                        ControlApplyOutcome::Applied
                    } else {
                        ControlApplyOutcome::ProtocolViolation
                    }
                }
                Some(StreamOpenState::PendingOpen) => {
                    let call_delivery = table
                        .stream_by_id
                        .get(&stream_id)
                        .and_then(|stream| stream.call_delivery.as_ref());
                    if let Some(call_delivery) = call_delivery {
                        call_delivery.set_state(CallDeliveryState::Refused(stream_refusal));
                    }
                    forget_stream_locked(&mut table, stream_id);
                    drop(table);
                    shared_table.notify_engine_waiters();
                    shared_table.notify_link_writer();
                    ControlApplyOutcome::Applied
                }
                Some(_) => ControlApplyOutcome::ProtocolViolation,
            }
        }
        ForwardControlFrame::GrantWindow {
            stream_id,
            written_byte_count,
        } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                return if is_closed_stream_id_locked(&table, stream_id) {
                    ControlApplyOutcome::Applied
                } else {
                    ControlApplyOutcome::ProtocolViolation
                };
            };
            if written_byte_count < stream.outgoing.granted_byte_count
                || written_byte_count > stream.outgoing.read_byte_count
            {
                return ControlApplyOutcome::ProtocolViolation;
            }

            let granted_delta = (written_byte_count - stream.outgoing.granted_byte_count) as usize;
            stream.outgoing.kept_bytes.drain(..granted_delta);
            stream.outgoing.granted_byte_count = written_byte_count;
            if written_byte_count > stream.outgoing.sent_byte_count {
                stream.outgoing.sent_byte_count = written_byte_count;
            }
            let reader_condvar = stream.reader_condvar.clone();
            let is_completed = forget_completed_stream_locked(&mut table, stream_id);
            drop(table);
            reader_condvar.notify_all();
            shared_table.notify_link_writer();
            if is_completed {
                shared_table.notify_engine_waiters();
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::EndStreamDirection {
            stream_id,
            sent_byte_count,
        } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                return if is_closed_stream_id_locked(&table, stream_id) {
                    ControlApplyOutcome::Applied
                } else {
                    ControlApplyOutcome::ProtocolViolation
                };
            };
            if sent_byte_count < stream.incoming.written_byte_count {
                return ControlApplyOutcome::ProtocolViolation;
            }
            match stream.incoming.peer_end_byte_count {
                Some(known_end_byte_count) if known_end_byte_count != sent_byte_count => {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                Some(_) => {}
                None => {
                    stream.incoming.peer_end_byte_count = Some(sent_byte_count);
                }
            }
            let writer_condvar = stream.writer_condvar.clone();
            let is_completed = forget_completed_stream_locked(&mut table, stream_id);
            drop(table);
            writer_condvar.notify_all();
            if is_completed {
                shared_table.notify_engine_waiters();
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::ResetStream { stream_id } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            let open_state = table
                .stream_by_id
                .get(&stream_id)
                .map(|stream| stream.open_state);
            match open_state {
                None => {
                    if is_closed_stream_id_locked(&table, stream_id) {
                        ControlApplyOutcome::Applied
                    } else {
                        ControlApplyOutcome::ProtocolViolation
                    }
                }
                Some(_) => {
                    forget_stream_locked(&mut table, stream_id);
                    drop(table);
                    shared_table.notify_engine_waiters();
                    ControlApplyOutcome::Applied
                }
            }
        }
        ForwardControlFrame::RegisterForward {
            registration_id,
            direction,
            listen_end,
            connect_end,
        } => apply_forward_control_ask(
            shared_table,
            generation,
            ForwardControlAskRequest::Register {
                direction,
                listen_end,
                connect_end,
            },
            registration_id,
        ),
        ForwardControlFrame::ListForwards { request_id } => apply_forward_control_ask(
            shared_table,
            generation,
            ForwardControlAskRequest::List,
            request_id,
        ),
        ForwardControlFrame::CloseForward {
            request_id,
            forward_id,
        } => apply_forward_control_ask(
            shared_table,
            generation,
            ForwardControlAskRequest::Close(forward_id),
            request_id,
        ),
        ForwardControlFrame::ForwardRegistered {
            registration_id,
            forward_id,
            bound_listen_end,
        } => apply_forward_control_answer(
            shared_table,
            generation,
            registration_id,
            ForwardControlAnswer::Registered {
                forward_id,
                bound_listen_end,
            },
        ),
        ForwardControlFrame::ForwardRegisterRefused {
            registration_id,
            refusal,
        } => apply_forward_control_answer(
            shared_table,
            generation,
            registration_id,
            ForwardControlAnswer::RegisterRefused(refusal),
        ),
        ForwardControlFrame::ForwardList {
            request_id,
            forward_rows,
        } => apply_forward_control_answer(
            shared_table,
            generation,
            request_id,
            ForwardControlAnswer::Listed(forward_rows),
        ),
        ForwardControlFrame::ForwardClosed {
            request_id,
            closed_forward_ids,
        } => apply_forward_control_answer(
            shared_table,
            generation,
            request_id,
            ForwardControlAnswer::Closed(closed_forward_ids),
        ),
        ForwardControlFrame::ForwardRecordEnded { forward_id } => {
            let record_ended_handler = {
                let mut table = lock_stream_table(shared_table);
                if !is_link_generation_live_locked(&table, generation) {
                    return ControlApplyOutcome::Applied;
                }
                if matches!(table.role, ForwardStreamRole::Router) {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                if table.held_forward_by_id.remove(&forward_id).is_some() {
                    table.change_count += 1;
                }
                table.forward_record_ended_handler.clone()
            };
            shared_table.notify_engine_waiters();
            if let Some(record_ended_handler) = record_ended_handler {
                record_ended_handler(forward_id);
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::LinkProbe { probe_id } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            table
                .pending_control_frames
                .push_front(ForwardControlFrame::LinkProbeAnswer { probe_id });
            drop(table);
            shared_table.notify_link_writer();
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::LinkProbeAnswer { probe_id } => {
            let mut table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            let answered_probe = table
                .round_trip_probe
                .take_if(|(waiting_probe_id, _)| *waiting_probe_id == probe_id);
            if let Some((_, queued_at)) = answered_probe {
                table.round_trip_duration = queued_at.elapsed();
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::Goodbye => {
            let table = lock_stream_table(shared_table);
            if !is_link_generation_live_locked(&table, generation) {
                return ControlApplyOutcome::Applied;
            }
            if matches!(table.role, ForwardStreamRole::Viewer) {
                return ControlApplyOutcome::ProtocolViolation;
            }
            ControlApplyOutcome::GoodbyeReceived
        }
    }
}

#[cfg(test)]
mod tests;
