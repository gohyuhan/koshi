//! The download requests a control connection serves.
//!
//! - `OfferDownload`, committed after a `Prepare`: the session walks the
//!   paths `koshi download` named, the dispatcher offers them to one attached
//!   terminal, and the connection then carries that offer's updates alone.
//! - `OpenDownload`: the terminal an offer was made to opens it on a transfer
//!   connection, and the connection then carries the offer's bytes.
//! - `RequestDownload`: a caller on another machine whose grant reaches the
//!   whole machine names paths, the session lists their entries, the caller
//!   names what it holds of each file, and the connection then carries their
//!   bytes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::ids::{ClientId, PaneId};
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::handshake::Handshake;
use koshi_ipc::protocol::{IpcErrorCode, IpcErrorPayload, IpcResponse, IpcResult};
use koshi_ipc::transfer::{
    DownloadOfferUpdate, DownloadRefusal, OsFamily, TransferEntryKind, TransferFailure, TransferId,
    TransferReceiverFrame, TransferSenderFrame, TransferStop,
};
use koshi_ipc::transport::{Connection, FrameReader, FrameWriter, WorkProgress};
use serde::de::IgnoredAny;

use super::{request_dispatcher_response, Intake, ServedConnection};
use crate::runtime::command::download_offer::{
    DownloadOfferRequest, DownloadTransferEnd, PendingOfferProgress, SharedOfferBinding,
};
use crate::runtime::event::RuntimeEvent;
use crate::transfer_inventory::{
    build_transfer_inventory, TransferInventory, TransferInventoryError,
};
use crate::transfer_sender::{
    compute_held_byte_count_by_entry, send_transfer_files, FinishedTransfer, TransferSendError,
};

/// The number the next `OfferDownload` connection draws for its binding.
static NEXT_OFFER_BINDING_ID: AtomicU64 = AtomicU64::new(1);

/// What the opening step of a download request left the connection with.
pub(super) enum DownloadOpening<Opened> {
    /// The answer to write. An `OfferDownload` connection keeps serving after
    /// it, and a transfer connection closes.
    Answered(Box<IpcResponse>),
    /// The request opened: the connection carries it alone from here.
    Opened(Opened),
    /// The connection ends: the dispatcher is gone, the session restarts, or
    /// a write failed.
    ConnectionEnds,
}

/// An offer the dispatcher took, whose `DownloadOffered` answer is written.
pub(super) struct BoundOffer {
    /// The id of the offer.
    download_id: TransferId,
    /// The number this connection drew for its binding.
    offer_binding_id: u64,
    /// Where the offer's updates arrive.
    update_receiver: Receiver<DownloadOfferUpdate>,
    /// The latest held byte count this connection has not written yet.
    pending_progress: PendingOfferProgress,
}

/// A requested download whose `DownloadListed` answer is written.
pub(super) struct ListedDownload {
    /// The id of the download.
    download_id: TransferId,
    /// The files the answer listed.
    transfer_inventory: TransferInventory,
}

/// A download whose `DownloadOpened` answer or `HeldBytesAccepted` frame
/// is written.
pub(super) struct OpenedTransfer {
    /// The id of the download.
    download_id: TransferId,
    /// The files to send.
    transfer_inventory: Arc<TransferInventory>,
    /// The bytes the receiver holds of each entry, in entry order.
    held_byte_count_by_entry: Vec<u64>,
    /// Stopped once the offer ends, or once another transfer connection takes
    /// the offer over. A requested download is never stopped.
    transfer_stop: Arc<TransferStop>,
    /// The offer the download belongs to, or `None` for a requested
    /// download.
    offer_binding: Option<SharedOfferBinding>,
}

/// A refusal answer to `request_id`.
fn build_download_refusal(
    request_id: Option<u64>,
    download_refusal: DownloadRefusal,
) -> IpcResponse {
    IpcResponse {
        request_id,
        answer_result: IpcResult::DownloadRefused { download_refusal },
    }
}

