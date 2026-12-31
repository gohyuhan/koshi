//! CLI binary error and its exit-code mapping.
//!
//! [`CliError`] enumerates the failure classes the
//! `koshi` binary terminates on. The `From<&CliError> for CliExitCode` impl
//! below is the single error-to-exit-code table. Success is exit 0.

use koshi_core::command::CliExitCode;
use koshi_core::event::RejectReason;
use thiserror::Error;

/// A failure the `koshi` binary terminates on. Each variant maps to the
/// [`CliExitCode`] the process exits with through the `From<&CliError>` impl
/// below.
#[derive(Debug, Error)]
pub enum CliError {
    /// The named action is not in the action registry.
    #[error("unknown action: {action_name}")]
    UnknownAction { action_name: String },
    /// Arguments were missing or invalid for the chosen command.
    #[error("invalid arguments: {detail}")]
    InvalidArgs { detail: String },
    /// No binding and no displaced built-in binding in any mode is the
    /// described key sequence or starts with it.
    #[error("nothing is bound on `{key_sequence_text}` in any mode")]
    UnboundKey { key_sequence_text: String },
    /// A keybinding file dry-run found problems.
    #[error("keybinding file {keybinding_file_path} failed validation")]
    InvalidKeybindingFile { keybinding_file_path: String },
    /// A config command failed, or a service could not migrate config before startup.
    #[error("config failed: {detail}")]
    Config { detail: String },
    /// The `KOSHI` marker is set but the rest of the in-session environment
    /// is missing or malformed.
    #[error("broken in-session environment: {detail}")]
    InSessionEnv { detail: String },
    /// The runtime IPC endpoint could not be reached.
    #[error("IPC unavailable: {detail}")]
    IpcUnavailable { detail: String },
    /// Every address of the server that was dialled presented a certificate
    /// that is not the one this machine expects. `detail` names each one.
    #[error("IPC unavailable: {detail}")]
    ServerCertificateMismatch { detail: String },
    /// The peer refused the Hello: none of the protocol versions it speaks is
    /// one this build speaks. `detail` is the peer's own sentence.
    #[error("IPC unavailable: {detail}")]
    ProtocolVersionRefused { detail: String },
    /// The peer refused the Hello: the connection token presented is not the
    /// one it accepts. `detail` is the peer's own sentence.
    #[error("IPC unavailable: {detail}")]
    ConnectionTokenRefused { detail: String },
    /// The server was started by koshi 0.1.0 to 0.4.0, which reads no frame
    /// this build writes. `detail` is the sentence the read failure gave.
    #[error("IPC unavailable: {detail}; the user who started it runs: koshi restart-servers")]
    PreviousReleaseServer { detail: String },
    /// This koshi is older than what it has to work with: the server on
    /// another machine speaks newer remote protocol versions only, or a newer
    /// koshi wrote the saved servers.
    #[error("{detail}")]
    OutdatedKoshi { detail: String },
    /// The server on another machine speaks remote protocol versions older than
    /// every one this koshi speaks.
    #[error("{detail}")]
    OutdatedServer { detail: String },
    /// The server on another machine let this machine in no more: it did not
    /// admit the saved secret, or it refused the code of a join. A new invite of
    /// that server can give access again.
    #[error("{detail}")]
    AccessRefused { detail: String },
    /// The session is replacing its process image: it refused the request with
    /// [`IpcErrorCode::Restarting`](koshi_ipc::protocol::IpcErrorCode::Restarting),
    /// or no endpoint file advertises it while its resume file is young. The
    /// request did not run. `detail` is the session's own sentence, or
    /// `session session-<uuid> is restarting; ask again in a moment`.
    #[error("IPC unavailable: {detail}")]
    SessionRestarting { detail: String },
    /// The session did not finish answering by the deadline the caller gave
    /// the exchange.
    #[error("IPC unavailable: the session did not answer in time")]
    SessionAnswerTimedOut,
    /// The router did not finish answering by the deadline the caller gave
    /// the exchange.
    #[error("IPC unavailable: the router did not answer in time")]
    RouterAnswerTimedOut,
    /// The session holds a request this caller committed, and the `Commit`
    /// got no answer: its write or the read of its answer failed or ran out of
    /// time. `detail` names that failure. The request may run, or may have
    /// run.
    #[error(
        "IPC unavailable: the session took the request and gave no answer ({detail}); \
         it may still run, so check before you run it again"
    )]
    CommittedRequestUnanswered { detail: String },
    /// The named (or in-session) session is not running: nothing advertises
    /// its endpoint, or nothing listens behind the advertised socket.
    #[error("session {session_name} is not running")]
    SessionNotFound { session_name: String },
    /// No running session has the name or the id a command names, and other
    /// sessions run.
    ///
    /// Example: `session ghost is not running; running sessions: amber-fox,
    /// blue-owl`.
    #[error(
        "session {session_name} is not running; running sessions: {}",
        format_running_session_names(.running_session_names)
    )]
    UnknownSession {
        /// The name or the id the command names.
        session_name: String,
        /// The name of each session that runs, sorted, each one once.
        running_session_names: Vec<String>,
    },
    /// No running koshi advertises any session, so there is nothing for an
    /// external command to target.
    #[error("no koshi session is running")]
    NoSessions,
    /// The session refused the dispatched command.
    #[error("{}", format_rejection_message(*.reason, .help.as_deref()))]
    CommandRejected {
        /// Why the session rejected it.
        reason: RejectReason,
        /// The session's hint for resolving the rejection, when it sent one.
        help: Option<String>,
    },
    /// The server on another machine runs no session that a join or a transfer
    /// can open: it runs none that this machine reaches, or none with the name
    /// or the id the command gives. `detail` names the server and the next step.
    #[error("{detail}")]
    RemoteSessionNotRunning { detail: String },
    /// The server that `--remote` names ran no request, or its request gave no
    /// result. `detail` is `<server>: <message>`, with the message the same
    /// command prints on that server.
    #[error("{detail}")]
    RemoteRequestFailed {
        /// The code the command exits with, as the server gave it.
        exit_code: CliExitCode,
        /// What the server answered.
        detail: String,
    },
    /// The connection to the server that `--remote` names ended, or ran out of
    /// time, after the request left and before its answer came. The request may
    /// have run.
    #[error(
        "IPC unavailable: {server_label} gave no answer ({detail}); the command may have run \
         there, so check before you run it again"
    )]
    RemoteRequestUnanswered {
        /// The saved name of the server, else its first address.
        server_label: String,
        /// Why no answer came.
        detail: String,
    },
    /// The link to the server was lost after a request to start a session left
    /// it, and the server did not answer again. The server may run the session.
    #[error(
        "IPC unavailable: the link was lost after the request to start a session left, so \
         {server_label} can have started it ({detail}); `koshi join --remote {join_arguments}` \
         opens it"
    )]
    RemoteStartUnanswered {
        /// The saved name of the server, else its first address.
        server_label: String,
        /// The server as `--remote` takes it.
        join_arguments: String,
        /// Why no answer came.
        detail: String,
    },
    /// A runtime or action error surfaced while executing.
    #[error("{detail}")]
    Runtime { detail: String },
    /// A self-update check or install failed.
    #[error("update failed: {detail}")]
    Update { detail: String },
    /// The person stopped the command with Ctrl+C. `detail` says what stopped
    /// and how to go on.
    #[error("{detail}")]
    Interrupted { detail: String },
}

