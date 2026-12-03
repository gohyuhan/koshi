//! The sending side of a transfer: the bytes of each file of a
//! [`TransferInventory`] sent in chunk frames on a transfer connection, the
//! `EntryDone` that carries each file's SHA-256, and the receiver's answers
//! read back. The viewer sends an upload's bytes, and the session sends a
//! download's bytes.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::error::IpcError;
use koshi_ipc::transfer::{
    build_transfer_chunk_frame_head, HeldPrefix, Sha256Digest, TransferEntry, TransferEntryKind,
    TransferFailure, TransferReceiverFrame, TransferSenderFrame, MAX_TRANSFER_CHUNK_BYTE_COUNT,
};
use koshi_ipc::transport::{FrameReader, FrameWriter, WorkProgress};
use sha2::Digest;

use crate::transfer_inventory::{EntrySource, TransferInventory};

/// How many chunks go out before the sender waits for the oldest one's
/// `ChunkTaken`: 16, so at most 16 MiB travel unanswered.
pub const MAX_UNANSWERED_CHUNK_COUNT: usize = 16;

/// The most receiver frames that wait for the sender to take them:
/// [`MAX_UNANSWERED_CHUNK_COUNT`] plus 2. The sender takes every queued frame
/// before each chunk, sent or held, and whenever it waits for a frame. A
/// receiver that sends more is read again once the sender takes a frame.
const MAX_QUEUED_RECEIVER_FRAME_COUNT: usize = MAX_UNANSWERED_CHUNK_COUNT + 2;

/// One read of the receiver's next frame, as the reading thread queues it
/// ([`queue_receiver_frames`]).
type ReceiverFrameRead = Result<TransferReceiverFrame, IpcError>;

/// The finish frame a receiver sent once every file was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishedTransfer {
    /// `UploadFinished`: the final path of each top-level entry on the
    /// session machine, in entry order.
    Upload {
        /// The final paths of the top-level entries.
        remote_paths: Vec<String>,
    },
    /// `DownloadFinished`: the name each top-level entry took in the folder
    /// it was saved in, in entry order.
    Download {
        /// The final names of the top-level entries.
        saved_names: Vec<String>,
    },
}

/// Why a transfer's bytes stopped going out before the receiver saved them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferSendError {
    /// The receiver ended the transfer with `TransferFailed`, or sent a frame
    /// that breaks the transfer's order.
    #[error("{transfer_failure}")]
    Failed {
        /// Why it ended.
        transfer_failure: TransferFailure,
    },
    /// A file's size changed, or it vanished, while it was read.
    #[error("{relative_path} changed while it was sent")]
    SourceChanged {
        /// The entry's path inside the transfer, filtered by
        /// [`sanitize_reported_text`].
        relative_path: String,
    },
    /// A file cannot be opened or read.
    #[error("{relative_path} cannot be read: {error_detail}")]
    SourceUnreadable {
        /// The entry's path inside the transfer, filtered by
        /// [`sanitize_reported_text`].
        relative_path: String,
        /// The OS error, filtered by [`sanitize_reported_text`].
        error_detail: String,
    },
    /// The connection ended. The receiver keeps the bytes it took, and a
    /// transfer under the same id resumes from them.
    #[error("the connection ended: {error_detail}")]
    LinkEnded {
        /// What ended it.
        error_detail: String,
    },
    /// The stop flag was set.
    #[error("the transfer was stopped")]
    Stopped,
}

/// The state of one transfer's bytes while they go out.
struct TransferSending<'transfer> {
    /// The receiver's frames the reading thread read, oldest first
    /// ([`queue_receiver_frames`]).
    receiver_frame_reads: Receiver<ReceiverFrameRead>,
    /// Whether the reading thread queued its last read
    /// ([`is_last_receiver_frame_read`]).
    has_reading_ended: bool,
    /// The connection's writing half.
    frame_writer: &'transfer mut FrameWriter,
    /// The inventory the bytes are read from.
    transfer_inventory: &'transfer TransferInventory,
    /// The bytes the receiver holds for each entry, as its last answer named
    /// them.
    held_byte_count_by_entry: Vec<u64>,
    /// The sum of `held_byte_count_by_entry`.
    held_byte_count: u64,
    /// Chunks sent whose `ChunkTaken` has not arrived.
    unanswered_chunk_count: usize,
    /// For each entry, whether its `EntryDone` went out and no
    /// `EntriesRestarted` named it since.
    is_entry_done_sent_by_entry: Vec<bool>,
    /// For each entry, whether the receiver restarted it once.
    has_restarted_by_entry: Vec<bool>,
    /// The entries the receiver restarted, in the order it said so.
    restarted_entry_indexes: VecDeque<usize>,
    /// The buffer one chunk is read into.
    chunk_bytes: Vec<u8>,
    /// Gets a step for each chunk read from a source file.
    work_progress: &'transfer WorkProgress,
}

