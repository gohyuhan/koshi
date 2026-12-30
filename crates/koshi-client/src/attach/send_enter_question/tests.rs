//! Tests of the question before an Enter after lost input: which input waits,
//! what each answer sends, and what drops the input that waits.

use std::ops::ControlFlow;
use std::sync::mpsc;
use std::time::Instant;

use koshi_core::command::{NewTabArgs, WriteToPaneArgs};
use koshi_core::geometry::Point;
use koshi_core::ids::PaneId;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeyEventKind, NamedKey};
use koshi_core::lock::LockMode;
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind};
use koshi_runtime::runtime::event::RuntimeEvent;

use super::*;
use crate::attach::tests::{build_key_inputs_for_text, build_test_uplink};
use crate::attach::{handle_terminal_input_event, send_pane_key_inputs, TerminalInput};
use crate::input::KeyOutcome;
use crate::mouse::tests::{
    build_left_mouse_press, build_one_pane_mouse_frame, build_plain_mouse_pane,
};
use crate::terminal::CellSizeQuery;
use crate::tests::{
    build_core_fired_action, build_input_read_stamp, build_key_input_for_chord, build_test_client,
};

/// The key of `named_key` with no modifier held.
fn build_named_key(named_key: NamedKey) -> KeyInput {
    build_key_input_for_chord(KeyChord::from_parts(
        BindingModifierFlags::NONE,
        Key::Named(named_key),
    ))
}

/// `Ctrl` with `character`.
fn build_control_key(character: char) -> KeyInput {
    build_key_input_for_chord(KeyChord::from_parts(
        BindingModifierFlags::CTRL,
        Key::Char(character),
    ))
}

/// The keys of `typed_text`, then `last_key_inputs`.
fn build_key_read(typed_text: &str, last_key_inputs: &[KeyInput]) -> Vec<KeyInput> {
    let mut key_inputs = build_key_inputs_for_text(typed_text);
    key_inputs.extend_from_slice(last_key_inputs);
    key_inputs
}

/// The `Keyboard` request that carries `key_inputs`.
fn build_keyboard_request(key_inputs: Vec<KeyInput>) -> IpcRequestKind {
    IpcRequestKind::Keyboard {
        key_inputs,
        painted_input_pane_moved_by_others_count: 0,
    }
}

/// The `Paste` request that carries `pasted_text`.
fn build_paste_request(pasted_text: &str) -> IpcRequestKind {
    IpcRequestKind::Paste {
        pasted_text: pasted_text.to_string(),
        painted_input_pane_moved_by_others_count: 0,
        input_sequence: None,
    }
}

/// A viewer of a session on `desk` that lost input, and what it sends.
struct CheckedViewer {
    client: Client,
    uplink: Uplink,
    request_receiver: mpsc::Receiver<IpcRequest>,
}

impl CheckedViewer {
    fn new() -> Self {
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        uplink.server_label = Some("desk".to_string());
        uplink.start_line_check();
        CheckedViewer {
            client: build_test_client(),
            uplink,
            request_receiver,
        }
    }

    /// Type `key_inputs` in one read.
    fn type_keys(&mut self, mut key_inputs: Vec<KeyInput>) {
        send_pane_key_inputs(
            &mut self.client,
            &mut self.uplink,
            &mut key_inputs,
            build_input_read_stamp(Instant::now()),
        );
    }

    /// Paste `pasted_text` as a person does.
    fn paste(&mut self, pasted_text: &str) {
        self.uplink
            .answer_send_enter_question(&mut self.client, false);
        self.uplink
            .submit_paste(&mut self.client, pasted_text.to_string(), 0, None);
    }

    /// Fire the binding of the core action `action_name`.
    fn fire(&mut self, action_name: &str) {
        assert_eq!(
            self.uplink.submit_bound_action(
                &mut self.client,
                build_core_fired_action(action_name),
                None
            ),
            ControlFlow::Continue(())
        );
    }

    /// The kind of each request sent since the last call.
    fn list_sent(&self) -> Vec<IpcRequestKind> {
        self.request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect()
    }

    /// Whether the question card shows.
    fn is_asking(&self) -> bool {
        self.client.find_prompt_card_mode() == Some(LockMode::SendEnterQuestion)
    }
}

#[test]
fn with_no_lost_input_an_enter_goes_to_the_pane() {
    let mut viewer = CheckedViewer::new();
    viewer.uplink.line_check = LineCheck::default();
    let enter_read = build_key_read("ls", &[build_named_key(NamedKey::Enter)]);

    viewer.type_keys(enter_read.clone());

    assert_eq!(viewer.list_sent(), vec![build_keyboard_request(enter_read)]);
    assert!(!viewer.is_asking());
}

