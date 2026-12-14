//! File service change watches: the router-wide watch registry with
//! its watch limit and eviction, and the watch stream of each
//! connection.
//!
//! The registry holds one system watcher for the whole router and one
//! system watch per folder, whatever the number of connections that
//! watch it. Each connection that watches a folder holds its own watch
//! number for it. A listing installs a folder's watch before it reads
//! the folder, so every change after the read reaches the watch
//! stream. A change record can arrive before the `FolderListed` answer
//! that names its watch number.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};

use koshi_ipc::file_service::{
    write_file_service_record, EntryChangeKind, FileServiceAttributes, FileServiceWatchRecord,
};
use koshi_ipc::forward_stream::StreamSocket;
use notify::event::{Flag, MetadataKind, ModifyKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, WatchPathConfig, Watcher};

use super::{resolve_entry_path, stat_entry, FileServiceCallServer};

#[cfg(test)]
mod tests;

/// How many changes one connection queues before the queue reads lost.
pub(crate) const MAX_QUEUED_CHANGE_COUNT: usize = 4096;

/// The most watches one router holds on Windows: 1024.
#[cfg(windows)]
pub(crate) const WINDOWS_WATCH_LIMIT: usize = 1024;

/// How many folders one install batch of a listing opens and watches.
pub(crate) const MAX_WATCH_INSTALL_BATCH_FOLDER_COUNT: usize = 64;

/// Whether a folder watch is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchInstallState {
    /// A listing installs the system watch.
    Installing,
    /// The system watch stands.
    Active,
}

/// One folder watch of the registry: one system watch and the watch
/// number of each connection that watches the folder.
struct FolderWatch {
    watch_path: PathBuf,
    canonical_watch_path: Option<PathBuf>,
    listing_sequence: u64,
    install_state: WatchInstallState,
    watch_number_by_connection_number: HashMap<u64, u64>,
}

/// The registry state of all watches of one router.
struct WatchRegistryState {
    next_watch_number: u64,
    next_listing_sequence: u64,
    next_connection_number: u64,
    folder_watch_by_folder_names: HashMap<Vec<String>, FolderWatch>,
    folder_names_by_watch_path: HashMap<PathBuf, Vec<String>>,
    folder_names_by_listing_sequence: BTreeMap<u64, Vec<String>>,
    change_queue_by_connection_number: HashMap<u64, Arc<ConnectionChangeQueue>>,
    unwatched_watch_paths: Vec<PathBuf>,
}

/// The router-wide registry of file service change watches.
pub(crate) struct FileServiceWatchRegistry {
    watch_limit: usize,
    registry_state: Mutex<WatchRegistryState>,
    install_finished: Condvar,
    /// The system watcher, made by the first install. The registry
    /// lock is never held while this lock is taken.
    system_watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// How many `update_paths` batches the registry ran.
    #[cfg(test)]
    pub(crate) update_paths_call_count: std::sync::atomic::AtomicUsize,
}

/// One queued change of one connection.
pub(crate) enum QueuedChange {
    Entry {
        watch_number: u64,
        folder_path_names: Vec<String>,
        entry_name: String,
        change_kind: EntryChangeKind,
    },
    WatchEnded {
        watch_number: u64,
        folder_path_names: Vec<String>,
    },
}

/// The queue state of one connection.
struct ChangeQueueState {
    queued_changes: VecDeque<QueuedChange>,
    has_lost_changes: bool,
    is_ended: bool,
}

/// The change queue of one connection, fed by the system watcher and
/// drained by the connection's writer thread.
pub(crate) struct ConnectionChangeQueue {
    queue_state: Mutex<ChangeQueueState>,
    changed: Condvar,
}

