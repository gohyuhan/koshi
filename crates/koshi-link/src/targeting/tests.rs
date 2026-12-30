//! Tests for picking the session a command goes to: count rules, explicit
//! targets, the targets of `koshi kill-session` and `koshi detach`, and every
//! refusal, checked against hand-built session overviews.

use std::collections::HashMap;

use koshi_core::command::CliExitCode;
use koshi_core::ids::PaneId;
use koshi_test_support::fixtures::{build_floating_pane_discovery, build_session_overview};
use uuid::{uuid, Uuid};

use super::*;

/// The target of a command that names nothing, of a verb whose only session
/// choice flag is `--session`.
fn build_session_flag_target() -> SessionTarget {
    SessionTarget {
        session_choice_flags: vec!["--session <name-or-id>".to_string()],
        ..SessionTarget::default()
    }
}

/// A new session named `session_name` with no tab, pane or client.
fn build_empty_session(session_name: &str) -> SessionOverview {
    build_session_overview(session_name, SessionId::new(), &[], &[], &[])
}

/// A census where every running session answered — the normal case, and the
/// only one in which a "nowhere" or count-rule answer is trustworthy.
fn build_complete_discovery<const N: usize>(session_overviews: [SessionOverview; N]) -> Discovered {
    Discovered {
        sessions: session_overviews.to_vec(),
        unasked_session_count: 0,
        unread_path_count: 0,
        owner_user_id_by_session_id: std::collections::HashMap::new(),
        gap_notes: Vec::new(),
    }
}

/// A census missing `unasked_session_count` sessions: they are running and listening, but
/// none of them could be asked what they hold.
fn build_incomplete_discovery<const N: usize>(
    session_overviews: [SessionOverview; N],
    unasked_session_count: usize,
) -> Discovered {
    Discovered {
        sessions: session_overviews.to_vec(),
        unasked_session_count,
        unread_path_count: 0,
        owner_user_id_by_session_id: std::collections::HashMap::new(),
        gap_notes: Vec::new(),
    }
}

/// The rejection reason inside a `CommandRejected`, or a panic naming what
/// came back instead.
fn read_rejection_reason(selection_error: &CliError) -> RejectReason {
    match selection_error {
        CliError::CommandRejected { reason, .. } => *reason,
        unexpected_error => panic!("expected a rejection, got {unexpected_error:?}"),
    }
}

/// The hint inside a `CommandRejected`, or a panic naming what came back
/// instead.
fn read_rejection_help(selection_error: &CliError) -> String {
    match selection_error {
        CliError::CommandRejected {
            help: Some(help), ..
        } => help.clone(),
        unexpected_error => {
            panic!("expected a rejection carrying a hint, got {unexpected_error:?}")
        }
    }
}

/// The session a `koshi kill-session` naming `session_name` goes to, over the
/// census `discovered_sessions`.
fn resolve_kill_session_address(
    session_name: Option<&str>,
    discovered_sessions: Discovered,
) -> Result<(SessionId, Option<u32>), CliError> {
    let session_reference =
        session_name.map(|session_name| SessionReference::SessionName(session_name.to_string()));
    resolve_session_address(
        session_reference.as_ref(),
        "koshi kill-session <name>",
        || discovered_sessions,
    )
}

#[test]
fn sole_running_session_is_the_default() {
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        session_id,
        &[(tab_id, "one")],
        &[],
        &[],
    )]);
    let selected_session_overview =
        select_target_session(&build_session_flag_target(), &discovered_sessions)
            .expect("sole session");
    assert_eq!(selected_session_overview.session.session_id, session_id);
}

#[test]
fn no_running_session_reports_no_sessions() {
    let selection_error =
        select_target_session(&build_session_flag_target(), &build_complete_discovery([]))
            .expect_err("nothing to target");
    assert!(matches!(selection_error, CliError::NoSessions));
}

#[test]
fn a_sole_answering_session_is_not_the_default_while_another_is_unasked() {
    // One session answered, one is running but could not be asked. The
    // selection picks neither and refuses.
    let discovered_sessions = build_incomplete_discovery(
        [build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[],
            &[],
            &[],
        )],
        1,
    );
    let selection_error = select_target_session(&build_session_flag_target(), &discovered_sessions)
        .expect_err("census incomplete");
    assert!(
        matches!(&selection_error, CliError::IpcUnavailable { detail }
            if detail == "cannot tell which session to target; name one with \
                          --session <name-or-id> (1 running session did not answer)"),
        "got {selection_error:?}"
    );
}

