//! The viewer side of a forward connection: dial it, register, list and
//! close forward records on it, and return on it after a dropped link.
//!
//! [`dial_forward_connection`](crate::forward_client::dial_forward_connection) opens the TLS connection with a
//! `ForwardHello` and attaches the stream engine. [`ForwardConnection`](crate::forward_client::ForwardConnection)
//! registers, lists and closes forward records, waits for the link to
//! drop, and returns with the resume token the last admitted answer
//! carried. Streams open through the engine
//! ([`ForwardStreamEngine::open_stream`](koshi_ipc::forward_stream::ForwardStreamEngine::open_stream)).

use std::fmt;
use std::sync::Mutex;

use koshi_host::address_watch::AddressWatch;
use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardControlAnswer, ForwardControlAskRequest, ForwardControlFrame,
    ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRegisterRefusal,
    ForwardStreamEngine, ForwardStreamRole,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::{
    open_remote_connection, ForwardCredential, ForwardReturn, OpenedRemoteConnection,
    RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION,
};

use crate::error::CliError;
use crate::link_address_watch::start_link_address_watch;
use crate::remote_client::{find_lasting_refusal, DIAL_TIMEOUT_DURATION};

#[cfg(test)]
mod tests;

pub mod carrier;
pub mod listener;
pub mod port_lock;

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
    /// The server admits no such connection with this secret, or runs another
    /// release. The error names the cause and the step.
    NotAdmitted(CliError),
    /// The server refused the connection for another cause. `message` is the
    /// refusal sentence the server sent.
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
            ForwardDialError::NotAdmitted(lasting_refusal) => {
                write!(formatter, "{lasting_refusal}")
            }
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

/// One forward connection from the viewer side: streams to ends on the
/// session machine over one TLS link at a time.
pub struct ForwardConnection {
    engine: ForwardStreamEngine,
    expected_certificate_fingerprint: String,
    forward_resume_token: Mutex<ConnectionToken>,
    /// The address the last dial, or the last return that resumed, opened on.
    reached_address: Mutex<String>,
    link_generation: Mutex<u64>,
    return_lock: Mutex<()>,
    /// The watch of the address that the standing link leaves from.
    link_address_watch: Mutex<Option<AddressWatch>>,
}

/// Dial a forward connection to the first of `server_addresses` that presents
/// the expected certificate, as [`open_remote_connection`] states.
/// `server_addresses` holds at least one `host:port`.
///
/// `expected_certificate_fingerprint` is the fingerprint the server's
/// certificate must have. `forward_credential` is the transfer ticket of a
/// live attach or the secret of a saved server's grant.
///
/// # Errors
/// [`ForwardDialError::NotAdmitted`] when the server does not admit a grant
/// secret, or cannot read this release's request,
/// [`ForwardDialError::Refused`] for every other refusal,
/// [`ForwardDialError::Transport`] when the dial fails, and
/// [`ForwardDialError::UnexpectedFrame`] when the answer is no forward
/// frame.
pub fn dial_forward_connection(
    server_addresses: &[String],
    expected_certificate_fingerprint: &str,
    forward_credential: ForwardCredential,
) -> Result<ForwardConnection, ForwardDialError> {
    let is_grant_secret = matches!(forward_credential, ForwardCredential::GrantSecret(_));
    let hello_frame = RemoteClientFrame::ForwardHello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        forward_credential,
        forward_return: None,
    };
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
            let engine = ForwardStreamEngine::try_new(
                ForwardStreamRole::Viewer,
                koshi_ipc::forward_stream::connect_forward_end,
            )
            .map_err(|engine_error| {
                ForwardDialError::Transport(koshi_ipc::error::IpcError::Transport {
                    error_detail: engine_error.to_string(),
                })
            })?;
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
                link_address_watch: Mutex::new(start_link_address_watch(
                    local_address,
                    &engine,
                    link_generation,
                )),
                engine,
                expected_certificate_fingerprint: expected_certificate_fingerprint.to_string(),
                forward_resume_token: Mutex::new(forward_resume_token),
                reached_address: Mutex::new(reached_address),
                link_generation: Mutex::new(link_generation),
                return_lock: Mutex::new(()),
            })
        }
        refused_answer => Err(build_forward_refusal_error(
            &reached_address,
            refused_answer,
            is_grant_secret,
        )),
    }
}

/// The error of a forward dial or return that the server at `reached_address`
/// answered with `opening_answer` in place of `ForwardAdmitted`.
///
/// [`ForwardDialError::NotAdmitted`] carrying what [`find_lasting_refusal`]
/// gives, but for a transfer ticket (`is_grant_secret` is `false`) that the
/// server does not admit. That one, and every other `Refused`, gives
/// [`ForwardDialError::Refused`] with the server's sentence. Any other frame
/// gives [`ForwardDialError::UnexpectedFrame`].
fn build_forward_refusal_error(
    reached_address: &str,
    opening_answer: RemoteServerFrame,
    is_grant_secret: bool,
) -> ForwardDialError {
    match find_lasting_refusal(reached_address, &opening_answer) {
        Some(CliError::AccessRefused { .. }) if !is_grant_secret => {}
        Some(lasting_refusal) => return ForwardDialError::NotAdmitted(lasting_refusal),
        None => {}
    }
    match opening_answer {
        RemoteServerFrame::Refused { message, .. } => ForwardDialError::Refused { message },
        _ => ForwardDialError::UnexpectedFrame,
    }
}

