//! Tests for building the discovery overview from live session state.

use koshi_session::session::pane_ops::{commit_new_floating_pane, NewPaneSpec};

use super::*;
use koshi_test_support::fixtures::build_test_uuid_with_suffix;

use std::collections::BTreeMap;
use std::sync::{mpsc, Arc};
use std::time::{Instant, SystemTime};

use koshi_layout::tree::LayoutNode;

use crate::runtime::command::tests::{
    build_tab, create_session_with_attached_client, get_command_outcome,
    put_pane_beside_in_floating_pane,
};
use crate::runtime::pty_inbox::InboxSink;
use koshi_core::attention::{Attention, AttentionReason, AttentionReasonKind};
use koshi_core::client::{ClientOrigin, TerminalFocus};
use koshi_core::command::{Command, CommandEnvelope, CommandSource, NewPanePlacement};
use koshi_core::discovery::{PaneAttentionDiscovery, PaneLifecycle, PaneProgramStatusDiscovery};
use koshi_core::geometry::{Direction, PaneArea, Size};
use koshi_core::ids::{ClientId, CommandId, LayoutAreaId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::process::ShellKind;
use koshi_core::program_status::{BlockedKind, ProgramStatusRecord, ProgramStatusState};
use koshi_pane::pane::state::PaneRecord;
use koshi_pty::backend::state::PtyBackend;
use koshi_session::client::ClientRegistry;
use koshi_test_support::fake_pty::FakePtyBackend;

const VIEWPORT_SIZE: Size = Size {
    column_count: 80,
    row_count: 24,
};

/// A bare runtime with stub services and no sessions.
fn build_test_runtime() -> Server {
    let (event_sender, event_receiver) = mpsc::channel();
    let pty_backend: Arc<dyn PtyBackend> = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(event_sender),
    )));
    Server::from_runtime_parts(pty_backend, event_receiver, Arc::default())
}

#[test]
fn no_session_yields_no_overview() {
    let server = build_test_runtime();

    assert_eq!(server.build_overview(), None);
}

#[test]
fn bootstrapped_session_reports_its_exact_rows() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let creation_time = SystemTime::UNIX_EPOCH;
    let client_id =
        create_session_with_attached_client(&mut server, session_id, VIEWPORT_SIZE, creation_time)
            .expect("bootstrap");

    let overview = server.build_overview().expect("one session is running");
    let session = &server.list_sessions()[&session_id];

    assert_eq!(overview.session.session_id, session_id);
    assert_eq!(overview.session.session_name, session.session_name);
    assert_eq!(overview.session.created_at, creation_time);
    assert_eq!(overview.session.attached_client_ids, vec![client_id]);
    assert_eq!(overview.session.pane_count, 1);

    let tab = session.tabs.values().next().expect("one tab");
    let pane_id = tab.get_layout_tree().list_leaf_pane_ids()[0];
    assert_eq!(overview.tabs.len(), 1);
    assert_eq!(overview.tabs[0].tab_id, tab.get_tab_id());
    assert_eq!(overview.tabs[0].session_id, session_id);
    assert_eq!(overview.tabs[0].tab_name, tab.get_tab_name());
    assert_eq!(overview.tabs[0].tab_index, 0);
    assert_eq!(overview.tabs[0].active_pane_id, Some(pane_id));
    assert_eq!(overview.tabs[0].pane_count, 1);

    assert_eq!(overview.panes.len(), 1);
    assert_eq!(overview.panes[0].pane_id, pane_id);
    assert_eq!(
        overview.panes[0].layout_area_id,
        LayoutAreaId::Tab(tab.get_tab_id())
    );
    assert_eq!(overview.panes[0].session_id, session_id);
    assert_eq!(overview.panes[0].lifecycle, PaneLifecycle::Running);
    assert_eq!(overview.panes[0].focused_by_client_ids, vec![client_id]);

    assert_eq!(overview.clients.len(), 1);
    assert_eq!(overview.clients[0].client_id, client_id);
    assert_eq!(overview.clients[0].session_id, session_id);
    assert_eq!(overview.clients[0].attached_at, creation_time);
    assert_eq!(overview.clients[0].viewport_size, VIEWPORT_SIZE);
    assert_eq!(overview.clients[0].active_tab_id, tab.get_tab_id());
    assert_eq!(overview.clients[0].focused_pane_id, Some(pane_id));
    assert_eq!(overview.clients[0].lock_mode, LockMode::Normal);
}