#[test]
fn no_answer_at_all_is_not_reported_as_no_sessions() {
    // The only running session could not be asked. The error names the
    // session that did not answer.
    let selection_error = select_target_session(
        &build_session_flag_target(),
        &build_incomplete_discovery([], 1),
    )
    .expect_err("census empty");
    assert!(
        matches!(&selection_error, CliError::IpcUnavailable { detail }
            if detail == "cannot tell which session to target; name one with \
                          --session <name-or-id> (1 running session did not answer)"),
        "got {selection_error:?}"
    );
}

#[test]
fn an_unasked_session_does_not_turn_an_explicit_target_into_not_found() {
    let discovered_sessions = build_incomplete_discovery(
        [build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[],
            &[],
            &[],
        )],
        1,
    );
    let pane_id = PaneId::new();
    let selection_error = select_target_session(
        &SessionTarget {
            pane_id: Some(pane_id),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("the pane may be in the session that stayed silent");
    assert!(
        matches!(&selection_error, CliError::IpcUnavailable { detail }
        if *detail == format!(
            "pane {pane_id} is in none of the sessions that answered \
             (1 running session did not answer)"
        )),
        "got {selection_error:?}"
    );

    let session_reference = SessionReference::SessionName("blue-owl".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("the name may belong to the session that stayed silent");
    assert!(
        matches!(&selection_error, CliError::IpcUnavailable { detail }
            if detail == "`blue-owl` is not among the sessions that answered \
                          (1 running session did not answer)"),
        "got {selection_error:?}"
    );
}

#[test]
fn a_session_name_with_one_match_is_refused_while_a_session_is_unasked() {
    // The unasked session may carry the same name, so "exactly one is named
    // amber-fox" cannot be claimed — the same refusal kill-session gives.
    let discovered_sessions = build_incomplete_discovery(
        [build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[],
            &[],
            &[],
        )],
        1,
    );
    let session_reference = SessionReference::SessionName("amber-fox".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("the unasked session may share the name");
    assert!(
        matches!(&selection_error, CliError::IpcUnavailable { detail }
            if detail
                == "cannot tell whether `amber-fox` is unique \
                    (1 running session did not answer)"),
        "got {selection_error:?}"
    );
}

#[test]
fn a_tab_name_with_one_match_is_refused_while_a_session_is_unasked() {
    // One answering session holds tab `logs`, and one session could not be
    // asked. The tab name is refused.
    let tab_id = TabId::new();
    let discovered_sessions = build_incomplete_discovery(
        [build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[(tab_id, "logs")],
            &[],
            &[],
        )],
        1,
    );
    let selection_error = select_session_for_tab(
        &TabReference::TabName("logs".to_string()),
        &discovered_sessions,
    )
    .expect_err("the unasked session may hold a tab of that name");
    assert!(
        matches!(&selection_error, CliError::IpcUnavailable { detail }
            if detail
                == "cannot tell whether tab `logs` is unique \
                    (1 running session did not answer)"),
        "got {selection_error:?}"
    );
}

#[test]
fn two_answering_sessions_stay_ambiguous_even_with_one_unasked() {
    // Two sessions answered and one could not be asked: the selection is
    // ambiguous.
    let discovered_sessions = build_incomplete_discovery(
        [
            build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
            build_session_overview("blue-owl", SessionId::new(), &[], &[], &[]),
        ],
        1,
    );
    let selection_error = select_target_session(&build_session_flag_target(), &discovered_sessions)
        .expect_err("ambiguous");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetAmbiguous
    );
}

#[test]
fn two_running_sessions_demand_the_session_flag() {
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
        build_session_overview("blue-owl", SessionId::new(), &[], &[], &[]),
    ]);
    let selection_error = select_target_session(&build_session_flag_target(), &discovered_sessions)
        .expect_err("ambiguous");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetAmbiguous
    );
}

#[test]
fn session_name_matches_exactly_one() {
    let target_session_id = SessionId::new();
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
        build_session_overview("blue-owl", target_session_id, &[], &[], &[]),
    ]);
    let session_reference = SessionReference::SessionName("blue-owl".to_string());
    let selected_session_overview = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect("unique name");
    assert_eq!(
        selected_session_overview.session.session_id,
        target_session_id
    );
}

#[test]
fn unknown_session_name_is_not_running() {
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[],
        &[],
        &[],
    )]);
    let session_reference = SessionReference::SessionName("blue-owl".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("no match");
    assert_eq!(
        CliExitCode::from(&selection_error),
        CliExitCode::SessionNotFound
    );
    assert_eq!(
        selection_error.to_string(),
        "session blue-owl is not running; running sessions: amber-fox"
    );
}

