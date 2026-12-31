//! Tests of the input list: what goes up again on a new link, under which
//! number and time, what is lost, the notice that names it, and the clock of
//! the session's machine.

use std::sync::mpsc;

use koshi_core::command::{CommandEnvelope, CommandSource, LockModeArgs, NewTabArgs};
use koshi_core::ids::{ClientId, PaneId};
use koshi_core::lock::LockMode;
use koshi_ipc::protocol::{IpcRequest, WireMouseAction};

use super::*;
use crate::attach::local_echo::LocalEcho;
use crate::attach::tests::{build_key_inputs_for_text, build_test_uplink};
use crate::attach::{build_held_binding, MAX_HELD_INPUT_COUNT};
use crate::tests::{build_core_fired_action, build_test_client};

/// The uptime of this machine in these tests, one hour.
const TEST_UPTIME: MachineUptime = MachineUptime::from_millis(3_600_000);

/// The uptime `age_ms` before [`TEST_UPTIME`].
fn build_uptime_before(age_ms: u64) -> Option<MachineUptime> {
    Some(MachineUptime::from_millis(
        TEST_UPTIME.get_millis() - age_ms,
    ))
}

/// The keys of `typed_text`, read in one read.
fn build_keyboard_request(typed_text: &str) -> IpcRequestKind {
    IpcRequestKind::Keyboard {
        key_inputs: build_key_inputs_for_text(typed_text),
        painted_input_pane_moved_by_others_count: 0,
    }
}

/// The keys of `typed_text`, read in one read with no link.
fn build_held_keyboard(typed_text: &str) -> HeldInput {
    HeldInput::Keyboard {
        key_inputs: build_key_inputs_for_text(typed_text),
        painted_input_pane_moved_by_others_count: 0,
    }
}

/// End the link of `uplink`: each input is held for the next one.
fn lose_link(uplink: &mut Uplink) {
    uplink.is_linked = false;
    uplink.start_offline_hold();
}

/// Apply a new link at [`TEST_UPTIME`] whose session last took
/// `last_taken_request_id`.
fn restore_link(uplink: &mut Uplink, client: &mut Client, last_taken_request_id: Option<u64>) {
    uplink.send_untaken_inputs(client, last_taken_request_id, Some(TEST_UPTIME));
    uplink.is_linked = true;
    uplink.send_offline_hold(client);
}

/// Give every input of `uplink` the time `typed_at`.
fn set_typed_times(uplink: &mut Uplink, typed_at: Option<MachineUptime>) {
    for untaken_input in &mut uplink.untaken_inputs {
        untaken_input.typed_at = typed_at;
    }
    if let Some(offline_hold) = &mut uplink.offline_hold {
        offline_hold.typed_times.fill(typed_at);
    }
}

/// The number and the kind of each request sent since the last call.
fn list_sent_requests(request_receiver: &mpsc::Receiver<IpcRequest>) -> Vec<(u64, IpcRequestKind)> {
    request_receiver
        .try_iter()
        .map(|ipc_request| (ipc_request.request_id, ipc_request.request_kind))
        .collect()
}

/// The text of every notification of `client`, newest first.
fn list_posted_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

#[test]
fn a_sent_input_stays_in_the_list_until_a_frame_says_the_session_took_it() {
    let mut client = build_test_client();
    let mut uplink = build_test_uplink(mpsc::channel().0);
    uplink.send_request(build_keyboard_request("a"));
    uplink.send_request(IpcRequestKind::Discovery);
    uplink.send_request(build_keyboard_request("b"));

    assert!(!uplink.take_input_report(&mut client, 3, 0));

    let untaken_request_ids: Vec<u64> = uplink
        .untaken_inputs
        .iter()
        .map(|untaken_input| untaken_input.client_request.request_id)
        .collect();
    assert_eq!(untaken_request_ids, vec![5]);
}

