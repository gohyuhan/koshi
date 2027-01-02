//! Pane downloads over the control socket, against the real dispatcher: an
//! offer reaches the terminal it names, the terminal opens it on a transfer
//! connection and saves it, and the caller reads each step. Also a second
//! transfer connection of that terminal that takes the download over, the
//! decline,
//! the withdrawal, the refusals, and the script download that resumes a held
//! prefix.

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{
    attach_test_client, get_seeded_tab_and_pane_ids, open_session_connection,
    open_session_connection_as, read_session_frames_until, serve_test_session, TEST_VIEWPORT_SIZE,
};
use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::ids::{ClientId, PaneId, SessionId};
use koshi_ipc::error::IpcError;
use koshi_ipc::event::{HeldDownloadOffer, SessionEvent};
use koshi_ipc::protocol::{
    ConnectionToken, IpcRequest, IpcRequestKind, IpcResponse, IpcResult, RemoteCaller,
};
use koshi_ipc::transfer::{
    DownloadOfferUpdate, DownloadRefusal, HeldPrefix, OsFamily, Sha256Digest, TransferEntry,
    TransferEntryKind, TransferFailure, TransferId, TransferReceiverFrame, TransferSenderFrame,
};
use koshi_ipc::transport::{Connection, ReceivedFrame, WorkProgress};
use koshi_runtime::runtime::painted_update::SessionFrame;
use koshi_runtime::transfer_receiver::{receive_transfer_files, ReceivingFile};
use koshi_test_support::fixtures::send_committed_request;
use sha2::Digest;

/// The download id of every test: 32 bytes of `1`.
fn build_download_id() -> TransferId {
    TransferId::from_bytes([1; 32])
}

