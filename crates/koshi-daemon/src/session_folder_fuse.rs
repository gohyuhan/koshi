//! The Linux FUSE file system over one `SessionFolder`.
//!
//! One thread, the replay thread, repeats each change of the session machine on
//! the mount, and the system raises its change events for those calls. The file
//! system knows that thread by the thread id of a request, answers it from what
//! the folder shows and sends nothing to the session machine. The replay thread
//! holds no descriptor of the process
//! ([`leave_shared_descriptors`]): a process that is killed during such a call
//! closes the FUSE descriptor, and the system then ends the call.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    AccessFlags, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem,
    FopenFlags, Generation, INodeNo, KernelConfig, LockOwner, MountOption, Notifier, OpenFlags,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, Request, Session, SessionACL, TimeOrNow, WriteFlags,
};
use koshi_ipc::file_service::{
    CreatedLinkTarget, EntryTime, EntryTimes, FileEntryKind, FileServiceAttributes,
    FileServiceRefusal,
};

use crate::session_folder::local_store::is_viewer_own_name;
use crate::session_folder::running_changes::run_without_change_wait;
use crate::session_folder::write_log::compute_unix_nanoseconds;
use crate::session_folder::{
    log_input_output_error, FoundEntry, SaveRefusalReason, SessionFolder, SessionFolderError,
    SessionMachineChange, SessionMachineChangeKind,
};
use crate::session_folder_change_replay::{
    check_call, open_replay_entry, open_replay_file, open_replay_folder, remove_replay_entry,
    split_replay_path, to_c_name,
};
use crate::session_folder_change_threads::ChangeThreads;

const ENTRY_TTL: Duration = Duration::from_secs(1);
const ROOT_INODE: u64 = 1;

/// The stable identity of a mounted folder.
pub struct MountedFolderIdentity {
    /// The folder name under `~/koshi` at mount time.
    pub mount_key: String,
    /// The stable identity of the saved server.
    pub server_identity: String,
    /// The saved server addresses at mount time.
    pub server_addresses: koshi_ipc::remote_servers::ServerAddresses,
    /// The saved server name at mount time.
    pub saved_server_name: Option<String>,
}

/// A mounted session folder.
pub struct MountedSessionFolder {
    /// Where the folder is mounted.
    pub mount_path: PathBuf,
    /// The folder state the file system reads and writes.
    pub session_folder: Arc<SessionFolder>,
    mount_identity: Option<MountedFolderIdentity>,
    background: Option<fuser::BackgroundSession>,
    watch_thread: Option<std::thread::JoinHandle<()>>,
    fuse_descriptor: Option<OwnedFd>,
}

impl MountedSessionFolder {
    /// Record the stable identity of the mounted folder.
    pub fn set_mount_identity(&mut self, mount_identity: MountedFolderIdentity) {
        self.mount_identity = Some(mount_identity);
    }

    /// The stable identity recorded at mount time.
    pub fn mount_identity(&self) -> Option<&MountedFolderIdentity> {
        self.mount_identity.as_ref()
    }

    /// Prepare the FUSE descriptor for carrying to `reader_process_id`.
    pub fn export_carried_fuse_descriptor(
        &self,
        reader_process_id: u32,
    ) -> io::Result<koshi_ipc::forward_stream::CarriedSocket> {
        let fuse_descriptor = self
            .fuse_descriptor
            .as_ref()
            .ok_or_else(|| io::Error::other("the mounted folder has no FUSE descriptor"))?;
        let descriptor = fuse_descriptor.as_raw_fd();
        if reader_process_id != std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the FUSE descriptor cannot move to another process on Unix",
            ));
        }
        koshi_ipc::forward_stream::set_descriptor_close_on_exec(descriptor, false)?;
        Ok(koshi_ipc::forward_stream::CarriedSocket::UnixFuseDescriptor { descriptor })
    }

    /// Unmount from outside the FUSE threads, then wait for them. With
    /// `is_forced`, the folder leaves its path while an app holds a file of
    /// it. The FUSE threads then end once the app closes that file, and this
    /// does not wait for them.
    pub fn unmount_with_system_command(&mut self, is_forced: bool) -> io::Result<()> {
        if self.background.is_none() && self.fuse_descriptor.is_none() {
            return Ok(());
        }
        let command_status = std::process::Command::new("fusermount3")
            .arg(if is_forced { "-uz" } else { "-u" })
            .arg(&self.mount_path)
            .status()?;
        if !command_status.success() {
            return Err(io::Error::other(format!(
                "fusermount3 exited with {command_status}"
            )));
        }
        self.fuse_descriptor = None;
        let Some(background) = self.background.take() else {
            return Ok(());
        };
        if !is_forced {
            return background.join();
        }
        std::thread::Builder::new()
            .name("koshi-session-folder-end".to_string())
            .spawn(move || {
                if let Err(end_error) = background.join() {
                    tracing::warn!(%end_error, "a session folder ended with an error");
                }
            })
            .map(|_| ())
    }

    /// Wait for the watch thread after the session folder closed its watch
    /// record channel.
    pub fn join_watch_thread(&mut self) -> io::Result<()> {
        let Some(watch_thread) = self.watch_thread.take() else {
            return Ok(());
        };
        watch_thread
            .join()
            .map_err(|_| io::Error::other("the session folder watch thread panicked"))
    }

    #[cfg(test)]
    pub(crate) fn from_test_folder(
        session_folder: Arc<SessionFolder>,
        mount_path: PathBuf,
    ) -> MountedSessionFolder {
        MountedSessionFolder {
            mount_path,
            session_folder,
            mount_identity: None,
            background: None,
            watch_thread: None,
            fuse_descriptor: None,
        }
    }
}

/// Why mounting a session folder failed.
#[derive(Debug)]
pub enum SessionFolderMountError {
    /// The mount call failed.
    Mount(io::Error),
    /// The root attributes could not be read.
    RootAttributes(SessionFolderError),
    /// The folder was already mounted.
    AlreadyMounted,
}

impl std::fmt::Display for SessionFolderMountError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mount(error) => write!(formatter, "the session folder could not mount: {error}"),
            Self::RootAttributes(error) => {
                write!(
                    formatter,
                    "the session folder root could not be read: {error}"
                )
            }
            Self::AlreadyMounted => write!(formatter, "the session folder is already mounted"),
        }
    }
}

impl std::error::Error for SessionFolderMountError {}

/// List the session folder mounts under `session_folders_directory`.
pub fn list_mounted_session_folder_paths(
    session_folders_directory: &Path,
) -> io::Result<Vec<PathBuf>> {
    let mountinfo_text = fs::read_to_string("/proc/self/mountinfo")?;
    let mut mount_paths = parse_koshi_mount_paths(&mountinfo_text);
    mount_paths.retain(|mount_path| mount_path.starts_with(session_folders_directory));
    Ok(mount_paths)
}

/// Detach the session folder mount at `mount_path` that the previous router
/// process left. A path that holds no such mount changes nothing.
pub fn unmount_carried_mount(mount_path: &Path) -> io::Result<()> {
    let mountinfo_text = fs::read_to_string("/proc/self/mountinfo")?;
    if !parse_koshi_mount_paths(&mountinfo_text).contains(&mount_path.to_path_buf()) {
        return Ok(());
    }
    let command_status = std::process::Command::new("fusermount3")
        .arg("-uz")
        .arg(mount_path)
        .status()
        .map_err(io::Error::other)?;
    if !command_status.success() {
        return Err(io::Error::other(format!(
            "fusermount3 exited with {command_status}"
        )));
    }
    Ok(())
}

/// The mount paths of the FUSE mounts of koshi in `mountinfo_text`, the text
/// of `/proc/self/mountinfo`. A line of another file system type gives nothing.
///
/// Example: `92 28 0:55 / /home/user/koshi/desk rw,nodev - fuse.koshi koshi rw`
/// gives `/home/user/koshi/desk`.
fn parse_koshi_mount_paths(mountinfo_text: &str) -> Vec<PathBuf> {
    mountinfo_text
        .lines()
        .filter_map(|mountinfo_line| {
            let (mount_fields, file_system_fields) = mountinfo_line.split_once(" - ")?;
            if file_system_fields.split(' ').next() != Some("fuse.koshi") {
                return None;
            }
            let mount_point_field = mount_fields.split(' ').nth(4)?;
            Some(PathBuf::from(OsString::from_vec(decode_mountinfo_path(
                mount_point_field,
            ))))
        })
        .collect()
}