/// `a` was taken, `b` was not, and `c` was typed with no link. `b` goes up
/// under a new number with its own time, then `c`.
#[test]
fn a_new_link_gets_each_input_the_session_did_not_take_once_and_in_order() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink
        .session_clock
        .take_attach_answer(Some(MachineUptime::from_millis(100_000)), Some(TEST_UPTIME));
    uplink.send_request(build_keyboard_request("a"));
    uplink.send_request(build_keyboard_request("b"));
    lose_link(&mut uplink);
    uplink.send_held_input(&mut client, build_held_keyboard("c"));
    uplink.untaken_inputs[1].typed_at = build_uptime_before(20_000);
    uplink
        .offline_hold
        .as_mut()
        .expect("the hold is not full")
        .typed_times = vec![build_uptime_before(5_000)];
    assert_eq!(list_sent_requests(&request_receiver).len(), 2);

    restore_link(&mut uplink, &mut client, Some(3));

    assert_eq!(
        list_sent_requests(&request_receiver),
        vec![
            (5, build_keyboard_request("b")),
            (6, build_keyboard_request("c")),
        ]
    );
    let sent_times: Vec<Option<MachineUptime>> = uplink
        .untaken_inputs
        .iter()
        .map(|untaken_input| untaken_input.client_request.typed_at)
        .collect();
    assert_eq!(
        sent_times,
        vec![
            Some(MachineUptime::from_millis(80_000)),
            Some(MachineUptime::from_millis(95_000)),
        ]
    );
    assert_eq!(list_posted_texts(&client), Vec::<String>::new());
}

#[test]
fn a_second_cut_sends_only_what_the_first_new_link_did_not_deliver() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.send_request(build_keyboard_request("a"));
    uplink.send_request(build_keyboard_request("b"));
    set_typed_times(&mut uplink, build_uptime_before(10_000));
    lose_link(&mut uplink);
    restore_link(&mut uplink, &mut client, Some(2));
    assert_eq!(list_sent_requests(&request_receiver).len(), 4);
    lose_link(&mut uplink);

    restore_link(&mut uplink, &mut client, Some(5));

    assert_eq!(
        list_sent_requests(&request_receiver),
        vec![(7, build_keyboard_request("b"))]
    );
    assert_eq!(
        uplink.untaken_inputs[0].typed_at,
        build_uptime_before(10_000)
    );
}

#[test]
fn a_number_the_session_took_is_never_used_again() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    lose_link(&mut uplink);

    restore_link(&mut uplink, &mut client, Some(40));
    uplink.send_request(build_keyboard_request("a"));

    assert_eq!(
        list_sent_requests(&request_receiver),
        vec![(41, build_keyboard_request("a"))]
    );
}

#[test]
fn a_session_with_no_record_of_the_viewer_gets_nothing_and_the_viewer_says_so() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.server_label = Some("desk".to_string());
    uplink.send_request(build_keyboard_request("ab"));
    lose_link(&mut uplink);
    uplink.send_held_input(&mut client, build_held_keyboard("c"));
    set_typed_times(&mut uplink, Some(TEST_UPTIME));
    assert_eq!(list_sent_requests(&request_receiver).len(), 1);

    restore_link(&mut uplink, &mut client, None);

    assert_eq!(list_sent_requests(&request_receiver), Vec::new());
    assert_eq!(
        list_posted_texts(&client),
        vec!["3 keys did not reach desk.".to_string()]
    );
}

/// The oldest input is exactly 30 seconds old, then one millisecond older, then
/// one night old, then of an unknown age. A newer input shares its fate.
#[test]
fn the_age_of_the_oldest_input_decides_for_the_whole_list() {
    for (oldest_typed_at, is_sent) in [
        (build_uptime_before(29_000), true),
        (build_uptime_before(30_000), true),
        (build_uptime_before(30_001), false),
        (Some(MachineUptime::from_millis(0)), false),
        (None, false),
    ] {
        for is_oldest_sent_before in [true, false] {
            let mut client = build_test_client();
            let (request_sender, request_receiver) = mpsc::channel();
            let mut uplink = build_test_uplink(request_sender);
            uplink.session_name = "work".to_string();
            if is_oldest_sent_before {
                uplink.send_request(build_keyboard_request("a"));
                uplink.untaken_inputs[0].typed_at = oldest_typed_at;
            }
            lose_link(&mut uplink);
            uplink.send_held_input(&mut client, build_held_keyboard("a"));
            uplink.send_held_input(&mut client, build_held_keyboard("b"));
            uplink
                .offline_hold
                .as_mut()
                .expect("the hold is not full")
                .typed_times = if is_oldest_sent_before {
                vec![Some(TEST_UPTIME), Some(TEST_UPTIME)]
            } else {
                vec![oldest_typed_at, Some(TEST_UPTIME)]
            };
            let input_count = if is_oldest_sent_before { 3 } else { 2 };
            let _ = list_sent_requests(&request_receiver);

            restore_link(&mut uplink, &mut client, Some(0));

            let sent_requests = list_sent_requests(&request_receiver);
            if is_sent {
                assert_eq!(sent_requests.len(), input_count, "{oldest_typed_at:?}");
                assert_eq!(list_posted_texts(&client), Vec::<String>::new());
            } else {
                assert_eq!(sent_requests, Vec::new(), "{oldest_typed_at:?}");
                assert_eq!(
                    list_posted_texts(&client),
                    vec![format!("{input_count} keys did not reach work.")]
                );
            }
        }
    }
}

