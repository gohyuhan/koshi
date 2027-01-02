//! Tests for the keybinding hint popup: what opens it and what closes it, the
//! mode it owns the keyboard in and the mode under it, the rows it lists and
//! when they change, its scroll and the cut of its first shown row, the keys
//! it binds and the unbound key that only closes it, the modes it stays open
//! through, the rows built again for a new text width, the actions `koshi
//! actions run` runs over it, and the mouse events it takes and the ones it
//! leaves to the normal path.
//!
//! Every frame here is `80x24`: the built-in rows outgrow the popup's
//! largest height, so the popup takes rows 1 to 21, centered on the viewport's
//! columns, and its body 17 rows.

use super::*;

use std::time::Instant;

use koshi_core::action::ActionReference;

use koshi_core::action::ClientActionKind;
use koshi_core::geometry::{Direction, Point, Size};
use koshi_core::ids::PaneId;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence, NamedKey};
use koshi_renderer::keybinding_hint_popup::KeybindingHintPopupRow;
use koshi_renderer::snapshot::LinkStatus;

use crate::attach::tests::build_plain_chord;
use crate::floating_pane_tray::tests::{build_client_with_open_tray, build_tray_mouse_frame};
use crate::input::tests::build_client_viewing;
use crate::input::{KeyOutcome, RequestedClientActionFit};
use crate::mouse::tests::{
    build_left_mouse_press, build_mouse_event, build_mouse_frame, build_plain_mouse_pane,
    build_render_snapshot_from_mouse_frame,
};
use crate::tests::{build_core_fired_action, build_input_read_stamp, TEST_VIEWPORT_SIZE};

/// The viewport's middle cell, inside the body of every popup centered on an
/// `80x24` viewport.
const POPUP_BODY_CELL: Point = Point {
    column: 40,
    row: 12,
};

/// The middle cell of the statusline's button `[?]`, on columns 77 to 79 of
/// the bottom row.
const POPUP_BUTTON_CELL: Point = Point {
    column: 78,
    row: 23,
};

/// A cell of the pane left of the popup.
const PANE_CELL_LEFT_OF_POPUP: Point = Point { column: 2, row: 12 };

/// The rows the popup's body shows on an `80x24` viewport.
const BODY_ROW_COUNT: usize = 19;

/// A frame of one focused tiled pane.
fn build_one_pane_frame() -> MouseFrame {
    let pane_id = PaneId::new();
    build_mouse_frame(&[build_plain_mouse_pane(pane_id)], Some(pane_id))
}

/// A client that applied `mouse_frame` and opened its popup with a key.
fn build_client_with_open_popup(mouse_frame: &MouseFrame) -> Client {
    let mut client = build_client_viewing(mouse_frame);
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(mouse_frame),
    );
    assert!(client.keybinding_hint_popup.is_some(), "the popup opens");
    client
}

/// The first shown row of `client`'s open popup, as a frame shows it.
fn get_shown_first_row_index(client: &Client) -> usize {
    client
        .find_shown_keybinding_hint_popup()
        .expect("the popup is open")
        .first_shown_row_index
}

/// The row count of `client`'s open popup.
fn count_popup_rows(client: &Client) -> usize {
    client
        .get_keybinding_hint_popup_content()
        .expect("the popup is open")
        .rows
        .len()
}

/// The first row of `client`'s open popup.
fn get_first_popup_row(client: &Client) -> KeybindingHintPopupRow {
    client
        .get_keybinding_hint_popup_content()
        .expect("the popup is open")
        .rows[0]
        .clone()
}

/// The third row of `client`'s open popup: the first binding, under the first
/// mode heading and its rule.
fn get_first_popup_binding(client: &Client) -> KeybindingHintPopupRow {
    client
        .get_keybinding_hint_popup_content()
        .expect("the popup is open")
        .rows[2]
        .clone()
}

/// The popup `client` shows from `first_shown_row_index`, sized to its rows.
fn build_shown_popup(client: &Client, first_shown_row_index: usize) -> KeybindingHintPopup {
    KeybindingHintPopup {
        first_shown_row_index,
        content_size: client
            .get_keybinding_hint_popup_content()
            .expect("the popup is open")
            .get_content_size(),
    }
}

