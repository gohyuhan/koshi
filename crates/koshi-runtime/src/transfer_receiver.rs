//! The receiving side of a transfer: each chunk written into its file at the
//! file's held count, each file's SHA-256 checked at its `EntryDone`, each
//! file checked against the disk and synced in a settle pass once every
//! `EntryDone` arrived, and the receiver's answers written back. The session receives an upload's bytes,
//! and the viewer receives a download's bytes.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::error::IpcError;
use koshi_ipc::transfer::{
    decode_transfer_chunk_frame, pick_free_name, sanitize_received_name, OsFamily, Sha256Digest,
    TransferEntry, TransferFailure, TransferReceiverFrame, TransferSenderFrame,
};
use koshi_ipc::transport::{FrameReader, FrameWriter, ReceivedFrame, WorkProgress};
use sha2::Digest;

/// The bytes a file held when its receiving started or resumed: their count
/// and their SHA-256.
struct ResumedPrefix {
    /// How many bytes the file held, above `0`.
    byte_count: u64,
    /// The SHA-256 of those bytes as the receiving read them.
    sha256: Sha256Digest,
}

/// Where the receiving of one file stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceivingStage {
    /// The file waits for its chunks and its `EntryDone`.
    AwaitingBytes,
    /// The file's `EntryDone` matched its running SHA-256. The check of its
    /// resumed prefix against the disk, its sync, its mode and its
    /// modification time wait for the settle pass
    /// ([`settle_received_files`]).
    AwaitingSettle,
    /// The file passed the settle pass, and is synced and closed.
    Settled,
}

/// The receiving state of one file entry while its bytes arrive. The file is
/// open only while its bytes arrive and while the settle pass checks it: from
/// its first chunk, or the emptying of a restart, until its `EntryDone`
/// matches, and again in the settle pass.
pub struct ReceivingFile {
    /// The file's path.
    file_path: PathBuf,
    /// The file, open for writing at its held count, while its bytes arrive.
    open_file: Option<File>,
    /// The bytes the file holds.
    held_byte_count: u64,
    /// The SHA-256 of the held bytes.
    hasher: sha2::Sha256,
    /// Whether the file was sent again once after a hash mismatch.
    has_restarted: bool,
    /// Where the file's receiving stands.
    receiving_stage: ReceivingStage,
    /// The bytes the file held when its receiving started or last resumed,
    /// read back from the disk in the settle pass, or `None` for a file
    /// that held no byte then.
    resumed_prefix: Option<ResumedPrefix>,
}

impl ReceivingFile {
    /// The receiving state of the regular file at `file_path`, whose first
    /// `held_byte_count` bytes arrived before. A count above `0` opens the
    /// file without following a symbolic link
    /// ([`koshi_paths::open_regular_file_without_following`]), hashes those
    /// bytes and closes it. `work_progress` gets a step for each 64 KiB read.
    ///
    /// # Errors
    /// The open's or the read's error, or an error when the file ends before
    /// `held_byte_count` bytes.
    pub fn from_path(
        file_path: PathBuf,
        held_byte_count: u64,
        work_progress: &WorkProgress,
    ) -> io::Result<ReceivingFile> {
        let hasher = if held_byte_count == 0 {
            sha2::Sha256::new()
        } else {
            let mut held_file = open_received_file(&file_path)?;
            hash_file_start(&mut held_file, held_byte_count, work_progress)?
        };
        Ok(ReceivingFile::from_held_bytes(
            file_path,
            held_byte_count,
            hasher,
        ))
    }

    /// The receiving state of the regular file at `file_path` holding every
    /// byte it has: the file is opened without following a symbolic link
    /// ([`koshi_paths::open_regular_file_without_following`]), its size read,
    /// its bytes hashed, and closed. `work_progress` gets a step for each
    /// 64 KiB read.
    ///
    /// # Errors
    /// The open's or the read's error.
    pub fn from_held_file(
        file_path: PathBuf,
        work_progress: &WorkProgress,
    ) -> io::Result<ReceivingFile> {
        let mut held_file = open_received_file(&file_path)?;
        let held_byte_count = held_file.metadata()?.len();
        let hasher = hash_file_start(&mut held_file, held_byte_count, work_progress)?;
        Ok(ReceivingFile::from_held_bytes(
            file_path,
            held_byte_count,
            hasher,
        ))
    }