/// `ls`, Enter and `pwd` in one read: `ls` goes up, and Enter waits with the
/// keys after it.
#[test]
fn an_enter_waits_for_the_answer_and_send_enter_sends_it_with_the_keys_after_it() {
    let mut viewer = CheckedViewer::new();
    let enter_key = build_named_key(NamedKey::Enter);
    let mut typed_read = build_key_read("ls", std::slice::from_ref(&enter_key));
    typed_read.extend(build_key_inputs_for_text("pwd"));

    viewer.type_keys(typed_read.clone());

    assert_eq!(
        viewer.list_sent(),
        vec![build_keyboard_request(build_key_inputs_for_text("ls"))]
    );
    assert!(viewer.is_asking());
    assert_eq!(
        viewer.client.get_prompt_card_text(),
        Some("Some keys did not reach desk. This line can miss a part.")
    );
    assert_eq!(viewer.client.find_viewer_local_input_mode(), None);

    viewer.fire("send-enter");

    assert_eq!(
        viewer.list_sent(),
        vec![build_keyboard_request(typed_read[2..].to_vec())]
    );
    assert!(!viewer.is_asking());
    viewer.type_keys(vec![enter_key.clone()]);
    assert_eq!(
        viewer.list_sent(),
        vec![build_keyboard_request(vec![enter_key])],
        "the next Enter does not ask"
    );
}

#[test]
fn cancel_enter_drops_the_enter_and_the_next_one_asks_again() {
    let mut viewer = CheckedViewer::new();
    let enter_key = build_named_key(NamedKey::Enter);
    viewer.type_keys(vec![enter_key.clone()]);

    viewer.fire("cancel-enter");

    assert_eq!(viewer.list_sent(), Vec::new());
    assert!(!viewer.is_asking());
    viewer.type_keys(vec![enter_key]);
    assert_eq!(viewer.list_sent(), Vec::new());
    assert!(viewer.is_asking());
}

#[test]
fn every_other_key_drops_the_enter_and_goes_to_the_pane() {
    let mut viewer = CheckedViewer::new();
    let backspace_read = vec![build_named_key(NamedKey::Backspace)];
    viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);

    viewer.type_keys(backspace_read.clone());

    assert_eq!(
        viewer.list_sent(),
        vec![build_keyboard_request(backspace_read)]
    );
    assert!(!viewer.is_asking());
    assert!(viewer.uplink.line_check.is_on);
}

/// The release of the Enter that waits, from a terminal that reports key
/// releases, leaves the question up and follows the Enter.
#[test]
fn the_release_of_the_enter_leaves_the_question_up() {
    let mut viewer = CheckedViewer::new();
    let enter_press = build_named_key(NamedKey::Enter);
    let mut enter_release = enter_press.clone();
    enter_release.key_event_kind = KeyEventKind::Release;
    viewer.type_keys(vec![enter_press.clone()]);

    viewer.type_keys(vec![enter_release.clone()]);

    assert!(viewer.is_asking());
    viewer.fire("send-enter");
    assert_eq!(
        viewer.list_sent(),
        vec![
            build_keyboard_request(vec![enter_press]),
            build_keyboard_request(vec![enter_release]),
        ]
    );
}

#[test]
fn control_c_and_control_u_give_a_new_line_and_end_the_check() {
    for line_dropping_character in ['c', 'u'] {
        let mut viewer = CheckedViewer::new();
        viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);
        let line_dropping_read = build_key_read(
            "",
            &[
                build_control_key(line_dropping_character),
                build_named_key(NamedKey::Enter),
            ],
        );

        viewer.type_keys(line_dropping_read.clone());

        assert_eq!(
            viewer.list_sent(),
            vec![build_keyboard_request(line_dropping_read)]
        );
        assert!(!viewer.is_asking());
        assert!(!viewer.uplink.line_check.is_on);
    }
}

#[test]
fn control_j_and_control_o_wait_as_an_enter_does() {
    for line_running_character in ['j', 'o'] {
        let mut viewer = CheckedViewer::new();

        viewer.type_keys(vec![build_control_key(line_running_character)]);

        assert_eq!(viewer.list_sent(), Vec::new(), "{line_running_character}");
        assert!(viewer.is_asking());
    }
}

#[test]
fn a_paste_with_a_line_break_waits_and_any_other_paste_goes_to_the_pane() {
    let mut viewer = CheckedViewer::new();
    viewer.paste("one line");
    assert_eq!(viewer.list_sent(), vec![build_paste_request("one line")]);
    assert!(!viewer.is_asking());

    viewer.paste("first\nsecond");

    assert_eq!(viewer.list_sent(), Vec::new());
    assert_eq!(
        viewer
            .client
            .find_shown_prompt_card()
            .map(|prompt_card| prompt_card.card_kind),
        Some(PromptCardKind::SendPasteQuestion)
    );
    viewer.fire("send-enter");
    assert_eq!(
        viewer.list_sent(),
        vec![build_paste_request("first\nsecond")]
    );
}

