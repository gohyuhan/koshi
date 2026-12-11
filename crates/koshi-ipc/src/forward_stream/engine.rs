//! The stream engine: one engine serves a viewer or a router forward
//! connection. It owns the stream table under one mutex. No thread holds
//! the lock across a socket or link call.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::frame::{
    build_forward_data_frame_head, decode_forward_data_frame, ForwardConnectEnd,
    ForwardControlFrame, ForwardDataFrame, ForwardDirection, ForwardListenEnd,
    ForwardRegisterRefusal, StreamRefusal, FORWARD_KEEPALIVE_INTERVAL_DURATION,
    FORWARD_LINK_SILENCE_LIMIT_DURATION, MAX_FORWARD_DATA_BYTE_COUNT,
    MAX_STREAM_COUNT_PER_CONNECTION, STREAM_RECEIVE_WINDOW_BYTE_COUNT,
};
use super::stream_socket::{StreamSocket, StreamSocketCloser};
use crate::remote_wire::StreamResumeCount;
use crate::transport::{FrameReader, FrameWriter, ReceivedFrame, WorkProgress};

/// Which side of a forward connection the engine serves. Each side opens
/// the streams of the forward records it listens for, and connects the
/// streams the other side opens for the records it does not listen for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    /// A read error, a write error, or the silence limit: the link dropped
    /// and the streams stay for a return.
    Dropped,
    /// The viewer sent `Goodbye`: every stream ended on purpose.
    Goodbye,
    /// A frame broke the protocol: the connection ended.
    ProtocolViolation,
    /// This side closed the connection.
    Closed,
}

/// Why a resume could not be prepared from the peer's resume counts.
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
    /// Another admission claimed a newer link generation.
    Superseded,
    /// The connection is closed.
    Closed,
}

/// Connects the end of one stream on this machine: the plain function the
/// engine's connect workers run.
pub(super) type ConnectStreamEndFunction =
    fn(&ForwardConnectEnd) -> Result<StreamSocket, StreamRefusal>;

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

