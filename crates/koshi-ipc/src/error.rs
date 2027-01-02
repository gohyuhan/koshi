//! IPC domain error.

use koshi_core::text::{remove_refused_characters, sanitize_reported_text};
use thiserror::Error;

use crate::remote_wire::{
    MAX_ADMISSION_COUNT, MAX_UNADMITTED_ATTEMPT_COUNT, MAX_VERSION_REFUSAL_COUNT,
    RATE_WINDOW_DURATION,
};
use crate::tls::format_certificate_fingerprint;

/// A failure on the control channel.
///
/// Client-fatal — the affected connection or caller stops and the session
/// serves on: a broken link ([`Transport`](IpcError::Transport),
/// [`Disconnected`](IpcError::Disconnected)), a remote dial that fails
/// ([`ConnectRefused`](IpcError::ConnectRefused),
/// [`ConnectTimedOut`](IpcError::ConnectTimedOut),
/// [`TlsHandshakeClosed`](IpcError::TlsHandshakeClosed),
/// [`TlsHandshakeFailed`](IpcError::TlsHandshakeFailed),
/// [`TlsKeyExchangeRefused`](IpcError::TlsKeyExchangeRefused),
/// [`CertificateMismatch`](IpcError::CertificateMismatch),
/// [`NoServerAddressAnswered`](IpcError::NoServerAddressAnswered)), a refused frame
/// ([`FrameTooLarge`](IpcError::FrameTooLarge),
/// [`UnexpectedBinaryFrame`](IpcError::UnexpectedBinaryFrame)), an answer from a server that
/// koshi 0.1.0 to 0.4.0 started
/// ([`PreviousReleaseAnswer`](IpcError::PreviousReleaseAnswer)), a socket address that fails
/// its trust or liveness checks
/// ([`UntrustedSocket`](IpcError::UntrustedSocket),
/// [`NoListener`](IpcError::NoListener),
/// [`PeerIsOtherUser`](IpcError::PeerIsOtherUser),
/// [`SocketBusy`](IpcError::SocketBusy)),
/// an endpoint file the caller cannot read
/// ([`EndpointFileMissing`](IpcError::EndpointFileMissing),
/// [`EndpointFileUnreadable`](IpcError::EndpointFileUnreadable),
/// [`Koshi010WindowEndpointFile`](IpcError::Koshi010WindowEndpointFile)), a program
/// file the caller cannot read
/// ([`ProgramFileUnreadable`](IpcError::ProgramFileUnreadable)), and a remote
/// access file the caller cannot read or write
/// ([`RemoteFileUnreadable`](IpcError::RemoteFileUnreadable),
/// [`RemoteFileFromNewerKoshi`](IpcError::RemoteFileFromNewerKoshi),
/// [`RemoteFileWrite`](IpcError::RemoteFileWrite)).
///
/// Session-fatal: a failed endpoint-file write
/// ([`EndpointFileWrite`](IpcError::EndpointFileWrite)) and a failed
/// program-file write ([`ProgramFileWrite`](IpcError::ProgramFileWrite)).
/// Each happens during the server's own startup. No caller reaches a server whose endpoint file
/// and program file never land.
///
/// Recoverable: a frame that arrived whole yet does not decode
/// ([`MalformedFrame`](IpcError::MalformedFrame)). The stream is still aligned
/// on frame boundaries, and the connection answers and keeps going.
#[derive(Debug, Error)]
pub enum IpcError {
    /// The underlying transport failed.
    #[error("ipc transport error: {error_detail}")]
    Transport { error_detail: String },
    /// The peer disconnected unexpectedly.
    #[error("ipc peer disconnected")]
    Disconnected,
    /// A frame longer than
    /// [`MAX_FRAME_BYTE_COUNT`](crate::transport::MAX_FRAME_BYTE_COUNT). On receive, the
    /// length prefix named more bytes than the limit and the payload is left
    /// unread: the stream is off frame boundaries and the connection closes;
    /// `frame_byte_count` is the byte count bits 0 to 30 of the prefix named.
    /// On send, nothing was written. For a message, encoding stopped at the
    /// byte that crossed the limit, and `frame_byte_count` is the payload size
    /// the refused write reached, which for a message encoded in one piece is
    /// its full size. For a binary frame, `frame_byte_count` is the payload's
    /// byte count.
    #[error(
        "ipc frame of {frame_byte_count} bytes exceeds the {maximum_frame_byte_count}-byte limit"
    )]
    FrameTooLarge {
        frame_byte_count: u64,
        maximum_frame_byte_count: u32,
    },
    /// A binary frame, bit 31 of its length prefix set, read where only JSON
    /// frames are taken. Its payload is left unread: the stream is off frame
    /// boundaries and the connection closes.
    #[error("ipc frame is binary where a JSON frame was expected")]
    UnexpectedBinaryFrame,
    /// A frame whose bytes are not a readable message: the payload arrived
    /// whole but did not decode, or a message failed to encode.
    #[error("ipc frame is not a readable message: {error_detail}")]
    MalformedFrame { error_detail: String },
    /// An answer in the envelope that a server started by koshi 0.1.0 to
    /// 0.4.0 writes, `{"request_id": …, "result": …}`. Such a server reads no
    /// frame this build writes.
    #[error(
        "the server answered in the format of koshi 0.4.0 or older, which this koshi cannot \
         talk to"
    )]
    PreviousReleaseAnswer,
    /// A socket address that failed a trust check, named in `trust_failure_reason`: the
    /// path is not directly inside the directory it must sit in, that
    /// directory is a symbolic link, is not a directory, carries the wrong
    /// mode, or belongs to another user, or (Windows) the pipe name is
    /// outside the `koshi-` namespace.
    #[error("untrusted socket address {socket_address}: {trust_failure_reason}")]
    UntrustedSocket {
        socket_address: String,
        trust_failure_reason: String,
    },
    /// Nothing listens at the address: what is there is a leftover from a
    /// process that is gone, or nothing exists there at all.
    #[error("no koshi is listening at {socket_address}")]
    NoListener { socket_address: String },
    /// The connection to a server ended, or ran out of time, after a request was
    /// sent with the Hello and before the server's first answer. The request may
    /// have run.
    #[error("the server gave no answer to the request: {request_failure}")]
    RequestUnanswered {
        /// Why no answer came.
        request_failure: Box<IpcError>,
    },
    /// The process serving the address runs as another OS user than this
    /// process. The connection was closed before anything was written to it.
    #[error("the koshi listening at {socket_address} runs as another user")]
    PeerIsOtherUser { socket_address: String },
    /// A live listener already holds the address this process wants to bind.
    #[error("another process is already listening at {socket_address}")]
    SocketBusy { socket_address: String },
    /// No endpoint file at the path: no running koshi has advertised a
    /// control socket there.
    #[error("no endpoint file at {endpoint_file_path}")]
    EndpointFileMissing { endpoint_file_path: String },
    /// An endpoint file that exists but could not be used: reading it
    /// failed, or its bytes are not a readable endpoint file.
    #[error("endpoint file {endpoint_file_path} is unreadable: {error_detail}")]
    EndpointFileUnreadable {
        endpoint_file_path: String,
        error_detail: String,
    },
    /// An endpoint file that holds the fields `{socket, token}` alone, which a
    /// koshi 0.1.0 window writes. Such a window runs its own server in its
    /// terminal, and speaks a wire this build does not.
    #[error(
        "endpoint file {endpoint_file_path} is unreadable: a koshi 0.1.0 window wrote it, and this koshi cannot talk to that window. The window ends when its terminal closes."
    )]
    Koshi010WindowEndpointFile { endpoint_file_path: String },
    /// Writing the endpoint file failed during session startup. No caller
    /// finds this session's socket.
    #[error("endpoint file {endpoint_file_path} could not be written: {error_detail}")]
    EndpointFileWrite {
        endpoint_file_path: String,
        error_detail: String,
    },
    /// A program file that exists but could not be used: reading it failed,
    /// or its bytes are not a readable program file.
    #[error("program file {program_file_path} is unreadable: {error_detail}")]
    ProgramFileUnreadable {
        program_file_path: String,
        error_detail: String,
    },
    /// Writing the program file failed during server startup. No caller
    /// finds this server's socket.
    #[error("program file {program_file_path} could not be written: {error_detail}")]
    ProgramFileWrite {
        program_file_path: String,
        error_detail: String,
    },
    /// A remote access file that exists but could not be used: reading it
    /// failed, its bytes are not readable, or its format number is not the
    /// one this build reads.
    #[error("the {remote_file} at {remote_file_path} is unreadable: {error_detail}")]
    RemoteFileUnreadable {
        remote_file: RemoteFile,
        remote_file_path: String,
        error_detail: String,
    },
    /// A remote access file whose format number is higher than the one this
    /// build reads.
    #[error(
        "the {remote_file} at {remote_file_path} is from a newer koshi: it is in format {found_format}, and this koshi reads format {readable_format}. Use the newer koshi."
    )]
    RemoteFileFromNewerKoshi {
        remote_file: RemoteFile,
        remote_file_path: String,
        found_format: u32,
        readable_format: u32,
    },
    /// Writing a remote access file failed. What the caller changed never
    /// reached the disk.
    #[error("the {remote_file} at {remote_file_path} could not be written: {error_detail}")]
    RemoteFileWrite {
        remote_file: RemoteFile,
        remote_file_path: String,
        error_detail: String,
    },
    /// Nothing accepted the TCP connection at `server_address`.
    #[error(
        "{server_address} refused the connection: nothing is listening on that port. \
         if remote access is not enabled on that machine, run `koshi invite` \
         there to open the port"
    )]
    ConnectRefused { server_address: String },
    /// The TCP connection to `server_address` was still unanswered when the
    /// dial ran out of time.
    #[error(
        "connecting to {server_address} timed out: nothing answered. check that the \
         machine is up, the address and port are right, and the network path \
         allows it. if that machine runs a firewall, allow koshi in it"
    )]
    ConnectTimedOut { server_address: String },
    /// The TCP connection to `server_address` opened and closed before the TLS
    /// handshake on it finished: a read or write on it met end of file, a
    /// reset, an abort, a broken pipe or a socket no longer connected.
    ///
    /// The message names the three cases in which a koshi server closes a
    /// connection that way: it restarts or stops; [`MAX_ADMISSION_COUNT`] (64)
    /// others wait and the address of the connection holds the most of them;
    /// or the address reached its limits. It carries [`MAX_ADMISSION_COUNT`],
    /// [`MAX_UNADMITTED_ATTEMPT_COUNT`] (10), [`MAX_VERSION_REFUSAL_COUNT`] (60)
    /// and [`RATE_WINDOW_DURATION`] in seconds (60), then the next steps: dial again once that time has passed,
    /// and run `koshi doctor` on that machine if it keeps happening.
    #[error(
        "the connection to {server_address} closed during the TLS handshake. a koshi server \
         closes a connection this way when it restarts or stops, when {} others wait to \
         present a secret and the address it comes from holds the most of them, and when the address it comes from opened, in {} seconds, {} that \
         were not admitted or more than {} from another koshi release with no valid secret. dial again in {} seconds. if it keeps happening, run `koshi \
         doctor` on that machine to check that koshi serves that port",
        MAX_ADMISSION_COUNT,
        RATE_WINDOW_DURATION.as_secs(),
        MAX_UNADMITTED_ATTEMPT_COUNT,
        MAX_VERSION_REFUSAL_COUNT,
        RATE_WINDOW_DURATION.as_secs()
    )]
    TlsHandshakeClosed { server_address: String },
    /// The TCP connection to `server_address` opened and the TLS handshake on
    /// it did not finish, for the reason in `error_detail`. A connection that
    /// closed during the handshake is
    /// [`TlsHandshakeClosed`](IpcError::TlsHandshakeClosed) instead, and a server
    /// that answered with the alert `handshake_failure` is
    /// [`TlsKeyExchangeRefused`](IpcError::TlsKeyExchangeRefused).
    #[error("the TLS handshake with {server_address} failed: {error_detail}")]
    TlsHandshakeFailed {
        server_address: String,
        error_detail: String,
    },
    /// The server at `server_address` answered the TLS handshake with the alert
    /// `handshake_failure`: it offers no key exchange group koshi accepts. A
    /// koshi client offers only `X25519MLKEM768`, and every koshi server
    /// accepts it.
    #[error(
        "{server_address} refused koshi's TLS key exchange. koshi connects only with the \
         X25519MLKEM768 key exchange, and every koshi server offers it. check that \
         {server_address} is an address of that machine, with the port that `koshi doctor` \
         prints there"
    )]
    TlsKeyExchangeRefused { server_address: String },
    /// The server at `server_address` presented a certificate whose
    /// fingerprint is not the one the dial expected. The secret was not sent.
    /// The message writes both fingerprints as [`format_certificate_fingerprint`]
    /// does: `sha256:` followed by 64 lowercase hex characters.
    ///
    /// `saved_server_label` is the name, else the address, of the saved
    /// server the dial presented the saved secret of, or `None` for a dial of
    /// a server that is not saved. With `Some("work")` the message ends in
    /// ``run `koshi remote forget work` here and `koshi invite` there, then
    /// `koshi join --invite` here``. `None` leaves the `forget` step out.
    #[error(
        "the certificate {server_address} presented is not the expected one: expected {}, \
         presented {}. the secret was not sent. if that machine was installed again, {}",
        format_certificate_fingerprint(expected_certificate_fingerprint),
        format_certificate_fingerprint(presented_certificate_fingerprint),
        format_new_certificate_step(saved_server_label.as_deref())
    )]
    CertificateMismatch {
        server_address: String,
        expected_certificate_fingerprint: String,
        presented_certificate_fingerprint: String,
        saved_server_label: Option<String>,
    },
    /// A dial of a server with more than one address opened no TLS stream to any
    /// of them. No secret was sent.
    ///
    /// `server_label` is the name, else the first address, of the saved server
    /// dialled, or `None` for a server that is not saved. `address_failures`
    /// holds one entry per address dialled.
    ///
    /// Example — ``desk could not be reached: 192.0.2.20:7654 timed out;
    /// 100.101.102.103:7654 refused the connection. check that the machine is up
    /// and that both machines share a network, a VPN or Tailscale, or that one
    /// address is public. if that machine runs a firewall, allow koshi in it. run
    /// `koshi invite` on that machine if remote access is not enabled there``.
    #[error("{}", format_no_address_answered(server_label.as_deref(), address_failures))]
    NoServerAddressAnswered {
        server_label: Option<String>,
        address_failures: Vec<ServerAddressFailure>,
    },
}

