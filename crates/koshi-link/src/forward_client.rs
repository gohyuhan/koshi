//! The viewer side of a forward connection: dial it, open streams on it,
//! and return on it after a dropped link.
//!
//! [`dial_forward_connection`](crate::forward_client::dial_forward_connection) opens the TLS connection with a
//! `ForwardHello` and attaches the stream engine. [`ForwardConnection`](crate::forward_client::ForwardConnection)
//! reserves stream places, opens streams to ends on the session machine,
//! waits for the link to drop, and returns with the resume token the last
//! admitted answer carried.

use std::fmt;
use std::sync::Mutex;

use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardControlAnswer, ForwardControlAskRequest, ForwardControlFrame,
    ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRegisterRefusal,
    ForwardStreamEngine, ForwardStreamRole, OpenStreamOutcome, StreamRefusal, StreamSocket,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::{
    open_remote_connection, ForwardCredential, ForwardReturn, RemoteClientFrame, RemoteServerFrame,
    MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION,
};

use crate::remote_client::DIAL_TIMEOUT_DURATION;

#[cfg(test)]
mod tests;

pub mod carrier;
pub mod listener;

/// One forward as the router registered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredForward {
    /// The record's id.
    pub forward_id: u64,
    /// The listen end with its bound port filled in.
    pub bound_listen_end: ForwardListenEnd,
}

/// Why registering one forward failed.
#[derive(Debug)]
pub enum ForwardRegisterError {
    /// The router refused the registration.
    Refused(ForwardRegisterRefusal),
    /// The link dropped before the answer landed.
    LinkDropped,
    /// The connection is closed.
    Closed,
}

impl fmt::Display for ForwardRegisterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForwardRegisterError::Refused(refusal) => {
                write!(formatter, "the router refused the forward: {refusal:?}")
            }
            ForwardRegisterError::LinkDropped => write!(formatter, "the forward link dropped"),
            ForwardRegisterError::Closed => {
                write!(formatter, "the forward connection is closed")
            }
        }
    }
}

impl std::error::Error for ForwardRegisterError {}

/// Why a list or close ask failed.
#[derive(Debug)]
pub enum ForwardControlError {
    /// The link dropped before the answer landed.
    LinkDropped,
    /// The connection is closed.
    Closed,
}

impl fmt::Display for ForwardControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForwardControlError::LinkDropped => write!(formatter, "the forward link dropped"),
            ForwardControlError::Closed => {
                write!(formatter, "the forward connection is closed")
            }
        }
    }
}

impl std::error::Error for ForwardControlError {}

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
    /// The stream's socket could not split for its workers. No open frame
    /// went out.
    SocketFailed,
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
            OpenStreamError::SocketFailed => {
                write!(formatter, "the stream socket could not be split")
            }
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

/// One reserved place among the streams of a connection. A place holds
/// capacity only: it holds no stream identifier. The caller holds it until
/// its next local connection is accepted, then hands it to
/// [`StreamPlace::open_stream`].
/// Dropping it gives the place back.
pub struct StreamPlace {
    engine: ForwardStreamEngine,
    is_place_live: bool,
}

impl Drop for StreamPlace {
    fn drop(&mut self) {
        if self.is_place_live {
            self.engine.release_reserved_place();
        }
    }
}

