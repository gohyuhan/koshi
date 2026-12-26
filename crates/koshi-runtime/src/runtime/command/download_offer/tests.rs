//! Tests for the pane download offers the dispatcher keeps: the receiving
//! terminal rule, each way an offer ends, the transfer connection's open, the
//! offers a restart carries, and the offers of a terminal whose link dropped.

use super::*;

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, SystemTime};

use koshi_core::event::Event;
use koshi_core::geometry::Size;
use koshi_core::ids::SessionId;
use koshi_renderer::snapshot::Delivery;
use koshi_session::client::Client;

use crate::runtime::bus::tests::build_test_placement_event;
use crate::runtime::bus::SUBSCRIBER_QUEUE_CAPACITY;
use crate::runtime::command::tests::{
    attach_client_record, build_runtime_with_fake, create_session_with_attached_client,
    get_only_session_slot,
};
use crate::runtime::delivery_queue::DeliveryReceiver;
use crate::runtime::event::RuntimeEvent;
use crate::transfer_inventory::build_held_bytes_inventory;

/// A terminal on another machine whose grant reaches the whole machine.
const WHOLE_MACHINE_REMOTE: ClientOrigin = ClientOrigin::Remote {
    has_whole_machine_grant: true,
};

/// A terminal on another machine whose token reaches one session.
const ONE_SESSION_REMOTE: ClientOrigin = ClientOrigin::Remote {
    has_whole_machine_grant: false,
};

/// A terminal of another account of this machine.
const OTHER_ACCOUNT_LOCAL: ClientOrigin = ClientOrigin::Local {
    is_same_user: false,
};

/// A runtime holding one session with one pane and one attached terminal of
/// the account that runs the session, which reads its queue. Returns the
/// runtime, that terminal's id, and the pane's id.
fn build_runtime_with_host_client() -> (Server, ClientId, PaneId) {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let host_client_id = create_session_with_attached_client(
        &mut runtime,
        SessionId::new(),
        Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let (_, _, pane_id) = get_only_session_slot(&runtime);
    (runtime, host_client_id, pane_id)
}

/// Attach a terminal of `client_origin` labelled `client_label` to the
/// session of `reference_client_id`, subscribed and before its attach answer.
/// A terminal on another machine gets the test grant ([`build_test_grant`])
/// and no transfer ticket. Returns its id and its queue.
fn attach_test_client_before_its_answer(
    runtime: &mut Server,
    reference_client_id: ClientId,
    client_origin: ClientOrigin,
    client_label: &str,
) -> (ClientId, DeliveryReceiver) {
    let client_id = ClientId::new();
    let session = runtime
        .get_session_for_client_mut(reference_client_id)
        .expect("the reference client is in a session");
    let tab_id = session
        .clients
        .get_client_by_id(reference_client_id)
        .expect("the reference client is attached")
        .get_active_tab_id();
    let client = Client::from_attachment(
        client_id,
        session.session_id,
        SystemTime::UNIX_EPOCH,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        tab_id,
        client_origin,
        client_label.to_string(),
        1,
    );
    attach_client_record(session, client);
    if let ClientOrigin::Remote { .. } = client_origin {
        runtime.file_remote_attachment(
            client_id,
            RemoteAttachment {
                transfer_ticket: None,
                remote_grant: build_test_grant(),
            },
        );
    }
    let (delivery_receiver, _) = runtime.subscribe(client_id, 60, None);
    (client_id, delivery_receiver)
}

/// [`attach_test_client_before_its_answer`], past its attach answer.
fn attach_test_client(
    runtime: &mut Server,
    reference_client_id: ClientId,
    client_origin: ClientOrigin,
    client_label: &str,
) -> (ClientId, DeliveryReceiver) {
    let (client_id, delivery_receiver) = attach_test_client_before_its_answer(
        runtime,
        reference_client_id,
        client_origin,
        client_label,
    );
    runtime.handle_attach_answer_received(client_id);
    (client_id, delivery_receiver)
}

/// The `koshi download` side of one offer: its updates and its answer.
struct OfferCaller {
    /// The updates the offer sends.
    update_receiver: Receiver<DownloadOfferUpdate>,
    /// The held byte count the offer's connection has not written yet.
    pending_progress: PendingOfferProgress,
    /// The answer to the offer.
    response_receiver: Receiver<IpcResult>,
}

impl OfferCaller {
    /// The one answer the offer got.
    fn take_answer(&self) -> IpcResult {
        self.response_receiver
            .try_recv()
            .expect("the offer is answered")
    }
}

/// The summary of the one-file offer [`offer_report`] makes.
fn build_report_summary() -> DownloadOfferSummary {
    DownloadOfferSummary {
        first_entry_name: "report.pdf".to_string(),
        top_level_entry_count: 1,
        total_byte_count: 6,
    }
}

/// The download id whose 32 bytes are all `id_byte`.
fn build_download_id(id_byte: u8) -> TransferId {
    TransferId::from_bytes([id_byte; 32])
}

/// Offer `report.pdf` (6 bytes) from `pane_id` under `download_id` and
/// `offer_binding_id`, to `receiving_client_id` or to the terminal the
/// session picks.
fn offer_report(
    runtime: &mut Server,
    download_id: TransferId,
    pane_id: PaneId,
    receiving_client_id: Option<ClientId>,
    offer_binding_id: u64,
) -> OfferCaller {
    let (update_sender, update_receiver) = mpsc::channel();
    let (response_sender, response_receiver) = mpsc::channel();
    let pending_progress = PendingOfferProgress::default();
    runtime.offer_download(DownloadOfferRequest {
        download_id,
        pane_id,
        source_paths: vec!["/home/user/report.pdf".to_string()],
        receiving_client_id,
        transfer_inventory: Arc::new(
            build_held_bytes_inventory("report.pdf", b"report".to_vec()).expect("an inventory"),
        ),
        offer_summary: build_report_summary(),
        offer_binding_id,
        update_sender,
        pending_progress: pending_progress.clone(),
        response_sender,
    });
    OfferCaller {
        update_receiver,
        pending_progress,
        response_receiver,
    }
}

/// The `DownloadOffered` answer naming `client_label`, for the offer of 6
/// bytes every test here makes.
fn build_offered_answer(client_label: &str) -> IpcResult {
    IpcResult::DownloadOffered {
        receiving_client_label: client_label.to_string(),
        total_byte_count: 6,
    }
}

/// The `DownloadRefused` answer carrying `download_refusal`.
fn build_refused_answer(download_refusal: DownloadRefusal) -> IpcResult {
    IpcResult::DownloadRefused { download_refusal }
}

/// The offer delivery of `download_id` holding the report summary.
fn build_offer_delivery(download_id: TransferId) -> Delivery {
    Delivery::DownloadOffered(DownloadOfferDelivery {
        download_id_bytes: download_id.get_bytes(),
        offer_summary: build_report_summary(),
    })
}

/// The hash of the grant that admits every terminal on another machine these
/// tests attach: 64 `g` characters.
fn build_test_grant_token_hash() -> String {
    "g".repeat(64)
}

/// The grant that admits every terminal on another machine these tests
/// attach: hash [`build_test_grant_token_hash`], with no end.
fn build_test_grant() -> RemoteGrant {
    RemoteGrant {
        grant_token_hash: build_test_grant_token_hash(),
        grant_ends_at: None,
    }
}

/// File `transfer_ticket` and the test grant ([`build_test_grant`]) as the
/// remote attachment of `client_id`.
fn file_transfer_ticket(
    runtime: &mut Server,
    client_id: ClientId,
    transfer_ticket: &str,
) -> ConnectionToken {
    let connection_token = ConnectionToken::from_secret(transfer_ticket);
    runtime.file_remote_attachment(
        client_id,
        RemoteAttachment {
            transfer_ticket: Some(connection_token.clone()),
            remote_grant: build_test_grant(),
        },
    );
    connection_token
}

#[test]
fn a_named_whole_machine_terminal_gets_the_offer_on_its_queue() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );

    assert_eq!(
        offer_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        laptop_queue.try_recv(),
        Ok(build_offer_delivery(build_download_id(1)))
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
}

