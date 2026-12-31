//! Watches of single folders on macOS.
//!
//! A [`FolderWatcher`] reports the changes of the folders it watches and of the
//! entries right in them. It reports nothing of what is below a subfolder.
//! Example: with `/home/user` watched, a new `/home/user/notes.txt` is reported,
//! and a new `/home/user/project/main.rs` is not.
//!
//! One kernel queue holds one open file for each watched folder and one for
//! each entry that the watcher follows. The files that [`FolderWatcher::open_entries`]
//! opens take room of the watcher's limit before they open. [`FolderWatcher::watch`]
//! turns that room into the room of the watch. A write into a folder makes the watch
//! thread read the followed names of that folder again and compare them with the
//! names that stood there before.
//!
//! The kernel gives no events for an entry that this account cannot open, for a
//! socket, a FIFO and a device, and for a file whose bytes are not on this
//! machine. The watch thread checks the attributes of each such entry every
//! second. While no such entry is followed, the thread runs only
//! after an event.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fmt;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirEntryExt, FileTypeExt, MetadataExt as _, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use notify::event::{
    CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind};

use crate::stored_name::read_stored_name;

#[cfg(test)]
mod tests;

/// How long the watch thread waits at least after it handled events. The changes
/// of one entry in that time give one event.
const REPORT_INTERVAL: Duration = Duration::from_millis(100);

/// How many times longer than its last pass the watch thread waits before the
/// next one.
const PASS_WAIT_FACTOR: u32 = 20;

/// The longest wait of the watch thread after a pass. A change gives its event
/// after this wait and two passes at most.
const MAX_PASS_WAIT_DURATION: Duration = Duration::from_secs(2);

/// How often at most the attributes of the entries with no kernel events are
/// checked.
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How many times longer than the last check the next check waits.
const CHECK_WAIT_FACTOR: u32 = 100;

/// The longest wait between the end of a check and the next check.
const MAX_CHECK_WAIT_DURATION: Duration = Duration::from_secs(10);

/// The most entries with no kernel events that one watcher follows.
const MAX_CHECKED_ENTRY_COUNT: usize = 1024;

/// The most events that one call takes from the kernel queue.
const MAX_QUEUE_EVENT_COUNT: usize = 256;

/// The identity of the user event that wakes the watch thread.
const WAKE_EVENT_NUMBER: usize = 0;

/// The changes of a folder entry's own attributes, and the changes after which
/// its path names another entry or none.
const FOLDER_ENTRY_NOTES: u32 =
    libc::NOTE_ATTRIB | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;

/// [`FOLDER_ENTRY_NOTES`], and the writes. The kernel reports a new, a renamed and a
/// deleted name as a write of the folder that holds it.
const WRITE_NOTES: u32 = FOLDER_ENTRY_NOTES | libc::NOTE_WRITE | libc::NOTE_EXTEND;

/// The file flag of an entry whose bytes are not on this machine
/// (`SF_DATALESS` of `sys/stat.h`).
const DATALESS_FILE_FLAG: u32 = 0x4000_0000;

/// The entries of a folder that a watch follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FollowedNames {
    /// Every entry that stands in the folder, now and after each change.
    Every,
    /// The entries with these names, whether they stand now or not.
    Named(BTreeSet<OsString>),
}

impl FollowedNames {
    fn has_name(&self, entry_name: &OsStr) -> bool {
        match self {
            FollowedNames::Every => true,
            FollowedNames::Named(entry_names) => entry_names.contains(entry_name),
        }
    }

    fn has_all_names(&self, other_names: &FollowedNames) -> bool {
        match (self, other_names) {
            (FollowedNames::Every, _) => true,
            (FollowedNames::Named(_), FollowedNames::Every) => false,
            (FollowedNames::Named(entry_names), FollowedNames::Named(other_entry_names)) => {
                entry_names.is_superset(other_entry_names)
            }
        }
    }

    fn join(&self, other_names: &FollowedNames) -> FollowedNames {
        match (self, other_names) {
            (FollowedNames::Named(entry_names), FollowedNames::Named(other_entry_names)) => {
                FollowedNames::Named(entry_names.union(other_entry_names).cloned().collect())
            }
            _ => FollowedNames::Every,
        }
    }

    /// The names of this one that `other_names` does not follow.
    fn exclude(&self, other_names: &FollowedNames) -> FollowedNames {
        match (self, other_names) {
            (FollowedNames::Named(entry_names), FollowedNames::Named(other_entry_names)) => {
                FollowedNames::Named(entry_names.difference(other_entry_names).cloned().collect())
            }
            _ => self.clone(),
        }
    }

    /// How many names are given by name. `0` for [`FollowedNames::Every`].
    fn count_given_names(&self) -> usize {
        match self {
            FollowedNames::Every => 0,
            FollowedNames::Named(entry_names) => entry_names.len(),
        }
    }
}

/// Why a folder is not watched.
#[derive(Debug)]
pub enum FolderWatchError {
    /// The watcher has no room for the folder until other watches end.
    NoRoom,
    /// The folder holds more entries than the caller allows, or than the watcher can
    /// follow with no other watch.
    TooManyEntries,
    /// The folder, or an entry of it, cannot be opened or read.
    Io(io::Error),
}

impl From<io::Error> for FolderWatchError {
    fn from(io_error: io::Error) -> FolderWatchError {
        FolderWatchError::Io(io_error)
    }
}

impl fmt::Display for FolderWatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FolderWatchError::NoRoom => formatter.write_str("too many files are watched"),
            FolderWatchError::TooManyEntries => {
                formatter.write_str("the folder holds too many entries")
            }
            FolderWatchError::Io(io_error) => io_error.fmt(formatter),
        }
    }
}

impl std::error::Error for FolderWatchError {}

/// One entry, open for events alone.
struct EventFile {
    file: File,
    length_bytes: u64,
    is_folder: bool,
}

/// One entry before a watch follows it. `event_file` is `None` for an entry with no
/// kernel events.
struct OpenedEntry {
    inode_number: u64,
    event_file: Option<EventFile>,
}

