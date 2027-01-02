//! Tests for the paste upload: the pastes that start a flow, the input the
//! flow holds and the order it goes up in, each answer of the classify and the
//! count, the question card and the progress card with their texts, a stop, a
//! failure, a finish that pastes remote paths, a view that changed, a flow
//! that ends with no link, the deadlines, and a count that a stop ends.

use super::*;

use std::ops::ControlFlow;
use std::sync::atomic::Ordering;
use std::time::Duration;

use koshi_core::ids::{PaneId, SessionId};
use koshi_core::lock::LockMode;
use koshi_ipc::protocol::{IpcRequest, PaintedInputView};

use crate::attach::tests::{
    build_attempt_socket, build_counted_attempt, build_expected_lock_command, build_input_incoming,
    build_key_inputs_for_text, build_quit_chord, build_test_server_handle, build_test_uplink,
    TestViewerWithoutLink,
};
use crate::attach::{
    build_held_binding, build_incoming_channel, handle_terminal_input_event, AttachmentEnding,
    DispatchPlan, LinkRecovery, RedialSchedule,
};
use crate::mouse::MouseAction;
use crate::terminal::TerminalInput;
use crate::tests::{build_core_fired_action, build_test_client};
use koshi_core::geometry::Point;
use koshi_core::key::BindingModifierFlags;
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind, ScrollDirection};
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_renderer::prompt_card::PromptCardButton;
use koshi_renderer::{resolve_hit_region, HitRegion};
use koshi_runtime::runtime::event::RuntimeEvent;

/// The saved server every flow here names.
const TEST_SERVER_NAME: &str = "desk";

/// A test uplink whose paste upload goes to the server `host:7654` with no
/// transfer ticket, the requests it sends, and the worker events.
struct TestPasteUpload {
    /// The uplink.
    uplink: Uplink,
    /// Every request the uplink sent.
    request_receiver: mpsc::Receiver<IpcRequest>,
    /// Every event a worker reported.
    incoming_receiver: mpsc::Receiver<Incoming>,
}

impl TestPasteUpload {
    /// The uplink, to the session `work` on [`TEST_SERVER_NAME`].
    fn new() -> Self {
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        let session_id = SessionId::new();
        uplink.paste_upload = PasteUpload::from_destination(
            Some(UploadDestination::Remote(RemoteSession {
                saved_server_handle: build_test_server_handle("host:7654"),
                session_id,
            })),
            incoming_sender,
        );
        uplink.session_name = "work".to_string();
        uplink.server_label = Some(TEST_SERVER_NAME.to_string());
        uplink.session_answered_at = MachineUptime::read();
        TestPasteUpload {
            uplink,
            request_receiver,
            incoming_receiver,
        }
    }

    /// Install a flow over `paste_source` named `upload_subject` at
    /// `upload_step`, counted as `upload_inventory`, holding nothing. Returns its
    /// serial.
    fn install_flow(
        &mut self,
        paste_source: PasteSource,
        upload_subject: &str,
        upload_step: UploadStep,
        upload_inventory: Option<TransferInventory>,
    ) -> u64 {
        let upload_serial = self.uplink.paste_upload.next_upload_serial;
        self.uplink.paste_upload.next_upload_serial += 1;
        self.uplink.paste_upload.upload_flow = Some(UploadFlow {
            upload_serial,
            paste_source,
            upload_subject: upload_subject.to_string(),
            upload_step,
            upload_inventory: upload_inventory.map(Arc::new),
            upload_id: None,
            held_byte_count: 0,
            transfer_stop: Arc::new(TransferStop::default()),
            input_hold: Some(InputHold::default()),
            typed_input_count: 0,
        });
        upload_serial
    }

    /// Every request sent since the last call, oldest first.
    fn take_sent_request_kinds(&self) -> Vec<IpcRequestKind> {
        self.request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect()
    }
}

/// The paste `/home/user/a.png /home/user/b.log` read at move count `0`.
fn build_two_path_paste_source() -> PasteSource {
    let pasted_text = "/home/user/a.png /home/user/b.log";
    PasteSource::Paste {
        pasted_text: pasted_text.to_string(),
        pasted_paths: find_pasted_paths(pasted_text, OsFamily::Posix).expect("two paths"),
        painted_input_pane_moved_by_others_count: 0,
    }
}

/// An inventory of one file `file_name` holding `byte_count` bytes.
fn build_one_file_inventory(file_name: &str, byte_count: usize) -> TransferInventory {
    build_held_bytes_inventory(file_name, vec![7; byte_count]).expect("a valid name")
}

/// The `Paste` request of `pasted_text` at move count `0`.
fn build_paste_request_kind(pasted_text: &str) -> IpcRequestKind {
    IpcRequestKind::Paste {
        pasted_text: pasted_text.to_string(),
        painted_input_pane_moved_by_others_count: 0,
        input_sequence: None,
    }
}

/// The `Keyboard` request of `typed_text` at move count `0`.
fn build_keyboard_request_kind(typed_text: &str) -> IpcRequestKind {
    IpcRequestKind::Keyboard {
        key_inputs: build_key_inputs_for_text(typed_text),
        painted_input_pane_moved_by_others_count: 0,
    }
}

/// The held keys `typed_text` at move count `0`.
fn build_held_keys(typed_text: &str) -> HeldInput {
    HeldInput::Keyboard {
        key_inputs: build_key_inputs_for_text(typed_text),
        painted_input_pane_moved_by_others_count: 0,
    }
}

