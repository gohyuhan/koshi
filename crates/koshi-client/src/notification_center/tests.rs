//! Tests for the viewer's notification center and toast: the keys and the
//! mouse events that open, close, select, dismiss, scroll and clear the
//! center, the center's fit and its slide, the toast's close control, the
//! notification button, the toast's clock, a press on a card or a toast
//! control under a painted keybinding hint popup that closed before it, and
//! the state each viewer keeps for itself.
//!
//! Every frame here is `80x24` with one tiled pane. The open center takes
//! `(56, 1)` `24x22`: its close button `✕` at `(76, 2)`, `Clear all` at
//! `(63, 21)` `9x1`, and its body at `(57, 4)` `22x17`. Each card of a
//! one-row text takes 4 body rows, its dismiss button `✕` on its top border
//! at column `75`. A toast in the top-right corner takes the same columns
//! from row 1, its close control ` ✕ ` at `(75, 1)` `3x1`.

use std::time::SystemTime;

use koshi_config::types::ToastPosition;
use koshi_core::action::ClientActionKind;
use koshi_core::attention::AttentionReasonKind;
use koshi_core::geometry::Direction;
use koshi_core::geometry::{Point, Size};
use koshi_core::ids::PaneId;
use koshi_core::ids::{CommandId, TabId};
use koshi_core::key::{
    BindingModifierFlags, Key, KeyChord, KeySequence, NamedKey, PendingKeySequence,
};
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseKind, ScrollDirection};
use koshi_core::notification::{NotificationQueueOwner, NotificationSeverity, NotificationSubject};
use koshi_renderer::notification::{QuestionAnswer, QuestionKind};
use koshi_renderer::snapshot::{NotificationButton, NotificationToast, Reconnecting};

use super::*;
use crate::floating_pane_tray::tests::build_tray_mouse_frame;
use crate::input::tests::build_client_viewing;
use crate::input::KeyOutcome;
use crate::mouse::tests::{
    build_left_mouse_press, build_mouse_event, build_mouse_frame, build_plain_mouse_pane,
    build_render_snapshot_from_mouse_frame,
};
use crate::tests::build_test_client;
use crate::tests::{build_core_fired_action, build_input_read_stamp, TEST_VIEWPORT_SIZE};
use crate::{
    ClipboardReadAnswer, LinkStatus, PaneMoveMode, PlacementInputAction, PlacementMode,
    PlacementModeLifetime, ViewerOpenAnswer, ViewerSocketAnswer,
};

/// A cell of the open center's body below its cards.
const CENTER_BODY_CELL: Point = Point {
    column: 60,
    row: 18,
};

/// A cell of the open center's title.
const CENTER_TITLE_CELL: Point = Point { column: 60, row: 1 };

/// A cell of the pane's content, left of the open center.
const PANE_CONTENT_CELL: Point = Point {
    column: 10,
    row: 10,
};

/// The center's close button `✕`.
const CENTER_CLOSE_BUTTON_CELL: Point = Point { column: 77, row: 1 };

/// A cell of the center's `Clear all`.
const CLEAR_ALL_CELL: Point = Point {
    column: 65,
    row: 21,
};

/// The dismiss button `✕` of the newest card, on body row `0`.
const NEWEST_CARD_DISMISS_BUTTON_CELL: Point = Point { column: 75, row: 2 };

/// A header cell of the second newest card, on body row `5`.
const SECOND_CARD_HEADER_CELL: Point = Point { column: 60, row: 7 };

/// The dismiss button `✕` of the second newest card, on body row `4`.
const SECOND_CARD_DISMISS_BUTTON_CELL: Point = Point { column: 75, row: 6 };

/// A cell of a top-right toast's close control ` ✕ `.
const TOAST_CLOSE_CONTROL_CELL: Point = Point { column: 76, row: 1 };

/// A cell of a top-left toast's close control ` ✕ `, under the popup's top
/// border at `(8, 1)` `64x21`.
const TOP_LEFT_TOAST_CLOSE_CONTROL_CELL: Point = Point { column: 20, row: 1 };

/// The cell of `↗` in a top-right toast's focus control ` ↗ `.
const TOAST_FOCUS_PANE_CONTROL_CELL: Point = Point { column: 73, row: 1 };

/// The focus button `↗` of the newest card, on body row `0`.
const NEWEST_CARD_FOCUS_PANE_BUTTON_CELL: Point = Point { column: 73, row: 2 };

/// The text of the entry [`take_blocked_pane_post`] posts.
const BLOCKED_PANE_TEXT: &str = "agents › pane …a1b2 · codex: blocked";

/// A client that applied an `80x24` frame of one focused tiled pane, with
/// `reduced-motion` on, and that frame with no viewer chrome painted. The
/// center opens and closes with no slide.
fn build_center_client() -> (Client, MouseFrame) {
    let (mut client, mouse_frame) = build_sliding_center_client();
    client.client_config.should_reduce_motion = true;
    (client, mouse_frame)
}

/// A client that applied an `80x24` frame of one focused tiled pane, with
/// `reduced-motion` off, and that frame with no viewer chrome painted.
fn build_sliding_center_client() -> (Client, MouseFrame) {
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)], Some(pane_id));
    (build_client_viewing(&mouse_frame), mouse_frame)
}

/// `mouse_frame` as `client` paints it now: with the viewer chrome `client`
/// holds, and the notification cards and the toast that chrome draws.
fn paint_mouse_frame(client: &mut Client, mouse_frame: &MouseFrame) -> MouseFrame {
    paint_mouse_frame_at(client, mouse_frame, Instant::now())
}

/// `mouse_frame` as `client` paints it at `painted_at`: with the viewer
/// chrome `client` holds, and the notification cards and the toast that
/// chrome draws.
fn paint_mouse_frame_at(
    client: &mut Client,
    mouse_frame: &MouseFrame,
    painted_at: Instant,
) -> MouseFrame {
    let mut painted_mouse_frame = mouse_frame.clone();
    painted_mouse_frame.viewer_chrome = client.build_viewer_chrome(
        mouse_frame.client_snapshot.active_tab_id,
        &mouse_frame.committed_regions,
    );
    painted_mouse_frame.drawn_notifications =
        client.build_drawn_notifications(painted_mouse_frame.build_frame_layout(), painted_at);
    painted_mouse_frame
}

/// A press time [`DOUBLE_CLICK_THRESHOLD_DURATION`] after now: later than
/// that long after every frame painted before the call.
fn compute_steady_press_time() -> Instant {
    Instant::now() + DOUBLE_CLICK_THRESHOLD_DURATION
}

/// An `80x24` frame that draws what `client` shows now, its open center
/// included.
pub(crate) fn paint_center_frame(client: &mut Client) -> MouseFrame {
    let (_, mouse_frame) = build_center_client();
    paint_mouse_frame(client, &mouse_frame)
}

/// `mouse_frame` with a `viewport_size` viewport and the compiled-in region
/// solve of that viewport.
fn resize_mouse_frame(mouse_frame: &MouseFrame, viewport_size: Size) -> MouseFrame {
    let mut resized_mouse_frame = mouse_frame.clone();
    resized_mouse_frame.client_snapshot.viewport_size = viewport_size;
    resized_mouse_frame.committed_regions = CommittedRegions::build_core(viewport_size, 0);
    resized_mouse_frame
}

/// The first tabline cell of the notification button `mouse_frame` paints.
fn get_notification_button_cell(mouse_frame: &MouseFrame) -> Point {
    (0..TEST_VIEWPORT_SIZE.column_count)
        .map(|column| Point { column, row: 0 })
        .find(|cell| {
            resolve_hit_region(mouse_frame.build_frame_layout(), *cell)
                == HitRegion::NotificationButton
        })
        .expect("the tabline draws the notification button")
}

/// Post `own_entry_count` `Info` entries to `client`'s own queue, with the texts
/// `entry 0`, `entry 1`, ….
fn post_own_entries(client: &mut Client, own_entry_count: usize) {
    for own_entry_index in 0..own_entry_count {
        client.post_core_notification(
            NotificationSeverity::Info,
            &format!("entry {own_entry_index}"),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        );
    }
}

/// The texts of `client`'s entries, oldest arrival first.
fn list_merged_entry_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|merged_entry| merged_entry.text.clone())
        .collect()
}

/// The center of `client` while it is open or slides out, or `None` while it
/// is closed.
fn get_center(client: &Client) -> Option<NotificationCenter> {
    client.get_notification_history().get_notification_center()
}

/// The text of the entry the center of `client` selects, or `None` while it
/// selects none or is closed.
fn find_selected_text(client: &Client) -> Option<String> {
    let selected_notification_id = get_center(client)?.selected_notification_id?;
    client
        .get_notification_history()
        .list_merged_entries()
        .find(|merged_entry| merged_entry.notification_id == selected_notification_id)
        .map(|merged_entry| merged_entry.text.clone())
}

/// The body row the center of `client` is scrolled to, or `None` while it is
/// closed.
fn find_scroll_row_offset(client: &Client) -> Option<usize> {
    get_center(client).map(|notification_center| notification_center.scroll_row_offset)
}

/// Open the center of `client` over `mouse_frame` with the toggle action.
fn open_center(client: &mut Client, mouse_frame: &MouseFrame) {
    client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(mouse_frame),
    );
}

/// A wheel tick `scroll_direction` at `position`.
fn build_wheel_tick(scroll_direction: ScrollDirection, position: Point) -> MouseInput {
    build_mouse_event(
        MouseKind::Scroll(scroll_direction),
        position,
        BindingModifierFlags::NONE,
    )
}

/// A right press at `position`.
fn build_right_mouse_press(position: Point) -> MouseInput {
    build_mouse_event(
        MouseKind::Press(MouseButton::Right),
        position,
        BindingModifierFlags::NONE,
    )
}

/// `start` moved `millisecond_count` milliseconds on.
fn compute_instant_after_milliseconds(start: Instant, millisecond_count: u64) -> Instant {
    start + Duration::from_millis(millisecond_count)
}

#[test]
fn the_toggle_action_opens_the_center_on_its_newest_card_and_closes_it_with_no_command() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);

    let open_action = client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&mouse_frame),
    );
    let opened_center = get_center(&client);
    let selected_text = find_selected_text(&client);
    let mode_while_open = client.get_active_input_mode();
    let close_action = client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&mouse_frame),
    );

    assert_eq!(open_action, PlacementInputAction::Consumed);
    assert_eq!(
        opened_center.map(|notification_center| (
            notification_center.scroll_row_offset,
            notification_center.hidden_per_mille
        )),
        Some((0, 0))
    );
    assert_eq!(selected_text, Some("entry 1".to_string()));
    assert_eq!(mode_while_open, LockMode::NotificationCenter);
    assert_eq!(close_action, PlacementInputAction::Consumed);
    assert_eq!(get_center(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn the_keys_of_the_open_center_fire_its_actions() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);
    let current_time = Instant::now();

    let key_outcomes: Vec<KeyOutcome> = [
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('c')),
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('x')),
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('y')),
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('n')),
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Up)),
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Down)),
        KeyChord::from_parts(BindingModifierFlags::ALT, Key::Char('n')),
    ]
    .into_iter()
    .map(|key_chord| client.resolve_key(key_chord, build_input_read_stamp(current_time)))
    .collect();

    assert_eq!(
        key_outcomes,
        vec![
            KeyOutcome::Fire(build_core_fired_action("close-notification-center")),
            KeyOutcome::Fire(build_core_fired_action("clear-notifications")),
            KeyOutcome::Fire(build_core_fired_action("dismiss-selected-notification")),
            KeyOutcome::Fire(build_core_fired_action("accept-selected-question")),
            KeyOutcome::Fire(build_core_fired_action("deny-selected-question")),
            KeyOutcome::Fire(build_core_fired_action("select-newer-notification")),
            KeyOutcome::Fire(build_core_fired_action("select-older-notification")),
            KeyOutcome::Fire(build_core_fired_action("toggle-notification-center")),
        ]
    );
}

#[test]
fn the_close_action_closes_the_center_and_keeps_every_entry() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);

    client.apply_client_action(
        ClientActionKind::CloseNotificationCenter,
        Some(&mouse_frame),
    );

    assert_eq!(get_center(&client), None);
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0", "entry 1"]);
    assert_eq!(
        client.build_notification_button(),
        NotificationButton {
            unread_entry_count: 0
        }
    );
}

#[test]
fn the_clear_action_removes_every_entry_and_keeps_the_center_open() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);

    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));

    assert!(client.notification_history.is_notification_center_open());
    assert_eq!(list_merged_entry_texts(&client), Vec::<String>::new());
    assert_eq!(
        client.build_notification_button(),
        NotificationButton {
            unread_entry_count: 0
        }
    );
}

#[test]
fn the_clear_and_dismiss_actions_on_a_closed_center_keep_every_entry() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);

    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));
    client.apply_client_action(
        ClientActionKind::DismissSelectedNotification,
        Some(&mouse_frame),
    );

    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0", "entry 1"]);
}