/// Entries of one folder, open before the watch of the folder is placed. They hold
/// room of the watcher's limit until [`FolderWatcher::watch`] takes them. A drop
/// closes the entries that no watch took, then gives their room back.
#[derive(Default)]
pub struct OpenedEntries {
    entry_by_name: HashMap<OsString, OpenedEntry>,
    reserved_room: Option<ReservedRoom>,
}

/// The reservation `reservation_number` of a watcher's limit. A drop ends it when it
/// stands, and wakes the calls that wait for its end.
struct ReservedRoom {
    watched_folders: Arc<Mutex<WatchedFolders>>,
    reservation_ended: Arc<Condvar>,
    reservation_number: usize,
}

impl Drop for ReservedRoom {
    fn drop(&mut self) {
        lock(&self.watched_folders)
            .reservation_by_number
            .remove(&self.reservation_number);
        self.reservation_ended.notify_all();
    }
}

/// The files that one call opens for the watch of the folder at `folder_path`.
struct OpenFileReservation {
    folder_path: Arc<Path>,
    file_count: usize,
}

/// One entry that a watch follows.
struct FollowedEntry {
    inode_number: u64,
    event_file: Option<EventFile>,
    follow_number: usize,
    /// Whether the last name of the entry was deleted.
    is_deleted: bool,
}

/// One watched folder. Dropping it ends its events.
struct WatchedFolder {
    _folder_file: File,
    follow_number: usize,
    followed_names: FollowedNames,
    entry_by_name: HashMap<OsString, FollowedEntry>,
}

impl WatchedFolder {
    /// How much of the watcher's limit the folder takes: itself, and each entry
    /// and each name it follows.
    fn count_followed(&self) -> usize {
        1 + self
            .entry_by_name
            .len()
            .max(self.followed_names.count_given_names())
    }
}

/// What the kernel reports events of.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FollowTarget {
    Folder(Arc<Path>),
    Entry(Arc<Path>, OsString),
}

/// What tells whether an entry with no kernel events changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckedAttributes {
    inode_number: u64,
    length_bytes: u64,
    change_time: (i64, i64),
}