/// One key was sent and not taken, and `MAX_HELD_INPUT_COUNT` keys follow with
/// no link: the last one is the 1025th, and the whole list is lost.
#[test]
fn the_1025th_input_drops_the_whole_list() {
    for (typed_key_count, is_first_key_taken, expected_texts) in [
        (MAX_HELD_INPUT_COUNT - 1, false, Vec::new()),
        (
            MAX_HELD_INPUT_COUNT,
            false,
            vec!["1025 keys did not reach work.".to_string()],
        ),
        (
            MAX_HELD_INPUT_COUNT + 1,
            true,
            vec!["1025 keys did not reach work.".to_string()],
        ),
    ] {
        let mut client = build_test_client();
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        uplink.session_name = "work".to_string();
        uplink.send_request(build_keyboard_request("a"));
        lose_link(&mut uplink);
        for _ in 0..typed_key_count {
            uplink.send_held_input(&mut client, build_held_keyboard("a"));
        }
        set_typed_times(&mut uplink, Some(TEST_UPTIME));
        let _ = list_sent_requests(&request_receiver);

        restore_link(
            &mut uplink,
            &mut client,
            Some(if is_first_key_taken { 3 } else { 0 }),
        );

        let expected_sent_count = if expected_texts.is_empty() {
            typed_key_count + 1
        } else {
            0
        };
        assert_eq!(
            list_sent_requests(&request_receiver).len(),
            expected_sent_count
        );
        assert_eq!(list_posted_texts(&client), expected_texts);
    }
}

#[test]
fn a_burst_over_the_limit_that_went_up_before_the_cut_goes_up_again() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let burst_text = "a".repeat(MAX_HELD_INPUT_COUNT + 1);
    uplink.send_request(build_keyboard_request(&burst_text));
    set_typed_times(&mut uplink, Some(TEST_UPTIME));
    lose_link(&mut uplink);

    restore_link(&mut uplink, &mut client, Some(0));

    assert_eq!(
        list_sent_requests(&request_receiver),
        vec![
            (3, build_keyboard_request(&burst_text)),
            (4, build_keyboard_request(&burst_text)),
        ]
    );
}

#[test]
fn a_mouse_round_does_not_count_toward_the_limit_or_in_the_notice() {
    let mut client = build_test_client();
    let mut uplink = build_test_uplink(mpsc::channel().0);
    let mouse_round = IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
        pane_id: PaneId::new(),
        is_scrolling_up: true,
        scroll_line_count: 3,
    }]);
    assert_eq!(count_request_inputs(&mouse_round), 0);
    uplink.send_request(mouse_round);
    lose_link(&mut uplink);

    restore_link(&mut uplink, &mut client, None);

    assert_eq!(uplink.untaken_inputs.len(), 0);
    assert_eq!(list_posted_texts(&client), Vec::<String>::new());
    assert!(!uplink.line_check.is_on);
}

/// The session refused an input on a link that never ended, as after a laptop
/// slept with its lid closed.
#[test]
fn a_refusal_drops_what_the_session_did_not_take_and_answers_it_once() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.server_label = Some("desk".to_string());
    uplink.send_request(build_keyboard_request("a"));
    uplink.send_request(build_keyboard_request("bc"));
    client.set_pending_lock_command_id(Some(CommandId::new()));
    let _ = list_sent_requests(&request_receiver);

    assert!(uplink.take_input_report(&mut client, 3, 1));
    assert!(!uplink.take_input_report(&mut client, 3, 1));

    assert_eq!(
        list_sent_requests(&request_receiver),
        vec![(
            5,
            IpcRequestKind::AcceptInputAfterRefusal {
                input_refusal_count: 1
            }
        )]
    );
    assert_eq!(uplink.untaken_inputs.len(), 0);
    assert_eq!(client.get_pending_lock_command_id(), None);
    assert_eq!(
        list_posted_texts(&client),
        vec!["2 keys did not reach desk.".to_string()]
    );
    assert!(uplink.line_check.is_on);
}