/// The text of every notification `client` holds, oldest first.
fn list_notice_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

/// The card `client` shows: its kind and its text.
fn find_card(client: &Client) -> Option<(PromptCardKind, String)> {
    client
        .prompt_card
        .as_ref()
        .map(|prompt_card| (prompt_card.card_kind, prompt_card.card_text.to_string()))
}

#[test]
fn a_paste_with_no_upload_destination_goes_up_as_it_is() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.uplink.paste_upload.upload_destination = None;

    test_paste_upload
        .uplink
        .submit_paste(&mut client, "/home/user/a.png".to_string(), 0, None);

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![build_paste_request_kind("/home/user/a.png")]
    );
    assert!(!test_paste_upload.uplink.paste_upload.is_holding_input());
}

#[test]
fn a_paste_that_is_not_a_path_list_goes_up_as_it_is() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();

    test_paste_upload
        .uplink
        .submit_paste(&mut client, "see /etc/hosts".to_string(), 0, None);

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![build_paste_request_kind("see /etc/hosts")]
    );
}

#[test]
fn a_path_that_is_no_file_or_folder_classifies_as_text_and_the_held_keys_follow_the_paste() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let missing_path = std::env::temp_dir().join("koshi-paste-upload-test-missing-file.png");
    let pasted_text = format_quoted_path(
        &missing_path.to_string_lossy(),
        WordQuoting::DoubleQuotes,
        OsFamily::get_own(),
    );

    test_paste_upload
        .uplink
        .submit_paste(&mut client, pasted_text.clone(), 0, None);
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("b"));

    assert!(test_paste_upload.uplink.paste_upload.is_holding_input());
    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    let Ok(Incoming::PasteUpload(paste_upload_event)) = test_paste_upload
        .incoming_receiver
        .recv_timeout(Duration::from_secs(5))
    else {
        panic!("the classify reports");
    };
    assert!(
        matches!(
            paste_upload_event,
            PasteUploadEvent::Classified {
                upload_serial: 0,
                paste_class: PasteClass::Text,
            }
        ),
        "{paste_upload_event:?}"
    );
    test_paste_upload
        .uplink
        .handle_paste_upload_event(&mut client, paste_upload_event);

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![
            build_paste_request_kind(&pasted_text),
            build_keyboard_request_kind("b"),
        ]
    );
    assert!(!test_paste_upload.uplink.paste_upload.is_holding_input());
    assert_eq!(
        test_paste_upload
            .incoming_receiver
            .recv_timeout(Duration::from_millis(200))
            .err(),
        Some(mpsc::RecvTimeoutError::Timeout),
        "a text answer counts nothing"
    );
}

#[test]
fn an_enter_read_with_the_paste_is_no_answer_to_the_question_the_paste_opens() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let pasted_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let pasted_text = format_quoted_path(
        &pasted_path.to_string_lossy(),
        WordQuoting::DoubleQuotes,
        OsFamily::get_own(),
    );

    test_paste_upload
        .uplink
        .submit_paste(&mut client, pasted_text, 0, None);

    // The files are still being classified, so no card holds the keys.
    let enter_chord = koshi_core::key::KeyChord::from_parts(
        koshi_core::key::BindingModifierFlags::NONE,
        koshi_core::key::Key::Named(koshi_core::key::NamedKey::Enter),
    );
    assert_eq!(client.find_prompt_card_mode(), None);
    assert_eq!(
        client.resolve_key_sequence_mode(enter_chord),
        koshi_core::lock::LockMode::Normal
    );
}

#[test]
fn a_drop_asks_when_ask_before_upload_is_on_and_counts_on_the_question_card() {
    let mut client = build_test_client();
    client.client_config.file_transfer.should_ask_before_upload = true;
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Classifying {
            classify_deadline: Instant::now() + PASTE_CLASSIFY_DURATION,
        },
        None,
    );

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Classified {
            upload_serial,
            paste_class: PasteClass::Drop,
        },
    );

    assert_eq!(
        find_card(&client),
        Some((
            PromptCardKind::FileUploadQuestion,
            "Upload a.png and 1 more (counting…) to desk?".to_string()
        ))
    );
    assert_eq!(client.get_active_input_mode(), LockMode::FileUploadQuestion);

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::UploadPastedFiles,
        0,
        None,
    );
    assert_eq!(
        find_card(&client),
        Some((
            PromptCardKind::FileUploadQuestion,
            "Upload a.png and 1 more (counting, uploads when counted) to desk?".to_string()
        ))
    );
}

#[test]
fn a_drop_with_no_question_shows_the_progress_card_and_the_count_starts_the_attempt() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        PasteSource::EmptyPaste {
            painted_input_pane_moved_by_others_count: 0,
        },
        "clipboard-20261127T100000Z.png",
        UploadStep::Classifying {
            classify_deadline: Instant::now() + PASTE_CLASSIFY_DURATION,
        },
        None,
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("xy"));

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Classified {
            upload_serial,
            paste_class: PasteClass::Drop,
        },
    );
    assert_eq!(
        find_card(&client),
        Some((
            PromptCardKind::FileUploadProgress,
            "Uploading clipboard-20261127T100000Z.png to desk · counting…".to_string()
        ))
    );

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Counted {
            upload_serial,
            inventory_result: Ok(build_one_file_inventory(
                "clipboard-20261127T100000Z.png",
                10,
            )),
        },
    );

    assert_eq!(find_card(&client), None);
    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Could not upload clipboard-20261127T100000Z.png to desk: the server handed this \
             attach no transfer ticket. Nothing was pasted, and the 2 keys typed after the \
             paste were dropped."
                .to_string()
        ]
    );
}

