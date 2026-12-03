//! The sending side of an upload: the `OpenUpload` that opens the upload on a
//! transfer connection, then every byte of its
//! [`TransferInventory`] sent as [`send_transfer_files`] states.

use std::sync::atomic::Ordering;

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::protocol::{IncomingResponse, IpcRequest, IpcRequestKind, IpcResult};
use koshi_ipc::transfer::{
    start_transfer_keepalives, TransferFailure, TransferId, TransferStop, UploadRefusal,
};
use koshi_ipc::transport::{FrameReader, FrameWriter, WorkProgress};
use koshi_runtime::transfer_inventory::TransferInventory;
use koshi_runtime::transfer_sender::{send_transfer_files, FinishedTransfer, TransferSendError};

use crate::error::CliError;
use crate::talk::{self, build_peer_refusal_error};

/// The request id of the `OpenUpload` a transfer connection sends after its
/// Hello: `2`.
const OPEN_UPLOAD_REQUEST_ID: u64 = 2;

/// Why an upload ended before the session saved it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UploadSendError {
    /// The session refused the `OpenUpload`.
    #[error("{upload_refusal}")]
    Refused {
        /// Why it refused.
        upload_refusal: UploadRefusal,
    },
    /// The session answered the `OpenUpload` with an error or a reply
    /// another request gives.
    #[error("{error_detail}")]
    SessionRefused {
        /// The error the answer gives, as text.
        error_detail: String,
    },
    /// The bytes stopped going out ([`send_transfer_files`]).
    #[error(transparent)]
    Sending(TransferSendError),
}

/// Open the upload `upload_id` of `transfer_inventory` on a transfer
/// connection whose Hello the session accepted, send every byte the session
/// does not hold, and hand back the final path of each top-level entry.
///
/// 1. `OpenUpload` goes out, naming `link_timeout_ms`, and the halves then
///    carry keepalive frames ([`start_transfer_keepalives`]). `UploadOpened`
///    names the bytes the session holds for each entry. `UploadAlreadyFinished` names the final paths of
///    an upload that finished on an earlier connection: no byte goes out,
///    `report_held_byte_count` gets the upload's total, and its paths are
///    handed back.
/// 2. The bytes go out as [`send_transfer_files`] states, and
///    `report_held_byte_count` gets the bytes the session holds.
/// 3. `UploadFinished` names the final paths.
///
/// The stop flag of `transfer_stop` is read before each chunk. Once the stop
/// flag is set, every failure gives [`TransferSendError::Stopped`]: the
/// `OpenUpload` write, the start of the keepalives, and the read of the
/// session's answer, as a failure of [`send_transfer_files`] does. A read of
/// the session's frames that fails ends the attempt's connection
/// ([`TransferStop::end_attempt_connection`]), which ends a chunk write that
/// waits on it. The keepalive frames go out while this side waits for the
/// session or reads its files: each chunk read is a step of its
/// [`WorkProgress`].
///
/// # Errors
/// [`UploadSendError`]: a refusal, a session error, held counts that do not
/// fit the entries, a `DownloadFinished` in place of `UploadFinished`, a
/// stop, and every error of [`send_transfer_files`].
pub fn send_upload(
    frame_reader: &mut FrameReader,
    mut frame_writer: FrameWriter,
    upload_id: TransferId,
    transfer_inventory: &TransferInventory,
    link_timeout_ms: Option<u32>,
    transfer_stop: &TransferStop,
    mut report_held_byte_count: impl FnMut(u64),
) -> Result<Vec<String>, UploadSendError> {
    let resolve_open_failure = |open_failure: UploadSendError| {
        if transfer_stop.get_stop_flag().load(Ordering::SeqCst) {
            return UploadSendError::Sending(TransferSendError::Stopped);
        }
        open_failure
    };
    frame_writer
        .send(&IpcRequest {
            request_id: OPEN_UPLOAD_REQUEST_ID,
            request_kind: IpcRequestKind::OpenUpload {
                upload_id,
                transfer_entries: transfer_inventory.list_transfer_entries().to_vec(),
                total_byte_count: transfer_inventory.get_total_byte_count(),
                link_timeout_ms,
            },
        })
        .map_err(build_link_ended)
        .map_err(resolve_open_failure)?;
    let work_progress = WorkProgress::default();
    let mut frame_writer =
        start_transfer_keepalives(frame_reader, frame_writer, link_timeout_ms, &work_progress)
            .map_err(build_link_ended)
            .map_err(resolve_open_failure)?;
    let held_byte_count_by_entry = match read_upload_open_answer(frame_reader, transfer_inventory)
        .map_err(resolve_open_failure)?
    {
        UploadOpenAnswer::Opened {
            held_byte_count_by_entry,
        } => held_byte_count_by_entry,
        UploadOpenAnswer::AlreadyFinished { remote_paths } => {
            report_held_byte_count(transfer_inventory.get_total_byte_count());
            return Ok(remote_paths);
        }
    };
    let finished_transfer = send_transfer_files(
        frame_reader,
        &mut frame_writer,
        transfer_inventory,
        held_byte_count_by_entry,
        transfer_stop.get_stop_flag(),
        &|| transfer_stop.end_attempt_connection(),
        &work_progress,
        report_held_byte_count,
    )
    .map_err(UploadSendError::Sending)?;
    match finished_transfer {
        FinishedTransfer::Upload { remote_paths } => Ok(remote_paths),
        FinishedTransfer::Download { .. } => Err(build_malformed_answer(
            "the session finished the upload as a download",
        )),
    }
}