/// Send every byte of `transfer_inventory` that the receiver does not hold,
/// on a connection whose transfer is open, and hand back the receiver's
/// finish frame. `held_byte_count_by_entry` holds the bytes the receiver
/// named for each entry when the transfer opened, each at most its entry's
/// size.
///
/// 1. `report_held_byte_count` gets the sum of the held counts.
/// 2. Each file is read from byte `0`. The bytes the receiver holds feed the
///    SHA-256 only, the rest go out in chunks of at most
///    [`MAX_TRANSFER_CHUNK_BYTE_COUNT`] bytes, then `EntryDone` carries the
///    SHA-256. A file that ends early or holds a byte past its size is
///    [`TransferSendError::SourceChanged`]. A file inside a folder is opened
///    without following a symbolic link
///    ([`koshi_paths::open_regular_file_without_following`]).
/// 3. Once [`MAX_UNANSWERED_CHUNK_COUNT`] chunks are unanswered, the next
///    frame is taken before the next chunk. Each `ChunkTaken` calls
///    `report_held_byte_count` with the bytes the receiver holds. Each
///    `EntriesRestarted` sends each file it names again from byte `0`, in
///    list order.
/// 4. `UploadFinished` or `DownloadFinished` after every file's `EntryDone`
///    ends the transfer.
///
/// A thread of its own, `koshi-transfer-read`, reads the receiver's frames
/// from `frame_reader` while the chunks go out, and queues them, at most
/// [`MAX_UNANSWERED_CHUNK_COUNT`] plus 2 at a time. A read that fails, such as the receiver
/// closing the connection or sending nothing for the reader's idle timeout,
/// runs `end_connection`: a chunk write waiting on a receiver that stopped
/// reading ends at once. Once the transfer ends any other way before the
/// reading thread's last read, `end_connection` runs too, and the reading
/// thread ends with it. `end_connection` must end a read that waits on the
/// connection. A chunk write that waits on a receiver that stopped reading
/// ends at once only when `end_connection` also shuts the write direction, as
/// [`koshi_ipc::transfer::TransferStop::end_attempt_connection`] does.
///
/// Example: the receiver closes its end while a chunk write waits on a full
/// socket. The reading thread reads the end of the stream, `end_connection`
/// shuts the socket down, and the send gives
/// [`TransferSendError::LinkEnded`] at once, not after the write's idle
/// timeout.
///
/// `frame_reader` stops marking reads in its [`WorkProgress`]
/// ([`FrameReader::clear_wait_report`]). `work_progress` is marked waiting
/// for the receiver only while this side waits for a frame the reading thread
/// has not queued yet, and gets a step for each chunk read from a source
/// file, sent or held.
///
/// Before each chunk, sent or held, `should_stop` is read, then every frame
/// the reading thread queued is taken and applied, without waiting. Right
/// before each chunk write, `should_stop` is read again. A set `should_stop`
/// gives [`TransferSendError::Stopped`], and so does every failure the send
/// ends with once `should_stop` is set. A queued `TransferFailed` gives
/// [`TransferSendError::Failed`], and a queued failed read gives
/// [`TransferSendError::LinkEnded`]. Example: the receiver holds 20 GiB of a
/// file, answers 19 earlier files with `EntriesRestarted`, and closes its end.
/// The send ends before the next chunk of those 20 GiB is hashed.
///
/// A chunk or `EntryDone` write that fails gives [`TransferSendError::Failed`]
/// for a `TransferFailed` the receiver sent before it hung up. Any other failed write gives
/// [`TransferSendError::LinkEnded`] carrying the failed read the reading
/// thread already queued, or else the write's own error.
///
/// # Errors
/// [`TransferSendError`]: a failure the receiver sent, a frame that breaks
/// the transfer's order as [`TransferFailure::MalformedFrame`], a source file
/// that changed or cannot be read, a connection that ended, and a stop. A
/// reading thread that cannot start is [`TransferSendError::LinkEnded`]
/// naming the start failure.
#[allow(clippy::too_many_arguments)]
pub fn send_transfer_files(
    frame_reader: &mut FrameReader,
    frame_writer: &mut FrameWriter,
    transfer_inventory: &TransferInventory,
    held_byte_count_by_entry: Vec<u64>,
    should_stop: &AtomicBool,
    end_connection: &(dyn Fn() + Sync),
    work_progress: &WorkProgress,
    mut report_held_byte_count: impl FnMut(u64),
) -> Result<FinishedTransfer, TransferSendError> {
    frame_reader.clear_wait_report();
    let (receiver_frame_sender, receiver_frame_reads) =
        mpsc::sync_channel(MAX_QUEUED_RECEIVER_FRAME_COUNT);
    std::thread::scope(|thread_scope| {
        std::thread::Builder::new()
            .name("koshi-transfer-read".to_string())
            .spawn_scoped(thread_scope, move || {
                queue_receiver_frames(frame_reader, &receiver_frame_sender, end_connection);
            })
            .map_err(|thread_start_error| TransferSendError::LinkEnded {
                error_detail: sanitize_reported_text(&format!(
                    "the thread that reads the receiver's frames could not start: \
                     {thread_start_error}"
                )),
            })?;
        let entry_count = transfer_inventory.transfer_entries.len();
        let mut transfer_sending = TransferSending {
            receiver_frame_reads,
            has_reading_ended: false,
            frame_writer,
            transfer_inventory,
            held_byte_count: held_byte_count_by_entry.iter().sum(),
            held_byte_count_by_entry,
            unanswered_chunk_count: 0,
            is_entry_done_sent_by_entry: vec![false; entry_count],
            has_restarted_by_entry: vec![false; entry_count],
            restarted_entry_indexes: VecDeque::new(),
            chunk_bytes: Vec::new(),
            work_progress,
        };
        let send_result =
            transfer_sending.send_every_file(should_stop, &mut report_held_byte_count);
        if !transfer_sending.has_reading_ended {
            end_connection();
        }
        match send_result {
            Err(_) if should_stop.load(Ordering::SeqCst) => Err(TransferSendError::Stopped),
            send_result => send_result,
        }
    })
}

