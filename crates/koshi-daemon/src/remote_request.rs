//! Running one request of a command typed with `--remote` on another machine.
//!
//! The caller's grant decides which sessions exist for it. A secret of the
//! whole machine reaches every session of this user. A secret of one session
//! reaches that session alone, and every other session is answered as one that
//! does not run, in the same words, whether it runs or not.
//!
//! The session is picked by the rules a command typed on this machine goes by
//! ([`koshi_link::targeting`]), over a census of the sessions the grant
//! reaches. The exchange with that session names the caller, so the session
//! applies the rules of the grant to what it runs.

use std::cell::RefCell;
use std::path::Path;
use std::time::Instant;

use koshi_core::command::{CliExitCode, CommandEnvelope, CommandResult, CommandSource};
use koshi_core::command_target::{SessionReference, SessionRequest, SessionTarget};
use koshi_core::ids::{ClientId, CommandId, SessionId};
use koshi_ipc::endpoint::RESTART_WINDOW_DURATION;
use koshi_ipc::protocol::{IpcRequestKind, IpcResult, RemoteCaller};
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::{
    RemoteRequest, RemoteRequestAnswer, RemoteRequestFailure, RemoteServerFrame,
};
use koshi_ipc::wire::WireName;
use koshi_link::discovery::{self, Discovered, SessionCensusPlan};
use koshi_link::error::CliError;
use koshi_link::ipc_client;
use koshi_link::server_versions::list_server_version_rows;
use koshi_link::session_end::end_session;
use koshi_link::targeting::{
    narrow_census_to_session, resolve_detach_target, resolve_session_address, select_target_session,
};

/// The caller a request runs for, and the sessions its grant reaches.
pub(crate) struct RemoteRequestCaller<'caller> {
    /// The directory that holds the endpoint files of this user's sessions.
    pub(crate) runtime_directory: &'caller Path,
    /// How far the grant of the caller reaches.
    pub(crate) token_scope: &'caller TokenScope,
    /// The caller, as the session-plane Hello names it.
    pub(crate) remote_caller: &'caller RemoteCaller,
}

/// Run `remote_request` for `request_caller` and build the
/// [`RemoteServerFrame::RequestAnswer`] that answers it.
///
/// A failure carries the exit code and the message that the same command typed
/// on this machine ends with.
pub(crate) fn run_remote_request(
    request_caller: &RemoteRequestCaller<'_>,
    remote_request: RemoteRequest,
) -> RemoteServerFrame {
    let gap_notes = RefCell::new(Vec::new());
    let request_result = match request_caller.answer_request(remote_request, &gap_notes) {
        Ok(request_answer) => Ok(Box::new(request_answer)),
        Err(request_error) => Err(RemoteRequestFailure {
            exit_code: CliExitCode::from(&request_error),
            message: request_error.to_string(),
        }),
    };
    RemoteServerFrame::RequestAnswer {
        gap_notes: gap_notes.into_inner(),
        request_result,
    }
}