#[test]
fn duplicate_session_name_is_ambiguous() {
    let first_session_id = SessionId::from_uuid(uuid!("019bb2ba-0000-7000-8000-000000000001"));
    let second_session_id = SessionId::from_uuid(uuid!("019bb2ba-0000-7000-8000-000000000002"));
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", first_session_id, &[], &[], &[]),
        build_session_overview("amber-fox", second_session_id, &[], &[], &[]),
    ]);
    let session_reference = SessionReference::SessionName("amber-fox".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("two match");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetAmbiguous
    );
    assert_eq!(
        read_rejection_help(&selection_error),
        "several sessions are named `amber-fox`: \
         session-019bb2ba-0000-7000-8000-000000000001, \
         session-019bb2ba-0000-7000-8000-000000000002; use the session id"
    );
}

#[test]
fn session_id_not_advertised_is_not_running() {
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[],
        &[],
        &[],
    )]);
    let missing_session_id = SessionId::new();
    let session_reference = SessionReference::SessionId(missing_session_id);
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("not running");
    assert_eq!(
        selection_error.to_string(),
        format!("session {missing_session_id} is not running; running sessions: amber-fox")
    );
}

#[test]
fn explicit_pane_picks_its_owning_session() {
    let target_session_id = SessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
        build_session_overview(
            "blue-owl",
            target_session_id,
            &[(tab_id, "one")],
            &[(pane_id, tab_id)],
            &[],
        ),
    ]);
    let selected_session_overview = select_target_session(
        &SessionTarget {
            pane_id: Some(pane_id),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect("owner found");
    assert_eq!(
        selected_session_overview.session.session_id,
        target_session_id
    );
}

#[test]
fn pane_in_no_session_is_not_found() {
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[],
        &[],
        &[],
    )]);
    let selection_error = select_target_session(
        &SessionTarget {
            pane_id: Some(PaneId::new()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("nowhere");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetNotFound
    );
}

#[test]
fn explicit_session_with_a_pane_from_another_session_refuses() {
    let named_session_id = SessionId::new();
    let other_tab_id = TabId::new();
    let foreign_pane_id = PaneId::from_uuid(uuid!("019bb2ba-0006-7000-8000-000000000001"));
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", named_session_id, &[], &[], &[]),
        build_session_overview(
            "blue-owl",
            SessionId::new(),
            &[(other_tab_id, "one")],
            &[(foreign_pane_id, other_tab_id)],
            &[],
        ),
    ]);
    let session_reference = SessionReference::SessionName("amber-fox".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            pane_id: Some(foreign_pane_id),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("mismatch never retargets");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetNotFound
    );
    // The session answers an in-session `--pane` it does not hold with the
    // same text.
    assert_eq!(
        read_rejection_help(&selection_error),
        "pane pane-019bb2ba-0006-7000-8000-000000000001 is not in session `amber-fox`"
    );
}

#[test]
fn explicit_client_picks_its_session() {
    let target_session_id = SessionId::new();
    let tab_id = TabId::new();
    let client_id = ClientId::new();
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
        build_session_overview(
            "blue-owl",
            target_session_id,
            &[(tab_id, "one")],
            &[],
            &[client_id],
        ),
    ]);
    let selected_session_overview = select_target_session(
        &SessionTarget {
            client_id: Some(client_id),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect("owner found");
    assert_eq!(
        selected_session_overview.session.session_id,
        target_session_id
    );
}

#[test]
fn detached_client_is_not_found_anywhere() {
    let tab_id = TabId::new();
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[(tab_id, "one")],
        &[],
        &[],
    )]);
    let selection_error = select_target_session(
        &SessionTarget {
            client_id: Some(ClientId::new()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("attached only");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetNotFound
    );
}

#[test]
fn a_client_from_another_session_is_not_retargeted() {
    let named_session_id = SessionId::new();
    let other_tab_id = TabId::new();
    let foreign_client_id = ClientId::from_uuid(uuid!("019bb2ba-0006-7000-8000-000000000003"));
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", named_session_id, &[], &[], &[]),
        build_session_overview(
            "blue-owl",
            SessionId::new(),
            &[(other_tab_id, "one")],
            &[],
            &[foreign_client_id],
        ),
    ]);
    let session_reference = SessionReference::SessionName("amber-fox".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            session_reference: Some(session_reference.clone()),
            client_id: Some(foreign_client_id),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("mismatch never retargets");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetNotFound
    );
    // The session answers an in-session `--client` it does not hold with the
    // same text.
    assert_eq!(
        read_rejection_help(&selection_error),
        "client client-019bb2ba-0006-7000-8000-000000000003 is not attached to session `amber-fox`"
    );
}

