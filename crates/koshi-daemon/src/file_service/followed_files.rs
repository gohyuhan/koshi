//! The files that a macOS file service follows one by one.
//!
//! The macOS folder watch reports new bytes of a file when the program that
//! wrote them closes the file. A kernel queue reports each write, for a file
//! that this process has open for events. The file service follows two kinds of
//! files: those whose bytes a viewer read, and those that changed in a watched
//! folder. Each kind has its own list, and a full list lets go of the file that
//! was used longest ago.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(test)]
mod tests;

/// The changes of a file that the kernel queue reports: a write, a new length
/// and new attributes.
const CHANGE_NOTES: u32 = libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB;

/// The changes after which the path names another file or none.
const END_NOTES: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;

/// How long the reports of one pass wait before the next pass. The writes of a
/// file in that time give one report.
const REPORT_INTERVAL: Duration = Duration::from_millis(100);

/// The most reports that one pass takes from the kernel queue.
const MAX_EVENT_COUNT_PER_PASS: usize = 64;

/// The identity of the user event that ends the report thread. No open file has
/// it as its follow number.
const END_EVENT_NUMBER: usize = 0;

/// Why a file is followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowReason {
    /// A viewer read bytes of it.
    Read,
    /// It changed in a watched folder.
    Changed,
}

/// One followed file. Dropping it ends its reports.
struct FollowedFile {
    event_file: File,
    follow_number: usize,
    last_use_number: u64,
}

impl FollowedFile {
    /// Whether `present_metadata` describes this file.
    fn is_file_of(&self, present_metadata: &Metadata) -> bool {
        self.event_file.metadata().is_ok_and(|followed_metadata| {
            followed_metadata.dev() == present_metadata.dev()
                && followed_metadata.ino() == present_metadata.ino()
        })
    }
}

/// The followed files of one [`FollowReason`].
#[derive(Default)]
struct FollowedFileList {
    file_by_path: HashMap<PathBuf, FollowedFile>,
    path_by_use_number: BTreeMap<u64, PathBuf>,
}

impl FollowedFileList {
    fn remove(&mut self, file_path: &Path) -> Option<FollowedFile> {
        let followed_file = self.file_by_path.remove(file_path)?;
        self.path_by_use_number
            .remove(&followed_file.last_use_number);
        Some(followed_file)
    }

    fn insert(&mut self, file_path: PathBuf, followed_file: FollowedFile) {
        self.path_by_use_number
            .insert(followed_file.last_use_number, file_path.clone());
        self.file_by_path.insert(file_path, followed_file);
    }
}

/// Both lists, and the path of each follow number.
struct FollowedFileLists {
    read_files: FollowedFileList,
    changed_files: FollowedFileList,
    path_by_follow_number: HashMap<usize, PathBuf>,
    next_follow_number: usize,
    next_use_number: u64,
}

impl FollowedFileLists {
    fn list_mut(&mut self, follow_reason: FollowReason) -> &mut FollowedFileList {
        match follow_reason {
            FollowReason::Read => &mut self.read_files,
            FollowReason::Changed => &mut self.changed_files,
        }
    }

    /// Take the file at `file_path` out of its list, with the reason of that
    /// list.
    fn take(&mut self, file_path: &Path) -> Option<(FollowReason, FollowedFile)> {
        for follow_reason in [FollowReason::Read, FollowReason::Changed] {
            if let Some(followed_file) = self.list_mut(follow_reason).remove(file_path) {
                self.path_by_follow_number
                    .remove(&followed_file.follow_number);
                return Some((follow_reason, followed_file));
            }
        }
        None
    }