    /// The receiving state of the file at `file_path` whose first
    /// `held_byte_count` bytes `hasher` hashed, with those bytes as its
    /// resumed prefix.
    fn from_held_bytes(
        file_path: PathBuf,
        held_byte_count: u64,
        hasher: sha2::Sha256,
    ) -> ReceivingFile {
        let mut receiving_file = ReceivingFile {
            file_path,
            open_file: None,
            held_byte_count,
            hasher,
            has_restarted: false,
            receiving_stage: ReceivingStage::AwaitingBytes,
            resumed_prefix: None,
        };
        receiving_file.record_resumed_prefix();
        receiving_file
    }

    /// Record the bytes the file holds now as its resumed prefix, or none
    /// when it holds no byte.
    fn record_resumed_prefix(&mut self) {
        self.resumed_prefix = (self.held_byte_count > 0).then(|| ResumedPrefix {
            byte_count: self.held_byte_count,
            sha256: Sha256Digest::from_hasher(self.hasher.clone()),
        });
    }

    /// The bytes the file holds.
    #[must_use]
    pub fn get_held_byte_count(&self) -> u64 {
        self.held_byte_count
    }

    /// The SHA-256 of the bytes the file holds.
    #[must_use]
    pub fn compute_held_sha256(&self) -> Sha256Digest {
        Sha256Digest::from_hasher(self.hasher.clone())
    }

    /// Ready the file for a transfer that opened again and named
    /// `resumed_byte_count` held bytes. A count equal to the bytes the file
    /// holds keeps them as its resumed prefix, and `0` empties the file.
    /// Either way the file waits for its `EntryDone` again and may restart
    /// once more.
    ///
    /// Example: a file holds 6 bytes. `6` keeps them, `0` empties the file,
    /// and `3` is an error.
    ///
    /// # Errors
    /// An error for any other count, and the error of emptying the file.
    pub fn reset_for_resume(&mut self, resumed_byte_count: u64) -> io::Result<()> {
        if resumed_byte_count != self.held_byte_count {
            if resumed_byte_count != 0 {
                return Err(io::Error::other(
                    "a resumed held count fits no held bytes of a received file",
                ));
            }
            self.empty_file()?;
        }
        self.record_resumed_prefix();
        self.has_restarted = false;
        self.receiving_stage = ReceivingStage::AwaitingBytes;
        Ok(())
    }

    /// The file, open at its held count. The first call opens it
    /// ([`open_received_file`]); it stays open until the file is closed.
    ///
    /// # Errors
    /// The open's or the seek's error.
    fn open_for_writing(&mut self) -> io::Result<&mut File> {
        let open_file = match self.open_file.take() {
            Some(open_file) => open_file,
            None => {
                let mut opened_file = open_received_file(&self.file_path)?;
                opened_file.seek(SeekFrom::Start(self.held_byte_count))?;
                opened_file
            }
        };
        Ok(self.open_file.insert(open_file))
    }

    /// Empty the file, its held count, its SHA-256 and its resumed prefix.
    ///
    /// # Errors
    /// The open's, the truncation's or the seek's error.
    fn empty_file(&mut self) -> io::Result<()> {
        let open_file = self.open_for_writing()?;
        open_file.set_len(0)?;
        open_file.seek(SeekFrom::Start(0))?;
        self.held_byte_count = 0;
        self.hasher = sha2::Sha256::new();
        self.resumed_prefix = None;
        Ok(())
    }