#[test]
fn tab_id_picks_its_owning_session() {
    let target_session_id = SessionId::new();
    let tab_id = TabId::new();
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
        build_session_overview("blue-owl", target_session_id, &[(tab_id, "one")], &[], &[]),
    ]);
    let tab_reference = TabReference::TabId(tab_id);
    let selected_session_overview = select_target_session(
        &SessionTarget {
            tab_reference: Some(tab_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect("owner found");
    assert_eq!(
        selected_session_overview.session.session_id,
        target_session_id
    );
}

#[test]
fn tab_name_owned_by_two_sessions_is_ambiguous() {
    let first_tab_id = TabId::from_uuid(uuid!("019bb2ba-0001-7000-8000-000000000001"));
    let second_tab_id = TabId::from_uuid(uuid!("019bb2ba-0001-7000-8000-000000000002"));
    let discovered_sessions = build_complete_discovery([
        build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[(first_tab_id, "logs")],
            &[],
            &[],
        ),
        build_session_overview(
            "blue-owl",
            SessionId::new(),
            &[(second_tab_id, "logs")],
            &[],
            &[],
        ),
    ]);
    let tab_reference = TabReference::TabName("logs".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            tab_reference: Some(tab_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("two owners");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetAmbiguous
    );
    assert_eq!(
        read_rejection_help(&selection_error),
        "several tabs are named `logs`: \
         tab-019bb2ba-0001-7000-8000-000000000001 in session `amber-fox`, \
         tab-019bb2ba-0001-7000-8000-000000000002 in session `blue-owl`; \
         use the tab id or --session"
    );
}

#[test]
fn two_tabs_of_one_session_sharing_a_name_are_ambiguous() {
    // Both matches live in one session: that session is the unambiguous
    // owner, and resolving the tab inside it refuses with the ids —
    // `--session` is not offered, only the tab ids tell them apart.
    let session_id = SessionId::new();
    let first_tab_id = TabId::from_uuid(uuid!("019bb2ba-0002-7000-8000-000000000001"));
    let second_tab_id = TabId::from_uuid(uuid!("019bb2ba-0002-7000-8000-000000000002"));
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        session_id,
        &[(first_tab_id, "logs"), (second_tab_id, "logs")],
        &[],
        &[],
    )]);
    let tab_reference = TabReference::TabName("logs".to_string());

    let selected_session_overview = select_target_session(
        &SessionTarget {
            tab_reference: Some(tab_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect("one owning session");
    assert_eq!(selected_session_overview.session.session_id, session_id);

    let tab_resolution_error = resolve_target_tab(selected_session_overview, &tab_reference)
        .expect_err("two tabs share the name");
    assert_eq!(
        read_rejection_reason(&tab_resolution_error),
        RejectReason::TargetAmbiguous
    );
    assert_eq!(
        read_rejection_help(&tab_resolution_error),
        "several tabs are named `logs` in session `amber-fox`: \
         tab-019bb2ba-0002-7000-8000-000000000001, \
         tab-019bb2ba-0002-7000-8000-000000000002; \
         use the tab id"
    );
}

#[test]
fn inspecting_a_duplicated_tab_name_in_one_session_lists_its_ids() {
    let first_tab_id = TabId::from_uuid(uuid!("019bb2ba-0004-7000-8000-000000000001"));
    let second_tab_id = TabId::from_uuid(uuid!("019bb2ba-0004-7000-8000-000000000002"));
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[(first_tab_id, "logs"), (second_tab_id, "logs")],
        &[],
        &[],
    )]);

    let tab_resolution_error = resolve_tab_reference(
        &discovered_sessions,
        &TabReference::TabName("logs".to_string()),
    )
    .expect_err("two tabs share the name");
    assert_eq!(
        read_rejection_reason(&tab_resolution_error),
        RejectReason::TargetAmbiguous
    );
    assert_eq!(
        read_rejection_help(&tab_resolution_error),
        "several tabs are named `logs` in session `amber-fox`: \
         tab-019bb2ba-0004-7000-8000-000000000001, \
         tab-019bb2ba-0004-7000-8000-000000000002; \
         use the tab id"
    );
}

