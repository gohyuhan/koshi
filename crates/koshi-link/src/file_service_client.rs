//! The viewer side of a file service connection: dial it with a
//! whole-machine grant, make read and change calls on it, open its
//! watch stream, and close it.
//!
//! One call is one call stream. The frame that opens the stream carries
//! the call, the write direction ends, and the answer records come back.
//! A call that ends without an answer reads as
//! [`FileServiceCallError::NotSent`](crate::file_service_client::FileServiceCallError::NotSent)
//! when its open frame never went to the
//! link or desk refused its stream. A byte range answer streams its bytes between a head record
//! and a trailer record. A folder listing answer streams one folder
//! at a time and ends with a listing-end record.
//!
//! At most [`MAX_RUNNING_CALL_COUNT`](koshi_ipc::file_service::MAX_RUNNING_CALL_COUNT)
//! calls hold a slot at once. A
//! call over that count waits in this client.
//!
//! Each call runs at a [`CallUrgency`](crate::file_service_client::CallUrgency):
//! desk sends a foreground answer before every background one.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use koshi_host::address_watch::AddressWatch;
use koshi_ipc::error::IpcError;
use koshi_ipc::file_service::{
    read_file_service_record, validate_path_names, write_file_service_record, CreateRequestId,
    CreatedLinkTarget, EntryTimes, FileServiceAnswer, FileServiceAttributes, FileServiceCall,
    FileServiceEntry, FileServiceRefusal, FolderWatchState, NumberedAnswer, SmallFilesOfFolder,
    WrittenRange, MAX_CALL_RECORD_BYTE_COUNT, MAX_ENTRY_NAME_BYTE_COUNT,
    MAX_LISTED_NAME_COUNT_PER_RECORD, MAX_RUNNING_CALL_COUNT, MAX_SMALL_FILE_BYTE_COUNT,
    MAX_SUBFOLDER_ENTRY_COUNT,
};
use koshi_ipc::forward_stream::{
    split_stream_socket, CallDelivery, CallDeliveryState, ForwardStreamEngine, ForwardStreamRole,
    StreamOpenRefusal, StreamRefusal, StreamSocket, StreamUrgency,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::{
    is_retryable_refusal, open_remote_connection, OpenedRemoteConnection, RemoteClientFrame,
    RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::transport::is_io_timeout;

use crate::error::CliError;
use crate::link_address_watch::start_link_address_watch;
use crate::remote_client::{find_lasting_refusal, DIAL_TIMEOUT_DURATION};

#[cfg(test)]
mod tests;

/// The default budget for one call, including the wait for a slot.
const CALL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// The most bytes of a name that the wire cannot carry. The serving side writes
/// a 3-byte replacement character for each byte that is not UTF-8.
const MAX_UNREPRESENTABLE_NAME_BYTE_COUNT: usize = 3 * MAX_ENTRY_NAME_BYTE_COUNT;

/// How a file service dial ended without a connection.
#[derive(Debug)]
pub enum FileServiceDialError {
    /// The server admits no such connection with this secret, or runs
    /// another release. The error names the cause and the step.
    NotAdmitted(CliError),
    /// The server refused the connection for another cause. `message` is
    /// the refusal sentence the server sent.
    Refused {
        /// The refusal sentence the server sent.
        message: String,
    },
    /// The dial itself failed: the connect, the TLS handshake, or
    /// the opening frames.
    Transport(IpcError),
    /// The server answered the hello with a frame no file service
    /// dial expects.
    UnexpectedFrame,
    /// The connection is closed before a call can run on it.
    ConnectionClosed,
}

impl FileServiceDialError {
    /// Whether the same dial gets the same refusal: the server does not admit
    /// the secret, runs another release, or sent a refusal that is not
    /// [`is_retryable_refusal`].
    #[must_use]
    pub fn is_lasting_refusal(&self) -> bool {
        match self {
            FileServiceDialError::NotAdmitted(_) => true,
            FileServiceDialError::Refused { message } => !is_retryable_refusal(message),
            FileServiceDialError::Transport(_)
            | FileServiceDialError::UnexpectedFrame
            | FileServiceDialError::ConnectionClosed => false,
        }
    }
}

impl fmt::Display for FileServiceDialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileServiceDialError::NotAdmitted(lasting_refusal) => {
                write!(formatter, "{lasting_refusal}")
            }
            FileServiceDialError::Refused { message } => write!(formatter, "{message}"),
            FileServiceDialError::Transport(transport_error) => {
                write!(formatter, "{transport_error}")
            }
            FileServiceDialError::UnexpectedFrame => {
                write!(
                    formatter,
                    "the server answered the file service hello unexpectedly"
                )
            }
            FileServiceDialError::ConnectionClosed => {
                write!(formatter, "the file service connection is closed")
            }
        }
    }
}

impl std::error::Error for FileServiceDialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FileServiceDialError::Transport(transport_error) => Some(transport_error),
            _ => None,
        }
    }
}

/// How one call ended without its answer.
#[derive(Debug, PartialEq)]
pub enum FileServiceCallError {
    /// Desk refused the call.
    Refused(FileServiceRefusal),
    /// Desk never got the call, or refused its stream before it ran.
    NotSent(CallNotSentReason),
    /// The connection ended after the request was written and before the
    /// answer completed.
    ConnectionEnded,
    /// A socket operation reached its deadline after the request was
    /// written.
    CallTimedOut,
    /// The answer held a record shape the call does not expect, or
    /// bytes that do not decode.
    MalformedAnswer {
        /// What the answer held instead of the expected record.
        error_detail: String,
    },
}

impl fmt::Display for FileServiceCallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileServiceCallError::Refused(refusal) => write!(formatter, "{refusal:?}"),
            FileServiceCallError::ConnectionEnded => {
                write!(formatter, "the file service connection ended")
            }
            FileServiceCallError::CallTimedOut => {
                write!(formatter, "the file service call timed out")
            }
            FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded) => {
                write!(
                    formatter,
                    "the file service connection ended before the call was sent"
                )
            }
            FileServiceCallError::NotSent(CallNotSentReason::SlotWaitTimedOut) => {
                write!(
                    formatter,
                    "the file service call found no free call slot before its deadline"
                )
            }
            FileServiceCallError::NotSent(CallNotSentReason::StreamLimitReached) => {
                write!(
                    formatter,
                    "the file service connection holds its stream limit"
                )
            }
            FileServiceCallError::NotSent(CallNotSentReason::SendWaitTimedOut) => {
                write!(
                    formatter,
                    "the file service call was not sent before its deadline"
                )
            }
            FileServiceCallError::NotSent(CallNotSentReason::StreamRefused(stream_refusal)) => {
                write!(
                    formatter,
                    "the file service server refused the call before it ran: {stream_refusal:?}"
                )
            }
            FileServiceCallError::MalformedAnswer { error_detail } => {
                write!(
                    formatter,
                    "the file service answer did not decode: {error_detail}"
                )
            }
        }
    }
}

/// Why desk never got a call, or refused it before it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallNotSentReason {
    /// The connection was closed, or gave the call no stream, before the
    /// frame that carries the call went to the link.
    ConnectionEnded,
    /// No running-call slot freed up before the call's deadline.
    SlotWaitTimedOut,
    /// The connection already holds its stream limit.
    StreamLimitReached,
    /// The frame that carries the call did not go to the link before the
    /// call's deadline, and it left the queue.
    SendWaitTimedOut,
    /// Desk refused the call's stream before the call ran.
    StreamRefused(StreamRefusal),
}

