//! Tests for pane removal cascades: removal, focus repair, and tab closure.
//!
//! These tests verify that pane removal (via exit or user action) cascades:
//! focus is repaired on all clients, sibling panes inherit focus, emptying a
//! tab closes it, and the session quits when no tabs remain. They also verify
//! which of the terminal, the client's own regions, or another viewer is named
//! when no pane fits.

use super::*;

use std::collections::HashMap;
use std::time::SystemTime;

use koshi_core::event::{PaneFocused, QuitCause, TabClosed};
use koshi_core::geometry::{Direction, FloatingPanePosition, Point, Size, SplitDirection};
use koshi_core::ids::{FloatingPaneId, SessionId};
use koshi_layout::edit::split_leaf;
use koshi_layout::solver::PaneSizing;
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_pane::pane::state::PaneRecord;

use crate::client::{Client, ClientOrigin, FloatingPaneView};
use crate::session::state::tests::{build_default_floating_pane, build_empty_session, build_tab};
use crate::session::state::{FloatingPane, Tab};

/// Standard terminal size (80×24) used across all test fixtures.
const TEST_VIEWPORT_SIZE: Size = Size {
    column_count: 80,
    row_count: 24,
};

/// A viewport whose pane area, `1x1`, is narrower than
/// [`MIN_PANE_SIZE`](koshi_layout::solver::MIN_PANE_SIZE):
/// a tab solved at it has room for no pane.
const TINY_VIEWPORT_SIZE: Size = Size {
    column_count: 1,
    row_count: 3,
};

/// Creates a tab containing a single pane.
fn build_single_pane_tab(tab_id: TabId, pane_id: PaneId) -> Tab {
    build_tab(tab_id, "code", 0, LayoutNode::Pane(pane_id))
}

/// Creates a single-pane tab at the given display position (`tab_index`).
fn build_tab_at_index(tab_id: TabId, pane_id: PaneId, tab_index: usize) -> Tab {
    build_tab(tab_id, "code", tab_index, LayoutNode::Pane(pane_id))
}

/// Creates a tab split horizontally (left/right) between two panes with equal widths.
fn build_two_pane_tab(tab_id: TabId, left_pane_id: PaneId, right_pane_id: PaneId) -> Tab {
    build_tab(
        tab_id,
        "code",
        0,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(left_pane_id),
                LayoutNode::Pane(right_pane_id),
            ],
        )),
    )
}

/// Creates a client viewing the given tab with the given pane focused.
/// The client carries `session_id`, which [`Session::validate_session_consistency`] checks against
/// the session's own id.
fn build_focused_client(session_id: SessionId, tab_id: TabId, focused_pane_id: PaneId) -> Client {
    let mut client = Client::from_attachment(
        ClientId::new(),
        session_id,
        SystemTime::UNIX_EPOCH,
        TEST_VIEWPORT_SIZE,
        None,
        tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-client".to_string(),
        0,
    );
    client.update_focused_pane(tab_id, focused_pane_id);
    client
}

/// Creates a session with the given tabs and pane records, but no attached
/// clients. [`Session::attach_client`] adds them afterward, each built with
/// the session's own id.
fn build_session_with(tabs: Vec<Tab>, pane_records: Vec<PaneRecord>) -> Session {
    let mut session = build_empty_session();
    for tab in tabs {
        session.tabs.insert(tab.get_tab_id(), tab);
    }
    for pane_record in pane_records {
        session
            .panes
            .register_pane_record(pane_record)
            .expect("unique pane id");
    }
    session
}

#[test]
fn fixtures_build_a_consistent_session() {
    let tab_id = TabId::new();
    let (left_pane_id, right_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(tab_id, left_pane_id, right_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(left_pane_id),
            PaneRecord::from_terminal_pane(right_pane_id),
        ],
    );
    session.attach_client(build_focused_client(
        session.session_id,
        tab_id,
        left_pane_id,
    ));

    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn removing_a_focused_pane_focuses_a_survivor() {
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            removed_pane_id,
            surviving_pane_id,
        )],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );
    let client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    // The survivor inherits focus, on the client and in the event stream.
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        Some(surviving_pane_id)
    );
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
            Event::PaneFocused(PaneFocused {
                client_id,
                tab_id: Some(tab_id),
                pane_id: surviving_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
        ]
    );
    // The removed pane is gone from the registry and the layout collapsed to B.
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(removed_pane_id)
            .map(PaneRecord::get_pane_id),
        None
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree().list_leaf_pane_ids(),
        vec![surviving_pane_id]
    );
}

#[test]
fn removing_a_pane_missing_from_the_layout_still_repairs_focus_and_zoom() {
    // Registry/layout desync: the registry holds A and B, the layout names
    // only B. Removing A must still move focus and zoom off it, or the
    // client keeps pointing at a pane with no registry pane record.
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, surviving_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    client.zoom_pane(tab_id, removed_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    let client = session.clients.get_client_by_id(client_id).unwrap();
    assert_eq!(client.get_focused_pane_id(tab_id), Some(surviving_pane_id));
    assert_eq!(client.get_zoomed_pane_id(tab_id), None);
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(removed_pane_id)
            .map(PaneRecord::get_pane_id),
        None
    );
    // The layout never held A, so no layout change is announced.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::PaneFocused(PaneFocused {
                client_id,
                tab_id: Some(tab_id),
                pane_id: surviving_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
        ]
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn removing_a_nonfocused_pane_leaves_focus_untouched() {
    let tab_id = TabId::new();
    let (removed_pane_id, focused_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(tab_id, removed_pane_id, focused_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(focused_pane_id),
        ],
    );
    let client = build_focused_client(session.session_id, tab_id, focused_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        Some(focused_pane_id)
    );
    // No client was looking at the removed pane, so nothing beyond the removal is reported.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
        ]
    );
}

#[test]
fn collapsing_a_multi_pane_tab_emits_layout_changed() {
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            removed_pane_id,
            surviving_pane_id,
        )],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );

    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    // The survivor's geometry changed when the leaf collapsed, so the cascade
    // announces it — a subscriber re-solves on LayoutChanged.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
        ]
    );
}