fn decode_mountinfo_path(mount_point_field: &str) -> Vec<u8> {
    let field_bytes = mount_point_field.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(field_bytes.len());
    let mut byte_index = 0usize;
    while byte_index < field_bytes.len() {
        if field_bytes[byte_index] == b'\\' && byte_index + 3 < field_bytes.len() {
            let octal_bytes = &field_bytes[byte_index + 1..byte_index + 4];
            if octal_bytes.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
                let decoded_byte = (u16::from(octal_bytes[0] - b'0') << 6)
                    | (u16::from(octal_bytes[1] - b'0') << 3)
                    | u16::from(octal_bytes[2] - b'0');
                if decoded_byte <= u16::from(u8::MAX) {
                    decoded_bytes.push(decoded_byte as u8);
                    byte_index += 4;
                    continue;
                }
            }
        }
        decoded_bytes.push(field_bytes[byte_index]);
        byte_index += 1;
    }
    decoded_bytes
}

/// What a machine that [`has_mount_tool`] answers `false` for lacks, and the
/// step that brings it.
pub const MISSING_MOUNT_TOOL_TEXT: &str = "it has no fusermount3. Install fuse3.";

/// Whether `fusermount3` can be found on the program-search path.
pub fn has_mount_tool() -> bool {
    let Some(path_entries) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_entries).any(|directory| {
        let candidate = directory.join("fusermount3");
        candidate.is_file()
            && candidate
                .metadata()
                .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    })
}

/// Mount the session folder at `mount_path`.
pub fn mount_session_folder(
    session_folder: Arc<SessionFolder>,
    mount_path: PathBuf,
) -> Result<MountedSessionFolder, SessionFolderMountError> {
    if session_folder.is_mounted() {
        return Err(SessionFolderMountError::AlreadyMounted);
    }
    if let Err(error) = fs::create_dir_all(&mount_path) {
        return Err(SessionFolderMountError::Mount(error));
    }
    session_folder
        .read_entry_attributes(ROOT_INODE)
        .map_err(SessionFolderMountError::RootAttributes)?;
    let unlinked_file_directory = session_folder
        .state_folder_path()
        .join("unlinked-open-files");
    match fs::remove_dir_all(&unlinked_file_directory) {
        Ok(()) => {}
        Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => {}
        Err(remove_error) => return Err(SessionFolderMountError::Mount(remove_error)),
    }
    koshi_paths::ensure_private_directory(&unlinked_file_directory)
        .map_err(SessionFolderMountError::Mount)?;
    let change_replay = Arc::new(ChangeReplay::default());
    let file_system = SharedFileSystem(Arc::new(SessionFolderFileSystem {
        folder: Arc::clone(&session_folder),
        change_replay: Arc::clone(&change_replay),
        directory_entries_by_handle: Mutex::new(HashMap::new()),
        next_directory_handle: AtomicU64::new(1),
        file_handles_by_id: Mutex::new(HashMap::new()),
        next_file_handle: AtomicU64::new(1),
        unlinked_file_directory,
        next_unlinked_file_number: AtomicU64::new(1),
        change_threads: ChangeThreads::default(),
    }));
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("koshi".to_string()),
        MountOption::Subtype("koshi".to_string()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::NoAtime,
    ];
    config.acl = SessionACL::Owner;
    config.n_threads = Some(8);
    config.clone_fd = false;
    let session =
        Session::new(file_system, &mount_path, &config).map_err(SessionFolderMountError::Mount)?;
    let fuse_descriptor = session
        .as_fd()
        .try_clone_to_owned()
        .map_err(SessionFolderMountError::Mount)?;
    let notifier = session.notifier();
    let background = session.spawn().map_err(SessionFolderMountError::Mount)?;
    session_folder.note_mounted(std::time::Instant::now());
    let replay_thread = ReplayThread::start(mount_path.clone(), change_replay)
        .map_err(SessionFolderMountError::Mount)?;
    let watch_folder = Arc::clone(&session_folder);
    let watch_thread = std::thread::Builder::new()
        .name("koshi-session-folder-watch".to_string())
        .spawn(move || run_watch_loop(&watch_folder, replay_thread, &notifier))
        .map_err(SessionFolderMountError::Mount)?;
    Ok(MountedSessionFolder {
        mount_path,
        session_folder,
        mount_identity: None,
        background: Some(background),
        watch_thread: Some(watch_thread),
        fuse_descriptor: Some(fuse_descriptor),
    })
}

/// What the replay thread does now.
#[derive(Default)]
struct ChangeReplay {
    /// The id of the thread, as a FUSE request names it. `0` before it starts.
    thread_id: AtomicU32,
    /// The entry whose name the thread sees as it was before the change.
    replayed_entry: Mutex<Option<ReplayedEntry>>,
}

/// An entry as the replay thread sees it while it makes or removes the entry.
#[derive(Clone)]
struct ReplayedEntry {
    parent_entry_id: u64,
    entry_name: String,
    /// `None` before the thread makes the entry.
    shown_entry: Option<FoundEntry>,
}

impl ChangeReplay {
    fn is_replay_request(&self, request: &Request) -> bool {
        request.pid() == self.thread_id.load(Ordering::SeqCst)
    }

    /// The replayed entry, for a request of the replay thread.
    fn find_replayed_entry(&self, request: &Request) -> Option<ReplayedEntry> {
        if !self.is_replay_request(request) {
            return None;
        }
        self.lock_replayed_entry().clone()
    }

    /// Run `replay_call` with `replayed_entry` standing until it ends.
    fn run_with_entry(
        &self,
        replayed_entry: Option<ReplayedEntry>,
        replay_call: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        *self.lock_replayed_entry() = replayed_entry;
        let call_result = replay_call();
        *self.lock_replayed_entry() = None;
        call_result
    }

    fn lock_replayed_entry(&self) -> std::sync::MutexGuard<'_, Option<ReplayedEntry>> {
        self.replayed_entry
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// A change for the replay thread, and the entry that it makes or removes.
type ReplayOrder = (SessionMachineChange, Option<ReplayedEntry>);

/// The replay thread of one mounted folder.
struct ReplayThread {
    order_sender: mpsc::Sender<ReplayOrder>,
    result_receiver: mpsc::Receiver<io::Result<()>>,
    join_handle: std::thread::JoinHandle<()>,
}

impl ReplayThread {
    /// Start the replay thread of the folder at `mount_path`.
    ///
    /// # Errors
    /// The error of the thread start.
    fn start(mount_path: PathBuf, change_replay: Arc<ChangeReplay>) -> io::Result<ReplayThread> {
        let (order_sender, order_receiver) = mpsc::channel::<ReplayOrder>();
        let (result_sender, result_receiver) = mpsc::channel();
        let join_handle = std::thread::Builder::new()
            .name("koshi-session-folder-replay".to_string())
            .spawn(move || {
                let leave_result = leave_shared_descriptors();
                // SAFETY: gettid has no preconditions. A thread id is above 0.
                let thread_id = unsafe { libc::gettid() } as u32;
                change_replay.thread_id.store(thread_id, Ordering::SeqCst);
                if result_sender.send(leave_result).is_err() {
                    return;
                }
                for (change, replayed_entry) in order_receiver {
                    let replay_result =
                        replay_change(&mount_path, &change_replay, &change, replayed_entry);
                    if result_sender.send(replay_result).is_err() {
                        return;
                    }
                }
            })?;
        let replay_thread = ReplayThread {
            order_sender,
            result_receiver,
            join_handle,
        };
        replay_thread.wait_for_result()?;
        Ok(replay_thread)
    }

    /// Repeat `change` on the mount, and wait for the end of its calls.
    ///
    /// # Errors
    /// The errors of [`replay_change`].
    fn replay(
        &self,
        change: SessionMachineChange,
        replayed_entry: Option<ReplayedEntry>,
    ) -> io::Result<()> {
        self.order_sender
            .send((change, replayed_entry))
            .map_err(io::Error::other)?;
        self.wait_for_result()
    }

    fn wait_for_result(&self) -> io::Result<()> {
        self.result_receiver.recv().map_err(io::Error::other)?
    }