    /// Put `followed_file` into the list of `follow_reason` as the file used
    /// last. A list that then holds more than `maximum_file_count` files lets go
    /// of the one used longest ago.
    fn put(
        &mut self,
        follow_reason: FollowReason,
        file_path: PathBuf,
        mut followed_file: FollowedFile,
        maximum_file_count: usize,
    ) {
        self.next_use_number += 1;
        followed_file.last_use_number = self.next_use_number;
        self.path_by_follow_number
            .insert(followed_file.follow_number, file_path.clone());
        let followed_file_list = self.list_mut(follow_reason);
        followed_file_list.insert(file_path, followed_file);
        if followed_file_list.file_by_path.len() > maximum_file_count {
            let oldest_path = followed_file_list
                .path_by_use_number
                .values()
                .next()
                .cloned();
            if let Some(oldest_path) = oldest_path {
                self.take(&oldest_path);
            }
        }
    }
}

/// The followed files of one router, and the thread that reports their changes.
/// Dropping it ends the thread.
pub(crate) struct FollowedFiles {
    kernel_queue: Arc<OwnedFd>,
    lists: Arc<Mutex<FollowedFileLists>>,
    maximum_file_count_per_list: usize,
}

impl FollowedFiles {
    /// Start with no file. The thread calls `report_change` with the path of
    /// each followed file that changed, at most once each [`REPORT_INTERVAL`].
    ///
    /// # Errors
    /// The error of a kernel queue or of a thread that cannot start.
    pub(crate) fn start(
        maximum_file_count_per_list: usize,
        report_change: impl Fn(PathBuf) + Send + 'static,
    ) -> io::Result<FollowedFiles> {
        // SAFETY: `kqueue` takes no argument and gives a new descriptor.
        let queue_descriptor = unsafe { libc::kqueue() };
        if queue_descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor is new, and nothing else owns it.
        let kernel_queue = Arc::new(unsafe { OwnedFd::from_raw_fd(queue_descriptor) });
        koshi_ipc::forward_stream::set_descriptor_close_on_exec(queue_descriptor, true)?;
        change_queue_event(
            &kernel_queue,
            libc::kevent {
                ident: END_EVENT_NUMBER,
                filter: libc::EVFILT_USER,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            },
        )?;
        let lists = Arc::new(Mutex::new(FollowedFileLists {
            read_files: FollowedFileList::default(),
            changed_files: FollowedFileList::default(),
            path_by_follow_number: HashMap::new(),
            next_follow_number: END_EVENT_NUMBER + 1,
            next_use_number: 0,
        }));
        let thread_queue = Arc::clone(&kernel_queue);
        let thread_lists = Arc::clone(&lists);
        std::thread::Builder::new()
            .name("koshi-file-service-followed-files".to_string())
            .spawn(move || run_report_loop(&thread_queue, &thread_lists, &report_change))?;
        Ok(FollowedFiles {
            kernel_queue,
            lists,
            maximum_file_count_per_list,
        })
    }

    /// Follow the regular file at `file_path`, or note its use when it is
    /// followed. A file that a viewer read stays in the list of the read files
    /// when it changes. An entry that is no regular file, and one that does not
    /// open, is not followed.
    pub(crate) fn follow(&self, file_path: &Path, follow_reason: FollowReason) {
        if self.maximum_file_count_per_list == 0 {
            return;
        }
        let Ok(present_metadata) = std::fs::symlink_metadata(file_path) else {
            return;
        };
        if !present_metadata.is_file() {
            return;
        }
        let mut lists = lock(&self.lists);
        if let Some((standing_reason, followed_file)) = lists.take(file_path) {
            if followed_file.is_file_of(&present_metadata) {
                let kept_reason = if standing_reason == FollowReason::Read {
                    FollowReason::Read
                } else {
                    follow_reason
                };
                lists.put(
                    kept_reason,
                    file_path.to_path_buf(),
                    followed_file,
                    self.maximum_file_count_per_list,
                );
                return;
            }
        }
        let follow_number = lists.next_follow_number;
        lists.next_follow_number += 1;
        match open_followed_file(&self.kernel_queue, file_path, follow_number) {
            Ok(followed_file) => lists.put(
                follow_reason,
                file_path.to_path_buf(),
                followed_file,
                self.maximum_file_count_per_list,
            ),
            Err(open_error) => {
                tracing::debug!(%open_error, "a file is not followed while a program writes it");
            }
        }
    }