#[test]
fn focus_repair_runs_for_every_client_on_the_removed_pane() {
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            removed_pane_id,
            surviving_pane_id,
        )],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );
    let first_client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    let second_client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    let (first_client_id, second_client_id) =
        (first_client.get_client_id(), second_client.get_client_id());
    session.attach_client(first_client);
    session.attach_client(second_client);

    let _ = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    assert_eq!(
        session
            .clients
            .get_client_by_id(first_client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        Some(surviving_pane_id)
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(second_client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        Some(surviving_pane_id)
    );
}

/// Focus repair reads each client's remembered focus in the removed pane's
/// tab, not the tab it is currently viewing, so a client parked on another tab
/// gets the same inherited pane and the same `PaneFocused` event.
#[test]
fn focus_repair_reaches_a_client_viewing_another_tab() {
    let (removed_tab_id, viewing_tab_id) = (TabId::new(), TabId::new());
    let (removed_pane_id, surviving_pane_id, viewing_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![
            build_two_pane_tab(removed_tab_id, removed_pane_id, surviving_pane_id),
            build_single_pane_tab(viewing_tab_id, viewing_pane_id),
        ],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
            PaneRecord::from_terminal_pane(viewing_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, viewing_tab_id, viewing_pane_id);
    let client_id = client.get_client_id();
    client.update_focused_pane(removed_tab_id, removed_pane_id);
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, removed_tab_id, removed_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(removed_tab_id),
            }),
            Event::LayoutChanged(LayoutChanged {
                tab_id: removed_tab_id,
            }),
            Event::PaneFocused(PaneFocused {
                client_id,
                tab_id: Some(removed_tab_id),
                pane_id: surviving_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
        ]
    );
    let client = session.clients.get_client_by_id(client_id).expect("client");
    // The client stays on the tab it was viewing; only its remembered focus in
    // the edited tab moved.
    assert_eq!(client.get_active_tab_id(), viewing_tab_id);
    assert_eq!(
        client.get_focused_pane_id(removed_tab_id),
        Some(surviving_pane_id)
    );
    assert_eq!(
        client.get_focused_pane_id(viewing_tab_id),
        Some(viewing_pane_id)
    );
}

#[test]
fn removing_a_focused_pane_with_no_room_to_refocus_lands_on_the_surviving_pane() {
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            removed_pane_id,
            surviving_pane_id,
        )],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    client.update_viewport_size(TINY_VIEWPORT_SIZE);
    let client_id = client.get_client_id();
    session.attach_client(client);
    assert_eq!(session.update_tab_solve(tab_id), vec![]);
    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
            Event::PaneFocused(PaneFocused {
                client_id,
                tab_id: Some(tab_id),
                pane_id: surviving_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
            Event::TerminalTooSmallEntered(TerminalTooSmallEntered {
                client_id,
                viewport_size: TINY_VIEWPORT_SIZE,
                pane_area: None,
                cause: TerminalTooSmallCause::Terminal,
            }),
        ]
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        Some(surviving_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].list_focus_mru().first(),
        Some(&surviving_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree().list_leaf_pane_ids(),
        vec![surviving_pane_id]
    );
}

#[test]
fn removing_a_focused_stack_member_with_no_room_lands_each_client_on_its_shown_member() {
    // Stack `[A, B, C]`, `C` active, two clients focused on `C`. Removing
    // `C` makes `B` the stack's active member. With no room for any pane,
    // the client whose focus history is `C, A, B` sees `A` open and lands on
    // it; the client whose history is `C` sees `B` open and lands on it.
    let tab_id = TabId::new();
    let (first_pane_id, second_pane_id, removed_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let tab = build_tab(
        tab_id,
        "code",
        0,
        LayoutNode::Split(SplitNode::from_stacked_pane_ids(
            vec![first_pane_id, second_pane_id, removed_pane_id],
            2,
        )),
    );
    let mut session = build_session_with(
        vec![tab],
        vec![
            PaneRecord::from_terminal_pane(first_pane_id),
            PaneRecord::from_terminal_pane(second_pane_id),
            PaneRecord::from_terminal_pane(removed_pane_id),
        ],
    );
    let mut remembering_client = build_focused_client(session.session_id, tab_id, second_pane_id);
    remembering_client.update_focused_pane(tab_id, first_pane_id);
    remembering_client.update_focused_pane(tab_id, removed_pane_id);
    remembering_client.update_viewport_size(TINY_VIEWPORT_SIZE);
    let remembering_client_id = remembering_client.get_client_id();
    session.attach_client(remembering_client);
    let mut fresh_client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    fresh_client.update_viewport_size(TINY_VIEWPORT_SIZE);
    let fresh_client_id = fresh_client.get_client_id();
    session.attach_client(fresh_client);
    assert_eq!(session.update_tab_solve(tab_id), vec![]);
    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
            Event::PaneFocused(PaneFocused {
                client_id: remembering_client_id,
                tab_id: Some(tab_id),
                pane_id: first_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
            Event::TerminalTooSmallEntered(TerminalTooSmallEntered {
                client_id: remembering_client_id,
                viewport_size: TINY_VIEWPORT_SIZE,
                pane_area: None,
                cause: TerminalTooSmallCause::Terminal,
            }),
            Event::PaneFocused(PaneFocused {
                client_id: fresh_client_id,
                tab_id: Some(tab_id),
                pane_id: second_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
            Event::TerminalTooSmallEntered(TerminalTooSmallEntered {
                client_id: fresh_client_id,
                viewport_size: TINY_VIEWPORT_SIZE,
                pane_area: None,
                cause: TerminalTooSmallCause::Terminal,
            }),
        ]
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Split(SplitNode::from_stacked_pane_ids(
            vec![first_pane_id, second_pane_id],
            1,
        ))
    );
    let remembering_client = session
        .clients
        .get_client_by_id(remembering_client_id)
        .unwrap();
    assert_eq!(
        remembering_client.list_focus_history(tab_id),
        [first_pane_id, second_pane_id]
    );
    let fresh_client = session.clients.get_client_by_id(fresh_client_id).unwrap();
    assert_eq!(fresh_client.list_focus_history(tab_id), [second_pane_id]);
    assert_eq!(
        session.tabs[&tab_id].list_focus_mru(),
        [second_pane_id, first_pane_id]
    );
}

#[test]
fn removing_a_focused_pane_whose_survivors_have_no_pane_record_clears_focus() {
    let tab_id = TabId::new();
    let (removed_pane_id, unrecorded_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            removed_pane_id,
            unrecorded_pane_id,
        )],
        vec![PaneRecord::from_terminal_pane(removed_pane_id)],
    );
    let client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
            Event::TerminalTooSmallEntered(TerminalTooSmallEntered {
                client_id,
                viewport_size: TEST_VIEWPORT_SIZE,
                pane_area: None,
                cause: TerminalTooSmallCause::Terminal,
            }),
        ]
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        None
    );
}