#[test]
fn the_select_actions_step_one_card_and_scroll_the_fewest_rows_that_show_it() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 30);
    open_center(&mut client, &mouse_frame);

    client.apply_client_action(
        ClientActionKind::SelectNewerNotification,
        Some(&mouse_frame),
    );
    let past_the_newest = (find_selected_text(&client), find_scroll_row_offset(&client));
    let mut older_steps = Vec::new();
    for _ in 0..5 {
        client.apply_client_action(
            ClientActionKind::SelectOlderNotification,
            Some(&mouse_frame),
        );
        older_steps.push((find_selected_text(&client), find_scroll_row_offset(&client)));
    }
    let mut newer_steps = Vec::new();
    for _ in 0..5 {
        client.apply_client_action(
            ClientActionKind::SelectNewerNotification,
            Some(&mouse_frame),
        );
        newer_steps.push((find_selected_text(&client), find_scroll_row_offset(&client)));
    }

    // Card `entry 29 - n` takes body rows `4n..4n + 4`, and the body shows
    // 19 rows.
    let build_step =
        |text: &str, scroll_row_offset| (Some(text.to_string()), Some(scroll_row_offset));
    assert_eq!(past_the_newest, build_step("entry 29", 0));
    assert_eq!(
        older_steps,
        [
            build_step("entry 28", 0),
            build_step("entry 27", 0),
            build_step("entry 26", 0),
            build_step("entry 25", 1),
            build_step("entry 24", 5),
        ]
    );
    assert_eq!(
        newer_steps,
        [
            build_step("entry 25", 5),
            build_step("entry 26", 5),
            build_step("entry 27", 5),
            build_step("entry 28", 4),
            build_step("entry 29", 0),
        ]
    );
}

#[test]
fn the_select_action_past_the_oldest_card_keeps_the_selection() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);

    for _ in 0..3 {
        client.apply_client_action(
            ClientActionKind::SelectOlderNotification,
            Some(&mouse_frame),
        );
    }

    assert_eq!(find_selected_text(&client), Some("entry 0".to_string()));
    assert_eq!(find_scroll_row_offset(&client), Some(0));
}

#[test]
fn the_select_action_with_no_painted_frame_moves_the_selection_and_keeps_the_scroll() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 30);
    open_center(&mut client, &mouse_frame);

    for _ in 0..5 {
        client.apply_client_action(ClientActionKind::SelectOlderNotification, None);
    }

    assert_eq!(find_selected_text(&client), Some("entry 24".to_string()));
    assert_eq!(find_scroll_row_offset(&client), Some(0));
}

#[test]
fn the_dismiss_action_removes_the_selected_card_and_selects_the_next_older_one() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 3);
    open_center(&mut client, &mouse_frame);

    client.apply_client_action(
        ClientActionKind::DismissSelectedNotification,
        Some(&mouse_frame),
    );
    let after_the_first_dismiss = (
        list_merged_entry_texts(&client),
        find_selected_text(&client),
    );
    client.apply_client_action(
        ClientActionKind::SelectOlderNotification,
        Some(&mouse_frame),
    );
    client.apply_client_action(
        ClientActionKind::DismissSelectedNotification,
        Some(&mouse_frame),
    );

    assert_eq!(
        after_the_first_dismiss,
        (
            vec!["entry 0".to_string(), "entry 1".to_string()],
            Some("entry 1".to_string())
        )
    );
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 1"]);
    assert_eq!(find_selected_text(&client), Some("entry 1".to_string()));
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
}

#[test]
fn the_dismiss_action_brings_the_card_selected_next_into_view() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 30);
    open_center(&mut client, &mouse_frame);
    for _ in 0..29 {
        client.apply_client_action(
            ClientActionKind::SelectOlderNotification,
            Some(&mouse_frame),
        );
    }
    let at_the_oldest = (find_selected_text(&client), find_scroll_row_offset(&client));

    client.apply_client_action(
        ClientActionKind::DismissSelectedNotification,
        Some(&mouse_frame),
    );

    // 29 cards take 116 rows: the oldest card, `entry 1`, takes rows 112 to
    // 115, and the body draws from row 97 at most.
    assert_eq!(at_the_oldest, (Some("entry 0".to_string()), Some(101)));
    assert_eq!(find_selected_text(&client), Some("entry 1".to_string()));
    assert_eq!(find_scroll_row_offset(&client), Some(97));
}

#[test]
fn a_wheel_tick_over_the_center_scrolls_it_by_the_scroll_line_count_and_stops_at_its_ends() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 30);
    open_center(&mut client, &mouse_frame);

    let up_answer = client.handle_notification_center_mouse(
        build_wheel_tick(ScrollDirection::Up, CENTER_BODY_CELL),
        &mouse_frame,
        Instant::now(),
    );
    let above_the_top = find_scroll_row_offset(&client);
    let down_answer = client.handle_notification_center_mouse(
        build_wheel_tick(ScrollDirection::Down, CENTER_TITLE_CELL),
        &mouse_frame,
        Instant::now(),
    );
    let after_the_down_tick = find_scroll_row_offset(&client);
    client.scroll_notification_center(false, 200, Some(&mouse_frame));
    let at_the_bottom = find_scroll_row_offset(&client);
    client.handle_notification_center_mouse(
        build_wheel_tick(ScrollDirection::Down, CENTER_BODY_CELL),
        &mouse_frame,
        Instant::now(),
    );
    let below_the_bottom = find_scroll_row_offset(&client);
    let sideways_answer = client.handle_notification_center_mouse(
        build_wheel_tick(ScrollDirection::Right, CENTER_BODY_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(up_answer, Some(Vec::new()));
    assert_eq!(above_the_top, Some(0));
    assert_eq!(down_answer, Some(Vec::new()));
    assert_eq!(after_the_down_tick, Some(3));
    assert_eq!(at_the_bottom, Some(101));
    assert_eq!(below_the_bottom, Some(101));
    assert_eq!(sideways_answer, Some(Vec::new()));
    assert_eq!(find_scroll_row_offset(&client), Some(101));
}

#[test]
fn a_scroll_from_past_the_last_row_starts_from_the_row_the_center_draws() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 30);
    open_center(&mut client, &mouse_frame);

    client
        .notification_history
        .set_notification_center_scroll_row_offset(150);
    client.scroll_notification_center(true, 1, Some(&mouse_frame));
    let after_the_up_scroll = find_scroll_row_offset(&client);
    client
        .notification_history
        .set_notification_center_scroll_row_offset(150);
    client.scroll_notification_center(false, 1, Some(&mouse_frame));

    assert_eq!(after_the_up_scroll, Some(100));
    assert_eq!(find_scroll_row_offset(&client), Some(101));
}

#[test]
fn a_wheel_tick_off_the_open_center_takes_the_next_path_and_keeps_the_center_open() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 30);
    open_center(&mut client, &mouse_frame);

    let off_center_answer = client.handle_notification_center_mouse(
        build_wheel_tick(ScrollDirection::Down, PANE_CONTENT_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(off_center_answer, None);
    assert_eq!(find_scroll_row_offset(&client), Some(0));
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
}

#[test]
fn a_press_off_the_open_center_closes_it_and_takes_the_next_path() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);

    let left_press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(PANE_CONTENT_CELL),
        &mouse_frame,
        Instant::now(),
    );
    let after_the_left_press = get_center(&client);
    open_center(&mut client, &mouse_frame);
    let right_press_answer = client.handle_notification_center_mouse(
        build_right_mouse_press(PANE_CONTENT_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(left_press_answer, None);
    assert_eq!(after_the_left_press, None);
    assert_eq!(right_press_answer, None);
    assert_eq!(get_center(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn a_press_off_the_open_center_drops_the_sequence_the_center_opened() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);
    let open_key_sequence = KeySequence::from(KeyChord::from_parts(
        BindingModifierFlags::NONE,
        Key::Char('g'),
    ));
    client.pending_key_sequence = Some(PendingKeySequence {
        sequence: open_key_sequence,
        ambiguity_deadline: None,
        continuation_hint_hidden_until: None,
        painted_input_pane_moved_by_others_count: 0,
    });

    client.handle_notification_center_mouse(
        build_left_mouse_press(PANE_CONTENT_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(client.get_pending_key_sequence(), None);
}

#[test]
fn a_press_on_the_center_keeps_an_open_sequence_of_its_mode() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);
    let open_key_sequence = KeySequence::from(KeyChord::from_parts(
        BindingModifierFlags::NONE,
        Key::Char('g'),
    ));
    client.pending_key_sequence = Some(PendingKeySequence {
        sequence: open_key_sequence.clone(),
        ambiguity_deadline: None,
        continuation_hint_hidden_until: None,
        painted_input_pane_moved_by_others_count: 0,
    });

    client.handle_notification_center_mouse(
        build_left_mouse_press(CENTER_BODY_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(client.get_pending_key_sequence(), Some(&open_key_sequence));
}

#[test]
fn a_left_press_on_the_close_button_closes_the_center_and_a_right_press_does_nothing() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 1);
    open_center(&mut client, &mouse_frame);

    let right_press_answer = client.handle_notification_center_mouse(
        build_right_mouse_press(CENTER_CLOSE_BUTTON_CELL),
        &mouse_frame,
        Instant::now(),
    );
    let is_open_after_the_right_press = client
        .get_notification_history()
        .is_notification_center_open();
    let left_press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(CENTER_CLOSE_BUTTON_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(right_press_answer, Some(Vec::new()));
    assert!(is_open_after_the_right_press);
    assert_eq!(left_press_answer, Some(Vec::new()));
    assert_eq!(get_center(&client), None);
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0"]);
}

#[test]
fn a_left_press_on_clear_all_clears_and_keeps_the_center_open() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);

    let clear_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(CLEAR_ALL_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(clear_answer, Some(Vec::new()));
    assert!(client.notification_history.is_notification_center_open());
    assert_eq!(list_merged_entry_texts(&client), Vec::<String>::new());
}

#[test]
fn a_left_press_on_undo_clear_puts_the_cleared_entries_back() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);
    client.handle_notification_center_mouse(
        build_left_mouse_press(CLEAR_ALL_CELL),
        &mouse_frame,
        Instant::now(),
    );

    let undo_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(CLEAR_ALL_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(undo_answer, Some(Vec::new()));
    assert!(client.notification_history.is_notification_center_open());
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0", "entry 1"]);
}

#[test]
fn a_left_press_on_a_card_selects_it_and_on_its_dismiss_button_removes_it() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 3);
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let card_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(SECOND_CARD_HEADER_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    let selected_after_the_card_press = find_selected_text(&client);
    let newest_dismiss_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(NEWEST_CARD_DISMISS_BUTTON_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    let texts_after_the_newest_dismiss = list_merged_entry_texts(&client);
    let selected_after_the_newest_dismiss = find_selected_text(&client);
    let repainted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    client.handle_notification_center_mouse(
        build_left_mouse_press(SECOND_CARD_DISMISS_BUTTON_CELL),
        &repainted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(card_answer, Some(Vec::new()));
    assert_eq!(selected_after_the_card_press, Some("entry 1".to_string()));
    assert_eq!(newest_dismiss_answer, Some(Vec::new()));
    assert_eq!(texts_after_the_newest_dismiss, vec!["entry 0", "entry 1"]);
    assert_eq!(
        selected_after_the_newest_dismiss,
        Some("entry 1".to_string())
    );
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 1"]);
    assert_eq!(find_selected_text(&client), Some("entry 1".to_string()));
}

#[test]
fn a_press_on_a_card_under_a_painted_keybinding_hint_popup_that_closed_selects_the_card() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 3);
    open_center(&mut client, &mouse_frame);
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    assert!(client.close_keybinding_hint_popup(), "the popup was open");

    let card_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(SECOND_CARD_HEADER_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(card_answer, Some(Vec::new()));
    assert_eq!(find_selected_text(&client), Some("entry 1".to_string()));
    assert_eq!(client.get_active_input_mode(), LockMode::NotificationCenter);
}

#[test]
fn a_press_on_a_drawn_card_acts_on_that_card_after_a_newer_entry_arrives() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    client.post_core_notification(
        NotificationSeverity::Info,
        "entry 2",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );

    client.handle_notification_center_mouse(
        build_left_mouse_press(SECOND_CARD_HEADER_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    let selected_after_the_card_press = find_selected_text(&client);
    client.handle_notification_center_mouse(
        build_left_mouse_press(NEWEST_CARD_DISMISS_BUTTON_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(selected_after_the_card_press, Some("entry 0".to_string()));
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0", "entry 2"]);
}

#[test]
fn a_press_on_the_body_of_a_frame_that_drew_no_center_does_nothing() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);

    let dismiss_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(NEWEST_CARD_DISMISS_BUTTON_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(dismiss_answer, Some(Vec::new()));
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0", "entry 1"]);
}

#[test]
fn a_right_press_on_a_dismiss_button_and_a_left_press_under_the_cards_do_nothing() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    open_center(&mut client, &mouse_frame);

    let right_press_answer = client.handle_notification_center_mouse(
        build_right_mouse_press(NEWEST_CARD_DISMISS_BUTTON_CELL),
        &mouse_frame,
        Instant::now(),
    );
    let under_the_cards_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(CENTER_BODY_CELL),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(right_press_answer, Some(Vec::new()));
    assert_eq!(under_the_cards_answer, Some(Vec::new()));
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0", "entry 1"]);
    assert_eq!(find_selected_text(&client), Some("entry 1".to_string()));
}

#[test]
fn a_pointer_motion_over_the_center_hovers_no_pane_and_a_drag_takes_the_next_path() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);
    client.pointer_hover.hovered_pane_id = Some(PaneId::new());
    let center_motion = build_mouse_event(
        MouseKind::Motion,
        CENTER_BODY_CELL,
        BindingModifierFlags::NONE,
    );

    let motion_answer =
        client.handle_notification_center_mouse(center_motion, &mouse_frame, Instant::now());
    client.update_pointer_hover(center_motion, &mouse_frame);
    let drag_answer = client.handle_notification_center_mouse(
        build_mouse_event(
            MouseKind::Drag(MouseButton::Left),
            CENTER_BODY_CELL,
            BindingModifierFlags::NONE,
        ),
        &mouse_frame,
        Instant::now(),
    );
    let pane_motion_answer = client.handle_notification_center_mouse(
        build_mouse_event(
            MouseKind::Motion,
            PANE_CONTENT_CELL,
            BindingModifierFlags::NONE,
        ),
        &mouse_frame,
        Instant::now(),
    );

    assert_eq!(motion_answer, Some(Vec::new()));
    assert_eq!(client.pointer_hover.hovered_pane_id, None);
    assert_eq!(drag_answer, None);
    assert_eq!(pane_motion_answer, None);
}