#[test]
fn duplicate_tabs_spanning_sessions_still_offer_the_session_flag() {
    // Two matches in one session plus one in another: the matches span
    // sessions, so `--session` can still narrow to the session with the
    // unique tab.
    let first_tab_id = TabId::from_uuid(uuid!("019bb2ba-0003-7000-8000-000000000001"));
    let second_tab_id = TabId::from_uuid(uuid!("019bb2ba-0003-7000-8000-000000000002"));
    let third_tab_id = TabId::from_uuid(uuid!("019bb2ba-0003-7000-8000-000000000003"));
    let discovered_sessions = build_complete_discovery([
        build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[(first_tab_id, "logs"), (second_tab_id, "logs")],
            &[],
            &[],
        ),
        build_session_overview(
            "blue-owl",
            SessionId::new(),
            &[(third_tab_id, "logs")],
            &[],
            &[],
        ),
    ]);
    let tab_reference = TabReference::TabName("logs".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            tab_reference: Some(tab_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("three tabs");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetAmbiguous
    );
    assert_eq!(
        read_rejection_help(&selection_error),
        "several tabs are named `logs`: \
         tab-019bb2ba-0003-7000-8000-000000000001 in session `amber-fox`, \
         tab-019bb2ba-0003-7000-8000-000000000002 in session `amber-fox`, \
         tab-019bb2ba-0003-7000-8000-000000000003 in session `blue-owl`; \
         use the tab id or --session"
    );
}

#[test]
fn a_tab_name_no_session_holds_is_not_found() {
    let discovered_sessions = build_complete_discovery([build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[(TabId::new(), "work")],
        &[],
        &[],
    )]);
    let tab_reference = TabReference::TabName("logs".to_string());
    let selection_error = select_target_session(
        &SessionTarget {
            tab_reference: Some(tab_reference.clone()),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect_err("nowhere");
    assert_eq!(
        read_rejection_reason(&selection_error),
        RejectReason::TargetNotFound
    );
    assert_eq!(
        read_rejection_help(&selection_error),
        "no running session has tab named `logs`"
    );
}

#[test]
fn tab_name_resolves_within_the_session() {
    let session_id = SessionId::new();
    let logs_tab_id = TabId::new();
    let session_overview = build_session_overview(
        "amber-fox",
        session_id,
        &[(TabId::new(), "work"), (logs_tab_id, "logs")],
        &[],
        &[],
    );
    let resolved_tab_id = resolve_target_tab(
        &session_overview,
        &TabReference::TabName("logs".to_string()),
    )
    .expect("unique name");
    assert_eq!(resolved_tab_id, logs_tab_id);
}

#[test]
fn duplicate_tab_name_in_the_session_is_ambiguous() {
    let first_tab_id = TabId::from_uuid(uuid!("019bb2ba-0003-7000-8000-000000000001"));
    let second_tab_id = TabId::from_uuid(uuid!("019bb2ba-0003-7000-8000-000000000002"));
    let session_overview = build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[(first_tab_id, "logs"), (second_tab_id, "logs")],
        &[],
        &[],
    );
    let tab_resolution_error = resolve_target_tab(
        &session_overview,
        &TabReference::TabName("logs".to_string()),
    )
    .expect_err("two match");
    assert_eq!(
        read_rejection_reason(&tab_resolution_error),
        RejectReason::TargetAmbiguous
    );
    assert_eq!(
        read_rejection_help(&tab_resolution_error),
        "several tabs are named `logs` in session `amber-fox`: \
         tab-019bb2ba-0003-7000-8000-000000000001, \
         tab-019bb2ba-0003-7000-8000-000000000002; use the tab id"
    );
}

#[test]
fn unknown_tab_name_in_the_session_is_not_found() {
    let session_overview = build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[(TabId::new(), "work")],
        &[],
        &[],
    );
    let tab_resolution_error = resolve_target_tab(
        &session_overview,
        &TabReference::TabName("logs".to_string()),
    )
    .expect_err("no match");
    assert_eq!(
        read_rejection_reason(&tab_resolution_error),
        RejectReason::TargetNotFound
    );
    assert_eq!(
        read_rejection_help(&tab_resolution_error),
        "no tab named `logs` in session `amber-fox`"
    );
}

#[test]
fn tab_id_outside_the_session_is_not_found() {
    let session_overview = build_session_overview(
        "amber-fox",
        SessionId::new(),
        &[(TabId::new(), "work")],
        &[],
        &[],
    );
    let foreign_tab_id = TabId::from_uuid(uuid!("019bb2ba-0006-7000-8000-000000000002"));
    let tab_resolution_error =
        resolve_target_tab(&session_overview, &TabReference::TabId(foreign_tab_id))
            .expect_err("foreign tab");
    assert_eq!(
        read_rejection_reason(&tab_resolution_error),
        RejectReason::TargetNotFound
    );
    // The session answers an in-session `--tab` it does not hold with the
    // same text.
    assert_eq!(
        read_rejection_help(&tab_resolution_error),
        "tab tab-019bb2ba-0006-7000-8000-000000000002 is not in session `amber-fox`"
    );
}

