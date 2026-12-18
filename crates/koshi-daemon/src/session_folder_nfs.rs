//! The macOS NFSv3 file system over one session folder.
//!
//! The router serves NFSv3 over TCP on a loopback port. It mounts the
//! folder with `/sbin/mount_nfs`. Each file handle is an entry id of
//! the session folder. A change watch whose name stands in one of the
//! folder's marks calls the file events call on that marked folder.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{
    validate_path_names, EntryChangeKind, FileEntryKind, FileServiceAttributes,
    FileServiceWatchRecord,
};

use crate::session_folder::{SessionFolder, SessionFolderError, ROOT_ENTRY_ID};
use crate::session_folder_nfs_rpc::{
    add_replay_mark, handle_rpc_record, load_or_create_write_verifier, nfs_time_pair,
    remove_replay_mark, ReplayMark, SharedServer, MAX_RECORD_BYTE_COUNT,
};

const NFS_CHECK_WORKER_COUNT: usize = 2;
const NFS_CHECK_QUEUE_CAPACITY: usize = 16;

/// A mounted session folder served over NFS.
pub struct MountedSessionFolder {
    /// Where the folder is mounted.
    pub mount_path: PathBuf,
    /// The folder state the server reads and writes.
    pub session_folder: Arc<SessionFolder>,
    mount_identity: Option<MountedFolderIdentity>,
    server: Option<NfsServerHandle>,
    watch_thread: Option<JoinHandle<()>>,
}

/// The identity of a mounted folder, recorded at mount time.
#[derive(Debug, Clone)]
pub struct MountedFolderIdentity {
    /// The folder name under `~/koshi` at mount time.
    pub mount_key: String,
    /// The stable identity of the saved server.
    pub server_identity: String,
    /// The saved server address at mount time.
    pub server_address: String,
    /// The saved server name at mount time.
    pub saved_server_name: Option<String>,
}

struct NfsServerHandle {
    is_shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    listener_descriptor: Option<OwnedFd>,
    wake_sender: Option<UnixStream>,
    shared: Arc<SharedServer>,
}

impl Drop for NfsServerHandle {
    fn drop(&mut self) {
        self.is_shutdown.store(true, Ordering::SeqCst);
        if let Some(mut wake_sender) = self.wake_sender.take() {
            let _ = wake_sender.write(&[1]);
        }
        if let Some(accept_thread) = self.accept_thread.take() {
            let _ = accept_thread.join();
        }
    }
}

impl MountedSessionFolder {
    /// Record the mount identity.
    pub fn set_mount_identity(&mut self, mount_identity: MountedFolderIdentity) {
        self.mount_identity = Some(mount_identity);
    }

    /// The mount identity recorded at mount time.
    pub fn mount_identity(&self) -> Option<&MountedFolderIdentity> {
        self.mount_identity.as_ref()
    }

    /// Prepare the NFS listener descriptor for carrying to the next
    /// router process.
    pub fn export_carried_nfs_descriptor(
        &self,
        reader_process_id: u32,
    ) -> io::Result<koshi_ipc::forward_stream::CarriedSocket> {
        if reader_process_id != std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the NFS listener descriptor cannot move to another process on Unix",
            ));
        }
        let server = self
            .server
            .as_ref()
            .ok_or_else(|| io::Error::other("the mounted folder has no NFS listener"))?;
        let descriptor = server
            .listener_descriptor
            .as_ref()
            .ok_or_else(|| io::Error::other("the mounted folder has no NFS listener"))?
            .as_raw_fd();
        koshi_ipc::forward_stream::set_descriptor_close_on_exec(descriptor, false)?;
        Ok(koshi_ipc::forward_stream::CarriedSocket::UnixNfsListener { descriptor })
    }

    /// Unmount the folder with the system unmount command.
    pub fn unmount_with_system_command(&mut self, is_forced: bool) -> io::Result<()> {
        let command_status = if is_forced {
            std::process::Command::new("/sbin/umount")
                .arg("-f")
                .arg(&self.mount_path)
                .status()?
        } else {
            std::process::Command::new("/sbin/umount")
                .arg(&self.mount_path)
                .status()?
        };
        if !command_status.success() {
            if !is_forced {
                return Err(io::Error::other(format!(
                    "the unmount command exited with {command_status}"
                )));
            }
            let fallback_status = std::process::Command::new("/usr/sbin/diskutil")
                .args(["unmount", "force"])
                .arg(&self.mount_path)
                .status()?;
            if !fallback_status.success() {
                return Err(io::Error::other(format!(
                    "the forced unmount command exited with {fallback_status}"
                )));
            }
        }
        self.stop_server();
        let _ = self.session_folder.unmount();
        Ok(())
    }

    /// Unmount the folder state after the system detached the mount.
    pub fn unmount(&self) -> Result<(), SessionFolderError> {
        self.session_folder.unmount()
    }

    /// Wait for the watch thread after the session folder closed its
    /// watch stream.
    pub fn join_watch_thread(&mut self) -> io::Result<()> {
        let Some(watch_thread) = self.watch_thread.take() else {
            return Ok(());
        };
        watch_thread
            .join()
            .map_err(|_| io::Error::other("the session folder watch thread panicked"))
    }

    fn stop_server(&mut self) {
        drop(self.server.take());
    }
}