impl ConnectionChangeQueue {
    fn new() -> ConnectionChangeQueue {
        ConnectionChangeQueue {
            queue_state: Mutex::new(ChangeQueueState {
                queued_changes: VecDeque::new(),
                has_lost_changes: false,
                is_ended: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, ChangeQueueState> {
        self.queue_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    /// Queue one change. A full queue clears and reads lost.
    fn push_change(&self, queued_change: QueuedChange) {
        let mut queue_state = self.lock_queue();
        if queue_state.is_ended {
            return;
        }
        if queue_state.queued_changes.len() >= MAX_QUEUED_CHANGE_COUNT {
            queue_state.queued_changes.clear();
            queue_state.has_lost_changes = true;
        } else {
            queue_state.queued_changes.push_back(queued_change);
        }
        drop(queue_state);
        self.changed.notify_all();
    }

    fn mark_lost(&self) {
        let mut queue_state = self.lock_queue();
        if queue_state.is_ended {
            return;
        }
        queue_state.queued_changes.clear();
        queue_state.has_lost_changes = true;
        drop(queue_state);
        self.changed.notify_all();
    }

    fn mark_ended(&self) {
        self.lock_queue().is_ended = true;
        self.changed.notify_all();
    }
}

/// The watches of one connection, as its call server holds them while
/// its watch stream stands.
pub(crate) struct ConnectionWatches {
    pub(crate) connection_number: u64,
    change_queue: Arc<ConnectionChangeQueue>,
}

/// A folder watch an eviction or a stream end removed: the system
/// watch to drop and the watch numbers that end with it.
struct RemovedFolderWatch {
    folder_path_names: Vec<String>,
    watch_path: PathBuf,
    ended_watch_numbers: Vec<(u64, u64)>,
}

/// One folder of an install batch this listing installs.
struct WatchReservation {
    result_index: usize,
    folder_path_names: Vec<String>,
    watch_path: PathBuf,
}

fn lock_registry(
    registry_state: &Mutex<WatchRegistryState>,
) -> std::sync::MutexGuard<'_, WatchRegistryState> {
    registry_state
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// Build the watch registry of one router with the computed limit.
pub(crate) fn create_watch_registry() -> Arc<FileServiceWatchRegistry> {
    create_watch_registry_with_limit(compute_router_watch_limit())
}

/// Build a watch registry that holds at most `watch_limit` folder
/// watches.
pub(crate) fn create_watch_registry_with_limit(
    watch_limit: usize,
) -> Arc<FileServiceWatchRegistry> {
    Arc::new(FileServiceWatchRegistry {
        watch_limit,
        registry_state: Mutex::new(WatchRegistryState {
            next_watch_number: 1,
            next_listing_sequence: 1,
            next_connection_number: 1,
            folder_watch_by_folder_names: HashMap::new(),
            folder_names_by_watch_path: HashMap::new(),
            folder_names_by_listing_sequence: BTreeMap::new(),
            change_queue_by_connection_number: HashMap::new(),
            unwatched_watch_paths: Vec::new(),
        }),
        install_finished: Condvar::new(),
        system_watcher: Mutex::new(None),
        #[cfg(test)]
        update_paths_call_count: std::sync::atomic::AtomicUsize::new(0),
    })
}

/// The router-wide watch limit of this machine.
#[allow(clippy::needless_return)]
pub(crate) fn compute_router_watch_limit() -> usize {
    #[cfg(target_os = "linux")]
    {
        return match std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches") {
            Ok(limit_text) => match limit_text.trim().parse::<u64>() {
                Ok(limit_count) => (limit_count / 2) as usize,
                Err(_) => {
                    tracing::warn!(
                        "the inotify watch limit cannot be read; no change watches stand"
                    );
                    0
                }
            },
            Err(_) => {
                tracing::warn!("the inotify watch limit cannot be read; no change watches stand");
                0
            }
        };
    }
    #[cfg(target_os = "macos")]
    {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the limit storage is writable and sized for the call.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
            return 0;
        }
        return (limits.rlim_cur / 12) as usize;
    }
    #[cfg(windows)]
    {
        return WINDOWS_WATCH_LIMIT;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        0
    }
}

/// Raise the macOS soft open-file limit to min(10240, hard).
/// Answers the limit before the raise.
#[cfg(target_os = "macos")]
pub(crate) fn raise_open_file_soft_limit() -> Option<libc::rlimit> {
    let mut current_limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the limit storage is writable and sized for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current_limit) } != 0 {
        return None;
    }
    let original_limit = current_limit;
    let raised_cur = 10240u64.min(current_limit.rlim_max);
    if current_limit.rlim_cur < raised_cur {
        let raised_limit = libc::rlimit {
            rlim_cur: raised_cur,
            rlim_max: current_limit.rlim_max,
        };
        // SAFETY: the raised limit stays at or below the hard limit.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised_limit) } != 0 {
            return Some(original_limit);
        }
    }
    Some(original_limit)
}

/// The Linux file system magic of ext2, ext3 and ext4.
#[cfg(target_os = "linux")]
const EXT4_SUPER_MAGIC_NUMBER: u32 = 0xEF53;

/// The Linux file system magic of XFS.
#[cfg(target_os = "linux")]
const XFS_SUPER_MAGIC_NUMBER: u32 = 0x5846_5342;

/// The Linux file system magic of Btrfs.
#[cfg(target_os = "linux")]
const BTRFS_SUPER_MAGIC_NUMBER: u32 = 0x9123_683E;

/// The Linux file system magic of F2FS.
#[cfg(target_os = "linux")]
const F2FS_SUPER_MAGIC_NUMBER: u32 = 0xF2F5_2010;

/// The Linux file system magic of tmpfs.
#[cfg(target_os = "linux")]
const TMPFS_MAGIC_NUMBER: u32 = 0x0102_1994;

/// The Linux file system magic of ZFS.
#[cfg(target_os = "linux")]
const ZFS_SUPER_MAGIC_NUMBER: u32 = 0x2fc1_2fc1;

/// Whether one Linux file system type is trusted for watches.
#[cfg(target_os = "linux")]
fn is_trusted_linux_file_system_type(file_system_type: u32) -> bool {
    matches!(
        file_system_type,
        EXT4_SUPER_MAGIC_NUMBER
            | XFS_SUPER_MAGIC_NUMBER
            | BTRFS_SUPER_MAGIC_NUMBER
            | F2FS_SUPER_MAGIC_NUMBER
            | TMPFS_MAGIC_NUMBER
            | ZFS_SUPER_MAGIC_NUMBER
    )
}

