//! File service change watches: the router-wide watch registry with
//! its watch limit and eviction, and the watch stream of each
//! connection.
//!
//! The registry holds one system watcher for the whole router and one
//! system watch per folder, whatever the number of connections that
//! watch it. A system watch takes in the folder and the entries right in it, and
//! nothing below a subfolder. Each connection that watches a folder holds its own
//! watch number for it. A listing of a folder, and a `ReadAttributes` of an entry in
//! it, install the folder's watch before they read the folder, so every change
//! after the read reaches the watch stream. A change record can arrive before
//! the `FolderListed` or `Attributes` answer that names its watch number.
//!
//! On macOS, [`koshi_link::folder_watcher`] holds the system watches. A listing
//! follows every entry of its folder, and a `ReadAttributes` follows the one entry
//! it names. The entries open before the registry lock is taken, and take their room
//! of the watcher's limit before they open. A folder that the watcher cannot take
//! gets no watch number.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Read;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::sync::{Arc, Condvar, Mutex, Weak};

use koshi_ipc::file_service::{
    write_file_service_record, EntryChangeKind, FileServiceAttributes, FileServiceWatchRecord,
};
use koshi_ipc::forward_stream::StreamSocket;
#[cfg(target_os = "macos")]
use koshi_link::folder_watcher::{FolderWatchError, FolderWatcher, FollowedNames, OpenedEntries};
use notify::event::{Flag, MetadataKind, ModifyKind, RenameMode};
use notify::{Event, EventKind};
#[cfg(not(target_os = "macos"))]
use notify::{RecursiveMode, WatchPathConfig, Watcher};

use super::write::CommitOverlap;
use super::{resolve_entry_path, stat_entry, FileServiceCallServer};

#[cfg(test)]
mod tests;

/// How many changes one connection queues before the queue reads lost.
pub(crate) const MAX_QUEUED_CHANGE_COUNT: usize = 4096;

/// How many raw notify events one router queues before the queue
/// reads lost.
pub(crate) const MAX_RAW_EVENT_COUNT: usize = 4096;

/// The most watches one router holds on Windows: 1024.
#[cfg(windows)]
pub(crate) const WINDOWS_WATCH_LIMIT: usize = 1024;

/// How many folders one install batch of a listing opens and watches: 1 on macOS,
/// and 64 elsewhere. A macOS batch opens every entry of its folders.
pub(crate) const MAX_WATCH_INSTALL_BATCH_FOLDER_COUNT: usize =
    if cfg!(target_os = "macos") { 1 } else { 64 };

/// The soft open-file limit that a macOS router asks for: 32768.
#[cfg(target_os = "macos")]
const ROUTER_OPEN_FILE_LIMIT: u64 = 32_768;

/// The most folders and entries that one macOS router watches, or opens to watch:
/// 16384. Each one takes one open file.
#[cfg(target_os = "macos")]
const MAX_FOLLOWED_COUNT: usize = 16_384;

/// The names of each watched folder, by its watch path. A folder stands next to every folder below it.
type FolderNamesByWatchPath = BTreeMap<PathBuf, Vec<String>>;

/// One folder watch of the registry: one system watch and the watch
/// number of each connection that watches the folder.
struct FolderWatch {
    watch_path: PathBuf,
    listing_sequence: u64,
    watch_number_by_connection_number: HashMap<u64, u64>,
}

/// The registry state of all watches of one router.
struct WatchRegistryState {
    next_watch_number: u64,
    next_listing_sequence: u64,
    folder_watch_by_folder_names: HashMap<Vec<String>, FolderWatch>,
    folder_names_by_watch_path: FolderNamesByWatchPath,
    folder_names_by_listing_sequence: BTreeMap<u64, Vec<String>>,
    change_queue_by_connection_number: HashMap<u64, Arc<ConnectionChangeQueue>>,
}

/// The one lock of the registry: the registry state and the system
/// watcher under one mutex. Every system watch call runs while this
/// lock is held.
struct LockedWatchRegistry {
    registry_state: WatchRegistryState,
    #[cfg(not(target_os = "macos"))]
    system_watcher: Option<notify::RecommendedWatcher>,
    /// How many updates of the system watcher removed watches.
    #[cfg(test)]
    unwatch_update_count: usize,
}

/// The router-wide registry of file service change watches. The
/// system watcher's callback only enqueues raw events. One drain thread
/// handles each event under the registry lock.
pub(crate) struct FileServiceWatchRegistry {
    watch_limit: usize,
    next_connection_number: AtomicU64,
    locked_registry: Mutex<LockedWatchRegistry>,
    raw_event_queue: Arc<RawEventQueue>,
    /// The system watcher. Empty before the first watch, and `None` when it cannot
    /// start.
    #[cfg(target_os = "macos")]
    folder_watcher: OnceLock<Option<FolderWatcher>>,
    /// How many batches of system watches the registry installed.
    #[cfg(test)]
    pub(crate) system_watch_batch_count: std::sync::atomic::AtomicUsize,
}

/// One queued change of one connection.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QueuedChange {
    Entry {
        watch_number: u64,
        folder_path_names: Vec<String>,
        entry_name: String,
        change_kind: EntryChangeKind,
    },
    Folder {
        watch_number: u64,
        folder_path_names: Vec<String>,
    },
    WatchEnded {
        watch_number: u64,
        folder_path_names: Vec<String>,
    },
}

impl QueuedChange {
    fn watch_number(&self) -> u64 {
        match self {
            QueuedChange::Entry { watch_number, .. }
            | QueuedChange::Folder { watch_number, .. }
            | QueuedChange::WatchEnded { watch_number, .. } => *watch_number,
        }
    }
}

/// The queue state of one connection.
struct ChangeQueueState {
    queued_changes: VecDeque<QueuedChange>,
    /// The watches whose changes wait for the end of a commit.
    held_watch_numbers: HashSet<u64>,
    has_lost_changes: bool,
    is_ended: bool,
}