/// A caller on another machine named `granted_identity`, whose grant reaches
/// the whole machine when `has_whole_machine_grant` is set, presenting the
/// transfer ticket `transfer_ticket_secret`.
fn build_remote_caller(
    granted_identity: &str,
    has_whole_machine_grant: bool,
    transfer_ticket_secret: Option<&str>,
) -> RemoteCaller {
    RemoteCaller {
        granted_identity: granted_identity.to_string(),
        grant_token_hash: "b".repeat(64),
        has_whole_machine_grant,
        transfer_ticket: transfer_ticket_secret.map(ConnectionToken::from_secret),
        grant_expires_at: None,
    }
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

/// Attach `alice`, a terminal on another machine whose grant reaches the
/// whole machine and whose ticket is `laptop-ticket`. Returns its attached
/// connection and its id.
fn attach_laptop(runtime_directory: &Path, session_id: SessionId) -> (Connection, ClientId) {
    let mut laptop_connection = open_session_connection_as(
        runtime_directory,
        session_id,
        Some(build_remote_caller("alice", true, Some("laptop-ticket"))),
    );
    let attached_laptop = attach_test_client(&mut laptop_connection, 2, TEST_VIEWPORT_SIZE);
    (laptop_connection, attached_laptop.client_id)
}

/// Commit an `OfferDownload` of `source_paths` from `pane_id` to
/// `receiving_client_id` on a fresh connection of this machine, and hand back
/// the connection and the answer.
fn send_offer(
    runtime_directory: &Path,
    session_id: SessionId,
    pane_id: PaneId,
    source_paths: Vec<String>,
    receiving_client_id: Option<ClientId>,
) -> (Connection, IpcResult) {
    let mut cli_connection = open_session_connection(runtime_directory, session_id);
    send_committed_request(
        &mut cli_connection,
        IpcRequest {
            request_id: 2,
            request_kind: IpcRequestKind::OfferDownload {
                download_id: build_download_id(),
                pane_id,
                source_paths,
                receiving_client_id,
            },
        },
    );
    let offer_response: IpcResponse = cli_connection.recv().expect("the offer is answered");
    assert_eq!(offer_response.request_id, Some(2));
    (cli_connection, offer_response.answer_result)
}

/// Read the laptop's stream until the frame that brings its offer, and check
/// the offer. The frame is a [`SessionEvent::DownloadOffered`], or the
/// [`SessionEvent::Resync`] of a terminal whose attach answer the session did
/// not know as read when the offer came.
fn read_offer_frame(laptop_connection: Connection) -> Connection {
    let (laptop_viewer, session_frames) =
        read_session_frames_until(laptop_connection, |session_frame| match session_frame {
            SessionFrame::Event(SessionEvent::DownloadOffered { .. }) => true,
            SessionFrame::Event(SessionEvent::Resync {
                download_offers, ..
            }) => !download_offers.is_empty(),
            _ => false,
        });
    let download_offers = match session_frames.last() {
        Some(SessionFrame::Event(SessionEvent::DownloadOffered {
            download_id,
            offer_summary,
        })) => vec![HeldDownloadOffer {
            download_id: *download_id,
            offer_summary: offer_summary.clone(),
        }],
        Some(SessionFrame::Event(SessionEvent::Resync {
            download_offers, ..
        })) => download_offers.clone(),
        _ => panic!("the last frame brings the offer"),
    };
    assert_eq!(
        download_offers,
        vec![HeldDownloadOffer {
            download_id: build_download_id(),
            offer_summary: DownloadOfferSummary {
                first_entry_name: "report.pdf".to_string(),
                top_level_entry_count: 1,
                total_byte_count: 6,
            },
        }]
    );
    laptop_viewer.ipc_connection
}

/// Send `request_kind` under request id `3` on `connection` and hand back
/// its answer.
fn exchange_request(connection: &mut Connection, request_kind: IpcRequestKind) -> IpcResult {
    connection
        .send(&IpcRequest {
            request_id: 3,
            request_kind,
        })
        .expect("send the request");
    let response: IpcResponse = connection.recv().expect("the request is answered");
    assert_eq!(response.request_id, Some(3));
    response.answer_result
}

/// The single entry of `transfer_entries`, the 6-byte file `report.pdf`.
fn take_report_entry(transfer_entries: &[TransferEntry]) -> TransferEntry {
    let [report_entry] = transfer_entries else {
        panic!("expected one entry, got {transfer_entries:?}");
    };
    assert_eq!(report_entry.relative_path, "report.pdf");
    assert_eq!(report_entry.entry_kind, TransferEntryKind::File);
    assert_eq!(report_entry.byte_count, 6);
    report_entry.clone()
}

/// The single file entry of an answer that opened `report.pdf`, with its
/// held byte counts.
fn take_opened_report(answer_result: IpcResult) -> (TransferEntry, Vec<u64>) {
    let IpcResult::DownloadOpened {
        transfer_entries,
        held_byte_count_by_entry,
    } = answer_result
    else {
        panic!("expected DownloadOpened, got {answer_result:?}");
    };
    (
        take_report_entry(&transfer_entries),
        held_byte_count_by_entry,
    )
}

/// The single file entry of an answer that listed `report.pdf` and named
/// this system's [`OsFamily`].
fn take_listed_report(answer_result: IpcResult) -> TransferEntry {
    let IpcResult::DownloadListed {
        transfer_entries,
        session_os_family,
    } = answer_result
    else {
        panic!("expected DownloadListed, got {answer_result:?}");
    };
    assert_eq!(session_os_family, OsFamily::get_own());
    take_report_entry(&transfer_entries)
}

/// Send `request_kind`, a `RequestDownload` of `report.pdf`, on
/// `connection`, write `held_prefixes` after its `DownloadListed`, and hand
/// back the listed entry with the held byte counts `HeldBytesAccepted`
/// names.
fn exchange_held_prefixes(
    connection: &mut Connection,
    request_kind: IpcRequestKind,
    held_prefixes: Vec<HeldPrefix>,
) -> (TransferEntry, Vec<u64>) {
    let report_entry = take_listed_report(exchange_request(connection, request_kind));
    connection
        .send(&TransferReceiverFrame::HeldPrefixes { held_prefixes })
        .expect("send the held prefixes");
    let accepted_frame: TransferSenderFrame = connection.recv().expect("the accepted counts");
    let TransferSenderFrame::HeldBytesAccepted {
        held_byte_count_by_entry,
    } = accepted_frame
    else {
        panic!("expected HeldBytesAccepted, got {accepted_frame:?}");
    };
    (report_entry, held_byte_count_by_entry)
}

/// Receive the bytes of `report_entry` on `transfer_connection` into
/// `saved_path`, holding `held_bytes` already, and finish the download as
/// saved under `report.pdf`.
fn receive_report(
    transfer_connection: Connection,
    report_entry: TransferEntry,
    saved_path: &Path,
    held_bytes: &[u8],
) {
    std::fs::write(saved_path, held_bytes).expect("write the held bytes");
    let mut receiving_file_by_entry_index = HashMap::from([(
        0,
        ReceivingFile::from_path(
            saved_path.to_path_buf(),
            held_bytes.len() as u64,
            &WorkProgress::default(),
        )
        .expect("a receiving file"),
    )]);
    let (mut frame_reader, mut frame_writer) = transfer_connection.split();
    assert_eq!(
        receive_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &[report_entry],
            &mut receiving_file_by_entry_index,
            &WorkProgress::default(),
            |_| {},
        ),
        Ok(())
    );
    frame_writer
        .send(&TransferReceiverFrame::DownloadFinished {
            saved_names: vec!["report.pdf".to_string()],
        })
        .expect("send the finish frame");
}