impl RemoteRequestCaller<'_> {
    /// The answer of `remote_request`. Each line that names what a census could
    /// not see goes to `gap_notes`.
    fn answer_request(
        &self,
        remote_request: RemoteRequest,
        gap_notes: &RefCell<Vec<String>>,
    ) -> Result<RemoteRequestAnswer, CliError> {
        let fetch_sessions = |session_reference: Option<&SessionReference>| {
            let mut discovered_sessions = self.fetch_granted_sessions(session_reference);
            gap_notes
                .borrow_mut()
                .append(&mut discovered_sessions.gap_notes);
            discovered_sessions
        };
        match remote_request {
            RemoteRequest::StartSession { .. } => {
                unreachable!("a start is answered by the router's dispatcher")
            }
            RemoteRequest::RunInSession {
                session_target,
                source_client_id,
                session_request,
            } => {
                let discovered_sessions = fetch_sessions(session_target.session_reference.as_ref());
                let session_id = select_target_session(&session_target, &discovered_sessions)?
                    .session
                    .session_id;
                self.submit_session_request(session_id, source_client_id, session_request)
                    .map(RemoteRequestAnswer::CommandResult)
            }
            RemoteRequest::ListPaneListeningPorts {
                session_reference,
                pane_id,
            } => {
                let session_target = SessionTarget {
                    session_reference,
                    pane_id: Some(pane_id),
                    ..SessionTarget::default()
                };
                let discovered_sessions = fetch_sessions(session_target.session_reference.as_ref());
                let session_id = select_target_session(&session_target, &discovered_sessions)?
                    .session
                    .session_id;
                match self.exchange_with_session(
                    session_id,
                    IpcRequestKind::ListPaneListeningPorts { pane_id },
                )? {
                    IpcResult::PaneListeningPorts { ports } => {
                        Ok(RemoteRequestAnswer::PaneListeningPorts { ports })
                    }
                    IpcResult::ForwardRefused { message } => {
                        Err(CliError::Runtime { detail: message })
                    }
                    unexpected_result => {
                        Err(build_unexpected_session_answer_error(&unexpected_result))
                    }
                }
            }
            RemoteRequest::DescribeSessions { session_reference } => {
                let discovered_sessions = narrow_census_to_session(
                    fetch_sessions(session_reference.as_ref()),
                    session_reference.as_ref(),
                )?;
                Ok(RemoteRequestAnswer::Sessions {
                    session_overviews: discovered_sessions.sessions,
                    unasked_session_count: discovered_sessions.unasked_session_count,
                    unread_path_count: discovered_sessions.unread_path_count,
                })
            }
            RemoteRequest::Detach { detach_target } => {
                let (session_id, _, detach_command) =
                    resolve_detach_target(&detach_target, || fetch_sessions(None))?;
                self.submit_session_request(
                    self.require_granted_session(session_id)?,
                    None,
                    SessionRequest::Command(Box::new(detach_command)),
                )
                .map(RemoteRequestAnswer::CommandResult)
            }
            RemoteRequest::KillSession { session_reference } => {
                let (session_id, _) = resolve_session_address(
                    session_reference.as_ref(),
                    "koshi kill-session <name>",
                    || fetch_sessions(None),
                )?;
                end_session(
                    self.runtime_directory,
                    None,
                    self.require_granted_session(session_id)?,
                    None,
                )
                .map(RemoteRequestAnswer::SessionEnded)
            }
            RemoteRequest::ListServerVersions { session_reference } => {
                let session_id = match (&session_reference, self.token_scope) {
                    (Some(session_reference), _) => {
                        let (session_id, _) = resolve_session_address(
                            Some(session_reference),
                            "koshi server-version --session <name>",
                            || fetch_sessions(None),
                        )?;
                        Some(self.require_granted_session(session_id)?)
                    }
                    (None, TokenScope::Session(granted_session_id)) => Some(*granted_session_id),
                    (None, TokenScope::HostWide) => None,
                };
                let mut version_report = list_server_version_rows(
                    self.runtime_directory,
                    None,
                    session_id.map(|session_id| (session_id, None)),
                );
                gap_notes.borrow_mut().append(&mut version_report.gap_notes);
                Ok(RemoteRequestAnswer::ServerVersions(version_report))
            }
        }
    }

    /// Ask the sessions `session_reference` can name, among the ones the grant
    /// reaches, to describe themselves.
    ///
    /// A grant of one session asks that session alone, whatever
    /// `session_reference` names. With a grant of the whole machine, an id asks
    /// that one session, and a name or `None` asks every session of this user.
    /// One session has [`RESTART_WINDOW_DURATION`] to answer, and every session
    /// together [`SERVER_ANSWER_TIMEOUT_DURATION`](ipc_client::SERVER_ANSWER_TIMEOUT_DURATION).
    fn fetch_granted_sessions(&self, session_reference: Option<&SessionReference>) -> Discovered {
        let asked_session_id = match (self.token_scope, session_reference) {
            (TokenScope::Session(granted_session_id), _) => Some(*granted_session_id),
            (TokenScope::HostWide, Some(SessionReference::SessionId(session_id))) => {
                Some(*session_id)
            }
            (TokenScope::HostWide, _) => None,
        };
        let Some(asked_session_id) = asked_session_id else {
            return discovery::fetch_all_session_overviews(self.runtime_directory, None);
        };
        let census_plan = SessionCensusPlan {
            session_asks: vec![(asked_session_id, None)],
            ..SessionCensusPlan::default()
        };
        discovery::fetch_planned_session_overviews(
            self.runtime_directory,
            census_plan,
            Instant::now() + RESTART_WINDOW_DURATION,
        )
    }

    /// `session_id`, when the grant reaches that session.
    ///
    /// # Errors
    /// [`CliError::SessionNotFound`] naming the id for a session outside the
    /// grant.
    fn require_granted_session(&self, session_id: SessionId) -> Result<SessionId, CliError> {
        if self.token_scope.is_allowed_for_session(session_id) {
            Ok(session_id)
        } else {
            Err(CliError::SessionNotFound {
                session_name: session_id.to_string(),
            })
        }
    }

    /// Run `session_request` in the session `session_id`, with a source that
    /// names `source_client_id`, and hand back the session's result. A
    /// pane-opening command with no working directory keeps none.
    fn submit_session_request(
        &self,
        session_id: SessionId,
        source_client_id: Option<ClientId>,
        session_request: SessionRequest,
    ) -> Result<CommandResult, CliError> {
        let command_id = CommandId::new();
        let command_source = CommandSource::from_external_cli(Some(session_id), source_client_id);
        let request_kind = match session_request {
            SessionRequest::Command(command) => IpcRequestKind::SubmitCommand {
                command_envelope: Box::new(CommandEnvelope::from_parts(
                    command_id,
                    command_source,
                    *command,
                )),
                fired_action: None,
            },
            SessionRequest::ClientAction(action_reference) => IpcRequestKind::RunClientAction {
                command_id,
                command_source,
                action_reference,
            },
        };
        match self.exchange_with_session(session_id, request_kind)? {
            IpcResult::CommandResult(command_result) => Ok(command_result),
            unexpected_result => Err(build_unexpected_session_answer_error(&unexpected_result)),
        }
    }

    /// What the session `session_id` answers to `request_kind`, sent for this
    /// caller, as [`ipc_client::submit_remote_caller_request`] gives it.
    fn exchange_with_session(
        &self,
        session_id: SessionId,
        request_kind: IpcRequestKind,
    ) -> Result<IpcResult, CliError> {
        ipc_client::submit_remote_caller_request(
            self.runtime_directory,
            session_id,
            self.remote_caller,
            request_kind,
        )
    }
}

/// The failure for `session_answer`, an answer of another kind than the request
/// asks for. The request may have run.
fn build_unexpected_session_answer_error(session_answer: &IpcResult) -> CliError {
    CliError::CommittedRequestUnanswered {
        detail: format!("it answered {}", session_answer.get_wire_name()),
    }
}

#[cfg(test)]
mod tests;