#[test]
fn a_count_that_fails_sends_the_paste_as_text_and_says_why() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("z"));

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Counted {
            upload_serial,
            inventory_result: Err(TransferInventoryError::TooManyEntries),
        },
    );

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![
            build_paste_request_kind("/home/user/a.png /home/user/b.log"),
            build_keyboard_request_kind("z"),
        ]
    );
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Could not upload a.png and 1 more: the paths hold more than 65536 files and \
             folders. The paste went up as text."
                .to_string()
        ]
    );
    assert_eq!(find_card(&client), None);
}

#[test]
fn esc_on_the_question_card_sends_the_paste_as_it_was_then_the_held_input() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        Some(build_one_file_inventory("a.png", 3)),
    );
    test_paste_upload.uplink.update_prompt_card(&mut client);
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("ls"));

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::PastePastedText,
        0,
        None,
    );

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![
            build_paste_request_kind("/home/user/a.png /home/user/b.log"),
            build_keyboard_request_kind("ls"),
        ]
    );
    assert_eq!(find_card(&client), None);
    assert_eq!(client.get_active_input_mode(), LockMode::Normal);
}

#[test]
fn a_stop_drops_the_hold_puts_back_the_lock_mode_and_counts_the_dropped_keys() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::WaitingForCount,
        },
        None,
    );
    test_paste_upload.uplink.update_prompt_card(&mut client);
    let held_lock_input = build_held_binding(
        &mut client,
        DispatchPlan::Command(Box::new(build_expected_lock_command(true))),
        build_core_fired_action("lock"),
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, held_lock_input);
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("abc"));
    assert_eq!(client.get_lock_mode(), LockMode::Locked);

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::StopFileUpload,
        0,
        None,
    );

    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(client.get_pending_lock_command_id(), None);
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Stopped uploading a.png and 1 more. Nothing was pasted, and the 4 keys typed after \
             the paste were dropped."
                .to_string()
        ]
    );
    assert!(!test_paste_upload.uplink.paste_upload.is_holding_input());
}

#[test]
fn a_click_on_stop_with_no_link_stops_the_upload() {
    let mut viewer = TestViewerWithoutLink::new();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::WaitingForCount,
        },
        None,
    );
    test_paste_upload.uplink.note_link_lost(&mut viewer.client);
    test_paste_upload
        .uplink
        .update_prompt_card(&mut viewer.client);
    let viewport_size = viewer.mouse_frame.client_snapshot.viewport_size;
    let frame_layout = viewer
        .client
        .build_frame_layout_with_current_chrome(&viewer.mouse_frame);
    let stop_cell = (0..viewport_size.row_count)
        .flat_map(|row| (0..viewport_size.column_count).map(move |column| Point { column, row }))
        .find(|screen_point| {
            resolve_hit_region(frame_layout.clone(), *screen_point)
                == HitRegion::PromptCardButton {
                    card_button: PromptCardButton::Stop,
                }
        })
        .expect("the progress card draws [Stop]");
    let stop_click = build_input_incoming(
        RuntimeEvent::MouseInput {
            client_id: viewer.client.get_client_id(),
            mouse_input: MouseInput {
                mouse_kind: MouseKind::Press(MouseButton::Left),
                position: stop_cell,
                modifier_flags: BindingModifierFlags::NONE,
            },
        },
        Instant::now(),
    );
    let quit_key_press = viewer.build_key_press_event(build_quit_chord());
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();

    let stretch_result = viewer.run_without_link_on_uplink(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        vec![stop_click, quit_key_press],
        attempt_rejoin,
        &mut test_paste_upload.uplink,
    );

    assert_eq!(
        stretch_result.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert!(!test_paste_upload.uplink.paste_upload.is_holding_input());
    assert_eq!(find_card(&viewer.client), None);
    assert_eq!(
        list_notice_texts(&viewer.client),
        vec!["Stopped uploading a.png and 1 more. Nothing was pasted.".to_string()]
    );
}

#[test]
fn a_stop_or_an_upload_action_whose_card_does_not_show_changes_nothing() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::StopFileUpload,
        0,
        None,
    );

    assert!(test_paste_upload.uplink.paste_upload.is_holding_input());
    assert_eq!(list_notice_texts(&client), Vec::<String>::new());
}

#[test]
fn a_finished_upload_pastes_the_remote_paths_under_the_paste_count_then_the_hold() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_inventory = build_two_file_inventory(2048, 0);
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(upload_inventory),
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("q"));

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Ok(vec![
                "/srv/up/20261127T100000Z-3f9a0c1d/a.png".to_string(),
                "/srv/up/20261127T100000Z-3f9a0c1d/b.log".to_string(),
            ]),
        },
    );

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![
            build_paste_request_kind(
                "/srv/up/20261127T100000Z-3f9a0c1d/a.png /srv/up/20261127T100000Z-3f9a0c1d/b.log"
            ),
            build_keyboard_request_kind("q"),
        ]
    );
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Uploaded a.png and 1 more (2.0 kB) to desk as `/srv/up/20261127T100000Z-3f9a0c1d`."
                .to_string()
        ]
    );
}

