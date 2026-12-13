//! File service writes and name changes: the commit gate, the write
//! journal context, folder-relative change operations, and the
//! serving of `WriteSessionFile` and the five name-change calls.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};

use koshi_ipc::file_service::{
    validate_written_ranges, CreatedLinkTarget, FileServiceAnswer, FileServiceRefusal,
    NotWritableReason, WrittenRange,
};

use super::write_journal::{JournaledWriteStep, WriteJournal};
use super::*;

#[cfg(test)]
mod tests;

/// How one write or name-change call ended on the serving side.
pub(crate) enum CallServeOutcome {
    /// The answer record stands described by the carried answer.
    Answered(FileServiceAnswer),
    /// The call was refused before its answer.
    Refused(FileServiceRefusal),
    /// The stream ends here with no answer.
    StreamEnded,
}

/// The outcome of one `WriteSessionFile` call, with the backup file
/// a successful in-place commit leaves for deletion after the answer.
pub(crate) struct WriteCallOutcome {
    pub(crate) outcome: CallServeOutcome,
    pub(crate) backup_path_to_delete_after_answer: Option<PathBuf>,
}

/// The state of the commit gate.
struct CommitGateState {
    is_closed_to_new_commits: bool,
    running_commit_count: usize,
    committing_identity_keys: HashSet<String>,
}

/// The router-wide gate that admits file service commits.
pub(crate) struct FileServiceCommitGate {
    gate_state: Mutex<CommitGateState>,
    target_released: Condvar,
    commits_ended_sender: Sender<crate::router::RouterEvent>,
}

/// One running commit permit. Dropping it releases its identity keys.
pub(crate) struct CommitPermit<'gate> {
    gate: &'gate FileServiceCommitGate,
    identity_keys: Vec<String>,
}

fn lock_commit_gate(
    gate_state: &Mutex<CommitGateState>,
) -> std::sync::MutexGuard<'_, CommitGateState> {
    gate_state
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

impl FileServiceCommitGate {
    /// Take one commit permit over `target_identity_keys`. `None`
    /// when the gate is closed to new commits. The call waits while
    /// another permit holds a requested key.
    pub(crate) fn start_commit(&self, target_identity_keys: &[String]) -> Option<CommitPermit<'_>> {
        let mut gate_state = lock_commit_gate(&self.gate_state);
        loop {
            if gate_state.is_closed_to_new_commits {
                return None;
            }
            let has_conflicting_key = target_identity_keys
                .iter()
                .any(|identity_key| gate_state.committing_identity_keys.contains(identity_key));
            if !has_conflicting_key {
                for identity_key in target_identity_keys {
                    gate_state
                        .committing_identity_keys
                        .insert(identity_key.clone());
                }
                gate_state.running_commit_count += 1;
                return Some(CommitPermit {
                    gate: self,
                    identity_keys: target_identity_keys.to_vec(),
                });
            }
            gate_state = self
                .target_released
                .wait(gate_state)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Close the gate to new commits. Running commits finish.
    pub(crate) fn close_to_new_commits(&self) {
        lock_commit_gate(&self.gate_state).is_closed_to_new_commits = true;
    }

    /// Open the gate to new commits again.
    pub(crate) fn open_to_new_commits(&self) {
        let mut gate_state = lock_commit_gate(&self.gate_state);
        gate_state.is_closed_to_new_commits = false;
        drop(gate_state);
        self.target_released.notify_all();
    }

    /// Whether one commit runs under the gate.
    pub(crate) fn has_running_commit(&self) -> bool {
        lock_commit_gate(&self.gate_state).running_commit_count > 0
    }
}

impl Drop for CommitPermit<'_> {
    fn drop(&mut self) {
        let should_send_commits_ended = {
            let mut gate_state = lock_commit_gate(&self.gate.gate_state);
            for identity_key in &self.identity_keys {
                gate_state.committing_identity_keys.remove(identity_key);
            }
            gate_state.running_commit_count = gate_state.running_commit_count.saturating_sub(1);
            gate_state.is_closed_to_new_commits && gate_state.running_commit_count == 0
        };
        self.gate.target_released.notify_all();
        if should_send_commits_ended {
            let _ = self
                .gate
                .commits_ended_sender
                .send(crate::router::RouterEvent::FileServiceCommitsEnded);
        }
    }
}

/// The write-side context one router holds for file service writes.
pub(crate) struct FileServiceWriteContext {
    pub(crate) write_journal: Option<WriteJournal>,
    pub(crate) commit_gate: FileServiceCommitGate,
}

/// Build the write context of one router.
pub(crate) fn create_write_context(
    write_journal: Option<WriteJournal>,
    commits_ended_sender: Sender<crate::router::RouterEvent>,
) -> Arc<FileServiceWriteContext> {
    Arc::new(FileServiceWriteContext {
        write_journal,
        commit_gate: FileServiceCommitGate {
            gate_state: Mutex::new(CommitGateState {
                is_closed_to_new_commits: false,
                running_commit_count: 0,
                committing_identity_keys: HashSet::new(),
            }),
            target_released: Condvar::new(),
            commits_ended_sender,
        },
    })
}

/// One held folder for change operations, with its stored names.
pub(crate) struct ChangeFolder {
    pub(crate) folder: File,
}

/// Open the folder at `folder_path_names` for change operations,
/// following no link at any level, the folder itself included.
pub(crate) fn open_change_folder(
    folder_path_names: &[String],
) -> Result<ChangeFolder, FileServiceRefusal> {
    if is_root_path_names(folder_path_names) {
        return open_root_change_folder(folder_path_names);
    }
    let resolved = resolve_entry_path(folder_path_names)?;
    let entry_stat = stat_entry(&resolved)?;
    if entry_stat.entry_kind != FileEntryKind::Directory {
        return Err(FileServiceRefusal::NotFolder);
    }
    let entry_name = resolved
        .entry_name
        .clone()
        .ok_or(FileServiceRefusal::NotFolder)?;
    #[cfg(unix)]
    let folder = open_child_folder_unix(&resolved.parent_folder, &entry_name, libc::O_RDONLY)?;
    #[cfg(windows)]
    let folder = open_child_folder_windows(
        &resolved.parent_folder,
        &entry_name,
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
    )?;
    #[cfg(not(any(unix, windows)))]
    let folder = {
        let _ = &resolved;
        return Err(FileServiceRefusal::IoError {
            error_detail: "no folder open on this platform".to_string(),
        });
    };
    Ok(ChangeFolder { folder })
}

#[cfg(unix)]
fn open_root_change_folder(
    folder_path_names: &[String],
) -> Result<ChangeFolder, FileServiceRefusal> {
    let _ = folder_path_names;
    Ok(ChangeFolder {
        folder: open_root_folder(libc::O_RDONLY)?,
    })
}

#[cfg(windows)]
fn open_root_change_folder(
    folder_path_names: &[String],
) -> Result<ChangeFolder, FileServiceRefusal> {
    let drive_letter =
        validate_path_names(folder_path_names, true)?.ok_or(FileServiceRefusal::InvalidName)?;
    Ok(ChangeFolder {
        folder: open_drive_root_folder(drive_letter, FILE_READ_ATTRIBUTES | FILE_TRAVERSE)?,
    })
}

#[cfg(not(any(unix, windows)))]
fn open_root_change_folder(
    folder_path_names: &[String],
) -> Result<ChangeFolder, FileServiceRefusal> {
    let _ = folder_path_names;
    Err(FileServiceRefusal::IoError {
        error_detail: "no folder open on this platform".to_string(),
    })
}

/// Find one entry in a change folder by its stored name. A name the
/// disk finds only by case answers `NotFound`.
pub(crate) fn find_entry_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
) -> Result<EntryStat, FileServiceRefusal> {
    #[cfg(unix)]
    {
        check_stored_name_unix(&change_folder.folder, entry_name)?;
        let stat_block = stat_at(&change_folder.folder, entry_name)?;
        Ok(entry_stat_from_unix_stat(&stat_block))
    }
    #[cfg(windows)]
    {
        let opened_file = open_relative_to_folder(
            &change_folder.folder,
            entry_name,
            false,
            FILE_READ_ATTRIBUTES,
        )?;
        check_stored_name_of_handle(&opened_file, entry_name)?;
        windows_entry_stat_of_file(&opened_file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (change_folder, entry_name);
        Err(FileServiceRefusal::IoError {
            error_detail: "no entry stat on this platform".to_string(),
        })
    }
}

/// Map one Unix change failure to its refusal.
#[cfg(unix)]
pub(crate) fn map_unix_change_error(change_error: &io::Error) -> FileServiceRefusal {
    match change_error.raw_os_error() {
        Some(libc::EEXIST) => FileServiceRefusal::Exists,
        Some(libc::ENOTEMPTY) => FileServiceRefusal::NotEmpty,
        Some(libc::ENOSPC | libc::EDQUOT) => FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace,
        },
        Some(libc::EROFS) => FileServiceRefusal::NotWritable {
            reason: NotWritableReason::ReadOnlyFileSystem,
        },
        Some(libc::ENAMETOOLONG) => FileServiceRefusal::InvalidName,
        Some(libc::EXDEV) => FileServiceRefusal::CrossDevice,
        Some(libc::EACCES | libc::EPERM) => FileServiceRefusal::PermissionDenied,
        Some(libc::ENOENT) | Some(libc::ENOTDIR) => {
            if change_error.raw_os_error() == Some(libc::ENOTDIR) {
                FileServiceRefusal::NotFolder
            } else {
                FileServiceRefusal::NotFound
            }
        }
        _ => FileServiceRefusal::IoError {
            error_detail: change_error.to_string(),
        },
    }
}