/// The close button `✕` of `client`'s open popup on an `80x24` viewport.
fn find_popup_close_cell(client: &Client) -> Point {
    let content_size = client
        .get_keybinding_hint_popup_content()
        .expect("the popup is open")
        .get_content_size();
    find_keybinding_hint_popup_layout(TEST_VIEWPORT_SIZE, content_size)
        .and_then(|popup_layout| popup_layout.close_button_rect)
        .expect("the popup's titlebar has room for its close button")
        .origin
}

/// A mode heading row of `heading_text`, followed by `current_mode_mark_text`.
fn build_mode_heading_row(
    heading_text: &str,
    current_mode_mark_text: &str,
) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::ModeHeading {
        heading_text: heading_text.to_owned(),
        current_mode_mark_text: current_mode_mark_text.to_owned(),
    }
}

/// A binding row of `key_text` and `action_label` whose keys open no longer
/// binding.
fn build_binding_row(key_text: &str, action_label: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::Binding {
        key_text: key_text.to_owned(),
        action_label: action_label.to_owned(),
        is_prefix_key: false,
    }
}

/// A short viewport: the popup takes rows 0 to 6, and its body 5 rows.
const SHORT_VIEWPORT_SIZE: Size = Size {
    column_count: 80,
    row_count: 8,
};

/// `Alt+/`, the chord every built-in mode binds to the popup's toggle.
fn build_toggle_chord() -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::ALT, Key::Char('/'))
}

/// The chord of `named_key` with no modifier held.
fn build_named_key_chord(named_key: NamedKey) -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(named_key))
}

#[test]
fn the_toggle_opens_the_popup_over_normal_mode_with_its_keys_first_and_closes_it_again() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);

    assert_eq!(
        client.get_active_input_mode(),
        LockMode::KeybindingHintPopup
    );
    assert_eq!(
        client.get_input_mode_under_keybinding_hint_popup(),
        LockMode::Normal
    );
    assert_eq!(
        client.find_viewer_local_input_mode(),
        Some(LockMode::KeybindingHintPopup)
    );
    assert_eq!(
        get_first_popup_row(&client),
        build_mode_heading_row("Normal", "● current")
    );
    assert_eq!(
        get_first_popup_binding(&client),
        build_binding_row("Tab", "Next Tab")
    );
    assert_eq!(
        client
            .build_viewer_chrome(
                mouse_frame.client_snapshot.active_tab_id,
                &mouse_frame.committed_regions
            )
            .keybinding_hint_popup,
        Some(build_shown_popup(&client, 0))
    );

    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );

    assert_eq!(client.keybinding_hint_popup, None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
    assert_eq!(client.find_viewer_local_input_mode(), None);
}

#[test]
fn a_viewport_with_no_room_opens_no_popup_and_a_resize_to_one_closes_it() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    let no_room_size = Size {
        column_count: 12,
        row_count: 30,
    };
    client.set_viewport_size(no_room_size);

    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );
    assert_eq!(client.keybinding_hint_popup, None, "no room opens nothing");

    client.set_viewport_size(TEST_VIEWPORT_SIZE);
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );
    assert!(client.keybinding_hint_popup.is_some(), "the room opens it");
    client.set_viewport_size(no_room_size);
    assert_eq!(
        client.keybinding_hint_popup, None,
        "a resize to no room closes it"
    );
}

#[test]
fn scroll_steps_move_by_one_row_or_one_body_and_stop_at_each_end() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    client.set_viewport_size(SHORT_VIEWPORT_SIZE);
    let body_row_count = 5;
    let row_count = count_popup_rows(&client);
    let last_first_row_index = row_count - body_row_count;
    assert!(
        last_first_row_index > 2 * body_row_count,
        "the built-in rows fill more than three bodies"
    );
    let mut scroll = |scroll_step| {
        client.apply_client_action(
            ClientActionKind::ScrollKeybindingHintPopup(scroll_step),
            Some(&mouse_frame),
        );
        get_shown_first_row_index(&client)
    };

    assert_eq!(scroll(KeybindingHintPopupScrollStep::RowUp), 0);
    assert_eq!(scroll(KeybindingHintPopupScrollStep::RowDown), 1);
    assert_eq!(
        scroll(KeybindingHintPopupScrollStep::PageDown),
        1 + body_row_count
    );
    assert_eq!(scroll(KeybindingHintPopupScrollStep::PageUp), 1);
    assert_eq!(scroll(KeybindingHintPopupScrollStep::PageUp), 0);
    let mut shown_first_row_index = 0;
    for _ in 0..row_count {
        shown_first_row_index = scroll(KeybindingHintPopupScrollStep::PageDown);
    }
    assert_eq!(
        shown_first_row_index, last_first_row_index,
        "the last row stops on the last body row"
    );
    assert_eq!(
        scroll(KeybindingHintPopupScrollStep::RowDown),
        last_first_row_index
    );
}

