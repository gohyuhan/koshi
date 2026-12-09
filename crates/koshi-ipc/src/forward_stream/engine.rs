//! The stream engine: one engine serves a viewer or a router forward
//! connection. It owns the stream table under one mutex. No thread holds
//! the lock across a socket or link call.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::frame::{
    build_forward_data_frame_head, decode_forward_data_frame, ForwardConnectEnd,
    ForwardControlFrame, ForwardDataFrame, StreamRefusal, FORWARD_KEEPALIVE_INTERVAL_DURATION,
    FORWARD_LINK_SILENCE_LIMIT_DURATION, MAX_FORWARD_DATA_BYTE_COUNT,
    MAX_STREAM_COUNT_PER_CONNECTION, STREAM_RECEIVE_WINDOW_BYTE_COUNT,
};
use super::stream_socket::StreamSocket;
use crate::remote_wire::StreamWrittenByteCount;
use crate::transport::{FrameReader, FrameWriter, ReceivedFrame, WorkProgress};

/// Which side of a forward connection the engine serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardStreamRole {
    /// The viewer side: this engine opens streams.
    Viewer,
    /// The router side: this engine connects the ends a viewer names.
    Router,
}

/// How a pending stream open ended, for the caller waiting on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStreamOutcome {
    /// The router connected the stream's end.
    Opened,
    /// The router refused the stream's end.
    Refused(StreamRefusal),
    /// The link dropped while the open was pending. The engine closed the
    /// stream's socket and forgot the stream.
    LinkDropped,
    /// The connection closed while the open was pending.
    Closed,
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

/// Why a stream place could not be reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveStreamError {
    /// The connection already holds
    /// [`MAX_STREAM_COUNT_PER_CONNECTION`] streams.
    Full,
    /// The stream identifier is already in the table.
    DuplicateStreamId,
    /// The connection is closed.
    Closed,
}

/// Why a resume could not be prepared from the peer's written counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareResumeError {
    /// A peer count outside `[granted, read]` for its stream. `stream_id`
    /// names the stream.
    PeerCountOutOfRange {
        /// The stream whose peer count broke the range.
        stream_id: u32,
    },
    /// The peer listed one stream twice. `stream_id` names the stream.
    DuplicateStreamCount {
        /// The stream listed twice.
        stream_id: u32,
    },
    /// The connection is closed.
    Closed,
}

/// Where one stream stands in its open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOpenState {
    /// The identifier is reserved; no socket yet.
    Reserved,
    /// The viewer opened the stream; the answer is pending. Viewer engine.
    PendingOpen,
    /// The router reads the open; the connect is pending. Router engine.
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
struct IncomingDirection {
    /// Received, unwritten bytes. At most
    /// [`STREAM_RECEIVE_WINDOW_BYTE_COUNT`] bytes.
    queued_bytes: VecDeque<u8>,
    /// Bytes written to the socket.
    written_byte_count: u64,
    /// The last count a grant named.
    last_granted_byte_count: u64,
    /// The total bytes the peer sends in this direction, once its end frame
    /// arrived.
    peer_end_byte_count: Option<u64>,
    /// The socket write half shut down at the peer end count.
    has_delivered_end: bool,
    /// A socket write is outside the lock right now.
    is_writer_in_flight: bool,
    /// The link is down or resuming: the writer waits after its current
    /// write.
    is_writer_paused: bool,
}

/// One stream in the table.
pub(super) struct StreamEntry {
    stream_id: u32,
    open_state: StreamOpenState,
    socket: Option<StreamSocket>,
    pub(super) outgoing: OutgoingDirection,
    incoming: IncomingDirection,
    /// This side's socket failed: a reset frame is owed on the link.
    needs_reset_announcement: bool,
    /// The reset frame went out on the current link.
    has_announced_reset_on_current_link: bool,
    /// Woken when the peer grant opens window space for the reader.
    reader_condvar: Arc<Condvar>,
    /// Woken when bytes arrive for the writer, the writer pauses or
    /// unpauses, or a socket write settles.
    writer_condvar: Arc<Condvar>,
}