    /// Whether the file's first bytes on the disk still equal its resumed
    /// prefix: `true` with no resumed prefix, `false` for a file now
    /// shorter than the prefix or whose first bytes differ.
    ///
    /// Example: the receiving resumed from `abc`, wrote `def`, and the disk
    /// now holds `xyzdef`. The answer is `false`.
    ///
    /// `work_progress` gets a step for each block hashed
    /// ([`hash_file_start`]). The file stays open.
    ///
    /// # Errors
    /// The open's, the seek's or the read's error.
    fn is_resumed_prefix_unchanged(&mut self, work_progress: &WorkProgress) -> io::Result<bool> {
        let Some(resumed_prefix) = &self.resumed_prefix else {
            return Ok(true);
        };
        let prefix_byte_count = resumed_prefix.byte_count;
        let prefix_sha256 = resumed_prefix.sha256;
        let open_file = self.open_for_writing()?;
        if open_file.metadata()?.len() < prefix_byte_count {
            return Ok(false);
        }
        open_file.seek(SeekFrom::Start(0))?;
        let disk_hasher = hash_file_start(open_file, prefix_byte_count, work_progress)?;
        Ok(Sha256Digest::from_hasher(disk_hasher) == prefix_sha256)
    }
}

/// Open the regular file at `file_path` for reading and writing without
/// following a symbolic link
/// ([`koshi_paths::open_regular_file_without_following`]).
///
/// # Errors
/// The open's error.
fn open_received_file(file_path: &Path) -> io::Result<File> {
    let mut file_options = OpenOptions::new();
    file_options.read(true).write(true);
    koshi_paths::open_regular_file_without_following(file_path, file_options)
}

/// Why the receiving of a transfer's files ended before every file matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferReceiveEnd {
    /// The receiver failed, and `TransferFailed` carried the failure to the
    /// sender.
    Failed(TransferFailure),
    /// The sender stopped with `SendFailed`.
    SenderFailed(TransferFailure),
    /// The connection ended.
    Disconnected,
}