#[test]
fn a_taller_viewport_shows_the_scrolled_popup_from_the_row_that_fits_and_scrolls_from_there() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    client.set_viewport_size(SHORT_VIEWPORT_SIZE);
    let row_count = count_popup_rows(&client);
    for _ in 0..row_count {
        client.scroll_keybinding_hint_popup(KeybindingHintPopupScrollStep::PageDown);
    }
    let taller_size = Size {
        column_count: 80,
        row_count: 12,
    };
    let content_size = client
        .get_keybinding_hint_popup_content()
        .expect("the popup is open")
        .get_content_size();
    let taller_body_row_count = usize::from(
        find_keybinding_hint_popup_layout(taller_size, content_size)
            .expect("a 80x12 viewport fits the popup")
            .body_rect
            .size
            .row_count,
    );

    client.set_viewport_size(taller_size);

    let taller_last_first_row_index = row_count - taller_body_row_count;
    assert!(
        taller_last_first_row_index > 0,
        "the built-in rows outgrow the taller body"
    );
    assert_eq!(
        get_shown_first_row_index(&client),
        taller_last_first_row_index
    );
    client.scroll_keybinding_hint_popup(KeybindingHintPopupScrollStep::RowUp);
    assert_eq!(
        get_shown_first_row_index(&client),
        taller_last_first_row_index.saturating_sub(1),
        "the step starts from the row the frame shows"
    );
}

#[test]
fn the_popups_keys_fire_its_actions_and_an_unbound_key_only_closes_it() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    let read_stamp = build_input_read_stamp(Instant::now());

    assert_eq!(
        client.resolve_key(build_named_key_chord(NamedKey::Down), read_stamp),
        KeyOutcome::Fire(build_core_fired_action("scroll-keybinding-hint-popup-down"))
    );
    assert_eq!(
        client.resolve_key(build_named_key_chord(NamedKey::PageUp), read_stamp),
        KeyOutcome::Fire(build_core_fired_action(
            "scroll-keybinding-hint-popup-page-up"
        ))
    );
    assert_eq!(
        client.resolve_key(build_named_key_chord(NamedKey::Esc), read_stamp),
        KeyOutcome::Fire(build_core_fired_action("close-keybinding-hint-popup"))
    );
    assert_eq!(
        client.resolve_key(build_toggle_chord(), read_stamp),
        KeyOutcome::Fire(build_core_fired_action("toggle-keybinding-hint-popup"))
    );
    assert!(
        client.keybinding_hint_popup.is_some(),
        "a bound key keeps it open"
    );

    assert_eq!(
        client.resolve_key(build_plain_chord('q'), read_stamp),
        KeyOutcome::Discard
    );
    assert_eq!(client.keybinding_hint_popup, None);
    assert_eq!(
        client.resolve_key(build_plain_chord('q'), read_stamp),
        KeyOutcome::PassThrough(build_plain_chord('q')),
        "the next key reaches the pane"
    );
}