/// Read the receiver's frames from `frame_reader` and queue each read on
/// `receiver_frame_sender`, through the last read
/// [`is_last_receiver_frame_read`] names. A read that fails is queued, then
/// `end_connection` runs. The reads also end once the queue's receiving end
/// is gone.
fn queue_receiver_frames(
    frame_reader: &mut FrameReader,
    receiver_frame_sender: &SyncSender<ReceiverFrameRead>,
    end_connection: &(dyn Fn() + Sync),
) {
    loop {
        let receiver_frame_read = frame_reader.recv::<TransferReceiverFrame>();
        let is_last_read = is_last_receiver_frame_read(&receiver_frame_read);
        let has_read_failed = receiver_frame_read.is_err();
        let is_queued = receiver_frame_sender.send(receiver_frame_read).is_ok();
        if has_read_failed {
            end_connection();
        }
        if is_last_read || !is_queued {
            return;
        }
    }
}

/// Whether `receiver_frame_read` is the last read of the reading thread:
/// `UploadFinished`, `DownloadFinished`, `TransferFailed`, or a read that
/// failed.
fn is_last_receiver_frame_read(receiver_frame_read: &ReceiverFrameRead) -> bool {
    matches!(
        receiver_frame_read,
        Ok(TransferReceiverFrame::UploadFinished { .. }
            | TransferReceiverFrame::DownloadFinished { .. }
            | TransferReceiverFrame::TransferFailed { .. })
            | Err(_)
    )
}