impl StreamPlace {
    /// Open the stream at this place, on the connection that reserved it, to
    /// `connect_end` on the session machine, relaying `socket` on this
    /// machine. The stream identifier is chosen under the engine lock when
    /// the open frame queues, so identifiers go on the wire in increasing
    /// order.
    ///
    /// # Errors
    /// [`OpenStreamError::Refused`] when the router cannot connect the end,
    /// [`OpenStreamError::LinkDropped`] when the link drops while the open
    /// is pending (the engine closes `socket`),
    /// [`OpenStreamError::SocketFailed`] when `socket` does not split for
    /// its workers, and [`OpenStreamError::Closed`] on a closed
    /// connection.
    ///
    /// Returns the stream identifier on success.
    pub fn open_stream(
        mut self,
        connect_end: ForwardConnectEnd,
        socket: StreamSocket,
        forward_id: u64,
    ) -> Result<u32, OpenStreamError> {
        if !self.is_place_live {
            return Err(OpenStreamError::Closed);
        }
        let stream_id = match self
            .engine
            .open_stream_entry(socket, connect_end, forward_id)
        {
            Ok(stream_id) => {
                self.is_place_live = false;
                stream_id
            }
            Err(OpenStreamOutcome::SocketFailed) => {
                return Err(OpenStreamError::SocketFailed);
            }
            Err(OpenStreamOutcome::LinkDropped) => {
                return Err(OpenStreamError::LinkDropped);
            }
            Err(OpenStreamOutcome::Closed)
            | Err(OpenStreamOutcome::Opened)
            | Err(OpenStreamOutcome::Refused(_)) => {
                return Err(OpenStreamError::Closed);
            }
        };
        match self.engine.wait_for_open_outcome(stream_id) {
            OpenStreamOutcome::Opened => Ok(stream_id),
            OpenStreamOutcome::Refused(stream_refusal) => {
                Err(OpenStreamError::Refused(stream_refusal))
            }
            OpenStreamOutcome::LinkDropped => Err(OpenStreamError::LinkDropped),
            OpenStreamOutcome::SocketFailed => Err(OpenStreamError::SocketFailed),
            OpenStreamOutcome::Closed => Err(OpenStreamError::Closed),
        }
    }
}

/// One forward connection from the viewer side: streams to ends on the
/// session machine over one TLS link at a time.
pub struct ForwardConnection {
    engine: ForwardStreamEngine,
    server_address: String,
    expected_certificate_fingerprint: String,
    forward_resume_token: Mutex<ConnectionToken>,
    link_generation: Mutex<u64>,
    return_lock: Mutex<()>,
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
            let engine = ForwardStreamEngine::new(
                ForwardStreamRole::Viewer,
                Some(koshi_ipc::forward_stream::connect_forward_end),
            );
            let Some(claimed_link_generation) = engine.claim_link_generation() else {
                engine.close_all();
                return Err(ForwardDialError::ConnectionClosed);
            };
            let Some(link_generation) =
                engine.attach_link(claimed_link_generation, frame_reader, frame_writer)
            else {
                engine.close_all();
                return Err(ForwardDialError::ConnectionClosed);
            };
            Ok(ForwardConnection {
                engine,
                server_address: server_address.to_string(),
                expected_certificate_fingerprint: expected_certificate_fingerprint.to_string(),
                forward_resume_token: Mutex::new(forward_resume_token),
                link_generation: Mutex::new(link_generation),
                return_lock: Mutex::new(()),
            })
        }
        RemoteServerFrame::Refused { message, .. } => Err(ForwardDialError::Refused { message }),
        _ => Err(ForwardDialError::UnexpectedFrame),
    }
}