#[test]
fn a_named_terminal_the_session_does_not_hold_is_refused_as_not_attached() {
    let (mut runtime, _host_client_id, pane_id) = build_runtime_with_host_client();
    let absent_client_id = ClientId::new();

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(absent_client_id),
        7,
    );

    assert_eq!(
        offer_caller.take_answer(),
        build_refused_answer(DownloadRefusal::ClientNotAttached {
            client_id: absent_client_id.to_string(),
        })
    );
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

#[test]
fn a_named_terminal_that_cannot_receive_is_refused_with_its_reason() {
    for (client_origin, receive_block) in [
        (ONE_SESSION_REMOTE, ReceiveBlock::OneSessionToken),
        (OTHER_ACCOUNT_LOCAL, ReceiveBlock::OtherAccount),
    ] {
        let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
        let (named_client_id, named_queue) =
            attach_test_client(&mut runtime, host_client_id, client_origin, "bob (tablet)");

        let offer_caller = offer_report(
            &mut runtime,
            build_download_id(1),
            pane_id,
            Some(named_client_id),
            7,
        );

        assert_eq!(
            offer_caller.take_answer(),
            build_refused_answer(DownloadRefusal::NamedClientCannotReceive {
                client_label: "bob (tablet)".to_string(),
                receive_block,
            })
        );
        assert!(named_queue.try_recv().is_err(), "nothing is offered");
    }
}

#[test]
fn a_named_terminal_of_the_host_account_is_answered_already_here() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(host_client_id),
        7,
    );

    assert_eq!(offer_caller.take_answer(), IpcResult::DownloadAlreadyHere);
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

#[test]
fn the_terminal_whose_input_last_reached_the_pane_gets_the_offer() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    let (_desk_client_id, desk_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "carol (desk)",
    );
    runtime.record_client_input_in_pane(laptop_client_id, pane_id);
    runtime.record_pane_typist(laptop_client_id, pane_id);

    let offer_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 7);

    assert_eq!(
        offer_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        laptop_queue.try_recv(),
        Ok(build_offer_delivery(build_download_id(1)))
    );
    assert!(
        desk_queue.try_recv().is_err(),
        "the other terminal is not offered"
    );
}

#[test]
fn a_last_typist_that_cannot_receive_is_refused_and_no_other_terminal_is_picked() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (tablet_client_id, _tablet_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        ONE_SESSION_REMOTE,
        "bob (tablet)",
    );
    runtime.record_client_input_in_pane(tablet_client_id, pane_id);
    runtime.record_pane_typist(tablet_client_id, pane_id);

    let offer_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 7);

    assert_eq!(
        offer_caller.take_answer(),
        build_refused_answer(DownloadRefusal::LastTypistCannotReceive {
            client_label: "bob (tablet)".to_string(),
            receive_block: ReceiveBlock::OneSessionToken,
        })
    );
}

#[test]
fn a_last_typist_of_the_host_account_is_answered_already_here() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (_laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    runtime.record_client_input_in_pane(host_client_id, pane_id);
    runtime.record_pane_typist(host_client_id, pane_id);

    let offer_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 7);

    assert_eq!(offer_caller.take_answer(), IpcResult::DownloadAlreadyHere);
    assert!(laptop_queue.try_recv().is_err(), "nothing is offered");
}

#[test]
fn with_no_typist_the_only_terminal_that_can_receive_gets_the_offer() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    runtime
        .get_session_for_client_mut(host_client_id)
        .and_then(|session| session.clients.get_client_mut_by_id(host_client_id))
        .expect("the host client is attached")
        .update_origin(ONE_SESSION_REMOTE);
    let (_tablet_client_id, _tablet_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        OTHER_ACCOUNT_LOCAL,
        "bob (tablet)",
    );
    let (_laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );

    let offer_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 7);

    assert_eq!(
        offer_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        laptop_queue.try_recv(),
        Ok(build_offer_delivery(build_download_id(1)))
    );
}

