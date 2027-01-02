//! File service writes and name changes: the commit gate, change
//! folders, and the serving of `WriteSessionFile`, `CreateFile`,
//! `CreateFolder`, `FindCreatedFile`, `SetAttributes`, `CreateLink`,
//! `Delete` and `Rename`.
//!
//! Every change call checks its whole path with
//! [`validate_path_names`] before any lookup, opens the parent folder
//! without following a link, and names the entry by its stored name.
//! A call that changes an existing entry looks at it, takes a commit
//! permit on its identity, and looks again: an entry with another
//! identity or another version answers [`FileServiceRefusal::Changed`].

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};

use koshi_ipc::file_service::{
    validate_written_ranges, CreateRequestId, CreatedLinkTarget, EntryTime, EntryTimes,
    FileServiceAnswer, FileServiceRefusal, NotWritableReason, WrittenRange,
};
use koshi_storage::disk_sync::{sync_file, SyncStrength};

use super::created_entries::{CreatedEntries, CreatedEntry};
use super::watch::ConnectionChangeQueue;
use super::write_journal::{
    JournaledWriteStep, RecordedFileIdentity, RecordedModeChange, ReplayOutcome, WriteJournal,
};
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

/// The outcome of one `WriteSessionFile` or `SetAttributes` call.
pub(crate) struct WriteCallOutcome {
    pub(crate) outcome: CallServeOutcome,
    /// The staging file that no journal record names.
    pub(crate) staging_path_to_delete_after_answer: Option<PathBuf>,
    /// The permit of the commit. It drops once the answer has its number, so a watch
    /// record of the entry after the commit names that number or a higher one.
    pub(crate) commit_permit: Option<CommitPermit>,
}

impl WriteCallOutcome {
    /// The outcome of a call that committed nothing.
    fn from_uncommitted(outcome: CallServeOutcome) -> WriteCallOutcome {
        WriteCallOutcome {
            outcome,
            staging_path_to_delete_after_answer: None,
            commit_permit: None,
        }
    }
}

/// The state of the commit gate.
struct CommitGateState {
    is_closed_to_new_commits: bool,
    running_commit_count: usize,
    committing_identity_keys: HashSet<String>,
    ended_commit_count: u64,
    /// The change queues that wait for the end of a commit, by an identity key of
    /// the commit.
    waiting_change_queues: HashMap<String, Vec<Arc<ConnectionChangeQueue>>>,
}

/// Whether a commit ran on an entry while a caller read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitOverlap {
    /// No commit ran on it.
    None,
    /// A commit ended during the read. It can be one of another entry.
    Ended,
    /// A commit runs on it now.
    Running,
}

/// The router-wide gate that admits file service commits, each open of the
/// remote port until its address is saved in `koshi.kdl`, and each request that
/// waits for Tailscale until it is answered. A due restart waits for every permit
/// the gate gave.
pub(crate) struct FileServiceCommitGate {
    gate_state: Mutex<CommitGateState>,
    target_released: Condvar,
    commits_ended_sender: Sender<crate::router::RouterEvent>,
}

/// One running commit permit. Dropping it releases its identity keys.
pub(crate) struct CommitPermit {
    gate: Arc<FileServiceCommitGate>,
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
    pub(crate) fn start_commit(
        self: &Arc<Self>,
        target_identity_keys: &[String],
    ) -> Option<CommitPermit> {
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
                    gate: Arc::clone(self),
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
        self.target_released.notify_all();
    }

    /// Refuse new permits and wait until the last permit drops.
    pub(crate) fn close_and_wait_for_commits(&self) {
        self.close_to_new_commits();
        let _drained_gate = self
            .target_released
            .wait_while(lock_commit_gate(&self.gate_state), |gate_state| {
                gate_state.running_commit_count != 0
            })
            .unwrap_or_else(|poison_error| poison_error.into_inner());
    }

    /// Open the gate to new commits again.
    pub(crate) fn open_to_new_commits(&self) {
        let mut gate_state = lock_commit_gate(&self.gate_state);
        gate_state.is_closed_to_new_commits = false;
        drop(gate_state);
        self.target_released.notify_all();
    }

    /// How many commits ended. Take it before a read that
    /// [`find_commit_overlap`](Self::find_commit_overlap) checks.
    pub(crate) fn count_ended_commits(&self) -> u64 {
        lock_commit_gate(&self.gate_state).ended_commit_count
    }

    /// Whether a commit ran on the entry `identity_key` during a read of it that began
    /// at `earlier_ended_commit_count` and ended before this call.
    pub(crate) fn find_commit_overlap(
        &self,
        identity_key: &str,
        earlier_ended_commit_count: u64,
    ) -> CommitOverlap {
        let gate_state = lock_commit_gate(&self.gate_state);
        if gate_state.committing_identity_keys.contains(identity_key) {
            CommitOverlap::Running
        } else if gate_state.ended_commit_count != earlier_ended_commit_count {
            CommitOverlap::Ended
        } else {
            CommitOverlap::None
        }
    }

    /// Release the held changes of `change_queue` at the end of the commit that runs on
    /// the entry `identity_key`. Returns `false` when none runs.
    pub(crate) fn release_changes_at_commit_end(
        &self,
        identity_key: &str,
        change_queue: &Arc<ConnectionChangeQueue>,
    ) -> bool {
        let mut gate_state = lock_commit_gate(&self.gate_state);
        if !gate_state.committing_identity_keys.contains(identity_key) {
            return false;
        }
        let waiting_change_queues = gate_state
            .waiting_change_queues
            .entry(identity_key.to_string())
            .or_default();
        if !waiting_change_queues
            .iter()
            .any(|waiting_change_queue| Arc::ptr_eq(waiting_change_queue, change_queue))
        {
            waiting_change_queues.push(Arc::clone(change_queue));
        }
        true
    }

    /// Whether one commit runs under the gate.
    pub(crate) fn has_running_commit(&self) -> bool {
        lock_commit_gate(&self.gate_state).running_commit_count > 0
    }
}

impl Drop for CommitPermit {
    fn drop(&mut self) {
        let mut released_change_queues = Vec::new();
        let should_send_commits_ended = {
            let mut gate_state = lock_commit_gate(&self.gate.gate_state);
            for identity_key in &self.identity_keys {
                gate_state.committing_identity_keys.remove(identity_key);
                released_change_queues.extend(
                    gate_state
                        .waiting_change_queues
                        .remove(identity_key)
                        .unwrap_or_default(),
                );
            }
            gate_state.ended_commit_count += 1;
            gate_state.running_commit_count = gate_state.running_commit_count.saturating_sub(1);
            gate_state.is_closed_to_new_commits && gate_state.running_commit_count == 0
        };
        self.gate.target_released.notify_all();
        for released_change_queue in released_change_queues {
            released_change_queue.release_held_changes();
        }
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
    pub(crate) commit_gate: Arc<FileServiceCommitGate>,
    /// The pending records for each file identity, including records
    /// from other journal folders.
    restore_holds: Mutex<HashMap<String, Vec<PathBuf>>>,
    /// The entries that create calls made, by create request id.
    created_entries: CreatedEntries,
}

impl FileServiceWriteContext {
    /// Hold one unfinished restore. The map key is a restore hold
    /// key from [`RecordedFileIdentity::restore_hold_key`].
    fn add_restore_hold(&self, hold_key: String, record_path: PathBuf) {
        self.restore_holds
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .entry(hold_key)
            .or_default()
            .push(record_path);
    }

    fn find_restore_holds(&self, entry_stat: &EntryStat) -> Option<(String, Vec<PathBuf>)> {
        let holds = self
            .restore_holds
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if holds.is_empty() {
            return None;
        }
        let hold_key = RecordedFileIdentity::from_entry_stat(entry_stat).restore_hold_key();
        let paths = holds.get(&hold_key)?;
        Some((hold_key, paths.clone()))
    }

    fn clear_restore_hold(&self, hold_key: &str) {
        self.restore_holds
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .remove(hold_key);
    }

    /// Take the permit for the affected entries, then replay their holds.
    /// The caller checks the names and required versions under this permit.
    ///
    /// # Errors
    /// A closed gate ends the stream. An unfinished restore refuses the
    /// change with `RestorePending`.
    fn start_entry_commit(&self, entries: &[&EntryStat]) -> Result<CommitPermit, CallServeOutcome> {
        let identity_keys: Vec<String> = entries
            .iter()
            .map(|entry_stat| entry_stat.identity_key.clone())
            .collect();
        let permit = self
            .commit_gate
            .start_commit(&identity_keys)
            .ok_or(CallServeOutcome::StreamEnded)?;
        for entry_stat in entries {
            let Some((hold_key, record_paths)) = self.find_restore_holds(entry_stat) else {
                continue;
            };
            let restore_pending = CallServeOutcome::Refused(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::RestorePending,
            });
            let Some(journal) = &self.write_journal else {
                return Err(restore_pending);
            };
            for record_path in record_paths {
                if journal.replay_record_file(&record_path) == ReplayOutcome::Deferred {
                    return Err(restore_pending);
                }
            }
            self.clear_restore_hold(&hold_key);
        }
        Ok(permit)
    }
}