/// One stream in the table.
pub(super) struct StreamEntry {
    stream_id: u32,
    /// The forward record this stream belongs to.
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
    /// Woken when the peer grant opens window space for the reader.
    reader_condvar: Arc<Condvar>,
    /// Woken when bytes arrive for the writer.
    writer_condvar: Arc<Condvar>,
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
            needs_reset_announcement: false,
            has_announced_reset_on_current_link: false,
            reader_condvar: Arc::new(Condvar::new()),
            writer_condvar: Arc::new(Condvar::new()),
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
    pub(super) highest_viewer_open_stream_id: u32,
    pub(super) highest_router_open_stream_id: u32,
    last_data_stream_id: u32,
    is_closed: bool,
    role: ForwardStreamRole,
    next_viewer_stream_id: u64,
    next_router_stream_id: u64,
    pub(super) connect_queue: VecDeque<u32>,
    pub(super) running_connect_worker_count: usize,
    connect_stream_end: ConnectStreamEndFunction,
    /// Answers register, list and close asks from the peer.
    forward_control_handler: Option<ForwardControlHandler>,
    /// Runs when the router ends one forward record.
    forward_record_ended_handler: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Answers of register, list and close asks this side sent.
    control_ask_outcomes: HashMap<u64, ForwardControlAnswer>,
    next_control_request_id: u64,
    /// Whether the link writer holds a popped control frame it has not
    /// finished sending yet.
    is_writing_control_frame: bool,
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
    /// The register asks from the peer whose handler runs now.
    pub(super) running_registration_count: usize,
    /// The ids [`ForwardStreamEngine::end_held_forward`] ended while a
    /// register handler ran and this side did not hold them. A register
    /// answer that names one of them is refused with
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

/// Forget a stream whose both directions ended and whose kept bytes the
/// peer granted whole. Returns whether the stream left the table.
fn forget_completed_stream_locked(table: &mut StreamTable, stream_id: u32) -> bool {
    let is_completed = table.stream_by_id.get(&stream_id).is_some_and(|stream| {
        stream.open_state == StreamOpenState::Open
            && stream.outgoing.has_seen_end_of_input
            && stream.outgoing.has_announced_end_on_current_link
            && stream.outgoing.granted_byte_count == stream.outgoing.read_byte_count
            && stream
                .incoming
                .peer_end_byte_count
                .is_some_and(|peer_end_byte_count| {
                    stream.incoming.written_byte_count == peer_end_byte_count
                })
    });
    if is_completed {
        return forget_stream_locked(table, stream_id);
    }
    false
}

/// End the current link generation: clear the pending control frames
/// and the register asks waiting for answers, and raise the change
/// count. A generation that is not current changes nothing.
fn end_link_locked(
    table: &mut StreamTable,
    generation: u64,
    end_reason: ForwardLinkEndReason,
) -> bool {
    if table.link_generation != generation || matches!(table.link_state, LinkState::Closed) {
        return false;
    }
    table.link_state = LinkState::Down;
    table.link_end_reason = Some(end_reason);
    table.pending_control_frames.clear();
    table.pending_registration_by_id.clear();
    table.change_count += 1;
    true
}

fn end_link(shared_table: &SharedStreamTable, generation: u64, end_reason: ForwardLinkEndReason) {
    {
        let mut table = lock_stream_table(shared_table);
        let was_current_generation = end_link_locked(&mut table, generation, end_reason);
        if was_current_generation {
            fail_pending_opens_locked(&mut table);
        }
    }
    shared_table.notify_link_writer();
    shared_table.notify_engine_waiters();
}

/// Forget every stream whose open the peer has not answered: its socket
/// closes.
fn fail_pending_opens_locked(table: &mut StreamTable) {
    let pending_stream_ids: Vec<u32> = table
        .stream_by_id
        .values()
        .filter(|stream| stream.open_state == StreamOpenState::PendingOpen)
        .map(|stream| stream.stream_id)
        .collect();
    for pending_stream_id in pending_stream_ids {
        forget_stream_locked(table, pending_stream_id);
    }
}

impl ForwardStreamEngine {
    /// An engine with no link. `connect_stream_end` connects the end of
    /// each stream the peer opens, from a connect worker thread. The
    /// function pointer holds no engine.
    #[must_use]
    pub fn new(
        role: ForwardStreamRole,
        connect_stream_end: ConnectStreamEndFunction,
    ) -> ForwardStreamEngine {
        ForwardStreamEngine {
            shared_table: Arc::new(SharedStreamTableState {
                table: Mutex::new(StreamTable {
                    stream_by_id: BTreeMap::new(),
                    pending_control_frames: VecDeque::new(),
                    link_state: LinkState::NoLink,
                    link_generation: 0,
                    link_end_reason: None,
                    highest_viewer_open_stream_id: 0,
                    highest_router_open_stream_id: 0,
                    last_data_stream_id: 0,
                    is_closed: false,
                    role,
                    next_viewer_stream_id: 1,
                    next_router_stream_id: 2,
                    forward_control_handler: None,
                    forward_record_ended_handler: None,
                    control_ask_outcomes: HashMap::new(),
                    next_control_request_id: 1,
                    is_writing_control_frame: false,
                    held_forward_by_id: HashMap::new(),
                    pending_registration_by_id: HashMap::new(),
                    change_count: 0,
                    running_registration_count: 0,
                    ended_forward_ids_during_registration: HashSet::new(),
                    connect_queue: VecDeque::new(),
                    running_connect_worker_count: 0,
                    connect_stream_end,
                }),
                link_writer_condvar: Condvar::new(),
                engine_condvar: Condvar::new(),
            }),
        }
    }

    /// Whether `other` shares this engine's stream table.
    #[must_use]
    pub fn is_same_engine_as(&self, other: &ForwardStreamEngine) -> bool {
        Arc::ptr_eq(&self.shared_table, &other.shared_table)
    }

