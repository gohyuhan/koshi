//! Tests for clipboard read request tracking and session clipboard copies.

use super::super::tests::{
    build_counted_attempt, build_quit_chord, build_test_uplink, TestViewerWithoutLink,
};
use super::*;
use crate::attach::clipboard_copy::ClipboardCopies;
use crate::attach::{AttachmentEnding, LinkRecovery, RedialSchedule};
use crate::tests::build_test_client;
use crate::ClipboardReadAnswer;
use koshi_core::clipboard::ClipboardTargets;
use koshi_ipc::protocol::IpcRequest;

/// A host clipboard reader whose clipboard gives no text.
pub(in crate::attach) fn refuse_every_host_read(
    _read_deadline: Instant,
    _needs_exact_text: bool,
) -> ClipboardReadOutcome {
    ClipboardReadOutcome::Refused {
        refusal: ClipboardReadRefusal::ReadFailed,
    }
}

/// Requests whose read workers read no text, and the loop's channel they wake.
fn build_clipboard_read_requests() -> (ClipboardReadRequests, mpsc::Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(1);
    (
        ClipboardReadRequests::new(incoming_sender, refuse_every_host_read),
        incoming_receiver,
    )
}

fn expect_clipboard_read_answer(
    request_receiver: &mpsc::Receiver<IpcRequest>,
) -> (u64, ClipboardReadOutcome) {
    let ipc_request = request_receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("a clipboard read answer");
    match ipc_request.request_kind {
        IpcRequestKind::ClipboardReadAnswer {
            clipboard_read_request_id,
            outcome,
        } => (clipboard_read_request_id, outcome),
        other_request_kind => panic!("unexpected request kind: {other_request_kind:?}"),
    }
}

fn insert_pending_request(
    clipboard_read_requests: &mut ClipboardReadRequests,
    connection_index: u64,
    clipboard_read_request_id: u64,
    now: Instant,
    stage: ClipboardReadStage,
) {
    clipboard_read_requests.connection_index = Some(connection_index);
    clipboard_read_requests.can_receive_clipboard_reads = true;
    clipboard_read_requests.pending_by_request_id.insert(
        clipboard_read_request_id,
        PendingClipboardRead {
            connection_index,
            request_deadline: now + CLIPBOARD_READ_TOTAL_TIMEOUT,
            stage,
        },
    );
}

#[test]
fn only_utf8_copies_for_the_clipboard_are_recorded() {
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();

    clipboard_read_requests
        .record_session_clipboard_copy(&ClipboardTargets::from_target_bytes(b"c"), b"hi");
    assert_eq!(
        clipboard_read_requests.last_session_copy,
        Some(SessionCopy::from_copied_text("hi"))
    );

    clipboard_read_requests
        .record_session_clipboard_copy(&ClipboardTargets::from_target_bytes(b"p"), b"other");
    assert_eq!(
        clipboard_read_requests.last_session_copy,
        Some(SessionCopy::from_copied_text("hi"))
    );

    clipboard_read_requests
        .record_session_clipboard_copy(&ClipboardTargets::from_target_bytes(b"c"), b"\xff");
    assert_eq!(clipboard_read_requests.last_session_copy, None);

    clipboard_read_requests.record_session_clipboard_copy(
        &ClipboardTargets::from_target_bytes(b""),
        "héllo".as_bytes(),
    );
    assert_eq!(
        clipboard_read_requests.last_session_copy,
        Some(SessionCopy::from_copied_text("héllo"))
    );
}

#[test]
fn connection_change_forgets_the_last_session_clipboard_copy() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests
        .record_session_clipboard_copy(&ClipboardTargets::from_target_bytes(b"c"), b"hi");

    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, true);
    assert_eq!(
        clipboard_read_requests.last_session_copy,
        Some(SessionCopy::from_copied_text("hi"))
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, false);
    assert_eq!(
        clipboard_read_requests.last_session_copy,
        Some(SessionCopy::from_copied_text("hi"))
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 2, true);
    assert_eq!(clipboard_read_requests.last_session_copy, None);
}