/// Build the write context of one router.
pub(crate) fn create_write_context(
    write_journal: Option<WriteJournal>,
    commits_ended_sender: Sender<crate::router::RouterEvent>,
) -> Arc<FileServiceWriteContext> {
    let mut restore_holds: HashMap<String, Vec<PathBuf>> = HashMap::new();
    if let Some(journal) = &write_journal {
        for hold in journal.deferred_restore_holds() {
            restore_holds
                .entry(hold.hold_key)
                .or_default()
                .push(hold.record_path);
        }
    }
    Arc::new(FileServiceWriteContext {
        write_journal,
        restore_holds: Mutex::new(restore_holds),
        created_entries: CreatedEntries::default(),
        commit_gate: Arc::new(FileServiceCommitGate {
            gate_state: Mutex::new(CommitGateState {
                is_closed_to_new_commits: false,
                running_commit_count: 0,
                committing_identity_keys: HashSet::new(),
                ended_commit_count: 0,
                waiting_change_queues: HashMap::new(),
            }),
            target_released: Condvar::new(),
            commits_ended_sender,
        }),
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
        _ if super::is_vanished_entry_error(change_error) => FileServiceRefusal::NotFound,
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
        Some(19) => Some(NotWritableReason::ReadOnlyFileSystem),
        Some(112) => Some(NotWritableReason::NoSpace),
        Some(5) => Some(NotWritableReason::NoWriteAccess),
        Some(32 | 33) => Some(NotWritableReason::HeldOpenByAnotherProgram),
        _ => None,
    };
    #[cfg(not(any(unix, windows)))]
    let not_writable_reason: Option<NotWritableReason> = None;
    match not_writable_reason {
        Some(reason) => FileServiceRefusal::NotWritable { reason },
        None => {
            map_io_error_to_refusal(io::Error::new(write_error.kind(), write_error.to_string()))
        }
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
    WriteCallOutcome::from_uncommitted(CallServeOutcome::Refused(refusal))
}

/// Serve one `WriteSessionFile` call. An incomplete upload leaves the
/// target unchanged. If a commit and its rollback both fail, the journal
/// keeps the backup and holds the file for replay. The caller removes
/// unreferenced staging files after the answer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn serve_write_session_file_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    base_version: &str,
    file_length_bytes: u64,
    written_ranges: &[WrittenRange],
    entry_times: EntryTimes,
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
    let mut entry_stat = match find_entry_in_change_folder(
        &change_target.change_folder,
        &change_target.entry_name,
    ) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return refused_write(refusal),
    };
    if entry_stat.entry_kind != FileEntryKind::RegularFile {
        return refused_write(FileServiceRefusal::NotRegularFile);
    }
    if write_context.find_restore_holds(&entry_stat).is_some() {
        let _permit = match write_context.start_entry_commit(&[&entry_stat]) {
            Ok(permit) => permit,
            Err(outcome) => return WriteCallOutcome::from_uncommitted(outcome),
        };
        entry_stat = match verify_entry_unchanged(
            &change_target.change_folder,
            &change_target.entry_name,
            &entry_stat.identity_key,
            Some(base_version),
        ) {
            Ok(restored_stat) => restored_stat,
            Err(refusal) => return refused_write(refusal),
        };
    }
    if entry_stat.file_version != base_version {
        return refused_write(FileServiceRefusal::Changed);
    }
    match open_verified_regular_file_at(
        &change_target.change_folder.folder,
        &change_target.entry_name,
        &entry_stat.identity_key,
        FileOpenAccess::ReadWrite,
    ) {
        Ok(_opened) => {}
        Err(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram,
        }) => {}
        Err(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess,
        }) if find_mode_change_for_save(&entry_stat).is_some() => {}
        Err(refusal) => return refused_write(refusal),
    }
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
        staged_byte_count: total_byte_count,
        old_file_length_bytes: entry_stat.file_length_bytes,
        file_length_bytes,
        entry_times,
    };
    let mut write_outcome = receive_and_commit_staged_write(
        write_context,
        write_journal,
        &change_target,
        path_names,
        &entry_stat,
        base_version,
        &staged_write,
        stream_socket,
    );
    if write_journal.can_delete_staging_file(&staged_write.write_id) {
        write_outcome.staging_path_to_delete_after_answer = Some(staged_write.staging_path);
    }
    write_outcome
}

/// The staged bytes of one write, and the shape and the times of the new file.
struct StagedWrite<'call> {
    write_id: String,
    staging_path: PathBuf,
    written_ranges: &'call [WrittenRange],
    staged_byte_count: u64,
    old_file_length_bytes: u64,
    file_length_bytes: u64,
    entry_times: EntryTimes,
}

impl StagedWrite<'_> {
    /// The ranges of the old file that the write overwrites or cuts, by
    /// [`list_backed_up_ranges`].
    fn list_backed_up_ranges(&self) -> Vec<WrittenRange> {
        list_backed_up_ranges(
            self.written_ranges,
            self.old_file_length_bytes,
            self.file_length_bytes,
        )
    }
}

/// Receive the range bytes into the staging file, take the commit
/// permit, look at the target again, and commit in place.
#[allow(clippy::too_many_arguments)]
fn receive_and_commit_staged_write(
    write_context: &FileServiceWriteContext,
    write_journal: &WriteJournal,
    change_target: &ChangeTarget,
    path_names: &[String],
    entry_stat: &EntryStat,
    base_version: &str,
    staged_write: &StagedWrite<'_>,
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
    match receive_range_bytes(
        stream_socket,
        &mut staging_file,
        staged_write.staged_byte_count,
    ) {
        ReceiveOutcome::Complete => {}
        ReceiveOutcome::StreamEnded => {
            return WriteCallOutcome::from_uncommitted(CallServeOutcome::StreamEnded)
        }
        ReceiveOutcome::Failed(receive_error) => {
            return refused_write(map_write_io_error(&receive_error))
        }
    }
    drop(staging_file);
    let commit_permit = match write_context.start_entry_commit(&[entry_stat]) {
        Ok(permit) => permit,
        Err(outcome) => return WriteCallOutcome::from_uncommitted(outcome),
    };
    let staged_commit = StagedCommit {
        write_context,
        write_journal,
        change_target,
        path_names,
        entry_stat,
        base_version,
        staged_write,
        sync_strength: write_journal.find_commit_sync_strength(&change_target.change_folder.folder),
    };
    let outcome = match staged_commit.commit() {
        Ok(attributes) => CallServeOutcome::Answered(FileServiceAnswer::Saved { attributes }),
        Err(CommitFailure::Refused(refusal)) => CallServeOutcome::Refused(refusal),
        Err(CommitFailure::Undone {
            refusal,
            undone_version,
        }) => match staged_commit.verify_target_name(&undone_version) {
            Ok(restored_stat) => CallServeOutcome::Answered(FileServiceAnswer::SaveUndone {
                refusal,
                restored_attributes: restored_stat.attributes(),
            }),
            Err(_) => CallServeOutcome::Refused(refusal),
        },
    };
    WriteCallOutcome {
        outcome,
        staging_path_to_delete_after_answer: None,
        commit_permit: Some(commit_permit),
    }
}

/// How one commit failed.
enum CommitFailure {
    /// The commit wrote nothing, or another program changed the target, or the
    /// journal holds the target for a restore.
    Refused(FileServiceRefusal),
    /// The target holds its old bytes and its old mode. The commit changed its
    /// version from the base version to `undone_version`.
    Undone {
        refusal: FileServiceRefusal,
        undone_version: String,
    },
}

/// The open target of one commit.
struct CommitTarget {
    target_file: File,
    /// The version of the target before the first written byte.
    commit_version: String,
    /// The mode change that opened the target. The journal holds it.
    mode_change: Option<RecordedModeChange>,
}

/// One save whose bytes the staging file holds. The commit permit covers the
/// target.
struct StagedCommit<'call> {
    write_context: &'call FileServiceWriteContext,
    write_journal: &'call WriteJournal,
    change_target: &'call ChangeTarget,
    path_names: &'call [String],
    entry_stat: &'call EntryStat,
    base_version: &'call str,
    staged_write: &'call StagedWrite<'call>,
    /// How each step but the last one syncs. The last step deletes the journal
    /// record, with a sync that puts every step on permanent storage.
    sync_strength: SyncStrength,
}