#[test]
fn a_command_pane_reports_its_argv_program_first() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap");
    let root_pane_id = server.list_sessions()[&session_id]
        .tabs
        .values()
        .next()
        .expect("one tab")
        .get_layout_tree()
        .list_leaf_pane_ids()[0];

    let spawn_spec = SpawnSpec {
        environment_variable_removals: Default::default(),
        program: "/bin/echo".into(),
        arguments: vec!["hello".to_string(), "world".to_string()],
        working_directory: None,
        environment_variables: BTreeMap::new(),
        shell_kind: ShellKind::Other("echo".to_string()),
    };
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(koshi_core::command::NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: Some(root_pane_id),
                tab_reference: None,
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: Some(spawn_spec),
            client_id: None,
        }),
    );
    let command_result = server.submit_command(command_envelope);
    assert_eq!(
        get_command_outcome(&command_result),
        Ok(vec![
            "PaneCreated",
            "LayoutChanged",
            "PaneFocused",
            "PtyResized",
            "PtyResized"
        ]),
        "the command pane must split"
    );

    let overview = server.build_overview().expect("one session is running");
    let command_pane = overview
        .panes
        .iter()
        .find(|pane_summary| pane_summary.pane_id != root_pane_id)
        .expect("the split pane is listed");
    assert_eq!(
        command_pane.command_argv,
        Some(vec![
            "/bin/echo".to_string(),
            "hello".to_string(),
            "world".to_string(),
        ]),
    );
    assert_eq!(overview.session.pane_count, 2);
    assert_eq!(overview.tabs[0].pane_count, 2);
}

#[test]
fn a_pane_reports_the_title_its_child_set_and_no_argv_for_a_shell() {
    let mut server = build_test_runtime();
    server.config.terminal.default_shell = Some("/usr/bin/fish".to_string());
    let session_id = SessionId::new();
    create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap");
    let pane_id = server.list_sessions()[&session_id]
        .tabs
        .values()
        .next()
        .expect("one tab")
        .get_layout_tree()
        .list_leaf_pane_ids()[0];
    let overview_before_title_update = server.build_overview().expect("one session is running");
    assert_eq!(
        overview_before_title_update.panes[0].pane_name,
        Some("fish".to_string())
    );

    // OSC 2 sets the window title, ended here by BEL.
    server.handle_pty_output(
        pane_id,
        b"\x1b]2;build watch\x07",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let overview_after_title_update = server.build_overview().expect("one session is running");
    assert_eq!(
        overview_after_title_update.panes[0].pane_name,
        Some("build watch".to_string())
    );
    assert_eq!(overview_after_title_update.panes[0].command_argv, None);
}

#[test]
fn a_pane_lists_every_client_focused_on_it_in_client_id_order() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let attachment_time = SystemTime::UNIX_EPOCH;
    let seeded_client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        attachment_time,
    )
    .expect("bootstrap");
    let tab_id = server.list_sessions()[&session_id]
        .tabs
        .keys()
        .next()
        .copied()
        .expect("the genesis tab");
    let joining_client_id = ClientId::new();
    server.handle_client_attach(
        session_id,
        joining_client_id,
        VIEWPORT_SIZE,
        None,
        false,
        tab_id,
        None,
        true,
        attachment_time,
        ClientOrigin::Local { is_same_user: true },
        None,
        None,
    );

    let overview = server.build_overview().expect("one session is running");

    let mut sorted_client_ids = vec![seeded_client_id, joining_client_id];
    sorted_client_ids.sort();
    assert_eq!(overview.panes.len(), 1);
    assert_eq!(overview.panes[0].focused_by_client_ids, sorted_client_ids);
    assert_eq!(overview.session.attached_client_ids, sorted_client_ids);
}