    /// Claim the next link generation for one admission. The claim ends
    /// the generation that stands: the pending control frames and
    /// register asks clear, the streams whose opens the peer has not
    /// answered end, and the link writer and engine waiters wake. Only the claimed generation
    /// prepares a resume and attaches.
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
            fail_pending_opens_locked(&mut table);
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
        mut frame_reader: FrameReader,
        frame_writer: FrameWriter,
    ) -> Option<u64> {
        let work_progress = WorkProgress::default();
        frame_reader.skip_keepalive_frames(&work_progress);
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

    /// How many streams the table holds.
    #[must_use]
    pub fn count_streams(&self) -> usize {
        lock_stream_table(&self.shared_table).stream_by_id.len()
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
        let (stream_id, reader_socket, writer_socket) = {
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
                && table.held_forward_by_id.get(&forward_id) == Some(&HeldForward::Listens);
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
            stream.forward_id = forward_id;
            table.stream_by_id.insert(stream_id, stream);
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::OpenStream {
                    stream_id,
                    forward_id,
                },
            );
            (stream_id, reader_socket, writer_socket)
        };
        self.shared_table.notify_link_writer();
        spawn_stream_socket_threads(&self.shared_table, stream_id, reader_socket, writer_socket);
        Ok(stream_id)
    }