impl StagedCommit<'_> {
    /// Commit the staged bytes in place, and answer the target's attributes
    /// after the commit.
    ///
    /// 1. Opens the target at the base version.
    /// 2. Backs up the old bytes, syncs them, and records the commit in the
    ///    journal.
    /// 3. Writes the ranges, sets the length and the times, and syncs the
    ///    target.
    /// 4. Deletes the journal record, and syncs its folder. Every earlier step
    ///    is then on permanent storage too.
    ///
    /// A failure after the first written byte puts the old bytes back. If that
    /// fails too, the record and the staging file stay, and the journal holds
    /// the target.
    fn commit(&self) -> Result<FileServiceAttributes, CommitFailure> {
        let mut commit_target = self.open_commit_target()?;
        let mut staging_file = self
            .prepare_commit(&mut commit_target)
            .map_err(|refusal| self.end_unwritten_commit(&commit_target, refusal))?;
        let target_file = &mut commit_target.target_file;
        let apply_result = apply_in_place_ranges(
            target_file,
            &mut staging_file,
            self.staged_write.written_ranges,
            self.staged_write.file_length_bytes,
            self.staged_write.entry_times,
            self.sync_strength,
        )
        .map_err(|write_error| map_write_io_error(&write_error))
        .and_then(|()| stat_held_file(target_file));
        let saved_attributes = match apply_result {
            Ok(saved_stat) => saved_stat.attributes(),
            Err(refusal) => return Err(self.roll_back(target_file, &mut staging_file, refusal)),
        };
        let write_id = self.staged_write.write_id.as_str();
        if let Err(record_error) = self.write_journal.delete_write_record(write_id) {
            let refusal = FileServiceRefusal::IoError {
                error_detail: record_error.to_string(),
            };
            if self.write_journal.can_delete_staging_file(write_id) {
                // A directory sync can fail after the record is gone.
                return Err(CommitFailure::Refused(refusal));
            }
            return Err(self.roll_back(target_file, &mut staging_file, refusal));
        }
        Ok(saved_attributes)
    }

    /// Open the target for reading and writing at the base version. If only its
    /// mode refuses that open, and the host account may change the mode, the
    /// journal records the mode change and
    /// [`open_regular_file_by_mode_change`] opens the target.
    fn open_commit_target(&self) -> Result<CommitTarget, CommitFailure> {
        let open_refusal = match open_verified_regular_file_for_commit_at(
            &self.change_target.change_folder.folder,
            &self.change_target.entry_name,
            &self.entry_stat.identity_key,
        ) {
            Ok((target_file, _metadata)) => {
                let is_at_base_version = file_version_of_opened_file(&target_file)
                    .is_ok_and(|held_version| held_version == self.base_version);
                if !is_at_base_version {
                    return Err(CommitFailure::Refused(FileServiceRefusal::Changed));
                }
                self.verify_target_name(self.base_version)
                    .map_err(CommitFailure::Refused)?;
                return Ok(CommitTarget {
                    target_file,
                    commit_version: self.base_version.to_string(),
                    mode_change: None,
                });
            }
            Err(refusal) => refusal,
        };
        let no_write_access = FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess,
        };
        let mode_change = match find_mode_change_for_save(self.entry_stat) {
            Some(mode_change) if open_refusal == no_write_access => mode_change,
            _ => return Err(CommitFailure::Refused(open_refusal)),
        };
        self.verify_target_name(self.base_version)
            .map_err(CommitFailure::Refused)?;
        self.record_mode_change(mode_change).map_err(|refusal| {
            self.discard_record();
            CommitFailure::Refused(refusal)
        })?;
        let opened_target = open_regular_file_by_mode_change(
            &self.change_target.change_folder,
            &self.change_target.entry_name,
            self.entry_stat,
            mode_change,
        );
        let (target_file, commit_version) = match opened_target {
            Ok(opened_target) => opened_target,
            Err(ModeChangeOpenFailure::ModeChanged) => {
                self.hold_target();
                return Err(CommitFailure::Refused(FileServiceRefusal::NotWritable {
                    reason: NotWritableReason::RestorePending,
                }));
            }
            Err(ModeChangeOpenFailure::ModeRestored {
                refusal,
                restored_version,
            }) => {
                self.discard_record();
                return Err(self.build_unwritten_failure(&restored_version, refusal));
            }
        };
        let commit_target = CommitTarget {
            target_file,
            commit_version,
            mode_change: Some(mode_change),
        };
        self.verify_target_name(&commit_target.commit_version)
            .map_err(|refusal| self.end_unwritten_commit(&commit_target, refusal))?;
        Ok(commit_target)
    }

    /// Back up the bytes that the commit writes over, record the commit, and
    /// open the staging file.
    ///
    /// 1. Refuses `NoSpace` when the target volume holds fewer free bytes
    ///    than the growth, or the journal volume fewer than the backup.
    /// 2. Writes the old bytes of the backed-up ranges into the staging
    ///    file after the received bytes, and syncs the staging file.
    /// 3. Writes the journal record of the write and syncs it, unless
    ///    [`Self::record_mode_change`] wrote it.
    /// 4. Checks that the open target and its name are still at the commit
    ///    version.
    fn prepare_commit(&self, commit_target: &mut CommitTarget) -> Result<File, FileServiceRefusal> {
        let staged_write = self.staged_write;
        let growth_byte_count = staged_write
            .file_length_bytes
            .saturating_sub(staged_write.old_file_length_bytes);
        if growth_byte_count > 0 {
            if let Some(free_byte_count) =
                find_free_bytes_of_file_volume(&commit_target.target_file)
            {
                if free_byte_count < growth_byte_count {
                    return Err(FileServiceRefusal::NotWritable {
                        reason: NotWritableReason::NoSpace,
                    });
                }
            }
        }
        let backed_up_ranges = staged_write.list_backed_up_ranges();
        let backed_up_byte_count: u64 = backed_up_ranges
            .iter()
            .map(|backed_up_range| backed_up_range.byte_count)
            .sum();
        if let Ok(journal_free_byte_count) =
            fs4::available_space(self.write_journal.journal_folder())
        {
            if journal_free_byte_count < backed_up_byte_count {
                return Err(FileServiceRefusal::NotWritable {
                    reason: NotWritableReason::NoSpace,
                });
            }
        }
        write_backup_into_staging_file(
            &mut commit_target.target_file,
            &backed_up_ranges,
            &staged_write.staging_path,
            staged_write.staged_byte_count,
            self.sync_strength,
        )
        .map_err(|backup_error| map_write_io_error(&backup_error))?;
        if commit_target.mode_change.is_none() || !backed_up_ranges.is_empty() {
            self.record_commit(commit_target.mode_change)?;
        }
        let commit_version = commit_target.commit_version.as_str();
        let is_at_commit_version = file_version_of_opened_file(&commit_target.target_file)
            .is_ok_and(|held_version| held_version == commit_version);
        if !is_at_commit_version || self.verify_target_name(commit_version).is_err() {
            return Err(FileServiceRefusal::Changed);
        }
        open_verified_staging_file(
            &staged_write.staging_path,
            staged_write.staged_byte_count,
            &backed_up_ranges,
        )
        .map_err(|staging_error| map_write_io_error(&staging_error))
    }

    /// Look at the target by its name again.
    ///
    /// # Errors
    /// The errors of [`verify_entry_unchanged`] for `expected_version`.
    fn verify_target_name(&self, expected_version: &str) -> Result<EntryStat, FileServiceRefusal> {
        verify_entry_unchanged(
            &self.change_target.change_folder,
            &self.change_target.entry_name,
            &self.entry_stat.identity_key,
            Some(expected_version),
        )
    }

    /// Write the journal record of the mode change that opens the target, and
    /// sync it. The staging file holds no backup yet, so the record names no
    /// range. A commit that overwrites and cuts no old byte needs no backup, and
    /// records its whole write here.
    fn record_mode_change(
        &self,
        mode_change: RecordedModeChange,
    ) -> Result<(), FileServiceRefusal> {
        if self.staged_write.list_backed_up_ranges().is_empty() {
            return self.record_commit(Some(mode_change));
        }
        self.record_write_step(&JournaledWriteStep::OpeningByModeChange {
            target_path_names: self.path_names.to_vec(),
            target_identity: RecordedFileIdentity::from_entry_stat(self.entry_stat),
            mode_change,
        })
    }

    /// Write the journal record of the write and sync it. It replaces the record
    /// of the mode change, if one stands.
    fn record_commit(
        &self,
        mode_change: Option<RecordedModeChange>,
    ) -> Result<(), FileServiceRefusal> {
        let staged_write = self.staged_write;
        self.record_write_step(&JournaledWriteStep::WritingInPlace {
            target_path_names: self.path_names.to_vec(),
            target_identity: RecordedFileIdentity::from_entry_stat(self.entry_stat),
            base_version: self.base_version.to_string(),
            old_file_length_bytes: staged_write.old_file_length_bytes,
            file_length_bytes: staged_write.file_length_bytes,
            written_ranges: staged_write.written_ranges.to_vec(),
            backed_up_ranges: staged_write.list_backed_up_ranges(),
            mode_change,
        })
    }

    fn record_write_step(&self, write_step: &JournaledWriteStep) -> Result<(), FileServiceRefusal> {
        self.write_journal
            .record_write_step(&self.staged_write.write_id, write_step, self.sync_strength)
            .map_err(|record_error| FileServiceRefusal::IoError {
                error_detail: record_error.to_string(),
            })
    }

    /// End a commit that opened the target and wrote no byte into it. The mode
    /// that the open put back reaches the disk, then the journal record goes. If
    /// the sync fails, the record stays and the journal holds the target.
    fn end_unwritten_commit(
        &self,
        commit_target: &CommitTarget,
        refusal: FileServiceRefusal,
    ) -> CommitFailure {
        let sync_result = match commit_target.mode_change {
            Some(_) => commit_target.target_file.sync_all(),
            None => Ok(()),
        };
        match sync_result {
            Ok(()) => self.discard_record(),
            Err(sync_error) => {
                tracing::warn!(%sync_error, "the mode of a saved file did not reach the disk");
                self.hold_target();
            }
        }
        self.build_unwritten_failure(&commit_target.commit_version, refusal)
    }

    /// The failure of a commit that wrote no byte into the target, which is at
    /// `current_version` unless `refusal` is `Changed`.
    fn build_unwritten_failure(
        &self,
        current_version: &str,
        refusal: FileServiceRefusal,
    ) -> CommitFailure {
        if current_version == self.base_version || refusal == FileServiceRefusal::Changed {
            return CommitFailure::Refused(refusal);
        }
        CommitFailure::Undone {
            refusal,
            undone_version: current_version.to_string(),
        }
    }

    /// Put the old bytes back after a commit that failed with `refusal`. A
    /// failed restore keeps the record and the staging file, and holds the
    /// target.
    fn roll_back(
        &self,
        target_file: &mut File,
        staging_file: &mut File,
        refusal: FileServiceRefusal,
    ) -> CommitFailure {
        let staged_write = self.staged_write;
        if let Err(restore_error) = restore_backed_up_bytes(
            target_file,
            staged_write.old_file_length_bytes,
            staging_file,
            staged_write.staged_byte_count,
            &staged_write.list_backed_up_ranges(),
        ) {
            tracing::warn!(%restore_error, "an in-place write could not put the old bytes back");
            self.hold_target();
            return CommitFailure::Refused(FileServiceRefusal::IoError {
                error_detail: format!(
                    "The old bytes could not be put back ({restore_error}). A restore is pending."
                ),
            });
        }
        self.discard_record();
        match file_version_of_opened_file(target_file) {
            Ok(undone_version) => CommitFailure::Undone {
                refusal,
                undone_version,
            },
            Err(_) => CommitFailure::Refused(refusal),
        }
    }

    /// Delete the journal record of the commit, if one stands. A record that
    /// cannot be deleted holds the target.
    fn discard_record(&self) {
        let write_id = self.staged_write.write_id.as_str();
        if self.write_journal.can_delete_staging_file(write_id) {
            return;
        }
        if let Err(delete_error) = self.write_journal.delete_write_record(write_id) {
            tracing::warn!(%delete_error, "the write record could not be retired");
            self.hold_target();
        }
    }

    /// Hold the target until its journal record is replayed.
    fn hold_target(&self) {
        self.write_context.add_restore_hold(
            RecordedFileIdentity::from_entry_stat(self.entry_stat).restore_hold_key(),
            self.staged_write.staging_path.with_extension("journal"),
        );
    }
}

