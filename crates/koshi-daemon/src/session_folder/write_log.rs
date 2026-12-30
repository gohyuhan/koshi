//! The append-only byte log that holds bytes written through a session
//! folder before they are saved on the session machine. The spool and
//! each outbox entry use one log.
//!
//! Record layout: one kind byte. `W` holds a little-endian starting
//! offset (`u64`), a little-endian byte count (`u32`) and the bytes
//! inline. `T` holds a little-endian new file length (`u64`). `S` holds
//! a little-endian new file length, a cleared range start (`u64`), and
//! a cleared range length (`u64`). `Z` holds a cleared range start and
//! length (`u64`). `M` holds an access time and a modification time that an
//! app set, each as one kind byte (0 for no time, 1 for the time of the save, 2
//! for a stored time) and a little-endian nanosecond count since the Unix epoch
//! (`i64`). Each later `W`, `T`, `S` or `Z` record ends the modification time
//! of an earlier `M` record. `C` holds a little-endian commit start offset
//! (`u64`) and a little-endian CRC-32 (`u32`) of the log bytes from the
//! commit start offset up to the first byte of this `C` record. Each
//! commit ends with one `C` record.
//!
//! Open walks records from offset 0. Records between two `C` records
//! stay staged until the `C` that closes them is accepted. When the
//! walk meets a `C` record whose commit start offset equals the end of
//! the previous accepted commit, or 0 for the first commit, open
//! computes the CRC-32 of the bytes from the commit start offset to the
//! `C` offset. A match accepts the commit and applies the staged records
//! of the previous accepted commit.
//!
//! 1. If the CRC-32 of a commit does not match and its `C` record ends
//!    at the end of the file, open cuts the file to that commit's start
//!    offset.
//! 2. If the CRC-32 of a commit does not match and bytes follow its `C`
//!    record, open returns `InvalidData` and changes nothing on disk.
//! 3. If the walk stopped early or staged records remain with no closing
//!    `C`, open reads the last `C` record of the file. If those bytes
//!    form a `C` record whose commit start offset is at or past the end
//!    of the last accepted commit and before its own offset, and whose
//!    CRC-32 matches, open returns `InvalidData` and changes nothing on
//!    disk. Otherwise open cuts the file to the end of the last accepted
//!    commit.
//! 4. If an accepted commit ends at the end of the file, open applies
//!    its staged records and keeps the file.
//! 5. An empty file opens as an empty log.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use koshi_ipc::file_service::{EntryTime, EntryTimes, WrittenRange};
use koshi_storage::disk_sync::{sync_file, SyncStrength};

const WRITE_RECORD_KIND: u8 = b'W';
const TRUNCATE_RECORD_KIND: u8 = b'T';
const SHRINK_RECORD_KIND: u8 = b'S';
const ZERO_RECORD_KIND: u8 = b'Z';
const TIMES_RECORD_KIND: u8 = b'M';
const COMMIT_RECORD_KIND: u8 = b'C';
const WRITE_RECORD_HEADER_BYTE_COUNT: u64 = 1 + 8 + 4;
const TRUNCATE_RECORD_BYTE_COUNT: u64 = 1 + 8;
const SHRINK_RECORD_BYTE_COUNT: u64 = 1 + 8 + 8 + 8;
const ZERO_RECORD_BYTE_COUNT: u64 = 1 + 8 + 8;
const ENTRY_TIME_BYTE_COUNT: usize = 1 + 8;
const TIMES_RECORD_BYTE_COUNT: u64 = 1 + 2 * ENTRY_TIME_BYTE_COUNT as u64;
const COMMIT_RECORD_BYTE_COUNT: u64 = 1 + 8 + 4;
const COPY_CHUNK_BYTE_COUNT: usize = 64 * 1024;

/// One dirty byte range in a snapshot of a write log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotRange {
    /// The offset in the file the range starts at.
    pub(crate) start_offset_byte_count: u64,
    /// How many bytes the range holds.
    pub(crate) byte_count: u64,
    /// Where the range's bytes start in the log file. `None` means
    /// the range holds zero bytes.
    pub(crate) data_offset_in_log: Option<u64>,
}

/// The dirty ranges of one write log, without their bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogSnapshot {
    /// The dirty ranges, in offset order without overlaps.
    pub(crate) ranges: Vec<SnapshotRange>,
    /// The times that apps set. The modification time is `None` when a write
    /// followed it.
    pub(crate) entry_times: EntryTimes,
}

/// Combine adjacent file offsets. The source records keep their own log offsets.
pub(super) fn merge_file_ranges(ranges: &[SnapshotRange]) -> Vec<WrittenRange> {
    let mut merged: Vec<WrittenRange> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if last.start_offset_byte_count.checked_add(last.byte_count)
                == Some(range.start_offset_byte_count)
            {
                last.byte_count += range.byte_count;
                continue;
            }
        }
        merged.push(WrittenRange {
            start_offset_byte_count: range.start_offset_byte_count,
            byte_count: range.byte_count,
        });
    }
    merged
}

impl SnapshotRange {
    /// Read one chunk of `range` from `data_file` or fill zeros.
    pub(crate) fn read_chunk(
        &self,
        data_file: &File,
        chunk_offset_byte_count: u64,
        chunk_bytes: &mut [u8],
    ) -> io::Result<()> {
        match self.data_offset_in_log {
            Some(data_offset_in_log) => {
                let log_offset = data_offset_in_log
                    .checked_add(chunk_offset_byte_count)
                    .ok_or_else(invalid_log_data)?;
                file_read_exact_at(data_file, log_offset, chunk_bytes)
            }
            None => {
                chunk_bytes.fill(0);
                Ok(())
            }
        }
    }
}

impl LogSnapshot {
    /// The file ranges in the same order as the streamed bytes.
    pub(crate) fn written_ranges(&self) -> Vec<WrittenRange> {
        merge_file_ranges(&self.ranges)
    }