/// The checked attributes of the entry at `entry_path`. `None` when none stands.
fn read_checked_attributes(entry_path: &Path) -> Option<CheckedAttributes> {
    let metadata = std::fs::symlink_metadata(entry_path).ok()?;
    Some(CheckedAttributes {
        inode_number: metadata.ino(),
        length_bytes: metadata.len(),
        change_time: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

/// Every watched folder of one watcher.
struct WatchedFolders {
    maximum_followed_count: usize,
    folder_by_path: HashMap<Arc<Path>, WatchedFolder>,
    target_by_follow_number: HashMap<usize, FollowTarget>,
    /// The followed entries with no kernel events, by the path of their folder and
    /// their name, with the attributes of the last check.
    checked_entries: BTreeMap<(Arc<Path>, OsString), Option<CheckedAttributes>>,
    next_follow_number: usize,
    reservation_by_number: HashMap<usize, OpenFileReservation>,
    next_reservation_number: usize,
}

/// The watches of single folders, and the thread that reports their changes.
/// Dropping it ends the thread.
pub struct FolderWatcher {
    kernel_queue: Arc<OwnedFd>,
    watched_folders: Arc<Mutex<WatchedFolders>>,
    /// Notified each time a reservation of [`WatchedFolders`] ends.
    reservation_ended: Arc<Condvar>,
    is_stopped: Arc<AtomicBool>,
    report_event: Arc<dyn Fn(Event) + Send + Sync>,
    maximum_followed_count: usize,
}

impl FolderWatcher {
    /// Start with no watched folder. All watched folders, the entries they follow
    /// and the entries that [`Self::open_entries`] opened are at most
    /// `maximum_followed_count`.
    ///
    /// `report_event` takes each change:
    /// - `Create`, `Remove` and `Modify(Name)` of a followed name. A rename inside
    ///   a folder is a `Modify(Name)` of both names. A name that another entry took
    ///   over is a `Modify(Name)`.
    /// - `Modify(Data)` of a followed file, and `Modify(Metadata(Any))` of a followed
    ///   entry or a watched folder.
    /// - `Modify(Metadata(WriteTime))` of a watched folder, when only names that the
    ///   watch does not follow changed in it.
    /// - `Remove` or `Modify(Name)` of a watched folder itself, when its path names
    ///   another folder or none, or when it can no longer be watched. Its watch
    ///   ends.
    /// - An event with the flag `Rescan` and no path, when the thread ends on an
    ///   error of the kernel queue.
    ///
    /// # Errors
    /// The error of a kernel queue or of a thread that cannot start.
    pub fn start(
        maximum_followed_count: usize,
        report_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> io::Result<FolderWatcher> {
        // SAFETY: `kqueue` takes no argument and gives a new descriptor.
        let queue_descriptor = unsafe { libc::kqueue() };
        if queue_descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor is new, and nothing else owns it.
        let kernel_queue = Arc::new(unsafe { OwnedFd::from_raw_fd(queue_descriptor) });
        koshi_ipc::forward_stream::set_descriptor_close_on_exec(queue_descriptor, true)?;
        add_queue_events(
            &kernel_queue,
            &[build_wake_event(libc::EV_ADD | libc::EV_CLEAR, 0)],
        )?;
        let folder_watcher = FolderWatcher {
            kernel_queue,
            watched_folders: Arc::new(Mutex::new(WatchedFolders {
                maximum_followed_count,
                folder_by_path: HashMap::new(),
                target_by_follow_number: HashMap::new(),
                checked_entries: BTreeMap::new(),
                next_follow_number: WAKE_EVENT_NUMBER + 1,
                reservation_by_number: HashMap::new(),
                next_reservation_number: 0,
            })),
            reservation_ended: Arc::new(Condvar::new()),
            is_stopped: Arc::new(AtomicBool::new(false)),
            report_event: Arc::new(report_event),
            maximum_followed_count,
        };
        let thread_queue = Arc::clone(&folder_watcher.kernel_queue);
        let thread_folders = Arc::clone(&folder_watcher.watched_folders);
        let is_thread_stopped = Arc::clone(&folder_watcher.is_stopped);
        let report_thread_event = Arc::clone(&folder_watcher.report_event);
        std::thread::Builder::new()
            .name("koshi-folder-watch".to_string())
            .spawn(move || {
                run_watch_loop(
                    &thread_queue,
                    &thread_folders,
                    &is_thread_stopped,
                    &*report_thread_event,
                );
            })?;
        Ok(folder_watcher)
    }

    /// Whether the folder at `folder_path` is watched with all of `followed_names`.
    #[must_use]
    pub fn is_following(&self, folder_path: &Path, followed_names: &FollowedNames) -> bool {
        lock(&self.watched_folders).is_following(folder_path, followed_names)
    }

    /// Open the entries `followed_names` of the folder at `folder_path` for
    /// [`Self::watch`]. An entry that a watch follows already is not opened. The
    /// files open with no lock of the watcher held, after they took their room of the
    /// limit.
    ///
    /// While the watcher has no room, the call waits for another call that opens
    /// entries of the same folder. When none does, it calls `end_oldest_watch`, which
    /// ends one watch, or returns `false` when it can end none. The caller of this
    /// function holds no other [`OpenedEntries`], and no lock that a holder of one
    /// takes.
    ///
    /// Example: 9 of 10 places are taken, and the folder holds 2 files.
    /// `end_oldest_watch` runs until 3 places are free, one for the folder and one for
    /// each file. Then the files open.
    ///
    /// # Errors
    /// - [`FolderWatchError::TooManyEntries`] for a folder with more than
    ///   `maximum_entry_count` of the entries, or with more than the watcher can follow.
    ///   No watch ends for it.
    /// - [`FolderWatchError::NoRoom`] when `end_oldest_watch` returned `false`.
    /// - The error of a folder that cannot be read or of a full table of open files.
    pub fn open_entries(
        &self,
        folder_path: &Path,
        followed_names: &FollowedNames,
        maximum_entry_count: usize,
        end_oldest_watch: impl FnMut() -> bool,
    ) -> Result<OpenedEntries, FolderWatchError> {
        if self.is_following(folder_path, followed_names) {
            return Ok(OpenedEntries::default());
        }
        let mut listed_entries = list_entries(folder_path, followed_names)?;
        if listed_entries.len() > maximum_entry_count
            || listed_entries.len() >= self.maximum_followed_count
        {
            return Err(FolderWatchError::TooManyEntries);
        }
        let reserved_room = self.reserve_room(
            folder_path,
            followed_names,
            &mut listed_entries,
            end_oldest_watch,
        )?;
        let entry_by_name = listed_entries
            .into_iter()
            .map(|(entry_name, inode_number)| {
                let opened_entry = open_entry(&folder_path.join(&entry_name), inode_number)?;
                Ok((entry_name, opened_entry))
            })
            .collect::<io::Result<_>>()?;
        Ok(OpenedEntries {
            entry_by_name,
            reserved_room: Some(reserved_room),
        })
    }

    /// Take the room that the watch of the folder at `folder_path` needs for
    /// `listed_entries`, and leave only the entries to open in `listed_entries`. The
    /// wait and `end_oldest_watch` are those of [`Self::open_entries`].
    ///
    /// # Errors
    /// [`FolderWatchError::NoRoom`] when `end_oldest_watch` returned `false`.
    fn reserve_room(
        &self,
        folder_path: &Path,
        followed_names: &FollowedNames,
        listed_entries: &mut HashMap<OsString, u64>,
        mut end_oldest_watch: impl FnMut() -> bool,
    ) -> Result<ReservedRoom, FolderWatchError> {
        let mut watched_folders = lock(&self.watched_folders);
        loop {
            if watched_folders.is_following(folder_path, followed_names) {
                listed_entries.clear();
            }
            let file_count = watched_folders.count_files_to_open(folder_path, listed_entries);
            if watched_folders.count_taken() + file_count <= self.maximum_followed_count {
                listed_entries.retain(|entry_name, inode_number| {
                    !watched_folders.is_entry_followed(folder_path, entry_name, *inode_number)
                });
                let reservation_number = watched_folders.add_reservation(folder_path, file_count);
                return Ok(ReservedRoom {
                    watched_folders: Arc::clone(&self.watched_folders),
                    reservation_ended: Arc::clone(&self.reservation_ended),
                    reservation_number,
                });
            }
            if watched_folders.has_reservation(folder_path) {
                watched_folders = self
                    .reservation_ended
                    .wait(watched_folders)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            drop(watched_folders);
            if !end_oldest_watch() {
                return Err(FolderWatchError::NoRoom);
            }
            watched_folders = lock(&self.watched_folders);
        }
    }

    /// Watch the folder at `folder_path` and follow `followed_names` in it, next to the
    /// names that a standing watch of the folder follows. Each change after the
    /// return is reported. Takes the entries it needs from `opened_entries`, and
    /// opens the others itself. A new or a larger watch closes the entries that it
    /// does not need and ends their reservation, so each open file counts once.
    ///
    /// # Errors
    /// The folder has no new watch after an error. A standing watch stays, or it
    /// ends with its event.
    pub fn watch(
        &self,
        folder_path: &Path,
        followed_names: &FollowedNames,
        opened_entries: &mut OpenedEntries,
    ) -> Result<(), FolderWatchError> {
        let mut events = Vec::new();
        let (watch_result, has_checked_entries) = {
            let mut watched_folders = lock(&self.watched_folders);
            let watch_result = watched_folders.watch_folder(
                &self.kernel_queue,
                folder_path,
                followed_names,
                opened_entries,
                &mut events,
            );
            (watch_result, !watched_folders.checked_entries.is_empty())
        };
        if has_checked_entries {
            self.wake_thread();
        }
        for event in events {
            (self.report_event)(event);
        }
        watch_result
    }

    /// End the watch of the folder at `folder_path`. A folder with no watch changes
    /// nothing.
    pub fn unwatch(&self, folder_path: &Path) {
        lock(&self.watched_folders).remove_folder(folder_path);
    }

    fn wake_thread(&self) {
        let wake_event = build_wake_event(0, libc::NOTE_TRIGGER);
        if let Err(wake_error) = add_queue_events(&self.kernel_queue, &[wake_event]) {
            tracing::warn!(%wake_error, "the folder watch thread did not wake");
        }
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.is_stopped.store(true, Ordering::SeqCst);
        self.wake_thread();
    }
}

fn lock(watched_folders: &Mutex<WatchedFolders>) -> MutexGuard<'_, WatchedFolders> {
    watched_folders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The inode number of the entry `entry_name` in the folder at `folder_path`.
/// `None` when no entry stands under that exact stored name.
fn find_entry(folder_path: &Path, entry_name: &OsStr) -> io::Result<Option<u64>> {
    let entry_path = folder_path.join(entry_name);
    let entry_path_text = CString::new(entry_path.as_os_str().as_bytes())?;
    let find_result = read_stored_name(libc::AT_FDCWD, &entry_path_text).and_then(|stored_name| {
        let metadata = std::fs::symlink_metadata(&entry_path)?;
        Ok((stored_name == entry_name).then(|| metadata.ino()))
    });
    match find_result {
        Err(find_error) if find_error.kind() == io::ErrorKind::NotFound => Ok(None),
        find_result => find_result,
    }
}

/// The entries `followed_names` that stand in the folder at `folder_path` now: the
/// inode number of each one, by its stored name.
fn list_entries(
    folder_path: &Path,
    followed_names: &FollowedNames,
) -> io::Result<HashMap<OsString, u64>> {
    match followed_names {
        FollowedNames::Every => std::fs::read_dir(folder_path)?
            .map(|folder_entry| {
                folder_entry.map(|folder_entry| (folder_entry.file_name(), folder_entry.ino()))
            })
            .collect(),
        FollowedNames::Named(entry_names) => {
            let mut inode_by_name = HashMap::new();
            for entry_name in entry_names {
                if let Some(inode_number) = find_entry(folder_path, entry_name)? {
                    inode_by_name.insert(entry_name.clone(), inode_number);
                }
            }
            Ok(inode_by_name)
        }
    }
}

/// Whether the kernel gives events for the entry with no effect on a program that
/// uses it.
fn has_kernel_events(metadata: &Metadata) -> bool {
    let file_type = metadata.file_type();
    let is_special = file_type.is_socket()
        || file_type.is_fifo()
        || file_type.is_char_device()
        || file_type.is_block_device();
    !is_special && metadata.st_flags() & DATALESS_FILE_FLAG == 0
}

/// Open the entry `inode_number` at `entry_path` for events alone. The descriptor
/// lets the volume unmount. An entry that cannot be opened has no event file.
///
/// # Errors
/// The error of a full table of open files.
fn open_entry(entry_path: &Path, inode_number: u64) -> io::Result<OpenedEntry> {
    let unopened_entry = OpenedEntry {
        inode_number,
        event_file: None,
    };
    let Ok(metadata) = std::fs::symlink_metadata(entry_path) else {
        return Ok(unopened_entry);
    };
    if !has_kernel_events(&metadata) {
        return Ok(unopened_entry);
    }
    let open_result = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY | libc::O_SYMLINK | libc::O_NONBLOCK)
        .open(entry_path);
    match open_result {
        Ok(file) => Ok(OpenedEntry {
            event_file: Some(EventFile {
                file,
                length_bytes: metadata.len(),
                is_folder: metadata.is_dir(),
            }),
            ..unopened_entry
        }),
        Err(open_error)
            if matches!(open_error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) =>
        {
            Err(open_error)
        }
        Err(_) => Ok(unopened_entry),
    }
}

fn build_event(event_kind: EventKind, path: &Path) -> Event {
    Event::new(event_kind).add_path(path.to_path_buf())
}

const RENAMED: EventKind = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
const CONTENT_CHANGED: EventKind = EventKind::Modify(ModifyKind::Data(DataChange::Any));
const ATTRIBUTES_CHANGED: EventKind = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));

/// The kind of the event of a watched folder in which only names changed that the
/// watch does not follow.
pub const OTHER_NAMES_CHANGED: EventKind =
    EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime));