/// The mode change that lets the host account open the file of `entry_stat` for
/// reading and writing. `None` when the account does not own the file, or when
/// its mode already allows both.
#[cfg(unix)]
pub(super) fn find_mode_change_for_save(entry_stat: &EntryStat) -> Option<RecordedModeChange> {
    // SAFETY: `geteuid` takes no argument and never fails.
    let account_user_id = unsafe { libc::geteuid() };
    let changed_mode = entry_stat.unix_mode | 0o600;
    let can_mode_change_help =
        entry_stat.owner_user_id == account_user_id && changed_mode != entry_stat.unix_mode;
    can_mode_change_help.then_some(RecordedModeChange {
        original_mode: entry_stat.unix_mode,
        changed_mode,
    })
}

/// The mode change that lets the host account open the file of `entry_stat` for
/// reading and writing. `None` when the file is not read-only, or when the
/// account has no right to write it.
#[cfg(windows)]
pub(super) fn find_mode_change_for_save(entry_stat: &EntryStat) -> Option<RecordedModeChange> {
    use windows_sys::Win32::Storage::FileSystem::FILE_WRITE_DATA;
    let has_write_right = entry_stat
        .effective_access
        .is_none_or(|effective_access| effective_access & FILE_WRITE_DATA != 0);
    let is_read_only = entry_stat.unix_mode & 0o222 == 0;
    (is_read_only && has_write_right).then_some(RecordedModeChange {
        original_mode: entry_stat.unix_mode,
        changed_mode: entry_stat.unix_mode | 0o222,
    })
}

#[cfg(not(any(unix, windows)))]
pub(super) fn find_mode_change_for_save(_entry_stat: &EntryStat) -> Option<RecordedModeChange> {
    None
}

/// How [`open_regular_file_by_mode_change`] failed.
pub(super) enum ModeChangeOpenFailure {
    /// The original mode of the file is not on the disk.
    ModeChanged,
    /// The file has its original mode on the disk, or a mode that another
    /// program gave it.
    /// `restored_version` is its version.
    ModeRestored {
        refusal: FileServiceRefusal,
        restored_version: String,
    },
}

/// Open the file of `entry_stat` for reading and writing, and answer it with its
/// version. The file has `mode_change.changed_mode` until it is open, and
/// `mode_change.original_mode` after that. The journal of the caller holds
/// `mode_change`.
///
/// # Errors
/// `ModeRestored` with `Changed` when another program changed the length, the
/// modified time, the mode or the name of the file since `entry_stat`.
pub(super) fn open_regular_file_by_mode_change(
    change_folder: &ChangeFolder,
    entry_name: &str,
    entry_stat: &EntryStat,
    mode_change: RecordedModeChange,
) -> Result<(File, String), ModeChangeOpenFailure> {
    let identity_key = entry_stat.identity_key.as_str();
    if let Err(mode_refusal) = set_mode_in_change_folder(
        change_folder,
        entry_name,
        entry_stat,
        mode_change.changed_mode,
    ) {
        return Err(ModeChangeOpenFailure::ModeRestored {
            refusal: match mode_refusal {
                FileServiceRefusal::PermissionDenied => FileServiceRefusal::NotWritable {
                    reason: NotWritableReason::NoWriteAccess,
                },
                refusal => refusal,
            },
            restored_version: entry_stat.file_version.clone(),
        });
    }
    let open_result =
        open_verified_regular_file_for_commit_at(&change_folder.folder, entry_name, identity_key);
    let restore_result = match &open_result {
        Ok((target_file, _metadata)) => replace_mode_of_held_entry(
            target_file,
            identity_key,
            mode_change.changed_mode,
            mode_change.original_mode,
        ),
        Err(_) => restore_recorded_mode(change_folder, entry_name, identity_key, mode_change),
    };
    let held_stat = match (&open_result, &restore_result) {
        (_, Err(refusal)) if *refusal != FileServiceRefusal::Changed => {
            tracing::warn!(?refusal, "the mode of a saved file could not be put back");
            return Err(ModeChangeOpenFailure::ModeChanged);
        }
        (Ok((target_file, _metadata)), _) => stat_held_file(target_file),
        (Err(_), _) => find_entry_in_change_folder(change_folder, entry_name),
    };
    let is_unchanged = held_stat.as_ref().is_ok_and(|held_stat| {
        held_stat.identity_key == entry_stat.identity_key
            && held_stat.unix_mode == mode_change.original_mode
            && held_stat.file_length_bytes == entry_stat.file_length_bytes
            && held_stat.modified_time_unix_ns == entry_stat.modified_time_unix_ns
    });
    let current_version = match held_stat {
        Ok(held_stat) => held_stat.file_version,
        Err(_) => entry_stat.file_version.clone(),
    };
    let refusal = match open_result {
        Ok((target_file, _metadata)) if is_unchanged => return Ok((target_file, current_version)),
        Ok((target_file, _metadata)) => {
            if let Err(sync_error) = target_file.sync_all() {
                tracing::warn!(%sync_error, "the mode of a saved file did not reach the disk");
                return Err(ModeChangeOpenFailure::ModeChanged);
            }
            FileServiceRefusal::Changed
        }
        Err(refusal) if is_unchanged => refusal,
        Err(_) => FileServiceRefusal::Changed,
    };
    Err(ModeChangeOpenFailure::ModeRestored {
        refusal,
        restored_version: current_version,
    })
}

