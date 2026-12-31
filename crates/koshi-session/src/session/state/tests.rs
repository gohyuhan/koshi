//! Tests for the session model in `state.rs`: [`Session`] and [`Tab`]
//! construction, a tab's focus history, the start lock, the lifecycle moves
//! that attaching, detaching and stopping make, the tab size, the shared
//! floating viewport, where a client draws a floating pane, the tab and
//! floating cell sizes, the floating set and its size solve, a tab's stored
//! solve with the focus handoff and the floating pane minimize each solve
//! runs, the solve each client draws its active tab with and when it is built
//! again, the view changes of two events merged, the attention changes that
//! pane and layout writes record, the serialized shape, and every invariant
//! [`Session::validate_session_consistency`] checks.

use super::*;
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::time::SystemTime;

use koshi_core::attention::{AttentionReason, HeldPane};
use koshi_core::command::{GridPosition, Selection, SelectionKind};
use koshi_core::event::Event;
use koshi_core::geometry::{AxisPercent, FloatingPanePosition, PaneArea, Point, SplitDirection};
use koshi_core::lock::LockMode;
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_pane::pane::state::PaneRecord;

use crate::client::{ClientOrigin, FloatingPaneView};
use crate::session::pane_ops::NewPaneSpec;
use crate::session::tab_ops::{close_tab, commit_new_tab};

/// A local client with id `client_id` in `session_id`, viewing `tab_id` at
/// `viewport_size` and reporting `pane_area`.
fn build_test_client(
    client_id: ClientId,
    session_id: SessionId,
    tab_id: TabId,
    viewport_size: Size,
    pane_area: Option<PaneArea>,
) -> Client {
    Client::from_attachment(
        client_id,
        session_id,
        SystemTime::UNIX_EPOCH,
        viewport_size,
        pane_area,
        tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-test-client".to_string(),
        0,
    )
}

/// Attach a client viewing `tab_id` with the given viewport, reporting no pane
/// area, and return the id it attached under.
fn attach_viewer(
    session: &mut Session,
    tab_id: TabId,
    column_count: u16,
    row_count: u16,
) -> ClientId {
    attach_viewer_with_pane_area(session, tab_id, column_count, row_count, None)
}

/// Attach a client viewing `tab_id` with the given viewport, reporting
/// `pane_area`, and return the id it attached under.
fn attach_viewer_with_pane_area(
    session: &mut Session,
    tab_id: TabId,
    column_count: u16,
    row_count: u16,
    pane_area: Option<PaneArea>,
) -> ClientId {
    let client_id = ClientId::new();
    session.attach_client(build_test_client(
        client_id,
        session.session_id,
        tab_id,
        Size {
            column_count,
            row_count,
        },
        pane_area,
    ));
    client_id
}

/// A session with no tabs and no clients.
pub(crate) fn build_empty_session() -> Session {
    Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    )
}

/// Create a tab through [`commit_new_tab`] with freshly minted ids, no focus
/// client, and an empty spec, and return the events it emitted.
fn commit_test_tab(session: &mut Session, tab_name: String) -> Vec<Event> {
    commit_new_tab(
        session,
        TabId::new(),
        PaneId::new(),
        tab_name,
        None,
        NewPaneSpec::default(),
    )
    .1
}

/// The id of the tab a [`commit_new_tab`] call created, read off its
/// `TabCreated`.
fn get_created_tab_id(emitted_events: &[Event]) -> TabId {
    emitted_events
        .iter()
        .find_map(|emitted_event| match emitted_event {
            Event::TabCreated(tab_created) => Some(tab_created.tab_id),
            _ => None,
        })
        .expect("commit_new_tab emits a TabCreated event")
}

/// The id of the pane a [`commit_new_tab`] call created, read off its
/// `PaneCreated`.
fn get_created_pane_id(emitted_events: &[Event]) -> PaneId {
    emitted_events
        .iter()
        .find_map(|emitted_event| match emitted_event {
            Event::PaneCreated(pane_created) => Some(pane_created.pane_id),
            _ => None,
        })
        .expect("commit_new_tab emits a PaneCreated event")
}

#[test]
fn tab_size_takes_the_per_axis_minimum_across_viewers() {
    let tab_id = TabId::new();
    let other_tab_id = TabId::new();
    let mut session = build_empty_session();

    // Two clients view `tab_id` with opposite aspect ratios.
    attach_viewer(&mut session, tab_id, 80, 5);
    attach_viewer(&mut session, tab_id, 40, 24);
    // A client on a different tab does not count.
    attach_viewer(&mut session, other_tab_id, 10, 1);

    // The full-viewport minimum is 40x5; minus the tabline and hint rows it
    // leaves 40x3.
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 40,
            row_count: 3
        })
    );
}

#[test]
fn tab_size_is_none_without_an_attached_viewer() {
    let tab_id = TabId::new();
    let session = build_empty_session();

    assert_eq!(session.get_tab_size(tab_id), None);
}

#[test]
fn find_tab_by_pane_id_finds_the_tab_holding_each_leaf_and_none_for_other_panes() {
    let mut session = build_empty_session();
    let (first_pane_id, second_pane_id, third_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let first_tab = build_tab(TabId::new(), "a", 0, LayoutNode::Pane(first_pane_id));
    let second_tab = build_tab(
        TabId::new(),
        "b",
        1,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(second_pane_id),
                LayoutNode::Pane(third_pane_id),
            ],
        )),
    );
    let (first_tab_id, second_tab_id) = (first_tab.get_tab_id(), second_tab.get_tab_id());
    session.tabs.insert(first_tab_id, first_tab);
    session.tabs.insert(second_tab_id, second_tab);
    let (htop_pane_id, _) = register_floating_pane(&mut session);

    for (pane_id, expected_tab_id) in [
        (first_pane_id, Some(first_tab_id)),
        (second_pane_id, Some(second_tab_id)),
        (third_pane_id, Some(second_tab_id)),
        (htop_pane_id, None),
        (PaneId::new(), None),
    ] {
        assert_eq!(
            session.find_tab_by_pane_id(pane_id).map(Tab::get_tab_id),
            expected_tab_id
        );
    }
}

#[test]
fn shared_floating_viewport_takes_the_per_axis_minimum_across_every_tab() {
    let mut session = build_empty_session();

    // Two clients view two different tabs, with opposite aspect ratios.
    attach_viewer(&mut session, TabId::new(), 80, 8);
    attach_viewer(&mut session, TabId::new(), 40, 24);

    // The full-viewport minimum is 40x8; minus the tabline and hint rows it
    // leaves 40x6.
    assert_eq!(
        session.get_shared_floating_viewport(),
        Some(Size {
            column_count: 40,
            row_count: 6
        })
    );
}

#[test]
fn shared_floating_viewport_leaves_out_a_client_below_the_floating_minimum() {
    let mut session = build_empty_session();
    let roomy_pane_area = Size {
        column_count: 120,
        row_count: 40,
    };
    let minimum_floating_viewport = Size {
        column_count: 5,
        row_count: 5,
    };

    attach_viewer_with_pane_area(
        &mut session,
        TabId::new(),
        120,
        42,
        Some(PaneArea::Reported(roomy_pane_area)),
    );
    for narrow_pane_area in [
        Size {
            column_count: 4,
            row_count: 40,
        },
        Size {
            column_count: 120,
            row_count: 4,
        },
    ] {
        attach_viewer_with_pane_area(
            &mut session,
            TabId::new(),
            120,
            42,
            Some(PaneArea::Reported(narrow_pane_area)),
        );
    }
    assert_eq!(
        session.get_shared_floating_viewport(),
        Some(roomy_pane_area)
    );

    attach_viewer_with_pane_area(
        &mut session,
        TabId::new(),
        120,
        42,
        Some(PaneArea::Reported(minimum_floating_viewport)),
    );
    assert_eq!(
        session.get_shared_floating_viewport(),
        Some(minimum_floating_viewport)
    );
}

#[test]
fn shared_floating_viewport_leaves_a_starving_client_out() {
    let mut session = build_empty_session();
    let roomy_pane_area = Size {
        column_count: 120,
        row_count: 40,
    };

    attach_viewer_with_pane_area(
        &mut session,
        TabId::new(),
        120,
        42,
        Some(PaneArea::Reported(roomy_pane_area)),
    );
    attach_viewer_with_pane_area(&mut session, TabId::new(), 10, 3, Some(PaneArea::Starving));

    assert_eq!(
        session.get_shared_floating_viewport(),
        Some(roomy_pane_area)
    );
}

#[test]
fn a_client_draws_a_floating_pane_at_its_stored_cell_moved_inside_its_floating_viewport() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let drawing_client_id = attach_viewer_with_pane_area(
        &mut session,
        TabId::new(),
        50,
        24,
        Some(PaneArea::Reported(Size {
            column_count: 50,
            row_count: 22,
        })),
    );
    let starving_client_id =
        attach_viewer_with_pane_area(&mut session, TabId::new(), 10, 3, Some(PaneArea::Starving));
    get_attached_client_mut(&mut session, drawing_client_id)
        .pin_floating_pane(floating_pane_id, Point { column: 20, row: 5 });
    let drawing_client = session
        .clients
        .get_client_by_id(drawing_client_id)
        .expect("the drawing client is attached");
    let starving_client = session
        .clients
        .get_client_by_id(starving_client_id)
        .expect("the starving client is attached");

    assert_eq!(
        session.find_client_floating_pane_rect(drawing_client, floating_pane_id),
        Some(Rect::from_origin_and_size(
            Point { column: 10, row: 5 },
            Size {
                column_count: 40,
                row_count: 10,
            },
        ))
    );
    assert_eq!(
        session.find_client_floating_pane_rect(drawing_client, FloatingPaneId::new()),
        None
    );
    assert_eq!(
        session.find_client_floating_pane_rect(starving_client, floating_pane_id),
        None
    );
}

#[test]
fn shared_floating_viewport_is_none_without_a_contributing_client() {
    let mut session = build_empty_session();
    assert_eq!(session.get_shared_floating_viewport(), None);

    attach_viewer_with_pane_area(&mut session, TabId::new(), 80, 24, Some(PaneArea::Starving));
    attach_viewer_with_pane_area(&mut session, TabId::new(), 40, 24, Some(PaneArea::Starving));

    assert_eq!(session.get_shared_floating_viewport(), None);
}

#[test]
fn a_new_session_stores_the_supplied_creation_time() {
    let created_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1234);
    let session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        created_at,
        ClientRegistry::new(),
    );

    assert_eq!(session.created_at, created_at);
}

#[test]
fn tab_size_with_exactly_one_viewer_returns_its_own_reserved_size() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer(&mut session, tab_id, 100, 30);

    // With one viewer the result is that viewer's own size minus the tabline
    // and hint rows.
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 100,
            row_count: 28
        })
    );
}

#[test]
fn tab_size_saturates_at_zero_rows_below_the_tabline_and_hint_rows() {
    // A viewport with fewer rows than the tabline and hint rows saturates the
    // row count at `0`.
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer(&mut session, tab_id, 80, 1);

    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 0
        })
    );
}

#[test]
fn tab_size_leaves_a_starving_viewer_out() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer(&mut session, tab_id, 80, 24);
    attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, Some(PaneArea::Starving));

    // Only the viewer that reported a pane area counts: 80x24 minus the
    // tabline and hint rows.
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 22
        })
    );
}

#[test]
fn tab_size_with_a_zero_reported_area_is_zero() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer(&mut session, tab_id, 80, 24);
    attach_viewer_with_pane_area(
        &mut session,
        tab_id,
        80,
        24,
        Some(PaneArea::Reported(Size {
            column_count: 0,
            row_count: 0,
        })),
    );

    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 0,
            row_count: 0
        })
    );
}

#[test]
fn tab_size_is_none_when_every_viewer_is_starving() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, Some(PaneArea::Starving));
    attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, Some(PaneArea::Starving));

    assert_eq!(session.get_tab_size(tab_id), None);
}

#[test]
fn tab_size_takes_the_minimum_of_a_reported_and_an_unreported_attach_viewer() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer_with_pane_area(
        &mut session,
        tab_id,
        120,
        40,
        Some(PaneArea::Reported(Size {
            column_count: 60,
            row_count: 30,
        })),
    );
    attach_viewer(&mut session, tab_id, 80, 24);

    // 60x30 reported against 80x22 from the unreported viewer.
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 60,
            row_count: 22
        })
    );
}

#[test]
fn tab_size_takes_the_element_wise_minimum_of_two_reports() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer_with_pane_area(
        &mut session,
        tab_id,
        120,
        40,
        Some(PaneArea::Reported(Size {
            column_count: 100,
            row_count: 20,
        })),
    );
    attach_viewer_with_pane_area(
        &mut session,
        tab_id,
        120,
        40,
        Some(PaneArea::Reported(Size {
            column_count: 60,
            row_count: 30,
        })),
    );

    // The narrower report gives the columns, the shorter one gives the rows.
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 60,
            row_count: 20
        })
    );
}

#[test]
fn tab_size_does_not_depend_on_where_the_starving_viewer_attached() {
    let tab_id = TabId::new();

    let mut starving_first_session = build_empty_session();
    attach_viewer_with_pane_area(
        &mut starving_first_session,
        tab_id,
        80,
        24,
        Some(PaneArea::Starving),
    );
    attach_viewer(&mut starving_first_session, tab_id, 80, 24);

    let mut starving_second_session = build_empty_session();
    attach_viewer(&mut starving_second_session, tab_id, 80, 24);
    attach_viewer_with_pane_area(
        &mut starving_second_session,
        tab_id,
        80,
        24,
        Some(PaneArea::Starving),
    );

    assert_eq!(
        starving_first_session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 22
        })
    );
    assert_eq!(
        starving_second_session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 22
        })
    );
}

#[test]
fn detaching_a_starving_viewer_leaves_tab_size_unchanged() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    attach_viewer(&mut session, tab_id, 80, 24);
    let starving_client_id =
        attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, Some(PaneArea::Starving));
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 22
        })
    );

    session.detach_client(starving_client_id);

    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 22
        })
    );
}

#[test]
fn detaching_the_smallest_viewer_lets_tab_size_grow() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let smallest_client_id = attach_viewer_with_pane_area(
        &mut session,
        tab_id,
        120,
        40,
        Some(PaneArea::Reported(Size {
            column_count: 60,
            row_count: 30,
        })),
    );
    attach_viewer(&mut session, tab_id, 120, 40);
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 60,
            row_count: 30
        })
    );

    session.detach_client(smallest_client_id);

    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 120,
            row_count: 38
        })
    );
}

#[test]
fn attach_client_returns_the_client_it_displaced_on_reattach() {
    // A re-attach under the same id replaces the client record in place and
    // returns the one it displaced.
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let client_id = ClientId::new();
    let initial_client = build_test_client(
        client_id,
        session.session_id,
        tab_id,
        Size {
            column_count: 0,
            row_count: 0,
        },
        None,
    );
    assert_eq!(
        session
            .attach_client(initial_client)
            .map(|client| client.get_client_id()),
        None
    );

    let reattached_client = build_test_client(
        client_id,
        session.session_id,
        tab_id,
        Size {
            column_count: 40,
            row_count: 10,
        },
        None,
    );
    let displaced_client = session.attach_client(reattached_client);

    assert_eq!(
        displaced_client.map(|client| client.get_viewport_size()),
        Some(Size {
            column_count: 0,
            row_count: 0
        })
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(Client::get_viewport_size),
        Some(Size {
            column_count: 40,
            row_count: 10
        })
    );
    assert_eq!(session.clients.count_clients(), 1);
}

#[test]
fn attaching_a_client_before_any_tab_leaves_the_session_starting() {
    // `ClientAttached` moves only a `Detaching` session to `Running`. A session
    // that has not created its first tab is `Starting` and rejects the event.
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Starting);

    attach_viewer(&mut session, tab_id, 0, 0);

    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Starting);
}

#[test]
fn detach_client_returns_the_exact_record_it_removed() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let client_id = attach_viewer_with_pane_area(&mut session, tab_id, 12, 3, None);

    let removed_client = session.detach_client(client_id);

    assert_eq!(
        removed_client.map(|client| client.get_client_id()),
        Some(client_id)
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(Client::get_client_id),
        None
    );
    assert_eq!(session.clients.count_clients(), 0);
}

#[test]
fn last_pane_area_is_the_pane_area_of_the_client_that_left_last_with_room_for_a_pane() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    assert_eq!(
        session.last_pane_area,
        Size {
            column_count: 80,
            row_count: 22
        }
    );
    let wide_client_id = attach_viewer(&mut session, tab_id, 120, 42);
    let narrow_client_id = attach_viewer(&mut session, tab_id, 100, 32);
    let starving_client_id =
        attach_viewer_with_pane_area(&mut session, tab_id, 60, 20, Some(PaneArea::Starving));

    for (leaving_client_id, expected_pane_area) in [
        (
            narrow_client_id,
            Size {
                column_count: 100,
                row_count: 30,
            },
        ),
        (
            wide_client_id,
            Size {
                column_count: 120,
                row_count: 40,
            },
        ),
        (
            starving_client_id,
            Size {
                column_count: 120,
                row_count: 40,
            },
        ),
        (
            ClientId::new(),
            Size {
                column_count: 120,
                row_count: 40,
            },
        ),
    ] {
        session.detach_client(leaving_client_id);
        assert_eq!(session.last_pane_area, expected_pane_area);
    }
}

#[test]
fn find_starting_tab_id_gives_the_named_tab_while_it_is_open_else_the_lowest_index() {
    let mut session = build_empty_session();
    assert_eq!(session.find_starting_tab_id(), None);

    let first_tab_id = get_created_tab_id(&commit_test_tab(&mut session, "one".to_string()));
    let second_tab_id = get_created_tab_id(&commit_test_tab(&mut session, "two".to_string()));
    assert_eq!(session.find_starting_tab_id(), Some(first_tab_id));

    session.starting_tab_id = Some(second_tab_id);
    assert_eq!(session.find_starting_tab_id(), Some(second_tab_id));

    session.starting_tab_id = Some(TabId::new());
    assert_eq!(session.find_starting_tab_id(), Some(first_tab_id));
}

#[test]
fn detach_client_on_an_unattached_id_returns_none() {
    let mut session = build_empty_session();

    assert_eq!(
        session
            .detach_client(ClientId::new())
            .map(|client| client.get_client_id()),
        None
    );
}

#[test]
fn request_session_stop_is_idempotent_once_already_stopping() {
    let mut session = build_empty_session();

    session.request_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);

    // `StopRequested` from `Stopping` is rejected; the session stays
    // `Stopping`.
    session.request_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);
}

#[test]
fn complete_session_stop_before_a_stop_was_requested_is_a_noop() {
    // `StopCompleted` is only legal from `Stopping`; calling it on a fresh
    // (`Starting`) session is an illegal transition the wrapper swallows.
    let mut session = build_empty_session();

    session.complete_session_stop();

    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Starting);
}

#[test]
fn detaching_the_last_client_of_a_stopping_session_does_not_revert_it() {
    // A `Stopping` session that loses its last client stays `Stopping`; it does
    // not fall back to `Detaching`.
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let client_id = attach_viewer_with_pane_area(&mut session, tab_id, 0, 0, None);
    session.request_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);

    let removed_client = session.detach_client(client_id);

    assert_eq!(
        removed_client.map(|client| client.get_client_id()),
        Some(client_id)
    );
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);
}

#[test]
fn detaching_the_last_client_of_a_starting_session_leaves_it_starting() {
    // `LastClientDetached` moves only a `Running` session to `Detaching`. A
    // session that has not created its first tab is `Starting` and rejects it.
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let client_id = attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, None);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Starting);

    let removed_client = session.detach_client(client_id);

    assert_eq!(
        removed_client.map(|client| client.get_client_id()),
        Some(client_id)
    );
    assert_eq!(session.clients.count_clients(), 0);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Starting);
}

#[test]
fn detaching_again_with_no_clients_left_keeps_the_session_detaching() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    session
        .update_lifecycle(SessionLifecycleEvent::FirstTabCreated)
        .expect("a starting session accepts its first tab");
    let client_id = attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, None);

    session.detach_client(client_id);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);

    // The registry is already empty: the second detach fires
    // `LastClientDetached` again, and `Detaching` rejects it and does not move.
    let removed_client = session.detach_client(ClientId::new());

    assert_eq!(removed_client.map(|client| client.get_client_id()), None);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);
}

#[test]
fn completing_a_stop_twice_leaves_the_session_stopped() {
    let mut session = build_empty_session();
    session.request_session_stop();
    session.complete_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopped);

    // `Stopped` is terminal and rejects every event, including a repeat.
    session.complete_session_stop();

    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopped);
}

/// Drive a new session to `Detaching`: create its first tab, attach one viewer
/// of `tab_id`, then detach it.
fn build_detached_session(tab_id: TabId) -> Session {
    let mut session = build_empty_session();
    session
        .update_lifecycle(SessionLifecycleEvent::FirstTabCreated)
        .expect("a starting session accepts its first tab");
    let client_id = attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, None);
    session.detach_client(client_id);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);
    session
}

#[test]
fn request_session_stop_moves_a_detaching_session_to_stopping() {
    let mut session = build_detached_session(TabId::new());

    session.request_session_stop();

    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);
}

#[test]
fn complete_session_stop_on_a_detaching_session_leaves_it_detaching() {
    // `StopCompleted` is legal only from `Stopping`; `Detaching` rejects it.
    let mut session = build_detached_session(TabId::new());

    session.complete_session_stop();

    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);
}

#[test]
fn attaching_a_client_to_a_stopped_session_registers_it_without_reviving_it() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    session.request_session_stop();
    session.complete_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopped);

    let client_id = attach_viewer_with_pane_area(&mut session, tab_id, 80, 24, None);

    assert_eq!(session.clients.count_clients(), 1);
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(Client::get_client_id),
        Some(client_id)
    );
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopped);
}

#[test]
fn tab_size_counts_a_client_only_once_it_switches_onto_the_tab() {
    let tab_id = TabId::new();
    let other_tab_id = TabId::new();
    let mut session = build_empty_session();
    let client_id = attach_viewer_with_pane_area(&mut session, other_tab_id, 100, 30, None);
    assert_eq!(session.get_tab_size(tab_id), None);

    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the viewer is attached")
        .update_active_tab_id(tab_id);

    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 100,
            row_count: 28
        })
    );
    assert_eq!(session.get_tab_size(other_tab_id), None);
}