#[test]
fn a_tab_id_resolves_without_any_census() {
    let tab_id = TabId::new();
    let resolved_tab_id =
        resolve_tab_reference(&build_complete_discovery([]), &TabReference::TabId(tab_id))
            .expect("an id is its own answer");
    assert_eq!(resolved_tab_id, tab_id);
}

#[test]
fn a_tab_name_resolves_across_the_sessions_in_scope() {
    let logs_tab_id = TabId::new();
    let discovered_sessions = build_complete_discovery([
        build_session_overview(
            "amber-fox",
            SessionId::new(),
            &[(TabId::new(), "work")],
            &[],
            &[],
        ),
        build_session_overview(
            "blue-owl",
            SessionId::new(),
            &[(logs_tab_id, "logs")],
            &[],
            &[],
        ),
    ]);
    let resolved_tab_id = resolve_tab_reference(
        &discovered_sessions,
        &TabReference::TabName("logs".to_string()),
    )
    .expect("one session holds it");
    assert_eq!(resolved_tab_id, logs_tab_id);
}

#[test]
fn an_explicit_floating_pane_picks_its_owning_session() {
    let target_session_id = SessionId::new();
    let htop_pane_id = PaneId::new();
    let mut target_session_overview =
        build_session_overview("blue-owl", target_session_id, &[], &[], &[]);
    target_session_overview
        .panes
        .push(build_floating_pane_discovery(
            htop_pane_id,
            target_session_id,
        ));
    let discovered_sessions = build_complete_discovery([
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
        target_session_overview,
    ]);
    let selected_session_overview = select_target_session(
        &SessionTarget {
            pane_id: Some(htop_pane_id),
            ..build_session_flag_target()
        },
        &discovered_sessions,
    )
    .expect("owner found");
    assert_eq!(
        selected_session_overview.session.session_id,
        target_session_id
    );
}

#[test]
fn a_name_selects_its_session() {
    let quiet_session_overview = build_empty_session("quiet-lake");
    let quiet_session_id = quiet_session_overview.session.session_id;
    let discovered_sessions =
        build_complete_discovery([build_empty_session("amber-fox"), quiet_session_overview]);

    assert_eq!(
        resolve_kill_session_address(Some("quiet-lake"), discovered_sessions)
            .expect("name matches"),
        (quiet_session_id, None)
    );
}

#[test]
fn a_name_selects_another_users_session_with_its_owner() {
    let quiet_session_overview = build_empty_session("quiet-lake");
    let quiet_session_id = quiet_session_overview.session.session_id;
    let discovered_sessions = Discovered {
        owner_user_id_by_session_id: HashMap::from([(quiet_session_id, 1001)]),
        ..build_complete_discovery([build_empty_session("amber-fox"), quiet_session_overview])
    };

    assert_eq!(
        resolve_kill_session_address(Some("quiet-lake"), discovered_sessions)
            .expect("name matches"),
        (quiet_session_id, Some(1001))
    );
}

#[test]
fn no_name_selects_the_only_running_session() {
    let quiet_session_overview = build_empty_session("quiet-lake");
    let quiet_session_id = quiet_session_overview.session.session_id;

    assert_eq!(
        resolve_kill_session_address(None, build_complete_discovery([quiet_session_overview]))
            .expect("sole session"),
        (quiet_session_id, None)
    );
}

#[test]
fn an_unknown_name_uses_the_session_not_found_exit_code() {
    let session_resolution_error = resolve_kill_session_address(
        Some("missing"),
        build_complete_discovery([build_empty_session("quiet-lake")]),
    )
    .expect_err("name is absent");

    assert_eq!(
        CliExitCode::from(&session_resolution_error),
        CliExitCode::SessionNotFound
    );
    assert_eq!(
        session_resolution_error.to_string(),
        "session missing is not running; running sessions: quiet-lake"
    );
}

#[test]
fn no_running_session_uses_the_session_not_found_exit_code() {
    let session_resolution_error = resolve_kill_session_address(None, build_complete_discovery([]))
        .expect_err("nothing to kill");

    assert_eq!(
        CliExitCode::from(&session_resolution_error),
        CliExitCode::SessionNotFound
    );
    let CliError::NoSessions = session_resolution_error else {
        panic!("expected NoSessions, got {session_resolution_error:?}");
    };
}