/// Give the file `entry_name` its original mode while it has the changed mode of
/// `mode_change`, and sync it. A file that already has its original mode is
/// synced too. Any other mode stays, with no sync. A file that another Windows
/// program holds open against writes gets its mode with no sync.
///
/// The journal of the caller holds `mode_change`. When the original mode refuses
/// the open that the sync needs, the file has the changed mode until it is open.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] when the name holds no entry or another one,
/// and the refusal of a failed mode change, open or sync.
pub(super) fn restore_recorded_mode(
    change_folder: &ChangeFolder,
    entry_name: &str,
    identity_key: &str,
    mode_change: RecordedModeChange,
) -> Result<(), FileServiceRefusal> {
    let entry_stat = verify_entry_unchanged(change_folder, entry_name, identity_key, None)?;
    let has_changed_mode = entry_stat.unix_mode == mode_change.changed_mode;
    if !has_changed_mode && entry_stat.unix_mode != mode_change.original_mode {
        return Ok(());
    }
    // Windows syncs a file only through a handle that can write it.
    let sync_access = if cfg!(windows) {
        FileOpenAccess::ReadWrite
    } else {
        FileOpenAccess::Read
    };
    let mut open_result =
        open_verified_regular_file_at(&change_folder.folder, entry_name, identity_key, sync_access)
            .map(|(held_file, _metadata)| held_file);
    if has_changed_mode {
        set_mode_in_change_folder(
            change_folder,
            entry_name,
            &entry_stat,
            mode_change.original_mode,
        )?;
    } else if open_result.is_err() {
        open_result =
            open_regular_file_by_mode_change(change_folder, entry_name, &entry_stat, mode_change)
                .map(|(held_file, _version)| held_file)
                .map_err(|open_failure| match open_failure {
                    ModeChangeOpenFailure::ModeChanged => FileServiceRefusal::NotWritable {
                        reason: NotWritableReason::RestorePending,
                    },
                    ModeChangeOpenFailure::ModeRestored { refusal, .. } => refusal,
                });
    }
    match open_result {
        Ok(held_file) => held_file
            .sync_all()
            .map_err(|sync_error| map_write_io_error(&sync_error)),
        Err(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram,
        }) => Ok(()),
        Err(refusal) => Err(refusal),
    }
}