    /// Let go of every file.
    pub(crate) fn clear(&self) {
        let mut lists = lock(&self.lists);
        lists.read_files = FollowedFileList::default();
        lists.changed_files = FollowedFileList::default();
        lists.path_by_follow_number.clear();
    }
}

impl Drop for FollowedFiles {
    fn drop(&mut self) {
        let end_event = libc::kevent {
            ident: END_EVENT_NUMBER,
            filter: libc::EVFILT_USER,
            flags: 0,
            fflags: libc::NOTE_TRIGGER,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if let Err(trigger_error) = change_queue_event(&self.kernel_queue, end_event) {
            tracing::warn!(%trigger_error, "the thread that follows files did not end");
        }
    }
}

fn lock(lists: &Mutex<FollowedFileLists>) -> MutexGuard<'_, FollowedFileLists> {
    lists.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Open the regular file at `file_path` for events alone, and add it to
/// `kernel_queue` under `follow_number`. The descriptor lets the volume unmount.
fn open_followed_file(
    kernel_queue: &OwnedFd,
    file_path: &Path,
    follow_number: usize,
) -> io::Result<FollowedFile> {
    let event_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file_path)?;
    if !event_file.metadata()?.is_file() {
        return Err(io::Error::other("the entry is no regular file"));
    }
    change_queue_event(
        kernel_queue,
        libc::kevent {
            ident: event_file.as_raw_fd() as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: CHANGE_NOTES | END_NOTES,
            data: 0,
            udata: follow_number as *mut libc::c_void,
        },
    )?;
    Ok(FollowedFile {
        event_file,
        follow_number,
        last_use_number: 0,
    })
}

/// Add or trigger one event of `kernel_queue`.
fn change_queue_event(kernel_queue: &OwnedFd, queue_event: libc::kevent) -> io::Result<()> {
    // SAFETY: `queue_event` is one initialized event, and the call writes none.
    let change_result = unsafe {
        libc::kevent(
            kernel_queue.as_raw_fd(),
            &queue_event,
            1,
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

/// Wait for events of `kernel_queue` until the end event, and give
/// `report_change` the path of each file that changed. A file whose path names
/// another file or none is let go.
fn run_report_loop(
    kernel_queue: &OwnedFd,
    lists: &Mutex<FollowedFileLists>,
    report_change: &impl Fn(PathBuf),
) {
    // SAFETY: an all-zero `kevent` is a valid empty event.
    let mut queue_events: [libc::kevent; MAX_EVENT_COUNT_PER_PASS] = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `queue_events` is writable storage for the given event count.
        let event_count = unsafe {
            libc::kevent(
                kernel_queue.as_raw_fd(),
                std::ptr::null(),
                0,
                queue_events.as_mut_ptr(),
                MAX_EVENT_COUNT_PER_PASS as libc::c_int,
                std::ptr::null(),
            )
        };
        if event_count < 0 {
            let wait_error = io::Error::last_os_error();
            if wait_error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            tracing::warn!(%wait_error, "files that programs hold open are no longer followed");
            return;
        }
        for queue_event in &queue_events[..event_count as usize] {
            if queue_event.filter == libc::EVFILT_USER {
                return;
            }
            let mut locked_lists = lock(lists);
            let follow_number = queue_event.udata as usize;
            let Some(file_path) = locked_lists
                .path_by_follow_number
                .get(&follow_number)
                .cloned()
            else {
                continue;
            };
            if queue_event.fflags & END_NOTES != 0 {
                locked_lists.take(&file_path);
            }
            drop(locked_lists);
            if queue_event.fflags & CHANGE_NOTES != 0 {
                report_change(file_path);
            }
        }
        std::thread::sleep(REPORT_INTERVAL);
    }
}