#[test]
fn the_overview_carries_each_clients_label_and_index() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let attachment_time = SystemTime::UNIX_EPOCH;
    let seeded_client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        attachment_time,
    )
    .expect("bootstrap");
    let tab_id = server.list_sessions()[&session_id]
        .tabs
        .keys()
        .next()
        .copied()
        .expect("the genesis tab");
    let joining_client_id = ClientId::new();
    server.handle_client_attach(
        session_id,
        joining_client_id,
        VIEWPORT_SIZE,
        None,
        false,
        tab_id,
        None,
        true,
        attachment_time,
        ClientOrigin::Local { is_same_user: true },
        None,
        None,
    );

    let overview = server.build_overview().expect("one session is running");

    let session_clients = &server.list_sessions()[&session_id].clients;
    for (client_id, expected_color_index) in [(seeded_client_id, 0), (joining_client_id, 1)] {
        let client_discovery = overview
            .clients
            .iter()
            .find(|client_discovery| client_discovery.client_id == client_id)
            .expect("every attached client has a row");
        let client = session_clients
            .get_client_by_id(client_id)
            .expect("the attached client");
        assert_eq!(client_discovery.label, client.get_label());
        assert_eq!(client_discovery.color_index, expected_color_index);
    }
}

#[test]
fn a_discovery_answer_carries_each_clients_terminal_focus() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let attachment_time = SystemTime::UNIX_EPOCH;
    let focused_client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        attachment_time,
    )
    .expect("bootstrap");
    let unreported_client_id = ClientId::new();
    let tab_id = server.list_sessions()[&session_id]
        .tabs
        .keys()
        .next()
        .copied()
        .expect("the genesis tab");
    server.handle_client_attach(
        session_id,
        unreported_client_id,
        VIEWPORT_SIZE,
        None,
        false,
        tab_id,
        None,
        true,
        attachment_time,
        ClientOrigin::Local { is_same_user: true },
        None,
        None,
    );
    server
        .get_client_mut(focused_client_id)
        .expect("the first client is attached")
        .set_terminal_focus(TerminalFocus::Focused);

    let overview = server.build_overview().expect("one session is running");
    let focused_client_discovery = overview
        .clients
        .iter()
        .find(|client_discovery| client_discovery.client_id == focused_client_id)
        .expect("the first client has a row");
    let unreported_client_discovery = overview
        .clients
        .iter()
        .find(|client_discovery| client_discovery.client_id == unreported_client_id)
        .expect("the second client has a row");

    assert_eq!(
        focused_client_discovery.terminal_focus,
        TerminalFocus::Focused
    );
    assert_eq!(
        unreported_client_discovery.terminal_focus,
        TerminalFocus::Unreported
    );
}

#[test]
fn the_overview_reports_where_each_client_connected_from() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let attachment_time = SystemTime::UNIX_EPOCH;
    let local_client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        attachment_time,
    )
    .expect("bootstrap");
    let tab_id = server.list_sessions()[&session_id]
        .tabs
        .keys()
        .next()
        .copied()
        .expect("the genesis tab");
    let remote_client_id = ClientId::new();
    server.handle_client_attach(
        session_id,
        remote_client_id,
        VIEWPORT_SIZE,
        None,
        false,
        tab_id,
        None,
        true,
        attachment_time,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        None,
        None,
    );

    let overview = server.build_overview().expect("one session is running");
    let find_client_origin = |client_id: ClientId| {
        overview
            .clients
            .iter()
            .find(|client_record| client_record.client_id == client_id)
            .map(|client_record| client_record.origin)
    };

    // `koshi invite` reads this row and nothing else to decide whether the
    // client that typed it is on this machine.
    assert_eq!(
        find_client_origin(local_client_id),
        Some(ClientOrigin::Local { is_same_user: true })
    );
    assert_eq!(
        find_client_origin(remote_client_id),
        Some(ClientOrigin::Remote {
            has_whole_machine_grant: false
        })
    );
}