/// Whether macOS file system flags name a local file system.
#[cfg(target_os = "macos")]
fn is_trusted_macos_file_system_flags(file_system_flags: u32) -> bool {
    file_system_flags as u64 & libc::MNT_LOCAL as u64 != 0
}

/// Whether one Windows drive type is trusted for watches.
#[cfg(windows)]
fn is_trusted_windows_drive_type(drive_type: u32) -> bool {
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE,
    };
    matches!(drive_type, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK)
}

/// Whether the file system of one opened folder is trusted for watches.
#[allow(clippy::needless_return)]
pub(crate) fn is_file_system_trusted(
    folder_file: &std::fs::File,
    folder_path_names: &[String],
) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an all-zero `statfs` is a valid empty result buffer.
        let mut volume_stats = unsafe { std::mem::zeroed::<libc::statfs>() };
        // SAFETY: the handle is open and the stats block is writable storage.
        if unsafe { libc::fstatfs(folder_file.as_raw_fd(), &mut volume_stats) } != 0 {
            return false;
        }
        let _ = folder_path_names;
        return is_trusted_linux_file_system_type(volume_stats.f_type as u32);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an all-zero `statfs` is a valid empty result buffer.
        let mut volume_stats = unsafe { std::mem::zeroed::<libc::statfs>() };
        // SAFETY: the handle is open and the stats block is writable storage.
        if unsafe { libc::fstatfs(folder_file.as_raw_fd(), &mut volume_stats) } != 0 {
            return false;
        }
        let _ = folder_path_names;
        return is_trusted_macos_file_system_flags(volume_stats.f_flags as u32);
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let _ = folder_file;
        let Some(drive_name) = folder_path_names.first() else {
            return false;
        };
        let drive_letter = drive_name.chars().next().unwrap_or('C');
        let root_wide: Vec<u16> = format!("{drive_letter}:\\")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: the wide string ends at a NUL inside its vector.
        let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
        return is_trusted_windows_drive_type(drive_type);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (folder_file, folder_path_names);
        false
    }
}

/// The path the watcher watches for one folder: names from a root.
pub(crate) fn build_watch_path(folder_path_names: &[String]) -> PathBuf {
    #[cfg(windows)]
    {
        let drive_letter = folder_path_names
            .first()
            .and_then(|name| name.chars().next())
            .unwrap_or('C');
        let rest_names = if folder_path_names.len() > 1 {
            &folder_path_names[1..]
        } else {
            &[][..]
        };
        if rest_names.is_empty() {
            return PathBuf::from(format!("\\\\?\\{drive_letter}:\\"));
        }
        PathBuf::from(format!("\\\\?\\{drive_letter}:\\{}", rest_names.join("\\")))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(format!("/{}", folder_path_names.join("/")))
    }
}

/// Whether the folder at `watch_path` is the folder `folder_file`
/// holds.
#[allow(clippy::needless_return)]
fn is_same_folder(watch_path: &Path, folder_path_names: &[String], folder_file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = folder_path_names;
        let (Ok(path_metadata), Ok(folder_metadata)) = (
            std::fs::symlink_metadata(watch_path),
            folder_file.metadata(),
        ) else {
            return false;
        };
        return path_metadata.dev() == folder_metadata.dev()
            && path_metadata.ino() == folder_metadata.ino();
    }
    #[cfg(windows)]
    {
        let _ = watch_path;
        let (Ok(expected_stat), Ok(resolved)) = (
            super::windows_entry_stat_of_file(folder_file),
            resolve_entry_path(folder_path_names),
        ) else {
            return false;
        };
        return stat_entry(&resolved)
            .is_ok_and(|actual_stat| actual_stat.identity_key == expected_stat.identity_key);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (watch_path, folder_path_names, folder_file);
        false
    }
}

impl FolderWatch {
    fn list_watch_paths(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.watch_path).chain(self.canonical_watch_path.iter())
    }
}

impl WatchRegistryState {
    fn take_watch_number(&mut self) -> u64 {
        let watch_number = self.next_watch_number;
        self.next_watch_number += 1;
        watch_number
    }

    fn take_listing_sequence(&mut self) -> u64 {
        let listing_sequence = self.next_listing_sequence;
        self.next_listing_sequence += 1;
        listing_sequence
    }

    /// Give a folder watch a new listing sequence.
    fn refresh_listing_sequence(&mut self, folder_path_names: &[String]) {
        let new_listing_sequence = self.take_listing_sequence();
        let Some(folder_watch) = self.folder_watch_by_folder_names.get_mut(folder_path_names)
        else {
            return;
        };
        let old_listing_sequence = folder_watch.listing_sequence;
        folder_watch.listing_sequence = new_listing_sequence;
        self.folder_names_by_listing_sequence
            .remove(&old_listing_sequence);
        self.folder_names_by_listing_sequence
            .insert(new_listing_sequence, folder_path_names.to_vec());
    }

