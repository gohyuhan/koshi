//! File service change watches: the per-connection watch stream and
//! the router-wide watch registry with its watch limit and eviction.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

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

/// One watch of the registry.
pub(crate) struct RegisteredWatch {
    connection_number: u64,
    folder_path_names: Vec<String>,
    watch_path: PathBuf,
    listing_sequence: u64,
    is_active: bool,
}

/// The registry state of all watches of one router.
struct WatchRegistryState {
    next_watch_number: u64,
    next_listing_sequence: u64,
    next_connection_number: u64,
    watch_by_number: HashMap<u64, RegisteredWatch>,
    watch_number_by_connection_folder: HashMap<(u64, Vec<String>), u64>,
    watch_number_by_listing_sequence: BTreeMap<u64, u64>,
    connection_by_number: HashMap<u64, Arc<ConnectionWatches>>,
}

/// The router-wide registry of file service change watches.
pub(crate) struct FileServiceWatchRegistry {
    watch_limit: usize,
    registry_state: Mutex<WatchRegistryState>,
    /// How many `update_paths` batches the registry ran, for tests.
    pub(crate) update_paths_call_count: AtomicUsize,
}

/// The watches of one file service connection.
pub(crate) struct ConnectionWatches {
    pub(crate) connection_number: u64,
    watcher: Mutex<notify::RecommendedWatcher>,
    change_queue: Arc<ConnectionChangeQueue>,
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

/// The change queue of one connection, fed by notify callbacks and
/// drained by its writer thread.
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
        let mut queue_state = self.lock_queue();
        queue_state.is_ended = true;
        drop(queue_state);
        self.changed.notify_all();
    }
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
    with_watch_limit(compute_router_watch_limit())
}

