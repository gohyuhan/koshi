//! The Linux FUSE file system over one `SessionFolder`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    AccessFlags, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem,
    FopenFlags, Generation, INodeNo, KernelConfig, LockOwner, MountOption, Notifier, OpenFlags,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, Request, Session, SessionACL, TimeOrNow, WriteFlags,
};
use koshi_ipc::file_service::{
    CreatedLinkTarget, EntryChangeKind, FileEntryKind, FileServiceAttributes, FileServiceRefusal,
    FileServiceWatchRecord,
};

use crate::session_folder::{SessionFolder, SessionFolderError};

const ENTRY_TTL: Duration = Duration::from_secs(1);
const ROOT_INODE: u64 = 1;

/// A mounted session folder.
pub struct MountedSessionFolder {
    /// Where the folder is mounted.
    pub mount_path: PathBuf,
    /// The folder state the file system reads and writes.
    pub session_folder: Arc<SessionFolder>,
    background: Option<fuser::BackgroundSession>,
}

impl MountedSessionFolder {
    /// Unmount from outside the FUSE thread, then let the session end.
    pub fn unmount_with_system_command(&mut self, is_forced: bool) -> io::Result<()> {
        let command_status = std::process::Command::new("fusermount3")
            .arg(if is_forced { "-uz" } else { "-u" })
            .arg(&self.mount_path)
            .status()?;
        if !command_status.success() {
            return Err(io::Error::other(format!(
                "fusermount3 exited with {command_status}"
            )));
        }
        if let Some(background) = self.background.take() {
            background.join()?;
        }
        Ok(())
    }

    /// Join the FUSE thread after the mount has ended.
    pub fn join(mut self) -> io::Result<()> {
        if let Some(background) = self.background.take() {
            background.join()?;
        }
        Ok(())
    }
}

/// Why mounting a session folder failed.
#[derive(Debug)]
pub enum SessionFolderMountError {
    /// `fusermount3` is not on the program-search path.
    MissingFusermount3,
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
            Self::MissingFusermount3 => write!(
                formatter,
                "this machine has no fusermount3, so the session folder does not show here"
            ),
            Self::Mount(error) => write!(formatter, "the session folder could not mount: {error}"),
            Self::RootAttributes(error) => {
                write!(
                    formatter,
                    "the session folder root could not be read: {error:?}"
                )
            }
            Self::AlreadyMounted => write!(formatter, "the session folder is already mounted"),
        }
    }
}

impl std::error::Error for SessionFolderMountError {}