/// Why a dial opened no TLS stream to one address of a server.
#[derive(Debug)]
pub struct ServerAddressFailure {
    /// The address dialled, as `host:port`.
    pub server_address: String,
    /// The failure a dial of that address alone reports.
    pub address_error: IpcError,
}

impl ServerAddressFailure {
    /// The address and the reason it gave no stream, with no next step.
    ///
    /// Example — `192.0.2.20:7654 timed out`.
    fn format_reason(&self) -> String {
        let server_address = &self.server_address;
        match &self.address_error {
            IpcError::ConnectRefused { .. } => format!("{server_address} refused the connection"),
            IpcError::ConnectTimedOut { .. } => format!("{server_address} timed out"),
            IpcError::TlsHandshakeClosed { .. } => {
                format!("{server_address} closed the connection during the TLS handshake")
            }
            IpcError::TlsKeyExchangeRefused { .. } => {
                format!("{server_address} refused koshi's TLS key exchange")
            }
            IpcError::CertificateMismatch {
                presented_certificate_fingerprint,
                ..
            } => format!(
                "{server_address} presented another certificate, {}",
                format_certificate_fingerprint(presented_certificate_fingerprint)
            ),
            // The detail names the address.
            IpcError::Transport { error_detail } if error_detail.starts_with(server_address) => {
                sanitize_reported_text(error_detail)
            }
            IpcError::Transport { error_detail }
            | IpcError::TlsHandshakeFailed { error_detail, .. } => {
                format!(
                    "{server_address} failed: {}",
                    sanitize_reported_text(error_detail)
                )
            }
            other_error => format!("{server_address} failed: {other_error}"),
        }
    }
}