/// Sync the names of a folder on Unix. A folder that this account cannot read,
/// and a file system that syncs no folder, answer `Ok`.
///
/// # Errors
/// Every other error of the open or the sync.
pub(super) fn sync_change_folder(change_folder: &ChangeFolder) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        // SAFETY: the folder handle is open and the name ends at a NUL.
        let opened_descriptor = unsafe {
            libc::openat(
                change_folder.folder.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        let sync_result = if opened_descriptor < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: the descriptor is a new owned descriptor.
            unsafe { File::from_raw_fd(opened_descriptor) }.sync_all()
        };
        match sync_result {
            Err(sync_error)
                if matches!(
                    sync_error.raw_os_error(),
                    Some(libc::EACCES | libc::EINVAL | libc::ENOTSUP)
                ) =>
            {
                Ok(())
            }
            sync_result => sync_result,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = change_folder;
        Ok(())
    }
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
/// and exFAT, `FileRenameInformation` runs. `should_replace_if_exists`
/// replaces a standing destination.
///
/// # Errors
/// The NTSTATUS of the failed rename.
#[cfg(windows)]
fn windows_rename_relative(
    destination_folder: &File,
    source_file: &File,
    destination_name: &str,
    should_replace_if_exists: bool,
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
        | if should_replace_if_exists {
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
    information_bytes[0..4].copy_from_slice(&u32::from(should_replace_if_exists).to_ne_bytes());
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
pub(super) fn list_backed_up_ranges(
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

/// Write the old bytes of each backed-up range of `target_file` into
/// the staging file, one after another in range order from
/// `backup_start_offset_byte_count`, then sync the staging file as
/// `sync_strength` says. The one sync covers the received bytes before that
/// offset too.
fn write_backup_into_staging_file(
    target_file: &mut File,
    backed_up_ranges: &[WrittenRange],
    staging_path: &Path,
    backup_start_offset_byte_count: u64,
    sync_strength: SyncStrength,
) -> io::Result<()> {
    let mut staging_file = std::fs::OpenOptions::new().write(true).open(staging_path)?;
    let mut backup_offset_byte_count = backup_start_offset_byte_count;
    for backed_up_range in backed_up_ranges {
        copy_file_bytes(
            target_file,
            backed_up_range.start_offset_byte_count,
            backed_up_range.byte_count,
            &mut staging_file,
            backup_offset_byte_count,
        )?;
        backup_offset_byte_count += backed_up_range.byte_count;
    }
    sync_file(&staging_file, sync_strength)
}

/// Open a staging file that holds the upload and every backup range.
pub(super) fn open_verified_staging_file(
    staging_path: &Path,
    backup_start_offset_byte_count: u64,
    backed_up_ranges: &[WrittenRange],
) -> io::Result<File> {
    let staging_file = File::open(staging_path)?;
    let expected_length = backed_up_ranges
        .iter()
        .try_fold(backup_start_offset_byte_count, |offset, range| {
            offset.checked_add(range.byte_count)
        });
    if expected_length != Some(staging_file.metadata()?.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the staging file length does not match the recorded ranges",
        ));
    }
    Ok(staging_file)
}

/// Restore the old bytes and length from the verified staging file and sync the
/// target. On Windows, closing `target_file` then leaves its last write time as
/// the sync set it.
pub(super) fn restore_backed_up_bytes(
    target_file: &mut File,
    old_file_length_bytes: u64,
    staging_file: &mut File,
    backup_start_offset_byte_count: u64,
    backed_up_ranges: &[WrittenRange],
) -> io::Result<()> {
    let mut backup_offset_byte_count = backup_start_offset_byte_count;
    for backed_up_range in backed_up_ranges {
        copy_file_bytes(
            staging_file,
            backup_offset_byte_count,
            backed_up_range.byte_count,
            target_file,
            backed_up_range.start_offset_byte_count,
        )?;
        backup_offset_byte_count += backed_up_range.byte_count;
    }
    target_file.set_len(old_file_length_bytes)?;
    target_file.sync_all()?;
    #[cfg(windows)]
    keep_last_write_time_at_close(target_file)?;
    Ok(())
}

/// Write each staging range at its offset in `target_file`, set its
/// length, give it `entry_times`, and sync it as `sync_strength` says. Times
/// that the file system refuses leave a warning in the log, and the bytes stay.
/// On Windows, closing `target_file` then leaves its last write time as it is.
fn apply_in_place_ranges(
    target_file: &mut File,
    staging_file: &mut File,
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
    entry_times: EntryTimes,
    sync_strength: SyncStrength,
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
    if let Err(time_error) = set_times_of_opened_file(target_file, entry_times) {
        tracing::warn!(%time_error, "a saved file did not get the times of its edit");
    }
    sync_file(target_file, sync_strength)?;
    #[cfg(windows)]
    keep_last_write_time_at_close(target_file)?;
    Ok(())
}

/// Give the file or folder that `opened_file` holds each time that
/// `entry_times` holds. Its birth time stays.
///
/// # Errors
/// The operating system error of the call that sets the times.
#[cfg(unix)]
pub(crate) fn set_times_of_opened_file(
    opened_file: &File,
    entry_times: EntryTimes,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if entry_times.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if macos_entry_attributes::set_held_entry_times(opened_file.as_raw_fd(), entry_times)? {
        return Ok(());
    }
    let time_specs = build_time_specs(entry_times);
    // SAFETY: the descriptor is open, and `time_specs` holds two times.
    let set_result = unsafe { libc::futimens(opened_file.as_raw_fd(), time_specs.as_ptr()) };
    if set_result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Give the entry that `opened_file` holds each time that `entry_times` holds.
/// The handle needs `FILE_WRITE_ATTRIBUTES`.
///
/// # Errors
/// The operating system error of `SetFileTime`.
#[cfg(windows)]
pub(crate) fn set_times_of_opened_file(
    opened_file: &File,
    entry_times: EntryTimes,
) -> io::Result<()> {
    if entry_times.is_empty() {
        return Ok(());
    }
    let compute_system_time = |entry_time| match entry_time {
        EntryTime::Now => std::time::SystemTime::now(),
        EntryTime::UnixNanoseconds(unix_nanoseconds) => {
            let distance_from_epoch =
                std::time::Duration::from_nanos(unix_nanoseconds.unsigned_abs());
            if unix_nanoseconds < 0 {
                std::time::UNIX_EPOCH - distance_from_epoch
            } else {
                std::time::UNIX_EPOCH + distance_from_epoch
            }
        }
    };
    let mut file_times = std::fs::FileTimes::new();
    if let Some(accessed_time) = entry_times.accessed_time {
        file_times = file_times.set_accessed(compute_system_time(accessed_time));
    }
    if let Some(modified_time) = entry_times.modified_time {
        file_times = file_times.set_modified(compute_system_time(modified_time));
    }
    opened_file.set_times(file_times)
}

/// The access time and the modification time of `entry_times` for `utimensat`
/// and `futimens`.
#[cfg(unix)]
fn build_time_specs(entry_times: EntryTimes) -> [libc::timespec; 2] {
    [entry_times.accessed_time, entry_times.modified_time].map(|entry_time| match entry_time {
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        Some(EntryTime::Now) => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
        Some(EntryTime::UnixNanoseconds(unix_nanoseconds)) => build_time_spec(unix_nanoseconds),
    })
}

/// The `timespec` of a time in nanoseconds since 1970. A time before 1970 has
/// negative seconds.
#[cfg(unix)]
pub(super) fn build_time_spec(unix_nanoseconds: i64) -> libc::timespec {
    libc::timespec {
        tv_sec: unix_nanoseconds.div_euclid(1_000_000_000),
        tv_nsec: unix_nanoseconds.rem_euclid(1_000_000_000),
    }
}

/// Give the entry `entry_name` each time that `entry_times` holds. Its birth
/// time stays. A link is not followed.
///
/// # Errors
/// The mapped refusal of a time that this account may not set, and
/// [`FileServiceRefusal::NotFound`] when the name holds no entry.
#[cfg(unix)]
fn set_times_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    entry_times: EntryTimes,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    #[cfg(target_os = "macos")]
    if macos_entry_attributes::set_named_entry_times(
        change_folder.folder.as_raw_fd(),
        entry_c_string.as_ptr(),
        entry_times,
    )
    .map_err(|set_error| map_unix_change_error(&set_error))?
    {
        return Ok(());
    }
    let time_specs = build_time_specs(entry_times);
    // SAFETY: the folder handle is open, the name ends at a NUL, and
    // `time_specs` holds two times.
    let set_result = unsafe {
        libc::utimensat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            time_specs.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if set_result != 0 {
        return Err(map_unix_change_error(&io::Error::last_os_error()));
    }
    Ok(())
}

/// Give the entry `entry_name` each time that `entry_times` holds. A link is
/// not followed.
///
/// # Errors
/// The refusal of a failed open or time change.
#[cfg(windows)]
fn set_times_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    entry_times: EntryTimes,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES};
    let opened_entry_file = open_relative_to_folder(
        &change_folder.folder,
        entry_name,
        false,
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
    )?;
    set_times_of_opened_file(&opened_entry_file, entry_times).map_err(map_io_error_to_refusal)
}

/// Tell the file system not to set the last write time of `written_file`
/// again through this handle. FAT32 sets that time a second time when a
/// handle that wrote closes. `written_file` needs `FILE_WRITE_ATTRIBUTES`.
///
/// # Errors
/// The operating system error of `SetFileTime`.
#[cfg(windows)]
fn keep_last_write_time_at_close(written_file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Storage::FileSystem::SetFileTime;

    // `SetFileTime` reads this value as "do not update this time through this
    // handle".
    let kept_file_time = FILETIME {
        dwLowDateTime: u32::MAX,
        dwHighDateTime: u32::MAX,
    };
    // SAFETY: the handle is open for as long as `written_file` lives. The two
    // null pointers name times that stay, and `kept_file_time` outlives the
    // call.
    let is_time_kept = unsafe {
        SetFileTime(
            written_file.as_raw_handle(),
            std::ptr::null(),
            std::ptr::null(),
            &raw const kept_file_time,
        )
    };
    if is_time_kept == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn attributes_answer_for_path(path_names: &[String]) -> CallServeOutcome {
    match read_entry_attributes(path_names) {
        Ok((entry_name, attributes)) => CallServeOutcome::Answered(FileServiceAnswer::Attributes {
            entry_name,
            attributes,
            parent_folder: None,
        }),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    }
}

/// Serve one call that creates an entry: resolve the target, take a
/// commit permit, create the entry, and answer its attributes. The made
/// entry is recorded under `create_request_id`. `create_entry` gives the
/// attributes that it read from the handle of the entry it made, or `None`:
/// the attributes are then read at `path_names`.
///
/// An entry that stands at the path answers `Exists`, unless an earlier call
/// with `create_request_id` made it ([`CreatedEntry::is_entry_of`]): then
/// the call answers its attributes. A call with `create_request_id` waits
/// while another call with that id runs.
fn serve_create_entry_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    create_request_id: CreateRequestId,
    create_entry: impl FnOnce(
        &ChangeTarget,
    ) -> Result<Option<FileServiceAttributes>, FileServiceRefusal>,
) -> CallServeOutcome {
    let change_target = match resolve_change_target(path_names) {
        Ok(change_target) => change_target,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    let Some(_commit_permit) = write_context.commit_gate.start_commit(&[]) else {
        return CallServeOutcome::StreamEnded;
    };
    let created_entries = &write_context.created_entries;
    let earlier_entry = created_entries.start_create(create_request_id);
    let (outcome, recorded_entry) = match create_entry(&change_target) {
        Ok(created_attributes) => match created_attributes
            .map(|created_attributes| (change_target.entry_name.clone(), created_attributes))
            .map_or_else(|| read_entry_attributes(path_names), Ok)
        {
            Ok((entry_name, attributes)) => (
                CallServeOutcome::Answered(FileServiceAnswer::Attributes {
                    entry_name,
                    parent_folder: None,
                    attributes: attributes.clone(),
                }),
                Some(CreatedEntry::from_attributes(path_names, &attributes)),
            ),
            Err(refusal) => (CallServeOutcome::Refused(refusal), earlier_entry),
        },
        Err(FileServiceRefusal::Exists) => {
            let outcome = answer_created_entry(path_names, earlier_entry.as_ref())
                .unwrap_or(CallServeOutcome::Refused(FileServiceRefusal::Exists));
            (outcome, earlier_entry)
        }
        Err(refusal) => (CallServeOutcome::Refused(refusal), earlier_entry),
    };
    created_entries.end_create(create_request_id, recorded_entry);
    outcome
}

/// The attributes answer of the entry at `path_names` when it is
/// `created_entry` ([`CreatedEntry::is_entry_of`]), or `None`.
fn answer_created_entry(
    path_names: &[String],
    created_entry: Option<&CreatedEntry>,
) -> Option<CallServeOutcome> {
    let created_entry = created_entry?;
    let (entry_name, attributes) = read_entry_attributes(path_names).ok()?;
    created_entry
        .is_entry_of(path_names, &attributes)
        .then_some(CallServeOutcome::Answered(FileServiceAnswer::Attributes {
            entry_name,
            attributes,
            parent_folder: None,
        }))
}

/// Serve one `FindCreatedFile` call: the attributes of the entry that a
/// create call with `create_request_id` made at `path_names`, while it
/// stands ([`CreatedEntry::is_entry_of`]). Any other case answers
/// `NotFound`. Waits while a create call with that id runs.
pub(crate) fn serve_find_created_file_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    create_request_id: CreateRequestId,
) -> CallServeOutcome {
    if let Err(refusal) = validate_path_names(path_names, has_drive_roots()) {
        return CallServeOutcome::Refused(refusal);
    }
    let created_entry = write_context
        .created_entries
        .find_created_entry(create_request_id);
    answer_created_entry(path_names, created_entry.as_ref())
        .unwrap_or(CallServeOutcome::Refused(FileServiceRefusal::NotFound))
}

/// Serve one `CreateFile` call.
pub(crate) fn serve_create_file_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    unix_mode: u32,
    create_request_id: CreateRequestId,
) -> CallServeOutcome {
    serve_create_entry_call(
        write_context,
        path_names,
        create_request_id,
        |change_target| {
            create_file_in_change_folder(
                &change_target.change_folder,
                &change_target.entry_name,
                unix_mode,
            )
            .map(Some)
        },
    )
}

