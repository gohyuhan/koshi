//! Tests for the saved-view store: what a minted token takes back, that it
//! takes it back once, what an unminted token finds, when a filed view stops
//! standing, what happens past the record count, what a second save for one
//! client files, what `forget` leaves behind, how an untouched view
//! round-trips, which saved view records a save drops, which attached
//! client a token finds, what a presented token finds and takes back
//! while it stands, and when the view a client left stops standing.

use koshi_core::geometry::{FloatingPanePosition, Point, Size, DEFAULT_FLOATING_PANE_SIZE};
use koshi_core::ids::SessionId;
use koshi_session::client::{ClientOrigin, ClientRegistry};
use koshi_session::session::pane_ops::{commit_new_floating_pane, NewPaneSpec};
use koshi_session::session::state::{FloatingPane, Session};

use super::*;

/// A fixed point on the clock, `elapsed_seconds` seconds after the epoch.
fn build_system_time_at_seconds(elapsed_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(elapsed_seconds)
}

/// A client with `client_id`, viewing `active_tab_id`, with no focused pane, no
/// zoomed pane and no pane scrolled up.
fn build_client(client_id: ClientId, active_tab_id: TabId) -> Client {
    Client::from_attachment(
        client_id,
        SessionId::new(),
        build_system_time_at_seconds(0),
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        active_tab_id,
        ClientOrigin::Local { is_same_user: true },
        "C-calm-otter".to_string(),
        1,
    )
}

/// One floating pane per pane of `pane_ids`, in that order, each holding its
/// pane alone at the default size, solved to `48x13`.
fn build_floating_panes(pane_ids: &[PaneId]) -> Vec<FloatingPane> {
    let mut session = Session::from_identity_and_client_registry(
        SessionId::new(),
        "s".to_owned(),
        build_system_time_at_seconds(0),
        ClientRegistry::new(),
    );
    for &pane_id in pane_ids {
        commit_new_floating_pane(
            &mut session,
            pane_id,
            DEFAULT_FLOATING_PANE_SIZE,
            Size {
                column_count: 48,
                row_count: 13,
            },
            None,
            NewPaneSpec::default(),
        )
        .expect("the floating set has room");
    }
    session.floating_set.list_floating_panes().to_vec()
}

#[test]
fn a_minted_token_takes_back_every_part_of_the_saved_view() {
    let tab_id = TabId::new();
    let other_tab_id = TabId::new();
    let (earlier_focused_pane_id, focused_pane_id) = (PaneId::new(), PaneId::new());
    let zoomed_pane_id = PaneId::new();
    let scrolled_pane_id = PaneId::new();
    let (htop_pane_id, logs_pane_id) = (PaneId::new(), PaneId::new());
    let floating_panes = build_floating_panes(&[htop_pane_id, logs_pane_id]);
    let (minimized_floating_pane_id, focused_floating_pane_id) = (
        floating_panes[0].get_floating_pane_id(),
        floating_panes[1].get_floating_pane_id(),
    );

    let mut client = build_client(ClientId::new(), tab_id);
    client.update_focused_pane(tab_id, earlier_focused_pane_id);
    client.update_focused_pane(tab_id, focused_pane_id);
    client.update_focused_pane(other_tab_id, zoomed_pane_id);
    client.zoom_pane(other_tab_id, zoomed_pane_id);
    client.set_scroll_offset(scrolled_pane_id, 7);
    for floating_pane in &floating_panes {
        client.add_floating_pane_view(floating_pane, FloatingPanePosition::Default);
        assert!(client.focus_floating_pane(floating_pane.get_floating_pane_id()));
    }
    assert!(client.minimize_floating_pane(minimized_floating_pane_id));
    client.pin_floating_pane(focused_floating_pane_id, Point { column: 4, row: 2 });

    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    let saved_view = saved_view_store
        .take_saved_view(&resume_token, build_system_time_at_seconds(101))
        .expect("the filed view");
    assert_eq!(saved_view.active_tab_id, tab_id);
    assert_eq!(
        saved_view.focus_history_by_tab_id,
        HashMap::from([
            (tab_id, vec![focused_pane_id, earlier_focused_pane_id]),
            (other_tab_id, vec![zoomed_pane_id]),
        ])
    );
    assert_eq!(
        saved_view.zoomed_pane_id_by_tab_id,
        HashMap::from([(other_tab_id, zoomed_pane_id)])
    );
    assert_eq!(
        saved_view.scroll_offset_by_pane_id,
        HashMap::from([(scrolled_pane_id, 7)])
    );
    assert_eq!(
        saved_view.floating_pane_view_by_floating_pane_id,
        HashMap::from([
            (
                minimized_floating_pane_id,
                FloatingPaneView {
                    position: FloatingPanePosition::Default,
                    is_minimized: true,
                    focus_history: vec![htop_pane_id],
                    zoomed_pane_id: None,
                },
            ),
            (
                focused_floating_pane_id,
                FloatingPaneView {
                    position: FloatingPanePosition::Pinned(Point { column: 4, row: 2 }),
                    is_minimized: false,
                    focus_history: vec![logs_pane_id],
                    zoomed_pane_id: None,
                },
            ),
        ])
    );
    assert_eq!(
        saved_view.shown_floating_pane_ids,
        [focused_floating_pane_id]
    );
}