/// Why the paths of a download give no files to send.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum DownloadPathsError {
    /// A path is not absolute.
    #[error("{source_path} is not an absolute path")]
    NotAbsolute {
        /// The path, filtered by [`sanitize_reported_text`].
        source_path: String,
    },
    /// The walk failed.
    #[error("{0}")]
    Walk(TransferInventoryError),
}

impl DownloadPathsError {
    /// The failure that ends an offer whose paths gave files when it was
    /// made and give this error when its download opens: the path the error
    /// names, or the first of `source_paths` when it names none, as
    /// [`TransferFailure::SourceUnreadable`] for a path that cannot be read,
    /// and as [`TransferFailure::SourceChanged`] otherwise.
    fn compute_changed_paths_failure(self, source_paths: &[String]) -> TransferFailure {
        let first_source_path = || {
            source_paths
                .first()
                .map(|source_path| sanitize_reported_text(source_path))
                .unwrap_or_default()
        };
        let relative_path = match self {
            DownloadPathsError::Walk(TransferInventoryError::Unreadable {
                local_path,
                error_detail,
            }) => {
                return TransferFailure::SourceUnreadable {
                    relative_path: local_path,
                    error_detail,
                }
            }
            DownloadPathsError::NotAbsolute { source_path } => source_path,
            DownloadPathsError::Walk(
                TransferInventoryError::NotFileOrFolder { local_path }
                | TransferInventoryError::NoName { local_path },
            ) => local_path,
            DownloadPathsError::Walk(TransferInventoryError::PathRefused {
                relative_path, ..
            }) => relative_path,
            DownloadPathsError::Walk(
                TransferInventoryError::TooManyEntries
                | TransferInventoryError::InvalidEntries { .. }
                | TransferInventoryError::ListTooLarge
                | TransferInventoryError::Stopped,
            ) => first_source_path(),
        };
        TransferFailure::SourceChanged { relative_path }
    }
}

/// The files at `source_paths`, each absolute, and what an offer of them
/// holds. `work_progress` gets a step for each entry walked
/// ([`build_transfer_inventory`]).
///
/// # Errors
/// [`DownloadPathsError`]: a relative path, or a walk that fails, such as
/// for no path at all.
pub(super) fn walk_offered_paths(
    source_paths: &[String],
    work_progress: &WorkProgress,
) -> Result<(TransferInventory, DownloadOfferSummary), DownloadPathsError> {
    let mut local_paths = Vec::with_capacity(source_paths.len());
    for source_path in source_paths {
        let local_path = PathBuf::from(source_path);
        if !local_path.is_absolute() {
            return Err(DownloadPathsError::NotAbsolute {
                source_path: sanitize_reported_text(source_path),
            });
        }
        local_paths.push(local_path);
    }
    let transfer_inventory =
        build_transfer_inventory(&local_paths, &AtomicBool::new(false), work_progress)
            .map_err(DownloadPathsError::Walk)?;
    let first_entry = transfer_inventory
        .list_transfer_entries()
        .first()
        .expect("a built inventory holds at least one entry");
    let offer_summary = DownloadOfferSummary {
        first_entry_name: first_entry.relative_path.clone(),
        top_level_entry_count: u32::try_from(local_paths.len()).unwrap_or(u32::MAX),
        total_byte_count: transfer_inventory.get_total_byte_count(),
    };
    Ok((transfer_inventory, offer_summary))
}

