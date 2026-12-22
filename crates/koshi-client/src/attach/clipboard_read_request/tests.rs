//! Tests for clipboard read request tracking and session clipboard copies.

use super::super::tests::{
    build_counted_attempt, build_quit_chord, build_test_uplink, TestViewerWithoutLink,
};
use super::*;
use crate::attach::{AttachmentEnding, LinkRecovery, RedialSchedule};
use crate::tests::build_test_client;
use crate::ClipboardReadAnswer;
use koshi_ipc::protocol::IpcRequest;

fn build_clipboard_read_requests() -> (ClipboardReadRequests, mpsc::Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(1);
    (
        ClipboardReadRequests::new(incoming_sender),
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
fn osc52_copies_record_only_clipboard_text_and_queries_keep_it() {
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();

    record_osc52_clipboard_copies(b"\x1b]52;c;aGk=\x1b\\", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );

    record_osc52_clipboard_copies(b"\x1b]52;c;?\x1b\\", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );

    record_osc52_clipboard_copies(b"\x1b]52;p;aGk=\x07", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );

    record_osc52_clipboard_copies(b"\x1b]52;c;@@@\x1b\\", &mut clipboard_read_requests);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);

    record_osc52_clipboard_copies(b"\x1b]52;;/w==\x1b\\", &mut clipboard_read_requests);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);

    record_osc52_clipboard_copies(b"\x1b]52;;aGk=\x1b\\", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
}

#[test]
fn connection_change_forgets_the_last_session_clipboard_copy() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests.record_session_clipboard_copy(Some("hi"));

    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, true);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, false);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 2, true);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);
}

#[test]
fn reset_keeps_the_last_session_clipboard_copy_and_drop_forgets_it() {
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests.record_session_clipboard_copy(Some("hi"));

    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    clipboard_read_requests.reset_clipboard_reads(&mut uplink, &mut client);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
    clipboard_read_requests.drop_clipboard_reads(&mut client);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);
}

#[test]
fn matching_session_copy_answers_without_a_question() {
    let now = Instant::now();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests.record_session_clipboard_copy(Some("hi"));
    insert_pending_request(
        &mut clipboard_read_requests,
        1,
        7,
        now,
        ClipboardReadStage::Comparing {
            pane_id: PaneId::new(),
            server_reference: "this machine".to_owned(),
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

    let reconnect_outcome = viewer.run_without_link_on_uplink_with_clipboard_reads(
        LinkRecovery::Redial(RedialSchedule::from_link_drop_at(Instant::now())),
        vec![finished_event, quit_event],
        attempt_rejoin,
        &mut uplink,
        &mut clipboard_read_requests,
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
    client.post_clipboard_read_request_notification(
        PaneId::new(),
        "this machine",
        10,
        std::time::SystemTime::UNIX_EPOCH,
    );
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
        },
    );
    clipboard_read_requests.reset_clipboard_reads(&mut uplink, &mut client);
    assert_eq!(
        expect_clipboard_read_answer(&request_receiver),
        (
            12,
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied
            }
        )
    );
    assert!(clipboard_read_requests.pending_by_request_id.is_empty());
}