#[test]
fn tab_size_clamps_a_report_larger_than_the_viewport() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();

    attach_viewer_with_pane_area(
        &mut session,
        tab_id,
        80,
        24,
        Some(PaneArea::Reported(Size {
            column_count: u16::MAX,
            row_count: u16::MAX,
        })),
    );

    // A report is clamped per axis to the viewport. The tabline and hint rows
    // come off only when no report exists: 80x24, not 80x22.
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 80,
            row_count: 24
        })
    );
}

#[test]
fn an_empty_session_survives_a_serde_round_trip() {
    let session = build_empty_session();

    let serialized_session_json = serde_json::to_string(&session).expect("the session writes out");
    let decoded_session: Session =
        serde_json::from_str(&serialized_session_json).expect("the session reads back");

    assert_eq!(decoded_session.session_id, session.session_id);
    assert_eq!(decoded_session.session_name, "s");
    assert_eq!(decoded_session.created_at, SystemTime::UNIX_EPOCH);
    assert_eq!(*decoded_session.get_lifecycle(), SessionLifecycle::Starting);
    assert!(!decoded_session.should_start_locked);
    assert_eq!(decoded_session.starting_tab_id, None);
    assert_eq!(decoded_session.tabs.len(), 0);
    assert_eq!(decoded_session.panes.count_pane_records(), 0);
    assert_eq!(decoded_session.clients.count_clients(), 0);
}

/// A whole session survives being written out and read back: its identity and
/// lifecycle, its tabs with their nested layout trees, its pane registry, and
/// the view state each attached client keeps to itself.
#[test]
fn a_session_with_tabs_panes_and_clients_survives_a_serde_round_trip() {
    let first_tab_id = TabId::new();
    let second_tab_id = TabId::new();
    let first_pane_id = PaneId::new();
    let second_pane_id = PaneId::new();
    let third_pane_id = PaneId::new();
    let fourth_pane_id = PaneId::new();

    let mut session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "carried".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    session
        .update_lifecycle(SessionLifecycleEvent::FirstTabCreated)
        .expect("a starting session accepts its first tab");

    // The first tab splits left and right, and its right half splits again:
    // the first pane fills the left, the second and third panes share the
    // right.
    let first_tab_layout = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            LayoutNode::Pane(first_pane_id),
            LayoutNode::Split(SplitNode::with_equal_weights(
                SplitDirection::Vertical,
                vec![
                    LayoutNode::Pane(second_pane_id),
                    LayoutNode::Pane(third_pane_id),
                ],
            )),
        ],
    ));
    let mut first_tab = build_tab(first_tab_id, "one", 0, first_tab_layout.clone());
    first_tab.record_focus_mru(second_pane_id);
    session.tabs.insert(first_tab_id, first_tab);
    session.tabs.insert(
        second_tab_id,
        build_tab(second_tab_id, "two", 1, LayoutNode::Pane(fourth_pane_id)),
    );

    for pane_id in [first_pane_id, second_pane_id, third_pane_id, fourth_pane_id] {
        session
            .panes
            .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
            .expect("each pane id is registered once");
    }

    let highlight_selection = Selection {
        selection_kind: SelectionKind::Block,
        anchor: GridPosition {
            row_index: 12,
            column_index: 4,
        },
        cursor: GridPosition {
            row_index: 40,
            column_index: 9,
        },
    };

    // The first client watches the first tab zoomed on the second pane,
    // scrolled up in it, locked, grabbing the mouse, with a highlight up.
    let zoomed_client_id = ClientId::new();
    let mut zoomed_client = Client::from_attachment(
        zoomed_client_id,
        session.session_id,
        SystemTime::UNIX_EPOCH,
        Size {
            column_count: 100,
            row_count: 30,
        },
        None,
        first_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-brave-otter".to_owned(),
        3,
    );
    zoomed_client.update_focused_pane(first_tab_id, second_pane_id);
    zoomed_client.update_focused_pane(second_tab_id, fourth_pane_id);
    zoomed_client.zoom_pane(first_tab_id, second_pane_id);
    zoomed_client.set_scroll_offset(second_pane_id, 7);
    zoomed_client.update_lock_mode(LockMode::Locked);
    zoomed_client.toggle_mouse_selection();
    zoomed_client.set_selection(second_pane_id, highlight_selection);
    session.attach_client(zoomed_client);

    // The second client watches the second tab, tiled, scrolled up in a
    // different pane: no field is the same for both.
    let tiled_client_id = ClientId::new();
    let mut tiled_client = Client::from_attachment(
        tiled_client_id,
        session.session_id,
        SystemTime::UNIX_EPOCH,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        second_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-calm-heron".to_owned(),
        5,
    );
    tiled_client.update_focused_pane(first_tab_id, first_pane_id);
    tiled_client.set_scroll_offset(third_pane_id, 3);
    session.attach_client(tiled_client);

    let serialized_session_json = serde_json::to_string(&session).expect("the session writes out");
    let decoded_session: Session =
        serde_json::from_str(&serialized_session_json).expect("the session reads back");

    assert_eq!(decoded_session.session_id, session.session_id);
    assert_eq!(decoded_session.session_name, "carried");
    assert_eq!(decoded_session.created_at, SystemTime::UNIX_EPOCH);
    assert_eq!(*decoded_session.get_lifecycle(), SessionLifecycle::Running);

    assert_eq!(decoded_session.tabs.len(), 2);
    let recovered_first_tab = decoded_session
        .tabs
        .get(&first_tab_id)
        .expect("the first tab is carried");
    assert_eq!(recovered_first_tab.get_tab_id(), first_tab_id);
    assert_eq!(recovered_first_tab.get_tab_name(), "one");
    assert_eq!(recovered_first_tab.get_tab_index(), 0);
    assert_eq!(*recovered_first_tab.get_layout_tree(), first_tab_layout);
    assert_eq!(
        recovered_first_tab.list_focus_mru(),
        [second_pane_id].as_slice()
    );
    let recovered_second_tab = decoded_session
        .tabs
        .get(&second_tab_id)
        .expect("the second tab is carried");
    assert_eq!(recovered_second_tab.get_tab_index(), 1);
    assert_eq!(
        *recovered_second_tab.get_layout_tree(),
        LayoutNode::Pane(fourth_pane_id)
    );

    assert_eq!(decoded_session.panes.count_pane_records(), 4);
    for pane_id in [first_pane_id, second_pane_id, third_pane_id, fourth_pane_id] {
        let pane_record = decoded_session
            .panes
            .get_pane_record_by_id(pane_id)
            .expect("the pane record is carried");
        assert_eq!(pane_record, &PaneRecord::from_terminal_pane(pane_id));
    }

    assert_eq!(decoded_session.clients.count_clients(), 2);
    let recovered_zoomed_client = decoded_session
        .clients
        .get_client_by_id(zoomed_client_id)
        .expect("the first client is carried");
    assert_eq!(recovered_zoomed_client.get_session_id(), session.session_id);
    assert_eq!(
        recovered_zoomed_client.get_attached_at(),
        SystemTime::UNIX_EPOCH
    );
    assert_eq!(
        recovered_zoomed_client.get_origin(),
        ClientOrigin::Local { is_same_user: true }
    );
    assert_eq!(recovered_zoomed_client.get_label(), "C-brave-otter");
    assert_eq!(recovered_zoomed_client.get_color_index(), 3);
    assert_eq!(
        recovered_zoomed_client.get_viewport_size(),
        Size {
            column_count: 100,
            row_count: 30
        }
    );
    assert_eq!(recovered_zoomed_client.get_active_tab_id(), first_tab_id);
    assert_eq!(recovered_zoomed_client.get_lock_mode(), LockMode::Locked);
    assert!(recovered_zoomed_client.is_mouse_selection_enabled());
    assert_eq!(
        recovered_zoomed_client.get_focused_pane_id(first_tab_id),
        Some(second_pane_id)
    );
    assert_eq!(
        recovered_zoomed_client.get_focused_pane_id(second_tab_id),
        Some(fourth_pane_id)
    );
    assert_eq!(
        recovered_zoomed_client.get_zoomed_pane_id(first_tab_id),
        Some(second_pane_id)
    );
    assert_eq!(
        recovered_zoomed_client.get_zoomed_pane_id(second_tab_id),
        None
    );
    assert_eq!(recovered_zoomed_client.get_scroll_offset(second_pane_id), 7);
    assert_eq!(recovered_zoomed_client.get_scroll_offset(third_pane_id), 0);
    assert_eq!(
        recovered_zoomed_client.get_selection(second_pane_id),
        Some(highlight_selection)
    );
    assert_eq!(recovered_zoomed_client.get_selection(first_pane_id), None);

    let recovered_tiled_client = decoded_session
        .clients
        .get_client_by_id(tiled_client_id)
        .expect("the second client is carried");
    assert_eq!(recovered_tiled_client.get_label(), "C-calm-heron");
    assert_eq!(recovered_tiled_client.get_color_index(), 5);
    assert_eq!(
        recovered_tiled_client.get_viewport_size(),
        Size {
            column_count: 80,
            row_count: 24
        }
    );
    assert_eq!(recovered_tiled_client.get_active_tab_id(), second_tab_id);
    assert_eq!(recovered_tiled_client.get_lock_mode(), LockMode::Normal);
    assert!(!recovered_tiled_client.is_mouse_selection_enabled());
    assert_eq!(
        recovered_tiled_client.get_focused_pane_id(first_tab_id),
        Some(first_pane_id)
    );
    assert_eq!(
        recovered_tiled_client.get_focused_pane_id(second_tab_id),
        None
    );
    assert_eq!(
        recovered_tiled_client.get_zoomed_pane_id(first_tab_id),
        None
    );
    assert_eq!(recovered_tiled_client.get_scroll_offset(third_pane_id), 3);
    assert_eq!(recovered_tiled_client.get_scroll_offset(second_pane_id), 0);
}

#[test]
fn attaching_a_client_to_a_stopping_session_registers_it_without_reviving_it() {
    // `ClientAttached` moves only a `Detaching` session to `Running`. A client
    // that attaches while the session is `Stopping` is still registered, and
    // the lifecycle stays `Stopping`.
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    session.request_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);

    let client_id = ClientId::new();
    let client = build_test_client(
        client_id,
        session.session_id,
        tab_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
    );
    let displaced_client = session.attach_client(client);

    assert_eq!(displaced_client.map(|client| client.get_client_id()), None);
    assert_eq!(session.clients.count_clients(), 1);
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(Client::get_client_id),
        Some(client_id)
    );
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);
}

#[test]
fn tab_cell_size_uses_the_oldest_measured_viewer_and_changes_on_detach() {
    let tab_id = TabId::new();
    let other_tab_id = TabId::new();
    let mut session = build_empty_session();
    let mut clients = [
        build_test_client(
            ClientId::new(),
            session.session_id,
            tab_id,
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
        ),
        build_test_client(
            ClientId::new(),
            session.session_id,
            tab_id,
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
        ),
        build_test_client(
            ClientId::new(),
            session.session_id,
            other_tab_id,
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
        ),
    ];
    clients.sort_by_key(Client::get_client_id);
    let first_client_id = clients[0].get_client_id();
    let second_client_id = clients[1].get_client_id();
    clients[0].update_active_tab_id(tab_id);
    clients[1].update_active_tab_id(tab_id);
    clients[2].update_active_tab_id(other_tab_id);
    clients[1].update_cell_size(PixelCellSize::from_pixel_dimensions(12, 24));
    clients[2].update_cell_size(PixelCellSize::from_pixel_dimensions(8, 16));
    for client in clients {
        session.clients.attach_client(client);
    }
    assert_eq!(
        session.get_tab_cell_size(tab_id),
        PixelCellSize::from_pixel_dimensions(12, 24)
    );
    session
        .clients
        .get_client_mut_by_id(first_client_id)
        .expect("client")
        .update_cell_size(PixelCellSize::from_pixel_dimensions(10, 20));
    assert_eq!(
        session.get_tab_cell_size(tab_id),
        PixelCellSize::from_pixel_dimensions(10, 20)
    );
    session.clients.detach_client(first_client_id);
    assert_eq!(
        session.get_tab_cell_size(tab_id),
        PixelCellSize::from_pixel_dimensions(12, 24)
    );
    session.clients.detach_client(second_client_id);
    assert_eq!(session.get_tab_cell_size(tab_id), None);
    assert_eq!(
        session.get_tab_cell_size(other_tab_id),
        PixelCellSize::from_pixel_dimensions(8, 16)
    );
}

#[test]
fn a_tab_takes_the_cell_size_of_a_client_that_paints_images_before_an_earlier_one_that_does_not() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let mut clients = [
        build_test_client(
            ClientId::new(),
            session.session_id,
            tab_id,
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
        ),
        build_test_client(
            ClientId::new(),
            session.session_id,
            tab_id,
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
        ),
    ];
    clients.sort_by_key(Client::get_client_id);
    let later_client_id = clients[1].get_client_id();
    clients[0].update_active_tab_id(tab_id);
    clients[1].update_active_tab_id(tab_id);
    clients[0].update_native_image_support(false);
    clients[0].update_cell_size(PixelCellSize::from_pixel_dimensions(9, 18));
    clients[1].update_cell_size(PixelCellSize::from_pixel_dimensions(10, 20));
    for client in clients {
        session.clients.attach_client(client);
    }
    assert_eq!(
        session.get_tab_cell_size(tab_id),
        PixelCellSize::from_pixel_dimensions(10, 20)
    );
    assert_eq!(
        session.get_floating_cell_size(),
        PixelCellSize::from_pixel_dimensions(10, 20)
    );

    session
        .clients
        .get_client_mut_by_id(later_client_id)
        .expect("client")
        .update_native_image_support(false);
    assert_eq!(
        session.get_tab_cell_size(tab_id),
        PixelCellSize::from_pixel_dimensions(9, 18)
    );
}

#[test]
fn floating_cell_size_uses_the_earliest_measured_client_whichever_tab_it_views() {
    let mut session = build_empty_session();
    let (db_tab_id, web_tab_id) = (TabId::new(), TabId::new());
    // carol attaches first and reports no cell size; alice views `db` with
    // 10x20 px cells; bob attaches last and views `web` with 8x16 px cells.
    let carol_client = Client::from_attachment(
        ClientId::new(),
        session.session_id,
        SystemTime::UNIX_EPOCH,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        web_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-carol".to_string(),
        0,
    );
    let mut alice_client = Client::from_attachment(
        ClientId::new(),
        session.session_id,
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1),
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        db_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-alice".to_string(),
        1,
    );
    alice_client.update_cell_size(PixelCellSize::from_pixel_dimensions(10, 20));
    let mut bob_client = Client::from_attachment(
        ClientId::new(),
        session.session_id,
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2),
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        web_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-bob".to_string(),
        2,
    );
    bob_client.update_cell_size(PixelCellSize::from_pixel_dimensions(8, 16));
    let alice_client_id = alice_client.get_client_id();
    let bob_client_id = bob_client.get_client_id();
    for client in [bob_client, carol_client, alice_client] {
        session.attach_client(client);
    }

    assert_eq!(
        session.get_floating_cell_size(),
        PixelCellSize::from_pixel_dimensions(10, 20)
    );
    session.detach_client(alice_client_id);
    assert_eq!(
        session.get_floating_cell_size(),
        PixelCellSize::from_pixel_dimensions(8, 16)
    );
    session.detach_client(bob_client_id);
    assert_eq!(session.get_floating_cell_size(), None);
}

#[test]
fn a_new_session_starts_empty() {
    let session_id = SessionId::new();
    let session = Session::from_identity_and_client_registry(
        session_id,
        "main".to_owned(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );

    assert_eq!(session.session_id, session_id);
    assert_eq!(session.session_name, "main");
    assert!(session.tabs.is_empty());
    assert_eq!(session.panes.count_pane_records(), 0);
    assert!(!session.clients.has_clients());
}

#[test]
fn a_new_tab_owns_its_layout_and_starts_unfocused() {
    let tab_id = TabId::new();
    let root_pane_id = PaneId::new();
    let tab = build_tab(tab_id, "code", 0, LayoutNode::Pane(root_pane_id));

    assert_eq!(tab.get_tab_id(), tab_id);
    assert_eq!(tab.get_tab_name(), "code");
    assert_eq!(tab.get_tab_index(), 0);
    // A fresh tab shows exactly its root pane, no focus yet. It carries no
    // layout mode of its own: whether a pane is zoomed belongs to a client's
    // view, not to the tab.
    assert_eq!(*tab.get_layout_tree(), LayoutNode::Pane(root_pane_id));
    assert!(tab.list_focus_mru().is_empty());
}

#[test]
fn update_tab_index_records_a_tab_bar_change_only_when_the_index_changes() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    let _ = session.take_view_changes();

    session.update_tab_index(tab_id, 0);
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());

    session.update_tab_index(tab_id, 3);
    assert_eq!(session.tabs[&tab_id].get_tab_index(), 3);
    assert_eq!(
        session.take_view_changes(),
        SessionViewChanges {
            is_tab_bar_changed: true,
            ..SessionViewChanges::default()
        }
    );
}

#[test]
fn record_focus_orders_newest_first() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let (oldest_pane_id, middle_pane_id, newest_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());

    tab.record_focus_mru(oldest_pane_id);
    tab.record_focus_mru(middle_pane_id);
    tab.record_focus_mru(newest_pane_id);

    assert_eq!(
        tab.list_focus_mru().to_vec(),
        vec![newest_pane_id, middle_pane_id, oldest_pane_id]
    );
}

#[test]
fn re_focusing_moves_to_front_without_duplicating() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());

    tab.record_focus_mru(first_pane_id);
    tab.record_focus_mru(second_pane_id);
    tab.record_focus_mru(first_pane_id);

    // The first pane returns to the front; it is not stored twice.
    assert_eq!(
        tab.list_focus_mru().to_vec(),
        vec![first_pane_id, second_pane_id]
    );
}

#[test]
fn focus_mru_is_capped_dropping_the_oldest() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let focus_history_entry_count = MAX_TAB_FOCUS_MRU_ENTRY_COUNT as usize;

    // Record one more distinct pane than the cap allows.
    let pane_ids: Vec<PaneId> = (0..=focus_history_entry_count)
        .map(|_| PaneId::new())
        .collect();
    for &pane_id in &pane_ids {
        tab.record_focus_mru(pane_id);
    }

    // Newest first, with the first-recorded pane evicted: every other pane keeps
    // its place in recording order.
    let surviving_newest_first_pane_ids: Vec<PaneId> =
        pane_ids[1..].iter().rev().copied().collect();
    assert_eq!(
        tab.list_focus_mru().to_vec(),
        surviving_newest_first_pane_ids
    );
}

#[test]
fn focus_mru_at_exactly_the_cap_evicts_nothing() {
    // The boundary just below the eviction case above: recording exactly
    // `MAX_TAB_FOCUS_MRU_ENTRY_COUNT` distinct panes keeps every one of them.
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let focus_history_entry_count = MAX_TAB_FOCUS_MRU_ENTRY_COUNT as usize;

    let pane_ids: Vec<PaneId> = (0..focus_history_entry_count)
        .map(|_| PaneId::new())
        .collect();
    for &pane_id in &pane_ids {
        tab.record_focus_mru(pane_id);
    }

    let newest_first_pane_ids: Vec<PaneId> = pane_ids.iter().rev().copied().collect();
    assert_eq!(tab.list_focus_mru().to_vec(), newest_first_pane_ids);
}

#[test]
fn re_recording_an_existing_pane_at_the_cap_moves_it_front_without_evicting() {
    // Re-recording an entry a full history already holds evicts nothing: the
    // duplicate is dropped before the length is checked.
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let focus_history_entry_count = MAX_TAB_FOCUS_MRU_ENTRY_COUNT as usize;
    let pane_ids: Vec<PaneId> = (0..focus_history_entry_count)
        .map(|_| PaneId::new())
        .collect();
    for &pane_id in &pane_ids {
        tab.record_focus_mru(pane_id);
    }
    // The re-recorded pane comes from the middle of the history. The back entry
    // is the one the cap evicts on its own.
    let middle_pane_id = pane_ids[focus_history_entry_count / 2];

    tab.record_focus_mru(middle_pane_id);

    // `middle_pane_id` moves to the front and every other pane keeps its order behind it.
    let mut expected_focus_history_pane_ids: Vec<PaneId> = pane_ids.iter().rev().copied().collect();
    expected_focus_history_pane_ids.retain(|&pane_id| pane_id != middle_pane_id);
    expected_focus_history_pane_ids.insert(0, middle_pane_id);
    assert_eq!(
        tab.list_focus_mru().to_vec(),
        expected_focus_history_pane_ids
    );
}

#[test]
fn recording_the_same_pane_twice_keeps_one_entry() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let pane_id = PaneId::new();

    tab.record_focus_mru(pane_id);
    tab.record_focus_mru(pane_id);

    assert_eq!(tab.list_focus_mru().to_vec(), vec![pane_id]);
}

#[test]
fn remove_focus_mru_drops_only_the_named_pane() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let (oldest_pane_id, middle_pane_id, newest_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    tab.record_focus_mru(oldest_pane_id);
    tab.record_focus_mru(middle_pane_id);
    tab.record_focus_mru(newest_pane_id); // newest first: [newest, middle, oldest]

    tab.remove_focus_mru(middle_pane_id);

    assert_eq!(
        tab.list_focus_mru().to_vec(),
        vec![newest_pane_id, oldest_pane_id]
    );
}

#[test]
fn remove_focus_mru_for_a_pane_never_recorded_is_a_noop() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let recorded_pane_id = PaneId::new();
    tab.record_focus_mru(recorded_pane_id);

    tab.remove_focus_mru(PaneId::new());

    assert_eq!(tab.list_focus_mru().to_vec(), vec![recorded_pane_id]);
}

#[test]
fn remove_focus_mru_on_an_empty_history_is_a_noop() {
    let mut tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));

    tab.remove_focus_mru(PaneId::new());

    assert!(tab.list_focus_mru().is_empty());
}

