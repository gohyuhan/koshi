//! The rows of the list, its filter and where its selection stays.

use std::time::SystemTime;

use koshi_core::attention::AttentionReasonKind;
use koshi_core::discovery::{
    PaneAttentionDiscovery, PaneDiscovery, PaneLifecycle, SessionDiscovery, TabDiscovery,
};
use koshi_core::ids::PaneId;

use super::*;

/// A session named `session_name` with one tab for each of `tab_labels`.
fn build_listed_session(session_name: &str, tab_labels: &[&str]) -> ListedSession {
    ListedSession {
        session_id: SessionId::new(),
        session_name: session_name.to_string(),
        tabs: tab_labels
            .iter()
            .map(|tab_label| ListedTab {
                tab_id: TabId::new(),
                tab_label: (*tab_label).to_string(),
                pane_folder: None,
                is_waiting: false,
            })
            .collect(),
        is_waiting: false,
        owner_user_id: None,
    }
}

fn build_answer(sessions: Vec<ListedSession>, can_start_session: bool) -> MachineUpdate {
    MachineUpdate {
        read_state: MachineReadState::Answered,
        sessions,
        can_start_session,
        unanswered_session_count: 0,
    }
}

fn build_session_entry(machine_index: usize, session: &ListedSession) -> SessionListEntry {
    SessionListEntry::Session {
        machine_index,
        session_id: session.session_id,
    }
}

/// A list of this machine and `desk`, with `shown` on the screen.
fn build_list(shown_session: &ListedSession) -> SessionList {
    SessionList::new(
        vec!["this machine".to_string(), "desk".to_string()],
        0,
        shown_session.clone(),
    )
}

#[test]
fn the_shown_session_stands_and_is_selected_before_any_read_answers() {
    let shown_session = build_listed_session("quiet-lake", &["claude"]);
    let session_list = build_list(&shown_session);

    assert_eq!(
        session_list.list_rows(),
        vec![
            SessionListRow::Machine { machine_index: 0 },
            SessionListRow::Entry(build_session_entry(0, &shown_session)),
            SessionListRow::Entry(SessionListEntry::Tab {
                machine_index: 0,
                session_id: shown_session.session_id,
                tab_id: shown_session.tabs[0].tab_id,
            }),
            SessionListRow::Machine { machine_index: 1 },
        ]
    );
    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(0, &shown_session))
    );
    assert!(session_list.is_shown_session(0, shown_session.session_id));
    assert!(!session_list.is_shown_session(1, shown_session.session_id));
}

#[test]
fn the_selection_stays_on_its_session_when_rows_arrive_above_it() {
    let shown_session = build_listed_session("quiet-lake", &[]);
    let remote_session = build_listed_session("blue-owl", &[]);
    let mut session_list = build_list(&shown_session);
    session_list.apply_machine_update(1, build_answer(vec![remote_session.clone()], false));
    session_list.select_entry(build_session_entry(1, &remote_session));

    // `amber-fox` sorts above both.
    let earlier_session = build_listed_session("amber-fox", &["vim"]);
    session_list.apply_machine_update(0, MachineUpdate::reading(vec![earlier_session.clone()]));

    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(1, &remote_session))
    );
    assert_eq!(
        session_list.list_rows()[1],
        SessionListRow::Entry(build_session_entry(0, &earlier_session))
    );
}

#[test]
fn a_session_that_ends_leaves_its_row_to_the_next_one() {
    let shown_session = build_listed_session("amber-fox", &[]);
    let middle_session = build_listed_session("blue-owl", &["vim"]);
    let last_session = build_listed_session("quiet-lake", &[]);
    let mut session_list = build_list(&shown_session);
    session_list.apply_machine_update(
        0,
        build_answer(
            vec![
                shown_session.clone(),
                middle_session.clone(),
                last_session.clone(),
            ],
            false,
        ),
    );
    let ended_entry = build_session_entry(0, &middle_session);
    session_list.select_entry(ended_entry);

    session_list.apply_machine_update(
        0,
        build_answer(vec![shown_session.clone(), last_session.clone()], false),
    );

    // The row that was drawn and then ended is gone, so an Enter on it names
    // nothing.
    assert!(!session_list.has_entry(ended_entry));
    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(0, &last_session))
    );

    // With no row after it, the row before it takes the selection.
    session_list.apply_machine_update(0, build_answer(vec![shown_session.clone()], false));
    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(0, &shown_session))
    );
}

#[test]
fn a_filter_that_matches_nothing_selects_nothing_and_clearing_it_returns_the_selection() {
    let shown_session = build_listed_session("quiet-lake", &["claude"]);
    let mut session_list = build_list(&shown_session);

    session_list.set_filter_text("zebra".to_string());
    assert_eq!(session_list.list_rows(), Vec::new());
    assert_eq!(session_list.find_selected_entry(), None);
    session_list.select_next_entry();

    session_list.set_filter_text(String::new());
    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(0, &shown_session))
    );
}

#[test]
fn the_filter_keeps_the_rows_above_a_match_and_ignores_letter_case() {
    let shown_session = build_listed_session("quiet-lake", &["claude", "vim"]);
    let mut session_list = build_list(&shown_session);
    session_list.apply_machine_update(0, build_answer(vec![shown_session.clone()], true));
    session_list.apply_machine_update(
        1,
        build_answer(vec![build_listed_session("blue-owl", &["htop"])], true),
    );

    session_list.set_filter_text("VIM".to_string());

    assert_eq!(
        session_list.list_rows(),
        vec![
            SessionListRow::Machine { machine_index: 0 },
            SessionListRow::Entry(build_session_entry(0, &shown_session)),
            SessionListRow::Entry(SessionListEntry::Tab {
                machine_index: 0,
                session_id: shown_session.session_id,
                tab_id: shown_session.tabs[1].tab_id,
            }),
        ]
    );

    // A machine that matches keeps every row under it.
    session_list.set_filter_text("desk".to_string());
    assert_eq!(session_list.list_rows().len(), 4);
    assert_eq!(
        session_list.list_rows()[3],
        SessionListRow::Entry(SessionListEntry::NewSession { machine_index: 1 })
    );
}