#[test]
fn with_no_typist_and_no_terminal_that_can_receive_the_offer_is_refused() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    runtime
        .get_session_for_client_mut(host_client_id)
        .and_then(|session| session.clients.get_client_mut_by_id(host_client_id))
        .expect("the host client is attached")
        .update_origin(ONE_SESSION_REMOTE);

    let offer_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 7);

    assert_eq!(
        offer_caller.take_answer(),
        build_refused_answer(DownloadRefusal::NoClientCanReceive)
    );
}

#[test]
fn with_no_typist_and_several_terminals_that_can_receive_the_offer_names_them_in_id_order() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, _laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    let host_label = runtime
        .get_session_for_client(host_client_id)
        .and_then(|session| session.clients.get_client_by_id(host_client_id))
        .map(|client| client.get_label().to_string())
        .expect("the host client is attached");
    let mut expected_labels = vec![
        (host_client_id, host_label),
        (laptop_client_id, "alice (laptop)".to_string()),
    ];
    expected_labels.sort_by_key(|(client_id, _)| *client_id);

    let offer_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 7);

    assert_eq!(
        offer_caller.take_answer(),
        build_refused_answer(DownloadRefusal::SeveralClientsCanReceive {
            client_labels: expected_labels
                .into_iter()
                .map(|(_, label)| label)
                .collect(),
        })
    );
}

#[test]
fn a_typist_and_operator_whose_records_left_with_their_pane_are_dropped() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, _laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    runtime.record_client_input_in_pane(laptop_client_id, pane_id);
    runtime.record_pane_typist(laptop_client_id, pane_id);
    runtime.record_pane_operator(laptop_client_id, pane_id);
    let session_id = runtime
        .get_session_for_pane(pane_id)
        .map(|session| session.session_id)
        .expect("the pane is in a session");

    runtime.release_pane_bookkeeping(session_id, pane_id);

    assert_eq!(runtime.last_typist_client_id_by_pane_id.get(&pane_id), None);
    assert_eq!(
        runtime
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        None
    );
}

#[test]
fn a_terminal_with_no_subscriber_is_refused_as_not_reading() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    drop(laptop_queue);
    runtime.unsubscribe_client(laptop_client_id);

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );

    assert_eq!(
        offer_caller.take_answer(),
        build_refused_answer(DownloadRefusal::ClientNotReading {
            client_id: laptop_client_id.to_string(),
        })
    );
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

/// Fill the queue of every subscriber of `runtime` with placement events
/// from the only tab of its session.
fn fill_client_queue(runtime: &mut Server) {
    let (_, tab_id, _) = get_only_session_slot(runtime);
    let queued_events: Vec<Event> = (0..SUBSCRIBER_QUEUE_CAPACITY)
        .map(|_| build_test_placement_event(tab_id))
        .collect();
    runtime.publish_events(&queued_events);
}

/// Take every delivery `client_queue` holds, and hand back the offers of the
/// last resync snapshot among them.
fn take_resync_offers(client_queue: &DeliveryReceiver) -> Vec<DownloadOfferDelivery> {
    let mut resync_offers = None;
    while let Ok(delivery) = client_queue.try_recv() {
        if let Delivery::Snapshot {
            download_offers,
            pane_listening_ports: None,
            ..
        } = delivery
        {
            resync_offers = Some(download_offers);
        }
    }
    resync_offers.expect("the queue holds a resync snapshot")
}

#[test]
fn a_terminal_whose_queue_is_full_reads_the_offer_and_its_withdrawal_in_its_resync() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    fill_client_queue(&mut runtime);

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );
    assert_eq!(
        offer_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    while laptop_queue.try_recv().is_ok() {}
    runtime.resync_lagged(Instant::now());

    assert_eq!(
        take_resync_offers(&laptop_queue),
        vec![DownloadOfferDelivery {
            download_id_bytes: build_download_id(1).get_bytes(),
            offer_summary: build_report_summary(),
        }]
    );
    fill_client_queue(&mut runtime);
    runtime.publish_events(&[build_test_placement_event(
        get_only_session_slot(&runtime).1,
    )]);
    runtime.withdraw_download_offer(build_download_id(1), 7);
    while laptop_queue.try_recv().is_ok() {}
    runtime.resync_lagged(Instant::now());
    assert_eq!(take_resync_offers(&laptop_queue), Vec::new());
}

#[test]
fn a_terminal_that_did_not_read_its_attach_answer_yet_reads_the_offer_in_its_resync() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, laptop_queue) = attach_test_client_before_its_answer(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );
    assert_eq!(
        offer_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    runtime.resync_lagged(Instant::now());
    assert!(
        laptop_queue.try_recv().is_err(),
        "nothing goes out before the attach answer"
    );
    runtime.handle_attach_answer_received(laptop_client_id);
    runtime.resync_lagged(Instant::now());

    assert_eq!(
        take_resync_offers(&laptop_queue),
        vec![DownloadOfferDelivery {
            download_id_bytes: build_download_id(1).get_bytes(),
            offer_summary: build_report_summary(),
        }]
    );
}

#[test]
fn an_offer_after_the_session_told_its_clients_it_restarts_or_ends_is_refused() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, _laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    runtime.announce_restarting();

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );

    assert_eq!(
        offer_caller.take_answer(),
        IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::Restarting,
            message: SESSION_RESTARTING_MESSAGE.to_string(),
        })
    );
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, _laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    runtime.announce_quit();

    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );

    assert_eq!(
        offer_caller.take_answer(),
        IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::RequestFailed,
            message: "session is stopping".to_string(),
        })
    );
}