/// The message of [`IpcError::NoServerAddressAnswered`]: each address with its
/// reason, then one next step for each kind of reason among them.
fn format_no_address_answered(
    server_label: Option<&str>,
    address_failures: &[ServerAddressFailure],
) -> String {
    let address_reasons: Vec<String> = address_failures
        .iter()
        .map(ServerAddressFailure::format_reason)
        .collect();
    let mut message = format!(
        "{} could not be reached: {}",
        server_label.unwrap_or("the server"),
        address_reasons.join("; ")
    );
    let has_failure = |is_failure_kind: fn(&IpcError) -> bool| {
        address_failures
            .iter()
            .any(|address_failure| is_failure_kind(&address_failure.address_error))
    };
    if has_failure(|address_error| {
        matches!(
            address_error,
            IpcError::ConnectTimedOut { .. } | IpcError::Transport { .. }
        )
    }) {
        message.push_str(
            ". check that the machine is up and that both machines share a network, a VPN or \
             Tailscale, or that one address is public",
        );
    }
    if has_failure(|address_error| matches!(address_error, IpcError::ConnectTimedOut { .. })) {
        message.push_str(". if that machine runs a firewall, allow koshi in it");
    }
    if has_failure(|address_error| matches!(address_error, IpcError::ConnectRefused { .. })) {
        message
            .push_str(". run `koshi invite` on that machine if remote access is not enabled there");
    }
    if has_failure(|address_error| matches!(address_error, IpcError::CertificateMismatch { .. })) {
        message.push_str(&format!(
            ". an address with another certificate got no secret. if that machine was installed \
             again, {}",
            format_new_certificate_step(server_label)
        ));
    }
    message
}