/// The message for a rejected command: `reason`, then `help` on the next line
/// indented by two spaces when the session sent one.
///
/// [`RejectReason::Unauthorized`] with `Some("attach first")` gives
/// `"command not permitted\n  attach first"`.
fn format_rejection_message(reason: RejectReason, help: Option<&str>) -> String {
    match help {
        Some(help) => format!("{reason}\n  {help}"),
        None => reason.to_string(),
    }
}

/// The first 10 of `running_session_names`, joined with `, `, then
/// ` and <count> more` for the rest.
///
/// `["amber-fox", "blue-owl"]` gives `amber-fox, blue-owl`, and 12 names give
/// the first 10, then ` and 2 more`.
pub(crate) fn format_running_session_names(running_session_names: &[String]) -> String {
    const MAX_LISTED_NAME_COUNT: usize = 10;
    let listed_name_count = running_session_names.len().min(MAX_LISTED_NAME_COUNT);
    let listed_names = running_session_names[..listed_name_count].join(", ");
    match running_session_names.len() - listed_name_count {
        0 => listed_names,
        unlisted_name_count => format!("{listed_names} and {unlisted_name_count} more"),
    }
}

/// The single error-to-exit-code table: every [`CliError`] class maps to the
/// [`CliExitCode`] the binary reports to the OS. A usage or config problem
/// exits 2, a session that is not running exits 3, an unreachable IPC
/// endpoint, a server with another certificate, a refused protocol version, a refused connection token, a server
/// that koshi 0.1.0 to 0.4.0 started, a session that is restarting, a session
/// or a router that did not answer in time, or a session that took a request
/// and gave no answer exits 4, and a runtime error, a koshi or a server on
/// another machine that is too old, a server that lets this machine in no more,
/// a rejected command, or a failed update exits 1. A request that failed on
/// another machine exits with the code that machine gave.
impl From<&CliError> for CliExitCode {
    fn from(cli_error: &CliError) -> Self {
        match cli_error {
            CliError::UnknownAction { .. }
            | CliError::InvalidArgs { .. }
            | CliError::UnboundKey { .. }
            | CliError::InvalidKeybindingFile { .. }
            | CliError::Config { .. }
            | CliError::InSessionEnv { .. } => CliExitCode::UsageOrConfig,
            CliError::IpcUnavailable { .. }
            | CliError::ServerCertificateMismatch { .. }
            | CliError::ProtocolVersionRefused { .. }
            | CliError::ConnectionTokenRefused { .. }
            | CliError::PreviousReleaseServer { .. }
            | CliError::SessionRestarting { .. }
            | CliError::SessionAnswerTimedOut
            | CliError::RouterAnswerTimedOut
            | CliError::RemoteRequestUnanswered { .. }
            | CliError::RemoteStartUnanswered { .. }
            | CliError::CommittedRequestUnanswered { .. } => CliExitCode::IpcUnavailable,
            CliError::SessionNotFound { .. }
            | CliError::UnknownSession { .. }
            | CliError::RemoteSessionNotRunning { .. }
            | CliError::NoSessions => CliExitCode::SessionNotFound,
            CliError::Runtime { .. }
            | CliError::OutdatedKoshi { .. }
            | CliError::OutdatedServer { .. }
            | CliError::AccessRefused { .. }
            | CliError::CommandRejected { .. }
            | CliError::Update { .. } => CliExitCode::RuntimeAction,
            CliError::RemoteRequestFailed { exit_code, .. } => *exit_code,
            CliError::Interrupted { .. } => CliExitCode::Interrupted,
        }
    }
}

#[cfg(test)]
mod tests;