#[test]
fn a_withdrawal_keeps_the_last_session_clipboard_copy_and_drop_forgets_it() {
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests
        .record_session_clipboard_copy(&ClipboardTargets::from_target_bytes(b"c"), b"hi");

    clipboard_read_requests.withdraw_unlisted_clipboard_reads(&mut client, &[]);
    assert_eq!(
        clipboard_read_requests.last_session_copy,
        Some(SessionCopy::from_copied_text("hi"))
    );
    clipboard_read_requests.drop_clipboard_reads(&mut client);
    assert_eq!(clipboard_read_requests.last_session_copy, None);
}

#[test]
fn only_the_exact_text_of_the_last_session_copy_matches() {
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    assert!(!clipboard_read_requests.is_matching_session_copy(""));

    for (copied_text, clipboard_text, is_match) in [
        ("hello", "hello", true),
        ("hello", "\u{feff}hello", false),
        ("\u{feff}hello", "\u{feff}hello", true),
        ("\u{feff}hello", "hello", false),
        ("\u{feff}\u{feff}hello", "\u{feff}hello", false),
    ] {
        clipboard_read_requests.record_session_clipboard_copy(
            &ClipboardTargets::from_target_bytes(b"c"),
            copied_text.as_bytes(),
        );
        assert_eq!(
            clipboard_read_requests.is_matching_session_copy(clipboard_text),
            is_match,
            "{clipboard_text:?} on the clipboard after the copy {copied_text:?}"
        );
    }
}

#[test]
fn a_read_is_exact_only_after_a_session_copy_that_starts_with_feff() {
    fn report_read_kind(_read_deadline: Instant, needs_exact_text: bool) -> ClipboardReadOutcome {
        let clipboard_text = if needs_exact_text { "exact" } else { "fast" };
        ClipboardReadOutcome::Text {
            clipboard_text: clipboard_text.to_owned(),
        }
    }
    for (copied_bytes, expected_read_kind) in [
        (None, "fast"),
        (Some("hello".as_bytes()), "fast"),
        (Some("a\u{feff}b".as_bytes()), "fast"),
        (Some(b"\xff".as_slice()), "fast"),
        (Some("\u{feff}hello".as_bytes()), "exact"),
    ] {
        let (incoming_sender, incoming_receiver) = mpsc::sync_channel(1);
        let mut clipboard_read_requests =
            ClipboardReadRequests::new(incoming_sender, report_read_kind);
        if let Some(copied_bytes) = copied_bytes {
            clipboard_read_requests.record_session_clipboard_copy(
                &ClipboardTargets::from_target_bytes(b"c"),
                copied_bytes,
            );
        }

        assert!(clipboard_read_requests.spawn_clipboard_read(1, 7, Instant::now()));

        let Ok(Incoming::ClipboardReadFinished { outcome, .. }) =
            incoming_receiver.recv_timeout(Duration::from_secs(10))
        else {
            panic!("the reader delivers its outcome");
        };
        assert_eq!(
            outcome,
            ClipboardReadOutcome::Text {
                clipboard_text: expected_read_kind.to_owned()
            },
            "after the copy {copied_bytes:?}"
        );
    }
}

#[test]
fn matching_session_copy_answers_without_a_question() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests
        .record_session_clipboard_copy(&ClipboardTargets::from_target_bytes(b"c"), b"hi");
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        7,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
            is_read_started: true,
        },
    );
    clipboard_read_requests.handle_clipboard_read_finished(
        &mut uplink,
        &mut client,
        1,
        7,
        ClipboardReadOutcome::Text {
            clipboard_text: "hi".to_owned(),
        },
        now,
    );
    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            7,
            ClipboardReadOutcome::Text {
                clipboard_text: "hi".to_owned()
            }
        )
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
    assert_eq!(
        client
            .get_notification_history()
            .list_merged_entries()
            .count(),
        0
    );
}