#[test]
fn a_binding_that_writes_a_line_break_waits_and_one_that_writes_text_does_not() {
    for (written_bytes, is_withheld) in [(b"ls\r".to_vec(), true), (b"ls".to_vec(), false)] {
        let mut viewer = CheckedViewer::new();

        viewer.uplink.send_held_input(
            &mut viewer.client,
            HeldInput::FiredBinding {
                dispatch_plan: DispatchPlan::Command(Box::new(Command::WriteToPane(
                    WriteToPaneArgs {
                        pane_id: None,
                        pane_input_bytes: written_bytes,
                    },
                ))),
                fired_action: build_core_fired_action("write-to-pane"),
            },
        );

        assert_eq!(viewer.list_sent().len(), usize::from(!is_withheld));
        assert_eq!(viewer.is_asking(), is_withheld);
    }
}

#[test]
fn a_binding_drops_the_enter_and_runs_and_the_hint_popup_leaves_the_question_up() {
    let mut viewer = CheckedViewer::new();
    viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);

    viewer.fire("toggle-keybinding-hint-popup");
    viewer.fire("close-keybinding-hint-popup");
    assert!(viewer.is_asking());
    assert_eq!(viewer.list_sent(), Vec::new());

    viewer.fire("new-tab");
    assert!(!viewer.is_asking());
    let sent_requests = viewer.list_sent();
    let [IpcRequestKind::SubmitCommand {
        command_envelope, ..
    }] = sent_requests.as_slice()
    else {
        panic!("the binding sends its command");
    };
    assert_eq!(
        command_envelope.command,
        Command::NewTab(NewTabArgs::default())
    );
}

/// Held input that goes up in one go after a loss: everything after the first
/// Enter waits with it, and goes up in order.
#[test]
fn held_input_after_an_enter_waits_with_it_and_goes_up_in_order() {
    let mut viewer = CheckedViewer::new();
    let enter_read = vec![build_named_key(NamedKey::Enter)];
    for held_input in [
        HeldInput::Keyboard {
            key_inputs: enter_read.clone(),
            painted_input_pane_moved_by_others_count: 0,
        },
        HeldInput::Paste {
            pasted_text: "pasted".to_string(),
            painted_input_pane_moved_by_others_count: 0,
        },
        HeldInput::Keyboard {
            key_inputs: enter_read.clone(),
            painted_input_pane_moved_by_others_count: 0,
        },
    ] {
        viewer
            .uplink
            .send_held_input(&mut viewer.client, held_input);
    }
    assert_eq!(viewer.list_sent(), Vec::new());

    viewer.fire("send-enter");

    assert_eq!(
        viewer.list_sent(),
        vec![
            build_keyboard_request(enter_read.clone()),
            build_paste_request("pasted"),
            build_keyboard_request(enter_read),
        ]
    );
}

#[test]
fn a_cut_of_the_link_drops_the_enter_and_the_check_stays_on() {
    let mut viewer = CheckedViewer::new();
    viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);
    let _ = viewer.list_sent();

    viewer.uplink.note_link_lost(&mut viewer.client);

    assert!(!viewer.is_asking());
    assert!(viewer.uplink.line_check.is_on);
    assert_eq!(viewer.list_sent(), Vec::new());
}

/// Under the question, `Ctrl+y` and Escape answer it, and Enter resolves in the
/// base mode, where it goes to the pane.
#[test]
fn the_question_binds_its_two_keys_and_no_enter() {
    let mut viewer = CheckedViewer::new();
    viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);
    let read_stamp = build_input_read_stamp(Instant::now());
    let enter_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Enter));

    assert_eq!(
        viewer.client.resolve_key(
            KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('y')),
            read_stamp
        ),
        KeyOutcome::Fire(build_core_fired_action("send-enter"))
    );
    assert_eq!(
        viewer.client.resolve_key(
            KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
            read_stamp
        ),
        KeyOutcome::Fire(build_core_fired_action("cancel-enter"))
    );
    assert_eq!(
        viewer.client.resolve_key(enter_chord, read_stamp),
        KeyOutcome::PassThrough(enter_chord)
    );
}

#[test]
fn a_press_off_the_card_drops_the_enter() {
    let mut viewer = CheckedViewer::new();
    viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);
    assert!(viewer.is_asking());
    let mut mouse_frame = build_one_pane_mouse_frame(build_plain_mouse_pane(PaneId::new()));
    mouse_frame.viewer_chrome = viewer.client.build_viewer_chrome(
        mouse_frame.client_snapshot.active_tab_id,
        &mouse_frame.committed_regions,
    );
    let client_id = viewer.client.get_client_id();

    assert_eq!(
        handle_terminal_input_event(
            &mut viewer.client,
            &mut viewer.uplink,
            &mut CellSizeQuery::from_current_measurement(None, false, false),
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![RuntimeEvent::MouseInput {
                    client_id,
                    mouse_input: build_left_mouse_press(Point { column: 0, row: 2 }),
                }],
                read_stamp: build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        ControlFlow::Continue(())
    );

    assert!(!viewer.is_asking());
    assert_eq!(viewer.list_sent(), Vec::new());
    viewer.type_keys(vec![build_named_key(NamedKey::Enter)]);
    assert!(viewer.is_asking(), "the next Enter asks again");
}