#[test]
fn a_too_small_event_carries_a_starving_area_and_region_cause() {
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            removed_pane_id,
            surviving_pane_id,
        )],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, tab_id, removed_pane_id);
    client.update_pane_area(Some(PaneArea::Starving));
    let client_id = client.get_client_id();
    session.attach_client(client);
    assert_eq!(session.update_tab_solve(tab_id), vec![]);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);
    let entered = emitted_events
        .iter()
        .find_map(|event| match event {
            Event::TerminalTooSmallEntered(entered) => Some(entered),
            _ => None,
        })
        .expect("the too-small event was emitted");

    assert_eq!(entered.client_id, client_id);
    assert_eq!(entered.viewport_size, TEST_VIEWPORT_SIZE);
    assert_eq!(entered.pane_area, Some(PaneArea::Starving));
    assert_eq!(entered.cause, TerminalTooSmallCause::Regions);
}

#[test]
fn a_starving_report_names_the_clients_own_regions() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, pane_id)],
        vec![PaneRecord::from_terminal_pane(pane_id)],
    );
    let mut client = build_focused_client(session.session_id, tab_id, pane_id);
    client.update_pane_area(Some(PaneArea::Starving));
    let client_id = client.get_client_id();
    session.attach_client(client);

    assert_eq!(
        resolve_terminal_too_small_cause(&session, tab_id, client_id),
        TerminalTooSmallCause::Regions
    );
}

#[test]
fn a_reported_area_smaller_than_the_default_names_the_clients_regions() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, pane_id)],
        vec![PaneRecord::from_terminal_pane(pane_id)],
    );
    let mut client = build_focused_client(session.session_id, tab_id, pane_id);
    client.update_pane_area(Some(PaneArea::Reported(Size {
        column_count: 40,
        row_count: 22,
    })));
    let client_id = client.get_client_id();
    session.attach_client(client);

    assert_eq!(
        resolve_terminal_too_small_cause(&session, tab_id, client_id),
        TerminalTooSmallCause::Regions
    );
}

#[test]
fn a_smaller_viewer_names_the_other_client() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, pane_id)],
        vec![PaneRecord::from_terminal_pane(pane_id)],
    );
    let target_client = build_focused_client(session.session_id, tab_id, pane_id);
    let target_client_id = target_client.get_client_id();
    let mut smaller_client = build_focused_client(session.session_id, tab_id, pane_id);
    smaller_client.update_pane_area(Some(PaneArea::Reported(Size {
        column_count: 40,
        row_count: 24,
    })));
    let smaller_client_id = smaller_client.get_client_id();
    session.attach_client(target_client);
    session.attach_client(smaller_client);

    assert_eq!(
        resolve_terminal_too_small_cause(&session, tab_id, target_client_id),
        TerminalTooSmallCause::OtherClient(smaller_client_id)
    );
}

#[test]
fn a_client_id_that_is_not_attached_is_a_terminal_shortage() {
    // Nothing is known about a client that already detached, so the shortage
    // falls to the terminal rather than naming a region or another viewer.
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session = build_session_with(
        vec![build_single_pane_tab(tab_id, pane_id)],
        vec![PaneRecord::from_terminal_pane(pane_id)],
    );

    assert_eq!(
        resolve_terminal_too_small_cause(&session, tab_id, ClientId::new()),
        TerminalTooSmallCause::Terminal
    );
}

#[test]
fn a_tab_no_client_is_viewing_is_a_terminal_shortage() {
    // The client is attached but active on another tab, so the queried tab has
    // no viewer contributing a size and no other viewer can be blamed.
    let (viewed_tab_id, other_tab_id) = (TabId::new(), TabId::new());
    let (viewed_pane_id, other_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![
            build_tab_at_index(viewed_tab_id, viewed_pane_id, 0),
            build_tab_at_index(other_tab_id, other_pane_id, 1),
        ],
        vec![
            PaneRecord::from_terminal_pane(viewed_pane_id),
            PaneRecord::from_terminal_pane(other_pane_id),
        ],
    );
    let client = build_focused_client(session.session_id, viewed_tab_id, viewed_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    assert_eq!(session.get_tab_size(other_tab_id), None);
    assert_eq!(
        resolve_terminal_too_small_cause(&session, other_tab_id, client_id),
        TerminalTooSmallCause::Terminal
    );
}

#[test]
fn the_removed_pane_leaves_the_tab_focus_history() {
    let tab_id = TabId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    let mut tab = build_two_pane_tab(tab_id, removed_pane_id, surviving_pane_id);
    tab.record_focus_mru(surviving_pane_id);
    tab.record_focus_mru(removed_pane_id); // history: [removed, surviving]
    let mut session = build_session_with(
        vec![tab],
        vec![
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );

    let _ = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    // Only the survivor is left, and it kept its place in the history.
    assert_eq!(session.tabs[&tab_id].list_focus_mru(), [surviving_pane_id]);
}

#[test]
fn removing_the_last_pane_closes_the_tab_and_quits() {
    let tab_id = TabId::new();
    let only_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, only_pane_id)],
        vec![PaneRecord::from_terminal_pane(only_pane_id)],
    );

    let emitted_events = remove_pane_cascade(&mut session, tab_id, only_pane_id, None);

    assert_eq!(
        session.tabs.keys().copied().collect::<Vec<TabId>>(),
        Vec::new()
    );
    // The tab is gone, so this is a tab-close, not a within-tab layout change:
    // no LayoutChanged is emitted for a tab that no longer exists.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: only_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: only_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::TabClosed(TabClosed { tab_id }),
            Event::Quit(QuitCause::LastTabClosed {
                tab_id,
                pane_exit: None,
            }),
        ]
    );
}