/// The overview carries the client's report exactly as it arrived, next to
/// the raw terminal viewport it was reported alongside.
#[test]
fn discovery_reports_the_raw_pane_area() {
    let mut server = build_test_runtime();
    let session_id = SessionId::new();
    let attachment_time = SystemTime::UNIX_EPOCH;
    let seeded_client_id = create_session_with_attached_client(
        &mut server,
        session_id,
        VIEWPORT_SIZE,
        attachment_time,
    )
    .expect("bootstrap");
    let tab_id = server.list_sessions()[&session_id]
        .tabs
        .keys()
        .next()
        .copied()
        .expect("the genesis tab");
    let reporting_client_id = ClientId::new();
    let reported_pane_area = PaneArea::Reported(Size {
        column_count: 60,
        row_count: 20,
    });
    server.handle_client_attach(
        session_id,
        reporting_client_id,
        VIEWPORT_SIZE,
        Some(reported_pane_area),
        false,
        tab_id,
        None,
        true,
        attachment_time,
        ClientOrigin::Local { is_same_user: true },
        None,
        None,
    );

    let overview = server.build_overview().expect("one session is running");
    let get_client_discovery_row = |client_id: ClientId| {
        overview
            .clients
            .iter()
            .find(|client_record| client_record.client_id == client_id)
            .expect("the client is listed")
    };

    assert_eq!(
        get_client_discovery_row(reporting_client_id).pane_area,
        Some(reported_pane_area)
    );
    assert_eq!(
        get_client_discovery_row(reporting_client_id).viewport_size,
        VIEWPORT_SIZE
    );
    // The seeded client reported nothing, and the row says so.
    assert_eq!(get_client_discovery_row(seeded_client_id).pane_area, None);
    assert_eq!(
        get_client_discovery_row(seeded_client_id).viewport_size,
        VIEWPORT_SIZE
    );
}

/// A session named `quiet-lake` with no tabs, no panes and no clients.
pub(crate) fn build_empty_session(session_id: SessionId) -> Session {
    Session::from_identity_and_client_registry(
        session_id,
        "quiet-lake".to_string(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    )
}

/// Add a tab named `tab_name` at bar position `tab_index`, holding one registered
/// pane, and return that pane's id.
fn register_session_tab_with_pane(
    session: &mut Session,
    tab_id: TabId,
    tab_name: &str,
    tab_index: usize,
) -> PaneId {
    let pane_id = PaneId::new();
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
        .expect("a fresh pane id");
    session.tabs.insert(
        tab_id,
        build_tab(tab_id, tab_name, tab_index, LayoutNode::Pane(pane_id)),
    );
    pane_id
}

#[test]
fn tabs_and_their_panes_come_back_in_tab_bar_order_not_in_id_order() {
    // The tab map is keyed by id, so the lower id is visited first; the tab bar
    // puts it second.
    let session_id = SessionId::new();
    let lower_tab_id = TabId::from_uuid(build_test_uuid_with_suffix(1));
    let higher_tab_id = TabId::from_uuid(build_test_uuid_with_suffix(2));
    let mut session = build_empty_session(session_id);
    let lower_pane_id = register_session_tab_with_pane(&mut session, lower_tab_id, "second", 1);
    let higher_pane_id = register_session_tab_with_pane(&mut session, higher_tab_id, "first", 0);
    let mut server = build_test_runtime();
    server.session_by_id.insert(session_id, session);

    let overview = server.build_overview().expect("one session is running");

    let tab_order: Vec<(TabId, usize)> = overview
        .tabs
        .iter()
        .map(|tab_summary| (tab_summary.tab_id, tab_summary.tab_index))
        .collect();
    assert_eq!(tab_order, vec![(higher_tab_id, 0), (lower_tab_id, 1)]);

    let pane_order: Vec<(PaneId, LayoutAreaId)> = overview
        .panes
        .iter()
        .map(|pane_summary| (pane_summary.pane_id, pane_summary.layout_area_id))
        .collect();
    assert_eq!(
        pane_order,
        vec![
            (higher_pane_id, LayoutAreaId::Tab(higher_tab_id)),
            (lower_pane_id, LayoutAreaId::Tab(lower_tab_id))
        ],
        "panes follow the tab-bar order of the tabs holding them"
    );
}

#[test]
fn a_registered_pane_no_tab_layout_holds_gets_no_row_but_is_still_counted() {
    let session_id = SessionId::new();
    let mut session = build_empty_session(session_id);
    let held_pane_id = register_session_tab_with_pane(
        &mut session,
        TabId::from_uuid(build_test_uuid_with_suffix(1)),
        "only",
        0,
    );
    let unlisted_pane_id = PaneId::new();
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(unlisted_pane_id))
        .expect("a fresh pane id");
    let mut server = build_test_runtime();
    server.session_by_id.insert(session_id, session);

    let overview = server.build_overview().expect("one session is running");

    let pane_ids: Vec<PaneId> = overview
        .panes
        .iter()
        .map(|pane_summary| pane_summary.pane_id)
        .collect();
    assert_eq!(pane_ids, vec![held_pane_id]);
    assert_eq!(overview.session.pane_count, 2);
}

