//! Where a CLI command goes: the session of the pane it is typed in, another
//! session of this machine, or a session of the machine `--remote` names.
//!
//! Inside a pane the answer is almost always "this session": the identity
//! from the pane's environment routes the command over the session's own
//! socket, and no other process is consulted. A `--client` on a verb whose
//! command carries no client field leaves the in-session path, which carries
//! no target client. Example —
//! `koshi toggle-pane-fullscreen --client client-<uuid>` typed inside a pane
//! is answered by the session that client is attached to, which may be this
//! pane's own. Outside any pane — or when `--session` names a different
//! session — the sessions the `--session` flag can name describe themselves,
//! and [`select_target_session`](koshi_link::targeting::select_target_session)
//! picks one of them.
//!
//! The session that runs the command resolves a `--tab` name.
//!
//! With `--remote`, the named machine does all of this for its own sessions,
//! by the same rules, in the one request [`submit_remote`](crate::targeting::submit_remote) sends.

use std::path::Path;

use koshi_core::command::{CommandResult, SessionEndReport};
use koshi_core::command_target::{DetachTarget, SessionReference, SessionRequest};
use koshi_core::discovery::ServerVersionReport;
use koshi_core::geometry::Direction;
use koshi_core::ids::{PaneId, SessionId};
use koshi_ipc::remote_wire::{RemoteRequest, RemoteRequestAnswer};
use koshi_link::discovery::{self, Discovered};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::targeting::{
    fetch_session_census, narrow_census_to_session, select_target_session,
};
use koshi_link::{ipc_client, remote_client};

use crate::cli::CliCommand;

/// Where one invocation goes: over the current pane's own session socket, or
/// to another running session as an external command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Submit over the in-session socket, as the issuing pane.
    InSession,
    /// Submit to `session_id`'s socket as an external invocation.
    External {
        /// The session the command is sent to.
        session_id: SessionId,
        /// The user id whose folder of the shared directory advertises the
        /// session, or `None` for a session looked up by its id alone.
        owner_user_id: Option<u32>,
        /// The pane this CLI runs in, when the command goes to the session of
        /// that pane: the pane the command acts on when it names none.
        issuing_pane_id: Option<PaneId>,
    },
}

/// Resolve where `command` goes.
///
/// With an in-session identity and no `--session` flag (or one naming the
/// current session by its id), the command stays home, and no session is
/// asked. Otherwise the sessions in scope are the ones [`fetch_session_census`]
/// gives for the `--session` flag. A session another user's folder of the
/// shared directory advertises is sent the command with that user's id.
///
/// A command that names `--client` ([`CliCommand::get_source_client_id`])
/// always goes as an external command. When it goes to the session of the
/// pane this CLI runs in, `issuing_pane_id` names that pane:
/// `koshi pin-pane --client <client>` typed in floating pane `F` pins `F` on
/// that client's screen.
///
/// `shared_sessions_base_directory` is the shared directory the `koshi.kdl`
/// layer the caller read at this process's start names, as
/// [`resolve_shared_sessions_base_directory_for_layer`](koshi_link::config::resolve_shared_sessions_base_directory_for_layer)
/// gives it. `None` looks up only this user's sessions.
pub fn resolve_command_route(
    command: &CliCommand,
    in_session_context: Option<&InSessionContext>,
    shared_sessions_base_directory: Option<&Path>,
) -> Result<Route, CliError> {
    resolve_command_route_in_runtime_directory(
        &ipc_client::resolve_runtime_directory()?,
        shared_sessions_base_directory,
        command,
        in_session_context,
    )
}

/// [`resolve_command_route`] against an explicit runtime directory, with
/// `shared_sessions_base_directory` naming where other users' sessions are
/// looked up.
fn resolve_command_route_in_runtime_directory(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    command: &CliCommand,
    in_session_context: Option<&InSessionContext>,
) -> Result<Route, CliError> {
    // The in-session route carries no target client. A command whose client
    // rides on its source never takes that route — not even back to this
    // pane's own session.
    let has_source_client = command.get_source_client_id().is_some();

    if let Some(in_session_context) = in_session_context {
        let is_staying_home = !has_source_client
            && match command.get_target_session_reference() {
                None => true,
                Some(SessionReference::SessionId(session_id)) => {
                    *session_id == in_session_context.session_id
                }
                // Another user's folder never holds this pane's own session.
                Some(SessionReference::OwnedSessionId(_)) => false,
                // A name may or may not be this session's; only a probe can tell.
                Some(SessionReference::SessionName(_)) => false,
            };
        if is_staying_home {
            return Ok(Route::InSession);
        }
    }

    let discovered_sessions = fetch_session_census(
        runtime_directory,
        shared_sessions_base_directory,
        command.get_target_session_reference(),
    )?;
    discovery::print_gap_notes(&discovered_sessions.gap_notes);
    let session_id = select_target_session(&command.build_session_target(), &discovered_sessions)?
        .session
        .session_id;
    let owner_user_id = discovered_sessions.find_owner_user_id(session_id);

    // A probe can land back on the session this CLI runs inside (e.g.
    // `--session` naming it); then the command still travels as the pane's
    // own, keeping the issuing pane as the default target. A command that
    // names `--client` travels as an external command there, with the issuing
    // pane as its default pane.
    let home_context = in_session_context.filter(|in_session_context| {
        in_session_context.session_id == session_id && owner_user_id.is_none()
    });
    if home_context.is_some() && !has_source_client {
        return Ok(Route::InSession);
    }
    Ok(Route::External {
        session_id,
        owner_user_id,
        issuing_pane_id: home_context.map(|in_session_context| in_session_context.pane_id),
    })
}