impl IpcError {
    /// This error's message for a user to read.
    ///
    /// Every character [`sanitize_reported_text`] removes is removed from the
    /// whole message. The text that ends the message and that koshi did not
    /// write is also cut to
    /// [`MAX_REPORTED_TEXT_BYTE_COUNT`](koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT):
    /// `error_detail` and `trust_failure_reason`, which hold the words of a
    /// decoder, of the operating system, or of the bytes a peer sent. Every
    /// other variant holds only words koshi wrote, addresses and paths the
    /// user gave or the machine holds, and fingerprints of 64 hex
    /// characters, and none of it is cut. A message that does not end with its
    /// `error_detail` or `trust_failure_reason` is cut as a whole.
    ///
    /// Example — `MalformedFrame` with an `error_detail` of 5000 `x` gives
    /// `ipc frame is not a readable message: ` followed by 512 `x`.
    /// `TlsHandshakeClosed` names a 253-character host whole, with every step
    /// after it.
    #[must_use]
    pub fn render_sanitized_message(&self) -> String {
        let message = self.to_string();
        let reported_text = match self {
            IpcError::Transport { error_detail }
            | IpcError::MalformedFrame { error_detail }
            | IpcError::EndpointFileUnreadable { error_detail, .. }
            | IpcError::EndpointFileWrite { error_detail, .. }
            | IpcError::ProgramFileUnreadable { error_detail, .. }
            | IpcError::ProgramFileWrite { error_detail, .. }
            | IpcError::RemoteFileUnreadable { error_detail, .. }
            | IpcError::RemoteFileWrite { error_detail, .. }
            | IpcError::TlsHandshakeFailed { error_detail, .. } => error_detail,
            IpcError::UntrustedSocket {
                trust_failure_reason,
                ..
            } => trust_failure_reason,
            IpcError::RequestUnanswered { request_failure } => {
                return format!(
                    "the server gave no answer to the request: {}",
                    request_failure.render_sanitized_message()
                );
            }
            IpcError::Disconnected
            | IpcError::FrameTooLarge { .. }
            | IpcError::UnexpectedBinaryFrame
            | IpcError::PreviousReleaseAnswer
            | IpcError::NoListener { .. }
            | IpcError::PeerIsOtherUser { .. }
            | IpcError::SocketBusy { .. }
            | IpcError::EndpointFileMissing { .. }
            | IpcError::Koshi010WindowEndpointFile { .. }
            | IpcError::RemoteFileFromNewerKoshi { .. }
            | IpcError::ConnectRefused { .. }
            | IpcError::ConnectTimedOut { .. }
            | IpcError::TlsHandshakeClosed { .. }
            | IpcError::TlsKeyExchangeRefused { .. }
            | IpcError::CertificateMismatch { .. }
            | IpcError::NoServerAddressAnswered { .. } => {
                return remove_refused_characters(&message);
            }
        };
        match message.strip_suffix(reported_text.as_str()) {
            Some(koshi_words) => format!(
                "{}{}",
                remove_refused_characters(koshi_words),
                sanitize_reported_text(reported_text)
            ),
            None => sanitize_reported_text(&message),
        }
    }
}