    /// Remove one folder watch from every map. Answers what the caller
    /// unwatches and tells.
    fn remove_folder_watch(&mut self, folder_path_names: &[String]) -> Option<RemovedFolderWatch> {
        let folder_watch = self
            .folder_watch_by_folder_names
            .remove(folder_path_names)?;
        for watch_path in folder_watch.list_watch_paths() {
            self.folder_names_by_watch_path.remove(watch_path);
        }
        self.folder_names_by_listing_sequence
            .remove(&folder_watch.listing_sequence);
        Some(RemovedFolderWatch {
            folder_path_names: folder_path_names.to_vec(),
            watch_path: folder_watch.watch_path,
            ended_watch_numbers: folder_watch
                .watch_number_by_connection_number
                .into_iter()
                .collect(),
        })
    }

    /// Remove one connection's watch number from every folder watch.
    /// Answers the folder watches no connection watches any more.
    fn remove_connection_watches(&mut self, connection_number: u64) -> Vec<RemovedFolderWatch> {
        let emptied_folder_names: Vec<Vec<String>> = self
            .folder_watch_by_folder_names
            .iter_mut()
            .filter_map(|(folder_path_names, folder_watch)| {
                folder_watch
                    .watch_number_by_connection_number
                    .remove(&connection_number)?;
                let is_emptied = folder_watch.watch_number_by_connection_number.is_empty()
                    && folder_watch.install_state == WatchInstallState::Active;
                is_emptied.then(|| folder_path_names.clone())
            })
            .collect();
        emptied_folder_names
            .iter()
            .filter_map(|folder_path_names| self.remove_folder_watch(folder_path_names))
            .collect()
    }

    /// The active folder watch listed longest ago, among the folder
    /// watches listed before `listing_start_sequence`.
    fn find_eviction_victim(&self, listing_start_sequence: u64) -> Option<Vec<String>> {
        self.folder_names_by_listing_sequence
            .range(..listing_start_sequence)
            .map(|(_listing_sequence, folder_path_names)| folder_path_names)
            .find(|folder_path_names| {
                self.folder_watch_by_folder_names
                    .get(*folder_path_names)
                    .is_some_and(|folder_watch| {
                        folder_watch.install_state == WatchInstallState::Active
                    })
            })
            .cloned()
    }
}

impl FileServiceWatchRegistry {
    /// The listing sequence the next listing of the registry starts at.
    /// No folder watch listed from it on is evicted for that listing.
    pub(crate) fn take_listing_start_sequence(&self) -> u64 {
        lock_registry(&self.registry_state).next_listing_sequence
    }

    /// Register one connection's change queue and give it a number.
    fn register_connection(&self) -> ConnectionWatches {
        let change_queue = Arc::new(ConnectionChangeQueue::new());
        let mut registry_state = lock_registry(&self.registry_state);
        let connection_number = registry_state.next_connection_number;
        registry_state.next_connection_number += 1;
        registry_state
            .change_queue_by_connection_number
            .insert(connection_number, Arc::clone(&change_queue));
        ConnectionWatches {
            connection_number,
            change_queue,
        }
    }

    /// Remove one connection, its change queue and its watch numbers.
    /// Drops every system watch no other connection holds.
    fn end_connection(&self, connection_number: u64) {
        let removed_folder_watches = {
            let mut registry_state = lock_registry(&self.registry_state);
            registry_state
                .change_queue_by_connection_number
                .remove(&connection_number);
            registry_state.remove_connection_watches(connection_number)
        };
        self.unwatch_folder_watches(&removed_folder_watches);
    }

    /// Remove every watch number of one connection and clear its queue,
    /// under one registry lock, so that no change of a removed watch
    /// reaches the queue after the clear.
    fn drop_lost_connection_watches(&self, connection_watches: &ConnectionWatches) {
        let removed_folder_watches = {
            let mut registry_state = lock_registry(&self.registry_state);
            let removed_folder_watches =
                registry_state.remove_connection_watches(connection_watches.connection_number);
            connection_watches
                .change_queue
                .lock_queue()
                .queued_changes
                .clear();
            removed_folder_watches
        };
        self.unwatch_folder_watches(&removed_folder_watches);
    }

    /// Queue `WatchEnded` to every connection that watched one of the
    /// removed folder watches.
    fn queue_watch_ended_locked(
        registry_state: &WatchRegistryState,
        removed_folder_watches: &[RemovedFolderWatch],
    ) {
        for removed_folder_watch in removed_folder_watches {
            for (connection_number, watch_number) in &removed_folder_watch.ended_watch_numbers {
                if let Some(change_queue) = registry_state
                    .change_queue_by_connection_number
                    .get(connection_number)
                {
                    change_queue.push_change(QueuedChange::WatchEnded {
                        watch_number: *watch_number,
                        folder_path_names: removed_folder_watch.folder_path_names.clone(),
                    });
                }
            }
        }
    }