#[test]
fn the_starting_lock_is_taken_once() {
    let mut session = build_empty_session();
    session.should_start_locked = true;

    assert!(session.take_start_lock(), "the first read takes the lock");
    assert!(!session.take_start_lock(), "the second read finds none");
    assert!(!session.should_start_locked);
}

#[test]
fn a_session_seeded_without_the_lock_marker_has_no_starting_lock() {
    let mut session = build_empty_session();

    assert!(!session.take_start_lock());
}

#[test]
fn the_starting_lock_survives_a_serde_round_trip() {
    let mut session = build_empty_session();
    session.should_start_locked = true;

    let serialized_session_json = serde_json::to_string(&session).expect("serialize");
    let restored_session: Session =
        serde_json::from_str(&serialized_session_json).expect("deserialize");

    assert!(
        restored_session.should_start_locked,
        "a session server that restarts before any client attaches still locks the first one"
    );
}

#[test]
fn the_starting_lock_is_stored_as_a_plain_json_bool() {
    // Pins the stored shape: the member is named `should_start_locked` and holds a
    // JSON boolean.
    let mut session = build_empty_session();
    session.should_start_locked = true;

    let serialized_session = serde_json::to_value(&session).expect("serialize");

    assert_eq!(
        serialized_session["should_start_locked"],
        serde_json::Value::Bool(true)
    );
}

#[test]
fn the_starting_tab_is_taken_once() {
    let mut session = build_empty_session();
    let starting_tab_id = TabId::new();
    session.starting_tab_id = Some(starting_tab_id);

    assert_eq!(session.take_starting_tab_id(), Some(starting_tab_id));
    assert_eq!(session.take_starting_tab_id(), None);
    assert_eq!(session.starting_tab_id, None);
}

#[test]
fn a_session_seeded_without_a_profile_has_no_starting_tab() {
    let mut session = build_empty_session();

    assert_eq!(session.take_starting_tab_id(), None);
}

#[test]
fn the_starting_tab_survives_a_serde_round_trip() {
    let mut session = build_empty_session();
    let starting_tab_id = TabId::new();
    session.starting_tab_id = Some(starting_tab_id);

    let serialized_session = serde_json::to_value(&session).expect("serialize");
    let restored_session: Session =
        serde_json::from_value(serialized_session.clone()).expect("deserialize");

    assert_eq!(
        serialized_session["starting_tab_id"],
        serde_json::to_value(starting_tab_id).expect("serialize the tab id")
    );
    assert_eq!(restored_session.starting_tab_id, Some(starting_tab_id));
}

#[test]
fn a_tab_survives_a_serde_round_trip() {
    let root_pane_id = PaneId::new();
    let mut tab = build_tab(TabId::new(), "code", 2, LayoutNode::Pane(root_pane_id));
    tab.record_focus_mru(root_pane_id);

    let serialized_tab_json = serde_json::to_value(&tab).expect("serialize");
    let restored_tab: Tab =
        serde_json::from_value(serialized_tab_json.clone()).expect("deserialize");

    assert_eq!(
        serialized_tab_json["layout_tree"],
        serde_json::json!({"Pane": root_pane_id})
    );
    assert_eq!(serialized_tab_json.get("layout_area"), None);
    assert_eq!(serialized_tab_json.get("solved_tab_size"), None);
    assert_eq!(
        serde_json::to_value(&restored_tab).expect("serialize"),
        serialized_tab_json
    );
    assert_eq!(
        restored_tab.compute_layout_solve(TEST_TAB_SIZE, PaneSizing::default()),
        tab.compute_layout_solve(TEST_TAB_SIZE, PaneSizing::default())
    );
}

#[test]
fn a_tabs_name_is_stored_as_a_plain_json_string() {
    // Pins the stored shape: the member is named `tab_name` and holds a JSON
    // string, not a nested object.
    let tab = build_tab(TabId::new(), "code", 2, LayoutNode::Pane(PaneId::new()));

    let serialized_tab = serde_json::to_value(&tab).expect("serialize");

    assert_eq!(
        serialized_tab["tab_name"],
        serde_json::Value::String("code".to_owned())
    );
}

#[test]
fn a_fresh_session_is_starting() {
    let session = build_empty_session();

    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Starting);
}

#[test]
fn detaching_the_last_client_moves_the_session_to_detaching_and_keeps_its_tabs() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let pane_id = get_created_pane_id(&emitted_events);

    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    // Attaching to a running session leaves it running.
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Running);

    session.detach_client(client_id);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);
    // The tab and its pane stay alive.
    assert_eq!(
        session.tabs.keys().copied().collect::<Vec<TabId>>(),
        vec![tab_id]
    );
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(pane_id)
            .expect("the pane stays")
            .get_pane_id(),
        pane_id
    );
}

#[test]
fn re_attaching_resumes_a_detached_session() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);

    let detached_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    session.detach_client(detached_client_id);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);

    attach_viewer(&mut session, tab_id, 80, 24);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Running);
}

#[test]
fn detaching_one_of_several_clients_keeps_the_session_running() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);

    let first_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let second_client_id = attach_viewer(&mut session, tab_id, 80, 24);

    session.detach_client(first_client_id);
    // One client remains: the session is still running.
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Running);

    session.detach_client(second_client_id);
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Detaching);
}

#[test]
fn requesting_then_completing_a_stop_walks_to_stopped() {
    let mut session = build_empty_session();
    let _ = commit_test_tab(&mut session, "code".to_owned());

    session.request_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopping);

    session.complete_session_stop();
    assert_eq!(*session.get_lifecycle(), SessionLifecycle::Stopped);
}

/// A terminal pane record registered in `session`, returned by id. It is a
/// valid leaf of a tab's or a floating pane's layout tree.
fn register_terminal_pane(session: &mut Session) -> PaneId {
    let pane_id = PaneId::new();
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
        .expect("a fresh pane id is unique");
    pane_id
}

#[test]
fn a_freshly_built_session_is_consistent() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let pane_id = get_created_pane_id(&emitted_events);

    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached")
        .update_focused_pane(tab_id, pane_id);

    session
        .validate_session_consistency()
        .expect("a session built through the normal operations is consistent");
}

#[test]
fn a_layout_leaf_with_no_record_is_reported() {
    let mut session = build_empty_session();
    let ghost_pane_id = PaneId::new();
    let tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(ghost_pane_id));
    let tab_id = tab.get_tab_id();
    session.tabs.insert(tab_id, tab);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::PaneNotInRegistry {
            tab_id,
            pane_id: ghost_pane_id,
        }])
    );
}

#[test]
fn a_session_with_no_tabs_panes_or_clients_is_consistent() {
    assert_eq!(build_empty_session().validate_session_consistency(), Ok(()));
}

#[test]
fn a_record_in_no_layout_is_reported() {
    let mut session = build_empty_session();
    let orphan_pane_id = register_terminal_pane(&mut session);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::OrphanedPaneRecord {
            pane_id: orphan_pane_id,
        }])
    );
}

#[test]
fn a_pane_placed_in_two_tabs_is_reported() {
    let mut session = build_empty_session();
    let shared_pane_id = register_terminal_pane(&mut session);
    let first_tab = build_tab(TabId::new(), "a", 0, LayoutNode::Pane(shared_pane_id));
    let second_tab = build_tab(TabId::new(), "b", 1, LayoutNode::Pane(shared_pane_id));
    let (first_tab_id, second_tab_id) = (first_tab.get_tab_id(), second_tab.get_tab_id());
    session.tabs.insert(first_tab_id, first_tab);
    session.tabs.insert(second_tab_id, second_tab);

    // The tabs are listed in the order `Session::tabs` walks them: ascending id.
    let mut holding_tab_ids = vec![first_tab_id, second_tab_id];
    holding_tab_ids.sort();
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::PaneInMultipleLayouts {
            pane_id: shared_pane_id,
            tab_ids: holding_tab_ids,
        }])
    );
}

#[test]
fn a_tab_stored_under_the_wrong_key_is_reported() {
    let mut session = build_empty_session();
    let pane_id = register_terminal_pane(&mut session);
    let tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(pane_id));
    let tab_id = tab.get_tab_id();
    let wrong_tab_id = TabId::new();
    session.tabs.insert(wrong_tab_id, tab);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::TabKeyMismatch {
            stored_tab_id: wrong_tab_id,
            reported_tab_id: tab_id,
        }])
    );
}

#[test]
fn two_tabs_sharing_a_bar_index_are_reported() {
    let mut session = build_empty_session();
    let first_pane_id = register_terminal_pane(&mut session);
    let second_pane_id = register_terminal_pane(&mut session);
    let first_tab = build_tab(TabId::new(), "a", 0, LayoutNode::Pane(first_pane_id));
    let second_tab = build_tab(TabId::new(), "b", 0, LayoutNode::Pane(second_pane_id));
    session.tabs.insert(first_tab.get_tab_id(), first_tab);
    session.tabs.insert(second_tab.get_tab_id(), second_tab);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::DuplicateTabIndex {
            tab_index: 0
        }])
    );
}

#[test]
fn a_client_belonging_to_another_session_is_reported() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);

    let foreign_session_id = SessionId::new();
    let client = build_test_client(
        ClientId::new(),
        foreign_session_id,
        tab_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
    );
    let client_id = client.get_client_id();
    session.attach_client(client);

    // `found_session_id` names the offending client's session, not this
    // session's id.
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::ClientSessionMismatch {
            client_id,
            found_session_id: foreign_session_id,
        }])
    );
}

#[test]
fn a_client_active_tab_that_does_not_exist_is_reported() {
    let mut session = build_empty_session();
    let _ = commit_test_tab(&mut session, "code".to_owned());

    let phantom_tab_id = TabId::new();
    let client_id = attach_viewer(&mut session, phantom_tab_id, 80, 24);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::ActiveTabMissing {
            client_id,
            tab_id: phantom_tab_id,
        }])
    );
}

#[test]
fn every_client_with_a_missing_active_tab_is_reported() {
    // The client walk covers each attached client, not only the first one that
    // trips a check. Clients are reported in ascending id order, the order
    // `ClientRegistry` iterates.
    let mut session = build_empty_session();
    let _ = commit_test_tab(&mut session, "code".to_owned());

    let phantom_tab_id = TabId::new();
    let mut viewer_client_ids = [
        attach_viewer(&mut session, phantom_tab_id, 80, 24),
        attach_viewer(&mut session, phantom_tab_id, 80, 24),
    ];
    viewer_client_ids.sort();

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::ActiveTabMissing {
                client_id: viewer_client_ids[0],
                tab_id: phantom_tab_id,
            },
            SessionConsistencyError::ActiveTabMissing {
                client_id: viewer_client_ids[1],
                tab_id: phantom_tab_id,
            },
        ])
    );
}

#[test]
fn a_client_viewing_a_gone_tab_is_not_reported_once_the_session_has_no_tabs() {
    // Closing the last tab quits the session with no successor tab. Every
    // client's `active_tab_id` names the closed tab until the transport
    // disconnects it. That state is not a violation.
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);

    let _ = close_tab(&mut session, tab_id);

    assert!(session.tabs.is_empty());
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .expect("the client stays attached")
            .get_active_tab_id(),
        tab_id
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_client_focus_on_an_unknown_pane_is_reported() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);

    let ghost_pane_id = PaneId::new();
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached")
        .update_focused_pane(tab_id, ghost_pane_id);

    // The tab is real and the pane is not: the registry check and the layout
    // check both fire, in that order, and nothing else does.
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::FocusPaneNotInRegistry {
                client_id,
                tab_id,
                pane_id: ghost_pane_id,
            },
            SessionConsistencyError::FocusTargetMissing {
                client_id,
                tab_id,
                pane_id: ghost_pane_id,
            },
        ])
    );
}

#[test]
fn a_client_focus_in_a_missing_tab_is_reported() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let pane_id = get_created_pane_id(&emitted_events);

    let phantom_tab_id = TabId::new();
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    // Focus remembered under a tab that is not in the session, on a real pane.
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached")
        .update_focused_pane(phantom_tab_id, pane_id);

    // The pane is real: the registry-side focus check does not fire.
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FocusTabMissing {
            client_id,
            tab_id: phantom_tab_id,
        }])
    );
}

#[test]
fn a_focus_in_a_missing_tab_on_a_ghost_pane_reports_the_missing_record_and_the_missing_tab() {
    // Focus naming a pane with no record, remembered under a tab the session no
    // longer holds, trips the registry check and the tab check. The layout
    // check does not fire without a tab to look inside.
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let real_tab_id = get_created_tab_id(&emitted_events);

    let phantom_tab_id = TabId::new();
    let ghost_pane_id = PaneId::new();
    let client_id = attach_viewer(&mut session, real_tab_id, 80, 24);
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached")
        .update_focused_pane(phantom_tab_id, ghost_pane_id);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::FocusPaneNotInRegistry {
                client_id,
                tab_id: phantom_tab_id,
                pane_id: ghost_pane_id,
            },
            SessionConsistencyError::FocusTabMissing {
                client_id,
                tab_id: phantom_tab_id,
            },
        ])
    );
}

#[test]
fn a_client_focus_on_a_pane_outside_its_tab_is_reported() {
    let mut session = build_empty_session();
    let first_emitted_events = commit_test_tab(&mut session, "a".to_owned());
    let first_pane_id = get_created_pane_id(&first_emitted_events);
    let second_emitted_events = commit_test_tab(&mut session, "b".to_owned());
    let second_tab_id = get_created_tab_id(&second_emitted_events);

    let client_id = attach_viewer(&mut session, second_tab_id, 80, 24);
    // Focus recorded for the second tab but pointing at the first tab's pane:
    // a real pane that is not a leaf of the tab it is focused in.
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached")
        .update_focused_pane(second_tab_id, first_pane_id);

    // The pane exists in the registry: this is a target mismatch, not a
    // missing record.
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FocusTargetMissing {
            client_id,
            tab_id: second_tab_id,
            pane_id: first_pane_id,
        }])
    );
}

/// A zoom answers to the same rule as a focus: the pane it names must be a live
/// leaf of the tab it is zoomed in.
#[test]
fn a_client_zoom_on_a_pane_outside_its_tab_is_reported() {
    let mut session = build_empty_session();
    let first_emitted_events = commit_test_tab(&mut session, "a".to_owned());
    let first_pane_id = get_created_pane_id(&first_emitted_events);
    let second_emitted_events = commit_test_tab(&mut session, "b".to_owned());
    let second_tab_id = get_created_tab_id(&second_emitted_events);
    let second_pane_id = get_created_pane_id(&second_emitted_events);

    let client_id = attach_viewer(&mut session, second_tab_id, 80, 24);
    let client = session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached");
    // A legitimate focus in the second tab, but a zoom pointing at the first
    // tab's pane.
    client.update_focused_pane(second_tab_id, second_pane_id);
    client.zoom_pane(second_tab_id, first_pane_id);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::ZoomTargetMissing {
            client_id,
            tab_id: second_tab_id,
            pane_id: first_pane_id,
        }])
    );
}

/// Zoomed on the pane this client has focused, in the tab it is viewing, is a
/// consistent state and reports nothing.
#[test]
fn a_zoom_on_the_focused_pane_is_consistent() {
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "a".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let pane_id = get_created_pane_id(&emitted_events);

    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let client = session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached");
    client.update_focused_pane(tab_id, pane_id);
    client.zoom_pane(tab_id, pane_id);

    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_zoom_on_a_pane_with_no_record_is_reported() {
    // A zoom naming a pane the registry has never heard of is not a live leaf:
    // it is reported even though the tab it is keyed under is real. The
    // client's focus sits on the real pane: no focus check fires alongside.
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let pane_id = get_created_pane_id(&emitted_events);

    let ghost_pane_id = PaneId::new();
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let client = session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached");
    client.update_focused_pane(tab_id, pane_id);
    client.zoom_pane(tab_id, ghost_pane_id);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::ZoomTargetMissing {
            client_id,
            tab_id,
            pane_id: ghost_pane_id,
        }])
    );
}

#[test]
fn a_zoom_in_a_tab_that_is_gone_is_reported() {
    // A zoom entry left under a tab that has since closed points at a real pane
    // through a tab that is no longer in the session. The pane is not a live
    // leaf of that tab: `ZoomTargetMissing` names the gone tab.
    let mut session = build_empty_session();
    let emitted_events = commit_test_tab(&mut session, "code".to_owned());
    let tab_id = get_created_tab_id(&emitted_events);
    let pane_id = get_created_pane_id(&emitted_events);

    let phantom_tab_id = TabId::new();
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let client = session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client was just attached");
    client.update_focused_pane(tab_id, pane_id);
    client.zoom_pane(phantom_tab_id, pane_id);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::ZoomTargetMissing {
            client_id,
            tab_id: phantom_tab_id,
            pane_id,
        }])
    );
}

#[test]
fn a_pane_appearing_twice_in_one_tabs_tree_is_reported() {
    // The multi-layout check also catches a pane that is a leaf twice inside a
    // *single* tab's tree, not only one split across two tabs. Both entries name
    // the same tab id.
    let mut session = build_empty_session();
    let doubled_pane_id = register_terminal_pane(&mut session);
    let tab_id = TabId::new();
    let tab = build_tab(
        tab_id,
        "code",
        0,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(doubled_pane_id),
                LayoutNode::Pane(doubled_pane_id),
            ],
        )),
    );
    session.tabs.insert(tab_id, tab);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::PaneInMultipleLayouts {
            pane_id: doubled_pane_id,
            tab_ids: vec![tab_id, tab_id],
        }])
    );
}

#[test]
fn every_violation_is_collected_in_one_pass() {
    let mut session = build_empty_session();
    // A layout leaf with no record.
    let ghost_pane_id = PaneId::new();
    let tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(ghost_pane_id));
    let tab_id = tab.get_tab_id();
    session.tabs.insert(tab_id, tab);
    // A record that is a leaf nowhere.
    let orphan_pane_id = register_terminal_pane(&mut session);

    // Both faults surface from a single call.
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::PaneNotInRegistry {
                tab_id,
                pane_id: ghost_pane_id,
            },
            SessionConsistencyError::OrphanedPaneRecord {
                pane_id: orphan_pane_id,
            },
        ])
    );
}

#[test]
fn validate_reports_two_orphan_records_in_id_order() {
    // The registry walks in id order: two faults of one kind come out the same
    // way round.
    let mut session = build_empty_session();
    let first_registered_pane_id = register_terminal_pane(&mut session);
    let second_registered_pane_id = register_terminal_pane(&mut session);
    let (lower_pane_id, higher_pane_id) = if first_registered_pane_id < second_registered_pane_id {
        (first_registered_pane_id, second_registered_pane_id)
    } else {
        (second_registered_pane_id, first_registered_pane_id)
    };

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::OrphanedPaneRecord {
                pane_id: lower_pane_id,
            },
            SessionConsistencyError::OrphanedPaneRecord {
                pane_id: higher_pane_id,
            },
        ])
    );
}

#[test]
fn a_restored_focus_history_longer_than_the_cap_still_evicts() {
    // The length is compared in `usize`: a history of 65 536 entries is over
    // the cap and is cut back to it.
    let tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(PaneId::new()));
    let mut serialized_tab = serde_json::to_value(&tab).expect("a tab serializes");
    let oversized_focus_history: Vec<PaneId> = (0..65_536).map(|_| PaneId::new()).collect();
    serialized_tab["focus_mru"] =
        serde_json::to_value(&oversized_focus_history).expect("the history serializes");
    let mut restored_tab: Tab =
        serde_json::from_value(serialized_tab).expect("the tab deserializes");

    restored_tab.record_focus_mru(PaneId::new());

    assert_eq!(
        restored_tab.list_focus_mru().len(),
        usize::from(MAX_TAB_FOCUS_MRU_ENTRY_COUNT)
    );
}

/// The tab size the test tabs are solved at: `80x22`, the pane area of an
/// `80x24` viewport that reports none.
pub(crate) const TEST_TAB_SIZE: Size = Size {
    column_count: 80,
    row_count: 22,
};

/// A tab named `tab_name` at bar index `tab_index` holding `layout_tree`,
/// with no focus recorded, solved at [`TEST_TAB_SIZE`] with the default pane
/// sizing.
pub(crate) fn build_tab(
    tab_id: TabId,
    tab_name: &str,
    tab_index: usize,
    layout_tree: LayoutNode,
) -> Tab {
    Tab::from_layout_tree(tab_id, tab_name.to_owned(), tab_index, layout_tree)
}

/// A floating pane that holds `pane_id` alone, asking for the default size
/// and solved to `48x13`, its tree solved with the built-in pane sizing.
pub(crate) fn build_default_floating_pane(pane_id: PaneId) -> FloatingPane {
    FloatingPane::from_pane(
        pane_id,
        koshi_core::geometry::DEFAULT_FLOATING_PANE_SIZE,
        Size {
            column_count: 48,
            row_count: 13,
        },
        PaneSizing::default(),
    )
}

/// A floating pane that holds `pane_id` alone, asking for 40x10 cells and
/// solved to 40x10, its tree solved with the built-in pane sizing.
fn build_floating_pane(pane_id: PaneId) -> FloatingPane {
    FloatingPane::from_pane(
        pane_id,
        FloatingPaneSize {
            width: build_cells_dimension(40),
            height: build_cells_dimension(10),
        },
        Size {
            column_count: 40,
            row_count: 10,
        },
        PaneSizing::default(),
    )
}

/// A floating pane that holds `pane_ids` side by side, left to right, asking
/// for 40x10 cells and solved to 40x10, its tree solved with the built-in
/// pane sizing.
fn build_multi_pane_floating_pane(pane_ids: &[PaneId]) -> FloatingPane {
    let solved_size = Size {
        column_count: 40,
        row_count: 10,
    };
    FloatingPane {
        floating_pane_id: FloatingPaneId::new(),
        layout_area: LayoutArea::from_layout_tree(
            LayoutNode::Split(SplitNode::with_equal_weights(
                SplitDirection::Horizontal,
                pane_ids.iter().copied().map(LayoutNode::Pane).collect(),
            )),
            compute_floating_layout_size(solved_size),
            PaneSizing::default(),
        ),
        desired_size: FloatingPaneSize {
            width: build_cells_dimension(40),
            height: build_cells_dimension(10),
        },
        solved_size,
    }
}