/// A runtime with a whole-machine terminal `alice (laptop)` holding the
/// transfer ticket `laptop-ticket`, and the offer of `report.pdf` under
/// download id `1` and binding `7` made to it. Returns the runtime, the
/// laptop's id and queue past the offer delivery, the pane, and the caller.
fn build_runtime_with_laptop_offer() -> (Server, ClientId, DeliveryReceiver, PaneId, OfferCaller) {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    file_transfer_ticket(&mut runtime, laptop_client_id, "laptop-ticket");
    let offer_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        7,
    );
    assert_eq!(
        offer_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        laptop_queue.try_recv(),
        Ok(build_offer_delivery(build_download_id(1)))
    );
    (
        runtime,
        laptop_client_id,
        laptop_queue,
        pane_id,
        offer_caller,
    )
}

/// The withdrawal delivery of `download_id`.
fn build_withdrawal_delivery(download_id: TransferId) -> Delivery {
    Delivery::DownloadOfferWithdrawn {
        download_id_bytes: download_id.get_bytes(),
    }
}

#[test]
fn the_same_id_while_a_connection_is_bound_is_refused_as_already_running() {
    let (mut runtime, laptop_client_id, laptop_queue, pane_id, _offer_caller) =
        build_runtime_with_laptop_offer();

    let second_caller = offer_report(
        &mut runtime,
        build_download_id(1),
        pane_id,
        Some(laptop_client_id),
        8,
    );

    assert_eq!(
        second_caller.take_answer(),
        build_refused_answer(DownloadRefusal::AlreadyRunning)
    );
    assert!(laptop_queue.try_recv().is_err(), "nothing is offered again");
}

#[test]
fn a_withdrawal_under_the_bound_number_ends_the_offer_and_tells_the_terminal() {
    let (mut runtime, _laptop_client_id, laptop_queue, _pane_id, _offer_caller) =
        build_runtime_with_laptop_offer();

    runtime.withdraw_download_offer(build_download_id(1), 8);
    assert!(
        laptop_queue.try_recv().is_err(),
        "another number changes nothing"
    );
    runtime.withdraw_download_offer(build_download_id(1), 7);

    assert_eq!(
        laptop_queue.try_recv(),
        Ok(build_withdrawal_delivery(build_download_id(1)))
    );
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

#[test]
fn a_decline_from_the_offered_terminal_ends_the_offer_with_declined() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();

    runtime.decline_download(ClientId::new(), build_download_id(1), None);
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
    runtime.decline_download(laptop_client_id, build_download_id(1), None);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Declined)
    );
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

#[test]
fn an_open_checks_the_ticket_and_the_offer_and_takes_over_a_running_transfer() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    let (desk_client_id, _desk_queue) = attach_test_client(
        &mut runtime,
        laptop_client_id,
        WHOLE_MACHINE_REMOTE,
        "carol (desk)",
    );
    let desk_ticket = file_transfer_ticket(&mut runtime, desk_client_id, "desk-ticket");
    let laptop_ticket = ConnectionToken::from_secret("laptop-ticket");

    assert_eq!(
        runtime
            .open_download(
                build_download_id(1),
                &ConnectionToken::from_secret("unknown-ticket"),
                7
            )
            .map(|_| ()),
        Err(DownloadRefusal::NotAllowed)
    );
    assert_eq!(
        runtime
            .open_download(build_download_id(2), &laptop_ticket, 7)
            .map(|_| ()),
        Err(DownloadRefusal::OfferNotFound)
    );
    assert_eq!(
        runtime
            .open_download(build_download_id(1), &desk_ticket, 7)
            .map(|_| ()),
        Err(DownloadRefusal::OfferForAnotherClient)
    );
    let opened_download = runtime
        .open_download(build_download_id(1), &laptop_ticket, 7)
        .expect("the laptop opens its offer");
    assert!(!opened_download
        .transfer_stop
        .get_stop_flag()
        .load(Ordering::SeqCst));
    assert_eq!(
        opened_download.source_paths,
        vec!["/home/user/report.pdf".to_string()]
    );
    assert_eq!(
        opened_download
            .transfer_inventory
            .as_ref()
            .map(|transfer_inventory| transfer_inventory.get_total_byte_count()),
        Some(6)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Accepted)
    );
    let taken_over_download = runtime
        .open_download(build_download_id(1), &laptop_ticket, 8)
        .expect("a second connection of the laptop takes over");
    assert!(opened_download
        .transfer_stop
        .get_stop_flag()
        .load(Ordering::SeqCst));
    assert!(!taken_over_download
        .transfer_stop
        .get_stop_flag()
        .load(Ordering::SeqCst));
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Accepted)
    );

    runtime.end_download_transfer(
        build_download_id(1),
        7,
        DownloadTransferEnd::Saved {
            saved_names: vec!["report.pdf".to_string()],
        },
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
    runtime.end_download_transfer(build_download_id(1), 8, DownloadTransferEnd::LinkEnded);
    let reopened_download = runtime
        .open_download(build_download_id(1), &laptop_ticket, 9)
        .expect("an ended connection lets the laptop open the offer again");
    assert!(!taken_over_download
        .transfer_stop
        .get_stop_flag()
        .load(Ordering::SeqCst));
    assert!(!reopened_download
        .transfer_stop
        .get_stop_flag()
        .load(Ordering::SeqCst));
    reopened_download
        .offer_binding
        .send_update(DownloadOfferUpdate::Progress { held_byte_count: 3 });
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Accepted)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Progress { held_byte_count: 3 })
    );

    for held_byte_count in [4, 5] {
        reopened_download
            .offer_binding
            .send_update(DownloadOfferUpdate::Progress { held_byte_count });
    }
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
    assert_eq!(
        offer_caller.pending_progress.take_held_byte_count(),
        Some(5)
    );
    reopened_download
        .offer_binding
        .send_update(DownloadOfferUpdate::Progress { held_byte_count: 6 });
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Progress { held_byte_count: 6 })
    );
}