    /// End the thread, and wait for its end.
    fn join(self) {
        drop(self.order_sender);
        let _ = self.join_handle.join();
    }
}

/// Give this thread a descriptor table of its own, and close every descriptor
/// above 2 in it. The other threads keep each descriptor open.
///
/// # Errors
/// The error of the system call or of the read of `/proc/thread-self/fd`.
fn leave_shared_descriptors() -> io::Result<()> {
    // SAFETY: the call takes no pointer.
    check_call(unsafe { libc::unshare(libc::CLONE_FILES) })?;
    let mut descriptors: Vec<libc::c_int> = Vec::new();
    for descriptor_entry in fs::read_dir("/proc/thread-self/fd")? {
        let descriptor_name = descriptor_entry?.file_name();
        if let Some(Ok(descriptor)) = descriptor_name.to_str().map(str::parse) {
            descriptors.push(descriptor);
        }
    }
    for descriptor in descriptors {
        if descriptor > 2 {
            // SAFETY: the table belongs to this thread alone, and no value of
            // this thread owns one of its descriptors.
            unsafe { libc::close(descriptor) };
        }
    }
    Ok(())
}

/// Repeat each change that `folder` gives on the mount, in their order, until
/// the folder closes. A change whose calls fail raises no event.
fn run_watch_loop(folder: &SessionFolder, replay_thread: ReplayThread, notifier: &Notifier) {
    while let Some(change) = folder.wait_for_next_change() {
        if let Some(entry_id) = folder.known_entry_id_for_path(&change.path_names) {
            let _ = notifier.inval_inode(INodeNo(entry_id), 0, 0);
        }
        let replay_result = build_replayed_entry(folder, &change)
            .and_then(|replayed_entry| replay_thread.replay(change, replayed_entry));
        if let Err(replay_error) = replay_result {
            tracing::debug!(%replay_error, "a change on the session machine raised no change event");
        }
    }
    replay_thread.join();
}

/// The entry that the replay of `change` makes or removes, or `None` for a
/// change of an entry that stays.
///
/// # Errors
/// An error for a folder with no id, and for a removed entry that gets none.
fn build_replayed_entry(
    folder: &SessionFolder,
    change: &SessionMachineChange,
) -> io::Result<Option<ReplayedEntry>> {
    let last_attributes = match &change.change_kind {
        SessionMachineChangeKind::Created { .. } => None,
        SessionMachineChangeKind::Removed { last_attributes } => Some(last_attributes),
        SessionMachineChangeKind::ContentChanged | SessionMachineChangeKind::AttributesChanged => {
            return Ok(None);
        }
    };
    let (folder_path_names, entry_name) = split_replay_path(&change.path_names);
    let parent_entry_id = folder
        .known_entry_id_for_path(folder_path_names)
        .ok_or_else(|| io::Error::other("the folder of the changed entry has no id"))?;
    let shown_entry = match last_attributes {
        None => None,
        Some(attributes) => {
            let entry_id = *folder
                .assign_listed_entry_ids(parent_entry_id, &[entry_name.to_string()])
                .map_err(io::Error::other)?
                .first()
                .ok_or_else(|| io::Error::other("the removed entry got no id"))?;
            Some(FoundEntry {
                entry_id,
                attributes: attributes.clone(),
            })
        }
    };
    Ok(Some(ReplayedEntry {
        parent_entry_id,
        entry_name: entry_name.to_string(),
        shown_entry,
    }))
}

/// Repeat `change` on the mount:
///
/// - A new file, folder or link: make it. A name that the system knows
///   already is as for new bytes or new attributes.
/// - New bytes: set the file to the length it has, or as for new attributes
///   when the entry is no regular file or does not open for writing.
/// - New attributes: set the entry to the times it has.
/// - A removed entry: delete it.
///
/// `replayed_entry` is the entry that [`build_replayed_entry`] gives for
/// `change`. The function opens files on the mount alone: it runs on the replay
/// thread, which has none of the descriptors of the process.
fn replay_change(
    mount_path: &Path,
    change_replay: &ChangeReplay,
    change: &SessionMachineChange,
    replayed_entry: Option<ReplayedEntry>,
) -> io::Result<()> {
    let (folder_path_names, entry_name) = split_replay_path(&change.path_names);
    let folder_descriptor = open_replay_folder(mount_path, folder_path_names)?;
    match &change.change_kind {
        SessionMachineChangeKind::Created { entry_kind } => {
            let create_result = change_replay.run_with_entry(replayed_entry, || {
                create_entry(&folder_descriptor, entry_name, *entry_kind)
            });
            if create_result.is_ok() {
                return Ok(());
            }
            match entry_kind {
                FileEntryKind::RegularFile => set_present_length(&folder_descriptor, entry_name),
                _ => set_present_times(&folder_descriptor, entry_name),
            }
        }
        SessionMachineChangeKind::ContentChanged => {
            set_present_length(&folder_descriptor, entry_name)
                .or_else(|_| set_present_times(&folder_descriptor, entry_name))
        }
        SessionMachineChangeKind::AttributesChanged => {
            set_present_times(&folder_descriptor, entry_name)
        }
        SessionMachineChangeKind::Removed { last_attributes } => {
            let is_folder = last_attributes.entry_kind == FileEntryKind::Directory;
            change_replay.run_with_entry(replayed_entry, || {
                remove_replay_entry(&folder_descriptor, entry_name, is_folder)
            })
        }
    }
}

/// Make the file, folder or link `entry_name`.
///
/// # Errors
/// `Unsupported` for an entry of another kind, and the error of the call.
fn create_entry(
    folder_descriptor: &OwnedFd,
    entry_name: &str,
    entry_kind: FileEntryKind,
) -> io::Result<()> {
    let c_name = to_c_name(entry_name)?;
    match entry_kind {
        FileEntryKind::RegularFile => {
            let created_file = open_replay_entry(
                folder_descriptor,
                entry_name,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            )?;
            created_file.set_len(created_file.metadata()?.len())
        }
        // SAFETY: the descriptor is open and the name is NUL-terminated.
        FileEntryKind::Directory => check_call(unsafe {
            libc::mkdirat(folder_descriptor.as_raw_fd(), c_name.as_ptr(), 0o700)
        }),
        // SAFETY: the descriptor is open, and the target and the name are
        // NUL-terminated.
        FileEntryKind::SymbolicLink => check_call(unsafe {
            libc::symlinkat(
                c".".as_ptr(),
                folder_descriptor.as_raw_fd(),
                c_name.as_ptr(),
            )
        }),
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// Set the file `entry_name` to the length it has.
fn set_present_length(folder_descriptor: &OwnedFd, entry_name: &str) -> io::Result<()> {
    let (changed_file, metadata) = open_replay_file(folder_descriptor, entry_name)?;
    changed_file.set_len(metadata.len())
}

/// Set the entry `entry_name` to the modification time it has. A link is not
/// followed.
fn set_present_times(folder_descriptor: &OwnedFd, entry_name: &str) -> io::Result<()> {
    let opened_entry_file = open_replay_entry(folder_descriptor, entry_name, libc::O_PATH)?;
    let metadata = opened_entry_file.metadata()?;
    let modified_time = libc::timespec {
        tv_sec: metadata.mtime(),
        tv_nsec: metadata.mtime_nsec(),
    };
    let entry_name = to_c_name(entry_name)?;
    // SAFETY: the descriptor is open, the name is NUL-terminated, and the
    // times are two values.
    check_call(unsafe {
        libc::utimensat(
            folder_descriptor.as_raw_fd(),
            entry_name.as_ptr(),
            [modified_time; 2].as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
}

/// The names that one open directory answers.
#[derive(Clone)]
struct DirectoryReply {
    /// `.`, `..` and each entry of the folder.
    entries: Vec<DirectoryReplyEntry>,
    /// Whether the folder can hold names beside `entries`.
    is_partial: bool,
}

#[derive(Clone)]
struct DirectoryReplyEntry {
    entry_id: u64,
    entry_kind: FileType,
    entry_name: String,
}

struct UnlinkedFile {
    backing_file: fs::File,
    backing_path: PathBuf,
}

impl UnlinkedFile {
    fn length_bytes(&self) -> io::Result<u64> {
        self.backing_file.metadata().map(|metadata| metadata.len())
    }

    fn read_at(&self, offset: u64, max_size: u32) -> io::Result<Vec<u8>> {
        let length_bytes = self.length_bytes()?;
        if offset >= length_bytes {
            return Ok(Vec::new());
        }
        let read_length = (length_bytes - offset).min(u64::from(max_size));
        let mut bytes = vec![0u8; read_length as usize];
        let mut read_total = 0usize;
        while read_total < bytes.len() {
            let read_count = self
                .backing_file
                .read_at(&mut bytes[read_total..], offset + read_total as u64)?;
            if read_count == 0 {
                break;
            }
            read_total += read_count;
        }
        bytes.truncate(read_total);
        Ok(bytes)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut written_total = 0usize;
        while written_total < data.len() {
            let written_count = self
                .backing_file
                .write_at(&data[written_total..], offset + written_total as u64)?;
            if written_count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the unlinked file accepted no bytes",
                ));
            }
            written_total += written_count;
        }
        Ok(())
    }

    fn truncate(&self, new_size: u64) -> io::Result<()> {
        self.backing_file.set_len(new_size)
    }
}

impl Drop for UnlinkedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.backing_path);
    }
}