/// Serve one `CreateFolder` call.
pub(crate) fn serve_create_folder_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    unix_mode: u32,
    create_request_id: CreateRequestId,
) -> CallServeOutcome {
    serve_create_entry_call(
        write_context,
        path_names,
        create_request_id,
        |change_target| {
            create_folder_in_change_folder(
                &change_target.change_folder,
                &change_target.entry_name,
                unix_mode,
            )
            .map(|()| None)
        },
    )
}

/// The mode that the entry of `entry_stat` gets from a `SetAttributes` call
/// that asks for `requested_mode`, by the rules of
/// [`FileServiceCall::SetAttributes`](koshi_ipc::file_service::FileServiceCall::SetAttributes).
/// The mode that the viewer sees gives the mode that the entry has.
fn compute_changed_mode(entry_stat: &EntryStat, requested_mode: u32) -> u32 {
    let kept_special_bits = entry_stat.unix_mode & requested_mode & 0o7000;
    let changed_mode = (requested_mode & 0o777) | kept_special_bits;
    if changed_mode == entry_stat.account_unix_mode {
        return entry_stat.unix_mode;
    }
    changed_mode
}

/// Serve one `SetAttributes` call. An entry that already has the mode gets no
/// mode change. With `known_version`, another entry at the path answers
/// `Changed`.
///
/// A mode for a link, a socket, a FIFO or a device answers `PermissionDenied`,
/// and so does a mode that adds a set-user-id, set-group-id or sticky bit.
pub(crate) fn serve_set_attributes_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    known_version: Option<&str>,
    unix_mode: Option<u32>,
    entry_times: EntryTimes,
) -> WriteCallOutcome {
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
    let is_other_entry = known_version
        .is_some_and(|known_version| !is_version_of_entry(known_version, &entry_stat.identity_key));
    if is_other_entry {
        return refused_write(FileServiceRefusal::Changed);
    }
    let can_take_mode = matches!(
        entry_stat.entry_kind,
        FileEntryKind::RegularFile | FileEntryKind::Directory
    );
    if unix_mode.is_some() && !can_take_mode {
        return refused_write(FileServiceRefusal::PermissionDenied);
    }
    let commit_permit = match write_context.start_entry_commit(&[&entry_stat]) {
        Ok(permit) => permit,
        Err(outcome) => return WriteCallOutcome::from_uncommitted(outcome),
    };
    let outcome = match set_verified_entry_attributes(
        &change_target,
        &entry_stat.identity_key,
        unix_mode,
        entry_times,
    ) {
        Ok(answer) => CallServeOutcome::Answered(answer),
        Err(refusal) => CallServeOutcome::Refused(refusal),
    };
    WriteCallOutcome {
        outcome,
        staging_path_to_delete_after_answer: None,
        commit_permit: Some(commit_permit),
    }
}

/// Look at the entry again, set its mode, then its times, and answer its
/// attributes.
fn set_verified_entry_attributes(
    change_target: &ChangeTarget,
    identity_key: &str,
    requested_mode: Option<u32>,
    entry_times: EntryTimes,
) -> Result<FileServiceAnswer, FileServiceRefusal> {
    let change_folder = &change_target.change_folder;
    let entry_name = &change_target.entry_name;
    let look_again = || verify_entry_unchanged(change_folder, entry_name, identity_key, None);
    let previous_stat = look_again()?;
    if let Some(requested_mode) = requested_mode {
        let has_new_special_bit = requested_mode & 0o7000 & !previous_stat.unix_mode != 0;
        if has_new_special_bit {
            return Err(FileServiceRefusal::PermissionDenied);
        }
        let changed_mode = compute_changed_mode(&previous_stat, requested_mode);
        if changed_mode != previous_stat.unix_mode {
            set_mode_in_change_folder(change_folder, entry_name, &previous_stat, changed_mode)?;
        }
    }
    let has_same_content = |entry_stat: &EntryStat| {
        entry_stat.file_length_bytes == previous_stat.file_length_bytes
            && entry_stat.modified_time_unix_ns == previous_stat.modified_time_unix_ns
    };
    let mut current_stat = look_again()?;
    let mut is_content_unchanged = has_same_content(&current_stat);
    if !entry_times.is_empty() {
        set_times_in_change_folder(change_folder, entry_name, entry_times)?;
        current_stat = look_again()?;
        is_content_unchanged &= match entry_times.modified_time {
            Some(_) => current_stat.file_length_bytes == previous_stat.file_length_bytes,
            None => has_same_content(&current_stat),
        };
    }
    Ok(FileServiceAnswer::AttributesSet {
        attributes: current_stat.attributes(),
        replaced_version: is_content_unchanged.then_some(previous_stat.file_version),
    })
}

/// Set the permission bits of the entry `entry_name`, which `entry_stat`
/// describes, through a handle on it. A link is not followed.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] when the name holds no entry, another entry,
/// or the entry with another mode than `entry_stat` has. No mode changes then.
#[cfg(unix)]
fn set_mode_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    entry_stat: &EntryStat,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let opened_descriptor = unsafe {
        libc::openat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            MODE_CHANGE_ACCESS
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_NOCTTY
                | libc::O_CLOEXEC,
        )
    };
    if opened_descriptor < 0 {
        let open_error = io::Error::last_os_error();
        return match open_error.raw_os_error() {
            Some(libc::ENOENT | libc::ELOOP) => Err(FileServiceRefusal::Changed),
            #[cfg(target_os = "macos")]
            Some(libc::EACCES) => set_mode_by_file_number(entry_stat, unix_mode),
            _ => Err(map_unix_change_error(&open_error)),
        };
    }
    // SAFETY: the descriptor is a new owned descriptor.
    let opened_entry_file = unsafe { File::from_raw_fd(opened_descriptor) };
    replace_mode_of_held_entry(
        &opened_entry_file,
        &entry_stat.identity_key,
        entry_stat.unix_mode,
        unix_mode,
    )
}

/// Set the mode of the entry that `held_file` holds to `unix_mode`.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] when the entry has another identity than
/// `identity_key`, or another mode than `replaced_mode`. No mode changes then.
fn replace_mode_of_held_entry(
    held_file: &File,
    identity_key: &str,
    replaced_mode: u32,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    let held_stat = stat_held_file(held_file)?;
    if held_stat.identity_key != identity_key || held_stat.unix_mode != replaced_mode {
        return Err(FileServiceRefusal::Changed);
    }
    set_mode_of_opened_entry(held_file, unix_mode)
}

/// The access that a mode change opens an entry with. `O_PATH` opens an entry
/// that this account cannot read.
#[cfg(any(target_os = "linux", target_os = "android"))]
const MODE_CHANGE_ACCESS: libc::c_int = libc::O_PATH;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const MODE_CHANGE_ACCESS: libc::c_int = libc::O_RDONLY;

/// Set the permission bits of the entry that `opened_entry_file` holds, through
/// its `/proc/self/fd` link. The handle can be an `O_PATH` handle.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn set_mode_of_opened_entry(
    opened_entry_file: &File,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        format!("/proc/self/fd/{}", opened_entry_file.as_raw_fd()),
        std::fs::Permissions::from_mode(unix_mode),
    )
    .map_err(|mode_error| map_unix_change_error(&mode_error))
}

/// Set the permission bits of the entry that `opened_entry_file` holds.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn set_mode_of_opened_entry(
    opened_entry_file: &File,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    use std::os::unix::fs::PermissionsExt;
    opened_entry_file
        .set_permissions(std::fs::Permissions::from_mode(unix_mode))
        .map_err(|mode_error| map_unix_change_error(&mode_error))
}

/// Make the file that `opened_entry_file` holds read-only when `unix_mode`
/// holds no write bit, and writable when it holds one. The handle needs
/// `FILE_WRITE_ATTRIBUTES`.
#[cfg(windows)]
fn set_mode_of_opened_entry(
    opened_entry_file: &File,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    let mut permissions = opened_entry_file
        .metadata()
        .map_err(map_io_error_to_refusal)?
        .permissions();
    permissions.set_readonly(unix_mode & 0o222 == 0);
    opened_entry_file
        .set_permissions(permissions)
        .map_err(map_io_error_to_refusal)
}

#[cfg(not(any(unix, windows)))]
fn set_mode_of_opened_entry(
    _opened_entry_file: &File,
    _unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no mode change on this platform".to_string(),
    })
}