#[test]
fn a_saved_or_failed_transfer_ends_the_offer_and_tells_the_caller() {
    let failure = TransferFailure::SourceChanged {
        relative_path: "report.pdf".to_string(),
    };
    for (download_transfer_end, expected_update) in [
        (
            DownloadTransferEnd::Saved {
                saved_names: vec!["report (1).pdf".to_string()],
            },
            DownloadOfferUpdate::Saved {
                saved_names: vec!["report (1).pdf".to_string()],
            },
        ),
        (
            DownloadTransferEnd::Failed {
                transfer_failure: failure.clone(),
            },
            DownloadOfferUpdate::Failed {
                transfer_failure: failure.clone(),
            },
        ),
    ] {
        let (mut runtime, _laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
            build_runtime_with_laptop_offer();
        let opened_download = runtime
            .open_download(
                build_download_id(1),
                &ConnectionToken::from_secret("laptop-ticket"),
                7,
            )
            .expect("the laptop opens its offer");

        runtime.end_download_transfer(build_download_id(1), 7, download_transfer_end);

        assert_eq!(
            offer_caller.update_receiver.try_recv(),
            Ok(DownloadOfferUpdate::Accepted)
        );
        assert_eq!(offer_caller.update_receiver.try_recv(), Ok(expected_update));
        assert!(opened_download
            .transfer_stop
            .get_stop_flag()
            .load(Ordering::SeqCst));
        assert_eq!(runtime.list_carried_download_offers(), Vec::new());
    }
}

#[test]
fn a_stopped_transfer_changes_nothing() {
    let (mut runtime, _laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();

    runtime.end_download_transfer(build_download_id(1), 7, DownloadTransferEnd::Stopped);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
    assert_eq!(runtime.list_carried_download_offers().len(), 1);
}

#[test]
fn a_departing_terminal_ends_its_offers_with_receiver_left_and_stops_their_transfer() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    let opened_download = runtime
        .open_download(
            build_download_id(1),
            &ConnectionToken::from_secret("laptop-ticket"),
            7,
        )
        .expect("the laptop opens its offer");

    runtime.end_departed_client_offers(laptop_client_id);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Accepted)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
    assert!(opened_download
        .transfer_stop
        .get_stop_flag()
        .load(Ordering::SeqCst));
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

/// A runtime whose laptop holds the offer of `report.pdf` that a restart
/// carried at `resumed_at`, and no `koshi download` bound to it.
fn build_runtime_with_restored_offer(
    resumed_at: Instant,
) -> (Server, ClientId, DeliveryReceiver, PaneId) {
    let (mut runtime, laptop_client_id, laptop_queue, pane_id, _offer_caller) =
        build_runtime_with_laptop_offer();
    let carried_download_offers = runtime.list_carried_download_offers();
    assert_eq!(
        carried_download_offers,
        vec![CarriedDownloadOffer {
            download_id: build_download_id(1),
            receiving_client_id: laptop_client_id,
            receiving_grant: build_test_grant(),
            receiving_client_label: "alice (laptop)".to_string(),
            source_paths: vec!["/home/user/report.pdf".to_string()],
            offer_summary: build_report_summary(),
        }]
    );
    runtime.download_offers = DownloadOffers::default();
    runtime.restore_download_offers(carried_download_offers, resumed_at);
    (runtime, laptop_client_id, laptop_queue, pane_id)
}

#[test]
fn a_restored_offer_is_withdrawn_once_its_rebind_deadline_passes() {
    let resumed_at = Instant::now();
    let (mut runtime, _laptop_client_id, laptop_queue, _pane_id) =
        build_runtime_with_restored_offer(resumed_at);
    let rebind_deadline = resumed_at + RESTART_WINDOW_DURATION;
    assert_eq!(
        runtime.download_offers.find_earliest_rebind_deadline(),
        Some(rebind_deadline)
    );

    runtime.withdraw_unbound_download_offers(rebind_deadline - Duration::from_millis(1));
    assert!(
        laptop_queue.try_recv().is_err(),
        "nothing ends before the deadline"
    );
    runtime.withdraw_unbound_download_offers(rebind_deadline);

    assert_eq!(
        laptop_queue.try_recv(),
        Ok(build_withdrawal_delivery(build_download_id(1)))
    );
    assert_eq!(
        runtime.download_offers.find_earliest_rebind_deadline(),
        None
    );
}

#[test]
fn a_rebind_takes_the_restored_offer_without_offering_it_again() {
    let (mut runtime, laptop_client_id, laptop_queue, pane_id) =
        build_runtime_with_restored_offer(Instant::now());
    let laptop_ticket = file_transfer_ticket(&mut runtime, laptop_client_id, "laptop-ticket");
    let opened_before_rebind = runtime
        .open_download(build_download_id(1), &laptop_ticket, 7)
        .expect("the laptop opens the restored offer");
    assert_eq!(opened_before_rebind.transfer_inventory.map(|_| ()), None);

    let rebound_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 9);

    assert_eq!(
        rebound_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        rebound_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Accepted)
    );
    assert!(
        laptop_queue.try_recv().is_err(),
        "the terminal is not offered again"
    );
    assert_eq!(
        runtime.download_offers.find_earliest_rebind_deadline(),
        None
    );
    opened_before_rebind
        .offer_binding
        .send_update(DownloadOfferUpdate::Progress { held_byte_count: 2 });
    assert_eq!(
        rebound_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Progress { held_byte_count: 2 })
    );
}

#[test]
fn a_restored_offer_that_ends_before_its_rebind_hands_its_end_to_the_rebind() {
    let resumed_at = Instant::now();
    let (mut runtime, laptop_client_id, _laptop_queue, pane_id) =
        build_runtime_with_restored_offer(resumed_at);
    runtime.decline_download(laptop_client_id, build_download_id(1), None);
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
    assert_eq!(
        runtime.download_offers.find_earliest_rebind_deadline(),
        Some(resumed_at + RESTART_WINDOW_DURATION)
    );

    let rebound_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 9);

    assert_eq!(
        rebound_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        rebound_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Declined)
    );
    assert_eq!(
        runtime.download_offers.find_earliest_rebind_deadline(),
        None
    );
}