#[test]
fn duplicate_names_list_every_session_id() {
    let first_session_id = SessionId::from_uuid(Uuid::from_u128(1));
    let second_session_id = SessionId::from_uuid(Uuid::from_u128(2));
    let session_resolution_error = resolve_kill_session_address(
        Some("quiet-lake"),
        build_complete_discovery([
            build_session_overview("quiet-lake", first_session_id, &[], &[], &[]),
            build_session_overview("quiet-lake", second_session_id, &[], &[], &[]),
        ]),
    )
    .expect_err("two sessions share the name");

    let CliError::CommandRejected { reason, help } = session_resolution_error else {
        panic!("expected a rejected command");
    };
    assert_eq!(reason, RejectReason::TargetAmbiguous);
    assert_eq!(
        help,
        Some(format!(
            "several sessions are named `quiet-lake`: {first_session_id}, {second_session_id}; use the session id"
        ))
    );
}

#[test]
fn several_sessions_need_a_name() {
    let session_resolution_error = resolve_kill_session_address(
        None,
        build_complete_discovery([
            build_empty_session("quiet-lake"),
            build_empty_session("amber-fox"),
        ]),
    )
    .expect_err("several sessions need a name");

    let CliError::CommandRejected { reason, help } = session_resolution_error else {
        panic!("expected a rejected command");
    };
    assert_eq!(reason, RejectReason::TargetAmbiguous);
    assert_eq!(
        help,
        Some("several sessions are running; name one: koshi kill-session <name>".to_string())
    );
}

#[test]
fn an_incomplete_census_cannot_prove_a_name_is_unique() {
    let session_resolution_error = resolve_kill_session_address(
        Some("quiet-lake"),
        build_incomplete_discovery([build_empty_session("quiet-lake")], 1),
    )
    .expect_err("another session may share the name");

    let CliError::IpcUnavailable { detail } = session_resolution_error else {
        panic!("expected IpcUnavailable, got {session_resolution_error:?}");
    };
    assert_eq!(
        detail,
        "cannot tell whether `quiet-lake` is unique (1 running session did not answer)"
    );
}

#[test]
fn an_incomplete_census_cannot_apply_the_count_rule() {
    let session_resolution_error = resolve_kill_session_address(
        None,
        build_incomplete_discovery([build_empty_session("quiet-lake")], 1),
    )
    .expect_err("another session may be running");

    let CliError::IpcUnavailable { detail } = session_resolution_error else {
        panic!("expected IpcUnavailable, got {session_resolution_error:?}");
    };
    assert_eq!(
        detail,
        "cannot tell which session is meant; name one: koshi kill-session <name> \
         (1 running session did not answer)"
    );
}

#[test]
fn a_session_named_by_id_needs_no_census() {
    let session_id = SessionId::new();
    for (session_reference, expected_address) in [
        (SessionReference::SessionId(session_id), (session_id, None)),
        (
            SessionReference::OwnedSessionId(OwnedSessionId {
                owner_user_id: 1001,
                session_id,
            }),
            (session_id, Some(1001)),
        ),
    ] {
        let session_address = resolve_session_address(
            Some(&session_reference),
            "koshi kill-session <name>",
            || panic!("an id asks no session"),
        )
        .expect("an id is its own answer");
        assert_eq!(session_address, expected_address);
    }
}

/// The session and the command `detach_target` resolves to over
/// `discovered_sessions`.
fn resolve_detach(
    detach_target: DetachTarget,
    discovered_sessions: Discovered,
) -> Result<(SessionId, Option<u32>, Command), CliError> {
    resolve_detach_target(&detach_target, || discovered_sessions)
}

#[test]
fn a_detach_names_the_client_and_goes_to_the_session_that_holds_it() {
    let session_id = SessionId::new();
    let client_id = ClientId::new();
    let tab_id = TabId::new();
    for detach_target in [
        DetachTarget::Client(client_id),
        DetachTarget::BareUuid(*client_id.get_uuid()),
    ] {
        let discovered_sessions = Discovered {
            owner_user_id_by_session_id: HashMap::from([(session_id, 1001)]),
            ..build_complete_discovery([
                build_empty_session("amber-fox"),
                build_session_overview(
                    "blue-owl",
                    session_id,
                    &[(tab_id, "one")],
                    &[],
                    &[client_id],
                ),
            ])
        };
        assert_eq!(
            resolve_detach(detach_target, discovered_sessions).expect("the client is attached"),
            (
                session_id,
                Some(1001),
                Command::Detach(DetachArgs {
                    client_id: Some(client_id),
                }),
            )
        );
    }
}