#[test]
fn a_closed_center_leaves_every_mouse_event_to_the_next_path() {
    let (mut client, mouse_frame) = build_center_client();

    for mouse_input in [
        build_left_mouse_press(CENTER_BODY_CELL),
        build_left_mouse_press(CENTER_CLOSE_BUTTON_CELL),
        build_wheel_tick(ScrollDirection::Down, CENTER_BODY_CELL),
    ] {
        assert_eq!(
            client.handle_notification_center_mouse(mouse_input, &mouse_frame, Instant::now()),
            None,
            "{mouse_input:?}"
        );
    }
}

#[test]
fn a_center_that_slides_out_takes_the_events_on_its_cells_and_acts_on_none() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_own_entries(&mut client, 30);
    let start = Instant::now();
    open_center(&mut client, &mouse_frame);
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 160),
        false,
        &|_| false,
    );
    client.apply_client_action(
        ClientActionKind::CloseNotificationCenter,
        Some(&mouse_frame),
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 200),
        false,
        &|_| false,
    );
    let sliding_out_center = get_center(&client);

    let answers: Vec<Option<Vec<MouseAction>>> = [
        build_left_mouse_press(CLEAR_ALL_CELL),
        build_left_mouse_press(NEWEST_CARD_DISMISS_BUTTON_CELL),
        build_left_mouse_press(CENTER_CLOSE_BUTTON_CELL),
        build_wheel_tick(ScrollDirection::Down, CENTER_BODY_CELL),
        build_left_mouse_press(PANE_CONTENT_CELL),
    ]
    .into_iter()
    .map(|mouse_input| {
        client.handle_notification_center_mouse(mouse_input, &mouse_frame, Instant::now())
    })
    .collect();

    assert_eq!(
        sliding_out_center.map(|notification_center| notification_center.hidden_per_mille),
        Some(0)
    );
    assert_eq!(
        answers,
        [
            Some(Vec::new()),
            Some(Vec::new()),
            Some(Vec::new()),
            Some(Vec::new()),
            None
        ]
    );
    assert_eq!(get_center(&client), sliding_out_center);
    assert_eq!(list_merged_entry_texts(&client).len(), 30);
}

#[test]
fn a_press_on_the_notification_button_opens_the_center_and_a_second_press_closes_it() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 1);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    let closed_center_button_cell = get_notification_button_cell(&painted_mouse_frame);

    let opening_actions = client.handle_mouse(
        build_left_mouse_press(closed_center_button_cell),
        &painted_mouse_frame,
        Instant::now(),
    );
    let is_open_after_the_first_press = client
        .get_notification_history()
        .is_notification_center_open();
    let repainted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    let open_center_button_cell = get_notification_button_cell(&repainted_mouse_frame);
    let center_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(open_center_button_cell),
        &repainted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(opening_actions, Vec::new());
    assert!(is_open_after_the_first_press);
    assert_eq!(center_answer, Some(Vec::new()));
    assert_eq!(get_center(&client), None);
}

#[test]
fn the_notification_button_counts_unread_entries_and_shows_with_no_entry() {
    let (mut client, mouse_frame) = build_center_client();
    let button_before_any_post = client.build_notification_button();
    post_own_entries(&mut client, 3);
    let with_three_unread = client.build_notification_button();

    open_center(&mut client, &mouse_frame);

    assert_eq!(
        button_before_any_post,
        NotificationButton {
            unread_entry_count: 0
        }
    );
    assert_eq!(
        with_three_unread,
        NotificationButton {
            unread_entry_count: 3
        }
    );
    assert_eq!(
        client.build_notification_button(),
        NotificationButton {
            unread_entry_count: 0
        }
    );
}

#[test]
fn opening_the_center_is_refused_while_another_local_mode_is_on() {
    let (mut client, mouse_frame) = build_center_client();
    client.pane_move_mode = Some(PaneMoveMode::Choice);

    client.open_notification_center(Some(&mouse_frame));

    assert_eq!(get_center(&client), None);
    assert_eq!(client.pane_move_mode, Some(PaneMoveMode::Choice));
}

#[test]
fn the_center_actions_do_nothing_while_the_tray_is_open_and_the_tray_actions_while_the_center_is_open(
) {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut tray_client = build_client_viewing(&mouse_frame);
    post_own_entries(&mut tray_client, 1);
    tray_client.apply_client_action(ClientActionKind::ToggleFloatingPaneTray, Some(&mouse_frame));
    let open_floating_pane_tray = tray_client.floating_pane_tray;
    let mut center_client = build_client_viewing(&mouse_frame);
    center_client.client_config.should_reduce_motion = true;
    open_center(&mut center_client, &mouse_frame);

    for client_action_kind in [
        ClientActionKind::ToggleNotificationCenter,
        ClientActionKind::ClearNotifications,
        ClientActionKind::DismissSelectedNotification,
    ] {
        assert_eq!(
            tray_client.apply_client_action(client_action_kind, Some(&mouse_frame)),
            PlacementInputAction::Consumed
        );
    }
    for client_action_kind in [
        ClientActionKind::ToggleFloatingPaneTray,
        ClientActionKind::CloseFloatingPaneTray,
        ClientActionKind::ActivateSelectedTrayTile,
    ] {
        assert_eq!(
            center_client.apply_client_action(client_action_kind, Some(&mouse_frame)),
            PlacementInputAction::Consumed
        );
    }

    assert_eq!(tray_client.floating_pane_tray, open_floating_pane_tray);
    assert_eq!(get_center(&tray_client), None);
    assert_eq!(list_merged_entry_texts(&tray_client), vec!["entry 0"]);
    assert_eq!(
        tray_client.get_active_input_mode(),
        LockMode::FloatingPaneTray
    );
    assert_eq!(center_client.floating_pane_tray, None);
    assert_eq!(
        center_client.get_active_input_mode(),
        LockMode::NotificationCenter
    );
}

#[test]
fn an_action_of_another_kind_closes_the_open_center() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);

    let cancel_action =
        client.apply_client_action(ClientActionKind::CancelPaneMoveChoice, Some(&mouse_frame));

    assert_eq!(cancel_action, PlacementInputAction::Consumed);
    assert_eq!(get_center(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn opening_the_center_is_refused_with_no_painted_frame_and_on_a_frame_with_no_room() {
    let (mut client, mouse_frame) = build_center_client();
    let narrow_mouse_frame = resize_mouse_frame(
        &mouse_frame,
        Size {
            column_count: 9,
            row_count: 24,
        },
    );
    let short_mouse_frame = resize_mouse_frame(
        &mouse_frame,
        Size {
            column_count: 80,
            row_count: 7,
        },
    );
    let smallest_mouse_frame = resize_mouse_frame(
        &mouse_frame,
        Size {
            column_count: 10,
            row_count: 8,
        },
    );

    client.open_notification_center(None);
    let with_no_frame = get_center(&client);
    client.open_notification_center(Some(&narrow_mouse_frame));
    let on_a_narrow_frame = get_center(&client);
    client.open_notification_center(Some(&short_mouse_frame));
    let on_a_short_frame = get_center(&client);
    client.open_notification_center(Some(&smallest_mouse_frame));

    assert_eq!(with_no_frame, None);
    assert_eq!(on_a_narrow_frame, None);
    assert_eq!(on_a_short_frame, None);
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
}

#[test]
fn a_frame_with_no_room_removes_the_center_at_once_and_a_larger_frame_leaves_it_closed() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    open_center(&mut client, &mouse_frame);
    let narrow_viewport_size = Size {
        column_count: 9,
        row_count: 24,
    };
    let narrow_render_snapshot = build_render_snapshot_from_mouse_frame(&resize_mouse_frame(
        &mouse_frame,
        narrow_viewport_size,
    ));
    let render_snapshot = build_render_snapshot_from_mouse_frame(&mouse_frame);

    client.update_notification_center(&render_snapshot, &mouse_frame.committed_regions);
    let is_open_on_same_frame = client
        .get_notification_history()
        .is_notification_center_open();
    client.update_notification_center(
        &narrow_render_snapshot,
        &CommittedRegions::build_core(narrow_viewport_size, 0),
    );
    let on_the_narrow_frame = get_center(&client);
    client.update_notification_center(&render_snapshot, &mouse_frame.committed_regions);

    assert!(is_open_on_same_frame);
    assert_eq!(on_the_narrow_frame, None);
    assert_eq!(get_center(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn the_center_does_not_open_while_the_viewer_has_no_link() {
    let (mut client, mouse_frame) = build_center_client();
    client.set_link_status(LinkStatus::Redialing(Reconnecting {
        attempt: 1,
        retry_in_seconds: Some(2),
    }));

    open_center(&mut client, &mouse_frame);

    assert_eq!(get_center(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn a_lost_link_closes_the_open_center_and_the_base_mode_takes_the_keyboard() {
    for lost_link_status in [
        LinkStatus::Redialing(Reconnecting {
            attempt: 1,
            retry_in_seconds: Some(2),
        }),
        LinkStatus::AwaitingRestartedSession,
    ] {
        let (mut client, mouse_frame) = build_center_client();
        open_center(&mut client, &mouse_frame);
        assert_eq!(
            client.get_active_input_mode(),
            LockMode::NotificationCenter,
            "{lost_link_status:?}"
        );

        client.set_link_status(lost_link_status);

        assert_eq!(get_center(&client), None, "{lost_link_status:?}");
        assert_eq!(
            client.get_active_input_mode(),
            LockMode::Normal,
            "{lost_link_status:?}"
        );
    }
}

#[test]
fn a_lock_mode_change_closes_the_center() {
    let (mut client, mouse_frame) = build_center_client();
    open_center(&mut client, &mouse_frame);

    client.set_lock_mode(LockMode::Locked);

    assert_eq!(get_center(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Locked);
}

#[test]
fn an_opened_center_slides_in_and_a_closed_center_slides_out_with_the_keyboard_back_at_once() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    let start = Instant::now();

    open_center(&mut client, &mouse_frame);
    let wakeup_before_the_first_advance = client.compute_next_notification_wakeup(start);
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 80),
        false,
        &|_| false,
    );
    let halfway_in = get_center(&client);
    client.apply_client_action(
        ClientActionKind::CloseNotificationCenter,
        Some(&mouse_frame),
    );
    let mode_while_sliding_out = client.get_active_input_mode();
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 100),
        false,
        &|_| false,
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 260),
        false,
        &|_| false,
    );

    assert_eq!(wakeup_before_the_first_advance, Some(Duration::ZERO));
    assert_eq!(
        halfway_in.map(|notification_center| notification_center.hidden_per_mille),
        Some(125)
    );
    assert_eq!(mode_while_sliding_out, LockMode::Normal);
    assert_eq!(get_center(&client), None);
    assert_eq!(
        client.compute_next_notification_wakeup(compute_instant_after_milliseconds(start, 260)),
        None
    );
}

#[test]
fn a_sliding_center_wakes_once_per_frame_interval_of_the_frame_rate() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    client.client_config.max_frames_per_second = 30;
    let start = Instant::now();
    open_center(&mut client, &mouse_frame);

    client.advance_notification_clocks(start, false, &|_| false);

    assert_eq!(
        client.compute_next_notification_wakeup(compute_instant_after_milliseconds(start, 10)),
        Some(Duration::from_nanos(33_333_334))
    );
    assert_eq!(
        client.compute_next_notification_wakeup(compute_instant_after_milliseconds(start, 150)),
        Some(Duration::from_millis(10))
    );
}

#[test]
fn the_toast_takes_the_text_rows_of_its_preview_at_the_panel_width() {
    let (mut client, mouse_frame) = build_center_client();
    let toast_before_any_post = client.build_notification_toast(&mouse_frame.committed_regions);

    client.post_core_notification(
        NotificationSeverity::Error,
        "pane …a1b2 killed by signal 9 while it wrote to a full disk.",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );

    assert_eq!(toast_before_any_post, None);
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        Some(NotificationToast {
            toast_control: None,
            toast_position: ToastPosition::TopRight,
            text_row_count: 2,
            has_more_text_rows: true,
            hidden_per_mille: 1000,
        })
    );
}

#[test]
fn the_toast_clock_slides_the_toast_in_and_names_its_next_wakeup() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_own_entries(&mut client, 1);
    let start = Instant::now();
    let wakeup_before_the_clock = client.compute_next_notification_wakeup(start);

    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 500),
        false,
        &|_| false,
    );

    assert_eq!(wakeup_before_the_clock, Some(Duration::ZERO));
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        Some(NotificationToast {
            toast_control: None,
            toast_position: ToastPosition::TopRight,
            text_row_count: 1,
            has_more_text_rows: false,
            hidden_per_mille: 125,
        })
    );
    assert_eq!(
        client.compute_next_notification_wakeup(compute_instant_after_milliseconds(start, 520)),
        Some(compute_frame_interval(
            koshi_core::constant::DEFAULT_MAX_FRAMES_PER_SECOND
        ))
    );
}