#[test]
fn the_toggle_inside_a_key_sequence_opens_the_popup_on_the_keys_that_continue_it() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    let read_stamp = build_input_read_stamp(Instant::now());
    let ctrl_p = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));

    assert_eq!(client.resolve_key(ctrl_p, read_stamp), KeyOutcome::Pending);
    assert_eq!(
        client.resolve_key(build_toggle_chord(), read_stamp),
        KeyOutcome::Fire(build_core_fired_action("toggle-keybinding-hint-popup"))
    );
    assert_eq!(
        client.get_pending_key_sequence(),
        Some(&KeySequence::from(ctrl_p)),
        "the sequence stays open until the popup opens"
    );
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );

    assert_eq!(client.get_pending_key_sequence(), None);
    let keybinding_hint_popup = client
        .keybinding_hint_popup
        .as_ref()
        .expect("the popup opens");
    assert_eq!(
        keybinding_hint_popup.content.rows[keybinding_hint_popup.first_shown_row_index],
        KeybindingHintPopupRow::PrefixHeading {
            path_text: "Normal ›".to_owned(),
            heading_text: " Ctrl+p PANE".to_owned(),
        }
    );
    assert_eq!(
        client.resolve_key(build_plain_chord('q'), read_stamp),
        KeyOutcome::Discard,
        "a key the popup binds nothing to only closes it"
    );
    assert_eq!(
        client.resolve_key(build_plain_chord('n'), read_stamp),
        KeyOutcome::PassThrough(build_plain_chord('n')),
        "the sequence ended when the popup opened"
    );
}

#[test]
fn the_unlock_chord_over_locked_mode_only_closes_the_popup() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_lock_mode(LockMode::Locked);
    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );
    let read_stamp = build_input_read_stamp(Instant::now());

    let key_outcome = client.resolve_key(
        KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('l')),
        read_stamp,
    );

    assert_eq!(key_outcome, KeyOutcome::Discard);
    assert_eq!(client.keybinding_hint_popup, None);
    assert_eq!(client.get_active_input_mode(), LockMode::Locked);
}

#[test]
fn the_popup_stays_open_through_a_lock_a_link_drop_and_a_focus_loss_and_lists_the_new_mode_first() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);

    client.set_lock_mode(LockMode::Locked);
    client.set_link_status(LinkStatus::AwaitingRestartedSession);
    client.handle_outer_terminal_focus_change(false);

    assert!(client.keybinding_hint_popup.is_some());
    assert_eq!(
        client.get_active_input_mode(),
        LockMode::KeybindingHintPopup
    );
    assert_eq!(
        get_first_popup_row(&client),
        build_mode_heading_row("Normal", "● current"),
        "the rows change at the next paint"
    );
    client.update_keybinding_hint_popup_content(&build_render_snapshot_from_mouse_frame(
        &mouse_frame,
    ));
    assert_eq!(
        get_first_popup_row(&client),
        build_mode_heading_row("Locked", "● current")
    );
    assert_eq!(
        get_first_popup_binding(&client),
        build_binding_row("Ctrl+l", "Unlock")
    );
}

#[test]
fn an_unchanged_mode_keeps_the_rows_it_built() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    let built_content = Arc::clone(
        client
            .get_keybinding_hint_popup_content()
            .expect("the popup is open"),
    );

    client.update_keybinding_hint_popup_content(&build_render_snapshot_from_mouse_frame(
        &mouse_frame,
    ));

    assert!(Arc::ptr_eq(
        &built_content,
        client
            .get_keybinding_hint_popup_content()
            .expect("the popup is open")
    ));
}

#[test]
fn a_resize_builds_the_rows_again_for_the_new_text_width_and_scrolls_over_them() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    let wide_row_count = count_popup_rows(&client);
    let narrow_size = Size {
        column_count: 20,
        row_count: 24,
    };

    client.set_viewport_size(narrow_size);

    assert_eq!(
        client
            .get_keybinding_hint_popup_content()
            .expect("the popup stays open")
            .rows[..5]
            .to_vec(),
        vec![
            build_mode_heading_row("Normal", ""),
            build_mode_heading_row("", "● current"),
            KeybindingHintPopupRow::HeadingRule,
            build_binding_row("Tab", "Next"),
            build_binding_row("", "Tab"),
        ]
    );
    let narrow_row_count = count_popup_rows(&client);
    assert!(
        narrow_row_count > wide_row_count,
        "the narrow rows wrap: {narrow_row_count} over {wide_row_count}"
    );
    for _ in 0..narrow_row_count {
        client.scroll_keybinding_hint_popup(KeybindingHintPopupScrollStep::PageDown);
    }
    assert_eq!(
        get_shown_first_row_index(&client),
        narrow_row_count - BODY_ROW_COUNT,
        "the last narrow row stops on the last body row"
    );

    client.set_viewport_size(TEST_VIEWPORT_SIZE);
    assert_eq!(count_popup_rows(&client), wide_row_count);
}