#[test]
fn a_detach_of_a_session_names_no_client() {
    let session_id = SessionId::new();
    let build_discovery = || {
        build_complete_discovery([build_session_overview(
            "blue-owl",
            session_id,
            &[],
            &[],
            &[],
        )])
    };
    let session_name = || SessionReference::SessionName("blue-owl".to_string());
    for (detach_target, expected_command) in [
        (
            DetachTarget::SoleClientOf(session_name()),
            Command::Detach(DetachArgs { client_id: None }),
        ),
        (
            DetachTarget::BareUuid(*session_id.get_uuid()),
            Command::Detach(DetachArgs { client_id: None }),
        ),
        (
            DetachTarget::EveryClientOf(session_name()),
            Command::DetachAll,
        ),
    ] {
        assert_eq!(
            resolve_detach(detach_target, build_discovery()).expect("the session runs"),
            (session_id, None, expected_command)
        );
    }
}

#[test]
fn a_bare_uuid_no_client_carries_is_a_session_id_only_when_that_is_certain() {
    let target_uuid = uuid!("019bb2ba-0008-7000-8000-000000000001");

    let complete_answer = resolve_detach(
        DetachTarget::BareUuid(target_uuid),
        build_complete_discovery([]),
    )
    .expect("every session answered, so the id is a session's");
    assert_eq!(
        complete_answer,
        (
            SessionId::from_uuid(target_uuid),
            None,
            Command::Detach(DetachArgs { client_id: None }),
        )
    );

    let incomplete_answer = resolve_detach(
        DetachTarget::BareUuid(target_uuid),
        build_incomplete_discovery([build_empty_session("amber-fox")], 1),
    );
    let Err(CliError::IpcUnavailable { detail }) = incomplete_answer else {
        panic!("expected IpcUnavailable, got {incomplete_answer:?}");
    };
    assert_eq!(
        detail,
        "client client-019bb2ba-0008-7000-8000-000000000001 is in none of the sessions that \
         answered (1 running session did not answer)"
    );
}

#[test]
fn a_client_id_no_session_holds_is_never_read_as_a_session_id() {
    let client_id = ClientId::from_uuid(uuid!("019bb2ba-0009-7000-8000-000000000001"));
    let session_id = SessionId::from_uuid(*client_id.get_uuid());
    let detach_error = resolve_detach(
        DetachTarget::Client(client_id),
        build_complete_discovery([build_session_overview(
            "amber-fox",
            session_id,
            &[],
            &[],
            &[],
        )]),
    )
    .expect_err("no session holds the client");
    assert_eq!(
        read_rejection_reason(&detach_error),
        RejectReason::TargetNotFound
    );
    assert_eq!(
        read_rejection_help(&detach_error),
        "no running session has client client-019bb2ba-0009-7000-8000-000000000001"
    );
}

#[test]
fn a_census_narrows_to_the_session_a_name_or_an_id_matches_and_keeps_its_owner() {
    let blue_session_id = SessionId::new();
    let build_discovery = || Discovered {
        owner_user_id_by_session_id: HashMap::from([(blue_session_id, 1001)]),
        ..build_complete_discovery([
            build_empty_session("amber-fox"),
            build_session_overview("blue-owl", blue_session_id, &[], &[], &[]),
        ])
    };

    let named_census = narrow_census_to_session(
        build_discovery(),
        Some(&SessionReference::SessionName("blue-owl".to_string())),
    )
    .expect("the name matches one session");
    assert_eq!(
        named_census.sessions,
        vec![build_session_overview(
            "blue-owl",
            blue_session_id,
            &[],
            &[],
            &[]
        )]
    );
    assert_eq!(named_census.find_owner_user_id(blue_session_id), Some(1001));

    let id_census = narrow_census_to_session(
        build_discovery(),
        Some(&SessionReference::SessionId(blue_session_id)),
    )
    .expect("the id is of one session");
    assert_eq!(id_census.sessions, named_census.sessions);
    let missing_session_id = SessionId::new();
    let Err(missing_session_error) = narrow_census_to_session(
        build_discovery(),
        Some(&SessionReference::SessionId(missing_session_id)),
    ) else {
        panic!("an id of no session names nothing");
    };
    assert_eq!(
        missing_session_error.to_string(),
        format!(
            "session {missing_session_id} is not running; running sessions: amber-fox, blue-owl"
        )
    );

    let whole_census =
        narrow_census_to_session(build_discovery(), None).expect("no name keeps every session");
    assert_eq!(whole_census.sessions.len(), 2);
}