/// Read chunk frames and `EntryDone` frames on a connection whose transfer is
/// open, until every file of `receiving_file_by_entry_index` matched its
/// SHA-256 and passed the settle pass. The map holds one entry per file
/// entry of `transfer_entries`, keyed by entry index.
///
/// 1. Each chunk is written at its entry's held count and answered with
///    [`TransferReceiverFrame::ChunkTaken`].
/// 2. Each `EntryDone` is checked against the running SHA-256: a match
///    closes the file and leaves it for the settle pass, a first mismatch
///    empties it and answers [`TransferReceiverFrame::EntriesRestarted`]
///    naming it, and a second mismatch fails the transfer.
/// 3. Once no file waits for its bytes, the settle pass runs as
///    `settle_received_files` states. No frame is read or answered during
///    it. One [`TransferReceiverFrame::EntriesRestarted`] then names every
///    file it restarted, in entry order, and the reading of step 1 starts
///    again.
///
/// `report_held_byte_count` gets the bytes every file holds, summed, once
/// before the first frame is read, then after each chunk and each restart.
/// `work_progress` gets the steps of the settle pass.
///
/// The caller then saves the files under their final names and writes the
/// finish frame.
///
/// Example: a transfer of 2 files, `a` resumed from 4 GiB and `b` new. `a`'s
/// `EntryDone` matches, `b`'s chunks are read and answered at once, then
/// `b`'s `EntryDone` matches, and only then are `a`'s 4 GiB hashed again and
/// both files synced.
///
/// # Errors
/// [`TransferReceiveEnd::Failed`] once `TransferFailed` went out for a
/// chunk, a frame that breaks a rule, or a settle pass that fails,
/// [`TransferReceiveEnd::SenderFailed`] for `SendFailed`, also when it
/// arrives after an answer could not be written, and
/// [`TransferReceiveEnd::Disconnected`] when the connection ends.
pub fn receive_transfer_files(
    frame_reader: &mut FrameReader,
    frame_writer: &mut FrameWriter,
    transfer_entries: &[TransferEntry],
    receiving_file_by_entry_index: &mut HashMap<u32, ReceivingFile>,
    work_progress: &WorkProgress,
    mut report_held_byte_count: impl FnMut(u64),
) -> Result<(), TransferReceiveEnd> {
    let mut reported_byte_count_by_entry = vec![0u64; transfer_entries.len()];
    let mut held_byte_count_sum = 0u64;
    for (entry_index, receiving_file) in receiving_file_by_entry_index.iter() {
        if let Some(reported_byte_count) =
            reported_byte_count_by_entry.get_mut(*entry_index as usize)
        {
            *reported_byte_count = receiving_file.held_byte_count;
            held_byte_count_sum += receiving_file.held_byte_count;
        }
    }
    report_held_byte_count(held_byte_count_sum);
    let mut report_entry_held_byte_count = |entry_index: u32, held_byte_count: u64| {
        let reported_byte_count = &mut reported_byte_count_by_entry[entry_index as usize];
        held_byte_count_sum = held_byte_count_sum - *reported_byte_count + held_byte_count;
        *reported_byte_count = held_byte_count;
        report_held_byte_count(held_byte_count_sum);
    };
    let mut awaiting_bytes_count = receiving_file_by_entry_index
        .values()
        .filter(|receiving_file| receiving_file.receiving_stage == ReceivingStage::AwaitingBytes)
        .count();
    loop {
        while awaiting_bytes_count > 0 {
            let received_frame = match frame_reader.recv_message_or_binary::<TransferSenderFrame>()
            {
                Ok(received_frame) => received_frame,
                Err(IpcError::MalformedFrame { error_detail }) => {
                    return Err(send_transfer_failure(
                        frame_writer,
                        TransferFailure::MalformedFrame {
                            error_detail: sanitize_reported_text(&error_detail),
                        },
                    ));
                }
                Err(_) => return Err(TransferReceiveEnd::Disconnected),
            };
            let frame_answer = match received_frame {
                ReceivedFrame::Binary(frame_payload) => take_transfer_chunk(
                    frame_payload,
                    transfer_entries,
                    receiving_file_by_entry_index,
                ),
                ReceivedFrame::Message(TransferSenderFrame::EntryDone {
                    entry_index,
                    sha256,
                }) => {
                    let entry_answer = check_entry_done(
                        entry_index,
                        sha256,
                        transfer_entries,
                        receiving_file_by_entry_index,
                    );
                    if matches!(entry_answer, Ok(None)) {
                        awaiting_bytes_count -= 1;
                    }
                    entry_answer
                }
                ReceivedFrame::Message(TransferSenderFrame::SendFailed { transfer_failure }) => {
                    return Err(TransferReceiveEnd::SenderFailed(transfer_failure));
                }
                ReceivedFrame::Message(TransferSenderFrame::HeldBytesAccepted { .. }) => {
                    Err(TransferFailure::MalformedFrame {
                        error_detail: "the sender named held bytes after the transfer opened"
                            .to_string(),
                    })
                }
            };
            match frame_answer {
                Ok(Some(receiver_frame)) => {
                    match &receiver_frame {
                        TransferReceiverFrame::ChunkTaken { entry_index, .. } => {
                            report_entry_held_byte_count(
                                *entry_index,
                                receiving_file_by_entry_index[entry_index].held_byte_count,
                            );
                        }
                        TransferReceiverFrame::EntriesRestarted { entry_indexes } => {
                            for entry_index in entry_indexes {
                                report_entry_held_byte_count(*entry_index, 0);
                            }
                        }
                        _ => {}
                    }
                    if frame_writer.send(&receiver_frame).is_err() {
                        return Err(read_sender_failure(frame_reader));
                    }
                }
                Ok(None) => {}
                Err(transfer_failure) => {
                    return Err(send_transfer_failure(frame_writer, transfer_failure));
                }
            }
        }
        let restarted_entry_indexes = settle_received_files(
            transfer_entries,
            receiving_file_by_entry_index,
            work_progress,
        )
        .map_err(|transfer_failure| send_transfer_failure(frame_writer, transfer_failure))?;
        if restarted_entry_indexes.is_empty() {
            return Ok(());
        }
        for entry_index in &restarted_entry_indexes {
            report_entry_held_byte_count(*entry_index, 0);
        }
        awaiting_bytes_count += restarted_entry_indexes.len();
        let restarted_frame = TransferReceiverFrame::EntriesRestarted {
            entry_indexes: restarted_entry_indexes,
        };
        if frame_writer.send(&restarted_frame).is_err() {
            return Err(read_sender_failure(frame_reader));
        }
    }
}

