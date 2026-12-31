//! Tests for the pane downloads of one attachment: the question entry, each
//! answer, a withdrawn offer, a resync, each end of an attempt, the give-up
//! moment, and a link that comes back as the same client or a new one.

use super::*;

use std::io::Read;
use std::path::PathBuf;

use koshi_core::ids::SessionId;
use koshi_ipc::protocol::IpcRequest;

use crate::attach::build_incoming_channel;
use crate::attach::tests::{build_attempt_socket, build_test_server_handle, build_test_uplink};
use crate::notification_center::tests::list_test_download_offer_ids;
use crate::tests::build_test_client;

/// The id bytes of the offer every test here takes.
const TEST_DOWNLOAD_ID_BYTES: [u8; 32] = [7; 32];

/// The id of the offer every test here takes.
fn test_download_id() -> TransferId {
    TransferId::from_bytes(TEST_DOWNLOAD_ID_BYTES)
}

/// A test uplink whose session is named `desk`, the requests it sends, and
/// the worker events.
struct TestPaneDownload {
    /// The uplink.
    uplink: Uplink,
    /// Every request the uplink sent.
    request_receiver: mpsc::Receiver<IpcRequest>,
    /// Every event a worker reported.
    _incoming_receiver: mpsc::Receiver<Incoming>,
}

impl TestPaneDownload {
    /// The uplink of a session on the server `host:7654` with
    /// `is_remote`, else of a session on this machine. It holds no
    /// transfer ticket.
    fn new(is_remote: bool) -> Self {
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        uplink.session_name = "work".to_string();
        uplink.server_label = is_remote.then(|| "desk".to_string());
        uplink.pane_download = PaneDownload::from_remote_session(
            is_remote.then(|| RemoteSession {
                saved_server_handle: build_test_server_handle("host:7654"),
                session_id: SessionId::new(),
            }),
            incoming_sender,
        );
        TestPaneDownload {
            uplink,
            request_receiver,
            _incoming_receiver: incoming_receiver,
        }
    }

    /// Every request kind the uplink sent since the last call, oldest first.
    fn take_sent_request_kinds(&self) -> Vec<IpcRequestKind> {
        self.request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect()
    }

    /// Hold the test offer as an offer a worker receives.
    fn hold_receiving_offer(&mut self) {
        self.uplink.pane_download.offered_download_by_id.insert(
            test_download_id(),
            OfferedDownload {
                download_subject: "report.pdf".to_string(),
                total_byte_count: 2_400_000,
                download_step: DownloadStep::Receiving,
                transfer_stop: Arc::default(),
            },
        );
    }

    /// Whether the uplink holds the test offer.
    fn is_offer_held(&self) -> bool {
        self.uplink
            .pane_download
            .offered_download_by_id
            .contains_key(&test_download_id())
    }
}

/// A test client that saves to `/home/user/Downloads`, and asks before a
/// download with `should_ask_before_download`.
fn build_download_client(should_ask_before_download: bool) -> Client {
    let mut client = build_test_client();
    client.client_config.file_transfer.download_directory =
        Some(PathBuf::from("/home/user/Downloads"));
    client
        .client_config
        .file_transfer
        .should_ask_before_download = should_ask_before_download;
    client
}

/// An offer of `top_level_entry_count` top-level entries named first
/// `report.pdf`, of 2.4 MB.
fn build_offer_summary(top_level_entry_count: u32) -> DownloadOfferSummary {
    DownloadOfferSummary {
        first_entry_name: "report.pdf".to_string(),
        top_level_entry_count,
        total_byte_count: 2_400_000,
    }
}

/// The text of every entry `client` holds, oldest first.
fn list_notice_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

/// The end of an attempt of the test offer into
/// `/home/user/Downloads`.
fn build_ended_attempt(
    attempt_result: Result<Vec<String>, DownloadAttemptError>,
) -> EndedDownloadAttempt {
    EndedDownloadAttempt {
        download_id: test_download_id(),
        link_serial: 0,
        download_receiving: Box::new(DownloadReceiving::for_offered_download(
            Some(PathBuf::from("/home/user/Downloads")),
            test_download_id(),
        )),
        attempt_result,
    }
}

/// The `DeclineDownload` of the test offer that carries
/// `receive_failure`.
fn build_decline_request_kind(receive_failure: Option<TransferFailure>) -> IpcRequestKind {
    IpcRequestKind::DeclineDownload {
        download_id: test_download_id(),
        receive_failure,
    }
}

