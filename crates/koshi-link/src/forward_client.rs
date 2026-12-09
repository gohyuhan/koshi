//! The viewer side of a forward connection: dial it, open streams on it,
//! and return on it after a dropped link.
//!
//! [`dial_forward_connection`](crate::forward_client::dial_forward_connection) opens the TLS connection with a
//! `ForwardHello` and attaches the stream engine. [`ForwardConnection`](crate::forward_client::ForwardConnection)
//! reserves stream places, opens streams to ends on the session machine,
//! waits for the link to drop, and returns with the resume token the last
//! admitted answer carried.

use std::fmt;
use std::sync::{Arc, Mutex};

use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardControlFrame, ForwardStreamEngine, ForwardStreamRole,
    OpenStreamOutcome, StreamRefusal, StreamSocket,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::{
    open_remote_connection, ForwardCredential, ForwardReturn, RemoteClientFrame, RemoteServerFrame,
    MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION,
};

use crate::remote_client::DIAL_TIMEOUT_DURATION;

#[cfg(test)]
mod tests;

/// Why a forward dial or return failed.
#[derive(Debug)]
pub enum ForwardDialError {
    /// The server refused the connection. `message` is the refusal sentence
    /// the server sent.
    Refused {
        /// The refusal sentence the server sent.
        message: String,
    },
    /// The dial itself failed: the connect, the TLS handshake, or the
    /// opening frames.
    Transport(koshi_ipc::error::IpcError),
    /// The server answered the hello with a frame no forward dial expects.
    UnexpectedFrame,
    /// A return was asked on a connection whose link stands.
    LinkNotDropped,
    /// The connection is closed, or a return could not be prepared and the
    /// streams ended.
    ConnectionClosed,
}

impl fmt::Display for ForwardDialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForwardDialError::Refused { message } => write!(formatter, "{message}"),
            ForwardDialError::Transport(ipc_error) => write!(formatter, "{ipc_error}"),
            ForwardDialError::UnexpectedFrame => {
                write!(
                    formatter,
                    "the server answered the forward hello unexpectedly"
                )
            }
            ForwardDialError::LinkNotDropped => {
                write!(formatter, "the forward link has not dropped")
            }
            ForwardDialError::ConnectionClosed => {
                write!(formatter, "the forward connection is closed")
            }
        }
    }
}

impl std::error::Error for ForwardDialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ForwardDialError::Transport(ipc_error) => Some(ipc_error),
            _ => None,
        }
    }
}

/// Why opening one stream failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStreamError {
    /// The router refused the stream's end.
    Refused(StreamRefusal),
    /// The link dropped while the open was pending. The engine closed the
    /// stream's socket; open the stream again after a return.
    LinkDropped,
    /// The connection closed before the open resolved.
    Closed,
}

impl fmt::Display for OpenStreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenStreamError::Refused(stream_refusal) => {
                write!(
                    formatter,
                    "the router refused the stream: {stream_refusal:?}"
                )
            }
            OpenStreamError::LinkDropped => write!(formatter, "the forward link dropped"),
            OpenStreamError::Closed => write!(formatter, "the forward connection is closed"),
        }
    }
}

impl std::error::Error for OpenStreamError {}

/// How `return_after_drop` ended: the streams resumed on the new link, or
/// the router held nothing for the presented token and every stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardReturnOutcome {
    /// The router took the connection back; the streams continue.
    Resumed,
    /// The router held nothing for the presented token. Every stream ended
    /// and the connection is closed; dial again for a fresh connection.
    StreamsEnded,
}

/// Hands out stream identifiers: odd numbers, increasing, never reused on
/// one connection.
struct StreamIdAllocator {
    /// The next identifier to hand out.
    next_stream_id: u64,
}

impl StreamIdAllocator {
    fn new() -> StreamIdAllocator {
        StreamIdAllocator { next_stream_id: 1 }
    }

    /// The next identifier, or `None` past the largest odd `u32`.
    fn allocate(&mut self) -> Option<u32> {
        let stream_id = self.next_stream_id;
        if stream_id > u64::from(u32::MAX) {
            return None;
        }
        self.next_stream_id += 2;
        Some(stream_id as u32)
    }
}

/// One reserved place among the streams of a connection. The caller holds
/// it until its next local connection is accepted, then hands it to
/// [`ForwardConnection::open_stream`](crate::forward_client::ForwardConnection::open_stream). Dropping it gives the place back.
pub struct StreamPlace {
    engine: ForwardStreamEngine,
    stream_id: u32,
    is_place_live: bool,
}