impl WatchedFolders {
    /// How much of the limit the watched folders and the reservations take.
    fn count_taken(&self) -> usize {
        let followed_count: usize = self
            .folder_by_path
            .values()
            .map(WatchedFolder::count_followed)
            .sum();
        let reserved_count: usize = self
            .reservation_by_number
            .values()
            .map(|reservation| reservation.file_count)
            .sum();
        followed_count + reserved_count
    }

    /// Whether the folder at `folder_path` is watched with all of `followed_names`.
    fn is_following(&self, folder_path: &Path, followed_names: &FollowedNames) -> bool {
        self.folder_by_path
            .get(folder_path)
            .is_some_and(|watched_folder| {
                watched_folder.followed_names.has_all_names(followed_names)
            })
    }

    /// Whether the watch of the folder at `folder_path` follows the entry
    /// `inode_number` under the name `entry_name`.
    fn is_entry_followed(&self, folder_path: &Path, entry_name: &OsStr, inode_number: u64) -> bool {
        self.folder_by_path
            .get(folder_path)
            .and_then(|watched_folder| watched_folder.entry_by_name.get(entry_name))
            .is_some_and(|followed_entry| followed_entry.inode_number == inode_number)
    }

    /// How many files the watch of the folder at `folder_path` opens to follow
    /// `listed_entries`: the folder itself, unless it is watched, and each entry
    /// that its watch does not follow.
    fn count_files_to_open(
        &self,
        folder_path: &Path,
        listed_entries: &HashMap<OsString, u64>,
    ) -> usize {
        if !self.folder_by_path.contains_key(folder_path) {
            return 1 + listed_entries.len();
        }
        listed_entries
            .iter()
            .filter(|(entry_name, inode_number)| {
                !self.is_entry_followed(folder_path, entry_name, **inode_number)
            })
            .count()
    }