impl TransferSending<'_> {
    /// Send each file entry, then each entry the receiver restarts, and take
    /// the receiver's frames until its finish frame, as
    /// [`send_transfer_files`] states.
    fn send_every_file(
        &mut self,
        should_stop: &AtomicBool,
        report_held_byte_count: &mut impl FnMut(u64),
    ) -> Result<FinishedTransfer, TransferSendError> {
        report_held_byte_count(self.held_byte_count);
        let transfer_inventory = self.transfer_inventory;
        for (entry_index, transfer_entry) in transfer_inventory.transfer_entries.iter().enumerate()
        {
            if transfer_entry.entry_kind == TransferEntryKind::Folder {
                self.is_entry_done_sent_by_entry[entry_index] = true;
                continue;
            }
            self.send_file_entry(entry_index, should_stop, report_held_byte_count)?;
        }
        loop {
            if let Some(entry_index) = self.restarted_entry_indexes.pop_front() {
                self.send_file_entry(entry_index, should_stop, report_held_byte_count)?;
                continue;
            }
            if let Some(finished_transfer) = self.read_receiver_frame(report_held_byte_count)? {
                return Ok(finished_transfer);
            }
        }
    }

    /// Send the file entry `entry_index` ([`Self::send_file_entry_bytes`]).
    /// A file that changed while it was read, or that cannot be read, sends
    /// `SendFailed` with [`TransferFailure::SourceChanged`] or
    /// [`TransferFailure::SourceUnreadable`] before the error returns.
    fn send_file_entry(
        &mut self,
        entry_index: usize,
        should_stop: &AtomicBool,
        report_held_byte_count: &mut impl FnMut(u64),
    ) -> Result<(), TransferSendError> {
        let send_result =
            self.send_file_entry_bytes(entry_index, should_stop, report_held_byte_count);
        let transfer_failure = match &send_result {
            Err(TransferSendError::SourceChanged { relative_path }) => {
                TransferFailure::SourceChanged {
                    relative_path: relative_path.clone(),
                }
            }
            Err(TransferSendError::SourceUnreadable {
                relative_path,
                error_detail,
            }) => TransferFailure::SourceUnreadable {
                relative_path: relative_path.clone(),
                error_detail: error_detail.clone(),
            },
            _ => return send_result,
        };
        let _ = self
            .frame_writer
            .send(&TransferSenderFrame::SendFailed { transfer_failure });
        send_result
    }

    /// Read the file entry `entry_index` from byte `0`, send the bytes past
    /// its held count, then its `EntryDone`, as [`send_transfer_files`]
    /// states.
    fn send_file_entry_bytes(
        &mut self,
        entry_index: usize,
        should_stop: &AtomicBool,
        report_held_byte_count: &mut impl FnMut(u64),
    ) -> Result<(), TransferSendError> {
        let transfer_inventory = self.transfer_inventory;
        let transfer_entry = &transfer_inventory.transfer_entries[entry_index];
        let build_source_unreadable = |io_error: io::Error| TransferSendError::SourceUnreadable {
            relative_path: sanitize_reported_text(&transfer_entry.relative_path),
            error_detail: sanitize_reported_text(&io_error.to_string()),
        };
        let Some(mut source_reader) =
            open_entry_source(&transfer_inventory.entry_sources[entry_index])
                .map_err(build_source_unreadable)?
        else {
            return Ok(());
        };
        if self.chunk_bytes.is_empty() {
            self.chunk_bytes = vec![0; MAX_TRANSFER_CHUNK_BYTE_COUNT];
        }
        let mut hasher = sha2::Sha256::new();
        let held_byte_count = self.held_byte_count_by_entry[entry_index];
        let mut byte_offset = 0;
        while byte_offset < transfer_entry.byte_count {
            if should_stop.load(Ordering::SeqCst) {
                return Err(TransferSendError::Stopped);
            }
            self.apply_queued_receiver_frames(report_held_byte_count)?;
            let chunk_byte_count =
                compute_chunk_byte_count(transfer_entry.byte_count - byte_offset);
            let chunk_bytes = &mut self.chunk_bytes[..chunk_byte_count];
            read_source_bytes(&mut source_reader, chunk_bytes, transfer_entry)?;
            self.work_progress.record_step();
            hasher.update(&*chunk_bytes);
            let chunk_end = byte_offset + chunk_byte_count as u64;
            if chunk_end <= held_byte_count {
                byte_offset = chunk_end;
                continue;
            }
            if should_stop.load(Ordering::SeqCst) {
                return Err(TransferSendError::Stopped);
            }
            let skipped_byte_count = held_byte_count.saturating_sub(byte_offset) as usize;
            let chunk_frame_head = build_transfer_chunk_frame_head(
                entry_index as u32,
                byte_offset + skipped_byte_count as u64,
                chunk_end == transfer_entry.byte_count,
            );
            self.frame_writer
                .send_binary_with_head(
                    &chunk_frame_head,
                    &self.chunk_bytes[skipped_byte_count..chunk_byte_count],
                )
                .map_err(|write_error| self.classify_frame_write_failure(write_error))?;
            self.unanswered_chunk_count += 1;
            while self.unanswered_chunk_count >= MAX_UNANSWERED_CHUNK_COUNT {
                if self.read_receiver_frame(report_held_byte_count)?.is_some() {
                    return Err(build_malformed_answer(
                        "the receiver finished the transfer before every file was sent",
                    ));
                }
            }
            byte_offset = chunk_end;
        }
        let mut probe_byte = [0u8; 1];
        match source_reader.read(&mut probe_byte) {
            Ok(0) => {}
            Ok(_) => {
                return Err(TransferSendError::SourceChanged {
                    relative_path: sanitize_reported_text(&transfer_entry.relative_path),
                })
            }
            Err(io_error) => return Err(build_source_unreadable(io_error)),
        }
        self.frame_writer
            .send(&TransferSenderFrame::EntryDone {
                entry_index: entry_index as u32,
                sha256: Sha256Digest::from_hasher(hasher),
            })
            .map_err(|write_error| self.classify_frame_write_failure(write_error))?;
        self.is_entry_done_sent_by_entry[entry_index] = true;
        Ok(())
    }

    /// Take one frame the receiver sent ([`Self::take_receiver_frame`]) and
    /// apply it. Hands back the finished transfer once `UploadFinished` or
    /// `DownloadFinished` arrives after every `EntryDone`.
    ///
    /// # Errors
    /// [`TransferSendError::Failed`] for `TransferFailed` and for a frame that
    /// breaks the transfer's order; [`TransferSendError::LinkEnded`] when the
    /// connection ends.
    fn read_receiver_frame(
        &mut self,
        report_held_byte_count: &mut impl FnMut(u64),
    ) -> Result<Option<FinishedTransfer>, TransferSendError> {
        let receiver_frame = self.take_receiver_frame().map_err(build_link_ended)?;
        self.apply_receiver_frame(receiver_frame, report_held_byte_count)
    }

    /// Take every frame the reading thread already queued, without waiting,
    /// and apply each one in order ([`Self::apply_receiver_frame`]).
    ///
    /// # Errors
    /// The error a frame gives when applied; a finish frame, which arrives
    /// before every file was sent, as [`TransferFailure::MalformedFrame`]; and
    /// [`TransferSendError::LinkEnded`] for a read that failed.
    fn apply_queued_receiver_frames(
        &mut self,
        report_held_byte_count: &mut impl FnMut(u64),
    ) -> Result<(), TransferSendError> {
        loop {
            let queued_read = match self.receiver_frame_reads.try_recv() {
                Ok(queued_read) => queued_read,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => Err(IpcError::Disconnected),
            };
            let receiver_frame = self
                .record_receiver_frame_read(queued_read)
                .map_err(build_link_ended)?;
            if self
                .apply_receiver_frame(receiver_frame, report_held_byte_count)?
                .is_some()
            {
                return Err(build_malformed_answer(
                    "the receiver finished the transfer before every file was sent",
                ));
            }
        }
    }

    /// Apply `receiver_frame`, as [`Self::read_receiver_frame`] states.
    ///
    /// # Errors
    /// As [`Self::read_receiver_frame`] states, but for an ended connection.
    fn apply_receiver_frame(
        &mut self,
        receiver_frame: TransferReceiverFrame,
        report_held_byte_count: &mut impl FnMut(u64),
    ) -> Result<Option<FinishedTransfer>, TransferSendError> {
        let transfer_entries = &self.transfer_inventory.transfer_entries;
        match receiver_frame {
            TransferReceiverFrame::ChunkTaken {
                entry_index,
                held_byte_count,
            } => {
                let entry_index = entry_index as usize;
                let is_chunk_answer = self.unanswered_chunk_count > 0
                    && transfer_entries
                        .get(entry_index)
                        .is_some_and(|transfer_entry| {
                            transfer_entry.entry_kind == TransferEntryKind::File
                                && held_byte_count <= transfer_entry.byte_count
                        });
                if !is_chunk_answer {
                    return Err(build_malformed_answer(
                        "the receiver answered a chunk that was not sent",
                    ));
                }
                self.unanswered_chunk_count -= 1;
                self.update_held_byte_count(entry_index, held_byte_count);
                report_held_byte_count(self.held_byte_count);
                Ok(None)
            }
            TransferReceiverFrame::EntriesRestarted { entry_indexes } => {
                for entry_index in entry_indexes {
                    let entry_index = entry_index as usize;
                    let is_restartable = self.is_entry_done_sent_by_entry.get(entry_index)
                        == Some(&true)
                        && transfer_entries[entry_index].entry_kind == TransferEntryKind::File
                        && !self.has_restarted_by_entry[entry_index];
                    if !is_restartable {
                        return Err(build_malformed_answer(
                            "the receiver restarted a file that it cannot restart",
                        ));
                    }
                    self.is_entry_done_sent_by_entry[entry_index] = false;
                    self.has_restarted_by_entry[entry_index] = true;
                    self.update_held_byte_count(entry_index, 0);
                    self.restarted_entry_indexes.push_back(entry_index);
                }
                report_held_byte_count(self.held_byte_count);
                Ok(None)
            }
            TransferReceiverFrame::UploadFinished { remote_paths } => {
                self.check_every_file_sent()?;
                Ok(Some(FinishedTransfer::Upload { remote_paths }))
            }
            TransferReceiverFrame::DownloadFinished { saved_names } => {
                self.check_every_file_sent()?;
                Ok(Some(FinishedTransfer::Download { saved_names }))
            }
            TransferReceiverFrame::TransferFailed { transfer_failure } => {
                Err(TransferSendError::Failed { transfer_failure })
            }
            TransferReceiverFrame::HeldPrefixes { .. } => Err(build_malformed_answer(
                "the receiver named held bytes after the transfer opened",
            )),
        }
    }

    /// Check that every file's `EntryDone` went out and every chunk was
    /// answered, before a finish frame is taken.
    ///
    /// # Errors
    /// [`TransferSendError::Failed`] with [`TransferFailure::MalformedFrame`]
    /// when a file is still unsent.
    fn check_every_file_sent(&self) -> Result<(), TransferSendError> {
        let is_every_file_sent = self.unanswered_chunk_count == 0
            && self.restarted_entry_indexes.is_empty()
            && self
                .is_entry_done_sent_by_entry
                .iter()
                .all(|is_done_sent| *is_done_sent);
        if !is_every_file_sent {
            return Err(build_malformed_answer(
                "the receiver finished the transfer before every file was sent",
            ));
        }
        Ok(())
    }

    /// Wait for the next frame the reading thread queued, with
    /// `work_progress` marked waiting for the receiver meanwhile
    /// ([`WorkProgress::set_reader_waiting`]). A reading thread that is gone
    /// gives [`IpcError::Disconnected`].
    fn take_receiver_frame(&mut self) -> ReceiverFrameRead {
        self.work_progress.set_reader_waiting(true);
        let queued_read = self.receiver_frame_reads.recv();
        self.work_progress.set_reader_waiting(false);
        self.record_receiver_frame_read(queued_read.unwrap_or(Err(IpcError::Disconnected)))
    }

    /// Note whether `receiver_frame_read` is the reading thread's last read
    /// ([`is_last_receiver_frame_read`]), and hand it back.
    fn record_receiver_frame_read(
        &mut self,
        receiver_frame_read: ReceiverFrameRead,
    ) -> ReceiverFrameRead {
        if is_last_receiver_frame_read(&receiver_frame_read) {
            self.has_reading_ended = true;
        }
        receiver_frame_read
    }

    /// The send error a failed frame write gives.
    ///
    /// - A peer that hung up ([`IpcError::Disconnected`]) may have sent
    ///   `TransferFailed` before it closed: frames are taken until one ends
    ///   the reading ([`Self::read_receiver_failure`]).
    /// - Every other failure, a write that ran out of time included, looks
    ///   only at the frames already queued, without waiting
    ///   ([`Self::find_queued_receiver_failure`]). With no failure among
    ///   them, it gives [`TransferSendError::LinkEnded`] carrying the write's
    ///   own error.
    ///
    /// Example: on Windows, a write after `end_connection` shut the socket
    /// down fails with `WSAESHUTDOWN`. The read that ended the connection is
    /// already queued, so the send gives [`TransferSendError::LinkEnded`]
    /// with `ipc peer disconnected`, as on Linux and macOS.
    fn classify_frame_write_failure(&mut self, write_error: IpcError) -> TransferSendError {
        match write_error {
            IpcError::Disconnected => self.read_receiver_failure(),
            write_error => self
                .find_queued_receiver_failure()
                .unwrap_or_else(|| build_link_ended(write_error)),
        }
    }

    /// Take the frames the receiver wrote before the connection ended, after
    /// a frame write to a peer that hung up failed. A `TransferFailed` among
    /// them gives [`TransferSendError::Failed`]. A read that fails first
    /// gives [`TransferSendError::LinkEnded`]. Every other frame is skipped.
    ///
    /// Example: the receiver finds no download folder, writes `TransferFailed`
    /// with `NoDownloadFolder`, then closes. The chunk write fails, and the
    /// sender still takes `TransferFailed`.
    fn read_receiver_failure(&mut self) -> TransferSendError {
        loop {
            match self.take_receiver_frame() {
                Ok(TransferReceiverFrame::TransferFailed { transfer_failure }) => {
                    return TransferSendError::Failed { transfer_failure };
                }
                Ok(_) => {}
                Err(ipc_error) => return build_link_ended(ipc_error),
            }
        }
    }

    /// The failure among the frames the reading thread already queued, taken
    /// without waiting: [`TransferSendError::Failed`] for a
    /// `TransferFailed`, and [`TransferSendError::LinkEnded`] for a read
    /// that failed. Every other frame is skipped. `None` once the queue is
    /// empty.
    fn find_queued_receiver_failure(&mut self) -> Option<TransferSendError> {
        loop {
            let queued_read = match self.receiver_frame_reads.try_recv() {
                Ok(queued_read) => queued_read,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err(IpcError::Disconnected),
            };
            match self.record_receiver_frame_read(queued_read) {
                Ok(TransferReceiverFrame::TransferFailed { transfer_failure }) => {
                    return Some(TransferSendError::Failed { transfer_failure });
                }
                Ok(_) => {}
                Err(ipc_error) => return Some(build_link_ended(ipc_error)),
            }
        }
    }

    /// Record that the receiver holds `held_byte_count` bytes of the entry
    /// `entry_index`, and keep the sum in step.
    fn update_held_byte_count(&mut self, entry_index: usize, held_byte_count: u64) {
        self.held_byte_count -= self.held_byte_count_by_entry[entry_index];
        self.held_byte_count += held_byte_count;
        self.held_byte_count_by_entry[entry_index] = held_byte_count;
    }
}

