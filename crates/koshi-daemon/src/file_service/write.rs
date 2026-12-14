//! File service writes and name changes: the commit gate, change
//! folders, and the serving of `WriteSessionFile`, `CreateFile`,
//! `CreateFolder`, `CreateLink`, `Delete` and `Rename`.
//!
//! Every change call checks its whole path with
//! [`validate_path_names`] before any lookup, opens the parent folder
//! without following a link, and names the entry by its stored name.
//! A call that changes an existing entry looks at it, takes a commit
//! permit on its identity, and looks again: an entry with another
//! identity or another version answers [`FileServiceRefusal::Changed`].

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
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
    /// The carried answer goes to the viewer.
    Answered(FileServiceAnswer),
    /// The carried refusal goes to the viewer.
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

/// One held folder for change operations.
pub(crate) struct ChangeFolder {
    pub(crate) folder: File,
}

/// The entry one change call names: its held parent folder and its
/// stored name.
pub(crate) struct ChangeTarget {
    pub(crate) change_folder: ChangeFolder,
    pub(crate) entry_name: String,
}

/// Check every name of `path_names`, then open its parent folder.
///
/// # Errors
/// [`FileServiceRefusal::InvalidName`] for an invalid name or a root,
/// and every refusal of [`open_change_folder`].
pub(crate) fn resolve_change_target(
    path_names: &[String],
) -> Result<ChangeTarget, FileServiceRefusal> {
    validate_path_names(path_names, has_drive_roots())?;
    if is_root_path_names(path_names) {
        return Err(FileServiceRefusal::InvalidName);
    }
    let Some(entry_name) = path_names.last() else {
        return Err(FileServiceRefusal::InvalidName);
    };
    Ok(ChangeTarget {
        change_folder: open_change_folder(&parent_path_names(path_names))?,
        entry_name: entry_name.clone(),
    })
}

/// Open the folder at `folder_path_names` for change operations with
/// search access, following no link at any level, the folder itself
/// included.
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
    let folder =
        open_child_folder_unix(&resolved.parent_folder, &entry_name, FOLDER_SEARCH_ACCESS)?;
    #[cfg(windows)]
    let folder = open_child_folder_windows(
        &resolved.parent_folder,
        &entry_name,
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
    )?;
    #[cfg(not(any(unix, windows)))]
    let folder = {
        let _ = (&resolved, &entry_name);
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
        folder: open_root_folder(FOLDER_SEARCH_ACCESS)?,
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

/// Look at the entry `entry_name` again. Answers its stat when it
/// still holds `identity_key` and, when `expected_version` is given,
/// that version.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] for a missing entry, another
/// identity or another version, and every other refusal of
/// [`find_entry_in_change_folder`].
pub(crate) fn verify_entry_unchanged(
    change_folder: &ChangeFolder,
    entry_name: &str,
    identity_key: &str,
    expected_version: Option<&str>,
) -> Result<EntryStat, FileServiceRefusal> {
    let entry_stat = match find_entry_in_change_folder(change_folder, entry_name) {
        Ok(entry_stat) => entry_stat,
        Err(FileServiceRefusal::NotFound) => return Err(FileServiceRefusal::Changed),
        Err(refusal) => return Err(refusal),
    };
    if entry_stat.identity_key != identity_key {
        return Err(FileServiceRefusal::Changed);
    }
    if let Some(expected_version) = expected_version {
        if entry_stat.file_version != expected_version {
            return Err(FileServiceRefusal::Changed);
        }
    }
    Ok(entry_stat)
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
        Some(libc::ENOTDIR) => FileServiceRefusal::NotFolder,
        Some(libc::ENOENT) => FileServiceRefusal::NotFound,
        _ => FileServiceRefusal::IoError {
            error_detail: change_error.to_string(),
        },
    }
}

/// Map one write failure to its refusal.
pub(crate) fn map_write_io_error(write_error: &io::Error) -> FileServiceRefusal {
    #[cfg(unix)]
    let not_writable_reason = match write_error.raw_os_error() {
        Some(libc::ENOSPC | libc::EDQUOT) => Some(NotWritableReason::NoSpace),
        Some(libc::EROFS) => Some(NotWritableReason::ReadOnlyFileSystem),
        Some(libc::ETXTBSY) => Some(NotWritableReason::HeldOpenByAnotherProgram),
        Some(libc::EACCES | libc::EPERM) => Some(NotWritableReason::NoWriteAccess),
        _ => None,
    };
    #[cfg(windows)]
    let not_writable_reason = match write_error.raw_os_error() {
        Some(112) => Some(NotWritableReason::NoSpace),
        Some(5) => Some(NotWritableReason::NoWriteAccess),
        Some(32 | 33) => Some(NotWritableReason::HeldOpenByAnotherProgram),
        _ => None,
    };
    #[cfg(not(any(unix, windows)))]
    let not_writable_reason: Option<NotWritableReason> = None;
    match not_writable_reason {
        Some(reason) => FileServiceRefusal::NotWritable { reason },
        None => map_io_error_to_refusal(io::Error::from(write_error.kind())),
    }
}

