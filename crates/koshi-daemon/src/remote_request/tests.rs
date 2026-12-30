//! Tests for running one request of a command typed with `--remote`: which
//! sessions a grant reaches, what each refusal says, what the session is told
//! about the caller, and what a session that does not answer or that ends
//! during the request gives.

use std::sync::mpsc::{self, Receiver};

use koshi_core::command::{Command, DetachArgs, NewPaneArgs};
use koshi_core::command_target::{DetachTarget, TabReference};
use koshi_core::discovery::{ServerKind, SessionOverview};
use koshi_core::event::RejectReason;
use koshi_core::ids::{PaneId, TabId};
use koshi_ipc::protocol::{IpcErrorCode, IpcErrorPayload};
use koshi_test_support::fixtures::{
    build_new_pane_args, build_session_overview, build_test_runtime_directory,
    spawn_stand_in_session,
};
use tempfile::TempDir;

use super::*;

/// One request that a stand-in session got: the caller its Hello named, and the
/// request.
type SessionRequestRecord = (Option<RemoteCaller>, IpcRequestKind);

/// A stand-in session with one tab, one pane and one client.
struct StandInSession {
    session_id: SessionId,
    tab_id: TabId,
    pane_id: PaneId,
    client_id: ClientId,
    /// Every request the session got, in order.
    request_records: Receiver<SessionRequestRecord>,
}

/// Serve a session named `session_name` in `runtime_directory`. It describes
/// itself, and gives `answer_request`'s answer for every other request.
fn start_session(
    runtime_directory: &TempDir,
    session_name: &str,
    mut answer_request: impl FnMut(&IpcRequestKind) -> Option<IpcResult> + Send + 'static,
) -> StandInSession {
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let client_id = ClientId::new();
    let session_overview = build_session_overview(
        session_name,
        session_id,
        &[(tab_id, "one")],
        &[(pane_id, tab_id)],
        &[client_id],
    );
    let (request_record_sender, request_records) = mpsc::channel();
    spawn_stand_in_session(
        runtime_directory.path(),
        session_id,
        move |remote_caller, request_kind| {
            let _ = request_record_sender.send((remote_caller.cloned(), request_kind.clone()));
            match request_kind {
                IpcRequestKind::Discovery => Some(IpcResult::Overview(session_overview.clone())),
                request_kind => answer_request(request_kind),
            }
        },
    );
    StandInSession {
        session_id,
        tab_id,
        pane_id,
        client_id,
        request_records,
    }
}

/// The `Ok` result, with no event, for the command that `request_kind` submits.
fn accept_command(request_kind: &IpcRequestKind) -> Option<IpcResult> {
    let IpcRequestKind::SubmitCommand {
        command_envelope, ..
    } = request_kind
    else {
        return None;
    };
    Some(IpcResult::CommandResult(CommandResult::Ok {
        command_id: command_envelope.command_id,
        emitted_events: Vec::new(),
    }))
}

fn build_remote_caller(token_scope: &TokenScope) -> RemoteCaller {
    RemoteCaller {
        granted_identity: "ada".to_string(),
        grant_token_hash: "ab".repeat(32),
        has_whole_machine_grant: *token_scope == TokenScope::HostWide,
        transfer_ticket: None,
        grant_expires_at: None,
    }
}

/// The gap notes and the result of `remote_request`, run for a caller whose
/// grant reaches `token_scope`.
fn run_request(
    runtime_directory: &TempDir,
    token_scope: TokenScope,
    remote_request: RemoteRequest,
) -> (
    Vec<String>,
    Result<RemoteRequestAnswer, RemoteRequestFailure>,
) {
    let answer_frame = run_remote_request(
        &RemoteRequestCaller {
            runtime_directory: runtime_directory.path(),
            token_scope: &token_scope,
            remote_caller: &build_remote_caller(&token_scope),
        },
        remote_request,
    );
    let RemoteServerFrame::RequestAnswer {
        gap_notes,
        request_result,
    } = answer_frame
    else {
        panic!("expected a RequestAnswer, got {answer_frame:?}");
    };
    (
        gap_notes,
        request_result.map(|request_answer| *request_answer),
    )
}