#[test]
fn turning_mouse_selection_on_builds_the_rows_again() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    let built_content = Arc::clone(
        client
            .get_keybinding_hint_popup_content()
            .expect("the popup is open"),
    );

    client.is_mouse_selection_enabled = true;
    client.update_keybinding_hint_popup_content(&build_render_snapshot_from_mouse_frame(
        &mouse_frame,
    ));

    assert!(!Arc::ptr_eq(
        &built_content,
        client
            .get_keybinding_hint_popup_content()
            .expect("the popup is open")
    ));
}

#[test]
fn the_popup_opens_over_the_tray_which_owns_the_keyboard_again_once_it_closes() {
    let (mouse_frame, _) = build_tray_mouse_frame(&[true]);
    let mut client = build_client_with_open_tray(&mouse_frame);

    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );

    assert!(client.floating_pane_tray.is_some(), "the tray stays open");
    assert_eq!(
        client.get_active_input_mode(),
        LockMode::KeybindingHintPopup
    );
    assert_eq!(
        get_first_popup_row(&client),
        build_mode_heading_row("Floating Pane Tray", "● current")
    );

    client.apply_client_action(
        ClientActionKind::CloseKeybindingHintPopup,
        Some(&mouse_frame),
    );

    assert!(client.floating_pane_tray.is_some(), "the tray stays open");
    assert_eq!(client.get_active_input_mode(), LockMode::FloatingPaneTray);
}

#[test]
fn any_other_viewer_action_closes_the_popup_first() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);

    client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&mouse_frame),
    );

    assert_eq!(client.keybinding_hint_popup, None);
    assert!(
        client
            .get_notification_history()
            .is_notification_center_open(),
        "the center opens once the popup is closed"
    );
}

#[test]
fn koshi_actions_run_toggles_in_every_mode_scrolls_only_in_the_popup_and_close_has_its_result() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    let fit = |client: &Client, client_action_kind, action_name| {
        client.resolve_requested_client_action_fit(
            client_action_kind,
            &ActionReference::from_core_action_name(action_name).expect("valid core action name"),
        )
    };

    client.set_lock_mode(LockMode::Locked);
    assert_eq!(
        fit(
            &client,
            ClientActionKind::ToggleKeybindingHintPopup,
            "toggle-keybinding-hint-popup"
        ),
        RequestedClientActionFit::Runs
    );
    assert_eq!(
        fit(
            &client,
            ClientActionKind::CloseKeybindingHintPopup,
            "close-keybinding-hint-popup"
        ),
        RequestedClientActionFit::HasItsResult
    );
    assert_eq!(
        fit(
            &client,
            ClientActionKind::ScrollKeybindingHintPopup(KeybindingHintPopupScrollStep::RowDown),
            "scroll-keybinding-hint-popup-down"
        ),
        RequestedClientActionFit::RunsOnlyIn {
            refusal_help: "core:scroll-keybinding-hint-popup-down runs only in keybinding-hint-popup mode, and the client is in locked mode."
                .to_owned(),
        }
    );

    client.apply_client_action(
        ClientActionKind::ToggleKeybindingHintPopup,
        Some(&mouse_frame),
    );
    assert_eq!(
        fit(
            &client,
            ClientActionKind::ScrollKeybindingHintPopup(KeybindingHintPopupScrollStep::RowDown),
            "scroll-keybinding-hint-popup-down"
        ),
        RequestedClientActionFit::Runs
    );
    assert_eq!(
        fit(
            &client,
            ClientActionKind::CloseKeybindingHintPopup,
            "close-keybinding-hint-popup"
        ),
        RequestedClientActionFit::Runs
    );
}