/// The floating set that holds one [`build_floating_pane`] per pane of
/// `pane_ids`, in that order.
fn build_floating_set_holding(pane_ids: &[PaneId]) -> FloatingSet {
    let mut floating_set = FloatingSet::default();
    for &pane_id in pane_ids {
        floating_set
            .add_floating_pane(build_floating_pane(pane_id))
            .expect("the floating set has room");
    }
    floating_set
}

/// A terminal pane registered in `session` and added, alone, as its newest
/// floating pane ([`build_floating_pane`]). Returns the pane id and the
/// floating pane id.
fn register_floating_pane(session: &mut Session) -> (PaneId, FloatingPaneId) {
    let pane_id = register_terminal_pane(session);
    let floating_pane = build_floating_pane(pane_id);
    let floating_pane_id = floating_pane.get_floating_pane_id();
    session
        .add_floating_pane(floating_pane, &[])
        .expect("the floating set has room for a fresh pane");
    (pane_id, floating_pane_id)
}

/// The view at the default placement, minimized when `is_minimized`, whose
/// focus history is `[input_pane_id]` and whose zoom is `None`.
fn build_default_floating_pane_view(is_minimized: bool, input_pane_id: PaneId) -> FloatingPaneView {
    FloatingPaneView {
        position: FloatingPanePosition::Default,
        is_minimized,
        focus_history: vec![input_pane_id],
        zoomed_pane_id: None,
    }
}

/// The attached client `client_id` of `session`, for in-place edits.
fn get_attached_client_mut(session: &mut Session, client_id: ClientId) -> &mut Client {
    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("the client is attached")
}

/// Re-decode the attached client `client_id` of `session` from its JSON, with
/// each `(field_name, field_json)` pair replacing that field.
fn replace_client_fields(
    session: &mut Session,
    client_id: ClientId,
    replaced_fields: &[(&str, serde_json::Value)],
) {
    let client = session
        .clients
        .detach_client(client_id)
        .expect("the client is attached");
    let mut client_json = serde_json::to_value(&client).expect("the client encodes");
    for (field_name, field_json) in replaced_fields {
        client_json[*field_name] = field_json.clone();
    }
    session
        .clients
        .attach_client(serde_json::from_value(client_json).expect("the client decodes"));
}

#[test]
fn add_floating_pane_appends_floating_panes_in_the_order_they_were_created() {
    let mut floating_set = FloatingSet::default();
    let floating_panes = [PaneId::new(), PaneId::new(), PaneId::new()].map(build_floating_pane);

    for floating_pane in &floating_panes {
        assert_eq!(
            floating_set.add_floating_pane(floating_pane.clone()),
            Ok(floating_pane)
        );
    }

    assert_eq!(floating_set.list_floating_panes(), floating_panes);
}

#[test]
fn a_floating_pane_solves_its_tree_over_its_outer_size_less_the_titlebar_strip() {
    let pane_id = PaneId::new();

    let floating_pane = build_floating_pane(pane_id);

    assert_eq!(floating_pane.list_pane_ids(), [pane_id]);
    assert_eq!(
        floating_pane.layout_area.solved_size,
        Size {
            column_count: 40,
            row_count: 9,
        }
    );
    assert_eq!(
        floating_pane.layout_area.layout_solve,
        floating_pane
            .layout_area
            .compute_layout_solve(PaneSizing::default())
    );
    assert_eq!(
        compute_floating_layout_size(Size {
            column_count: 4,
            row_count: 0,
        }),
        Size {
            column_count: 4,
            row_count: 0,
        }
    );
}

#[test]
fn has_pane_finds_every_pane_of_every_floating_pane_and_no_other_pane() {
    let (first_pane_id, second_pane_id, third_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut floating_set = build_floating_set_holding(&[first_pane_id]);
    assert!(!floating_set.has_pane(second_pane_id));

    floating_set
        .add_floating_pane(build_multi_pane_floating_pane(&[
            second_pane_id,
            third_pane_id,
        ]))
        .expect("the floating set has room");

    for pane_id in [first_pane_id, second_pane_id, third_pane_id] {
        assert!(floating_set.has_pane(pane_id));
    }
    assert!(!floating_set.has_pane(PaneId::new()));
    assert_eq!(
        floating_set.list_pane_ids(),
        [first_pane_id, second_pane_id, third_pane_id]
    );
}

#[test]
fn find_floating_pane_by_pane_id_returns_the_floating_pane_holding_it_with_its_cascade_index() {
    let (first_pane_id, second_pane_id, third_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let mut floating_set = build_floating_set_holding(&[first_pane_id]);
    floating_set
        .add_floating_pane(build_multi_pane_floating_pane(&[
            second_pane_id,
            third_pane_id,
        ]))
        .expect("the floating set has room");

    for (pane_id, expected_floating_pane) in [
        (first_pane_id, Some((0, vec![first_pane_id]))),
        (
            second_pane_id,
            Some((1, vec![second_pane_id, third_pane_id])),
        ),
        (
            third_pane_id,
            Some((1, vec![second_pane_id, third_pane_id])),
        ),
        (PaneId::new(), None),
    ] {
        assert_eq!(
            floating_set.find_floating_pane_by_pane_id(pane_id).map(
                |(cascade_index, floating_pane)| (cascade_index, floating_pane.list_pane_ids())
            ),
            expected_floating_pane
        );
    }
}

#[test]
fn find_floating_pane_by_id_returns_the_floating_pane_with_its_cascade_index() {
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let floating_set = build_floating_set_holding(&[first_pane_id, second_pane_id]);
    let floating_pane_ids: Vec<FloatingPaneId> = floating_set
        .list_floating_panes()
        .iter()
        .map(FloatingPane::get_floating_pane_id)
        .collect();

    for (floating_pane_id, expected_floating_pane) in [
        (floating_pane_ids[0], Some((0, vec![first_pane_id]))),
        (floating_pane_ids[1], Some((1, vec![second_pane_id]))),
        (FloatingPaneId::new(), None),
    ] {
        assert_eq!(
            floating_set.find_floating_pane_by_id(floating_pane_id).map(
                |(cascade_index, floating_pane)| (cascade_index, floating_pane.list_pane_ids())
            ),
            expected_floating_pane
        );
    }
}

#[test]
fn add_floating_pane_refuses_a_floating_pane_holding_a_pane_the_set_already_holds() {
    let (held_pane_id, new_pane_id) = (PaneId::new(), PaneId::new());
    let mut floating_set = build_floating_set_holding(&[held_pane_id]);
    let held_floating_panes = floating_set.list_floating_panes().to_vec();

    assert_eq!(
        floating_set
            .add_floating_pane(build_multi_pane_floating_pane(
                &[new_pane_id, held_pane_id,]
            )),
        Err(FloatingSetError::DuplicatePane {
            pane_id: held_pane_id
        })
    );
    assert_eq!(floating_set.list_floating_panes(), held_floating_panes);
}

#[test]
fn add_floating_pane_refuses_the_thirteenth_floating_pane() {
    let pane_ids: Vec<PaneId> = (0..MAX_FLOATING_PANES_PER_SESSION)
        .map(|_| PaneId::new())
        .collect();
    let mut floating_set = FloatingSet::default();
    for &pane_id in &pane_ids {
        assert!(!floating_set.is_full());
        floating_set
            .add_floating_pane(build_floating_pane(pane_id))
            .expect("the floating set has room");
    }

    assert_eq!(MAX_FLOATING_PANES_PER_SESSION, 12);
    assert!(floating_set.is_full());
    assert_eq!(
        floating_set.add_floating_pane(build_floating_pane(PaneId::new())),
        Err(FloatingSetError::TooManyPanes)
    );
    assert_eq!(
        floating_set.add_floating_pane(build_floating_pane(pane_ids[0])),
        Err(FloatingSetError::DuplicatePane {
            pane_id: pane_ids[0]
        })
    );
    assert_eq!(floating_set.list_pane_ids(), pane_ids);
}

#[test]
fn a_floating_set_survives_a_serde_round_trip_and_its_tree_solves_come_back_on_a_solve() {
    let mut floating_set = FloatingSet::default();
    let (cell_sized_pane_id, percent_sized_pane_id) = (PaneId::new(), PaneId::new());
    let cell_sized_floating_pane_id = floating_set
        .add_floating_pane(build_floating_pane(cell_sized_pane_id))
        .expect("the floating set is empty")
        .get_floating_pane_id();
    let percent_sized_floating_pane_id = floating_set
        .add_floating_pane(FloatingPane::from_pane(
            percent_sized_pane_id,
            FloatingPaneSize {
                width: build_percent_dimension(60),
                height: build_percent_dimension(100),
            },
            Size {
                column_count: 4,
                row_count: 5,
            },
            PaneSizing::default(),
        ))
        .expect("the floating set has room")
        .get_floating_pane_id();

    let floating_set_json = serde_json::to_value(&floating_set).expect("the set encodes");

    assert_eq!(
        floating_set_json,
        serde_json::json!({"floating_panes": [
            {
                "floating_pane_id": cell_sized_floating_pane_id,
                "layout_area": {
                    "layout": {"Pane": cell_sized_pane_id},
                    "solved_size": {"column_count": 40, "row_count": 9}
                },
                "desired_size": {"width": {"Cells": 40}, "height": {"Cells": 10}},
                "solved_size": {"column_count": 40, "row_count": 10}
            },
            {
                "floating_pane_id": percent_sized_floating_pane_id,
                "layout_area": {
                    "layout": {"Pane": percent_sized_pane_id},
                    "solved_size": {"column_count": 4, "row_count": 4}
                },
                "desired_size": {"width": {"Percent": 60}, "height": {"Percent": 100}},
                "solved_size": {"column_count": 4, "row_count": 5}
            }
        ]})
    );
    let mut decoded_floating_set =
        serde_json::from_value::<FloatingSet>(floating_set_json.clone()).expect("the set decodes");
    assert_eq!(
        serde_json::to_value(&decoded_floating_set).expect("the decoded set encodes"),
        floating_set_json
    );

    for floating_pane in &mut decoded_floating_set.floating_panes {
        let _ = floating_pane
            .layout_area
            .update_layout_solve(PaneSizing::default());
    }

    assert_eq!(decoded_floating_set, floating_set);
}

/// `cell_count` cells on one axis.
fn build_cells_dimension(cell_count: u16) -> FloatingPaneDimension {
    FloatingPaneDimension::Cells(NonZeroU16::new(cell_count).expect("a nonzero cell count"))
}

/// `percent` percent of one axis.
fn build_percent_dimension(percent: u8) -> FloatingPaneDimension {
    FloatingPaneDimension::Percent(AxisPercent::try_from(percent).expect("a percent from 1 to 100"))
}

/// A floating set holding one floating pane with a fresh pane per
/// `(width, height)` pair, in that order, each last solved to `4x5`.
fn build_floating_set_asking_for(
    desired_dimensions: &[(FloatingPaneDimension, FloatingPaneDimension)],
) -> FloatingSet {
    let mut floating_set = FloatingSet::default();
    for &(width, height) in desired_dimensions {
        floating_set
            .add_floating_pane(FloatingPane::from_pane(
                PaneId::new(),
                FloatingPaneSize { width, height },
                Size {
                    column_count: 4,
                    row_count: 5,
                },
                PaneSizing::default(),
            ))
            .expect("the floating set has room");
    }
    floating_set
}

/// The solved size of every floating pane of `floating_set`, in the order the
/// floating panes were created.
fn list_solved_sizes(floating_set: &FloatingSet) -> Vec<Size> {
    floating_set
        .list_floating_panes()
        .iter()
        .map(FloatingPane::get_solved_size)
        .collect()
}

/// Each floating pane of `floating_set` with the solve its tree holds, in the
/// order the floating panes were created.
fn list_held_layout_solves(floating_set: &FloatingSet) -> Vec<(FloatingPaneId, LayoutSolve)> {
    floating_set
        .list_floating_panes()
        .iter()
        .map(|floating_pane| {
            (
                floating_pane.floating_pane_id,
                floating_pane.layout_area.layout_solve.clone(),
            )
        })
        .collect()
}

#[test]
fn update_floating_pane_sizes_resolves_a_percent_against_the_shared_viewport_rounding_down() {
    let mut floating_set = build_floating_set_asking_for(&[(
        build_percent_dimension(60),
        build_percent_dimension(60),
    )]);

    let held_layout_solves = list_held_layout_solves(&floating_set);

    assert_eq!(
        floating_set.update_floating_pane_sizes(
            |_| Some(Size {
                column_count: 80,
                row_count: 22,
            }),
            PaneSizing {
                minimum_size: Size {
                    column_count: 2,
                    row_count: 1,
                },
                ..PaneSizing::default()
            }
        ),
        held_layout_solves
    );

    assert_eq!(
        list_solved_sizes(&floating_set),
        [Size {
            column_count: 48,
            row_count: 13,
        }]
    );
}

#[test]
fn update_floating_pane_sizes_solves_each_changed_tree_over_its_new_size_less_the_strip() {
    let mut floating_set = build_floating_set_asking_for(&[
        (build_percent_dimension(60), build_percent_dimension(60)),
        (build_cells_dimension(4), build_cells_dimension(5)),
    ]);
    let shared_floating_viewport = Size {
        column_count: 80,
        row_count: 22,
    };
    let pane_minimum_size = Size {
        column_count: 2,
        row_count: 1,
    };

    // The second floating pane asks for the 4x5 it holds already, so only the
    // first one's size changes.
    let held_layout_solves = list_held_layout_solves(&floating_set);

    assert_eq!(
        floating_set.update_floating_pane_sizes(
            |_| Some(shared_floating_viewport),
            PaneSizing {
                minimum_size: pane_minimum_size,
                ..PaneSizing::default()
            }
        ),
        vec![held_layout_solves[0].clone()]
    );

    let layout_sizes: Vec<Size> = floating_set
        .list_floating_panes()
        .iter()
        .map(|floating_pane| floating_pane.layout_area.solved_size)
        .collect();
    assert_eq!(
        layout_sizes,
        [
            Size {
                column_count: 48,
                row_count: 12,
            },
            Size {
                column_count: 4,
                row_count: 4,
            },
        ]
    );
    for floating_pane in floating_set.list_floating_panes() {
        assert_eq!(
            floating_pane.layout_area.layout_solve,
            floating_pane
                .layout_area
                .compute_layout_solve(PaneSizing::default())
        );
    }
    assert_eq!(
        floating_set.update_floating_pane_sizes(
            |_| Some(shared_floating_viewport),
            PaneSizing {
                minimum_size: pane_minimum_size,
                ..PaneSizing::default()
            }
        ),
        vec![]
    );
}

#[test]
fn update_floating_pane_sizes_raises_each_floating_pane_to_the_minimum_and_cuts_it_to_the_cap() {
    let mut floating_set = build_floating_set_asking_for(&[
        (build_cells_dimension(200), build_cells_dimension(50)),
        (build_cells_dimension(10), build_cells_dimension(3)),
        (build_percent_dimension(1), build_percent_dimension(100)),
    ]);

    // `pane { min-cols 20 min-rows 6 }`: one pane box needs 22x8, and the
    // strip row makes the floating minimum 22x9. The 80x22 viewport caps a
    // floating pane at 72x19.
    let held_layout_solves = list_held_layout_solves(&floating_set);

    assert_eq!(
        floating_set.update_floating_pane_sizes(
            |_| Some(Size {
                column_count: 80,
                row_count: 22,
            }),
            PaneSizing {
                minimum_size: Size {
                    column_count: 20,
                    row_count: 6,
                },
                ..PaneSizing::default()
            }
        ),
        held_layout_solves
    );

    assert_eq!(
        list_solved_sizes(&floating_set),
        [
            Size {
                column_count: 72,
                row_count: 19,
            },
            Size {
                column_count: 22,
                row_count: 9,
            },
            Size {
                column_count: 22,
                row_count: 19,
            },
        ]
    );
}

#[test]
fn update_floating_pane_sizes_shrinks_a_floating_pane_below_the_floating_minimum_to_the_cap() {
    let mut floating_set = build_floating_set_asking_for(&[
        (build_percent_dimension(60), build_percent_dimension(60)),
        (build_cells_dimension(30), build_cells_dimension(12)),
    ]);
    let pane_minimum_size = Size {
        column_count: 20,
        row_count: 6,
    };

    // A 25x11 viewport caps a floating pane at 22x9, the floating minimum.
    floating_set.update_floating_pane_sizes(
        |_| {
            Some(Size {
                column_count: 25,
                row_count: 11,
            })
        },
        PaneSizing {
            minimum_size: pane_minimum_size,
            ..PaneSizing::default()
        },
    );
    let floating_pane_minimum = Size {
        column_count: 22,
        row_count: 9,
    };
    assert_eq!(
        list_solved_sizes(&floating_set),
        [floating_pane_minimum, floating_pane_minimum]
    );

    // A 24-column viewport caps a floating pane at 21 columns, one short of
    // the 22-column floating minimum: each floating pane takes the 21 columns.
    floating_set.update_floating_pane_sizes(
        |_| {
            Some(Size {
                column_count: 24,
                row_count: 30,
            })
        },
        PaneSizing {
            minimum_size: pane_minimum_size,
            ..PaneSizing::default()
        },
    );
    assert_eq!(
        list_solved_sizes(&floating_set),
        [
            Size {
                column_count: 21,
                row_count: 18,
            },
            Size {
                column_count: 21,
                row_count: 12,
            },
        ]
    );

    // A 9-row viewport caps a floating pane at 8 rows, one short of the
    // 9-row floating minimum: each floating pane takes the 8 rows.
    floating_set.update_floating_pane_sizes(
        |_| {
            Some(Size {
                column_count: 34,
                row_count: 9,
            })
        },
        PaneSizing {
            minimum_size: pane_minimum_size,
            ..PaneSizing::default()
        },
    );
    assert_eq!(
        list_solved_sizes(&floating_set),
        [
            Size {
                column_count: 22,
                row_count: 8,
            },
            Size {
                column_count: 30,
                row_count: 8,
            },
        ]
    );
}

#[test]
fn update_floating_pane_sizes_restores_the_desired_size_after_a_shrink_and_a_regrow() {
    let desired_size = FloatingPaneSize {
        width: build_percent_dimension(60),
        height: build_percent_dimension(60),
    };
    let mut floating_set =
        build_floating_set_asking_for(&[(desired_size.width, desired_size.height)]);
    let roomy_viewport = Size {
        column_count: 80,
        row_count: 22,
    };
    let pane_minimum_size = Size {
        column_count: 20,
        row_count: 6,
    };
    let solved_on_roomy_viewport = Size {
        column_count: 48,
        row_count: 13,
    };

    floating_set.update_floating_pane_sizes(
        |_| Some(roomy_viewport),
        PaneSizing {
            minimum_size: pane_minimum_size,
            ..PaneSizing::default()
        },
    );
    assert_eq!(list_solved_sizes(&floating_set), [solved_on_roomy_viewport]);
    floating_set.update_floating_pane_sizes(
        |_| {
            Some(Size {
                column_count: 24,
                row_count: 30,
            })
        },
        PaneSizing {
            minimum_size: pane_minimum_size,
            ..PaneSizing::default()
        },
    );
    assert_eq!(
        list_solved_sizes(&floating_set),
        [Size {
            column_count: 21,
            row_count: 18,
        }]
    );
    floating_set.update_floating_pane_sizes(
        |_| Some(roomy_viewport),
        PaneSizing {
            minimum_size: pane_minimum_size,
            ..PaneSizing::default()
        },
    );

    assert_eq!(list_solved_sizes(&floating_set), [solved_on_roomy_viewport]);
    assert_eq!(
        floating_set.list_floating_panes()[0].get_desired_size(),
        desired_size
    );
}

#[test]
fn update_floating_pane_sizes_cuts_a_floating_minimum_past_u16_max_to_the_cap() {
    let mut floating_set = build_floating_set_asking_for(&[
        (build_cells_dimension(40), build_cells_dimension(10)),
        (build_percent_dimension(100), build_percent_dimension(100)),
    ]);

    // 65534 content columns plus 2 border columns stop at 65535 columns. The
    // 65535x22 viewport caps a floating pane at 58981x19.
    floating_set.update_floating_pane_sizes(
        |_| {
            Some(Size {
                column_count: u16::MAX,
                row_count: 22,
            })
        },
        PaneSizing {
            minimum_size: Size {
                column_count: u16::MAX - 1,
                row_count: 6,
            },
            ..PaneSizing::default()
        },
    );

    assert_eq!(
        list_solved_sizes(&floating_set),
        [
            Size {
                column_count: 58981,
                row_count: 10,
            },
            Size {
                column_count: 58981,
                row_count: 19,
            },
        ]
    );
}

#[test]
fn update_floating_pane_desired_size_changes_only_that_floating_pane_and_refuses_an_unknown_id() {
    let mut floating_set = build_floating_set_holding(&[PaneId::new(), PaneId::new()]);
    let held_floating_panes = floating_set.list_floating_panes().to_vec();
    let resized_desired_size = build_cells_size(43, 10);

    assert!(floating_set.update_floating_pane_desired_size(
        held_floating_panes[1].get_floating_pane_id(),
        resized_desired_size
    ));

    assert_eq!(
        floating_set.list_floating_panes()[0],
        held_floating_panes[0]
    );
    assert_eq!(
        floating_set.list_floating_panes()[1].get_desired_size(),
        resized_desired_size
    );
    assert!(!floating_set
        .update_floating_pane_desired_size(FloatingPaneId::new(), build_cells_size(7, 7)));
}

#[test]
fn remove_floating_pane_keeps_the_order_of_the_rest_and_clears_every_client_view() {
    let mut session = build_empty_session();
    let (removed_pane_id, removed_floating_pane_id) = register_floating_pane(&mut session);
    let (middle_pane_id, middle_floating_pane_id) = register_floating_pane(&mut session);
    let (last_pane_id, last_floating_pane_id) = register_floating_pane(&mut session);
    let held_floating_panes = session.floating_set.list_floating_panes().to_vec();
    let tab_id = TabId::new();
    let focusing_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let pinning_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let focusing_client = get_attached_client_mut(&mut session, focusing_client_id);
    assert!(focusing_client.focus_floating_pane(middle_floating_pane_id));
    assert!(focusing_client.focus_floating_pane(removed_floating_pane_id));
    let pinning_client = get_attached_client_mut(&mut session, pinning_client_id);
    assert!(pinning_client.focus_floating_pane(removed_floating_pane_id));
    pinning_client.pin_floating_pane(removed_floating_pane_id, Point { column: 3, row: 4 });

    assert_eq!(
        session.remove_floating_pane(removed_floating_pane_id),
        Some(held_floating_panes[0].clone())
    );

    assert_eq!(
        session.floating_set.list_floating_panes(),
        &held_floating_panes[1..]
    );
    let focusing_client = get_attached_client_mut(&mut session, focusing_client_id);
    assert_eq!(
        focusing_client.list_shown_floating_pane_ids(),
        [middle_floating_pane_id]
    );
    assert_eq!(
        focusing_client.get_focused_floating_pane_id(),
        Some(middle_floating_pane_id)
    );
    let pinning_client = get_attached_client_mut(&mut session, pinning_client_id);
    assert_eq!(
        pinning_client.list_shown_floating_pane_ids(),
        Vec::<FloatingPaneId>::new()
    );
    assert_eq!(pinning_client.get_focused_floating_pane_id(), None);
    assert_eq!(
        pinning_client.list_floating_pane_views(),
        HashMap::from([
            (
                middle_floating_pane_id,
                build_default_floating_pane_view(true, middle_pane_id),
            ),
            (
                last_floating_pane_id,
                build_default_floating_pane_view(true, last_pane_id),
            ),
        ])
    );
    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::OrphanedPaneRecord {
            pane_id: removed_pane_id
        }])
    );
}