impl StreamEntry {
    fn new(stream_id: u32, open_state: StreamOpenState) -> StreamEntry {
        StreamEntry {
            stream_id,
            open_state,
            socket: None,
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
    pub(super) entries: BTreeMap<u32, StreamEntry>,
    pending_control_frames: VecDeque<ForwardControlFrame>,
    open_outcomes: HashMap<u32, OpenStreamOutcome>,
    link_state: LinkState,
    link_generation: u64,
    link_end_reason: Option<ForwardLinkEndReason>,
    highest_open_stream_id: u32,
    last_data_stream_id: u32,
    is_closed: bool,
    role: ForwardStreamRole,
    on_open_stream_handler: Option<Arc<dyn Fn(u32, ForwardConnectEnd) + Send + Sync>>,
}

/// The shared state: the table under one mutex, one condvar for the link
/// writer thread, and one condvar for the engine-level waits (a stream
/// place, an open outcome, a link drop). Each stream entry holds its own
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

/// Remove one stream and shut its socket down. Its reader and writer
/// threads wake so they see the entry is gone.
fn forget_stream_locked(table: &mut StreamTable, stream_id: u32) -> bool {
    let Some(removed_entry) = table.entries.remove(&stream_id) else {
        return false;
    };
    if let Some(socket) = &removed_entry.socket {
        let _ = socket.shutdown_both();
    }
    removed_entry.reader_condvar.notify_all();
    removed_entry.writer_condvar.notify_all();
    true
}

/// Forget a stream whose both directions ended and whose kept bytes the
/// peer granted whole. Returns whether the stream left the table.
fn forget_completed_stream_locked(table: &mut StreamTable, stream_id: u32) -> bool {
    let is_completed = table.entries.get(&stream_id).is_some_and(|entry| {
        entry.open_state == StreamOpenState::Open
            && entry.outgoing.has_seen_end_of_input
            && entry.outgoing.has_announced_end_on_current_link
            && entry.outgoing.granted_byte_count == entry.outgoing.read_byte_count
            && entry
                .incoming
                .peer_end_byte_count
                .is_some_and(|peer_end_byte_count| {
                    entry.incoming.written_byte_count == peer_end_byte_count
                })
    });
    if is_completed {
        return forget_stream_locked(table, stream_id);
    }
    false
}

/// End the current link generation: pause the socket writers, fail pending
/// opens on the viewer side, and wake the link threads. A generation that
/// is not current changes nothing.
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
    for entry in table.entries.values_mut() {
        entry.incoming.is_writer_paused = true;
    }
    true
}

fn end_link(shared_table: &SharedStreamTable, generation: u64, end_reason: ForwardLinkEndReason) {
    {
        let mut table = lock_stream_table(shared_table);
        let was_current_generation = end_link_locked(&mut table, generation, end_reason);
        if was_current_generation && matches!(table.role, ForwardStreamRole::Viewer) {
            fail_pending_opens_locked(&mut table, OpenStreamOutcome::LinkDropped);
        }
        if was_current_generation {
            for entry in table.entries.values() {
                entry.writer_condvar.notify_all();
            }
        }
    }
    shared_table.notify_link_writer();
    shared_table.notify_engine_waiters();
}

/// Resolve one pending open after a link end, on the viewer side.
fn fail_pending_opens_locked(table: &mut StreamTable, outcome: OpenStreamOutcome) {
    let pending_stream_ids: Vec<u32> = table
        .entries
        .values()
        .filter(|entry| entry.open_state == StreamOpenState::PendingOpen)
        .map(|entry| entry.stream_id)
        .collect();
    for pending_stream_id in pending_stream_ids {
        table.open_outcomes.insert(pending_stream_id, outcome);
        forget_stream_locked(table, pending_stream_id);
    }
}

impl ForwardStreamEngine {
    /// An engine with no link. `on_open_stream` runs on the link reader
    /// thread for each stream the viewer opens; the router side passes the
    /// connect launch there and the viewer side passes `None`.
    #[must_use]
    pub fn new(
        role: ForwardStreamRole,
        on_open_stream: Option<Arc<dyn Fn(u32, ForwardConnectEnd) + Send + Sync>>,
    ) -> ForwardStreamEngine {
        ForwardStreamEngine {
            shared_table: Arc::new(SharedStreamTableState {
                table: Mutex::new(StreamTable {
                    entries: BTreeMap::new(),
                    pending_control_frames: VecDeque::new(),
                    open_outcomes: HashMap::new(),
                    link_state: LinkState::NoLink,
                    link_generation: 0,
                    link_end_reason: None,
                    highest_open_stream_id: 0,
                    last_data_stream_id: 0,
                    is_closed: false,
                    role,
                    on_open_stream_handler: on_open_stream,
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

    /// Attach one link: the reader half, the writer half. Returns the
    /// generation number of the new link, or `None` when the engine is
    /// closed or the keepalive does not start. Keepalives and the silence
    /// limit come from the transport halves.
    pub fn attach_link(
        &self,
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
        let generation = {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed {
                return None;
            }
            table.link_generation += 1;
            let generation = table.link_generation;

            table.link_state = LinkState::Live(generation);
            table.link_end_reason = None;
            for entry in table.entries.values_mut() {
                entry.outgoing.has_announced_end_on_current_link = false;
                entry.has_announced_reset_on_current_link = false;
            }
            generation
        };
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();

        let writer_shared_table = Arc::clone(&self.shared_table);
        let _ = std::thread::Builder::new()
            .name("koshi-forward-link-writer".to_string())
            .spawn(move || run_link_writer(writer_shared_table, generation, frame_writer));
        let reader_shared_table = Arc::clone(&self.shared_table);
        let _ = std::thread::Builder::new()
            .name("koshi-forward-link-reader".to_string())
            .spawn(move || run_link_reader(reader_shared_table, generation, frame_reader));
        Some(generation)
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

    /// How many streams the table holds, reserved places included.
    #[must_use]
    pub fn count_streams(&self) -> usize {
        lock_stream_table(&self.shared_table).entries.len()
    }

    /// Block until the table holds fewer than
    /// [`MAX_STREAM_COUNT_PER_CONNECTION`] streams, or the connection
    /// closes. Returns whether a place may be free.
    #[must_use]
    pub fn wait_for_stream_space(&self) -> bool {
        let mut table = lock_stream_table(&self.shared_table);
        loop {
            if table.is_closed {
                return false;
            }
            if table.entries.len() < MAX_STREAM_COUNT_PER_CONNECTION {
                return true;
            }
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Reserve one stream identifier in the table. The entry holds no
    /// socket until [`Self::open_stream_entry`] or (router side) a connect.
    ///
    /// # Errors
    /// [`ReserveStreamError::Full`] at the stream cap,
    /// [`ReserveStreamError::DuplicateStreamId`] for a taken identifier, and
    /// [`ReserveStreamError::Closed`] on a closed connection.
    pub fn reserve_stream(&self, stream_id: u32) -> Result<(), ReserveStreamError> {
        let mut table = lock_stream_table(&self.shared_table);
        if table.is_closed {
            return Err(ReserveStreamError::Closed);
        }
        if table.entries.len() >= MAX_STREAM_COUNT_PER_CONNECTION {
            return Err(ReserveStreamError::Full);
        }
        if table.entries.contains_key(&stream_id) {
            return Err(ReserveStreamError::DuplicateStreamId);
        }
        table.entries.insert(
            stream_id,
            StreamEntry::new(stream_id, StreamOpenState::Reserved),
        );
        Ok(())
    }

    /// Give back a reserved place that no socket filled.
    pub fn remove_reserved_stream(&self, stream_id: u32) {
        let mut table = lock_stream_table(&self.shared_table);
        let is_reserved = table
            .entries
            .get(&stream_id)
            .is_some_and(|entry| entry.open_state == StreamOpenState::Reserved);
        if is_reserved {
            table.entries.remove(&stream_id);
        }
        drop(table);
        self.shared_table.notify_engine_waiters();
    }

    /// Fill a reserved place with its socket and end: the stream becomes
    /// pending-open, its socket threads start, and the open frame queues.
    /// Returns whether the fill happened; a failed fill already resolved
    /// the outcome the waiter reads.
    pub fn open_stream_entry(
        &self,
        stream_id: u32,
        socket: StreamSocket,
        connect_end: ForwardConnectEnd,
    ) -> bool {
        {
            let mut table = lock_stream_table(&self.shared_table);
            let Some(entry) = table.entries.get_mut(&stream_id) else {
                return false;
            };
            if entry.open_state != StreamOpenState::Reserved {
                return false;
            }
            entry.socket = Some(socket);
            entry.open_state = StreamOpenState::PendingOpen;
            if table.is_closed || !matches!(table.link_state, LinkState::Live(_)) {
                let outcome = if table.is_closed {
                    OpenStreamOutcome::Closed
                } else {
                    OpenStreamOutcome::LinkDropped
                };
                table.open_outcomes.insert(stream_id, outcome);
                forget_stream_locked(&mut table, stream_id);
                drop(table);
                self.shared_table.notify_engine_waiters();
                return false;
            }
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::OpenStream {
                    stream_id,
                    connect_end,
                },
            );
        }
        self.shared_table.notify_link_writer();
        spawn_stream_socket_threads(&self.shared_table, stream_id)
    }

    /// Hand a freshly connected socket to a connecting stream (router
    /// side): the stream opens, its socket threads start, and the opened
    /// frame queues. Returns whether the stream stood in the table.
    pub fn set_stream_socket(&self, stream_id: u32, socket: StreamSocket) -> bool {
        {
            let mut table = lock_stream_table(&self.shared_table);
            let Some(entry) = table.entries.get_mut(&stream_id) else {
                return false;
            };
            if entry.open_state != StreamOpenState::Connecting {
                return false;
            }
            entry.socket = Some(socket);
            entry.open_state = StreamOpenState::Open;
            enqueue_control_frame_locked(
                &mut table,
                ForwardControlFrame::StreamOpened { stream_id },
            );
        }
        self.shared_table.notify_link_writer();
        spawn_stream_socket_threads(&self.shared_table, stream_id)
    }

    /// Refuse a connecting stream (router side): the entry leaves and the
    /// refusal queues.
    pub fn refuse_stream(&self, stream_id: u32, stream_refusal: StreamRefusal) {
        let mut table = lock_stream_table(&self.shared_table);
        if table
            .entries
            .get(&stream_id)
            .is_some_and(|entry| entry.open_state == StreamOpenState::Connecting)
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

    /// Wait for one pending open to resolve.
    #[must_use]
    pub fn wait_for_open_outcome(&self, stream_id: u32) -> OpenStreamOutcome {
        let mut table = lock_stream_table(&self.shared_table);
        loop {
            if let Some(outcome) = table.open_outcomes.remove(&stream_id) {
                return outcome;
            }
            if table.is_closed {
                return OpenStreamOutcome::Closed;
            }
            if !table.entries.contains_key(&stream_id) {
                return OpenStreamOutcome::Closed;
            }
            table = self
                .shared_table
                .engine_condvar
                .wait(table)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Every non-reserved stream's written count: how many bytes this side
    /// wrote to its own socket. Each stream's writer settles first, so the
    /// counts match the sockets byte for byte.
    #[must_use]
    pub fn list_written_byte_counts(&self) -> Vec<StreamWrittenByteCount> {
        let stream_ids: Vec<u32> = {
            let table = lock_stream_table(&self.shared_table);
            table
                .entries
                .values()
                .filter(|entry| entry.open_state != StreamOpenState::Reserved)
                .map(|entry| entry.stream_id)
                .collect()
        };
        let mut written_byte_counts = Vec::with_capacity(stream_ids.len());
        for stream_id in stream_ids {
            wait_for_writer_idle(&self.shared_table, stream_id);
            let table = lock_stream_table(&self.shared_table);
            if let Some(entry) = table.entries.get(&stream_id) {
                if entry.open_state != StreamOpenState::Reserved {
                    written_byte_counts.push(StreamWrittenByteCount {
                        stream_id,
                        written_byte_count: entry.incoming.written_byte_count,
                    });
                }
            }
        }
        written_byte_counts
    }

    /// Prepare a return from the peer's written counts. Writers pause per
    /// stream and settle; each stream the peer still holds restarts its
    /// outgoing direction at the peer count; incoming queues drop. Streams
    /// the peer no longer lists end. Returns this side's written counts for
    /// the admitted answer.
    ///
    /// # Errors
    /// [`PrepareResumeError::PeerCountOutOfRange`] for a count outside
    /// `[granted, read]`,
    /// [`PrepareResumeError::DuplicateStreamCount`] for a repeated stream,
    /// and [`PrepareResumeError::Closed`] on a closed connection.
    pub fn prepare_resume(
        &self,
        peer_written_byte_counts: &[StreamWrittenByteCount],
    ) -> Result<Vec<StreamWrittenByteCount>, PrepareResumeError> {
        let mut peer_count_by_stream_id: HashMap<u32, u64> =
            HashMap::with_capacity(peer_written_byte_counts.len());
        for peer_count in peer_written_byte_counts {
            if peer_count_by_stream_id
                .insert(peer_count.stream_id, peer_count.written_byte_count)
                .is_some()
            {
                return Err(PrepareResumeError::DuplicateStreamCount {
                    stream_id: peer_count.stream_id,
                });
            }
        }
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed {
                return Err(PrepareResumeError::Closed);
            }
            table.link_generation += 1;

            table.link_state = LinkState::Resuming;
            table.pending_control_frames.clear();
            for entry in table.entries.values_mut() {
                entry.incoming.is_writer_paused = true;
            }
            for entry in table.entries.values() {
                entry.writer_condvar.notify_all();
            }
        };
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
        let stream_ids: Vec<u32> = {
            let mut table = lock_stream_table(&self.shared_table);
            let pending_stream_ids: Vec<u32> = table
                .entries
                .values()
                .filter(|entry| entry.open_state == StreamOpenState::PendingOpen)
                .map(|entry| entry.stream_id)
                .collect();
            for pending_stream_id in pending_stream_ids {
                table
                    .open_outcomes
                    .insert(pending_stream_id, OpenStreamOutcome::LinkDropped);
                forget_stream_locked(&mut table, pending_stream_id);
            }
            table
                .entries
                .values()
                .filter(|entry| entry.open_state != StreamOpenState::Reserved)
                .map(|entry| entry.stream_id)
                .collect()
        };
        self.shared_table.notify_engine_waiters();
        let mut own_written_byte_counts = Vec::with_capacity(stream_ids.len());
        for stream_id in &stream_ids {
            wait_for_writer_idle(&self.shared_table, *stream_id);
            let mut table = lock_stream_table(&self.shared_table);
            let Some(entry) = table.entries.get_mut(stream_id) else {
                continue;
            };
            let Some(&peer_written_byte_count) = peer_count_by_stream_id.get(stream_id) else {
                forget_stream_locked(&mut table, *stream_id);
                drop(table);
                self.shared_table.notify_engine_waiters();
                continue;
            };
            if peer_written_byte_count < entry.outgoing.granted_byte_count
                || peer_written_byte_count > entry.outgoing.read_byte_count
            {
                return Err(PrepareResumeError::PeerCountOutOfRange {
                    stream_id: *stream_id,
                });
            }

            let dropped_byte_count =
                (peer_written_byte_count - entry.outgoing.granted_byte_count) as usize;
            entry.outgoing.kept_bytes.drain(..dropped_byte_count);
            entry.outgoing.granted_byte_count = peer_written_byte_count;
            entry.outgoing.sent_byte_count = peer_written_byte_count;
            entry.incoming.queued_bytes.clear();
            entry.incoming.last_granted_byte_count = entry.incoming.written_byte_count;
            entry.incoming.is_writer_paused = false;
            own_written_byte_counts.push(StreamWrittenByteCount {
                stream_id: *stream_id,
                written_byte_count: entry.incoming.written_byte_count,
            });
            let reader_condvar = entry.reader_condvar.clone();
            let writer_condvar = entry.writer_condvar.clone();
            drop(table);
            reader_condvar.notify_all();
            writer_condvar.notify_all();
        }
        Ok(own_written_byte_counts)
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
                || table.pending_control_frames.is_empty()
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

    /// Close every stream, fail every pending open, and end the link.
    /// Idempotent.
    pub fn close_all(&self) {
        {
            let mut table = lock_stream_table(&self.shared_table);
            if table.is_closed {
                return;
            }
            table.is_closed = true;
            table.link_state = LinkState::Closed;
            table.link_end_reason = Some(ForwardLinkEndReason::Closed);
            let pending_stream_ids: Vec<u32> = table
                .entries
                .values()
                .filter(|entry| entry.open_state == StreamOpenState::PendingOpen)
                .map(|entry| entry.stream_id)
                .collect();
            for pending_stream_id in pending_stream_ids {
                table
                    .open_outcomes
                    .insert(pending_stream_id, OpenStreamOutcome::Closed);
            }
            let stream_ids: Vec<u32> = table.entries.keys().copied().collect();
            for stream_id in stream_ids {
                forget_stream_locked(&mut table, stream_id);
            }
        }
        self.shared_table.notify_link_writer();
        self.shared_table.notify_engine_waiters();
    }
}

/// Wait until one stream's socket writer holds no write outside the lock.
fn wait_for_writer_idle(shared_table: &SharedStreamTable, stream_id: u32) {
    let mut table = lock_stream_table(shared_table);
    loop {
        let writer_condvar = {
            let Some(entry) = table.entries.get(&stream_id) else {
                return;
            };
            if !entry.incoming.is_writer_in_flight {
                return;
            }
            entry.writer_condvar.clone()
        };
        table = writer_condvar
            .wait(table)
            .unwrap_or_else(|poison_error| poison_error.into_inner());
    }
}

/// Start the reader and writer threads of one stream's socket.
fn spawn_stream_socket_threads(shared_table: &SharedStreamTable, stream_id: u32) -> bool {
    let (reader_socket, writer_socket) = {
        let table = lock_stream_table(shared_table);
        let Some(entry) = table.entries.get(&stream_id) else {
            return false;
        };
        let Some(socket) = &entry.socket else {
            return false;
        };
        let reader_socket = socket.try_clone();
        let writer_socket = socket.try_clone();
        match (reader_socket, writer_socket) {
            (Ok(reader_socket), Ok(writer_socket)) => (reader_socket, writer_socket),
            _ => return false,
        }
    };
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
    let stream_condvars = table.entries.get_mut(&stream_id).map(|entry| {
        entry.needs_reset_announcement = true;
        (entry.reader_condvar.clone(), entry.writer_condvar.clone())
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
                let Some(entry) = table.entries.get(&stream_id) else {
                    return;
                };
                if table.is_closed || entry.needs_reset_announcement {
                    return;
                }
                let ungranted_byte_count =
                    entry.outgoing.read_byte_count - entry.outgoing.granted_byte_count;
                if ungranted_byte_count < STREAM_RECEIVE_WINDOW_BYTE_COUNT {
                    break (STREAM_RECEIVE_WINDOW_BYTE_COUNT - ungranted_byte_count)
                        .min(MAX_FORWARD_DATA_BYTE_COUNT as u64)
                        as usize;
                }
                let reader_condvar = entry.reader_condvar.clone();
                table = reader_condvar
                    .wait(table)
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
            }
        };
        match socket.read(&mut read_buffer[..read_limit_byte_count]) {
            Ok(0) => {
                let mut table = lock_stream_table(&shared_table);
                if let Some(entry) = table.entries.get_mut(&stream_id) {
                    entry.outgoing.has_seen_end_of_input = true;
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
                if let Some(entry) = table.entries.get_mut(&stream_id) {
                    if !entry.needs_reset_announcement {
                        entry
                            .outgoing
                            .kept_bytes
                            .extend(&read_buffer[..read_byte_count]);
                        entry.outgoing.read_byte_count += read_byte_count as u64;
                    }
                }
                drop(table);
                shared_table.notify_link_writer();
            }
            Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                let mut table = lock_stream_table(&shared_table);
                let writer_condvar = table.entries.get_mut(&stream_id).map(|entry| {
                    entry.needs_reset_announcement = true;
                    entry.writer_condvar.clone()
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
                let Some(entry) = table.entries.get_mut(&stream_id) else {
                    return;
                };
                if entry.needs_reset_announcement {
                    return;
                }
                if entry.incoming.peer_end_byte_count == Some(entry.incoming.written_byte_count)
                    && !entry.incoming.has_delivered_end
                {
                    entry.incoming.has_delivered_end = true;
                    break WriterStep::ShutDownWrite;
                }
                if entry.incoming.is_writer_paused || entry.incoming.queued_bytes.is_empty() {
                    let writer_condvar = entry.writer_condvar.clone();
                    table = writer_condvar
                        .wait(table)
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    continue;
                }
                let chunk_byte_count = entry
                    .incoming
                    .queued_bytes
                    .len()
                    .min(MAX_FORWARD_DATA_BYTE_COUNT);
                let chunk_bytes: Vec<u8> = entry
                    .incoming
                    .queued_bytes
                    .iter()
                    .take(chunk_byte_count)
                    .copied()
                    .collect();
                entry.incoming.is_writer_in_flight = true;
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
                    let stream_condvars = table.entries.get_mut(&stream_id).map(|entry| {
                        entry.incoming.is_writer_in_flight = false;
                        entry.needs_reset_announcement = true;
                        (entry.reader_condvar.clone(), entry.writer_condvar.clone())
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
                    if let Some(entry) = table.entries.get_mut(&stream_id) {
                        writer_condvar = Some(entry.writer_condvar.clone());
                        entry.incoming.is_writer_in_flight = false;
                        entry.incoming.queued_bytes.drain(..written_byte_count);
                        entry.incoming.written_byte_count += written_byte_count as u64;
                        if entry.incoming.written_byte_count
                            > entry.incoming.last_granted_byte_count
                            && (entry.incoming.queued_bytes.is_empty()
                                || entry.incoming.written_byte_count
                                    - entry.incoming.last_granted_byte_count
                                    >= 64 * 1024)
                        {
                            entry.incoming.last_granted_byte_count =
                                entry.incoming.written_byte_count;
                            did_enqueue_grant = true;
                            let grant_frame = ForwardControlFrame::GrantWindow {
                                stream_id,
                                written_byte_count: entry.incoming.written_byte_count,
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
                    let writer_condvar = table.entries.get_mut(&stream_id).map(|entry| {
                        entry.incoming.is_writer_in_flight = false;
                        entry.writer_condvar.clone()
                    });
                    drop(table);
                    if let Some(writer_condvar) = writer_condvar {
                        writer_condvar.notify_all();
                    }
                }
                Err(_) => {
                    let mut table = lock_stream_table(&shared_table);
                    let stream_condvars = table.entries.get_mut(&stream_id).map(|entry| {
                        entry.incoming.is_writer_in_flight = false;
                        entry.needs_reset_announcement = true;
                        (entry.reader_condvar.clone(), entry.writer_condvar.clone())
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
                for entry in table.entries.values_mut() {
                    if entry.needs_reset_announcement && !entry.has_announced_reset_on_current_link
                    {
                        entry.has_announced_reset_on_current_link = true;
                        let reset_frame = ForwardControlFrame::ResetStream {
                            stream_id: entry.stream_id,
                        };
                        announcement_frames.push(reset_frame);
                    }
                    if entry.open_state == StreamOpenState::Open
                        && entry.outgoing.has_seen_end_of_input
                        && !entry.outgoing.has_announced_end_on_current_link
                        && entry.outgoing.sent_byte_count == entry.outgoing.read_byte_count
                    {
                        entry.outgoing.has_announced_end_on_current_link = true;
                        let end_frame = ForwardControlFrame::EndStreamDirection {
                            stream_id: entry.stream_id,
                            sent_byte_count: entry.outgoing.read_byte_count,
                        };
                        announcement_frames.push(end_frame);

                        announced_end_stream_ids.push(entry.stream_id);
                    }
                }
                table.pending_control_frames.extend(announcement_frames);
                for announced_stream_id in announced_end_stream_ids {
                    if forget_completed_stream_locked(&mut table, announced_stream_id) {
                        did_forget_completed_stream = true;
                    }
                }
                if let Some(control_frame) = table.pending_control_frames.pop_front() {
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
                    end_link(&shared_table, generation, ForwardLinkEndReason::Dropped);
                    return;
                }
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
                    if let Some(entry) = table.entries.get_mut(&stream_id) {
                        entry.outgoing.sent_byte_count = entry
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
        .entries
        .values()
        .filter(|entry| {
            entry.open_state == StreamOpenState::Open
                && !entry.needs_reset_announcement
                && entry.outgoing.sent_byte_count < entry.outgoing.read_byte_count
        })
        .map(|entry| entry.stream_id)
        .collect();
    if stream_ids.is_empty() {
        return None;
    }
    let start_index = stream_ids
        .iter()
        .position(|stream_id| *stream_id > table.last_data_stream_id)
        .unwrap_or(0);
    let stream_id = stream_ids[start_index];
    let entry = table.entries.get_mut(&stream_id)?;
    let sent_offset = (entry.outgoing.sent_byte_count - entry.outgoing.granted_byte_count) as usize;
    let available_byte_count = entry.outgoing.kept_bytes.len() - sent_offset;
    let chunk_byte_count = available_byte_count.min(MAX_FORWARD_DATA_BYTE_COUNT);
    let chunk_bytes: Vec<u8> = entry
        .outgoing
        .kept_bytes
        .iter()
        .skip(sent_offset)
        .take(chunk_byte_count)
        .copied()
        .collect();
    let sent_byte_count_before_chunk = entry.outgoing.sent_byte_count;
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

fn apply_data_frame(
    shared_table: &SharedStreamTable,
    generation: u64,
    data_frame: &ForwardDataFrame,
) -> bool {
    let mut table = lock_stream_table(shared_table);
    if table.link_generation != generation {
        return true;
    }
    let Some(entry) = table.entries.get_mut(&data_frame.get_stream_id()) else {
        return false;
    };
    let queued_byte_count = entry.incoming.queued_bytes.len() + data_frame.get_data_bytes().len();
    if queued_byte_count as u64 > STREAM_RECEIVE_WINDOW_BYTE_COUNT {
        return false;
    }

    entry
        .incoming
        .queued_bytes
        .extend(data_frame.get_data_bytes());
    let writer_condvar = entry.writer_condvar.clone();
    drop(table);
    writer_condvar.notify_all();
    true
}

fn apply_control_frame(
    shared_table: &SharedStreamTable,
    generation: u64,
    control_frame: ForwardControlFrame,
) -> ControlApplyOutcome {
    let _ = generation;
    match control_frame {
        ForwardControlFrame::OpenStream {
            stream_id,
            connect_end,
        } => {
            let open_handler = {
                let mut table = lock_stream_table(shared_table);
                if !matches!(table.role, ForwardStreamRole::Router) {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                if table.link_generation != generation {
                    return ControlApplyOutcome::Applied;
                }
                if stream_id % 2 == 0
                    || stream_id <= table.highest_open_stream_id
                    || table.entries.contains_key(&stream_id)
                    || table.entries.len() >= MAX_STREAM_COUNT_PER_CONNECTION
                {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                table.highest_open_stream_id = stream_id;
                table.entries.insert(
                    stream_id,
                    StreamEntry::new(stream_id, StreamOpenState::Connecting),
                );
                table.on_open_stream_handler.clone()
            };
            if let Some(open_handler) = open_handler {
                open_handler(stream_id, connect_end);
            }
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::StreamOpened { stream_id } => {
            let mut table = lock_stream_table(shared_table);
            if table.link_generation != generation {
                return ControlApplyOutcome::Applied;
            }
            let is_pending = table
                .entries
                .get(&stream_id)
                .is_some_and(|entry| entry.open_state == StreamOpenState::PendingOpen);
            if !is_pending {
                return ControlApplyOutcome::ProtocolViolation;
            }
            if let Some(entry) = table.entries.get_mut(&stream_id) {
                entry.open_state = StreamOpenState::Open;
            }
            table
                .open_outcomes
                .insert(stream_id, OpenStreamOutcome::Opened);
            drop(table);
            shared_table.notify_engine_waiters();
            shared_table.notify_link_writer();
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::StreamRefused {
            stream_id,
            stream_refusal,
        } => {
            let mut table = lock_stream_table(shared_table);
            if table.link_generation != generation {
                return ControlApplyOutcome::Applied;
            }
            let is_pending = table
                .entries
                .get(&stream_id)
                .is_some_and(|entry| entry.open_state == StreamOpenState::PendingOpen);
            if !is_pending {
                return ControlApplyOutcome::ProtocolViolation;
            }
            table
                .open_outcomes
                .insert(stream_id, OpenStreamOutcome::Refused(stream_refusal));
            forget_stream_locked(&mut table, stream_id);
            drop(table);
            shared_table.notify_engine_waiters();
            shared_table.notify_link_writer();
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::GrantWindow {
            stream_id,
            written_byte_count,
        } => {
            let mut table = lock_stream_table(shared_table);
            if table.link_generation != generation {
                return ControlApplyOutcome::Applied;
            }
            let Some(entry) = table.entries.get_mut(&stream_id) else {
                return ControlApplyOutcome::Applied;
            };
            if written_byte_count < entry.outgoing.granted_byte_count
                || written_byte_count > entry.outgoing.read_byte_count
            {
                return ControlApplyOutcome::ProtocolViolation;
            }

            let granted_delta = (written_byte_count - entry.outgoing.granted_byte_count) as usize;
            entry.outgoing.kept_bytes.drain(..granted_delta);
            entry.outgoing.granted_byte_count = written_byte_count;
            if written_byte_count > entry.outgoing.sent_byte_count {
                entry.outgoing.sent_byte_count = written_byte_count;
            }
            let reader_condvar = entry.reader_condvar.clone();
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
            if table.link_generation != generation {
                return ControlApplyOutcome::Applied;
            }
            let Some(entry) = table.entries.get_mut(&stream_id) else {
                return ControlApplyOutcome::Applied;
            };
            if sent_byte_count < entry.incoming.written_byte_count {
                return ControlApplyOutcome::ProtocolViolation;
            }
            match entry.incoming.peer_end_byte_count {
                Some(known_end_byte_count) if known_end_byte_count != sent_byte_count => {
                    return ControlApplyOutcome::ProtocolViolation;
                }
                Some(_) => {}
                None => {
                    entry.incoming.peer_end_byte_count = Some(sent_byte_count);
                }
            }
            let writer_condvar = entry.writer_condvar.clone();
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
            if table.link_generation != generation {
                return ControlApplyOutcome::Applied;
            }
            let was_pending = table
                .entries
                .get(&stream_id)
                .is_some_and(|entry| entry.open_state == StreamOpenState::PendingOpen);
            if was_pending {
                table
                    .open_outcomes
                    .insert(stream_id, OpenStreamOutcome::LinkDropped);
            }
            forget_stream_locked(&mut table, stream_id);
            drop(table);
            shared_table.notify_engine_waiters();
            ControlApplyOutcome::Applied
        }
        ForwardControlFrame::Goodbye => {
            let table = lock_stream_table(shared_table);
            if table.link_generation != generation {
                return ControlApplyOutcome::Applied;
            }
            if matches!(table.role, ForwardStreamRole::Viewer) {
                return ControlApplyOutcome::ProtocolViolation;
            }
            ControlApplyOutcome::GoodbyeReceived
        }
    }
}