#[test]
fn a_pane_download_reaches_the_named_terminal_and_the_caller_reads_each_step() {
    let (_, _, ()) = serve_test_session("pd-saved", |runtime_directory, session_id, _| {
        let (_, pane_id) = get_seeded_tab_and_pane_ids(&runtime_directory, session_id);
        let (_report_folder, report_path) = create_report_folder();
        let save_folder = tempfile::tempdir().expect("a temporary folder");
        let (laptop_connection, laptop_client_id) = attach_laptop(&runtime_directory, session_id);

        let (mut cli_connection, offer_answer) = send_offer(
            &runtime_directory,
            session_id,
            pane_id,
            vec![report_path],
            Some(laptop_client_id),
        );
        assert_eq!(
            offer_answer,
            IpcResult::DownloadOffered {
                receiving_client_label: "alice".to_string(),
                total_byte_count: 6,
            }
        );
        let laptop_connection = read_offer_frame(laptop_connection);
        let mut transfer_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, Some("laptop-ticket"))),
        );
        let (report_entry, held_byte_count_by_entry) = take_opened_report(exchange_request(
            &mut transfer_connection,
            IpcRequestKind::OpenDownload {
                download_id: build_download_id(),
                held_byte_count_by_entry: Vec::new(),
                link_timeout_ms: None,
            },
        ));
        assert_eq!(held_byte_count_by_entry, vec![0]);
        let saved_path = save_folder.path().join("report.pdf");
        receive_report(transfer_connection, report_entry, &saved_path, b"");

        let mut offer_updates: Vec<DownloadOfferUpdate> = Vec::new();
        while !matches!(
            offer_updates.last(),
            Some(DownloadOfferUpdate::Saved { .. })
        ) {
            offer_updates.push(cli_connection.recv().expect("an offer update"));
        }
        let saved_update = DownloadOfferUpdate::Saved {
            saved_names: vec!["report.pdf".to_string()],
        };
        let each_count_written = vec![
            DownloadOfferUpdate::Accepted,
            DownloadOfferUpdate::Progress { held_byte_count: 0 },
            DownloadOfferUpdate::Progress { held_byte_count: 6 },
            saved_update.clone(),
        ];
        let last_count_written = vec![
            DownloadOfferUpdate::Accepted,
            DownloadOfferUpdate::Progress { held_byte_count: 6 },
            saved_update,
        ];
        assert!(
            offer_updates == each_count_written || offer_updates == last_count_written,
            "{offer_updates:?}"
        );
        assert_eq!(
            std::fs::read(&saved_path).expect("the saved file"),
            b"report"
        );
        (vec![laptop_connection, cli_connection], ())
    });
}