/// The failure of a download whose server handed the attach no ticket.
fn build_no_ticket_failure() -> TransferFailure {
    TransferFailure::ReceiverStopped {
        error_detail: "the server handed this attach no transfer ticket".to_string(),
    }
}

/// Select the entry that asks about the test offer in the open
/// center of `client`.
fn select_offer_entry(client: &mut Client) {
    client.notification_history.open_notification_center(true);
    let offer_notification_id = client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.notification_id)
        .find(|notification_id| {
            client
                .get_notification_history()
                .find_entry_download_id(*notification_id)
                == Some(test_download_id())
        })
        .expect("the offer's entry is held");
    client
        .notification_history
        .select_entry(offer_notification_id);
}

#[test]
fn an_offer_with_ask_before_download_posts_its_question_entry() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);

    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );

    assert_eq!(
        list_notice_texts(&client),
        vec!["desk sends report.pdf (2.4 MB) to /home/user/Downloads.".to_string()]
    );
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![test_download_id()]
    );
    assert_eq!(test_pane_download.take_sent_request_kinds(), Vec::new());
}

#[test]
fn an_offer_of_three_entries_names_the_first_and_counts_the_rest() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);

    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(3),
    );

    assert_eq!(
        list_notice_texts(&client),
        vec!["desk sends report.pdf and 2 more (2.4 MB) to /home/user/Downloads.".to_string()]
    );
}

#[test]
fn an_offer_held_already_posts_nothing_more() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);

    for _ in 0..2 {
        test_pane_download.uplink.take_download_offer(
            &mut client,
            test_download_id(),
            &build_offer_summary(1),
        );
    }

    assert_eq!(list_notice_texts(&client).len(), 1);
}

#[test]
fn an_offer_to_a_viewer_of_a_session_on_its_own_machine_is_declined() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(false);

    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );

    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(
            TransferFailure::ReceiverStopped {
                error_detail: "this terminal views a session on its own machine".to_string(),
            }
        ))]
    );
    assert_eq!(list_notice_texts(&client), Vec::<String>::new());
    assert!(!test_pane_download.is_offer_held());
}

#[test]
fn a_decline_answer_sends_a_decline_with_no_failure_and_ends_the_offer() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );
    select_offer_entry(&mut client);

    client.answer_selected_download(DownloadAnswer::Deny, None);
    test_pane_download
        .uplink
        .apply_download_answers(&mut client);

    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(None)]
    );
    assert_eq!(list_notice_texts(&client), Vec::<String>::new());
    assert!(!test_pane_download.is_offer_held());
}

#[test]
fn a_save_answer_with_no_transfer_ticket_fails_and_declines_with_the_reason() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );
    select_offer_entry(&mut client);

    let mouse_frame = crate::notification_center::tests::paint_center_frame(&mut client);
    client.answer_selected_download(DownloadAnswer::Save, Some(&mouse_frame));
    test_pane_download
        .uplink
        .apply_download_answers(&mut client);

    assert_eq!(
        list_notice_texts(&client),
        vec![
            "report.pdf was not saved: the receiving terminal stopped: the server handed this attach no transfer ticket."
                .to_string()
        ]
    );
    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(build_no_ticket_failure()))]
    );
    assert!(!test_pane_download.is_offer_held());
}

#[test]
fn an_answer_to_an_offer_that_does_not_ask_changes_nothing() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();
    client
        .queued_download_answers
        .push((test_download_id(), DownloadAnswer::Deny));

    test_pane_download
        .uplink
        .apply_download_answers(&mut client);

    assert_eq!(test_pane_download.take_sent_request_kinds(), Vec::new());
    assert!(test_pane_download.is_offer_held());
}

#[test]
fn ask_before_download_false_starts_the_save_with_no_question() {
    let mut client = build_download_client(false);
    let mut test_pane_download = TestPaneDownload::new(true);

    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );

    assert_eq!(
        list_notice_texts(&client),
        vec![
            "report.pdf was not saved: the receiving terminal stopped: the server handed this attach no transfer ticket."
                .to_string()
        ]
    );
    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(build_no_ticket_failure()))]
    );
}