#[test]
fn an_ended_restored_offer_is_dropped_at_its_rebind_deadline() {
    let resumed_at = Instant::now();
    let (mut runtime, laptop_client_id, laptop_queue, _pane_id) =
        build_runtime_with_restored_offer(resumed_at);
    runtime.decline_download(laptop_client_id, build_download_id(1), None);

    runtime.withdraw_unbound_download_offers(resumed_at + RESTART_WINDOW_DURATION);

    assert_eq!(
        runtime.download_offers.find_earliest_rebind_deadline(),
        None
    );
    assert!(
        laptop_queue.try_recv().is_err(),
        "an ended offer is not withdrawn"
    );
}

/// The 24 hours a filed view stands.
const SAVED_VIEW_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Detach `client_id` at `detached_at` as a connection that ended:
/// `is_returning` for a terminal on another machine whose link dropped, and
/// `has_sent_leaving` for one that said it leaves.
fn detach_test_client(
    runtime: &mut Server,
    client_id: ClientId,
    detached_at: SystemTime,
    is_returning: bool,
    has_sent_leaving: bool,
) {
    let _ = runtime.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id,
        detached_at,
        is_streamed: true,
        is_returning,
        has_sent_leaving,
    });
}

/// Attach `alice (laptop)` again at `attached_at`, presenting
/// `resume_token`. Returns the id of the client the session minted.
fn attach_laptop_again(
    runtime: &mut Server,
    resume_token: ConnectionToken,
    attached_at: SystemTime,
) -> ClientId {
    runtime
        .handle_ipc_attach(
            None,
            Some(resume_token),
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
            None,
            true,
            attached_at,
            WHOLE_MACHINE_REMOTE,
            Some("alice"),
            60,
            None,
            None,
            false,
        )
        .expect("the session takes the attach")
        .client_id
}

/// The offer of `report.pdf` as a resync snapshot names it.
fn build_report_resync_offer() -> DownloadOfferDelivery {
    DownloadOfferDelivery {
        download_id_bytes: build_download_id(1).get_bytes(),
        offer_summary: build_report_summary(),
    }
}

/// A runtime whose laptop holds the offer of `report.pdf` and dropped its
/// link at the returned instant, after a resume token was minted for it: its
/// view stands. The caller of the offer read `ReceiverAway`.
fn build_runtime_with_away_laptop() -> (Server, ClientId, ConnectionToken, SystemTime, OfferCaller)
{
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    let resume_token = runtime.saved_view_store.mint_resume_token(laptop_client_id);
    let detached_at = SystemTime::now();
    detach_test_client(&mut runtime, laptop_client_id, detached_at, true, false);
    runtime.end_unreturned_client_offers(detached_at);
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverAway)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
    (
        runtime,
        laptop_client_id,
        resume_token,
        detached_at,
        offer_caller,
    )
}

#[test]
fn a_dropped_link_keeps_the_offer_and_the_terminal_that_comes_back_holds_it() {
    let (mut runtime, laptop_client_id, resume_token, detached_at, offer_caller) =
        build_runtime_with_away_laptop();

    assert_eq!(
        runtime.find_earliest_offer_return_deadline(detached_at),
        Some(detached_at + SAVED_VIEW_LIFETIME)
    );

    let returned_client_id = attach_laptop_again(&mut runtime, resume_token, detached_at);
    runtime.end_unreturned_client_offers(detached_at);

    assert_eq!(returned_client_id, laptop_client_id);
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverReturned {
            receiving_client_label: runtime.format_client_label(returned_client_id),
        })
    );
    assert_eq!(
        runtime.list_client_download_offers(returned_client_id),
        vec![build_report_resync_offer()]
    );
    assert_eq!(
        runtime.find_earliest_offer_return_deadline(detached_at),
        None
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );

    runtime.decline_download(returned_client_id, build_download_id(1), None);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Declined)
    );
}

#[test]
fn a_terminal_that_comes_back_before_the_session_saw_its_link_drop_takes_the_offer() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    let resume_token = runtime.saved_view_store.mint_resume_token(laptop_client_id);
    let attached_at = SystemTime::now();

    let returned_client_id = attach_laptop_again(&mut runtime, resume_token, attached_at);
    runtime.end_unreturned_client_offers(attached_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverAway)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverReturned {
            receiving_client_label: runtime.format_client_label(returned_client_id),
        })
    );
    assert_eq!(
        runtime.list_client_download_offers(returned_client_id),
        vec![build_report_resync_offer()]
    );
    file_transfer_ticket(&mut runtime, returned_client_id, "returned-ticket");
    assert!(runtime
        .open_download(
            build_download_id(1),
            &ConnectionToken::from_secret("returned-ticket"),
            7
        )
        .is_ok());
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::Accepted)
    );
}

#[test]
fn a_terminal_that_says_it_leaves_ends_its_offer_with_receiver_left_at_once() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    runtime.saved_view_store.mint_resume_token(laptop_client_id);

    detach_test_client(
        &mut runtime,
        laptop_client_id,
        SystemTime::now(),
        false,
        true,
    );

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Disconnected)
    );
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

#[test]
fn a_dropped_link_that_left_no_view_ends_the_offer_with_receiver_left_and_no_away() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    let detached_at = SystemTime::now();

    detach_test_client(&mut runtime, laptop_client_id, detached_at, true, false);
    runtime.end_unreturned_client_offers(detached_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
    assert_eq!(runtime.list_carried_download_offers(), Vec::new());
}