/// Emptying the only tab while a client focuses its last pane leaves nothing
/// dangling: the pane record, the tab and the client's focus entry all go, and
/// the session passes its own consistency check.
#[test]
fn removing_the_last_pane_a_client_focuses_leaves_a_consistent_session() {
    let tab_id = TabId::new();
    let only_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, only_pane_id)],
        vec![PaneRecord::from_terminal_pane(only_pane_id)],
    );
    let client = build_focused_client(session.session_id, tab_id, only_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, only_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: only_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: only_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::TabClosed(TabClosed { tab_id }),
            Event::Quit(QuitCause::LastTabClosed {
                tab_id,
                pane_exit: None,
            }),
        ]
    );
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(only_pane_id)
            .map(PaneRecord::get_pane_id),
        None
    );
    assert_eq!(
        session.tabs.keys().copied().collect::<Vec<TabId>>(),
        Vec::new()
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .expect("the client stays attached")
            .get_focused_pane_id(tab_id),
        None
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn closing_the_last_pane_of_one_tab_among_several_does_not_quit() {
    let (first_tab_id, second_tab_id) = (TabId::new(), TabId::new());
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![
            build_single_pane_tab(first_tab_id, first_pane_id),
            build_single_pane_tab(second_tab_id, second_pane_id),
        ],
        vec![
            PaneRecord::from_terminal_pane(first_pane_id),
            PaneRecord::from_terminal_pane(second_pane_id),
        ],
    );

    let emitted_events = remove_pane_cascade(&mut session, first_tab_id, first_pane_id, None);

    assert_eq!(
        session.tabs.keys().copied().collect::<Vec<TabId>>(),
        vec![second_tab_id]
    );
    // The emptied tab closes, but a tab survives, so no `Quit` follows.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: first_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: first_pane_id,
                tab_id: Some(first_tab_id),
            }),
            Event::TabClosed(TabClosed {
                tab_id: first_tab_id
            }),
        ]
    );
}

#[test]
fn on_child_exit_for_an_unknown_pane_only_emits_the_exit_fact() {
    // An unknown pane has no pane record: its exit fact is the only event, and
    // nothing else in the session changes.
    let tab_id = TabId::new();
    let only_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, only_pane_id)],
        vec![PaneRecord::from_terminal_pane(only_pane_id)],
    );
    let unknown_pane_id = PaneId::new();

    let emitted_events = apply_child_exit(
        &mut session,
        tab_id,
        PaneProcessExited {
            pane_id: unknown_pane_id,
            exit_code: Some(1),
            signal: None,
        },
    );

    assert_eq!(
        emitted_events,
        vec![Event::PaneProcessExited(PaneProcessExited {
            pane_id: unknown_pane_id,
            exit_code: Some(1),
            signal: None,
        })]
    );
    // The real pane in the tab is completely untouched.
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(only_pane_id)
            .map(PaneRecord::get_pane_id),
        Some(only_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Pane(only_pane_id)
    );
}

#[test]
fn removing_an_unknown_pane_emits_nothing() {
    let tab_id = TabId::new();
    let only_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, only_pane_id)],
        vec![PaneRecord::from_terminal_pane(only_pane_id)],
    );

    let emitted_events = remove_pane_cascade(&mut session, tab_id, PaneId::new(), None);

    assert_eq!(emitted_events, Vec::new());
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(only_pane_id)
            .map(PaneRecord::get_pane_id),
        Some(only_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Pane(only_pane_id)
    );
}

/// A tab id the session does not hold, with a pane id it does: nothing is
/// removed and no event is emitted.
#[test]
fn removing_a_pane_under_an_unknown_tab_changes_nothing_and_emits_nothing() {
    let tab_id = TabId::new();
    let (kept_pane_id, requested_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(tab_id, kept_pane_id, requested_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(kept_pane_id),
            PaneRecord::from_terminal_pane(requested_pane_id),
        ],
    );

    let emitted_events = remove_pane_cascade(&mut session, TabId::new(), requested_pane_id, None);

    assert_eq!(emitted_events, Vec::new());
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(requested_pane_id)
            .map(PaneRecord::get_pane_id),
        Some(requested_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree().list_leaf_pane_ids(),
        vec![kept_pane_id, requested_pane_id]
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_pane_exit_emits_the_exit_fact_then_runs_the_removal_cascade() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, pane_id)],
        vec![PaneRecord::from_terminal_pane(pane_id)],
    );

    let emitted_events = apply_child_exit(
        &mut session,
        tab_id,
        PaneProcessExited {
            pane_id,
            exit_code: Some(0),
            signal: None,
        },
    );

    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(pane_id)
            .map(PaneRecord::get_pane_id),
        None
    );
    assert_eq!(
        session.tabs.keys().copied().collect::<Vec<TabId>>(),
        Vec::new()
    );
    // The exit fact leads, then the shared removal cascade in full.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneProcessExited(PaneProcessExited {
                pane_id,
                exit_code: Some(0),
                signal: None,
            }),
            Event::PaneClosing(PaneClosing { pane_id }),
            Event::PaneRemoved(PaneRemoved {
                pane_id,
                tab_id: Some(tab_id)
            }),
            Event::TabClosed(TabClosed { tab_id }),
            Event::Quit(QuitCause::LastTabClosed {
                tab_id,
                pane_exit: Some(PaneProcessExited {
                    pane_id,
                    exit_code: Some(0),
                    signal: None,
                }),
            }),
        ]
    );
}