    /// Hand a freshly connected socket to a connecting stream: the
    /// socket splits for its workers, the stream opens, the
    /// opened frame queues, and its socket threads start. A split failure
    /// refuses the stream with [`StreamRefusal::ConnectFailed`] and queues
    /// no opened frame. Returns whether the stream stood in the table as
    /// connecting.
    pub fn set_stream_socket(&self, stream_id: u32, socket: StreamSocket) -> bool {
        let split_result = socket.split_for_workers();
        let Some((reader_socket, writer_socket)) =
            store_stream_socket_split(&self.shared_table, stream_id, split_result)
        else {
            return false;
        };
        {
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
        }
        self.shared_table.notify_link_writer();
        spawn_stream_socket_threads(&self.shared_table, stream_id, reader_socket, writer_socket)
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
    /// refused. A record this side does not hold yet, while a register
    /// handler runs, is noted: the register answer that names it is
    /// refused and the record is never held.
    pub fn end_held_forward(&self, forward_id: u64) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.held_forward_by_id.remove(&forward_id).is_some() {
                table.change_count += 1;
            } else if table.running_registration_count > 0 {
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

    /// Take this side's resume counts for a claimed link generation, from
    /// one lock: for each stream, how many bytes this side wrote to its own
    /// socket and how many it received off the link. Every queued grant
    /// leaves the queue, and each stream's last granted count becomes its
    /// written count: the counts tell the peer what those grants told it.
    /// A grant queued after this call names a larger count. No stream
    /// waits on a socket write for its counts.
    ///
    /// Example — a stream wrote 70000 bytes, holds 2000 more in its queue,
    /// and a grant for 4096 waits in the queue: the call returns written
    /// 70000 and received 72000, and the grant for 4096 never goes out.
    ///
    /// # Errors
    /// [`PrepareResumeError::Superseded`] when another admission claimed a
    /// newer generation, and [`PrepareResumeError::Closed`] on a closed
    /// connection.
    pub fn take_stream_resume_counts(
        &self,
        claimed_generation: u64,
    ) -> Result<Vec<StreamResumeCount>, PrepareResumeError> {
        let mut table = lock_stream_table(&self.shared_table);
        if table.is_closed {
            return Err(PrepareResumeError::Closed);
        }
        if table.link_generation != claimed_generation {
            return Err(PrepareResumeError::Superseded);
        }
        table.pending_control_frames.retain(|queued_frame| {
            !matches!(queued_frame, ForwardControlFrame::GrantWindow { .. })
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
                }
            })
            .collect();
        Ok(stream_resume_counts)
    }

    /// Prepare a return from the peer's resume counts, for a claimed link
    /// generation. Each stream the peer still holds restarts its outgoing
    /// direction at the peer's written count and its sent count at the
    /// peer's received count; its incoming queue stands. Streams the peer
    /// no longer lists end. This side's own counts come from
    /// [`Self::take_stream_resume_counts`].
    ///
    /// # Errors
    /// [`PrepareResumeError::PeerCountOutOfRange`] for a count outside
    /// `[granted, peer written, peer received, read]`,
    /// [`PrepareResumeError::DuplicateStreamCount`] for a repeated stream,
    /// [`PrepareResumeError::Superseded`] when another admission claimed
    /// a newer generation, and [`PrepareResumeError::Closed`] on a closed
    /// connection.
    pub fn prepare_resume(
        &self,
        claimed_generation: u64,
        peer_stream_resume_counts: &[StreamResumeCount],
    ) -> Result<(), PrepareResumeError> {
        let mut peer_count_by_stream_id: HashMap<u32, StreamResumeCount> =
            HashMap::with_capacity(peer_stream_resume_counts.len());
        for peer_count in peer_stream_resume_counts {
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
        fail_pending_opens_locked(&mut table);
        let stream_ids: Vec<u32> = table.stream_by_id.keys().copied().collect();
        for stream_id in stream_ids {
            let Some(peer_count) = peer_count_by_stream_id.get(&stream_id).copied() else {
                forget_stream_locked(&mut table, stream_id);
                continue;
            };
            let Some(stream) = table.stream_by_id.get_mut(&stream_id) else {
                continue;
            };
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
        drop(table);
        self.shared_table.notify_engine_waiters();
        Ok(())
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
                || (table.pending_control_frames.is_empty() && !table.is_writing_control_frame)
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
            if table.is_closed {
                return;
            }
            table.is_closed = true;
            table.link_state = LinkState::Closed;
            table.link_end_reason = Some(ForwardLinkEndReason::Closed);
            table.held_forward_by_id.clear();
            table.pending_registration_by_id.clear();
            table.forward_control_handler = None;
            table.forward_record_ended_handler = None;
            table.change_count += 1;
            let stream_ids: Vec<u32> = table.stream_by_id.keys().copied().collect();
            for stream_id in stream_ids {
                forget_stream_locked(&mut table, stream_id);
            }
        }
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
    }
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
        let (stream_id, connect_end, connect_stream_end) = {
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
                let connecting_connect_end =
                    table
                        .stream_by_id
                        .get(&queued_stream_id)
                        .and_then(|stream| {
                            if stream.open_state == StreamOpenState::Connecting {
                                stream.connect_end.clone()
                            } else {
                                None
                            }
                        });
                if let Some(connect_end) = connecting_connect_end {
                    let connect_stream_end = table.connect_stream_end;
                    break (queued_stream_id, connect_end, connect_stream_end);
                }
            }
        };
        let engine = ForwardStreamEngine {
            shared_table: Arc::clone(&shared_table),
        };
        match connect_stream_end(&connect_end) {
            Ok(socket) => {
                engine.set_stream_socket(stream_id, socket);
            }
            Err(stream_refusal) => {
                engine.refuse_stream(stream_id, stream_refusal);
            }
        }
    }
}