#[test]
fn reduced_motion_and_a_longer_toast_duration_set_the_toast_clock() {
    let (mut client, mouse_frame) = build_center_client();
    client.client_config.notifications.toast_duration_ms = 5000;
    post_own_entries(&mut client, 1);
    let start = Instant::now();

    client.advance_notification_clocks(start, false, &|_| false);
    let first_frame = client.build_notification_toast(&mouse_frame.committed_regions);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 4999),
        false,
        &|_| false,
    );
    let last_stay_frame = client.build_notification_toast(&mouse_frame.committed_regions);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 5000),
        false,
        &|_| false,
    );

    let shown_toast = Some(NotificationToast {
        toast_control: None,
        toast_position: ToastPosition::TopRight,
        text_row_count: 1,
        has_more_text_rows: false,
        hidden_per_mille: 0,
    });
    assert_eq!(first_frame, shown_toast);
    assert_eq!(last_stay_frame, shown_toast);
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        None
    );
}

#[test]
fn a_left_press_on_the_toast_close_control_withdraws_the_toast_and_keeps_its_entry() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_own_entries(&mut client, 1);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(TOAST_CLOSE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 2000),
        false,
        &|_| false,
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        None
    );
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0"]);
}

#[test]
fn a_press_on_a_toast_close_control_under_a_painted_keybinding_hint_popup_that_closed_withdraws_the_toast(
) {
    let (mut client, mouse_frame) = build_sliding_center_client();
    client.client_config.notifications.toast_position = ToastPosition::TopLeft;
    post_own_entries(&mut client, 1);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    assert!(client.close_keybinding_hint_popup(), "the popup was open");

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(TOP_LEFT_TOAST_CLOSE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 2000),
        false,
        &|_| false,
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        None
    );
}

#[test]
fn the_pointer_on_the_toast_close_control_hovers_no_pane() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    let pane_id = mouse_frame.mouse_panes[0].pane_id;
    post_own_entries(&mut client, 1);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let hovered_pane_ids: Vec<Option<PaneId>> = [PANE_CONTENT_CELL, TOAST_CLOSE_CONTROL_CELL]
        .into_iter()
        .map(|screen_point| {
            client.update_pointer_hover(
                build_mouse_event(MouseKind::Motion, screen_point, BindingModifierFlags::NONE),
                &painted_mouse_frame,
            );
            client.pointer_hover.hovered_pane_id
        })
        .collect();

    assert_eq!(hovered_pane_ids, [Some(pane_id), None]);
}

#[test]
fn a_press_on_a_drawn_toast_close_control_leaves_the_toast_that_replaced_it() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_own_entries(&mut client, 2);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 500),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1500),
        false,
        &|_| false,
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 2000),
        false,
        &|_| false,
    );
    let shown_toast_number_at_the_press =
        client.get_notification_history().find_shown_toast_number();

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(TOAST_CLOSE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 3000),
        false,
        &|_| false,
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 3500),
        false,
        &|_| false,
    );

    assert_eq!(
        painted_mouse_frame.drawn_notifications.toast_number,
        Some(0)
    );
    assert_eq!(shown_toast_number_at_the_press, Some(1));
    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        Some(NotificationToast {
            toast_control: None,
            toast_position: ToastPosition::TopRight,
            text_row_count: 1,
            has_more_text_rows: false,
            hidden_per_mille: 0,
        })
    );
}

#[test]
fn a_right_press_on_the_toast_close_control_is_taken_and_keeps_the_toast() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_own_entries(&mut client, 1);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let press_answer = client.handle_notification_toast_mouse(
        build_right_mouse_press(TOAST_CLOSE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 2000),
        false,
        &|_| false,
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.build_notification_toast(&mouse_frame.committed_regions),
        Some(NotificationToast {
            toast_control: None,
            toast_position: ToastPosition::TopRight,
            text_row_count: 1,
            has_more_text_rows: false,
            hidden_per_mille: 0,
        })
    );
}

#[test]
fn a_press_on_the_toast_body_opens_the_center_on_its_entry_and_a_motion_on_its_close_control_takes_the_next_path(
) {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_own_entries(&mut client, 2);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    let toast_notification_id = client
        .notification_history
        .find_toast_notification_id()
        .expect("the toast previews an entry");
    let oldest_notification_id = client
        .get_notification_history()
        .list_merged_entries()
        .next()
        .expect("two entries")
        .notification_id;
    assert_eq!(toast_notification_id, oldest_notification_id);

    let motion_answer = client.handle_notification_toast_mouse(
        build_mouse_event(
            MouseKind::Motion,
            TOAST_CLOSE_CONTROL_CELL,
            BindingModifierFlags::NONE,
        ),
        &painted_mouse_frame,
        Instant::now(),
    );
    let body_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(Point { column: 60, row: 2 }),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(motion_answer, None);
    assert_eq!(body_answer, Some(Vec::new()));
    assert!(client.notification_history.is_notification_center_open());
    assert_eq!(
        client
            .notification_history
            .get_notification_center()
            .and_then(|notification_center| notification_center.selected_notification_id),
        Some(toast_notification_id)
    );
}

#[test]
fn two_viewers_of_one_session_keep_their_own_toast_setting_and_clear_state() {
    let session_id = SessionId::new();
    let mut session_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let (mut quiet_client, mouse_frame) = build_center_client();
    quiet_client.client_config.notifications.should_show_toasts = false;
    let (mut toasting_client, _) = build_center_client();
    for client in [&mut quiet_client, &mut toasting_client] {
        client
            .take_session_notification_queue(session_id, &session_queue, &[], &|_| false)
            .expect("take the attach queue");
    }
    let posted_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Error,
            "pane …a1b2 killed by signal 9.",
            None,
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    for client in [&mut quiet_client, &mut toasting_client] {
        client
            .take_session_notification_post(
                session_queue.get_revision(),
                posted_entry.clone(),
                &|_| false,
            )
            .expect("take the post");
    }

    toasting_client.open_notification_center(Some(&mouse_frame));
    toasting_client.clear_notifications();

    assert_eq!(
        quiet_client.build_notification_toast(&mouse_frame.committed_regions),
        None
    );
    assert_eq!(
        list_merged_entry_texts(&quiet_client),
        vec!["pane …a1b2 killed by signal 9."]
    );
    assert_eq!(
        list_merged_entry_texts(&toasting_client),
        Vec::<String>::new()
    );
}

/// Take the first queue of a new session into `client`, then that
/// session's post of [`BLOCKED_PANE_TEXT`] from a `ProgramBlocked` raise of
/// `pane_id`, a pane the frame does not draw.
fn take_blocked_pane_post(client: &mut Client, pane_id: PaneId) {
    let session_id = SessionId::new();
    let mut session_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    client
        .take_session_notification_queue(session_id, &session_queue, &[], &|_| false)
        .expect("take the attach queue");
    let posted_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Info,
            BLOCKED_PANE_TEXT,
            Some(NotificationSubject::Pane {
                pane_id,
                attention_reason_kind: Some(AttentionReasonKind::ProgramBlocked),
            }),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        )
        .clone();
    client
        .take_session_notification_post(session_queue.get_revision(), posted_entry, &|_| false)
        .expect("take the post");
}

/// A client of [`build_center_client`] that shows the toast of
/// [`take_blocked_pane_post`] in place, the frame it painted with that
/// toast, and the toast's pane.
fn build_blocked_pane_toast_client() -> (Client, MouseFrame, PaneId) {
    let (mut client, mouse_frame) = build_center_client();
    let pane_id = PaneId::new();
    take_blocked_pane_post(&mut client, pane_id);
    client.advance_notification_clocks(Instant::now(), false, &|_| false);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    (client, painted_mouse_frame, pane_id)
}

#[test]
fn a_left_press_on_the_toast_focus_control_returns_a_focus_pane_for_its_pane() {
    let (mut client, painted_mouse_frame, pane_id) = build_blocked_pane_toast_client();

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(TOAST_FOCUS_PANE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(
        painted_mouse_frame
            .viewer_chrome
            .notification_toast
            .map(|notification_toast| notification_toast.toast_control),
        Some(Some(ToastControl::FocusPane))
    );
    assert_eq!(press_answer, Some(vec![build_focus_pane_action(pane_id)]));
}

#[test]
fn a_press_on_the_toast_focus_control_sends_nothing_without_a_link_or_while_a_layout_mode_is_on() {
    let set_ups: [fn(&mut Client); 4] = [
        |client| {
            client.set_link_status(LinkStatus::Redialing(Reconnecting {
                attempt: 1,
                retry_in_seconds: Some(2),
            }));
        },
        |client| client.pane_move_mode = Some(PaneMoveMode::Choice),
        |client| {
            client.placement_state.placement_mode = Some(PlacementMode {
                source_pane_id: PaneId::new(),
                source_tab_id: None,
                destination_tab_id: TabId::new(),
                placement_direction: Direction::Right,
                placement_target: None,
                pending_placement_command_id: None,
            });
        },
        |client| {
            client.placement_state.placement_mode = Some(PlacementMode {
                source_pane_id: PaneId::new(),
                source_tab_id: None,
                destination_tab_id: TabId::new(),
                placement_direction: Direction::Right,
                placement_target: None,
                pending_placement_command_id: Some(CommandId::new()),
            });
            client.placement_state.placement_mode_lifetime = PlacementModeLifetime::UntilDragEnds;
            assert!(!client.is_placement_mode_active());
        },
    ];
    for (set_up_index, set_up) in set_ups.into_iter().enumerate() {
        let (mut client, painted_mouse_frame, _) = build_blocked_pane_toast_client();
        set_up(&mut client);
        assert_eq!(
            client.get_notification_history().find_shown_toast_number(),
            painted_mouse_frame.drawn_notifications.toast_number,
            "set-up {set_up_index} keeps the drawn toast"
        );

        let press_answer = client.handle_notification_toast_mouse(
            build_left_mouse_press(TOAST_FOCUS_PANE_CONTROL_CELL),
            &painted_mouse_frame,
            Instant::now(),
        );

        assert_eq!(press_answer, Some(Vec::new()), "set-up {set_up_index}");
    }
}

#[test]
fn a_press_on_the_toast_focus_control_of_a_pane_closed_since_the_paint_sends_nothing() {
    let (mut client, painted_mouse_frame, pane_id) = build_blocked_pane_toast_client();
    client.apply_notification_pane_removal(pane_id);

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(TOAST_FOCUS_PANE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
}

#[test]
fn a_right_press_on_the_toast_focus_control_is_taken_and_sends_nothing() {
    let (mut client, painted_mouse_frame, _) = build_blocked_pane_toast_client();

    let press_answer = client.handle_notification_toast_mouse(
        build_right_mouse_press(TOAST_FOCUS_PANE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
}

#[test]
fn a_press_on_the_toast_focus_control_closes_the_open_tray() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.client_config.should_reduce_motion = true;
    client.apply_client_action(ClientActionKind::ToggleFloatingPaneTray, Some(&mouse_frame));
    assert!(client.floating_pane_tray.is_some());
    let pane_id = PaneId::new();
    take_blocked_pane_post(&mut client, pane_id);
    client.advance_notification_clocks(Instant::now(), false, &|_| false);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(TOAST_FOCUS_PANE_CONTROL_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(vec![build_focus_pane_action(pane_id)]));
    assert_eq!(client.floating_pane_tray, None);
}

#[test]
fn a_left_press_on_a_cards_focus_button_closes_the_center_and_returns_a_focus_pane() {
    let (mut client, mouse_frame) = build_center_client();
    let pane_id = PaneId::new();
    take_blocked_pane_post(&mut client, pane_id);
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(NEWEST_CARD_FOCUS_PANE_BUTTON_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(vec![build_focus_pane_action(pane_id)]));
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
    assert_eq!(list_merged_entry_texts(&client), vec![BLOCKED_PANE_TEXT]);
}

#[test]
fn a_press_on_the_focus_button_of_a_card_whose_pane_closed_since_the_paint_keeps_the_center_open() {
    let (mut client, mouse_frame) = build_center_client();
    let pane_id = PaneId::new();
    take_blocked_pane_post(&mut client, pane_id);
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    client.apply_notification_pane_removal(pane_id);

    let press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(NEWEST_CARD_FOCUS_PANE_BUTTON_CELL),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
}

#[test]
fn a_blocked_program_toast_rings_only_with_the_bell_on_and_a_terminal_output() {
    for (should_ring_attention_bell, is_output_terminal, is_bell_due) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let (mut client, _) = build_center_client();
        client
            .client_config
            .notifications
            .should_ring_attention_bell = should_ring_attention_bell;
        client.set_output_terminal(is_output_terminal);
        take_blocked_pane_post(&mut client, PaneId::new());

        assert_eq!(
            client.advance_notification_clocks(Instant::now(), false, &|_| false),
            is_bell_due,
            "attention-bell {should_ring_attention_bell}, terminal output {is_output_terminal}"
        );
    }
}

#[test]
fn a_blocked_program_toast_rings_whatever_keyboard_focus_the_terminal_reported() {
    for reported_is_terminal_focused in [None, Some(true), Some(false)] {
        let (mut client, _) = build_center_client();
        client.set_output_terminal(true);
        if let Some(is_terminal_focused) = reported_is_terminal_focused {
            client.handle_outer_terminal_focus_change(is_terminal_focused);
        }
        take_blocked_pane_post(&mut client, PaneId::new());

        assert!(
            client.advance_notification_clocks(Instant::now(), false, &|_| false),
            "reported terminal focus {reported_is_terminal_focused:?}"
        );
    }
}

/// A client whose center is open and holds two download offers, ids `[1;
/// 32]` then `[2; 32]`, and the notice `pane closed`, the newest entry
/// selected.
fn build_download_offer_center_client() -> (Client, TransferId, TransferId) {
    let mut client = build_test_client();
    let first_download_id = TransferId::from_bytes([1; 32]);
    let second_download_id = TransferId::from_bytes([2; 32]);
    assert!(client.post_download_offer_notification(
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
        first_download_id,
        SystemTime::UNIX_EPOCH,
    ));
    assert!(client.post_download_offer_notification(
        "desk sends b.pdf (1.5 kB) to your Downloads folder.",
        second_download_id,
        SystemTime::UNIX_EPOCH,
    ));
    client.post_core_notification(
        NotificationSeverity::Info,
        "pane closed",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );
    client.notification_history.open_notification_center(true);
    (client, first_download_id, second_download_id)
}

/// Select the entry of `client` whose text is `entry_text`.
fn select_entry_with_text(client: &mut Client, entry_text: &str) {
    let notification_id = client
        .get_notification_history()
        .list_merged_entries()
        .find(|notification_entry| notification_entry.text == entry_text)
        .map(|notification_entry| notification_entry.notification_id)
        .expect("the entry is held");
    client.notification_history.select_entry(notification_id);
}

#[test]
fn two_download_offers_with_the_same_text_stay_two_entries() {
    let mut client = build_test_client();
    for download_id_byte in [1, 2] {
        assert!(client.post_download_offer_notification(
            "desk sends a.pdf (1.5 kB) to your Downloads folder.",
            TransferId::from_bytes([download_id_byte; 32]),
            SystemTime::UNIX_EPOCH,
        ));
    }

    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![
            TransferId::from_bytes([1; 32]),
            TransferId::from_bytes([2; 32])
        ]
    );
}

#[test]
fn enter_on_a_selected_download_offer_queues_save_and_removes_its_entry() {
    let (mut client, first_download_id, second_download_id) = build_download_offer_center_client();
    select_entry_with_text(
        &mut client,
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
    );

    let (_, mouse_frame) = build_center_client();
    let mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    client.answer_selected_download(DownloadAnswer::Save, Some(&mouse_frame));

    assert_eq!(
        client.take_download_answers(),
        vec![(first_download_id, DownloadAnswer::Save)]
    );
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![second_download_id]
    );
    assert_eq!(client.take_download_answers(), Vec::new());
}