    /// Whether a call opens entries of the folder at `folder_path` now.
    fn has_reservation(&self, folder_path: &Path) -> bool {
        self.reservation_by_number
            .values()
            .any(|reservation| &*reservation.folder_path == folder_path)
    }

    /// Reserve `file_count` of the limit for the folder at `folder_path`. Gives the
    /// number of the reservation.
    fn add_reservation(&mut self, folder_path: &Path, file_count: usize) -> usize {
        let reservation_number = self.next_reservation_number;
        self.next_reservation_number += 1;
        self.reservation_by_number.insert(
            reservation_number,
            OpenFileReservation {
                folder_path: Arc::from(folder_path),
                file_count,
            },
        );
        reservation_number
    }

    /// How much of the limit the reservation of `opened_entries` takes. `0` when none
    /// stands.
    fn count_reserved(&self, opened_entries: &OpenedEntries) -> usize {
        opened_entries
            .reserved_room
            .as_ref()
            .and_then(|reserved_room| {
                self.reservation_by_number
                    .get(&reserved_room.reservation_number)
            })
            .map_or(0, |reservation| reservation.file_count)
    }

    /// Close the entries left in `opened_entries` and end their reservation.
    fn end_reservation(&mut self, opened_entries: &mut OpenedEntries) {
        opened_entries.entry_by_name.clear();
        if let Some(reserved_room) = &opened_entries.reserved_room {
            self.reservation_by_number
                .remove(&reserved_room.reservation_number);
        }
    }

    /// Check that the folder at `folder_path` can take `followed_count` of the limit.
    /// The room that `opened_entries` holds is free for it.
    fn check_room(
        &self,
        folder_path: &Path,
        followed_count: usize,
        opened_entries: &OpenedEntries,
    ) -> Result<(), FolderWatchError> {
        if followed_count > self.maximum_followed_count {
            return Err(FolderWatchError::TooManyEntries);
        }
        let standing_count = self
            .folder_by_path
            .get(folder_path)
            .map_or(0, WatchedFolder::count_followed);
        let other_count = self.count_taken() - standing_count - self.count_reserved(opened_entries);
        if other_count + followed_count > self.maximum_followed_count {
            return Err(FolderWatchError::NoRoom);
        }
        Ok(())
    }

    fn take_follow_number(&mut self, follow_target: FollowTarget) -> usize {
        let follow_number = self.next_follow_number;
        self.next_follow_number += 1;
        self.target_by_follow_number
            .insert(follow_number, follow_target);
        follow_number
    }

    /// The body of [`FolderWatcher::watch`]. `events` takes the changes to report.
    fn watch_folder(
        &mut self,
        kernel_queue: &OwnedFd,
        folder_path: &Path,
        followed_names: &FollowedNames,
        opened_entries: &mut OpenedEntries,
        events: &mut Vec<Event>,
    ) -> Result<(), FolderWatchError> {
        let standing_names = self
            .folder_by_path
            .get(folder_path)
            .map(|watched_folder| watched_folder.followed_names.clone());
        let next_names = match &standing_names {
            Some(standing_names) if standing_names.has_all_names(followed_names) => return Ok(()),
            Some(standing_names) => standing_names.join(followed_names),
            None => followed_names.clone(),
        };
        let standing_entry_count = self
            .folder_by_path
            .get(folder_path)
            .map_or(0, |watched_folder| watched_folder.entry_by_name.len());
        let expected_entry_count = (standing_entry_count + opened_entries.entry_by_name.len())
            .max(next_names.count_given_names());
        self.check_room(folder_path, 1 + expected_entry_count, opened_entries)?;
        match self.folder_by_path.get_mut(folder_path) {
            Some(watched_folder) => watched_folder.followed_names = next_names,
            None => self.add_folder(kernel_queue, folder_path, next_names)?,
        }
        let is_standing = standing_names.is_some();
        let previous_names =
            standing_names.unwrap_or_else(|| FollowedNames::Named(BTreeSet::new()));
        let refresh_result = self.refresh_folder(
            kernel_queue,
            folder_path,
            &followed_names.exclude(&previous_names),
            &previous_names,
            opened_entries,
            events,
        );
        if refresh_result.is_err() {
            self.remove_folder(folder_path);
            if is_standing {
                events.push(build_event(RENAMED, folder_path));
            }
        } else {
            self.end_reservation(opened_entries);
        }
        refresh_result.map(|_has_changed| ())
    }

