//! The append-only byte log that holds bytes written through a session
//! folder before they are saved on the session machine. The spool and
//! each outbox entry use one log.
//!
//! Record layout: one kind byte. `W` holds a little-endian offset
//! (`u64`), a little-endian byte count (`u32`) and the bytes inline.
//! `T` holds a little-endian new file length (`u64`). `S` holds a
//! little-endian new file length, a cleared range start (`u64`), and
//! a cleared range length (`u64`).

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

/// One dirty byte range inside a write log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogExtent {
    /// The offset in the file the range starts at.
    pub start_offset_byte_count: u64,
    /// How many bytes the range holds.
    pub byte_count: u64,
    /// Where the range's bytes start in the log file. `None` means
    /// the range holds zero bytes.
    pub data_offset_in_log: Option<u64>,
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
    extents: Vec<LogExtent>,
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
                    let extent = LogExtent {
                        start_offset_byte_count: offset,
                        byte_count,
                        data_offset_in_log: Some(data_start),
                    };
                    apply_extent(&mut self.extents, extent);
                    self.file_length_bytes = self
                        .file_length_bytes
                        .max(offset.saturating_add(byte_count));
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
                        LogExtent {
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
                    apply_extent(
                        &mut self.extents,
                        LogExtent {
                            start_offset_byte_count: start_offset,
                            byte_count,
                            data_offset_in_log: None,
                        },
                    );
                    self.file_length_bytes = self
                        .file_length_bytes
                        .max(start_offset.saturating_add(byte_count));
                    cursor = record_end;
                }
                _ => {
                    self.log_end_offset = cursor;
                    return Ok(());
                }
            }
        }
    }

    /// The resulting file length after every record in the log.
    pub(crate) fn file_length_bytes(&self) -> u64 {
        self.file_length_bytes
    }

    /// The log offset new records start at.
    pub(crate) fn log_end_offset(&self) -> u64 {
        self.log_end_offset
    }

    /// Sync the log file to its storage device.
    pub(crate) fn sync_all(&self) -> io::Result<()> {
        self.data_file.sync_all()
    }

    /// Append a write of `bytes` at `offset`.
    pub(crate) fn append_write(
        &mut self,
        offset: u64,
        bytes: &[u8],
        log_folder_path: &Path,
    ) -> Result<(), WriteLogError> {
        let byte_count = u32::try_from(bytes.len()).map_err(|_| WriteLogError::NoSpace)?;
        let record_byte_count = WRITE_RECORD_HEADER_BYTE_COUNT + byte_count as u64;
        check_free_space(log_folder_path, record_byte_count)?;
        let previous_log_end = self.log_end_offset;
        let data_offset_in_log = previous_log_end + WRITE_RECORD_HEADER_BYTE_COUNT;
        let mut record_header = Vec::with_capacity(WRITE_RECORD_HEADER_BYTE_COUNT as usize);
        record_header.push(WRITE_RECORD_KIND);
        record_header.extend_from_slice(&offset.to_le_bytes());
        record_header.extend_from_slice(&byte_count.to_le_bytes());
        let append_result = self
            .data_file
            .seek(SeekFrom::Start(previous_log_end))
            .and_then(|_| self.data_file.write_all(&record_header))
            .and_then(|()| self.data_file.write_all(bytes));
        if let Err(io_error) = append_result {
            let _ = self.data_file.set_len(previous_log_end);
            return Err(WriteLogError::from(io_error));
        }
        self.log_end_offset = previous_log_end + record_byte_count;
        let extent = LogExtent {
            start_offset_byte_count: offset,
            byte_count: byte_count as u64,
            data_offset_in_log: Some(data_offset_in_log),
        };
        apply_extent(&mut self.extents, extent);
        self.file_length_bytes = self
            .file_length_bytes
            .max(offset.saturating_add(byte_count as u64));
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
        if new_length < previous_effective_length {
            check_free_space(log_folder_path, SHRINK_RECORD_BYTE_COUNT)?;
            let previous_log_end = self.log_end_offset;
            let mut record = [0u8; SHRINK_RECORD_BYTE_COUNT as usize];
            record[0] = SHRINK_RECORD_KIND;
            record[1..9].copy_from_slice(&new_length.to_le_bytes());
            record[9..17].copy_from_slice(&new_length.to_le_bytes());
            record[17..25].copy_from_slice(&(previous_effective_length - new_length).to_le_bytes());
            let append_result = self
                .data_file
                .seek(SeekFrom::Start(previous_log_end))
                .and_then(|_| self.data_file.write_all(&record));
            if let Err(io_error) = append_result {
                let _ = self.data_file.set_len(previous_log_end);
                return Err(WriteLogError::from(io_error));
            }
            self.log_end_offset = previous_log_end + SHRINK_RECORD_BYTE_COUNT;
            apply_extent(
                &mut self.extents,
                LogExtent {
                    start_offset_byte_count: new_length,
                    byte_count: previous_effective_length - new_length,
                    data_offset_in_log: None,
                },
            );
            self.apply_truncate_to_state(new_length);
            return Ok(());
        }
        let extension_byte_count = new_length - previous_effective_length;
        let zero_byte_count = if extension_byte_count > 0 {
            ZERO_RECORD_BYTE_COUNT
        } else {
            0
        };
        check_free_space(
            log_folder_path,
            TRUNCATE_RECORD_BYTE_COUNT + zero_byte_count,
        )?;
        let previous_log_end = self.log_end_offset;
        let mut log_offset = previous_log_end;
        if extension_byte_count > 0 {
            let mut zero_record = [0u8; ZERO_RECORD_BYTE_COUNT as usize];
            zero_record[0] = ZERO_RECORD_KIND;
            zero_record[1..9].copy_from_slice(&previous_effective_length.to_le_bytes());
            zero_record[9..17].copy_from_slice(&extension_byte_count.to_le_bytes());
            let write_result = self
                .data_file
                .seek(SeekFrom::Start(log_offset))
                .and_then(|_| self.data_file.write_all(&zero_record));
            if let Err(io_error) = write_result {
                let _ = self.data_file.set_len(previous_log_end);
                return Err(WriteLogError::from(io_error));
            }
            log_offset += ZERO_RECORD_BYTE_COUNT;
            apply_extent(
                &mut self.extents,
                LogExtent {
                    start_offset_byte_count: previous_effective_length,
                    byte_count: extension_byte_count,
                    data_offset_in_log: None,
                },
            );
        }
        let mut record = [0u8; TRUNCATE_RECORD_BYTE_COUNT as usize];
        record[0] = TRUNCATE_RECORD_KIND;
        record[1..9].copy_from_slice(&new_length.to_le_bytes());
        let append_result = self
            .data_file
            .seek(SeekFrom::Start(log_offset))
            .and_then(|_| self.data_file.write_all(&record));
        if let Err(io_error) = append_result {
            let _ = self.data_file.set_len(previous_log_end);
            return Err(WriteLogError::from(io_error));
        }
        self.log_end_offset = log_offset + TRUNCATE_RECORD_BYTE_COUNT;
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
            let extent_end = extent.start_offset_byte_count + extent.byte_count;
            if extent_end > new_length {
                extent.byte_count = new_length - extent.start_offset_byte_count;
            }
            true
        });
        self.file_length_bytes = new_length;
    }

    /// Read the dirty ranges and their bytes, in offset order.
    pub(crate) fn snapshot_ranges_and_bytes(&self) -> io::Result<(Vec<WrittenRange>, Vec<u8>)> {
        let mut written_ranges = Vec::with_capacity(self.extents.len());
        let mut range_bytes = Vec::new();
        for extent in &self.extents {
            if extent.byte_count == 0 {
                continue;
            }
            written_ranges.push(WrittenRange {
                start_offset_byte_count: extent.start_offset_byte_count,
                byte_count: extent.byte_count,
            });
            let extent_byte_count = usize::try_from(extent.byte_count)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "extent too large"))?;
            match extent.data_offset_in_log {
                Some(data_offset_in_log) => {
                    let extent_bytes =
                        self.read_log_bytes(data_offset_in_log, extent_byte_count)?;
                    range_bytes.extend_from_slice(&extent_bytes);
                }
                None => range_bytes.extend(std::iter::repeat_n(0u8, extent_byte_count)),
            }
        }
        Ok((written_ranges, range_bytes))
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
            let extent_end = extent.start_offset_byte_count + extent.byte_count;
            let overlap_start = extent.start_offset_byte_count.max(start_offset_byte_count);
            let overlap_end = extent_end.min(end_offset_byte_count);
            if overlap_start >= overlap_end {
                continue;
            }
            let overlap_byte_count = (overlap_end - overlap_start) as usize;
            let output_offset = (overlap_start - start_offset_byte_count) as usize;
            match extent.data_offset_in_log {
                Some(data_offset_in_log) => {
                    let log_offset =
                        data_offset_in_log + (overlap_start - extent.start_offset_byte_count);
                    let bytes = self.read_log_bytes(log_offset, overlap_byte_count)?;
                    output_slice[output_offset..output_offset + overlap_byte_count]
                        .copy_from_slice(&bytes);
                }
                None => {
                    output_slice[output_offset..output_offset + overlap_byte_count].fill(0);
                }
            }
        }
        Ok(())
    }

    /// Drop the extents sent in a snapshot ending at
    /// `sent_log_end_offset` and rewrite the log with the remaining
    /// extents. Returns whether dirty bytes or a changed file length
    /// remain. The rewrite goes to a new file and replaces the log
    /// only after it is synced.
    pub(crate) fn rebase_after_save(
        &mut self,
        sent_log_end_offset: u64,
        sent_file_length_bytes: u64,
    ) -> io::Result<bool> {
        let current_effective_length = self.effective_file_length(sent_file_length_bytes);
        let length_changed_during_send = current_effective_length != sent_file_length_bytes;
        let kept_extents: Vec<LogExtent> = self
            .extents
            .iter()
            .filter(|extent| match extent.data_offset_in_log {
                Some(data_offset_in_log) => data_offset_in_log >= sent_log_end_offset,
                None => true,
            })
            .cloned()
            .collect();
        if kept_extents.is_empty() && !length_changed_during_send {
            self.extents.clear();
            self.log_end_offset = 0;
            self.file_length_bytes = sent_file_length_bytes;
            self.has_truncate = false;
            self.data_file.set_len(0)?;
            return Ok(false);
        }
        let rewrite_path = self.data_file_path.with_extension("rewrite");
        let mut new_file = create_private_file(&rewrite_path)?;
        let mut rewritten_extents = Vec::with_capacity(kept_extents.len());
        let mut log_offset = 0u64;
        for extent in &kept_extents {
            if extent.byte_count == 0 {
                continue;
            }
            match extent.data_offset_in_log {
                Some(data_offset_in_log) => {
                    let extent_byte_count = usize::try_from(extent.byte_count).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "extent too large")
                    })?;
                    let bytes = self.read_log_bytes(data_offset_in_log, extent_byte_count)?;
                    let record_header_byte_count = WRITE_RECORD_HEADER_BYTE_COUNT;
                    let new_data_offset = log_offset + record_header_byte_count;
                    let mut header = Vec::with_capacity(record_header_byte_count as usize);
                    header.push(WRITE_RECORD_KIND);
                    header.extend_from_slice(&extent.start_offset_byte_count.to_le_bytes());
                    header.extend_from_slice(
                        &(u32::try_from(extent.byte_count).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "extent too large")
                        })?)
                        .to_le_bytes(),
                    );
                    new_file.write_all(&header)?;
                    new_file.write_all(&bytes)?;
                    log_offset = new_data_offset + extent.byte_count;
                    rewritten_extents.push(LogExtent {
                        start_offset_byte_count: extent.start_offset_byte_count,
                        byte_count: extent.byte_count,
                        data_offset_in_log: Some(new_data_offset),
                    });
                }
                None => {
                    let mut record = [0u8; ZERO_RECORD_BYTE_COUNT as usize];
                    record[0] = ZERO_RECORD_KIND;
                    record[1..9].copy_from_slice(&extent.start_offset_byte_count.to_le_bytes());
                    record[9..17].copy_from_slice(&extent.byte_count.to_le_bytes());
                    new_file.write_all(&record)?;
                    log_offset += ZERO_RECORD_BYTE_COUNT;
                    rewritten_extents.push(extent.clone());
                }
            }
        }
        if length_changed_during_send {
            let mut record = [0u8; TRUNCATE_RECORD_BYTE_COUNT as usize];
            record[0] = TRUNCATE_RECORD_KIND;
            record[1..9].copy_from_slice(&current_effective_length.to_le_bytes());
            new_file.write_all(&record)?;
            log_offset += TRUNCATE_RECORD_BYTE_COUNT;
            self.has_truncate = true;
        } else {
            self.has_truncate = false;
        }
        new_file.sync_all()?;
        drop(new_file);
        let placeholder_file = OpenOptions::new().read(true).open(&rewrite_path)?;
        drop(std::mem::replace(&mut self.data_file, placeholder_file));
        if let Err(replace_error) = replace_log_file(&rewrite_path, &self.data_file_path) {
            self.data_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.data_file_path)?;
            return Err(replace_error);
        }
        sync_parent_directory(&self.data_file_path)?;
        self.data_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.data_file_path)?;
        self.log_end_offset = log_offset;
        self.file_length_bytes = if self.has_truncate {
            current_effective_length
        } else {
            rewritten_extents
                .iter()
                .map(|extent| {
                    extent
                        .start_offset_byte_count
                        .saturating_add(extent.byte_count)
                })
                .max()
                .unwrap_or(0)
        };
        self.extents = rewritten_extents;
        Ok(true)
    }

    fn read_log_bytes(&self, log_offset: u64, byte_count: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0u8; byte_count];
        file_read_exact_at(&self.data_file, log_offset, &mut bytes)?;
        Ok(bytes)
    }
}