/// Read the frames the sender wrote before the connection ended, after an
/// answer could not be written. A `SendFailed` among them gives
/// [`TransferReceiveEnd::SenderFailed`]. A read that fails first gives
/// [`TransferReceiveEnd::Disconnected`]. Every other frame is skipped.
///
/// Example: the sender writes a chunk, then `SendFailed` with
/// `SourceChanged`, then closes. The `ChunkTaken` write fails, and the
/// receiver still reads `SendFailed`.
fn read_sender_failure(frame_reader: &mut FrameReader) -> TransferReceiveEnd {
    loop {
        match frame_reader.recv_message_or_binary::<TransferSenderFrame>() {
            Ok(ReceivedFrame::Message(TransferSenderFrame::SendFailed { transfer_failure })) => {
                return TransferReceiveEnd::SenderFailed(transfer_failure);
            }
            Ok(_) => {}
            Err(_) => return TransferReceiveEnd::Disconnected,
        }
    }
}

/// Write `transfer_failure` as [`TransferReceiverFrame::TransferFailed`] and
/// return it as [`TransferReceiveEnd::Failed`]. A write that fails is
/// ignored: the connection ends either way.
pub fn send_transfer_failure(
    frame_writer: &mut FrameWriter,
    transfer_failure: TransferFailure,
) -> TransferReceiveEnd {
    let _ = frame_writer.send(&TransferReceiverFrame::TransferFailed {
        transfer_failure: transfer_failure.clone(),
    });
    TransferReceiveEnd::Failed(transfer_failure)
}

/// The OS error `io_error` as the detail a refusal or a failure carries,
/// filtered by [`sanitize_reported_text`].
pub(crate) fn format_io_error_detail(io_error: &io::Error) -> String {
    sanitize_reported_text(&io_error.to_string())
}

/// The path each entry of `transfer_entries` takes inside the folder that
/// receives it, in entry order, its components joined with `/`.
///
/// Each entry's own name passes [`sanitize_received_name`] for
/// `receiver_os_family`, under the received path of its parent folder. A name
/// that another entry of the same folder already took, compared without regard
/// to case, takes the first free ` (2)`, ` (3)`, … before its extension.
///
/// - `["a.png", "A.PNG"]` → `["a.png", "A (2).PNG"]`
/// - `["Docs", "Docs/x?.txt"]` on Windows → `["Docs", "Docs/x_.txt"]`
pub fn compute_received_relative_paths(
    transfer_entries: &[TransferEntry],
    receiver_os_family: OsFamily,
) -> Vec<String> {
    let mut received_path_by_relative_path: HashMap<&str, String> = HashMap::new();
    let mut taken_names_by_received_parent: HashMap<String, HashSet<String>> = HashMap::new();
    let mut received_relative_paths = Vec::with_capacity(transfer_entries.len());
    for transfer_entry in transfer_entries {
        let (received_parent_path, entry_name) = match transfer_entry.relative_path.rsplit_once('/')
        {
            Some((parent_relative_path, entry_name)) => (
                received_path_by_relative_path
                    .get(parent_relative_path)
                    .cloned()
                    .unwrap_or_default(),
                entry_name,
            ),
            None => (String::new(), transfer_entry.relative_path.as_str()),
        };
        let taken_names = taken_names_by_received_parent
            .entry(received_parent_path.clone())
            .or_default();
        let received_name = pick_free_name(
            &sanitize_received_name(entry_name, receiver_os_family),
            taken_names,
        );
        taken_names.insert(received_name.to_lowercase());
        let received_relative_path = if received_parent_path.is_empty() {
            received_name
        } else {
            format!("{received_parent_path}/{received_name}")
        };
        received_path_by_relative_path.insert(
            &transfer_entry.relative_path,
            received_relative_path.clone(),
        );
        received_relative_paths.push(received_relative_path);
    }
    received_relative_paths
}