#[test]
fn a_finish_after_the_view_changed_pastes_nothing_drops_the_hold_and_puts_back_the_lock_mode() {
    let mut client = build_test_client();
    client.record_painted_input_view(
        PaintedInputView {
            typed_pane_id: None,
            input_pane_moved_by_others_count: 1,
            dropped_input_request_count: 0,
        },
        SystemTime::UNIX_EPOCH,
    );
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        PasteSource::ClipboardImageAction {
            painted_input_pane_moved_by_others_count: 0,
        },
        "clipboard-20261127T100000Z.png",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory(
            "clipboard-20261127T100000Z.png",
            5,
        )),
    );
    let held_lock_input = build_held_binding(
        &mut client,
        DispatchPlan::Command(Box::new(build_expected_lock_command(true))),
        build_core_fired_action("lock"),
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, held_lock_input);
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("k"));
    assert_eq!(client.get_lock_mode(), LockMode::Locked);

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Ok(vec!["/srv/up/x/clipboard-20261127T100000Z.png".to_string()]),
        },
    );

    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Nothing was pasted, and the 2 keys typed after the paste were dropped. Uploaded clipboard-20261127T100000Z.png, but your view changed. The path is `/srv/up/x/clipboard-20261127T100000Z.png`."
                .to_string()
        ]
    );
}

#[test]
fn a_path_count_that_differs_from_the_dropped_entries_fails_the_upload() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_two_file_inventory(1, 1)),
    );

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Ok(vec!["/srv/a.png".to_string()]),
        },
    );

    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Could not upload a.png and 1 more to desk: the session named 1 paths for 2 \
             uploaded entries. Nothing was pasted."
                .to_string()
        ]
    );
}

#[test]
fn a_silent_link_ends_the_connection_of_a_running_upload_and_keeps_the_upload() {
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        PasteSource::EmptyPaste {
            painted_input_pane_moved_by_others_count: 0,
        },
        "clipboard-20261127T100000Z.png",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory(
            "clipboard-20261127T100000Z.png",
            4,
        )),
    );
    let (attempt_socket, mut peer_socket) = build_attempt_socket();
    let transfer_stop = test_paste_upload
        .uplink
        .paste_upload
        .upload_flow
        .as_ref()
        .map(|upload_flow| Arc::clone(&upload_flow.transfer_stop))
        .expect("the flow stands");
    transfer_stop.register_attempt_socket(attempt_socket.try_clone().expect("clone the socket"));

    test_paste_upload.uplink.end_silent_connections();

    assert_eq!(
        std::io::Read::read(&mut peer_socket, &mut [0; 1]).expect("the peer reads the end"),
        0
    );
    assert!(!transfer_stop.get_stop_flag().load(Ordering::SeqCst));
}

#[test]
fn an_upload_that_ends_with_no_link_pastes_on_the_next_link() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        PasteSource::EmptyPaste {
            painted_input_pane_moved_by_others_count: 0,
        },
        "clipboard-20261127T100000Z.png",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory(
            "clipboard-20261127T100000Z.png",
            4,
        )),
    );
    test_paste_upload.uplink.note_link_lost(&mut client);

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Ok(vec!["/srv/up/my shot.png".to_string()]),
        },
    );
    assert_eq!(
        find_card(&client),
        Some((
            PromptCardKind::FileUploadProgress,
            "Uploading clipboard-20261127T100000Z.png to desk · 100% · waiting for the link"
                .to_string()
        ))
    );
    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());

    test_paste_upload
        .uplink
        .note_link_restored(&mut client, None);

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![build_paste_request_kind("/srv/up/my\\ shot.png")]
    );
    assert_eq!(find_card(&client), None);
}

#[test]
fn esc_on_the_question_card_with_no_link_pastes_the_text_on_the_next_link() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );
    test_paste_upload.uplink.note_link_lost(&mut client);

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::PastePastedText,
        0,
        None,
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("w"));
    assert_eq!(find_card(&client), None);
    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());

    test_paste_upload
        .uplink
        .note_link_restored(&mut client, None);

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![
            build_paste_request_kind("/home/user/a.png /home/user/b.log"),
            build_keyboard_request_kind("w"),
        ]
    );
}

/// Apply the answer to an Attach that arrived at `attach_answered_at`, from a
/// session that took every input sent to it.
fn rejoin_at(
    test_paste_upload: &mut TestPasteUpload,
    client: &mut Client,
    attach_answered_at: Option<MachineUptime>,
) {
    test_paste_upload.uplink.take_rejoin_answer(
        client,
        None,
        attach_answered_at,
        Some(0),
        None,
        None,
    );
}

/// A test uplink with a paste that waits on the question card and holds the
/// typed `rm`.
fn build_upload_that_holds_keys(client: &mut Client) -> TestPasteUpload {
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.uplink.server_label = Some("desk".to_string());
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );
    test_paste_upload
        .uplink
        .hold_upload_input(client, build_held_keys("rm"));
    test_paste_upload
}