#[test]
fn remove_floating_pane_of_an_id_the_set_does_not_hold_changes_nothing() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let held_floating_panes = session.floating_set.list_floating_panes().to_vec();
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    assert!(get_attached_client_mut(&mut session, client_id).focus_floating_pane(floating_pane_id));

    assert_eq!(session.remove_floating_pane(FloatingPaneId::new()), None);

    assert_eq!(
        session.floating_set.list_floating_panes(),
        held_floating_panes
    );
    let client = get_attached_client_mut(&mut session, client_id);
    assert_eq!(client.list_shown_floating_pane_ids(), [floating_pane_id]);
    assert_eq!(
        client.get_focused_floating_pane_id(),
        Some(floating_pane_id)
    );
}

#[test]
fn add_floating_pane_gives_each_listed_client_its_position_and_every_other_the_default() {
    let mut session = build_empty_session();
    let tab_id = TabId::new();
    let acting_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let following_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let other_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let pane_id = register_terminal_pane(&mut session);
    let floating_pane = build_floating_pane(pane_id);
    let floating_pane_id = floating_pane.get_floating_pane_id();
    let acting_position = FloatingPanePosition::Moved(Point { column: 7, row: 3 });
    let following_position = FloatingPanePosition::Moved(Point { column: 40, row: 1 });

    assert_eq!(
        session.add_floating_pane(
            floating_pane.clone(),
            &[
                (acting_client_id, acting_position),
                (following_client_id, following_position),
            ]
        ),
        Ok(())
    );

    assert_eq!(
        session.floating_set.list_floating_panes(),
        std::slice::from_ref(&floating_pane)
    );
    for (client_id, expected_position) in [
        (acting_client_id, acting_position),
        (following_client_id, following_position),
        (other_client_id, FloatingPanePosition::Default),
    ] {
        let client = get_attached_client_mut(&mut session, client_id);
        assert_eq!(
            client.get_floating_pane_view(floating_pane_id),
            Some(&FloatingPaneView {
                position: expected_position,
                is_minimized: true,
                focus_history: vec![pane_id],
                zoomed_pane_id: None,
            })
        );
        assert_eq!(
            client.list_shown_floating_pane_ids(),
            Vec::<FloatingPaneId>::new()
        );
    }
    assert_eq!(
        session.add_floating_pane(build_floating_pane(pane_id), &[]),
        Err(FloatingSetError::DuplicatePane { pane_id })
    );
    assert_eq!(session.floating_set.list_floating_panes(), [floating_pane]);
}

#[test]
fn attach_client_gives_the_attaching_client_a_minimized_view_of_every_floating_pane() {
    let mut session = build_empty_session();
    let (first_pane_id, first_floating_pane_id) = register_floating_pane(&mut session);
    let (second_pane_id, third_pane_id) = (
        register_terminal_pane(&mut session),
        register_terminal_pane(&mut session),
    );
    let multi_pane_floating_pane = FloatingPane {
        layout_area: LayoutArea::from_layout_tree(
            LayoutNode::Split(SplitNode::with_equal_weights(
                SplitDirection::Horizontal,
                vec![
                    LayoutNode::Pane(second_pane_id),
                    LayoutNode::Pane(third_pane_id),
                ],
            )),
            compute_floating_layout_size(Size {
                column_count: 40,
                row_count: 10,
            }),
            PaneSizing::default(),
        ),
        ..build_floating_pane(second_pane_id)
    };
    let second_floating_pane_id = multi_pane_floating_pane.get_floating_pane_id();
    session
        .add_floating_pane(multi_pane_floating_pane, &[])
        .expect("the floating set has room");

    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);

    let client = get_attached_client_mut(&mut session, client_id);
    assert_eq!(
        client.list_floating_pane_views(),
        HashMap::from([
            (
                first_floating_pane_id,
                build_default_floating_pane_view(true, first_pane_id),
            ),
            (
                second_floating_pane_id,
                build_default_floating_pane_view(true, second_pane_id),
            ),
        ])
    );
    assert_eq!(
        client.list_shown_floating_pane_ids(),
        Vec::<FloatingPaneId>::new()
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_floating_pane_with_no_layout_leaf_is_consistent() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(floating_pane_id));
    assert!(client.set_floating_pane_position(floating_pane_id, Point { column: 2, row: 1 }));

    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_floating_pane_pane_with_no_registry_record_is_reported() {
    let mut session = build_empty_session();
    let ghost_pane_id = PaneId::new();
    session
        .floating_set
        .add_floating_pane(build_floating_pane(ghost_pane_id))
        .expect("the floating set is empty");

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingPaneNotInRegistry {
            pane_id: ghost_pane_id
        }])
    );
}

/// Replace the floating set of `session` with the one `floating_panes_json`
/// encodes.
fn replace_floating_panes_json(session: &mut Session, floating_panes_json: Vec<serde_json::Value>) {
    session.floating_set =
        serde_json::from_value(serde_json::json!({ "floating_panes": floating_panes_json }))
            .expect("a saved floating set decodes");
    let pane_sizing = session.get_pane_sizing();
    for floating_pane in &mut session.floating_set.floating_panes {
        let _ = floating_pane.layout_area.update_layout_solve(pane_sizing);
    }
}

#[test]
fn a_pane_held_by_two_floating_panes_is_reported_with_both_floating_pane_ids() {
    let mut session = build_empty_session();
    let repeated_pane_id = register_terminal_pane(&mut session);
    let (first_floating_pane, second_floating_pane) = (
        build_floating_pane(repeated_pane_id),
        build_floating_pane(repeated_pane_id),
    );
    let floating_pane_ids = vec![
        first_floating_pane.get_floating_pane_id(),
        second_floating_pane.get_floating_pane_id(),
    ];
    replace_floating_panes_json(
        &mut session,
        vec![
            serde_json::to_value(first_floating_pane).expect("the floating pane encodes"),
            serde_json::to_value(second_floating_pane).expect("the floating pane encodes"),
        ],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::PaneInMultipleFloatingPanes {
            pane_id: repeated_pane_id,
            floating_pane_ids,
        }])
    );
}

#[test]
fn two_floating_panes_with_one_id_are_reported() {
    let mut session = build_empty_session();
    let first_floating_pane = build_floating_pane(register_terminal_pane(&mut session));
    let floating_pane_id = first_floating_pane.get_floating_pane_id();
    let mut second_floating_pane_json =
        serde_json::to_value(build_floating_pane(register_terminal_pane(&mut session)))
            .expect("the floating pane encodes");
    second_floating_pane_json["floating_pane_id"] = serde_json::json!(floating_pane_id);
    replace_floating_panes_json(
        &mut session,
        vec![
            serde_json::to_value(first_floating_pane).expect("the floating pane encodes"),
            second_floating_pane_json,
        ],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::DuplicateFloatingPaneId {
            floating_pane_id
        }])
    );
}

#[test]
fn a_floating_pane_whose_tree_holds_no_pane_is_reported() {
    let mut session = build_empty_session();
    let floating_pane = build_floating_pane(PaneId::new());
    let floating_pane_id = floating_pane.get_floating_pane_id();
    let mut floating_pane_json =
        serde_json::to_value(&floating_pane).expect("the floating pane encodes");
    floating_pane_json["layout_area"]["layout"] = serde_json::to_value(LayoutNode::Split(
        SplitNode::with_equal_weights(SplitDirection::Horizontal, Vec::new()),
    ))
    .expect("the empty split encodes");
    replace_floating_panes_json(&mut session, vec![floating_pane_json]);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::EmptyFloatingPane {
            floating_pane_id
        }])
    );
}

#[test]
fn a_floating_pane_whose_tree_size_is_not_its_outer_size_less_the_strip_is_reported() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let mut floating_panes_json =
        serde_json::to_value(session.floating_set.list_floating_panes()).expect("the set encodes");
    floating_panes_json[0]["layout_area"]["solved_size"] =
        serde_json::json!({"column_count": 40, "row_count": 10});
    replace_floating_panes_json(
        &mut session,
        serde_json::from_value(floating_panes_json).expect("the floating panes decode"),
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingPaneSolveSizeStale {
            floating_pane_id,
            solved_layout_size: Size {
                column_count: 40,
                row_count: 10,
            },
            floating_layout_size: Size {
                column_count: 40,
                row_count: 9,
            },
        }])
    );
}

#[test]
fn a_floating_pane_whose_stored_solve_its_tree_does_not_give_is_reported() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    session.floating_set.floating_panes[0]
        .layout_area
        .layout_solve = LayoutSolve::default();

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingPaneSolveStale {
            floating_pane_id
        }])
    );
}

#[test]
fn a_floating_set_past_the_session_limit_is_reported_and_one_at_the_limit_is_not() {
    let mut session = build_empty_session();
    let mut floating_pane_jsons: Vec<serde_json::Value> = (0..MAX_FLOATING_PANES_PER_SESSION)
        .map(|_| {
            serde_json::to_value(build_floating_pane(register_terminal_pane(&mut session)))
                .expect("the floating pane encodes")
        })
        .collect();
    replace_floating_panes_json(&mut session, floating_pane_jsons.clone());
    assert_eq!(session.validate_session_consistency(), Ok(()));

    floating_pane_jsons.push(
        serde_json::to_value(build_floating_pane(register_terminal_pane(&mut session)))
            .expect("the floating pane encodes"),
    );
    replace_floating_panes_json(&mut session, floating_pane_jsons);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::TooManyFloatingPanes {
            floating_pane_count: MAX_FLOATING_PANES_PER_SESSION + 1
        }])
    );
}

#[test]
fn a_floating_pane_pane_that_is_also_a_layout_leaf_is_reported() {
    let mut session = build_empty_session();
    let (pane_id, _) = register_floating_pane(&mut session);
    let tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(pane_id));
    let tab_id = tab.get_tab_id();
    session.tabs.insert(tab_id, tab);

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingPaneInLayout {
            pane_id,
            tab_ids: vec![tab_id],
        }])
    );
}

/// The JSON of a client's floating pane views: one view at the default
/// placement per `(floating_pane_id, input_pane_id, is_minimized)` triple.
fn build_default_floating_pane_views_json(
    floating_pane_views: &[(FloatingPaneId, PaneId, bool)],
) -> serde_json::Value {
    let floating_pane_view_by_floating_pane_id: HashMap<FloatingPaneId, FloatingPaneView> =
        floating_pane_views
            .iter()
            .map(|&(floating_pane_id, input_pane_id, is_minimized)| {
                (
                    floating_pane_id,
                    build_default_floating_pane_view(is_minimized, input_pane_id),
                )
            })
            .collect();
    serde_json::to_value(floating_pane_view_by_floating_pane_id).expect("the views encode")
}

#[test]
fn client_views_of_floating_panes_the_session_does_not_hold_are_reported_in_id_order() {
    let mut session = build_empty_session();
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let mut stray_floating_pane_ids: [FloatingPaneId; 8] =
        std::array::from_fn(|_| FloatingPaneId::new());
    let stray_floating_pane_views = stray_floating_pane_ids
        .map(|stray_floating_pane_id| (stray_floating_pane_id, PaneId::new(), true));
    replace_client_fields(
        &mut session,
        client_id,
        &[(
            "floating_pane_view_by_floating_pane_id",
            build_default_floating_pane_views_json(&stray_floating_pane_views),
        )],
    );
    stray_floating_pane_ids.sort();

    assert_eq!(
        session.validate_session_consistency(),
        Err(Vec::from(stray_floating_pane_ids.map(
            |stray_floating_pane_id| SessionConsistencyError::FloatingViewTargetMissing {
                client_id,
                floating_pane_id: stray_floating_pane_id,
            }
        )))
    );
}

#[test]
fn a_client_with_no_view_of_a_floating_pane_is_reported() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    replace_client_fields(
        &mut session,
        client_id,
        &[(
            "floating_pane_view_by_floating_pane_id",
            serde_json::json!({}),
        )],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingViewMissing {
            client_id,
            floating_pane_id,
        }])
    );
}

#[test]
fn a_view_with_an_empty_focus_history_is_reported() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    replace_client_fields(
        &mut session,
        client_id,
        &[(
            "floating_pane_view_by_floating_pane_id",
            serde_json::json!({
                serde_json::to_value(floating_pane_id)
                    .expect("the floating pane id encodes")
                    .as_str()
                    .expect("a floating pane id encodes as a string"): {
                    "position": "Default",
                    "is_minimized": true,
                    "focus_history": [],
                    "zoomed_pane_id": null
                }
            }),
        )],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingFocusHistoryEmpty {
            client_id,
            floating_pane_id,
        }])
    );
}

#[test]
fn a_view_remembering_or_zooming_a_pane_of_another_floating_pane_is_reported() {
    let mut session = build_empty_session();
    let (own_pane_id, own_floating_pane_id) = register_floating_pane(&mut session);
    let (other_pane_id, other_floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let floating_pane_view_by_floating_pane_id = HashMap::from([
        (
            own_floating_pane_id,
            FloatingPaneView {
                position: FloatingPanePosition::Default,
                is_minimized: true,
                focus_history: vec![own_pane_id, other_pane_id],
                zoomed_pane_id: Some(other_pane_id),
            },
        ),
        (
            other_floating_pane_id,
            build_default_floating_pane_view(true, other_pane_id),
        ),
    ]);
    replace_client_fields(
        &mut session,
        client_id,
        &[(
            "floating_pane_view_by_floating_pane_id",
            serde_json::to_value(floating_pane_view_by_floating_pane_id).expect("the views encode"),
        )],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::FloatingFocusTargetMissing {
                client_id,
                floating_pane_id: own_floating_pane_id,
                pane_id: other_pane_id,
            },
            SessionConsistencyError::FloatingZoomTargetMissing {
                client_id,
                floating_pane_id: own_floating_pane_id,
                pane_id: other_pane_id,
            },
        ])
    );
}

#[test]
fn a_view_whose_minimized_flag_disagrees_with_the_shown_list_is_reported_both_ways() {
    let mut session = build_empty_session();
    let (listed_pane_id, listed_floating_pane_id) = register_floating_pane(&mut session);
    let (unlisted_pane_id, unlisted_floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    replace_client_fields(
        &mut session,
        client_id,
        &[
            (
                "floating_pane_view_by_floating_pane_id",
                build_default_floating_pane_views_json(&[
                    (listed_floating_pane_id, listed_pane_id, true),
                    (unlisted_floating_pane_id, unlisted_pane_id, false),
                ]),
            ),
            (
                "shown_floating_pane_ids",
                serde_json::json!([listed_floating_pane_id]),
            ),
            (
                "focused_floating_pane_id",
                serde_json::json!(listed_floating_pane_id),
            ),
        ],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::FloatingPaneShownStateMismatch {
                client_id,
                floating_pane_id: listed_floating_pane_id,
                is_minimized: true,
            },
            SessionConsistencyError::FloatingPaneShownStateMismatch {
                client_id,
                floating_pane_id: unlisted_floating_pane_id,
                is_minimized: false,
            },
        ])
    );
}

#[test]
fn a_shown_entry_naming_a_floating_pane_the_session_does_not_hold_is_reported() {
    let mut session = build_empty_session();
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let stray_floating_pane_id = FloatingPaneId::new();
    replace_client_fields(
        &mut session,
        client_id,
        &[
            (
                "shown_floating_pane_ids",
                serde_json::json!([stray_floating_pane_id]),
            ),
            (
                "focused_floating_pane_id",
                serde_json::json!(stray_floating_pane_id),
            ),
        ],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::ShownFloatingPaneMissing {
            client_id,
            floating_pane_id: stray_floating_pane_id,
        }])
    );
}

#[test]
fn each_repeat_of_a_shown_floating_pane_is_reported() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    assert!(get_attached_client_mut(&mut session, client_id).focus_floating_pane(floating_pane_id));
    replace_client_fields(
        &mut session,
        client_id,
        &[(
            "shown_floating_pane_ids",
            serde_json::json!([floating_pane_id, floating_pane_id, floating_pane_id]),
        )],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![
            SessionConsistencyError::DuplicateShownFloatingPane {
                client_id,
                floating_pane_id,
            },
            SessionConsistencyError::DuplicateShownFloatingPane {
                client_id,
                floating_pane_id,
            },
        ])
    );
}

#[test]
fn a_floating_focus_that_is_not_the_newest_shown_floating_pane_is_reported_in_each_shape() {
    let mut session = build_empty_session();
    let (_, lower_floating_pane_id) = register_floating_pane(&mut session);
    let (_, top_floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let client = get_attached_client_mut(&mut session, client_id);
    assert!(client.focus_floating_pane(lower_floating_pane_id));
    assert!(client.focus_floating_pane(top_floating_pane_id));
    assert_eq!(session.validate_session_consistency(), Ok(()));

    for (focused_floating_pane_json, focused_floating_pane_id) in [
        (
            serde_json::json!(lower_floating_pane_id),
            Some(lower_floating_pane_id),
        ),
        (serde_json::Value::Null, None),
    ] {
        replace_client_fields(
            &mut session,
            client_id,
            &[("focused_floating_pane_id", focused_floating_pane_json)],
        );

        assert_eq!(
            session.validate_session_consistency(),
            Err(vec![SessionConsistencyError::FloatingFocusNotNewestShown {
                client_id,
                focused_floating_pane_id,
                newest_shown_floating_pane_id: Some(top_floating_pane_id),
            }])
        );
    }
    let client = get_attached_client_mut(&mut session, client_id);
    let _ = client.minimize_shown_floating_panes();
    replace_client_fields(
        &mut session,
        client_id,
        &[(
            "focused_floating_pane_id",
            serde_json::json!(top_floating_pane_id),
        )],
    );

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::FloatingFocusNotNewestShown {
            client_id,
            focused_floating_pane_id: Some(top_floating_pane_id),
            newest_shown_floating_pane_id: None,
        }])
    );
}

#[test]
fn a_client_that_cannot_draw_floating_panes_and_shows_one_is_reported() {
    let mut session = build_empty_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    let client_id = attach_viewer_with_pane_area(
        &mut session,
        TabId::new(),
        80,
        24,
        Some(PaneArea::Reported(Size {
            column_count: 4,
            row_count: 6,
        })),
    );
    assert!(get_attached_client_mut(&mut session, client_id).focus_floating_pane(floating_pane_id));

    assert_eq!(
        session.validate_session_consistency(),
        Err(vec![SessionConsistencyError::UndrawableFloatingPaneShown {
            client_id,
            floating_pane_id,
        }])
    );
}

#[test]
fn client_focuses_and_zooms_in_missing_tabs_are_reported_in_tab_id_order() {
    let mut session = build_empty_session();
    let pane_id = register_terminal_pane(&mut session);
    let tab = build_tab(TabId::new(), "code", 0, LayoutNode::Pane(pane_id));
    let tab_id = tab.get_tab_id();
    session.tabs.insert(tab_id, tab);
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let mut missing_tab_ids: [TabId; 8] = std::array::from_fn(|_| TabId::new());
    let client = get_attached_client_mut(&mut session, client_id);
    for missing_tab_id in missing_tab_ids {
        client.update_focused_pane(missing_tab_id, pane_id);
        client.zoom_pane(missing_tab_id, pane_id);
    }
    missing_tab_ids.sort();

    let missing_focus_tabs =
        missing_tab_ids.map(|missing_tab_id| SessionConsistencyError::FocusTabMissing {
            client_id,
            tab_id: missing_tab_id,
        });
    let missing_zoom_targets =
        missing_tab_ids.map(
            |missing_tab_id| SessionConsistencyError::ZoomTargetMissing {
                client_id,
                tab_id: missing_tab_id,
                pane_id,
            },
        );
    assert_eq!(
        session.validate_session_consistency(),
        Err(missing_focus_tabs
            .into_iter()
            .chain(missing_zoom_targets)
            .collect())
    );
}

#[test]
fn a_session_json_without_a_floating_set_is_refused() {
    let mut session_json =
        serde_json::to_value(build_empty_session()).expect("the session encodes");
    session_json
        .as_object_mut()
        .expect("a session encodes as a json object")
        .remove("floating_set")
        .expect("the encoded session carries its floating set");

    assert_eq!(
        serde_json::from_value::<Session>(session_json)
            .expect_err("a session without a floating set is refused")
            .to_string(),
        "missing field `floating_set`"
    );
}

/// A floating pane size of `column_count` by `row_count` cells.
fn build_cells_size(column_count: u16, row_count: u16) -> FloatingPaneSize {
    FloatingPaneSize {
        width: build_cells_dimension(column_count),
        height: build_cells_dimension(row_count),
    }
}