/// Open a committed `OfferDownload` read as `request_id` on `connection`.
///
/// 1. The paths are walked ([`walk_offered_paths`]). A walk that fails
///    answers [`DownloadRefusal::PathsRefused`].
/// 2. The dispatcher takes the offer
///    ([`Server::offer_download`](crate::server::Server::offer_download)).
///    Every answer other than `DownloadOffered` is the answer to write.
/// 3. The `DownloadOffered` answer is written here. A write that fails
///    withdraws the offer.
#[allow(clippy::too_many_arguments)]
pub(super) fn open_download_offer(
    connection: &mut Connection,
    request_id: Option<u64>,
    download_id: TransferId,
    pane_id: PaneId,
    source_paths: Vec<String>,
    receiving_client_id: Option<ClientId>,
    connection_intake: &Intake,
    inbox_sender: &Sender<RuntimeEvent>,
) -> DownloadOpening<BoundOffer> {
    let (transfer_inventory, offer_summary) =
        match walk_offered_paths(&source_paths, &WorkProgress::default()) {
            Ok(walked_paths) => walked_paths,
            Err(paths_error) => {
                return DownloadOpening::Answered(Box::new(build_download_refusal(
                    request_id,
                    DownloadRefusal::PathsRefused {
                        error_detail: paths_error.to_string(),
                    },
                )))
            }
        };
    let (update_sender, update_receiver) = mpsc::channel();
    let pending_progress = PendingOfferProgress::default();
    let offer_binding_id = NEXT_OFFER_BINDING_ID.fetch_add(1, Ordering::Relaxed);
    let dispatch_response = request_dispatcher_response(
        connection_intake,
        inbox_sender,
        connection,
        request_id,
        |response_sender| RuntimeEvent::IpcOfferDownload {
            download_offer_request: Box::new(DownloadOfferRequest {
                download_id,
                pane_id,
                source_paths,
                receiving_client_id,
                transfer_inventory: Arc::new(transfer_inventory),
                offer_summary,
                offer_binding_id,
                update_sender,
                pending_progress: pending_progress.clone(),
                response_sender,
            }),
        },
    );
    let Some(answer_result) = dispatch_response else {
        return DownloadOpening::ConnectionEnds;
    };
    if !matches!(answer_result, IpcResult::DownloadOffered { .. }) {
        return DownloadOpening::Answered(Box::new(IpcResponse {
            request_id,
            answer_result,
        }));
    }
    let offered_answer = IpcResponse {
        request_id,
        answer_result,
    };
    if connection.send(&offered_answer).is_err() {
        let _ = connection_intake.hand_over_event(
            inbox_sender,
            RuntimeEvent::IpcWithdrawDownloadOffer {
                download_id,
                offer_binding_id,
            },
        );
        return DownloadOpening::ConnectionEnds;
    }
    DownloadOpening::Opened(BoundOffer {
        download_id,
        offer_binding_id,
        update_receiver,
        pending_progress,
    })
}

/// Carry the updates of `bound_offer` on `connection` until the offer ends.
///
/// A thread reads `connection`, on which the caller writes nothing. The
/// first frame, end of stream, or fault it reads withdraws the offer
/// ([`RuntimeEvent::IpcWithdrawDownloadOffer`]). This thread writes each
/// update the offer sends, and returns after `Saved`, `Failed`,
/// `Declined` or `ReceiverLeft`, after a write that fails, and once the
/// offer is gone. A `Progress` is written with the count it takes from the
/// offer's [`PendingOfferProgress`], else with its own count.
pub(super) fn stream_download_offer_updates(
    connection: Connection,
    bound_offer: BoundOffer,
    connection_intake: &Arc<Intake>,
    inbox_sender: &Sender<RuntimeEvent>,
) {
    let (mut frame_reader, mut frame_writer) = connection.split();
    let watching_intake = Arc::clone(connection_intake);
    let watching_inbox_sender = inbox_sender.clone();
    let BoundOffer {
        download_id,
        offer_binding_id,
        update_receiver,
        pending_progress,
    } = bound_offer;
    std::thread::spawn(move || {
        let _ = frame_reader.recv::<IgnoredAny>();
        let _ = watching_intake.hand_over_event(
            &watching_inbox_sender,
            RuntimeEvent::IpcWithdrawDownloadOffer {
                download_id,
                offer_binding_id,
            },
        );
    });
    for download_offer_update in update_receiver {
        let download_offer_update = match download_offer_update {
            DownloadOfferUpdate::Progress { held_byte_count } => DownloadOfferUpdate::Progress {
                held_byte_count: pending_progress
                    .take_held_byte_count()
                    .unwrap_or(held_byte_count),
            },
            download_offer_update => download_offer_update,
        };
        let is_last_update = !matches!(
            download_offer_update,
            DownloadOfferUpdate::Accepted
                | DownloadOfferUpdate::Progress { .. }
                | DownloadOfferUpdate::ReceiverAway
                | DownloadOfferUpdate::ReceiverReturned { .. }
        );
        if frame_writer.send(&download_offer_update).is_err() || is_last_update {
            return;
        }
    }
}