/// The byte count of the next chunk of a file with `remaining_byte_count`
/// bytes left: at most [`MAX_TRANSFER_CHUNK_BYTE_COUNT`].
fn compute_chunk_byte_count(remaining_byte_count: u64) -> usize {
    match usize::try_from(remaining_byte_count) {
        Ok(remaining_byte_count) => remaining_byte_count.min(MAX_TRANSFER_CHUNK_BYTE_COUNT),
        Err(_) => MAX_TRANSFER_CHUNK_BYTE_COUNT,
    }
}

/// A reader at byte `0` of the file entry whose source is `entry_source`, or
/// `None` for a folder. A file named at the top level is read through its
/// held handle at explicit offsets ([`OpenedFileReader`]). A file inside a
/// named folder is opened without following a symbolic link
/// ([`koshi_paths::open_regular_file_without_following`]).
///
/// # Errors
/// The OS error of an open.
fn open_entry_source(entry_source: &EntrySource) -> io::Result<Option<Box<dyn Read + '_>>> {
    match entry_source {
        EntrySource::OpenedFile(opened_file) => Ok(Some(Box::new(OpenedFileReader {
            opened_file,
            byte_offset: 0,
        }))),
        EntrySource::FolderFile(local_path) => {
            let mut read_options = std::fs::OpenOptions::new();
            read_options.read(true);
            Ok(Some(Box::new(
                koshi_paths::open_regular_file_without_following(local_path, read_options)?,
            )))
        }
        EntrySource::HeldBytes(file_bytes) => Ok(Some(Box::new(file_bytes.as_slice()))),
        EntrySource::Folder => Ok(None),
    }
}