struct OpenFileHandle {
    entry_id: u64,
    attributes: FileServiceAttributes,
    unlinked_contents: Option<Arc<Mutex<UnlinkedFile>>>,
}

struct SessionFolderFileSystem {
    folder: Arc<SessionFolder>,
    change_replay: Arc<ChangeReplay>,
    directory_entries_by_handle: Mutex<HashMap<u64, DirectoryReply>>,
    next_directory_handle: AtomicU64,
    file_handles_by_id: Mutex<HashMap<u64, OpenFileHandle>>,
    next_file_handle: AtomicU64,
    unlinked_file_directory: PathBuf,
    next_unlinked_file_number: AtomicU64,
    change_threads: ChangeThreads,
}

/// The file system that the FUSE threads and the threads of
/// [`SharedFileSystem::run_change`] share.
struct SharedFileSystem(Arc<SessionFolderFileSystem>);

impl std::ops::Deref for SharedFileSystem {
    type Target = SessionFolderFileSystem;

    fn deref(&self) -> &SessionFolderFileSystem {
        &self.0
    }
}

impl SharedFileSystem {
    /// Run `change`, which changes an entry on the server and answers its own
    /// request, as [`ChangeThreads::run`] states. It takes the limit of its wait
    /// for the send of an edit and for an earlier change, `None` for no limit. A
    /// change that has to wait while no thread is free answers `EBUSY`.
    fn run_change(
        &self,
        change: impl FnOnce(&SessionFolderFileSystem, Option<Duration>) + Send + 'static,
    ) {
        let file_system = Arc::clone(&self.0);
        self.change_threads.run(None, move |send_wait_limit| {
            change(&file_system, send_wait_limit);
        });
    }

    /// Run `request`, which changes no entry on the server, and give its answer
    /// to `send_reply`. It runs on this thread, which waits for no change of an
    /// entry. When it has to wait for one, it runs again as a change. A request
    /// that edits a file edits it after its last wait, so the edit takes place
    /// once. A request that has to wait while no thread is free answers `EBUSY`.
    fn run_request<Answer>(
        &self,
        request: impl Fn(&SessionFolderFileSystem) -> Answer + Send + 'static,
        send_reply: impl FnOnce(&SessionFolderFileSystem, Answer) + Send + 'static,
    ) {
        match run_without_change_wait(|| request(self)) {
            Some(answer) => send_reply(self, answer),
            None => self.run_change(move |file_system, _| {
                send_reply(file_system, request(file_system));
            }),
        }
    }
}

/// Answer a write of `written_byte_count` bytes.
fn reply_write_end(
    reply: ReplyWrite,
    written_byte_count: usize,
    write_result: Result<(), SessionFolderError>,
) {
    match write_result {
        Ok(()) => reply.written(written_byte_count as u32),
        Err(error) => reply.error(session_folder_error_to_errno("reply_write_end", error)),
    }
}

/// Answer a request that finds or makes one entry.
fn reply_found_entry(reply: ReplyEntry, find_result: Result<FoundEntry, Errno>) {
    match find_result {
        Ok(found) => reply.entry(
            &ENTRY_TTL,
            &file_attr(found.entry_id, &found.attributes),
            Generation(0),
        ),
        Err(errno) => reply.error(errno),
    }
}

/// Answer a request that gives back the attributes of the entry `ino`.
fn reply_attributes(
    reply: ReplyAttr,
    ino: INodeNo,
    attributes_result: Result<FileServiceAttributes, Errno>,
) {
    match attributes_result {
        Ok(attributes) => reply.attr(&ENTRY_TTL, &file_attr(ino.0, &attributes)),
        Err(errno) => reply.error(errno),
    }
}

/// Answer a request that gives nothing back but its end.
fn reply_change_end(reply: ReplyEmpty, change_result: Result<(), Errno>) {
    match change_result {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(errno),
    }
}

impl SessionFolderFileSystem {
    /// Check that the folder shows `needed_access` for the entry `entry_id`.
    ///
    /// # Errors
    /// `EACCES` when it does not, and the error of the attribute read.
    fn check_entry_access(&self, entry_id: u64, needed_access: AccessFlags) -> Result<(), Errno> {
        check_shown_access(&self.read_file_attributes(entry_id)?, needed_access)
    }

    /// Check that the folder `folder_entry_id` shows the access that adding,
    /// removing or renaming one of its names needs: write and search.
    ///
    /// # Errors
    /// The errors of [`Self::check_entry_access`].
    fn check_name_change(&self, folder_entry_id: u64) -> Result<(), Errno> {
        self.check_entry_access(folder_entry_id, AccessFlags::W_OK | AccessFlags::X_OK)
    }

    /// Find the entry `entry_name` of the folder `parent_entry_id`. The folder
    /// has to show search access when the viewer can answer with no question to
    /// desk: for a watched folder, and for a name of the viewer's own system.
    /// Desk checks each other name itself.
    ///
    /// # Errors
    /// `EACCES` when the folder shows no search access, and the errors of the
    /// lookup.
    fn look_up_entry(&self, parent_entry_id: u64, entry_name: &str) -> Result<FoundEntry, Errno> {
        if is_viewer_own_name(entry_name) || self.folder.is_folder_watched(parent_entry_id) {
            self.check_entry_access(parent_entry_id, AccessFlags::X_OK)?;
        }
        self.folder
            .lookup_entry(parent_entry_id, entry_name)
            .map_err(|folder_error| session_folder_error_to_errno("look_up_entry", folder_error))
    }

    /// Make the entry `entry_name` in the folder `parent_entry_id` with
    /// `make_entry`. A call that replays a change of desk makes nothing: it finds
    /// the entry that desk has.
    ///
    /// # Errors
    /// The errors of [`Self::check_name_change`], and then nothing is made, and
    /// the error of `make_entry`.
    fn make_named_entry(
        &self,
        is_replay: bool,
        parent_entry_id: u64,
        entry_name: &str,
        make_entry: impl FnOnce(&SessionFolder) -> Result<FoundEntry, SessionFolderError>,
    ) -> Result<FoundEntry, Errno> {
        if is_replay {
            return self
                .folder
                .lookup_entry(parent_entry_id, entry_name)
                .map_err(|folder_error| {
                    session_folder_error_to_errno("make_named_entry", folder_error)
                });
        }
        self.check_name_change(parent_entry_id)?;
        make_entry(&self.folder)
            .map_err(|folder_error| session_folder_error_to_errno("make_named_entry", folder_error))
    }

    /// Set the mode, the length and the times of the entry `entry_id`, each one
    /// that is given, and give its attributes. The length comes last but for the
    /// times, which join the edit that the length made. A mode, and the times of
    /// an entry with no edit, wait for the send of an edit for `send_wait_limit`
    /// at most.
    ///
    /// # Errors
    /// `EACCES` when a length is given, the app names the file by its path, not
    /// by an open handle, and the file shows no write bit. Nothing changes then.
    fn set_entry_attributes(
        &self,
        entry_id: u64,
        has_open_handle: bool,
        unix_mode: Option<u32>,
        file_length_bytes: Option<u64>,
        entry_times: EntryTimes,
        send_wait_limit: Option<Duration>,
    ) -> Result<FileServiceAttributes, Errno> {
        let set_attributes = |unix_mode: Option<u32>, entry_times| {
            self.folder
                .set_attributes(entry_id, unix_mode, entry_times, send_wait_limit)
                .map_err(|folder_error| {
                    session_folder_error_to_errno("set_entry_attributes", folder_error)
                })
        };
        let unix_mode = unix_mode.map(|unix_mode| unix_mode & 0o7777);
        if file_length_bytes.is_some() && !has_open_handle {
            self.check_entry_access(entry_id, AccessFlags::W_OK)?;
        }
        let Some(file_length_bytes) = file_length_bytes else {
            return set_attributes(unix_mode, entry_times);
        };
        let mut attributes = set_attributes(unix_mode, EntryTimes::default())?;
        self.folder
            .truncate_file(entry_id, file_length_bytes)
            .map_err(|folder_error| {
                session_folder_error_to_errno("set_entry_attributes", folder_error)
            })?;
        if !entry_times.is_empty() {
            return set_attributes(None, entry_times);
        }
        attributes.file_length_bytes = file_length_bytes;
        Ok(attributes)
    }