/// A `new-pane` in the session that `session_target` picks.
fn build_new_pane_request(session_target: SessionTarget) -> RemoteRequest {
    RemoteRequest::RunInSession {
        session_target,
        source_client_id: None,
        session_request: SessionRequest::Command(Box::new(Command::NewPane(build_new_pane_args()))),
    }
}

fn build_session_flag_target(session_reference: SessionReference) -> SessionTarget {
    SessionTarget {
        session_reference: Some(session_reference),
        ..SessionTarget::default()
    }
}

/// The names in `session_overviews`, in order.
fn list_session_names(session_overviews: &[SessionOverview]) -> Vec<&str> {
    session_overviews
        .iter()
        .map(|session_overview| session_overview.session.session_name.as_str())
        .collect()
}

#[test]
fn a_one_session_grant_answers_every_request_for_another_session_as_one_that_does_not_run() {
    let runtime_directory = build_test_runtime_directory();
    let granted_session = start_session(&runtime_directory, "amber-fox", accept_command);
    let other_session = start_session(&runtime_directory, "blue-owl", accept_command);
    let (missing_session_id, missing_tab_id) = (SessionId::new(), TabId::new());
    let (missing_pane_id, missing_client_id) = (PaneId::new(), ClientId::new());

    // Each row builds one request that names a session, a tab, a pane or a
    // client. It runs once with the running session's, and once with ones that
    // no session has.
    type BuildRequest = fn(SessionId, TabId, PaneId, ClientId) -> RemoteRequest;
    let build_requests: [BuildRequest; 13] = [
        |session_id, _, _, _| {
            build_new_pane_request(build_session_flag_target(SessionReference::SessionId(
                session_id,
            )))
        },
        |_, tab_id, _, _| {
            build_new_pane_request(SessionTarget {
                tab_reference: Some(TabReference::TabId(tab_id)),
                ..SessionTarget::default()
            })
        },
        |_, _, pane_id, _| {
            build_new_pane_request(SessionTarget {
                pane_id: Some(pane_id),
                ..SessionTarget::default()
            })
        },
        |_, _, _, client_id| {
            build_new_pane_request(SessionTarget {
                client_id: Some(client_id),
                ..SessionTarget::default()
            })
        },
        |_, _, pane_id, _| RemoteRequest::ListPaneListeningPorts {
            session_reference: None,
            pane_id,
        },
        |session_id, _, pane_id, _| RemoteRequest::ListPaneListeningPorts {
            session_reference: Some(SessionReference::SessionId(session_id)),
            pane_id,
        },
        |session_id, _, _, _| RemoteRequest::DescribeSessions {
            session_reference: Some(SessionReference::SessionId(session_id)),
        },
        |_, _, _, client_id| RemoteRequest::Detach {
            detach_target: DetachTarget::Client(client_id),
        },
        |session_id, _, _, _| RemoteRequest::Detach {
            detach_target: DetachTarget::SoleClientOf(SessionReference::SessionId(session_id)),
        },
        |session_id, _, _, _| RemoteRequest::Detach {
            detach_target: DetachTarget::EveryClientOf(SessionReference::SessionId(session_id)),
        },
        |session_id, _, _, _| RemoteRequest::Detach {
            detach_target: DetachTarget::BareUuid(*session_id.get_uuid()),
        },
        |session_id, _, _, _| RemoteRequest::KillSession {
            session_reference: Some(SessionReference::SessionId(session_id)),
        },
        |session_id, _, _, _| RemoteRequest::ListServerVersions {
            session_reference: Some(SessionReference::SessionId(session_id)),
        },
    ];
    for build_request in build_requests {
        let run_granted_request = |remote_request: RemoteRequest| {
            let (gap_notes, request_result) = run_request(
                &runtime_directory,
                TokenScope::Session(granted_session.session_id),
                remote_request,
            );
            assert_eq!(gap_notes, Vec::<String>::new());
            request_result.expect_err("the grant does not reach that session")
        };
        let running_request = build_request(
            other_session.session_id,
            other_session.tab_id,
            other_session.pane_id,
            other_session.client_id,
        );
        let request_text = format!("{running_request:?}");
        let running_failure = run_granted_request(running_request);
        let missing_failure = run_granted_request(build_request(
            missing_session_id,
            missing_tab_id,
            missing_pane_id,
            missing_client_id,
        ));

        assert_eq!(
            running_failure.exit_code, missing_failure.exit_code,
            "{request_text}"
        );
        assert_eq!(
            running_failure
                .message
                .replace(
                    &other_session.session_id.to_string(),
                    &missing_session_id.to_string()
                )
                .replace(
                    &other_session.tab_id.to_string(),
                    &missing_tab_id.to_string()
                )
                .replace(
                    &other_session.pane_id.to_string(),
                    &missing_pane_id.to_string()
                )
                .replace(
                    &other_session.client_id.to_string(),
                    &missing_client_id.to_string()
                ),
            missing_failure.message,
            "{request_text}"
        );
    }

    // The two requests that name a session by its display name.
    for remote_request in [
        RemoteRequest::KillSession {
            session_reference: Some(SessionReference::SessionName("blue-owl".to_string())),
        },
        build_new_pane_request(build_session_flag_target(SessionReference::SessionName(
            "blue-owl".to_string(),
        ))),
    ] {
        assert_eq!(
            run_request(
                &runtime_directory,
                TokenScope::Session(granted_session.session_id),
                remote_request,
            ),
            (
                Vec::new(),
                Err(RemoteRequestFailure {
                    exit_code: CliExitCode::SessionNotFound,
                    message: "session blue-owl is not running; running sessions: amber-fox"
                        .to_string(),
                })
            )
        );
    }

    assert_eq!(
        other_session.request_records.try_iter().collect::<Vec<_>>(),
        Vec::new(),
        "the session outside the grant is asked nothing"
    );
}