/// Open the `OpenDownload` read as `request_id` on the connection that
/// `frame_writer` writes.
///
/// 1. A caller that is not on another machine, whose grant does not reach
///    the whole machine, or whose Hello carried no transfer ticket, is
///    answered [`DownloadRefusal::NotAllowed`].
/// 2. The dispatcher opens the offer for `served_connection`
///    ([`Server::open_download`](crate::server::Server::open_download)). Its
///    refusal is the answer to write. The offer's transfer stop then holds
///    both directions of `served_connection`
///    ([`TransferStop::register_attempt_connection_closer`]): once the offer
///    ends, or another transfer connection takes it over, this connection
///    closes in both directions.
/// 3. An offer a restart kept, that no `koshi download` bound to since, has
///    its paths walked here. A walk that fails answers
///    [`DownloadRefusal::PathsRefused`] and ends the offer with the failure
///    [`DownloadPathsError::compute_changed_paths_failure`] gives.
/// 4. `held_byte_count_by_entry` must be empty or name each entry, each
///    count at most its entry's size, and `0` for a folder. Other counts are
///    refused with [`IpcErrorCode::RequestFailed`]
///    `the held byte counts do not fit the download's files`.
/// 5. The `DownloadOpened` answer is written here.
///
/// Every step after 2 that does not open the download drops the transfer
/// stop's hold on `served_connection`
/// ([`TransferStop::clear_attempt_connection`]), then tells the dispatcher
/// the transfer ended. `work_progress` gets the steps of the walk of step 3.
#[allow(clippy::too_many_arguments)]
pub(super) fn open_offered_download(
    frame_writer: &mut FrameWriter,
    request_id: Option<u64>,
    download_id: TransferId,
    held_byte_count_by_entry: Vec<u64>,
    handshake: &Handshake,
    served_connection: &ServedConnection,
    inbox_sender: &Sender<RuntimeEvent>,
    work_progress: &WorkProgress,
) -> DownloadOpening<OpenedTransfer> {
    let connection_intake = &served_connection.intake;
    let connection_number = served_connection.connection_number;
    let Some(transfer_ticket) = handshake
        .get_remote_caller()
        .filter(|remote_caller| remote_caller.has_whole_machine_grant)
        .and_then(|remote_caller| remote_caller.transfer_ticket.clone())
    else {
        return DownloadOpening::Answered(Box::new(build_download_refusal(
            request_id,
            DownloadRefusal::NotAllowed,
        )));
    };
    let dispatch_response = request_dispatcher_response(
        connection_intake,
        inbox_sender,
        frame_writer,
        request_id,
        |response_sender| RuntimeEvent::IpcOpenDownload {
            download_id,
            transfer_ticket,
            connection_number,
            response_sender,
        },
    );
    let opened_download = match dispatch_response {
        None => return DownloadOpening::ConnectionEnds,
        Some(Err(download_refusal)) => {
            return DownloadOpening::Answered(Box::new(build_download_refusal(
                request_id,
                download_refusal,
            )))
        }
        Some(Ok(opened_download)) => opened_download,
    };
    let transfer_stop = Arc::clone(&opened_download.transfer_stop);
    transfer_stop.register_attempt_connection_closer(served_connection.connection_closer.clone());
    let report_transfer_end = |download_transfer_end: DownloadTransferEnd| {
        transfer_stop.clear_attempt_connection();
        let _ = connection_intake.hand_over_event(
            inbox_sender,
            RuntimeEvent::IpcDownloadTransferEnded {
                download_id,
                connection_number,
                download_transfer_end,
            },
        );
    };
    let transfer_inventory = match opened_download.transfer_inventory {
        Some(transfer_inventory) => transfer_inventory,
        None => match walk_offered_paths(&opened_download.source_paths, work_progress) {
            Ok((transfer_inventory, _)) => Arc::new(transfer_inventory),
            Err(paths_error) => {
                let error_detail = paths_error.to_string();
                report_transfer_end(DownloadTransferEnd::Failed {
                    transfer_failure: paths_error
                        .compute_changed_paths_failure(&opened_download.source_paths),
                });
                return DownloadOpening::Answered(Box::new(build_download_refusal(
                    request_id,
                    DownloadRefusal::PathsRefused { error_detail },
                )));
            }
        },
    };
    let Some(held_byte_count_by_entry) =
        validate_held_byte_counts(&transfer_inventory, held_byte_count_by_entry)
    else {
        report_transfer_end(DownloadTransferEnd::LinkEnded);
        return DownloadOpening::Answered(Box::new(IpcResponse {
            request_id,
            answer_result: IpcResult::Error(IpcErrorPayload {
                code: IpcErrorCode::RequestFailed,
                message: "the held byte counts do not fit the download's files".to_string(),
            }),
        }));
    };
    let opened_transfer = OpenedTransfer {
        download_id,
        transfer_inventory,
        held_byte_count_by_entry,
        transfer_stop: opened_download.transfer_stop,
        offer_binding: Some(opened_download.offer_binding),
    };
    if write_download_opened(frame_writer, request_id, &opened_transfer).is_err() {
        report_transfer_end(DownloadTransferEnd::LinkEnded);
        return DownloadOpening::ConnectionEnds;
    }
    DownloadOpening::Opened(opened_transfer)
}