    /// Delete the entry `entry_name` of the folder `parent_entry_id`. A handle
    /// that an app holds on it keeps its contents. With `needs_folder`, an
    /// entry that is no folder gives `ENOTDIR`. The delete waits for the send of
    /// an edit for `send_wait_limit` at most.
    ///
    /// # Errors
    /// The errors of [`Self::check_name_change`] for the folder, before anything
    /// is read, and the errors of the delete.
    fn delete_named_entry(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
        needs_folder: bool,
        send_wait_limit: Option<Duration>,
    ) -> Result<(), Errno> {
        self.check_name_change(parent_entry_id)?;
        let found = self
            .folder
            .lookup_entry(parent_entry_id, entry_name)
            .map_err(|folder_error| {
                session_folder_error_to_errno("delete_named_entry", folder_error)
            })?;
        if needs_folder && !matches!(found.attributes.entry_kind, FileEntryKind::Directory) {
            return Err(Errno::ENOTDIR);
        }
        let contents = self.capture_open_file_contents(found.entry_id)?;
        self.folder
            .delete_entry(found.entry_id, send_wait_limit)
            .map_err(|folder_error| {
                session_folder_error_to_errno("delete_named_entry", folder_error)
            })?;
        self.mark_open_handles_unlinked(found.entry_id, contents);
        Ok(())
    }

    /// Rename the entry `entry_name` of the folder `parent_entry_id` to
    /// `new_entry_name` in the folder `new_parent_entry_id`. A handle that an
    /// app holds on a replaced file keeps the contents of that file. The rename
    /// waits for the send of an edit for `send_wait_limit` at most.
    ///
    /// # Errors
    /// The errors of [`Self::check_name_change`] for each folder, before anything
    /// is read, and the errors of the rename.
    fn rename_named_entry(
        &self,
        parent_entry_id: u64,
        entry_name: &str,
        new_parent_entry_id: u64,
        new_entry_name: &str,
        send_wait_limit: Option<Duration>,
    ) -> Result<(), Errno> {
        self.check_name_change(parent_entry_id)?;
        self.check_name_change(new_parent_entry_id)?;
        let found = self
            .folder
            .lookup_entry(parent_entry_id, entry_name)
            .map_err(|folder_error| {
                session_folder_error_to_errno("rename_named_entry", folder_error)
            })?;
        let replaced_entry_id = match self
            .folder
            .lookup_entry(new_parent_entry_id, new_entry_name)
        {
            Ok(replaced) if replaced.entry_id != found.entry_id => Some(replaced.entry_id),
            Ok(_) | Err(SessionFolderError::Refused(FileServiceRefusal::NotFound)) => None,
            Err(error) => return Err(session_folder_error_to_errno("rename_named_entry", error)),
        };
        let replaced_contents = match replaced_entry_id {
            Some(replaced_entry_id) => self.capture_open_file_contents(replaced_entry_id)?,
            None => None,
        };
        self.folder
            .rename_entry(
                found.entry_id,
                new_parent_entry_id,
                new_entry_name,
                send_wait_limit,
            )
            .map_err(|folder_error| {
                session_folder_error_to_errno("rename_named_entry", folder_error)
            })?;
        if let Some(replaced_entry_id) = replaced_entry_id {
            self.mark_open_handles_unlinked(replaced_entry_id, replaced_contents);
        }
        Ok(())
    }

    fn register_file_handle(&self, entry_id: u64, attributes: FileServiceAttributes) -> FileHandle {
        let file_handle = self.next_file_handle.fetch_add(1, Ordering::SeqCst);
        self.file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                file_handle,
                OpenFileHandle {
                    entry_id,
                    attributes,
                    unlinked_contents: None,
                },
            );
        FileHandle(file_handle)
    }

    fn unlinked_contents(&self, file_handle: FileHandle) -> Option<Arc<Mutex<UnlinkedFile>>> {
        self.file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&file_handle.0)
            .and_then(|open_file_handle| open_file_handle.unlinked_contents.clone())
    }

    fn file_handle_attributes(&self, file_handle: FileHandle) -> Option<FileServiceAttributes> {
        self.file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&file_handle.0)
            .map(|open_file_handle| open_file_handle.attributes.clone())
    }

    /// A handle of the file `entry_id` when an app deleted the file and holds it
    /// open.
    fn find_unlinked_file_handle(&self, entry_id: u64) -> Option<FileHandle> {
        self.file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .find(|(_, open_file_handle)| {
                open_file_handle.entry_id == entry_id
                    && open_file_handle.unlinked_contents.is_some()
            })
            .map(|(file_handle, _)| FileHandle(*file_handle))
    }

    /// Set the mode and the modification time that each handle of the deleted
    /// open file `entry_id` shows, each one that is given.
    fn set_unlinked_file_attributes(
        &self,
        entry_id: u64,
        unix_mode: Option<u32>,
        modified_time: Option<EntryTime>,
    ) {
        let modified_time_unix_ns = modified_time.map(|modified_time| match modified_time {
            EntryTime::Now => compute_unix_nanoseconds(SystemTime::now()),
            EntryTime::UnixNanoseconds(unix_nanoseconds) => unix_nanoseconds,
        });
        for open_file_handle in self
            .file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values_mut()
        {
            if open_file_handle.entry_id == entry_id && open_file_handle.unlinked_contents.is_some()
            {
                let attributes = &mut open_file_handle.attributes;
                attributes.unix_mode = unix_mode.map_or(attributes.unix_mode, |mode| mode & 0o777);
                attributes.modified_time_unix_ns =
                    modified_time_unix_ns.unwrap_or(attributes.modified_time_unix_ns);
            }
        }
    }

    fn create_unlinked_file(&self) -> Result<UnlinkedFile, Errno> {
        let file_number = self
            .next_unlinked_file_number
            .fetch_add(1, Ordering::Relaxed);
        let backing_path = self
            .unlinked_file_directory
            .join(format!("unlinked-{file_number}"));
        let mut create_options = fs::OpenOptions::new();
        create_options.read(true).write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            create_options.mode(0o600);
        }
        let file = create_options
            .open(&backing_path)
            .map_err(|io_error| io_error_to_errno("create_unlinked_file", io_error))?;
        Ok(UnlinkedFile {
            backing_file: file,
            backing_path,
        })
    }

    fn capture_open_file_contents(&self, entry_id: u64) -> Result<Option<UnlinkedFile>, Errno> {
        let has_handle = self
            .file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .any(|open_file_handle| {
                open_file_handle.entry_id == entry_id
                    && open_file_handle.unlinked_contents.is_none()
            });
        if !has_handle {
            return Ok(None);
        }
        let attributes = self
            .folder
            .read_entry_attributes(entry_id)
            .map_err(|folder_error| {
                session_folder_error_to_errno("capture_open_file_contents", folder_error)
            })?;
        let unlinked_file = self.create_unlinked_file()?;
        let mut chunk_bytes = Vec::new();
        let mut offset = 0u64;
        while offset < attributes.file_length_bytes {
            let chunk_length = (attributes.file_length_bytes - offset).min(1 << 20);
            chunk_bytes.clear();
            self.folder
                .read_file_range(entry_id, offset, chunk_length, &mut chunk_bytes)
                .map_err(|folder_error| {
                    session_folder_error_to_errno("capture_open_file_contents", folder_error)
                })?;
            let read_length = chunk_bytes.len() as u64;
            if read_length == 0 {
                break;
            }
            unlinked_file
                .write_at(offset, &chunk_bytes)
                .map_err(|io_error| io_error_to_errno("capture_open_file_contents", io_error))?;
            offset += read_length;
        }
        unlinked_file
            .truncate(offset)
            .map_err(|io_error| io_error_to_errno("capture_open_file_contents", io_error))?;
        Ok(Some(unlinked_file))
    }

    fn mark_open_handles_unlinked(&self, entry_id: u64, contents: Option<UnlinkedFile>) {
        let Some(contents) = contents else {
            return;
        };
        let shared_contents = Arc::new(Mutex::new(contents));
        for open_file_handle in self
            .file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values_mut()
        {
            if open_file_handle.entry_id == entry_id && open_file_handle.unlinked_contents.is_none()
            {
                open_file_handle.unlinked_contents = Some(Arc::clone(&shared_contents));
            }
        }
    }

    fn read_file_attributes(&self, entry_id: u64) -> Result<FileServiceAttributes, Errno> {
        self.folder
            .read_entry_attributes(entry_id)
            .map_err(|folder_error| {
                session_folder_error_to_errno("read_file_attributes", folder_error)
            })
    }

    fn build_directory_reply_entries(&self, folder_entry_id: u64) -> Result<DirectoryReply, Errno> {
        let listing = self
            .folder
            .list_folder(folder_entry_id)
            .map_err(|folder_error| {
                session_folder_error_to_errno("build_directory_reply_entries", folder_error)
            })?;
        let entry_names: Vec<String> = listing
            .entries
            .iter()
            .map(|folder_entry| folder_entry.entry_name.clone())
            .collect();
        let entry_ids = self
            .folder
            .assign_listed_entry_ids(folder_entry_id, &entry_names)
            .map_err(|folder_error| {
                session_folder_error_to_errno("build_directory_reply_entries", folder_error)
            })?;
        let parent_id = self
            .folder
            .parent_entry_id(folder_entry_id)
            .unwrap_or(ROOT_INODE);
        let mut entries = vec![
            DirectoryReplyEntry {
                entry_id: folder_entry_id,
                entry_kind: FileType::Directory,
                entry_name: ".".to_string(),
            },
            DirectoryReplyEntry {
                entry_id: parent_id,
                entry_kind: FileType::Directory,
                entry_name: "..".to_string(),
            },
        ];
        let is_partial = listing.is_partial;
        for (folder_entry, entry_id) in listing.entries.into_iter().zip(entry_ids) {
            let entry_kind = match folder_entry.attributes.entry_kind {
                FileEntryKind::RegularFile => FileType::RegularFile,
                FileEntryKind::Directory => FileType::Directory,
                FileEntryKind::SymbolicLink => FileType::Symlink,
                FileEntryKind::Socket => FileType::Socket,
                FileEntryKind::Fifo => FileType::NamedPipe,
                FileEntryKind::Device | FileEntryKind::Other => FileType::RegularFile,
            };
            entries.push(DirectoryReplyEntry {
                entry_id,
                entry_kind,
                entry_name: folder_entry.entry_name,
            });
        }
        Ok(DirectoryReply {
            entries,
            is_partial,
        })
    }

    /// Answer one `readdir` from `offset`. A read after the last name of a
    /// partial listing gives `EHOSTDOWN`.
    fn reply_directory_entries(
        directory_reply: &DirectoryReply,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let entries = &directory_reply.entries;
        if directory_reply.is_partial && offset >= entries.len() as u64 {
            reply.error(Errno::from_i32(libc::EHOSTDOWN));
            return;
        }
        for (entry_index, directory_entry) in entries.iter().enumerate() {
            if (entry_index as u64) < offset {
                continue;
            }
            if reply.add(
                INodeNo(directory_entry.entry_id),
                (entry_index + 1) as u64,
                directory_entry.entry_kind,
                &directory_entry.entry_name,
            ) {
                break;
            }
        }
        reply.ok();
    }
}