/// Map one write failure to its refusal.
#[allow(clippy::needless_return)]
pub(crate) fn map_write_io_error(write_error: &io::Error) -> FileServiceRefusal {
    #[cfg(unix)]
    {
        return match write_error.raw_os_error() {
            Some(libc::ENOSPC | libc::EDQUOT) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            },
            Some(libc::EROFS) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::ReadOnlyFileSystem,
            },
            Some(libc::ETXTBSY) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::HeldOpenByAnotherProgram,
            },
            Some(libc::EACCES | libc::EPERM) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoWriteAccess,
            },
            _ => map_io_error_to_refusal(io::Error::from(write_error.kind())),
        };
    }
    #[cfg(windows)]
    {
        return match write_error.raw_os_error() {
            Some(112) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            },
            Some(5) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoWriteAccess,
            },
            Some(32 | 33) => FileServiceRefusal::NotWritable {
                reason: NotWritableReason::HeldOpenByAnotherProgram,
            },
            _ => map_io_error_to_refusal(io::Error::from(write_error.kind())),
        };
    }
    #[cfg(not(any(unix, windows)))]
    {
        map_io_error_to_refusal(io::Error::from(write_error.kind()))
    }
}

fn is_no_space_error(io_error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(io_error.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT))
    }
    #[cfg(windows)]
    {
        io_error.raw_os_error() == Some(112)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = io_error;
        false
    }
}

/// Fill `output_file` from `old_file` bytes in the gaps and staging
/// range bytes at their offsets, then set its length.
fn write_filled_content(
    old_file: &mut File,
    old_file_length_bytes: u64,
    staging_file: &File,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
    output_file: &mut File,
) -> io::Result<()> {
    let mut staging_reader = staging_file.try_clone()?;
    let mut staging_offset_byte_count: u64 = 0;
    let mut cursor_byte_count: u64 = 0;
    for written_range in written_ranges {
        fill_gap_bytes(
            old_file,
            old_file_length_bytes,
            output_file,
            cursor_byte_count,
            written_range.start_offset_byte_count,
        )?;
        copy_range_bytes_at_offset(
            &mut staging_reader,
            staging_offset_byte_count,
            written_range.byte_count,
            output_file,
            written_range.start_offset_byte_count,
        )?;
        staging_offset_byte_count += written_range.byte_count;
        cursor_byte_count = written_range.start_offset_byte_count + written_range.byte_count;
    }
    fill_gap_bytes(
        old_file,
        old_file_length_bytes,
        output_file,
        cursor_byte_count,
        file_length_bytes,
    )?;
    output_file.set_len(file_length_bytes)
}

fn fill_gap_bytes(
    old_file: &mut File,
    old_file_length_bytes: u64,
    output_file: &mut File,
    gap_start_byte_count: u64,
    gap_end_byte_count: u64,
) -> io::Result<()> {
    if gap_end_byte_count <= gap_start_byte_count {
        return Ok(());
    }
    let copied_old_end_byte_count = gap_end_byte_count.min(old_file_length_bytes);
    if copied_old_end_byte_count > gap_start_byte_count {
        copy_range_bytes(
            old_file,
            gap_start_byte_count,
            copied_old_end_byte_count - gap_start_byte_count,
            output_file,
        )?;
    }
    let zero_start_byte_count = gap_start_byte_count.max(old_file_length_bytes);
    if gap_end_byte_count > zero_start_byte_count {
        output_file.seek(SeekFrom::Start(zero_start_byte_count))?;
        let mut remaining_byte_count = gap_end_byte_count - zero_start_byte_count;
        let zero_bytes = [0u8; 8192];
        while remaining_byte_count > 0 {
            let chunk_byte_count =
                usize::try_from(remaining_byte_count.min(zero_bytes.len() as u64))
                    .unwrap_or(zero_bytes.len());
            output_file.write_all(&zero_bytes[..chunk_byte_count])?;
            remaining_byte_count -= chunk_byte_count as u64;
        }
    }
    Ok(())
}

fn copy_range_bytes(
    source_file: &mut File,
    source_start_byte_count: u64,
    byte_count: u64,
    output_file: &mut File,
) -> io::Result<()> {
    source_file.seek(SeekFrom::Start(source_start_byte_count))?;
    output_file.seek(SeekFrom::Start(source_start_byte_count))?;
    let mut remaining_byte_count = byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = source_file.read(&mut transfer_buffer[..wanted_byte_count])?;
        if read_byte_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the source ended inside a range",
            ));
        }
        output_file.write_all(&transfer_buffer[..read_byte_count])?;
        remaining_byte_count -= read_byte_count as u64;
    }
    Ok(())
}

fn copy_range_bytes_at_offset(
    source_file: &mut File,
    source_start_byte_count: u64,
    byte_count: u64,
    output_file: &mut File,
    output_start_byte_count: u64,
) -> io::Result<()> {
    source_file.seek(SeekFrom::Start(source_start_byte_count))?;
    output_file.seek(SeekFrom::Start(output_start_byte_count))?;
    let mut remaining_byte_count = byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = source_file.read(&mut transfer_buffer[..wanted_byte_count])?;
        if read_byte_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the source ended inside a range",
            ));
        }
        output_file.write_all(&transfer_buffer[..read_byte_count])?;
        remaining_byte_count -= read_byte_count as u64;
    }
    Ok(())
}

enum ReceiveOutcome {
    Complete,
    StreamEnded,
    Failed(io::Error),
}

/// Receive exactly `total_byte_count` bytes from the stream socket
/// into the staging file.
fn receive_range_bytes(
    stream_socket: &mut StreamSocket,
    staging_file: &mut File,
    total_byte_count: u64,
) -> ReceiveOutcome {
    if stream_socket.set_read_timeout(None).is_err() {
        return ReceiveOutcome::StreamEnded;
    }
    let mut remaining_byte_count = total_byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        match stream_socket.read(&mut transfer_buffer[..wanted_byte_count]) {
            Ok(0) => return ReceiveOutcome::StreamEnded,
            Ok(read_byte_count) => {
                if let Err(write_error) =
                    staging_file.write_all(&transfer_buffer[..read_byte_count])
                {
                    return ReceiveOutcome::Failed(write_error);
                }
                remaining_byte_count -= read_byte_count as u64;
            }
            Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return ReceiveOutcome::StreamEnded,
        }
    }
    ReceiveOutcome::Complete
}

fn refused_outcome(
    refusal: FileServiceRefusal,
    staging_path: Option<&PathBuf>,
) -> WriteCallOutcome {
    if let Some(staging_path) = staging_path {
        let _ = std::fs::remove_file(staging_path);
    }
    WriteCallOutcome {
        outcome: CallServeOutcome::Refused(refusal),
        backup_path_to_delete_after_answer: None,
    }
}

fn stream_ended_outcome(staging_path: Option<&PathBuf>) -> WriteCallOutcome {
    if let Some(staging_path) = staging_path {
        let _ = std::fs::remove_file(staging_path);
    }
    WriteCallOutcome {
        outcome: CallServeOutcome::StreamEnded,
        backup_path_to_delete_after_answer: None,
    }
}