#[test]
fn closing_a_clients_active_tab_moves_it_to_the_previous_tab() {
    let (left_tab_id, middle_tab_id, right_tab_id) = (TabId::new(), TabId::new(), TabId::new());
    let (left_pane_id, middle_pane_id, right_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![
            build_tab_at_index(left_tab_id, left_pane_id, 0),
            build_tab_at_index(middle_tab_id, middle_pane_id, 1),
            build_tab_at_index(right_tab_id, right_pane_id, 2),
        ],
        vec![
            PaneRecord::from_terminal_pane(left_pane_id),
            PaneRecord::from_terminal_pane(middle_pane_id),
            PaneRecord::from_terminal_pane(right_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, middle_tab_id, middle_pane_id);
    let client_id = client.get_client_id();
    client.update_focused_pane(left_tab_id, left_pane_id);
    session.attach_client(client);

    let _ = remove_pane_cascade(&mut session, middle_tab_id, middle_pane_id, None);

    let client = session.clients.get_client_by_id(client_id).unwrap();
    // The previous tab (largest index below the closed one) inherits the client.
    assert_eq!(client.get_active_tab_id(), left_tab_id);
    // Its focus entry for the gone tab is pruned.
    assert_eq!(client.get_focused_pane_id(middle_tab_id), None);
    // Focus it still holds on the surviving left tab is untouched.
    assert_eq!(client.get_focused_pane_id(left_tab_id), Some(left_pane_id));
}

#[test]
fn closing_the_first_tab_moves_the_client_to_the_next_tab() {
    let (first_tab_id, second_tab_id) = (TabId::new(), TabId::new());
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![
            build_tab_at_index(first_tab_id, first_pane_id, 0),
            build_tab_at_index(second_tab_id, second_pane_id, 1),
        ],
        vec![
            PaneRecord::from_terminal_pane(first_pane_id),
            PaneRecord::from_terminal_pane(second_pane_id),
        ],
    );
    let client = build_focused_client(session.session_id, first_tab_id, first_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let _ = remove_pane_cascade(&mut session, first_tab_id, first_pane_id, None);

    // No previous tab, so the next one inherits the client.
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_active_tab_id(),
        second_tab_id
    );
}

#[test]
fn closing_a_tab_a_client_is_not_viewing_leaves_its_active_tab() {
    let (other_tab_id, viewing_tab_id) = (TabId::new(), TabId::new());
    let (other_pane_id, viewing_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![
            build_tab_at_index(other_tab_id, other_pane_id, 0),
            build_tab_at_index(viewing_tab_id, viewing_pane_id, 1),
        ],
        vec![
            PaneRecord::from_terminal_pane(other_pane_id),
            PaneRecord::from_terminal_pane(viewing_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, viewing_tab_id, viewing_pane_id);
    let client_id = client.get_client_id();
    client.update_focused_pane(other_tab_id, other_pane_id);
    session.attach_client(client);

    let _ = remove_pane_cascade(&mut session, other_tab_id, other_pane_id, None);

    let client = session.clients.get_client_by_id(client_id).unwrap();
    // The client was not viewing the closed tab, so its active tab is unchanged.
    assert_eq!(client.get_active_tab_id(), viewing_tab_id);
    // The stale focus entry for the closed tab is still pruned.
    assert_eq!(client.get_focused_pane_id(other_tab_id), None);
}

#[test]
fn closing_the_last_tab_prunes_client_focus_and_quits() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, pane_id)],
        vec![PaneRecord::from_terminal_pane(pane_id)],
    );
    let client = build_focused_client(session.session_id, tab_id, pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, pane_id, None);

    // No surviving tab to move the client to, so no `TabFocused` is emitted.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing { pane_id }),
            Event::PaneRemoved(PaneRemoved {
                pane_id,
                tab_id: Some(tab_id)
            }),
            Event::TabClosed(TabClosed { tab_id }),
            Event::Quit(QuitCause::LastTabClosed {
                tab_id,
                pane_exit: None,
            }),
        ]
    );
    // The focus entry for the closed tab is pruned even as the session quits.
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_focused_pane_id(tab_id),
        None
    );
}

/// Removing a pane a client cannot even see — it is zoomed on another one —
/// leaves that client's zoom alone. The pane it is looking at did not go
/// anywhere, so its view has no reason to change.
#[test]
fn removing_a_hidden_pane_leaves_a_zoomed_client_zoomed() {
    let tab_id = TabId::new();
    let (focused_pane_id, removed_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(tab_id, focused_pane_id, removed_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(focused_pane_id),
            PaneRecord::from_terminal_pane(removed_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, tab_id, focused_pane_id);
    let client_id = client.get_client_id();
    client.zoom_pane(tab_id, focused_pane_id);
    session.attach_client(client);

    // The focus was on the survivor, so no repair events follow.
    let emitted_events = remove_pane_cascade(&mut session, tab_id, removed_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(tab_id),
            }),
            Event::LayoutChanged(LayoutChanged { tab_id }),
        ]
    );
    assert_eq!(
        *session.tabs[&tab_id].get_layout_tree(),
        LayoutNode::Pane(focused_pane_id)
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .expect("client")
            .get_layout_mode(tab_id),
        LayoutMode::Fullscreen { focused_pane_id },
        "the pane this client is zoomed on still exists, so its zoom stands"
    );
}