/// A reader of `opened_file` from `byte_offset` on. Each read names its own
/// offset (`pread` on Unix, `ReadFile` with an offset on Windows), and the
/// handle's own position is never read. Two readers of one handle on two
/// threads each read their own bytes.
///
/// Example: reader A reads 2 bytes of `abcdef`, reader B reads 3, and A reads
/// 2 more: A gets `ab` then `cd`, and B gets `abc`.
struct OpenedFileReader<'file> {
    /// The handle the inventory holds.
    opened_file: &'file File,
    /// The offset the next read starts at.
    byte_offset: u64,
}

impl Read for OpenedFileReader<'_> {
    fn read(&mut self, read_bytes: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let read_byte_count =
            std::os::unix::fs::FileExt::read_at(self.opened_file, read_bytes, self.byte_offset)?;
        #[cfg(windows)]
        let read_byte_count = std::os::windows::fs::FileExt::seek_read(
            self.opened_file,
            read_bytes,
            self.byte_offset,
        )?;
        self.byte_offset += read_byte_count as u64;
        Ok(read_byte_count)
    }
}

/// The bytes the receiver holds of each entry of `transfer_inventory`, in
/// entry order, from what it says it holds (`held_prefixes`).
///
/// A file keeps a held prefix when the prefix names its entry index, is at
/// most its size, and the SHA-256 of the file's own first
/// `held_byte_count` bytes equals `prefix_sha256`. Only the first prefix
/// that names an entry is read. Every other entry holds `0` bytes: a
/// folder, a file no prefix names, and a file whose bytes differ, are
/// shorter, or cannot be read. A prefix whose index names no entry is
/// skipped.
///
/// `work_progress` gets a step for each block of at most
/// [`MAX_TRANSFER_CHUNK_BYTE_COUNT`] bytes hashed.
///
/// Example: the receiver holds 1 MiB of `report.pdf`, entry `0`, from an
/// earlier run. The file's first 1 MiB is unchanged, so the sender starts at
/// byte 1048576.
pub fn compute_held_byte_count_by_entry(
    transfer_inventory: &TransferInventory,
    held_prefixes: &[HeldPrefix],
    work_progress: &WorkProgress,
) -> Vec<u64> {
    let transfer_entries = &transfer_inventory.transfer_entries;
    let mut held_byte_count_by_entry = vec![0; transfer_entries.len()];
    let mut is_read_by_entry = vec![false; transfer_entries.len()];
    for held_prefix in held_prefixes {
        let entry_index = held_prefix.entry_index as usize;
        let Some(transfer_entry) = transfer_entries.get(entry_index) else {
            continue;
        };
        if is_read_by_entry[entry_index] {
            continue;
        }
        is_read_by_entry[entry_index] = true;
        let is_prefix_match = transfer_entry.entry_kind == TransferEntryKind::File
            && held_prefix.held_byte_count <= transfer_entry.byte_count
            && compute_source_prefix_sha256(
                &transfer_inventory.entry_sources[entry_index],
                held_prefix.held_byte_count,
                work_progress,
            )
            .is_ok_and(|source_prefix_sha256| source_prefix_sha256 == held_prefix.prefix_sha256);
        if is_prefix_match {
            held_byte_count_by_entry[entry_index] = held_prefix.held_byte_count;
        }
    }
    held_byte_count_by_entry
}