#[test]
fn a_machine_that_gave_no_list_keeps_its_row_and_offers_no_new_session() {
    let shown_session = build_listed_session("quiet-lake", &[]);
    let mut session_list = build_list(&shown_session);
    session_list.apply_machine_update(
        1,
        build_answer(vec![build_listed_session("blue-owl", &[])], true),
    );

    session_list.apply_machine_update(1, MachineUpdate::failed("no answer"));

    assert_eq!(
        session_list.list_rows().last(),
        Some(&SessionListRow::Machine { machine_index: 1 })
    );
    let desk = session_list.get_machine(1).expect("desk is listed");
    assert_eq!(
        desk.read_state,
        MachineReadState::Failed {
            row_text: "no answer".to_string()
        }
    );
    assert_eq!(desk.sessions, Vec::new());
    assert!(!desk.can_start_session);
}

#[test]
fn a_read_that_starts_again_keeps_the_rows_until_it_ends() {
    let shown_session = build_listed_session("quiet-lake", &[]);
    let mut session_list = build_list(&shown_session);
    session_list.apply_machine_update(0, build_answer(vec![shown_session.clone()], true));

    session_list.apply_machine_update(0, MachineUpdate::reading(Vec::new()));

    let this_machine = session_list.get_machine(0).expect("this machine is listed");
    assert_eq!(this_machine.read_state, MachineReadState::Reading);
    assert_eq!(this_machine.sessions, vec![shown_session]);
    assert!(this_machine.can_start_session);
}

#[test]
fn an_update_of_a_machine_that_is_not_listed_changes_nothing() {
    let shown_session = build_listed_session("quiet-lake", &[]);
    let mut session_list = build_list(&shown_session);
    let list_before = session_list.clone();

    session_list.apply_machine_update(2, build_answer(Vec::new(), true));

    assert_eq!(session_list, list_before);
}

#[test]
fn the_selection_stops_at_the_first_and_the_last_of_200_sessions() {
    let sessions: Vec<ListedSession> = (0..200)
        .map(|session_number| build_listed_session(&format!("session-{session_number:03}"), &[]))
        .collect();
    let mut session_list = build_list(&sessions[0]);
    session_list.apply_machine_update(0, build_answer(sessions.clone(), false));

    session_list.select_previous_entry();
    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(0, &sessions[0]))
    );
    for _ in 0..250 {
        session_list.select_next_entry();
    }
    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(0, &sessions[199]))
    );
    // Two machine rows and 200 sessions.
    assert_eq!(session_list.list_rows().len(), 202);
}

#[test]
fn a_tab_is_named_by_its_active_pane_and_waits_when_a_pane_of_it_does() {
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let active_pane_id = PaneId::new();
    let build_pane = |pane_id, layout_area_id, pane_name: &str, is_waiting: bool| PaneDiscovery {
        pane_id,
        layout_area_id,
        session_id,
        pane_name: Some(pane_name.to_string()),
        pane_folder: Some(format!("~/{pane_name}")),
        working_directory: None,
        command_argv: None,
        lifecycle: PaneLifecycle::Running,
        focused_by_client_ids: Vec::new(),
        attention: is_waiting.then_some(PaneAttentionDiscovery {
            reason_kind: AttentionReasonKind::Notify,
            raised_at: SystemTime::UNIX_EPOCH,
        }),
        program_status: None,
    };
    let session_overview = SessionOverview {
        session: SessionDiscovery {
            session_id,
            session_name: "quiet-lake".to_string(),
            created_at: SystemTime::UNIX_EPOCH,
            attached_client_ids: Vec::new(),
            pane_count: 2,
            started_by: None,
        },
        tabs: vec![TabDiscovery {
            tab_id,
            session_id,
            tab_name: "1".to_string(),
            tab_index: 0,
            active_pane_id: Some(active_pane_id),
            pane_count: 2,
        }],
        panes: vec![
            build_pane(PaneId::new(), LayoutAreaId::Tab(tab_id), "build", true),
            build_pane(active_pane_id, LayoutAreaId::Tab(tab_id), "claude", false),
        ],
        clients: Vec::new(),
        session_start: None,
    };

    assert_eq!(
        ListedSession::from_overview(&session_overview, Some(1001)),
        ListedSession {
            session_id,
            session_name: "quiet-lake".to_string(),
            tabs: vec![ListedTab {
                tab_id,
                tab_label: "claude".to_string(),
                pane_folder: Some("~/claude".to_string()),
                is_waiting: true,
            }],
            is_waiting: true,
            owner_user_id: Some(1001),
        }
    );
}

#[test]
fn a_failed_read_of_the_shown_server_keeps_the_session_on_the_screen_selected() {
    let shown_session = build_listed_session("quiet-lake", &["claude"]);
    let mut session_list = SessionList::new(
        vec!["this machine".to_string(), "desk".to_string()],
        1,
        shown_session.clone(),
    );

    session_list.apply_machine_update(1, MachineUpdate::failed("no answer"));

    assert_eq!(
        session_list.find_selected_entry(),
        Some(build_session_entry(1, &shown_session))
    );
    let desk = session_list.get_machine(1).expect("desk is listed");
    assert_eq!(desk.sessions, vec![shown_session]);
    assert_eq!(
        desk.read_state,
        MachineReadState::Failed {
            row_text: "no answer".to_string()
        }
    );
}