/// Removing the very pane a client is zoomed on leaves that zoom with nothing
/// to show, so the client drops back to its tiled view — it does not silently
/// zoom whichever pane inherits the focus.
#[test]
fn removing_the_zoomed_pane_drops_that_clients_zoom() {
    let tab_id = TabId::new();
    let (surviving_pane_id, zoomed_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_two_pane_tab(
            tab_id,
            surviving_pane_id,
            zoomed_pane_id,
        )],
        vec![
            PaneRecord::from_terminal_pane(surviving_pane_id),
            PaneRecord::from_terminal_pane(zoomed_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, tab_id, zoomed_pane_id);
    let client_id = client.get_client_id();
    client.zoom_pane(tab_id, zoomed_pane_id);
    session.attach_client(client);

    let _ = remove_pane_cascade(&mut session, tab_id, zoomed_pane_id, None);

    let client = session.clients.get_client_by_id(client_id).expect("client");
    assert_eq!(
        client.get_layout_mode(tab_id),
        LayoutMode::Tiled,
        "the zoomed pane is gone, so the zoom is gone"
    );
    assert_eq!(
        client.get_focused_pane_id(tab_id),
        Some(surviving_pane_id),
        "focus repair moves to the survivor"
    );
}

/// A pane with a registry pane record but no leaf in the tab's tree: the pane record is
/// dropped and the cascade stops there. Nothing else in the tab may move — the
/// tab's own pane, its tree, its client's focus and the tab itself all stand,
/// and the empty-tab policy never fires.
#[test]
fn a_registry_pane_missing_from_the_layout_is_dropped_without_touching_the_tab() {
    let tab_id = TabId::new();
    let (kept_pane_id, orphan_pane_id) = (PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, kept_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(kept_pane_id),
            PaneRecord::from_terminal_pane(orphan_pane_id),
        ],
    );
    let client = build_focused_client(session.session_id, tab_id, kept_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, tab_id, orphan_pane_id, None);

    // Exactly the two removal facts: no `LayoutChanged`, no `TabClosed`, no
    // `Quit`.
    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: orphan_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: orphan_pane_id,
                tab_id: Some(tab_id),
            }),
        ]
    );
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(orphan_pane_id)
            .map(PaneRecord::get_pane_id),
        None
    );
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(kept_pane_id)
            .map(PaneRecord::get_pane_id),
        Some(kept_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Pane(kept_pane_id)
    );
    assert_eq!(
        session.tabs.keys().copied().collect::<Vec<TabId>>(),
        vec![tab_id]
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .expect("client")
            .get_focused_pane_id(tab_id),
        Some(kept_pane_id)
    );
}

#[test]
fn removing_the_last_pane_of_a_floating_pane_drops_the_floating_pane_and_every_client_view() {
    let tab_id = TabId::new();
    let tiled_pane_id = PaneId::new();
    let htop_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, tiled_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(tiled_pane_id),
            PaneRecord::from_terminal_pane(htop_pane_id),
        ],
    );
    let floating_pane = build_default_floating_pane(htop_pane_id);
    let floating_pane_id = floating_pane.get_floating_pane_id();
    session
        .floating_set
        .add_floating_pane(floating_pane.clone())
        .expect("the floating set is empty");
    let mut focusing_client = build_focused_client(session.session_id, tab_id, tiled_pane_id);
    focusing_client.add_floating_pane_view(&floating_pane, FloatingPanePosition::Default);
    assert!(focusing_client.focus_floating_pane(floating_pane_id));
    let focusing_client_id = focusing_client.get_client_id();
    session.attach_client(focusing_client);
    let mut pinning_client = build_focused_client(session.session_id, tab_id, tiled_pane_id);
    pinning_client.add_floating_pane_view(&floating_pane, FloatingPanePosition::Default);
    pinning_client.pin_floating_pane(floating_pane_id, Point { column: 3, row: 4 });
    let pinning_client_id = pinning_client.get_client_id();
    session.attach_client(pinning_client);

    let emitted_events = remove_pane_from_floating_pane(&mut session, htop_pane_id);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: htop_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: htop_pane_id,
                tab_id: None,
            }),
            Event::PaneFocused(PaneFocused {
                client_id: focusing_client_id,
                tab_id: Some(tab_id),
                pane_id: tiled_pane_id,
                previous_pane_id: Some(htop_pane_id),
            }),
        ]
    );
    assert_eq!(session.floating_set.list_floating_panes(), []);
    assert!(session.panes.get_pane_record_by_id(htop_pane_id).is_none());
    for client_id in [focusing_client_id, pinning_client_id] {
        let client = session
            .clients
            .get_client_by_id(client_id)
            .expect("the client is attached");
        assert_eq!(client.list_floating_pane_views(), HashMap::new());
        assert_eq!(
            client.list_shown_floating_pane_ids(),
            &[] as &[FloatingPaneId]
        );
        assert_eq!(client.get_focused_floating_pane_id(), None);
        assert_eq!(client.get_focused_pane_id(tab_id), Some(tiled_pane_id));
    }
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Pane(tiled_pane_id)
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn removing_the_last_pane_of_a_floating_pane_moves_a_focusing_client_to_its_most_recent_shown_float(
) {
    let tab_id = TabId::new();
    let tiled_pane_id = PaneId::new();
    let (shown_pane_id, minimized_pane_id, removed_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, tiled_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(tiled_pane_id),
            PaneRecord::from_terminal_pane(shown_pane_id),
            PaneRecord::from_terminal_pane(minimized_pane_id),
            PaneRecord::from_terminal_pane(removed_pane_id),
        ],
    );
    let floating_panes =
        [shown_pane_id, minimized_pane_id, removed_pane_id].map(build_default_floating_pane);
    let [shown_floating_pane_id, minimized_floating_pane_id, removed_floating_pane_id] =
        floating_panes
            .each_ref()
            .map(FloatingPane::get_floating_pane_id);
    let mut focusing_client = build_focused_client(session.session_id, tab_id, tiled_pane_id);
    for floating_pane in floating_panes {
        focusing_client.add_floating_pane_view(&floating_pane, FloatingPanePosition::Default);
        assert!(focusing_client.focus_floating_pane(floating_pane.get_floating_pane_id()));
        session
            .floating_set
            .add_floating_pane(floating_pane)
            .expect("the floating set has room");
    }
    assert!(focusing_client.minimize_floating_pane(minimized_floating_pane_id));
    assert_eq!(
        focusing_client.get_focused_floating_pane_id(),
        Some(removed_floating_pane_id)
    );
    let focusing_client_id = focusing_client.get_client_id();
    session.attach_client(focusing_client);

    let emitted_events = remove_pane_from_floating_pane(&mut session, removed_pane_id);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: None,
            }),
            Event::PaneFocused(PaneFocused {
                client_id: focusing_client_id,
                tab_id: None,
                pane_id: shown_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
        ]
    );
    let focusing_client = session
        .clients
        .get_client_by_id(focusing_client_id)
        .expect("the client is attached");
    assert_eq!(
        focusing_client.list_shown_floating_pane_ids(),
        [shown_floating_pane_id]
    );
    assert_eq!(
        focusing_client.get_active_focused_pane_id(),
        Some(shown_pane_id)
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn removing_the_last_pane_of_a_floating_pane_reports_no_focus_for_a_client_left_with_no_pane_to_type_into(
) {
    let tab_id = TabId::new();
    let tiled_pane_id = PaneId::new();
    let htop_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, tiled_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(tiled_pane_id),
            PaneRecord::from_terminal_pane(htop_pane_id),
        ],
    );
    let floating_pane = build_default_floating_pane(htop_pane_id);
    let floating_pane_id = floating_pane.get_floating_pane_id();
    session
        .floating_set
        .add_floating_pane(floating_pane.clone())
        .expect("the floating set is empty");
    let mut unfocused_client = build_focused_client(session.session_id, tab_id, tiled_pane_id);
    unfocused_client.clear_focus_history(tab_id);
    unfocused_client.add_floating_pane_view(&floating_pane, FloatingPanePosition::Default);
    assert!(unfocused_client.focus_floating_pane(floating_pane_id));
    let unfocused_client_id = unfocused_client.get_client_id();
    session.attach_client(unfocused_client);

    let emitted_events = remove_pane_from_floating_pane(&mut session, htop_pane_id);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: htop_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: htop_pane_id,
                tab_id: None,
            }),
        ]
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(unfocused_client_id)
            .expect("the client is attached")
            .get_active_focused_pane_id(),
        None
    );
}