#[test]
fn an_upload_across_a_cut_goes_on_and_keeps_the_input_it_held_for_30_seconds() {
    let answered_at_ms = 3_600_000;
    for (session_answered_at_ms, attach_answered_at_ms, is_input_kept) in [
        (Some(answered_at_ms), Some(answered_at_ms + 30_000), true),
        (Some(answered_at_ms), Some(answered_at_ms + 30_001), false),
        (None, Some(answered_at_ms), false),
        (Some(answered_at_ms), None, false),
    ] {
        let mut client = build_test_client();
        let mut test_paste_upload = build_upload_that_holds_keys(&mut client);
        test_paste_upload.uplink.note_link_lost(&mut client);
        test_paste_upload.uplink.session_answered_at =
            session_answered_at_ms.map(MachineUptime::from_millis);

        rejoin_at(
            &mut test_paste_upload,
            &mut client,
            attach_answered_at_ms.map(MachineUptime::from_millis),
        );

        let case = format!("{session_answered_at_ms:?} then {attach_answered_at_ms:?}");
        assert_eq!(
            test_paste_upload.take_sent_request_kinds(),
            Vec::new(),
            "{case}"
        );
        let (notice_texts, held_request_kinds) = if is_input_kept {
            (Vec::new(), vec![build_keyboard_request_kind("rm")])
        } else {
            (vec!["2 keys did not reach desk.".to_string()], Vec::new())
        };
        assert_eq!(list_notice_texts(&client), notice_texts, "{case}");
        assert_eq!(
            find_card(&client).map(|(card_kind, _)| card_kind),
            Some(PromptCardKind::FileUploadQuestion),
            "{case}"
        );
        assert_eq!(
            test_paste_upload.uplink.line_check.is_on, !is_input_kept,
            "{case}"
        );

        test_paste_upload.uplink.run_file_upload_action(
            &mut client,
            FileUploadAction::PastePastedText,
            0,
            None,
        );
        let mut expected_request_kinds = vec![build_paste_request_kind(
            "/home/user/a.png /home/user/b.log",
        )];
        expected_request_kinds.extend(held_request_kinds);
        assert_eq!(
            test_paste_upload.take_sent_request_kinds(),
            expected_request_kinds,
            "{case}"
        );
    }
}

#[test]
fn a_sleep_of_more_than_30_seconds_with_the_link_up_loses_the_input_an_upload_held() {
    for (sleep_ms, expected_notice_texts) in [
        (30_000, Vec::new()),
        (30_001, vec!["2 keys did not reach desk.".to_string()]),
    ] {
        let mut client = build_test_client();
        let mut test_paste_upload = build_upload_that_holds_keys(&mut client);

        test_paste_upload
            .uplink
            .note_machine_sleep(&mut client, Duration::from_millis(sleep_ms));

        assert_eq!(list_notice_texts(&client), expected_notice_texts);
        assert!(test_paste_upload.uplink.paste_upload.upload_flow.is_some());
        assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    }
}

#[test]
fn a_lost_connection_with_the_link_up_fails_the_upload_once_the_link_timeout_passes() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory("a.png", 4)),
    );
    let lost_at = Instant::now();

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Err(UploadAttemptError::ConnectionLost {
                error_detail: "the connection reset".to_string(),
                has_moved_bytes: false,
            }),
        },
    );

    let link_timeout =
        Duration::from_millis(u64::from(client.get_client_config().remote_link_timeout_ms));
    let next_wakeup = test_paste_upload
        .uplink
        .paste_upload
        .compute_next_wakeup(lost_at)
        .expect("the give-up deadline wakes the loop");
    assert!(next_wakeup >= link_timeout, "{next_wakeup:?}");
    assert_eq!(
        find_card(&client),
        Some((
            PromptCardKind::FileUploadProgress,
            "Uploading a.png and 1 more to desk · 0% · waiting for the link".to_string()
        ))
    );

    test_paste_upload
        .uplink
        .expire_paste_upload_timers(&mut client, Instant::now() + link_timeout + link_timeout);

    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Could not upload a.png and 1 more to desk: the connection reset. Nothing was \
             pasted."
                .to_string()
        ]
    );
}

#[test]
fn a_lost_connection_that_moved_bytes_starts_the_next_attempt_at_once() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory("a.png", 4)),
    );

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Err(UploadAttemptError::ConnectionLost {
                error_detail: "the connection reset".to_string(),
                has_moved_bytes: true,
            }),
        },
    );

    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Could not upload a.png and 1 more to desk: the server handed this attach no \
             transfer ticket. Nothing was pasted."
                .to_string()
        ]
    );
}

#[test]
fn a_lost_connection_of_an_attempt_from_before_a_rejoin_starts_the_next_attempt_at_once() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory("a.png", 4)),
    );
    test_paste_upload.uplink.note_link_lost(&mut client);
    test_paste_upload
        .uplink
        .note_link_restored(&mut client, None);
    assert_eq!(list_notice_texts(&client), Vec::<String>::new());

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Err(UploadAttemptError::ConnectionLost {
                error_detail: "the connection reset".to_string(),
                has_moved_bytes: false,
            }),
        },
    );

    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Could not upload a.png and 1 more to desk: the server handed this attach no \
             transfer ticket. Nothing was pasted."
                .to_string()
        ]
    );
}

#[test]
fn a_lost_connection_with_no_link_waits_with_no_deadline() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory("a.png", 4)),
    );
    test_paste_upload.uplink.note_link_lost(&mut client);

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Err(UploadAttemptError::ConnectionLost {
                error_detail: "the connection reset".to_string(),
                has_moved_bytes: false,
            }),
        },
    );

    assert_eq!(
        test_paste_upload
            .uplink
            .paste_upload
            .compute_next_wakeup(Instant::now()),
        None
    );
    assert!(test_paste_upload.uplink.paste_upload.is_holding_input());
}