#[test]
fn koshi_actions_run_over_the_popup_checks_any_other_action_against_the_mode_under_it() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    client.set_viewer_screen_requestable(true);
    let fit = |client_action_kind, action_name| {
        client.resolve_requested_client_action_fit(
            client_action_kind,
            &ActionReference::from_core_action_name(action_name).expect("valid core action name"),
        )
    };

    assert_eq!(
        fit(
            ClientActionKind::ToggleNotificationCenter,
            "toggle-notification-center"
        ),
        RequestedClientActionFit::Runs
    );
    assert_eq!(
        fit(
            ClientActionKind::SelectPaneTarget(Direction::Left),
            "select-pane-target-left"
        ),
        RequestedClientActionFit::RunsOnlyIn {
            refusal_help: "core:select-pane-target-left runs only in pane-placement mode, and the client is in normal mode."
                .to_owned(),
        }
    );
}

#[test]
fn a_press_on_the_close_button_closes_the_popup_and_a_press_inside_is_consumed() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);

    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_left_mouse_press(POPUP_BODY_CELL),
            &mouse_frame
        ),
        Some(Vec::new())
    );
    assert!(
        client.keybinding_hint_popup.is_some(),
        "a body press keeps it open"
    );

    let popup_close_cell = find_popup_close_cell(&client);
    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_left_mouse_press(popup_close_cell),
            &mouse_frame
        ),
        Some(Vec::new())
    );
    assert_eq!(client.keybinding_hint_popup, None);
    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_left_mouse_press(POPUP_BODY_CELL),
            &mouse_frame
        ),
        None,
        "a closed popup leaves every event to the normal path"
    );
}

#[test]
fn a_left_press_on_the_button_opens_the_popup_and_a_press_on_it_while_open_only_closes_it() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    assert_eq!(
        resolve_hit_region(mouse_frame.build_frame_layout(), POPUP_BUTTON_CELL),
        HitRegion::KeybindingHintPopupButton
    );

    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_left_mouse_press(POPUP_BUTTON_CELL),
            &mouse_frame
        ),
        Some(Vec::new())
    );
    assert_eq!(
        client.find_shown_keybinding_hint_popup(),
        Some(build_shown_popup(&client, 0))
    );
    assert_eq!(
        client.get_active_input_mode(),
        LockMode::KeybindingHintPopup
    );

    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_left_mouse_press(POPUP_BUTTON_CELL),
            &mouse_frame
        ),
        Some(Vec::new()),
        "the press closes the popup and keeps it off the normal path, which opens it again"
    );
    assert_eq!(client.keybinding_hint_popup, None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn a_press_outside_closes_the_popup_and_takes_the_normal_path() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);

    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_mouse_event(
                MouseKind::Motion,
                PANE_CELL_LEFT_OF_POPUP,
                BindingModifierFlags::NONE
            ),
            &mouse_frame
        ),
        None,
        "a motion outside takes the normal path"
    );
    assert!(client.keybinding_hint_popup.is_some());
    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_mouse_event(
                MouseKind::Motion,
                POPUP_BODY_CELL,
                BindingModifierFlags::NONE
            ),
            &mouse_frame
        ),
        Some(Vec::new()),
        "a motion inside is consumed"
    );

    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(
            build_mouse_event(
                MouseKind::Press(MouseButton::Right),
                PANE_CELL_LEFT_OF_POPUP,
                BindingModifierFlags::NONE
            ),
            &mouse_frame
        ),
        None
    );
    assert_eq!(client.keybinding_hint_popup, None);
}

#[test]
fn a_wheel_step_anywhere_scrolls_the_popup_by_the_scroll_line_count() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_with_open_popup(&mouse_frame);
    let scroll_line_count = usize::from(client.client_config.mouse.scroll_line_count);
    let wheel = |scroll_direction| {
        build_mouse_event(
            MouseKind::Scroll(scroll_direction),
            PANE_CELL_LEFT_OF_POPUP,
            BindingModifierFlags::NONE,
        )
    };

    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(wheel(ScrollDirection::Down), &mouse_frame),
        Some(Vec::new())
    );
    assert_eq!(get_shown_first_row_index(&client), scroll_line_count);
    assert_eq!(
        client.handle_keybinding_hint_popup_mouse(wheel(ScrollDirection::Right), &mouse_frame),
        Some(Vec::new())
    );
    assert_eq!(get_shown_first_row_index(&client), scroll_line_count);
    client.handle_keybinding_hint_popup_mouse(wheel(ScrollDirection::Up), &mouse_frame);
    assert_eq!(get_shown_first_row_index(&client), 0);
}