#[test]
fn an_answer_key_on_an_entry_that_is_no_download_offer_changes_nothing() {
    let (mut client, first_download_id, second_download_id) = build_download_offer_center_client();
    select_entry_with_text(&mut client, "pane closed");

    client.answer_selected_download(DownloadAnswer::Deny, None);

    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![first_download_id, second_download_id]
    );
}

#[test]
fn dismissing_a_selected_download_offer_keeps_it_and_answers_nothing() {
    let (mut client, first_download_id, second_download_id) = build_download_offer_center_client();
    select_entry_with_text(
        &mut client,
        "desk sends b.pdf (1.5 kB) to your Downloads folder.",
    );

    client.dismiss_selected_notification(None);

    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![first_download_id, second_download_id]
    );
}

#[test]
fn clear_all_keeps_every_download_offer_and_answers_nothing() {
    let (mut client, first_download_id, second_download_id) = build_download_offer_center_client();

    client.clear_notifications();

    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_entry_texts(&client),
        vec![
            "desk sends a.pdf (1.5 kB) to your Downloads folder.".to_string(),
            "desk sends b.pdf (1.5 kB) to your Downloads folder.".to_string(),
        ]
    );
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![first_download_id, second_download_id]
    );
}

#[test]
fn a_full_history_evicts_its_oldest_entry_that_asks_about_no_download() {
    let mut client = build_test_client();
    assert!(client.post_download_offer_notification(
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
        TransferId::from_bytes([1; 32]),
        SystemTime::UNIX_EPOCH,
    ));
    for notice_number in 0..256 {
        client.post_core_notification(
            NotificationSeverity::Info,
            &format!("notice {notice_number}"),
            NonZeroU32::MIN,
            SystemTime::UNIX_EPOCH,
        );
    }

    let entry_texts = list_test_entry_texts(&client);

    assert_eq!(entry_texts.len(), 256);
    assert_eq!(
        entry_texts[0],
        "desk sends a.pdf (1.5 kB) to your Downloads folder."
    );
    assert_eq!(entry_texts[1], "notice 1");
}

/// Post as many download offers on `client` as its history holds questions.
/// The offer of index `n` has the id bytes `[n; 32]`.
pub(crate) fn fill_with_questions(client: &mut Client) {
    for download_id_byte in 0..=254 {
        assert!(client.post_download_offer_notification(
            "desk sends a.pdf (1.5 kB) to your Downloads folder.",
            TransferId::from_bytes([download_id_byte; 32]),
            SystemTime::UNIX_EPOCH,
        ));
    }
}

#[test]
fn a_history_full_of_questions_takes_no_other_question_and_every_notice() {
    let mut client = build_test_client();
    fill_with_questions(&mut client);
    let now = SystemTime::UNIX_EPOCH;

    assert!(!client.post_download_offer_notification(
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
        TransferId::from_bytes([255; 32]),
        now,
    ));
    assert!(!client.post_remote_action_request_notification("desk", now));
    for notice_text in ["first notice", "second notice"] {
        client.post_core_notification(
            NotificationSeverity::Info,
            notice_text,
            NonZeroU32::MIN,
            now,
        );
    }

    assert_eq!(
        list_test_download_offer_ids(&client),
        (0..=254)
            .map(|download_id_byte| TransferId::from_bytes([download_id_byte; 32]))
            .collect::<Vec<_>>()
    );
    let entry_texts = list_test_entry_texts(&client);
    assert_eq!(entry_texts.len(), 256);
    assert_eq!(entry_texts[255], "second notice");
    assert_eq!(
        client
            .get_notification_history()
            .build_notification_view()
            .dropped_entry_count,
        1,
        "the second notice takes the place of the first"
    );
}

/// Posts one question to a client, and returns whether it found a place.
type PostQuestion<'question> = &'question dyn Fn(&mut Client) -> bool;

/// A program on the session's machine waits for each of these answers, and the
/// person at this terminal sees why none came.
#[test]
fn a_question_of_a_session_that_finds_no_place_says_so() {
    let pane_id = PaneId::new();
    let pane_label = pane_id.format_short_label();
    let now = SystemTime::UNIX_EPOCH;
    let post_questions: [(PostQuestion, String); 3] = [
        (
            &|client| {
                client.post_open_request_notification(
                    "pane …a1b2 on desk asks to open a:b",
                    1,
                    true,
                    now,
                )
            },
            "pane …a1b2 on desk asks to open a:b".to_string(),
        ),
        (
            &|client| {
                client.post_viewer_socket_request_notification(
                    pane_id,
                    "SSH_AUTH_SOCK",
                    "desk",
                    1,
                    now,
                )
            },
            format!("{pane_label} on desk asks to use your ssh agent (SSH_AUTH_SOCK)."),
        ),
        (
            &|client| client.post_clipboard_read_request_notification(pane_id, "desk", 1, now),
            format!("{pane_label} on desk asks to read your clipboard."),
        ),
    ];
    for (post_question, question_text) in post_questions {
        let mut client = build_test_client();
        fill_with_questions(&mut client);

        assert!(!post_question(&mut client));

        let newest_entry = client
            .get_notification_history()
            .list_merged_entries()
            .last()
            .expect("the warning");
        assert_eq!(newest_entry.severity, NotificationSeverity::Warning);
        assert_eq!(
            newest_entry.text,
            format!(
                "{question_text} koshi could not ask you, because 255 questions wait in this terminal."
            )
        );
    }
}

/// The text of every entry `client` holds, oldest first.
fn list_test_entry_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

#[test]
fn a_shown_download_offer_toast_draws_the_download_answer_controls() {
    let mut client = build_test_client();
    assert!(client.post_download_offer_notification(
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
        TransferId::from_bytes([1; 32]),
        SystemTime::UNIX_EPOCH,
    ));

    assert_eq!(
        client.get_notification_history().find_toast_question_kind(),
        Some(QuestionKind::Download)
    );
    assert_eq!(
        client.find_toast_control(),
        Some(ToastControl::QuestionAnswers(QuestionKind::Download))
    );
}

/// A client whose toast shows the download offer `[1; 32]`, and the frame
/// that client paints with that toast slid fully in.
fn build_download_offer_toast_client() -> (Client, MouseFrame, Instant) {
    let (mut client, mouse_frame) = build_sliding_center_client();
    assert!(client.post_download_offer_notification(
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
        TransferId::from_bytes([1; 32]),
        SystemTime::UNIX_EPOCH,
    ));
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    (client, painted_mouse_frame, start)
}

/// The first cell, row by row, that `painted_mouse_frame` resolves to
/// `hit_region`.
fn find_region_cell(painted_mouse_frame: &MouseFrame, hit_region: HitRegion) -> Point {
    let viewport_size = painted_mouse_frame.client_snapshot.viewport_size;
    (0..viewport_size.row_count)
        .flat_map(|row| (0..viewport_size.column_count).map(move |column| Point { column, row }))
        .find(|screen_point| {
            resolve_hit_region(
                build_frame_layout_without_keybinding_hint_popup(painted_mouse_frame),
                *screen_point,
            ) == hit_region
        })
        .expect("the frame draws the region")
}

#[test]
fn a_left_press_on_the_toast_save_control_queues_save_and_removes_the_offer() {
    let (mut client, painted_mouse_frame, _) = build_download_offer_toast_client();
    let save_cell = find_region_cell(
        &painted_mouse_frame,
        HitRegion::NotificationToastQuestionAnswer {
            question_answer: QuestionAnswer::SaveDownload,
        },
    );

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(save_cell),
        &painted_mouse_frame,
        compute_steady_press_time(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.take_download_answers(),
        vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Save)]
    );
    assert_eq!(list_test_download_offer_ids(&client), Vec::new());
}

#[test]
fn a_left_press_on_the_toast_decline_control_queues_decline_and_removes_the_offer() {
    let (mut client, painted_mouse_frame, _) = build_download_offer_toast_client();
    let decline_cell = find_region_cell(
        &painted_mouse_frame,
        HitRegion::NotificationToastQuestionAnswer {
            question_answer: QuestionAnswer::DenyDownload,
        },
    );

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(decline_cell),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.take_download_answers(),
        vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Deny)]
    );
    assert_eq!(list_test_download_offer_ids(&client), Vec::new());
}

#[test]
fn a_right_press_on_the_toast_save_control_answers_nothing() {
    let (mut client, painted_mouse_frame, _) = build_download_offer_toast_client();
    let save_cell = find_region_cell(
        &painted_mouse_frame,
        HitRegion::NotificationToastQuestionAnswer {
            question_answer: QuestionAnswer::SaveDownload,
        },
    );

    let press_answer = client.handle_notification_toast_mouse(
        build_right_mouse_press(save_cell),
        &painted_mouse_frame,
        Instant::now(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![TransferId::from_bytes([1; 32])]
    );
}

#[test]
fn a_press_on_an_answer_that_allows_acts_only_once_the_toast_was_drawn_in_place_400_ms() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_test_download_offer(&mut client);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    let painted_at = compute_instant_after_milliseconds(start, 1000);
    client.advance_notification_clocks(painted_at, false, &|_| false);
    let painted_mouse_frame = paint_mouse_frame_at(&mut client, &mouse_frame, painted_at);
    let repainted_mouse_frame = paint_mouse_frame_at(
        &mut client,
        &mouse_frame,
        compute_instant_after_milliseconds(painted_at, 300),
    );
    assert_eq!(repainted_mouse_frame, painted_mouse_frame);
    let save_cell = find_region_cell(
        &painted_mouse_frame,
        HitRegion::NotificationToastQuestionAnswer {
            question_answer: QuestionAnswer::SaveDownload,
        },
    );

    let early_press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(save_cell),
        &painted_mouse_frame,
        compute_instant_after_milliseconds(painted_at, 399),
    );

    assert_eq!(early_press_answer, Some(Vec::new()));
    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![TransferId::from_bytes([1; 32])]
    );

    let steady_press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(save_cell),
        &painted_mouse_frame,
        compute_instant_after_milliseconds(painted_at, 400),
    );

    assert_eq!(steady_press_answer, Some(Vec::new()));
    assert_eq!(
        client.take_download_answers(),
        vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Save)]
    );
}

#[test]
fn a_press_on_a_refusal_acts_on_the_frame_that_first_draws_the_toast_in_place() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    post_test_download_offer(&mut client);
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    let painted_at = compute_instant_after_milliseconds(start, 1000);
    client.advance_notification_clocks(painted_at, false, &|_| false);
    let painted_mouse_frame = paint_mouse_frame_at(&mut client, &mouse_frame, painted_at);
    let deny_cell = find_region_cell(
        &painted_mouse_frame,
        HitRegion::NotificationToastQuestionAnswer {
            question_answer: QuestionAnswer::DenyDownload,
        },
    );

    let press_answer = client.handle_notification_toast_mouse(
        build_left_mouse_press(deny_cell),
        &painted_mouse_frame,
        painted_at,
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.take_download_answers(),
        vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Deny)]
    );
}

#[test]
fn a_press_on_a_card_answer_that_allows_acts_only_once_the_center_was_drawn_in_place_400_ms() {
    let (mut client, mouse_frame) = build_center_client();
    post_test_download_offer(&mut client);
    open_center(&mut client, &mouse_frame);
    let painted_at = Instant::now();
    let painted_mouse_frame = paint_mouse_frame_at(&mut client, &mouse_frame, painted_at);
    let center_layout =
        find_drawn_notification_center_layout(painted_mouse_frame.build_frame_layout())
            .expect("the frame draws the center");
    let viewport_size = painted_mouse_frame.client_snapshot.viewport_size;
    let save_cell = (0..viewport_size.row_count)
        .flat_map(|row| (0..viewport_size.column_count).map(move |column| Point { column, row }))
        .find(|screen_point| {
            center_layout
                .find_resting_point(*screen_point)
                .and_then(|resting_point| {
                    find_notification_card_at(
                        &painted_mouse_frame.drawn_notifications.center_card_rows,
                        &center_layout,
                        resting_point,
                    )
                })
                .is_some_and(|card_hit| {
                    card_hit.pressed_button
                        == Some(CardButton::QuestionAnswer(QuestionAnswer::SaveDownload))
                })
        })
        .expect("the card draws Save");

    let early_press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(save_cell),
        &painted_mouse_frame,
        compute_instant_after_milliseconds(painted_at, 399),
    );

    assert_eq!(early_press_answer, Some(Vec::new()));
    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![TransferId::from_bytes([1; 32])]
    );

    let steady_press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(save_cell),
        &painted_mouse_frame,
        compute_instant_after_milliseconds(painted_at, 400),
    );

    assert_eq!(steady_press_answer, Some(Vec::new()));
    assert_eq!(
        client.take_download_answers(),
        vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Save)]
    );
}

