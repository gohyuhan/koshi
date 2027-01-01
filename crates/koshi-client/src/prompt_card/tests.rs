//! Tests for the viewer's prompt card: the mode it gives the keyboard,
//! also with no link, the chords that act on it and the chords that resolve in
//! the base mode under it, the width its text takes, and the mouse events it
//! takes.

use super::*;

use std::time::Instant;

use koshi_core::geometry::Point;
use koshi_core::ids::PaneId;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, NamedKey};
use koshi_core::mouse::MouseKind;
use koshi_renderer::snapshot::LinkStatus;

use crate::input::tests::build_client_viewing;
use crate::input::KeyOutcome;
use crate::mouse::tests::{build_mouse_event, build_mouse_frame, build_plain_mouse_pane};
use crate::tests::{build_core_fired_action, build_input_read_stamp};

/// A frame of one focused tiled pane on an `80x24` viewport.
fn build_one_pane_frame() -> MouseFrame {
    let pane_id = PaneId::new();
    build_mouse_frame(&[build_plain_mouse_pane(pane_id)], Some(pane_id))
}

/// The chord of `named_key` with no modifier held.
fn build_named_key_chord(named_key: NamedKey) -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(named_key))
}

/// The first cell, row by row, that `client`'s frame over `mouse_frame` places on
/// `card_button`.
fn find_card_button_cell(
    client: &Client,
    mouse_frame: &MouseFrame,
    card_button: PromptCardButton,
) -> Point {
    let frame_layout = client.build_frame_layout_with_current_chrome(mouse_frame);
    (0..24)
        .flat_map(|row| (0..80).map(move |column| Point { column, row }))
        .find(|screen_point| {
            resolve_hit_region(frame_layout.clone(), *screen_point)
                == HitRegion::PromptCardButton { card_button }
        })
        .expect("the card draws the button")
}

#[test]
fn a_shown_card_owns_the_keyboard_and_drops_an_open_key_sequence() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    let open_sequence_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));
    assert_eq!(
        client.resolve_key(open_sequence_chord, build_input_read_stamp(Instant::now())),
        KeyOutcome::Pending
    );

    client.set_prompt_card(
        PromptCardKind::FileUploadQuestion,
        "Upload a.png?".to_string(),
    );

    assert_eq!(client.get_active_input_mode(), LockMode::FileUploadQuestion);
    assert_eq!(
        client.find_viewer_local_input_mode(),
        Some(LockMode::FileUploadQuestion)
    );
    assert_eq!(client.get_pending_key_sequence(), None);
    assert_eq!(client.get_prompt_card_text(), Some("Upload a.png?"));
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
}

#[test]
fn the_card_mode_owns_the_keyboard_with_no_link() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_link_status(LinkStatus::AwaitingRestartedSession);

    client.set_prompt_card(
        PromptCardKind::FileUploadProgress,
        "Uploading a.png".to_string(),
    );

    assert_eq!(client.get_active_input_mode(), LockMode::FileUploadProgress);
    assert_eq!(
        client.resolve_key(
            build_named_key_chord(NamedKey::Esc),
            build_input_read_stamp(Instant::now())
        ),
        KeyOutcome::Fire(build_core_fired_action("stop-file-upload"))
    );
}

#[test]
fn the_card_binds_its_own_keys_and_every_other_chord_resolves_in_the_base_mode() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_prompt_card(
        PromptCardKind::FileUploadQuestion,
        "Upload a.png?".to_string(),
    );
    let read_stamp = build_input_read_stamp(Instant::now());

    assert_eq!(
        client.resolve_key(build_named_key_chord(NamedKey::Enter), read_stamp),
        KeyOutcome::Fire(build_core_fired_action("upload-pasted-files"))
    );
    assert_eq!(
        client.resolve_key(build_named_key_chord(NamedKey::Esc), read_stamp),
        KeyOutcome::Fire(build_core_fired_action("paste-pasted-text"))
    );
    let plain_a_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Char('a'));
    assert_eq!(
        client.resolve_key(plain_a_chord, read_stamp),
        KeyOutcome::PassThrough(plain_a_chord)
    );
    let open_sequence_chord = KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p'));
    assert_eq!(
        client.resolve_key(open_sequence_chord, read_stamp),
        KeyOutcome::Pending
    );
    assert_eq!(
        client.resolve_key(build_named_key_chord(NamedKey::Enter), read_stamp),
        KeyOutcome::Pending,
        "Enter continues the open normal-mode sequence, which binds nothing to it"
    );
}

#[test]
fn clearing_the_card_hands_the_keyboard_back_and_a_second_clear_changes_nothing() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_prompt_card(
        PromptCardKind::FileUploadProgress,
        "Uploading a.png".to_string(),
    );

    assert!(client.clear_prompt_card());
    assert!(!client.clear_prompt_card());
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
    assert_eq!(client.find_shown_prompt_card(), None);
    assert_eq!(client.get_prompt_card_text(), None);
}

#[test]
fn the_shown_card_measures_its_text_in_screen_columns() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_prompt_card(PromptCardKind::FileUploadQuestion, "漢字 a".to_string());

    assert_eq!(
        client.find_shown_prompt_card(),
        Some(PromptCard {
            card_kind: PromptCardKind::FileUploadQuestion,
            card_text: "漢字 a".into(),
            hovered_button: None,
        })
    );
}