fn sync_parent_directory(file_path: &Path) -> io::Result<()> {
    let Some(parent_path) = file_path.parent() else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        let parent_file = File::open(parent_path)?;
        parent_file.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = parent_path;
        Ok(())
    }
}

fn replace_log_file(rewrite_path: &Path, data_file_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::rename(rewrite_path, data_file_path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let source_wide: Vec<u16> = rewrite_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let destination_wide: Vec<u16> = data_file_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                existing_file_name: *const u16,
                new_file_name: *const u16,
                flags: u32,
            ) -> i32;
        }
        // SAFETY: both pointers reference NUL-terminated wide strings held by the
        // vectors above for the duration of the call. MoveFileExW does not retain
        // either pointer after it returns.
        let moved = unsafe {
            MoveFileExW(
                source_wide.as_ptr(),
                destination_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::rename(rewrite_path, data_file_path)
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

fn apply_extent(extents: &mut Vec<LogExtent>, new_extent: LogExtent) {
    if new_extent.byte_count == 0 {
        return;
    }
    let new_start = new_extent.start_offset_byte_count;
    let new_end = new_start + new_extent.byte_count;
    let mut updated_extents: Vec<LogExtent> = Vec::with_capacity(extents.len() + 2);
    for extent in extents.drain(..) {
        let extent_start = extent.start_offset_byte_count;
        let extent_end = extent_start + extent.byte_count;
        if extent_end <= new_start || extent_start >= new_end {
            updated_extents.push(extent);
            continue;
        }
        if extent_start < new_start {
            updated_extents.push(LogExtent {
                start_offset_byte_count: extent_start,
                byte_count: new_start - extent_start,
                data_offset_in_log: extent.data_offset_in_log,
            });
        }
        if extent_end > new_end {
            let trimmed_offset = new_end - extent_start;
            updated_extents.push(LogExtent {
                start_offset_byte_count: new_end,
                byte_count: extent_end - new_end,
                data_offset_in_log: extent
                    .data_offset_in_log
                    .map(|offset| offset + trimmed_offset),
            });
        }
    }
    updated_extents.push(new_extent);
    updated_extents.sort_by_key(|extent| extent.start_offset_byte_count);
    *extents = updated_extents;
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