/// Copy `byte_count` bytes from `source_file` at
/// `source_start_byte_count` to `output_file` at
/// `output_start_byte_count`.
///
/// # Errors
/// The first seek, read or write failure, and
/// [`io::ErrorKind::UnexpectedEof`] when the source ends first.
pub(crate) fn copy_file_bytes(
    source_file: &mut File,
    source_start_byte_count: u64,
    byte_count: u64,
    output_file: &mut File,
    output_start_byte_count: u64,
) -> io::Result<()> {
    source_file.seek(SeekFrom::Start(source_start_byte_count))?;
    output_file.seek(SeekFrom::Start(output_start_byte_count))?;
    let mut remaining_byte_count = byte_count;
    let mut transfer_buffer = vec![0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count = transfer_buffer
            .len()
            .min(usize::try_from(remaining_byte_count).unwrap_or(usize::MAX));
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

/// Fill `output_file` with the new file: staging range bytes at their
/// offsets, the old file's bytes in the gaps, zero bytes past the old
/// length, then set its length to `file_length_bytes`.
fn write_filled_content(
    old_file: &mut File,
    old_file_length_bytes: u64,
    staging_file: &mut File,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
    output_file: &mut File,
) -> io::Result<()> {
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
        copy_file_bytes(
            staging_file,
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

/// Write the bytes from `gap_start_byte_count` to `gap_end_byte_count`:
/// the old file's bytes below its length, and zero bytes past it.
fn fill_gap_bytes(
    old_file: &mut File,
    old_file_length_bytes: u64,
    output_file: &mut File,
    gap_start_byte_count: u64,
    gap_end_byte_count: u64,
) -> io::Result<()> {
    let copied_old_end_byte_count = gap_end_byte_count.min(old_file_length_bytes);
    if copied_old_end_byte_count > gap_start_byte_count {
        copy_file_bytes(
            old_file,
            gap_start_byte_count,
            copied_old_end_byte_count - gap_start_byte_count,
            output_file,
            gap_start_byte_count,
        )?;
    }
    let zero_start_byte_count = gap_start_byte_count.max(old_file_length_bytes);
    if gap_end_byte_count <= zero_start_byte_count {
        return Ok(());
    }
    output_file.seek(SeekFrom::Start(zero_start_byte_count))?;
    let zero_bytes = vec![0u8; 64 * 1024];
    let mut remaining_byte_count = gap_end_byte_count - zero_start_byte_count;
    while remaining_byte_count > 0 {
        let chunk_byte_count = zero_bytes
            .len()
            .min(usize::try_from(remaining_byte_count).unwrap_or(usize::MAX));
        output_file.write_all(&zero_bytes[..chunk_byte_count])?;
        remaining_byte_count -= chunk_byte_count as u64;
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
    let mut transfer_buffer = vec![0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count = transfer_buffer
            .len()
            .min(usize::try_from(remaining_byte_count).unwrap_or(usize::MAX));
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

fn refused_write(refusal: FileServiceRefusal) -> WriteCallOutcome {
    WriteCallOutcome {
        outcome: CallServeOutcome::Refused(refusal),
        backup_path_to_delete_after_answer: None,
    }
}

fn saved_write(new_version: String, backup_path: Option<PathBuf>) -> WriteCallOutcome {
    WriteCallOutcome {
        outcome: CallServeOutcome::Answered(FileServiceAnswer::Saved { new_version }),
        backup_path_to_delete_after_answer: backup_path,
    }
}

/// Serve one `WriteSessionFile` call. The old file stays whole on every
/// refusal and on every stream end. The staging file is deleted before
/// the call returns.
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
        Err(refusal) => return refused_write(refusal),
    };
    let Some(write_journal) = &write_context.write_journal else {
        return refused_write(FileServiceRefusal::IoError {
            error_detail: "the write journal folder is not available".to_string(),
        });
    };
    let change_target = match resolve_change_target(path_names) {
        Ok(change_target) => change_target,
        Err(refusal) => return refused_write(refusal),
    };
    let entry_stat = match find_entry_in_change_folder(
        &change_target.change_folder,
        &change_target.entry_name,
    ) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return refused_write(refusal),
    };
    if entry_stat.entry_kind != FileEntryKind::RegularFile {
        return refused_write(FileServiceRefusal::NotRegularFile);
    }
    if entry_stat.file_version != base_version {
        return refused_write(FileServiceRefusal::Changed);
    }
    let (opened_file, _opened_metadata) = match open_verified_regular_file_at(
        &change_target.change_folder.folder,
        &change_target.entry_name,
        &entry_stat.identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok(opened) => opened,
        Err(refusal) => return refused_write(refusal),
    };
    let write_id = match write_journal.create_write_id() {
        Ok(write_id) => write_id,
        Err(id_error) => {
            return refused_write(FileServiceRefusal::IoError {
                error_detail: id_error.to_string(),
            })
        }
    };
    let staging_path = write_journal.resolve_staging_path(&write_id);
    let staged_write = StagedWrite {
        write_id,
        staging_path,
        written_ranges,
        old_file_length_bytes: entry_stat.file_length_bytes,
        file_length_bytes,
    };
    let write_outcome = receive_and_commit_staged_write(
        write_context,
        write_journal,
        &change_target,
        path_names,
        &entry_stat.identity_key,
        base_version,
        &staged_write,
        total_byte_count,
        opened_file,
        stream_socket,
    );
    let _ = std::fs::remove_file(&staged_write.staging_path);
    write_outcome
}

/// The staged bytes of one write and the shape of the new file.
struct StagedWrite<'call> {
    write_id: String,
    staging_path: PathBuf,
    written_ranges: &'call [WrittenRange],
    old_file_length_bytes: u64,
    file_length_bytes: u64,
}

/// Receive the range bytes into the staging file, take the commit
/// permit, look at the target again, and commit by replace or in
/// place.
#[allow(clippy::too_many_arguments)]
fn receive_and_commit_staged_write(
    write_context: &FileServiceWriteContext,
    write_journal: &WriteJournal,
    change_target: &ChangeTarget,
    path_names: &[String],
    identity_key: &str,
    base_version: &str,
    staged_write: &StagedWrite<'_>,
    total_byte_count: u64,
    mut opened_file: File,
    stream_socket: &mut StreamSocket,
) -> WriteCallOutcome {
    let mut staging_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_write.staging_path)
    {
        Ok(staging_file) => staging_file,
        Err(create_error) => return refused_write(map_write_io_error(&create_error)),
    };
    match receive_range_bytes(stream_socket, &mut staging_file, total_byte_count) {
        ReceiveOutcome::Complete => {}
        ReceiveOutcome::StreamEnded => {
            return WriteCallOutcome {
                outcome: CallServeOutcome::StreamEnded,
                backup_path_to_delete_after_answer: None,
            }
        }
        ReceiveOutcome::Failed(receive_error) => {
            return refused_write(map_write_io_error(&receive_error))
        }
    }
    drop(staging_file);
    let Some(_commit_permit) = write_context
        .commit_gate
        .start_commit(&[identity_key.to_string()])
    else {
        return WriteCallOutcome {
            outcome: CallServeOutcome::StreamEnded,
            backup_path_to_delete_after_answer: None,
        };
    };
    if let Err(refusal) = verify_entry_unchanged(
        &change_target.change_folder,
        &change_target.entry_name,
        identity_key,
        Some(base_version),
    ) {
        return refused_write(refusal);
    }
    let link_count = match count_file_links(&opened_file) {
        Ok(link_count) => link_count,
        Err(refusal) => return refused_write(refusal),
    };
    if link_count == 1 {
        match try_replace_commit(
            write_journal,
            change_target,
            path_names,
            identity_key,
            base_version,
            staged_write,
            opened_file,
        ) {
            ReplaceOutcome::Replaced(new_version) => return saved_write(new_version, None),
            ReplaceOutcome::Refused(refusal) => return refused_write(refusal),
            ReplaceOutcome::FallBackToInPlace(reopened_file) => opened_file = reopened_file,
        }
    }
    match commit_in_place(
        write_journal,
        path_names,
        identity_key,
        staged_write,
        &mut opened_file,
    ) {
        Ok((new_version, backup_path)) => saved_write(new_version, Some(backup_path)),
        Err(refusal) => refused_write(refusal),
    }
}

enum ReplaceOutcome {
    /// The new file stands at the name. Carries its version.
    Replaced(String),
    /// The write ends with the carried refusal. The old file stands.
    Refused(FileServiceRefusal),
    /// The caller writes in place on the carried handle. On Windows
    /// the carried handle is a fresh no-follow open of the target.
    FallBackToInPlace(File),
}

/// The number of names the open file holds.
///
/// # Errors
/// The mapped refusal of a failed stat.
#[cfg(unix)]
fn count_file_links(opened_file: &File) -> Result<u64, FileServiceRefusal> {
    use std::os::unix::fs::MetadataExt;
    let metadata = opened_file.metadata().map_err(map_io_error_to_refusal)?;
    Ok(metadata.nlink())
}

/// The number of names the open file holds.
///
/// # Errors
/// The mapped refusal of a failed stat.
#[cfg(windows)]
fn count_file_links(opened_file: &File) -> Result<u64, FileServiceRefusal> {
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
    if is_read == 0 {
        return Err(map_io_error_to_refusal(io::Error::last_os_error()));
    }
    Ok(u64::from(standard_info.NumberOfLinks))
}

/// The number of names the open file holds.
///
/// # Errors
/// [`FileServiceRefusal::IoError`] on this platform.
#[cfg(not(any(unix, windows)))]
fn count_file_links(_opened_file: &File) -> Result<u64, FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no link count on this platform".to_string(),
    })
}