/// Serve one `WriteSessionFile` call. The old file stays whole on
/// every refusal and on every stream end before the commit.
pub(crate) fn serve_write_session_file_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    base_version: &str,
    file_length_bytes: u64,
    written_ranges: &[WrittenRange],
    stream_socket: &mut StreamSocket,
) -> WriteCallOutcome {
    let total_byte_count = match validate_written_ranges(written_ranges, file_length_bytes) {
        Ok(total_byte_count) => total_byte_count,
        Err(refusal) => return refused_outcome(refusal, None),
    };
    let Some(write_journal) = &write_context.write_journal else {
        return refused_outcome(
            FileServiceRefusal::IoError {
                error_detail: "the write journal folder is not available".to_string(),
            },
            None,
        );
    };
    if is_root_path_names(path_names) {
        return refused_outcome(FileServiceRefusal::NotRegularFile, None);
    }
    let parent_names = parent_path_names(path_names);
    let change_folder = match open_change_folder(&parent_names) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return refused_outcome(refusal, None),
    };
    let Some(entry_name) = path_names.last().cloned() else {
        return refused_outcome(FileServiceRefusal::NotRegularFile, None);
    };
    let entry_stat = match find_entry_in_change_folder(&change_folder, &entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return refused_outcome(refusal, None),
    };
    if entry_stat.entry_kind != FileEntryKind::RegularFile {
        return refused_outcome(FileServiceRefusal::NotRegularFile, None);
    }
    let old_file_length_bytes = entry_stat.file_length_bytes;
    let identity_key = entry_stat.identity_key.clone();
    let (mut opened_file, opened_metadata) = match open_verified_regular_file_at(
        &change_folder.folder,
        &entry_name,
        &identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok(opened) => opened,
        Err(refusal) => return refused_outcome(refusal, None),
    };
    let (opened_version, _) =
        match version_and_length_of_opened_entry(&opened_file, &opened_metadata) {
            Ok(version_and_length) => version_and_length,
            Err(refusal) => return refused_outcome(refusal, None),
        };
    if opened_version != base_version {
        return refused_outcome(FileServiceRefusal::Changed, None);
    }
    let write_id = match write_journal.create_write_id() {
        Ok(write_id) => write_id,
        Err(id_error) => {
            return refused_outcome(
                FileServiceRefusal::IoError {
                    error_detail: id_error.to_string(),
                },
                None,
            )
        }
    };
    let staging_path = write_journal.resolve_staging_path(&write_id);
    let mut staging_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging_path)
    {
        Ok(staging_file) => staging_file,
        Err(create_error) => {
            return refused_outcome(map_write_io_error(&create_error), Some(&staging_path))
        }
    };
    match receive_range_bytes(stream_socket, &mut staging_file, total_byte_count) {
        ReceiveOutcome::Complete => {}
        ReceiveOutcome::StreamEnded => return stream_ended_outcome(Some(&staging_path)),
        ReceiveOutcome::Failed(receive_error) => {
            if is_no_space_error(&receive_error) {
                return refused_outcome(
                    FileServiceRefusal::NotWritable {
                        reason: NotWritableReason::NoSpace,
                    },
                    Some(&staging_path),
                );
            }
            return refused_outcome(map_write_io_error(&receive_error), Some(&staging_path));
        }
    }
    let Some(commit_permit) = write_context
        .commit_gate
        .start_commit(std::slice::from_ref(&identity_key))
    else {
        return stream_ended_outcome(Some(&staging_path));
    };
    let _commit_permit = commit_permit;
    let current_version = match file_version_of_opened_file(&opened_file) {
        Ok(version) => version,
        Err(refusal) => return refused_outcome(refusal, Some(&staging_path)),
    };
    if current_version != base_version {
        return refused_outcome(FileServiceRefusal::Changed, Some(&staging_path));
    }
    let current_entry_stat = match find_entry_in_change_folder(&change_folder, &entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => {
            let refusal = if refusal == FileServiceRefusal::NotFound {
                FileServiceRefusal::Changed
            } else {
                refusal
            };
            return refused_outcome(refusal, Some(&staging_path));
        }
    };
    if current_entry_stat.identity_key != identity_key {
        return refused_outcome(FileServiceRefusal::Changed, Some(&staging_path));
    }
    let has_multiple_links = file_has_multiple_links(&opened_file);
    drop(staging_file);
    if !has_multiple_links {
        let replace_outcome = try_replace_commit(
            write_journal,
            &change_folder,
            path_names,
            &entry_name,
            &identity_key,
            base_version,
            old_file_length_bytes,
            &staging_path,
            &write_id,
            written_ranges,
            file_length_bytes,
            opened_file,
        );
        match replace_outcome {
            ReplaceOutcome::Replaced(new_version) => {
                let _ = std::fs::remove_file(&staging_path);
                return WriteCallOutcome {
                    outcome: CallServeOutcome::Answered(FileServiceAnswer::Saved { new_version }),
                    backup_path_to_delete_after_answer: None,
                };
            }
            ReplaceOutcome::Refused(refusal) => {
                return refused_outcome(refusal, Some(&staging_path));
            }
            ReplaceOutcome::FallBackToInPlace(reopened_file) => {
                opened_file = reopened_file;
            }
        }
    }
    match commit_in_place(
        write_journal,
        &change_folder,
        path_names,
        &entry_name,
        &identity_key,
        old_file_length_bytes,
        &staging_path,
        &write_id,
        written_ranges,
        file_length_bytes,
        &mut opened_file,
    ) {
        Ok((new_version, backup_path)) => {
            let _ = std::fs::remove_file(&staging_path);
            WriteCallOutcome {
                outcome: CallServeOutcome::Answered(FileServiceAnswer::Saved { new_version }),
                backup_path_to_delete_after_answer: Some(backup_path),
            }
        }
        Err(refusal) => refused_outcome(refusal, Some(&staging_path)),
    }
}

enum ReplaceOutcome {
    Replaced(String),
    Refused(FileServiceRefusal),
    /// The caller writes in place on the carried handle. On Windows
    /// the carried handle is a fresh no-follow open of the target.
    FallBackToInPlace(File),
}

#[cfg(unix)]
fn file_has_multiple_links(opened_file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match opened_file.metadata() {
        Ok(metadata) => metadata.nlink() > 1,
        Err(_) => false,
    }
}

#[cfg(windows)]
fn file_has_multiple_links(opened_file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };
    let mut standard_info = FILE_STANDARD_INFO::default();
    // SAFETY: the handle is open for as long as `opened_file` lives, and
    // `standard_info` is writable storage of the size the call fills.
    let is_read = unsafe {
        GetFileInformationByHandleEx(
            opened_file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut standard_info).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    is_read != 0 && standard_info.NumberOfLinks > 1
}