#[test]
fn removing_a_tiled_pane_from_a_floating_pane_changes_nothing() {
    let tab_id = TabId::new();
    let tiled_pane_id = PaneId::new();
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, tiled_pane_id)],
        vec![PaneRecord::from_terminal_pane(tiled_pane_id)],
    );

    assert_eq!(
        remove_pane_from_floating_pane(&mut session, tiled_pane_id),
        vec![]
    );

    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(tiled_pane_id)
            .map(PaneRecord::get_pane_id),
        Some(tiled_pane_id)
    );
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Pane(tiled_pane_id)
    );
}

/// A session with the tab `tab_id` holding `tiled_pane_id` alone, and one
/// floating pane `[vim | htop]` solved to `48x13`. Returns the session and the
/// floating pane's id.
fn build_session_with_two_pane_floating_pane(
    tab_id: TabId,
    tiled_pane_id: PaneId,
    vim_pane_id: PaneId,
    htop_pane_id: PaneId,
) -> (Session, FloatingPaneId) {
    let mut session = build_session_with(
        vec![build_single_pane_tab(tab_id, tiled_pane_id)],
        vec![
            PaneRecord::from_terminal_pane(tiled_pane_id),
            PaneRecord::from_terminal_pane(vim_pane_id),
            PaneRecord::from_terminal_pane(htop_pane_id),
        ],
    );
    let floating_pane = build_default_floating_pane(vim_pane_id);
    let floating_pane_id = floating_pane.get_floating_pane_id();
    session
        .floating_set
        .add_floating_pane(floating_pane)
        .expect("the floating set is empty");
    let split_layout_tree = split_leaf(
        &LayoutNode::Pane(vim_pane_id),
        vim_pane_id,
        htop_pane_id,
        Direction::Right,
    )
    .expect("vim splits");
    assert_eq!(
        session.update_floating_pane_layout(floating_pane_id, split_layout_tree),
        vec![]
    );
    (session, floating_pane_id)
}

/// A client attached to `tab_id` of `session` that shows the floating pane
/// `floating_pane_id`, whose focus history inside it is `focus_history`
/// (front first), and that zooms `zoomed_pane_id` inside it.
fn attach_floating_pane_viewer(
    session: &mut Session,
    tab_id: TabId,
    tiled_pane_id: PaneId,
    floating_pane_id: FloatingPaneId,
    focus_history: &[PaneId],
    zoomed_pane_id: Option<PaneId>,
) -> ClientId {
    let floating_pane = session
        .floating_set
        .find_floating_pane_by_id(floating_pane_id)
        .expect("the session holds the floating pane")
        .1
        .clone();
    let mut client = build_focused_client(session.session_id, tab_id, tiled_pane_id);
    client.add_floating_pane_view(&floating_pane, FloatingPanePosition::Default);
    assert!(client.focus_floating_pane(floating_pane_id));
    for &pane_id in focus_history.iter().rev() {
        client.update_floating_pane_focused_pane(floating_pane_id, pane_id);
    }
    if let Some(zoomed_pane_id) = zoomed_pane_id {
        client.zoom_pane_in_floating_pane(floating_pane_id, zoomed_pane_id);
    }
    let client_id = client.get_client_id();
    session.attach_client(client);
    client_id
}