impl Drop for MountedSessionFolder {
    fn drop(&mut self) {
        self.stop_server();
    }
}

/// Whether the system mount tool is available.
pub fn has_mount_tool() -> bool {
    std::path::Path::new("/sbin/mount_nfs").is_file()
}

/// List the loopback NFS session folder mounts under `~/koshi`.
pub fn list_mounted_session_folder_paths() -> io::Result<Vec<PathBuf>> {
    let mount_output = std::process::Command::new("/sbin/mount").output()?;
    let mount_text = String::from_utf8_lossy(&mount_output.stdout);
    let Some(home_directory) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok(Vec::new());
    };
    Ok(parse_mounted_session_folder_paths(
        &mount_text,
        &home_directory,
    ))
}

fn parse_mounted_session_folder_paths(mount_text: &str, home_directory: &Path) -> Vec<PathBuf> {
    let koshi_mount_root = home_directory.join("koshi");
    let mount_source = "127.0.0.1:/ on ";
    let mut mount_paths = Vec::new();
    for mount_line in mount_text.lines() {
        let Some(source_start) = mount_line.find(mount_source) else {
            continue;
        };
        let mount_description = &mount_line[source_start + mount_source.len()..];
        let Some(options_start) = mount_description.rfind(" (") else {
            continue;
        };
        let mount_path = PathBuf::from(&mount_description[..options_start]);
        if mount_path.starts_with(&koshi_mount_root) {
            mount_paths.push(mount_path);
        }
    }
    mount_paths
}

/// Detach a mount left by the previous router process.
pub fn unmount_carried_mount(mount_path: &Path) -> io::Result<()> {
    let mount_output = std::process::Command::new("/sbin/mount").output()?;
    let mount_text = String::from_utf8_lossy(&mount_output.stdout);
    let is_mounted = mount_text
        .lines()
        .any(|mount_line| mount_line.contains(&format!(" on {} (", mount_path.display())));
    if !is_mounted {
        return Ok(());
    }
    let command_status = std::process::Command::new("/sbin/umount")
        .arg("-f")
        .arg(mount_path)
        .status()?;
    if command_status.success() {
        return Ok(());
    }
    let fallback_status = std::process::Command::new("/usr/sbin/diskutil")
        .args(["unmount", "force"])
        .arg(mount_path)
        .status()?;
    if fallback_status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "the unmount command exited with {command_status}"
    )))
}

