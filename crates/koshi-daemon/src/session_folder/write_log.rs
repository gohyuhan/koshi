//! The append-only byte log that holds bytes written through a session
//! folder before they are saved on the session machine. The spool and
//! each outbox entry use one log.
//!
//! Record layout: one kind byte. `W` holds a little-endian offset
//! (`u64`), a little-endian byte count (`u32`) and the bytes inline.
//! `T` holds a little-endian new file length (`u64`). `S` holds a
//! little-endian new file length, a cleared range start (`u64`), and
//! a cleared range length (`u64`). `Z` holds a cleared range start and length (`u64`).

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use koshi_ipc::file_service::WrittenRange;

const WRITE_RECORD_KIND: u8 = b'W';
const TRUNCATE_RECORD_KIND: u8 = b'T';
const SHRINK_RECORD_KIND: u8 = b'S';
const ZERO_RECORD_KIND: u8 = b'Z';
const WRITE_RECORD_HEADER_BYTE_COUNT: u64 = 1 + 8 + 4;
const TRUNCATE_RECORD_BYTE_COUNT: u64 = 1 + 8;
const SHRINK_RECORD_BYTE_COUNT: u64 = 1 + 8 + 8 + 8;
const ZERO_RECORD_BYTE_COUNT: u64 = 1 + 8 + 8;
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
    /// The resulting file length after every record in the log.
    pub(crate) file_length_bytes: u64,
    /// The dirty ranges, in offset order without overlaps.
    pub(crate) ranges: Vec<SnapshotRange>,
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

    /// Copy every dirty range into `target` in bounded chunks.
    pub(crate) fn copy_into_write_log(
        &self,
        source_data_file: &File,
        target: &mut WriteLog,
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
        Ok(())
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

/// One write log file open for appending and reading.
#[derive(Debug)]
pub(crate) struct WriteLog {
    data_file: File,
    data_file_path: PathBuf,
    log_end_offset: u64,
    file_length_bytes: u64,
    has_truncate: bool,
    extents: Vec<SnapshotRange>,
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
        })
    }

    /// Open the log at `data_file_path` and replay its record headers.
    /// A torn last record is cut off the file and ignored.
    pub(crate) fn open(data_file_path: PathBuf) -> io::Result<WriteLog> {
        let data_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&data_file_path)?;
        let file_byte_count = data_file.metadata()?.len();
        let mut replay = WriteLog {
            data_file,
            data_file_path,
            log_end_offset: 0,
            file_length_bytes: 0,
            has_truncate: false,
            extents: Vec::new(),
        };
        replay.replay_records(file_byte_count)?;
        let valid_end = replay.log_end_offset;
        replay.data_file.set_len(valid_end)?;
        Ok(replay)
    }

    fn replay_records(&mut self, file_byte_count: u64) -> io::Result<()> {
        let mut cursor: u64 = 0;
        loop {
            if cursor >= file_byte_count {
                self.log_end_offset = cursor;
                return Ok(());
            }
            let mut kind_byte = [0u8; 1];
            file_read_exact_at(&self.data_file, cursor, &mut kind_byte)?;
            match kind_byte[0] {
                WRITE_RECORD_KIND => {
                    let Some(header_end) = cursor.checked_add(WRITE_RECORD_HEADER_BYTE_COUNT)
                    else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    if file_byte_count < header_end {
                        self.log_end_offset = cursor;
                        return Ok(());
                    }
                    let mut header = [0u8; (WRITE_RECORD_HEADER_BYTE_COUNT - 1) as usize];
                    file_read_exact_at(&self.data_file, cursor + 1, &mut header)?;
                    let offset = u64::from_le_bytes(header[0..8].try_into().expect("eight bytes"));
                    let byte_count =
                        u32::from_le_bytes(header[8..12].try_into().expect("four bytes")) as u64;
                    let data_start = header_end;
                    let Some(record_end) = data_start.checked_add(byte_count) else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    if file_byte_count < record_end {
                        self.log_end_offset = cursor;
                        return Ok(());
                    }
                    let Some(new_file_length) = offset.checked_add(byte_count) else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    let extent = SnapshotRange {
                        start_offset_byte_count: offset,
                        byte_count,
                        data_offset_in_log: Some(data_start),
                    };
                    apply_extent(&mut self.extents, extent);
                    self.file_length_bytes = self.file_length_bytes.max(new_file_length);
                    cursor = record_end;
                }
                TRUNCATE_RECORD_KIND => {
                    let Some(record_end) = cursor.checked_add(TRUNCATE_RECORD_BYTE_COUNT) else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    if file_byte_count < record_end {
                        self.log_end_offset = cursor;
                        return Ok(());
                    }
                    let mut payload = [0u8; 8];
                    file_read_exact_at(&self.data_file, cursor + 1, &mut payload)?;
                    let new_length = u64::from_le_bytes(payload);
                    self.apply_truncate_to_state(new_length);
                    cursor = record_end;
                }
                SHRINK_RECORD_KIND => {
                    let Some(record_end) = cursor.checked_add(SHRINK_RECORD_BYTE_COUNT) else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    if file_byte_count < record_end {
                        self.log_end_offset = cursor;
                        return Ok(());
                    }
                    let mut payload = [0u8; 24];
                    file_read_exact_at(&self.data_file, cursor + 1, &mut payload)?;
                    let new_length =
                        u64::from_le_bytes(payload[0..8].try_into().expect("eight bytes"));
                    let cleared_start =
                        u64::from_le_bytes(payload[8..16].try_into().expect("eight bytes"));
                    let cleared_byte_count =
                        u64::from_le_bytes(payload[16..24].try_into().expect("eight bytes"));
                    apply_extent(
                        &mut self.extents,
                        SnapshotRange {
                            start_offset_byte_count: cleared_start,
                            byte_count: cleared_byte_count,
                            data_offset_in_log: None,
                        },
                    );
                    self.apply_truncate_to_state(new_length);
                    cursor = record_end;
                }
                ZERO_RECORD_KIND => {
                    let Some(record_end) = cursor.checked_add(ZERO_RECORD_BYTE_COUNT) else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    if file_byte_count < record_end {
                        self.log_end_offset = cursor;
                        return Ok(());
                    }
                    let mut payload = [0u8; 16];
                    file_read_exact_at(&self.data_file, cursor + 1, &mut payload)?;
                    let start_offset =
                        u64::from_le_bytes(payload[0..8].try_into().expect("eight bytes"));
                    let byte_count =
                        u64::from_le_bytes(payload[8..16].try_into().expect("eight bytes"));
                    let Some(new_file_length) = start_offset.checked_add(byte_count) else {
                        self.log_end_offset = cursor;
                        return Ok(());
                    };
                    apply_extent(
                        &mut self.extents,
                        SnapshotRange {
                            start_offset_byte_count: start_offset,
                            byte_count,
                            data_offset_in_log: None,
                        },
                    );
                    self.file_length_bytes = self.file_length_bytes.max(new_file_length);
                    cursor = record_end;
                }
                _ => {
                    self.log_end_offset = cursor;
                    return Ok(());
                }
            }
        }
    }

    /// Commit one complete edit. A failed append or sync restores the
    /// preceding records on disk and rebuilds their in-memory ranges.
    pub(crate) fn commit_append(
        &mut self,
        append: impl FnOnce(&mut Self) -> Result<(), WriteLogError>,
        publish: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), WriteLogError> {
        let previous_end = self.log_end_offset;
        let commit = append(self).and_then(|()| {
            self.data_file
                .sync_all()
                .and_then(|()| publish())
                .map_err(WriteLogError::from)
        });
        if let Err(append_error) = commit {
            self.data_file.set_len(previous_end)?;
            self.file_length_bytes = 0;
            self.has_truncate = false;
            self.extents.clear();
            self.replay_records(previous_end)?;
            self.data_file.sync_all()?;
            return Err(append_error);
        }
        Ok(())
    }

    /// Append a write of `bytes` at `offset`.
    pub(crate) fn append_write(
        &mut self,
        offset: u64,
        bytes: &[u8],
        base_file_length_bytes: u64,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        self.append_write_streamed(
            offset,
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

    /// Append a write at `offset` in bounded chunks inside `commit_append`.
    pub(crate) fn append_write_streamed<FillChunk>(
        &mut self,
        offset: u64,
        byte_count: u64,
        base_file_length_bytes: u64,
        log_folder_path: &Path,
        mut fill_chunk: FillChunk,
    ) -> Result<(), WriteLogError>
    where
        FillChunk: FnMut(u64, &mut [u8]) -> io::Result<()>,
    {
        let Some(written_end) = offset.checked_add(byte_count) else {
            return Err(WriteLogError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the write range ends past the end of the file offset space",
            )));
        };
        if byte_count == 0 {
            return Ok(());
        }
        let previous_length = self.effective_file_length(base_file_length_bytes);
        if offset > previous_length {
            self.append_zero_range(previous_length, offset - previous_length, log_folder_path)?;
        }
        let mut streamed_byte_count = 0u64;
        while streamed_byte_count < byte_count {
            let record_byte_count = (byte_count - streamed_byte_count).min(u32::MAX as u64);
            check_free_space(
                log_folder_path,
                WRITE_RECORD_HEADER_BYTE_COUNT + record_byte_count,
            )?;
            let record_start = self.log_end_offset;
            let data_offset_in_log = record_start
                .checked_add(WRITE_RECORD_HEADER_BYTE_COUNT)
                .ok_or_else(invalid_log_data)?;
            let mut record_header = [0u8; WRITE_RECORD_HEADER_BYTE_COUNT as usize];
            record_header[0] = WRITE_RECORD_KIND;
            let record_file_offset = offset
                .checked_add(streamed_byte_count)
                .ok_or_else(invalid_log_data)?;
            record_header[1..9].copy_from_slice(&record_file_offset.to_le_bytes());
            let record_byte_count_u32 = record_byte_count as u32;
            record_header[9..13].copy_from_slice(&record_byte_count_u32.to_le_bytes());
            self.data_file.seek(SeekFrom::Start(record_start))?;
            self.data_file.write_all(&record_header)?;
            let mut record_progress = 0u64;
            let mut chunk_bytes = [0u8; COPY_CHUNK_BYTE_COUNT];
            while record_progress < record_byte_count {
                let chunk_byte_count = (record_byte_count - record_progress)
                    .min(COPY_CHUNK_BYTE_COUNT as u64)
                    as usize;
                let chunk = &mut chunk_bytes[..chunk_byte_count];
                fill_chunk(streamed_byte_count + record_progress, chunk)?;
                self.data_file.write_all(chunk)?;
                record_progress += chunk_byte_count as u64;
            }
            self.log_end_offset = data_offset_in_log
                .checked_add(record_byte_count)
                .ok_or_else(invalid_log_data)?;
            apply_extent(
                &mut self.extents,
                SnapshotRange {
                    start_offset_byte_count: record_file_offset,
                    byte_count: record_byte_count,
                    data_offset_in_log: Some(data_offset_in_log),
                },
            );
            streamed_byte_count += record_byte_count;
        }
        self.file_length_bytes = self.file_length_bytes.max(written_end);
        Ok(())
    }

    /// Append a compact zero range at `offset`.
    pub(crate) fn append_zero_range(
        &mut self,
        offset: u64,
        byte_count: u64,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        let Some(end_offset_byte_count) = offset.checked_add(byte_count) else {
            return Err(WriteLogError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the zero range ends past the end of the file offset space",
            )));
        };
        if byte_count == 0 {
            return Ok(());
        }
        check_free_space(log_folder_path, ZERO_RECORD_BYTE_COUNT)?;
        let previous_log_end = self.log_end_offset;
        let mut zero_record = [0u8; ZERO_RECORD_BYTE_COUNT as usize];
        zero_record[0] = ZERO_RECORD_KIND;
        zero_record[1..9].copy_from_slice(&offset.to_le_bytes());
        zero_record[9..17].copy_from_slice(&byte_count.to_le_bytes());
        self.data_file.seek(SeekFrom::Start(previous_log_end))?;
        self.data_file.write_all(&zero_record)?;
        self.log_end_offset = previous_log_end
            .checked_add(ZERO_RECORD_BYTE_COUNT)
            .ok_or_else(invalid_log_data)?;
        apply_extent(
            &mut self.extents,
            SnapshotRange {
                start_offset_byte_count: offset,
                byte_count,
                data_offset_in_log: None,
            },
        );
        self.file_length_bytes = self.file_length_bytes.max(end_offset_byte_count);
        Ok(())
    }

    /// Append a truncate to `new_length`, or an extension that reads as
    /// zero bytes. `base_file_length_bytes` is the file length before
    /// the log's first truncate.
    pub(crate) fn append_truncate(
        &mut self,
        new_length: u64,
        base_file_length_bytes: u64,
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        let previous_effective_length = self.effective_file_length(base_file_length_bytes);
        if new_length > previous_effective_length {
            self.append_zero_range(
                previous_effective_length,
                new_length - previous_effective_length,
                log_folder_path,
            )?;
        }
        let mut record = [0u8; SHRINK_RECORD_BYTE_COUNT as usize];
        record[1..9].copy_from_slice(&new_length.to_le_bytes());
        let record_bytes = if new_length < previous_effective_length {
            record[0] = SHRINK_RECORD_KIND;
            record[9..17].copy_from_slice(&new_length.to_le_bytes());
            record[17..25].copy_from_slice(&(previous_effective_length - new_length).to_le_bytes());
            &record[..]
        } else {
            record[0] = TRUNCATE_RECORD_KIND;
            &record[..TRUNCATE_RECORD_BYTE_COUNT as usize]
        };
        check_free_space(log_folder_path, record_bytes.len() as u64)?;
        self.data_file.seek(SeekFrom::Start(self.log_end_offset))?;
        self.data_file.write_all(record_bytes)?;
        self.log_end_offset = self
            .log_end_offset
            .checked_add(record_bytes.len() as u64)
            .ok_or_else(invalid_log_data)?;
        self.apply_truncate_to_state(new_length);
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

    fn apply_truncate_to_state(&mut self, new_length: u64) {
        self.has_truncate = true;
        self.extents.retain_mut(|extent| {
            if extent.start_offset_byte_count >= new_length {
                return false;
            }
            match extent
                .start_offset_byte_count
                .checked_add(extent.byte_count)
            {
                Some(extent_end) => {
                    if extent_end > new_length {
                        extent.byte_count = new_length - extent.start_offset_byte_count;
                    }
                }
                None => {
                    extent.byte_count = new_length - extent.start_offset_byte_count;
                }
            }
            true
        });
        self.file_length_bytes = new_length;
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
            file_length_bytes: self.file_length_bytes,
            ranges,
        }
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

    /// Copy the dirty bytes that intersect `[start_offset_byte_count,
    /// end_offset_byte_count)` into `output_slice`, whose first byte
    /// stands at `start_offset_byte_count`.
    pub(crate) fn overlay_into(
        &self,
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        output_slice: &mut [u8],
    ) -> io::Result<()> {
        for extent in &self.extents {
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
                    file_read_exact_at(&self.data_file, log_offset, output_piece)?;
                }
                None => {
                    output_piece.fill(0);
                }
            }
        }
        Ok(())
    }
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