#[test]
fn a_listing_holds_the_sessions_the_grant_reaches() {
    let runtime_directory = build_test_runtime_directory();
    let granted_session = start_session(&runtime_directory, "blue-owl", accept_command);
    start_session(&runtime_directory, "amber-fox", accept_command);

    for (token_scope, expected_session_names) in [
        (TokenScope::HostWide, vec!["amber-fox", "blue-owl"]),
        (
            TokenScope::Session(granted_session.session_id),
            vec!["blue-owl"],
        ),
    ] {
        let (gap_notes, request_result) = run_request(
            &runtime_directory,
            token_scope,
            RemoteRequest::DescribeSessions {
                session_reference: None,
            },
        );
        assert_eq!(gap_notes, Vec::<String>::new());
        let Ok(RemoteRequestAnswer::Sessions {
            session_overviews,
            unasked_session_count: 0,
            unread_path_count: 0,
        }) = request_result
        else {
            panic!("expected a full listing, got {request_result:?}");
        };
        assert_eq!(
            list_session_names(&session_overviews),
            expected_session_names
        );
    }

    // The router belongs to the whole machine: a grant of one session gets the
    // row of its session alone.
    let (_, request_result) = run_request(
        &runtime_directory,
        TokenScope::Session(granted_session.session_id),
        RemoteRequest::ListServerVersions {
            session_reference: None,
        },
    );
    let Ok(RemoteRequestAnswer::ServerVersions(version_report)) = request_result else {
        panic!("expected the server versions, got {request_result:?}");
    };
    assert_eq!(
        version_report
            .server_version_rows
            .iter()
            .map(|server_version_row| (
                server_version_row.server_kind,
                server_version_row.session_id
            ))
            .collect::<Vec<_>>(),
        [(ServerKind::Session, Some(granted_session.session_id))]
    );
}