/// Whether `fusermount3` can be found on the program-search path.
pub fn has_fusermount3() -> bool {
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
    watch_records: Receiver<FileServiceWatchRecord>,
) -> Result<MountedSessionFolder, SessionFolderMountError> {
    if !has_fusermount3() {
        return Err(SessionFolderMountError::MissingFusermount3);
    }
    if session_folder.is_mounted() {
        return Err(SessionFolderMountError::AlreadyMounted);
    }
    if let Err(error) = fs::create_dir_all(&mount_path) {
        return Err(SessionFolderMountError::Mount(error));
    }
    session_folder
        .read_entry_attributes(ROOT_INODE)
        .map_err(SessionFolderMountError::RootAttributes)?;
    let replay_state = Arc::new(ReplayState::default());
    let file_system = SessionFolderFileSystem {
        folder: Arc::clone(&session_folder),
        replay_state: Arc::clone(&replay_state),
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("koshi".to_string()),
        MountOption::Subtype("koshi".to_string()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::NoAtime,
        MountOption::DefaultPermissions,
    ];
    config.acl = SessionACL::Owner;
    config.n_threads = Some(8);
    config.clone_fd = false;
    let session =
        Session::new(file_system, &mount_path, &config).map_err(SessionFolderMountError::Mount)?;
    let notifier = session.notifier();
    let background = session.spawn().map_err(SessionFolderMountError::Mount)?;
    session_folder.note_mounted(std::time::Instant::now());
    let replay_mount_path = mount_path.clone();
    let replay_folder = Arc::clone(&session_folder);
    let _replay_thread = std::thread::Builder::new()
        .name("koshi-session-folder-replay".to_string())
        .spawn(move || {
            run_replay_loop(
                replay_folder,
                replay_mount_path,
                notifier,
                replay_state,
                watch_records,
            );
        });
    Ok(MountedSessionFolder {
        mount_path,
        session_folder,
        background: Some(background),
    })
}

#[derive(Default)]
struct ReplayState {
    active_thread_id: AtomicU32,
    attributes: Mutex<Option<FileServiceAttributes>>,
}

impl ReplayState {
    fn is_replaying(&self, process_id: u32) -> bool {
        process_id != 0 && self.active_thread_id.load(Ordering::SeqCst) == process_id
    }

    fn begin(&self, process_id: u32, attributes: Option<FileServiceAttributes>) {
        *self
            .attributes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = attributes;
        self.active_thread_id.store(process_id, Ordering::SeqCst);
    }

    fn end(&self) {
        self.active_thread_id.store(0, Ordering::SeqCst);
        *self
            .attributes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    fn attributes(&self) -> Option<FileServiceAttributes> {
        self.attributes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

fn current_thread_id() -> u32 {
    // SAFETY: gettid has no preconditions and returns the calling thread's id.
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

fn run_replay_loop(
    folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    notifier: Notifier,
    replay_state: Arc<ReplayState>,
    watch_records: Receiver<FileServiceWatchRecord>,
) {
    loop {
        let watch_record = match watch_records.recv() {
            Ok(watch_record) => watch_record,
            Err(_) => return,
        };
        match watch_record {
            FileServiceWatchRecord::EntryChanged {
                folder_path_names,
                entry_name,
                change_kind,
                attributes,
                ..
            } => {
                let mut path_names = folder_path_names;
                path_names.push(entry_name.clone());
                if let Some(entry_id) = folder.known_entry_id_for_path(&path_names) {
                    let _ = notifier.inval_inode(INodeNo(entry_id), 0, 0);
                }
                let mut local_path = mount_path.clone();
                for name in &path_names {
                    local_path.push(name);
                }
                replay_state.begin(current_thread_id(), attributes.clone());
                replay_change(&folder, &local_path, change_kind, attributes.as_ref());
                replay_state.end();
            }
            FileServiceWatchRecord::WatchEnded { .. } => {
                let _ = notifier.inval_inode(INodeNo(ROOT_INODE), 0, 0);
            }
            FileServiceWatchRecord::WatchesLost => {
                let _ = notifier.inval_inode(INodeNo(ROOT_INODE), 0, 0);
            }
        }
        match watch_records.try_recv() {
            Ok(_) | Err(TryRecvError::Disconnected) => {}
            Err(TryRecvError::Empty) => {}
        }
    }
}

fn replay_change(
    folder: &SessionFolder,
    local_path: &Path,
    change_kind: EntryChangeKind,
    attributes: Option<&FileServiceAttributes>,
) {
    match change_kind {
        EntryChangeKind::Removed => {
            if local_path.is_dir() {
                let _ = fs::remove_dir(local_path);
            } else {
                let _ = fs::remove_file(local_path);
            }
            if let (Some(parent), Some(name)) = (local_path.parent(), local_path.file_name()) {
                let _ = (folder, parent, name);
            }
        }
        EntryChangeKind::Created | EntryChangeKind::Renamed => match attributes {
            Some(attributes) => create_local_entry(local_path, attributes),
            None => {
                if local_path.is_dir() {
                    let _ = fs::remove_dir(local_path);
                } else {
                    let _ = fs::remove_file(local_path);
                }
            }
        },
        EntryChangeKind::ContentChanged => {
            let Some(attributes) = attributes else {
                return;
            };
            if let Ok(file) = fs::OpenOptions::new().write(true).open(local_path) {
                let _ = file.set_len(attributes.file_length_bytes);
            }
        }
        EntryChangeKind::AttributesChanged => {
            let Some(attributes) = attributes else {
                return;
            };
            let _ = fs::set_permissions(
                local_path,
                fs::Permissions::from_mode(attributes.unix_mode & 0o7777),
            );
        }
    }
}

fn create_local_entry(local_path: &Path, attributes: &FileServiceAttributes) {
    match attributes.entry_kind {
        FileEntryKind::Directory => {
            let _ = fs::create_dir(local_path);
        }
        FileEntryKind::SymbolicLink => {
            let _ = std::os::unix::fs::symlink("/", local_path);
        }
        FileEntryKind::RegularFile => {
            let _ = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(local_path);
        }
        _ => {}
    }
}

struct SessionFolderFileSystem {
    folder: Arc<SessionFolder>,
    replay_state: Arc<ReplayState>,
}

impl SessionFolderFileSystem {
    fn attributes(&self, entry_id: u64) -> Result<FileServiceAttributes, Errno> {
        self.folder
            .read_entry_attributes(entry_id)
            .map_err(session_folder_error_to_errno)
    }
}

fn file_attr(entry_id: u64, attributes: &FileServiceAttributes) -> FileAttr {
    let modified_time = UNIX_EPOCH + Duration::from_nanos(attributes.modified_time_unix_ns);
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

fn session_folder_error_to_errno(error: SessionFolderError) -> Errno {
    match error {
        SessionFolderError::StaleEntryId => Errno::ESTALE,
        SessionFolderError::Unreachable => Errno::EIO,
        SessionFolderError::NoSpaceOnViewerDisk => Errno::ENOSPC,
        SessionFolderError::Refused(refusal) => refusal_to_errno(refusal),
        _ => Errno::EIO,
    }
}

fn refusal_to_errno(refusal: FileServiceRefusal) -> Errno {
    match refusal {
        FileServiceRefusal::InvalidName => Errno::EINVAL,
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
            koshi_ipc::file_service::NotWritableReason::HeldOpenByAnotherProgram => Errno::EBUSY,
            _ => Errno::EACCES,
        },
        FileServiceRefusal::PermissionDenied => Errno::EACCES,
        _ => Errno::EIO,
    }
}

impl Filesystem for SessionFolderFileSystem {
    fn init(&mut self, _request: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let _ = config.set_max_write(1_048_576);
        Ok(())
    }

    fn lookup(&self, _request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.lookup_entry(parent.0, &entry_name) {
            Ok(found) => reply.entry(
                &ENTRY_TTL,
                &file_attr(found.entry_id, &found.attributes),
                Generation(0),
            ),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn getattr(&self, _request: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attributes(ino.0) {
            Ok(attributes) => reply.attr(&ENTRY_TTL, &file_attr(ino.0, &attributes)),
            Err(errno) => reply.error(errno),
        }
    }

    fn setattr(
        &self,
        request: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            let attributes =
                self.replay_state
                    .attributes()
                    .unwrap_or_else(|| FileServiceAttributes {
                        entry_kind: FileEntryKind::RegularFile,
                        file_length_bytes: size.unwrap_or(0),
                        file_version: String::new(),
                        unix_mode: mode.unwrap_or(0o644),
                        modified_time_unix_ns: 0,
                    });
            reply.attr(&ENTRY_TTL, &file_attr(ino.0, &attributes));
            return;
        }
        if let Some(new_size) = size {
            if let Err(error) = self.folder.truncate_file(ino.0, new_size) {
                reply.error(session_folder_error_to_errno(error));
                return;
            }
        }
        if let Some(new_mode) = mode {
            let _ = new_mode;
        }
        match self.attributes(ino.0) {
            Ok(attributes) => reply.attr(&ENTRY_TTL, &file_attr(ino.0, &attributes)),
            Err(errno) => reply.error(errno),
        }
    }

    fn readlink(&self, _request: &Request, ino: INodeNo, reply: ReplyData) {
        match self.folder.read_link(ino.0) {
            Ok(Some(target_names)) => {
                let target = format!("/{}", target_names.join("/"));
                reply.data(target.as_bytes());
            }
            Ok(None) => reply.error(Errno::EINVAL),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn mknod(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            if let Some(attributes) = self.replay_state.attributes() {
                let entry_name = name_to_string(name).unwrap_or_default();
                if let Some(entry_id) = self.folder.known_entry_id_for_path(&[entry_name]) {
                    reply.entry(&ENTRY_TTL, &file_attr(entry_id, &attributes), Generation(0));
                    return;
                }
            }
            reply.error(Errno::EIO);
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.create_file(parent.0, &entry_name) {
            Ok(found) => reply.entry(
                &ENTRY_TTL,
                &file_attr(found.entry_id, &found.attributes),
                Generation(0),
            ),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn mkdir(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            if let Some(attributes) = self.replay_state.attributes() {
                let entry_name = name_to_string(name).unwrap_or_default();
                if let Ok(entry_id) = self.folder.id_for_listed_entry(parent.0, &entry_name) {
                    reply.entry(&ENTRY_TTL, &file_attr(entry_id, &attributes), Generation(0));
                    return;
                }
            }
            reply.error(Errno::EIO);
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.create_folder(parent.0, &entry_name) {
            Ok(found) => reply.entry(
                &ENTRY_TTL,
                &file_attr(found.entry_id, &found.attributes),
                Generation(0),
            ),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn unlink(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        if self.replay_state.is_replaying(request.pid()) {
            if let Ok(entry_name) = name_to_string(name) {
                self.folder.forget_replayed_entry(parent.0, &entry_name);
            }
            reply.ok();
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.lookup_entry(parent.0, &entry_name) {
            Ok(found) => match self.folder.delete_entry(found.entry_id) {
                Ok(()) => reply.ok(),
                Err(error) => reply.error(session_folder_error_to_errno(error)),
            },
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn rmdir(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        if self.replay_state.is_replaying(request.pid()) {
            if let Ok(entry_name) = name_to_string(name) {
                self.folder.forget_replayed_entry(parent.0, &entry_name);
            }
            reply.ok();
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.lookup_entry(parent.0, &entry_name) {
            Ok(found) => {
                if !matches!(found.attributes.entry_kind, FileEntryKind::Directory) {
                    reply.error(Errno::ENOTDIR);
                    return;
                }
                match self.folder.delete_entry(found.entry_id) {
                    Ok(()) => reply.ok(),
                    Err(error) => reply.error(session_folder_error_to_errno(error)),
                }
            }
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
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
        if self.replay_state.is_replaying(request.pid()) {
            if let Some(attributes) = self.replay_state.attributes() {
                let entry_name = name_to_string(link_name).unwrap_or_default();
                if let Ok(entry_id) = self.folder.id_for_listed_entry(parent.0, &entry_name) {
                    reply.entry(&ENTRY_TTL, &file_attr(entry_id, &attributes), Generation(0));
                    return;
                }
            }
            reply.error(Errno::EIO);
            return;
        }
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
        match self.folder.create_link(parent.0, &entry_name, &link_target) {
            Ok(found) => reply.entry(
                &ENTRY_TTL,
                &file_attr(found.entry_id, &found.attributes),
                Generation(0),
            ),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn rename(
        &self,
        request: &Request,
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
        if self.replay_state.is_replaying(request.pid()) {
            reply.ok();
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        let new_entry_name = match new_to_string(newname) {
            Ok(new_entry_name) => new_entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.lookup_entry(parent.0, &entry_name) {
            Ok(found) => {
                match self
                    .folder
                    .rename_entry(found.entry_id, newparent.0, &new_entry_name)
                {
                    Ok(_) => reply.ok(),
                    Err(error) => reply.error(session_folder_error_to_errno(error)),
                }
            }
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn open(
        &self,
        _request: &Request,
        ino: INodeNo,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        match self.folder.open_file(ino.0) {
            Ok(_) => reply.opened(FileHandle(ino.0), FopenFlags::empty()),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn read(
        &self,
        request: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            reply.data(&[]);
            return;
        }
        let mut bytes = Vec::new();
        match self
            .folder
            .read_file_range(ino.0, offset, u64::from(size), &mut bytes)
        {
            Ok(()) => reply.data(&bytes),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn write(
        &self,
        request: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            reply.written(data.len() as u32);
            return;
        }
        match self.folder.write_file_range(ino.0, offset, data) {
            Ok(()) => reply.written(data.len() as u32),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn flush(
        &self,
        request: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            reply.ok();
            return;
        }
        match self.folder.sync_file(ino.0) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn release(
        &self,
        _request: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(
        &self,
        request: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            reply.ok();
            return;
        }
        match self.folder.sync_file(ino.0) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }

    fn opendir(&self, _request: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(ino.0), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _request: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let listing = match self.folder.list_folder(ino.0) {
            Ok(listing) => listing,
            Err(error) => {
                reply.error(session_folder_error_to_errno(error));
                return;
            }
        };
        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ino.0, FileType::Directory, ".".to_string()),
            (ROOT_INODE, FileType::Directory, "..".to_string()),
        ];
        for entry in listing.entries {
            let entry_id = self
                .folder
                .id_for_listed_entry(ino.0, &entry.entry_name)
                .unwrap_or(ROOT_INODE);
            let kind = match entry.attributes.entry_kind {
                FileEntryKind::RegularFile => FileType::RegularFile,
                FileEntryKind::Directory => FileType::Directory,
                FileEntryKind::SymbolicLink => FileType::Symlink,
                FileEntryKind::Socket => FileType::Socket,
                FileEntryKind::Fifo => FileType::NamedPipe,
                FileEntryKind::Device | FileEntryKind::Other => FileType::RegularFile,
            };
            entries.push((entry_id, kind, entry.entry_name));
        }
        for (entry_index, (entry_id, kind, entry_name)) in entries.into_iter().enumerate() {
            if (entry_index as u64) < offset {
                continue;
            }
            if reply.add(
                INodeNo(entry_id),
                (entry_index + 1) as u64,
                kind,
                &entry_name,
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _request: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn statfs(&self, _request: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        reply.statfs(0, 0, 0, 0, 0, 4096, 255, 4096);
    }

    fn access(&self, _request: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        match self.attributes(ino.0) {
            Ok(_) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn create(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        if self.replay_state.is_replaying(request.pid()) {
            if let Some(attributes) = self.replay_state.attributes() {
                let entry_name = name_to_string(name).unwrap_or_default();
                match self.folder.id_for_listed_entry(parent.0, &entry_name) {
                    Ok(entry_id) => reply.created(
                        &ENTRY_TTL,
                        &file_attr(entry_id, &attributes),
                        Generation(0),
                        FileHandle(entry_id),
                        FopenFlags::empty(),
                    ),
                    Err(_) => reply.error(Errno::EIO),
                }
                return;
            }
            reply.error(Errno::EIO);
            return;
        }
        let entry_name = match name_to_string(name) {
            Ok(entry_name) => entry_name,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };
        match self.folder.create_file(parent.0, &entry_name) {
            Ok(found) => reply.created(
                &ENTRY_TTL,
                &file_attr(found.entry_id, &found.attributes),
                Generation(0),
                FileHandle(found.entry_id),
                FopenFlags::empty(),
            ),
            Err(error) => reply.error(session_folder_error_to_errno(error)),
        }
    }
}

fn new_to_string(name: &OsStr) -> Result<String, Errno> {
    let _ = OsString::from(name);
    name_to_string(name)
}