/// The SHA-256 of the first `byte_count` bytes of `received_file`, read from
/// its current position, 64 KiB at a time. `work_progress` gets a step for
/// each read.
///
/// # Errors
/// The read's error, or an error when the file ends before `byte_count`
/// bytes.
fn hash_file_start(
    received_file: &mut File,
    byte_count: u64,
    work_progress: &WorkProgress,
) -> io::Result<sha2::Sha256> {
    let mut hasher = sha2::Sha256::new();
    let mut read_buffer = vec![0u8; 64 * 1024];
    let mut remaining_byte_count = byte_count;
    while remaining_byte_count > 0 {
        let wanted_byte_count = read_buffer
            .len()
            .min(usize::try_from(remaining_byte_count).unwrap_or(usize::MAX));
        let read_byte_count = received_file.read(&mut read_buffer[..wanted_byte_count])?;
        if read_byte_count == 0 {
            return Err(io::Error::other(
                "a received file ended before its held bytes",
            ));
        }
        hasher.update(&read_buffer[..read_byte_count]);
        remaining_byte_count -= read_byte_count as u64;
        work_progress.record_step();
    }
    Ok(hasher)
}

/// Write one chunk frame's bytes into its file and answer with
/// [`TransferReceiverFrame::ChunkTaken`].
///
/// # Errors
/// [`TransferFailure::MalformedFrame`] for a frame that is not a transfer
/// chunk; [`TransferFailure::InvalidEntryIndex`] for an entry that is not a
/// file or is done; [`TransferFailure::UnexpectedByteOffset`] for a chunk that
/// does not start at the held count;
/// [`TransferFailure::ByteCountExceeded`] for a byte past the entry's size;
/// [`TransferFailure::EntryIncomplete`] for a last chunk that ends before the
/// entry's size; [`TransferFailure::WriteFailed`] when the write fails.
fn take_transfer_chunk(
    frame_payload: Vec<u8>,
    transfer_entries: &[TransferEntry],
    receiving_file_by_entry_index: &mut HashMap<u32, ReceivingFile>,
) -> Result<Option<TransferReceiverFrame>, TransferFailure> {
    let chunk_frame = decode_transfer_chunk_frame(frame_payload).map_err(|decode_error| {
        TransferFailure::MalformedFrame {
            error_detail: decode_error.to_string(),
        }
    })?;
    let entry_index = chunk_frame.get_entry_index();
    let receiving_file = match receiving_file_by_entry_index.get_mut(&entry_index) {
        Some(receiving_file) if receiving_file.receiving_stage == ReceivingStage::AwaitingBytes => {
            receiving_file
        }
        _ => return Err(TransferFailure::InvalidEntryIndex { entry_index }),
    };
    let entry_byte_count = transfer_entries[entry_index as usize].byte_count;
    if chunk_frame.get_byte_offset() != receiving_file.held_byte_count {
        return Err(TransferFailure::UnexpectedByteOffset {
            entry_index,
            expected_byte_offset: receiving_file.held_byte_count,
            received_byte_offset: chunk_frame.get_byte_offset(),
        });
    }
    let chunk_bytes = chunk_frame.get_chunk_bytes();
    let held_byte_count = receiving_file.held_byte_count + chunk_bytes.len() as u64;
    if held_byte_count > entry_byte_count {
        return Err(TransferFailure::ByteCountExceeded {
            entry_index,
            byte_count: entry_byte_count,
        });
    }
    if chunk_frame.is_last_chunk() && held_byte_count != entry_byte_count {
        return Err(TransferFailure::EntryIncomplete {
            entry_index,
            held_byte_count,
            byte_count: entry_byte_count,
        });
    }
    receiving_file
        .open_for_writing()
        .and_then(|open_file| open_file.write_all(chunk_bytes))
        .map_err(|write_error| TransferFailure::WriteFailed {
            error_detail: format_io_error_detail(&write_error),
        })?;
    receiving_file.hasher.update(chunk_bytes);
    receiving_file.held_byte_count = held_byte_count;
    Ok(Some(TransferReceiverFrame::ChunkTaken {
        entry_index,
        held_byte_count,
    }))
}