#[test]
fn a_steady_placement_keeps_its_start_while_the_frames_draw_it_and_restarts_on_a_change() {
    let start = Instant::now();
    let mut steady_placement = None;

    update_steady_placement(&mut steady_placement, Some(1), start);
    update_steady_placement(
        &mut steady_placement,
        Some(1),
        compute_instant_after_milliseconds(start, 300),
    );
    assert_eq!(
        steady_placement,
        Some(SteadyPlacement {
            drawn_placement: 1,
            drawn_since: start,
        })
    );

    update_steady_placement(
        &mut steady_placement,
        Some(2),
        compute_instant_after_milliseconds(start, 500),
    );
    assert_eq!(
        steady_placement,
        Some(SteadyPlacement {
            drawn_placement: 2,
            drawn_since: compute_instant_after_milliseconds(start, 500),
        })
    );

    update_steady_placement(
        &mut steady_placement,
        None,
        compute_instant_after_milliseconds(start, 600),
    );
    assert_eq!(steady_placement, None);
    assert!(!is_drawn_steadily(
        start,
        compute_instant_after_milliseconds(start, 399)
    ));
    assert!(is_drawn_steadily(
        start,
        compute_instant_after_milliseconds(start, 400)
    ));
}

#[test]
fn enter_and_delete_typed_while_the_offer_toast_shows_reach_the_pane_and_answer_nothing() {
    let (mut client, _, start) = build_download_offer_toast_client();

    for named_key in [NamedKey::Enter, NamedKey::Delete] {
        let key_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(named_key));
        assert_eq!(
            client.resolve_key(key_chord, build_input_read_stamp(start)),
            KeyOutcome::PassThrough(key_chord)
        );
    }

    assert_eq!(client.take_download_answers(), Vec::new());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![TransferId::from_bytes([1; 32])]
    );
}

/// Every download offer an entry of `client` asks about, oldest entry first.
pub(crate) fn list_test_download_offer_ids(client: &Client) -> Vec<TransferId> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter_map(|notification_entry| {
            client
                .get_notification_history()
                .find_entry_download_id(notification_entry.notification_id)
        })
        .collect()
}

/// The question text of the open request every open test here posts.
const OPEN_REQUEST_QUESTION_TEXT: &str = "pane …a1b2 on desk asks to open zoommtg://join?id=1";

/// Every open request an entry of `client` asks about, oldest entry first.
fn list_test_open_request_ids(client: &Client) -> Vec<u64> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter_map(|notification_entry| match notification_entry.subject {
            Some(NotificationSubject::OpenRequest {
                open_on_viewer_request_id,
                ..
            }) => Some(open_on_viewer_request_id),
            _ => None,
        })
        .collect()
}

/// A client whose toast shows the open request `7`, offering `Always` when
/// `can_trust_url_scheme`, and the frame that client paints with that
/// toast slid fully in.
fn build_open_request_toast_client(can_trust_url_scheme: bool) -> (Client, MouseFrame, Instant) {
    let (mut client, mouse_frame) = build_sliding_center_client();
    assert!(client.post_open_request_notification(
        OPEN_REQUEST_QUESTION_TEXT,
        7,
        can_trust_url_scheme,
        SystemTime::UNIX_EPOCH,
    ));
    let start = Instant::now();
    client.advance_notification_clocks(start, false, &|_| false);
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 1000),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    (client, painted_mouse_frame, start)
}

#[test]
fn a_shown_open_request_toast_draws_the_answers_its_question_offers() {
    let (client, _, _) = build_open_request_toast_client(true);
    assert_eq!(
        client.find_toast_control(),
        Some(ToastControl::QuestionAnswers(
            QuestionKind::OpenOrTrustScheme
        ))
    );

    let (client, _, _) = build_open_request_toast_client(false);
    assert_eq!(
        client.find_toast_control(),
        Some(ToastControl::QuestionAnswers(QuestionKind::Open))
    );
}

#[test]
fn a_left_press_on_each_open_request_toast_answer_queues_it_and_removes_the_question() {
    for (question_answer, viewer_open_answer) in [
        (QuestionAnswer::Open, ViewerOpenAnswer::Open),
        (QuestionAnswer::AlwaysOpen, ViewerOpenAnswer::AlwaysOpen),
        (QuestionAnswer::DenyOpen, ViewerOpenAnswer::Deny),
    ] {
        let (mut client, painted_mouse_frame, _) = build_open_request_toast_client(true);
        let answer_cell = find_region_cell(
            &painted_mouse_frame,
            HitRegion::NotificationToastQuestionAnswer { question_answer },
        );

        let press_answer = client.handle_notification_toast_mouse(
            build_left_mouse_press(answer_cell),
            &painted_mouse_frame,
            compute_steady_press_time(),
        );

        assert_eq!(press_answer, Some(Vec::new()));
        assert_eq!(
            client.take_viewer_open_answers(),
            vec![(7, viewer_open_answer)]
        );
        assert_eq!(list_test_open_request_ids(&client), Vec::<u64>::new());
        assert_eq!(client.take_download_answers(), Vec::new());
    }
}

#[test]
fn enter_and_delete_typed_while_the_open_request_toast_shows_reach_the_pane_and_answer_nothing() {
    let (mut client, _, start) = build_open_request_toast_client(true);

    for named_key in [NamedKey::Enter, NamedKey::Delete] {
        let key_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(named_key));
        assert_eq!(
            client.resolve_key(key_chord, build_input_read_stamp(start)),
            KeyOutcome::PassThrough(key_chord)
        );
    }

    assert_eq!(client.take_viewer_open_answers(), Vec::new());
    assert_eq!(list_test_open_request_ids(&client), vec![7]);
}

#[test]
fn a_left_press_on_always_on_an_open_request_card_queues_always_and_removes_the_question() {
    let (mut client, mouse_frame) = build_center_client();
    assert!(client.post_open_request_notification(
        OPEN_REQUEST_QUESTION_TEXT,
        7,
        true,
        SystemTime::UNIX_EPOCH,
    ));
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let press_answer = client.handle_notification_center_mouse(
        build_left_mouse_press(Point { column: 66, row: 2 }),
        &painted_mouse_frame,
        compute_steady_press_time(),
    );

    assert_eq!(press_answer, Some(Vec::new()));
    assert_eq!(
        client.take_viewer_open_answers(),
        vec![(7, ViewerOpenAnswer::AlwaysOpen)]
    );
    assert_eq!(list_test_open_request_ids(&client), Vec::<u64>::new());
}

/// Every answer `client` queued since the last take, one list per kind of
/// question.
#[derive(Debug, Default, PartialEq, Eq)]
struct QueuedTestAnswers {
    download_answers: Vec<(TransferId, DownloadAnswer)>,
    viewer_open_answers: Vec<(u64, ViewerOpenAnswer)>,
    viewer_socket_answers: Vec<(u64, ViewerSocketAnswer)>,
    clipboard_read_answers: Vec<(u64, ClipboardReadAnswer)>,
    remote_action_answer: Option<bool>,
}

/// Take every answer `client` queued.
fn take_queued_test_answers(client: &mut Client) -> QueuedTestAnswers {
    QueuedTestAnswers {
        download_answers: client.take_download_answers(),
        viewer_open_answers: client.take_viewer_open_answers(),
        viewer_socket_answers: client.take_viewer_socket_answers(),
        clipboard_read_answers: client.take_clipboard_read_answers(),
        remote_action_answer: client.take_remote_action_answer(),
    }
}

/// Post the download offer `[1; 32]`.
fn post_test_download_offer(client: &mut Client) {
    assert!(client.post_download_offer_notification(
        "desk sends a.pdf (1.5 kB) to your Downloads folder.",
        TransferId::from_bytes([1; 32]),
        SystemTime::UNIX_EPOCH,
    ));
}

/// Post the open request `7`, which offers `Open`, `Always` and `Deny`.
fn post_test_open_request(client: &mut Client) {
    assert!(client.post_open_request_notification(
        OPEN_REQUEST_QUESTION_TEXT,
        7,
        true,
        SystemTime::UNIX_EPOCH,
    ));
}

/// Post the viewer socket request `7`.
fn post_test_viewer_socket_request(client: &mut Client) {
    assert!(client.post_viewer_socket_request_notification(
        PaneId::new(),
        "SSH_AUTH_SOCK",
        "desk",
        7,
        SystemTime::UNIX_EPOCH,
    ));
}

/// Post the clipboard read request `7`.
fn post_test_clipboard_read_request(client: &mut Client) {
    assert!(client.post_clipboard_read_request_notification(
        PaneId::new(),
        "desk",
        7,
        SystemTime::UNIX_EPOCH,
    ));
}

/// Post the question whether `desk` may act on this machine.
fn post_test_remote_action_request(client: &mut Client) {
    assert!(client.post_remote_action_request_notification("desk", SystemTime::UNIX_EPOCH));
}

/// One kind of question: how it is posted and withdrawn, and what its answers
/// queue.
struct TestQuestion {
    /// Posts the question to a client.
    post_question: fn(&mut Client),
    /// Removes the question with no answer.
    withdraw_question: fn(&mut Client),
    /// What the first answer queues.
    accepted_answers: QueuedTestAnswers,
    /// What the last answer queues.
    declined_answers: QueuedTestAnswers,
}

/// One question of every kind.
fn list_test_questions() -> Vec<TestQuestion> {
    vec![
        TestQuestion {
            post_question: post_test_download_offer,
            withdraw_question: |client| {
                client.remove_download_offer_notification(TransferId::from_bytes([1; 32]));
            },
            accepted_answers: QueuedTestAnswers {
                download_answers: vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Save)],
                ..QueuedTestAnswers::default()
            },
            declined_answers: QueuedTestAnswers {
                download_answers: vec![(TransferId::from_bytes([1; 32]), DownloadAnswer::Deny)],
                ..QueuedTestAnswers::default()
            },
        },
        TestQuestion {
            post_question: post_test_open_request,
            withdraw_question: |client| client.remove_open_request_notification(7),
            accepted_answers: QueuedTestAnswers {
                viewer_open_answers: vec![(7, ViewerOpenAnswer::Open)],
                ..QueuedTestAnswers::default()
            },
            declined_answers: QueuedTestAnswers {
                viewer_open_answers: vec![(7, ViewerOpenAnswer::Deny)],
                ..QueuedTestAnswers::default()
            },
        },
        TestQuestion {
            post_question: post_test_viewer_socket_request,
            withdraw_question: |client| {
                client.remove_viewer_socket_request_notification(7);
            },
            accepted_answers: QueuedTestAnswers {
                viewer_socket_answers: vec![(7, ViewerSocketAnswer::AllowOnce)],
                ..QueuedTestAnswers::default()
            },
            declined_answers: QueuedTestAnswers {
                viewer_socket_answers: vec![(7, ViewerSocketAnswer::DenyShareSocket)],
                ..QueuedTestAnswers::default()
            },
        },
        TestQuestion {
            post_question: post_test_clipboard_read_request,
            withdraw_question: |client| {
                client.remove_clipboard_read_request_notification(7);
            },
            accepted_answers: QueuedTestAnswers {
                clipboard_read_answers: vec![(7, ClipboardReadAnswer::AllowOnce)],
                ..QueuedTestAnswers::default()
            },
            declined_answers: QueuedTestAnswers {
                clipboard_read_answers: vec![(7, ClipboardReadAnswer::Deny)],
                ..QueuedTestAnswers::default()
            },
        },
        TestQuestion {
            post_question: post_test_remote_action_request,
            withdraw_question: Client::remove_remote_action_request_notification,
            accepted_answers: QueuedTestAnswers {
                remote_action_answer: Some(true),
                ..QueuedTestAnswers::default()
            },
            declined_answers: QueuedTestAnswers {
                remote_action_answer: Some(false),
                ..QueuedTestAnswers::default()
            },
        },
    ]
}

#[test]
fn accepting_and_declining_answer_a_selected_question_of_every_kind_and_remove_its_card() {
    for TestQuestion {
        post_question,
        accepted_answers,
        declined_answers,
        ..
    } in list_test_questions()
    {
        for (client_action_kind, expected_answers) in [
            (ClientActionKind::AcceptSelectedQuestion, accepted_answers),
            (ClientActionKind::DenySelectedQuestion, declined_answers),
        ] {
            let (mut client, mouse_frame) = build_center_client();
            post_question(&mut client);
            open_center(&mut client, &mouse_frame);
            let mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

            client.apply_client_action(client_action_kind, Some(&mouse_frame));

            assert_eq!(take_queued_test_answers(&mut client), expected_answers);
            assert_eq!(list_merged_entry_texts(&client), Vec::<String>::new());
            assert!(!client.notification_history.is_notification_center_open());
        }
    }
}

