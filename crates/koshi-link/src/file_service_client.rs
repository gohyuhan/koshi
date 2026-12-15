//! The viewer side of a file service connection: dial it with a
//! whole-machine grant, make read and change calls on it, open its
//! watch stream, and close it.
//!
//! One call is one call stream. The record of the call goes on the
//! stream, the write direction ends, and the answer records come
//! back. A byte range answer streams its bytes between a head record
//! and a trailer record. A folder listing answer streams one folder
//! at a time and ends with a listing-end record.
//!
//! At most [`MAX_RUNNING_CALL_COUNT`](koshi_ipc::file_service::MAX_RUNNING_CALL_COUNT)
//! calls hold a slot at once. A
//! call over that count waits in this client.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use koshi_ipc::error::IpcError;
use koshi_ipc::file_service::{
    read_file_service_record, write_file_service_record, CreatedLinkTarget, FileServiceAnswer,
    FileServiceAttributes, FileServiceCall, FileServiceEntry, FileServiceRefusal, WrittenRange,
    MAX_RUNNING_CALL_COUNT,
};
use koshi_ipc::forward_stream::{
    split_stream_socket, ForwardControlFrame, ForwardStreamEngine, ForwardStreamRole,
    StreamOpenRefusal, StreamSocket,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::{
    open_remote_connection, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION,
};

use crate::remote_client::DIAL_TIMEOUT_DURATION;

#[cfg(test)]
mod tests;

/// How long one client-side call read waits for its next bytes: 10 seconds.
const CALL_READ_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// How a file service dial ended without a connection.
#[derive(Debug)]
pub enum FileServiceDialError {
    /// The server refused the connection. `message` is the refusal
    /// sentence the server sent.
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

impl fmt::Display for FileServiceDialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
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
    /// The connection ended before the answer completed.
    ConnectionEnded,
    /// One read of the answer waited past its timeout.
    CallTimedOut,
    /// The connection already holds its stream limit.
    StreamLimitReached,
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
            FileServiceCallError::CallTimedOut => write!(formatter, "the call read timed out"),
            FileServiceCallError::StreamLimitReached => {
                write!(
                    formatter,
                    "the file service connection holds its stream limit"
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

impl std::error::Error for FileServiceCallError {}

/// One entry's stored name and attributes, as desk answered them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryAttributesAnswer {
    /// The entry's name as the serving machine stores it.
    pub entry_name: String,
    /// The entry's attributes.
    pub attributes: FileServiceAttributes,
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
    /// The number of the change watch on this folder for this
    /// connection, or `None` when no watch stands on the folder.
    pub change_watch_number: Option<u64>,
}

/// What one finished byte range read delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRangeAnswer {
    /// The file version from the head record, taken before the bytes.
    pub head_file_version: String,
    /// The file version from the trailer record, taken after the bytes.
    pub trailer_file_version: String,
    /// How many bytes the head record announced and the read delivered.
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

    fn acquire(self: &Arc<RunningCallSlots>) -> Option<RunningCallSlotGuard> {
        let mut running_call_state = self
            .running_call_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        loop {
            if running_call_state.is_closed {
                return None;
            }
            if running_call_state.running_call_count < MAX_RUNNING_CALL_COUNT {
                running_call_state.running_call_count += 1;
                return Some(RunningCallSlotGuard {
                    slots: Arc::clone(self),
                });
            }
            running_call_state = self
                .changed
                .wait(running_call_state)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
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
        second_end.set_read_timeout(Some(CALL_READ_TIMEOUT_DURATION))?;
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
        client_end.set_read_timeout(Some(CALL_READ_TIMEOUT_DURATION))?;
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

/// One open call: its client socket end and its running-call slot.
struct CallStreamSocket {
    socket: StreamSocket,
    _slot_guard: RunningCallSlotGuard,
}

impl Read for CallStreamSocket {
    fn read(&mut self, read_buffer: &mut [u8]) -> io::Result<usize> {
        self.socket.read(read_buffer)
    }
}

/// One file service connection from the viewer side: calls and one
/// watch stream over one TLS link.
pub struct FileServiceConnection {
    engine: ForwardStreamEngine,
    running_call_slots: Arc<RunningCallSlots>,
}

impl fmt::Debug for FileServiceConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileServiceConnection")
            .finish_non_exhaustive()
    }
}

/// Dial a file service connection to `server_address`.
///
/// `expected_certificate_fingerprint` is the fingerprint the
/// server's certificate must have. `connection_token` is the secret
/// of a whole-machine grant.
///
/// # Errors
/// [`FileServiceDialError::Refused`] when the server refuses the
/// secret, [`FileServiceDialError::Transport`] when the dial fails,
/// [`FileServiceDialError::UnexpectedFrame`] when the answer is no
/// file service frame, and [`FileServiceDialError::ConnectionClosed`]
/// when the stream engine cannot start.
pub fn dial_file_service_connection(
    server_address: &str,
    expected_certificate_fingerprint: &str,
    connection_token: &ConnectionToken,
) -> Result<FileServiceConnection, FileServiceDialError> {
    let hello_frame = RemoteClientFrame::FileServiceHello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        connection_token: connection_token.clone(),
    };
    let (frame_reader, frame_writer, opening_answer) = open_remote_connection(
        server_address,
        expected_certificate_fingerprint,
        &hello_frame,
        DIAL_TIMEOUT_DURATION,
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
            let Some(_) = engine.attach_link(claimed_link_generation, frame_reader, frame_writer)
            else {
                engine.close_all();
                return Err(FileServiceDialError::ConnectionClosed);
            };
            Ok(FileServiceConnection {
                engine,
                running_call_slots: Arc::new(RunningCallSlots::new()),
            })
        }
        RemoteServerFrame::Refused { message, .. } => {
            Err(FileServiceDialError::Refused { message })
        }
        _ => Err(FileServiceDialError::UnexpectedFrame),
    }
}

impl FileServiceConnection {
    /// List the roots of the serving machine: one name list per root.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer: refused, connection ended, timed out, stream
    /// limit, or a malformed answer.
    pub fn list_root_path_name_lists(&self) -> Result<Vec<Vec<String>>, FileServiceCallError> {
        match self.run_simple_call(&FileServiceCall::ListRoots)? {
            FileServiceAnswer::Roots {
                root_path_name_lists,
            } => Ok(root_path_name_lists),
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
        match self.run_simple_call(&FileServiceCall::ReadAttributes {
            path_names: path_names.to_vec(),
        })? {
            FileServiceAnswer::Attributes {
                entry_name,
                attributes,
            } => Ok(EntryAttributesAnswer {
                entry_name,
                attributes,
            }),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// List the folder at `path_names`. The answer holds the
    /// requested folder whole, then each whole subfolder it carries.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its whole answer; a stream that ends before the listing-end
    /// record reads as [`FileServiceCallError::ConnectionEnded`].
    pub fn list_folder(
        &self,
        path_names: &[String],
    ) -> Result<Vec<ListedFolder>, FileServiceCallError> {
        let mut call_stream = self.open_call_stream(&FileServiceCall::ListFolder {
            path_names: path_names.to_vec(),
        })?;
        let mut listed_folders: Vec<ListedFolder> = Vec::new();
        loop {
            let answer: FileServiceAnswer = read_file_service_record(&mut call_stream)
                .map_err(|read_error| call_read_error(&read_error))?;
            match answer {
                FileServiceAnswer::FolderEntries {
                    folder_path_names,
                    entries,
                    unrepresentable_entry_names,
                } => {
                    let listed_folder =
                        listed_folder_for_path(&mut listed_folders, folder_path_names);
                    listed_folder.entries.extend(entries);
                    listed_folder
                        .unrepresentable_entry_names
                        .extend(unrepresentable_entry_names);
                }
                FileServiceAnswer::FolderListed {
                    folder_path_names,
                    change_watch_number,
                } => {
                    let listed_folder =
                        listed_folder_for_path(&mut listed_folders, folder_path_names);
                    listed_folder.change_watch_number = change_watch_number;
                }
                FileServiceAnswer::ListingEnd => return Ok(listed_folders),
                FileServiceAnswer::Refused { refusal } => {
                    return Err(FileServiceCallError::Refused(refusal));
                }
                unexpected_answer => return Err(unexpected_answer_error(&unexpected_answer)),
            }
        }
    }

    /// Read one byte range of the file at `path_names`, writing the
    /// bytes to `output_writer` as they arrive. The answer reports
    /// the file version from before the bytes and the version from
    /// after them; unequal versions name a read the file changed
    /// during, and the bytes stand written all the same.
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
        let mut call_stream = self.open_call_stream(&FileServiceCall::ReadRange {
            path_names: path_names.to_vec(),
            start_offset_byte_count,
            byte_count,
        })?;
        let head_answer: FileServiceAnswer = read_file_service_record(&mut call_stream)
            .map_err(|read_error| call_read_error(&read_error))?;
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
        let trailer_answer: FileServiceAnswer = read_file_service_record(&mut call_stream)
            .map_err(|read_error| call_read_error(&read_error))?;
        match trailer_answer {
            FileServiceAnswer::RangeTrailer { file_version } => Ok(FileRangeAnswer {
                head_file_version,
                trailer_file_version: file_version,
                byte_count_read: announced_byte_count,
            }),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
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
        match self.run_simple_call(&FileServiceCall::ReadLink {
            path_names: path_names.to_vec(),
        })? {
            FileServiceAnswer::LinkTarget {
                contained_link_target_names,
            } => Ok(contained_link_target_names),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Write the file at `path_names` in place: the call record,
    /// then the raw bytes of `written_ranges` in range order, then
    /// the end of the write direction. Returns the file version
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
    ) -> Result<String, FileServiceCallError> {
        let mut call_stream = self.open_call_stream_raw(&FileServiceCall::WriteSessionFile {
            path_names: path_names.to_vec(),
            base_version: base_version.to_string(),
            file_length_bytes,
            written_ranges: written_ranges.to_vec(),
        })?;
        call_stream
            .socket
            .write_all(range_bytes)
            .map_err(|_| FileServiceCallError::ConnectionEnded)?;
        let _ = call_stream.socket.shutdown_write();
        let answer: FileServiceAnswer = read_file_service_record(&mut call_stream)
            .map_err(|read_error| call_read_error(&read_error))?;
        match answer {
            FileServiceAnswer::Saved { new_version } => Ok(new_version),
            FileServiceAnswer::Refused { refusal } => Err(FileServiceCallError::Refused(refusal)),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Create one empty regular file at `path_names`. Returns the
    /// new entry's attributes.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn create_file(
        &self,
        path_names: &[String],
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::CreateFile {
            path_names: path_names.to_vec(),
        })
    }

    /// Create one folder at `path_names`. Returns the new entry's
    /// attributes.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn create_folder(
        &self,
        path_names: &[String],
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::CreateFolder {
            path_names: path_names.to_vec(),
        })
    }

    /// Create one symbolic link at `path_names`. Returns the new
    /// entry's attributes.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn create_link(
        &self,
        path_names: &[String],
        link_target: &CreatedLinkTarget,
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::CreateLink {
            path_names: path_names.to_vec(),
            link_target: link_target.clone(),
        })
    }

    /// Delete the entry at `path_names`, which must still stand at
    /// `deleted_version`.
    ///
    /// # Errors
    /// [`FileServiceCallError`] for every way the call ends without
    /// its answer.
    pub fn delete_entry(
        &self,
        path_names: &[String],
        deleted_version: &str,
    ) -> Result<(), FileServiceCallError> {
        match self.run_simple_call(&FileServiceCall::Delete {
            path_names: path_names.to_vec(),
            deleted_version: deleted_version.to_string(),
        })? {
            FileServiceAnswer::Deleted => Ok(()),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    /// Rename the entry at `from_path_names` to `to_path_names`.
    /// `replaced_version` is `None` to refuse a standing destination.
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
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        self.run_attributes_call(&FileServiceCall::Rename {
            from_path_names: from_path_names.to_vec(),
            to_path_names: to_path_names.to_vec(),
            replaced_version: replaced_version.map(|version| version.to_string()),
        })
    }

    /// Open the watch stream of this connection and hand back its
    /// client end, for reading watch records. The stream counts
    /// toward the connection's streams, not its running calls.
    ///
    /// # Errors
    /// [`FileServiceCallError::ConnectionEnded`] or
    /// [`FileServiceCallError::StreamLimitReached`] when the stream
    /// cannot open.
    pub fn open_watch_stream(&self) -> Result<StreamSocket, FileServiceCallError> {
        let (engine_end_socket, client_end_socket) =
            create_client_socket_pair().map_err(|_| FileServiceCallError::ConnectionEnded)?;
        let split_socket = split_stream_socket(engine_end_socket)
            .map_err(|_| FileServiceCallError::ConnectionEnded)?;
        match self.engine.open_watch_stream(split_socket) {
            Ok(_) => {}
            Err(StreamOpenRefusal::StreamLimitReached) => {
                return Err(FileServiceCallError::StreamLimitReached);
            }
            Err(StreamOpenRefusal::NotReady { .. } | StreamOpenRefusal::EngineClosed { .. }) => {
                return Err(FileServiceCallError::ConnectionEnded);
            }
        }
        // No read timeout on the watch stream: the engine closes
        // the socket when the link ends, so the reader ends at EOF.
        client_end_socket
            .set_read_timeout(None)
            .map_err(|_| FileServiceCallError::ConnectionEnded)?;
        Ok(client_end_socket)
    }

    /// The stream engine of this connection.
    #[must_use]
    pub fn get_engine(&self) -> &ForwardStreamEngine {
        &self.engine
    }

    /// End the connection: wake every gated call, send the goodbye
    /// frame, wait for the control queue to empty, then close every
    /// stream.
    pub fn close(&self) {
        self.running_call_slots.close();
        self.engine
            .enqueue_control_frame(ForwardControlFrame::Goodbye);
        self.engine.wait_until_control_queue_empty();
        self.engine.close_all();
    }

    fn run_attributes_call(
        &self,
        call: &FileServiceCall,
    ) -> Result<FileServiceAttributes, FileServiceCallError> {
        match self.run_simple_call(call)? {
            FileServiceAnswer::Attributes { attributes, .. } => Ok(attributes),
            unexpected_answer => Err(unexpected_answer_error(&unexpected_answer)),
        }
    }

    fn run_simple_call(
        &self,
        call: &FileServiceCall,
    ) -> Result<FileServiceAnswer, FileServiceCallError> {
        let mut call_stream = self.open_call_stream(call)?;
        let answer: FileServiceAnswer = read_file_service_record(&mut call_stream)
            .map_err(|read_error| call_read_error(&read_error))?;
        match answer {
            FileServiceAnswer::Refused { refusal } => Err(FileServiceCallError::Refused(refusal)),
            other_answer => Ok(other_answer),
        }
    }

    fn open_call_stream(
        &self,
        call: &FileServiceCall,
    ) -> Result<CallStreamSocket, FileServiceCallError> {
        let call_stream = self.open_call_stream_raw(call)?;
        let _ = call_stream.socket.shutdown_write();
        Ok(call_stream)
    }

    fn open_call_stream_raw(
        &self,
        call: &FileServiceCall,
    ) -> Result<CallStreamSocket, FileServiceCallError> {
        let _slot_guard = self
            .running_call_slots
            .acquire()
            .ok_or(FileServiceCallError::ConnectionEnded)?;
        let (engine_end_socket, client_end_socket) =
            create_client_socket_pair().map_err(|_| FileServiceCallError::ConnectionEnded)?;
        let split_socket = split_stream_socket(engine_end_socket)
            .map_err(|_| FileServiceCallError::ConnectionEnded)?;
        match self.engine.open_call_stream(split_socket) {
            Ok(_) => {}
            Err(StreamOpenRefusal::StreamLimitReached) => {
                return Err(FileServiceCallError::StreamLimitReached);
            }
            Err(StreamOpenRefusal::NotReady { .. } | StreamOpenRefusal::EngineClosed { .. }) => {
                return Err(FileServiceCallError::ConnectionEnded);
            }
        }
        let mut client_end_socket = client_end_socket;
        write_file_service_record(&mut client_end_socket, call)
            .map_err(|_| FileServiceCallError::ConnectionEnded)?;
        Ok(CallStreamSocket {
            socket: client_end_socket,
            _slot_guard,
        })
    }
}

/// The listed folder for `folder_path_names` in `listed_folders`:
/// the standing one when the answer already carries it, else a new
/// folder appended at the end.
fn listed_folder_for_path(
    listed_folders: &mut Vec<ListedFolder>,
    folder_path_names: Vec<String>,
) -> &mut ListedFolder {
    // Records of one folder arrive together; the standing folder is the last one.
    if listed_folders
        .last()
        .is_some_and(|listed_folder| listed_folder.folder_path_names == folder_path_names)
    {
        return listed_folders.last_mut().expect("the last folder stands");
    }
    if let Some(listed_folder_position) = listed_folders
        .iter()
        .position(|listed_folder| listed_folder.folder_path_names == folder_path_names)
    {
        return &mut listed_folders[listed_folder_position];
    }
    listed_folders.push(ListedFolder {
        folder_path_names,
        entries: Vec::new(),
        unrepresentable_entry_names: Vec::new(),
        change_watch_number: None,
    });
    listed_folders.last_mut().expect("the pushed folder stands")
}

fn unexpected_answer_error(answer: &FileServiceAnswer) -> FileServiceCallError {
    let variant_name = match answer {
        FileServiceAnswer::Roots { .. } => "Roots",
        FileServiceAnswer::Attributes { .. } => "Attributes",
        FileServiceAnswer::FolderEntries { .. } => "FolderEntries",
        FileServiceAnswer::FolderListed { .. } => "FolderListed",
        FileServiceAnswer::ListingEnd => "ListingEnd",
        FileServiceAnswer::RangeHead { .. } => "RangeHead",
        FileServiceAnswer::RangeTrailer { .. } => "RangeTrailer",
        FileServiceAnswer::LinkTarget { .. } => "LinkTarget",
        FileServiceAnswer::Saved { .. } => "Saved",
        FileServiceAnswer::Deleted => "Deleted",
        FileServiceAnswer::Refused { .. } => "Refused",
    };
    FileServiceCallError::MalformedAnswer {
        error_detail: format!("unexpected answer variant {variant_name}"),
    }
}

fn call_read_error(read_error: &io::Error) -> FileServiceCallError {
    match read_error.kind() {
        io::ErrorKind::UnexpectedEof => FileServiceCallError::ConnectionEnded,
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => FileServiceCallError::CallTimedOut,
        io::ErrorKind::InvalidData => FileServiceCallError::MalformedAnswer {
            error_detail: read_error.to_string(),
        },
        _ => FileServiceCallError::ConnectionEnded,
    }
}