/// `held_byte_count_by_entry` as step 4 of [`open_offered_download`]
/// takes it: an empty list as `0` for every entry, or `None` for counts
/// that do not fit `transfer_inventory`.
fn validate_held_byte_counts(
    transfer_inventory: &TransferInventory,
    held_byte_count_by_entry: Vec<u64>,
) -> Option<Vec<u64>> {
    let transfer_entries = transfer_inventory.list_transfer_entries();
    if held_byte_count_by_entry.is_empty() {
        return Some(vec![0; transfer_entries.len()]);
    }
    let is_each_count_valid = held_byte_count_by_entry.len() == transfer_entries.len()
        && held_byte_count_by_entry.iter().zip(transfer_entries).all(
            |(held_byte_count, transfer_entry)| match transfer_entry.entry_kind {
                TransferEntryKind::File => *held_byte_count <= transfer_entry.byte_count,
                TransferEntryKind::Folder => *held_byte_count == 0,
            },
        );
    is_each_count_valid.then_some(held_byte_count_by_entry)
}

/// List the `RequestDownload` read as `request_id` on the connection that
/// `frame_writer` writes.
///
/// 1. A caller that is not on another machine, or whose grant does not
///    reach the whole machine, is answered [`DownloadRefusal::NotAllowed`].
/// 2. Each relative path is joined to `home_directory`, the home folder of
///    the account that runs the session. With no home folder, a relative
///    path answers [`DownloadRefusal::PathsRefused`]
///    `<path> is relative, and this account has no home folder`.
/// 3. The paths are walked ([`walk_offered_paths`]). A walk that fails
///    answers [`DownloadRefusal::PathsRefused`].
/// 4. The `DownloadListed` answer, which names this system's
///    [`OsFamily`], is written here
///    ([`open_listed_download`] reads the caller's next frame).
///
/// `work_progress` gets the steps of the walk.
pub(super) fn list_requested_download(
    frame_writer: &mut FrameWriter,
    request_id: Option<u64>,
    download_id: TransferId,
    remote_paths: &[String],
    handshake: &Handshake,
    home_directory: Option<&Path>,
    work_progress: &WorkProgress,
) -> DownloadOpening<ListedDownload> {
    let has_whole_machine_grant = handshake
        .get_remote_caller()
        .is_some_and(|remote_caller| remote_caller.has_whole_machine_grant);
    if !has_whole_machine_grant {
        return DownloadOpening::Answered(Box::new(build_download_refusal(
            request_id,
            DownloadRefusal::NotAllowed,
        )));
    }
    let mut source_paths = Vec::with_capacity(remote_paths.len());
    for remote_path in remote_paths {
        let remote_path_buf = PathBuf::from(remote_path);
        if remote_path_buf.is_absolute() {
            source_paths.push(remote_path.clone());
            continue;
        }
        let Some(home_directory) = home_directory else {
            return DownloadOpening::Answered(Box::new(build_download_refusal(
                request_id,
                DownloadRefusal::PathsRefused {
                    error_detail: format!(
                        "{} is relative, and this account has no home folder",
                        sanitize_reported_text(remote_path)
                    ),
                },
            )));
        };
        source_paths.push(home_directory.join(remote_path_buf).display().to_string());
    }
    let transfer_inventory = match walk_offered_paths(&source_paths, work_progress) {
        Ok((transfer_inventory, _)) => transfer_inventory,
        Err(paths_error) => {
            return DownloadOpening::Answered(Box::new(build_download_refusal(
                request_id,
                DownloadRefusal::PathsRefused {
                    error_detail: paths_error.to_string(),
                },
            )))
        }
    };
    let listed_answer = IpcResponse {
        request_id,
        answer_result: IpcResult::DownloadListed {
            transfer_entries: transfer_inventory.list_transfer_entries().to_vec(),
            session_os_family: OsFamily::get_own(),
        },
    };
    if frame_writer.send(&listed_answer).is_err() {
        return DownloadOpening::ConnectionEnds;
    }
    DownloadOpening::Opened(ListedDownload {
        download_id,
        transfer_inventory,
    })
}