impl StreamPlace {
    /// The stream identifier this place holds. `0` on a place reserved
    /// against a closed connection: no stream carries it.
    #[must_use]
    pub fn get_stream_id(&self) -> u32 {
        self.stream_id
    }
}

impl Drop for StreamPlace {
    fn drop(&mut self) {
        if self.is_place_live {
            self.engine.remove_reserved_stream(self.stream_id);
        }
    }
}

/// One forward connection from the viewer side: streams to ends on the
/// session machine over one TLS link at a time.
pub struct ForwardConnection {
    engine: ForwardStreamEngine,
    server_address: String,
    expected_certificate_fingerprint: String,
    stream_id_allocator: Arc<Mutex<StreamIdAllocator>>,
    forward_resume_token: Mutex<ConnectionToken>,
    link_generation: Mutex<u64>,
}

/// Dial a forward connection to `server_address`.
///
/// `expected_certificate_fingerprint` is the fingerprint the server's
/// certificate must have. `forward_credential` is the transfer ticket of a
/// live attach or the secret of a saved server's grant.
///
/// # Errors
/// [`ForwardDialError::Refused`] when the server refuses the credential,
/// [`ForwardDialError::Transport`] when the dial fails, and
/// [`ForwardDialError::UnexpectedFrame`] when the answer is no forward
/// frame.
pub fn dial_forward_connection(
    server_address: &str,
    expected_certificate_fingerprint: &str,
    forward_credential: ForwardCredential,
) -> Result<ForwardConnection, ForwardDialError> {
    let hello_frame = RemoteClientFrame::ForwardHello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        forward_credential,
        forward_return: None,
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
    .map_err(ForwardDialError::Transport)?;
    match opening_answer {
        RemoteServerFrame::ForwardAdmitted {
            forward_resume_token,
            ..
        } => {
            let engine = ForwardStreamEngine::new(ForwardStreamRole::Viewer, None);
            let Some(link_generation) = engine.attach_link(frame_reader, frame_writer) else {
                engine.close_all();
                return Err(ForwardDialError::ConnectionClosed);
            };
            Ok(ForwardConnection {
                engine,
                server_address: server_address.to_string(),
                expected_certificate_fingerprint: expected_certificate_fingerprint.to_string(),
                stream_id_allocator: Arc::new(Mutex::new(StreamIdAllocator::new())),
                forward_resume_token: Mutex::new(forward_resume_token),
                link_generation: Mutex::new(link_generation),
            })
        }
        RemoteServerFrame::Refused { message, .. } => Err(ForwardDialError::Refused { message }),
        _ => Err(ForwardDialError::UnexpectedFrame),
    }
}

impl ForwardConnection {
    /// Reserve one stream place. Blocks until the connection holds fewer
    /// than [`MAX_STREAM_COUNT_PER_CONNECTION`](koshi_ipc::forward_stream::MAX_STREAM_COUNT_PER_CONNECTION)
    /// streams, so a caller accepts its next local connection only when a
    /// place stands for it.
    ///
    /// A place reserved against a closed connection carries identifier `0`.
    /// Handing it to [`Self::open_stream`] fails with
    /// [`OpenStreamError::Closed`].
    #[must_use]
    pub fn reserve_stream_place(&self) -> StreamPlace {
        loop {
            if !self.engine.wait_for_stream_space() {
                return StreamPlace {
                    engine: self.engine.clone(),
                    stream_id: 0,
                    is_place_live: false,
                };
            }
            let stream_id = {
                let mut stream_id_allocator = self
                    .stream_id_allocator
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
                stream_id_allocator.allocate()
            };
            let Some(stream_id) = stream_id else {
                self.engine.close_all();
                return StreamPlace {
                    engine: self.engine.clone(),
                    stream_id: 0,
                    is_place_live: false,
                };
            };
            match self.engine.reserve_stream(stream_id) {
                Ok(()) => {
                    return StreamPlace {
                        engine: self.engine.clone(),
                        stream_id,
                        is_place_live: true,
                    };
                }
                Err(koshi_ipc::forward_stream::ReserveStreamError::Full) => continue,
                Err(koshi_ipc::forward_stream::ReserveStreamError::DuplicateStreamId) => {
                    continue;
                }
                Err(koshi_ipc::forward_stream::ReserveStreamError::Closed) => {
                    return StreamPlace {
                        engine: self.engine.clone(),
                        stream_id: 0,
                        is_place_live: false,
                    };
                }
            }
        }
    }

