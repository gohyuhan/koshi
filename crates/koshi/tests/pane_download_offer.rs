//! `open_download_offer`, the pane download offer `koshi download` sends,
//! against a session server on a thread of this process.
//!
//! Each test starts its own session and offers `report.pdf`, a 6-byte file
//! in a temporary folder, from the session's only pane. A terminal on another
//! machine joins as a connection whose Hello carries a caller of another
//! machine, named `alice`.

mod common;

use koshi_core::ids::{ClientId, PaneId};
use koshi_ipc::protocol::{
    ConnectionToken, IpcErrorCode, IpcErrorPayload, IpcRequest, IpcRequestKind, IpcResponse,
    IpcResult, RemoteCaller, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use koshi_ipc::transfer::{DownloadOfferUpdate, DownloadRefusal, TransferId};
use koshi_ipc::transport::Connection;
use koshi_link::download_offer_client::{open_download_offer, DownloadOfferAnswer};
use koshi_link::in_session::InSessionContext;

use common::in_process_session::{attach_test_client, RunningSession};
use common::session_connection::{
    attach_client_on_connection, open_session_connection, read_offer_update_within_wait,
};

/// The download id of every test: 32 bytes of `5`.
fn build_download_id() -> TransferId {
    TransferId::from_bytes([5; 32])
}

/// A folder holding `report.pdf`, whose 6 bytes are `report`, and the
/// file's absolute path as text.
fn create_report_folder() -> (tempfile::TempDir, String) {
    let report_folder = tempfile::tempdir().expect("a temporary folder");
    let report_path = report_folder.path().join("report.pdf");
    std::fs::write(&report_path, b"report").expect("write report.pdf");
    let report_path_text = report_path.display().to_string();
    (report_folder, report_path_text)
}

/// The context of a CLI that runs in `pane_id` of `session`.
fn build_in_session_context(session: &RunningSession, pane_id: PaneId) -> InSessionContext {
    InSessionContext {
        session_id: session.session_id,
        client_id: None,
        pane_id,
    }
}

/// Offer `report_path` from the session's only pane to `receiving_client_id`.
fn offer_report(
    session: &RunningSession,
    report_path: &str,
    receiving_client_id: Option<ClientId>,
) -> DownloadOfferAnswer {
    let pane_id = session.list_pane_ids()[0];
    open_download_offer(
        session.runtime_directory.path(),
        &build_in_session_context(session, pane_id),
        build_download_id(),
        &[report_path.to_string()],
        receiving_client_id,
    )
    .expect("the session answers the offer")
}

/// The hash of the grant that admits `alice`: 64 `b` characters.
fn build_alice_grant_token_hash() -> String {
    "b".repeat(64)
}

/// Open a connection whose Hello carries `alice`, a caller on another
/// machine whose grant reaches the whole machine, with its Hello answered.
fn open_remote_connection(session: &RunningSession) -> Connection {
    let endpoint_file = session.load_session_endpoint();
    let mut remote_connection =
        Connection::connect(&endpoint_file.socket_address).expect("connect to the session");
    remote_connection
        .send(&IpcRequest {
            request_id: 1,
            request_kind: IpcRequestKind::Hello {
                minimum_protocol_version: MIN_PROTOCOL_VERSION,
                maximum_protocol_version: PROTOCOL_VERSION,
                connection_token: endpoint_file.connection_token,
                remote_caller: Some(RemoteCaller {
                    granted_identity: "alice".to_string(),
                    grant_token_hash: build_alice_grant_token_hash(),
                    has_whole_machine_grant: true,
                    transfer_ticket: Some(ConnectionToken::from_secret("laptop-ticket")),
                    grant_expires_at: None,
                }),
            },
        })
        .expect("send the Hello");
    let _: IpcResponse = remote_connection.recv().expect("the Hello is answered");
    remote_connection
}

/// Send `EndRemoteGrants` naming `alice`'s grant on `connection`, as request
/// `2`, and hand back the answer.
fn send_alice_grant_end(connection: &mut Connection) -> IpcResult {
    connection
        .send(&IpcRequest {
            request_id: 2,
            request_kind: IpcRequestKind::EndRemoteGrants {
                grant_token_hashes: vec![build_alice_grant_token_hash()],
            },
        })
        .expect("send the grant end");
    let ipc_response: IpcResponse = connection.recv().expect("the grant end is answered");
    assert_eq!(ipc_response.request_id, Some(2));
    ipc_response.answer_result
}

/// Attach `alice` ([`open_remote_connection`]), and hand back its attached
/// connection and its id.
fn attach_remote_terminal(session: &RunningSession) -> (Connection, ClientId) {
    let mut remote_connection = open_remote_connection(session);
    let remote_client_id = attach_client_on_connection(&mut remote_connection, session.session_id);
    (remote_connection, remote_client_id)
}

#[test]
fn an_offer_with_no_attached_terminal_is_refused() {
    let session = RunningSession::start_session();
    let (_report_folder, report_path) = create_report_folder();

    let offer_answer = offer_report(&session, &report_path, None);

    let DownloadOfferAnswer::Refused { download_refusal } = offer_answer else {
        panic!("the offer is refused");
    };
    assert_eq!(download_refusal, DownloadRefusal::NoClientCanReceive);
}

#[test]
fn an_offer_to_a_terminal_of_this_account_answers_already_here() {
    let session = RunningSession::start_session();
    let local_client = attach_test_client(&session);
    let (_report_folder, report_path) = create_report_folder();

    let offer_answer = offer_report(&session, &report_path, Some(local_client.client_id));

    assert!(
        matches!(offer_answer, DownloadOfferAnswer::AlreadyHere),
        "the offer answers AlreadyHere"
    );
}

#[test]
fn an_offer_to_a_terminal_on_another_machine_names_it_and_reads_its_decline() {
    let session = RunningSession::start_session();
    let (mut remote_connection, remote_client_id) = attach_remote_terminal(&session);
    let (_report_folder, report_path) = create_report_folder();

    let offer_answer = offer_report(&session, &report_path, Some(remote_client_id));
    let DownloadOfferAnswer::Offered {
        offer_connection,
        receiving_client_label,
        total_byte_count,
    } = offer_answer
    else {
        panic!("the offer is taken");
    };
    assert_eq!(receiving_client_label, "alice");
    assert_eq!(total_byte_count, 6);

    remote_connection
        .send(&IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::DeclineDownload {
                download_id: build_download_id(),
                receive_failure: None,
            },
        })
        .expect("send the decline");

    let (_, offer_update) = read_offer_update_within_wait(offer_connection);
    assert_eq!(offer_update, DownloadOfferUpdate::Declined);
}