#[test]
fn differing_clipboard_asks_and_deny_answers_denied() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        8,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
            is_read_started: true,
        },
    );
    clipboard_read_requests.handle_clipboard_read_finished(
        &mut uplink,
        &mut client,
        1,
        8,
        ClipboardReadOutcome::Text {
            clipboard_text: "other".to_owned(),
        },
        now,
    );
    assert!(matches!(
        clipboard_read_requests
            .pending_by_request_id
            .get(&8)
            .map(|pending| &pending.stage),
        Some(ClipboardReadStage::WaitingAnswer { .. })
    ));
    assert_eq!(
        client
            .get_notification_history()
            .list_merged_entries()
            .count(),
        1
    );
    client
        .queued_clipboard_read_answers
        .push((8, ClipboardReadAnswer::Deny));
    clipboard_read_requests.apply_clipboard_read_answers(&mut uplink, &mut client, now);
    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            8,
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied
            }
        )
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
    assert_eq!(
        client
            .get_notification_history()
            .list_merged_entries()
            .count(),
        0
    );
}

#[test]
fn allow_reads_the_clipboard_and_answers_the_outcome() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        9,
        now,
        ClipboardReadStage::WaitingAnswer {
            question_deadline: now + CLIPBOARD_READ_STEP_TIMEOUT,
        },
    );
    client
        .queued_clipboard_read_answers
        .push((9, ClipboardReadAnswer::AllowOnce));
    clipboard_read_requests.apply_clipboard_read_answers(&mut uplink, &mut client, now);
    assert!(matches!(
        clipboard_read_requests
            .pending_by_request_id
            .get(&9)
            .map(|pending| &pending.stage),
        Some(ClipboardReadStage::ReadingAllowed)
    ));
    assert_eq!(clipboard_read_requests.active_reader_count, 1);
    clipboard_read_requests.handle_clipboard_read_finished(
        &mut uplink,
        &mut client,
        1,
        9,
        ClipboardReadOutcome::Text {
            clipboard_text: "allowed".to_owned(),
        },
        now,
    );
    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            9,
            ClipboardReadOutcome::Text {
                clipboard_text: "allowed".to_owned()
            }
        )
    );
    assert_eq!(clipboard_read_requests.active_reader_count, 0);
}

#[test]
fn stale_connection_finish_releases_the_worker_and_discards_the_old_text() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        21,
        now,
        ClipboardReadStage::ReadingAllowed,
    );
    clipboard_read_requests.active_reader_count = 1;
    clipboard_read_requests.connection_index = Some(2);
    clipboard_read_requests.pending_by_request_id.clear();

    clipboard_read_requests.handle_clipboard_read_finished(
        &mut uplink,
        &mut client,
        1,
        21,
        ClipboardReadOutcome::Text {
            clipboard_text: "old".to_owned(),
        },
        now,
    );

    assert_eq!(clipboard_read_requests.active_reader_count, 0);
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
    assert!(matches!(
        request_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn stale_connection_finish_keeps_a_new_connection_request_with_the_same_id() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        2,
        21,
        now,
        ClipboardReadStage::WaitingAnswer {
            question_deadline: now + CLIPBOARD_READ_STEP_TIMEOUT,
        },
    );
    clipboard_read_requests.active_reader_count = 2;

    clipboard_read_requests.handle_clipboard_read_finished(
        &mut uplink,
        &mut client,
        1,
        21,
        ClipboardReadOutcome::Text {
            clipboard_text: "old".to_owned(),
        },
        now,
    );

    assert_eq!(clipboard_read_requests.active_reader_count, 1);
    assert_eq!(
        clipboard_read_requests
            .pending_by_request_id
            .get(&21)
            .map(|pending| pending.connection_index),
        Some(2)
    );
    assert!(matches!(
        request_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn run_without_link_releases_a_clipboard_reader_from_the_previous_connection() {
    let mut viewer = TestViewerWithoutLink::new();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    let (incoming_sender, _copy_receiver) = mpsc::sync_channel(1);
    let mut clipboard_copies = ClipboardCopies::new(incoming_sender, None);
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        22,
        Instant::now(),
        ClipboardReadStage::ReadingAllowed,
    );
    clipboard_read_requests.active_reader_count = 1;
    clipboard_read_requests.connection_index = Some(2);
    clipboard_read_requests.pending_by_request_id.clear();
    let finished_event = Incoming::ClipboardReadFinished {
        connection_index: 1,
        clipboard_read_request_id: 22,
        outcome: ClipboardReadOutcome::Text {
            clipboard_text: "old".to_owned(),
        },
    };
    let quit_event = viewer.build_key_press_event(build_quit_chord());
    let (attempt_rejoin, _attempt_count) = build_counted_attempt();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);

    let reconnect_outcome = viewer.run_without_link_with_clipboard(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        vec![finished_event, quit_event],
        attempt_rejoin,
        &mut uplink,
        &mut Vec::new(),
        &mut clipboard_read_requests,
        &mut clipboard_copies,
    );

    assert_eq!(
        reconnect_outcome.err(),
        Some(AttachmentEnding::LeftWhileReconnecting)
    );
    assert_eq!(clipboard_read_requests.active_reader_count, 0);
    assert!(matches!(
        request_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn question_timeout_answers_timed_out_and_removes_the_question() {
    let now = Instant::now();
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        10,
        now,
        ClipboardReadStage::WaitingAnswer {
            question_deadline: now + CLIPBOARD_READ_STEP_TIMEOUT,
        },
    );
    assert!(client.post_clipboard_read_request_notification(
        PaneId::new(),
        "this machine",
        10,
        std::time::SystemTime::UNIX_EPOCH,
    ));
    clipboard_read_requests.expire_clipboard_reads(
        &mut uplink,
        &mut client,
        now + CLIPBOARD_READ_STEP_TIMEOUT,
    );
    assert_eq!(
        expect_clipboard_read_answer(&_request_receiver),
        (
            10,
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::TimedOut
            }
        )
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
    assert_eq!(
        client
            .get_notification_history()
            .list_merged_entries()
            .count(),
        0
    );
}

#[test]
fn a_clipboard_question_that_finds_no_place_is_refused_at_once() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    crate::notification_center::tests::fill_with_questions(&mut client);
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        12,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "desk".to_owned(),
            is_read_started: true,
        },
    );
    clipboard_read_requests.connection_index = Some(1);

    clipboard_read_requests.handle_clipboard_read_finished(
        &mut uplink,
        &mut client,
        1,
        12,
        ClipboardReadOutcome::Text {
            clipboard_text: "secret".to_owned(),
        },
        now,
    );

    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            12,
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::QuestionLimitReached
            }
        )
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
}