#[test]
fn the_session_runs_the_command_for_the_remote_caller() {
    let runtime_directory = build_test_runtime_directory();
    let session = start_session(&runtime_directory, "amber-fox", accept_command);
    let source_client_id = Some(session.client_id);
    let remote_request = RemoteRequest::RunInSession {
        session_target: build_session_flag_target(SessionReference::SessionName(
            "amber-fox".to_string(),
        )),
        source_client_id,
        session_request: SessionRequest::Command(Box::new(Command::NewPane(build_new_pane_args()))),
    };

    let (gap_notes, request_result) =
        run_request(&runtime_directory, TokenScope::HostWide, remote_request);

    assert_eq!(gap_notes, Vec::<String>::new());
    let request_records: Vec<SessionRequestRecord> = session.request_records.try_iter().collect();
    let [(_, IpcRequestKind::Discovery), (
        remote_caller,
        IpcRequestKind::SubmitCommand {
            command_envelope,
            fired_action: None,
        },
    )] = request_records.as_slice()
    else {
        panic!("expected one Discovery and one command, got {request_records:?}");
    };
    assert_eq!(
        remote_caller,
        &Some(build_remote_caller(&TokenScope::HostWide))
    );
    assert_eq!(
        command_envelope.command_source,
        CommandSource::from_external_cli(Some(session.session_id), source_client_id)
    );
    // The working directory of the router is not the caller's.
    assert_eq!(
        command_envelope.command,
        Command::NewPane(NewPaneArgs {
            working_directory: None,
            ..build_new_pane_args()
        })
    );
    assert_eq!(
        request_result,
        Ok(RemoteRequestAnswer::CommandResult(CommandResult::Ok {
            command_id: command_envelope.command_id,
            emitted_events: Vec::new(),
        }))
    );
}

#[test]
fn a_detach_of_a_client_goes_to_the_session_that_client_is_attached_to() {
    let runtime_directory = build_test_runtime_directory();
    let first_session = start_session(&runtime_directory, "amber-fox", accept_command);
    let second_session = start_session(&runtime_directory, "blue-owl", accept_command);

    let (_, request_result) = run_request(
        &runtime_directory,
        TokenScope::HostWide,
        RemoteRequest::Detach {
            detach_target: DetachTarget::Client(second_session.client_id),
        },
    );

    let submitted_commands = |stand_in_session: &StandInSession| {
        stand_in_session
            .request_records
            .try_iter()
            .filter_map(|(_, request_kind)| match request_kind {
                IpcRequestKind::SubmitCommand {
                    command_envelope, ..
                } => Some((command_envelope.command_id, command_envelope.command)),
                _ => None,
            })
            .collect::<Vec<(CommandId, Command)>>()
    };
    assert_eq!(submitted_commands(&first_session), Vec::new());
    let second_session_commands = submitted_commands(&second_session);
    let [(command_id, Command::Detach(DetachArgs { client_id }))] =
        second_session_commands.as_slice()
    else {
        panic!("expected one Detach, got {second_session_commands:?}");
    };
    assert_eq!(*client_id, Some(second_session.client_id));
    assert_eq!(
        request_result,
        Ok(RemoteRequestAnswer::CommandResult(CommandResult::Ok {
            command_id: *command_id,
            emitted_events: Vec::new(),
        }))
    );
}

#[test]
fn a_name_of_two_sessions_is_refused_with_both_ids_and_runs_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let sessions = [
        start_session(&runtime_directory, "quiet-lake", accept_command),
        start_session(&runtime_directory, "quiet-lake", accept_command),
    ];
    let mut session_ids = [sessions[0].session_id, sessions[1].session_id];
    session_ids.sort();

    let (_, request_result) = run_request(
        &runtime_directory,
        TokenScope::HostWide,
        build_new_pane_request(build_session_flag_target(SessionReference::SessionName(
            "quiet-lake".to_string(),
        ))),
    );

    assert_eq!(
        request_result,
        Err(RemoteRequestFailure {
            exit_code: CliExitCode::RuntimeAction,
            message: format!(
                "{}\n  several sessions are named `quiet-lake`: {}, {}; use the session id",
                RejectReason::TargetAmbiguous,
                session_ids[0],
                session_ids[1]
            ),
        })
    );
    for session in sessions {
        assert_eq!(
            session
                .request_records
                .try_iter()
                .map(|(_, request_kind)| request_kind)
                .collect::<Vec<_>>(),
            [IpcRequestKind::Discovery]
        );
    }
}