#[test]
fn the_classify_deadline_asks_for_a_paste_and_sends_an_empty_paste_unchanged() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let classify_deadline = Instant::now();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Classifying { classify_deadline },
        None,
    );

    test_paste_upload
        .uplink
        .expire_paste_upload_timers(&mut client, classify_deadline);

    assert_eq!(
        find_card(&client),
        Some((
            PromptCardKind::FileUploadQuestion,
            "Upload a.png and 1 more (counting…) to desk?".to_string()
        ))
    );

    let mut image_client = build_test_client();
    let mut image_paste_upload = TestPasteUpload::new();
    image_paste_upload.install_flow(
        PasteSource::EmptyPaste {
            painted_input_pane_moved_by_others_count: 0,
        },
        "clipboard-20261127T100000Z.png",
        UploadStep::Classifying { classify_deadline },
        None,
    );

    image_paste_upload
        .uplink
        .expire_paste_upload_timers(&mut image_client, classify_deadline);

    assert_eq!(
        image_paste_upload.take_sent_request_kinds(),
        vec![build_paste_request_kind("")]
    );
}

#[test]
fn a_late_text_answer_on_the_question_card_sends_the_paste_as_it_was() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: true,
        },
        None,
    );

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Classified {
            upload_serial,
            paste_class: PasteClass::Text,
        },
    );

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![build_paste_request_kind(
            "/home/user/a.png /home/user/b.log"
        )]
    );
}

#[test]
fn the_image_action_with_no_image_posts_a_notice_and_pastes_nothing() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        PasteSource::ClipboardImageAction {
            painted_input_pane_moved_by_others_count: 0,
        },
        "clipboard-20261127T100000Z.png",
        UploadStep::Classifying {
            classify_deadline: Instant::now() + PASTE_CLASSIFY_DURATION,
        },
        None,
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("v"));

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Classified {
            upload_serial,
            paste_class: PasteClass::Text,
        },
    );

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![build_keyboard_request_kind("v")]
    );
    assert_eq!(
        list_notice_texts(&client),
        vec!["The clipboard holds no image. Copy an image, then try again.".to_string()]
    );
}

#[test]
fn the_image_action_with_no_upload_destination_posts_a_warning() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.uplink.paste_upload.upload_destination = None;

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::UploadClipboardImage,
        0,
        None,
    );

    assert!(!test_paste_upload.uplink.paste_upload.is_holding_input());
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "core:upload-clipboard-image uploads only to a session that another machine or another account runs."
                .to_string()
        ]
    );
}

#[test]
fn an_event_of_an_ended_flow_is_dropped() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Classified {
            upload_serial: upload_serial + 1,
            paste_class: PasteClass::Text,
        },
    );

    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    assert!(test_paste_upload.uplink.paste_upload.is_holding_input());
}

#[test]
fn a_paste_held_during_a_flow_is_classified_again_when_the_hold_goes_up() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );
    let held_image_path = if cfg!(windows) {
        "C:\\Users\\user\\c.png"
    } else {
        "/home/user/c.png"
    };
    test_paste_upload.uplink.hold_upload_input(
        &mut client,
        HeldInput::Paste {
            pasted_text: held_image_path.to_string(),
            painted_input_pane_moved_by_others_count: 0,
        },
    );
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("e"));

    test_paste_upload.uplink.run_file_upload_action(
        &mut client,
        FileUploadAction::PastePastedText,
        0,
        None,
    );

    assert_eq!(
        test_paste_upload.take_sent_request_kinds(),
        vec![build_paste_request_kind(
            "/home/user/a.png /home/user/b.log"
        )]
    );
    let Some(next_flow) = test_paste_upload.uplink.paste_upload.upload_flow.as_ref() else {
        panic!("the held paste starts a second flow");
    };
    assert_eq!(next_flow.upload_serial, 1);
    assert_eq!(next_flow.upload_subject, "c.png");
    assert_eq!(
        next_flow
            .input_hold
            .as_ref()
            .map(|input_hold| input_hold.held_inputs.clone()),
        Some(vec![build_held_keys("e")])
    );
    next_flow.transfer_stop.stop();
}

#[test]
fn the_hold_past_its_cap_drops_everything_and_warns_once() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    test_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Asking {
            is_upload_chosen: false,
        },
        None,
    );

    for _ in 0..super::super::MAX_HELD_INPUT_COUNT + 2 {
        test_paste_upload
            .uplink
            .hold_upload_input(&mut client, build_held_keys("a"));
    }

    let Some(upload_flow) = test_paste_upload.uplink.paste_upload.upload_flow.as_ref() else {
        panic!("the flow stays");
    };
    assert_eq!(
        upload_flow.typed_input_count,
        super::super::MAX_HELD_INPUT_COUNT + 2
    );
    assert_eq!(
        upload_flow
            .input_hold
            .as_ref()
            .map(|input_hold| input_hold.held_inputs.len()),
        None
    );
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Everything typed after the paste was dropped. More was typed during the upload than koshi holds."
                .to_string()
        ]
    );
}