#[test]
fn a_withdrawn_asking_offer_loses_its_entry_and_says_the_sender_stopped() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );

    test_pane_download
        .uplink
        .withdraw_download_offer(&mut client, test_download_id());

    assert_eq!(
        list_notice_texts(&client),
        vec!["desk stopped sending report.pdf.".to_string()]
    );
    assert!(!test_pane_download.is_offer_held());
    assert_eq!(test_pane_download.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_resync_ends_offers_it_does_not_name_and_takes_offers_it_names() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );
    let named_download_id = TransferId::from_bytes([9; 32]);

    test_pane_download.uplink.reconcile_download_offers(
        &mut client,
        &[HeldDownloadOffer {
            download_id: named_download_id,
            offer_summary: DownloadOfferSummary {
                first_entry_name: "photos".to_string(),
                top_level_entry_count: 1,
                total_byte_count: 1_500,
            },
        }],
    );

    assert_eq!(
        list_notice_texts(&client),
        vec![
            "desk stopped sending report.pdf.".to_string(),
            "desk sends photos (1.5 kB) to /home/user/Downloads.".to_string(),
        ]
    );
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![named_download_id]
    );
}

#[test]
fn a_resync_keeps_an_offer_that_a_worker_receives() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();

    test_pane_download
        .uplink
        .reconcile_download_offers(&mut client, &[]);

    assert!(test_pane_download.is_offer_held());
    assert_eq!(list_notice_texts(&client), Vec::<String>::new());
}

#[test]
fn a_saved_attempt_posts_the_saved_names_and_the_download_folder() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Ok(vec!["report (1).pdf".to_string()])),
    );

    assert_eq!(
        list_notice_texts(&client),
        vec!["Saved report (1).pdf (2.4 MB) to `/home/user/Downloads`.".to_string()]
    );
    assert!(!test_pane_download.is_offer_held());
    assert_eq!(test_pane_download.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_failed_attempt_posts_the_failure_and_declines_with_it() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Err(DownloadAttemptError::Failed {
            transfer_failure: TransferFailure::HashMismatch { entry_index: 0 },
        })),
    );

    assert_eq!(
        list_notice_texts(&client),
        vec!["report.pdf was not saved: entry 0 arrived damaged twice.".to_string()]
    );
    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(
            TransferFailure::HashMismatch { entry_index: 0 }
        ))]
    );
}

#[test]
fn a_lost_connection_that_moved_bytes_starts_the_next_attempt_at_once() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Err(DownloadAttemptError::ConnectionLost {
            error_detail: "the connection to The session ended.".to_string(),
            has_moved_bytes: true,
        })),
    );

    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(build_no_ticket_failure()))]
    );
}

#[test]
fn a_lost_connection_of_an_attempt_from_before_a_rejoin_starts_the_next_attempt_at_once() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();
    test_pane_download.uplink.note_link_lost(&mut client);
    test_pane_download
        .uplink
        .note_link_restored(&mut client, None);
    assert_eq!(test_pane_download.take_sent_request_kinds(), Vec::new());

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Err(DownloadAttemptError::ConnectionLost {
            error_detail: "the connection to The session ended.".to_string(),
            has_moved_bytes: false,
        })),
    );

    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(build_no_ticket_failure()))]
    );
}

#[test]
fn a_lost_connection_that_moved_no_bytes_fails_once_the_link_timeout_passes() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();
    let ended_at = Instant::now();

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Err(DownloadAttemptError::ConnectionLost {
            error_detail: "the connection to The session ended.".to_string(),
            has_moved_bytes: false,
        })),
    );
    let next_wakeup = test_pane_download
        .uplink
        .pane_download
        .compute_next_wakeup(ended_at)
        .expect("a give-up moment is set");
    test_pane_download
        .uplink
        .expire_download_timers(&mut client, ended_at + Duration::from_secs(29));
    let sent_before_timeout = test_pane_download.take_sent_request_kinds();
    test_pane_download
        .uplink
        .expire_download_timers(&mut client, ended_at + Duration::from_secs(31));

    assert!(next_wakeup >= Duration::from_secs(30));
    assert!(next_wakeup < Duration::from_secs(31));
    assert_eq!(sent_before_timeout, Vec::new());
    assert_eq!(
        list_notice_texts(&client),
        vec![
            "report.pdf was not saved: the receiving terminal stopped: the connection to The session ended.."
                .to_string()
        ]
    );
    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(
            TransferFailure::ReceiverStopped {
                error_detail: "the connection to The session ended.".to_string(),
            }
        ))]
    );
}