/// A lock command that goes up again keeps the viewer waiting for it. One that
/// the session took, or that is lost, does not.
#[test]
fn the_viewer_waits_only_for_a_lock_command_that_goes_up_again() {
    for (last_taken_request_id, is_waiting) in [(Some(0), true), (Some(3), false), (None, false)] {
        let mut client = build_test_client();
        let mut uplink = build_test_uplink(mpsc::channel().0);
        let lock_command_id = CommandId::new();
        client.apply_lock_command(lock_command_id, LockMode::Locked);
        uplink.send_request(IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(CommandEnvelope::from_parts(
                lock_command_id,
                CommandSource::from_key_binding(client.get_client_id()),
                Command::SetLockMode(LockModeArgs {
                    is_locked: true,
                    client_id: None,
                }),
            )),
            fired_action: Some(build_core_fired_action("lock")),
        });
        set_typed_times(&mut uplink, Some(TEST_UPTIME));
        lose_link(&mut uplink);

        restore_link(&mut uplink, &mut client, last_taken_request_id);

        assert_eq!(
            client.get_pending_lock_command_id(),
            is_waiting.then_some(lock_command_id),
            "{last_taken_request_id:?}"
        );
    }
}

#[test]
fn a_lost_held_lock_binding_puts_back_the_lock_mode_from_before_it() {
    let mut client = build_test_client();
    let mut uplink = build_test_uplink(mpsc::channel().0);
    lose_link(&mut uplink);
    let held_lock = build_held_binding(
        &mut client,
        DispatchPlan::Command(Box::new(Command::SetLockMode(LockModeArgs {
            is_locked: true,
            client_id: None,
        }))),
        build_core_fired_action("lock"),
    );
    uplink.send_held_input(&mut client, held_lock);
    assert_eq!(client.get_lock_mode(), LockMode::Locked);
    set_typed_times(&mut uplink, None);

    restore_link(&mut uplink, &mut client, Some(0));

    assert_eq!(client.get_lock_mode(), LockMode::Normal);
    assert_eq!(client.get_pending_lock_command_id(), None);
}

/// A lost binding that writes nothing to a pane is a lost key, and leaves the
/// line at the prompt whole.
#[test]
fn a_lost_binding_counts_as_a_key_and_starts_no_check_of_the_line() {
    let mut client = build_test_client();
    let mut uplink = build_test_uplink(mpsc::channel().0);
    uplink.session_name = "work".to_string();
    lose_link(&mut uplink);
    uplink.send_held_input(
        &mut client,
        HeldInput::FiredBinding {
            dispatch_plan: DispatchPlan::Command(Box::new(Command::NewTab(NewTabArgs::default()))),
            fired_action: build_core_fired_action("new-tab"),
        },
    );
    set_typed_times(&mut uplink, None);

    restore_link(&mut uplink, &mut client, Some(0));

    assert_eq!(
        list_posted_texts(&client),
        vec!["1 key did not reach work.".to_string()]
    );
    assert!(!uplink.line_check.is_on);
}

#[test]
fn the_notice_counts_key_presses_and_pastes() {
    let mut key_release = build_key_inputs_for_text("a");
    key_release[0].key_event_kind = KeyEventKind::Release;
    let mut lost_input = LostInput::default();
    assert_eq!(lost_input.format_counts(), None);
    lost_input.add_request(&IpcRequestKind::Keyboard {
        key_inputs: key_release,
        painted_input_pane_moved_by_others_count: 0,
    });
    assert_eq!(lost_input.format_counts(), None);
    lost_input.add_held_input(&HeldInput::Paste {
        pasted_text: "pasted".to_string(),
        painted_input_pane_moved_by_others_count: 0,
    });
    assert_eq!(lost_input.format_counts().as_deref(), Some("1 paste"));
    lost_input.add_request(&build_keyboard_request("a"));
    assert_eq!(
        lost_input.format_counts().as_deref(),
        Some("1 key and 1 paste")
    );
    lost_input.add_request(&IpcRequestKind::Paste {
        pasted_text: "pasted".to_string(),
        painted_input_pane_moved_by_others_count: 0,
        input_sequence: None,
    });
    lost_input.add_held_input(&build_held_keyboard("bc"));
    assert_eq!(
        lost_input.format_counts().as_deref(),
        Some("3 keys and 2 pastes")
    );
}

