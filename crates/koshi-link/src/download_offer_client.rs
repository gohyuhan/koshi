//! The connection of a pane download offer: `koshi download report.pdf` in
//! a pane offers the files to one terminal attached to the pane's session,
//! and reads how the offer goes.

use std::path::Path;
use std::time::Instant;

use koshi_core::ids::ClientId;
use koshi_ipc::error::IpcError;
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind, IpcResult};
use koshi_ipc::transfer::{DownloadOfferUpdate, DownloadRefusal, TransferId};
use koshi_ipc::transport::{FrameReader, FrameWriter};

use crate::error::CliError;
use crate::in_session::InSessionContext;
use crate::ipc_client::{
    commit_after_prepare_answer, open_session_exchange, run_session_exchange_across_restart,
    SERVER_ANSWER_TIMEOUT_DURATION,
};
use crate::talk::{self, build_peer_refusal_error};

/// The connection of an offer the session took. It reads the offer's
/// updates. The session withdraws the offer once this connection closes.
pub struct DownloadOfferConnection {
    /// The half the updates arrive on.
    response_reader: FrameReader,
    /// The half this side writes nothing on. It stays open while the
    /// connection lives.
    _request_writer: FrameWriter,
}

impl DownloadOfferConnection {
    /// Read the offer's next update, waiting with no deadline.
    ///
    /// # Errors
    /// The [`IpcError`] of a read that fails: the session ended the
    /// connection, or it replaced its process image.
    pub fn read_offer_update(&mut self) -> Result<DownloadOfferUpdate, IpcError> {
        self.response_reader.recv()
    }
}

/// What the session answered an offer.
pub enum DownloadOfferAnswer {
    /// The offer waits for the terminal `receiving_client_label` names.
    Offered {
        /// The connection that reads the offer's updates.
        offer_connection: DownloadOfferConnection,
        /// The label of the receiving terminal: `alice (laptop)`.
        receiving_client_label: String,
        /// The sum of the byte counts of every file the offer holds.
        total_byte_count: u64,
    },
    /// The receiving terminal reads the files where they are. Nothing was
    /// offered.
    AlreadyHere,
    /// The session refused the offer.
    Refused {
        /// Why.
        download_refusal: DownloadRefusal,
    },
}

/// Offer `source_paths`, absolute paths of files and folders, as the download
/// `download_id` to one terminal attached to the session of the pane that
/// `in_session_context` names: the terminal `receiving_client_id` names, or
/// the terminal the session picks for `None`. The session's endpoint file is
/// in `runtime_directory`.
///
/// The Hello and a `Prepare` carrying the `OfferDownload`, numbered `2`, go
/// out back to back, then the `Commit` numbered `3`, through
/// [`run_session_exchange_across_restart`]: a session met while it replaces
/// its process image gets the offer again once it has restarted. The same
/// `download_id` binds this connection to the offer of that id that a
/// restart kept. The exchange ends [`SERVER_ANSWER_TIMEOUT_DURATION`] after
/// the call, and the `Commit` has as long again from its write. A
/// connection that the offer waits on reads its updates with no deadline.
///
/// # Errors
/// What [`run_session_exchange_across_restart`] gives: a session that is not
/// running, and a write or read that fails or does not end in time. What
/// [`build_peer_refusal_error`] gives for a session that refuses the
/// request. [`CliError::IpcUnavailable`] naming the reply for every other
/// answer.
pub fn open_download_offer(
    runtime_directory: &Path,
    in_session_context: &InSessionContext,
    download_id: TransferId,
    source_paths: &[String],
    receiving_client_id: Option<ClientId>,
) -> Result<DownloadOfferAnswer, CliError> {
    let answer_deadline = Instant::now() + SERVER_ANSWER_TIMEOUT_DURATION;
    run_session_exchange_across_restart(
        runtime_directory,
        None,
        in_session_context.session_id,
        None,
        Some(answer_deadline),
        |session_endpoint| {
            let offer_request = IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::Prepare(Box::new(IpcRequestKind::OfferDownload {
                    download_id,
                    pane_id: in_session_context.pane_id,
                    source_paths: source_paths.to_vec(),
                    receiving_client_id,
                })),
            };
            let (mut response_reader, mut request_writer, _, prepare_result) =
                open_session_exchange(
                    session_endpoint,
                    in_session_context.session_id,
                    None,
                    offer_request,
                    Some(answer_deadline),
                )?;
            let offer_result = commit_after_prepare_answer(
                prepare_result,
                &mut response_reader,
                &mut request_writer,
                Some(SERVER_ANSWER_TIMEOUT_DURATION),
            )?;
            match offer_result {
                IpcResult::DownloadOffered {
                    receiving_client_label,
                    total_byte_count,
                } => {
                    response_reader.set_deadline(None);
                    request_writer.set_deadline(None);
                    Ok(DownloadOfferAnswer::Offered {
                        offer_connection: DownloadOfferConnection {
                            response_reader,
                            _request_writer: request_writer,
                        },
                        receiving_client_label,
                        total_byte_count,
                    })
                }
                IpcResult::DownloadAlreadyHere => Ok(DownloadOfferAnswer::AlreadyHere),
                IpcResult::DownloadRefused { download_refusal } => {
                    Ok(DownloadOfferAnswer::Refused { download_refusal })
                }
                IpcResult::Error(refusal) => Err(build_peer_refusal_error(&refusal)),
                unexpected_result => {
                    Err(talk::SESSION_PEER_WORDS.build_unexpected_reply_error(&unexpected_result))
                }
            }
        },
    )
}