    /// Whether a dirty byte stands in
    /// `[start_offset_byte_count, end_offset_byte_count)` of the file.
    pub(crate) fn has_bytes_between(
        &self,
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
    ) -> bool {
        let first_range_index = self.ranges.partition_point(|range| {
            range.start_offset_byte_count + range.byte_count <= start_offset_byte_count
        });
        self.ranges
            .get(first_range_index)
            .is_some_and(|range| range.start_offset_byte_count < end_offset_byte_count)
    }

    /// Copy the dirty bytes that intersect `output_slice`, whose first byte
    /// stands at `start_offset_byte_count`, from `data_file` into it.
    pub(crate) fn overlay_into(
        &self,
        data_file: &File,
        start_offset_byte_count: u64,
        output_slice: &mut [u8],
    ) -> io::Result<()> {
        let end_offset_byte_count = start_offset_byte_count + output_slice.len() as u64;
        overlay_ranges_into(
            &self.ranges,
            data_file,
            start_offset_byte_count,
            end_offset_byte_count,
            output_slice,
        )
    }

    /// Copy every dirty range into `target` in bounded chunks, then the times.
    pub(crate) fn copy_into_write_log(
        &self,
        source_data_file: &File,
        target: &mut LogCommit<'_>,
        target_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        for range in &self.ranges {
            match range.data_offset_in_log {
                Some(_) => {
                    target.append_write_streamed(
                        range.start_offset_byte_count,
                        range.byte_count,
                        0,
                        target_folder_path,
                        |streamed_byte_count, chunk| {
                            range.read_chunk(source_data_file, streamed_byte_count, chunk)
                        },
                    )?;
                }
                None => {
                    target.append_zero_range(
                        range.start_offset_byte_count,
                        range.byte_count,
                        target_folder_path,
                    )?;
                }
            }
        }
        target.append_times(self.entry_times, target_folder_path)
    }

    #[cfg(test)]
    pub(crate) fn materialize_range_bytes(&self, data_file: &File) -> io::Result<Vec<u8>> {
        let mut range_bytes = Vec::new();
        for range in &self.ranges {
            let byte_count = usize::try_from(range.byte_count).map_err(|_| invalid_log_data())?;
            let start = range_bytes.len();
            let end = start.checked_add(byte_count).ok_or_else(invalid_log_data)?;
            range_bytes.resize(end, 0);
            range.read_chunk(data_file, 0, &mut range_bytes[start..end])?;
        }
        Ok(range_bytes)
    }
}

/// Copy the bytes of `ranges`, which stand in the log file `data_file`, that
/// intersect `[start_offset_byte_count, end_offset_byte_count)` into
/// `output_slice`, whose first byte stands at `start_offset_byte_count`.
fn overlay_ranges_into(
    ranges: &[SnapshotRange],
    data_file: &File,
    start_offset_byte_count: u64,
    end_offset_byte_count: u64,
    output_slice: &mut [u8],
) -> io::Result<()> {
    for extent in ranges {
        let Some(extent_end) = extent
            .start_offset_byte_count
            .checked_add(extent.byte_count)
        else {
            return Err(invalid_log_data());
        };
        let overlap_start = extent.start_offset_byte_count.max(start_offset_byte_count);
        let overlap_end = extent_end.min(end_offset_byte_count);
        if overlap_start >= overlap_end {
            continue;
        }
        let overlap_byte_count =
            usize::try_from(overlap_end - overlap_start).map_err(|_| invalid_log_data())?;
        let output_offset = usize::try_from(overlap_start - start_offset_byte_count)
            .map_err(|_| invalid_log_data())?;
        let output_end = output_offset
            .checked_add(overlap_byte_count)
            .ok_or_else(invalid_log_data)?;
        let output_piece = output_slice
            .get_mut(output_offset..output_end)
            .ok_or_else(invalid_log_data)?;
        match extent.data_offset_in_log {
            Some(data_offset_in_log) => {
                let log_offset = data_offset_in_log
                    .checked_add(overlap_start - extent.start_offset_byte_count)
                    .ok_or_else(invalid_log_data)?;
                file_read_exact_at(data_file, log_offset, output_piece)?;
            }
            None => {
                output_piece.fill(0);
            }
        }
    }
    Ok(())
}

fn invalid_log_data() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "the write log range is invalid")
}

/// A failed append to a write log.
#[derive(Debug)]
pub(crate) enum WriteLogError {
    /// The volume holds no space for the record.
    NoSpace,
    /// Reading or writing the log failed.
    Io(io::Error),
}

impl From<io::Error> for WriteLogError {
    fn from(io_error: io::Error) -> Self {
        if is_no_space_error(&io_error) {
            WriteLogError::NoSpace
        } else {
            WriteLogError::Io(io_error)
        }
    }
}

/// Whether `io_error` reports a full volume or quota.
pub(crate) fn is_no_space_error(io_error: &io::Error) -> bool {
    if io_error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    let raw_os_error = io_error.raw_os_error();
    #[cfg(unix)]
    {
        // ENOSPC, EDQUOT on Linux and macOS.
        if matches!(raw_os_error, Some(28) | Some(69) | Some(122)) {
            return true;
        }
    }
    #[cfg(windows)]
    {
        // ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL.
        if matches!(raw_os_error, Some(112) | Some(39)) {
            return true;
        }
    }
    let _ = raw_os_error;
    false
}

/// One parsed record waiting for the `C` record that closes its commit.
#[derive(Debug)]
enum StagedRecord {
    /// A `W` record writes bytes at a file offset.
    Write {
        extent: SnapshotRange,
        new_file_length_bytes: u64,
    },
    /// A `T` record sets the file length.
    Truncate { new_length_bytes: u64 },
    /// An `S` record clears one range and sets the file length.
    Shrink {
        extent: SnapshotRange,
        new_length_bytes: u64,
    },
    /// A `Z` record writes zeros at a file offset.
    Zero {
        extent: SnapshotRange,
        new_file_length_bytes: u64,
    },
    /// An `M` record sets times.
    Times { entry_times: EntryTimes },
}

/// The replay state of one write log.
#[derive(Debug)]
struct ReplayState {
    extents: Vec<SnapshotRange>,
    file_length_bytes: u64,
    has_truncate: bool,
    entry_times: EntryTimes,
}