    /// Add the watch of the folder at `folder_path` with no entry yet.
    fn add_folder(
        &mut self,
        kernel_queue: &OwnedFd,
        folder_path: &Path,
        followed_names: FollowedNames,
    ) -> io::Result<()> {
        let folder_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EVTONLY | libc::O_DIRECTORY)
            .open(folder_path)?;
        let folder_path: Arc<Path> = Arc::from(folder_path);
        let follow_number = self.take_follow_number(FollowTarget::Folder(Arc::clone(&folder_path)));
        let queue_event = build_follow_event(&folder_file, WRITE_NOTES, follow_number);
        self.folder_by_path.insert(
            Arc::clone(&folder_path),
            WatchedFolder {
                _folder_file: folder_file,
                follow_number,
                followed_names,
                entry_by_name: HashMap::new(),
            },
        );
        add_queue_events(kernel_queue, &[queue_event])
            .inspect_err(|_queue_error| self.remove_folder(&folder_path))
    }

    fn remove_folder(&mut self, folder_path: &Path) {
        let Some((folder_path, watched_folder)) = self.folder_by_path.remove_entry(folder_path)
        else {
            return;
        };
        self.target_by_follow_number
            .remove(&watched_folder.follow_number);
        for (entry_name, followed_entry) in watched_folder.entry_by_name {
            self.forget_entry(&folder_path, entry_name, &followed_entry);
        }
    }

    /// Remove an entry that left its folder's map from the other maps.
    fn forget_entry(
        &mut self,
        folder_path: &Arc<Path>,
        entry_name: OsString,
        followed_entry: &FollowedEntry,
    ) {
        self.target_by_follow_number
            .remove(&followed_entry.follow_number);
        if followed_entry.event_file.is_none() {
            self.checked_entries
                .remove(&(Arc::clone(folder_path), entry_name));
        }
    }

    fn remove_entry(&mut self, folder_path: &Arc<Path>, entry_name: &OsStr) {
        let removed_entry = self
            .folder_by_path
            .get_mut(folder_path)
            .and_then(|watched_folder| watched_folder.entry_by_name.remove(entry_name));
        if let Some(removed_entry) = removed_entry {
            self.forget_entry(folder_path, entry_name.to_os_string(), &removed_entry);
        }
    }

    /// Follow `opened_entry`. Gives the queue event that starts its kernel events.
    fn add_entry(
        &mut self,
        folder_path: &Arc<Path>,
        entry_name: OsString,
        opened_entry: OpenedEntry,
    ) -> Option<libc::kevent> {
        let follow_number = self.take_follow_number(FollowTarget::Entry(
            Arc::clone(folder_path),
            entry_name.clone(),
        ));
        let queue_event = opened_entry.event_file.as_ref().map(|event_file| {
            let followed_notes = if event_file.is_folder {
                FOLDER_ENTRY_NOTES
            } else {
                WRITE_NOTES
            };
            build_follow_event(&event_file.file, followed_notes, follow_number)
        });
        if queue_event.is_none() {
            self.checked_entries.insert(
                (Arc::clone(folder_path), entry_name.clone()),
                read_checked_attributes(&folder_path.join(&entry_name)),
            );
        }
        let watched_folder = self.folder_by_path.get_mut(folder_path)?;
        watched_folder.entry_by_name.insert(
            entry_name,
            FollowedEntry {
                inode_number: opened_entry.inode_number,
                event_file: opened_entry.event_file,
                follow_number,
                is_deleted: false,
            },
        );
        queue_event
    }

    /// Read the names `read_names` of the folder at `folder_path` again. Follow the new
    /// entries, let go of the ones that are gone, and add each change to `events`. A
    /// new name that is not in `previous_names` adds no event. Returns whether an event
    /// was added.
    ///
    /// # Errors
    /// The watch of the folder follows only a part of the entries after an error.
    /// The caller ends it.
    fn refresh_folder(
        &mut self,
        kernel_queue: &OwnedFd,
        folder_path: &Path,
        read_names: &FollowedNames,
        previous_names: &FollowedNames,
        opened_entries: &mut OpenedEntries,
        events: &mut Vec<Event>,
    ) -> Result<bool, FolderWatchError> {
        let Some((folder_path, watched_folder)) = self.folder_by_path.get_key_value(folder_path)
        else {
            return Ok(false);
        };
        let folder_path = Arc::clone(folder_path);
        let listed_entries = list_entries(&folder_path, read_names)?;
        let followed_count = 1 + listed_entries
            .len()
            .max(watched_folder.followed_names.count_given_names());
        let gone_entries: Vec<(OsString, u64)> = watched_folder
            .entry_by_name
            .iter()
            .filter(|(entry_name, _)| {
                read_names.has_name(entry_name) && !listed_entries.contains_key(*entry_name)
            })
            .map(|(entry_name, followed_entry)| (entry_name.clone(), followed_entry.inode_number))
            .collect();
        self.check_room(&folder_path, followed_count, opened_entries)?;
        for (entry_name, _) in &gone_entries {
            self.remove_entry(&folder_path, entry_name);
        }

        let mut queue_events = Vec::new();
        let mut replaced_entries = Vec::new();
        let mut new_entries = Vec::new();
        for (entry_name, inode_number) in listed_entries {
            let standing_entry = self
                .folder_by_path
                .get_mut(&folder_path)
                .and_then(|watched_folder| watched_folder.entry_by_name.get_mut(&entry_name));
            let is_replaced = standing_entry.is_some();
            if let Some(standing_entry) = standing_entry {
                // A folder names the entry below a mount point, and a path names the
                // root of the mounted volume.
                let is_same_entry = standing_entry.inode_number == inode_number
                    || find_entry(&folder_path, &entry_name)? == Some(standing_entry.inode_number);
                if is_same_entry && !standing_entry.is_deleted {
                    standing_entry.inode_number = inode_number;
                    continue;
                }
            }
            let opened_entry = match opened_entries.entry_by_name.remove(&entry_name) {
                Some(opened_entry) if opened_entry.inode_number == inode_number => opened_entry,
                _ => open_entry(&folder_path.join(&entry_name), inode_number)?,
            };
            if is_replaced {
                self.remove_entry(&folder_path, &entry_name);
                replaced_entries.push((entry_name.clone(), inode_number));
            } else if previous_names.has_name(&entry_name) {
                new_entries.push((entry_name.clone(), inode_number));
            }
            queue_events.extend(self.add_entry(&folder_path, entry_name, opened_entry));
        }
        add_queue_events(kernel_queue, &queue_events)?;
        self.check_checked_entry_room(&folder_path)?;

        let gone_inodes: HashSet<u64> = gone_entries.iter().map(|(_, inode)| *inode).collect();
        let arrived_inodes: HashSet<u64> = replaced_entries
            .iter()
            .chain(&new_entries)
            .map(|(_, inode)| *inode)
            .collect();
        let event_count_before = events.len();
        events.extend(gone_entries.iter().map(|(entry_name, inode_number)| {
            let event_kind = if arrived_inodes.contains(inode_number) {
                RENAMED
            } else {
                EventKind::Remove(RemoveKind::Any)
            };
            build_event(event_kind, &folder_path.join(entry_name))
        }));
        events.extend(
            replaced_entries
                .iter()
                .map(|(entry_name, _)| build_event(RENAMED, &folder_path.join(entry_name))),
        );
        events.extend(new_entries.iter().map(|(entry_name, inode_number)| {
            let event_kind = if gone_inodes.contains(inode_number) {
                RENAMED
            } else {
                EventKind::Create(CreateKind::Any)
            };
            build_event(event_kind, &folder_path.join(entry_name))
        }));
        Ok(events.len() > event_count_before)
    }

    /// Check that the entries with no kernel events are at most
    /// [`MAX_CHECKED_ENTRY_COUNT`].
    fn check_checked_entry_room(&self, folder_path: &Arc<Path>) -> Result<(), FolderWatchError> {
        if self.checked_entries.len() <= MAX_CHECKED_ENTRY_COUNT {
            return Ok(());
        }
        let folder_checked_count = self
            .checked_entries
            .keys()
            .filter(|(checked_folder_path, _)| checked_folder_path == folder_path)
            .count();
        if folder_checked_count > MAX_CHECKED_ENTRY_COUNT {
            Err(FolderWatchError::TooManyEntries)
        } else {
            Err(FolderWatchError::NoRoom)
        }
    }

    /// Add the changes that `queue_events` tell to `events`, and follow the entries
    /// that stand now.
    fn apply_queue_events(
        &mut self,
        kernel_queue: &OwnedFd,
        queue_events: &[libc::kevent],
        events: &mut Vec<Event>,
    ) {
        // Whether the folder itself was written, for each folder to read again.
        let mut is_written_by_folder: BTreeMap<Arc<Path>, bool> = BTreeMap::new();
        for queue_event in queue_events {
            let notes = queue_event.fflags;
            let follow_number = queue_event.udata as usize;
            match self.target_by_follow_number.get(&follow_number).cloned() {
                None => {}
                Some(FollowTarget::Folder(folder_path)) => {
                    if notes & (libc::NOTE_DELETE | libc::NOTE_REVOKE | libc::NOTE_RENAME) != 0 {
                        let event_kind = if notes & libc::NOTE_RENAME != 0 {
                            RENAMED
                        } else {
                            EventKind::Remove(RemoveKind::Folder)
                        };
                        events.push(build_event(event_kind, &folder_path));
                        self.remove_folder(&folder_path);
                        continue;
                    }
                    if notes & libc::NOTE_ATTRIB != 0 {
                        events.push(build_event(ATTRIBUTES_CHANGED, &folder_path));
                    }
                    if notes & libc::NOTE_WRITE != 0 {
                        is_written_by_folder.insert(folder_path, true);
                    }
                }
                Some(FollowTarget::Entry(folder_path, entry_name)) => {
                    let Some(followed_entry) =
                        self.folder_by_path
                            .get_mut(&folder_path)
                            .and_then(|watched_folder| {
                                watched_folder.entry_by_name.get_mut(&entry_name)
                            })
                    else {
                        continue;
                    };
                    if let Some(event_kind) = apply_entry_notes(followed_entry, notes) {
                        events.push(build_event(event_kind, &folder_path.join(&entry_name)));
                    }
                    if followed_entry.is_deleted {
                        is_written_by_folder.entry(folder_path).or_insert(false);
                    }
                }
            }
        }
        for (folder_path, is_written) in is_written_by_folder {
            let Some(followed_names) = self
                .folder_by_path
                .get(&folder_path)
                .map(|watched_folder| watched_folder.followed_names.clone())
            else {
                continue;
            };
            let refresh_result = self.refresh_folder(
                kernel_queue,
                &folder_path,
                &followed_names,
                &followed_names,
                &mut OpenedEntries::default(),
                events,
            );
            match refresh_result {
                Ok(true) => {}
                Ok(false) => {
                    if is_written {
                        events.push(build_event(OTHER_NAMES_CHANGED, &folder_path));
                    }
                }
                Err(refresh_error) => {
                    tracing::debug!(%refresh_error, "the watch of a folder ended");
                    self.remove_folder(&folder_path);
                    events.push(build_event(RENAMED, &folder_path));
                }
            }
        }
    }

    /// Read the attributes of each entry with no kernel events, and add the changed
    /// ones to `events`.
    fn check_entries(&mut self, events: &mut Vec<Event>) {
        for ((folder_path, entry_name), checked_attributes) in &mut self.checked_entries {
            let entry_path = folder_path.join(entry_name);
            let present_attributes = read_checked_attributes(&entry_path);
            if present_attributes == *checked_attributes {
                continue;
            }
            // A name that is gone, or that another entry took over, is a write of
            // its folder.
            if let (Some(present), Some(last)) = (&present_attributes, &*checked_attributes) {
                if present.inode_number == last.inode_number {
                    let event_kind = if present.length_bytes == last.length_bytes {
                        ATTRIBUTES_CHANGED
                    } else {
                        CONTENT_CHANGED
                    };
                    events.push(build_event(event_kind, &entry_path));
                }
            }
            *checked_attributes = present_attributes;
        }
    }
}