/// Mount `session_folder` at `mount_path` over NFSv3 and start serving.
#[allow(clippy::too_many_arguments)]
pub fn mount_session_folder(
    session_folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    watch_records: Receiver<FileServiceWatchRecord>,
) -> Result<MountedSessionFolder, String> {
    if session_folder.is_mounted() {
        return Err("the session folder is already mounted".to_string());
    }
    fs::create_dir_all(&mount_path).map_err(|create_error| {
        format!(
            "the mount folder {} could not be created: {create_error}",
            mount_path.display()
        )
    })?;
    session_folder
        .read_entry_attributes(ROOT_ENTRY_ID)
        .map_err(|error| format!("the session folder root attributes failed: {error}"))?;
    let listener = bind_nfs_listener()
        .map_err(|bind_error| format!("the NFS listener could not bind: {bind_error}"))?;
    let port = listener
        .local_addr()
        .map_err(|address_error| format!("the NFS listener address failed: {address_error}"))?
        .port();
    let write_verifier = load_or_create_write_verifier(session_folder.state_folder_path());
    let server = start_nfs_server(
        Arc::clone(&session_folder),
        listener,
        u32::from(port),
        write_verifier,
    )
    .map_err(|server_error| format!("the NFS server could not start: {server_error}"))?;
    let mount_status = std::process::Command::new("/sbin/mount_nfs")
        .args([
            "-o",
            &format!(
                "vers=3,tcp,port={port},mountport={port},noac,locallocks,soft,intr,nonlm,noacl,timeo=100,retrans=1,deadtimeout=60"
            ),
            "127.0.0.1:/",
        ])
        .arg(&mount_path)
        .status();
    match mount_status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            drop(server);
            return Err(format!("mount_nfs exited with {status}"));
        }
        Err(start_error) => {
            drop(server);
            return Err(format!("mount_nfs could not start: {start_error}"));
        }
    }
    session_folder.note_mounted(Instant::now());
    let _ = session_folder.create_file(ROOT_ENTRY_ID, ".metadata_never_index", 0o644);
    let watch_folder = Arc::clone(&session_folder);
    let watch_shared = Arc::clone(&server.shared);
    let watch_mount_path = mount_path.clone();
    let watch_thread = match std::thread::Builder::new()
        .name("koshi-session-folder-watch".to_string())
        .spawn(move || {
            run_watch_loop(watch_folder, watch_mount_path, watch_shared, watch_records);
        }) {
        Ok(watch_thread) => watch_thread,
        Err(spawn_error) => {
            rollback_mounted_folder(&mount_path, server, &session_folder);
            return Err(format!("the watch thread could not start: {spawn_error}"));
        }
    };
    Ok(MountedSessionFolder {
        mount_path,
        session_folder,
        mount_identity: None,
        server: Some(server),
        watch_thread: Some(watch_thread),
    })
}

/// Start an NFS server over a carried listener descriptor.
pub fn mount_session_folder_with_descriptor(
    session_folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    listener_descriptor: OwnedFd,
    watch_records: Receiver<FileServiceWatchRecord>,
) -> Result<MountedSessionFolder, String> {
    koshi_ipc::forward_stream::set_descriptor_close_on_exec(listener_descriptor.as_raw_fd(), true)
        .map_err(|error| format!("the carried NFS listener descriptor failed: {error}"))?;
    // SAFETY: the caller gives a listener descriptor that this process owns.
    let listener = unsafe { TcpListener::from_raw_fd(listener_descriptor.into_raw_fd()) };
    let port = listener
        .local_addr()
        .map_err(|address_error| {
            format!("the carried NFS listener address failed: {address_error}")
        })?
        .port();
    if !session_folder.is_mounted() {
        session_folder.note_mounted(Instant::now());
    }
    let write_verifier = load_or_create_write_verifier(session_folder.state_folder_path());
    let server = start_nfs_server(
        Arc::clone(&session_folder),
        listener,
        u32::from(port),
        write_verifier,
    )
    .map_err(|server_error| format!("the NFS server could not start: {server_error}"))?;
    let watch_folder = Arc::clone(&session_folder);
    let watch_shared = Arc::clone(&server.shared);
    let watch_mount_path = mount_path.clone();
    let watch_thread = match std::thread::Builder::new()
        .name("koshi-session-folder-watch".to_string())
        .spawn(move || {
            run_watch_loop(watch_folder, watch_mount_path, watch_shared, watch_records);
        }) {
        Ok(watch_thread) => watch_thread,
        Err(spawn_error) => {
            rollback_mounted_folder(&mount_path, server, &session_folder);
            return Err(format!("the watch thread could not start: {spawn_error}"));
        }
    };
    Ok(MountedSessionFolder {
        mount_path,
        session_folder,
        mount_identity: None,
        server: Some(server),
        watch_thread: Some(watch_thread),
    })
}