#[test]
fn a_withdrawn_question_of_every_kind_leaves_the_next_question_unselected_and_unanswered() {
    let mut older_questions = list_test_questions();
    older_questions.rotate_left(1);
    for (withdrawn_question, older_question) in
        list_test_questions().into_iter().zip(older_questions)
    {
        let (mut client, mouse_frame) = build_center_client();
        (older_question.post_question)(&mut client);
        let older_question_texts = list_merged_entry_texts(&client);
        (withdrawn_question.post_question)(&mut client);
        open_center(&mut client, &mouse_frame);
        assert_eq!(
            find_selected_text(&client),
            list_merged_entry_texts(&client).pop()
        );

        (withdrawn_question.withdraw_question)(&mut client);
        for client_action_kind in [
            ClientActionKind::AcceptSelectedQuestion,
            ClientActionKind::DenySelectedQuestion,
            ClientActionKind::SaveSelectedDownload,
            ClientActionKind::DenySelectedDownload,
            ClientActionKind::DismissSelectedNotification,
        ] {
            client.apply_client_action(client_action_kind, Some(&mouse_frame));
        }

        assert_eq!(find_selected_text(&client), None);
        assert_eq!(
            take_queued_test_answers(&mut client),
            QueuedTestAnswers::default()
        );
        assert_eq!(list_merged_entry_texts(&client), older_question_texts);

        client.apply_client_action(
            ClientActionKind::SelectOlderNotification,
            Some(&mouse_frame),
        );
        let mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
        client.apply_client_action(ClientActionKind::AcceptSelectedQuestion, Some(&mouse_frame));

        assert_eq!(
            take_queued_test_answers(&mut client),
            older_question.accepted_answers
        );
        assert_eq!(list_merged_entry_texts(&client), Vec::<String>::new());
    }
}

#[test]
fn an_answer_key_pressed_twice_answers_one_question_and_leaves_the_next_unselected() {
    for (client_action_kind, expected_download_answer) in [
        (
            ClientActionKind::AcceptSelectedQuestion,
            DownloadAnswer::Save,
        ),
        (ClientActionKind::DenySelectedQuestion, DownloadAnswer::Deny),
        (ClientActionKind::SaveSelectedDownload, DownloadAnswer::Save),
        (ClientActionKind::DenySelectedDownload, DownloadAnswer::Deny),
    ] {
        let (mut client, mouse_frame) = build_center_client();
        post_test_remote_action_request(&mut client);
        assert!(client.post_download_offer_notification(
            "older offer",
            TransferId::from_bytes([2; 32]),
            SystemTime::UNIX_EPOCH,
        ));
        post_test_download_offer(&mut client);
        open_center(&mut client, &mouse_frame);
        let mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

        client.apply_client_action(client_action_kind, Some(&mouse_frame));
        client.apply_client_action(client_action_kind, Some(&mouse_frame));

        assert_eq!(find_selected_text(&client), None);
        assert_eq!(
            take_queued_test_answers(&mut client),
            QueuedTestAnswers {
                download_answers: vec![(TransferId::from_bytes([1; 32]), expected_download_answer)],
                ..QueuedTestAnswers::default()
            }
        );
        assert_eq!(
            list_merged_entry_texts(&client),
            vec![REMOTE_ACTION_QUESTION_TEXT, "older offer"]
        );
    }
}

#[test]
fn the_center_closes_after_its_last_question_is_answered_and_its_plain_cards_stay() {
    let (mut client, mouse_frame) = build_center_client();
    post_test_remote_action_request(&mut client);
    post_own_entries(&mut client, 1);
    post_test_open_request(&mut client);
    open_center(&mut client, &mouse_frame);
    let mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    client.apply_client_action(ClientActionKind::AcceptSelectedQuestion, Some(&mouse_frame));

    assert_eq!(find_selected_text(&client), Some("entry 0".to_string()));
    assert!(client.notification_history.is_notification_center_open());

    select_entry_with_text(&mut client, REMOTE_ACTION_QUESTION_TEXT);
    client.apply_client_action(ClientActionKind::DenySelectedQuestion, Some(&mouse_frame));

    assert!(!client.notification_history.is_notification_center_open());
    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0"]);
}

#[test]
fn accepting_and_declining_do_nothing_on_a_plain_card_and_on_a_closed_center() {
    for client_action_kind in [
        ClientActionKind::AcceptSelectedQuestion,
        ClientActionKind::DenySelectedQuestion,
    ] {
        let (mut client, mouse_frame) = build_center_client();
        post_test_remote_action_request(&mut client);
        client.apply_client_action(client_action_kind, Some(&mouse_frame));
        post_own_entries(&mut client, 1);
        open_center(&mut client, &mouse_frame);
        select_entry_with_text(&mut client, "entry 0");
        client.apply_client_action(client_action_kind, Some(&mouse_frame));

        assert_eq!(find_selected_text(&client), Some("entry 0".to_string()));
        assert_eq!(
            take_queued_test_answers(&mut client),
            QueuedTestAnswers::default()
        );
        assert_eq!(
            list_merged_entry_texts(&client),
            vec![REMOTE_ACTION_QUESTION_TEXT, "entry 0"]
        );
    }
}

#[test]
fn dismissing_and_clearing_keep_a_question_of_every_kind() {
    for TestQuestion { post_question, .. } in list_test_questions() {
        let (mut client, mouse_frame) = build_center_client();
        post_question(&mut client);
        let question_texts = list_merged_entry_texts(&client);
        open_center(&mut client, &mouse_frame);

        client.apply_client_action(
            ClientActionKind::DismissSelectedNotification,
            Some(&mouse_frame),
        );
        client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));

        assert_eq!(list_merged_entry_texts(&client), question_texts);
        assert_eq!(
            take_queued_test_answers(&mut client),
            QueuedTestAnswers::default()
        );
    }
}

/// A client whose center opened on the question whether `desk` may act on this
/// machine, with the plain card `entry 0` below it.
fn build_question_center_client() -> (Client, MouseFrame) {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 1);
    post_test_remote_action_request(&mut client);
    open_center(&mut client, &mouse_frame);
    (client, mouse_frame)
}

#[test]
fn a_question_that_ends_with_no_answer_closes_the_center_that_opened_for_it() {
    for TestQuestion {
        post_question,
        withdraw_question,
        ..
    } in list_test_questions()
    {
        let (mut client, mouse_frame) = build_center_client();
        post_question(&mut client);
        open_center(&mut client, &mouse_frame);
        client.close_notification_center_without_questions();
        assert!(client.notification_history.is_notification_center_open());

        withdraw_question(&mut client);
        client.close_notification_center_without_questions();

        assert!(!client.notification_history.is_notification_center_open());
    }
}

#[test]
fn a_press_on_the_last_answer_of_a_card_closes_the_center_that_opened_for_it() {
    let (mut client, mouse_frame) = build_center_client();
    post_test_open_request(&mut client);
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    client.handle_notification_center_mouse(
        build_left_mouse_press(Point { column: 66, row: 2 }),
        &painted_mouse_frame,
        compute_steady_press_time(),
    );

    assert_eq!(
        client.take_viewer_open_answers(),
        vec![(7, ViewerOpenAnswer::AlwaysOpen)]
    );
    assert!(!client.notification_history.is_notification_center_open());
}

#[test]
fn a_center_opened_with_no_question_stays_after_its_last_question() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 1);
    open_center(&mut client, &mouse_frame);
    post_test_remote_action_request(&mut client);
    select_entry_with_text(&mut client, REMOTE_ACTION_QUESTION_TEXT);

    client.apply_client_action(ClientActionKind::AcceptSelectedQuestion, Some(&mouse_frame));
    client.close_notification_center_without_questions();

    assert!(client.notification_history.is_notification_center_open());
}

#[test]
fn a_center_that_the_person_uses_stays_after_its_last_question() {
    let use_the_center: [fn(&mut Client, &MouseFrame); 3] = [
        |client, mouse_frame| {
            client
                .apply_client_action(ClientActionKind::SelectOlderNotification, Some(mouse_frame));
        },
        |client, mouse_frame| {
            client.scroll_notification_center(false, 1, Some(mouse_frame));
        },
        |client, mouse_frame| {
            client.apply_client_action(ClientActionKind::ClearNotifications, Some(mouse_frame));
        },
    ];
    for use_center in use_the_center {
        let (mut client, mouse_frame) = build_question_center_client();
        let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

        use_center(&mut client, &painted_mouse_frame);
        client.remove_remote_action_request_notification();
        client.close_notification_center_without_questions();

        assert!(client.notification_history.is_notification_center_open());
    }
}

#[test]
fn a_key_read_while_the_screen_draws_the_closed_center_is_held_back() {
    let (mut client, _mouse_frame) = build_question_center_client();
    let painted_at = Instant::now();
    client.record_painted_notification_center(true, painted_at);
    client.remove_remote_action_request_notification();

    assert!(client.is_key_for_closed_center(painted_at));
    client.record_painted_notification_center(true, painted_at);
    assert!(client.is_key_for_closed_center(compute_instant_after_milliseconds(painted_at, 5)));
    client.record_painted_notification_center(
        false,
        compute_instant_after_milliseconds(painted_at, 10),
    );
    assert!(client.is_key_for_closed_center(compute_instant_after_milliseconds(painted_at, 9)));
    assert!(!client.is_key_for_closed_center(compute_instant_after_milliseconds(painted_at, 11)));
    assert!(!client.is_key_for_closed_center(painted_at));
}

#[test]
fn a_center_opened_again_before_the_next_frame_takes_the_keys() {
    let (mut client, mouse_frame) = build_question_center_client();
    client.record_painted_notification_center(true, Instant::now());
    client.remove_remote_action_request_notification();
    client.close_notification_center_without_questions();

    open_center(&mut client, &mouse_frame);

    assert!(!client.is_key_for_closed_center(Instant::now()));
}

#[test]
fn a_center_that_no_frame_drew_holds_back_no_key() {
    let (mut client, _mouse_frame) = build_question_center_client();

    client.remove_remote_action_request_notification();

    assert!(!client.is_key_for_closed_center(Instant::now()));
}

#[test]
fn a_center_that_the_person_closes_holds_back_no_key() {
    let (mut client, mouse_frame) = build_question_center_client();
    client.record_painted_notification_center(true, Instant::now());

    client.apply_client_action(
        ClientActionKind::CloseNotificationCenter,
        Some(&mouse_frame),
    );

    assert!(!client.is_key_for_closed_center(Instant::now()));
}

#[test]
fn undo_puts_the_cleared_entries_back_before_the_ones_that_arrived_since() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 2);
    post_test_remote_action_request(&mut client);
    open_center(&mut client, &mouse_frame);
    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));
    client.post_core_notification(
        NotificationSeverity::Info,
        "after the clear",
        NonZeroU32::MIN,
        SystemTime::UNIX_EPOCH,
    );

    client.apply_client_action(ClientActionKind::UndoNotificationClear, Some(&mouse_frame));
    client.apply_client_action(ClientActionKind::UndoNotificationClear, Some(&mouse_frame));

    assert_eq!(
        list_merged_entry_texts(&client),
        vec![
            "entry 0",
            "entry 1",
            REMOTE_ACTION_QUESTION_TEXT,
            "after the clear"
        ]
    );
    assert!(!client.notification_history.has_cleared_entries());
}

#[test]
fn undo_leaves_out_a_question_that_ended_since_the_clear() {
    let (mut client, mouse_frame) = build_question_center_client();
    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));
    client.remove_remote_action_request_notification();

    client.apply_client_action(ClientActionKind::UndoNotificationClear, Some(&mouse_frame));

    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0"]);
}

#[test]
fn a_second_clear_that_removes_nothing_keeps_the_first_one_to_undo() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 1);
    open_center(&mut client, &mouse_frame);

    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));
    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));
    client.apply_client_action(ClientActionKind::UndoNotificationClear, Some(&mouse_frame));

    assert_eq!(list_merged_entry_texts(&client), vec!["entry 0"]);
}

#[test]
fn closing_the_center_ends_the_undo() {
    let (mut client, mouse_frame) = build_center_client();
    post_own_entries(&mut client, 1);
    open_center(&mut client, &mouse_frame);
    client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));

    client.apply_client_action(
        ClientActionKind::CloseNotificationCenter,
        Some(&mouse_frame),
    );
    open_center(&mut client, &mouse_frame);
    client.apply_client_action(ClientActionKind::UndoNotificationClear, Some(&mouse_frame));

    assert_eq!(list_merged_entry_texts(&client), Vec::<String>::new());
}

#[test]
fn undo_on_one_terminal_puts_back_only_its_own_entries() {
    let (mut first_client, mouse_frame) = build_center_client();
    let (mut second_client, _) = build_center_client();
    for client in [&mut first_client, &mut second_client] {
        post_own_entries(client, 1);
        open_center(client, &mouse_frame);
        client.apply_client_action(ClientActionKind::ClearNotifications, Some(&mouse_frame));
    }

    first_client.apply_client_action(ClientActionKind::UndoNotificationClear, Some(&mouse_frame));

    assert_eq!(list_merged_entry_texts(&first_client), vec!["entry 0"]);
    assert_eq!(
        list_merged_entry_texts(&second_client),
        Vec::<String>::new()
    );
}

/// The text of the question whether `desk` may act on this machine.
const REMOTE_ACTION_QUESTION_TEXT: &str =
    "Let desk act on this machine? It can open links and files, forward its ports, and ask for \
     your clipboard and ssh agent. Change it later in koshi.kdl.";