    /// Drop the system watch of each removed folder watch.
    fn unwatch_folder_watches(&self, removed_folder_watches: &[RemovedFolderWatch]) {
        if removed_folder_watches.is_empty() {
            return;
        }
        let mut system_watcher = self
            .system_watcher
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if let Some(system_watcher) = system_watcher.as_mut() {
            for removed_folder_watch in removed_folder_watches {
                let _ = system_watcher.unwatch(&removed_folder_watch.watch_path);
            }
        }
    }

    /// Give `connection_number` a watch number on an active folder
    /// watch, keeping the one it holds, and refresh its listing
    /// sequence.
    fn subscribe_connection_locked(
        registry_state: &mut WatchRegistryState,
        folder_path_names: &[String],
        connection_number: u64,
    ) -> Option<u64> {
        let held_watch_number = registry_state
            .folder_watch_by_folder_names
            .get(folder_path_names)?
            .watch_number_by_connection_number
            .get(&connection_number)
            .copied();
        let watch_number = match held_watch_number {
            Some(watch_number) => watch_number,
            None => {
                let watch_number = registry_state.take_watch_number();
                registry_state
                    .folder_watch_by_folder_names
                    .get_mut(folder_path_names)?
                    .watch_number_by_connection_number
                    .insert(connection_number, watch_number);
                watch_number
            }
        };
        registry_state.refresh_listing_sequence(folder_path_names);
        Some(watch_number)
    }

    /// Watch each folder of one install batch of a listing for the
    /// connection of `server`. Each folder comes with its open handle.
    /// Answers one watch number, or `None`, per folder in order.
    ///
    /// A folder gets `None` when no watch stream stands, the file system
    /// is not trusted, the limit is 0, the limit is full of folders the
    /// same listing watches, the system watch fails, or the watched path
    /// is not the open folder. At a full limit, the active folder
    /// watch listed longest ago before this listing ends, and every
    /// connection that held it gets `WatchEnded`.
    ///
    /// The call runs the batch in one system watcher update. A folder
    /// another listing installs is waited for after this batch stands.
    pub(crate) fn add_folder_watches(
        self: &Arc<Self>,
        server: &FileServiceCallServer,
        folders: &[(Vec<String>, &File)],
        listing_start_sequence: u64,
    ) -> Vec<Option<u64>> {
        let mut watch_numbers: Vec<Option<u64>> = vec![None; folders.len()];
        let connection_number = {
            let watch_slot = server
                .connection_watch_slot
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            match watch_slot.as_ref() {
                Some(connection_watches) => connection_watches.connection_number,
                None => return watch_numbers,
            }
        };
        let is_trusted_by_index: Vec<bool> = folders
            .iter()
            .map(|(folder_path_names, folder_file)| {
                is_file_system_trusted(folder_file, folder_path_names)
            })
            .collect();
        let mut reservations: Vec<WatchReservation> = Vec::new();
        let mut waiting_indexes: Vec<usize> = Vec::new();
        let evicted_folder_watches = {
            let mut registry_state = lock_registry(&self.registry_state);
            let mut evicted_folder_watches: Vec<RemovedFolderWatch> = Vec::new();
            for (result_index, (folder_path_names, _folder_file)) in folders.iter().enumerate() {
                if !is_trusted_by_index[result_index] {
                    continue;
                }
                if let Some(folder_watch) = registry_state
                    .folder_watch_by_folder_names
                    .get(folder_path_names)
                {
                    if folder_watch.install_state == WatchInstallState::Installing {
                        waiting_indexes.push(result_index);
                    } else {
                        watch_numbers[result_index] = Self::subscribe_connection_locked(
                            &mut registry_state,
                            folder_path_names,
                            connection_number,
                        );
                    }
                    continue;
                }
                if self.watch_limit == 0 {
                    continue;
                }
                if registry_state.folder_watch_by_folder_names.len() >= self.watch_limit {
                    let Some(victim_folder_names) =
                        registry_state.find_eviction_victim(listing_start_sequence)
                    else {
                        continue;
                    };
                    if let Some(evicted_folder_watch) =
                        registry_state.remove_folder_watch(&victim_folder_names)
                    {
                        evicted_folder_watches.push(evicted_folder_watch);
                    }
                }
                let watch_number = registry_state.take_watch_number();
                let listing_sequence = registry_state.take_listing_sequence();
                let watch_path = build_watch_path(folder_path_names);
                registry_state.folder_watch_by_folder_names.insert(
                    folder_path_names.clone(),
                    FolderWatch {
                        watch_path: watch_path.clone(),
                        canonical_watch_path: None,
                        listing_sequence,
                        install_state: WatchInstallState::Installing,
                        watch_number_by_connection_number: HashMap::from([(
                            connection_number,
                            watch_number,
                        )]),
                    },
                );
                registry_state
                    .folder_names_by_listing_sequence
                    .insert(listing_sequence, folder_path_names.clone());
                reservations.push(WatchReservation {
                    result_index,
                    folder_path_names: folder_path_names.clone(),
                    watch_path,
                });
            }
            Self::queue_watch_ended_locked(&registry_state, &evicted_folder_watches);
            evicted_folder_watches
        };
        self.unwatch_folder_watches(&evicted_folder_watches);
        if !reservations.is_empty() {
            self.install_reservations(&reservations, folders, &mut watch_numbers);
        }
        if !waiting_indexes.is_empty() {
            let mut registry_state = lock_registry(&self.registry_state);
            for result_index in waiting_indexes {
                let folder_path_names = &folders[result_index].0;
                loop {
                    let install_state = registry_state
                        .folder_watch_by_folder_names
                        .get(folder_path_names)
                        .map(|folder_watch| folder_watch.install_state);
                    match install_state {
                        Some(WatchInstallState::Installing) => {
                            registry_state = self
                                .install_finished
                                .wait(registry_state)
                                .unwrap_or_else(|poison_error| poison_error.into_inner());
                        }
                        Some(WatchInstallState::Active) => {
                            watch_numbers[result_index] = Self::subscribe_connection_locked(
                                &mut registry_state,
                                folder_path_names,
                                connection_number,
                            );
                            break;
                        }
                        None => break,
                    }
                }
            }
        }
        watch_numbers
    }