#[test]
fn presenting_the_same_token_twice_takes_the_view_back_once() {
    let tab_id = TabId::new();
    let client = build_client(ClientId::new(), tab_id);
    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store
            .take_saved_view(&resume_token, build_system_time_at_seconds(101))
            .map(|saved_view| saved_view.active_tab_id),
        Some(tab_id)
    );
    assert_eq!(
        saved_view_store.take_saved_view(&resume_token, build_system_time_at_seconds(102)),
        None
    );
}

#[test]
fn a_token_nobody_minted_takes_back_nothing() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    let unminted_resume_token = ConnectionToken::generate();
    assert_eq!(
        saved_view_store.take_saved_view(&unminted_resume_token, build_system_time_at_seconds(101)),
        None
    );
}

#[test]
fn a_filed_view_stands_for_twenty_four_hours() {
    assert_eq!(SAVED_VIEW_LIFETIME_DURATION, Duration::from_secs(86_400));
    let tab_id = TabId::new();
    let client = build_client(ClientId::new(), tab_id);

    let mut standing_view_store = SavedViewStore::default();
    let resume_token = standing_view_store.mint_resume_token(client.get_client_id());
    standing_view_store.save_client_view(&client, build_system_time_at_seconds(100));
    assert_eq!(
        standing_view_store
            .take_saved_view(&resume_token, build_system_time_at_seconds(86_499))
            .map(|saved_view| saved_view.active_tab_id),
        Some(tab_id)
    );

    let mut expired_view_store = SavedViewStore::default();
    let resume_token = expired_view_store.mint_resume_token(client.get_client_id());
    expired_view_store.save_client_view(&client, build_system_time_at_seconds(100));
    assert_eq!(
        expired_view_store.take_saved_view(&resume_token, build_system_time_at_seconds(86_501)),
        None
    );
}

#[test]
fn filing_a_thirty_third_view_drops_the_first_one_filed() {
    let mut saved_view_store = SavedViewStore::default();
    let mut resume_tokens = Vec::new();
    let mut tab_ids = Vec::new();
    for _ in 0..33 {
        let tab_id = TabId::new();
        let client = build_client(ClientId::new(), tab_id);
        resume_tokens.push(saved_view_store.mint_resume_token(client.get_client_id()));
        tab_ids.push(tab_id);
        saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));
    }
    assert_eq!(saved_view_store.saved_view_records.len(), 32);

    assert_eq!(
        saved_view_store
            .take_saved_view(&resume_tokens[32], build_system_time_at_seconds(101))
            .map(|saved_view| saved_view.active_tab_id),
        Some(tab_ids[32])
    );
    assert_eq!(
        saved_view_store.take_saved_view(&resume_tokens[0], build_system_time_at_seconds(101)),
        None
    );
    for record_index in 1..32 {
        assert_eq!(
            saved_view_store
                .take_saved_view(
                    &resume_tokens[record_index],
                    build_system_time_at_seconds(101)
                )
                .map(|saved_view| saved_view.active_tab_id),
            Some(tab_ids[record_index])
        );
    }
}