fn rollback_mounted_folder(
    mount_path: &Path,
    server: NfsServerHandle,
    session_folder: &Arc<SessionFolder>,
) {
    drop(server);
    let _ = std::process::Command::new("/sbin/umount")
        .arg("-f")
        .arg(mount_path)
        .status();
    let _ = session_folder.unmount();
}

fn run_watch_loop(
    folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    shared: Arc<SharedServer>,
    watch_records: Receiver<FileServiceWatchRecord>,
) {
    while let Ok(watch_record) = watch_records.recv() {
        let FileServiceWatchRecord::EntryChanged {
            folder_path_names,
            entry_name,
            change_kind,
            attributes,
            ..
        } = watch_record
        else {
            continue;
        };
        if !is_valid_watch_path(&folder_path_names, &entry_name) {
            continue;
        }
        match change_kind {
            EntryChangeKind::Created => {
                let Some(attributes) = attributes else {
                    continue;
                };
                replay_create_entry(
                    &folder,
                    &shared,
                    &mount_path,
                    &folder_path_names,
                    &entry_name,
                    &attributes,
                );
            }
            EntryChangeKind::Removed => {
                replay_delete_entry(
                    &folder,
                    &shared,
                    &mount_path,
                    &folder_path_names,
                    &entry_name,
                );
            }
            EntryChangeKind::Renamed => match attributes {
                Some(attributes) => replay_create_entry(
                    &folder,
                    &shared,
                    &mount_path,
                    &folder_path_names,
                    &entry_name,
                    &attributes,
                ),
                None => replay_delete_entry(
                    &folder,
                    &shared,
                    &mount_path,
                    &folder_path_names,
                    &entry_name,
                ),
            },
            EntryChangeKind::ContentChanged => {
                let Some(attributes) = attributes else {
                    continue;
                };
                let mut path_names = folder_path_names.clone();
                path_names.push(entry_name.clone());
                let Some(entry_id) = folder.known_entry_id_for_path(&path_names) else {
                    continue;
                };
                replay_content_change(
                    &shared,
                    entry_id,
                    &mount_path,
                    &folder_path_names,
                    &entry_name,
                    &attributes,
                );
            }
            EntryChangeKind::AttributesChanged => {
                let Some(attributes) = attributes else {
                    continue;
                };
                let mut path_names = folder_path_names.clone();
                path_names.push(entry_name.clone());
                let Some(entry_id) = folder.known_entry_id_for_path(&path_names) else {
                    continue;
                };
                replay_attributes_change(
                    &shared,
                    entry_id,
                    &mount_path,
                    &folder_path_names,
                    &entry_name,
                    &attributes,
                );
            }
        }
    }
}

fn is_valid_watch_path(folder_path_names: &[String], entry_name: &str) -> bool {
    validate_path_names(folder_path_names, false).is_ok()
        && validate_path_names(&[entry_name.to_string()], false).is_ok()
}

fn replay_content_change(
    shared: &SharedServer,
    entry_id: u64,
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
    attributes: &FileServiceAttributes,
) {
    let Ok(file) = open_replay_entry(mount_path, folder_path_names, entry_name, libc::O_WRONLY, 0)
    else {
        return;
    };
    let time_pair = nfs_time_pair(attributes.modified_time_unix_ns);
    let size_mark = ReplayMark::SetattrSize {
        entry_id,
        size: attributes.file_length_bytes,
    };
    let times_mark = ReplayMark::SetattrTimes {
        entry_id,
        atime: Some(time_pair),
        mtime: Some(time_pair),
    };
    add_replay_mark(shared, size_mark.clone());
    add_replay_mark(shared, times_mark.clone());
    let modified_time =
        std::time::UNIX_EPOCH + Duration::from_nanos(attributes.modified_time_unix_ns);
    let apply_result = file.set_len(attributes.file_length_bytes).and_then(|()| {
        file.set_times(
            fs::FileTimes::new()
                .set_accessed(modified_time)
                .set_modified(modified_time),
        )
    });
    if apply_result.is_err() {
        remove_replay_mark(shared, &size_mark);
        remove_replay_mark(shared, &times_mark);
    }
}