/// Check one `EntryDone` against the file's running SHA-256.
///
/// A match closes the file and leaves it for the settle pass
/// ([`settle_received_files`]), and answers nothing. A first mismatch
/// empties and closes the file ([`restart_received_file`]) and answers
/// [`TransferReceiverFrame::EntriesRestarted`] naming it.
///
/// # Errors
/// [`TransferFailure::InvalidEntryIndex`] for an entry that is not a file or
/// does not wait for its bytes; [`TransferFailure::EntryIncomplete`] for a
/// file that holds fewer bytes than its size;
/// [`TransferFailure::HashMismatch`] for a second mismatch;
/// [`TransferFailure::WriteFailed`] when the emptying fails.
fn check_entry_done(
    entry_index: u32,
    sha256: Sha256Digest,
    transfer_entries: &[TransferEntry],
    receiving_file_by_entry_index: &mut HashMap<u32, ReceivingFile>,
) -> Result<Option<TransferReceiverFrame>, TransferFailure> {
    let receiving_file = match receiving_file_by_entry_index.get_mut(&entry_index) {
        Some(receiving_file) if receiving_file.receiving_stage == ReceivingStage::AwaitingBytes => {
            receiving_file
        }
        _ => return Err(TransferFailure::InvalidEntryIndex { entry_index }),
    };
    let transfer_entry = &transfer_entries[entry_index as usize];
    if receiving_file.held_byte_count != transfer_entry.byte_count {
        return Err(TransferFailure::EntryIncomplete {
            entry_index,
            held_byte_count: receiving_file.held_byte_count,
            byte_count: transfer_entry.byte_count,
        });
    }
    if Sha256Digest::from_hasher(receiving_file.hasher.clone()) != sha256 {
        restart_received_file(entry_index, receiving_file)?;
        return Ok(Some(TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![entry_index],
        }));
    }
    receiving_file.open_file = None;
    receiving_file.receiving_stage = ReceivingStage::AwaitingSettle;
    Ok(None)
}

/// Empty and close the file of entry `entry_index` after a mismatch, and set
/// it waiting for its bytes again. Its next chunk opens it again.
///
/// # Errors
/// [`TransferFailure::HashMismatch`] when the file restarted before, and
/// [`TransferFailure::WriteFailed`] when the emptying fails.
fn restart_received_file(
    entry_index: u32,
    receiving_file: &mut ReceivingFile,
) -> Result<(), TransferFailure> {
    if receiving_file.has_restarted {
        return Err(TransferFailure::HashMismatch { entry_index });
    }
    receiving_file
        .empty_file()
        .map_err(|io_error| TransferFailure::WriteFailed {
            error_detail: format_io_error_detail(&io_error),
        })?;
    receiving_file.open_file = None;
    receiving_file.has_restarted = true;
    receiving_file.receiving_stage = ReceivingStage::AwaitingBytes;
    Ok(())
}