    /// Open the stream at `stream_place` to `connect_end` on the session
    /// machine, relaying `socket` on this machine.
    ///
    /// # Errors
    /// [`OpenStreamError::Refused`] when the router cannot connect the end,
    /// [`OpenStreamError::LinkDropped`] when the link drops while the open
    /// is pending (the engine closes `socket`), and
    /// [`OpenStreamError::Closed`] on a closed connection.
    ///
    /// Returns the stream identifier on success.
    pub fn open_stream(
        &self,
        stream_place: StreamPlace,
        connect_end: ForwardConnectEnd,
        socket: StreamSocket,
    ) -> Result<u32, OpenStreamError> {
        if !stream_place.is_place_live {
            return Err(OpenStreamError::Closed);
        }
        let stream_id = stream_place.get_stream_id();
        self.engine
            .open_stream_entry(stream_id, socket, connect_end);
        match self.engine.wait_for_open_outcome(stream_id) {
            OpenStreamOutcome::Opened => Ok(stream_id),
            OpenStreamOutcome::Refused(stream_refusal) => {
                Err(OpenStreamError::Refused(stream_refusal))
            }
            OpenStreamOutcome::LinkDropped => Err(OpenStreamError::LinkDropped),
            OpenStreamOutcome::Closed => Err(OpenStreamError::Closed),
        }
    }

    /// Block until the link that the last dial or return attached drops.
    pub fn wait_for_link_drop(&self) {
        let link_generation = *self
            .link_generation
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        self.engine.wait_for_link_drop(link_generation);
    }

    /// Dial again after the link dropped, presenting the resume token the
    /// last admitted answer carried and the written count of each stream
    /// this side still holds.
    ///
    /// # Errors
    /// [`ForwardDialError::LinkNotDropped`] while the link stands,
    /// [`ForwardDialError::Refused`] when the server refuses the credential
    /// (the streams stay held for another attempt),
    /// [`ForwardDialError::Transport`] when the dial fails (the streams
    /// stay held), [`ForwardDialError::UnexpectedFrame`] for an answer no
    /// forward dial expects, and [`ForwardDialError::ConnectionClosed`]
    /// when the connection has ended or a return could not be prepared.
    pub fn return_after_drop(
        &self,
        forward_credential: ForwardCredential,
    ) -> Result<ForwardReturnOutcome, ForwardDialError> {
        if self.engine.is_closed() {
            return Err(ForwardDialError::ConnectionClosed);
        }
        if self.engine.is_link_live() {
            return Err(ForwardDialError::LinkNotDropped);
        }
        let written_byte_counts = self.engine.list_written_byte_counts();
        let forward_resume_token = self
            .forward_resume_token
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone();
        let hello_frame = RemoteClientFrame::ForwardHello {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            forward_credential,
            forward_return: Some(ForwardReturn {
                forward_resume_token,
                written_byte_counts,
            }),
        };
        let (frame_reader, frame_writer, opening_answer) = open_remote_connection(
            &self.server_address,
            &self.expected_certificate_fingerprint,
            &hello_frame,
            DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .map_err(ForwardDialError::Transport)?;
        match opening_answer {
            RemoteServerFrame::ForwardAdmitted {
                forward_resume_token: new_forward_resume_token,
                resumed_streams,
                ..
            } => match resumed_streams {
                Some(router_written_byte_counts) => {
                    if self
                        .engine
                        .prepare_resume(&router_written_byte_counts)
                        .is_err()
                    {
                        self.engine.close_all();
                        return Err(ForwardDialError::ConnectionClosed);
                    }
                    let mut link_generation = self
                        .link_generation
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    let Some(attached_link_generation) =
                        self.engine.attach_link(frame_reader, frame_writer)
                    else {
                        return Err(ForwardDialError::ConnectionClosed);
                    };
                    *link_generation = attached_link_generation;
                    drop(link_generation);
                    *self
                        .forward_resume_token
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()) =
                        new_forward_resume_token;
                    Ok(ForwardReturnOutcome::Resumed)
                }
                None => {
                    self.engine.close_all();
                    *self
                        .forward_resume_token
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()) =
                        new_forward_resume_token;
                    Ok(ForwardReturnOutcome::StreamsEnded)
                }
            },
            RemoteServerFrame::Refused { message, .. } => {
                Err(ForwardDialError::Refused { message })
            }
            _ => Err(ForwardDialError::UnexpectedFrame),
        }
    }

    /// End the connection on purpose: the goodbye frame goes out, then
    /// every stream closes.
    pub fn close(self) {
        self.engine
            .enqueue_control_frame(ForwardControlFrame::Goodbye);
        self.engine.wait_until_control_queue_empty();
        self.engine.close_all();
    }
}