/// The error payload of a call stream step whose call desk never got, or
/// refused before it ran. [`call_read_error`] reads it as
/// [`FileServiceCallError::NotSent`].
#[derive(Debug)]
struct CallNotSentError {
    not_sent_reason: CallNotSentReason,
}

impl fmt::Display for CallNotSentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the call was not sent: {:?}",
            self.not_sent_reason
        )
    }
}

impl std::error::Error for CallNotSentError {}

impl FileServiceCallError {
    /// Whether desk never got the call, or refused it before it ran:
    /// [`FileServiceCallError::NotSent`].
    #[must_use]
    pub fn is_unsent(&self) -> bool {
        matches!(self, FileServiceCallError::NotSent(_))
    }
}

impl std::error::Error for FileServiceCallError {}

/// How a streamed file write ended without its answer.
#[derive(Debug)]
pub enum FileServiceStreamWriteError {
    /// The call itself ended without its answer.
    Call(FileServiceCallError),
    /// The write failed after it changed the file's version. The file holds
    /// the bytes and the mode it had before the call.
    Undone {
        /// Why the write failed.
        refusal: FileServiceRefusal,
        /// The file's attributes after the call.
        restored_attributes: Box<FileServiceAttributes>,
    },
    /// The caller's byte source could not supply the next chunk.
    BodyRead(io::Error),
}

impl fmt::Display for FileServiceStreamWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileServiceStreamWriteError::Call(call_error) => write!(formatter, "{call_error}"),
            FileServiceStreamWriteError::Undone { refusal, .. } => {
                write!(formatter, "the write was undone: {refusal:?}")
            }
            FileServiceStreamWriteError::BodyRead(body_error) => {
                write!(formatter, "the write body could not be read: {body_error}")
            }
        }
    }
}

impl std::error::Error for FileServiceStreamWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FileServiceStreamWriteError::Call(call_error) => Some(call_error),
            FileServiceStreamWriteError::Undone { .. } => None,
            FileServiceStreamWriteError::BodyRead(body_error) => Some(body_error),
        }
    }
}

/// One entry's stored name and attributes, as desk answered them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryAttributesAnswer {
    /// The entry's name as the serving machine stores it.
    pub entry_name: String,
    /// The entry's attributes.
    pub attributes: FileServiceAttributes,
}

/// What desk answered to a change of an entry's mode or times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributesSetAnswer {
    /// The entry's attributes after the change.
    pub attributes: FileServiceAttributes,
    /// The entry's version before the change. `None` when another program
    /// changed the length or the modified time during the call.
    pub replaced_version: Option<String>,
}

/// What desk answered about one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryStateAnswer {
    /// The entry at the path. `None` when the folder holds no such entry.
    pub entry_attributes_answer: Option<EntryAttributesAnswer>,
    /// The folder that holds the entry. A root is its own folder.
    pub parent_folder: FolderWatchState,
}

/// One folder of a listing answer, whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFolder {
    /// The folder: names from a root of the serving machine.
    pub folder_path_names: Vec<String>,
    /// The folder's entries, in the serving machine's read order.
    pub entries: Vec<FileServiceEntry>,
    /// Names in this folder the wire cannot carry, in read order.
    pub unrepresentable_entry_names: Vec<String>,
    /// The folder itself: its own attributes and its change watch.
    pub folder: FolderWatchState,
}

/// What one finished byte range read delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRangeAnswer {
    /// The file version from the head record, taken before the bytes.
    pub head_file_version: String,
    /// The file version from the trailer record, taken after the bytes.
    pub trailer_file_version: String,
    /// How many of the delivered bytes the file held. A file that shrinks
    /// during the read gives fewer than the head record announced, and the
    /// bytes after them are padding.
    pub byte_count_read: u64,
}

/// The running-call gate of one client. At most
/// [`MAX_RUNNING_CALL_COUNT`] calls hold a slot. A call over that
/// count waits here. A close wakes every waiter.
struct RunningCallSlots {
    running_call_state: Mutex<RunningCallSlotState>,
    changed: Condvar,
}

struct RunningCallSlotState {
    running_call_count: u32,
    is_closed: bool,
}

struct RunningCallSlotGuard {
    slots: Arc<RunningCallSlots>,
}