#[test]
fn the_question_card_names_the_size_the_files_and_what_was_skipped() {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let docs_folder = test_directory.path().join("My Docs");
    std::fs::create_dir_all(docs_folder.join("notes")).expect("the folders");
    std::fs::write(docs_folder.join("a.txt"), vec![1; 1500]).expect("a file");
    std::fs::write(docs_folder.join("notes").join("b.txt"), vec![1; 500]).expect("a file");
    let folder_inventory = build_transfer_inventory(
        &[docs_folder],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the inventory");

    assert_eq!(
        format_question_card_text("My Docs", "desk", Some(&folder_inventory), false),
        "Upload My Docs (2 files, 2.0 kB) to desk?"
    );
    assert_eq!(
        format_question_card_text(
            "a.png",
            "desk",
            Some(&build_one_file_inventory("a.png", 2400)),
            false
        ),
        "Upload a.png (2.4 kB) to desk and paste its path there?"
    );
    assert_eq!(
        format_question_card_text(
            "a.png and 1 more",
            "desk",
            Some(&build_two_file_inventory(10, 10)),
            false
        ),
        "Upload a.png and 1 more (20 B) to desk and paste their paths there?"
    );
}

#[cfg(unix)]
#[test]
fn the_question_card_counts_the_links_a_folder_skipped() {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let docs_folder = test_directory.path().join("docs");
    std::fs::create_dir_all(&docs_folder).expect("the folder");
    std::fs::write(docs_folder.join("a.txt"), b"x").expect("a file");
    std::os::unix::fs::symlink("a.txt", docs_folder.join("link-1")).expect("a link");
    std::os::unix::fs::symlink("a.txt", docs_folder.join("link-2")).expect("a link");
    let folder_inventory = build_transfer_inventory(
        &[docs_folder],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the inventory");

    assert_eq!(
        format_question_card_text("docs", "desk", Some(&folder_inventory), false),
        "Upload docs (1 file, 1 B, 2 links or special files skipped) to desk?"
    );
}

#[test]
fn the_progress_card_reads_the_percentage_and_its_note() {
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            45,
            Some(100),
            ProgressNote::Rate {
                byte_rate_per_second: Some(2_100_000),
                is_resumed: false,
            }
        ),
        "Uploading a.png to desk · 45% · 2.1 MB/s · 1s left"
    );
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            4_500_000,
            Some(10_000_000),
            ProgressNote::Rate {
                byte_rate_per_second: Some(10_000),
                is_resumed: true,
            }
        ),
        "Uploading a.png to desk · 45% · 10.0 kB/s · 9m 10s left"
    );
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            45,
            Some(100),
            ProgressNote::Rate {
                byte_rate_per_second: Some(0),
                is_resumed: false,
            }
        ),
        "Uploading a.png to desk · 45% · 0 B/s"
    );
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            45,
            Some(100),
            ProgressNote::Rate {
                byte_rate_per_second: None,
                is_resumed: true,
            }
        ),
        "Uploading a.png to desk · 45% · resumed after link drop"
    );
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            99,
            Some(100),
            ProgressNote::Rate {
                byte_rate_per_second: None,
                is_resumed: false,
            }
        ),
        "Uploading a.png to desk · 99%"
    );
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            0,
            Some(0),
            ProgressNote::Rate {
                byte_rate_per_second: None,
                is_resumed: false,
            }
        ),
        "Uploading a.png to desk · 100%"
    );
    assert_eq!(
        format_progress_card_text(
            "a.png",
            "desk",
            10,
            Some(100),
            ProgressNote::TransferWaiting {
                running_transfer_count: 4
            }
        ),
        "Uploading a.png to desk · 10% · waiting: 4 transfers from this token are running"
    );
    assert_eq!(
        format_progress_card_text("a.png", "desk", 0, None, ProgressNote::Counting),
        "Uploading a.png to desk · counting…"
    );
    assert_eq!(
        format_progress_card_text("a.png", "desk", 0, None, ProgressNote::WaitingForLink),
        "Uploading a.png to desk · counting…"
    );
}

#[test]
fn the_dropped_upload_notice_counts_one_key_and_several_keys() {
    assert_eq!(
        format_dropped_upload_notice("a.png", "desk", None, 1),
        "Stopped uploading a.png. Nothing was pasted, and the 1 key typed after the paste was \
         dropped."
    );
    assert_eq!(
        format_dropped_upload_notice("a.png", "desk", Some("disk full"), 0),
        "Could not upload a.png to desk: disk full. Nothing was pasted."
    );
}

#[test]
fn the_shown_remote_path_is_the_one_path_or_the_folder_of_several() {
    assert_eq!(
        resolve_shown_remote_path(&["/u/s/a.png".to_string()], OsFamily::Posix),
        "/u/s/a.png"
    );
    assert_eq!(
        resolve_shown_remote_path(
            &["/u/s/a.png".to_string(), "/u/s/b.png".to_string()],
            OsFamily::Posix
        ),
        "/u/s"
    );
    assert_eq!(
        resolve_shown_remote_path(
            &["/u/s/a\\b.png".to_string(), "/u/s/c.png".to_string()],
            OsFamily::Posix
        ),
        "/u/s"
    );
    assert_eq!(
        resolve_shown_remote_path(
            &[
                "C:\\up\\s\\a.png".to_string(),
                "C:\\up\\s\\b.png".to_string()
            ],
            OsFamily::Windows
        ),
        "C:\\up\\s"
    );
}

#[test]
fn the_subject_names_the_first_entry_and_how_many_more() {
    assert_eq!(format_upload_subject(&["a.png".to_string()]), "a.png");
    assert_eq!(
        format_upload_subject(&[
            "a.png".to_string(),
            "b.log".to_string(),
            "c.log".to_string()
        ]),
        "a.png and 2 more"
    );
}

#[test]
fn the_clipboard_image_name_carries_the_utc_basic_stamp() {
    assert_eq!(
        format_clipboard_image_file_name(
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_773_600)
        ),
        "clipboard-20261127T100000Z.png"
    );
}