/// Remove the temporary entry of an abandoned replace. The journal
/// record goes only once the temporary entry is gone, so that the next
/// router start removes a temporary entry this call could not.
fn abandon_temporary_entry(
    write_journal: &WriteJournal,
    write_id: &str,
    change_folder: &ChangeFolder,
    temporary_entry_name: &str,
) {
    if remove_entry_in_change_folder(change_folder, temporary_entry_name).is_ok() {
        let _ = write_journal.delete_write_record(write_id);
    }
}

/// Open the change folder again with read access, for a folder sync.
/// `None` when the folder cannot be opened for reading.
#[cfg(unix)]
fn open_folder_for_sync(change_folder: &ChangeFolder) -> Option<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: the folder handle is open and the name is a NUL-ended
    // literal.
    let folder_descriptor = unsafe {
        libc::openat(
            change_folder.folder.as_raw_fd(),
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if folder_descriptor < 0 {
        return None;
    }
    // SAFETY: the descriptor is a new owned descriptor.
    Some(unsafe { File::from_raw_fd(folder_descriptor) })
}

/// Commit one write by writing the whole new file under a temporary
/// name beside the target and renaming it over the target.
///
/// The temporary entry is `.<name>.koshi-save-<write id>`, mode 0600
/// at creation, then the target's mode, group and extended attributes.
/// The commit writes the journal record first, syncs the new file,
/// looks at the target again, renames, then syncs the folder.
///
/// Falls back to in place when the folder cannot be opened for a sync,
/// the record or the temporary entry cannot be made, the owner differs,
/// or the metadata copy, the content copy or the rename fails.
#[cfg(unix)]
fn try_replace_commit(
    write_journal: &WriteJournal,
    change_target: &ChangeTarget,
    path_names: &[String],
    identity_key: &str,
    base_version: &str,
    staged_write: &StagedWrite<'_>,
    mut opened_file: File,
) -> ReplaceOutcome {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;
    let change_folder = &change_target.change_folder;
    let entry_name = change_target.entry_name.as_str();
    let write_id = staged_write.write_id.as_str();
    let Some(folder_sync_file) = open_folder_for_sync(change_folder) else {
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    };
    let temporary_entry_name = format!(".{entry_name}.koshi-save-{write_id}");
    let (Some(temporary_c_string), Some(entry_c_string)) = (
        c_string_for_entry_name(&temporary_entry_name),
        c_string_for_entry_name(entry_name),
    ) else {
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    };
    let record_step = JournaledWriteStep::Replacing {
        target_path_names: path_names.to_vec(),
        temporary_entry_name: temporary_entry_name.clone(),
        replaced_backup_entry_name: None,
    };
    if write_journal
        .record_write_step(write_id, &record_step)
        .is_err()
    {
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    // SAFETY: the folder handle is open, the name bytes end at the
    // string NUL, and the mode argument applies to the creation.
    let temporary_descriptor = unsafe {
        libc::openat(
            change_folder.folder.as_raw_fd(),
            temporary_c_string.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if temporary_descriptor < 0 {
        let create_error = io::Error::last_os_error();
        let _ = write_journal.delete_write_record(write_id);
        if create_error.raw_os_error() == Some(libc::EROFS) {
            return ReplaceOutcome::Refused(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::ReadOnlyFileSystem,
            });
        }
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    // SAFETY: the descriptor is a new owned descriptor.
    let mut temporary_file = unsafe { File::from_raw_fd(temporary_descriptor) };
    let build_result = (|| -> io::Result<bool> {
        let target_metadata = opened_file.metadata()?;
        if temporary_file.metadata()?.uid() != target_metadata.uid() {
            return Ok(false);
        }
        copy_target_metadata_unix(&opened_file, &mut temporary_file, &target_metadata)?;
        let mut staging_file = File::open(&staged_write.staging_path)?;
        write_filled_content(
            &mut opened_file,
            staged_write.old_file_length_bytes,
            &mut staging_file,
            staged_write.written_ranges,
            staged_write.file_length_bytes,
            &mut temporary_file,
        )?;
        temporary_file.sync_all()?;
        Ok(true)
    })();
    if !matches!(build_result, Ok(true)) {
        abandon_temporary_entry(
            write_journal,
            write_id,
            change_folder,
            &temporary_entry_name,
        );
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    if let Err(refusal) =
        verify_entry_unchanged(change_folder, entry_name, identity_key, Some(base_version))
    {
        abandon_temporary_entry(
            write_journal,
            write_id,
            change_folder,
            &temporary_entry_name,
        );
        return ReplaceOutcome::Refused(refusal);
    }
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
        abandon_temporary_entry(
            write_journal,
            write_id,
            change_folder,
            &temporary_entry_name,
        );
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    if let Err(sync_error) = folder_sync_file.sync_all() {
        tracing::warn!(%sync_error, "the folder of a replaced file did not sync");
    }
    let _ = write_journal.delete_write_record(write_id);
    match file_version_of_opened_file(&temporary_file) {
        Ok(new_version) => ReplaceOutcome::Replaced(new_version),
        Err(refusal) => ReplaceOutcome::Refused(refusal),
    }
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
    // SAFETY: the target handle is open. A null buffer of size 0 asks
    // for the size of the name list only.
    let target_list_size =
        unsafe { libc::flistxattr(target_file.as_raw_fd(), std::ptr::null_mut(), 0) };
    if target_list_size > 0 {
        let mut name_bytes = vec![0u8; target_list_size as usize];
        // SAFETY: the target handle is open and the buffer is writable
        // storage of the given size.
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
            // SAFETY: the target handle is open, the name ends at a NUL,
            // and a null buffer of size 0 asks for the value size only.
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
            // SAFETY: the target handle is open, the name ends at a NUL,
            // and the buffer is writable storage of the given size.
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

/// Remove one non-folder entry by name from a change folder.
///
/// # Errors
/// The refusal of the failed removal.
pub(crate) fn remove_entry_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
) -> Result<(), FileServiceRefusal> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let entry_c_string =
            c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
        // SAFETY: the folder handle is open and the name ends at a NUL.
        let unlink_result =
            unsafe { libc::unlinkat(change_folder.folder.as_raw_fd(), entry_c_string.as_ptr(), 0) };
        if unlink_result != 0 {
            return Err(map_unix_change_error(&io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        windows_delete_entry(&change_folder.folder, entry_name)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (change_folder, entry_name);
        Err(FileServiceRefusal::IoError {
            error_detail: "no entry removal on this platform".to_string(),
        })
    }
}

/// Delete one entry by name with POSIX semantics: the name goes at
/// once, even while another handle holds the entry open.
#[cfg(windows)]
fn windows_delete_entry(parent_folder: &File, entry_name: &str) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_READ_ATTRIBUTES};
    let opened_file = open_relative_to_folder(
        parent_folder,
        entry_name,
        false,
        DELETE | FILE_READ_ATTRIBUTES,
    )?;
    mark_opened_file_for_delete(&opened_file)
        .map_err(|delete_error| map_windows_delete_error(&delete_error))
}

/// Map one failed Windows delete to its refusal. Error 145
/// (`ERROR_DIR_NOT_EMPTY`) answers `NotEmpty`.
#[cfg(windows)]
fn map_windows_delete_error(delete_error: &io::Error) -> FileServiceRefusal {
    match delete_error.raw_os_error() {
        Some(145) => FileServiceRefusal::NotEmpty,
        Some(5) => FileServiceRefusal::PermissionDenied,
        Some(32 | 33) => FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram,
        },
        _ => FileServiceRefusal::IoError {
            error_detail: delete_error.to_string(),
        },
    }
}

/// Mark the entry an open handle holds for delete. The mark is a POSIX
/// delete through `FileDispositionInfoEx`: the name goes at once. If the
/// file system holds no `FileDispositionInfoEx`, such as FAT32 and
/// exFAT, the mark is a plain delete through `FileDispositionInfo`: the
/// name goes when the last handle on the entry closes.
///
/// # Errors
/// The operating system error of `SetFileInformationByHandle`.
#[cfg(windows)]
fn mark_opened_file_for_delete(opened_file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX,
    };
    let posix_disposition_info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // SAFETY: the handle is open and the info block has the given size.
    let posix_set_result = unsafe {
        SetFileInformationByHandle(
            opened_file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const posix_disposition_info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if posix_set_result != 0 {
        return Ok(());
    }
    let posix_error = io::Error::last_os_error();
    if !is_information_class_unsupported(&posix_error) {
        return Err(posix_error);
    }
    let plain_disposition_info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: the handle is open and the info block has the given size.
    let plain_set_result = unsafe {
        SetFileInformationByHandle(
            opened_file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const plain_disposition_info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if plain_set_result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Rename the entry `source_file` holds to `destination_name` inside
/// `destination_folder` through `FileRenameInformationEx` with POSIX
/// semantics. If the file system holds no such rename, such as FAT32
/// and exFAT, `FileRenameInformation` runs. `replace_if_exists`
/// replaces a standing destination.
///
/// # Errors
/// The NTSTATUS of the failed rename.
#[cfg(windows)]
fn windows_rename_relative(
    destination_folder: &File,
    source_file: &File,
    destination_name: &str,
    replace_if_exists: bool,
) -> Result<(), i32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileRenameInformation, FileRenameInformationEx, NtSetInformationFile,
        FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
    };
    use windows_sys::Win32::Foundation::{
        STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_INFO_CLASS, STATUS_INVALID_PARAMETER,
        STATUS_NOT_SUPPORTED,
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
    let posix_flags: u32 = FILE_RENAME_POSIX_SEMANTICS
        | if replace_if_exists {
            FILE_RENAME_REPLACE_IF_EXISTS
        } else {
            0
        };
    information_bytes[0..4].copy_from_slice(&posix_flags.to_ne_bytes());
    let mut io_status_block = IO_STATUS_BLOCK::default();
    // SAFETY: the source handle is open, and the info block holds the header and the name.
    let posix_status = unsafe {
        NtSetInformationFile(
            source_file.as_raw_handle(),
            &raw mut io_status_block,
            information_words.as_ptr().cast(),
            (information_words.len() * 8) as u32,
            FileRenameInformationEx,
        )
    };
    if posix_status >= 0 {
        return Ok(());
    }
    if !matches!(
        posix_status,
        STATUS_INVALID_PARAMETER
            | STATUS_NOT_SUPPORTED
            | STATUS_INVALID_INFO_CLASS
            | STATUS_INVALID_DEVICE_REQUEST
    ) {
        return Err(posix_status);
    }
    information_bytes[0..4].copy_from_slice(&u32::from(replace_if_exists).to_ne_bytes());
    // SAFETY: the source handle is open, and the info block holds the header and the name.
    let plain_status = unsafe {
        NtSetInformationFile(
            source_file.as_raw_handle(),
            &raw mut io_status_block,
            information_words.as_ptr().cast(),
            (information_words.len() * 8) as u32,
            FileRenameInformation,
        )
    };
    if plain_status < 0 {
        return Err(plain_status);
    }
    Ok(())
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

/// Rename `from_name` to `to_name` inside one folder, with no replace.
///
/// # Errors
/// The NTSTATUS of the failed open or rename.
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

#[cfg(windows)]
fn reopen_target_for_in_place(change_target: &ChangeTarget, identity_key: &str) -> ReplaceOutcome {
    match open_verified_regular_file_at(
        &change_target.change_folder.folder,
        &change_target.entry_name,
        identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok((reopened_file, _metadata)) => ReplaceOutcome::FallBackToInPlace(reopened_file),
        Err(refusal) => ReplaceOutcome::Refused(refusal),
    }
}

/// Commit one write by writing the whole new file under a temporary
/// name beside the target and swapping it in with `ReplaceFileW`,
/// which keeps the target's identity, attributes and named streams and
/// moves the old file to `.<name>.koshi-replaced-<write id>`.
///
/// Falls back to in place when the record or the temporary entry
/// cannot be made, the owner differs, the content copy fails, or
/// `ReplaceFileW` answers a sharing or access error.
#[cfg(windows)]
fn try_replace_commit(
    write_journal: &WriteJournal,
    change_target: &ChangeTarget,
    path_names: &[String],
    identity_key: &str,
    base_version: &str,
    staged_write: &StagedWrite<'_>,
    mut opened_file: File,
) -> ReplaceOutcome {
    use windows_sys::Wdk::Storage::FileSystem::FILE_CREATE;
    use windows_sys::Win32::Storage::FileSystem::{
        ReplaceFileW, DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, READ_CONTROL,
    };
    let change_folder = &change_target.change_folder;
    let entry_name = change_target.entry_name.as_str();
    let write_id = staged_write.write_id.as_str();
    let temporary_entry_name = format!(".{entry_name}.koshi-save-{write_id}");
    let backup_entry_name = format!(".{entry_name}.koshi-replaced-{write_id}");
    let record_step = JournaledWriteStep::Replacing {
        target_path_names: path_names.to_vec(),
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
    let build_result = (|| -> io::Result<bool> {
        if !windows_owner_sids_equal(&opened_file, &temporary_file) {
            return Ok(false);
        }
        let mut staging_file = File::open(&staged_write.staging_path)?;
        write_filled_content(
            &mut opened_file,
            staged_write.old_file_length_bytes,
            &mut staging_file,
            staged_write.written_ranges,
            staged_write.file_length_bytes,
            &mut temporary_file,
        )?;
        temporary_file.sync_all()?;
        Ok(true)
    })();
    drop(temporary_file);
    if !matches!(build_result, Ok(true)) {
        abandon_temporary_entry(
            write_journal,
            write_id,
            change_folder,
            &temporary_entry_name,
        );
        return ReplaceOutcome::FallBackToInPlace(opened_file);
    }
    drop(opened_file);
    if let Err(refusal) =
        verify_entry_unchanged(change_folder, entry_name, identity_key, Some(base_version))
    {
        abandon_temporary_entry(
            write_journal,
            write_id,
            change_folder,
            &temporary_entry_name,
        );
        return ReplaceOutcome::Refused(refusal);
    }
    let folder_final_path = match windows_final_path_of_file(&change_folder.folder) {
        Ok(final_path) => final_path.trim_end_matches('\\').to_string(),
        Err(_) => {
            abandon_temporary_entry(
                write_journal,
                write_id,
                change_folder,
                &temporary_entry_name,
            );
            return reopen_target_for_in_place(change_target, identity_key);
        }
    };
    let wide_path = |entry_name: &str| -> Vec<u16> {
        format!("{folder_final_path}\\{entry_name}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    };
    let target_wide = wide_path(entry_name);
    let temporary_wide = wide_path(&temporary_entry_name);
    let backup_wide = wide_path(&backup_entry_name);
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
        if windows_delete_entry(&change_folder.folder, &backup_entry_name).is_ok() {
            let _ = write_journal.delete_write_record(write_id);
        }
        return match find_entry_in_change_folder(change_folder, entry_name) {
            Ok(entry_stat) => ReplaceOutcome::Replaced(entry_stat.file_version),
            Err(refusal) => ReplaceOutcome::Refused(refusal),
        };
    }
    let replace_error = io::Error::last_os_error();
    match replace_error.raw_os_error() {
        // A sharing violation (32), access denied (5), or the replaced
        // file not deletable (1175): both names stand as before.
        Some(5 | 32 | 1175) => {
            abandon_temporary_entry(
                write_journal,
                write_id,
                change_folder,
                &temporary_entry_name,
            );
            reopen_target_for_in_place(change_target, identity_key)
        }
        // The old file stands under the backup name and the target name
        // is free (1177): the backup goes back to the target name.
        Some(1177) => {
            let _ = windows_delete_entry(&change_folder.folder, &temporary_entry_name);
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
            abandon_temporary_entry(
                write_journal,
                write_id,
                change_folder,
                &temporary_entry_name,
            );
            ReplaceOutcome::Refused(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            })
        }
        _ => {
            abandon_temporary_entry(
                write_journal,
                write_id,
                change_folder,
                &temporary_entry_name,
            );
            ReplaceOutcome::Refused(FileServiceRefusal::IoError {
                error_detail: replace_error.to_string(),
            })
        }
    }
}

/// Every platform but Unix and Windows writes in place.
#[cfg(not(any(unix, windows)))]
fn try_replace_commit(
    _write_journal: &WriteJournal,
    _change_target: &ChangeTarget,
    _path_names: &[String],
    _identity_key: &str,
    _base_version: &str,
    _staged_write: &StagedWrite<'_>,
    opened_file: File,
) -> ReplaceOutcome {
    ReplaceOutcome::FallBackToInPlace(opened_file)
}

/// The free bytes of the volume that holds `target_file`, or `None`
/// when the volume cannot be asked.
fn find_free_bytes_of_file_volume(target_file: &File) -> Option<u64> {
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
        (volume_stats.f_bavail as u64).checked_mul(volume_stats.f_frsize as u64)
    }
    #[cfg(windows)]
    {
        let file_final_path = windows_final_path_of_file(target_file).ok()?;
        fs4::available_space(Path::new(&file_final_path)).ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target_file;
        None
    }
}

/// The ranges of the old file an in-place write overwrites or cuts:
/// each written range below the old length, then the cut tail when the
/// file shrinks. Example: old length 10, written range (4, 8), new
/// length 12 gives the one range (4, 6).
fn list_backed_up_ranges(
    written_ranges: &[WrittenRange],
    old_file_length_bytes: u64,
    file_length_bytes: u64,
) -> Vec<WrittenRange> {
    let mut backed_up_ranges: Vec<WrittenRange> = Vec::new();
    for written_range in written_ranges {
        let backed_up_end_byte_count = (written_range.start_offset_byte_count
            + written_range.byte_count)
            .min(old_file_length_bytes);
        if backed_up_end_byte_count > written_range.start_offset_byte_count {
            backed_up_ranges.push(WrittenRange {
                start_offset_byte_count: written_range.start_offset_byte_count,
                byte_count: backed_up_end_byte_count - written_range.start_offset_byte_count,
            });
        }
    }
    if file_length_bytes < old_file_length_bytes {
        backed_up_ranges.push(WrittenRange {
            start_offset_byte_count: file_length_bytes,
            byte_count: old_file_length_bytes - file_length_bytes,
        });
    }
    backed_up_ranges
}

/// Write the backup file: the bytes of each backed-up range, one after
/// another in range order from offset 0, then sync it.
fn write_backup_file(
    target_file: &mut File,
    backed_up_ranges: &[WrittenRange],
    backup_path: &Path,
) -> io::Result<()> {
    let mut backup_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(backup_path)?;
    let mut backup_offset_byte_count: u64 = 0;
    for backed_up_range in backed_up_ranges {
        copy_file_bytes(
            target_file,
            backed_up_range.start_offset_byte_count,
            backed_up_range.byte_count,
            &mut backup_file,
            backup_offset_byte_count,
        )?;
        backup_offset_byte_count += backed_up_range.byte_count;
    }
    backup_file.sync_all()
}

/// Put the backed-up bytes back into `target_file` at their offsets,
/// set its length to `old_file_length_bytes`, and sync it. The backup
/// holds the ranges one after another from offset 0.
///
/// # Errors
/// The first open, copy, length or sync failure.
pub(crate) fn restore_backed_up_bytes(
    target_file: &mut File,
    old_file_length_bytes: u64,
    backup_path: &Path,
    backed_up_ranges: &[WrittenRange],
) -> io::Result<()> {
    let mut backup_file = File::open(backup_path)?;
    let mut backup_offset_byte_count: u64 = 0;
    for backed_up_range in backed_up_ranges {
        copy_file_bytes(
            &mut backup_file,
            backup_offset_byte_count,
            backed_up_range.byte_count,
            target_file,
            backed_up_range.start_offset_byte_count,
        )?;
        backup_offset_byte_count += backed_up_range.byte_count;
    }
    target_file.set_len(old_file_length_bytes)?;
    target_file.sync_all()
}

/// Commit one write in place on `target_file`.
///
/// 1. Refuses `NoSpace` when the target volume holds fewer free bytes
///    than the growth, or the journal volume fewer than the backup.
/// 2. Writes the backup file and syncs it.
/// 3. Writes the journal record.
/// 4. Writes the ranges, sets the length, and syncs the target.
/// 5. Deletes the journal record.
///
/// A failure in step 4 or 5 puts the backed-up bytes back. When that
/// restore finishes, the record and the backup go and the call answers
/// the failure. When it fails, both stay for the next router start and
/// the call answers [`FileServiceRefusal::IoError`].
///
/// Returns the new version and the backup path, which the caller
/// deletes after the answer.
fn commit_in_place(
    write_journal: &WriteJournal,
    path_names: &[String],
    identity_key: &str,
    staged_write: &StagedWrite<'_>,
    target_file: &mut File,
) -> Result<(String, PathBuf), FileServiceRefusal> {
    let old_file_length_bytes = staged_write.old_file_length_bytes;
    let growth_byte_count = staged_write
        .file_length_bytes
        .saturating_sub(old_file_length_bytes);
    if growth_byte_count > 0 {
        if let Some(free_byte_count) = find_free_bytes_of_file_volume(target_file) {
            if free_byte_count < growth_byte_count {
                return Err(FileServiceRefusal::NotWritable {
                    reason: NotWritableReason::NoSpace,
                });
            }
        }
    }
    let backed_up_ranges = list_backed_up_ranges(
        staged_write.written_ranges,
        old_file_length_bytes,
        staged_write.file_length_bytes,
    );
    let backed_up_byte_count: u64 = backed_up_ranges
        .iter()
        .map(|backed_up_range| backed_up_range.byte_count)
        .sum();
    if let Ok(journal_free_byte_count) = fs4::available_space(write_journal.journal_folder()) {
        if journal_free_byte_count < backed_up_byte_count {
            return Err(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace,
            });
        }
    }
    let write_id = staged_write.write_id.as_str();
    let backup_path = write_journal.resolve_backup_path(write_id);
    if let Err(backup_error) = write_backup_file(target_file, &backed_up_ranges, &backup_path) {
        let _ = std::fs::remove_file(&backup_path);
        return Err(map_write_io_error(&backup_error));
    }
    let record_step = JournaledWriteStep::WritingInPlace {
        target_path_names: path_names.to_vec(),
        target_identity_key: identity_key.to_string(),
        old_file_length_bytes,
        backed_up_ranges: backed_up_ranges.clone(),
    };
    if let Err(record_error) = write_journal.record_write_step(write_id, &record_step) {
        let _ = std::fs::remove_file(&backup_path);
        return Err(FileServiceRefusal::IoError {
            error_detail: record_error.to_string(),
        });
    }
    let roll_back = |target_file: &mut File, failure_refusal: FileServiceRefusal| {
        match restore_backed_up_bytes(
            target_file,
            old_file_length_bytes,
            &backup_path,
            &backed_up_ranges,
        ) {
            Ok(()) => {
                if write_journal.delete_write_record(write_id).is_ok() {
                    let _ = std::fs::remove_file(&backup_path);
                }
                failure_refusal
            }
            Err(restore_error) => {
                tracing::warn!(%restore_error, "an in-place write could not put the old bytes back");
                FileServiceRefusal::IoError {
                    error_detail: format!(
                        "the old bytes could not be put back ({restore_error}); the next router start puts them back"
                    ),
                }
            }
        }
    };
    let write_result = File::open(&staged_write.staging_path).and_then(|mut staging_file| {
        apply_in_place_ranges(
            target_file,
            &mut staging_file,
            staged_write.written_ranges,
            staged_write.file_length_bytes,
        )
    });
    if let Err(write_error) = write_result {
        return Err(roll_back(target_file, map_write_io_error(&write_error)));
    }
    let new_version = match file_version_of_opened_file(target_file) {
        Ok(new_version) => new_version,
        Err(refusal) => return Err(roll_back(target_file, refusal)),
    };
    if let Err(record_error) = write_journal.delete_write_record(write_id) {
        return Err(roll_back(
            target_file,
            FileServiceRefusal::IoError {
                error_detail: record_error.to_string(),
            },
        ));
    }
    Ok((new_version, backup_path))
}

/// Write each staging range at its offset in `target_file`, set its
/// length, and sync it.
fn apply_in_place_ranges(
    target_file: &mut File,
    staging_file: &mut File,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
) -> io::Result<()> {
    let mut staging_offset_byte_count: u64 = 0;
    for written_range in written_ranges {
        copy_file_bytes(
            staging_file,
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

fn attributes_answer_for_path(path_names: &[String]) -> CallServeOutcome {
    match read_entry_attributes(path_names) {
        Ok((entry_name, attributes)) => CallServeOutcome::Answered(FileServiceAnswer::Attributes {
            entry_name,
            attributes,
        }),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

/// Serve one call that creates an entry: resolve the target, take a
/// commit permit, create the entry, and answer its attributes.
fn serve_create_entry_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    create_entry: impl FnOnce(&ChangeTarget) -> Result<(), FileServiceRefusal>,
) -> CallServeOutcome {
    let change_target = match resolve_change_target(path_names) {
        Ok(change_target) => change_target,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let Some(_commit_permit) = write_context.commit_gate.start_commit(&[]) else {
        return CallServeOutcome::StreamEnded;
    };
    match create_entry(&change_target) {
        Ok(()) => attributes_answer_for_path(path_names),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

/// Serve one `CreateFile` call.
pub(crate) fn serve_create_file_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
) -> CallServeOutcome {
    serve_create_entry_call(write_context, path_names, |change_target| {
        create_file_in_change_folder(&change_target.change_folder, &change_target.entry_name)
    })
}

/// Serve one `CreateFolder` call.
pub(crate) fn serve_create_folder_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
) -> CallServeOutcome {
    serve_create_entry_call(write_context, path_names, |change_target| {
        create_folder_in_change_folder(&change_target.change_folder, &change_target.entry_name)
    })
}

/// Serve one `CreateLink` call.
pub(crate) fn serve_create_link_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    link_target: &CreatedLinkTarget,
) -> CallServeOutcome {
    if let Err(refusal) = validate_path_names(path_names, has_drive_roots()) {
        return CallServeOutcome::Refused(refusal);
    }
    let (target_text, resolved_absolute_names) =
        match resolve_link_target_text(&parent_path_names(path_names), link_target) {
            Ok(resolved) => resolved,
            Err(refusal) => return CallServeOutcome::Refused(refusal),
        };
    serve_create_entry_call(write_context, path_names, |change_target| {
        create_link_in_change_folder(
            &change_target.change_folder,
            &change_target.entry_name,
            &target_text,
            resolved_absolute_names.as_deref(),
        )
    })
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

/// Serve one `Delete` call. The entry goes only while it still holds
/// the identity and the version `deleted_version` names, looked at
/// after the commit permit.
pub(crate) fn serve_delete_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    deleted_version: &str,
) -> CallServeOutcome {
    let change_target = match resolve_change_target(path_names) {
        Ok(change_target) => change_target,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let entry_stat = match find_entry_in_change_folder(
        &change_target.change_folder,
        &change_target.entry_name,
    ) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    if entry_stat.file_version != deleted_version {
        return CallServeOutcome::Refused(FileServiceRefusal::Changed);
    }
    let Some(_commit_permit) = write_context
        .commit_gate
        .start_commit(std::slice::from_ref(&entry_stat.identity_key))
    else {
        return CallServeOutcome::StreamEnded;
    };
    match delete_verified_entry(&change_target, &entry_stat.identity_key, deleted_version) {
        Ok(()) => CallServeOutcome::Answered(FileServiceAnswer::Deleted),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

/// Look at the entry again, then delete it by name.
#[cfg(unix)]
fn delete_verified_entry(
    change_target: &ChangeTarget,
    identity_key: &str,
    deleted_version: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_stat = verify_entry_unchanged(
        &change_target.change_folder,
        &change_target.entry_name,
        identity_key,
        Some(deleted_version),
    )?;
    let entry_c_string = c_string_for_entry_name(&change_target.entry_name)
        .ok_or(FileServiceRefusal::InvalidName)?;
    let unlink_flags = if entry_stat.entry_kind == FileEntryKind::Directory {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let unlink_result = unsafe {
        libc::unlinkat(
            change_target.change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            unlink_flags,
        )
    };
    if unlink_result != 0 {
        let unlink_error = io::Error::last_os_error();
        if unlink_error.raw_os_error() == Some(libc::EEXIST) {
            return Err(FileServiceRefusal::NotEmpty);
        }
        return Err(map_unix_change_error(&unlink_error));
    }
    Ok(())
}

/// Open the entry by name, check the open handle's stored name,
/// identity and version, then mark that handle for POSIX delete.
#[cfg(windows)]
fn delete_verified_entry(
    change_target: &ChangeTarget,
    identity_key: &str,
    deleted_version: &str,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_READ_ATTRIBUTES};
    let opened_entry = match open_relative_to_folder(
        &change_target.change_folder.folder,
        &change_target.entry_name,
        false,
        DELETE | FILE_READ_ATTRIBUTES,
    ) {
        Ok(opened_entry) => opened_entry,
        Err(FileServiceRefusal::NotFound) => return Err(FileServiceRefusal::Changed),
        Err(refusal) => return Err(refusal),
    };
    check_stored_name_of_handle(&opened_entry, &change_target.entry_name)?;
    let entry_stat = windows_entry_stat_of_file(&opened_entry)?;
    if entry_stat.identity_key != identity_key || entry_stat.file_version != deleted_version {
        return Err(FileServiceRefusal::Changed);
    }
    mark_opened_file_for_delete(&opened_entry)
        .map_err(|delete_error| map_windows_delete_error(&delete_error))
}

#[cfg(not(any(unix, windows)))]
fn delete_verified_entry(
    _change_target: &ChangeTarget,
    _identity_key: &str,
    _deleted_version: &str,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no delete on this platform".to_string(),
    })
}

/// Serve one `Rename` call. With `replaced_version`, the destination
/// must stand at that version and is replaced; without it, a standing
/// destination answers `Exists`, unless it is the source itself under
/// another case. Both entries are looked at again after the commit
/// permit. If the source name still holds the source entry after the
/// rename, the call answers `RenameUnsupportedByFileSystem`.
pub(crate) fn serve_rename_call(
    write_context: &FileServiceWriteContext,
    from_path_names: &[String],
    to_path_names: &[String],
    replaced_version: Option<&str>,
) -> CallServeOutcome {
    let source_target = match resolve_change_target(from_path_names) {
        Ok(change_target) => change_target,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let destination_target = match resolve_change_target(to_path_names) {
        Ok(change_target) => change_target,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let source_stat = match find_entry_in_change_folder(
        &source_target.change_folder,
        &source_target.entry_name,
    ) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let destination_stat = match find_entry_in_change_folder(
        &destination_target.change_folder,
        &destination_target.entry_name,
    ) {
        Ok(entry_stat) => Some(entry_stat),
        Err(FileServiceRefusal::NotFound) => None,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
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
    let Some(_commit_permit) = write_context
        .commit_gate
        .start_commit(&permit_identity_keys)
    else {
        return CallServeOutcome::StreamEnded;
    };
    if let Err(refusal) = verify_entry_unchanged(
        &source_target.change_folder,
        &source_target.entry_name,
        &source_stat.identity_key,
        None,
    ) {
        return CallServeOutcome::Refused(refusal);
    }
    if let (Some(expected_replaced_version), Some(destination_stat)) =
        (replaced_version, &destination_stat)
    {
        if let Err(refusal) = verify_entry_unchanged(
            &destination_target.change_folder,
            &destination_target.entry_name,
            &destination_stat.identity_key,
            Some(expected_replaced_version),
        ) {
            return CallServeOutcome::Refused(refusal);
        }
    }
    let rename_request = RenameRequest {
        source_target: &source_target,
        destination_target: &destination_target,
        #[cfg(unix)]
        from_path_names,
        #[cfg(unix)]
        to_path_names,
        source_stat: &source_stat,
        allow_replace: replaced_version.is_some(),
    };
    if let Err(refusal) = rename_entry(&rename_request, write_context.write_journal.as_ref()) {
        return CallServeOutcome::Refused(refusal);
    }
    let is_source_name_standing = verify_entry_unchanged(
        &source_target.change_folder,
        &source_target.entry_name,
        &source_stat.identity_key,
        None,
    )
    .is_ok();
    if is_source_name_standing && from_path_names != to_path_names {
        return CallServeOutcome::Refused(FileServiceRefusal::RenameUnsupportedByFileSystem);
    }
    attributes_answer_for_path(to_path_names)
}

/// One `Rename` call after its checks: both held targets, their path
/// names, the source stat, and whether a standing destination is
/// replaced.
struct RenameRequest<'call> {
    source_target: &'call ChangeTarget,
    destination_target: &'call ChangeTarget,
    #[cfg(unix)]
    from_path_names: &'call [String],
    #[cfg(unix)]
    to_path_names: &'call [String],
    source_stat: &'call EntryStat,
    allow_replace: bool,
}

/// Rename the source entry to the destination name.
///
/// With `allow_replace`, one `renameat` replaces a standing destination.
/// Without it:
/// 1. A rename call that refuses a standing destination runs: `renameat2`
///    with `RENAME_NOREPLACE` on Linux, `renameatx_np` with
///    `RENAME_EXCL` on macOS.
/// 2. If the file system holds no such call, a folder goes through
///    [`rename_folder_after_free_check`], and any other entry through
///    [`rename_by_link`].
/// 3. A standing destination goes to [`rename_onto_the_source_entry`].
#[cfg(unix)]
fn rename_entry(
    rename_request: &RenameRequest<'_>,
    write_journal: Option<&WriteJournal>,
) -> Result<(), FileServiceRefusal> {
    let source_folder = &rename_request.source_target.change_folder;
    let destination_folder = &rename_request.destination_target.change_folder;
    let from_c_string = c_string_for_entry_name(&rename_request.source_target.entry_name)
        .ok_or(FileServiceRefusal::InvalidName)?;
    let to_c_string = c_string_for_entry_name(&rename_request.destination_target.entry_name)
        .ok_or(FileServiceRefusal::InvalidName)?;
    if rename_request.allow_replace {
        return rename_at(
            source_folder,
            &from_c_string,
            destination_folder,
            &to_c_string,
        )
        .map_err(|rename_error| map_unix_change_error(&rename_error));
    }
    match rename_without_replace_at(
        source_folder,
        &from_c_string,
        destination_folder,
        &to_c_string,
    ) {
        Some(Ok(())) => Ok(()),
        Some(Err(rename_error)) if rename_error.raw_os_error() == Some(libc::EEXIST) => {
            rename_onto_the_source_entry(rename_request, &from_c_string, &to_c_string)
        }
        Some(Err(rename_error)) => Err(map_unix_change_error(&rename_error)),
        None if rename_request.source_stat.entry_kind == FileEntryKind::Directory => {
            rename_folder_after_free_check(rename_request, &from_c_string, &to_c_string)
        }
        None => rename_by_link(rename_request, &from_c_string, &to_c_string, write_journal),
    }
}

/// Run one plain `renameat`, which replaces a standing destination.
#[cfg(unix)]
fn rename_at(
    source_folder: &ChangeFolder,
    from_c_string: &std::ffi::CStr,
    destination_folder: &ChangeFolder,
    to_c_string: &std::ffi::CStr,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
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
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Rename with one system call that answers `EEXIST` for a standing
/// destination: `renameat2` with `RENAME_NOREPLACE` on Linux,
/// `renameatx_np` with `RENAME_EXCL` on macOS. `None` when the file
/// system holds no such call: `EINVAL` on Linux, `ENOTSUP` on macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_without_replace_at(
    source_folder: &ChangeFolder,
    from_c_string: &std::ffi::CStr,
    destination_folder: &ChangeFolder,
    to_c_string: &std::ffi::CStr,
) -> Option<io::Result<()>> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    let unsupported_error_number = libc::EINVAL;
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
    let unsupported_error_number = libc::ENOTSUP;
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
    if rename_result == 0 {
        return Some(Ok(()));
    }
    let rename_error = io::Error::last_os_error();
    if rename_error.raw_os_error() == Some(unsupported_error_number) {
        return None;
    }
    Some(Err(rename_error))
}

/// Answers `None`: this platform holds no rename call that refuses a
/// standing destination.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn rename_without_replace_at(
    _source_folder: &ChangeFolder,
    _from_c_string: &std::ffi::CStr,
    _destination_folder: &ChangeFolder,
    _to_c_string: &std::ffi::CStr,
) -> Option<io::Result<()>> {
    None
}

/// Answer a no-replace rename whose destination name stands. If that
/// name holds the source entry itself, such as the same file under
/// another case, one plain `renameat` runs. Any other entry, or a name
/// that no longer stats, answers `Exists`.
#[cfg(unix)]
fn rename_onto_the_source_entry(
    rename_request: &RenameRequest<'_>,
    from_c_string: &std::ffi::CStr,
    to_c_string: &std::ffi::CStr,
) -> Result<(), FileServiceRefusal> {
    let destination_folder = &rename_request.destination_target.change_folder;
    let Ok(standing_stat_block) = stat_at(
        &destination_folder.folder,
        &rename_request.destination_target.entry_name,
    ) else {
        return Err(FileServiceRefusal::Exists);
    };
    let standing_stat = entry_stat_from_unix_stat(&standing_stat_block);
    if standing_stat.identity_key != rename_request.source_stat.identity_key {
        return Err(FileServiceRefusal::Exists);
    }
    rename_at(
        &rename_request.source_target.change_folder,
        from_c_string,
        destination_folder,
        to_c_string,
    )
    .map_err(|rename_error| map_unix_change_error(&rename_error))
}

/// Rename a folder with one plain `renameat` after `fstatat` finds no
/// entry at the destination name. A standing name goes to
/// [`rename_onto_the_source_entry`]. An empty folder that another
/// program makes at the destination name between the look and the
/// rename is replaced. A file there answers `NotFolder`, and a folder
/// with entries answers `NotEmpty`.
#[cfg(unix)]
fn rename_folder_after_free_check(
    rename_request: &RenameRequest<'_>,
    from_c_string: &std::ffi::CStr,
    to_c_string: &std::ffi::CStr,
) -> Result<(), FileServiceRefusal> {
    let destination_folder = &rename_request.destination_target.change_folder;
    match stat_at(
        &destination_folder.folder,
        &rename_request.destination_target.entry_name,
    ) {
        Ok(_) => return rename_onto_the_source_entry(rename_request, from_c_string, to_c_string),
        Err(FileServiceRefusal::NotFound) => {}
        Err(refusal) => return Err(refusal),
    }
    rename_at(
        &rename_request.source_target.change_folder,
        from_c_string,
        destination_folder,
        to_c_string,
    )
    .map_err(|rename_error| map_unix_change_error(&rename_error))
}

/// Rename a non-folder entry with no replace:
/// 1. Record a `RenamingByLink` journal step with both path names and
///    the source identity.
/// 2. `linkat` the source entry to the destination name. A standing
///    name goes to [`rename_onto_the_source_entry`]. `EPERM`,
///    `ENOTSUP` or `EOPNOTSUPP` answers `RenameUnsupportedByFileSystem`.
/// 3. `unlinkat` the source name. If that fails, the destination name
///    is removed again when it still holds the source entry.
/// 4. Delete the journal record, unless both names still stand.
///
/// # Errors
/// `IoError` when the router holds no write journal or the record
/// cannot be written, and the refusals of the steps above.
#[cfg(unix)]
fn rename_by_link(
    rename_request: &RenameRequest<'_>,
    from_c_string: &std::ffi::CStr,
    to_c_string: &std::ffi::CStr,
    write_journal: Option<&WriteJournal>,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let Some(write_journal) = write_journal else {
        return Err(FileServiceRefusal::IoError {
            error_detail: "the write journal folder is not available".to_string(),
        });
    };
    let write_id =
        write_journal
            .create_write_id()
            .map_err(|random_error| FileServiceRefusal::IoError {
                error_detail: random_error.to_string(),
            })?;
    let record_step = JournaledWriteStep::RenamingByLink {
        from_path_names: rename_request.from_path_names.to_vec(),
        to_path_names: rename_request.to_path_names.to_vec(),
        source_identity_key: rename_request.source_stat.identity_key.clone(),
    };
    write_journal
        .record_write_step(&write_id, &record_step)
        .map_err(|record_error| map_write_io_error(&record_error))?;
    let source_folder = &rename_request.source_target.change_folder;
    let destination_folder = &rename_request.destination_target.change_folder;
    // SAFETY: both folder handles are open and both names end at a NUL.
    let link_result = unsafe {
        libc::linkat(
            source_folder.folder.as_raw_fd(),
            from_c_string.as_ptr(),
            destination_folder.folder.as_raw_fd(),
            to_c_string.as_ptr(),
            0,
        )
    };
    if link_result != 0 {
        let link_error = io::Error::last_os_error();
        let _ = write_journal.delete_write_record(&write_id);
        return match link_error.raw_os_error() {
            Some(libc::EEXIST) => {
                rename_onto_the_source_entry(rename_request, from_c_string, to_c_string)
            }
            Some(error_number)
                if error_number == libc::EPERM
                    || error_number == libc::ENOTSUP
                    || error_number == libc::EOPNOTSUPP =>
            {
                Err(FileServiceRefusal::RenameUnsupportedByFileSystem)
            }
            _ => Err(map_unix_change_error(&link_error)),
        };
    }
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let unlink_result =
        unsafe { libc::unlinkat(source_folder.folder.as_raw_fd(), from_c_string.as_ptr(), 0) };
    if unlink_result == 0 {
        let _ = write_journal.delete_write_record(&write_id);
        return Ok(());
    }
    let unlink_error = io::Error::last_os_error();
    let is_link_removed = verify_entry_unchanged(
        destination_folder,
        &rename_request.destination_target.entry_name,
        &rename_request.source_stat.identity_key,
        None,
    )
    .is_ok()
        && remove_entry_in_change_folder(
            destination_folder,
            &rename_request.destination_target.entry_name,
        )
        .is_ok();
    if is_link_removed {
        let _ = write_journal.delete_write_record(&write_id);
    }
    Err(map_unix_change_error(&unlink_error))
}

/// Rename the source entry to the destination name with
/// `FileRenameInformationEx`. A no-replace rename onto a name that
/// holds the source entry itself, such as the same file under another
/// case, runs once more with replace.
#[cfg(windows)]
fn rename_entry(
    rename_request: &RenameRequest<'_>,
    _write_journal: Option<&WriteJournal>,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
    let destination_folder = &rename_request.destination_target.change_folder.folder;
    let destination_entry_name = &rename_request.destination_target.entry_name;
    let source_file = open_relative_to_folder(
        &rename_request.source_target.change_folder.folder,
        &rename_request.source_target.entry_name,
        false,
        FILE_READ_ATTRIBUTES | windows_sys::Win32::Storage::FileSystem::DELETE,
    )?;
    let rename_status = windows_rename_relative(
        destination_folder,
        &source_file,
        destination_entry_name,
        rename_request.allow_replace,
    );
    let Err(status) = rename_status else {
        return Ok(());
    };
    let refusal = map_open_status_to_refusal(status);
    if refusal != FileServiceRefusal::Exists || rename_request.allow_replace {
        return Err(refusal);
    }
    let is_source_entry_standing = open_relative_to_folder(
        destination_folder,
        destination_entry_name,
        false,
        FILE_READ_ATTRIBUTES,
    )
    .and_then(|standing_file| windows_entry_stat_of_file(&standing_file))
    .map(|standing_stat| standing_stat.identity_key == rename_request.source_stat.identity_key)
    .unwrap_or(false);
    if !is_source_entry_standing {
        return Err(refusal);
    }
    windows_rename_relative(
        destination_folder,
        &source_file,
        destination_entry_name,
        true,
    )
    .map_err(map_open_status_to_refusal)
}

#[cfg(not(any(unix, windows)))]
fn rename_entry(
    _rename_request: &RenameRequest<'_>,
    _write_journal: Option<&WriteJournal>,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no rename on this platform".to_string(),
    })
}