/// The SHA-256 of the first `prefix_byte_count` bytes of the file whose
/// source is `entry_source`, read in blocks of at most
/// [`MAX_TRANSFER_CHUNK_BYTE_COUNT`] bytes. `work_progress` gets a step for
/// each block.
///
/// # Errors
/// The OS error of an open or a read, and [`io::ErrorKind::UnexpectedEof`]
/// when the file holds fewer bytes, or is a folder.
fn compute_source_prefix_sha256(
    entry_source: &EntrySource,
    prefix_byte_count: u64,
    work_progress: &WorkProgress,
) -> io::Result<Sha256Digest> {
    let Some(source_reader) = open_entry_source(entry_source)? else {
        return Err(io::ErrorKind::UnexpectedEof.into());
    };
    let mut prefix_reader = source_reader.take(prefix_byte_count);
    let mut hasher = sha2::Sha256::new();
    let mut read_bytes = vec![0; MAX_TRANSFER_CHUNK_BYTE_COUNT];
    let mut hashed_byte_count = 0;
    loop {
        let read_byte_count = prefix_reader.read(&mut read_bytes)?;
        if read_byte_count == 0 {
            break;
        }
        hasher.update(&read_bytes[..read_byte_count]);
        hashed_byte_count += read_byte_count as u64;
        work_progress.record_step();
    }
    if hashed_byte_count < prefix_byte_count {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Sha256Digest::from_hasher(hasher))
}