#[cfg(not(any(unix, windows)))]
fn file_has_multiple_links(_opened_file: &File) -> bool {
    false
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn try_replace_commit(
    write_journal: &WriteJournal,
    change_folder: &ChangeFolder,
    target_path_names: &[String],
    entry_name: &str,
    identity_key: &str,
    base_version: &str,
    old_file_length_bytes: u64,
    staging_path: &std::path::Path,
    write_id: &str,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
    mut opened_file: File,
) -> ReplaceOutcome {
    use std::os::fd::{AsRawFd, FromRawFd};
    let temporary_entry_name = format!(".{entry_name}.koshi-save-{write_id}");
    let record_step = JournaledWriteStep::Replacing {
        target_path_names: target_path_names.to_vec(),
        temporary_entry_name: temporary_entry_name.clone(),
        replaced_backup_entry_name: None,
    };
    if write_journal
        .record_write_step(write_id, &record_step)
        .is_err()
    {
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    let temporary_c_string = match c_string_for_entry_name(&temporary_entry_name) {
        Some(c_string) => c_string,
        None => {
            let _ = write_journal.delete_write_record(write_id);
            return ReplaceOutcome::FallBackToInPlace(opened_file);
        }
    };
    // SAFETY: the folder handle is open, the name bytes end at the
    // string NUL, and the mode argument applies to the creation.
    let temporary_descriptor = unsafe {
        libc::openat(
            change_folder.folder.as_raw_fd(),
            temporary_c_string.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if temporary_descriptor < 0 {
        let create_error = io::Error::last_os_error();
        let _ = write_journal.delete_write_record(write_id);
        return match create_error.raw_os_error() {
            Some(libc::EACCES | libc::EPERM | libc::ENAMETOOLONG) => {
                ReplaceOutcome::FallBackToInPlace(opened_file)
            }
            Some(libc::EROFS) => ReplaceOutcome::Refused(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::ReadOnlyFileSystem,
            }),
            Some(libc::ENOSPC | libc::EDQUOT) => {
                ReplaceOutcome::Refused(FileServiceRefusal::NotWritable {
                    reason: NotWritableReason::NoSpace,
                })
            }
            _ => ReplaceOutcome::FallBackToInPlace(opened_file),
        };
    }
    // SAFETY: the descriptor is a new owned descriptor.
    let mut temporary_file = unsafe { File::from_raw_fd(temporary_descriptor) };
    macro_rules! abandon_replace {
        () => {{
            remove_entry_in_change_folder(change_folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            return ReplaceOutcome::FallBackToInPlace(opened_file);
        }};
    }
    use std::os::unix::fs::MetadataExt;
    let target_metadata = match opened_file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => {
            abandon_replace!()
        }
    };
    let temporary_metadata = match temporary_file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => {
            abandon_replace!()
        }
    };
    if temporary_metadata.uid() != target_metadata.uid() {
        abandon_replace!();
    }
    if copy_target_metadata_unix(&opened_file, &mut temporary_file, &target_metadata).is_err() {
        abandon_replace!();
    }
    let staging_file = match File::open(staging_path) {
        Ok(staging_file) => staging_file,
        Err(_) => {
            abandon_replace!()
        }
    };
    if write_filled_content(
        &mut opened_file,
        old_file_length_bytes,
        &staging_file,
        written_ranges,
        file_length_bytes,
        &mut temporary_file,
    )
    .is_err()
    {
        abandon_replace!();
    }
    if temporary_file.sync_all().is_err() {
        abandon_replace!();
    }
    let current_stat = match find_entry_in_change_folder(change_folder, entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(_) => {
            abandon_replace!()
        }
    };
    if current_stat.identity_key != identity_key || current_stat.file_version != base_version {
        abandon_replace!();
    }
    let entry_c_string = match c_string_for_entry_name(entry_name) {
        Some(c_string) => c_string,
        None => {
            abandon_replace!()
        }
    };
    // SAFETY: the folder handle is open and both names end at a NUL.
    let rename_result = unsafe {
        libc::renameat(
            change_folder.folder.as_raw_fd(),
            temporary_c_string.as_ptr(),
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
        )
    };
    if rename_result != 0 {
        abandon_replace!();
    }
    let _ = change_folder.folder.sync_all();
    let new_version = match file_version_of_opened_file(&temporary_file) {
        Ok(new_version) => new_version,
        Err(_) => {
            let _ = write_journal.delete_write_record(write_id);
            return ReplaceOutcome::Refused(FileServiceRefusal::IoError {
                error_detail: "the replaced file version cannot be read".to_string(),
            });
        }
    };
    let _ = write_journal.delete_write_record(write_id);
    ReplaceOutcome::Replaced(new_version)
}

#[cfg(all(unix, target_os = "linux"))]
fn copy_target_metadata_unix(
    target_file: &File,
    temporary_file: &mut File,
    target_metadata: &std::fs::Metadata,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    // SAFETY: the temporary handle is open for writing.
    let chmod_result =
        unsafe { libc::fchmod(temporary_file.as_raw_fd(), target_metadata.mode() & 0o7777) };
    if chmod_result != 0 {
        return Err(io::Error::last_os_error());
    }
    if temporary_file
        .metadata()
        .map(|metadata| metadata.gid())
        .unwrap_or(u32::MAX)
        != target_metadata.gid()
    {
        // SAFETY: the temporary handle is open, and the group id is the target group.
        let chown_result =
            unsafe { libc::fchown(temporary_file.as_raw_fd(), u32::MAX, target_metadata.gid()) };
        if chown_result != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let list_buffer_size =
        unsafe { libc::flistxattr(temporary_file.as_raw_fd(), std::ptr::null_mut(), 0) };
    let target_list_size =
        unsafe { libc::flistxattr(target_file.as_raw_fd(), std::ptr::null_mut(), 0) };
    if target_list_size > 0 {
        let mut name_bytes = vec![0u8; target_list_size as usize];
        let listed_count = unsafe {
            libc::flistxattr(
                target_file.as_raw_fd(),
                name_bytes.as_mut_ptr().cast(),
                name_bytes.len(),
            )
        };
        if listed_count < 0 {
            return Err(io::Error::last_os_error());
        }
        name_bytes.truncate(listed_count as usize);
        for name_chunk in name_bytes.split(|byte| *byte == 0) {
            if name_chunk.is_empty() {
                continue;
            }
            let name_c_string = std::ffi::CString::new(name_chunk)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let value_size = unsafe {
                libc::fgetxattr(
                    target_file.as_raw_fd(),
                    name_c_string.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            if value_size < 0 {
                continue;
            }
            let mut value_bytes = vec![0u8; value_size as usize];
            let read_size = unsafe {
                libc::fgetxattr(
                    target_file.as_raw_fd(),
                    name_c_string.as_ptr(),
                    value_bytes.as_mut_ptr().cast(),
                    value_bytes.len(),
                )
            };
            if read_size < 0 {
                continue;
            }
            value_bytes.truncate(read_size as usize);
            // SAFETY: the temporary handle is open and the name ends at a NUL.
            let set_result = unsafe {
                libc::fsetxattr(
                    temporary_file.as_raw_fd(),
                    name_c_string.as_ptr(),
                    value_bytes.as_ptr().cast(),
                    value_bytes.len(),
                    0,
                )
            };
            if set_result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let _ = list_buffer_size;
    Ok(())
}

#[cfg(all(unix, target_os = "macos"))]
fn copy_target_metadata_unix(
    target_file: &File,
    temporary_file: &mut File,
    target_metadata: &std::fs::Metadata,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    // SAFETY: both handles are open. The copy names stat, ACL and xattrs.
    let copy_result = unsafe {
        libc::fcopyfile(
            target_file.as_raw_fd(),
            temporary_file.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_STAT | libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
        )
    };
    if copy_result != 0 {
        return Err(io::Error::last_os_error());
    }
    let temporary_metadata = temporary_file.metadata()?;
    if temporary_metadata.mode() & 0o7777 != target_metadata.mode() & 0o7777
        || temporary_metadata.gid() != target_metadata.gid()
    {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn copy_target_metadata_unix(
    target_file: &File,
    temporary_file: &mut File,
    target_metadata: &std::fs::Metadata,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let _ = target_file;
    // SAFETY: the temporary handle is open for writing.
    let chmod_result =
        unsafe { libc::fchmod(temporary_file.as_raw_fd(), target_metadata.mode() & 0o7777) };
    if chmod_result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Remove one entry by name from a change folder. A missing entry
/// is an error the caller reads from the returned error.
pub(crate) fn remove_entry_in_change_folder(change_folder: &ChangeFolder, entry_name: &str) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if let Some(entry_c_string) = c_string_for_entry_name(entry_name) {
            // SAFETY: the folder handle is open and the name ends at a NUL.
            unsafe {
                libc::unlinkat(change_folder.folder.as_raw_fd(), entry_c_string.as_ptr(), 0);
            }
        }
    }
    #[cfg(windows)]
    {
        if windows_posix_delete_entry(&change_folder.folder, entry_name).is_err() {
            let _ = std::fs::remove_file(entry_name);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (change_folder, entry_name);
    }
}

#[cfg(windows)]
fn windows_posix_delete_entry(
    parent_folder: &File,
    entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_READ_ATTRIBUTES};
    let opened_file = open_relative_to_folder(
        parent_folder,
        entry_name,
        false,
        DELETE | FILE_READ_ATTRIBUTES,
    )?;
    set_posix_delete_on_opened_file(&opened_file)
}

#[cfg(windows)]
fn set_posix_delete_on_opened_file(opened_file: &File) -> Result<(), FileServiceRefusal> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
    };
    let disposition_info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // SAFETY: the handle is open and the info block has the given size.
    let set_result = unsafe {
        SetFileInformationByHandle(
            opened_file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const disposition_info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if set_result == 0 {
        return Err(FileServiceRefusal::IoError {
            error_detail: io::Error::last_os_error().to_string(),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn windows_final_path_of_file(opened_file: &File) -> Result<String, FileServiceRefusal> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };
    let mut path_buffer = vec![0u16; 1024];
    loop {
        // SAFETY: the handle is open and the buffer is writable storage.
        let written_count = unsafe {
            GetFinalPathNameByHandleW(
                opened_file.as_raw_handle(),
                path_buffer.as_mut_ptr(),
                path_buffer.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if written_count == 0 {
            return Err(FileServiceRefusal::IoError {
                error_detail: io::Error::last_os_error().to_string(),
            });
        }
        if (written_count as usize) < path_buffer.len() {
            path_buffer.truncate(written_count as usize);
            return String::from_utf16(&path_buffer).map_err(|_| FileServiceRefusal::IoError {
                error_detail: "the final path is malformed".to_string(),
            });
        }
        path_buffer.resize(written_count as usize + 2, 0);
    }
}

#[cfg(windows)]
fn windows_rename_relative(
    destination_folder: &File,
    source_file: &File,
    destination_name: &str,
    replace_if_exists: bool,
) -> Result<(), i32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileRenameInformationEx, NtSetInformationFile, FILE_RENAME_INFORMATION,
        FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let destination_wide_characters: Vec<u16> = destination_name.encode_utf16().collect();
    let header_word_count =
        std::mem::size_of::<FILE_RENAME_INFORMATION>() / std::mem::size_of::<u64>();
    let total_word_count = header_word_count + destination_wide_characters.len().div_ceil(2).max(1);
    let mut information_words = vec![0u64; total_word_count];
    // SAFETY: the words vector owns the writable storage behind the byte
    // slice, and the slice length is the vector length in bytes.
    let information_bytes = unsafe {
        std::slice::from_raw_parts_mut(
            information_words.as_mut_ptr().cast::<u8>(),
            information_words.len() * 8,
        )
    };
    let flags: u32 = FILE_RENAME_POSIX_SEMANTICS
        | if replace_if_exists {
            FILE_RENAME_REPLACE_IF_EXISTS
        } else {
            0
        };
    information_bytes[0..4].copy_from_slice(&flags.to_ne_bytes());
    let root_offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, RootDirectory);
    information_bytes[root_offset..root_offset + 8]
        .copy_from_slice(&(destination_folder.as_raw_handle() as usize).to_ne_bytes());
    let length_offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileNameLength);
    information_bytes[length_offset..length_offset + 4]
        .copy_from_slice(&((destination_wide_characters.len() * 2) as u32).to_ne_bytes());
    let name_offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    for (character_index, wide_character) in destination_wide_characters.iter().enumerate() {
        information_bytes[name_offset + character_index * 2..name_offset + character_index * 2 + 2]
            .copy_from_slice(&wide_character.to_ne_bytes());
    }
    let mut io_status_block = IO_STATUS_BLOCK::default();
    // SAFETY: the source handle is open, and the info block holds the header and the name.
    let set_status = unsafe {
        NtSetInformationFile(
            source_file.as_raw_handle(),
            &raw mut io_status_block,
            information_words.as_ptr().cast(),
            (information_words.len() * 8) as u32,
            FileRenameInformationEx,
        )
    };
    if set_status < 0 {
        Err(set_status)
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn windows_owner_sids_equal(first_file: &File, second_file: &File) -> bool {
    let Some(first_owner) = read_windows_owner(first_file) else {
        return false;
    };
    let Some(second_owner) = read_windows_owner(second_file) else {
        return false;
    };
    // SAFETY: each owner SID points inside the security descriptor that
    // its `WindowsOwner` holds until the end of this function.
    unsafe {
        windows_sys::Win32::Security::EqualSid(first_owner.owner_sid, second_owner.owner_sid) != 0
    }
}

/// The owner SID of one open file and the security descriptor that holds
/// it. Dropping it frees the descriptor with `LocalFree`; the SID points
/// inside the descriptor and is valid while this value lives.
#[cfg(windows)]
struct WindowsOwner {
    owner_sid: windows_sys::Win32::Security::PSID,
    security_descriptor: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
}

#[cfg(windows)]
impl Drop for WindowsOwner {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from `GetSecurityInfo`, which
        // allocates it for `LocalFree`, and nothing frees it elsewhere.
        unsafe {
            windows_sys::Win32::Foundation::LocalFree(self.security_descriptor.cast());
        }
    }
}

/// Read the owner of `opened_file`. `None` when `GetSecurityInfo`
/// fails or answers no owner. The handle needs `READ_CONTROL`.
#[cfg(windows)]
fn read_windows_owner(opened_file: &File) -> Option<WindowsOwner> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner_sid: PSID = std::ptr::null_mut();
    let mut security_descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: the handle is open for as long as `opened_file` lives, and
    // both out pointers are writable locals.
    let read_result = unsafe {
        GetSecurityInfo(
            opened_file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut security_descriptor,
        )
    };
    if read_result != 0 || security_descriptor.is_null() {
        return None;
    }
    let owner = WindowsOwner {
        owner_sid,
        security_descriptor,
    };
    if owner.owner_sid.is_null() {
        return None;
    }
    Some(owner)
}

#[cfg(windows)]
fn reopen_target_for_in_place(
    change_folder: &ChangeFolder,
    entry_name: &str,
    identity_key: &str,
) -> ReplaceOutcome {
    match open_verified_regular_file_at(
        &change_folder.folder,
        entry_name,
        identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok((reopened_file, _metadata)) => ReplaceOutcome::FallBackToInPlace(reopened_file),
        Err(refusal) => ReplaceOutcome::Refused(refusal),
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn try_replace_commit(
    write_journal: &WriteJournal,
    change_folder: &ChangeFolder,
    target_path_names: &[String],
    entry_name: &str,
    identity_key: &str,
    base_version: &str,
    old_file_length_bytes: u64,
    staging_path: &std::path::Path,
    write_id: &str,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
    mut opened_file: File,
) -> ReplaceOutcome {
    use windows_sys::Wdk::Storage::FileSystem::FILE_CREATE;
    use windows_sys::Win32::Storage::FileSystem::{
        ReplaceFileW, DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, READ_CONTROL,
    };
    let temporary_entry_name = format!(".{entry_name}.koshi-save-{write_id}");
    let backup_entry_name = format!(".{entry_name}.koshi-replaced-{write_id}");
    let record_step = JournaledWriteStep::Replacing {
        target_path_names: target_path_names.to_vec(),
        temporary_entry_name: temporary_entry_name.clone(),
        replaced_backup_entry_name: Some(backup_entry_name.clone()),
    };
    if write_journal
        .record_write_step(write_id, &record_step)
        .is_err()
    {
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    let mut temporary_file = match open_relative_with_disposition(
        &change_folder.folder,
        &temporary_entry_name,
        false,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | READ_CONTROL | DELETE,
        FILE_CREATE,
    ) {
        Ok(temporary_file) => temporary_file,
        Err(_) => {
            let _ = write_journal.delete_write_record(write_id);
            return ReplaceOutcome::FallBackToInPlace(opened_file);
        }
    };
    if !windows_owner_sids_equal(&opened_file, &temporary_file) {
        let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
        let _ = write_journal.delete_write_record(write_id);
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    let staging_file = match File::open(staging_path) {
        Ok(staging_file) => staging_file,
        Err(_) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            return ReplaceOutcome::FallBackToInPlace(opened_file);
        }
    };
    if write_filled_content(
        &mut opened_file,
        old_file_length_bytes,
        &staging_file,
        written_ranges,
        file_length_bytes,
        &mut temporary_file,
    )
    .is_err()
        || temporary_file.sync_all().is_err()
    {
        let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
        let _ = write_journal.delete_write_record(write_id);
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    drop(temporary_file);
    drop(opened_file);
    let target_still_current = open_relative_to_folder(
        &change_folder.folder,
        entry_name,
        false,
        windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES,
    )
    .and_then(|current_file| windows_entry_stat_of_file(&current_file))
    .map(|current_stat| {
        current_stat.identity_key == identity_key && current_stat.file_version == base_version
    })
    .unwrap_or(false);
    if !target_still_current {
        let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
        let _ = write_journal.delete_write_record(write_id);
        return ReplaceOutcome::Refused(FileServiceRefusal::Changed);
    }
    let folder_final_path = match windows_final_path_of_file(&change_folder.folder) {
        Ok(final_path) => final_path.trim_end_matches('\\').to_string(),
        Err(_) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            return reopen_target_for_in_place(change_folder, entry_name, identity_key);
        }
    };
    let target_full_path = format!("{folder_final_path}\\{entry_name}");
    let temporary_full_path = format!("{folder_final_path}\\{temporary_entry_name}");
    let backup_full_path = format!("{folder_final_path}\\{backup_entry_name}");
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let target_wide = wide(&target_full_path);
    let temporary_wide = wide(&temporary_full_path);
    let backup_wide = wide(&backup_full_path);
    // SAFETY: each wide string ends at a NUL inside its vector.
    let replace_result = unsafe {
        ReplaceFileW(
            target_wide.as_ptr(),
            temporary_wide.as_ptr(),
            backup_wide.as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replace_result != 0 {
        let _ = windows_posix_delete_entry(&change_folder.folder, &backup_entry_name);
        let new_version = match read_entry_attributes(target_path_names) {
            Ok((_name, attributes)) => attributes.file_version,
            Err(_) => {
                let _ = write_journal.delete_write_record(write_id);
                return ReplaceOutcome::Refused(FileServiceRefusal::IoError {
                    error_detail: "the replaced file version cannot be read".to_string(),
                });
            }
        };
        let _ = write_journal.delete_write_record(write_id);
        return ReplaceOutcome::Replaced(new_version);
    }
    let replace_error = io::Error::last_os_error();
    match replace_error.raw_os_error() {
        Some(32 | 1175) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            reopen_target_for_in_place(change_folder, entry_name, identity_key)
        }
        Some(1176) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            ReplaceOutcome::Refused(FileServiceRefusal::IoError {
                error_detail: replace_error.to_string(),
            })
        }
        Some(1177) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            if rename_entry_in_change_folder_windows(
                &change_folder.folder,
                &backup_entry_name,
                entry_name,
            )
            .is_ok()
            {
                let _ = write_journal.delete_write_record(write_id);
            }
            ReplaceOutcome::Refused(FileServiceRefusal::IoError {
                error_detail: replace_error.to_string(),
            })
        }
        Some(112) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            ReplaceOutcome::Refused(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            })
        }
        Some(5) => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            reopen_target_for_in_place(change_folder, entry_name, identity_key)
        }
        _ => {
            let _ = windows_posix_delete_entry(&change_folder.folder, &temporary_entry_name);
            let _ = write_journal.delete_write_record(write_id);
            ReplaceOutcome::Refused(FileServiceRefusal::IoError {
                error_detail: replace_error.to_string(),
            })
        }
    }
}

#[cfg(windows)]
pub(crate) fn rename_entry_in_change_folder_windows(
    parent_folder: &File,
    from_name: &str,
    to_name: &str,
) -> Result<(), i32> {
    use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_READ_ATTRIBUTES};
    let source_file = open_relative_with_disposition(
        parent_folder,
        from_name,
        false,
        DELETE | FILE_READ_ATTRIBUTES,
        FILE_OPEN,
    )?;
    windows_rename_relative(parent_folder, &source_file, to_name, false)
}

#[cfg(not(any(unix, windows)))]
#[allow(clippy::too_many_arguments)]
fn try_replace_commit(
    _write_journal: &WriteJournal,
    _change_folder: &ChangeFolder,
    _target_path_names: &[String],
    _entry_name: &str,
    _identity_key: &str,
    _base_version: &str,
    _old_file_length_bytes: u64,
    _staging_path: &std::path::Path,
    _write_id: &str,
    _written_ranges: &[WrittenRange],
    _file_length_bytes: u64,
    opened_file: File,
) -> ReplaceOutcome {
    ReplaceOutcome::FallBackToInPlace(opened_file)
}

fn target_volume_free_bytes(change_folder: &ChangeFolder, target_file: &File) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an all-zero `statvfs` is a valid empty result buffer.
        let mut volume_stats = unsafe { std::mem::zeroed::<libc::statvfs>() };
        // SAFETY: the handle is open and the stats block is writable storage.
        let stat_result = unsafe { libc::fstatvfs(target_file.as_raw_fd(), &mut volume_stats) };
        if stat_result != 0 {
            return None;
        }
        let _ = change_folder;
        (volume_stats.f_bavail as u64).checked_mul(volume_stats.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        let _ = target_file;
        let folder_path = windows_final_path_of_file(&change_folder.folder).ok()?;
        fs4::available_space(&folder_path).ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (change_folder, target_file);
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_in_place(
    write_journal: &WriteJournal,
    change_folder: &ChangeFolder,
    target_path_names: &[String],
    entry_name: &str,
    identity_key: &str,
    old_file_length_bytes: u64,
    staging_path: &std::path::Path,
    write_id: &str,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
    target_file: &mut File,
) -> Result<(String, PathBuf), FileServiceRefusal> {
    if let Some(free_byte_count) = target_volume_free_bytes(change_folder, target_file) {
        if free_byte_count < file_length_bytes {
            return Err(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            });
        }
    }
    let mut backed_up_ranges: Vec<WrittenRange> = Vec::new();
    for written_range in written_ranges {
        let clipped_end = written_range
            .start_offset_byte_count
            .saturating_add(written_range.byte_count)
            .min(old_file_length_bytes);
        if clipped_end > written_range.start_offset_byte_count {
            backed_up_ranges.push(WrittenRange {
                start_offset_byte_count: written_range.start_offset_byte_count,
                byte_count: clipped_end - written_range.start_offset_byte_count,
            });
        }
    }
    if file_length_bytes < old_file_length_bytes {
        backed_up_ranges.push(WrittenRange {
            start_offset_byte_count: file_length_bytes,
            byte_count: old_file_length_bytes - file_length_bytes,
        });
    }
    let backed_up_byte_count: u64 = backed_up_ranges.iter().map(|range| range.byte_count).sum();
    if let Ok(journal_free_byte_count) = fs4::available_space(write_journal.journal_folder()) {
        if journal_free_byte_count < backed_up_byte_count {
            return Err(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            });
        }
    }
    let backup_path = write_journal.resolve_backup_path(write_id);
    let backup_file_name = backup_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    {
        let backup_result = (|| -> io::Result<()> {
            let mut backup_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&backup_path)?;
            for backed_up_range in &backed_up_ranges {
                copy_range_bytes(
                    target_file,
                    backed_up_range.start_offset_byte_count,
                    backed_up_range.byte_count,
                    &mut backup_file,
                )?;
            }
            backup_file.sync_all()
        })();
        if let Err(backup_error) = backup_result {
            let _ = std::fs::remove_file(&backup_path);
            return Err(map_write_io_error(&backup_error));
        }
    }
    let record_step = JournaledWriteStep::WritingInPlace {
        target_path_names: target_path_names.to_vec(),
        target_identity_key: identity_key.to_string(),
        backup_file_name: backup_file_name.clone(),
        old_file_length_bytes,
        backed_up_ranges: backed_up_ranges.clone(),
    };
    if let Err(record_error) = write_journal.record_write_step(write_id, &record_step) {
        let _ = std::fs::remove_file(&backup_path);
        return Err(FileServiceRefusal::IoError {
            error_detail: record_error.to_string(),
        });
    }
    let staging_file = match File::open(staging_path) {
        Ok(staging_file) => staging_file,
        Err(open_error) => {
            restore_backup_bytes(
                target_file,
                old_file_length_bytes,
                &backup_path,
                &backed_up_ranges,
            );
            let _ = write_journal.delete_write_record(write_id);
            let _ = std::fs::remove_file(&backup_path);
            return Err(map_write_io_error(&open_error));
        }
    };
    let write_result = apply_in_place_ranges(
        target_file,
        &staging_file,
        written_ranges,
        file_length_bytes,
    );
    if let Err(write_error) = write_result {
        restore_backup_bytes(
            target_file,
            old_file_length_bytes,
            &backup_path,
            &backed_up_ranges,
        );
        let _ = write_journal.delete_write_record(write_id);
        let _ = std::fs::remove_file(&backup_path);
        return Err(map_write_io_error(&write_error));
    }
    let new_version = file_version_of_opened_file(target_file)?;
    write_journal
        .delete_write_record(write_id)
        .map_err(|record_error| FileServiceRefusal::IoError {
            error_detail: record_error.to_string(),
        })?;
    let _ = (change_folder, entry_name);
    Ok((new_version, backup_path))
}

fn apply_in_place_ranges(
    target_file: &mut File,
    staging_file: &File,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
) -> io::Result<()> {
    let mut staging_reader = staging_file.try_clone()?;
    let mut staging_offset_byte_count: u64 = 0;
    for written_range in written_ranges {
        copy_range_bytes_at_offset(
            &mut staging_reader,
            staging_offset_byte_count,
            written_range.byte_count,
            target_file,
            written_range.start_offset_byte_count,
        )?;
        staging_offset_byte_count += written_range.byte_count;
    }
    target_file.set_len(file_length_bytes)?;
    target_file.sync_all()
}

fn restore_backup_bytes(
    target_file: &mut File,
    old_file_length_bytes: u64,
    backup_path: &std::path::Path,
    backed_up_ranges: &[WrittenRange],
) {
    let mut backup_file = match File::open(backup_path) {
        Ok(backup_file) => backup_file,
        Err(_) => return,
    };
    let mut backup_offset_byte_count: u64 = 0;
    for backed_up_range in backed_up_ranges {
        let _ = copy_backup_range_at_offset(
            &mut backup_file,
            backup_offset_byte_count,
            backed_up_range,
            target_file,
        );
        backup_offset_byte_count += backed_up_range.byte_count;
    }
    let _ = target_file.set_len(old_file_length_bytes);
    let _ = target_file.sync_all();
}

fn copy_backup_range_at_offset(
    backup_file: &mut File,
    backup_offset_byte_count: u64,
    backed_up_range: &WrittenRange,
    target_file: &mut File,
) -> io::Result<()> {
    backup_file.seek(SeekFrom::Start(backup_offset_byte_count))?;
    target_file.seek(SeekFrom::Start(backed_up_range.start_offset_byte_count))?;
    let mut remaining_byte_count = backed_up_range.byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = backup_file.read(&mut transfer_buffer[..wanted_byte_count])?;
        if read_byte_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the backup ended inside a range",
            ));
        }
        target_file.write_all(&transfer_buffer[..read_byte_count])?;
        remaining_byte_count -= read_byte_count as u64;
    }
    Ok(())
}

fn attributes_answer_for_path(path_names: &[String]) -> CallServeOutcome {
    match read_entry_attributes(path_names) {
        Ok((entry_name, attributes)) => CallServeOutcome::Answered(FileServiceAnswer::Attributes {
            entry_name,
            attributes,
        }),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

fn take_commit_permit<'gate>(
    write_context: &'gate FileServiceCommitGate,
    identity_keys: &[String],
) -> Option<CommitPermit<'gate>> {
    write_context.start_commit(identity_keys)
}

/// Serve one `CreateFile` call.
pub(crate) fn serve_create_file_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
) -> CallServeOutcome {
    if is_root_path_names(path_names) {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    }
    let Some(entry_name) = path_names.last().cloned() else {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    };
    let change_folder = match open_change_folder(&parent_path_names(path_names)) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let Some(_permit) = take_commit_permit(&write_context.commit_gate, &[]) else {
        return CallServeOutcome::StreamEnded;
    };
    match create_file_in_change_folder(&change_folder, &entry_name) {
        Ok(()) => attributes_answer_for_path(path_names),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

/// Serve one `CreateFolder` call.
pub(crate) fn serve_create_folder_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
) -> CallServeOutcome {
    if is_root_path_names(path_names) {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    }
    let Some(entry_name) = path_names.last().cloned() else {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    };
    let change_folder = match open_change_folder(&parent_path_names(path_names)) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let Some(_permit) = take_commit_permit(&write_context.commit_gate, &[]) else {
        return CallServeOutcome::StreamEnded;
    };
    match create_folder_in_change_folder(&change_folder, &entry_name) {
        Ok(()) => attributes_answer_for_path(path_names),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

#[cfg(unix)]
fn create_file_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let created_descriptor = unsafe {
        libc::openat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o666,
        )
    };
    if created_descriptor < 0 {
        return Err(map_unix_change_error(&io::Error::last_os_error()));
    }
    // SAFETY: the descriptor is a new owned descriptor.
    let created_file = unsafe { File::from_raw_fd(created_descriptor) };
    drop(created_file);
    Ok(())
}

#[cfg(windows)]
fn create_file_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Wdk::Storage::FileSystem::FILE_CREATE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES};
    let created_file = open_relative_with_disposition(
        &change_folder.folder,
        entry_name,
        false,
        FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES,
        FILE_CREATE,
    )
    .map_err(map_open_status_to_refusal)?;
    drop(created_file);
    Ok(())
}