#[test]
fn a_second_transfer_connection_of_the_terminal_takes_over_the_download() {
    let (_, _, ()) = serve_test_session("pd-take-over", |runtime_directory, session_id, _| {
        let (_, pane_id) = get_seeded_tab_and_pane_ids(&runtime_directory, session_id);
        let (_report_folder, report_path) = create_report_folder();
        let save_folder = tempfile::tempdir().expect("a temporary folder");
        let (laptop_connection, laptop_client_id) = attach_laptop(&runtime_directory, session_id);
        let (mut cli_connection, _) = send_offer(
            &runtime_directory,
            session_id,
            pane_id,
            vec![report_path],
            Some(laptop_client_id),
        );
        let laptop_connection = read_offer_frame(laptop_connection);
        let open_request = || IpcRequestKind::OpenDownload {
            download_id: build_download_id(),
            held_byte_count_by_entry: Vec::new(),
            link_timeout_ms: None,
        };
        let mut first_transfer_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, Some("laptop-ticket"))),
        );
        let _ = take_opened_report(exchange_request(
            &mut first_transfer_connection,
            open_request(),
        ));

        let mut second_transfer_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, Some("laptop-ticket"))),
        );
        let (report_entry, held_byte_count_by_entry) = take_opened_report(exchange_request(
            &mut second_transfer_connection,
            open_request(),
        ));
        assert_eq!(held_byte_count_by_entry, vec![0]);
        let (mut first_frame_reader, _first_frame_writer) = first_transfer_connection.split();
        first_frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(5)));
        let mut first_frame_count = 0;
        let first_end = loop {
            match first_frame_reader.recv_message_or_binary::<TransferSenderFrame>() {
                Ok(_) => first_frame_count += 1,
                Err(receive_error) => break receive_error,
            }
        };
        assert!(matches!(first_end, IpcError::Disconnected), "{first_end:?}");
        assert!(first_frame_count <= 2, "{first_frame_count}");
        let saved_path = save_folder.path().join("report.pdf");
        receive_report(second_transfer_connection, report_entry, &saved_path, b"");

        let mut offer_updates: Vec<DownloadOfferUpdate> = Vec::new();
        while !matches!(
            offer_updates.last(),
            Some(DownloadOfferUpdate::Saved { .. })
        ) {
            offer_updates.push(cli_connection.recv().expect("an offer update"));
        }
        assert_eq!(
            offer_updates
                .iter()
                .filter(|offer_update| **offer_update == DownloadOfferUpdate::Accepted)
                .count(),
            2,
            "{offer_updates:?}"
        );
        assert_eq!(
            offer_updates.last(),
            Some(&DownloadOfferUpdate::Saved {
                saved_names: vec!["report.pdf".to_string()],
            })
        );
        assert_eq!(
            std::fs::read(&saved_path).expect("the saved file"),
            b"report"
        );
        (vec![laptop_connection, cli_connection], ())
    });
}

#[test]
fn a_decline_on_the_terminal_reaches_the_caller() {
    let (_, _, ()) = serve_test_session("pd-declined", |runtime_directory, session_id, _| {
        let (_, pane_id) = get_seeded_tab_and_pane_ids(&runtime_directory, session_id);
        let (_report_folder, report_path) = create_report_folder();
        let (laptop_connection, laptop_client_id) = attach_laptop(&runtime_directory, session_id);
        let (mut cli_connection, _) = send_offer(
            &runtime_directory,
            session_id,
            pane_id,
            vec![report_path],
            Some(laptop_client_id),
        );
        let mut laptop_connection = read_offer_frame(laptop_connection);

        laptop_connection
            .send(&IpcRequest {
                request_id: 4,
                request_kind: IpcRequestKind::DeclineDownload {
                    download_id: build_download_id(),
                    receive_failure: None,
                },
            })
            .expect("send the decline");

        assert_eq!(
            cli_connection
                .recv::<DownloadOfferUpdate>()
                .expect("an offer update"),
            DownloadOfferUpdate::Declined
        );
        (vec![laptop_connection, cli_connection], ())
    });
}