/// An inventory of the two files `a.png` holding `first_byte_count` bytes and
/// `b.log` holding `second_byte_count` bytes, counted from a temporary folder.
fn build_two_file_inventory(
    first_byte_count: usize,
    second_byte_count: usize,
) -> TransferInventory {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let first_path = test_directory.path().join("a.png");
    let second_path = test_directory.path().join("b.log");
    std::fs::write(&first_path, vec![1; first_byte_count]).expect("a file");
    std::fs::write(&second_path, vec![1; second_byte_count]).expect("a file");
    build_transfer_inventory(
        &[first_path, second_path],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the inventory")
}

#[test]
fn a_count_whose_stop_flag_is_set_reports_the_stopped_count() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir_all(&docs_folder).expect("make the folder");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");
    let (incoming_sender, incoming_receiver) = build_incoming_channel();

    classify_pasted_paths(
        7,
        "/home/user/docs",
        &[docs_folder],
        false,
        Instant::now() + Duration::from_secs(2),
        &AtomicBool::new(true),
        &incoming_sender,
    );

    let Ok(Incoming::PasteUpload(PasteUploadEvent::Classified {
        upload_serial: 7,
        paste_class: PasteClass::Drop,
    })) = incoming_receiver.try_recv()
    else {
        panic!("the paths classify as a drop");
    };
    let Ok(Incoming::PasteUpload(PasteUploadEvent::Counted {
        upload_serial: 7,
        inventory_result: Err(TransferInventoryError::Stopped),
    })) = incoming_receiver.try_recv()
    else {
        panic!("the count stops at the set flag");
    };
}

#[test]
fn a_finish_with_a_windows_path_a_shell_expands_pastes_nothing_and_drops_the_hold() {
    let mut client = build_test_client();
    let mut test_paste_upload = TestPasteUpload::new();
    let upload_serial = test_paste_upload.install_flow(
        PasteSource::ClipboardImageAction {
            painted_input_pane_moved_by_others_count: 0,
        },
        "50%off.png",
        UploadStep::Uploading {
            upload_attempt: UploadAttempt::Running {
                attempt_started_at: Instant::now(),
                attempt_start_held_byte_count: 0,
                running_transfer_count: None,
            },
        },
        Some(build_one_file_inventory("50%off.png", 5)),
    );
    test_paste_upload.uplink.session_os_family = OsFamily::Windows;
    test_paste_upload
        .uplink
        .hold_upload_input(&mut client, build_held_keys("k"));

    test_paste_upload.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::AttemptEnded {
            upload_serial,
            link_serial: 0,
            attempt_result: Ok(vec!["C:\\up\\x\\50%off.png".to_string()]),
        },
    );

    assert_eq!(test_paste_upload.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "Nothing was pasted, and the 1 key typed after the paste was dropped. Uploaded 50%off.png, but a path holds characters a Windows shell expands. The path is `C:\\up\\x\\50%off.png`."
                .to_string()
        ]
    );
}

#[test]
fn a_mouse_event_while_the_paste_classifies_changes_nothing() {
    let pane_id = PaneId::new();
    let mouse_frame = crate::mouse::tests::build_mouse_frame(
        &[crate::mouse::tests::build_plain_mouse_pane(pane_id)],
        Some(pane_id),
    );
    let wheel_event = RuntimeEvent::MouseInput {
        client_id: build_test_client().get_client_id(),
        mouse_input: MouseInput {
            mouse_kind: MouseKind::Scroll(ScrollDirection::Up),
            position: crate::mouse::tests::get_content_cell(&mouse_frame, 0),
            modifier_flags: BindingModifierFlags::NONE,
        },
    };
    let list_wheel_actions = |test_paste_upload: &mut TestPasteUpload| {
        let mut client = build_test_client();
        let mut pending_mouse_actions = Vec::new();
        let mut cell_size_query =
            crate::terminal::CellSizeQuery::from_current_measurement(None, false, false);
        let control_flow = handle_terminal_input_event(
            &mut client,
            &mut test_paste_upload.uplink,
            &mut cell_size_query,
            Some(&mouse_frame),
            None,
            TerminalInput {
                runtime_events: vec![wheel_event.clone()],
                read_stamp: crate::tests::build_input_read_stamp(Instant::now()),
            },
            &mut Vec::new(),
            &mut pending_mouse_actions,
        );
        assert_eq!(control_flow, ControlFlow::Continue(()));
        pending_mouse_actions
    };
    let mut idle_paste_upload = TestPasteUpload::new();
    let mut classifying_paste_upload = TestPasteUpload::new();
    classifying_paste_upload.install_flow(
        build_two_path_paste_source(),
        "a.png and 1 more",
        UploadStep::Classifying {
            classify_deadline: Instant::now() + Duration::from_secs(2),
        },
        None,
    );

    assert_eq!(
        list_wheel_actions(&mut idle_paste_upload),
        vec![MouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        }]
    );
    assert_eq!(
        list_wheel_actions(&mut classifying_paste_upload),
        Vec::new()
    );
}

#[test]
fn the_time_left_reads_seconds_then_minutes_then_hours() {
    assert_eq!(format_time_left(0), "0s");
    assert_eq!(format_time_left(59), "59s");
    assert_eq!(format_time_left(60), "1m 0s");
    assert_eq!(format_time_left(3599), "59m 59s");
    assert_eq!(format_time_left(3600), "1h 0m");
    assert_eq!(format_time_left(7380), "2h 3m");
}