/// Send `command` to the machine named by `server_reference` and hand back the
/// dispatcher's result.
///
/// `server_reference` is the name this machine saved that server under, or the
/// `host:port` it listens on, as [`remote_client::resolve_server`] states.
///
/// One request carries the command and the flags that name its session. The
/// server picks the session among the ones its secret reaches, by the rules of
/// [`select_target_session`], and runs the command there. Nothing on this side
/// of the connection is consulted: an identity in the pane environment names a
/// session on this machine, which the named machine knows nothing about.
///
/// Nothing here creates a session. A server whose secret reaches no running
/// session refuses with the sentence of [`CliError::NoSessions`].
///
/// `new_pane_direction` is this CLI's own `layout.new-pane-direction` setting,
/// put on a pane-opening verb that was given no `--direction`.
/// `actions_run_request` is what [`build_actions_run_request`] built for
/// `actions run`, and `None` for every other verb
/// ([`CliCommand::build_session_request`]).
///
/// # Errors
/// What [`remote_client::submit_remote_request`] gives.
///
/// [`build_actions_run_request`]: crate::cli::build_actions_run_request
pub fn submit_remote(
    server_reference: &str,
    command: &CliCommand,
    new_pane_direction: Direction,
    actions_run_request: Option<SessionRequest>,
) -> Result<CommandResult, CliError> {
    let remote_request = RemoteRequest::RunInSession {
        session_target: command.build_session_target(),
        source_client_id: command.get_source_client_id(),
        session_request: command.build_session_request(
            None,
            new_pane_direction,
            actions_run_request,
        ),
    };
    submit_remote_command_request(server_reference, remote_request)
}

/// Send `remote_request`, whose answer is a command result, to the saved server
/// `server_reference` names, and hand back that result.
fn submit_remote_command_request(
    server_reference: &str,
    remote_request: RemoteRequest,
) -> Result<CommandResult, CliError> {
    match remote_client::submit_remote_request(server_reference, remote_request)? {
        RemoteRequestAnswer::CommandResult(command_result) => Ok(command_result),
        unexpected_answer => Err(remote_client::build_unexpected_request_answer_error(
            &unexpected_answer,
        )),
    }
}

/// Detach the clients `detach_target` names on the saved server
/// `server_reference` names.
pub fn detach_remote_clients(
    server_reference: &str,
    detach_target: DetachTarget,
) -> Result<CommandResult, CliError> {
    submit_remote_command_request(server_reference, RemoteRequest::Detach { detach_target })
}

/// End the session `session_reference` names on the saved server
/// `server_reference` names, or the only session its secret reaches for `None`.
pub fn kill_remote_session(
    server_reference: &str,
    session_reference: Option<&SessionReference>,
) -> Result<SessionEndReport, CliError> {
    let kill_session_request = RemoteRequest::KillSession {
        session_reference: session_reference.cloned(),
    };
    match remote_client::submit_remote_request(server_reference, kill_session_request)? {
        RemoteRequestAnswer::SessionEnded(session_end_report) => Ok(session_end_report),
        unexpected_answer => Err(remote_client::build_unexpected_request_answer_error(
            &unexpected_answer,
        )),
    }
}

/// The builds the koshi servers of the machine `server_reference` names run: the
/// session `session_reference` names, or for `None` every server its secret
/// reaches.
pub fn list_remote_server_versions(
    server_reference: &str,
    session_reference: Option<&SessionReference>,
) -> Result<ServerVersionReport, CliError> {
    let list_versions_request = RemoteRequest::ListServerVersions {
        session_reference: session_reference.cloned(),
    };
    match remote_client::submit_remote_request(server_reference, list_versions_request)? {
        RemoteRequestAnswer::ServerVersions(version_report) => Ok(version_report),
        unexpected_answer => Err(remote_client::build_unexpected_request_answer_error(
            &unexpected_answer,
        )),
    }
}

/// The session `session_reference` names on the saved server `server_reference`
/// names, or for `None` every session its secret reaches.
pub fn fetch_remote_sessions(
    server_reference: &str,
    session_reference: Option<&SessionReference>,
) -> Result<Discovered, CliError> {
    let describe_sessions_request = RemoteRequest::DescribeSessions {
        session_reference: session_reference.cloned(),
    };
    match remote_client::submit_remote_request(server_reference, describe_sessions_request)? {
        RemoteRequestAnswer::Sessions {
            session_overviews,
            unasked_session_count,
            unread_path_count,
        } => Ok(Discovered {
            sessions: session_overviews,
            unasked_session_count,
            unread_path_count,
            ..Discovered::default()
        }),
        unexpected_answer => Err(remote_client::build_unexpected_request_answer_error(
            &unexpected_answer,
        )),
    }
}

/// Every running session, each asked to describe itself, with what the census
/// could not see printed on stderr
/// ([`print_gap_notes`](discovery::print_gap_notes)).
pub(crate) fn fetch_all_sessions_and_print_gaps(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
) -> Discovered {
    let discovered_sessions =
        discovery::fetch_all_session_overviews(runtime_directory, shared_sessions_base_directory);
    discovery::print_gap_notes(&discovered_sessions.gap_notes);
    discovered_sessions
}

/// The sessions a `--session` flag puts in scope: the census
/// [`fetch_session_census`] takes for it, narrowed to the session a name
/// matches ([`narrow_census_to_session`]). What the census could not see prints
/// on stderr.
pub fn resolve_session_scope(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    session_reference: Option<&SessionReference>,
) -> Result<Discovered, CliError> {
    let discovered_sessions = fetch_session_census(
        runtime_directory,
        shared_sessions_base_directory,
        session_reference,
    )?;
    discovery::print_gap_notes(&discovered_sessions.gap_notes);
    narrow_census_to_session(discovered_sessions, session_reference)
}

#[cfg(test)]
mod tests;