#[test]
fn the_center_opens_with_its_newest_question_selected_and_in_view() {
    let (mut client, mouse_frame) = build_center_client();
    post_test_remote_action_request(&mut client);
    post_own_entries(&mut client, 5);

    open_center(&mut client, &mouse_frame);

    // Five cards of 4 rows stand above the question's card of 12 rows, and
    // the body holds 17 rows.
    assert_eq!(
        find_selected_text(&client),
        Some(REMOTE_ACTION_QUESTION_TEXT.to_string())
    );
    assert_eq!(find_scroll_row_offset(&client), Some(13));

    client.close_notification_center();
    post_test_open_request(&mut client);
    open_center(&mut client, &mouse_frame);

    assert_eq!(
        find_selected_text(&client),
        Some(OPEN_REQUEST_QUESTION_TEXT.to_string())
    );
    assert_eq!(find_scroll_row_offset(&client), Some(0));
}

#[test]
fn a_left_press_on_each_remote_action_toast_answer_records_it_and_removes_the_question() {
    for (question_answer, expected_answer) in [
        (QuestionAnswer::AllowRemoteActions, true),
        (QuestionAnswer::DenyRemoteActions, false),
    ] {
        let (mut client, mouse_frame) = build_sliding_center_client();
        post_test_remote_action_request(&mut client);
        let start = Instant::now();
        client.advance_notification_clocks(start, false, &|_| false);
        client.advance_notification_clocks(
            compute_instant_after_milliseconds(start, 1000),
            false,
            &|_| false,
        );
        let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
        assert_eq!(
            client.build_notification_toast(&mouse_frame.committed_regions),
            Some(NotificationToast {
                toast_position: ToastPosition::TopRight,
                text_row_count: 8,
                has_more_text_rows: false,
                hidden_per_mille: 0,
                toast_control: Some(ToastControl::QuestionAnswers(QuestionKind::RemoteActions)),
            })
        );
        assert_eq!(
            list_merged_entry_texts(&client),
            vec![REMOTE_ACTION_QUESTION_TEXT]
        );
        let answer_cell = find_region_cell(
            &painted_mouse_frame,
            HitRegion::NotificationToastQuestionAnswer { question_answer },
        );

        let press_answer = client.handle_notification_toast_mouse(
            build_left_mouse_press(answer_cell),
            &painted_mouse_frame,
            compute_steady_press_time(),
        );

        assert_eq!(press_answer, Some(Vec::new()));
        assert_eq!(client.take_remote_action_answer(), Some(expected_answer));
        assert_eq!(client.take_remote_action_answer(), None);
        assert_eq!(list_merged_entry_texts(&client), Vec::<String>::new());
    }
}

#[test]
fn a_remote_action_answer_on_a_download_offer_changes_nothing() {
    let mut client = build_test_client();
    post_test_download_offer(&mut client);
    let notification_id = client
        .get_notification_history()
        .list_merged_entries()
        .next()
        .expect("the offer is held")
        .notification_id;

    client.answer_question_entry(notification_id, QuestionAnswer::AllowRemoteActions);

    assert_eq!(
        take_queued_test_answers(&mut client),
        QueuedTestAnswers::default()
    );
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![TransferId::from_bytes([1; 32])]
    );
}

#[test]
fn a_question_that_arrives_while_the_center_is_open_takes_no_key_already_on_its_way() {
    for own_entry_count in [0, 1] {
        let (mut client, mouse_frame) = build_center_client();
        post_own_entries(&mut client, own_entry_count);
        open_center(&mut client, &mouse_frame);

        post_test_remote_action_request(&mut client);
        for client_action_kind in [
            ClientActionKind::AcceptSelectedQuestion,
            ClientActionKind::DenySelectedQuestion,
            ClientActionKind::OpenSelectedNotification,
        ] {
            client.apply_client_action(client_action_kind, Some(&mouse_frame));
        }

        assert_eq!(
            client.answered_can_server_act_on_viewer, None,
            "{own_entry_count} entries under the question"
        );
        assert!(client
            .get_notification_history()
            .is_notification_center_open());
    }
}

#[test]
fn opening_the_selected_card_goes_to_its_pane_and_closes_the_center() {
    let (mut client, mouse_frame) = build_center_client();
    let pane_id = PaneId::new();
    take_blocked_pane_post(&mut client, pane_id);
    open_center(&mut client, &mouse_frame);

    let open_answer = client.apply_client_action(
        ClientActionKind::OpenSelectedNotification,
        Some(&mouse_frame),
    );

    let PlacementInputAction::SubmitCommand { command, .. } = open_answer else {
        panic!("the card's pane takes a command: {open_answer:?}");
    };
    assert_eq!(
        command,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(pane_id),
            client_id: None,
        })
    );
    assert!(!client
        .get_notification_history()
        .is_notification_center_open());
}

#[test]
fn opening_a_question_card_or_a_card_about_no_pane_answers_nothing_and_keeps_the_center_open() {
    let (mut client, mouse_frame) = build_center_client();
    post_test_remote_action_request(&mut client);
    post_own_entries(&mut client, 1);
    open_center(&mut client, &mouse_frame);

    let on_the_question = client.apply_client_action(
        ClientActionKind::OpenSelectedNotification,
        Some(&mouse_frame),
    );
    client.apply_client_action(
        ClientActionKind::SelectNewerNotification,
        Some(&mouse_frame),
    );
    let on_the_plain_card = client.apply_client_action(
        ClientActionKind::OpenSelectedNotification,
        Some(&mouse_frame),
    );

    assert_eq!(on_the_question, PlacementInputAction::Consumed);
    assert_eq!(on_the_plain_card, PlacementInputAction::Consumed);
    assert_eq!(client.answered_can_server_act_on_viewer, None);
    assert!(client
        .get_notification_history()
        .is_notification_center_open());
}

#[test]
fn a_question_that_arrives_while_the_tray_is_open_leaves_the_tray_the_keyboard() {
    let (mouse_frame, _floating_slot_pane_ids) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_viewing(&mouse_frame);
    client.apply_client_action(ClientActionKind::ToggleFloatingPaneTray, Some(&mouse_frame));
    let open_floating_pane_tray = client.floating_pane_tray;

    post_test_remote_action_request(&mut client);
    client.apply_client_action(ClientActionKind::AcceptSelectedQuestion, Some(&mouse_frame));

    assert_eq!(client.floating_pane_tray, open_floating_pane_tray);
    assert_eq!(client.get_active_input_mode(), LockMode::FloatingPaneTray);
    assert_eq!(get_center(&client), None);
    assert_eq!(client.take_remote_action_answer(), None);
    assert_eq!(
        list_merged_entry_texts(&client),
        vec![REMOTE_ACTION_QUESTION_TEXT]
    );
}

#[test]
fn a_question_that_arrives_while_the_popup_is_open_leaves_the_popup_the_keyboard() {
    let (mut client, mouse_frame) = build_center_client();
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );

    post_test_remote_action_request(&mut client);

    assert_eq!(
        client.get_active_input_mode(),
        LockMode::KeybindingHintPopup
    );
    assert_eq!(get_center(&client), None);
    assert_eq!(client.take_remote_action_answer(), None);
}

#[test]
fn a_resize_that_leaves_no_room_keeps_the_question_of_the_open_center() {
    let (mut client, mouse_frame) = build_question_center_client();
    let narrow_viewport_size = Size {
        column_count: 9,
        row_count: 24,
    };
    let narrow_render_snapshot = build_render_snapshot_from_mouse_frame(&resize_mouse_frame(
        &mouse_frame,
        narrow_viewport_size,
    ));

    client.update_notification_center(
        &narrow_render_snapshot,
        &CommittedRegions::build_core(narrow_viewport_size, 0),
    );
    let center_on_the_narrow_frame = get_center(&client);
    open_center(&mut client, &mouse_frame);

    assert_eq!(center_on_the_narrow_frame, None);
    assert_eq!(
        find_selected_text(&client),
        Some(REMOTE_ACTION_QUESTION_TEXT.to_string())
    );
    assert_eq!(client.take_remote_action_answer(), None);
}

#[test]
fn an_answer_on_one_terminal_leaves_the_same_question_on_another() {
    let (mut first_client, mouse_frame) = build_question_center_client();
    let (mut second_client, _) = build_question_center_client();
    let mouse_frame = paint_mouse_frame(&mut first_client, &mouse_frame);

    first_client.apply_client_action(ClientActionKind::AcceptSelectedQuestion, Some(&mouse_frame));

    assert_eq!(first_client.take_remote_action_answer(), Some(true));
    assert_eq!(second_client.take_remote_action_answer(), None);
    assert_eq!(
        list_merged_entry_texts(&second_client),
        vec!["entry 0", REMOTE_ACTION_QUESTION_TEXT]
    );
}

#[test]
fn a_card_taller_than_the_body_is_answered_only_after_every_row_was_shown() {
    let (mut client, mouse_frame) = build_center_client();
    assert!(client.post_download_offer_notification(
        &"long offer text ".repeat(50),
        TransferId::from_bytes([2; 32]),
        SystemTime::UNIX_EPOCH,
    ));
    open_center(&mut client, &mouse_frame);
    let mut painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    let mut press_count = 0;
    while !list_merged_entry_texts(&client).is_empty() && press_count < 20 {
        client.apply_client_action(
            ClientActionKind::SaveSelectedDownload,
            Some(&painted_mouse_frame),
        );
        painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
        press_count += 1;
    }

    assert!(press_count > 1 && press_count < 20, "{press_count} presses");
    assert_ne!(
        take_queued_test_answers(&mut client),
        QueuedTestAnswers::default()
    );
}

#[test]
fn a_tall_card_read_in_part_before_a_resize_is_answered_after_every_row_shows_at_the_new_width() {
    let (mut client, mouse_frame) = build_center_client();
    let transfer_id = TransferId::from_bytes([2; 32]);
    assert!(client.post_download_offer_notification(
        &"long offer text ".repeat(100),
        transfer_id,
        SystemTime::UNIX_EPOCH,
    ));
    open_center(&mut client, &mouse_frame);
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);
    // The first press moves the center past the rows read at 80 columns.
    client.apply_client_action(
        ClientActionKind::SaveSelectedDownload,
        Some(&painted_mouse_frame),
    );
    paint_mouse_frame(&mut client, &mouse_frame);
    // The center body is 22 columns wide at 80 columns and 18 at 20.
    let narrow_viewport_size = Size {
        column_count: 20,
        row_count: 24,
    };
    client.set_viewport_size(narrow_viewport_size);
    let narrow_mouse_frame = resize_mouse_frame(&mouse_frame, narrow_viewport_size);
    let mut painted_mouse_frame = paint_mouse_frame(&mut client, &narrow_mouse_frame);

    let mut press_count = 0;
    while !list_merged_entry_texts(&client).is_empty() && press_count < 40 {
        client.apply_client_action(
            ClientActionKind::SaveSelectedDownload,
            Some(&painted_mouse_frame),
        );
        painted_mouse_frame = paint_mouse_frame(&mut client, &narrow_mouse_frame);
        press_count += 1;
    }

    assert!(press_count > 1 && press_count < 40, "{press_count} presses");
    assert_eq!(
        take_queued_test_answers(&mut client).download_answers,
        vec![(transfer_id, DownloadAnswer::Save)]
    );
}

#[test]
fn a_move_question_is_answered_by_y_and_n_and_never_by_open() {
    for (client_action_kind, expected_answer) in [
        (ClientActionKind::AcceptSelectedQuestion, Some(true)),
        (ClientActionKind::DenySelectedQuestion, Some(false)),
        (ClientActionKind::OpenSelectedNotification, None),
    ] {
        let (mut client, mouse_frame) = build_center_client();
        assert!(client.post_move_request_notification(
            "pane 1 of session work asks to move this terminal",
            SystemTime::now(),
        ));
        open_center(&mut client, &mouse_frame);
        let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

        client.apply_client_action(client_action_kind, Some(&painted_mouse_frame));

        assert_eq!(
            client.take_move_request_answer(),
            expected_answer,
            "{client_action_kind:?}"
        );
        assert_eq!(
            client.has_move_request_question(),
            expected_answer.is_none()
        );
    }
}

#[test]
fn y_answers_a_question_once_the_sliding_center_draws_every_cell_where_it_rests() {
    let (mut client, mouse_frame) = build_sliding_center_client();
    assert!(client.post_move_request_notification(
        "pane 1 of session work asks to move this terminal",
        SystemTime::now(),
    ));
    let start = Instant::now();
    open_center(&mut client, &mouse_frame);
    client.advance_notification_clocks(start, false, &|_| false);
    // 140 ms of the 160 ms slide leaves 2 thousandths of the 24 columns past
    // the edge, which rounds to no column.
    client.advance_notification_clocks(
        compute_instant_after_milliseconds(start, 140),
        false,
        &|_| false,
    );
    let painted_mouse_frame = paint_mouse_frame(&mut client, &mouse_frame);

    client.apply_client_action(
        ClientActionKind::AcceptSelectedQuestion,
        Some(&painted_mouse_frame),
    );

    assert_eq!(
        get_center(&client).map(|notification_center| notification_center.hidden_per_mille),
        Some(2)
    );
    assert_eq!(client.take_move_request_answer(), Some(true));
}

#[test]
fn a_move_question_takes_the_place_of_the_one_before_and_no_session_waits_on_it() {
    let (mut client, _mouse_frame) = build_center_client();

    assert!(client.post_move_request_notification("first", SystemTime::now()));
    assert!(client.post_move_request_notification("second", SystemTime::now()));

    let question_texts: Vec<&str> = client
        .get_notification_history()
        .list_merged_entries()
        .filter(|notification_entry| {
            notification_entry.subject == Some(NotificationSubject::MoveRequest)
        })
        .map(|notification_entry| notification_entry.text.as_str())
        .collect();
    assert_eq!(question_texts, ["second"]);
    assert!(!client.has_waiting_question());
}