fn replay_attributes_change(
    shared: &SharedServer,
    entry_id: u64,
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
    attributes: &FileServiceAttributes,
) {
    let open_flags = if attributes.entry_kind == FileEntryKind::Directory {
        libc::O_RDONLY | libc::O_DIRECTORY
    } else {
        libc::O_RDONLY
    };
    let Ok(file) = open_replay_entry(mount_path, folder_path_names, entry_name, open_flags, 0)
    else {
        return;
    };
    let time_pair = nfs_time_pair(attributes.modified_time_unix_ns);
    let mode_mark = ReplayMark::SetattrMode {
        entry_id,
        mode: attributes.unix_mode & 0o7777,
    };
    let times_mark = ReplayMark::SetattrTimes {
        entry_id,
        atime: Some(time_pair),
        mtime: Some(time_pair),
    };
    add_replay_mark(shared, mode_mark.clone());
    add_replay_mark(shared, times_mark.clone());
    let modified_time =
        std::time::UNIX_EPOCH + Duration::from_nanos(attributes.modified_time_unix_ns);
    let apply_result = file
        .set_permissions(fs::Permissions::from_mode(attributes.unix_mode & 0o7777))
        .and_then(|()| {
            file.set_times(
                fs::FileTimes::new()
                    .set_accessed(modified_time)
                    .set_modified(modified_time),
            )
        });
    if apply_result.is_err() {
        remove_replay_mark(shared, &mode_mark);
        remove_replay_mark(shared, &times_mark);
    }
}

fn replay_create_entry(
    folder: &Arc<SessionFolder>,
    shared: &SharedServer,
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
    attributes: &FileServiceAttributes,
) {
    let Some(parent_entry_id) = folder.known_entry_id_for_path(folder_path_names) else {
        return;
    };
    let mark = ReplayMark::Create {
        parent_entry_id,
        entry_name: entry_name.to_string(),
    };
    add_replay_mark(shared, mark.clone());
    let create_result = match attributes.entry_kind {
        FileEntryKind::Directory => create_replay_directory(
            mount_path,
            folder_path_names,
            entry_name,
            attributes.unix_mode & 0o7777,
        ),
        FileEntryKind::RegularFile => open_replay_entry(
            mount_path,
            folder_path_names,
            entry_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            attributes.unix_mode & 0o7777,
        )
        .map(|_created_file| ()),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the replay entry kind cannot be created",
        )),
    };
    if create_result.is_err() {
        remove_replay_mark(shared, &mark);
    }
}

fn replay_delete_entry(
    folder: &Arc<SessionFolder>,
    shared: &SharedServer,
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
) {
    let Some(parent_entry_id) = folder.known_entry_id_for_path(folder_path_names) else {
        return;
    };
    let mark = ReplayMark::Delete {
        parent_entry_id,
        entry_name: entry_name.to_string(),
    };
    add_replay_mark(shared, mark.clone());
    if remove_replay_entry(mount_path, folder_path_names, entry_name).is_err() {
        remove_replay_mark(shared, &mark);
    }
}

fn c_string_from_name(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a replay path name holds a NUL byte",
        )
    })
}