impl ForwardConnection {
    /// The generation of the link the last dial or return attached.
    #[must_use]
    pub fn get_link_generation(&self) -> u64 {
        *self
            .link_generation
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    /// The address the last dial, or the last return that resumed, opened on:
    /// one of the `server_addresses` it was given.
    #[must_use]
    pub fn get_reached_address(&self) -> String {
        self.reached_address
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone()
    }

    /// Dial `server_addresses` again after the link dropped, as
    /// [`dial_forward_connection`] dials them: claim the next link generation,
    /// then present the resume token the last admitted answer carried and
    /// this side's stream resume: the resume counts of each stream it still
    /// holds, and the highest router stream id it has seen. One return
    /// runs at a time: a caller waits for the return ahead of it, then
    /// finds the link live and answers `LinkNotDropped`.
    ///
    /// # Errors
    /// [`ForwardDialError::LinkNotDropped`] while the link stands,
    /// [`ForwardDialError::NotAdmitted`] or [`ForwardDialError::Refused`], as
    /// [`dial_forward_connection`] states them, when the server refuses the
    /// connection (the streams stay held for another attempt),
    /// [`ForwardDialError::Transport`] when the dial fails (the streams
    /// stay held), [`ForwardDialError::UnexpectedFrame`] for an answer no
    /// forward dial expects, and [`ForwardDialError::ConnectionClosed`]
    /// when the connection has ended or a return could not be prepared.
    pub fn return_after_drop(
        &self,
        server_addresses: &[String],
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
        let Ok(stream_resume) = self.engine.take_stream_resume(claimed_link_generation) else {
            return Err(ForwardDialError::ConnectionClosed);
        };
        let forward_resume_token = self
            .forward_resume_token
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone();
        let is_grant_secret = matches!(forward_credential, ForwardCredential::GrantSecret(_));
        let hello_frame = RemoteClientFrame::ForwardHello {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            forward_credential,
            forward_return: Some(ForwardReturn {
                forward_resume_token,
                stream_resume,
            }),
        };
        let OpenedRemoteConnection {
            frame_reader,
            frame_writer,
            opening_answer,
            reached_address,
            local_address,
        } = open_remote_connection(
            server_addresses,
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
                Some(router_stream_resume) => {
                    if self
                        .engine
                        .prepare_resume(claimed_link_generation, &router_stream_resume)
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
                        .link_address_watch
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()) =
                        start_link_address_watch(
                            local_address,
                            &self.engine,
                            attached_link_generation,
                        );
                    *self
                        .forward_resume_token
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()) =
                        new_forward_resume_token;
                    *self
                        .reached_address
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()) = reached_address;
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
            refused_answer => Err(build_forward_refusal_error(
                &reached_address,
                refused_answer,
                is_grant_secret,
            )),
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
            }) => Ok(RegisteredForward {
                forward_id,
                bound_listen_end,
            }),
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
            Some(ForwardControlAnswer::Closed(closed_forward_ids)) => Ok(closed_forward_ids),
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

/// The sentence that names one registration refusal. `listen_machine_label`
/// names the machine that `direction` makes listen: this one for
/// `ViewerListen`, and the server for `RouterListen`. `connect_port` is the
/// port the forward connects to, for the listen-on-another-port suggestion.
#[must_use]
pub fn format_forward_register_refusal(
    refusal: &ForwardRegisterRefusal,
    direction: ForwardDirection,
    connect_port: u16,
    listen_machine_label: &str,
) -> String {
    match refusal {
        ForwardRegisterRefusal::ListenPortTaken { port } => {
            let direction_option = match direction {
                ForwardDirection::ViewerListen => "-L",
                ForwardDirection::RouterListen => "-R",
            };
            let suggested_listen_port = (*port).saturating_add(1);
            format!(
                "localhost:{port} is in use on {listen_machine_label}. To listen on another port, run `koshi forward {direction_option} {suggested_listen_port}:{connect_port}`."
            )
        }
        ForwardRegisterRefusal::ListenPermissionDenied { port } => {
            format!("your account on {listen_machine_label} cannot listen on port {port}")
        }
        ForwardRegisterRefusal::ListenPathTaken { socket_path_names } => format!(
            "/{} is in use on {listen_machine_label}",
            socket_path_names.join("/")
        ),
        ForwardRegisterRefusal::PipeTaken { pipe_name } => {
            format!(r"\\.\pipe\{pipe_name} is in use on {listen_machine_label}")
        }
        ForwardRegisterRefusal::BindAddressNotAllowed => {
            "an explicit bind address needs a whole-machine grant".to_string()
        }
        ForwardRegisterRefusal::EndKindNotSupported => {
            format!("{listen_machine_label} has no such listen end")
        }
        ForwardRegisterRefusal::InvalidListenEnd => "the listen end is invalid".to_string(),
        ForwardRegisterRefusal::RecordEndedDuringRegistration => {
            "the forward was closed while it started".to_string()
        }
        ForwardRegisterRefusal::AccessEnded => {
            "your access to the server ended. Run `koshi invite` on the server, then `koshi join --invite` here".to_string()
        }
    }
}