#[test]
fn the_offer_of_a_dropped_link_ends_with_receiver_left_when_its_view_stops_standing() {
    let (mut runtime, _laptop_client_id, _resume_token, detached_at, offer_caller) =
        build_runtime_with_away_laptop();

    runtime
        .end_unreturned_client_offers(detached_at + SAVED_VIEW_LIFETIME - Duration::from_secs(1));

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );

    runtime.end_unreturned_client_offers(detached_at + SAVED_VIEW_LIFETIME);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
    assert_eq!(
        runtime.find_earliest_offer_return_deadline(detached_at + SAVED_VIEW_LIFETIME),
        None
    );
}

#[test]
fn the_offer_of_a_dropped_link_ends_with_receiver_left_when_32_newer_views_push_its_view_out() {
    let (mut runtime, _laptop_client_id, _resume_token, detached_at, offer_caller) =
        build_runtime_with_away_laptop();

    for _ in 0..32 {
        let other_client = Client::from_attachment(
            ClientId::new(),
            SessionId::new(),
            detached_at,
            Size {
                column_count: 80,
                row_count: 24,
            },
            None,
            koshi_core::ids::TabId::new(),
            WHOLE_MACHINE_REMOTE,
            "bob".to_string(),
            2,
        );
        runtime
            .saved_view_store
            .mint_resume_token(other_client.get_client_id());
        runtime
            .saved_view_store
            .save_client_view(&other_client, detached_at);
    }
    runtime.end_unreturned_client_offers(detached_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
}

#[test]
fn a_revoke_of_the_grant_of_a_dropped_link_ends_its_offer_with_receiver_left() {
    let (mut runtime, _laptop_client_id, _resume_token, detached_at, offer_caller) =
        build_runtime_with_away_laptop();
    let revoked_at = detached_at + Duration::from_secs(60);
    let (response_sender, response_receiver) = mpsc::channel();

    let _ = runtime.handle_runtime_event(RuntimeEvent::IpcEndRemoteGrants {
        grant_token_hashes: vec!["h".repeat(64)],
        ended_at: revoked_at,
        response_sender: response_sender.clone(),
    });
    runtime.end_unreturned_client_offers(revoked_at);

    assert_eq!(response_receiver.try_recv(), Ok(()));
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );

    let _ = runtime.handle_runtime_event(RuntimeEvent::IpcEndRemoteGrants {
        grant_token_hashes: vec![build_test_grant_token_hash()],
        ended_at: revoked_at,
        response_sender,
    });

    assert_eq!(response_receiver.try_recv(), Ok(()));
    assert_eq!(
        runtime.find_earliest_offer_return_deadline(revoked_at - Duration::from_secs(1)),
        Some(revoked_at)
    );

    runtime.end_unreturned_client_offers(revoked_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
}

#[test]
fn a_revoke_that_reaches_the_session_before_the_link_drops_sends_no_away() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    runtime.saved_view_store.mint_resume_token(laptop_client_id);
    let revoked_at = SystemTime::now();

    runtime.end_remote_grants(&[build_test_grant_token_hash()], revoked_at);
    runtime.end_unreturned_client_offers(revoked_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );

    detach_test_client(&mut runtime, laptop_client_id, revoked_at, true, false);
    runtime.end_unreturned_client_offers(revoked_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Disconnected)
    );
}

#[test]
fn the_offer_of_a_dropped_link_ends_with_receiver_left_when_its_grant_expires() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, offer_caller) =
        build_runtime_with_laptop_offer();
    let detached_at = SystemTime::now();
    let grant_ends_at = detached_at + Duration::from_secs(60 * 60);
    runtime.file_remote_attachment(
        laptop_client_id,
        RemoteAttachment {
            transfer_ticket: None,
            remote_grant: RemoteGrant {
                grant_token_hash: build_test_grant_token_hash(),
                grant_ends_at: Some(grant_ends_at),
            },
        },
    );
    runtime.saved_view_store.mint_resume_token(laptop_client_id);
    detach_test_client(&mut runtime, laptop_client_id, detached_at, true, false);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverAway)
    );
    assert_eq!(
        runtime.find_earliest_offer_return_deadline(detached_at),
        Some(grant_ends_at)
    );

    runtime.end_unreturned_client_offers(grant_ends_at - Duration::from_secs(1));

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );

    runtime.end_unreturned_client_offers(grant_ends_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
}

#[test]
fn the_terminal_that_comes_back_under_another_grant_gives_the_offer_that_grant() {
    let (mut runtime, _laptop_client_id, resume_token, detached_at, offer_caller) =
        build_runtime_with_away_laptop();
    let returned_client_id = attach_laptop_again(&mut runtime, resume_token, detached_at);
    runtime.file_remote_attachment(
        returned_client_id,
        RemoteAttachment {
            transfer_ticket: None,
            remote_grant: RemoteGrant {
                grant_token_hash: "n".repeat(64),
                grant_ends_at: None,
            },
        },
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverReturned {
            receiving_client_label: runtime.format_client_label(returned_client_id),
        })
    );

    runtime.end_remote_grants(&[build_test_grant_token_hash()], detached_at);
    detach_test_client(&mut runtime, returned_client_id, detached_at, true, false);
    runtime.end_unreturned_client_offers(detached_at);

    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverAway)
    );
    assert_eq!(
        offer_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
    assert_eq!(
        runtime.find_earliest_offer_return_deadline(detached_at),
        Some(detached_at + SAVED_VIEW_LIFETIME)
    );
}

#[test]
fn a_koshi_download_that_binds_again_while_the_terminal_is_away_reads_receiver_away() {
    let (mut runtime, _laptop_client_id, _resume_token, _detached_at, _offer_caller) =
        build_runtime_with_away_laptop();
    let (_, _, pane_id) = get_only_session_slot(&runtime);
    let carried_download_offers = runtime.list_carried_download_offers();
    runtime.download_offers = DownloadOffers::default();
    runtime.restore_download_offers(carried_download_offers, Instant::now());

    let rebound_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 8);

    assert_eq!(
        rebound_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        rebound_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverAway)
    );
    assert_eq!(
        rebound_caller.update_receiver.try_recv(),
        Err(TryRecvError::Empty)
    );
}