#[test]
fn a_floating_pane_its_panes_held_above_the_size_it_asks_for_shrinks_when_a_pane_leaves() {
    let mut session = build_empty_session();
    let [a_pane_id, b_pane_id] = [PaneId::new(), PaneId::new()];
    let mut floating_pane = build_multi_pane_floating_pane(&[a_pane_id, b_pane_id]);
    floating_pane.desired_size = FloatingPaneSize {
        width: build_percent_dimension(60),
        height: build_percent_dimension(60),
    };
    let floating_pane_id = floating_pane.get_floating_pane_id();
    let a_layout_tree = build_floating_pane(a_pane_id).layout_area.layout;
    session
        .add_floating_pane(floating_pane, &[])
        .expect("the floating set has room");
    let _ = attach_viewer_with_pane_area(
        &mut session,
        TabId::new(),
        10,
        12,
        Some(PaneArea::Reported(Size {
            column_count: 10,
            row_count: 10,
        })),
    );
    let read_solved_size = |session: &Session| {
        let (_, floating_pane) = session
            .floating_set
            .find_floating_pane_by_id(floating_pane_id)
            .expect("the floating pane");
        floating_pane.get_solved_size()
    };

    // `60%` of 10 columns asks for 6; `[A | B]` needs 8.
    let _ = session.update_floating_pane_sizes();
    assert_eq!(
        read_solved_size(&session),
        Size {
            column_count: 8,
            row_count: 6,
        }
    );

    let _ = session.update_floating_pane_layout(floating_pane_id, a_layout_tree);
    let _ = session.update_floating_pane_sizes();

    assert_eq!(
        read_solved_size(&session),
        Size {
            column_count: 6,
            row_count: 6,
        }
    );
}

#[test]
fn solve_floating_pane_size_raises_to_the_floating_minimum_and_cuts_to_the_cap() {
    let shared_floating_viewport = Size {
        column_count: 80,
        row_count: 22,
    };
    let floating_pane_minimum_size = Size {
        column_count: 4,
        row_count: 4,
    };
    let sixty_percent =
        FloatingPaneDimension::Percent(AxisPercent::try_from(60).expect("60 is a percent"));

    assert_eq!(
        solve_floating_pane_size(
            FloatingPaneSize {
                width: sixty_percent,
                height: sixty_percent,
            },
            shared_floating_viewport,
            floating_pane_minimum_size,
        ),
        Size {
            column_count: 48,
            row_count: 13,
        }
    );
    assert_eq!(
        solve_floating_pane_size(
            build_cells_size(100, 30),
            shared_floating_viewport,
            floating_pane_minimum_size,
        ),
        Size {
            column_count: 72,
            row_count: 19,
        }
    );
    assert_eq!(
        solve_floating_pane_size(
            build_cells_size(1, 1),
            shared_floating_viewport,
            floating_pane_minimum_size,
        ),
        Size {
            column_count: 4,
            row_count: 4,
        }
    );
    assert_eq!(
        solve_floating_pane_size(
            build_cells_size(40, 10),
            Size {
                column_count: 3,
                row_count: 22,
            },
            floating_pane_minimum_size,
        ),
        Size {
            column_count: 2,
            row_count: 10,
        }
    );
}

#[test]
fn floating_pane_minimum_adds_the_strip_row_and_caps_each_axis_at_u16_max() {
    assert_eq!(
        compute_floating_pane_minimum_size(RequiredSize {
            column_count: 22,
            row_count: 8,
        }),
        Size {
            column_count: 22,
            row_count: 9,
        }
    );
    assert_eq!(
        compute_floating_pane_minimum_size(RequiredSize {
            column_count: 65536,
            row_count: 8,
        }),
        Size {
            column_count: u16::MAX,
            row_count: 9,
        }
    );
    assert_eq!(
        compute_floating_pane_minimum_size(RequiredSize {
            column_count: 4,
            row_count: u32::from(u16::MAX),
        }),
        Size {
            column_count: 4,
            row_count: u16::MAX,
        }
    );
}

/// A session holding one tab `A | B | C`, solved at [`TEST_TAB_SIZE`], with
/// most-recent focus `C, A, B`, and one client viewing it at `80x24` whose
/// focus history there is `C, A, B`. Returns the session, the tab id,
/// `[A, B, C]` and the client id.
fn build_three_pane_row_session() -> (Session, TabId, [PaneId; 3], ClientId) {
    let mut session = build_empty_session();
    let row_pane_ids = [
        register_terminal_pane(&mut session),
        register_terminal_pane(&mut session),
        register_terminal_pane(&mut session),
    ];
    let [left_pane_id, middle_pane_id, right_pane_id] = row_pane_ids;
    let tab_id = TabId::new();
    let mut tab = build_tab(
        tab_id,
        "code",
        0,
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            row_pane_ids.map(LayoutNode::Pane).to_vec(),
        )),
    );
    tab.record_focus_mru(middle_pane_id);
    tab.record_focus_mru(left_pane_id);
    tab.record_focus_mru(right_pane_id);
    session.tabs.insert(tab_id, tab);
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let client = get_attached_client_mut(&mut session, client_id);
    for focused_pane_id in [middle_pane_id, left_pane_id, right_pane_id] {
        let _ = client.update_focused_pane(tab_id, focused_pane_id);
    }
    (session, tab_id, row_pane_ids, client_id)
}

/// Set the pane area `client_id` reports to `column_count` by `row_count`.
fn report_pane_area(session: &mut Session, client_id: ClientId, column_count: u16, row_count: u16) {
    get_attached_client_mut(session, client_id).update_pane_area(Some(PaneArea::Reported(Size {
        column_count,
        row_count,
    })));
}

#[test]
fn reporting_a_new_pane_area_rebuilds_the_clients_solve() {
    let (mut session, tab_id, _, client_id) = build_three_pane_row_session();
    let solve_size_before = session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .and_then(|solve| {
            solve
                .pane_rects
                .first()
                .map(|(_, rect)| rect.size.row_count)
        });
    assert_eq!(solve_size_before, Some(22));

    report_pane_area(&mut session, client_id, 40, 11);

    let solve_size_after = session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .and_then(|solve| {
            solve
                .pane_rects
                .first()
                .map(|(_, rect)| rect.size.row_count)
        });
    assert_eq!(solve_size_after, Some(11));
}

#[test]
fn a_solve_that_suppresses_the_focused_pane_hands_the_focus_to_the_next_pane_in_the_history() {
    let (mut session, tab_id, [left_pane_id, middle_pane_id, right_pane_id], client_id) =
        build_three_pane_row_session();
    // 9 columns hold two 4-column panes: the trailing `C` is suppressed.
    report_pane_area(&mut session, client_id, 9, 3);

    assert_eq!(
        session.refresh_tab_layout(tab_id),
        vec![Event::PaneFocused(koshi_core::event::PaneFocused {
            client_id,
            tab_id: Some(tab_id),
            pane_id: left_pane_id,
            previous_pane_id: Some(right_pane_id),
        })]
    );
    let client_solve = session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .expect("the client views the tab");
    assert_eq!(client_solve.suppressed_pane_ids, [right_pane_id]);
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(left_pane_id))
    );
    assert_eq!(
        session.tabs[&tab_id].list_focus_mru(),
        [left_pane_id, right_pane_id, middle_pane_id]
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));

    // Room for `C` again moves no focus back.
    report_pane_area(&mut session, client_id, 80, 22);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(left_pane_id))
    );
}

#[test]
fn a_solve_that_suppresses_the_tab_focus_of_a_client_typing_in_a_floating_pane_moves_only_the_tab_focus(
) {
    let (mut session, tab_id, [left_pane_id, _, right_pane_id], client_id) =
        build_three_pane_row_session();
    let (_, floating_pane_id) = register_floating_pane(&mut session);
    assert!(get_attached_client_mut(&mut session, client_id).focus_floating_pane(floating_pane_id));
    // 9 columns hold two 4-column panes: the trailing `C` is suppressed. A
    // `9x6` pane area still draws floating panes.
    report_pane_area(&mut session, client_id, 9, 6);

    assert_eq!(
        session.refresh_tab_layout(tab_id),
        vec![Event::PaneFocused(koshi_core::event::PaneFocused {
            client_id,
            tab_id: Some(tab_id),
            pane_id: left_pane_id,
            previous_pane_id: Some(right_pane_id),
        })]
    );
    let client = session
        .clients
        .get_client_by_id(client_id)
        .expect("the client is attached");
    assert_eq!(client.get_focused_pane_id(tab_id), Some(left_pane_id));
    assert_eq!(
        client.get_focused_floating_pane_id(),
        Some(floating_pane_id)
    );
    assert_eq!(client.list_shown_floating_pane_ids(), [floating_pane_id]);
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_client_viewing_another_tab_keeps_its_focus_on_a_suppressed_pane_until_it_switches_onto_the_tab(
) {
    let (mut session, tab_id, [left_pane_id, _, right_pane_id], client_id) =
        build_three_pane_row_session();
    let other_tab_client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let other_tab_client = get_attached_client_mut(&mut session, other_tab_client_id);
    let _ = other_tab_client.update_focused_pane(tab_id, left_pane_id);
    let _ = other_tab_client.update_focused_pane(tab_id, right_pane_id);
    // 9 columns hold two 4-column panes: the trailing `C` is suppressed.
    report_pane_area(&mut session, client_id, 9, 3);
    report_pane_area(&mut session, other_tab_client_id, 9, 3);

    assert_eq!(
        session.refresh_tab_layout(tab_id),
        vec![Event::PaneFocused(koshi_core::event::PaneFocused {
            client_id,
            tab_id: Some(tab_id),
            pane_id: left_pane_id,
            previous_pane_id: Some(right_pane_id),
        })]
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(other_tab_client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(right_pane_id))
    );

    // The switch gives the client the same `9x3` solve, and the focus check runs.
    get_attached_client_mut(&mut session, other_tab_client_id).update_active_tab_id(tab_id);
    assert_eq!(
        session.refresh_tab_layout(tab_id),
        vec![Event::PaneFocused(koshi_core::event::PaneFocused {
            client_id: other_tab_client_id,
            tab_id: Some(tab_id),
            pane_id: left_pane_id,
            previous_pane_id: Some(right_pane_id),
        })]
    );
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 9,
            row_count: 3,
        })
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_shrinking_client_hands_focus_to_the_pane_nearest_its_previous_solve() {
    let (mut session, tab_id, [_, middle_pane_id, right_pane_id], client_id) =
        build_three_pane_row_session();
    let client = get_attached_client_mut(&mut session, client_id);
    client.clear_focus_history(tab_id);
    let _ = client.update_focused_pane(tab_id, right_pane_id);
    let previous_solve = session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .map(|solve| solve.into_owned());
    report_pane_area(&mut session, client_id, 9, 3);

    assert_eq!(
        session.refresh_tab_layout_for_client(tab_id, client_id, previous_solve),
        vec![Event::PaneFocused(koshi_core::event::PaneFocused {
            client_id,
            tab_id: Some(tab_id),
            pane_id: middle_pane_id,
            previous_pane_id: Some(right_pane_id),
        })]
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(middle_pane_id))
    );
}

#[test]
fn clearing_one_clients_kept_solve_keeps_another_clients() {
    let (mut session, tab_id, _, client_id) = build_three_pane_row_session();
    let other_client_id = attach_viewer(&mut session, tab_id, 80, 22);
    for viewer_id in [client_id, other_client_id] {
        let client = session
            .clients
            .get_client_by_id(viewer_id)
            .expect("attached client");
        let _ = session.compute_client_solve(client, tab_id);
    }

    session.clients.clear_own_active_tab_solve(client_id);

    let other_client = session
        .clients
        .get_client_by_id(other_client_id)
        .expect("attached client");
    assert!(other_client
        .get_own_active_tab_solve(|| panic!("the other client's solve was cleared"))
        .is_some());
}

#[test]
fn a_solve_keeps_the_focus_of_a_zoomed_client_and_of_a_tab_with_every_pane_suppressed() {
    let (mut session, tab_id, [_, _, right_pane_id], client_id) = build_three_pane_row_session();
    get_attached_client_mut(&mut session, client_id).zoom_pane(tab_id, right_pane_id);
    report_pane_area(&mut session, client_id, 9, 3);

    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(right_pane_id))
    );

    // 3 columns hold no pane at all.
    get_attached_client_mut(&mut session, client_id).clear_zoom(tab_id);
    report_pane_area(&mut session, client_id, 3, 3);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert!(session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .is_some_and(|client_solve| client_solve.is_every_pane_suppressed));
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(right_pane_id))
    );
}

#[test]
fn a_solve_keeps_the_focus_on_a_stack_member_collapsed_to_its_header() {
    let mut session = build_empty_session();
    let collapsed_pane_id = register_terminal_pane(&mut session);
    let expanded_pane_id = register_terminal_pane(&mut session);
    let tab_id = TabId::new();
    session.tabs.insert(
        tab_id,
        build_tab(
            tab_id,
            "code",
            0,
            LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                vec![collapsed_pane_id, expanded_pane_id],
                1,
            )),
        ),
    );
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let _ = get_attached_client_mut(&mut session, client_id)
        .update_focused_pane(tab_id, collapsed_pane_id);
    report_pane_area(&mut session, client_id, 40, 10);

    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    let client_solve = session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .expect("the client views the tab");
    assert!(client_solve.suppressed_pane_ids.is_empty());
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_focused_pane_id(tab_id)),
        Some(Some(collapsed_pane_id))
    );
}

#[test]
fn a_client_whose_pane_area_shrinks_below_five_by_five_minimizes_the_floating_panes_it_shows() {
    let mut session = build_empty_session();
    let tiled_pane_id = register_terminal_pane(&mut session);
    let tab_id = TabId::new();
    session.tabs.insert(
        tab_id,
        build_tab(tab_id, "code", 0, LayoutNode::Pane(tiled_pane_id)),
    );
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let other_client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    let (htop_pane_id, floating_pane_id) = register_floating_pane(&mut session);
    for viewing_client_id in [client_id, other_client_id] {
        let client = get_attached_client_mut(&mut session, viewing_client_id);
        let _ = client.update_focused_pane(tab_id, tiled_pane_id);
        assert!(client.focus_floating_pane(floating_pane_id));
    }

    // A 5x5 pane area still draws floating panes.
    report_pane_area(&mut session, client_id, 5, 5);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(Client::get_focused_floating_pane_id),
        Some(Some(floating_pane_id))
    );

    report_pane_area(&mut session, client_id, 4, 6);
    assert_eq!(
        session.refresh_tab_layout(tab_id),
        vec![
            Event::FloatingPaneMinimizedChanged(koshi_core::event::FloatingPaneMinimizedChanged {
                client_id,
                pane_ids: vec![htop_pane_id],
                is_minimized: true,
            }),
            Event::PaneFocused(koshi_core::event::PaneFocused {
                client_id,
                tab_id: Some(tab_id),
                pane_id: tiled_pane_id,
                previous_pane_id: Some(htop_pane_id),
            }),
        ]
    );
    let client = session
        .clients
        .get_client_by_id(client_id)
        .expect("the client is attached");
    assert_eq!(client.get_focused_floating_pane_id(), None);
    assert_eq!(
        client.list_shown_floating_pane_ids(),
        Vec::<FloatingPaneId>::new()
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(other_client_id)
            .map(Client::list_shown_floating_pane_ids),
        Some(vec![floating_pane_id].as_slice())
    );

    // Room again restores nothing.
    report_pane_area(&mut session, client_id, 80, 22);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert_eq!(
        session
            .clients
            .get_client_by_id(client_id)
            .map(Client::list_shown_floating_pane_ids),
        Some(Vec::<FloatingPaneId>::new().as_slice())
    );
}

#[test]
fn a_client_draws_floating_panes_only_with_a_floating_viewport_and_a_tab_that_shows_a_pane() {
    let mut session = build_empty_session();
    let tiled_pane_id = register_terminal_pane(&mut session);
    let tab_id = TabId::new();
    session.tabs.insert(
        tab_id,
        build_tab(tab_id, "code", 0, LayoutNode::Pane(tiled_pane_id)),
    );
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let can_client_draw = |session: &Session, client_id: ClientId| {
        session
            .clients
            .get_client_by_id(client_id)
            .map(|client| session.can_client_draw_floating_panes(client))
    };

    report_pane_area(&mut session, client_id, 80, 22);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert_eq!(can_client_draw(&session, client_id), Some(true));

    // A `4x6` pane area has no floating viewport. The tab still shows its pane.
    report_pane_area(&mut session, client_id, 4, 6);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert!(session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .is_some_and(|client_solve| !client_solve.is_every_pane_suppressed));
    assert_eq!(can_client_draw(&session, client_id), Some(false));

    // A `4x2` viewer of the same tab solves it below the `4x3` pane floor.
    report_pane_area(&mut session, client_id, 80, 22);
    let small_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    report_pane_area(&mut session, small_client_id, 4, 2);
    assert_eq!(session.refresh_tab_layout(tab_id), Vec::<Event>::new());
    assert_eq!(
        session.get_tab_size(tab_id),
        Some(Size {
            column_count: 4,
            row_count: 2,
        })
    );
    assert!(session
        .clients
        .get_client_by_id(small_client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .is_some_and(|client_solve| client_solve.is_every_pane_suppressed));
    assert_eq!(can_client_draw(&session, client_id), Some(true));
    assert_eq!(can_client_draw(&session, small_client_id), Some(false));

    // An active tab the session does not hold leaves only the viewport check.
    let unknown_tab_client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    report_pane_area(&mut session, unknown_tab_client_id, 80, 22);
    assert_eq!(can_client_draw(&session, unknown_tab_client_id), Some(true));
}

#[test]
fn a_new_pane_sizing_solves_every_tab_again() {
    let mut session = build_empty_session();
    let left_pane_id = register_terminal_pane(&mut session);
    let right_pane_id = register_terminal_pane(&mut session);
    let tab_id = TabId::new();
    session.tabs.insert(
        tab_id,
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
        ),
    );
    let gapped_pane_sizing = PaneSizing {
        gap_cell_count: 2,
        ..PaneSizing::default()
    };

    let client_id = attach_viewer(&mut session, tab_id, 80, 24);

    assert_eq!(
        session.update_pane_sizing(gapped_pane_sizing),
        Vec::<Event>::new()
    );
    let client_solve = session
        .clients
        .get_client_by_id(client_id)
        .and_then(|client| session.compute_client_solve(client, tab_id))
        .expect("the client views the tab");
    assert_eq!(
        client_solve.as_ref(),
        &solve_layout_with_sizing(
            session.tabs[&tab_id].get_layout_tree(),
            Rect::from_size_at_origin(TEST_TAB_SIZE),
            gapped_pane_sizing,
        )
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_new_pane_sizing_solves_every_floating_pane_tree_again() {
    let mut session = build_empty_session();
    let left_pane_id = register_terminal_pane(&mut session);
    let right_pane_id = register_terminal_pane(&mut session);
    session
        .add_floating_pane(
            build_multi_pane_floating_pane(&[left_pane_id, right_pane_id]),
            &[],
        )
        .expect("the set has room");
    let floating_layout_tree = session.floating_set.list_floating_panes()[0]
        .layout_area
        .layout
        .clone();
    let floating_layout_size = Size {
        column_count: 40,
        row_count: 9,
    };
    let gapped_pane_sizing = PaneSizing {
        gap_cell_count: 2,
        ..PaneSizing::default()
    };
    assert_ne!(
        solve_tree_at(
            &floating_layout_tree,
            floating_layout_size,
            gapped_pane_sizing
        ),
        solve_tree_at(
            &floating_layout_tree,
            floating_layout_size,
            PaneSizing::default()
        )
    );

    assert_eq!(
        session.update_pane_sizing(gapped_pane_sizing),
        Vec::<Event>::new()
    );
    assert_eq!(
        session.floating_set.list_floating_panes()[0]
            .layout_area
            .layout_solve,
        solve_tree_at(
            &floating_layout_tree,
            floating_layout_size,
            gapped_pane_sizing
        )
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

#[test]
fn a_pane_sizing_that_leaves_no_room_minimizes_each_clients_floating_panes_once() {
    let mut session = build_empty_session();
    let (first_tiled_pane_id, second_tiled_pane_id) = (
        register_terminal_pane(&mut session),
        register_terminal_pane(&mut session),
    );
    let (first_tab_id, second_tab_id) = (TabId::new(), TabId::new());
    session.tabs.insert(
        first_tab_id,
        build_tab(first_tab_id, "a", 0, LayoutNode::Pane(first_tiled_pane_id)),
    );
    session.tabs.insert(
        second_tab_id,
        build_tab(
            second_tab_id,
            "b",
            1,
            LayoutNode::Pane(second_tiled_pane_id),
        ),
    );
    let first_client_id = attach_viewer(&mut session, first_tab_id, 80, 24);
    let second_client_id = attach_viewer(&mut session, second_tab_id, 80, 24);
    let (htop_pane_id, floating_pane_id) = register_floating_pane(&mut session);
    for (client_id, tab_id, tiled_pane_id) in [
        (first_client_id, first_tab_id, first_tiled_pane_id),
        (second_client_id, second_tab_id, second_tiled_pane_id),
    ] {
        let client = get_attached_client_mut(&mut session, client_id);
        let _ = client.update_focused_pane(tab_id, tiled_pane_id);
        assert!(client.focus_floating_pane(floating_pane_id));
    }
    assert_eq!(session.validate_session_consistency(), Ok(()));
    // A `100x30` pane minimum suppresses the only pane of each `80x22` tab.
    let oversized_pane_sizing = PaneSizing {
        minimum_size: Size {
            column_count: 100,
            row_count: 30,
        },
        ..PaneSizing::default()
    };

    assert_eq!(
        session.update_pane_sizing(oversized_pane_sizing),
        [
            (first_client_id, first_tab_id, first_tiled_pane_id),
            (second_client_id, second_tab_id, second_tiled_pane_id),
        ]
        .into_iter()
        .flat_map(|(client_id, tab_id, tiled_pane_id)| [
            Event::FloatingPaneMinimizedChanged(koshi_core::event::FloatingPaneMinimizedChanged {
                client_id,
                pane_ids: vec![htop_pane_id],
                is_minimized: true,
            }),
            Event::PaneFocused(koshi_core::event::PaneFocused {
                client_id,
                tab_id: Some(tab_id),
                pane_id: tiled_pane_id,
                previous_pane_id: Some(htop_pane_id),
            }),
        ])
        .collect::<Vec<Event>>()
    );
    for tab_id in [first_tab_id, second_tab_id] {
        assert!(
            session.tabs[&tab_id]
                .compute_layout_solve(
                    Size {
                        column_count: 0,
                        row_count: 0,
                    },
                    session.get_pane_sizing(),
                )
                .is_every_pane_suppressed
        );
    }
    assert_eq!(session.validate_session_consistency(), Ok(()));
}

/// `horizontal(stack(a, b), c)` from `[a, b, c]`, with the stack member at
/// `active_child_index` active.
fn build_stack_beside_pane_tree(pane_ids: [PaneId; 3], active_child_index: usize) -> LayoutNode {
    let [first_stack_pane_id, second_stack_pane_id, side_pane_id] = pane_ids;
    LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                vec![first_stack_pane_id, second_stack_pane_id],
                active_child_index,
            )),
            LayoutNode::Pane(side_pane_id),
        ],
    ))
}