/// Start the reader and writer threads of one stream's split socket. A
/// thread that does not start marks the stream for a reset announcement.
fn spawn_stream_socket_threads(
    shared_table: &SharedStreamTable,
    stream_id: u32,
    reader_socket: StreamSocket,
    writer_socket: StreamSocket,
) -> bool {
    let reader_shared_table = Arc::clone(shared_table);
    let reader_spawned = std::thread::Builder::new()
        .name("koshi-forward-stream-reader".to_string())
        .spawn(move || run_stream_reader(reader_shared_table, stream_id, reader_socket))
        .is_ok();
    let writer_shared_table = Arc::clone(shared_table);
    let writer_spawned = std::thread::Builder::new()
        .name("koshi-forward-stream-writer".to_string())
        .spawn(move || run_stream_writer(writer_shared_table, stream_id, writer_socket))
        .is_ok();
    if reader_spawned && writer_spawned {
        return true;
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
fn run_stream_reader(shared_table: SharedStreamTable, stream_id: u32, mut socket: StreamSocket) {
    let mut read_buffer = vec![0u8; MAX_FORWARD_DATA_BYTE_COUNT];
    loop {
        let read_limit_byte_count = {
            let mut table = lock_stream_table(&shared_table);
            loop {
                let Some(stream) = table.stream_by_id.get(&stream_id) else {
                    return;
                };
                if table.is_closed || stream.needs_reset_announcement {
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
        match socket.read(&mut read_buffer[..read_limit_byte_count]) {
            Ok(0) => {
                let mut table = lock_stream_table(&shared_table);
                if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                    stream.outgoing.has_seen_end_of_input = true;
                }
                let is_completed = forget_completed_stream_locked(&mut table, stream_id);
                drop(table);
                shared_table.notify_link_writer();
                if is_completed {
                    shared_table.notify_engine_waiters();
                }
                return;
            }
            Ok(read_byte_count) => {
                let mut table = lock_stream_table(&shared_table);
                if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                    if !stream.needs_reset_announcement {
                        stream
                            .outgoing
                            .kept_bytes
                            .extend(&read_buffer[..read_byte_count]);
                        stream.outgoing.read_byte_count += read_byte_count as u64;
                    }
                }
                drop(table);
                shared_table.notify_link_writer();
            }
            Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                let mut table = lock_stream_table(&shared_table);
                let writer_condvar = table.stream_by_id.get_mut(&stream_id).map(|stream| {
                    stream.needs_reset_announcement = true;
                    stream.writer_condvar.clone()
                });
                drop(table);
                shared_table.notify_link_writer();
                if let Some(writer_condvar) = writer_condvar {
                    writer_condvar.notify_all();
                }
                return;
            }
        }
    }
}

/// Write one stream's incoming queue to its socket, grant as it drains,
/// and shut the write half down at the peer end count.
fn run_stream_writer(shared_table: SharedStreamTable, stream_id: u32, mut socket: StreamSocket) {
    enum WriterStep {
        Write(Vec<u8>),
        ShutDownWrite,
    }
    loop {
        let writer_step = {
            let mut table = lock_stream_table(&shared_table);
            loop {
                if table.is_closed {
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
                    stream.incoming.has_delivered_end = true;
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
                let chunk_bytes: Vec<u8> = stream
                    .incoming
                    .queued_bytes
                    .iter()
                    .take(chunk_byte_count)
                    .copied()
                    .collect();
                break WriterStep::Write(chunk_bytes);
            }
        };
        match writer_step {
            WriterStep::ShutDownWrite => {
                let _ = socket.shutdown_write();
                let mut table = lock_stream_table(&shared_table);
                let is_completed = forget_completed_stream_locked(&mut table, stream_id);
                drop(table);
                if is_completed {
                    shared_table.notify_engine_waiters();
                }
            }
            WriterStep::Write(chunk_bytes) => match socket.write(&chunk_bytes) {
                Ok(0) => {
                    let mut table = lock_stream_table(&shared_table);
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
                    return;
                }
                Ok(written_byte_count) => {
                    let mut table = lock_stream_table(&shared_table);
                    let mut did_enqueue_grant = false;
                    let mut writer_condvar: Option<Arc<Condvar>> = None;
                    if let Some(stream) = table.stream_by_id.get_mut(&stream_id) {
                        writer_condvar = Some(stream.writer_condvar.clone());
                        stream.incoming.queued_bytes.drain(..written_byte_count);
                        stream.incoming.written_byte_count += written_byte_count as u64;
                        if stream.incoming.written_byte_count
                            > stream.incoming.last_granted_byte_count
                            && (stream.incoming.queued_bytes.is_empty()
                                || stream.incoming.written_byte_count
                                    - stream.incoming.last_granted_byte_count
                                    >= 64 * 1024)
                        {
                            stream.incoming.last_granted_byte_count =
                                stream.incoming.written_byte_count;
                            did_enqueue_grant = true;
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
                    if did_enqueue_grant {
                        shared_table.notify_link_writer();
                    }
                    if is_completed {
                        shared_table.notify_engine_waiters();
                    }
                }
                Err(write_error) if write_error.kind() == io::ErrorKind::Interrupted => {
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
                Err(_) => {
                    let mut table = lock_stream_table(&shared_table);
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
                    return;
                }
            },
        }
    }
}

/// What the link writer sends next.
enum LinkWriterStep {
    Control {
        control_frame: ForwardControlFrame,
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
        let mut did_forget_completed_stream = false;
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
                        did_forget_completed_stream = true;
                    }
                }
                if let Some(control_frame) = table.pending_control_frames.pop_front() {
                    table.is_writing_control_frame = true;
                    let is_control_queue_empty_after_pop = table.pending_control_frames.is_empty();
                    break LinkWriterStep::Control {
                        control_frame,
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
        if did_forget_completed_stream {
            shared_table.notify_engine_waiters();
        }
        match writer_step {
            LinkWriterStep::Control {
                control_frame,
                is_control_queue_empty_after_pop,
            } => {
                let reset_stream_id = match &control_frame {
                    ForwardControlFrame::ResetStream { stream_id } => Some(*stream_id),
                    _ => None,
                };
                if frame_writer.send(&control_frame).is_err() {
                    {
                        let mut table = lock_stream_table(&shared_table);
                        table.is_writing_control_frame = false;
                    }
                    end_link(&shared_table, generation, ForwardLinkEndReason::Dropped);
                    return;
                }
                {
                    let mut table = lock_stream_table(&shared_table);
                    table.is_writing_control_frame = false;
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
                if frame_writer
                    .send_binary_with_head(&frame_head, &chunk_bytes)
                    .is_err()
                {
                    end_link(&shared_table, generation, ForwardLinkEndReason::Dropped);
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

/// Copy the next data chunk out of the kept bytes, round-robin across
/// streams. Open streams only.
fn take_next_data_chunk_locked(table: &mut StreamTable) -> Option<LinkWriterStep> {
    let stream_ids: Vec<u32> = table
        .stream_by_id
        .values()
        .filter(|stream| {
            stream.open_state == StreamOpenState::Open
                && !stream.needs_reset_announcement
                && stream.outgoing.sent_byte_count < stream.outgoing.read_byte_count
        })
        .map(|stream| stream.stream_id)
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
    let chunk_bytes: Vec<u8> = stream
        .outgoing
        .kept_bytes
        .iter()
        .skip(sent_offset)
        .take(chunk_byte_count)
        .copied()
        .collect();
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
            Err(_) => {
                end_link(&shared_table, generation, ForwardLinkEndReason::Dropped);
                return;
            }
        }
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
                let is_peer_stream_id = match table.role {
                    ForwardStreamRole::Viewer => stream_id.is_multiple_of(2),
                    ForwardStreamRole::Router => !stream_id.is_multiple_of(2),
                };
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
                let connect_end_or_refusal =
                    if table.stream_by_id.len() >= MAX_STREAM_COUNT_PER_CONNECTION {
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
                table.connect_queue.push_back(stream_id);
                let should_spawn_connect_worker =
                    table.running_connect_worker_count < MAX_STREAM_COUNT_PER_CONNECTION;
                if should_spawn_connect_worker {
                    table.running_connect_worker_count += 1;
                }
                should_spawn_connect_worker
            };
            if should_spawn_connect_worker && !spawn_connect_worker(shared_table) {
                let mut table = lock_stream_table(shared_table);
                table.running_connect_worker_count -= 1;
                if table.running_connect_worker_count == 0 {
                    refuse_queued_connects_locked(&mut table);
                }
                drop(table);
                shared_table.notify_link_writer();
                shared_table.notify_engine_waiters();
            }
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
            stream_refusal: _,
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