impl ForwardConnection {
    /// Reserve one stream place. Blocks until the connection holds fewer
    /// than [`MAX_STREAM_COUNT_PER_CONNECTION`](koshi_ipc::forward_stream::MAX_STREAM_COUNT_PER_CONNECTION)
    /// streams and reserved places, so a caller accepts its next local
    /// connection only when a place stands for it. A place holds no stream
    /// identifier: the identifier comes when the place opens its stream.
    ///
    /// A place reserved against a closed connection is not live. Handing
    /// it to [`StreamPlace::open_stream`] fails with [`OpenStreamError::Closed`].
    #[must_use]
    pub fn reserve_stream_place(&self) -> StreamPlace {
        StreamPlace {
            engine: self.engine.clone(),
            is_place_live: self.engine.reserve_stream_place(),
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

    /// The generation of the link the last dial or return attached.
    #[must_use]
    pub fn get_link_generation(&self) -> u64 {
        *self
            .link_generation
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    /// Dial again after the link dropped: claim the next link generation,
    /// then present the resume token the last admitted answer carried and
    /// the resume counts of each stream this side still holds. One return
    /// runs at a time: a caller waits for the return ahead of it, then
    /// finds the link live and answers `LinkNotDropped`.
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
        let _return_guard = self
            .return_lock
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if self.engine.is_closed() {
            return Err(ForwardDialError::ConnectionClosed);
        }
        if self.engine.is_link_live() {
            return Err(ForwardDialError::LinkNotDropped);
        }
        let Some(claimed_link_generation) = self.engine.claim_link_generation() else {
            return Err(ForwardDialError::ConnectionClosed);
        };
        let Ok(stream_resume_counts) = self
            .engine
            .take_stream_resume_counts(claimed_link_generation)
        else {
            return Err(ForwardDialError::ConnectionClosed);
        };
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
                stream_resume_counts,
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
                Some(router_stream_resume_counts) => {
                    if self
                        .engine
                        .prepare_resume(claimed_link_generation, &router_stream_resume_counts)
                        .is_err()
                    {
                        self.engine.close_all();
                        return Err(ForwardDialError::ConnectionClosed);
                    }
                    let Some(attached_link_generation) = self.engine.attach_link(
                        claimed_link_generation,
                        frame_reader,
                        frame_writer,
                    ) else {
                        self.engine.close_all();
                        return Err(ForwardDialError::ConnectionClosed);
                    };
                    *self
                        .link_generation
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()) =
                        attached_link_generation;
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
    /// Register one forward record with the router.
    ///
    /// # Errors
    /// [`ForwardRegisterError::Refused`] when the router refuses,
    /// [`ForwardRegisterError::LinkDropped`] when the link drops before
    /// the answer lands, and [`ForwardRegisterError::Closed`] on a
    /// closed connection.
    pub fn register_forward(
        &self,
        direction: ForwardDirection,
        listen_end: &ForwardListenEnd,
        connect_end: &ForwardConnectEnd,
    ) -> Result<RegisteredForward, ForwardRegisterError> {
        if self.engine.is_closed() {
            return Err(ForwardRegisterError::Closed);
        }
        self.engine.enable_forward_id_tracking();
        let registration_id =
            self.engine
                .register_forward_entry(direction, listen_end.clone(), connect_end.clone());
        let Some(registration_id) = registration_id else {
            return Err(ForwardRegisterError::LinkDropped);
        };
        match self.engine.wait_for_control_answer(registration_id) {
            Some(ForwardControlAnswer::Registered {
                forward_id,
                bound_listen_end,
            }) => {
                self.engine.declare_live_forward_id(forward_id);
                Ok(RegisteredForward {
                    forward_id,
                    bound_listen_end,
                })
            }
            Some(ForwardControlAnswer::RegisterRefused(refusal)) => {
                Err(ForwardRegisterError::Refused(refusal))
            }
            _ => Err(ForwardRegisterError::LinkDropped),
        }
    }

    /// List the forward records this connection's grant may see.
    ///
    /// # Errors
    /// [`ForwardControlError::LinkDropped`] or
    /// [`ForwardControlError::Closed`].
    pub fn list_forwards(&self) -> Result<Vec<ForwardRecordRow>, ForwardControlError> {
        if self.engine.is_closed() {
            return Err(ForwardControlError::Closed);
        }
        let Some(request_id) = self
            .engine
            .ask_forward_control_entry(ForwardControlAskRequest::List)
        else {
            return Err(ForwardControlError::LinkDropped);
        };
        match self.engine.wait_for_control_answer(request_id) {
            Some(ForwardControlAnswer::Listed(forward_rows)) => Ok(forward_rows),
            _ => Err(ForwardControlError::LinkDropped),
        }
    }

    /// End one forward, or every forward this connection's grant may
    /// end with `None`. Returns the ids that ended.
    ///
    /// # Errors
    /// [`ForwardControlError::LinkDropped`] or
    /// [`ForwardControlError::Closed`].
    pub fn close_forward(&self, forward_id: Option<u64>) -> Result<Vec<u64>, ForwardControlError> {
        if self.engine.is_closed() {
            return Err(ForwardControlError::Closed);
        }
        let Some(request_id) = self
            .engine
            .ask_forward_control_entry(ForwardControlAskRequest::Close(forward_id))
        else {
            return Err(ForwardControlError::LinkDropped);
        };
        match self.engine.wait_for_control_answer(request_id) {
            Some(ForwardControlAnswer::Closed(closed_forward_ids)) => {
                for closed_forward_id in &closed_forward_ids {
                    self.engine.retire_live_forward_id(*closed_forward_id);
                }
                Ok(closed_forward_ids)
            }
            _ => Err(ForwardControlError::LinkDropped),
        }
    }

    /// Install the handler that runs when the router ends one of this
    /// connection's forward records. Called once per connection.
    pub fn set_forward_record_ended_handler(
        &self,
        handler: std::sync::Arc<dyn Fn(u64) + Send + Sync>,
    ) {
        self.engine.set_forward_record_ended_handler(handler);
    }

    /// The stream engine of this connection.
    #[must_use]
    pub fn get_engine(&self) -> &ForwardStreamEngine {
        &self.engine
    }
}

impl Drop for ForwardConnection {
    /// End the connection on purpose: the goodbye frame goes out, then
    /// every stream closes.
    fn drop(&mut self) {
        self.engine
            .enqueue_control_frame(ForwardControlFrame::Goodbye);
        self.engine.wait_until_control_queue_empty();
        self.engine.close_all();
    }
}

/// The sentence that names one registration refusal, for the machine
/// `listen_machine_label` listens on. `connect_port` is the port the
/// forward connects to, for the listen-on-another-port suggestion.
#[must_use]
pub fn format_forward_register_refusal(
    refusal: &ForwardRegisterRefusal,
    direction: ForwardDirection,
    connect_port: u16,
    listen_machine_label: &str,
) -> String {
    match refusal {
        ForwardRegisterRefusal::ListenPortTaken { port } => {
            let suggested_listen_port = (*port).saturating_add(1);
            match direction {
                ForwardDirection::ViewerListen => format!(
                    "localhost:{port} is in use on this machine; koshi forward -L \
                     {suggested_listen_port}:{connect_port} listens on another port"
                ),
                ForwardDirection::RouterListen => format!(
                    "{listen_machine_label}:{port} is in use on {listen_machine_label}; \
                     koshi forward -R {suggested_listen_port}:{connect_port} listens on another port"
                ),
            }
        }
        ForwardRegisterRefusal::ListenPermissionDenied { port } => {
            format!("this account cannot listen on port {port}")
        }
        ForwardRegisterRefusal::ListenPathTaken { socket_path_names } => {
            let socket_path_text = format!("/{}", socket_path_names.join("/"));
            match direction {
                ForwardDirection::ViewerListen => {
                    format!("{socket_path_text} is in use on this machine")
                }
                ForwardDirection::RouterListen => {
                    format!("{socket_path_text} is in use on {listen_machine_label}")
                }
            }
        }
        ForwardRegisterRefusal::PipeTaken { pipe_name } => match direction {
            ForwardDirection::ViewerListen => {
                format!(r"\\.\pipe\{pipe_name} is in use on this machine")
            }
            ForwardDirection::RouterListen => {
                format!(r"\\.\pipe\{pipe_name} is in use on {listen_machine_label}")
            }
        },
        ForwardRegisterRefusal::BindAddressNotAllowed => {
            "an explicit bind address needs a whole-machine grant".to_string()
        }
        ForwardRegisterRefusal::EndKindNotSupported => {
            "this machine has no such listen end".to_string()
        }
        ForwardRegisterRefusal::InvalidListenEnd => "the listen end is invalid".to_string(),
    }
}