/// What the session answered an `OpenUpload` with.
enum UploadOpenAnswer {
    /// The upload is open.
    Opened {
        /// The bytes the session holds for each entry, in entry order.
        held_byte_count_by_entry: Vec<u64>,
    },
    /// The upload finished on an earlier connection.
    AlreadyFinished {
        /// The final path of each top-level entry, in entry order.
        remote_paths: Vec<String>,
    },
}

/// Read the session's answer to the `OpenUpload` of `transfer_inventory`:
/// the bytes the session holds for each entry, or the final paths of an
/// upload that finished before.
///
/// # Errors
/// [`UploadSendError::Refused`] for `UploadRefused`,
/// [`UploadSendError::SessionRefused`] for an error or another reply,
/// [`UploadSendError::Sending`] with [`TransferSendError::Failed`] for held
/// counts that do not fit the entries, and with
/// [`TransferSendError::LinkEnded`] when the connection ends.
fn read_upload_open_answer(
    frame_reader: &mut FrameReader,
    transfer_inventory: &TransferInventory,
) -> Result<UploadOpenAnswer, UploadSendError> {
    let incoming_response: IncomingResponse =
        frame_reader.recv_answer().map_err(build_link_ended)?;
    let upload_answer = talk::SESSION_PEER_WORDS
        .take_response_result(incoming_response)
        .map_err(build_session_refused)?;
    let held_byte_count_by_entry = match upload_answer {
        IpcResult::UploadOpened {
            held_byte_count_by_entry,
        } => held_byte_count_by_entry,
        IpcResult::UploadAlreadyFinished { remote_paths } => {
            return Ok(UploadOpenAnswer::AlreadyFinished { remote_paths })
        }
        IpcResult::UploadRefused { upload_refusal } => {
            return Err(UploadSendError::Refused { upload_refusal })
        }
        IpcResult::Error(refusal) => {
            return Err(build_session_refused(build_peer_refusal_error(&refusal)))
        }
        unexpected_answer => {
            return Err(build_session_refused(
                talk::SESSION_PEER_WORDS.build_unexpected_reply_error(&unexpected_answer),
            ))
        }
    };
    let is_each_held_count_valid = held_byte_count_by_entry.len()
        == transfer_inventory.list_transfer_entries().len()
        && held_byte_count_by_entry
            .iter()
            .zip(transfer_inventory.list_transfer_entries())
            .all(|(held_byte_count, transfer_entry)| *held_byte_count <= transfer_entry.byte_count);
    if !is_each_held_count_valid {
        return Err(build_malformed_answer(
            "the session named held byte counts that do not fit the file list",
        ));
    }
    Ok(UploadOpenAnswer::Opened {
        held_byte_count_by_entry,
    })
}

/// The [`UploadSendError::Sending`] with [`TransferSendError::LinkEnded`]
/// that `ipc_error` gives.
fn build_link_ended(ipc_error: koshi_ipc::error::IpcError) -> UploadSendError {
    UploadSendError::Sending(TransferSendError::LinkEnded {
        error_detail: sanitize_reported_text(&ipc_error.to_string()),
    })
}

/// The [`UploadSendError::SessionRefused`] that `session_error` gives.
fn build_session_refused(session_error: CliError) -> UploadSendError {
    UploadSendError::SessionRefused {
        error_detail: session_error.to_string(),
    }
}

/// The [`UploadSendError::Sending`] with [`TransferSendError::Failed`] for a
/// session answer that breaks the upload's order, naming `error_detail`.
fn build_malformed_answer(error_detail: &str) -> UploadSendError {
    UploadSendError::Sending(TransferSendError::Failed {
        transfer_failure: TransferFailure::MalformedFrame {
            error_detail: error_detail.to_string(),
        },
    })
}

#[cfg(test)]
mod tests;