#[cfg(unix)]
fn create_folder_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let mkdir_result = unsafe {
        libc::mkdirat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            0o777,
        )
    };
    if mkdir_result != 0 {
        return Err(map_unix_change_error(&io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(windows)]
fn create_folder_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Wdk::Storage::FileSystem::FILE_CREATE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES};
    let created_folder = open_relative_with_disposition(
        &change_folder.folder,
        entry_name,
        true,
        FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES,
        FILE_CREATE,
    )
    .map_err(map_open_status_to_refusal)?;
    drop(created_folder);
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn create_file_in_change_folder(
    _change_folder: &ChangeFolder,
    _entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no file create on this platform".to_string(),
    })
}

#[cfg(not(any(unix, windows)))]
fn create_folder_in_change_folder(
    _change_folder: &ChangeFolder,
    _entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no folder create on this platform".to_string(),
    })
}

/// Resolve the text of one created link target, and the absolute
/// names it resolves to where that resolution stands inside the root.
fn resolve_link_target_text(
    link_folder_path_names: &[String],
    link_target: &CreatedLinkTarget,
) -> Result<(String, Option<Vec<String>>), FileServiceRefusal> {
    match link_target {
        CreatedLinkTarget::Relative { target_names } => {
            if target_names.is_empty() {
                return Err(FileServiceRefusal::InvalidName);
            }
            let folder_depth = if has_drive_roots() {
                link_folder_path_names.len().saturating_sub(1)
            } else {
                link_folder_path_names.len()
            };
            let mut current_depth = folder_depth;
            for target_name in target_names {
                if target_name == ".." {
                    if current_depth == 0 {
                        return Err(FileServiceRefusal::LinkTargetNotContained);
                    }
                    current_depth -= 1;
                    continue;
                }
                validate_link_target_name(target_name)?;
                current_depth += 1;
            }
            // Rebuild the resolved absolute names for the directory check.
            let mut absolute_names: Vec<String> = Vec::new();
            if has_drive_roots() {
                if let Some(drive_name) = link_folder_path_names.first() {
                    absolute_names.push(drive_name.clone());
                }
                absolute_names.extend(link_folder_path_names.iter().skip(1).cloned());
            } else {
                absolute_names.extend(link_folder_path_names.iter().cloned());
            }
            let base_depth = absolute_names.len() - if has_drive_roots() { 1 } else { 0 };
            absolute_names
                .truncate((if has_drive_roots() { 1 } else { 0 }) + folder_depth.min(base_depth));
            for target_name in target_names {
                if target_name == ".." {
                    if absolute_names.len() > if has_drive_roots() { 1 } else { 0 } {
                        absolute_names.pop();
                    }
                    continue;
                }
                absolute_names.push(target_name.clone());
            }
            let separator = if has_drive_roots() { "\\" } else { "/" };
            Ok((target_names.join(separator), Some(absolute_names)))
        }
        CreatedLinkTarget::SessionMachinePath { path_names } => {
            validate_path_names(path_names, has_drive_roots())?;
            if has_drive_roots() {
                let drive_letter = path_names
                    .first()
                    .map(|name| name.chars().next().unwrap_or('C'))
                    .unwrap_or('C');
                let rest = &path_names[1..];
                Ok((
                    format!("{drive_letter}:\\{}", rest.join("\\")),
                    Some(path_names.clone()),
                ))
            } else {
                Ok((
                    format!("/{}", path_names.join("/")),
                    Some(path_names.clone()),
                ))
            }
        }
    }
}