/// Set the permission bits of the entry of `entry_stat` through the path
/// `/.vol/<volume number>/<file number>`, which names that entry under any name
/// it has. It takes an entry that this account cannot read.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] when the entry is gone.
#[cfg(target_os = "macos")]
fn set_mode_by_file_number(
    entry_stat: &EntryStat,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        format!(
            "/.vol/{}/{}",
            entry_stat.volume_number, entry_stat.file_number
        ),
        std::fs::Permissions::from_mode(unix_mode),
    )
    .map_err(|mode_error| {
        if super::is_vanished_entry_error(&mode_error) {
            FileServiceRefusal::Changed
        } else {
            map_unix_change_error(&mode_error)
        }
    })
}

/// Make the file `entry_name` read-only when `unix_mode` holds no write bit,
/// and writable when it holds one. A folder does not change.
#[cfg(windows)]
fn set_mode_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    entry_stat: &EntryStat,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES};
    let is_read_only = entry_stat.unix_mode & 0o222 == 0;
    let should_be_read_only = unix_mode & 0o222 == 0;
    if entry_stat.entry_kind == FileEntryKind::Directory || is_read_only == should_be_read_only {
        return Ok(());
    }
    let opened_file = open_relative_to_folder(
        &change_folder.folder,
        entry_name,
        false,
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
    )?;
    replace_mode_of_held_entry(
        &opened_file,
        &entry_stat.identity_key,
        entry_stat.unix_mode,
        unix_mode,
    )
}

#[cfg(not(any(unix, windows)))]
fn set_mode_in_change_folder(
    _change_folder: &ChangeFolder,
    _entry_name: &str,
    _entry_stat: &EntryStat,
    _unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no mode change on this platform".to_string(),
    })
}

/// Serve one `CreateLink` call.
pub(crate) fn serve_create_link_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    link_target: &CreatedLinkTarget,
    create_request_id: CreateRequestId,
) -> CallServeOutcome {
    if let Err(refusal) = validate_path_names(path_names, has_drive_roots()) {
        return CallServeOutcome::Refused(refusal);
    }
    let (target_text, resolved_absolute_names) =
        match resolve_link_target_text(&parent_path_names(path_names), link_target) {
            Ok(resolved) => resolved,
            Err(refusal) => return CallServeOutcome::Refused(refusal),
        };
    serve_create_entry_call(
        write_context,
        path_names,
        create_request_id,
        |change_target| {
            create_link_in_change_folder(
                &change_target.change_folder,
                &change_target.entry_name,
                &target_text,
                resolved_absolute_names.as_deref(),
            )
            .map(|()| None)
        },
    )
}

#[cfg(unix)]
fn create_file_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    unix_mode: u32,
) -> Result<FileServiceAttributes, FileServiceRefusal> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let created_descriptor = unsafe {
        libc::openat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            unix_mode & 0o777,
        )
    };
    if created_descriptor < 0 {
        return Err(map_unix_change_error(&io::Error::last_os_error()));
    }
    // SAFETY: the descriptor is a new owned descriptor.
    let created_file = unsafe { File::from_raw_fd(created_descriptor) };
    Ok(stat_held_file(&created_file)?.attributes())
}

#[cfg(windows)]
fn create_file_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    _unix_mode: u32,
) -> Result<FileServiceAttributes, FileServiceRefusal> {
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
    Ok(stat_held_file(&created_file)?.attributes())
}

#[cfg(unix)]
fn create_folder_in_change_folder(
    change_folder: &ChangeFolder,
    entry_name: &str,
    unix_mode: u32,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let mkdir_result = unsafe {
        libc::mkdirat(
            change_folder.folder.as_raw_fd(),
            entry_c_string.as_ptr(),
            (unix_mode & 0o777) as libc::mode_t,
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
    _unix_mode: u32,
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
    _unix_mode: u32,
) -> Result<FileServiceAttributes, FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no file create on this platform".to_string(),
    })
}

#[cfg(not(any(unix, windows)))]
fn create_folder_in_change_folder(
    _change_folder: &ChangeFolder,
    _entry_name: &str,
    _unix_mode: u32,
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

/// Serve one `Delete` call. The entry goes only while it still is the one
/// that this call found, at `deleted_version`, looked at after the commit
/// permit. Without `deleted_version`, an empty folder goes at any version, and
/// every other entry answers `NotFolder`.
pub(crate) fn serve_delete_call(
    write_context: &FileServiceWriteContext,
    path_names: &[String],
    deleted_version: Option<&str>,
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
    if deleted_version.is_none() && entry_stat.entry_kind != FileEntryKind::Directory {
        return CallServeOutcome::Refused(FileServiceRefusal::NotFolder);
    }
    let _commit_permit = match write_context.start_entry_commit(&[&entry_stat]) {
        Ok(permit) => permit,
        Err(outcome) => return outcome,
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
    deleted_version: Option<&str>,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_stat = verify_entry_unchanged(
        &change_target.change_folder,
        &change_target.entry_name,
        identity_key,
        deleted_version,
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
    deleted_version: Option<&str>,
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
    let is_at_deleted_version =
        deleted_version.is_none_or(|deleted_version| entry_stat.file_version == deleted_version);
    if entry_stat.identity_key != identity_key || !is_at_deleted_version {
        return Err(FileServiceRefusal::Changed);
    }
    mark_opened_file_for_delete(&opened_entry)
        .map_err(|delete_error| map_windows_delete_error(&delete_error))
}

#[cfg(not(any(unix, windows)))]
fn delete_verified_entry(
    _change_target: &ChangeTarget,
    _identity_key: &str,
    _deleted_version: Option<&str>,
) -> Result<(), FileServiceRefusal> {
    Err(FileServiceRefusal::IoError {
        error_detail: "no delete on this platform".to_string(),
    })
}

/// Serve one `Rename` call. With `replaced_version`, the destination
/// must stand at that version and is replaced; without it, a standing
/// destination answers `Exists`, unless it is the source itself under
/// another case. With `source_identity_key`, another entry at the source path
/// answers `Changed`. Both entries are looked at again after the commit
/// permit. If the source name still holds the source entry after the
/// rename, the call answers `RenameUnsupportedByFileSystem`.
pub(crate) fn serve_rename_call(
    write_context: &FileServiceWriteContext,
    from_path_names: &[String],
    to_path_names: &[String],
    replaced_version: Option<&str>,
    source_identity_key: Option<&str>,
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
    if source_identity_key.is_some_and(|identity_key| identity_key != source_stat.identity_key) {
        return CallServeOutcome::Refused(FileServiceRefusal::Changed);
    }
    let destination_stat = match find_entry_in_change_folder(
        &destination_target.change_folder,
        &destination_target.entry_name,
    ) {
        Ok(entry_stat) => Some(entry_stat),
        Err(FileServiceRefusal::NotFound) => None,
        Err(refusal) => return CallServeOutcome::Refused(refusal),
    };
    if replaced_version.is_some() && destination_stat.is_none() {
        return CallServeOutcome::Refused(FileServiceRefusal::NotFound);
    }
    let permit = match &destination_stat {
        Some(destination) => write_context.start_entry_commit(&[&source_stat, destination]),
        None => write_context.start_entry_commit(&[&source_stat]),
    };
    let _commit_permit = match permit {
        Ok(permit) => permit,
        Err(outcome) => return outcome,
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
        should_replace_destination: replaced_version.is_some(),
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
    should_replace_destination: bool,
}

/// Rename the source entry to the destination name.
///
/// With `should_replace_destination`, one `renameat` replaces a standing
/// destination.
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
    if rename_request.should_replace_destination {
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
/// 4. Sync the folder of the removed name, then delete the journal
///    record. The record stays when both names still stand, or when the
///    sync fails.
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
        source_identity: RecordedFileIdentity::from_entry_stat(rename_request.source_stat),
    };
    write_journal
        .record_write_step(&write_id, &record_step, SyncStrength::Durable)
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
    let retire_record_after_sync = |changed_folder: &ChangeFolder| {
        if let Err(retire_error) = sync_change_folder(changed_folder)
            .and_then(|()| write_journal.delete_write_record(&write_id))
        {
            tracing::warn!(%retire_error, "the record of a rename could not be retired");
        }
    };
    // SAFETY: the folder handle is open and the name ends at a NUL.
    let unlink_result =
        unsafe { libc::unlinkat(source_folder.folder.as_raw_fd(), from_c_string.as_ptr(), 0) };
    if unlink_result == 0 {
        retire_record_after_sync(source_folder);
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
        retire_record_after_sync(destination_folder);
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
        rename_request.should_replace_destination,
    );
    let Err(status) = rename_status else {
        return Ok(());
    };
    let refusal = map_open_status_to_refusal(status);
    if refusal != FileServiceRefusal::Exists || rename_request.should_replace_destination {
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