/// A session holding one tab `horizontal(stack(a active, b), c)` solved at
/// [`TEST_TAB_SIZE`], with one attached client that views it from an `80x24`
/// viewport. Returns the session, the tab id, the client id and `[a, b, c]`.
fn build_stack_tab_session() -> (Session, TabId, ClientId, [PaneId; 3]) {
    let mut session = build_empty_session();
    let pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let tab = build_tab(
        TabId::new(),
        "code",
        0,
        build_stack_beside_pane_tree(pane_ids, 0),
    );
    let tab_id = tab.get_tab_id();
    session.tabs.insert(tab_id, tab);
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    (session, tab_id, client_id, pane_ids)
}

/// A copy of the solve `client_id` draws `tab_id` with
/// ([`Session::compute_client_solve`]).
fn read_client_solve(session: &Session, client_id: ClientId, tab_id: TabId) -> LayoutSolve {
    let client = session
        .clients
        .get_client_by_id(client_id)
        .expect("the client is attached");
    session
        .compute_client_solve(client, tab_id)
        .expect("the session holds the tab")
        .into_owned()
}

/// The tiled solve of `layout_tree` over a `tab_size` rect at the origin with
/// `pane_sizing`.
fn solve_tree_at(layout_tree: &LayoutNode, tab_size: Size, pane_sizing: PaneSizing) -> LayoutSolve {
    solve_layout_with_sizing(
        layout_tree,
        Rect::from_size_at_origin(tab_size),
        pane_sizing,
    )
}

#[test]
fn a_client_solve_of_its_active_tab_is_built_once_and_each_read_after_the_first_returns_it() {
    let (mut session, tab_id, client_id, pane_ids) = build_stack_tab_session();
    let [_, second_stack_pane_id, _] = pane_ids;
    get_attached_client_mut(&mut session, client_id)
        .update_focused_pane(tab_id, second_stack_pane_id);
    let client = session
        .clients
        .get_client_by_id(client_id)
        .expect("the client is attached");

    let first_read = session.compute_client_solve(client, tab_id).expect("tab");
    let second_read = session.compute_client_solve(client, tab_id).expect("tab");

    assert!(std::ptr::eq(&*first_read, &*second_read));
    assert_eq!(
        *first_read,
        solve_tree_at(
            &build_stack_beside_pane_tree(pane_ids, 1),
            TEST_TAB_SIZE,
            PaneSizing::default()
        )
    );
}

#[test]
fn a_solve_of_a_tab_the_client_does_not_view_is_built_on_each_read_and_kept_nowhere() {
    let (mut session, tab_id, client_id, pane_ids) = build_stack_tab_session();
    let [_, second_stack_pane_id, _] = pane_ids;
    let other_pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let other_tab = build_tab(
        TabId::new(),
        "logs",
        1,
        build_stack_beside_pane_tree(other_pane_ids, 0),
    );
    let other_tab_id = other_tab.get_tab_id();
    session.tabs.insert(other_tab_id, other_tab);
    let client = get_attached_client_mut(&mut session, client_id);
    client.update_focused_pane(tab_id, second_stack_pane_id);
    client.update_focused_pane(other_tab_id, other_pane_ids[1]);
    let client = session
        .clients
        .get_client_by_id(client_id)
        .expect("the client is attached");
    let active_tab_read = session.compute_client_solve(client, tab_id).expect("tab");

    let first_other_tab_read = session
        .compute_client_solve(client, other_tab_id)
        .expect("other tab");
    let second_other_tab_read = session
        .compute_client_solve(client, other_tab_id)
        .expect("other tab");

    let other_tab_solve = solve_tree_at(
        &build_stack_beside_pane_tree(other_pane_ids, 1),
        TEST_TAB_SIZE,
        PaneSizing::default(),
    );
    assert_eq!(*first_other_tab_read, other_tab_solve);
    assert_eq!(*second_other_tab_read, other_tab_solve);
    assert!(!std::ptr::eq(
        &*first_other_tab_read,
        &*second_other_tab_read
    ));
    assert!(std::ptr::eq(
        &*active_tab_read,
        &*session.compute_client_solve(client, tab_id).expect("tab")
    ));
}

#[test]
fn every_change_to_the_clients_focus_history_zoom_or_active_tab_builds_its_solve_again() {
    let (mut session, tab_id, client_id, pane_ids) = build_stack_tab_session();
    let [first_stack_pane_id, second_stack_pane_id, side_pane_id] = pane_ids;
    let first_open_solve = solve_tree_at(
        &build_stack_beside_pane_tree(pane_ids, 0),
        TEST_TAB_SIZE,
        PaneSizing::default(),
    );
    let second_open_solve = solve_tree_at(
        &build_stack_beside_pane_tree(pane_ids, 1),
        TEST_TAB_SIZE,
        PaneSizing::default(),
    );
    let solve_zoomed_on = |zoomed_pane_id: PaneId| {
        solve_layout_with_mode(
            &build_stack_beside_pane_tree(pane_ids, 0),
            LayoutMode::Fullscreen {
                focused_pane_id: zoomed_pane_id,
            },
            Rect::from_size_at_origin(TEST_TAB_SIZE),
            PaneSizing::default(),
        )
    };
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        first_open_solve
    );

    get_attached_client_mut(&mut session, client_id)
        .update_focused_pane(tab_id, second_stack_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        second_open_solve
    );

    get_attached_client_mut(&mut session, client_id)
        .update_focused_pane(tab_id, first_stack_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        first_open_solve
    );

    get_attached_client_mut(&mut session, client_id).zoom_pane(tab_id, side_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        solve_zoomed_on(side_pane_id)
    );

    get_attached_client_mut(&mut session, client_id).clear_zoom(tab_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        first_open_solve
    );

    get_attached_client_mut(&mut session, client_id).zoom_pane(tab_id, side_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        solve_zoomed_on(side_pane_id)
    );

    get_attached_client_mut(&mut session, client_id).clear_zoom_of_pane(side_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        first_open_solve
    );

    get_attached_client_mut(&mut session, client_id)
        .remove_pane_from_focus_history(tab_id, first_stack_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        second_open_solve
    );

    get_attached_client_mut(&mut session, client_id).clear_focus_history(tab_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        first_open_solve
    );

    let other_tab_layout_tree = LayoutNode::Pane(PaneId::new());
    let other_tab = build_tab(TabId::new(), "logs", 1, other_tab_layout_tree.clone());
    let other_tab_id = other_tab.get_tab_id();
    session.tabs.insert(other_tab_id, other_tab);
    get_attached_client_mut(&mut session, client_id)
        .update_focused_pane(tab_id, second_stack_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        second_open_solve
    );
    get_attached_client_mut(&mut session, client_id).update_active_tab_id(other_tab_id);
    assert_eq!(
        read_client_solve(&session, client_id, other_tab_id),
        solve_tree_at(&other_tab_layout_tree, TEST_TAB_SIZE, PaneSizing::default())
    );
    get_attached_client_mut(&mut session, client_id).update_active_tab_id(tab_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        second_open_solve
    );
}

#[test]
fn every_solve_of_a_tab_builds_the_solve_of_each_client_that_views_it_again() {
    let (mut session, tab_id, client_id, pane_ids) = build_stack_tab_session();
    let [first_stack_pane_id, second_stack_pane_id, side_pane_id] = pane_ids;
    get_attached_client_mut(&mut session, client_id)
        .update_focused_pane(tab_id, second_stack_pane_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        solve_tree_at(
            &build_stack_beside_pane_tree(pane_ids, 1),
            TEST_TAB_SIZE,
            PaneSizing::default()
        )
    );

    let vertical_layout_tree = |active_child_index: usize| {
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Vertical,
            vec![
                LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                    vec![first_stack_pane_id, second_stack_pane_id],
                    active_child_index,
                )),
                LayoutNode::Pane(side_pane_id),
            ],
        ))
    };
    let _ = session.update_tab_layout(tab_id, vertical_layout_tree(0));
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        solve_tree_at(
            &vertical_layout_tree(1),
            TEST_TAB_SIZE,
            PaneSizing::default()
        )
    );

    let reported_tab_size = Size {
        column_count: 60,
        row_count: 20,
    };
    get_attached_client_mut(&mut session, client_id)
        .update_pane_area(Some(PaneArea::Reported(reported_tab_size)));
    let _ = session.refresh_tab_layout(tab_id);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        solve_tree_at(
            &vertical_layout_tree(1),
            reported_tab_size,
            PaneSizing::default()
        )
    );

    let gapped_pane_sizing = PaneSizing {
        gap_cell_count: 2,
        ..PaneSizing::default()
    };
    let _ = session.update_pane_sizing(gapped_pane_sizing);
    assert_eq!(
        read_client_solve(&session, client_id, tab_id),
        solve_tree_at(
            &vertical_layout_tree(1),
            reported_tab_size,
            gapped_pane_sizing
        )
    );
}

#[test]
fn a_solve_of_one_tab_keeps_the_solve_of_a_client_that_views_another_tab() {
    let (mut session, tab_id, _, _) = build_stack_tab_session();
    let other_pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let other_tab = build_tab(
        TabId::new(),
        "logs",
        1,
        build_stack_beside_pane_tree(other_pane_ids, 0),
    );
    let other_tab_id = other_tab.get_tab_id();
    session.tabs.insert(other_tab_id, other_tab);
    let other_client_id = attach_viewer(&mut session, other_tab_id, 80, 24);
    get_attached_client_mut(&mut session, other_client_id)
        .update_focused_pane(other_tab_id, other_pane_ids[1]);
    let other_client_solve_address: *const LayoutSolve = {
        let other_client = session
            .clients
            .get_client_by_id(other_client_id)
            .expect("the client is attached");
        &*session
            .compute_client_solve(other_client, other_tab_id)
            .expect("other tab")
    };

    let _ = session.update_tab_layout(tab_id, LayoutNode::Pane(PaneId::new()));

    let other_client = session
        .clients
        .get_client_by_id(other_client_id)
        .expect("the client is attached");
    assert!(std::ptr::eq(
        other_client_solve_address,
        &*session
            .compute_client_solve(other_client, other_tab_id)
            .expect("other tab")
    ));
}

#[test]
fn take_view_changes_of_an_untouched_session_is_empty() {
    let mut session = build_empty_session();

    assert!(session.take_view_changes().is_empty());
}

#[test]
fn take_view_changes_reports_each_change_once() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);

    let view_changes = session.take_view_changes();

    assert!(view_changes.is_tab_bar_changed);
    assert_eq!(view_changes.changed_client_ids, BTreeSet::from([client_id]));
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

#[test]
fn detaching_a_client_records_its_id() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    let staying_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let leaving_client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let _ = session.take_view_changes();

    let _ = session.detach_client(leaving_client_id);

    let view_changes = session.take_view_changes();
    assert_eq!(
        view_changes.changed_client_ids,
        BTreeSet::from([leaving_client_id])
    );
    assert!(!view_changes.changed_client_ids.contains(&staying_client_id));
}

#[test]
fn a_client_handed_out_for_change_that_changes_nothing_is_not_recorded() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let _ = session.take_view_changes();

    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("client is attached")
        .update_active_tab_id(tab_id);

    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

#[test]
fn adding_and_removing_a_tab_records_a_tab_bar_change() {
    let mut session = build_empty_session();
    let tab_id = TabId::new();
    let _ = session.add_tab(build_tab(
        tab_id,
        "code",
        0,
        LayoutNode::Pane(PaneId::new()),
    ));
    assert!(session.take_view_changes().is_tab_bar_changed);

    assert!(session.remove_tab(tab_id).is_some());
    assert!(session.take_view_changes().is_tab_bar_changed);

    assert_eq!(session.remove_tab(tab_id), None);
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

#[test]
fn update_tab_layout_records_the_tab_only_when_its_tree_or_solve_changes() {
    let mut session = build_empty_session();
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let _ = session.add_tab(build_tab(tab_id, "code", 0, LayoutNode::Pane(pane_id)));
    let _ = session.take_view_changes();

    let _ = session.update_tab_layout(tab_id, LayoutNode::Pane(pane_id));
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());

    let split_tree = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![LayoutNode::Pane(pane_id), LayoutNode::Pane(PaneId::new())],
    ));
    let _ = session.update_tab_layout(tab_id, split_tree);
    assert_eq!(
        session.take_view_changes().layout_changed_tab_ids,
        BTreeSet::from([tab_id])
    );
}

#[test]
fn update_tab_layout_records_a_client_on_another_tab_only_when_its_landing_pane_changes() {
    let mut session = build_empty_session();
    let (first_pane_id, second_pane_id) = (PaneId::new(), PaneId::new());
    let (split_tab_id, viewed_tab_id) = (TabId::new(), TabId::new());
    let build_split = |pane_ids: &[PaneId], resize_offset_parts_per_million| {
        let mut split_node = SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            pane_ids.iter().copied().map(LayoutNode::Pane).collect(),
        );
        split_node.weights[0].resize_offset_parts_per_million = resize_offset_parts_per_million;
        LayoutNode::Split(split_node)
    };
    let _ = session.add_tab(build_tab(
        split_tab_id,
        "code",
        0,
        build_split(&[first_pane_id, second_pane_id], 0),
    ));
    let _ = session.add_tab(build_tab(
        viewed_tab_id,
        "web",
        1,
        LayoutNode::Pane(PaneId::new()),
    ));
    let fresh_client_id = attach_viewer(&mut session, viewed_tab_id, 80, 24);
    let remembering_client_id = attach_viewer(&mut session, viewed_tab_id, 80, 24);
    session
        .clients
        .get_client_mut_by_id(remembering_client_id)
        .expect("client is attached")
        .update_focused_pane(split_tab_id, second_pane_id);
    let _ = session.take_view_changes();

    // The fresh client lands on the first leaf, and the other one on the second
    // pane, which it focused last.
    let steps = [
        (
            "resize",
            build_split(&[first_pane_id, second_pane_id], 100_000),
            BTreeSet::new(),
        ),
        (
            "swapped panes",
            build_split(&[second_pane_id, first_pane_id], 100_000),
            BTreeSet::from([fresh_client_id]),
        ),
        (
            "second pane gone",
            LayoutNode::Pane(first_pane_id),
            BTreeSet::from([fresh_client_id, remembering_client_id]),
        ),
    ];
    for (step_name, layout_tree, changed_client_ids) in steps {
        let _ = session.update_tab_layout(split_tab_id, layout_tree);
        assert_eq!(
            session.take_view_changes(),
            SessionViewChanges {
                layout_changed_tab_ids: BTreeSet::from([split_tab_id]),
                changed_client_ids,
                ..SessionViewChanges::default()
            },
            "{step_name}"
        );
    }
}

#[test]
fn refresh_tab_layout_records_only_the_changed_client_when_its_size_changes() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    let client_id = attach_viewer(&mut session, tab_id, 80, 24);
    let _ = session.refresh_tab_layout(tab_id);
    let _ = session.take_view_changes();

    let _ = session.refresh_tab_layout(tab_id);
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());

    session
        .clients
        .get_client_mut_by_id(client_id)
        .expect("client is attached")
        .update_viewport_size(Size {
            column_count: 60,
            row_count: 20,
        });
    let _ = session.refresh_tab_layout(tab_id);
    let view_changes = session.take_view_changes();
    assert_eq!(view_changes.layout_changed_tab_ids, BTreeSet::new());
    assert_eq!(view_changes.changed_client_ids, BTreeSet::from([client_id]));
}

#[test]
fn update_pane_sizing_records_only_a_real_change() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    let _ = session.take_view_changes();

    let _ = session.update_pane_sizing(session.get_pane_sizing());
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());

    let wider_gap_pane_sizing = PaneSizing {
        gap_cell_count: session.get_pane_sizing().gap_cell_count + 1,
        ..session.get_pane_sizing()
    };
    let _ = session.update_pane_sizing(wider_gap_pane_sizing);
    let view_changes = session.take_view_changes();
    assert!(view_changes.is_pane_sizing_changed);
    assert!(!view_changes.layout_changed_tab_ids.contains(&tab_id));
}

#[test]
fn floating_set_changes_are_recorded_once_per_real_change() {
    let mut session = build_empty_session();
    let tab_id = get_created_tab_id(&commit_test_tab(&mut session, "code".to_owned()));
    // The `40x10` pane is cut to the `27x9` cap of a `30x10` viewport.
    let _ = attach_viewer(&mut session, tab_id, 30, 12);
    let floating_pane = build_floating_pane(PaneId::new());
    let floating_pane_id = floating_pane.get_floating_pane_id();
    let _ = session.take_view_changes();

    session
        .add_floating_pane(floating_pane, &[])
        .expect("the floating set has room");
    assert!(session.take_view_changes().is_floating_set_changed);

    assert_eq!(session.update_floating_pane_sizes(), vec![]);
    assert!(session.take_view_changes().is_floating_set_changed);
    assert_eq!(session.update_floating_pane_sizes(), vec![]);
    assert!(!session.take_view_changes().is_floating_set_changed);

    assert!(session.remove_floating_pane(floating_pane_id).is_some());
    assert!(session.take_view_changes().is_floating_set_changed);
}

/// A horizontal split of the three leaves `pane_ids` whose middle leaf aims
/// for 10 cells, with resize deltas `+60`, `-60` and `0`.
fn build_preferred_middle_split(pane_ids: [PaneId; 3]) -> LayoutNode {
    let mut split = SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        pane_ids.into_iter().map(LayoutNode::Pane).collect(),
    );
    split.weights[0].resize_offset_parts_per_million = 60;
    split.weights[1].resize_offset_parts_per_million = -60;
    split.weights[1].preferred_cell_count = Some(10);
    LayoutNode::Split(split)
}

/// Each `resize_offset_parts_per_million` of the root split of tab `tab_id` in `session`.
fn list_tab_resize_offsets(session: &Session, tab_id: TabId) -> Vec<i32> {
    let LayoutNode::Split(split) = session.tabs[&tab_id].get_layout_tree() else {
        panic!("the tab holds a split");
    };
    split
        .weights
        .iter()
        .map(|size_weight| size_weight.resize_offset_parts_per_million)
        .collect()
}

/// The carried terminal sizes: `column_counts[index]` columns by `row_count`
/// rows for `pane_ids[index]`.
fn build_carried_pty_sizes(
    pane_ids: &[PaneId],
    column_counts: &[u16],
    row_count: u16,
) -> HashMap<PaneId, PtySize> {
    pane_ids
        .iter()
        .zip(column_counts)
        .map(|(&pane_id, &column_count)| {
            (
                pane_id,
                PtySize {
                    column_count,
                    row_count,
                },
            )
        })
        .collect()
}

#[test]
fn every_tab_is_rewritten_at_the_sizes_its_panes_carry_and_not_at_a_client_size() {
    // An 80x24 client views the first tab, drawn at 90 columns before the
    // restart: 80, 6 and 4. The second tab has no viewer and was drawn at 80
    // columns: 70, 6 and 4. The shares and the target give 30, 10 and 50 at
    // 90 columns, and 26, 10 and 44 at 80.
    let mut session = build_empty_session();
    let (viewed_tab_id, unviewed_tab_id) = (TabId::new(), TabId::new());
    let viewed_pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let unviewed_pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let _ = session.add_tab(build_tab(
        viewed_tab_id,
        "viewed",
        0,
        build_preferred_middle_split(viewed_pane_ids),
    ));
    let _ = session.add_tab(build_tab(
        unviewed_tab_id,
        "unviewed",
        1,
        build_preferred_middle_split(unviewed_pane_ids),
    ));
    let _ = attach_viewer(&mut session, viewed_tab_id, 80, 24);
    let mut pty_size_by_pane_id = build_carried_pty_sizes(&viewed_pane_ids, &[78, 4, 2], 22);
    pty_size_by_pane_id.extend(build_carried_pty_sizes(&unviewed_pane_ids, &[68, 4, 2], 22));

    session.convert_cell_resize_offsets_to_apply_after_preferred(
        &HashMap::new(),
        &pty_size_by_pane_id,
        PaneSizing::default(),
    );

    assert_eq!(
        list_tab_resize_offsets(&session, viewed_tab_id),
        [555_556, -44_444, -511_111]
    );
    assert_eq!(
        list_tab_resize_offsets(&session, unviewed_tab_id),
        [550_000, -50_000, -500_000]
    );
}

#[test]
fn a_session_with_no_client_drops_the_resize_offsets_that_moved_nothing() {
    // 80 columns, the left pane aiming for 20, ten presses stored `+10` and
    // `-10`, and the panes were drawn at 20 and 60 columns: 18 and 58 inside
    // their borders.
    let mut session = build_empty_session();
    let tab_id = TabId::new();
    let pane_ids = [PaneId::new(), PaneId::new()];
    let mut split = SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        pane_ids.into_iter().map(LayoutNode::Pane).collect(),
    );
    split.weights[0].preferred_cell_count = Some(20);
    split.weights[0].resize_offset_parts_per_million = 10;
    split.weights[1].resize_offset_parts_per_million = -10;
    let _ = session.add_tab(build_tab(tab_id, "detached", 0, LayoutNode::Split(split)));

    session.convert_cell_resize_offsets_to_apply_after_preferred(
        &HashMap::new(),
        &build_carried_pty_sizes(&pane_ids, &[18, 58], 22),
        PaneSizing::default(),
    );

    assert_eq!(list_tab_resize_offsets(&session, tab_id), [0, 0]);
    let layout_solve = solve_layout_with_sizing(
        session.tabs[&tab_id].get_layout_tree(),
        Rect::from_size_at_origin(Size {
            column_count: 80,
            row_count: 24,
        }),
        PaneSizing::default(),
    );
    assert_eq!(
        pane_ids.map(|pane_id| layout_solve
            .find_pane_rect(pane_id)
            .expect("every pane is solved")
            .size
            .column_count),
        [20, 60]
    );
}