/// Read what the caller of `listed_download` holds of each file
/// (`HeldPrefixes`) on `frame_reader`, keep the bytes whose first bytes
/// match ([`compute_held_byte_count_by_entry`]), and write
/// `HeldBytesAccepted` with the kept counts on `frame_writer`.
///
/// `None` when the caller's frame is any other frame, such as
/// `TransferFailed`, or the read or the write fails. The connection then
/// ends. `work_progress` gets a step for each block hashed.
pub(super) fn open_listed_download(
    frame_reader: &mut FrameReader,
    frame_writer: &mut FrameWriter,
    listed_download: ListedDownload,
    work_progress: &WorkProgress,
) -> Option<OpenedTransfer> {
    let Ok(TransferReceiverFrame::HeldPrefixes { held_prefixes }) = frame_reader.recv() else {
        return None;
    };
    let held_byte_count_by_entry = compute_held_byte_count_by_entry(
        &listed_download.transfer_inventory,
        &held_prefixes,
        work_progress,
    );
    frame_writer
        .send(&TransferSenderFrame::HeldBytesAccepted {
            held_byte_count_by_entry: held_byte_count_by_entry.clone(),
        })
        .ok()?;
    Some(OpenedTransfer {
        download_id: listed_download.download_id,
        transfer_inventory: Arc::new(listed_download.transfer_inventory),
        held_byte_count_by_entry,
        transfer_stop: Arc::new(TransferStop::default()),
        offer_binding: None,
    })
}

/// Write the `DownloadOpened` answer to `request_id` for `opened_transfer`
/// on `frame_writer`.
///
/// # Errors
/// The write's [`IpcError`](koshi_ipc::error::IpcError).
fn write_download_opened(
    frame_writer: &mut FrameWriter,
    request_id: Option<u64>,
    opened_transfer: &OpenedTransfer,
) -> Result<(), koshi_ipc::error::IpcError> {
    frame_writer.send(&IpcResponse {
        request_id,
        answer_result: IpcResult::DownloadOpened {
            transfer_entries: opened_transfer
                .transfer_inventory
                .list_transfer_entries()
                .to_vec(),
            held_byte_count_by_entry: opened_transfer.held_byte_count_by_entry.clone(),
        },
    })
}