impl ReplayState {
    fn new() -> Self {
        ReplayState {
            extents: Vec::new(),
            file_length_bytes: 0,
            has_truncate: false,
            entry_times: EntryTimes::default(),
        }
    }

    fn apply_record(&mut self, record: StagedRecord) {
        if !matches!(record, StagedRecord::Times { .. }) {
            self.entry_times.modified_time = None;
        }
        match record {
            StagedRecord::Times { entry_times } => self.entry_times.apply_later_times(entry_times),
            StagedRecord::Write {
                extent,
                new_file_length_bytes,
            } => {
                apply_extent(&mut self.extents, extent);
                self.file_length_bytes = self.file_length_bytes.max(new_file_length_bytes);
            }
            StagedRecord::Truncate { new_length_bytes } => {
                apply_truncate_to_state(
                    &mut self.extents,
                    &mut self.has_truncate,
                    &mut self.file_length_bytes,
                    new_length_bytes,
                );
            }
            StagedRecord::Shrink {
                extent,
                new_length_bytes,
            } => {
                apply_extent(&mut self.extents, extent);
                apply_truncate_to_state(
                    &mut self.extents,
                    &mut self.has_truncate,
                    &mut self.file_length_bytes,
                    new_length_bytes,
                );
            }
            StagedRecord::Zero {
                extent,
                new_file_length_bytes,
            } => {
                apply_extent(&mut self.extents, extent);
                self.file_length_bytes = self.file_length_bytes.max(new_file_length_bytes);
            }
        }
    }
}

/// One accepted `C` record whose staged records are not yet applied.
struct PendingCommit {
    record_end_byte_count: u64,
    staged_records: Vec<StagedRecord>,
}

/// How the replay walk classified the end of the file.
#[derive(Debug, PartialEq, Eq)]
enum ReplayEnd {
    /// The last accepted commit stands at the end of the file and its
    /// CRC-32 matched, or the file is empty.
    Committed,
    /// The last commit ends at the end of the file and its CRC-32 does
    /// not match.
    TornLastCommit { cut_to_byte_count: u64 },
    /// The tail after the last accepted commit holds no complete commit.
    UnfinishedTail { cut_to_byte_count: u64 },
    /// An intact commit stands at the end of the file after damage.
    DamagedBeforeLastCommit,
}

/// The result of replaying one write log up to `file_byte_count`.
struct ReplayResult {
    replay_state: ReplayState,
    end: ReplayEnd,
}

/// One write log file open for appending and reading.
#[derive(Debug)]
pub(crate) struct WriteLog {
    data_file: File,
    data_file_path: PathBuf,
    log_end_offset: u64,
    file_length_bytes: u64,
    has_truncate: bool,
    extents: Vec<SnapshotRange>,
    entry_times: EntryTimes,
    commit_hasher: crc32fast::Hasher,
}

/// One open edit of a write log. Record appends run only inside
/// [`WriteLog::commit_append`].
pub(crate) struct LogCommit<'log> {
    log: &'log mut WriteLog,
}

impl WriteLog {
    /// Create an empty log at `data_file_path` with a zero file length,
    /// mode 0600 on Unix.
    pub(crate) fn create(data_file_path: PathBuf) -> io::Result<WriteLog> {
        let data_file = create_private_file(&data_file_path)?;
        Ok(WriteLog {
            data_file,
            data_file_path,
            log_end_offset: 0,
            file_length_bytes: 0,
            has_truncate: false,
            extents: Vec::new(),
            entry_times: EntryTimes::default(),
            commit_hasher: crc32fast::Hasher::new(),
        })
    }