#[test]
fn a_lost_link_clears_the_give_up_moment() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();
    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Err(DownloadAttemptError::ConnectionLost {
            error_detail: "the connection to The session ended.".to_string(),
            has_moved_bytes: false,
        })),
    );

    test_pane_download.uplink.note_link_lost(&mut client);

    assert_eq!(
        test_pane_download
            .uplink
            .pane_download
            .compute_next_wakeup(Instant::now()),
        None
    );
}

#[test]
fn a_failure_with_no_link_holds_its_decline_until_the_link_comes_back() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();
    test_pane_download.uplink.note_link_lost(&mut client);

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Err(DownloadAttemptError::Failed {
            transfer_failure: TransferFailure::HashMismatch { entry_index: 0 },
        })),
    );
    let sent_with_no_link = test_pane_download.take_sent_request_kinds();
    test_pane_download
        .uplink
        .note_link_restored(&mut client, None);

    assert_eq!(sent_with_no_link, Vec::new());
    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(
            TransferFailure::HashMismatch { entry_index: 0 }
        ))]
    );
    assert!(!test_pane_download.is_offer_held());
}

#[test]
fn a_link_that_comes_back_keeps_an_asking_offer_and_its_entry() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );
    test_pane_download.uplink.note_link_lost(&mut client);

    test_pane_download
        .uplink
        .note_link_restored(&mut client, None);

    assert!(test_pane_download.is_offer_held());
    assert_eq!(
        list_test_download_offer_ids(&client),
        vec![test_download_id()]
    );
}

#[test]
fn the_end_of_an_attempt_for_an_offer_no_longer_held_posts_and_sends_nothing() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);

    test_pane_download.uplink.handle_ended_download_attempt(
        &mut client,
        build_ended_attempt(Ok(vec!["report.pdf".to_string()])),
    );

    assert_eq!(list_notice_texts(&client), Vec::<String>::new());
    assert_eq!(test_pane_download.take_sent_request_kinds(), Vec::new());
}

#[test]
fn an_offer_that_arrives_while_255_questions_wait_is_declined_and_asks_nothing() {
    let mut client = build_download_client(true);
    let mut test_pane_download = TestPaneDownload::new(true);
    crate::notification_center::tests::fill_with_questions(&mut client);

    test_pane_download.uplink.take_download_offer(
        &mut client,
        test_download_id(),
        &build_offer_summary(1),
    );

    assert_eq!(
        test_pane_download.take_sent_request_kinds(),
        vec![build_decline_request_kind(Some(
            TransferFailure::ReceiverStopped {
                error_detail: "255 questions wait in this terminal".to_string(),
            }
        ))]
    );
    assert!(!test_pane_download.is_offer_held());
    assert_eq!(
        crate::notification_center::tests::list_test_download_offer_ids(&client),
        (0..=254)
            .map(|download_id_byte| TransferId::from_bytes([download_id_byte; 32]))
            .collect::<Vec<_>>()
    );
}

#[test]
fn format_download_subject_counts_the_entries_after_the_first() {
    assert_eq!(format_download_subject("report.pdf", 1), "report.pdf");
    assert_eq!(
        format_download_subject("report.pdf", 2),
        "report.pdf and 1 more"
    );
}

#[test]
fn the_download_question_names_the_folder_in_full_or_the_setting_when_none_is_known() {
    assert_eq!(
        format_download_question_text(
            "desk",
            "report.pdf",
            1500,
            Some(Path::new("/home/user/Downloads"))
        ),
        "desk sends report.pdf (1.5 kB) to /home/user/Downloads."
    );
    assert_eq!(
        format_download_question_text("desk", "report.pdf", 1500, None),
        "desk sends report.pdf (1.5 kB). No download folder is known. Set download-folder in koshi.kdl."
    );
}

#[test]
fn a_silent_link_ends_the_connection_of_a_running_download() {
    let mut test_pane_download = TestPaneDownload::new(true);
    test_pane_download.hold_receiving_offer();
    let (attempt_socket, mut peer_socket) = build_attempt_socket();
    test_pane_download
        .uplink
        .pane_download
        .offered_download_by_id
        .get(&test_download_id())
        .expect("the offer is held")
        .transfer_stop
        .register_attempt_socket(attempt_socket.try_clone().expect("clone the socket"));

    test_pane_download.uplink.end_silent_connections();

    assert_eq!(
        peer_socket
            .read(&mut [0; 1])
            .expect("the peer reads the end"),
        0
    );
    assert!(test_pane_download.is_offer_held());
}