    /// Run the system watcher update for the reserved folders, check
    /// each watched path against its open folder, then mark each folder
    /// watch active or remove it, and wake every waiting listing.
    fn install_reservations(
        self: &Arc<Self>,
        reservations: &[WatchReservation],
        folders: &[(Vec<String>, &File)],
        watch_numbers: &mut [Option<u64>],
    ) {
        let mut is_failed_by_position = self.update_system_watches(reservations);
        for (reservation_position, reservation) in reservations.iter().enumerate() {
            if is_failed_by_position[reservation_position] {
                continue;
            }
            let folder_file = folders[reservation.result_index].1;
            if !is_same_folder(
                &reservation.watch_path,
                &reservation.folder_path_names,
                folder_file,
            ) {
                is_failed_by_position[reservation_position] = true;
            }
        }
        let canonical_watch_paths: Vec<Option<PathBuf>> = reservations
            .iter()
            .map(|reservation| {
                std::fs::canonicalize(&reservation.watch_path)
                    .ok()
                    .filter(|canonical_path| canonical_path != &reservation.watch_path)
            })
            .collect();
        let mut dropped_folder_watches: Vec<RemovedFolderWatch> = Vec::new();
        {
            let mut registry_state = lock_registry(&self.registry_state);
            for (reservation_position, reservation) in reservations.iter().enumerate() {
                let folder_path_names = &reservation.folder_path_names;
                let has_connections = registry_state
                    .folder_watch_by_folder_names
                    .get(folder_path_names)
                    .is_some_and(|folder_watch| {
                        !folder_watch.watch_number_by_connection_number.is_empty()
                    });
                if is_failed_by_position[reservation_position] || !has_connections {
                    if let Some(dropped_folder_watch) =
                        registry_state.remove_folder_watch(folder_path_names)
                    {
                        dropped_folder_watches.push(dropped_folder_watch);
                    }
                    continue;
                }
                let canonical_watch_path = canonical_watch_paths[reservation_position].clone();
                let Some(folder_watch) = registry_state
                    .folder_watch_by_folder_names
                    .get_mut(folder_path_names)
                else {
                    continue;
                };
                folder_watch.install_state = WatchInstallState::Active;
                folder_watch.canonical_watch_path = canonical_watch_path.clone();
                watch_numbers[reservation.result_index] = folder_watch
                    .watch_number_by_connection_number
                    .values()
                    .next()
                    .copied();
                registry_state
                    .folder_names_by_watch_path
                    .insert(reservation.watch_path.clone(), folder_path_names.clone());
                if let Some(canonical_watch_path) = canonical_watch_path {
                    registry_state
                        .folder_names_by_watch_path
                        .insert(canonical_watch_path, folder_path_names.clone());
                }
            }
        }
        self.install_finished.notify_all();
        self.unwatch_folder_watches(&dropped_folder_watches);
    }