/// The queue of a connection lost changes.
#[derive(Debug, PartialEq, Eq)]
struct ChangesLost;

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
                held_watch_numbers: HashSet::new(),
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

    /// Queue one change. A full queue clears and reads lost. A content or
    /// attribute change equal to the last queued one adds nothing: the entry
    /// is read when the record of the queued change is sent.
    fn push_change(&self, queued_change: QueuedChange) {
        let mut queue_state = self.lock_queue();
        if queue_state.is_ended {
            return;
        }
        let is_name_change = matches!(
            queued_change,
            QueuedChange::Entry {
                change_kind: EntryChangeKind::Created
                    | EntryChangeKind::Removed
                    | EntryChangeKind::Renamed,
                ..
            }
        );
        if !is_name_change && queue_state.queued_changes.back() == Some(&queued_change) {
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

    /// Wait for the next change of a watch that is not held. `Err(ChangesLost)` says
    /// that the queue lost changes. `None` says that the queue ended.
    fn wait_for_next_change(&self) -> Option<Result<QueuedChange, ChangesLost>> {
        let mut queue_state = self.lock_queue();
        loop {
            if queue_state.has_lost_changes {
                queue_state.has_lost_changes = false;
                return Some(Err(ChangesLost));
            }
            let next_change_position =
                queue_state.queued_changes.iter().position(|queued_change| {
                    !queue_state
                        .held_watch_numbers
                        .contains(&queued_change.watch_number())
                });
            let next_change = next_change_position
                .and_then(|change_position| queue_state.queued_changes.remove(change_position));
            if let Some(next_change) = next_change {
                return Some(Ok(next_change));
            }
            if queue_state.is_ended {
                return None;
            }
            queue_state = self
                .changed
                .wait(queue_state)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Put `queued_change` back at the front, and hold every change of its watch until
    /// [`release_held_changes`](Self::release_held_changes).
    fn hold_change(&self, queued_change: QueuedChange) {
        let mut queue_state = self.lock_queue();
        queue_state
            .held_watch_numbers
            .insert(queued_change.watch_number());
        queue_state.queued_changes.push_front(queued_change);
    }

    /// Hold no change of any watch any more.
    pub(crate) fn release_held_changes(&self) {
        self.lock_queue().held_watch_numbers.clear();
        self.changed.notify_all();
    }

    fn is_ended(&self) -> bool {
        self.lock_queue().is_ended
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

/// What the system watches of one install batch follow.
#[cfg(target_os = "macos")]
struct FollowedEntries {
    followed_names: FollowedNames,
    /// The open entries of each folder of the batch, in order. `None` for a folder
    /// that cannot be watched.
    opened_entries_by_index: Vec<Option<OpenedEntries>>,
    listing_start_sequence: u64,
}

fn lock_registry(
    locked_registry: &Mutex<LockedWatchRegistry>,
) -> std::sync::MutexGuard<'_, LockedWatchRegistry> {
    locked_registry
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// The names of the watched folder at `folder_path` and of each one below it.
fn list_watched_folders_in<'a>(
    folder_names_by_watch_path: &'a FolderNamesByWatchPath,
    folder_path: &'a Path,
) -> impl Iterator<Item = &'a Vec<String>> {
    folder_names_by_watch_path
        .range::<Path, _>((Bound::Included(folder_path), Bound::Unbounded))
        .take_while(move |(watch_path, _)| watch_path.starts_with(folder_path))
        .map(|(_, folder_path_names)| folder_path_names)
}

/// Whether an event of `event_kind` says that its path names another entry or none.
fn is_path_end(event_kind: &EventKind) -> bool {
    matches!(
        event_kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    )
}

/// The raw events of the system watcher that wait for the drain thread.
struct RawEventQueue {
    queue_state: Mutex<RawEventQueueState>,
    changed: Condvar,
}

/// What a [`RawEventQueue`] holds, under one lock.
struct RawEventQueueState {
    event_results: VecDeque<notify::Result<Event>>,
    /// Events left the queue that no drain took.
    has_lost_events: bool,
    is_closed: bool,
}

/// What the drain thread takes from a [`RawEventQueue`].
#[derive(Debug)]
enum RawEventBatch {
    /// The oldest events, at most [`MAX_DRAINED_EVENT_COUNT`].
    Events(Vec<notify::Result<Event>>),
    /// Events were lost since the batch before this one.
    Lost,
    /// The registry of the queue is gone.
    Closed,
}

impl RawEventQueue {
    fn new() -> RawEventQueue {
        RawEventQueue {
            queue_state: Mutex::new(RawEventQueueState {
                event_results: VecDeque::new(),
                has_lost_events: false,
                is_closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, RawEventQueueState> {
        self.queue_state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    /// Queue one raw event. A queue that holds [`MAX_RAW_EVENT_COUNT`] events
    /// drops them all, and the event, and reads lost. Takes no registry lock.
    fn push_event(&self, event_result: notify::Result<Event>) {
        let mut queue_state = self.lock_queue();
        if queue_state.event_results.len() >= MAX_RAW_EVENT_COUNT {
            queue_state.event_results.clear();
            queue_state.has_lost_events = true;
        } else {
            queue_state.event_results.push_back(event_result);
        }
        drop(queue_state);
        self.changed.notify_all();
    }

    /// Wait until the queue holds an event, reads lost or is closed, and take
    /// what comes first of: the close, the loss, the oldest events.
    fn take_batch(&self) -> RawEventBatch {
        let mut queue_state = self
            .changed
            .wait_while(self.lock_queue(), |queue_state| {
                !queue_state.is_closed
                    && !queue_state.has_lost_events
                    && queue_state.event_results.is_empty()
            })
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if queue_state.is_closed {
            return RawEventBatch::Closed;
        }
        if std::mem::take(&mut queue_state.has_lost_events) {
            return RawEventBatch::Lost;
        }
        let batch_length = queue_state.event_results.len().min(MAX_DRAINED_EVENT_COUNT);
        RawEventBatch::Events(queue_state.event_results.drain(..batch_length).collect())
    }

    /// End the drain of the queue.
    fn close(&self) {
        self.lock_queue().is_closed = true;
        self.changed.notify_all();
    }
}

impl Drop for FileServiceWatchRegistry {
    fn drop(&mut self) {
        self.raw_event_queue.close();
    }
}

/// The most raw events that the drain thread handles under one registry lock.
const MAX_DRAINED_EVENT_COUNT: usize = 256;

/// Handle the raw events of `raw_event_queue` until it is closed. A queue that
/// reads lost marks every connection lost.
fn run_raw_event_drain(registry: Weak<FileServiceWatchRegistry>, raw_event_queue: &RawEventQueue) {
    loop {
        let raw_event_batch = raw_event_queue.take_batch();
        let Some(registry) = registry.upgrade() else {
            return;
        };
        match raw_event_batch {
            RawEventBatch::Events(event_results) => registry.handle_raw_events(event_results),
            RawEventBatch::Lost => registry.mark_every_connection_lost(),
            RawEventBatch::Closed => return,
        }
    }
}

/// Build the watch registry of one router with the computed limit.
pub(crate) fn create_watch_registry() -> Arc<FileServiceWatchRegistry> {
    create_watch_registry_with_limit(compute_router_watch_limit())
}

/// Build a watch registry that holds at most `watch_limit` folder
/// watches. If the thread that drains system events cannot start,
/// the registry holds no folder watch: every listing answers no
/// watch number, and the error is logged.
pub(crate) fn create_watch_registry_with_limit(
    watch_limit: usize,
) -> Arc<FileServiceWatchRegistry> {
    let raw_event_queue = Arc::new(RawEventQueue::new());
    Arc::new_cyclic(|drain_registry: &Weak<FileServiceWatchRegistry>| {
        let drain_registry = Weak::clone(drain_registry);
        let drained_queue = Arc::clone(&raw_event_queue);
        let drain_spawn_result = std::thread::Builder::new()
            .name("koshi-file-service-watch-drain".to_string())
            .spawn(move || run_raw_event_drain(drain_registry, &drained_queue));
        let effective_watch_limit = match drain_spawn_result {
            Ok(_drain_thread) => watch_limit,
            Err(spawn_error) => {
                tracing::error!(%spawn_error, "the file service watch thread cannot start; folder watches are off");
                0
            }
        };
        FileServiceWatchRegistry {
            watch_limit: effective_watch_limit,
            next_connection_number: AtomicU64::new(1),
            locked_registry: Mutex::new(LockedWatchRegistry {
                registry_state: WatchRegistryState {
                    next_watch_number: 1,
                    next_listing_sequence: 1,
                    folder_watch_by_folder_names: HashMap::new(),
                    folder_names_by_watch_path: BTreeMap::new(),
                    folder_names_by_listing_sequence: BTreeMap::new(),
                    change_queue_by_connection_number: HashMap::new(),
                },
                #[cfg(not(target_os = "macos"))]
                system_watcher: None,
                #[cfg(test)]
                unwatch_update_count: 0,
            }),
            raw_event_queue,
            #[cfg(target_os = "macos")]
            folder_watcher: OnceLock::new(),
            #[cfg(test)]
            system_watch_batch_count: std::sync::atomic::AtomicUsize::new(0),
        }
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
        return read_open_file_soft_limit() / 12;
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

/// The macOS soft open-file limit now. `0` when it cannot be read.
#[cfg(target_os = "macos")]
fn read_open_file_soft_limit() -> usize {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the limit storage is writable and sized for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
        return 0;
    }
    usize::try_from(limits.rlim_cur).unwrap_or(usize::MAX)
}

/// Raise the macOS soft open-file limit to min([`ROUTER_OPEN_FILE_LIMIT`], hard).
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
    let raised_cur = ROUTER_OPEN_FILE_LIMIT.min(current_limit.rlim_max);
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
        self.folder_names_by_watch_path
            .remove(&folder_watch.watch_path);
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
                let is_emptied = folder_watch.watch_number_by_connection_number.is_empty();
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
                    .contains_key(*folder_path_names)
            })
            .cloned()
    }
}

impl FileServiceWatchRegistry {
    fn lock_registry(&self) -> std::sync::MutexGuard<'_, LockedWatchRegistry> {
        lock_registry(&self.locked_registry)
    }

    /// The listing sequence the next listing of the registry starts at.
    /// No folder watch listed from it on is evicted for that listing.
    pub(crate) fn take_listing_start_sequence(&self) -> u64 {
        self.lock_registry().registry_state.next_listing_sequence
    }

    /// Give one connection a number and a change queue. The queue
    /// enters the registry state at its first subscription.
    fn register_connection(&self) -> ConnectionWatches {
        let connection_number = self.next_connection_number.fetch_add(1, Ordering::SeqCst);
        ConnectionWatches {
            connection_number,
            change_queue: Arc::new(ConnectionChangeQueue::new()),
        }
    }

    /// Insert one connection's queue into the registry state when
    /// absent. Answers `false` for an ended queue.
    fn ensure_connection_queue_locked(
        registry_state: &mut WatchRegistryState,
        connection_number: u64,
        change_queue: &Arc<ConnectionChangeQueue>,
    ) -> bool {
        if change_queue.is_ended() {
            return false;
        }
        registry_state
            .change_queue_by_connection_number
            .entry(connection_number)
            .or_insert_with(|| Arc::clone(change_queue));
        true
    }

    /// End one connection: mark its queue ended, then remove its
    /// queue and its watch numbers under the registry lock. Drops
    /// every system watch no other connection holds.
    fn end_connection(&self, connection_watches: &ConnectionWatches) {
        let connection_number = connection_watches.connection_number;
        connection_watches.change_queue.mark_ended();
        let mut locked_registry = self.lock_registry();
        locked_registry
            .registry_state
            .change_queue_by_connection_number
            .remove(&connection_number);
        let removed_folder_watches = locked_registry
            .registry_state
            .remove_connection_watches(connection_number);
        self.unwatch_removed_folders(&mut locked_registry, &removed_folder_watches);
    }

    /// The system watcher, started at the first call. `None` when it cannot start.
    #[cfg(target_os = "macos")]
    fn start_folder_watcher(&self) -> Option<&FolderWatcher> {
        self.folder_watcher
            .get_or_init(|| {
                let raw_event_queue = Arc::clone(&self.raw_event_queue);
                let maximum_followed_count =
                    MAX_FOLLOWED_COUNT.min(read_open_file_soft_limit() / 2);
                let start_result = FolderWatcher::start(maximum_followed_count, move |event| {
                    raw_event_queue.push_event(Ok(event));
                });
                if let Err(start_error) = &start_result {
                    tracing::warn!(%start_error, "the file service system watcher cannot start");
                }
                start_result.ok()
            })
            .as_ref()
    }

    /// Open the entries that the watches of `folders` follow. `entry_names` names
    /// them, or is `None` for every entry. A folder with more than
    /// `maximum_entry_count` of them opens none. While the system watcher has no room,
    /// end the folder watch listed longest ago before the listing. The caller holds no
    /// registry lock.
    #[cfg(target_os = "macos")]
    fn open_followed_entries(
        &self,
        folders: &[(Vec<String>, &File)],
        is_trusted_by_index: &[bool],
        entry_names: Option<&[String]>,
        maximum_entry_count: usize,
        listing_start_sequence: u64,
    ) -> FollowedEntries {
        let followed_names = match entry_names {
            Some(entry_names) => FollowedNames::Named(entry_names.iter().map(Into::into).collect()),
            None => FollowedNames::Every,
        };
        let folder_watcher = if self.watch_limit == 0 {
            None
        } else {
            self.start_folder_watcher()
        };
        let opened_entries_by_index = folders
            .iter()
            .zip(is_trusted_by_index)
            .map(|((folder_path_names, _folder_file), is_trusted)| {
                let folder_watcher = folder_watcher.filter(|_| *is_trusted)?;
                let watch_path = build_watch_path(folder_path_names);
                folder_watcher
                    .open_entries(&watch_path, &followed_names, maximum_entry_count, || {
                        self.evict_oldest_folder_watch_locked(
                            &mut self.lock_registry(),
                            listing_start_sequence,
                        )
                    })
                    .inspect_err(|open_error| {
                        tracing::debug!(%open_error, "a folder gets no change watch");
                    })
                    .ok()
            })
            .collect();
        FollowedEntries {
            followed_names,
            opened_entries_by_index,
            listing_start_sequence,
        }
    }

    /// Remove every watch number of one connection and clear its queue,
    /// under one registry lock, so that no change of a removed watch
    /// reaches the queue after the clear.
    fn drop_lost_connection_watches(&self, connection_watches: &ConnectionWatches) {
        let mut locked_registry = self.lock_registry();
        let removed_folder_watches = locked_registry
            .registry_state
            .remove_connection_watches(connection_watches.connection_number);
        {
            let mut queue_state = connection_watches.change_queue.lock_queue();
            queue_state.queued_changes.clear();
            queue_state.held_watch_numbers.clear();
        }
        self.unwatch_removed_folders(&mut locked_registry, &removed_folder_watches);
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

    /// Give `connection_number` a watch number on a folder watch,
    /// keeping the one it holds, and refresh its listing sequence.
    fn subscribe_connection_locked(
        registry_state: &mut WatchRegistryState,
        folder_path_names: &[String],
        connection_number: u64,
        change_queue: &Arc<ConnectionChangeQueue>,
    ) -> Option<u64> {
        if !Self::ensure_connection_queue_locked(registry_state, connection_number, change_queue) {
            return None;
        }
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
    /// `entry_names` are the entries of each folder that the answer tells about, or
    /// `None` for every entry. On macOS the changes of these entries alone are
    /// certain to be reported.
    ///
    /// A folder gets `None` when no watch stream stands, the connection
    /// has ended, the file system is not trusted, the limit is 0, the
    /// limit is full of folders the same listing watches, the system
    /// watch fails, or the watched path is not the open folder. At a
    /// full limit, the folder watch listed longest ago before this
    /// listing ends, and every connection that held it gets
    /// `WatchEnded`. On macOS the entries that the watches follow have a limit
    /// too, and a folder with more than `maximum_entry_count` entries gets `None`.
    ///
    /// `folders` holds at most [`MAX_WATCH_INSTALL_BATCH_FOLDER_COUNT`] folders.
    ///
    /// The registry state and the system watcher stand under one lock.
    /// The connection check, every reservation, the system watch
    /// update, and every unwatch run while that lock is held.
    pub(crate) fn add_folder_watches(
        self: &Arc<Self>,
        server: &FileServiceCallServer,
        folders: &[(Vec<String>, &File)],
        entry_names: Option<&[String]>,
        maximum_entry_count: usize,
        listing_start_sequence: u64,
    ) -> Vec<Option<u64>> {
        debug_assert!(folders.len() <= MAX_WATCH_INSTALL_BATCH_FOLDER_COUNT);
        let mut watch_numbers: Vec<Option<u64>> = vec![None; folders.len()];
        let connection_watches = {
            let watch_slot = server
                .connection_watch_slot
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            match watch_slot.as_ref() {
                Some(connection_watches) => Arc::clone(connection_watches),
                None => return watch_numbers,
            }
        };
        let connection_number = connection_watches.connection_number;
        let change_queue = Arc::clone(&connection_watches.change_queue);
        if change_queue.is_ended() {
            return watch_numbers;
        }
        let is_trusted_by_index: Vec<bool> = folders
            .iter()
            .map(|(folder_path_names, folder_file)| {
                is_file_system_trusted(folder_file, folder_path_names)
            })
            .collect();
        #[cfg(target_os = "macos")]
        let mut followed_entries = self.open_followed_entries(
            folders,
            &is_trusted_by_index,
            entry_names,
            maximum_entry_count,
            listing_start_sequence,
        );
        #[cfg(not(target_os = "macos"))]
        let _ = (entry_names, maximum_entry_count);
        let mut locked_registry = self.lock_registry();
        let mut reservations: Vec<WatchReservation> = Vec::new();
        for (result_index, (folder_path_names, _folder_file)) in folders.iter().enumerate() {
            if !is_trusted_by_index[result_index] {
                continue;
            }
            if locked_registry
                .registry_state
                .folder_watch_by_folder_names
                .contains_key(folder_path_names)
            {
                #[cfg(target_os = "macos")]
                {
                    locked_registry
                        .registry_state
                        .refresh_listing_sequence(folder_path_names);
                    let is_followed = self.watch_system_folder_locked(
                        &mut locked_registry,
                        &build_watch_path(folder_path_names),
                        &mut followed_entries,
                        result_index,
                    );
                    if !is_followed {
                        continue;
                    }
                }
                watch_numbers[result_index] = Self::subscribe_connection_locked(
                    &mut locked_registry.registry_state,
                    folder_path_names,
                    connection_number,
                    &change_queue,
                );
                continue;
            }
            if !Self::ensure_connection_queue_locked(
                &mut locked_registry.registry_state,
                connection_number,
                &change_queue,
            ) {
                continue;
            }
            if self.watch_limit == 0 {
                continue;
            }
            if locked_registry
                .registry_state
                .folder_watch_by_folder_names
                .len()
                >= self.watch_limit
                && !self
                    .evict_oldest_folder_watch_locked(&mut locked_registry, listing_start_sequence)
            {
                continue;
            }
            let watch_number = locked_registry.registry_state.take_watch_number();
            let listing_sequence = locked_registry.registry_state.take_listing_sequence();
            let watch_path = build_watch_path(folder_path_names);
            locked_registry
                .registry_state
                .folder_watch_by_folder_names
                .insert(
                    folder_path_names.clone(),
                    FolderWatch {
                        watch_path: watch_path.clone(),
                        listing_sequence,
                        watch_number_by_connection_number: HashMap::from([(
                            connection_number,
                            watch_number,
                        )]),
                    },
                );
            locked_registry
                .registry_state
                .folder_names_by_listing_sequence
                .insert(listing_sequence, folder_path_names.clone());
            locked_registry
                .registry_state
                .folder_names_by_watch_path
                .insert(watch_path.clone(), folder_path_names.clone());
            watch_numbers[result_index] = Some(watch_number);
            reservations.push(WatchReservation {
                result_index,
                folder_path_names: folder_path_names.clone(),
                watch_path,
            });
        }
        if !reservations.is_empty() {
            #[cfg(test)]
            self.system_watch_batch_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            #[cfg(target_os = "macos")]
            let is_failed_by_position = self.place_system_watches_locked(
                &mut locked_registry,
                &reservations,
                &mut followed_entries,
            );
            #[cfg(not(target_os = "macos"))]
            let is_failed_by_position =
                self.place_system_watches_locked(&mut locked_registry, &reservations);
            self.settle_reservations_locked(
                &mut locked_registry,
                &reservations,
                is_failed_by_position,
                folders,
                &mut watch_numbers,
            );
        }
        watch_numbers
    }

    /// End the folder watch listed longest ago before `listing_start_sequence`, and
    /// queue `WatchEnded` to every connection that held it. Answers `false` when no
    /// such watch stands. The caller holds the registry lock.
    fn evict_oldest_folder_watch_locked(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        listing_start_sequence: u64,
    ) -> bool {
        let registry_state = &mut locked_registry.registry_state;
        let Some(evicted_folder_watch) = registry_state
            .find_eviction_victim(listing_start_sequence)
            .and_then(|victim_folder_names| {
                registry_state.remove_folder_watch(&victim_folder_names)
            })
        else {
            return false;
        };
        let evicted_folder_watches = [evicted_folder_watch];
        self.unwatch_removed_folders(locked_registry, &evicted_folder_watches);
        Self::queue_watch_ended_locked(&locked_registry.registry_state, &evicted_folder_watches);
        true
    }

    /// Watch the folder at `watch_path`, the folder `folder_index` of the batch
    /// `followed_entries`, and follow its entries. While the system watcher has no
    /// room, end the folder watch listed longest ago before the listing. Answers
    /// whether the folder is watched. The caller holds the registry lock.
    #[cfg(target_os = "macos")]
    fn watch_system_folder_locked(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        watch_path: &Path,
        followed_entries: &mut FollowedEntries,
        folder_index: usize,
    ) -> bool {
        let Some(folder_watcher) = self.start_folder_watcher() else {
            return false;
        };
        let Some(opened_entries) = &mut followed_entries.opened_entries_by_index[folder_index]
        else {
            return false;
        };
        loop {
            let watch_result =
                folder_watcher.watch(watch_path, &followed_entries.followed_names, opened_entries);
            match watch_result {
                Ok(()) => return true,
                Err(FolderWatchError::NoRoom)
                    if self.evict_oldest_folder_watch_locked(
                        locked_registry,
                        followed_entries.listing_start_sequence,
                    ) => {}
                Err(watch_error) => {
                    tracing::debug!(%watch_error, "a folder gets no change watch");
                    return false;
                }
            }
        }
    }

    /// Place the system watch of each reserved folder. Answers which ones failed, by
    /// reservation. The caller holds the registry lock.
    #[cfg(target_os = "macos")]
    fn place_system_watches_locked(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        reservations: &[WatchReservation],
        followed_entries: &mut FollowedEntries,
    ) -> Vec<bool> {
        reservations
            .iter()
            .map(|reservation| {
                !self.watch_system_folder_locked(
                    locked_registry,
                    &reservation.watch_path,
                    followed_entries,
                    reservation.result_index,
                )
            })
            .collect()
    }

    /// Place the system watch of each reserved folder with one update of the system
    /// watcher. Answers which ones failed, by reservation. The caller holds the
    /// registry lock.
    #[cfg(not(target_os = "macos"))]
    fn place_system_watches_locked(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        reservations: &[WatchReservation],
    ) -> Vec<bool> {
        let mut is_failed_by_position = vec![true; reservations.len()];
        if !ensure_system_watcher(locked_registry, &self.raw_event_queue) {
            return is_failed_by_position;
        }
        let Some(system_watcher) = locked_registry.system_watcher.as_mut() else {
            return is_failed_by_position;
        };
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

    /// Check each watched path against its open folder, then keep or drop each
    /// reserved folder watch. The caller holds the registry lock.
    fn settle_reservations_locked(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        reservations: &[WatchReservation],
        mut is_failed_by_position: Vec<bool>,
        folders: &[(Vec<String>, &File)],
        watch_numbers: &mut [Option<u64>],
    ) {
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
        let mut dropped_folder_watches: Vec<RemovedFolderWatch> = Vec::new();
        for (reservation_position, reservation) in reservations.iter().enumerate() {
            let folder_path_names = &reservation.folder_path_names;
            let has_connections = locked_registry
                .registry_state
                .folder_watch_by_folder_names
                .get(folder_path_names)
                .is_some_and(|folder_watch| {
                    !folder_watch.watch_number_by_connection_number.is_empty()
                });
            if is_failed_by_position[reservation_position] || !has_connections {
                dropped_folder_watches.extend(
                    locked_registry
                        .registry_state
                        .remove_folder_watch(folder_path_names),
                );
                watch_numbers[reservation.result_index] = None;
            }
        }
        self.unwatch_removed_folders(locked_registry, &dropped_folder_watches);
    }

    /// Remove this connection's watch number on one folder, and queue
    /// `WatchEnded` to the connection. The system watch goes when no
    /// connection holds the folder any more. A `watch_number` that no
    /// longer stands on the folder removes nothing.
    pub(crate) fn end_folder_watch(
        &self,
        server: &FileServiceCallServer,
        folder_path_names: &[String],
        watch_number: Option<u64>,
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
        let mut locked_registry = self.lock_registry();
        let Some(change_queue) = locked_registry
            .registry_state
            .change_queue_by_connection_number
            .get(&connection_number)
            .cloned()
        else {
            return;
        };
        let Some(folder_watch) = locked_registry
            .registry_state
            .folder_watch_by_folder_names
            .get_mut(folder_path_names)
        else {
            return;
        };
        if let Some(expected_watch_number) = watch_number {
            if folder_watch
                .watch_number_by_connection_number
                .get(&connection_number)
                != Some(&expected_watch_number)
            {
                return;
            }
        }
        if let Some(ended_watch_number) = folder_watch
            .watch_number_by_connection_number
            .remove(&connection_number)
        {
            change_queue.push_change(QueuedChange::WatchEnded {
                watch_number: ended_watch_number,
                folder_path_names: folder_path_names.to_vec(),
            });
        }
        if !folder_watch.watch_number_by_connection_number.is_empty() {
            return;
        }
        if let Some(removed_folder_watch) = locked_registry
            .registry_state
            .remove_folder_watch(folder_path_names)
        {
            self.unwatch_removed_folders(&mut locked_registry, &[removed_folder_watch]);
        }
    }

    /// Mark every connection's queue lost.
    fn mark_every_connection_lost(&self) {
        Self::mark_every_connection_lost_locked(&self.lock_registry().registry_state);
    }

    /// Mark every connection's queue lost. The caller holds the registry lock.
    fn mark_every_connection_lost_locked(registry_state: &WatchRegistryState) {
        for change_queue in registry_state.change_queue_by_connection_number.values() {
            change_queue.mark_lost();
        }
    }

    /// Queue one change to every connection that watches the folder at
    /// `watch_path`. `build_change` takes the connection's watch number and
    /// the folder's names. The caller holds the registry lock.
    fn queue_folder_change_locked(
        registry_state: &WatchRegistryState,
        watch_path: &Path,
        build_change: impl Fn(u64, Vec<String>) -> QueuedChange,
    ) {
        let Some(folder_path_names) = registry_state.folder_names_by_watch_path.get(watch_path)
        else {
            return;
        };
        let Some(folder_watch) = registry_state
            .folder_watch_by_folder_names
            .get(folder_path_names)
        else {
            return;
        };
        for (connection_number, watch_number) in &folder_watch.watch_number_by_connection_number {
            if let Some(change_queue) = registry_state
                .change_queue_by_connection_number
                .get(connection_number)
            {
                change_queue.push_change(build_change(*watch_number, folder_path_names.clone()));
            }
        }
    }

    /// Handle drained raw events under one registry lock, in order. Then drop the
    /// system watch of each folder whose watch ended.
    fn handle_raw_events(&self, event_results: Vec<notify::Result<Event>>) {
        let mut locked_registry = self.lock_registry();
        let mut removed_folder_watches: Vec<RemovedFolderWatch> = Vec::new();
        for event_result in event_results {
            removed_folder_watches.extend(Self::handle_raw_event_locked(
                &mut locked_registry.registry_state,
                event_result,
            ));
        }
        self.unwatch_removed_folders(&mut locked_registry, &removed_folder_watches);
    }

    /// Handle one drained raw event. An error
    /// or a rescan event marks every queue lost. An event on path P
    /// is an `EntryChanged` on the watch of parent(P), when one
    /// stands. A content or attribute event on a watched folder itself is a
    /// `FolderChanged` on its own watch. A remove or a rename of a folder then ends
    /// its folder watch and that of each folder below it. Returns the folder
    /// watches that ended. The caller holds the registry lock.
    fn handle_raw_event_locked(
        registry_state: &mut WatchRegistryState,
        event_result: notify::Result<Event>,
    ) -> Vec<RemovedFolderWatch> {
        let mut removed_folder_watches: Vec<RemovedFolderWatch> = Vec::new();
        let event = match event_result {
            Ok(event) if event.flag() != Some(Flag::Rescan) => event,
            _ => {
                Self::mark_every_connection_lost_locked(registry_state);
                return removed_folder_watches;
            }
        };
        for event_path in &event.paths {
            if let Some(change_kind) = map_notify_event_kind(&event.kind) {
                if let (Some(parent_path), Some(entry_name)) = (
                    event_path.parent(),
                    event_path
                        .file_name()
                        .and_then(|entry_name| entry_name.to_str()),
                ) {
                    Self::queue_folder_change_locked(
                        registry_state,
                        parent_path,
                        |watch_number, folder_path_names| QueuedChange::Entry {
                            watch_number,
                            folder_path_names,
                            entry_name: entry_name.to_string(),
                            change_kind,
                        },
                    );
                }
                if matches!(
                    change_kind,
                    EntryChangeKind::ContentChanged | EntryChangeKind::AttributesChanged
                ) {
                    Self::queue_folder_change_locked(
                        registry_state,
                        event_path,
                        |watch_number, folder_path_names| QueuedChange::Folder {
                            watch_number,
                            folder_path_names,
                        },
                    );
                }
            }
            if is_path_end(&event.kind) {
                let ended_folder_names: Vec<Vec<String>> =
                    list_watched_folders_in(&registry_state.folder_names_by_watch_path, event_path)
                        .cloned()
                        .collect();
                removed_folder_watches.extend(ended_folder_names.iter().filter_map(
                    |folder_path_names| registry_state.remove_folder_watch(folder_path_names),
                ));
            }
        }
        Self::queue_watch_ended_locked(registry_state, &removed_folder_watches);
        removed_folder_watches
    }

    /// Drop the system watch of each folder of `removed_folder_watches`. The caller
    /// holds the registry lock.
    #[cfg(target_os = "macos")]
    fn unwatch_removed_folders(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        removed_folder_watches: &[RemovedFolderWatch],
    ) {
        let Some(Some(folder_watcher)) = self.folder_watcher.get() else {
            return;
        };
        if removed_folder_watches.is_empty() {
            return;
        }
        #[cfg(test)]
        {
            locked_registry.unwatch_update_count += 1;
        }
        #[cfg(not(test))]
        let _ = locked_registry;
        for removed_folder_watch in removed_folder_watches {
            folder_watcher.unwatch(&removed_folder_watch.watch_path);
        }
    }

    /// Drop the system watch of each folder of `removed_folder_watches` with one
    /// update of the system watcher, and one more update after each path that has no
    /// system watch. The caller holds the registry lock.
    #[cfg(not(target_os = "macos"))]
    fn unwatch_removed_folders(
        &self,
        locked_registry: &mut LockedWatchRegistry,
        removed_folder_watches: &[RemovedFolderWatch],
    ) {
        let Some(system_watcher) = locked_registry.system_watcher.as_mut() else {
            return;
        };
        let mut watcher_operations: Vec<notify::PathOp> = removed_folder_watches
            .iter()
            .map(|removed_folder_watch| {
                notify::PathOp::Unwatch(removed_folder_watch.watch_path.clone())
            })
            .collect();
        while !watcher_operations.is_empty() {
            #[cfg(test)]
            {
                locked_registry.unwatch_update_count += 1;
            }
            watcher_operations = match system_watcher.update_paths(watcher_operations) {
                Ok(()) => Vec::new(),
                Err(update_error) => update_error.remaining,
            };
        }
    }
}

/// Make the system watcher at the first install. The callback only
/// enqueues raw events. Answers whether a watcher stands. The caller holds the
/// registry lock.
#[cfg(not(target_os = "macos"))]
fn ensure_system_watcher(
    locked_registry: &mut LockedWatchRegistry,
    raw_event_queue: &Arc<RawEventQueue>,
) -> bool {
    if locked_registry.system_watcher.is_some() {
        return true;
    }
    let callback_queue = Arc::clone(raw_event_queue);
    match notify::recommended_watcher(move |event_result: notify::Result<Event>| {
        callback_queue.push_event(event_result);
    }) {
        Ok(system_watcher) => {
            locked_registry.system_watcher = Some(system_watcher);
            true
        }
        Err(watcher_error) => {
            tracing::warn!(%watcher_error, "the file service system watcher cannot start");
            false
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
/// Register one connection's watches in the registry and in its
/// call server slot. The caller runs this before it spawns the
/// serving thread.
pub(crate) fn register_watch_connection(
    server: &Arc<FileServiceCallServer>,
) -> Arc<ConnectionWatches> {
    let connection_watches = Arc::new(server.watch_registry.register_connection());
    {
        let mut watch_slot = server
            .connection_watch_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        *watch_slot = Some(Arc::clone(&connection_watches));
    }
    connection_watches
}

/// Register the watch connection, then spawn the thread that serves
/// its stream. Returns at once with the serving thread. A spawn
/// failure ends the registration and answers `None`.
pub(crate) fn spawn_watch_stream_serving(
    server: &Arc<FileServiceCallServer>,
    stream_socket: StreamSocket,
) -> Option<std::thread::JoinHandle<()>> {
    let connection_watches = register_watch_connection(server);
    let connection_number = connection_watches.connection_number;
    let served_connection_watches = Arc::clone(&connection_watches);
    let served_server = Arc::clone(server);
    let spawn_result = std::thread::Builder::new()
        .name("koshi-file-service-watch-serve".to_string())
        .spawn(move || {
            serve_watch_stream_with_connection(
                &served_server,
                stream_socket,
                served_connection_watches,
            )
        });
    match spawn_result {
        Ok(serving_thread) => Some(serving_thread),
        Err(_spawn_error) => {
            {
                let mut watch_slot = server
                    .connection_watch_slot
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
                if watch_slot
                    .as_ref()
                    .is_some_and(|slot_watches| slot_watches.connection_number == connection_number)
                {
                    *watch_slot = None;
                }
            }
            let registry = Arc::clone(&server.watch_registry);
            registry.end_connection(&connection_watches);
            None
        }
    }
}

/// Serve one registered watch stream: write its queued changes on a
/// writer thread, and read until the viewer ends its side.
pub(crate) fn serve_watch_stream_with_connection(
    server: &Arc<FileServiceCallServer>,
    stream_socket: StreamSocket,
    connection_watches: Arc<ConnectionWatches>,
) {
    let Ok((mut reader_socket, mut writer_socket, halves_closer)) =
        stream_socket.split_into_halves()
    else {
        server.watch_registry.end_connection(&connection_watches);
        return;
    };
    let halves_closer = Arc::new(halves_closer);
    let registry = Arc::clone(&server.watch_registry);
    let writer_server = Arc::clone(server);
    let writer_connection = Arc::clone(&connection_watches);
    let writer_closer = Arc::clone(&halves_closer);
    let writer_join = std::thread::Builder::new()
        .name("koshi-file-service-watch".to_string())
        .spawn(move || {
            run_watch_writer(&writer_server, &writer_connection, &mut writer_socket);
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
    registry.end_connection(&connection_watches);
    halves_closer.close();
    if let Some(writer_join) = writer_join {
        let _ = writer_join.join();
    }
}

/// Write the connection's queued changes until its queue ends or a
/// write fails. A lost queue drops every watch number of the connection
/// and writes `WatchesLost`. A change of an entry or a folder that a commit
/// changes now waits, with the later changes of its watch, until the commit ends.
fn run_watch_writer(
    server: &FileServiceCallServer,
    connection_watches: &ConnectionWatches,
    writer_socket: &mut StreamSocket,
) {
    let change_queue = &connection_watches.change_queue;
    while let Some(next_change) = change_queue.wait_for_next_change() {
        let watch_record = match next_change {
            Ok(queued_change) => match build_watch_record(server, &queued_change) {
                Ok(watch_record) => watch_record,
                Err(CommitRunning { identity_key }) => {
                    change_queue.hold_change(queued_change);
                    let is_commit_running = server
                        .write_context
                        .commit_gate
                        .release_changes_at_commit_end(&identity_key, change_queue);
                    if !is_commit_running {
                        change_queue.release_held_changes();
                    }
                    continue;
                }
            },
            Err(ChangesLost) => {
                server
                    .watch_registry
                    .drop_lost_connection_watches(connection_watches);
                FileServiceWatchRecord::WatchesLost
            }
        };
        if write_file_service_record(writer_socket, &watch_record).is_err() {
            change_queue.mark_ended();
            return;
        }
    }
}

/// A commit runs on the entry `identity_key`.
struct CommitRunning {
    identity_key: String,
}

/// The record of `queued_change`, with the state that the disk has now.
///
/// # Errors
/// [`CommitRunning`] when a commit changes the folder or the entry now.
fn build_watch_record(
    server: &FileServiceCallServer,
    queued_change: &QueuedChange,
) -> Result<FileServiceWatchRecord, CommitRunning> {
    Ok(match queued_change {
        QueuedChange::Entry {
            watch_number,
            folder_path_names,
            entry_name,
            change_kind,
        } => {
            let entry_path_names = [
                folder_path_names.as_slice(),
                std::slice::from_ref(entry_name),
            ]
            .concat();
            let (last_answer_number, [folder_attributes, attributes]) =
                read_committed_attributes(server, [folder_path_names, &entry_path_names])?;
            FileServiceWatchRecord::EntryChanged {
                watch_number: *watch_number,
                last_answer_number,
                folder_attributes,
                attributes,
                folder_path_names: folder_path_names.clone(),
                entry_name: entry_name.clone(),
                change_kind: *change_kind,
            }
        }
        QueuedChange::Folder {
            watch_number,
            folder_path_names,
        } => {
            let (last_answer_number, [folder_attributes]) =
                read_committed_attributes(server, [folder_path_names])?;
            FileServiceWatchRecord::FolderChanged {
                watch_number: *watch_number,
                last_answer_number,
                folder_attributes,
                folder_path_names: folder_path_names.clone(),
            }
        }
        QueuedChange::WatchEnded {
            watch_number,
            folder_path_names,
        } => FileServiceWatchRecord::WatchEnded {
            watch_number: *watch_number,
            folder_path_names: folder_path_names.clone(),
        },
    })
}

/// The attributes at each of `path_name_lists`, `None` where no entry stands, and the
/// last answer number from before the read. No commit changed one of the entries
/// during the read.
///
/// # Errors
/// [`CommitRunning`] when a commit changes one of the entries now.
fn read_committed_attributes<const PATH_COUNT: usize>(
    server: &FileServiceCallServer,
    path_name_lists: [&[String]; PATH_COUNT],
) -> Result<(u64, [Option<FileServiceAttributes>; PATH_COUNT]), CommitRunning> {
    let commit_gate = &server.write_context.commit_gate;
    loop {
        let ended_commit_count = commit_gate.count_ended_commits();
        let last_answer_number = server.last_answer_number.load(Ordering::SeqCst);
        let entry_stats = path_name_lists.map(|path_names| {
            resolve_entry_path(path_names)
                .and_then(|resolved| stat_entry(&resolved))
                .ok()
        });
        let mut has_commit_ended = false;
        for entry_stat in entry_stats.iter().flatten() {
            match commit_gate.find_commit_overlap(&entry_stat.identity_key, ended_commit_count) {
                CommitOverlap::None => {}
                CommitOverlap::Ended => has_commit_ended = true,
                CommitOverlap::Running => {
                    return Err(CommitRunning {
                        identity_key: entry_stat.identity_key.clone(),
                    })
                }
            }
        }
        if !has_commit_ended {
            let attributes =
                entry_stats.map(|entry_stat| entry_stat.map(|entry_stat| entry_stat.attributes()));
            return Ok((last_answer_number, attributes));
        }
    }
}