#[test]
fn a_second_save_for_one_client_files_nothing() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    saved_view_store.mint_resume_token(client.get_client_id());

    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(101));

    assert_eq!(saved_view_store.saved_view_records.len(), 1);
}

#[test]
fn minting_again_for_one_client_leaves_the_earlier_token_taking_back_nothing() {
    let tab_id = TabId::new();
    let client = build_client(ClientId::new(), tab_id);
    let mut saved_view_store = SavedViewStore::default();
    let earlier_resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    let latest_resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store.saved_view_records.len(),
        1,
        "one save files one record"
    );
    assert_eq!(
        saved_view_store.take_saved_view(&earlier_resume_token, build_system_time_at_seconds(101)),
        None
    );
    assert_eq!(
        saved_view_store
            .take_saved_view(&latest_resume_token, build_system_time_at_seconds(101))
            .map(|saved_view| saved_view.active_tab_id),
        Some(tab_id)
    );
}

#[test]
fn forgetting_a_client_leaves_its_minted_token_taking_back_nothing() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());

    saved_view_store.forget_client_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert!(saved_view_store.saved_view_records.is_empty());
    assert_eq!(
        saved_view_store.take_saved_view(&resume_token, build_system_time_at_seconds(101)),
        None
    );
}

/// The last time this platform's clock holds, to within one second. The walk
/// starts at the epoch with a step of 2^62 seconds and halves the step on
/// every pass: a pass takes the step when the clock accepts it and skips it
/// when it does not. After 63 passes the walk is inside one second of the end.
fn find_clock_end() -> SystemTime {
    let mut current_time = SystemTime::UNIX_EPOCH;
    let mut time_step = Duration::from_secs(1 << 62);
    while time_step >= Duration::from_secs(1) {
        if let Some(candidate_time) = current_time.checked_add(time_step) {
            current_time = candidate_time;
        }
        time_step /= 2;
    }
    current_time
}

#[test]
fn a_clock_too_near_its_end_to_hold_the_lifetime_files_nothing_and_drops_the_hash() {
    let clock_end = find_clock_end();
    assert_eq!(
        clock_end.checked_add(SAVED_VIEW_LIFETIME_DURATION),
        None,
        "the walk stopped short of the clock's end"
    );

    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, clock_end);

    assert!(saved_view_store.saved_view_records.is_empty());
    assert!(saved_view_store
        .connection_token_hash_by_client_id
        .is_empty());
    assert_eq!(
        saved_view_store.take_saved_view(&resume_token, build_system_time_at_seconds(100)),
        None
    );
}

#[test]
fn a_client_that_touched_nothing_takes_back_its_tab_and_an_empty_view() {
    let tab_id = TabId::new();
    let client = build_client(ClientId::new(), tab_id);
    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store.take_saved_view(&resume_token, build_system_time_at_seconds(101)),
        Some(SavedView {
            client_id: client.get_client_id(),
            color_index: 1,
            label: "C-calm-otter".to_string(),
            active_tab_id: tab_id,
            focus_history_by_tab_id: HashMap::new(),
            zoomed_pane_id_by_tab_id: HashMap::new(),
            scroll_offset_by_pane_id: HashMap::new(),
            floating_pane_view_by_floating_pane_id: HashMap::new(),
            shown_floating_pane_ids: Vec::new(),
            unannounced_arrival: None,
            last_taken_request_id: 0,
        })
    );
}

#[test]
fn a_view_taken_at_the_exact_second_it_stops_standing_takes_back_nothing() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store.take_saved_view(&resume_token, build_system_time_at_seconds(86_500)),
        None
    );
    assert_eq!(saved_view_store.saved_view_records.len(), 0);
}