    /// Open the log at `data_file_path` and replay its committed
    /// records. Open checks the CRC-32 of every commit. A mismatch in
    /// the last commit cuts the file to that commit's start offset. A
    /// mismatch in a commit followed by more bytes returns
    /// [`io::ErrorKind::InvalidData`] and changes nothing on disk. The
    /// file cut ends before the first byte that is not part of a
    /// complete commit. A cut logs one warning with the removed and kept
    /// byte counts.
    pub(crate) fn open(data_file_path: PathBuf) -> io::Result<WriteLog> {
        let data_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&data_file_path)?;
        let file_byte_count = data_file.metadata()?.len();
        let replay = replay_write_log(&data_file, file_byte_count)?;
        let log_end_offset = match replay.end {
            ReplayEnd::Committed => file_byte_count,
            ReplayEnd::TornLastCommit { cut_to_byte_count } => {
                let kept_byte_count = cut_to_byte_count;
                let cut_byte_count = file_byte_count - kept_byte_count;
                data_file.set_len(kept_byte_count)?;
                data_file.sync_all()?;
                tracing::warn!(
                    "a session folder write log cut its last commit after a checksum mismatch: {cut_byte_count} bytes removed, {kept_byte_count} bytes kept"
                );
                kept_byte_count
            }
            ReplayEnd::UnfinishedTail { cut_to_byte_count } => {
                let kept_byte_count = cut_to_byte_count;
                let cut_byte_count = file_byte_count - kept_byte_count;
                data_file.set_len(kept_byte_count)?;
                data_file.sync_all()?;
                tracing::warn!(
                    "a session folder write log cut an unfinished edit: {cut_byte_count} bytes removed, {kept_byte_count} bytes kept"
                );
                kept_byte_count
            }
            ReplayEnd::DamagedBeforeLastCommit => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the write log is damaged before its last commit",
                ))
            }
        };
        Ok(WriteLog {
            data_file,
            data_file_path,
            log_end_offset,
            file_length_bytes: replay.replay_state.file_length_bytes,
            has_truncate: replay.replay_state.has_truncate,
            extents: replay.replay_state.extents,
            entry_times: replay.replay_state.entry_times,
            commit_hasher: crc32fast::Hasher::new(),
        })
    }

    /// Write `record_bytes` at `log_end_offset`, add them to the commit
    /// CRC-32, and advance `log_end_offset`.
    fn write_record_bytes(&mut self, record_bytes: &[u8]) -> io::Result<()> {
        self.data_file.seek(SeekFrom::Start(self.log_end_offset))?;
        self.data_file.write_all(record_bytes)?;
        self.commit_hasher.update(record_bytes);
        self.log_end_offset = self
            .log_end_offset
            .checked_add(record_bytes.len() as u64)
            .ok_or_else(invalid_log_data)?;
        Ok(())
    }

    /// Commit one complete edit. The edit writes its records, then this
    /// method appends one `C` record, syncs the file as
    /// [`SyncStrength::Ordered`] says, and runs
    /// `publish`. An edit that writes no record runs `publish` alone.
    /// Any failed append, sync, or publish cuts the file to
    /// `previous_end` and rebuilds the state from the committed bytes.
    pub(crate) fn commit_append(
        &mut self,
        append: impl FnOnce(&mut LogCommit<'_>) -> Result<(), WriteLogError>,
        publish: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), WriteLogError> {
        let previous_end = self.log_end_offset;
        self.commit_hasher = crc32fast::Hasher::new();
        if let Err(append_error) = append(&mut LogCommit { log: self }) {
            self.rollback_to(previous_end)?;
            return Err(append_error);
        }
        if self.log_end_offset == previous_end {
            if let Err(publish_error) = publish() {
                let publish_error = WriteLogError::from(publish_error);
                self.rollback_to(previous_end)?;
                return Err(publish_error);
            }
            return Ok(());
        }
        let commit_crc32 = self.commit_hasher.clone().finalize();
        let mut commit_record = [0u8; COMMIT_RECORD_BYTE_COUNT as usize];
        commit_record[0] = COMMIT_RECORD_KIND;
        commit_record[1..9].copy_from_slice(&previous_end.to_le_bytes());
        commit_record[9..13].copy_from_slice(&commit_crc32.to_le_bytes());
        if let Err(commit_error) = self.write_record_bytes(&commit_record) {
            let commit_error = WriteLogError::from(commit_error);
            self.rollback_to(previous_end)?;
            return Err(commit_error);
        }
        if let Err(sync_error) = sync_file(&self.data_file, SyncStrength::Ordered) {
            let sync_error = WriteLogError::from(sync_error);
            self.rollback_to(previous_end)?;
            return Err(sync_error);
        }
        if let Err(publish_error) = publish() {
            let publish_error = WriteLogError::from(publish_error);
            self.rollback_to(previous_end)?;
            return Err(publish_error);
        }
        Ok(())
    }

    /// Cut the log to `previous_end` and rebuild the state from the
    /// committed bytes in `[0, previous_end)`.
    fn rollback_to(&mut self, previous_end: u64) -> io::Result<()> {
        self.data_file.set_len(previous_end)?;
        let replay = replay_write_log(&self.data_file, previous_end)?;
        if replay.end != ReplayEnd::Committed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the write log rollback range is not fully committed",
            ));
        }
        self.extents = replay.replay_state.extents;
        self.file_length_bytes = replay.replay_state.file_length_bytes;
        self.has_truncate = replay.replay_state.has_truncate;
        self.entry_times = replay.replay_state.entry_times;
        self.log_end_offset = previous_end;
        self.commit_hasher = crc32fast::Hasher::new();
        self.data_file.sync_all()?;
        Ok(())
    }

    /// The resulting file length, or `base_file_length_bytes` when no
    /// truncate was logged and no write passes that length.
    pub(crate) fn effective_file_length(&self, base_file_length_bytes: u64) -> u64 {
        if self.has_truncate {
            self.file_length_bytes
        } else {
            base_file_length_bytes.max(self.file_length_bytes)
        }
    }

    /// Take the dirty ranges without reading their bytes. Contiguous
    /// zero ranges and contiguous inline byte ranges merge.
    pub(crate) fn snapshot(&self) -> LogSnapshot {
        let mut ranges: Vec<SnapshotRange> = Vec::with_capacity(self.extents.len());
        for extent in &self.extents {
            if extent.byte_count == 0 {
                continue;
            }
            if let Some(last_range) = ranges.last_mut() {
                let last_end = last_range
                    .start_offset_byte_count
                    .checked_add(last_range.byte_count);
                if last_end == Some(extent.start_offset_byte_count) {
                    let can_merge = match (last_range.data_offset_in_log, extent.data_offset_in_log)
                    {
                        (None, None) => true,
                        (Some(last_data_offset), Some(extent_data_offset)) => {
                            last_data_offset.checked_add(last_range.byte_count)
                                == Some(extent_data_offset)
                        }
                        _ => false,
                    };
                    if can_merge {
                        if let Some(merged_byte_count) =
                            last_range.byte_count.checked_add(extent.byte_count)
                        {
                            last_range.byte_count = merged_byte_count;
                            continue;
                        }
                    }
                }
            }
            ranges.push(extent.clone());
        }
        LogSnapshot {
            ranges,
            entry_times: self.entry_times,
        }
    }

    /// The times that apps set. The modification time is `None` when a write
    /// followed it.
    pub(crate) fn get_entry_times(&self) -> EntryTimes {
        self.entry_times
    }

    /// Whether the log holds no record.
    pub(crate) fn is_empty(&self) -> bool {
        self.log_end_offset == 0
    }

    /// The modification time that the edits of the log give the file, in
    /// nanoseconds since the Unix epoch: the time that an app set, or else the
    /// time of the last record. `None` when the log changes neither the bytes
    /// nor that time, or when the log file cannot be read.
    pub(crate) fn find_modified_time(&self) -> Option<i64> {
        if let Some(EntryTime::UnixNanoseconds(unix_nanoseconds)) = self.entry_times.modified_time {
            return Some(unix_nanoseconds);
        }
        let has_changed_time = self.has_truncate
            || !self.extents.is_empty()
            || self.entry_times.modified_time.is_some();
        if !has_changed_time {
            return None;
        }
        let modified_time = self.data_file.metadata().ok()?.modified().ok()?;
        Some(compute_unix_nanoseconds(modified_time))
    }

    /// A second handle to the log file for readers that hold a
    /// snapshot while the log appends.
    pub(crate) fn try_clone_data_file(&self) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .read(true)
            .open(&self.data_file_path)
    }

    #[cfg(test)]
    pub(crate) fn snapshot_ranges_and_bytes(&self) -> io::Result<(Vec<WrittenRange>, Vec<u8>)> {
        let snapshot = self.snapshot();
        let range_bytes = snapshot.materialize_range_bytes(&self.data_file)?;
        Ok((snapshot.written_ranges(), range_bytes))
    }

    /// Push the intersection of every extent with
    /// `[start_offset_byte_count, end_offset_byte_count)` onto
    /// `covered_ranges`.
    pub(crate) fn append_covered_ranges(
        &self,
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        covered_ranges: &mut Vec<Range<u64>>,
    ) {
        for extent in &self.extents {
            let extent_end = extent
                .start_offset_byte_count
                .saturating_add(extent.byte_count);
            let overlap_start = extent.start_offset_byte_count.max(start_offset_byte_count);
            let overlap_end = extent_end.min(end_offset_byte_count);
            if overlap_start < overlap_end {
                covered_ranges.push(overlap_start..overlap_end);
            }
        }
    }

    /// Copy the dirty bytes that intersect `[start_offset_byte_count,
    /// end_offset_byte_count)` into `output_slice`, whose first byte
    /// stands at `start_offset_byte_count`.
    pub(crate) fn overlay_into(
        &self,
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        output_slice: &mut [u8],
    ) -> io::Result<()> {
        overlay_ranges_into(
            &self.extents,
            &self.data_file,
            start_offset_byte_count,
            end_offset_byte_count,
            output_slice,
        )
    }
}