/// The time that an app asked the system to set.
fn build_entry_time(requested_time: TimeOrNow) -> EntryTime {
    match requested_time {
        TimeOrNow::Now => EntryTime::Now,
        TimeOrNow::SpecificTime(system_time) => {
            EntryTime::UnixNanoseconds(compute_unix_nanoseconds(system_time))
        }
    }
}

fn file_attr(entry_id: u64, attributes: &FileServiceAttributes) -> FileAttr {
    let distance_from_epoch = Duration::from_nanos(attributes.modified_time_unix_ns.unsigned_abs());
    let modified_time = if attributes.modified_time_unix_ns < 0 {
        UNIX_EPOCH - distance_from_epoch
    } else {
        UNIX_EPOCH + distance_from_epoch
    };
    let kind = match attributes.entry_kind {
        FileEntryKind::RegularFile => FileType::RegularFile,
        FileEntryKind::Directory => FileType::Directory,
        FileEntryKind::SymbolicLink => FileType::Symlink,
        FileEntryKind::Socket => FileType::Socket,
        FileEntryKind::Fifo => FileType::NamedPipe,
        FileEntryKind::Device | FileEntryKind::Other => FileType::RegularFile,
    };
    let uid = current_user_id();
    let gid = current_group_id();
    FileAttr {
        ino: INodeNo(entry_id),
        size: attributes.file_length_bytes,
        blocks: attributes.file_length_bytes.div_ceil(512),
        atime: modified_time,
        mtime: modified_time,
        ctime: modified_time,
        crtime: modified_time,
        kind,
        perm: (attributes.unix_mode & 0o7777) as u16,
        nlink: if matches!(attributes.entry_kind, FileEntryKind::Directory) {
            2
        } else {
            1
        },
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn io_error_to_errno(call_name: &str, io_error: io::Error) -> Errno {
    let error_number = io_error.raw_os_error().unwrap_or(libc::EIO);
    if error_number == libc::EIO {
        log_input_output_error(call_name, &SessionFolderError::StateFolder(io_error));
    }
    Errno::from_i32(error_number)
}

fn current_user_id() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn current_group_id() -> u32 {
    // SAFETY: getegid has no preconditions.
    unsafe { libc::getegid() }
}

fn name_to_string(name: &OsStr) -> Result<String, Errno> {
    name.to_str().map(str::to_string).ok_or(Errno::EINVAL)
}

/// The error number that the call `call_name` gives an app for `error`. An
/// `EIO` goes to the log.
fn session_folder_error_to_errno(call_name: &str, error: SessionFolderError) -> Errno {
    let errno = match &error {
        SessionFolderError::Refused(refusal) => refusal_to_errno(refusal),
        SessionFolderError::StaleEntryId | SessionFolderError::OutboxEntryNotFound => Errno::ESTALE,
        SessionFolderError::Unreachable => Errno::from_i32(libc::EHOSTDOWN),
        SessionFolderError::GrantRefused { .. } => Errno::EACCES,
        SessionFolderError::NoSpaceOnViewerDisk => Errno::ENOSPC,
        SessionFolderError::LocalFileNotFound => Errno::ENOENT,
        SessionFolderError::OutboxEntrySending
        | SessionFolderError::AnswerNotOffered
        | SessionFolderError::EditChanged
        | SessionFolderError::EditInUse
        | SessionFolderError::EditIncomplete => Errno::EBUSY,
        SessionFolderError::SaveRefused { refusal_reason } => match refusal_reason {
            SaveRefusalReason::NoWriteAccess | SaveRefusalReason::PermissionDenied => Errno::EACCES,
            SaveRefusalReason::ReadOnlyFileSystem => Errno::EROFS,
            SaveRefusalReason::NoSpace => Errno::ENOSPC,
            SaveRefusalReason::HeldOpenByAnotherProgram | SaveRefusalReason::RestorePending => {
                Errno::EBUSY
            }
            SaveRefusalReason::TooLargeForOneRequest => Errno::EFBIG,
            SaveRefusalReason::OtherRefusal => Errno::EIO,
        },
        SessionFolderError::NoCertificateFingerprint
        | SessionFolderError::UnknownStateFormat { .. }
        | SessionFolderError::StateFolder(_)
        | SessionFolderError::MalformedAnswer { .. } => Errno::EIO,
    };
    if i32::from(errno) == libc::EIO {
        log_input_output_error(call_name, &error);
    }
    errno
}

/// The access that an open with `open_flags` needs.
fn find_opened_access(open_flags: OpenFlags) -> AccessFlags {
    match open_flags.0 & libc::O_ACCMODE {
        libc::O_RDONLY => AccessFlags::R_OK,
        libc::O_WRONLY => AccessFlags::W_OK,
        _ => AccessFlags::R_OK | AccessFlags::W_OK,
    }
}

/// Check that the owner bits of `attributes` give `needed_access`.
///
/// # Errors
/// `EACCES` when one of them is absent.
fn check_shown_access(
    attributes: &FileServiceAttributes,
    needed_access: AccessFlags,
) -> Result<(), Errno> {
    let shown_access = AccessFlags::from_bits_truncate(((attributes.unix_mode >> 6) & 0o7) as i32);
    if shown_access.contains(needed_access) {
        Ok(())
    } else {
        Err(Errno::EACCES)
    }
}

fn refusal_to_errno(refusal: &FileServiceRefusal) -> Errno {
    match refusal {
        FileServiceRefusal::InvalidName
        | FileServiceRefusal::InvalidWrittenRanges
        | FileServiceRefusal::LinkTargetNotContained => Errno::EINVAL,
        FileServiceRefusal::NotFound => Errno::ENOENT,
        FileServiceRefusal::NotFolder => Errno::ENOTDIR,
        FileServiceRefusal::NotRegularFile => Errno::EISDIR,
        FileServiceRefusal::NotLink => Errno::EINVAL,
        FileServiceRefusal::Changed => Errno::ESTALE,
        FileServiceRefusal::Exists => Errno::EEXIST,
        FileServiceRefusal::NotEmpty => Errno::ENOTEMPTY,
        FileServiceRefusal::CrossDevice => Errno::EXDEV,
        FileServiceRefusal::RenameUnsupportedByFileSystem => Errno::ENOSYS,
        FileServiceRefusal::NotWritable { reason } => match reason {
            koshi_ipc::file_service::NotWritableReason::NoSpace => Errno::ENOSPC,
            koshi_ipc::file_service::NotWritableReason::ReadOnlyFileSystem => Errno::EROFS,
            koshi_ipc::file_service::NotWritableReason::HeldOpenByAnotherProgram
            | koshi_ipc::file_service::NotWritableReason::RestorePending => Errno::EBUSY,
            koshi_ipc::file_service::NotWritableReason::NoWriteAccess => Errno::EACCES,
        },
        FileServiceRefusal::PermissionDenied => Errno::EACCES,
        FileServiceRefusal::TooManyEntries => Errno::EFBIG,
        FileServiceRefusal::IoError { .. } => Errno::EIO,
    }
}

impl Filesystem for SharedFileSystem {
    fn init(&mut self, _request: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let _ = config.set_max_write(1_048_576);
        Ok(())
    }

    fn lookup(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let replayed_entry = self
            .change_replay
            .find_replayed_entry(request)
            .filter(|replayed| {
                replayed.parent_entry_id == parent.0 && replayed.entry_name == entry_name
            });
        if let Some(replayed_entry) = replayed_entry {
            match replayed_entry.shown_entry {
                Some(shown) => reply.entry(
                    &Duration::ZERO,
                    &file_attr(shown.entry_id, &shown.attributes),
                    Generation(0),
                ),
                None => reply.error(Errno::ENOENT),
            }
            return;
        }
        self.run_request(
            move |file_system| file_system.look_up_entry(parent.0, &entry_name),
            move |_, find_result| reply_found_entry(reply, find_result),
        );
    }

    fn getattr(&self, request: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let shown_entry = self
            .change_replay
            .find_replayed_entry(request)
            .and_then(|replayed| replayed.shown_entry)
            .filter(|shown| shown.entry_id == ino.0);
        if let Some(shown_entry) = shown_entry {
            reply.attr(&Duration::ZERO, &file_attr(ino.0, &shown_entry.attributes));
            return;
        }
        if let Some(contents) = fh.and_then(|file_handle| self.unlinked_contents(file_handle)) {
            let file_length_bytes = match contents
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .length_bytes()
            {
                Ok(file_length_bytes) => file_length_bytes,
                Err(error) => {
                    reply.error(io_error_to_errno("getattr", error));
                    return;
                }
            };
            let Some(mut attributes) =
                fh.and_then(|file_handle| self.file_handle_attributes(file_handle))
            else {
                reply.error(Errno::ESTALE);
                return;
            };
            attributes.file_length_bytes = file_length_bytes;
            reply.attr(&ENTRY_TTL, &file_attr(ino.0, &attributes));
            return;
        }
        self.run_request(
            move |file_system| file_system.read_file_attributes(ino.0),
            move |_, read_result| reply_attributes(reply, ino, read_result),
        );
    }

    fn setattr(
        &self,
        request: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        file_handle: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        should_kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if self.change_replay.is_replay_request(request) {
            self.run_request(
                move |file_system| file_system.read_file_attributes(ino.0),
                move |_, read_result| reply_attributes(reply, ino, read_result),
            );
            return;
        }
        let is_other_owner = uid.is_some_and(|user_id| user_id != current_user_id())
            || gid.is_some_and(|group_id| group_id != current_group_id());
        if is_other_owner {
            reply.error(Errno::EPERM);
            return;
        }
        let has_unsupported_attribute = ctime.is_some()
            || crtime.is_some()
            || chgtime.is_some()
            || bkuptime.is_some()
            || flags.is_some()
            || should_kill_suid_gid;
        if has_unsupported_attribute {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let entry_times = EntryTimes {
            accessed_time: atime.map(build_entry_time),
            modified_time: mtime.map(build_entry_time),
        };
        let file_handle = file_handle.or_else(|| self.find_unlinked_file_handle(ino.0));
        if let Some(contents) =
            file_handle.and_then(|file_handle| self.unlinked_contents(file_handle))
        {
            let contents = contents.lock().unwrap_or_else(|poison| poison.into_inner());
            if let Some(new_size) = size {
                if let Err(error) = contents.truncate(new_size) {
                    reply.error(io_error_to_errno("setattr", error));
                    return;
                }
            }
            let file_length_bytes = match contents.length_bytes() {
                Ok(file_length_bytes) => file_length_bytes,
                Err(error) => {
                    reply.error(io_error_to_errno("setattr", error));
                    return;
                }
            };
            drop(contents);
            self.set_unlinked_file_attributes(ino.0, mode, entry_times.modified_time);
            let Some(mut attributes) =
                file_handle.and_then(|file_handle| self.file_handle_attributes(file_handle))
            else {
                reply.error(Errno::ESTALE);
                return;
            };
            attributes.file_length_bytes = file_length_bytes;
            reply.attr(&ENTRY_TTL, &file_attr(ino.0, &attributes));
            return;
        }
        let has_open_handle = file_handle.is_some();
        if mode.is_some() || !entry_times.is_empty() {
            self.run_change(move |file_system, send_wait_limit| {
                let set_result = file_system.set_entry_attributes(
                    ino.0,
                    has_open_handle,
                    mode,
                    size,
                    entry_times,
                    send_wait_limit,
                );
                reply_attributes(reply, ino, set_result);
            });
        } else {
            self.run_request(
                move |file_system| {
                    file_system.set_entry_attributes(
                        ino.0,
                        has_open_handle,
                        None,
                        size,
                        EntryTimes::default(),
                        None,
                    )
                },
                move |_, set_result| reply_attributes(reply, ino, set_result),
            );
        }
    }

    fn readlink(&self, _request: &Request, ino: INodeNo, reply: ReplyData) {
        self.run_request(
            move |file_system| file_system.folder.read_link(ino.0),
            move |_, read_result| match read_result {
                Ok(Some(target_names)) => {
                    let target = target_names.join("/");
                    let target = if target.is_empty() {
                        ".".to_string()
                    } else {
                        target
                    };
                    reply.data(target.as_bytes());
                }
                Ok(None) => reply.error(Errno::EINVAL),
                Err(error) => reply.error(session_folder_error_to_errno("readlink", error)),
            },
        );
    }

    /// A hard link is refused as not supported.
    fn link(
        &self,
        _request: &Request,
        _ino: INodeNo,
        _new_parent: INodeNo,
        _new_name: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn mknod(
        &self,
        _request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if (mode & libc::S_IFMT) != libc::S_IFREG {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let unix_mode = (mode & !umask) & 0o777;
        self.run_change(move |file_system, _| {
            let make_result =
                file_system.make_named_entry(false, parent.0, &entry_name, |folder| {
                    folder.create_file(parent.0, &entry_name, unix_mode)
                });
            reply_found_entry(reply, make_result);
        });
    }

    fn mkdir(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let unix_mode = (mode & !umask) & 0o777;
        let is_replay = self.change_replay.is_replay_request(request);
        self.run_change(move |file_system, _| {
            let make_result =
                file_system.make_named_entry(is_replay, parent.0, &entry_name, |folder| {
                    folder.create_folder(parent.0, &entry_name, unix_mode)
                });
            reply_found_entry(reply, make_result);
        });
    }

    fn unlink(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        if self.change_replay.is_replay_request(request) {
            reply.ok();
            return;
        }
        self.run_change(move |file_system, send_wait_limit| {
            reply_change_end(
                reply,
                file_system.delete_named_entry(parent.0, &entry_name, false, send_wait_limit),
            );
        });
    }

    fn rmdir(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        if self.change_replay.is_replay_request(request) {
            reply.ok();
            return;
        }
        self.run_change(move |file_system, send_wait_limit| {
            reply_change_end(
                reply,
                file_system.delete_named_entry(parent.0, &entry_name, true, send_wait_limit),
            );
        });
    }

    fn symlink(
        &self,
        request: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let entry_name = match name_to_string(link_name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let target_text = match target.to_str() {
            Some(target_text) => target_text,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };
        let link_target = if let Some(absolute_target) = target_text.strip_prefix('/') {
            CreatedLinkTarget::SessionMachinePath {
                path_names: absolute_target
                    .split('/')
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect(),
            }
        } else {
            CreatedLinkTarget::Relative {
                target_names: target_text
                    .split('/')
                    .filter(|name| !name.is_empty() && *name != ".")
                    .map(str::to_string)
                    .collect(),
            }
        };
        let is_replay = self.change_replay.is_replay_request(request);
        self.run_change(move |file_system, _| {
            let make_result =
                file_system.make_named_entry(is_replay, parent.0, &entry_name, |folder| {
                    folder.create_link(parent.0, &entry_name, &link_target)
                });
            reply_found_entry(reply, make_result);
        });
    }

    fn rename(
        &self,
        _request: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.bits() != 0 {
            reply.error(Errno::EINVAL);
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let new_entry_name = match name_to_string(newname) {
            Ok(new_entry_name) => new_entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        self.run_change(move |file_system, send_wait_limit| {
            reply_change_end(
                reply,
                file_system.rename_named_entry(
                    parent.0,
                    &entry_name,
                    newparent.0,
                    &new_entry_name,
                    send_wait_limit,
                ),
            );
        });
    }

    fn open(
        &self,
        request: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let is_replay_request = self.change_replay.is_replay_request(request);
        let needed_access = if is_replay_request {
            AccessFlags::empty()
        } else {
            find_opened_access(flags)
        };
        let is_opened_to_read = !is_replay_request && flags.0 & libc::O_ACCMODE == libc::O_RDONLY;
        self.run_request(
            move |file_system| {
                let attributes = file_system
                    .folder
                    .open_file(ino.0, is_opened_to_read)
                    .map_err(|folder_error| session_folder_error_to_errno("open", folder_error))?;
                check_shown_access(&attributes, needed_access)?;
                Ok(attributes)
            },
            move |file_system, open_result: Result<FileServiceAttributes, Errno>| match open_result
            {
                Ok(attributes) => {
                    let file_handle = file_system.register_file_handle(ino.0, attributes);
                    reply.opened(file_handle, FopenFlags::empty());
                }
                Err(errno) => reply.error(errno),
            },
        );
    }

    fn read(
        &self,
        _request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if let Some(contents) = self.unlinked_contents(fh) {
            let contents = contents.lock().unwrap_or_else(|poison| poison.into_inner());
            match contents.read_at(offset, size) {
                Ok(bytes) => reply.data(&bytes),
                Err(error) => reply.error(io_error_to_errno("read", error)),
            }
            return;
        }
        let entry_id = self
            .file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&fh.0)
            .map(|open_file_handle| open_file_handle.entry_id)
            .unwrap_or(ino.0);
        self.run_request(
            move |file_system| {
                let mut bytes = Vec::new();
                file_system
                    .folder
                    .read_file_range(entry_id, offset, u64::from(size), &mut bytes)
                    .map(|()| bytes)
            },
            move |_, read_result| match read_result {
                Ok(bytes) => reply.data(&bytes),
                Err(error) => reply.error(session_folder_error_to_errno("read", error)),
            },
        );
    }

    fn write(
        &self,
        _request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if let Some(contents) = self.unlinked_contents(fh) {
            if !matches!(
                offset.checked_add(data.len() as u64),
                Some(end_offset) if end_offset <= i64::MAX as u64
            ) {
                reply.error(Errno::EFBIG);
                return;
            }
            let contents = contents.lock().unwrap_or_else(|poison| poison.into_inner());
            match contents.write_at(offset, data) {
                Ok(()) => reply.written(data.len() as u32),
                Err(error) => reply.error(io_error_to_errno("write", error)),
            }
            return;
        }
        let entry_id = self
            .file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&fh.0)
            .map(|open_file_handle| open_file_handle.entry_id)
            .unwrap_or(ino.0);
        // As [`SharedFileSystem::run_request`]. The bytes are copied only for the
        // write that runs again.
        let write_result =
            run_without_change_wait(|| self.folder.write_file_range(entry_id, offset, data));
        match write_result {
            Some(write_result) => reply_write_end(reply, data.len(), write_result),
            None => {
                let written_bytes = data.to_vec();
                self.run_change(move |file_system, _| {
                    let write_result =
                        file_system
                            .folder
                            .write_file_range(entry_id, offset, &written_bytes);
                    reply_write_end(reply, written_bytes.len(), write_result);
                });
            }
        }
    }

    fn flush(
        &self,
        request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        if self.change_replay.is_replay_request(request) || self.unlinked_contents(fh).is_some() {
            reply.ok();
            return;
        }
        self.run_request(
            move |file_system| {
                file_system
                    .folder
                    .sync_file(ino.0)
                    .map_err(|folder_error| session_folder_error_to_errno("flush", folder_error))
            },
            move |_, sync_result| reply_change_end(reply, sync_result),
        );
    }

    fn release(
        &self,
        _request: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.file_handles_by_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&fh.0);
        reply.ok();
    }

    fn fsync(
        &self,
        _request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if self.unlinked_contents(fh).is_some() {
            reply.ok();
            return;
        }
        self.run_request(
            move |file_system| {
                file_system
                    .folder
                    .confirm_file_sync(ino.0)
                    .map_err(|folder_error| session_folder_error_to_errno("fsync", folder_error))
            },
            move |_, sync_result| reply_change_end(reply, sync_result),
        );
    }

    fn opendir(&self, _request: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.run_request(
            move |file_system| {
                file_system.check_entry_access(ino.0, AccessFlags::R_OK)?;
                file_system.build_directory_reply_entries(ino.0)
            },
            move |file_system, list_result| {
                let entries = match list_result {
                    Ok(entries) => entries,
                    Err(errno) => {
                        reply.error(errno);
                        return;
                    }
                };
                let directory_handle = file_system
                    .next_directory_handle
                    .fetch_add(1, Ordering::SeqCst);
                file_system
                    .directory_entries_by_handle
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .insert(directory_handle, entries);
                reply.opened(FileHandle(directory_handle), FopenFlags::empty());
            },
        );
    }

    fn readdir(
        &self,
        _request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        let cached_entries = self
            .directory_entries_by_handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&fh.0)
            .cloned();
        match cached_entries {
            Some(entries) => {
                SessionFolderFileSystem::reply_directory_entries(&entries, offset, reply);
            }
            None => self.run_request(
                move |file_system| file_system.build_directory_reply_entries(ino.0),
                move |_, list_result| match list_result {
                    Ok(entries) => {
                        SessionFolderFileSystem::reply_directory_entries(&entries, offset, reply);
                    }
                    Err(errno) => reply.error(errno),
                },
            ),
        }
    }

    fn releasedir(
        &self,
        _request: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.directory_entries_by_handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _request: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let state_folder_path =
            match std::ffi::CString::new(self.folder.state_folder_path().as_os_str().as_bytes()) {
                Ok(path) => path,
                Err(_) => {
                    reply.error(Errno::EINVAL);
                    return;
                }
            };
        let mut file_system_stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: state_folder_path is a valid C string and file_system_stats is
        // valid writable memory for one statvfs structure.
        let statvfs_result =
            unsafe { libc::statvfs(state_folder_path.as_ptr(), file_system_stats.as_mut_ptr()) };
        if statvfs_result != 0 {
            reply.error(Errno::from_i32(
                io::Error::last_os_error().raw_os_error().unwrap_or(0),
            ));
            return;
        }
        // SAFETY: statvfs returned 0, so the structure was written.
        let file_system_stats = unsafe { file_system_stats.assume_init() };
        reply.statfs(
            file_system_stats.f_blocks,
            file_system_stats.f_bfree,
            file_system_stats.f_bavail,
            file_system_stats.f_files,
            file_system_stats.f_ffree,
            u32::try_from(file_system_stats.f_bsize).unwrap_or(u32::MAX),
            u32::try_from(file_system_stats.f_namemax).unwrap_or(u32::MAX),
            u32::try_from(file_system_stats.f_frsize).unwrap_or(u32::MAX),
        );
    }

    fn access(&self, _request: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        self.run_request(
            move |file_system| file_system.check_entry_access(ino.0, mask),
            move |_, access_result| reply_change_end(reply, access_result),
        );
    }

    fn create(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let unix_mode = (mode & !umask) & 0o777;
        let is_replay = self.change_replay.is_replay_request(request);
        self.run_change(move |file_system, _| {
            let make_result =
                file_system.make_named_entry(is_replay, parent.0, &entry_name, |folder| {
                    folder.create_file(parent.0, &entry_name, unix_mode)
                });
            match make_result {
                Ok(found) => {
                    let file_handle =
                        file_system.register_file_handle(found.entry_id, found.attributes.clone());
                    reply.created(
                        &ENTRY_TTL,
                        &file_attr(found.entry_id, &found.attributes),
                        Generation(0),
                        file_handle,
                        FopenFlags::empty(),
                    );
                }
                Err(errno) => reply.error(errno),
            }
        });
    }
}

#[cfg(test)]
mod tests;