impl RunningCallSlots {
    fn new() -> RunningCallSlots {
        RunningCallSlots {
            running_call_state: Mutex::new(RunningCallSlotState {
                running_call_count: 0,
                is_closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn acquire(
        self: &Arc<RunningCallSlots>,
        deadline: Instant,
    ) -> Result<RunningCallSlotGuard, FileServiceCallError> {
        let mut running_call_state = self
            .running_call_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        loop {
            if running_call_state.is_closed {
                return Err(FileServiceCallError::NotSent(
                    CallNotSentReason::ConnectionEnded,
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(FileServiceCallError::NotSent(
                    CallNotSentReason::SlotWaitTimedOut,
                ));
            }
            if running_call_state.running_call_count < MAX_RUNNING_CALL_COUNT {
                running_call_state.running_call_count += 1;
                return Ok(RunningCallSlotGuard {
                    slots: Arc::clone(self),
                });
            }
            running_call_state = self
                .changed
                .wait_timeout(running_call_state, remaining)
                .unwrap_or_else(|poison_error| poison_error.into_inner())
                .0;
        }
    }

    fn close(&self) {
        let mut running_call_state = self
            .running_call_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        running_call_state.is_closed = true;
        drop(running_call_state);
        self.changed.notify_all();
    }
}

impl Drop for RunningCallSlotGuard {
    fn drop(&mut self) {
        let mut running_call_state = self
            .slots
            .running_call_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        running_call_state.running_call_count =
            running_call_state.running_call_count.saturating_sub(1);
        drop(running_call_state);
        self.slots.changed.notify_one();
    }
}

/// One pair of connected stream sockets for one call stream.
fn create_client_socket_pair() -> io::Result<(StreamSocket, StreamSocket)> {
    #[cfg(unix)]
    {
        let (first_end, second_end) = std::os::unix::net::UnixStream::pair()?;
        Ok((
            StreamSocket::from_unix_stream(first_end),
            StreamSocket::from_unix_stream(second_end),
        ))
    }
    #[cfg(windows)]
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let listener_address = listener.local_addr()?;
        let client_end = std::net::TcpStream::connect(listener_address)?;
        let write_end_address = client_end.local_addr()?;
        let server_end = loop {
            let (accepted_stream, peer_address) = listener.accept()?;
            if peer_address == write_end_address {
                break accepted_stream;
            }
        };
        Ok((
            StreamSocket::from_tcp_stream(server_end),
            StreamSocket::from_tcp_stream(client_end),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no socket pair on this platform",
        ))
    }
}

/// When desk sends the answer of one call, beside the answers of the other
/// calls of its connection. [`CallUrgency::FOREGROUND`] answers go before
/// every background answer. A background call's answer goes only while no
/// foreground answer has bytes to send, until [`CallUrgency::raise`] makes it
/// foreground. Clones of a background urgency share one call.
#[derive(Clone)]
pub struct CallUrgency {
    /// The call while it is a background call, or `None` for a foreground call.
    background_call: Option<Arc<Mutex<BackgroundCall>>>,
}

/// Where one background call stands.
#[derive(Default)]
struct BackgroundCall {
    /// [`CallUrgency::raise`] made the call foreground.
    is_raised: bool,
    /// The engine and the stream id of the call's stream, from its open to its
    /// end.
    open_stream: Option<(ForwardStreamEngine, u32)>,
}

impl CallUrgency {
    /// A call whose answer desk sends before every background answer.
    pub const FOREGROUND: CallUrgency = CallUrgency {
        background_call: None,
    };

    /// A call whose answer desk sends only while no foreground answer has bytes
    /// to send.
    #[must_use]
    pub fn background() -> CallUrgency {
        CallUrgency {
            background_call: Some(Arc::new(Mutex::new(BackgroundCall::default()))),
        }
    }

    /// Make the call foreground. A call that has not opened its stream opens
    /// it as foreground. A call whose stream is open sends
    /// [`ForwardControlFrame::RaiseStreamUrgency`](koshi_ipc::forward_stream::ForwardControlFrame::RaiseStreamUrgency)
    /// for it. Does nothing for a foreground call.
    pub fn raise(&self) {
        let Some(background_call) = &self.background_call else {
            return;
        };
        let mut background_call = lock_background_call(background_call);
        if background_call.is_raised {
            return;
        }
        background_call.is_raised = true;
        if let Some((engine, stream_id)) = &background_call.open_stream {
            engine.raise_stream_urgency(*stream_id);
        }
    }
}

impl CallUrgency {
    /// The urgency a call opens with now: [`StreamUrgency::Background`] for a
    /// background call that no raise reached, else
    /// [`StreamUrgency::Foreground`].
    #[must_use]
    pub fn get_stream_urgency(&self) -> StreamUrgency {
        match &self.background_call {
            Some(background_call) if !lock_background_call(background_call).is_raised => {
                StreamUrgency::Background
            }
            _ => StreamUrgency::Foreground,
        }
    }
}

impl fmt::Debug for CallUrgency {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CallUrgency")
            .field("stream_urgency", &self.get_stream_urgency())
            .finish()
    }
}

fn lock_background_call(
    background_call: &Mutex<BackgroundCall>,
) -> std::sync::MutexGuard<'_, BackgroundCall> {
    background_call
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// One open call: its client socket end and its running-call slot.
struct CallStreamSocket {
    socket: StreamSocket,
    /// The engine of the connection that carries the call.
    engine: ForwardStreamEngine,
    /// The stream of the call on that engine.
    stream_id: u32,
    /// Where the frame that carries the call stands.
    call_delivery: CallDelivery,
    deadline: Option<Instant>,
    /// The urgency the call opened with. Its open stream ends with this socket.
    call_urgency: CallUrgency,
    _slot_guard: RunningCallSlotGuard,
}

impl Drop for CallStreamSocket {
    fn drop(&mut self) {
        if let Some(background_call) = &self.call_urgency.background_call {
            lock_background_call(background_call).open_stream = None;
        }
    }
}

impl CallStreamSocket {
    fn step_deadline(&self) -> Instant {
        self.deadline
            .unwrap_or_else(|| Instant::now() + CALL_TIMEOUT_DURATION)
    }

    /// Run `socket_step` until the step deadline. While it waits for the peer,
    /// the engine checks that the link still answers
    /// ([`ForwardStreamEngine::check_waiting_link`]).
    fn run_socket_step(
        &mut self,
        mut socket_step: impl FnMut(&StreamSocket, Instant) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let step_deadline = self.step_deadline();
        let mut seen_read_count = None;
        let mut check_wait = self.engine.check_waiting_link(&mut seen_read_count);
        loop {
            let wake_at = check_wait.map_or(step_deadline, |check_wait| {
                step_deadline.min(Instant::now() + check_wait)
            });
            match socket_step(&self.socket, wake_at) {
                Err(step_error) if is_io_timeout(&step_error) && wake_at < step_deadline => {
                    check_wait = self.engine.check_waiting_link(&mut seen_read_count);
                }
                step_result => return self.resolve_unanswered_step(step_result),
            }
        }
    }

    /// Give back `step_result`, or, for a step that failed or met the end of
    /// the stream while desk never got the call or refused it, an error that
    /// carries a [`CallNotSentError`]. An interrupted step passes through.
    fn resolve_unanswered_step(&self, step_result: io::Result<usize>) -> io::Result<usize> {
        let is_unanswered = match &step_result {
            Ok(step_byte_count) => *step_byte_count == 0,
            Err(step_error) => step_error.kind() != io::ErrorKind::Interrupted,
        };
        if !is_unanswered {
            return step_result;
        }
        let delivery_state = self
            .engine
            .settle_unanswered_call_stream(self.stream_id, &self.call_delivery);
        let not_sent_reason = match delivery_state {
            CallDeliveryState::Sent => return step_result,
            CallDeliveryState::Refused(stream_refusal) => {
                CallNotSentReason::StreamRefused(stream_refusal)
            }
            CallDeliveryState::Unsent => match &step_result {
                Err(step_error) if is_io_timeout(step_error) => CallNotSentReason::SendWaitTimedOut,
                _ => CallNotSentReason::ConnectionEnded,
            },
        };
        Err(io::Error::other(CallNotSentError { not_sent_reason }))
    }
}

impl Read for CallStreamSocket {
    fn read(&mut self, read_buffer: &mut [u8]) -> io::Result<usize> {
        self.run_socket_step(|socket, deadline| socket.read_before(read_buffer, deadline))
    }
}

impl Write for CallStreamSocket {
    fn write(&mut self, call_bytes: &[u8]) -> io::Result<usize> {
        self.run_socket_step(|socket, deadline| socket.write_before(call_bytes, deadline))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// One file service connection from the viewer side: calls and one
/// watch stream over one TLS link.
pub struct FileServiceConnection {
    engine: ForwardStreamEngine,
    /// The address the dial opened on.
    reached_address: String,
    running_call_slots: Arc<RunningCallSlots>,
    /// The highest answer number that this connection read.
    last_answer_number: Arc<AtomicU64>,
    /// The watch of the address that the link leaves from.
    _link_address_watch: Option<AddressWatch>,
}

impl fmt::Debug for FileServiceConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileServiceConnection")
            .finish_non_exhaustive()
    }
}

/// Dial a file service connection to the first of `server_addresses` that
/// presents the expected certificate, as [`open_remote_connection`] states.
/// `server_addresses` holds at least one `host:port`.
///
/// `expected_certificate_fingerprint` is the fingerprint the
/// server's certificate must have. `connection_token` is the secret
/// of a whole-machine grant.
///
/// # Errors
/// [`FileServiceDialError::NotAdmitted`] when the server does not admit
/// the secret, or cannot read this release's request,
/// [`FileServiceDialError::Refused`] for every other refusal,
/// [`FileServiceDialError::Transport`] when the dial fails,
/// [`FileServiceDialError::UnexpectedFrame`] when the answer is no
/// file service frame, and [`FileServiceDialError::ConnectionClosed`]
/// when the stream engine cannot start.
pub fn dial_file_service_connection(
    server_addresses: &[String],
    expected_certificate_fingerprint: &str,
    connection_token: &ConnectionToken,
) -> Result<FileServiceConnection, FileServiceDialError> {
    dial_file_service_connection_until(
        server_addresses,
        expected_certificate_fingerprint,
        connection_token,
        Instant::now() + DIAL_TIMEOUT_DURATION,
    )
}

/// Dial and admit the file service link within the caller's deadline.
///
/// # Errors
/// Returns the same errors as [`dial_file_service_connection`].
pub fn dial_file_service_connection_until(
    server_addresses: &[String],
    expected_certificate_fingerprint: &str,
    connection_token: &ConnectionToken,
    deadline: Instant,
) -> Result<FileServiceConnection, FileServiceDialError> {
    let hello_frame = RemoteClientFrame::FileServiceHello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        connection_token: connection_token.clone(),
    };
    let dial_start = Instant::now();
    let OpenedRemoteConnection {
        frame_reader,
        frame_writer,
        opening_answer,
        reached_address,
        local_address,
    } = open_remote_connection(
        server_addresses,
        expected_certificate_fingerprint,
        &hello_frame,
        deadline.saturating_duration_since(Instant::now()),
        None,
        None,
        || {},
    )
    .map_err(FileServiceDialError::Transport)?;
    match opening_answer {
        RemoteServerFrame::FileServiceAdmitted { .. } => {
            let engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
                .map_err(|engine_error| {
                    FileServiceDialError::Transport(IpcError::Transport {
                        error_detail: engine_error.to_string(),
                    })
                })?;
            let Some(claimed_link_generation) = engine.claim_link_generation() else {
                engine.close_all();
                return Err(FileServiceDialError::ConnectionClosed);
            };
            let Some(link_generation) =
                engine.attach_link(claimed_link_generation, frame_reader, frame_writer)
            else {
                engine.close_all();
                return Err(FileServiceDialError::ConnectionClosed);
            };
            engine.measure_round_trip(dial_start.elapsed());
            Ok(FileServiceConnection {
                _link_address_watch: start_link_address_watch(
                    local_address,
                    &engine,
                    link_generation,
                ),
                engine,
                reached_address,
                running_call_slots: Arc::new(RunningCallSlots::new()),
                last_answer_number: Arc::default(),
            })
        }
        refused_answer => Err(
            match (
                find_lasting_refusal(&reached_address, &refused_answer),
                refused_answer,
            ) {
                (Some(lasting_refusal), _) => FileServiceDialError::NotAdmitted(lasting_refusal),
                (None, RemoteServerFrame::Refused { message, .. }) => {
                    FileServiceDialError::Refused { message }
                }
                (None, _) => FileServiceDialError::UnexpectedFrame,
            },
        ),
    }
}

impl FileServiceConnection {
    /// The address the dial opened on: one of the `server_addresses` it was
    /// given.
    #[must_use]
    pub fn get_reached_address(&self) -> &str {
        &self.reached_address
    }

    /// The round trip of the link, from
    /// [`ForwardStreamEngine::find_round_trip_duration`]. `None` before the
    /// first measure.
    #[must_use]
    pub fn find_round_trip_duration(&self) -> Option<Duration> {
        self.engine.find_round_trip_duration()
    }

    /// List the roots of the serving machine: one name list per root.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer: refused, connection ended, timed out, stream
    /// limit, or a malformed answer.
    pub fn list_root_path_name_lists(&self) -> Result<Vec<Vec<String>>, FileServiceCallError> {
        self.list_root_path_name_lists_until(Instant::now() + CALL_TIMEOUT_DURATION)
    }

    /// Run [`Self::list_root_path_name_lists`] within the caller's deadline.
    ///
    /// # Errors
    /// Returns the call error, or on expiry [`FileServiceCallError::CallTimedOut`]
    /// or [`CallNotSentReason::SlotWaitTimedOut`].
    pub fn list_root_path_name_lists_until(
        &self,
        deadline: Instant,
    ) -> Result<Vec<Vec<String>>, FileServiceCallError> {
        match self.run_simple_call(&FileServiceCall::ListRoots, deadline)? {
            FileServiceAnswer::Roots {
                root_path_name_lists,
            } => {
                if root_path_name_lists.len() == 1 && root_path_name_lists[0].is_empty() {
                    return Ok(root_path_name_lists);
                }
                let mut drives = std::collections::HashSet::new();
                for root in &root_path_name_lists {
                    let Ok(Some(letter)) = validate_path_names(root, true) else {
                        return Err(malformed_answer("invalid drive root"));
                    };
                    if root.len() != 1 || !drives.insert(letter) {
                        return Err(malformed_answer("invalid or repeated drive root"));
                    }
                }
                Ok(root_path_name_lists)
            }
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Read the attributes of the entry at `path_names`.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn read_entry_attributes(
        &self,
        path_names: &[String],
    ) -> Result<EntryAttributesAnswer, FileServiceCallError> {
        self.read_entry_attributes_until(path_names, Instant::now() + CALL_TIMEOUT_DURATION)
    }

    /// Run [`Self::read_entry_attributes`] within the caller's deadline.
    ///
    /// # Errors
    /// Returns the call error, or on expiry [`FileServiceCallError::CallTimedOut`]
    /// or [`CallNotSentReason::SlotWaitTimedOut`].
    pub fn read_entry_attributes_until(
        &self,
        path_names: &[String],
        deadline: Instant,
    ) -> Result<EntryAttributesAnswer, FileServiceCallError> {
        self.read_entry_state_until(path_names, deadline)?
            .entry_attributes_answer
            .ok_or(FileServiceCallError::Refused(FileServiceRefusal::NotFound))
    }

    /// Read what stands at `path_names`, and the folder that holds it, within
    /// the caller's deadline.
    ///
    /// # Errors
    /// Returns the call error, or on expiry [`FileServiceCallError::CallTimedOut`]
    /// or [`CallNotSentReason::SlotWaitTimedOut`]. A path whose folder does not
    /// stand is refused with `NotFound`.
    pub fn read_entry_state_until(
        &self,
        path_names: &[String],
        deadline: Instant,
    ) -> Result<EntryStateAnswer, FileServiceCallError> {
        let answer = self.run_simple_call(
            &FileServiceCall::ReadAttributes {
                path_names: path_names.to_vec(),
            },
            deadline,
        )?;
        build_entry_state_answer(path_names, answer)
    }

    /// List the folder at `path_names`. `has_drive_roots` is true on a
    /// serving machine with drive roots. The answer holds the
    /// requested folder whole, then each whole subfolder it carries.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its whole answer; a stream that ends before the listing-end
    /// record reads as [`FileServiceCallError::ConnectionEnded`].
    pub fn list_folder(
        &self,
        path_names: &[String],
        has_drive_roots: bool,
    ) -> Result<Vec<ListedFolder>, FileServiceCallError> {
        self.list_folder_until(
            path_names,
            has_drive_roots,
            None,
            false,
            Instant::now() + CALL_TIMEOUT_DURATION,
            &CallUrgency::FOREGROUND,
        )
    }

    /// Run [`Self::list_folder`] at `call_urgency` within the caller's
    /// deadline. A folder with
    /// more than `maximum_entry_count` entries is refused with
    /// `TooManyEntries`; `None` lists a folder of every size. With
    /// `should_include_subfolders`, the answer carries the subfolders too,
    /// whether or not the folder's parent was listed just before.
    ///
    /// # Errors
    /// Returns the call error, or on expiry [`FileServiceCallError::CallTimedOut`]
    /// or [`CallNotSentReason::SlotWaitTimedOut`].
    pub fn list_folder_until(
        &self,
        path_names: &[String],
        has_drive_roots: bool,
        maximum_entry_count: Option<u64>,
        should_include_subfolders: bool,
        deadline: Instant,
        call_urgency: &CallUrgency,
    ) -> Result<Vec<ListedFolder>, FileServiceCallError> {
        let canonical_path_names = canonical_requested_path(path_names, has_drive_roots)?;
        let call_stream = self.open_call_stream(
            &FileServiceCall::ListFolder {
                path_names: canonical_path_names.clone(),
                maximum_entry_count,
                should_include_subfolders,
            },
            deadline,
            call_urgency,
        )?;
        read_listing(call_stream, &self.last_answer_number, &canonical_path_names)
    }

    /// Read the first [`MAX_SMALL_FILE_BYTE_COUNT`] bytes of each file of
    /// `folders` with one call at `call_urgency`. `note_file` gets each file as
    /// its answer arrives, in the order of the call: the path, and the range
    /// answer with the bytes, or the refusal. Each read of the call has a
    /// separate idle timeout.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends before the answer of
    /// the last file. `note_file` got each file before that.
    pub fn read_small_files(
        &self,
        folders: &[SmallFilesOfFolder],
        call_urgency: &CallUrgency,
        mut note_file: impl FnMut(&[String], Result<(FileRangeAnswer, &[u8]), FileServiceRefusal>),
    ) -> Result<(), FileServiceCallError> {
        let mut call_stream = self.open_call_stream(
            &FileServiceCall::ReadSmallFiles {
                folders: folders.to_vec(),
            },
            Instant::now() + CALL_TIMEOUT_DURATION,
            call_urgency,
        )?;
        call_stream.deadline = None;
        read_small_file_answers(
            &mut call_stream,
            &self.last_answer_number,
            folders,
            &mut note_file,
        )
    }

    /// Read one byte range of the file at `path_names`, writing the
    /// bytes to `output_writer` as they arrive. The answer reports
    /// the file version from before the bytes and the version from
    /// after them; unequal versions name a read the file changed
    /// during, and the bytes stand written all the same. The answer also
    /// reports how many of the written bytes are the file's.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its whole answer. Bytes already written stay written.
    pub fn read_byte_range(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        byte_count: u64,
        output_writer: &mut dyn Write,
    ) -> Result<FileRangeAnswer, FileServiceCallError> {
        self.read_byte_range_until(
            path_names,
            start_offset_byte_count,
            byte_count,
            output_writer,
            None,
            &CallUrgency::FOREGROUND,
        )
    }

    /// Run [`Self::read_byte_range`] at `call_urgency` within the caller's
    /// deadline. With `None`, each read has a separate idle timeout.
    ///
    /// # Errors
    /// Returns the call error, or on expiry [`FileServiceCallError::CallTimedOut`]
    /// or [`CallNotSentReason::SlotWaitTimedOut`].
    pub fn read_byte_range_until(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        byte_count: u64,
        output_writer: &mut dyn Write,
        deadline: Option<Instant>,
        call_urgency: &CallUrgency,
    ) -> Result<FileRangeAnswer, FileServiceCallError> {
        let mut call_stream = self.open_call_stream(
            &FileServiceCall::ReadRange {
                path_names: path_names.to_vec(),
                start_offset_byte_count,
                byte_count,
            },
            deadline.unwrap_or_else(|| Instant::now() + CALL_TIMEOUT_DURATION),
            call_urgency,
        )?;
        call_stream.deadline = deadline;
        read_range_answer(
            &mut call_stream,
            &self.last_answer_number,
            byte_count,
            output_writer,
        )
    }

    /// Read the contained target names of the link at `path_names`.
    /// `None` means the target names no place inside the session
    /// folder space.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn read_link_target_names(
        &self,
        path_names: &[String],
    ) -> Result<Option<Vec<String>>, FileServiceCallError> {
        self.read_link_target_names_until(path_names, Instant::now() + CALL_TIMEOUT_DURATION)
    }

    /// Run [`Self::read_link_target_names`] within the caller's deadline.
    ///
    /// # Errors
    /// Returns the call error, or on expiry [`FileServiceCallError::CallTimedOut`]
    /// or [`CallNotSentReason::SlotWaitTimedOut`].
    pub fn read_link_target_names_until(
        &self,
        path_names: &[String],
        deadline: Instant,
    ) -> Result<Option<Vec<String>>, FileServiceCallError> {
        match self.run_simple_call(
            &FileServiceCall::ReadLink {
                path_names: path_names.to_vec(),
            },
            deadline,
        )? {
            FileServiceAnswer::LinkTarget {
                contained_link_target_names,
            } => Ok(contained_link_target_names),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Write the file at `path_names` in place: the call record,
    /// then the raw bytes of `written_ranges` in range order, then
    /// the end of the write direction. Returns the file's attributes
    /// after the write.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn write_session_file(
        &self,
        path_names: &[String],
        base_version: &str,
        file_length_bytes: u64,
        written_ranges: &[WrittenRange],
        range_bytes: &[u8],
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        let mut range_bytes_offset = 0usize;
        self.write_session_file_streamed(
            path_names,
            base_version,
            file_length_bytes,
            written_ranges,
            EntryTimes::default(),
            |chunk_bytes| {
                let remaining_byte_count = range_bytes.len().saturating_sub(range_bytes_offset);
                let fill_byte_count = chunk_bytes.len().min(remaining_byte_count);
                chunk_bytes[..fill_byte_count].copy_from_slice(
                    &range_bytes[range_bytes_offset..range_bytes_offset + fill_byte_count],
                );
                range_bytes_offset += fill_byte_count;
                Ok(fill_byte_count)
            },
        )
        .map_err(|stream_error| match stream_error {
            FileServiceStreamWriteError::Call(call_error) => call_error,
            FileServiceStreamWriteError::Undone { refusal, .. } => {
                FileServiceCallError::Refused(refusal)
            }
            FileServiceStreamWriteError::BodyRead(body_error) => {
                if body_error.kind() == io::ErrorKind::UnexpectedEof {
                    FileServiceCallError::MalformedAnswer {
                        error_detail: "the write range bytes ended early".to_string(),
                    }
                } else {
                    call_read_error(&body_error)
                }
            }
        })
    }

    /// Write the file at `path_names` in place, filling the range
    /// bytes in chunks through `fill_source`, and give it `entry_times`.
    /// Returns the file's attributes after the write.
    ///
    /// # Errors
    /// [`FileServiceStreamWriteError::Call`] for every way the call
    /// ends without its answer,
    /// [`FileServiceStreamWriteError::Undone`] when the file has a new
    /// version and its old bytes, and
    /// [`FileServiceStreamWriteError::BodyRead`] when the source
    /// cannot supply the expected bytes.
    pub fn write_session_file_streamed<FillSource>(
        &self,
        path_names: &[String],
        base_version: &str,
        file_length_bytes: u64,
        written_ranges: &[WrittenRange],
        entry_times: EntryTimes,
        mut fill_source: FillSource,
    ) -> Result<FileServiceAttributes, FileServiceStreamWriteError>
    where
        FillSource: FnMut(&mut [u8]) -> io::Result<usize>,
    {
        let expected_byte_count = written_ranges
            .iter()
            .try_fold(0u64, |total_byte_count, written_range| {
                total_byte_count.checked_add(written_range.byte_count)
            })
            .ok_or_else(|| {
                FileServiceStreamWriteError::Call(FileServiceCallError::MalformedAnswer {
                    error_detail: "the write range total overflows".to_string(),
                })
            })?;
        let mut call_stream = self
            .open_call_stream_raw(
                &FileServiceCall::WriteSessionFile {
                    path_names: path_names.to_vec(),
                    base_version: base_version.to_string(),
                    file_length_bytes,
                    written_ranges: written_ranges.to_vec(),
                    entry_times,
                },
                Instant::now() + CALL_TIMEOUT_DURATION,
                &CallUrgency::FOREGROUND,
            )
            .map_err(FileServiceStreamWriteError::Call)?;
        call_stream.deadline = None;
        let mut sent_byte_count = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        while sent_byte_count < expected_byte_count {
            let fill_request_byte_count =
                (expected_byte_count - sent_byte_count).min(buffer.len() as u64) as usize;
            let filled_byte_count = fill_source(&mut buffer[..fill_request_byte_count])
                .map_err(FileServiceStreamWriteError::BodyRead)?;
            if filled_byte_count == 0 || filled_byte_count > fill_request_byte_count {
                return Err(FileServiceStreamWriteError::BodyRead(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the write range source supplied an invalid byte count",
                )));
            }
            call_stream
                .write_all(&buffer[..filled_byte_count])
                .map_err(|write_error| {
                    FileServiceStreamWriteError::Call(call_read_error(&write_error))
                })?;
            sent_byte_count += filled_byte_count as u64;
        }
        let _ = call_stream.socket.shutdown_write();
        let answer = read_answer(&mut call_stream, &self.last_answer_number)
            .map_err(FileServiceStreamWriteError::Call)?;
        match answer {
            FileServiceAnswer::Saved { attributes } => Ok(attributes),
            FileServiceAnswer::Refused { refusal } => Err(FileServiceStreamWriteError::Call(
                FileServiceCallError::Refused(refusal),
            )),
            FileServiceAnswer::SaveUndone {
                refusal,
                restored_attributes,
            } => Err(FileServiceStreamWriteError::Undone {
                refusal,
                restored_attributes: Box::new(restored_attributes),
            }),
            unexpected_answer => Err(FileServiceStreamWriteError::Call(unexpected_answer_error(
                &unexpected_answer,
            ))),
        }
    }

    /// Create one empty regular file at `path_names`, as the create
    /// `create_request_id` ([`FileServiceCall::CreateFile`]). Returns the
    /// new entry's attributes.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn create_file(
        &self,
        path_names: &[String],
        unix_mode: u32,
        create_request_id: CreateRequestId,
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::CreateFile {
            path_names: path_names.to_vec(),
            unix_mode,
            create_request_id,
        })
    }

    /// The attributes of the entry that the create `create_request_id` made
    /// at `path_names`, by the rules of [`FileServiceCall::FindCreatedFile`].
    /// `None` when the serving machine answers `NotFound`.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer, and every other refusal.
    pub fn find_created_file(
        &self,
        path_names: &[String],
        create_request_id: CreateRequestId,
    ) -> Result<Option<FileServiceAttributes>, FileServiceCallError> {
        match self.run_attributes_call(&FileServiceCall::FindCreatedFile {
            path_names: path_names.to_vec(),
            create_request_id,
        }) {
            Ok(attributes) => Ok(Some(attributes)),
            Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => Ok(None),
            Err(call_error) => Err(call_error),
        }
    }

    /// Create one folder at `path_names`, as the create `create_request_id`
    /// ([`FileServiceCall::CreateFolder`]). Returns the new folder, by the
    /// rules of [`FileServiceAnswer::FolderCreated`].
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn create_folder(
        &self,
        path_names: &[String],
        unix_mode: u32,
        create_request_id: CreateRequestId,
    ) -> Result<FolderWatchState, FileServiceCallError> {
        match self.run_simple_call(
            &FileServiceCall::CreateFolder {
                path_names: path_names.to_vec(),
                unix_mode,
                create_request_id,
            },
            Instant::now() + CALL_TIMEOUT_DURATION,
        )? {
            FileServiceAnswer::FolderCreated { folder } => Ok(folder),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Set the permission bits, the times, or both of the entry at
    /// `path_names`, by the rules of [`FileServiceCall::SetAttributes`]. With
    /// `known_version`, another entry than the one of that version answers
    /// [`FileServiceRefusal::Changed`].
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn set_attributes(
        &self,
        path_names: &[String],
        known_version: Option<&str>,
        unix_mode: Option<u32>,
        entry_times: EntryTimes,
    ) -> Result<AttributesSetAnswer, FileServiceCallError> {
        match self.run_simple_call(
            &FileServiceCall::SetAttributes {
                path_names: path_names.to_vec(),
                known_version: known_version.map(|version| version.to_string()),
                unix_mode,
                entry_times,
            },
            Instant::now() + CALL_TIMEOUT_DURATION,
        )? {
            FileServiceAnswer::AttributesSet {
                attributes,
                replaced_version,
            } => Ok(AttributesSetAnswer {
                attributes,
                replaced_version,
            }),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Create one symbolic link at `path_names`, as the create
    /// `create_request_id` ([`FileServiceCall::CreateLink`]). Returns the
    /// new entry's attributes.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn create_link(
        &self,
        path_names: &[String],
        link_target: &CreatedLinkTarget,
        create_request_id: CreateRequestId,
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::CreateLink {
            path_names: path_names.to_vec(),
            link_target: link_target.clone(),
            create_request_id,
        })
    }

    /// Delete the entry at `path_names`, which must still stand at
    /// `deleted_version`. `None` deletes an empty folder at any version.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn delete_entry(
        &self,
        path_names: &[String],
        deleted_version: Option<&str>,
    ) -> Result<(), FileServiceCallError> {
        match self.run_simple_call(
            &FileServiceCall::Delete {
                path_names: path_names.to_vec(),
                deleted_version: deleted_version.map(|version| version.to_string()),
            },
            Instant::now() + CALL_TIMEOUT_DURATION,
        )? {
            FileServiceAnswer::Deleted => Ok(()),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Rename the entry at `from_path_names` to `to_path_names`.
    /// `replaced_version` is `None` to refuse a standing destination. With
    /// `source_identity_key`, another entry at `from_path_names` answers
    /// `Changed`.
    /// Returns the destination entry's attributes.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn rename_entry(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
        replaced_version: Option<&str>,
        source_identity_key: Option<&str>,
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::Rename {
            from_path_names: from_path_names.to_vec(),
            to_path_names: to_path_names.to_vec(),
            replaced_version: replaced_version.map(|version| version.to_string()),
            source_identity_key: source_identity_key.map(|identity_key| identity_key.to_string()),
        })
    }

    /// Open the watch stream of this connection and hand back its
    /// client end, for reading watch records. The stream counts
    /// toward the connection's streams, not its running calls.
    ///
    /// # Errors
    /// [`FileServiceCallError::NotSent`] with
    /// [`CallNotSentReason::ConnectionEnded`] or
    /// [`CallNotSentReason::StreamLimitReached`] when the stream cannot open.
    pub fn open_watch_stream(&self) -> Result<StreamSocket, FileServiceCallError> {
        let build_connection_ended =
            |_| FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded);
        let (engine_end_socket, client_end_socket) =
            create_client_socket_pair().map_err(build_connection_ended)?;
        let split_socket =
            split_stream_socket(engine_end_socket).map_err(build_connection_ended)?;
        match self.engine.open_watch_stream(split_socket) {
            Ok(_) => {}
            Err(StreamOpenRefusal::StreamLimitReached) => {
                return Err(FileServiceCallError::NotSent(
                    CallNotSentReason::StreamLimitReached,
                ));
            }
            Err(StreamOpenRefusal::NotReady { .. } | StreamOpenRefusal::EngineClosed { .. }) => {
                return Err(FileServiceCallError::NotSent(
                    CallNotSentReason::ConnectionEnded,
                ));
            }
        }
        Ok(client_end_socket)
    }

    /// The highest answer number that this connection read. It rises before the
    /// call of the answer returns. 0 before the first answer.
    #[must_use]
    pub fn share_last_answer_number(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.last_answer_number)
    }

    /// The stream engine of this connection.
    #[must_use]
    pub fn get_engine(&self) -> &ForwardStreamEngine {
        &self.engine
    }

    /// Whether desk went silent on this link, as
    /// [`ForwardStreamEngine::is_link_silent`] states.
    #[must_use]
    pub fn is_link_silent(&self) -> bool {
        self.engine.is_link_silent()
    }

    /// Wake all callers and close the link without waiting for the peer.
    pub fn close(&self) {
        self.running_call_slots.close();
        self.engine.close_all();
    }

    fn run_attributes_call(
        &self,
        call: &FileServiceCall,
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        match self.run_simple_call(call, Instant::now() + CALL_TIMEOUT_DURATION)? {
            FileServiceAnswer::Attributes { attributes, .. } => Ok(attributes),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    fn run_simple_call(
        &self,
        call: &FileServiceCall,
        deadline: Instant,
    ) -> Result<FileServiceAnswer, FileServiceCallError> {
        let mut call_stream = self.open_call_stream(call, deadline, &CallUrgency::FOREGROUND)?;
        let answer = read_answer(&mut call_stream, &self.last_answer_number)?;
        match answer {
            FileServiceAnswer::Refused { refusal } => Err(FileServiceCallError::Refused(refusal)),
            other_answer => Ok(other_answer),
        }
    }

    fn open_call_stream(
        &self,
        call: &FileServiceCall,
        deadline: Instant,
        call_urgency: &CallUrgency,
    ) -> Result<CallStreamSocket, FileServiceCallError> {
        let call_stream = self.open_call_stream_raw(call, deadline, call_urgency)?;
        let _ = call_stream.socket.shutdown_write();
        Ok(call_stream)
    }

    /// Open the stream of `call` at `call_urgency`. The frame that opens the
    /// stream carries the call. A background call records its open stream
    /// until the stream ends.
    fn open_call_stream_raw(
        &self,
        call: &FileServiceCall,
        deadline: Instant,
        call_urgency: &CallUrgency,
    ) -> Result<CallStreamSocket, FileServiceCallError> {
        check_call_record_length(call)?;
        let _slot_guard = self.running_call_slots.acquire(deadline)?;
        let build_connection_ended =
            |_| FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded);
        let (engine_end_socket, client_end_socket) =
            create_client_socket_pair().map_err(build_connection_ended)?;
        #[cfg(unix)]
        client_end_socket
            .set_non_blocking(true)
            .map_err(build_connection_ended)?;
        let split_socket =
            split_stream_socket(engine_end_socket).map_err(build_connection_ended)?;
        let mut background_call = call_urgency
            .background_call
            .as_deref()
            .map(lock_background_call);
        let stream_urgency = match &background_call {
            Some(background_call) if !background_call.is_raised => StreamUrgency::Background,
            _ => StreamUrgency::Foreground,
        };
        let (stream_id, call_delivery) =
            match self
                .engine
                .open_call_stream(split_socket, stream_urgency, call.clone())
            {
                Ok(opened_call_stream) => opened_call_stream,
                Err(StreamOpenRefusal::StreamLimitReached) => {
                    return Err(FileServiceCallError::NotSent(
                        CallNotSentReason::StreamLimitReached,
                    ));
                }
                Err(
                    StreamOpenRefusal::NotReady { .. } | StreamOpenRefusal::EngineClosed { .. },
                ) => {
                    return Err(FileServiceCallError::NotSent(
                        CallNotSentReason::ConnectionEnded,
                    ));
                }
            };
        if let Some(background_call) = &mut background_call {
            background_call.open_stream = Some((self.engine.clone(), stream_id));
        }
        drop(background_call);
        Ok(CallStreamSocket {
            socket: client_end_socket,
            engine: self.engine.clone(),
            stream_id,
            call_delivery,
            deadline: Some(deadline),
            call_urgency: call_urgency.clone(),
            _slot_guard,
        })
    }
}

/// Refuse a call whose record form is longer than
/// [`MAX_CALL_RECORD_BYTE_COUNT`] before any stream opens: a
/// `WriteSessionFile` call with [`FileServiceRefusal::InvalidWrittenRanges`],
/// every other call with [`FileServiceRefusal::InvalidName`].
fn check_call_record_length(call: &FileServiceCall) -> Result<(), FileServiceCallError> {
    let mut call_record = Vec::new();
    let refusal = match call {
        FileServiceCall::WriteSessionFile { .. } => FileServiceRefusal::InvalidWrittenRanges,
        _ => FileServiceRefusal::InvalidName,
    };
    if write_file_service_record(&mut call_record, call).is_err()
        || call_record.len() > size_of::<u32>() + MAX_CALL_RECORD_BYTE_COUNT as usize
    {
        return Err(FileServiceCallError::Refused(refusal));
    }
    Ok(())
}

impl Drop for FileServiceConnection {
    fn drop(&mut self) {
        self.close();
    }
}

fn malformed_answer(detail: &str) -> FileServiceCallError {
    FileServiceCallError::MalformedAnswer {
        error_detail: detail.to_string(),
    }
}

/// Read one answer record, and raise `last_answer_number` to its number.
fn read_answer(
    reader: &mut impl Read,
    last_answer_number: &AtomicU64,
) -> Result<FileServiceAnswer, FileServiceCallError> {
    let NumberedAnswer {
        answer_number,
        answer,
    } = read_file_service_record(reader).map_err(|read_error| call_read_error(&read_error))?;
    last_answer_number.fetch_max(answer_number, Ordering::SeqCst);
    Ok(answer)
}

fn read_range_answer(
    call_stream: &mut impl Read,
    last_answer_number: &AtomicU64,
    byte_count: u64,
    output_writer: &mut dyn Write,
) -> Result<FileRangeAnswer, FileServiceCallError> {
    let head_answer = read_answer(call_stream, last_answer_number)?;
    let (head_file_version, announced_byte_count) = match head_answer {
        FileServiceAnswer::RangeHead {
            file_version,
            byte_count: announced_byte_count,
        } => (file_version, announced_byte_count),
        FileServiceAnswer::Refused { refusal } => {
            return Err(FileServiceCallError::Refused(refusal));
        }
        unexpected_answer => return Err(unexpected_answer_error(&unexpected_answer)),
    };
    if announced_byte_count > byte_count {
        return Err(malformed_answer("range exceeds the requested byte count"));
    }
    let mut remaining_byte_count = announced_byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = call_stream
            .read(&mut transfer_buffer[..wanted_byte_count])
            .map_err(|read_error| call_read_error(&read_error))?;
        if read_byte_count == 0 {
            return Err(FileServiceCallError::ConnectionEnded);
        }
        output_writer
            .write_all(&transfer_buffer[..read_byte_count])
            .map_err(|_| FileServiceCallError::ConnectionEnded)?;
        remaining_byte_count -= read_byte_count as u64;
    }
    let trailer_answer = read_answer(call_stream, last_answer_number)?;
    match trailer_answer {
        FileServiceAnswer::RangeTrailer {
            file_byte_count, ..
        } if file_byte_count > announced_byte_count => Err(malformed_answer(
            "the file gave more bytes than the announced count",
        )),
        FileServiceAnswer::RangeTrailer {
            file_version,
            file_byte_count,
        } => Ok(FileRangeAnswer {
            head_file_version,
            trailer_file_version: file_version,
            byte_count_read: file_byte_count,
        }),
        FileServiceAnswer::Refused { refusal } => Err(FileServiceCallError::Refused(refusal)),
        unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
    }
}

/// Read the range answer of each file of `folders`, and hand it to `note_file`.
///
/// # Errors
/// [`FileServiceCallError`] for every way the call ends before the answer of the
/// last file.
fn read_small_file_answers(
    call_stream: &mut impl Read,
    last_answer_number: &AtomicU64,
    folders: &[SmallFilesOfFolder],
    note_file: &mut impl FnMut(&[String], Result<(FileRangeAnswer, &[u8]), FileServiceRefusal>),
) -> Result<(), FileServiceCallError> {
    let mut file_bytes = Vec::new();
    for folder in folders {
        let mut path_names = folder.folder_path_names.clone();
        for file_name in &folder.file_names {
            path_names.push(file_name.clone());
            file_bytes.clear();
            match read_range_answer(
                call_stream,
                last_answer_number,
                MAX_SMALL_FILE_BYTE_COUNT,
                &mut file_bytes,
            ) {
                Ok(range_answer) => note_file(&path_names, Ok((range_answer, &file_bytes))),
                Err(FileServiceCallError::Refused(refusal)) => note_file(&path_names, Err(refusal)),
                Err(call_error) => return Err(call_error),
            }
            path_names.pop();
        }
    }
    Ok(())
}

fn canonical_requested_path(
    path_names: &[String],
    has_drive_roots: bool,
) -> Result<Vec<String>, FileServiceCallError> {
    let drive_letter =
        validate_path_names(path_names, has_drive_roots).map_err(FileServiceCallError::Refused)?;
    let mut canonical_path_names = path_names.to_vec();
    if let Some(drive_letter) = drive_letter {
        if let Some(first_name) = canonical_path_names.first_mut() {
            *first_name = drive_letter.to_string();
        }
    }
    Ok(canonical_path_names)
}

/// What `answer` says about the entry at `path_names`. The empty path names the
/// root, which has no stored name.
///
/// # Errors
/// [`FileServiceCallError::MalformedAnswer`] for a stored name that breaks a name
/// rule, and for an answer of another call.
fn build_entry_state_answer(
    path_names: &[String],
    answer: FileServiceAnswer,
) -> Result<EntryStateAnswer, FileServiceCallError> {
    match answer {
        FileServiceAnswer::Attributes {
            entry_name,
            attributes,
            parent_folder: Some(parent_folder),
        } => {
            let is_valid_name = if path_names.is_empty() {
                entry_name.is_empty()
            } else {
                validate_path_names(std::slice::from_ref(&entry_name), false).is_ok()
            };
            if !is_valid_name {
                return Err(malformed_answer("invalid entry name"));
            }
            Ok(EntryStateAnswer {
                entry_attributes_answer: Some(EntryAttributesAnswer {
                    entry_name,
                    attributes,
                }),
                parent_folder: *parent_folder,
            })
        }
        FileServiceAnswer::EntryAbsent { parent_folder } => Ok(EntryStateAnswer {
            entry_attributes_answer: None,
            parent_folder,
        }),
        unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
    }
}

fn read_listing(
    mut reader: impl Read,
    last_answer_number: &AtomicU64,
    requested_path: &[String],
) -> Result<Vec<ListedFolder>, FileServiceCallError> {
    let mut listed_folders = Vec::new();
    let mut completed_paths = std::collections::HashSet::new();
    let mut pending_path = None;
    let mut stored_names = std::collections::HashSet::new();
    let mut pending_entries = Vec::new();
    let mut pending_names = Vec::new();
    let mut remaining_subfolder_entry_count = MAX_SUBFOLDER_ENTRY_COUNT;
    loop {
        let answer = read_answer(&mut reader, last_answer_number)?;
        match answer {
            FileServiceAnswer::FolderEntries {
                folder_path_names,
                entries,
                unrepresentable_entry_names,
            } => {
                let count = entries.len() + unrepresentable_entry_names.len();
                if count == 0 || count > MAX_LISTED_NAME_COUNT_PER_RECORD {
                    return Err(malformed_answer("invalid listing name count"));
                }
                if pending_path
                    .as_ref()
                    .is_some_and(|path| path != &folder_path_names)
                {
                    return Err(malformed_answer("folder changed before FolderListed"));
                }
                for listed_entry in &entries {
                    validate_path_names(std::slice::from_ref(&listed_entry.entry_name), false)
                        .map_err(|_| malformed_answer("invalid listed name"))?;
                    if !stored_names.insert(listed_entry.entry_name.clone()) {
                        return Err(malformed_answer("repeated listed name"));
                    }
                }
                if unrepresentable_entry_names
                    .iter()
                    .any(|entry_name| entry_name.len() > MAX_UNREPRESENTABLE_NAME_BYTE_COUNT)
                {
                    return Err(malformed_answer("an unrepresentable name is too long"));
                }
                pending_path = Some(folder_path_names);
                pending_entries.extend(entries);
                pending_names.extend(unrepresentable_entry_names);
            }
            FileServiceAnswer::FolderListed {
                folder_path_names,
                folder,
            } => {
                let is_requested_folder = listed_folders.is_empty();
                let folder_entry_count = pending_entries.len() + pending_names.len();
                if pending_path
                    .take()
                    .is_some_and(|path| path != folder_path_names)
                    || (is_requested_folder && folder_path_names != requested_path)
                    || !folder_path_names.starts_with(requested_path)
                    || validate_path_names(&folder_path_names, false).is_err()
                    || !completed_paths.insert(folder_path_names.clone())
                {
                    return Err(malformed_answer("invalid or repeated listed folder"));
                }
                if is_requested_folder {
                    remaining_subfolder_entry_count =
                        remaining_subfolder_entry_count.saturating_sub(folder_entry_count);
                } else {
                    if folder_entry_count > remaining_subfolder_entry_count {
                        return Err(malformed_answer("subtree exceeds the entry count"));
                    }
                    remaining_subfolder_entry_count -= folder_entry_count;
                }
                stored_names.clear();
                listed_folders.push(ListedFolder {
                    folder_path_names,
                    folder,
                    entries: std::mem::take(&mut pending_entries),
                    unrepresentable_entry_names: std::mem::take(&mut pending_names),
                });
            }
            FileServiceAnswer::ListingEnd
                if !listed_folders.is_empty() && pending_path.is_none() =>
            {
                return Ok(listed_folders)
            }
            FileServiceAnswer::Refused { refusal } => {
                return Err(FileServiceCallError::Refused(refusal))
            }
            unexpected => return Err(unexpected_answer_error(&unexpected)),
        }
    }
}

fn unexpected_answer_error(answer: &FileServiceAnswer) -> FileServiceCallError {
    let variant_name = match answer {
        FileServiceAnswer::Roots { .. } => "Roots",
        FileServiceAnswer::Attributes { .. } => "Attributes",
        FileServiceAnswer::EntryAbsent { .. } => "EntryAbsent",
        FileServiceAnswer::FolderEntries { .. } => "FolderEntries",
        FileServiceAnswer::FolderListed { .. } => "FolderListed",
        FileServiceAnswer::ListingEnd => "ListingEnd",
        FileServiceAnswer::RangeHead { .. } => "RangeHead",
        FileServiceAnswer::RangeTrailer { .. } => "RangeTrailer",
        FileServiceAnswer::LinkTarget { .. } => "LinkTarget",
        FileServiceAnswer::AttributesSet { .. } => "AttributesSet",
        FileServiceAnswer::Saved { .. } => "Saved",
        FileServiceAnswer::FolderCreated { .. } => "FolderCreated",
        FileServiceAnswer::SaveUndone { .. } => "SaveUndone",
        FileServiceAnswer::Deleted => "Deleted",
        FileServiceAnswer::Refused { .. } => "Refused",
    };
    FileServiceCallError::MalformedAnswer {
        error_detail: format!("unexpected answer variant {variant_name}"),
    }
}

fn call_read_error(read_error: &io::Error) -> FileServiceCallError {
    let call_not_sent_error = read_error
        .get_ref()
        .and_then(|error_payload| error_payload.downcast_ref::<CallNotSentError>());
    if let Some(call_not_sent_error) = call_not_sent_error {
        return FileServiceCallError::NotSent(call_not_sent_error.not_sent_reason);
    }
    match read_error.kind() {
        io::ErrorKind::UnexpectedEof => FileServiceCallError::ConnectionEnded,
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => FileServiceCallError::CallTimedOut,
        io::ErrorKind::InvalidData => FileServiceCallError::MalformedAnswer {
            error_detail: read_error.to_string(),
        },
        _ => FileServiceCallError::ConnectionEnded,
    }
}