/// Settle every file of `receiving_file_by_entry_index` whose `EntryDone`
/// matched, in entry order, and hand back the entries it restarted, in entry
/// order.
///
/// For each file:
///
/// 1. The file opens again, and its resumed prefix is checked against the
///    disk ([`ReceivingFile::is_resumed_prefix_unchanged`]). A first
///    mismatch empties and closes the file and restarts it
///    ([`restart_received_file`]); the caller answers it.
/// 2. Otherwise the file is synced, gets its mode (`0700` for an entry the
///    owner may run, else `0600`, on Unix) and its modification time, and
///    closes. `work_progress` gets a step. A modification time this system
///    cannot hold ([`compute_modified_time`]), or one the file system
///    refuses, leaves the file with the time it was written, and a warning
///    names it.
///
/// Example: entries `0` and `1` wait. The disk bytes of entry `0`'s resumed
/// prefix changed, so entry `0` is emptied, entry `1` is synced and closed,
/// and `[0]` comes back.
///
/// # Errors
/// [`TransferFailure::HashMismatch`] for a second mismatch, and
/// [`TransferFailure::WriteFailed`] when the open, the read of the resumed
/// prefix, the emptying or the sync fails.
fn settle_received_files(
    transfer_entries: &[TransferEntry],
    receiving_file_by_entry_index: &mut HashMap<u32, ReceivingFile>,
    work_progress: &WorkProgress,
) -> Result<Vec<u32>, TransferFailure> {
    let fail_write = |io_error: io::Error| TransferFailure::WriteFailed {
        error_detail: format_io_error_detail(&io_error),
    };
    let mut settling_entry_indexes: Vec<u32> = receiving_file_by_entry_index
        .iter()
        .filter(|(_, receiving_file)| {
            receiving_file.receiving_stage == ReceivingStage::AwaitingSettle
        })
        .map(|(entry_index, _)| *entry_index)
        .collect();
    settling_entry_indexes.sort_unstable();
    let mut restarted_entry_indexes = Vec::new();
    for entry_index in settling_entry_indexes {
        let Some(receiving_file) = receiving_file_by_entry_index.get_mut(&entry_index) else {
            continue;
        };
        if !receiving_file
            .is_resumed_prefix_unchanged(work_progress)
            .map_err(fail_write)?
        {
            restart_received_file(entry_index, receiving_file)?;
            restarted_entry_indexes.push(entry_index);
            continue;
        }
        let transfer_entry = &transfer_entries[entry_index as usize];
        let open_file = receiving_file.open_for_writing().map_err(fail_write)?;
        open_file.sync_all().map_err(fail_write)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let file_mode = if transfer_entry.is_owner_executable {
                0o700
            } else {
                0o600
            };
            open_file
                .set_permissions(std::fs::Permissions::from_mode(file_mode))
                .map_err(fail_write)?;
        }
        if let Some(modified_unix_ms) = transfer_entry.modified_unix_ms {
            let modified_result = match compute_modified_time(modified_unix_ms) {
                Some(modified_at) => open_file.set_modified(modified_at),
                None => Err(io::Error::other(format!(
                    "{modified_unix_ms} ms from 1970 is outside the times this system holds"
                ))),
            };
            if let Err(modified_error) = modified_result {
                tracing::warn!(
                    %modified_error,
                    "a received file keeps the time it was written, not its own modification time"
                );
            }
        }
        receiving_file.open_file = None;
        receiving_file.receiving_stage = ReceivingStage::Settled;
        work_progress.record_step();
    }
    Ok(restarted_entry_indexes)
}

/// The moment `modified_unix_ms` milliseconds after the Unix epoch, before
/// it for a negative count, or `None` when this system's time type cannot
/// hold it.
///
/// Example: `1500` gives the epoch plus 1.5 seconds. On Windows, whose times
/// start in 1601, `i64::MIN` gives `None`.
fn compute_modified_time(modified_unix_ms: i64) -> Option<SystemTime> {
    let offset_duration = Duration::from_millis(modified_unix_ms.unsigned_abs());
    if modified_unix_ms >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(offset_duration)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(offset_duration)
    }
}

#[cfg(test)]
mod tests;