#[test]
fn a_layout_leaf_the_registry_does_not_hold_gets_no_row_but_is_still_counted() {
    let session_id = SessionId::new();
    let mut session = build_empty_session(session_id);
    let registered_pane_id = register_session_tab_with_pane(
        &mut session,
        TabId::from_uuid(build_test_uuid_with_suffix(1)),
        "first",
        0,
    );
    let stray_tab = TabId::from_uuid(build_test_uuid_with_suffix(2));
    let stray_pane_id = PaneId::new();
    session.tabs.insert(
        stray_tab,
        build_tab(stray_tab, "second", 1, LayoutNode::Pane(stray_pane_id)),
    );
    let mut server = build_test_runtime();
    server.session_by_id.insert(session_id, session);

    let overview = server.build_overview().expect("one session is running");

    let pane_ids: Vec<PaneId> = overview
        .panes
        .iter()
        .map(|pane_summary| pane_summary.pane_id)
        .collect();
    assert_eq!(pane_ids, vec![registered_pane_id]);
    assert_eq!(
        overview
            .tabs
            .iter()
            .find(|tab_summary| tab_summary.tab_id == stray_tab)
            .map(|tab_summary| tab_summary.pane_count),
        Some(1)
    );
    assert_eq!(overview.session.pane_count, 1);
}

#[test]
fn floating_panes_follow_the_tiled_panes_and_name_their_floating_pane() {
    let session_id = SessionId::new();
    let mut session = build_empty_session(session_id);
    let tab_id = TabId::from_uuid(build_test_uuid_with_suffix(1));
    let tiled_pane_id = register_session_tab_with_pane(&mut session, tab_id, "only", 0);
    let first_pane_id = PaneId::from_uuid(build_test_uuid_with_suffix(9));
    let second_pane_id = PaneId::from_uuid(build_test_uuid_with_suffix(3));
    for pane_id in [first_pane_id, second_pane_id] {
        session
            .panes
            .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
            .expect("a fresh pane id");
        commit_new_floating_pane(
            &mut session,
            pane_id,
            koshi_core::geometry::DEFAULT_FLOATING_PANE_SIZE,
            Size {
                column_count: 40,
                row_count: 10,
            },
            None,
            NewPaneSpec::default(),
        )
        .expect("the set has room");
    }
    let beside_pane_id = PaneId::from_uuid(build_test_uuid_with_suffix(5));
    put_pane_beside_in_floating_pane(&mut session, first_pane_id, beside_pane_id);
    let first_floating_pane_id = LayoutAreaId::FloatingPane(
        session
            .floating_set
            .find_floating_pane_by_pane_id(first_pane_id)
            .expect("the first pane is floating")
            .1
            .get_floating_pane_id(),
    );
    let second_floating_pane_id = LayoutAreaId::FloatingPane(
        session
            .floating_set
            .find_floating_pane_by_pane_id(second_pane_id)
            .expect("the second pane is floating")
            .1
            .get_floating_pane_id(),
    );
    let mut server = build_test_runtime();
    server.session_by_id.insert(session_id, session);

    let overview = server.build_overview().expect("one session is running");

    let pane_rows: Vec<(PaneId, LayoutAreaId)> = overview
        .panes
        .iter()
        .map(|pane_summary| (pane_summary.pane_id, pane_summary.layout_area_id))
        .collect();
    assert_ne!(first_floating_pane_id, second_floating_pane_id);
    assert_eq!(
        pane_rows,
        vec![
            (tiled_pane_id, LayoutAreaId::Tab(tab_id)),
            (first_pane_id, first_floating_pane_id),
            (beside_pane_id, first_floating_pane_id),
            (second_pane_id, second_floating_pane_id),
        ]
    );
    assert_eq!(overview.session.pane_count, 4);
    assert_eq!(overview.tabs[0].pane_count, 1);
}