/// Note what `notes` tell of `followed_entry`. Gives the change of its bytes or of its
/// attributes.
fn apply_entry_notes(followed_entry: &mut FollowedEntry, notes: u32) -> Option<EventKind> {
    let event_file = followed_entry.event_file.as_mut()?;
    let metadata = event_file.file.metadata().ok();
    if notes & libc::NOTE_DELETE != 0 {
        // A folder counts itself as a link until it is deleted.
        followed_entry.is_deleted = metadata
            .as_ref()
            .is_none_or(|metadata| metadata.nlink() == 0 || metadata.is_dir());
    }
    let length_bytes = metadata.map_or(event_file.length_bytes, |metadata| metadata.len());
    // A cut of a file is a change of its attributes for the kernel.
    let has_new_length = !event_file.is_folder && length_bytes != event_file.length_bytes;
    event_file.length_bytes = length_bytes;
    if notes & (libc::NOTE_WRITE | libc::NOTE_EXTEND) != 0 || has_new_length {
        Some(CONTENT_CHANGED)
    } else if notes & libc::NOTE_ATTRIB != 0 {
        Some(ATTRIBUTES_CHANGED)
    } else {
        None
    }
}

/// The queue event that starts the events `followed_notes` of `file` under
/// `follow_number`. The events end when the file closes.
fn build_follow_event(file: &File, followed_notes: u32, follow_number: usize) -> libc::kevent {
    libc::kevent {
        ident: file.as_raw_fd() as usize,
        filter: libc::EVFILT_VNODE,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: followed_notes,
        data: 0,
        udata: follow_number as *mut libc::c_void,
    }
}