    /// Add the reserved paths to the system watcher in one update, making
    /// the watcher at the first install. Answers, per reservation,
    /// whether its system watch failed.
    fn update_system_watches(self: &Arc<Self>, reservations: &[WatchReservation]) -> Vec<bool> {
        let mut is_failed_by_position = vec![true; reservations.len()];
        let mut system_watcher_slot = self
            .system_watcher
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if system_watcher_slot.is_none() {
            let callback_registry: Weak<FileServiceWatchRegistry> = Arc::downgrade(self);
            match notify::recommended_watcher(move |event_result: notify::Result<Event>| {
                if let Some(callback_registry) = callback_registry.upgrade() {
                    callback_registry.handle_notify_event(event_result);
                }
            }) {
                Ok(system_watcher) => *system_watcher_slot = Some(system_watcher),
                Err(watcher_error) => {
                    tracing::warn!(%watcher_error, "the file service system watcher cannot start");
                    return is_failed_by_position;
                }
            }
        }
        let Some(system_watcher) = system_watcher_slot.as_mut() else {
            return is_failed_by_position;
        };
        let unwatched_watch_paths =
            std::mem::take(&mut lock_registry(&self.registry_state).unwatched_watch_paths);
        for unwatched_watch_path in &unwatched_watch_paths {
            let _ = system_watcher.unwatch(unwatched_watch_path);
        }
        let watcher_operations: Vec<notify::PathOp> = reservations
            .iter()
            .enumerate()
            .map(|(reservation_position, reservation)| {
                notify::PathOp::Watch(
                    reservation.watch_path.clone(),
                    WatchPathConfig::new(RecursiveMode::NonRecursive)
                        .with_user_data(reservation_position as u64)
                        .with_dereference_symlinks(false),
                )
            })
            .collect();
        #[cfg(test)]
        self.update_paths_call_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        is_failed_by_position.fill(false);
        if let Err(batch_error) = system_watcher.update_paths(watcher_operations) {
            let failed_operations = batch_error
                .origin
                .iter()
                .chain(batch_error.remaining.iter());
            for failed_operation in failed_operations {
                if let notify::PathOp::Watch(_watch_path, watch_config) = failed_operation {
                    if let Some(reservation_position) = watch_config.user_data() {
                        if let Some(is_failed) =
                            is_failed_by_position.get_mut(reservation_position as usize)
                        {
                            *is_failed = true;
                        }
                    }
                }
            }
        }
        is_failed_by_position
    }

    /// Remove this connection's watch number on one folder. The system
    /// watch goes when no connection holds the folder any more.
    pub(crate) fn remove_folder_watch(
        &self,
        server: &FileServiceCallServer,
        folder_path_names: &[String],
    ) {
        let connection_number = {
            let watch_slot = server
                .connection_watch_slot
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            match watch_slot.as_ref() {
                Some(connection_watches) => connection_watches.connection_number,
                None => return,
            }
        };
        let removed_folder_watches = {
            let mut registry_state = lock_registry(&self.registry_state);
            let Some(folder_watch) = registry_state
                .folder_watch_by_folder_names
                .get_mut(folder_path_names)
            else {
                return;
            };
            folder_watch
                .watch_number_by_connection_number
                .remove(&connection_number);
            let is_emptied = folder_watch.watch_number_by_connection_number.is_empty()
                && folder_watch.install_state == WatchInstallState::Active;
            if !is_emptied {
                return;
            }
            registry_state
                .remove_folder_watch(folder_path_names)
                .into_iter()
                .collect::<Vec<_>>()
        };
        self.unwatch_folder_watches(&removed_folder_watches);
    }

    /// Mark every connection's queue lost.
    fn mark_every_connection_lost(&self) {
        let registry_state = lock_registry(&self.registry_state);
        for change_queue in registry_state.change_queue_by_connection_number.values() {
            change_queue.mark_lost();
        }
    }

    /// Map one system watcher event onto the queues of the connections
    /// that watch its folder. An error or a rescan event marks every
    /// queue lost. A remove or a rename of a watched folder itself ends
    /// its folder watch.
    fn handle_notify_event(&self, event_result: notify::Result<Event>) {
        let event = match event_result {
            Ok(event) if event.flag() != Some(Flag::Rescan) => event,
            _ => {
                self.mark_every_connection_lost();
                return;
            }
        };
        let mut registry_state = lock_registry(&self.registry_state);
        for event_path in &event.paths {
            if let Some(folder_path_names) = registry_state
                .folder_names_by_watch_path
                .get(event_path)
                .cloned()
            {
                let ends_folder_watch = matches!(
                    event.kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                );
                if ends_folder_watch {
                    if let Some(removed_folder_watch) =
                        registry_state.remove_folder_watch(&folder_path_names)
                    {
                        let removed_folder_watches = [removed_folder_watch];
                        Self::queue_watch_ended_locked(&registry_state, &removed_folder_watches);
                        let [removed_folder_watch] = removed_folder_watches;
                        registry_state
                            .unwatched_watch_paths
                            .push(removed_folder_watch.watch_path);
                    }
                }
                continue;
            }
            let Some(change_kind) = map_notify_event_kind(&event.kind) else {
                continue;
            };
            let (Some(parent_path), Some(entry_name)) = (
                event_path.parent(),
                event_path
                    .file_name()
                    .and_then(|entry_name| entry_name.to_str()),
            ) else {
                continue;
            };
            let Some(folder_path_names) =
                registry_state.folder_names_by_watch_path.get(parent_path)
            else {
                continue;
            };
            let Some(folder_watch) = registry_state
                .folder_watch_by_folder_names
                .get(folder_path_names)
            else {
                continue;
            };
            for (connection_number, watch_number) in &folder_watch.watch_number_by_connection_number
            {
                if let Some(change_queue) = registry_state
                    .change_queue_by_connection_number
                    .get(connection_number)
                {
                    change_queue.push_change(QueuedChange::Entry {
                        watch_number: *watch_number,
                        folder_path_names: folder_path_names.clone(),
                        entry_name: entry_name.to_string(),
                        change_kind,
                    });
                }
            }
        }
    }
}