/// Input that goes up again carries the numbers of the new link's local echo.
#[test]
fn input_that_goes_up_again_is_numbered_for_the_new_link() {
    let mut client = build_test_client();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    uplink.local_echo = LocalEcho::new(true, koshi_config::types::LocalEchoMode::Always);
    uplink.send_request(build_keyboard_request("a"));
    uplink.send_request(build_keyboard_request("b"));
    set_typed_times(&mut uplink, Some(TEST_UPTIME));
    let first_link_requests = list_sent_requests(&request_receiver);
    lose_link(&mut uplink);
    uplink.local_echo.reset_connection();

    restore_link(&mut uplink, &mut client, Some(3));

    let second_link_requests = list_sent_requests(&request_receiver);
    let [(5, IpcRequestKind::Keyboard { key_inputs, .. })] = second_link_requests.as_slice() else {
        panic!("the key goes up again");
    };
    let [(
        _,
        IpcRequestKind::Keyboard {
            key_inputs: first_key_inputs,
            ..
        },
    ), _] = first_link_requests.as_slice()
    else {
        panic!("two keys went up");
    };
    assert_eq!(
        key_inputs[0].input_sequence,
        first_key_inputs[0].input_sequence
    );
}

#[test]
fn the_session_clock_follows_the_attach_answer_and_each_fast_round_trip() {
    let read_at = |uptime_ms| Some(MachineUptime::from_millis(uptime_ms));
    let mut session_clock = SessionClock::default();
    assert_eq!(session_clock.find_session_uptime(read_at(5_000)), None);

    session_clock.take_attach_answer(read_at(9_000), read_at(5_000));
    assert_eq!(
        session_clock.find_session_uptime(read_at(7_000)),
        read_at(11_000)
    );
    assert_eq!(
        session_clock.find_session_uptime(read_at(4_000)),
        read_at(8_000)
    );
    assert_eq!(session_clock.find_session_uptime(None), None);

    session_clock.note_round_trip_request(8, read_at(6_000));
    session_clock.take_round_trip_answer(7, read_at(1), read_at(6_100));
    assert_eq!(
        session_clock.find_session_uptime(read_at(7_000)),
        read_at(11_000)
    );
    session_clock.take_round_trip_answer(8, read_at(20_000), read_at(7_000));
    assert_eq!(
        session_clock.find_session_uptime(read_at(7_000)),
        read_at(20_000)
    );

    session_clock.note_round_trip_request(9, read_at(8_000));
    session_clock.take_round_trip_answer(9, read_at(1), read_at(9_001));
    assert_eq!(
        session_clock.find_session_uptime(read_at(7_000)),
        read_at(20_000)
    );

    session_clock.take_attach_answer(read_at(1), read_at(9_500));
    assert_eq!(
        session_clock.find_session_uptime(read_at(7_000)),
        read_at(20_000)
    );
}

/// A session with no uptime in its answers gives no time, and an input goes up
/// with none.
#[test]
fn an_input_names_no_time_while_the_session_clock_is_unknown() {
    let mut uplink = build_test_uplink(mpsc::channel().0);

    uplink.send_request(build_keyboard_request("a"));

    assert_eq!(uplink.untaken_inputs[0].client_request.typed_at, None);
    assert!(uplink.untaken_inputs[0].typed_at.is_some());
}

#[test]
fn a_command_from_another_source_than_a_key_is_no_lost_key() {
    let mut lost_input = LostInput::default();
    lost_input.add_request(&IpcRequestKind::SubmitCommand {
        command_envelope: Box::new(CommandEnvelope::from_parts(
            CommandId::new(),
            CommandSource::from_mouse(ClientId::new()),
            Command::NewTab(NewTabArgs::default()),
        )),
        fired_action: None,
    });
    assert_eq!(lost_input, LostInput::default());
}