fn validate_link_target_name(target_name: &str) -> Result<(), FileServiceRefusal> {
    if target_name.is_empty()
        || target_name == "."
        || target_name.contains('/')
        || target_name.contains('\\')
        || target_name.contains('\0')
    {
        return Err(FileServiceRefusal::InvalidName);
    }
    if has_drive_roots() {
        let has_forbidden = target_name
            .chars()
            .any(|character| matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*'));
        if has_forbidden || target_name.ends_with('.') || target_name.ends_with(' ') {
            return Err(FileServiceRefusal::InvalidName);
        }
    }
    Ok(())
}

/// Serve one `CreateLink` call.
pub(crate) fn serve_create_link_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    link_target: &CreatedLinkTarget,
) -> CallServeOutcome {
    if is_root_path_names(path_names) {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    }
    if let Err(refusal) = validate_path_names(path_names, has_drive_roots()) {
        return CallServeOutcome::Refused(refusal);
    }
    let Some(entry_name) = path_names.last().cloned() else {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    };
    let parent_names = parent_path_names(path_names);
    let (target_text, resolved_absolute_names) =
        match resolve_link_target_text(&parent_names, link_target) {
            Ok(resolved) => resolved,
            Err(refusal) => return CallServeOutcome::Refused(refusal),
        };
    let change_folder = match open_change_folder(&parent_names) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let Some(_permit) = take_commit_permit(&write_context.commit_gate, &[]) else {
        return CallServeOutcome::StreamEnded;
    };
    match create_link_in_change_folder(
        &change_folder,
        &entry_name,
        &target_text,
        resolved_absolute_names.as_deref(),
    ) {
        Ok(()) => attributes_answer_for_path(path_names),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

#[cfg(unix)]
fn create_link_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    target_text: &str,
    _resolved_absolute_names: Option<&[String]>,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    let target_c_string = std::ffi::CString::new(target_text.as_bytes())
        .map_err(|_| FileServiceRefusal::InvalidName)?;
    // SAFETY: the folder handle is open and both names end at a NUL.
    let symlink_result = unsafe {
        libc::symlinkat(
            target_c_string.as_ptr(),
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
        )
    };
    if symlink_result != 0 {
        return Err(map_unix_change_error(&io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(windows)]
fn create_link_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    target_text: &str,
    resolved_absolute_names: Option<&[String]>,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateSymbolicLinkW, SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE,
        SYMBOLIC_LINK_FLAG_DIRECTORY,
    };
    let folder_final_path = windows_final_path_of_file(&change_folder.folder)?;
    let folder_final_path = folder_final_path.trim_end_matches('\\');
    let link_full_path = format!("{folder_final_path}\\{entry_name}");
    let is_directory_target = match resolved_absolute_names {
        Some(absolute_names) => match resolve_entry_path(absolute_names) {
            Ok(resolved) => stat_entry(&resolved)
                .map(|entry_stat| entry_stat.entry_kind == FileEntryKind::Directory)
                .unwrap_or(false),
            Err(_) => false,
        },
        None => false,
    };
    let flags = SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE
        | if is_directory_target {
            SYMBOLIC_LINK_FLAG_DIRECTORY
        } else {
            0
        };
    let link_wide: Vec<u16> = link_full_path
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let target_wide: Vec<u16> = target_text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: each wide string ends at a NUL inside its vector.
    let create_result =
        unsafe { CreateSymbolicLinkW(link_wide.as_ptr(), target_wide.as_ptr(), flags) };
    if create_result == 0 {
        let create_error = io::Error::last_os_error();
        if create_error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) {
            return Err(FileServiceRefusal::PermissionDenied);
        }
        if create_error.raw_os_error() == Some(183) {
            return Err(FileServiceRefusal::Exists);
        }
        return Err(map_windows_open_error(create_error));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn create_link_in_change_folder(
    _change_folder: &ChangeFolder,
    _entry_name: &str,
    _target_text: &str,
    _resolved_absolute_names: Option<&[String]>,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no link create on this platform".to_string(),
    })
}

/// Serve one `Delete` call.
pub(crate) fn serve_delete_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    deleted_version: &str,
) -> CallServeOutcome {
    if is_root_path_names(path_names) {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    }
    let Some(entry_name) = path_names.last().cloned() else {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    };
    let change_folder = match open_change_folder(&parent_path_names(path_names)) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let entry_stat = match find_entry_in_change_folder(&change_folder, &entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    if entry_stat.file_version != deleted_version {
        return CallServeOutcome::Refused(FileServiceRefusal::Changed);
    }
    let Some(_permit) = take_commit_permit(
        &write_context.commit_gate,
        std::slice::from_ref(&entry_stat.identity_key),
    ) else {
        return CallServeOutcome::StreamEnded;
    };
    match delete_entry_in_change_folder(&change_folder, &entry_name, entry_stat.entry_kind) {
        Ok(()) => CallServeOutcome::Answered(FileServiceAnswer::Deleted),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

#[cfg(unix)]
fn delete_entry_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    entry_kind: FileEntryKind,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    let flags = if entry_kind == FileEntryKind::Directory {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let unlink_result = unsafe {
        libc::unlinkat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            flags,
        )
    };
    if unlink_result != 0 {
        let unlink_error = io::Error::last_os_error();
        if matches!(
            unlink_error.raw_os_error(),
            Some(libc::ENOTEMPTY | libc::EEXIST)
        ) {
            return Err(FileServiceRefusal::NotEmpty);
        }
        return Err(map_unix_change_error(&unlink_error));
    }
    Ok(())
}

#[cfg(windows)]
fn delete_entry_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    _entry_kind: FileEntryKind,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_READ_ATTRIBUTES};
    let opened_file = open_relative_to_folder(
        &change_folder.folder,
        entry_name,
        false,
        DELETE | FILE_READ_ATTRIBUTES,
    )?;
    if let Err(refusal) = set_posix_delete_on_opened_file(&opened_file) {
        if matches!(refusal, FileServiceRefusal::IoError { .. }) {
            let raw_error = io::Error::last_os_error().raw_os_error();
            if raw_error == Some(145) {
                return Err(FileServiceRefusal::NotEmpty);
            }
        }
        return Err(refusal);
    }
    drop(opened_file);
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn delete_entry_in_change_folder(
    _change_folder: &ChangeFolder,
    _entry_name: &str,
    _entry_kind: FileEntryKind,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no delete on this platform".to_string(),
    })
}