/// Fill `chunk_bytes` from `source_reader`, the source of `transfer_entry`.
///
/// # Errors
/// [`TransferSendError::SourceChanged`] when the file ends first, and
/// [`TransferSendError::SourceUnreadable`] when a read fails.
fn read_source_bytes(
    source_reader: &mut dyn Read,
    chunk_bytes: &mut [u8],
    transfer_entry: &TransferEntry,
) -> Result<(), TransferSendError> {
    match source_reader.read_exact(chunk_bytes) {
        Ok(()) => Ok(()),
        Err(io_error) if io_error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(TransferSendError::SourceChanged {
                relative_path: sanitize_reported_text(&transfer_entry.relative_path),
            })
        }
        Err(io_error) => Err(TransferSendError::SourceUnreadable {
            relative_path: sanitize_reported_text(&transfer_entry.relative_path),
            error_detail: sanitize_reported_text(&io_error.to_string()),
        }),
    }
}

/// The [`TransferSendError::LinkEnded`] that `ipc_error` gives.
fn build_link_ended(ipc_error: IpcError) -> TransferSendError {
    TransferSendError::LinkEnded {
        error_detail: sanitize_reported_text(&ipc_error.to_string()),
    }
}

/// The [`TransferSendError::Failed`] for a receiver frame that breaks the
/// transfer's order, naming `error_detail`.
fn build_malformed_answer(error_detail: &str) -> TransferSendError {
    TransferSendError::Failed {
        transfer_failure: TransferFailure::MalformedFrame {
            error_detail: error_detail.to_string(),
        },
    }
}

#[cfg(test)]
mod tests;