#[test]
fn a_caller_that_goes_away_withdraws_the_offer_from_the_terminal() {
    let (_, _, ()) = serve_test_session("pd-withdrawn", |runtime_directory, session_id, _| {
        let (_, pane_id) = get_seeded_tab_and_pane_ids(&runtime_directory, session_id);
        let (_report_folder, report_path) = create_report_folder();
        let (laptop_connection, laptop_client_id) = attach_laptop(&runtime_directory, session_id);
        let (cli_connection, _) = send_offer(
            &runtime_directory,
            session_id,
            pane_id,
            vec![report_path],
            Some(laptop_client_id),
        );
        let laptop_connection = read_offer_frame(laptop_connection);

        drop(cli_connection);

        let (laptop_viewer, session_frames) =
            read_session_frames_until(laptop_connection, |session_frame| {
                matches!(
                    session_frame,
                    SessionFrame::Event(SessionEvent::DownloadOfferWithdrawn { .. })
                )
            });
        let Some(SessionFrame::Event(withdrawal_event)) = session_frames.last() else {
            panic!("the last frame is an event");
        };
        assert_eq!(
            withdrawal_event,
            &SessionEvent::DownloadOfferWithdrawn {
                download_id: build_download_id(),
            }
        );
        (vec![laptop_viewer.ipc_connection], ())
    });
}

#[test]
fn an_offer_from_another_machine_or_with_a_relative_path_is_refused() {
    let (_, _, ()) = serve_test_session("pd-refused", |runtime_directory, session_id, _| {
        let (_, pane_id) = get_seeded_tab_and_pane_ids(&runtime_directory, session_id);
        let mut remote_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, None)),
        );
        remote_connection
            .send(&IpcRequest {
                request_id: 3,
                request_kind: IpcRequestKind::Prepare(Box::new(IpcRequestKind::OfferDownload {
                    download_id: build_download_id(),
                    pane_id,
                    source_paths: vec!["/home/user/report.pdf".to_string()],
                    receiving_client_id: None,
                })),
            })
            .expect("send the Prepare");
        let remote_answer: IpcResponse = remote_connection.recv().expect("the Prepare is answered");
        assert_eq!(
            remote_answer,
            IpcResponse {
                request_id: Some(3),
                answer_result: IpcResult::DownloadRefused {
                    download_refusal: DownloadRefusal::NotAllowed,
                },
            }
        );

        let (_, relative_answer) = send_offer(
            &runtime_directory,
            session_id,
            pane_id,
            vec!["report.pdf".to_string()],
            None,
        );
        assert_eq!(
            relative_answer,
            IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::PathsRefused {
                    error_detail: "report.pdf is not an absolute path".to_string(),
                },
            }
        );
        (Vec::new(), ())
    });
}

#[test]
fn an_open_from_a_one_session_grant_or_another_terminal_is_refused() {
    let (_, _, ()) = serve_test_session("pd-open-refused", |runtime_directory, session_id, _| {
        let (_, pane_id) = get_seeded_tab_and_pane_ids(&runtime_directory, session_id);
        let (_report_folder, report_path) = create_report_folder();
        let (laptop_connection, laptop_client_id) = attach_laptop(&runtime_directory, session_id);
        let mut desk_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("carol", true, Some("desk-ticket"))),
        );
        let _attached_desk = attach_test_client(&mut desk_connection, 2, TEST_VIEWPORT_SIZE);
        let (cli_connection, _) = send_offer(
            &runtime_directory,
            session_id,
            pane_id,
            vec![report_path],
            Some(laptop_client_id),
        );
        let open_request = || IpcRequestKind::OpenDownload {
            download_id: build_download_id(),
            held_byte_count_by_entry: Vec::new(),
            link_timeout_ms: None,
        };

        let mut one_session_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", false, Some("laptop-ticket"))),
        );
        assert_eq!(
            exchange_request(&mut one_session_connection, open_request()),
            IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::NotAllowed,
            }
        );
        let mut desk_transfer_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("carol", true, Some("desk-ticket"))),
        );
        assert_eq!(
            exchange_request(&mut desk_transfer_connection, open_request()),
            IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::OfferForAnotherClient,
            }
        );
        (vec![laptop_connection, desk_connection, cli_connection], ())
    });
}