fn open_replay_directory(mount_path: &Path, folder_path_names: &[String]) -> io::Result<OwnedFd> {
    let root_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(mount_path)?;
    // SAFETY: root_file owns the descriptor that into_raw_fd gives the new owner.
    let mut current_fd = unsafe { OwnedFd::from_raw_fd(root_file.into_raw_fd()) };
    for folder_name in folder_path_names {
        let c_name = c_string_from_name(folder_name)?;
        // SAFETY: current_fd is open and c_name is a valid NUL-terminated name.
        let next_fd = unsafe {
            libc::openat(
                current_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor that this value now owns.
        current_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }
    Ok(current_fd)
}

fn open_replay_entry(
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
    open_flags: libc::c_int,
    create_mode: u32,
) -> io::Result<fs::File> {
    let parent_fd = open_replay_directory(mount_path, folder_path_names)?;
    let c_name = c_string_from_name(entry_name)?;
    // SAFETY: parent_fd is open and c_name is a valid NUL-terminated name.
    let descriptor = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            open_flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            create_mode as libc::c_uint,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that this file now owns.
    Ok(unsafe { fs::File::from_raw_fd(descriptor) })
}

fn create_replay_directory(
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
    create_mode: u32,
) -> io::Result<()> {
    let parent_fd = open_replay_directory(mount_path, folder_path_names)?;
    let c_name = c_string_from_name(entry_name)?;
    // SAFETY: parent_fd is open and c_name is a valid NUL-terminated name.
    let mkdir_result = unsafe {
        libc::mkdirat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            create_mode as libc::mode_t,
        )
    };
    if mkdir_result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remove_replay_entry(
    mount_path: &Path,
    folder_path_names: &[String],
    entry_name: &str,
) -> io::Result<()> {
    let parent_fd = open_replay_directory(mount_path, folder_path_names)?;
    let c_name = c_string_from_name(entry_name)?;
    // SAFETY: libc::stat is valid when every field is zero.
    let mut entry_stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: parent_fd is open and c_name is a valid NUL-terminated name.
    let stat_result = unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            &mut entry_stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if stat_result < 0 {
        return Err(io::Error::last_os_error());
    }
    let unlink_flags = if (entry_stat.st_mode & libc::S_IFMT) == libc::S_IFDIR {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    // SAFETY: parent_fd is open and c_name is a valid NUL-terminated name.
    let unlink_result =
        unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_name.as_ptr(), unlink_flags) };
    if unlink_result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn bind_nfs_listener() -> io::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", 0))
}

fn start_nfs_server(
    folder: Arc<SessionFolder>,
    listener: TcpListener,
    port: u32,
    write_verifier: u64,
) -> io::Result<NfsServerHandle> {
    let is_shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&is_shutdown);
    let shared = Arc::new(SharedServer::new(folder, port, write_verifier));
    let listener_clone = listener.try_clone()?;
    // SAFETY: try_clone returns a new descriptor owned by this wrapper.
    let listener_descriptor = Some(unsafe { OwnedFd::from_raw_fd(listener_clone.into_raw_fd()) });
    if let Some(listener_descriptor) = listener_descriptor.as_ref() {
        koshi_ipc::forward_stream::set_descriptor_close_on_exec(
            listener_descriptor.as_raw_fd(),
            true,
        )?;
    }
    let (wake_sender, wake_receiver) = UnixStream::pair()?;
    for wake_descriptor in [wake_sender.as_raw_fd(), wake_receiver.as_raw_fd()] {
        // SAFETY: wake_descriptor is an open descriptor from UnixStream::pair.
        unsafe {
            libc::fcntl(wake_descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    let (check_sender, check_receiver) = sync_channel::<TcpStream>(NFS_CHECK_QUEUE_CAPACITY);
    let check_receiver = Arc::new(Mutex::new(check_receiver));
    let check_threads = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
    for _worker_index in 0..NFS_CHECK_WORKER_COUNT {
        let worker_receiver = Arc::clone(&check_receiver);
        let worker_shared = Arc::clone(&shared);
        let worker_shutdown = Arc::clone(&thread_shutdown);
        let check_thread = match std::thread::Builder::new()
            .name("koshi-session-folder-nfs-check".to_string())
            .spawn(move || loop {
                let received = {
                    let receiver = worker_receiver
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    receiver.recv()
                };
                let Ok(stream) = received else {
                    break;
                };
                if worker_shutdown.load(Ordering::SeqCst) {
                    continue;
                }
                if !koshi_host::socket_table::is_tcp_peer_owned_by_current_user(&stream) {
                    continue;
                }
                let connection_shared = Arc::clone(&worker_shared);
                let connection_shutdown = Arc::clone(&worker_shutdown);
                let _ = std::thread::Builder::new()
                    .name("koshi-session-folder-nfs-client".to_string())
                    .spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        serve_connection(stream, connection_shared, connection_shutdown);
                    });
            }) {
            Ok(check_thread) => check_thread,
            Err(spawn_error) => {
                is_shutdown.store(true, Ordering::SeqCst);
                drop(check_sender);
                let spawned_check_threads = std::mem::take(
                    &mut *check_threads
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner()),
                );
                for check_thread in spawned_check_threads {
                    let _ = check_thread.join();
                }
                return Err(spawn_error);
            }
        };
        check_threads
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .push(check_thread);
    }
    let accept_check_threads = Arc::clone(&check_threads);
    let accept_thread = match std::thread::Builder::new()
        .name("koshi-session-folder-nfs".to_string())
        .spawn(move || {
            let listener_fd = listener.as_raw_fd();
            let wake_read_fd = wake_receiver.as_raw_fd();
            loop {
                if thread_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let mut poll_descriptors = [
                    libc::pollfd {
                        fd: listener_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_read_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: poll_descriptors points to two initialized pollfd values.
                let poll_result = unsafe { libc::poll(poll_descriptors.as_mut_ptr(), 2, -1) };
                if poll_result < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if poll_descriptors[1].revents != 0 {
                    break;
                }
                if poll_descriptors[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) == 0
                {
                    continue;
                }
                match listener.accept() {
                    Ok((stream, _peer_address)) => {
                        let _ = check_sender.try_send(stream);
                    }
                    Err(accept_error)
                        if accept_error.kind() == io::ErrorKind::WouldBlock
                            || accept_error.kind() == io::ErrorKind::Interrupted =>
                    {
                        continue;
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            drop(check_sender);
            let joined_check_threads = std::mem::take(
                &mut *accept_check_threads
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner()),
            );
            for check_thread in joined_check_threads {
                let _ = check_thread.join();
            }
        }) {
        Ok(accept_thread) => accept_thread,
        Err(spawn_error) => {
            is_shutdown.store(true, Ordering::SeqCst);
            let joined_check_threads = std::mem::take(
                &mut *check_threads
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner()),
            );
            for check_thread in joined_check_threads {
                let _ = check_thread.join();
            }
            return Err(spawn_error);
        }
    };
    Ok(NfsServerHandle {
        is_shutdown,
        accept_thread: Some(accept_thread),
        listener_descriptor,
        wake_sender: Some(wake_sender),
        shared,
    })
}

fn serve_connection(
    mut stream: TcpStream,
    shared: Arc<SharedServer>,
    is_shutdown: Arc<AtomicBool>,
) {
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();
    while !is_shutdown.load(Ordering::SeqCst) {
        let mut length_bytes = [0u8; 4];
        if !read_exact_record_bytes(&mut stream, &mut length_bytes, &is_shutdown) {
            break;
        }
        let record_mark = u32::from_be_bytes(length_bytes);
        if record_mark & 0x8000_0000 == 0 {
            break;
        }
        let record_byte_count = (record_mark & 0x7fff_ffff) as usize;
        if record_byte_count > MAX_RECORD_BYTE_COUNT {
            break;
        }
        let mut request_bytes = vec![0u8; record_byte_count];
        if !read_exact_record_bytes(&mut stream, &mut request_bytes, &is_shutdown) {
            break;
        }
        let response_bytes = match handle_rpc_record(&request_bytes, &shared) {
            Some(response_bytes) => response_bytes,
            None => continue,
        };
        let response_length = match u32::try_from(response_bytes.len()) {
            Ok(length) => length | 0x8000_0000,
            Err(_) => break,
        };
        if stream.write_all(&response_length.to_be_bytes()).is_err() {
            break;
        }
        if stream.write_all(&response_bytes).is_err() {
            break;
        }
    }
}

fn read_exact_record_bytes(
    stream: &mut TcpStream,
    bytes: &mut [u8],
    is_shutdown: &AtomicBool,
) -> bool {
    let mut filled_count = 0;
    while filled_count < bytes.len() {
        if is_shutdown.load(Ordering::SeqCst) {
            return false;
        }
        match stream.read(&mut bytes[filled_count..]) {
            Ok(0) => return false,
            Ok(read_count) => filled_count += read_count,
            Err(read_error)
                if read_error.kind() == io::ErrorKind::WouldBlock
                    || read_error.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests;