/// Map one notify event kind to one entry change kind. `None` ignores
/// the event: access events, access-time changes, and both halves of
/// one rename event.
fn map_notify_event_kind(event_kind: &EventKind) -> Option<EntryChangeKind> {
    match event_kind {
        EventKind::Create(_) => Some(EntryChangeKind::Created),
        EventKind::Modify(ModifyKind::Data(_))
        | EventKind::Modify(ModifyKind::Any)
        | EventKind::Modify(ModifyKind::Other)
        | EventKind::Any => Some(EntryChangeKind::ContentChanged),
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => None,
        EventKind::Modify(ModifyKind::Metadata(_)) => Some(EntryChangeKind::AttributesChanged),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => None,
        EventKind::Modify(ModifyKind::Name(_)) => Some(EntryChangeKind::Renamed),
        EventKind::Remove(_) => Some(EntryChangeKind::Removed),
        EventKind::Access(_) => None,
        EventKind::Other => None,
    }
}
/// Serve the watch stream of one connection on its handler thread:
/// register the connection, write its queued changes on a writer
/// thread, and read until the viewer ends its side.
pub(crate) fn serve_watch_stream(server: &Arc<FileServiceCallServer>, stream_socket: StreamSocket) {
    let Ok((mut reader_socket, mut writer_socket, halves_closer)) =
        stream_socket.split_into_halves()
    else {
        return;
    };
    let halves_closer = Arc::new(halves_closer);
    let registry = Arc::clone(&server.watch_registry);
    let connection_watches = Arc::new(registry.register_connection());
    {
        let mut watch_slot = server
            .connection_watch_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        *watch_slot = Some(Arc::clone(&connection_watches));
    }
    let writer_registry = Arc::clone(&registry);
    let writer_connection = Arc::clone(&connection_watches);
    let writer_closer = Arc::clone(&halves_closer);
    let writer_join = std::thread::Builder::new()
        .name("koshi-file-service-watch".to_string())
        .spawn(move || {
            run_watch_writer(&writer_registry, &writer_connection, &mut writer_socket);
            writer_closer.close();
        })
        .ok();
    if writer_join.is_some() {
        let mut discard_buffer = [0u8; 8192];
        while matches!(reader_socket.read(&mut discard_buffer), Ok(read_byte_count) if read_byte_count > 0)
        {
        }
    }
    {
        let mut watch_slot = server
            .connection_watch_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if watch_slot
            .as_ref()
            .is_some_and(|slot_watches| Arc::ptr_eq(slot_watches, &connection_watches))
        {
            *watch_slot = None;
        }
    }
    registry.end_connection(connection_watches.connection_number);
    connection_watches.change_queue.mark_ended();
    halves_closer.close();
    if let Some(writer_join) = writer_join {
        let _ = writer_join.join();
    }
}

/// Write the connection's queued changes until its queue ends or a
/// write fails. A lost queue drops every watch number of the connection
/// and writes `WatchesLost`.
fn run_watch_writer(
    registry: &FileServiceWatchRegistry,
    connection_watches: &ConnectionWatches,
    writer_socket: &mut StreamSocket,
) {
    let change_queue = &connection_watches.change_queue;
    loop {
        let queued_change = {
            let mut queue_state = change_queue.lock_queue();
            loop {
                if queue_state.has_lost_changes {
                    queue_state.has_lost_changes = false;
                    break None;
                }
                if let Some(queued_change) = queue_state.queued_changes.pop_front() {
                    break Some(queued_change);
                }
                if queue_state.is_ended {
                    return;
                }
                queue_state = change_queue
                    .changed
                    .wait(queue_state)
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
            }
        };
        let watch_record = match queued_change {
            None => {
                registry.drop_lost_connection_watches(connection_watches);
                FileServiceWatchRecord::WatchesLost
            }
            Some(QueuedChange::Entry {
                watch_number,
                folder_path_names,
                entry_name,
                change_kind,
            }) => FileServiceWatchRecord::EntryChanged {
                watch_number,
                attributes: read_entry_attributes_for_watch(&folder_path_names, &entry_name),
                folder_path_names,
                entry_name,
                change_kind,
            },
            Some(QueuedChange::WatchEnded {
                watch_number,
                folder_path_names,
            }) => FileServiceWatchRecord::WatchEnded {
                watch_number,
                folder_path_names,
            },
        };
        if write_file_service_record(writer_socket, &watch_record).is_err() {
            change_queue.mark_ended();
            return;
        }
    }
}

fn read_entry_attributes_for_watch(
    folder_path_names: &[String],
    entry_name: &str,
) -> Option<FileServiceAttributes> {
    let mut entry_path_names = folder_path_names.to_vec();
    entry_path_names.push(entry_name.to_string());
    let resolved = resolve_entry_path(&entry_path_names).ok()?;
    let entry_stat = stat_entry(&resolved).ok()?;
    Some(entry_stat.attributes())
}