#[test]
fn a_koshi_download_that_binds_again_after_its_terminal_left_reads_the_label_it_was_offered_under()
{
    let resumed_at = Instant::now();
    let (mut runtime, laptop_client_id, _laptop_queue, pane_id) =
        build_runtime_with_restored_offer(resumed_at);
    detach_test_client(
        &mut runtime,
        laptop_client_id,
        SystemTime::now(),
        false,
        true,
    );

    let rebound_caller = offer_report(&mut runtime, build_download_id(1), pane_id, None, 8);

    assert_eq!(
        rebound_caller.take_answer(),
        build_offered_answer("alice (laptop)")
    );
    assert_eq!(
        rebound_caller.update_receiver.try_recv(),
        Ok(DownloadOfferUpdate::ReceiverLeft)
    );
}

/// A local connection whose both directions `transfer_stop` holds, as the
/// transfer connection of an opened download registers them, and the peer
/// end that keeps it open.
fn register_test_transfer_connection(
    transfer_stop: &TransferStop,
) -> (
    koshi_ipc::transport::Connection,
    koshi_ipc::transport::Connection,
) {
    let (transfer_connection, peer_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    transfer_stop.register_attempt_connection_closer(
        transfer_connection
            .create_connection_closer()
            .expect("take the connection closer"),
    );
    (transfer_connection, peer_connection)
}

/// Whether both directions of `transfer_connection` are closed: a read and a
/// write each report [`koshi_ipc::error::IpcError::Disconnected`]. A read
/// direction left open ends the read after 5 seconds with no bytes.
fn is_connection_closed_both_ways(transfer_connection: koshi_ipc::transport::Connection) -> bool {
    let (mut frame_reader, mut frame_writer) = transfer_connection.split();
    frame_reader.set_idle_timeout(Some(Duration::from_secs(5)));
    let is_write_closed = matches!(
        frame_writer.send(&"after the stop".to_string()),
        Err(koshi_ipc::error::IpcError::Disconnected)
    );
    let is_read_closed = matches!(
        frame_reader.recv::<String>(),
        Err(koshi_ipc::error::IpcError::Disconnected)
    );
    is_write_closed && is_read_closed
}

#[test]
fn a_declined_offer_closes_its_transfer_connection_in_both_directions() {
    let (mut runtime, laptop_client_id, _laptop_queue, _pane_id, _offer_caller) =
        build_runtime_with_laptop_offer();
    let opened_download = runtime
        .open_download(
            build_download_id(1),
            &ConnectionToken::from_secret("laptop-ticket"),
            7,
        )
        .expect("the laptop opens its offer");
    let (transfer_connection, _peer_connection) =
        register_test_transfer_connection(&opened_download.transfer_stop);

    runtime.decline_download(laptop_client_id, build_download_id(1), None);

    assert!(is_connection_closed_both_ways(transfer_connection));
}

#[test]
fn a_transfer_connection_that_takes_over_closes_the_replaced_one_in_both_directions() {
    let (mut runtime, _laptop_client_id, _laptop_queue, _pane_id, _offer_caller) =
        build_runtime_with_laptop_offer();
    let laptop_ticket = ConnectionToken::from_secret("laptop-ticket");
    let opened_download = runtime
        .open_download(build_download_id(1), &laptop_ticket, 7)
        .expect("the laptop opens its offer");
    let (replaced_connection, _replaced_peer_connection) =
        register_test_transfer_connection(&opened_download.transfer_stop);

    let taken_over_download = runtime
        .open_download(build_download_id(1), &laptop_ticket, 8)
        .expect("a second connection of the laptop takes over");
    let (taking_over_connection, _taking_over_peer_connection) =
        register_test_transfer_connection(&taken_over_download.transfer_stop);

    assert!(is_connection_closed_both_ways(replaced_connection));
    let (_taking_over_reader, mut taking_over_writer) = taking_over_connection.split();
    taking_over_writer
        .send(&"still open".to_string())
        .expect("the connection that took over stays open");
}

#[test]
fn a_write_to_pane_from_a_key_binding_sets_the_last_typist_and_operator() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, _laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    runtime.record_pane_typist(host_client_id, pane_id);
    runtime.record_pane_operator(host_client_id, pane_id);

    let write_result = runtime.handle_write_to_pane(
        koshi_core::ids::CommandId::new(),
        &koshi_core::command::CommandSource::KeyBinding {
            client_id: laptop_client_id,
        },
        &koshi_core::command::WriteToPaneArgs {
            pane_id: Some(pane_id),
            pane_input_bytes: b"echo hi\n".to_vec(),
        },
        None,
    );
    assert!(write_result.is_ok());

    assert_eq!(
        runtime.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&laptop_client_id)
    );
    assert_eq!(
        runtime
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&laptop_client_id)
    );
}

#[test]
fn a_view_takeover_by_resume_token_moves_the_last_typist_and_operator_to_the_new_client_id() {
    let (mut runtime, host_client_id, pane_id) = build_runtime_with_host_client();
    let (laptop_client_id, _laptop_queue) = attach_test_client(
        &mut runtime,
        host_client_id,
        WHOLE_MACHINE_REMOTE,
        "alice (laptop)",
    );
    runtime.record_pane_typist(laptop_client_id, pane_id);
    runtime.record_pane_operator(laptop_client_id, pane_id);
    let resume_token = runtime.saved_view_store.mint_resume_token(laptop_client_id);

    let new_client_id = attach_laptop_again(&mut runtime, resume_token, SystemTime::UNIX_EPOCH);

    assert_ne!(new_client_id, laptop_client_id);
    assert_eq!(
        runtime.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&new_client_id)
    );
    assert_eq!(
        runtime
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&new_client_id)
    );
}