/// A session holding a floating pane `horizontal(stack(a active, b), c)`,
/// solved at `40x10`, that two attached clients `[alice, bob]` view from
/// `80x24` with the default view: no zoom, and `a` alone in the focus
/// history. Returns the session, the floating pane id, the client ids and
/// `[a, b, c]`.
fn build_two_client_floating_stack_session() -> (Session, FloatingPaneId, [ClientId; 2], [PaneId; 3])
{
    let mut session = build_empty_session();
    let pane_ids = [PaneId::new(), PaneId::new(), PaneId::new()];
    let solved_size = Size {
        column_count: 40,
        row_count: 10,
    };
    let floating_pane = FloatingPane {
        floating_pane_id: FloatingPaneId::new(),
        layout_area: LayoutArea::from_layout_tree(
            build_stack_beside_pane_tree(pane_ids, 0),
            compute_floating_layout_size(solved_size),
            PaneSizing::default(),
        ),
        desired_size: FloatingPaneSize {
            width: build_cells_dimension(40),
            height: build_cells_dimension(10),
        },
        solved_size,
    };
    let floating_pane_id = floating_pane.get_floating_pane_id();
    let client_ids = [
        attach_viewer(&mut session, TabId::new(), 80, 24),
        attach_viewer(&mut session, TabId::new(), 80, 24),
    ];
    session
        .add_floating_pane(floating_pane, &[])
        .expect("the floating set has room");
    (session, floating_pane_id, client_ids, pane_ids)
}

/// The solve `client_id` draws `floating_pane_id` with
/// ([`Session::compute_client_floating_pane_solve`]).
fn read_client_floating_pane_solve(
    session: &Session,
    client_id: ClientId,
    floating_pane_id: FloatingPaneId,
) -> Option<&LayoutSolve> {
    let client = session
        .clients
        .get_client_by_id(client_id)
        .expect("the client is attached");
    session.compute_client_floating_pane_solve(client, floating_pane_id)
}

/// The `40x9` rows below the strip of the `40x10` floating pane of
/// [`build_two_client_floating_stack_session`].
const TEST_FLOATING_LAYOUT_SIZE: Size = Size {
    column_count: 40,
    row_count: 9,
};

#[test]
fn a_client_with_the_default_view_draws_the_floating_panes_own_solve_with_no_copy() {
    let (session, floating_pane_id, [alice_client_id, _], _) =
        build_two_client_floating_stack_session();
    let (_, floating_pane) = session
        .floating_set
        .find_floating_pane_by_id(floating_pane_id)
        .expect("the floating pane");

    assert!(std::ptr::eq(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id)
            .expect("alice views the floating pane"),
        floating_pane.get_layout_solve()
    ));
}

#[test]
fn a_tree_edit_of_one_floating_pane_keeps_each_clients_kept_solve_of_another_floating_pane() {
    let (mut session, stack_floating_pane_id, [alice_client_id, _], pane_ids) =
        build_two_client_floating_stack_session();
    let [_, second_stack_pane_id, _] = pane_ids;
    let logs_floating_pane = build_floating_pane(PaneId::new());
    let logs_floating_pane_id = logs_floating_pane.get_floating_pane_id();
    let logs_layout_tree = logs_floating_pane.layout_area.layout.clone();
    session
        .add_floating_pane(logs_floating_pane, &[])
        .expect("the floating set has room");
    get_attached_client_mut(&mut session, alice_client_id)
        .update_floating_pane_focused_pane(stack_floating_pane_id, second_stack_pane_id);
    let alice_stack_solve = solve_tree_at(
        &build_stack_beside_pane_tree(pane_ids, 1),
        TEST_FLOATING_LAYOUT_SIZE,
        PaneSizing::default(),
    );
    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, stack_floating_pane_id),
        Some(&alice_stack_solve)
    );

    let _ = session.update_floating_pane_layout(logs_floating_pane_id, logs_layout_tree);

    let alice_client = session
        .clients
        .get_client_by_id(alice_client_id)
        .expect("alice is attached");
    assert_eq!(
        alice_client.get_own_floating_pane_solve(stack_floating_pane_id, || None),
        Some(&alice_stack_solve),
        "an edit of another floating pane keeps alice's solve"
    );

    let _ = session.update_floating_pane_layout(
        stack_floating_pane_id,
        build_stack_beside_pane_tree(pane_ids, 0),
    );

    let alice_client = session
        .clients
        .get_client_by_id(alice_client_id)
        .expect("alice is attached");
    assert_eq!(
        alice_client.get_own_floating_pane_solve(stack_floating_pane_id, || None),
        None,
        "an edit of the floating pane empties alice's solve of it"
    );
}

#[test]
fn one_clients_focus_history_and_zoom_inside_a_floating_pane_leave_the_other_clients_solve_as_it_is(
) {
    let (mut session, floating_pane_id, [alice_client_id, bob_client_id], pane_ids) =
        build_two_client_floating_stack_session();
    let [_, second_stack_pane_id, side_pane_id] = pane_ids;
    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &build_stack_beside_pane_tree(pane_ids, 0),
            TEST_FLOATING_LAYOUT_SIZE,
            PaneSizing::default()
        ))
    );
    get_attached_client_mut(&mut session, alice_client_id)
        .update_floating_pane_focused_pane(floating_pane_id, second_stack_pane_id);

    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &build_stack_beside_pane_tree(pane_ids, 1),
            TEST_FLOATING_LAYOUT_SIZE,
            PaneSizing::default()
        ))
    );
    assert_eq!(
        read_client_floating_pane_solve(&session, bob_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &build_stack_beside_pane_tree(pane_ids, 0),
            TEST_FLOATING_LAYOUT_SIZE,
            PaneSizing::default()
        ))
    );

    replace_client_fields(
        &mut session,
        alice_client_id,
        &[(
            "floating_pane_view_by_floating_pane_id",
            serde_json::to_value(HashMap::from([(
                floating_pane_id,
                FloatingPaneView {
                    zoomed_pane_id: Some(side_pane_id),
                    ..build_default_floating_pane_view(false, side_pane_id)
                },
            )]))
            .expect("the views encode"),
        )],
    );

    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id),
        Some(&solve_layout_with_mode(
            &build_stack_beside_pane_tree(pane_ids, 0),
            LayoutMode::Fullscreen {
                focused_pane_id: side_pane_id,
            },
            Rect::from_size_at_origin(TEST_FLOATING_LAYOUT_SIZE),
            PaneSizing::default(),
        ))
    );
    assert_eq!(
        read_client_floating_pane_solve(&session, bob_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &build_stack_beside_pane_tree(pane_ids, 0),
            TEST_FLOATING_LAYOUT_SIZE,
            PaneSizing::default()
        ))
    );
}

#[test]
fn a_floating_panes_new_size_and_the_new_pane_sizing_reach_each_clients_next_solve() {
    let (mut session, floating_pane_id, [alice_client_id, bob_client_id], pane_ids) =
        build_two_client_floating_stack_session();
    let [_, second_stack_pane_id, _] = pane_ids;
    let second_member_tree = build_stack_beside_pane_tree(pane_ids, 1);
    get_attached_client_mut(&mut session, alice_client_id)
        .update_floating_pane_focused_pane(floating_pane_id, second_stack_pane_id);
    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &second_member_tree,
            TEST_FLOATING_LAYOUT_SIZE,
            PaneSizing::default()
        ))
    );

    // A `30x10` floating viewport caps the `40x10` floating pane at `27x9`:
    // its tree is solved at `27x8`.
    for client_id in [alice_client_id, bob_client_id] {
        get_attached_client_mut(&mut session, client_id).update_pane_area(Some(
            PaneArea::Reported(Size {
                column_count: 30,
                row_count: 10,
            }),
        ));
    }
    assert_eq!(session.update_floating_pane_sizes(), vec![]);
    let small_layout_size = Size {
        column_count: 27,
        row_count: 8,
    };
    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &second_member_tree,
            small_layout_size,
            PaneSizing::default()
        ))
    );

    let gapped_pane_sizing = PaneSizing {
        gap_cell_count: 1,
        ..PaneSizing::default()
    };
    let _ = session.update_pane_sizing(gapped_pane_sizing);
    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, floating_pane_id),
        Some(&solve_tree_at(
            &second_member_tree,
            small_layout_size,
            gapped_pane_sizing
        ))
    );
}

#[test]
fn a_floating_pane_the_session_does_not_hold_or_the_client_holds_no_view_of_has_no_client_solve() {
    let (mut session, floating_pane_id, [alice_client_id, bob_client_id], _) =
        build_two_client_floating_stack_session();
    replace_client_fields(
        &mut session,
        bob_client_id,
        &[(
            "floating_pane_view_by_floating_pane_id",
            serde_json::json!({}),
        )],
    );

    assert_eq!(
        read_client_floating_pane_solve(&session, alice_client_id, FloatingPaneId::new()),
        None
    );
    assert_eq!(
        read_client_floating_pane_solve(&session, bob_client_id, floating_pane_id),
        None
    );
}

/// Tab `1` changed for client `a`, then tab `2` changed for client `b` with
/// the tab bar, the pane sizing and the pane attention, and each client's
/// presence changed: the merge lists both tabs, both clients in both client
/// sets, and sets all three flags. The floating set stays unchanged.
#[test]
fn merge_view_changes_joins_both_sets_and_keeps_each_flag_either_side_set() {
    let first_tab_id = TabId::new();
    let second_tab_id = TabId::new();
    let first_client_id = ClientId::new();
    let second_client_id = ClientId::new();
    let mut view_changes = SessionViewChanges {
        layout_changed_tab_ids: BTreeSet::from([first_tab_id]),
        changed_client_ids: BTreeSet::from([first_client_id]),
        presence_changed_client_ids: BTreeSet::from([first_client_id]),
        ..SessionViewChanges::default()
    };

    view_changes.merge_view_changes(SessionViewChanges {
        layout_changed_tab_ids: BTreeSet::from([second_tab_id]),
        changed_client_ids: BTreeSet::from([second_client_id]),
        presence_changed_client_ids: BTreeSet::from([second_client_id]),
        is_tab_bar_changed: true,
        is_floating_set_changed: false,
        is_pane_sizing_changed: true,
        is_attention_changed: true,
    });

    assert_eq!(
        view_changes,
        SessionViewChanges {
            layout_changed_tab_ids: BTreeSet::from([first_tab_id, second_tab_id]),
            changed_client_ids: BTreeSet::from([first_client_id, second_client_id]),
            presence_changed_client_ids: BTreeSet::from([first_client_id, second_client_id]),
            is_tab_bar_changed: true,
            is_floating_set_changed: false,
            is_pane_sizing_changed: true,
            is_attention_changed: true,
        }
    );
}

/// A bell attention raised `raised_at_seconds` seconds after the Unix epoch.
fn build_bell_attention(raised_at_seconds: u64) -> Attention {
    Attention::from_pending_reason(
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(raised_at_seconds),
        koshi_core::attention::PendingAttentionReason {
            reason: AttentionReason::Bell,
            withdrawable_notification_id: None,
        },
    )
}

/// A session with tab `a` and tab `b`, each holding the one pane it was
/// created with, and its view changes taken. Returns the session, then each
/// tab id with its pane id.
fn build_session_with_two_tabs() -> (Session, (TabId, PaneId), (TabId, PaneId)) {
    let mut session = build_empty_session();
    let a_tab_events = commit_test_tab(&mut session, "a".to_string());
    let b_tab_events = commit_test_tab(&mut session, "b".to_string());
    let _ = session.take_view_changes();
    (
        session,
        (
            get_created_tab_id(&a_tab_events),
            get_created_pane_id(&a_tab_events),
        ),
        (
            get_created_tab_id(&b_tab_events),
            get_created_pane_id(&b_tab_events),
        ),
    )
}

/// The view changes that list an attention change and nothing else.
fn build_attention_view_changes() -> SessionViewChanges {
    SessionViewChanges {
        is_attention_changed: true,
        ..SessionViewChanges::default()
    }
}

#[test]
fn list_held_panes_lists_every_pane_in_pane_id_order_with_whether_it_waits() {
    let (mut session, (_, a_pane_id), (_, b_pane_id)) = build_session_with_two_tabs();
    let _ = session.set_pane_attention(b_pane_id, Some(build_bell_attention(1)));
    let mut expected_held_panes = vec![
        HeldPane {
            pane_id: a_pane_id,
            is_waiting: false,
        },
        HeldPane {
            pane_id: b_pane_id,
            is_waiting: true,
        },
    ];
    expected_held_panes.sort_by_key(|held_pane| held_pane.pane_id);

    assert_eq!(session.list_held_panes(), expected_held_panes);
}

#[test]
fn raising_attention_on_a_pane_that_waits_for_nobody_records_an_attention_change() {
    let (mut session, (_, a_pane_id), _) = build_session_with_two_tabs();

    assert_eq!(
        session.set_pane_attention(a_pane_id, Some(build_bell_attention(1))),
        None
    );

    assert_eq!(session.take_view_changes(), build_attention_view_changes());
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(a_pane_id)
            .expect("the pane has a record")
            .attention,
        Some(build_bell_attention(1))
    );
}

#[test]
fn replacing_the_attention_of_a_waiting_pane_records_no_attention_change() {
    let (mut session, (_, a_pane_id), _) = build_session_with_two_tabs();
    let _ = session.set_pane_attention(a_pane_id, Some(build_bell_attention(1)));
    let _ = session.take_view_changes();

    assert_eq!(
        session.set_pane_attention(a_pane_id, Some(build_bell_attention(2))),
        Some(build_bell_attention(1))
    );

    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

#[test]
fn clearing_a_waiting_pane_records_an_attention_change_and_clearing_it_again_records_none() {
    let (mut session, (_, a_pane_id), _) = build_session_with_two_tabs();
    let _ = session.set_pane_attention(a_pane_id, Some(build_bell_attention(1)));
    let _ = session.take_view_changes();

    assert_eq!(
        session.set_pane_attention(a_pane_id, None),
        Some(build_bell_attention(1))
    );
    assert_eq!(session.take_view_changes(), build_attention_view_changes());

    assert_eq!(session.set_pane_attention(a_pane_id, None), None);
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

#[test]
fn setting_attention_on_a_pane_the_session_does_not_hold_changes_nothing() {
    let (mut session, _, _) = build_session_with_two_tabs();

    assert_eq!(
        session.set_pane_attention(PaneId::new(), Some(build_bell_attention(1))),
        None
    );

    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

#[test]
fn removing_a_waiting_pane_record_records_an_attention_change_and_a_quiet_one_records_none() {
    let (mut session, (_, a_pane_id), (_, b_pane_id)) = build_session_with_two_tabs();
    let _ = session.set_pane_attention(a_pane_id, Some(build_bell_attention(1)));
    let _ = session.take_view_changes();

    assert_eq!(
        session
            .remove_pane_record(a_pane_id)
            .map(|pane_record| pane_record.attention),
        Some(Some(build_bell_attention(1)))
    );
    assert_eq!(session.take_view_changes(), build_attention_view_changes());

    assert_eq!(
        session
            .remove_pane_record(b_pane_id)
            .map(|pane_record| pane_record.attention),
        Some(None)
    );
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());

    assert_eq!(
        session
            .remove_pane_record(b_pane_id)
            .map(|pane_record| pane_record.attention),
        None
    );
    assert_eq!(session.take_view_changes(), SessionViewChanges::default());
}

/// The waiting pane `logs` joins tab `a`, leaves it, then joins tab `b`: each
/// of the three writes records an attention change. Tab `b` then swaps its
/// two panes and still holds `logs`, and the quiet pane `notes` joins tab
/// `a`: neither write records one.
#[test]
fn a_layout_write_records_an_attention_change_only_when_its_tab_starts_or_stops_holding_a_waiting_pane(
) {
    let (mut session, (a_tab_id, a_pane_id), (b_tab_id, b_pane_id)) = build_session_with_two_tabs();
    let (logs_pane_id, notes_pane_id) = (PaneId::new(), PaneId::new());
    for pane_id in [logs_pane_id, notes_pane_id] {
        session
            .panes
            .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
            .expect("unique pane id");
    }
    let _ = session.set_pane_attention(logs_pane_id, Some(build_bell_attention(1)));
    let _ = session.take_view_changes();
    let build_side_by_side_layout = |left_pane_id: PaneId, right_pane_id: PaneId| {
        LayoutNode::Split(SplitNode::with_equal_weights(
            SplitDirection::Horizontal,
            vec![
                LayoutNode::Pane(left_pane_id),
                LayoutNode::Pane(right_pane_id),
            ],
        ))
    };

    let _ = session.update_tab_layout(a_tab_id, build_side_by_side_layout(a_pane_id, logs_pane_id));
    assert!(session.take_view_changes().is_attention_changed);
    let _ = session.update_tab_layout(a_tab_id, LayoutNode::Pane(a_pane_id));
    assert!(session.take_view_changes().is_attention_changed);
    let _ = session.update_tab_layout(b_tab_id, build_side_by_side_layout(b_pane_id, logs_pane_id));
    assert!(session.take_view_changes().is_attention_changed);

    let _ = session.update_tab_layout(b_tab_id, build_side_by_side_layout(logs_pane_id, b_pane_id));
    assert!(!session.take_view_changes().is_attention_changed);
    let _ = session.update_tab_layout(
        a_tab_id,
        build_side_by_side_layout(a_pane_id, notes_pane_id),
    );
    assert!(!session.take_view_changes().is_attention_changed);
}

#[test]
fn closing_a_tab_that_holds_a_waiting_pane_records_an_attention_change() {
    let (mut session, (a_tab_id, a_pane_id), (b_tab_id, _)) = build_session_with_two_tabs();
    let _ = session.set_pane_attention(a_pane_id, Some(build_bell_attention(1)));
    let _ = session.take_view_changes();

    let _ = close_tab(&mut session, b_tab_id);
    assert!(!session.take_view_changes().is_attention_changed);

    let _ = close_tab(&mut session, a_tab_id);
    assert!(session.take_view_changes().is_attention_changed);
}

#[test]
fn a_floating_pane_takes_the_size_of_the_clients_that_show_it_and_of_every_client_while_none_does()
{
    let mut session = build_empty_session();
    let mut floating_pane = build_floating_pane(PaneId::new());
    floating_pane.desired_size = FloatingPaneSize {
        width: build_percent_dimension(60),
        height: build_percent_dimension(60),
    };
    let floating_pane_id = floating_pane.get_floating_pane_id();
    let wide_client_id = attach_viewer(&mut session, TabId::new(), 120, 42);
    let narrow_client_id = attach_viewer(&mut session, TabId::new(), 80, 24);
    session
        .add_floating_pane(floating_pane, &[])
        .expect("the floating set has room");
    let read_solved_size = |session: &Session| {
        let (_, floating_pane) = session
            .floating_set
            .find_floating_pane_by_id(floating_pane_id)
            .expect("the floating pane");
        floating_pane.get_solved_size()
    };

    // No client shows it: the narrow `80x22` pane area of every client counts.
    let _ = session.update_floating_pane_sizes();
    assert_eq!(
        read_solved_size(&session),
        Size {
            column_count: 48,
            row_count: 13,
        }
    );

    // Only the wide client shows it: its `120x40` pane area alone counts.
    assert!(
        get_attached_client_mut(&mut session, wide_client_id).focus_floating_pane(floating_pane_id)
    );
    let _ = session.update_floating_pane_sizes();
    assert_eq!(
        read_solved_size(&session),
        Size {
            column_count: 72,
            row_count: 24,
        }
    );
    assert_eq!(
        session.compute_floating_pane_viewport(floating_pane_id),
        Some(Size {
            column_count: 120,
            row_count: 40,
        })
    );

    // The narrow client shows it too: the floating pane fits inside both.
    assert!(get_attached_client_mut(&mut session, narrow_client_id)
        .focus_floating_pane(floating_pane_id));
    let _ = session.update_floating_pane_sizes();
    assert_eq!(
        read_solved_size(&session),
        Size {
            column_count: 48,
            row_count: 13,
        }
    );
}

#[test]
fn a_new_floating_pane_with_no_client_attached_takes_its_size_from_the_last_pane_area() {
    let tab_id = TabId::new();
    let mut session = build_empty_session();
    let sixty_percent_size = FloatingPaneSize {
        width: build_percent_dimension(60),
        height: build_percent_dimension(60),
    };
    let client_id = attach_viewer(&mut session, tab_id, 120, 42);
    session.detach_client(client_id);

    assert_eq!(
        session.compute_new_floating_pane_size(sixty_percent_size, None),
        Size {
            column_count: 72,
            row_count: 24,
        }
    );

    // A client that is attached with no room for a pane gives the minimum, not
    // the last pane area.
    let _ = attach_viewer_with_pane_area(&mut session, tab_id, 120, 42, Some(PaneArea::Starving));
    assert_eq!(
        session.compute_new_floating_pane_size(sixty_percent_size, None),
        compute_floating_pane_minimum_size(compute_border_inclusive_minimum(
            session.pane_sizing.minimum_size
        ))
    );
}

#[test]
fn a_new_floating_pane_takes_the_size_of_the_client_that_shows_it() {
    let mut session = build_empty_session();
    let wide_client_id = attach_viewer(&mut session, TabId::new(), 120, 42);
    let _ = attach_viewer(&mut session, TabId::new(), 80, 24);
    let sixty_percent_size = FloatingPaneSize {
        width: build_percent_dimension(60),
        height: build_percent_dimension(60),
    };

    assert_eq!(
        session.compute_new_floating_pane_size(sixty_percent_size, Some(wide_client_id)),
        Size {
            column_count: 72,
            row_count: 24,
        }
    );
    assert_eq!(
        session.compute_new_floating_pane_size(sixty_percent_size, None),
        Size {
            column_count: 48,
            row_count: 13,
        }
    );
}