/// How this machine gets access again to a server with a new certificate.
/// `saved_server_label` names the saved server with the old certificate.
fn format_new_certificate_step(saved_server_label: Option<&str>) -> String {
    match saved_server_label {
        Some(saved_server_label) => format!(
            "run `koshi remote forget {saved_server_label}` here and `koshi invite` there, then \
             `koshi join --invite` here"
        ),
        None => "run `koshi invite` there, then `koshi join --invite` here".to_string(),
    }
}

/// Which of the four files under `remote/` an
/// [`IpcError::RemoteFileUnreadable`], [`IpcError::RemoteFileFromNewerKoshi`]
/// or [`IpcError::RemoteFileWrite`] names.
/// `Display` writes `saved servers file`, `remote access certificate`,
/// `remote access record` or `remote access token store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFile {
    /// The servers this user has dialled and saved, on the dialling machine.
    SavedServers,
    /// This machine's own certificate for the remote listener.
    Certificate,
    /// The record that remote access was switched on for this machine.
    RemoteAccessRecord,
    /// The remote access grants this machine has handed out.
    TokenStore,
}

impl std::fmt::Display for RemoteFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let remote_file_name = match self {
            Self::SavedServers => "saved servers file",
            Self::Certificate => "remote access certificate",
            Self::RemoteAccessRecord => "remote access record",
            Self::TokenStore => "remote access token store",
        };
        formatter.write_str(remote_file_name)
    }
}

#[cfg(test)]
mod tests;