#[test]
fn a_dropped_link_tells_the_caller_the_terminal_is_away_and_an_ended_grant_ends_the_offer() {
    let session = RunningSession::start_session();
    let (remote_connection, remote_client_id) = attach_remote_terminal(&session);
    let (_report_folder, report_path) = create_report_folder();
    let DownloadOfferAnswer::Offered {
        offer_connection, ..
    } = offer_report(&session, &report_path, Some(remote_client_id))
    else {
        panic!("the offer is taken");
    };

    drop(remote_connection);

    let (offer_connection, offer_update) = read_offer_update_within_wait(offer_connection);
    assert_eq!(offer_update, DownloadOfferUpdate::ReceiverAway);

    let mut local_connection = open_session_connection(&session.load_session_endpoint());
    let grant_end_answer = send_alice_grant_end(&mut local_connection);

    assert_eq!(grant_end_answer, IpcResult::RemoteGrantsEnded);
    let (_, offer_update) = read_offer_update_within_wait(offer_connection);
    assert_eq!(offer_update, DownloadOfferUpdate::ReceiverLeft);
}

#[test]
fn a_caller_on_another_machine_cannot_end_grants() {
    let session = RunningSession::start_session();
    let mut remote_connection = open_remote_connection(&session);

    let grant_end_answer = send_alice_grant_end(&mut remote_connection);

    assert_eq!(
        grant_end_answer,
        IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::RequestFailed,
            message: "only the router of this account ends grants".to_string(),
        })
    );
}