#[test]
fn a_left_press_on_a_card_button_asks_for_its_action_and_every_other_event_is_taken() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_prompt_card(
        PromptCardKind::FileUploadQuestion,
        "Upload a.png?".to_string(),
    );

    for (card_button, file_upload_action) in [
        (
            PromptCardButton::Upload,
            FileUploadAction::UploadPastedFiles,
        ),
        (
            PromptCardButton::PasteText,
            FileUploadAction::PastePastedText,
        ),
    ] {
        let button_cell = find_card_button_cell(&client, &mouse_frame, card_button);
        assert_eq!(
            client.handle_prompt_card_mouse(
                build_mouse_event(
                    MouseKind::Press(MouseButton::Left),
                    button_cell,
                    BindingModifierFlags::NONE
                ),
                &mouse_frame
            ),
            Some(PlacementInputAction::FileUpload { file_upload_action }),
            "{card_button:?}"
        );
    }
    let pane_cell = Point { column: 2, row: 3 };
    for mouse_kind in [
        MouseKind::Press(MouseButton::Left),
        MouseKind::Press(MouseButton::Right),
        MouseKind::Release(MouseButton::Left),
        MouseKind::Motion,
    ] {
        assert_eq!(
            client.handle_prompt_card_mouse(
                build_mouse_event(mouse_kind, pane_cell, BindingModifierFlags::NONE),
                &mouse_frame
            ),
            Some(PlacementInputAction::Consumed),
            "{mouse_kind:?}"
        );
    }

    client.set_prompt_card(
        PromptCardKind::FileUploadProgress,
        "Uploading a.png".to_string(),
    );
    let stop_cell = find_card_button_cell(&client, &mouse_frame, PromptCardButton::Stop);
    assert_eq!(
        client.handle_prompt_card_mouse(
            build_mouse_event(
                MouseKind::Press(MouseButton::Left),
                stop_cell,
                BindingModifierFlags::NONE
            ),
            &mouse_frame
        ),
        Some(PlacementInputAction::FileUpload {
            file_upload_action: FileUploadAction::StopFileUpload
        })
    );
}

#[test]
fn the_question_before_an_enter_takes_the_events_on_its_card_and_no_other() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    for (card_kind, card_button, should_send) in [
        (
            PromptCardKind::SendEnterQuestion,
            PromptCardButton::SendEnter,
            true,
        ),
        (
            PromptCardKind::SendEnterQuestion,
            PromptCardButton::Cancel,
            false,
        ),
        (
            PromptCardKind::SendPasteQuestion,
            PromptCardButton::SendPaste,
            true,
        ),
        (
            PromptCardKind::SendPasteQuestion,
            PromptCardButton::Cancel,
            false,
        ),
    ] {
        client.set_prompt_card(card_kind, "Some keys did not reach desk.".to_string());
        let button_cell = find_card_button_cell(&client, &mouse_frame, card_button);
        for (mouse_kind, expected_input_action) in [
            (
                MouseKind::Press(MouseButton::Left),
                PlacementInputAction::AnswerSendEnterQuestion { should_send },
            ),
            (MouseKind::Motion, PlacementInputAction::Consumed),
        ] {
            assert_eq!(
                client.handle_prompt_card_mouse(
                    build_mouse_event(mouse_kind, button_cell, BindingModifierFlags::NONE),
                    &mouse_frame
                ),
                Some(expected_input_action),
                "{card_button:?} {mouse_kind:?}"
            );
        }
    }
    let pane_cell = Point { column: 2, row: 3 };
    for mouse_kind in [MouseKind::Press(MouseButton::Left), MouseKind::Motion] {
        assert_eq!(
            client.handle_prompt_card_mouse(
                build_mouse_event(mouse_kind, pane_cell, BindingModifierFlags::NONE),
                &mouse_frame
            ),
            None,
            "{mouse_kind:?}"
        );
    }
}

#[test]
fn with_no_card_every_mouse_event_takes_the_next_path() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);

    assert_eq!(
        client.handle_prompt_card_mouse(
            build_mouse_event(
                MouseKind::Press(MouseButton::Left),
                Point { column: 2, row: 3 },
                BindingModifierFlags::NONE
            ),
            &mouse_frame
        ),
        None
    );
}

#[test]
fn the_pointer_over_a_card_button_hovers_it() {
    let mouse_frame = build_one_pane_frame();
    let mut client = build_client_viewing(&mouse_frame);
    client.set_prompt_card(
        PromptCardKind::FileUploadProgress,
        "Uploading a.png".to_string(),
    );
    let stop_cell = find_card_button_cell(&client, &mouse_frame, PromptCardButton::Stop);

    client.update_pointer_hover(
        build_mouse_event(MouseKind::Motion, stop_cell, BindingModifierFlags::NONE),
        &mouse_frame,
    );

    assert_eq!(
        client
            .find_shown_prompt_card()
            .map(|prompt_card| prompt_card.hovered_button),
        Some(Some(PromptCardButton::Stop))
    );
}