fn build_wake_event(flags: u16, notes: u32) -> libc::kevent {
    libc::kevent {
        ident: WAKE_EVENT_NUMBER,
        filter: libc::EVFILT_USER,
        flags,
        fflags: notes,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

/// Hand `queue_events` to `kernel_queue`.
fn add_queue_events(kernel_queue: &OwnedFd, queue_events: &[libc::kevent]) -> io::Result<()> {
    if queue_events.is_empty() {
        return Ok(());
    }
    let event_count = libc::c_int::try_from(queue_events.len()).map_err(io::Error::other)?;
    // SAFETY: the pointer and the count describe initialized events, and the call
    // writes none.
    let change_result = unsafe {
        libc::kevent(
            kernel_queue.as_raw_fd(),
            queue_events.as_ptr(),
            event_count,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if change_result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait for events of `kernel_queue`, at most `wait_limit`, and take every event that
/// waits then: calls of [`MAX_QUEUE_EVENT_COUNT`] events until one call gives fewer,
/// or until the events are at least `count_registered()`. No events are given at the
/// limit and after an interrupted wait.
fn wait_for_every_queue_event(
    kernel_queue: &OwnedFd,
    wait_limit: Option<Duration>,
    count_registered: impl FnOnce() -> usize,
) -> io::Result<Vec<libc::kevent>> {
    let mut queue_events = wait_for_queue_events(kernel_queue, wait_limit)?;
    let mut batch_length = queue_events.len();
    if batch_length == MAX_QUEUE_EVENT_COUNT {
        let registered_count = count_registered();
        while batch_length == MAX_QUEUE_EVENT_COUNT && queue_events.len() < registered_count {
            let batch = wait_for_queue_events(kernel_queue, Some(Duration::ZERO))?;
            batch_length = batch.len();
            queue_events.extend(batch);
        }
    }
    Ok(queue_events)
}

/// Wait for events of `kernel_queue`, at most `wait_limit`, and take at most
/// [`MAX_QUEUE_EVENT_COUNT`] of them.
fn wait_for_queue_events(
    kernel_queue: &OwnedFd,
    wait_limit: Option<Duration>,
) -> io::Result<Vec<libc::kevent>> {
    let wait_limit = wait_limit.map(|wait_limit| libc::timespec {
        tv_sec: wait_limit.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(wait_limit.subsec_nanos()),
    });
    let wait_limit_pointer = wait_limit
        .as_ref()
        .map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: an all-zero `kevent` is a valid empty event.
    let empty_event: libc::kevent = unsafe { std::mem::zeroed() };
    let mut queue_events = vec![empty_event; MAX_QUEUE_EVENT_COUNT];
    // SAFETY: `queue_events` is writable storage for the given event count, and the
    // limit is null or stands until the call returns.
    let event_count = unsafe {
        libc::kevent(
            kernel_queue.as_raw_fd(),
            std::ptr::null(),
            0,
            queue_events.as_mut_ptr(),
            MAX_QUEUE_EVENT_COUNT as libc::c_int,
            wait_limit_pointer,
        )
    };
    if event_count < 0 {
        let wait_error = io::Error::last_os_error();
        if wait_error.kind() == io::ErrorKind::Interrupted {
            return Ok(Vec::new());
        }
        return Err(wait_error);
    }
    queue_events.truncate(event_count as usize);
    Ok(queue_events)
}

/// How long the watch thread waits after a pass that took `pass_duration`: 20
/// times that, at least [`REPORT_INTERVAL`] and at most
/// [`MAX_PASS_WAIT_DURATION`].
fn compute_pass_wait(pass_duration: Duration) -> Duration {
    pass_duration
        .saturating_mul(PASS_WAIT_FACTOR)
        .clamp(REPORT_INTERVAL, MAX_PASS_WAIT_DURATION)
}

/// How long the next check waits after a check that took `check_duration`: 100
/// times that, at least [`CHECK_INTERVAL`] and at most
/// [`MAX_CHECK_WAIT_DURATION`].
fn compute_check_wait(check_duration: Duration) -> Duration {
    check_duration
        .saturating_mul(CHECK_WAIT_FACTOR)
        .clamp(CHECK_INTERVAL, MAX_CHECK_WAIT_DURATION)
}

/// The body of the watch thread. Returns once the [`FolderWatcher`] is dropped, and
/// when the kernel queue fails.
fn run_watch_loop(
    kernel_queue: &OwnedFd,
    watched_folders: &Mutex<WatchedFolders>,
    is_stopped: &AtomicBool,
    report_event: &dyn Fn(Event),
) {
    let mut next_check_time = Instant::now();
    loop {
        let has_checked_entries = !lock(watched_folders).checked_entries.is_empty();
        let wait_limit =
            has_checked_entries.then(|| next_check_time.saturating_duration_since(Instant::now()));
        let queue_events = match wait_for_every_queue_event(kernel_queue, wait_limit, || {
            lock(watched_folders).target_by_follow_number.len() + 1
        }) {
            Ok(queue_events) => queue_events,
            Err(wait_error) => {
                tracing::warn!(%wait_error, "folders are no longer watched");
                report_event(Event::new(EventKind::Other).set_flag(Flag::Rescan));
                return;
            }
        };
        if is_stopped.load(Ordering::SeqCst) {
            return;
        }
        let pass_start = Instant::now();
        let mut events = Vec::new();
        lock(watched_folders).apply_queue_events(kernel_queue, &queue_events, &mut events);
        if has_checked_entries && Instant::now() >= next_check_time {
            let check_start = Instant::now();
            lock(watched_folders).check_entries(&mut events);
            next_check_time = Instant::now() + compute_check_wait(check_start.elapsed());
        }
        for event in events {
            report_event(event);
        }
        if !queue_events.is_empty() {
            std::thread::sleep(compute_pass_wait(pass_start.elapsed()));
        }
    }
}