impl LogCommit<'_> {
    /// Append a write of `bytes` at `start_offset_byte_count`.
    pub(crate) fn append_write(
        &mut self,
        start_offset_byte_count: u64,
        bytes: &[u8],
        base_file_length_bytes: u64,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        self.append_write_streamed(
            start_offset_byte_count,
            bytes.len() as u64,
            base_file_length_bytes,
            log_folder_path,
            |streamed_byte_count, chunk_bytes| {
                let start = usize::try_from(streamed_byte_count).map_err(|_| invalid_log_data())?;
                let end = start
                    .checked_add(chunk_bytes.len())
                    .ok_or_else(invalid_log_data)?;
                let source_slice = bytes.get(start..end).ok_or_else(invalid_log_data)?;
                chunk_bytes.copy_from_slice(source_slice);
                Ok(())
            },
        )
    }

    /// Append a write at `start_offset_byte_count` in bounded chunks
    /// inside [`WriteLog::commit_append`].
    pub(crate) fn append_write_streamed<FillChunk>(
        &mut self,
        start_offset_byte_count: u64,
        byte_count: u64,
        base_file_length_bytes: u64,
        log_folder_path: &Path,
        mut fill_chunk: FillChunk,
    ) -> Result<(), WriteLogError>
    where
        FillChunk: FnMut(u64, &mut [u8]) -> io::Result<()>,
    {
        let Some(written_end) = start_offset_byte_count.checked_add(byte_count) else {
            return Err(WriteLogError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the write range ends past the end of the file offset space",
            )));
        };
        if byte_count == 0 {
            return Ok(());
        }
        let previous_length_bytes = self.log.effective_file_length(base_file_length_bytes);
        if start_offset_byte_count > previous_length_bytes {
            self.append_zero_range(
                previous_length_bytes,
                start_offset_byte_count - previous_length_bytes,
                log_folder_path,
            )?;
        }
        let mut streamed_byte_count = 0u64;
        while streamed_byte_count < byte_count {
            let record_byte_count = (byte_count - streamed_byte_count).min(u32::MAX as u64);
            check_free_space(
                log_folder_path,
                WRITE_RECORD_HEADER_BYTE_COUNT + record_byte_count,
            )?;
            let record_start = self.log.log_end_offset;
            let data_offset_in_log = record_start
                .checked_add(WRITE_RECORD_HEADER_BYTE_COUNT)
                .ok_or_else(invalid_log_data)?;
            let mut record_header = [0u8; WRITE_RECORD_HEADER_BYTE_COUNT as usize];
            record_header[0] = WRITE_RECORD_KIND;
            let record_file_offset = start_offset_byte_count
                .checked_add(streamed_byte_count)
                .ok_or_else(invalid_log_data)?;
            record_header[1..9].copy_from_slice(&record_file_offset.to_le_bytes());
            let record_byte_count_u32 = record_byte_count as u32;
            record_header[9..13].copy_from_slice(&record_byte_count_u32.to_le_bytes());
            self.log.write_record_bytes(&record_header)?;
            let mut record_progress_byte_count = 0u64;
            let mut chunk_bytes = [0u8; COPY_CHUNK_BYTE_COUNT];
            while record_progress_byte_count < record_byte_count {
                let chunk_byte_count = (record_byte_count - record_progress_byte_count)
                    .min(COPY_CHUNK_BYTE_COUNT as u64)
                    as usize;
                let chunk = &mut chunk_bytes[..chunk_byte_count];
                fill_chunk(streamed_byte_count + record_progress_byte_count, chunk)?;
                self.log.write_record_bytes(chunk)?;
                record_progress_byte_count += chunk_byte_count as u64;
            }
            self.log.log_end_offset = data_offset_in_log
                .checked_add(record_byte_count)
                .ok_or_else(invalid_log_data)?;
            apply_extent(
                &mut self.log.extents,
                SnapshotRange {
                    start_offset_byte_count: record_file_offset,
                    byte_count: record_byte_count,
                    data_offset_in_log: Some(data_offset_in_log),
                },
            );
            streamed_byte_count += record_byte_count;
        }
        self.log.file_length_bytes = self.log.file_length_bytes.max(written_end);
        self.log.entry_times.modified_time = None;
        Ok(())
    }

    /// Append a compact zero range at `start_offset_byte_count`.
    pub(crate) fn append_zero_range(
        &mut self,
        start_offset_byte_count: u64,
        byte_count: u64,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        let Some(end_offset_byte_count) = start_offset_byte_count.checked_add(byte_count) else {
            return Err(WriteLogError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the zero range ends past the end of the file offset space",
            )));
        };
        if byte_count == 0 {
            return Ok(());
        }
        check_free_space(log_folder_path, ZERO_RECORD_BYTE_COUNT)?;
        let mut zero_record = [0u8; ZERO_RECORD_BYTE_COUNT as usize];
        zero_record[0] = ZERO_RECORD_KIND;
        zero_record[1..9].copy_from_slice(&start_offset_byte_count.to_le_bytes());
        zero_record[9..17].copy_from_slice(&byte_count.to_le_bytes());
        self.log.write_record_bytes(&zero_record)?;
        apply_extent(
            &mut self.log.extents,
            SnapshotRange {
                start_offset_byte_count,
                byte_count,
                data_offset_in_log: None,
            },
        );
        self.log.file_length_bytes = self.log.file_length_bytes.max(end_offset_byte_count);
        self.log.entry_times.modified_time = None;
        Ok(())
    }

    /// Append the times that `entry_times` holds. Empty times append nothing.
    pub(crate) fn append_times(
        &mut self,
        entry_times: EntryTimes,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        if entry_times.is_empty() {
            return Ok(());
        }
        check_free_space(log_folder_path, TIMES_RECORD_BYTE_COUNT)?;
        let mut record = vec![TIMES_RECORD_KIND];
        for entry_time in [entry_times.accessed_time, entry_times.modified_time] {
            let (kind_byte, unix_nanoseconds) = match entry_time {
                None => (0, 0),
                Some(EntryTime::Now) => (1, 0),
                Some(EntryTime::UnixNanoseconds(unix_nanoseconds)) => (2, unix_nanoseconds),
            };
            record.push(kind_byte);
            record.extend_from_slice(&unix_nanoseconds.to_le_bytes());
        }
        self.log.write_record_bytes(&record)?;
        self.log.entry_times.apply_later_times(entry_times);
        Ok(())
    }

    /// Append a truncate to `new_length_bytes`, or an extension that
    /// reads as zero bytes. `base_file_length_bytes` is the file length
    /// before the log's first truncate.
    pub(crate) fn append_truncate(
        &mut self,
        new_length_bytes: u64,
        base_file_length_bytes: u64,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        let previous_effective_length = self.log.effective_file_length(base_file_length_bytes);
        if new_length_bytes > previous_effective_length {
            self.append_zero_range(
                previous_effective_length,
                new_length_bytes - previous_effective_length,
                log_folder_path,
            )?;
        }
        let mut record = [0u8; SHRINK_RECORD_BYTE_COUNT as usize];
        record[1..9].copy_from_slice(&new_length_bytes.to_le_bytes());
        let record_bytes = if new_length_bytes < previous_effective_length {
            record[0] = SHRINK_RECORD_KIND;
            record[9..17].copy_from_slice(&new_length_bytes.to_le_bytes());
            record[17..25]
                .copy_from_slice(&(previous_effective_length - new_length_bytes).to_le_bytes());
            &record[..]
        } else {
            record[0] = TRUNCATE_RECORD_KIND;
            &record[..TRUNCATE_RECORD_BYTE_COUNT as usize]
        };
        check_free_space(log_folder_path, record_bytes.len() as u64)?;
        self.log.write_record_bytes(record_bytes)?;
        apply_truncate_to_state(
            &mut self.log.extents,
            &mut self.log.has_truncate,
            &mut self.log.file_length_bytes,
            new_length_bytes,
        );
        self.log.entry_times.modified_time = None;
        Ok(())
    }
}