/// Serve one `Rename` call.
pub(crate) fn serve_rename_call(
    write_context: &FileServiceWriteContext,
    from_path_names: &[String],
    to_path_names: &[String],
    replaced_version: Option<&str>,
) -> CallServeOutcome {
    if is_root_path_names(from_path_names) || is_root_path_names(to_path_names) {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    }
    let Some(from_entry_name) = from_path_names.last().cloned() else {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    };
    let Some(to_entry_name) = to_path_names.last().cloned() else {
        return CallServeOutcome::Refused(FileServiceRefusal::InvalidName);
    };
    let source_folder = match open_change_folder(&parent_path_names(from_path_names)) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let destination_folder = match open_change_folder(&parent_path_names(to_path_names)) {
        Ok(change_folder) => change_folder,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let source_stat = match find_entry_in_change_folder(&source_folder, &from_entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let destination_stat = find_entry_in_change_folder(&destination_folder, &to_entry_name).ok();
    let mut permit_identity_keys = vec![source_stat.identity_key.clone()];
    if let Some(expected_replaced_version) = replaced_version {
        let Some(destination_stat) = &destination_stat else {
            return CallServeOutcome::Refused(FileServiceRefusal::NotFound);
        };
        if destination_stat.file_version != expected_replaced_version {
            return CallServeOutcome::Refused(FileServiceRefusal::Changed);
        }
        permit_identity_keys.push(destination_stat.identity_key.clone());
    }
    let Some(_permit) = take_commit_permit(&write_context.commit_gate, &permit_identity_keys)
    else {
        return CallServeOutcome::StreamEnded;
    };
    match rename_entry(
        &source_folder,
        &from_entry_name,
        &destination_folder,
        &to_entry_name,
        replaced_version.is_some(),
        destination_stat.as_ref(),
        &source_stat.identity_key,
    ) {
        Ok(()) => attributes_answer_for_path(to_path_names),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

#[cfg(unix)]
fn rename_entry(
    source_folder: &ChangeFolder,
    from_entry_name: &str,
    destination_folder: &ChangeFolder,
    to_entry_name: &str,
    allow_replace: bool,
    destination_stat: Option<&EntryStat>,
    source_identity_key: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let from_c_string =
        c_string_for_entry_name(from_entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    let to_c_string =
        c_string_for_entry_name(to_entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    if allow_replace {
        // SAFETY: both folder handles are open and both names end at a NUL.
        let rename_result = unsafe {
            libc::renameat(
                source_folder.folder.as_raw_fd(),
                from_c_string.as_ptr(),
                destination_folder.folder.as_raw_fd(),
                to_c_string.as_ptr(),
            )
        };
        if rename_result != 0 {
            return Err(map_unix_change_error(&io::Error::last_os_error()));
        }
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    // SAFETY: both folder handles are open and both names end at a NUL.
    let rename_result = unsafe {
        libc::renameat2(
            source_folder.folder.as_raw_fd(),
            from_c_string.as_ptr(),
            destination_folder.folder.as_raw_fd(),
            to_c_string.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: both folder handles are open and both names end at a NUL.
    let rename_result = unsafe {
        libc::renameatx_np(
            source_folder.folder.as_raw_fd(),
            from_c_string.as_ptr(),
            destination_folder.folder.as_raw_fd(),
            to_c_string.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let rename_result = {
        // SAFETY: both folder handles are open and both names end at a NUL.
        unsafe {
            libc::renameat(
                source_folder.folder.as_raw_fd(),
                from_c_string.as_ptr(),
                destination_folder.folder.as_raw_fd(),
                to_c_string.as_ptr(),
            )
        }
    };
    if rename_result == 0 {
        return Ok(());
    }
    let rename_error = io::Error::last_os_error();
    if matches!(rename_error.raw_os_error(), Some(libc::EEXIST)) {
        let is_case_only_rename = destination_stat
            .map(|stat| stat.identity_key == source_identity_key)
            .unwrap_or(false);
        if is_case_only_rename {
            // SAFETY: both folder handles are open and both names end at a NUL.
            let plain_result = unsafe {
                libc::renameat(
                    source_folder.folder.as_raw_fd(),
                    from_c_string.as_ptr(),
                    destination_folder.folder.as_raw_fd(),
                    to_c_string.as_ptr(),
                )
            };
            if plain_result == 0 {
                return Ok(());
            }
            return Err(map_unix_change_error(&io::Error::last_os_error()));
        }
        return Err(FileServiceRefusal::Exists);
    }
    Err(map_unix_change_error(&rename_error))
}

#[cfg(windows)]
fn rename_entry(
    source_folder: &ChangeFolder,
    from_entry_name: &str,
    destination_folder: &ChangeFolder,
    to_entry_name: &str,
    allow_replace: bool,
    destination_stat: Option<&EntryStat>,
    source_identity_key: &str,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
    let source_file = open_relative_to_folder(
        &source_folder.folder,
        from_entry_name,
        false,
        FILE_READ_ATTRIBUTES | windows_sys::Win32::Storage::FileSystem::DELETE,
    )?;
    let rename_status = windows_rename_relative(
        &destination_folder.folder,
        &source_file,
        to_entry_name,
        allow_replace,
    );
    match rename_status {
        Ok(()) => Ok(()),
        Err(status) => {
            let refusal = map_open_status_to_refusal(status);
            if refusal == FileServiceRefusal::Exists && !allow_replace {
                let is_case_only_rename = destination_stat
                    .map(|stat| stat.identity_key == source_identity_key)
                    .unwrap_or(false);
                if is_case_only_rename {
                    match windows_rename_relative(
                        &destination_folder.folder,
                        &source_file,
                        to_entry_name,
                        true,
                    ) {
                        Ok(()) => return Ok(()),
                        Err(retry_status) => return Err(map_open_status_to_refusal(retry_status)),
                    }
                }
            }
            Err(refusal)
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn rename_entry(
    _source_folder: &ChangeFolder,
    _from_entry_name: &str,
    _destination_folder: &ChangeFolder,
    _to_entry_name: &str,
    _allow_replace: bool,
    _destination_stat: Option<&EntryStat>,
    _source_identity_key: &str,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no rename on this platform".to_string(),
    })
}