#[test]
fn filing_a_view_drops_the_records_that_stopped_standing() {
    let stale_client = build_client(ClientId::new(), TabId::new());
    let fresh_tab_id = TabId::new();
    let fresh_client = build_client(ClientId::new(), fresh_tab_id);
    let mut saved_view_store = SavedViewStore::default();

    let stale_resume_token = saved_view_store.mint_resume_token(stale_client.get_client_id());
    saved_view_store.save_client_view(&stale_client, build_system_time_at_seconds(100));
    let fresh_resume_token = saved_view_store.mint_resume_token(fresh_client.get_client_id());
    saved_view_store.save_client_view(&fresh_client, build_system_time_at_seconds(86_500));

    assert_eq!(saved_view_store.saved_view_records.len(), 1);
    assert_eq!(
        saved_view_store.take_saved_view(&stale_resume_token, build_system_time_at_seconds(86_500)),
        None
    );
    assert_eq!(
        saved_view_store
            .take_saved_view(&fresh_resume_token, build_system_time_at_seconds(86_500))
            .map(|saved_view| saved_view.active_tab_id),
        Some(fresh_tab_id)
    );
}

#[test]
fn a_token_finds_the_still_attached_client_its_attach_minted_and_changes_nothing() {
    let first_client_id = ClientId::new();
    let second_client_id = ClientId::new();
    let mut saved_view_store = SavedViewStore::default();
    let first_resume_token = saved_view_store.mint_resume_token(first_client_id);
    let second_resume_token = saved_view_store.mint_resume_token(second_client_id);

    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&first_resume_token),
        Some(first_client_id)
    );
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&second_resume_token),
        Some(second_client_id)
    );
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&first_resume_token),
        Some(first_client_id)
    );
    assert_eq!(saved_view_store.connection_token_hash_by_client_id.len(), 2);
}

#[test]
fn a_token_finds_no_client_once_unminted_replaced_filed_or_forgotten() {
    let mut saved_view_store = SavedViewStore::default();
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&ConnectionToken::generate()),
        None
    );

    let replaced_client_id = ClientId::new();
    let replaced_resume_token = saved_view_store.mint_resume_token(replaced_client_id);
    saved_view_store.mint_resume_token(replaced_client_id);
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&replaced_resume_token),
        None
    );

    let filed_client = build_client(ClientId::new(), TabId::new());
    let filed_resume_token = saved_view_store.mint_resume_token(filed_client.get_client_id());
    saved_view_store.save_client_view(&filed_client, build_system_time_at_seconds(100));
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&filed_resume_token),
        None
    );

    let forgotten_client_id = ClientId::new();
    let forgotten_resume_token = saved_view_store.mint_resume_token(forgotten_client_id);
    saved_view_store.forget_client_resume_token(forgotten_client_id);
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&forgotten_resume_token),
        None
    );
}

#[test]
fn a_presented_token_finds_its_client_until_it_is_released() {
    let client_id = ClientId::new();
    let presented_token = ConnectionToken::generate();
    let mut saved_view_store = SavedViewStore::default();

    saved_view_store.hold_presented_token(client_id, &presented_token);
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&presented_token),
        Some(client_id)
    );

    saved_view_store.release_presented_token(client_id);
    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&presented_token),
        None
    );
}

#[test]
fn a_view_saved_while_a_presented_token_stands_is_taken_back_once_by_either_token() {
    for is_presented_token_first in [true, false] {
        let mut client = build_client(ClientId::new(), TabId::new());
        client.set_unannounced_arrival(Some(ArrivalNotice::Reconnected));
        let mut saved_view_store = SavedViewStore::default();
        let minted_token = saved_view_store.mint_resume_token(client.get_client_id());
        let presented_token = ConnectionToken::generate();
        saved_view_store.hold_presented_token(client.get_client_id(), &presented_token);
        saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));
        let (first_token, second_token) = if is_presented_token_first {
            (&presented_token, &minted_token)
        } else {
            (&minted_token, &presented_token)
        };

        let first_view = saved_view_store
            .take_saved_view(first_token, build_system_time_at_seconds(101))
            .map(|saved_view| (saved_view.active_tab_id, saved_view.unannounced_arrival));
        let second_view =
            saved_view_store.take_saved_view(second_token, build_system_time_at_seconds(101));

        assert_eq!(
            first_view,
            Some((client.get_active_tab_id(), Some(ArrivalNotice::Reconnected))),
            "presented token first: {is_presented_token_first}"
        );
        assert_eq!(
            second_view, None,
            "presented token first: {is_presented_token_first}"
        );
        assert_eq!(
            saved_view_store.find_client_id_by_resume_token(&presented_token),
            None,
            "presented token first: {is_presented_token_first}"
        );
    }
}