#[test]
fn a_script_download_resumes_a_held_prefix_whose_bytes_match() {
    let (_, _, ()) = serve_test_session("pd-prefix", |runtime_directory, session_id, _| {
        let (_report_folder, report_path) = create_report_folder();
        let save_folder = tempfile::tempdir().expect("a temporary folder");
        let held_prefix = |prefix_bytes: &[u8]| HeldPrefix {
            entry_index: 0,
            held_byte_count: prefix_bytes.len() as u64,
            prefix_sha256: Sha256Digest::from_hasher(
                sha2::Sha256::new().chain_update(prefix_bytes),
            ),
        };
        let request_download = || IpcRequestKind::RequestDownload {
            download_id: build_download_id(),
            remote_paths: vec![report_path.clone()],
            link_timeout_ms: None,
        };

        let mut one_session_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", false, None)),
        );
        assert_eq!(
            exchange_request(&mut one_session_connection, request_download()),
            IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::NotAllowed,
            }
        );
        let mut changed_prefix_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, None)),
        );
        let (_, changed_held_byte_counts) = exchange_held_prefixes(
            &mut changed_prefix_connection,
            request_download(),
            vec![held_prefix(b"xyz")],
        );
        assert_eq!(changed_held_byte_counts, vec![0]);
        let mut failing_viewer_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, None)),
        );
        take_listed_report(exchange_request(
            &mut failing_viewer_connection,
            request_download(),
        ));
        failing_viewer_connection
            .send(&TransferReceiverFrame::TransferFailed {
                transfer_failure: TransferFailure::NoDownloadFolder,
            })
            .expect("send the failure");
        let failing_viewer_end = failing_viewer_connection.recv::<TransferSenderFrame>();
        assert!(
            matches!(failing_viewer_end, Err(IpcError::Disconnected)),
            "{failing_viewer_end:?}"
        );
        let mut script_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, None)),
        );
        let (report_entry, held_byte_count_by_entry) = exchange_held_prefixes(
            &mut script_connection,
            request_download(),
            vec![held_prefix(b"rep")],
        );
        assert_eq!(held_byte_count_by_entry, vec![3]);
        let saved_path = save_folder.path().join("report.pdf");
        receive_report(script_connection, report_entry, &saved_path, b"rep");

        assert_eq!(
            std::fs::read(&saved_path).expect("the saved file"),
            b"report"
        );
        (vec![changed_prefix_connection], ())
    });
}

#[test]
fn a_requested_download_naming_a_link_timeout_writes_keepalive_frames_while_the_caller_is_silent_and_reads_past_the_callers(
) {
    let (_, _, ()) = serve_test_session("pd-keepalive", |runtime_directory, session_id, _| {
        let (_report_folder, report_path) = create_report_folder();
        let script_connection = open_session_connection_as(
            &runtime_directory,
            session_id,
            Some(build_remote_caller("alice", true, None)),
        );
        let (mut frame_reader, mut frame_writer) = script_connection.split();
        frame_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
        frame_writer
            .send(&IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::RequestDownload {
                    download_id: build_download_id(),
                    remote_paths: vec![report_path],
                    link_timeout_ms: Some(1000),
                },
            })
            .expect("send the request");
        let listed_answer = loop {
            match frame_reader
                .recv_message_or_binary::<IpcResponse>()
                .expect("read the listing")
            {
                ReceivedFrame::Message(listed_answer) => break listed_answer,
                ReceivedFrame::Binary(keepalive_bytes) => {
                    assert_eq!(keepalive_bytes, Vec::<u8>::new())
                }
            }
        };
        take_listed_report(listed_answer.answer_result);

        for keepalive_number in 1..=2 {
            assert_eq!(
                frame_reader
                    .recv_message_or_binary::<TransferSenderFrame>()
                    .unwrap_or_else(|read_error| {
                        panic!("keepalive frame {keepalive_number}: {read_error}")
                    }),
                ReceivedFrame::Binary(Vec::new())
            );
        }
        frame_writer
            .send_binary(&[])
            .expect("send a keepalive frame");
        frame_writer
            .send(&TransferReceiverFrame::HeldPrefixes {
                held_prefixes: Vec::new(),
            })
            .expect("send the held prefixes");
        frame_reader.skip_keepalive_frames(&WorkProgress::default());
        assert_eq!(
            frame_reader
                .recv::<TransferSenderFrame>()
                .expect("read the accepted counts"),
            TransferSenderFrame::HeldBytesAccepted {
                held_byte_count_by_entry: vec![0],
            }
        );
        (Vec::new(), ())
    });
}