/// Send the bytes of `opened_transfer` on the halves `frame_reader` and
/// `frame_writer` ([`send_transfer_files`]), and log its start and its end
/// with `direction = "download"`.
///
/// For an offer, each `ChunkTaken` goes to the offer's `koshi download`
/// connection as `Progress`, and the dispatcher reads how the transfer of
/// `served_connection` ended
/// ([`RuntimeEvent::IpcDownloadTransferEnded`]). `work_progress` gets a
/// step for each chunk read. A read of the receiver's frames that fails, and
/// a transfer that ends before the receiver's last frame, close both
/// directions of `served_connection` ([`ConnectionCloser::close`]): a chunk
/// write waiting on a receiver that stopped reading ends at once. A stop of
/// the offer ends the transfer the same way. Once the transfer ends, the
/// transfer stop's hold on `served_connection` is dropped
/// ([`TransferStop::clear_attempt_connection`]).
pub(super) fn send_download(
    mut frame_reader: FrameReader,
    mut frame_writer: FrameWriter,
    served_connection: &ServedConnection,
    opened_transfer: OpenedTransfer,
    granted_identity: Option<&str>,
    inbox_sender: &Sender<RuntimeEvent>,
    work_progress: &WorkProgress,
) {
    let entry_count = opened_transfer
        .transfer_inventory
        .list_transfer_entries()
        .len();
    let byte_count = opened_transfer.transfer_inventory.get_total_byte_count();
    let is_offered = opened_transfer.offer_binding.is_some();
    tracing::info!(
        direction = "download",
        is_offered,
        granted_identity = granted_identity.unwrap_or("-"),
        entry_count,
        byte_count,
        "a file transfer started"
    );
    let offer_binding = opened_transfer.offer_binding.clone();
    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &opened_transfer.transfer_inventory,
        opened_transfer.held_byte_count_by_entry,
        opened_transfer.transfer_stop.get_stop_flag(),
        &|| served_connection.connection_closer.close(),
        work_progress,
        |held_byte_count| {
            if let Some(offer_binding) = &offer_binding {
                offer_binding.send_update(DownloadOfferUpdate::Progress { held_byte_count });
            }
        },
    );
    opened_transfer.transfer_stop.clear_attempt_connection();
    let download_transfer_end = compute_download_transfer_end(send_result);
    tracing::info!(
        direction = "download",
        is_offered,
        granted_identity = granted_identity.unwrap_or("-"),
        entry_count,
        byte_count,
        outcome = ?download_transfer_end,
        "a file transfer ended"
    );
    if is_offered {
        let _ = served_connection.intake.hand_over_event(
            inbox_sender,
            RuntimeEvent::IpcDownloadTransferEnded {
                download_id: opened_transfer.download_id,
                connection_number: served_connection.connection_number,
                download_transfer_end,
            },
        );
    }
}

/// How a download ended, from the result of [`send_transfer_files`].
///
/// `UploadFinished` on a download is
/// [`TransferFailure::MalformedFrame`] `an upload's finish frame ended a
/// download`.
fn compute_download_transfer_end(
    send_result: Result<FinishedTransfer, TransferSendError>,
) -> DownloadTransferEnd {
    match send_result {
        Ok(FinishedTransfer::Download { saved_names }) => {
            DownloadTransferEnd::Saved { saved_names }
        }
        Ok(FinishedTransfer::Upload { .. }) => DownloadTransferEnd::Failed {
            transfer_failure: TransferFailure::MalformedFrame {
                error_detail: "an upload's finish frame ended a download".to_string(),
            },
        },
        Err(TransferSendError::Failed { transfer_failure }) => {
            DownloadTransferEnd::Failed { transfer_failure }
        }
        Err(TransferSendError::SourceChanged { relative_path }) => DownloadTransferEnd::Failed {
            transfer_failure: TransferFailure::SourceChanged { relative_path },
        },
        Err(TransferSendError::SourceUnreadable {
            relative_path,
            error_detail,
        }) => DownloadTransferEnd::Failed {
            transfer_failure: TransferFailure::SourceUnreadable {
                relative_path,
                error_detail,
            },
        },
        Err(TransferSendError::LinkEnded { .. }) => DownloadTransferEnd::LinkEnded,
        Err(TransferSendError::Stopped) => DownloadTransferEnd::Stopped,
    }
}

#[cfg(test)]
mod tests;