#[test]
fn a_client_holding_only_a_presented_token_files_its_view_under_it() {
    let client = build_client(ClientId::new(), TabId::new());
    let presented_token = ConnectionToken::generate();
    let mut saved_view_store = SavedViewStore::default();
    saved_view_store.hold_presented_token(client.get_client_id(), &presented_token);

    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store
            .take_saved_view(&presented_token, build_system_time_at_seconds(101))
            .map(|saved_view| saved_view.active_tab_id),
        Some(client.get_active_tab_id())
    );
}

#[test]
fn forget_drops_the_presented_token_with_the_minted_one() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    let minted_token = saved_view_store.mint_resume_token(client.get_client_id());
    let presented_token = ConnectionToken::generate();
    saved_view_store.hold_presented_token(client.get_client_id(), &presented_token);

    saved_view_store.forget_client_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store.find_client_id_by_resume_token(&presented_token),
        None
    );
    assert_eq!(
        saved_view_store.take_saved_view(&presented_token, build_system_time_at_seconds(101)),
        None
    );
    assert_eq!(
        saved_view_store.take_saved_view(&minted_token, build_system_time_at_seconds(101)),
        None
    );
}

#[test]
fn a_view_saved_after_its_minted_token_is_forgotten_files_under_the_presented_token_alone() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    let minted_token = saved_view_store.mint_resume_token(client.get_client_id());
    let presented_token = ConnectionToken::generate();
    saved_view_store.hold_presented_token(client.get_client_id(), &presented_token);

    saved_view_store.forget_minted_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    assert_eq!(
        saved_view_store.take_saved_view(&minted_token, build_system_time_at_seconds(101)),
        None
    );
    assert_eq!(
        saved_view_store
            .take_saved_view(&presented_token, build_system_time_at_seconds(101))
            .map(|saved_view| saved_view.active_tab_id),
        Some(client.get_active_tab_id())
    );
}

#[test]
fn the_view_a_client_left_stops_standing_24_hours_after_it_was_filed() {
    let client = build_client(ClientId::new(), TabId::new());
    let other_client_id = ClientId::new();
    let mut saved_view_store = SavedViewStore::default();
    saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));
    let expires_at = build_system_time_at_seconds(100 + 24 * 60 * 60);

    assert_eq!(
        saved_view_store.find_view_expiry_by_client_id(
            client.get_client_id(),
            build_system_time_at_seconds(100)
        ),
        Some(expires_at)
    );
    assert_eq!(
        saved_view_store.find_view_expiry_by_client_id(
            client.get_client_id(),
            expires_at - Duration::from_secs(1)
        ),
        Some(expires_at)
    );
    assert_eq!(
        saved_view_store.find_view_expiry_by_client_id(client.get_client_id(), expires_at),
        None
    );
    assert_eq!(
        saved_view_store
            .find_view_expiry_by_client_id(other_client_id, build_system_time_at_seconds(100)),
        None
    );
}

#[test]
fn a_view_taken_back_no_longer_stands_for_the_client_that_left_it() {
    let client = build_client(ClientId::new(), TabId::new());
    let mut saved_view_store = SavedViewStore::default();
    let resume_token = saved_view_store.mint_resume_token(client.get_client_id());
    saved_view_store.save_client_view(&client, build_system_time_at_seconds(100));

    let saved_view = saved_view_store
        .take_saved_view(&resume_token, build_system_time_at_seconds(101))
        .expect("the filed view comes back");

    assert_eq!(saved_view.client_id, client.get_client_id());
    assert_eq!(
        saved_view_store.find_view_expiry_by_client_id(
            client.get_client_id(),
            build_system_time_at_seconds(101)
        ),
        None
    );
}