#[test]
fn an_unknown_name_is_refused_with_the_names_of_the_running_sessions() {
    let runtime_directory = build_test_runtime_directory();
    start_session(&runtime_directory, "blue-owl", accept_command);
    start_session(&runtime_directory, "amber-fox", accept_command);
    let ghost_reference = || Some(SessionReference::SessionName("ghost".to_string()));

    for remote_request in [
        build_new_pane_request(SessionTarget {
            session_reference: ghost_reference(),
            ..SessionTarget::default()
        }),
        RemoteRequest::DescribeSessions {
            session_reference: ghost_reference(),
        },
        RemoteRequest::KillSession {
            session_reference: ghost_reference(),
        },
        RemoteRequest::ListServerVersions {
            session_reference: ghost_reference(),
        },
    ] {
        let request_text = format!("{remote_request:?}");
        assert_eq!(
            run_request(&runtime_directory, TokenScope::HostWide, remote_request),
            (
                Vec::new(),
                Err(RemoteRequestFailure {
                    exit_code: CliExitCode::SessionNotFound,
                    message: "session ghost is not running; running sessions: amber-fox, blue-owl"
                        .to_string(),
                })
            ),
            "{request_text}"
        );
    }
}

#[test]
fn a_session_that_does_not_answer_is_named_and_a_name_is_not_taken_as_the_only_one() {
    let runtime_directory = build_test_runtime_directory();
    let session = start_session(&runtime_directory, "amber-fox", accept_command);
    let silent_session_id = SessionId::new();
    spawn_stand_in_session(runtime_directory.path(), silent_session_id, |_, _| {
        Some(IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::RequestFailed,
            message: "no answer".to_string(),
        }))
    });

    let (gap_notes, request_result) = run_request(
        &runtime_directory,
        TokenScope::HostWide,
        build_new_pane_request(build_session_flag_target(SessionReference::SessionName(
            "amber-fox".to_string(),
        ))),
    );

    let [gap_note] = gap_notes.as_slice() else {
        panic!("expected one gap note, got {gap_notes:?}");
    };
    assert!(
        gap_note.starts_with(&format!("session {silent_session_id} did not answer: ")),
        "{gap_note}"
    );
    let request_failure = request_result.expect_err("the name may belong to two sessions");
    assert_eq!(request_failure.exit_code, CliExitCode::IpcUnavailable);
    assert!(
        request_failure
            .message
            .contains("cannot tell whether `amber-fox` is unique"),
        "{}",
        request_failure.message
    );

    // The id names one session, and the silent one is not asked.
    let (gap_notes, request_result) = run_request(
        &runtime_directory,
        TokenScope::HostWide,
        build_new_pane_request(build_session_flag_target(SessionReference::SessionId(
            session.session_id,
        ))),
    );
    assert_eq!(gap_notes, Vec::<String>::new());
    request_result.expect("the named session runs the command");
}

#[test]
fn a_session_that_ends_during_the_request_says_that_the_command_may_have_run() {
    let runtime_directory = build_test_runtime_directory();
    start_session(&runtime_directory, "amber-fox", |_| None);

    let (_, request_result) = run_request(
        &runtime_directory,
        TokenScope::HostWide,
        build_new_pane_request(SessionTarget::default()),
    );

    assert_eq!(
        request_result,
        Err(RemoteRequestFailure {
            exit_code: CliExitCode::IpcUnavailable,
            message: "IPC unavailable: the session took the request and gave no answer (ipc peer \
                      disconnected); it may still run, so check before you run it again"
                .to_string(),
        })
    );
}