/// Walk the records of `data_file` through `file_byte_count` and apply
/// the commits the walk accepts.
fn replay_write_log(data_file: &File, file_byte_count: u64) -> io::Result<ReplayResult> {
    if file_byte_count == 0 {
        return Ok(ReplayResult {
            replay_state: ReplayState::new(),
            end: ReplayEnd::Committed,
        });
    }
    let mut applied_state = ReplayState::new();
    let mut pending_records: Vec<StagedRecord> = Vec::new();
    let mut latest_commit: Option<PendingCommit> = None;
    let mut committed_end_byte_count: u64 = 0;
    let mut cursor: u64 = 0;
    let mut has_stopped_early = false;
    while cursor < file_byte_count {
        let mut kind_byte = [0u8; 1];
        file_read_exact_at(data_file, cursor, &mut kind_byte)?;
        match kind_byte[0] {
            WRITE_RECORD_KIND => {
                let Some(header_end) = cursor.checked_add(WRITE_RECORD_HEADER_BYTE_COUNT) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < header_end {
                    has_stopped_early = true;
                    break;
                }
                let mut header = [0u8; (WRITE_RECORD_HEADER_BYTE_COUNT - 1) as usize];
                file_read_exact_at(data_file, cursor + 1, &mut header)?;
                let start_offset_byte_count =
                    u64::from_le_bytes(header[0..8].try_into().expect("eight bytes"));
                let byte_count =
                    u32::from_le_bytes(header[8..12].try_into().expect("four bytes")) as u64;
                let data_start = header_end;
                let Some(record_end) = data_start.checked_add(byte_count) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < record_end {
                    has_stopped_early = true;
                    break;
                }
                let Some(new_file_length_bytes) = start_offset_byte_count.checked_add(byte_count)
                else {
                    has_stopped_early = true;
                    break;
                };
                pending_records.push(StagedRecord::Write {
                    extent: SnapshotRange {
                        start_offset_byte_count,
                        byte_count,
                        data_offset_in_log: Some(data_start),
                    },
                    new_file_length_bytes,
                });
                cursor = record_end;
            }
            TRUNCATE_RECORD_KIND => {
                let Some(record_end) = cursor.checked_add(TRUNCATE_RECORD_BYTE_COUNT) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < record_end {
                    has_stopped_early = true;
                    break;
                }
                let mut payload = [0u8; 8];
                file_read_exact_at(data_file, cursor + 1, &mut payload)?;
                let new_length_bytes = u64::from_le_bytes(payload);
                pending_records.push(StagedRecord::Truncate { new_length_bytes });
                cursor = record_end;
            }
            SHRINK_RECORD_KIND => {
                let Some(record_end) = cursor.checked_add(SHRINK_RECORD_BYTE_COUNT) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < record_end {
                    has_stopped_early = true;
                    break;
                }
                let mut payload = [0u8; 24];
                file_read_exact_at(data_file, cursor + 1, &mut payload)?;
                let new_length_bytes =
                    u64::from_le_bytes(payload[0..8].try_into().expect("eight bytes"));
                let cleared_start_byte_count =
                    u64::from_le_bytes(payload[8..16].try_into().expect("eight bytes"));
                let cleared_byte_count =
                    u64::from_le_bytes(payload[16..24].try_into().expect("eight bytes"));
                pending_records.push(StagedRecord::Shrink {
                    extent: SnapshotRange {
                        start_offset_byte_count: cleared_start_byte_count,
                        byte_count: cleared_byte_count,
                        data_offset_in_log: None,
                    },
                    new_length_bytes,
                });
                cursor = record_end;
            }
            ZERO_RECORD_KIND => {
                let Some(record_end) = cursor.checked_add(ZERO_RECORD_BYTE_COUNT) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < record_end {
                    has_stopped_early = true;
                    break;
                }
                let mut payload = [0u8; 16];
                file_read_exact_at(data_file, cursor + 1, &mut payload)?;
                let start_offset_byte_count =
                    u64::from_le_bytes(payload[0..8].try_into().expect("eight bytes"));
                let byte_count =
                    u64::from_le_bytes(payload[8..16].try_into().expect("eight bytes"));
                let Some(new_file_length_bytes) = start_offset_byte_count.checked_add(byte_count)
                else {
                    has_stopped_early = true;
                    break;
                };
                pending_records.push(StagedRecord::Zero {
                    extent: SnapshotRange {
                        start_offset_byte_count,
                        byte_count,
                        data_offset_in_log: None,
                    },
                    new_file_length_bytes,
                });
                cursor = record_end;
            }
            TIMES_RECORD_KIND => {
                let Some(record_end) = cursor.checked_add(TIMES_RECORD_BYTE_COUNT) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < record_end {
                    has_stopped_early = true;
                    break;
                }
                let mut payload = [0u8; 2 * ENTRY_TIME_BYTE_COUNT];
                file_read_exact_at(data_file, cursor + 1, &mut payload)?;
                let (accessed_time_bytes, modified_time_bytes) =
                    payload.split_at(ENTRY_TIME_BYTE_COUNT);
                let (Some(accessed_time), Some(modified_time)) = (
                    parse_entry_time(accessed_time_bytes),
                    parse_entry_time(modified_time_bytes),
                ) else {
                    has_stopped_early = true;
                    break;
                };
                pending_records.push(StagedRecord::Times {
                    entry_times: EntryTimes {
                        accessed_time,
                        modified_time,
                    },
                });
                cursor = record_end;
            }
            COMMIT_RECORD_KIND => {
                let Some(record_end) = cursor.checked_add(COMMIT_RECORD_BYTE_COUNT) else {
                    has_stopped_early = true;
                    break;
                };
                if file_byte_count < record_end {
                    has_stopped_early = true;
                    break;
                }
                let mut payload = [0u8; 12];
                file_read_exact_at(data_file, cursor + 1, &mut payload)?;
                let commit_start_byte_count =
                    u64::from_le_bytes(payload[0..8].try_into().expect("eight bytes"));
                let expected_crc32 =
                    u32::from_le_bytes(payload[8..12].try_into().expect("four bytes"));
                if commit_start_byte_count != committed_end_byte_count {
                    has_stopped_early = true;
                    break;
                }
                let actual_crc32 =
                    compute_commit_crc32(data_file, commit_start_byte_count, cursor)?;
                if actual_crc32 != expected_crc32 {
                    if let Some(previous_commit) = latest_commit.take() {
                        for record in previous_commit.staged_records {
                            applied_state.apply_record(record);
                        }
                    }
                    let end = if record_end == file_byte_count {
                        ReplayEnd::TornLastCommit {
                            cut_to_byte_count: commit_start_byte_count,
                        }
                    } else {
                        ReplayEnd::DamagedBeforeLastCommit
                    };
                    return Ok(ReplayResult {
                        replay_state: applied_state,
                        end,
                    });
                }
                if let Some(previous_commit) = latest_commit.take() {
                    for record in previous_commit.staged_records {
                        applied_state.apply_record(record);
                    }
                }
                latest_commit = Some(PendingCommit {
                    record_end_byte_count: record_end,
                    staged_records: std::mem::take(&mut pending_records),
                });
                committed_end_byte_count = record_end;
                cursor = record_end;
            }
            _ => {
                has_stopped_early = true;
                break;
            }
        }
    }

    let has_last_commit_at_end = !has_stopped_early
        && cursor == file_byte_count
        && pending_records.is_empty()
        && latest_commit
            .as_ref()
            .is_some_and(|commit| commit.record_end_byte_count == file_byte_count);
    if has_last_commit_at_end {
        let last_commit = latest_commit.expect("the last commit stands");
        for record in last_commit.staged_records {
            applied_state.apply_record(record);
        }
        return Ok(ReplayResult {
            replay_state: applied_state,
            end: ReplayEnd::Committed,
        });
    }

    let has_intact_tail_commit = if file_byte_count >= COMMIT_RECORD_BYTE_COUNT {
        let tail_offset_byte_count = file_byte_count - COMMIT_RECORD_BYTE_COUNT;
        let mut tail_bytes = [0u8; COMMIT_RECORD_BYTE_COUNT as usize];
        file_read_exact_at(data_file, tail_offset_byte_count, &mut tail_bytes)?;
        if tail_bytes[0] == COMMIT_RECORD_KIND {
            let tail_commit_start_byte_count =
                u64::from_le_bytes(tail_bytes[1..9].try_into().expect("eight bytes"));
            let tail_expected_crc32 =
                u32::from_le_bytes(tail_bytes[9..13].try_into().expect("four bytes"));
            if tail_commit_start_byte_count >= committed_end_byte_count
                && tail_commit_start_byte_count < tail_offset_byte_count
            {
                let actual_crc32 = compute_commit_crc32(
                    data_file,
                    tail_commit_start_byte_count,
                    tail_offset_byte_count,
                )?;
                actual_crc32 == tail_expected_crc32
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    if has_intact_tail_commit {
        return Ok(ReplayResult {
            replay_state: applied_state,
            end: ReplayEnd::DamagedBeforeLastCommit,
        });
    }
    if let Some(last_commit) = latest_commit {
        for record in last_commit.staged_records {
            applied_state.apply_record(record);
        }
    }
    Ok(ReplayResult {
        replay_state: applied_state,
        end: ReplayEnd::UnfinishedTail {
            cut_to_byte_count: committed_end_byte_count,
        },
    })
}

/// The time that `entry_time_bytes` of an `M` record holds, or `None` for an
/// unknown kind byte.
fn parse_entry_time(entry_time_bytes: &[u8]) -> Option<Option<EntryTime>> {
    let (kind_byte, count_bytes) = entry_time_bytes.split_first()?;
    match kind_byte {
        0 => Some(None),
        1 => Some(Some(EntryTime::Now)),
        2 => Some(Some(EntryTime::UnixNanoseconds(i64::from_le_bytes(
            count_bytes.try_into().ok()?,
        )))),
        _ => None,
    }
}

/// `system_time` as nanoseconds since the Unix epoch, negative before it. A
/// time outside `i64` gives the nearest count in it.
pub(crate) fn compute_unix_nanoseconds(system_time: std::time::SystemTime) -> i64 {
    match system_time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        Err(before_epoch) => i64::try_from(before_epoch.duration().as_nanos())
            .map_or(i64::MIN, |nanoseconds| -nanoseconds),
    }
}

/// Compute the CRC-32 of `data_file` bytes in
/// `[commit_start_byte_count, commit_end_byte_count)` in 64 KiB chunks.
fn compute_commit_crc32(
    data_file: &File,
    commit_start_byte_count: u64,
    commit_end_byte_count: u64,
) -> io::Result<u32> {
    let mut hasher = crc32fast::Hasher::new();
    let mut chunk_bytes = [0u8; COPY_CHUNK_BYTE_COUNT];
    let mut cursor = commit_start_byte_count;
    while cursor < commit_end_byte_count {
        let remaining_byte_count = commit_end_byte_count - cursor;
        let chunk_byte_count = remaining_byte_count.min(chunk_bytes.len() as u64) as usize;
        file_read_exact_at(data_file, cursor, &mut chunk_bytes[..chunk_byte_count])?;
        hasher.update(&chunk_bytes[..chunk_byte_count]);
        cursor += chunk_byte_count as u64;
    }
    Ok(hasher.finalize())
}

fn create_private_file(file_path: &Path) -> io::Result<File> {
    let mut open_options = OpenOptions::new();
    open_options
        .create(true)
        .truncate(true)
        .read(true)
        .write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    open_options.open(file_path)
}

fn apply_extent(extents: &mut Vec<SnapshotRange>, new_extent: SnapshotRange) {
    if new_extent.byte_count == 0 {
        return;
    }
    let new_start = new_extent.start_offset_byte_count;
    let Some(new_end) = new_start.checked_add(new_extent.byte_count) else {
        return;
    };
    if extents.last().is_none_or(|last| {
        last.start_offset_byte_count.saturating_add(last.byte_count) <= new_start
    }) {
        extents.push(new_extent);
        return;
    }
    let first = extents
        .partition_point(|range| range.start_offset_byte_count + range.byte_count <= new_start);
    let past = extents.partition_point(|range| range.start_offset_byte_count < new_end);
    let mut replacement = [None, Some(new_extent), None];
    let overlaps = &extents[first..past];
    if let Some(left) = overlaps.first() {
        if left.start_offset_byte_count < new_start {
            replacement[0] = Some(SnapshotRange {
                byte_count: new_start - left.start_offset_byte_count,
                ..left.clone()
            });
        }
    }
    if let Some(right) = overlaps.last() {
        let right_end = right.start_offset_byte_count + right.byte_count;
        if right_end > new_end {
            let skipped_byte_count = new_end - right.start_offset_byte_count;
            replacement[2] = Some(SnapshotRange {
                start_offset_byte_count: new_end,
                byte_count: right_end - new_end,
                data_offset_in_log: right
                    .data_offset_in_log
                    .map(|offset| offset + skipped_byte_count),
            });
        }
    }
    extents.splice(first..past, replacement.into_iter().flatten());
}

fn apply_truncate_to_state(
    extents: &mut Vec<SnapshotRange>,
    has_truncate: &mut bool,
    file_length_bytes: &mut u64,
    new_length_bytes: u64,
) {
    *has_truncate = true;
    extents.retain_mut(|extent| {
        if extent.start_offset_byte_count >= new_length_bytes {
            return false;
        }
        match extent
            .start_offset_byte_count
            .checked_add(extent.byte_count)
        {
            Some(extent_end) => {
                if extent_end > new_length_bytes {
                    extent.byte_count = new_length_bytes - extent.start_offset_byte_count;
                }
            }
            None => {
                extent.byte_count = new_length_bytes - extent.start_offset_byte_count;
            }
        }
        true
    });
    *file_length_bytes = new_length_bytes;
}

fn check_free_space(folder_path: &Path, needed_byte_count: u64) -> Result<(), WriteLogError> {
    let free_byte_count = fs4::available_space(folder_path).map_err(WriteLogError::from)?;
    if free_byte_count < needed_byte_count {
        return Err(WriteLogError::NoSpace);
    }
    Ok(())
}

#[cfg(unix)]
fn file_read_exact_at(file: &File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut read_so_far = 0usize;
    while read_so_far < bytes.len() {
        let count = file.read_at(&mut bytes[read_so_far..], offset + read_so_far as u64)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the write log ended inside a record",
            ));
        }
        read_so_far += count;
    }
    Ok(())
}

#[cfg(windows)]
fn file_read_exact_at(file: &File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut read_so_far = 0usize;
    while read_so_far < bytes.len() {
        let count = file.seek_read(&mut bytes[read_so_far..], offset + read_so_far as u64)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the write log ended inside a record",
            ));
        }
        read_so_far += count;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn file_read_exact_at(_file: &File, _offset: u64, _bytes: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "positional file reads are unavailable on this platform",
    ))
}

#[cfg(test)]
mod tests;