#[test]
fn revoked_permission_refuses_pending_requests_and_resync_does_too() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        11,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
            is_read_started: true,
        },
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, false);
    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            11,
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied
            }
        )
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());

    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        12,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
            is_read_started: true,
        },
    );
    clipboard_read_requests.withdraw_unlisted_clipboard_reads(
        &mut client,
        &[ViewerRequest::ClipboardRead {
            clipboard_read_request_id: 12,
        }],
    );
    assert!(clipboard_read_requests
        .pending_by_request_id
        .contains_key(&12));
    clipboard_read_requests.withdraw_unlisted_clipboard_reads(
        &mut client,
        &[ViewerRequest::ForwardStart {
            forward_start_request_id: 12,
        }],
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
    assert!(request_receiver.try_recv().is_err());
}

#[test]
fn a_read_during_a_clipboard_write_starts_once_when_the_write_ended() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        13,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
            is_read_started: false,
        },
    );
    assert_eq!(clipboard_read_requests.active_reader_count, 0);

    clipboard_read_requests.start_waiting_read(&mut uplink);
    clipboard_read_requests.start_waiting_read(&mut uplink);

    assert_eq!(clipboard_read_requests.active_reader_count, 1);
    assert!(matches!(
        clipboard_read_requests
            .pending_by_request_id
            .get(&13)
            .map(|pending| &pending.stage),
        Some(ClipboardReadStage::Comparing {
            is_read_started: true,
            ..
        })
    ));
    clipboard_read_requests.drop_clipboard_reads(&mut client);
    assert!(matches!(
        request_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn a_read_that_waits_past_its_whole_deadline_answers_timed_out() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        14,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
            is_read_started: false,
        },
    );
    assert_eq!(
        clipboard_read_requests.compute_next_wakeup(now),
        Some(CLIPBOARD_READ_TOTAL_TIMEOUT)
    );

    clipboard_read_requests.expire_clipboard_reads(
        &mut uplink,
        &mut client,
        now + CLIPBOARD_READ_TOTAL_TIMEOUT,
    );
    clipboard_read_requests.start_waiting_read(&mut uplink);

    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            14,
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::TimedOut
            }
        )
    );
    assert_eq!(clipboard_read_requests.active_reader_count, 0);
}