/// Build a watch registry with one watch limit, for tests and production.
pub(crate) fn with_watch_limit(watch_limit: usize) -> Arc<FileServiceWatchRegistry> {
    Arc::new(FileServiceWatchRegistry {
        watch_limit,
        registry_state: Mutex::new(WatchRegistryState {
            next_watch_number: 1,
            next_listing_sequence: 1,
            next_connection_number: 1,
            watch_by_number: HashMap::new(),
            watch_number_by_connection_folder: HashMap::new(),
            watch_number_by_listing_sequence: BTreeMap::new(),
            connection_by_number: HashMap::new(),
        }),
        update_paths_call_count: AtomicUsize::new(0),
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

/// The Linux file system magic of ZFS.
#[cfg(target_os = "linux")]
const ZFS_SUPER_MAGIC_NUMBER: u32 = 0x2fc1_2fc1;

/// Whether one Linux file system type is trusted for watches.
#[cfg(target_os = "linux")]
fn is_trusted_linux_file_system_type(file_system_type: u32) -> bool {
    matches!(
        file_system_type,
        0xEF53 | 0x5846_5342 | 0x9123_683E | 0xF2F5_2010 | 0x1021_994 | ZFS_SUPER_MAGIC_NUMBER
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
        // SAFETY: an all-zero `statvfs` is a valid empty result buffer.
        let mut volume_stats = unsafe { std::mem::zeroed::<libc::statvfs>() };
        // SAFETY: the handle is open and the stats block is writable storage.
        if unsafe { libc::fstatvfs(folder_file.as_raw_fd(), &mut volume_stats) } != 0 {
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

struct WatchVictim {
    connection_number: u64,
    watch_number: u64,
    folder_path_names: Vec<String>,
    watch_path: PathBuf,
}

struct WatchReservation {
    result_index: usize,
    watch_number: u64,
    watch_path: PathBuf,
    folder_path_names: Vec<String>,
    folder_file: std::fs::File,
}

impl FileServiceWatchRegistry {
    /// The listing sequence the next listing of the registry starts at.
    pub(crate) fn take_listing_start_sequence(&self) -> u64 {
        lock_registry(&self.registry_state).next_listing_sequence
    }

    fn assign_connection_number(&self) -> u64 {
        let mut registry_state = lock_registry(&self.registry_state);
        let connection_number = registry_state.next_connection_number;
        registry_state.next_connection_number += 1;
        connection_number
    }

    fn register_connection(&self, connection_watches: &Arc<ConnectionWatches>) {
        let mut registry_state = lock_registry(&self.registry_state);
        registry_state.connection_by_number.insert(
            connection_watches.connection_number,
            Arc::clone(connection_watches),
        );
    }

    fn connection_for_number(&self, connection_number: u64) -> Option<Arc<ConnectionWatches>> {
        let registry_state = lock_registry(&self.registry_state);
        registry_state
            .connection_by_number
            .get(&connection_number)
            .cloned()
    }

    fn remove_watch_bookkeeping_locked(
        registry_state: &mut WatchRegistryState,
        watch_number: u64,
    ) -> Option<RegisteredWatch> {
        let removed_watch = registry_state.watch_by_number.remove(&watch_number)?;
        registry_state.watch_number_by_connection_folder.remove(&(
            removed_watch.connection_number,
            removed_watch.folder_path_names.clone(),
        ));
        if registry_state
            .watch_number_by_listing_sequence
            .get(&removed_watch.listing_sequence)
            == Some(&watch_number)
        {
            registry_state
                .watch_number_by_listing_sequence
                .remove(&removed_watch.listing_sequence);
        }
        Some(removed_watch)
    }

    /// Remove every watch of one connection. Answers the watch paths.
    fn remove_all_watches_of_connection(&self, connection_number: u64) -> Vec<PathBuf> {
        let mut registry_state = lock_registry(&self.registry_state);
        let watch_numbers: Vec<u64> = registry_state
            .watch_by_number
            .iter()
            .filter(|(_number, watch)| watch.connection_number == connection_number)
            .map(|(number, _watch)| *number)
            .collect();
        let mut watch_paths = Vec::new();
        for watch_number in watch_numbers {
            if let Some(removed_watch) =
                Self::remove_watch_bookkeeping_locked(&mut registry_state, watch_number)
            {
                watch_paths.push(removed_watch.watch_path);
            }
        }
        watch_paths
    }

    /// Remove one connection and all its watches from the registry.
    /// Answers the connection watches to drop outside the lock.
    fn remove_connection(&self, connection_number: u64) -> Option<Arc<ConnectionWatches>> {
        let _removed_paths = self.remove_all_watches_of_connection(connection_number);
        let mut registry_state = lock_registry(&self.registry_state);
        registry_state
            .connection_by_number
            .remove(&connection_number)
    }

    fn lookup_watch(&self, watch_number: u64) -> Option<(u64, Vec<String>, PathBuf)> {
        let registry_state = lock_registry(&self.registry_state);
        registry_state
            .watch_by_number
            .get(&watch_number)
            .map(|watch| {
                (
                    watch.connection_number,
                    watch.folder_path_names.clone(),
                    watch.watch_path.clone(),
                )
            })
    }

    /// Queue one callback change only while its watch still stands
    /// in the registry. The queue lock stands held across the
    /// registry check, so a lost branch that removes the watches
    /// and clears the queue under the same lock drops no straggler
    /// behind it.
    fn push_change_if_watch_registered(
        &self,
        change_queue: &ConnectionChangeQueue,
        watch_number: u64,
        queued_change: QueuedChange,
    ) {
        let mut queue_state = change_queue.lock_queue();
        if queue_state.is_ended || self.lookup_watch(watch_number).is_none() {
            return;
        }
        if queue_state.queued_changes.len() >= MAX_QUEUED_CHANGE_COUNT {
            queue_state.queued_changes.clear();
            queue_state.has_lost_changes = true;
        } else {
            queue_state.queued_changes.push_back(queued_change);
        }
        drop(queue_state);
        change_queue.changed.notify_all();
    }

    fn remove_watch_by_number(&self, watch_number: u64) -> Option<RegisteredWatch> {
        let mut registry_state = lock_registry(&self.registry_state);
        Self::remove_watch_bookkeeping_locked(&mut registry_state, watch_number)
    }

    /// Map one notify event result onto the queue of one connection.
    fn handle_notify_event(
        &self,
        change_queue: &ConnectionChangeQueue,
        event_result: &notify::Result<Event>,
    ) {
        let event = match event_result {
            Ok(event) => event,
            Err(_) => {
                change_queue.mark_lost();
                return;
            }
        };
        if event.flag() == Some(Flag::Rescan) {
            change_queue.mark_lost();
            return;
        }
        let Some(watch_number) = event.user_data() else {
            return;
        };
        let Some((_connection_number, folder_path_names, watch_path)) =
            self.lookup_watch(watch_number)
        else {
            return;
        };
        let canonical_watch_path = std::fs::canonicalize(&watch_path).ok();
        for event_path in &event.paths {
            if event_path == &watch_path || canonical_watch_path.as_ref() == Some(event_path) {
                if matches!(event.kind, EventKind::Remove(_))
                    || matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)))
                {
                    self.push_change_if_watch_registered(
                        change_queue,
                        watch_number,
                        QueuedChange::WatchEnded {
                            watch_number,
                            folder_path_names: folder_path_names.clone(),
                        },
                    );
                    let _removed = self.remove_watch_by_number(watch_number);
                }
                continue;
            }
            let parent_matches = event_path.parent() == Some(watch_path.as_path())
                || canonical_watch_path.as_ref().is_some_and(|canonical_path| {
                    event_path.parent() == Some(canonical_path.as_path())
                });
            if !parent_matches {
                continue;
            }
            let Some(entry_name_os) = event_path.file_name() else {
                continue;
            };
            let Some(entry_name) = entry_name_os.to_str() else {
                continue;
            };
            let Some(change_kind) = map_notify_event_kind(&event.kind) else {
                continue;
            };
            self.push_change_if_watch_registered(
                change_queue,
                watch_number,
                QueuedChange::Entry {
                    watch_number,
                    folder_path_names: folder_path_names.clone(),
                    entry_name: entry_name.to_string(),
                    change_kind,
                },
            );
        }
    }

    /// Add watches for one listing answer in one watcher batch.
    /// Answers one watch number (or `None`) per folder, in order.
    pub(crate) fn add_folder_watches(
        &self,
        server: &FileServiceCallServer,
        folders: Vec<(Vec<String>, std::fs::File)>,
        listing_start_sequence: u64,
    ) -> Vec<Option<u64>> {
        let mut watch_numbers: Vec<Option<u64>> = vec![None; folders.len()];
        let connection_watches = {
            let slot = server
                .connection_watch_slot
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            slot.clone()
        };
        let Some(connection_watches) = connection_watches else {
            return watch_numbers;
        };
        let connection_number = connection_watches.connection_number;
        let mut reservations: Vec<WatchReservation> = Vec::new();
        let mut victims: Vec<WatchVictim> = Vec::new();
        {
            let mut registry_state = lock_registry(&self.registry_state);
            for (result_index, (folder_path_names, folder_file)) in folders.into_iter().enumerate()
            {
                if !is_file_system_trusted(&folder_file, &folder_path_names) {
                    continue;
                }
                let connection_folder_key = (connection_number, folder_path_names.clone());
                if let Some(&existing_watch_number) = registry_state
                    .watch_number_by_connection_folder
                    .get(&connection_folder_key)
                {
                    let new_listing_sequence = registry_state.next_listing_sequence;
                    registry_state.next_listing_sequence += 1;
                    let old_sequence = registry_state
                        .watch_by_number
                        .get(&existing_watch_number)
                        .map(|existing_watch| existing_watch.listing_sequence);
                    if let Some(old_sequence) = old_sequence {
                        if registry_state
                            .watch_number_by_listing_sequence
                            .get(&old_sequence)
                            == Some(&existing_watch_number)
                        {
                            registry_state
                                .watch_number_by_listing_sequence
                                .remove(&old_sequence);
                        }
                    }
                    if let Some(existing_watch) = registry_state
                        .watch_by_number
                        .get_mut(&existing_watch_number)
                    {
                        existing_watch.listing_sequence = new_listing_sequence;
                    }
                    registry_state
                        .watch_number_by_listing_sequence
                        .insert(new_listing_sequence, existing_watch_number);
                    watch_numbers[result_index] = Some(existing_watch_number);
                    continue;
                }
                if self.watch_limit == 0 {
                    continue;
                }
                if registry_state.watch_by_number.len() >= self.watch_limit {
                    let victim_number = registry_state
                        .watch_number_by_listing_sequence
                        .iter()
                        .filter(|(sequence, _number)| **sequence < listing_start_sequence)
                        .filter_map(|(_sequence, number)| {
                            registry_state
                                .watch_by_number
                                .get(number)
                                .filter(|watch| watch.is_active)
                                .map(|_watch| *number)
                        })
                        .next();
                    let Some(victim_number) = victim_number else {
                        continue;
                    };
                    if let Some(removed_victim) =
                        Self::remove_watch_bookkeeping_locked(&mut registry_state, victim_number)
                    {
                        victims.push(WatchVictim {
                            connection_number: removed_victim.connection_number,
                            watch_number: victim_number,
                            folder_path_names: removed_victim.folder_path_names,
                            watch_path: removed_victim.watch_path,
                        });
                    }
                }
                let watch_number = registry_state.next_watch_number;
                registry_state.next_watch_number += 1;
                let listing_sequence = registry_state.next_listing_sequence;
                registry_state.next_listing_sequence += 1;
                let watch_path = build_watch_path(&folder_path_names);
                registry_state.watch_by_number.insert(
                    watch_number,
                    RegisteredWatch {
                        connection_number,
                        folder_path_names: folder_path_names.clone(),
                        watch_path: watch_path.clone(),
                        listing_sequence,
                        is_active: false,
                    },
                );
                registry_state
                    .watch_number_by_connection_folder
                    .insert((connection_number, folder_path_names.clone()), watch_number);
                registry_state
                    .watch_number_by_listing_sequence
                    .insert(listing_sequence, watch_number);
                reservations.push(WatchReservation {
                    result_index,
                    watch_number,
                    watch_path,
                    folder_path_names,
                    folder_file,
                });
            }
        }
        for victim in &victims {
            if let Some(victim_connection) = self.connection_for_number(victim.connection_number) {
                {
                    let mut watcher = victim_connection
                        .watcher
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    let _ = watcher.unwatch(&victim.watch_path);
                }
                victim_connection
                    .change_queue
                    .push_change(QueuedChange::WatchEnded {
                        watch_number: victim.watch_number,
                        folder_path_names: victim.folder_path_names.clone(),
                    });
            }
        }
        if reservations.is_empty() {
            return watch_numbers;
        }
        let watcher_operations: Vec<notify::PathOp> = reservations
            .iter()
            .map(|reservation| {
                notify::PathOp::Watch(
                    reservation.watch_path.clone(),
                    WatchPathConfig::new(RecursiveMode::NonRecursive)
                        .with_user_data(reservation.watch_number)
                        .with_dereference_symlinks(false),
                )
            })
            .collect();
        self.update_paths_call_count.fetch_add(1, Ordering::SeqCst);
        let batch_result = {
            let mut watcher = connection_watches
                .watcher
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            watcher.update_paths(watcher_operations)
        };
        let mut failed_watch_numbers: Vec<u64> = Vec::new();
        if let Err(batch_error) = &batch_result {
            if let Some(origin) = &batch_error.origin {
                if let Some(origin_watch_number) = origin_user_data_number(origin) {
                    failed_watch_numbers.push(origin_watch_number);
                }
            }
            for remaining_operation in &batch_error.remaining {
                if let Some(remaining_number) = origin_user_data_number(remaining_operation) {
                    failed_watch_numbers.push(remaining_number);
                }
            }
        }
        let mut identity_failed_numbers: Vec<u64> = Vec::new();
        for reservation in &reservations {
            if failed_watch_numbers.contains(&reservation.watch_number) {
                continue;
            }
            if !folder_identity_matches(
                &reservation.watch_path,
                &reservation.folder_path_names,
                &reservation.folder_file,
            ) {
                identity_failed_numbers.push(reservation.watch_number);
                let mut watcher = connection_watches
                    .watcher
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
                let _ = watcher.unwatch(&reservation.watch_path);
            }
        }
        let all_failed_numbers: Vec<u64> = failed_watch_numbers
            .into_iter()
            .chain(identity_failed_numbers)
            .collect();
        for failed_number in &all_failed_numbers {
            let _removed = self.remove_watch_by_number(*failed_number);
        }
        {
            let mut registry_state = lock_registry(&self.registry_state);
            for reservation in &reservations {
                if all_failed_numbers.contains(&reservation.watch_number) {
                    continue;
                }
                if let Some(registered_watch) = registry_state
                    .watch_by_number
                    .get_mut(&reservation.watch_number)
                {
                    registered_watch.is_active = true;
                    watch_numbers[reservation.result_index] = Some(reservation.watch_number);
                } else {
                    // The reservation stood removed: unwatch outside the lock below.
                    drop(registry_state);
                    let mut watcher = connection_watches
                        .watcher
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    let _ = watcher.unwatch(&reservation.watch_path);
                    registry_state = lock_registry(&self.registry_state);
                }
            }
        }
        watch_numbers
    }

    /// Remove the watch of one folder of this connection.
    pub(crate) fn remove_folder_watch(
        &self,
        server: &FileServiceCallServer,
        folder_path_names: &[String],
    ) {
        let connection_watches = {
            let slot = server
                .connection_watch_slot
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            slot.clone()
        };
        let Some(connection_watches) = connection_watches else {
            return;
        };
        let removed_watch_number = {
            let mut registry_state = lock_registry(&self.registry_state);
            let watch_number = registry_state
                .watch_number_by_connection_folder
                .get(&(
                    connection_watches.connection_number,
                    folder_path_names.to_vec(),
                ))
                .cloned();
            if let Some(watch_number) = watch_number {
                Self::remove_watch_bookkeeping_locked(&mut registry_state, watch_number);
            }
            watch_number
        };
        if removed_watch_number.is_some() {
            let watch_path = build_watch_path(folder_path_names);
            let mut watcher = connection_watches
                .watcher
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            let _ = watcher.unwatch(&watch_path);
        }
    }
}

fn origin_user_data_number(operation: &notify::PathOp) -> Option<u64> {
    match operation {
        notify::PathOp::Watch(_path, config) => config.user_data(),
        notify::PathOp::Unwatch(_path) => None,
        _ => None,
    }
}

#[allow(clippy::needless_return)]
fn folder_identity_matches(
    watch_path: &Path,
    folder_path_names: &[String],
    folder_file: &std::fs::File,
) -> bool {
    #[cfg(unix)]
    {
        let _ = folder_path_names;
        use std::os::unix::fs::MetadataExt;
        let Ok(path_metadata) = std::fs::symlink_metadata(watch_path) else {
            return false;
        };
        let Ok(folder_metadata) = folder_file.metadata() else {
            return false;
        };
        return path_metadata.dev() == folder_metadata.dev()
            && path_metadata.ino() == folder_metadata.ino();
    }
    #[cfg(windows)]
    {
        let _ = watch_path;
        let Ok(expected_stat) = super::windows_entry_stat_of_file(folder_file) else {
            return false;
        };
        let Ok(resolved) = resolve_entry_path(folder_path_names) else {
            return false;
        };
        let Ok(actual_stat) = stat_entry(&resolved) else {
            return false;
        };
        return actual_stat.identity_key == expected_stat.identity_key;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (watch_path, folder_path_names, folder_file);
        false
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

/// Serve the watch stream of one connection on its handler thread.
pub(crate) fn serve_watch_stream(
    server: &Arc<FileServiceCallServer>,
    mut stream_socket: StreamSocket,
) {
    let registry = Arc::clone(&server.watch_registry);
    let change_queue = Arc::new(ConnectionChangeQueue::new());
    let callback_queue = Arc::clone(&change_queue);
    let callback_registry = Arc::clone(&registry);
    let watcher = match notify::recommended_watcher(move |event_result| {
        callback_registry.handle_notify_event(&callback_queue, &event_result);
    }) {
        Ok(watcher) => watcher,
        Err(_) => {
            let _ = stream_socket.shutdown_write();
            return;
        }
    };
    let connection_number = registry.assign_connection_number();
    let connection_watches = Arc::new(ConnectionWatches {
        connection_number,
        watcher: Mutex::new(watcher),
        change_queue: Arc::clone(&change_queue),
    });
    registry.register_connection(&connection_watches);
    {
        let mut watch_slot = server
            .connection_watch_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        *watch_slot = Some(Arc::clone(&connection_watches));
    }
    let mut writer_socket = match stream_socket.try_clone_socket() {
        Ok(writer_socket) => writer_socket,
        Err(_) => {
            end_watch_connection(server, &registry, &connection_watches, &change_queue, None);
            let _ = stream_socket.shutdown_write();
            return;
        }
    };
    let writer_registry = Arc::clone(&registry);
    let writer_queue = Arc::clone(&change_queue);
    let writer_connection = Arc::clone(&connection_watches);
    let writer_join = std::thread::Builder::new()
        .name("koshi-file-service-watch".to_string())
        .spawn(move || {
            run_watch_writer(
                &writer_registry,
                &writer_queue,
                &writer_connection,
                &mut writer_socket,
            );
        });
    let writer_join = writer_join.ok();
    if writer_join.is_none() {
        end_watch_connection(server, &registry, &connection_watches, &change_queue, None);
        let _ = stream_socket.shutdown_write();
        return;
    }
    let mut discard_buffer = [0u8; 8192];
    loop {
        match stream_socket.read(&mut discard_buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    end_watch_connection(
        server,
        &registry,
        &connection_watches,
        &change_queue,
        writer_join,
    );
    drop(connection_watches);
    let _ = stream_socket.shutdown_write();
}

fn end_watch_connection(
    server: &FileServiceCallServer,
    registry: &FileServiceWatchRegistry,
    connection_watches: &Arc<ConnectionWatches>,
    change_queue: &ConnectionChangeQueue,
    writer_join: Option<std::thread::JoinHandle<()>>,
) {
    {
        let mut watch_slot = server
            .connection_watch_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        let still_holds_this = watch_slot
            .as_ref()
            .is_some_and(|slot_watches| Arc::ptr_eq(slot_watches, connection_watches));
        if still_holds_this {
            *watch_slot = None;
        }
    }
    let _removed_connection = registry.remove_connection(connection_watches.connection_number);
    change_queue.mark_ended();
    if let Some(writer_join) = writer_join {
        let _ = writer_join.join();
    }
    drop(_removed_connection);
}

fn run_watch_writer(
    registry: &FileServiceWatchRegistry,
    change_queue: &ConnectionChangeQueue,
    connection_watches: &Arc<ConnectionWatches>,
    writer_socket: &mut StreamSocket,
) {
    loop {
        let queued_change = {
            let mut queue_state = change_queue.lock_queue();
            loop {
                if queue_state.has_lost_changes {
                    queue_state.has_lost_changes = false;
                    break None;
                }
                if let Some(change) = queue_state.queued_changes.pop_front() {
                    break Some(change);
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
        let Some(queued_change) = queued_change else {
            let watch_paths = {
                let mut queue_state = change_queue.lock_queue();
                let removed_paths =
                    registry.remove_all_watches_of_connection(connection_watches.connection_number);
                queue_state.queued_changes.clear();
                removed_paths
            };
            {
                let mut watcher = connection_watches
                    .watcher
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
                for watch_path in &watch_paths {
                    let _ = watcher.unwatch(watch_path);
                }
            }
            if write_file_service_record(writer_socket, &FileServiceWatchRecord::WatchesLost)
                .is_err()
            {
                change_queue.mark_ended();
                return;
            }
            continue;
        };
        match queued_change {
            QueuedChange::Entry {
                watch_number,
                folder_path_names,
                entry_name,
                change_kind,
            } => {
                let attributes = read_entry_attributes_for_watch(&folder_path_names, &entry_name);
                let record = FileServiceWatchRecord::EntryChanged {
                    watch_number,
                    folder_path_names,
                    entry_name,
                    change_kind,
                    attributes,
                };
                if write_file_service_record(writer_socket, &record).is_err() {
                    change_queue.mark_ended();
                    return;
                }
            }
            QueuedChange::WatchEnded {
                watch_number,
                folder_path_names,
            } => {
                let record = FileServiceWatchRecord::WatchEnded {
                    watch_number,
                    folder_path_names,
                };
                if write_file_service_record(writer_socket, &record).is_err() {
                    change_queue.mark_ended();
                    return;
                }
            }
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