#[test]
fn removing_a_pane_from_a_floating_pane_of_two_collapses_its_leaf_and_repairs_the_clients_that_focused_it(
) {
    let tab_id = TabId::new();
    let (tiled_pane_id, vim_pane_id, htop_pane_id) = (PaneId::new(), PaneId::new(), PaneId::new());
    let (mut session, floating_pane_id) =
        build_session_with_two_pane_floating_pane(tab_id, tiled_pane_id, vim_pane_id, htop_pane_id);
    // alice types into `htop`. bob zooms `vim` and types into it.
    let alice_client_id = attach_floating_pane_viewer(
        &mut session,
        tab_id,
        tiled_pane_id,
        floating_pane_id,
        &[htop_pane_id, vim_pane_id],
        None,
    );
    let bob_client_id = attach_floating_pane_viewer(
        &mut session,
        tab_id,
        tiled_pane_id,
        floating_pane_id,
        &[vim_pane_id, htop_pane_id],
        Some(vim_pane_id),
    );

    let emitted_events = remove_pane_from_floating_pane(&mut session, vim_pane_id);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: vim_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: vim_pane_id,
                tab_id: None,
            }),
            Event::FloatingPaneLayoutChanged(FloatingPaneLayoutChanged {
                pane_ids: vec![htop_pane_id],
            }),
            Event::PaneFocused(PaneFocused {
                client_id: bob_client_id,
                tab_id: None,
                pane_id: htop_pane_id,
                previous_pane_id: Some(vim_pane_id),
            }),
        ]
    );
    let (_, floating_pane) = session
        .floating_set
        .find_floating_pane_by_id(floating_pane_id)
        .expect("the floating pane stays");
    assert_eq!(
        floating_pane.get_layout_tree(),
        &LayoutNode::Pane(htop_pane_id)
    );
    assert!(session.panes.get_pane_record_by_id(vim_pane_id).is_none());
    for client_id in [alice_client_id, bob_client_id] {
        let client = session
            .clients
            .get_client_by_id(client_id)
            .expect("the client is attached");
        assert_eq!(
            client.get_floating_pane_view(floating_pane_id),
            Some(&FloatingPaneView {
                position: FloatingPanePosition::Default,
                is_minimized: false,
                focus_history: vec![htop_pane_id],
                zoomed_pane_id: None,
            })
        );
        assert_eq!(client.get_active_focused_pane_id(), Some(htop_pane_id));
    }
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_floating_pane_shrunk_below_its_tree_hands_each_tiled_viewers_focus_to_a_shown_pane() {
    let tab_id = TabId::new();
    let (tiled_pane_id, vim_pane_id, htop_pane_id) = (PaneId::new(), PaneId::new(), PaneId::new());
    let (mut session, floating_pane_id) =
        build_session_with_two_pane_floating_pane(tab_id, tiled_pane_id, vim_pane_id, htop_pane_id);
    // alice types into `htop`. bob zooms `htop` and types into it.
    let alice_client_id = attach_floating_pane_viewer(
        &mut session,
        tab_id,
        tiled_pane_id,
        floating_pane_id,
        &[htop_pane_id, vim_pane_id],
        None,
    );
    let bob_client_id = attach_floating_pane_viewer(
        &mut session,
        tab_id,
        tiled_pane_id,
        floating_pane_id,
        &[htop_pane_id, vim_pane_id],
        Some(htop_pane_id),
    );

    // An `8x22` floating viewport caps the floating pane at `7` columns, under
    // the `8` that `[vim | htop]` needs: the trailing `htop` is suppressed.
    for client_id in [alice_client_id, bob_client_id] {
        session
            .clients
            .get_client_mut_by_id(client_id)
            .expect("the client is attached")
            .update_pane_area(Some(PaneArea::Reported(Size {
                column_count: 8,
                row_count: 22,
            })));
    }
    let emitted_events = session.update_floating_pane_sizes();

    assert_eq!(
        emitted_events,
        vec![Event::PaneFocused(PaneFocused {
            client_id: alice_client_id,
            tab_id: None,
            pane_id: vim_pane_id,
            previous_pane_id: Some(htop_pane_id),
        })]
    );
    let (_, floating_pane) = session
        .floating_set
        .find_floating_pane_by_id(floating_pane_id)
        .expect("the floating pane stays");
    assert_eq!(
        floating_pane.get_solved_size(),
        Size {
            column_count: 7,
            row_count: 13,
        }
    );
    assert_eq!(
        floating_pane.get_layout_solve().suppressed_pane_ids,
        vec![htop_pane_id]
    );
    let get_view = |client_id: ClientId| {
        session
            .clients
            .get_client_by_id(client_id)
            .and_then(|client| client.get_floating_pane_view(floating_pane_id))
            .cloned()
    };
    assert_eq!(
        get_view(alice_client_id),
        Some(FloatingPaneView {
            position: FloatingPanePosition::Default,
            is_minimized: false,
            focus_history: vec![vim_pane_id, htop_pane_id],
            zoomed_pane_id: None,
        })
    );
    assert_eq!(
        get_view(bob_client_id),
        Some(FloatingPaneView {
            position: FloatingPanePosition::Default,
            is_minimized: false,
            focus_history: vec![htop_pane_id, vim_pane_id],
            zoomed_pane_id: Some(htop_pane_id),
        })
    );
}

#[test]
fn a_pane_leaving_a_tab_its_client_does_not_view_reports_no_terminal_too_small() {
    let (viewed_tab_id, unviewed_tab_id) = (TabId::new(), TabId::new());
    let viewed_pane_id = PaneId::new();
    let (removed_pane_id, surviving_pane_id) = (PaneId::new(), PaneId::new());
    // A tab no client views since the session came back keeps a `0x0` solve:
    // every pane in it is suppressed.
    let unviewed_tab = Tab::from_layout_tree(
        unviewed_tab_id,
        "logs".to_owned(),
        1,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(removed_pane_id),
                LayoutNode::Pane(surviving_pane_id),
            ],
        )),
        Size {
            column_count: 0,
            row_count: 0,
        },
        PaneSizing::default(),
    );
    let mut session = build_session_with(
        vec![
            build_single_pane_tab(viewed_tab_id, viewed_pane_id),
            unviewed_tab,
        ],
        vec![
            PaneRecord::from_terminal_pane(viewed_pane_id),
            PaneRecord::from_terminal_pane(removed_pane_id),
            PaneRecord::from_terminal_pane(surviving_pane_id),
        ],
    );
    let mut client = build_focused_client(session.session_id, viewed_tab_id, viewed_pane_id);
    let _ = client.update_focused_pane(unviewed_tab_id, removed_pane_id);
    let client_id = client.get_client_id();
    session.attach_client(client);

    let emitted_events = remove_pane_cascade(&mut session, unviewed_tab_id, removed_pane_id, None);

    assert_eq!(
        emitted_events,
        vec![
            Event::PaneClosing(PaneClosing {
                pane_id: removed_pane_id
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: removed_pane_id,
                tab_id: Some(unviewed_tab_id),
            }),
            Event::LayoutChanged(LayoutChanged {
                tab_id: unviewed_tab_id
            }),
            Event::PaneFocused(PaneFocused {
                client_id,
                tab_id: Some(unviewed_tab_id),
                pane_id: surviving_pane_id,
                previous_pane_id: Some(removed_pane_id),
            }),
        ]
    );
}