#[test]
fn a_waiting_pane_reports_the_kind_and_the_start_of_its_wait_and_a_quiet_pane_none() {
    let session_id = SessionId::new();
    let mut session = build_empty_session(session_id);
    let build_pane_id = register_session_tab_with_pane(&mut session, TabId::new(), "build", 0);
    let docs_pane_id = register_session_tab_with_pane(&mut session, TabId::new(), "docs", 1);
    let raised_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
    let _ = session.set_pane_attention(
        build_pane_id,
        Some(Attention::from_pending_reason(
            raised_at,
            koshi_core::attention::PendingAttentionReason {
                reason: AttentionReason::CommandFinished {
                    exit_code: Some(1),
                    elapsed_secs: Some(12),
                },
                withdrawable_notification_id: None,
            },
        )),
    );
    let mut server = build_test_runtime();
    server.session_by_id.insert(session_id, session);

    let overview = server.build_overview().expect("one session is running");

    assert_eq!(
        overview
            .panes
            .iter()
            .map(|pane_discovery| (pane_discovery.pane_id, pane_discovery.attention))
            .collect::<Vec<_>>(),
        [
            (
                build_pane_id,
                Some(PaneAttentionDiscovery {
                    reason_kind: AttentionReasonKind::CommandFinished,
                    raised_at,
                })
            ),
            (docs_pane_id, None),
        ]
    );
}

#[test]
fn a_pane_reports_its_root_program_status_record_and_a_pane_without_one_none() {
    let session_id = SessionId::new();
    let mut session = build_empty_session(session_id);
    let build_pane_id = register_session_tab_with_pane(&mut session, TabId::new(), "build", 0);
    let docs_pane_id = register_session_tab_with_pane(&mut session, TabId::new(), "docs", 1);
    let build_program_status_record = |record_id: &str, program_status_state| ProgramStatusRecord {
        record_id: record_id.to_string(),
        program_status_state,
        blocked_kind: Some(BlockedKind::Question),
        progress_percent: Some(40),
        app_name: Some("codex".to_string()),
        title: Some("Agent".to_string()),
        message: Some("Which branch?".to_string()),
        is_seen: false,
        updated_at: SystemTime::UNIX_EPOCH,
    };
    session
        .panes
        .get_pane_record_mut_by_id(build_pane_id)
        .expect("the build pane has a record")
        .program_status_records = vec![
        build_program_status_record("deploy", ProgramStatusState::Done),
        build_program_status_record("", ProgramStatusState::Blocked),
    ];
    session
        .panes
        .get_pane_record_mut_by_id(docs_pane_id)
        .expect("the docs pane has a record")
        .program_status_records = vec![build_program_status_record(
        "deploy",
        ProgramStatusState::Error,
    )];
    let mut server = build_test_runtime();
    server.session_by_id.insert(session_id, session);

    let overview = server.build_overview().expect("one session is running");

    assert_eq!(
        overview
            .panes
            .iter()
            .map(|pane_discovery| (
                pane_discovery.pane_id,
                pane_discovery.program_status.clone()
            ))
            .collect::<Vec<_>>(),
        [
            (
                build_pane_id,
                Some(PaneProgramStatusDiscovery {
                    program_status_state: ProgramStatusState::Blocked,
                    blocked_kind: Some(BlockedKind::Question),
                    progress_percent: Some(40),
                    app_name: Some("codex".to_string()),
                })
            ),
            (docs_pane_id, None),
        ]
    );
}
