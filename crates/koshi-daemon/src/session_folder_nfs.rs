//! The NFSv3 file system over one session folder on macOS.
//!
//! The router serves NFSv3 over TCP on a loopback port. It mounts the
//! folder with `/sbin/mount_nfs`. Each file handle is an entry id of
//! the session folder. A change watch whose name stands in one of the
//! folder's marks calls the file events call on that marked folder.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{
    CreatedLinkTarget, EntryChangeKind, FileEntryKind, FileServiceAttributes, FileServiceRefusal,
    FileServiceWatchRecord,
};

use crate::session_folder::{SessionFolder, SessionFolderError, ROOT_ENTRY_ID};

const RPC_VERSION: u32 = 2;
const NFS_PROGRAM: u32 = 100_003;
const MOUNT_PROGRAM: u32 = 100_005;
const PORTMAP_PROGRAM: u32 = 100_000;
const NFS_VERSION: u32 = 3;
const MOUNT_VERSION: u32 = 3;
const PORTMAP_VERSION: u32 = 2;

const NFS3_OK: u32 = 0;
const NFS3ERR_PERM: u32 = 1;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_ACCES: u32 = 13;
const NFS3ERR_EXIST: u32 = 17;
const NFS3ERR_XDEV: u32 = 18;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_NOSPC: u32 = 28;
const NFS3ERR_ROFS: u32 = 30;
const NFS3ERR_NAMETOOLONG: u32 = 63;
const NFS3ERR_NOTEMPTY: u32 = 66;
const NFS3ERR_STALE: u32 = 70;
const NFS3ERR_NOTSUPP: u32 = 45;

const MAX_RECORD_BYTE_COUNT: usize = 4 * 1024 * 1024;
const FILE_HANDLE_BYTES: usize = 8;
const FSINFO_MAX_TRANSFER_BYTE_COUNT: u32 = 65536;

/// A mounted session folder served over NFS.
pub struct MountedSessionFolder {
    /// Where the folder is mounted.
    pub mount_path: PathBuf,
    /// The folder state the server reads and writes.
    pub session_folder: Arc<SessionFolder>,
    mount_identity: Option<MountedFolderIdentity>,
    server: Option<NfsServerHandle>,
    watch_thread: Option<std::thread::JoinHandle<()>>,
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
    accept_thread: Option<std::thread::JoinHandle<()>>,
    listener_descriptor: Option<std::os::fd::OwnedFd>,
    port: u32,
    shared: Arc<SharedServer>,
}

struct SharedServer {
    folder: Arc<SessionFolder>,
    port: u32,
    write_verifier: u64,
    replay_marks: Mutex<Vec<ReplayMark>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplayMark {
    SetattrSize {
        entry_id: u64,
        size: u64,
    },
    SetattrTimes {
        entry_id: u64,
        atime: Option<(u32, u32)>,
        mtime: Option<(u32, u32)>,
    },
    SetattrMode {
        entry_id: u64,
        mode: u32,
    },
    Create {
        parent_entry_id: u64,
        entry_name: String,
    },
    Delete {
        parent_entry_id: u64,
        entry_name: String,
    },
    Rename {
        old_parent_entry_id: u64,
        old_entry_name: String,
        new_parent_entry_id: u64,
        new_entry_name: String,
    },
}

fn take_replay_mark(shared: &SharedServer, matches: impl Fn(&ReplayMark) -> bool) -> bool {
    let mut marks = shared
        .replay_marks
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner());
    if let Some(mark_index) = marks.iter().position(matches) {
        marks.remove(mark_index);
        return true;
    }
    false
}

fn add_replay_mark(shared: &SharedServer, mark: ReplayMark) {
    shared
        .replay_marks
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
        .push(mark);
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

    /// The loopback port the NFS server listens on.
    pub fn nfs_port(&self) -> Option<u32> {
        self.server.as_ref().map(|server| server.port)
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
            let fallback_status = std::process::Command::new("/usr/sbin/diskutil")
                .args(["unmount", "force"])
                .arg(&self.mount_path)
                .status()?;
            if !fallback_status.success() {
                return Err(io::Error::other(format!(
                    "the unmount command exited with {command_status}"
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

    /// Forcibly detach a folder mount left by an earlier router process.
    pub fn unmount_with_grant_end(&mut self) -> Result<bool, SessionFolderError> {
        if !self.session_folder.is_mounted() {
            return Ok(false);
        }
        let _ = self.unmount_with_system_command(true);
        let _ = self.join_watch_thread();
        self.session_folder.unmount_on_grant_end()
    }

    fn stop_server(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.is_shutdown.store(true, Ordering::SeqCst);
            if let Some(accept_thread) = server.accept_thread.take() {
                let _ = accept_thread.join();
            }
        }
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
    let listener = bind_nfs_listener(session_folder.state_folder_path())
        .map_err(|bind_error| format!("the NFS listener could not bind: {bind_error}"))?;
    let port = listener
        .local_addr()
        .map_err(|address_error| format!("the NFS listener address failed: {address_error}"))?
        .port();
    let _ = store_nfs_port(session_folder.state_folder_path(), port);
    let write_verifier = load_or_create_write_verifier(session_folder.state_folder_path());
    let server = start_nfs_server(
        Arc::clone(&session_folder),
        listener,
        u32::from(port),
        write_verifier,
    );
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
            stop_started_server(server);
            return Err(format!("mount_nfs exited with {status}"));
        }
        Err(start_error) => {
            stop_started_server(server);
            return Err(format!("mount_nfs could not start: {start_error}"));
        }
    }
    session_folder.note_mounted(Instant::now());
    let _ = session_folder.create_file(ROOT_ENTRY_ID, ".metadata_never_index", 0o644);
    let watch_folder = Arc::clone(&session_folder);
    let watch_shared = Arc::clone(&server.shared);
    let watch_mount_path = mount_path.clone();
    let watch_thread = std::thread::Builder::new()
        .name("koshi-session-folder-watch".to_string())
        .spawn(move || {
            run_watch_loop(watch_folder, watch_mount_path, watch_shared, watch_records);
        })
        .map_err(|spawn_error| format!("the watch thread could not start: {spawn_error}"))?;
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
    listener_descriptor: std::os::fd::OwnedFd,
    watch_records: Receiver<FileServiceWatchRecord>,
) -> Result<MountedSessionFolder, String> {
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
    );
    let watch_folder = Arc::clone(&session_folder);
    let watch_shared = Arc::clone(&server.shared);
    let watch_mount_path = mount_path.clone();
    let watch_thread = std::thread::Builder::new()
        .name("koshi-session-folder-watch".to_string())
        .spawn(move || {
            run_watch_loop(watch_folder, watch_mount_path, watch_shared, watch_records);
        })
        .map_err(|spawn_error| format!("the watch thread could not start: {spawn_error}"))?;
    Ok(MountedSessionFolder {
        mount_path,
        session_folder,
        mount_identity: None,
        server: Some(server),
        watch_thread: Some(watch_thread),
    })
}

fn stop_started_server(server: NfsServerHandle) {
    server.is_shutdown.store(true, Ordering::SeqCst);
    if let Some(accept_thread) = server.accept_thread {
        let _ = accept_thread.join();
    }
}

fn run_watch_loop(
    folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    shared: Arc<SharedServer>,
    watch_records: Receiver<FileServiceWatchRecord>,
) {
    while let Ok(watch_record) = watch_records.recv() {
        match watch_record {
            FileServiceWatchRecord::EntryChanged {
                folder_path_names,
                entry_name,
                change_kind,
                attributes,
                ..
            } => {
                let mut path_names = folder_path_names.clone();
                path_names.push(entry_name.clone());
                let Some(entry_id) = folder.known_entry_id_for_path(&path_names) else {
                    continue;
                };
                let Some(attributes) = attributes else {
                    continue;
                };
                let path = folder_path_names
                    .iter()
                    .fold(mount_path.clone(), |parent_path, name| {
                        parent_path.join(name)
                    })
                    .join(&entry_name);
                match change_kind {
                    EntryChangeKind::ContentChanged => {
                        replay_content_change(&shared, entry_id, &path, &attributes);
                    }
                    EntryChangeKind::AttributesChanged => {
                        replay_attributes_change(&shared, entry_id, &path, &attributes);
                    }
                    EntryChangeKind::Created => {
                        let Some(parent_entry_id) =
                            folder.known_entry_id_for_path(&folder_path_names)
                        else {
                            continue;
                        };
                        add_replay_mark(
                            &shared,
                            ReplayMark::Create {
                                parent_entry_id,
                                entry_name: entry_name.clone(),
                            },
                        );
                        if attributes.entry_kind == FileEntryKind::Directory {
                            let _ = fs::create_dir(&path);
                        } else if attributes.entry_kind == FileEntryKind::RegularFile {
                            let _ = fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&path);
                        }
                    }
                    EntryChangeKind::Removed => {
                        let Some(parent_entry_id) =
                            folder.known_entry_id_for_path(&folder_path_names)
                        else {
                            continue;
                        };
                        add_replay_mark(
                            &shared,
                            ReplayMark::Delete {
                                parent_entry_id,
                                entry_name: entry_name.clone(),
                            },
                        );
                        if attributes.entry_kind == FileEntryKind::Directory {
                            let _ = fs::remove_dir(&path);
                        } else {
                            let _ = fs::remove_file(&path);
                        }
                    }
                    EntryChangeKind::Renamed => {}
                }
            }
            FileServiceWatchRecord::WatchEnded { .. } | FileServiceWatchRecord::WatchesLost => {}
        }
    }
}

fn nfs_time_pair(modified_time_unix_ns: u64) -> (u32, u32) {
    let seconds = u32::try_from(modified_time_unix_ns / 1_000_000_000).unwrap_or(u32::MAX);
    let nanoseconds = (modified_time_unix_ns % 1_000_000_000) as u32;
    (seconds, nanoseconds)
}

fn replay_content_change(
    shared: &SharedServer,
    entry_id: u64,
    path: &Path,
    attributes: &FileServiceAttributes,
) {
    let time_pair = nfs_time_pair(attributes.modified_time_unix_ns);
    add_replay_mark(
        shared,
        ReplayMark::SetattrSize {
            entry_id,
            size: attributes.file_length_bytes,
        },
    );
    add_replay_mark(
        shared,
        ReplayMark::SetattrTimes {
            entry_id,
            atime: Some(time_pair),
            mtime: Some(time_pair),
        },
    );
    let Ok(file) = fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    let _ = file.set_len(attributes.file_length_bytes);
    let modified_time =
        std::time::UNIX_EPOCH + Duration::from_nanos(attributes.modified_time_unix_ns);
    let _ = file.set_times(
        fs::FileTimes::new()
            .set_accessed(modified_time)
            .set_modified(modified_time),
    );
}

fn replay_attributes_change(
    shared: &SharedServer,
    entry_id: u64,
    path: &Path,
    attributes: &FileServiceAttributes,
) {
    let time_pair = nfs_time_pair(attributes.modified_time_unix_ns);
    add_replay_mark(
        shared,
        ReplayMark::SetattrMode {
            entry_id,
            mode: attributes.unix_mode,
        },
    );
    add_replay_mark(
        shared,
        ReplayMark::SetattrTimes {
            entry_id,
            atime: Some(time_pair),
            mtime: Some(time_pair),
        },
    );
    let permissions = fs::Permissions::from_mode(attributes.unix_mode);
    let _ = fs::set_permissions(path, permissions);
    let modified_time =
        std::time::UNIX_EPOCH + Duration::from_nanos(attributes.modified_time_unix_ns);
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_times(
            fs::FileTimes::new()
                .set_accessed(modified_time)
                .set_modified(modified_time),
        );
    }
}

fn load_or_create_write_verifier(state_folder_path: &Path) -> u64 {
    let verifier_path = state_folder_path.join("nfs-write-verifier");
    if let Ok(bytes) = fs::read(&verifier_path) {
        if bytes.len() == 8 {
            let mut value_bytes = [0u8; 8];
            value_bytes.copy_from_slice(&bytes);
            return u64::from_be_bytes(value_bytes);
        }
    }
    let mut value_bytes = [0u8; 8];
    if getrandom::fill(&mut value_bytes).is_err() {
        return 0;
    }
    let write_result = fs::write(&verifier_path, value_bytes);
    if write_result.is_err() {
        return 0;
    }
    u64::from_be_bytes(value_bytes)
}

fn bind_nfs_listener(state_folder_path: &Path) -> io::Result<TcpListener> {
    let port_file_path = state_folder_path.join("nfs-port");
    if let Ok(port_text) = fs::read_to_string(&port_file_path) {
        if let Ok(stored_port) = port_text.trim().parse::<u16>() {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", stored_port)) {
                return Ok(listener);
            }
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
}

fn store_nfs_port(state_folder_path: &Path, port: u16) -> io::Result<()> {
    fs::write(state_folder_path.join("nfs-port"), port.to_string())
}

fn start_nfs_server(
    folder: Arc<SessionFolder>,
    listener: TcpListener,
    port: u32,
    write_verifier: u64,
) -> NfsServerHandle {
    let is_shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&is_shutdown);
    let shared = Arc::new(SharedServer {
        folder,
        port,
        write_verifier,
        replay_marks: Mutex::new(Vec::new()),
    });
    // SAFETY: try_clone returns a new descriptor owned by this map closure.
    let listener_descriptor = listener.try_clone().ok().map(|listener_clone| unsafe {
        std::os::fd::OwnedFd::from_raw_fd(listener_clone.into_raw_fd())
    });
    let thread_shared = Arc::clone(&shared);
    let accept_thread = std::thread::Builder::new()
        .name("koshi-session-folder-nfs".to_string())
        .spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !thread_shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        if !koshi_host::socket_table::is_tcp_peer_owned_by_current_user(&stream) {
                            continue;
                        }
                        let connection_shared = Arc::clone(&thread_shared);
                        let connection_shutdown = Arc::clone(&thread_shutdown);
                        let _ = std::thread::Builder::new()
                            .name("koshi-session-folder-nfs-client".to_string())
                            .spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                serve_connection(stream, connection_shared, connection_shutdown);
                            });
                    }
                    Err(accept_error) if accept_error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })
        .expect("the NFS accept thread must start");
    NfsServerHandle {
        is_shutdown,
        accept_thread: Some(accept_thread),
        listener_descriptor,
        port,
        shared,
    }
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

fn handle_rpc_record(record_bytes: &[u8], shared: &SharedServer) -> Option<Vec<u8>> {
    let mut reader = XdrReader::new(record_bytes);
    let transaction_id = reader.read_u32().ok()?;
    let message_type = reader.read_u32().ok()?;
    if message_type != 0 {
        return None;
    }
    let rpc_version = reader.read_u32().ok()?;
    let program = reader.read_u32().ok()?;
    let version = reader.read_u32().ok()?;
    let procedure = reader.read_u32().ok()?;
    let caller_user_id = read_auth_user_id(&mut reader)?;
    skip_auth(&mut reader).ok()?;
    if rpc_version != RPC_VERSION {
        return Some(encode_reply_error(transaction_id, 1));
    }
    // SAFETY: geteuid has no preconditions.
    let account_user_id = unsafe { libc::geteuid() };
    if caller_user_id != account_user_id {
        return Some(encode_reply_auth_error(transaction_id));
    }
    let expected_version = match program {
        NFS_PROGRAM => NFS_VERSION,
        MOUNT_PROGRAM => MOUNT_VERSION,
        PORTMAP_PROGRAM => PORTMAP_VERSION,
        _ => {
            return Some(encode_program_unavailable(transaction_id));
        }
    };
    if version != expected_version {
        return Some(encode_program_mismatch(
            transaction_id,
            expected_version,
            expected_version,
        ));
    }
    let result_bytes = match program {
        NFS_PROGRAM => handle_nfs_call(procedure, &mut reader, shared),
        MOUNT_PROGRAM => handle_mount_call(procedure, &mut reader, shared),
        PORTMAP_PROGRAM => handle_portmap_call(procedure, &mut reader, shared),
        _ => return Some(encode_program_unavailable(transaction_id)),
    };
    match result_bytes {
        Some(result_bytes) => Some(encode_success_reply(transaction_id, &result_bytes)),
        None => Some(encode_reply_garbage_args(transaction_id)),
    }
}

fn read_auth_user_id(reader: &mut XdrReader) -> Option<u32> {
    let flavor = reader.read_u32().ok()?;
    if flavor != 1 {
        return None;
    }
    let body_bytes = reader.read_opaque().ok()?;
    let mut body_reader = XdrReader::new(&body_bytes);
    body_reader.read_u32().ok()?;
    let _machine_name = body_reader.read_string().ok()?;
    body_reader.read_u32().ok()
}

fn encode_reply_auth_error(transaction_id: u32) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
    writer.write_u32(1);
    writer.write_u32(1);
    writer.into_bytes()
}

fn skip_auth(reader: &mut XdrReader) -> Result<(), ()> {
    let _flavor = reader.read_u32().map_err(|_| ())?;
    let body_byte_count = reader.read_u32().map_err(|_| ())? as usize;
    reader.skip_padded(body_byte_count).map_err(|_| ())
}

fn encode_reply_error(transaction_id: u32, reply_stat: u32) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
    writer.write_u32(reply_stat);
    writer.into_bytes()
}

fn encode_program_unavailable(transaction_id: u32) -> Vec<u8> {
    encode_accepted_reply(transaction_id, 1)
}

fn encode_program_mismatch(transaction_id: u32, low: u32, high: u32) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.write_u32(2);
    writer.write_u32(low);
    writer.write_u32(high);
    writer.into_bytes()
}

fn encode_reply_garbage_args(transaction_id: u32) -> Vec<u8> {
    encode_accepted_reply(transaction_id, 4)
}

fn encode_accepted_reply(transaction_id: u32, accept_stat: u32) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.write_u32(accept_stat);
    writer.into_bytes()
}

fn encode_success_reply(transaction_id: u32, result_bytes: &[u8]) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.write_u32(0);
    writer.bytes.extend_from_slice(result_bytes);
    writer.into_bytes()
}

fn handle_portmap_call(
    procedure: u32,
    reader: &mut XdrReader,
    shared: &SharedServer,
) -> Option<Vec<u8>> {
    match procedure {
        0 => Some(Vec::new()),
        1 | 2 => {
            let _mapping = reader.read_u32().ok()?;
            let _port = reader.read_u32().ok()?;
            let mut writer = XdrWriter::new();
            writer.write_bool(true);
            Some(writer.into_bytes())
        }
        3 => {
            let program = reader.read_u32().ok()?;
            let version = reader.read_u32().ok()?;
            let protocol = reader.read_u32().ok()?;
            let _port = reader.read_u32().ok()?;
            let is_served_service = (program == NFS_PROGRAM || program == MOUNT_PROGRAM)
                && version == 3
                && protocol == 6;
            let mut writer = XdrWriter::new();
            writer.write_u32(if is_served_service { shared.port } else { 0 });
            Some(writer.into_bytes())
        }
        4 => {
            let mut writer = XdrWriter::new();
            writer.write_bool(false);
            Some(writer.into_bytes())
        }
        _ => None,
    }
}

fn handle_mount_call(
    procedure: u32,
    reader: &mut XdrReader,
    shared: &SharedServer,
) -> Option<Vec<u8>> {
    match procedure {
        0 => Some(Vec::new()),
        1 => {
            let path = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            if path != "/" {
                writer.write_u32(NFS3ERR_NOENT);
                return Some(writer.into_bytes());
            }
            writer.write_u32(NFS3_OK);
            writer.write_fh(ROOT_ENTRY_ID);
            writer.write_u32(1);
            writer.write_u32(1);
            let _ = shared;
            Some(writer.into_bytes())
        }
        2 => {
            let mut writer = XdrWriter::new();
            writer.write_bool(false);
            Some(writer.into_bytes())
        }
        3 => {
            let _path = reader.read_string().ok()?;
            Some(Vec::new())
        }
        4 => Some(Vec::new()),
        5 => {
            let mut writer = XdrWriter::new();
            writer.write_bool(true);
            writer.write_string("/");
            writer.write_bool(false);
            writer.write_bool(false);
            Some(writer.into_bytes())
        }
        _ => None,
    }
}

fn handle_nfs_call(
    procedure: u32,
    reader: &mut XdrReader,
    shared: &SharedServer,
) -> Option<Vec<u8>> {
    let folder = &shared.folder;
    match procedure {
        0 => Some(Vec::new()),
        1 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            match read_attributes(folder, entry_id) {
                Ok(attributes) => {
                    writer.write_u32(NFS3_OK);
                    writer.write_fattr3(entry_id, &attributes);
                }
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        2 => {
            let entry_id = reader.read_fh().ok()?;
            let sattr = reader.read_sattr3().ok()?;
            let has_guard = reader.read_bool().ok()?;
            if has_guard {
                let _ctime = reader.read_u64().ok()?;
            }
            let mut writer = XdrWriter::new();
            if sattr.sets_unsupported_attribute() {
                writer.write_u32(NFS3ERR_NOTSUPP);
                return Some(writer.into_bytes());
            }
            if let Some(new_mode) = sattr.mode {
                let is_replayed = take_replay_mark(shared, |mark| {
                    *mark
                        == ReplayMark::SetattrMode {
                            entry_id,
                            mode: new_mode,
                        }
                });
                if !is_replayed {
                    writer.write_u32(NFS3ERR_NOTSUPP);
                    return Some(writer.into_bytes());
                }
            }
            if sattr.atime.is_some() || sattr.mtime.is_some() {
                let is_replayed = take_replay_mark(shared, |mark| {
                    *mark
                        == ReplayMark::SetattrTimes {
                            entry_id,
                            atime: sattr.atime,
                            mtime: sattr.mtime,
                        }
                });
                if !is_replayed {
                    writer.write_u32(NFS3ERR_NOTSUPP);
                    return Some(writer.into_bytes());
                }
            }
            if let Some(new_size) = sattr.size {
                let is_replayed = take_replay_mark(shared, |mark| {
                    *mark
                        == ReplayMark::SetattrSize {
                            entry_id,
                            size: new_size,
                        }
                });
                if !is_replayed {
                    if let Err(error) = folder.truncate_file(entry_id, new_size) {
                        writer.write_u32(session_folder_error_status(&error));
                        attributes_for_wcc(folder, entry_id, &mut writer);
                        return Some(writer.into_bytes());
                    }
                }
            }
            match read_attributes(folder, entry_id) {
                Ok(attributes) => {
                    writer.write_u32(NFS3_OK);
                    writer.write_wcc(Some((entry_id, &attributes)), Some((entry_id, &attributes)));
                }
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_wcc(None, None);
                }
            }
            Some(writer.into_bytes())
        }
        3 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            let lookup_result = lookup_child(folder, parent_entry_id, &entry_name);
            match lookup_result {
                Ok(found) => {
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_fh(Some(found.entry_id));
                    writer.write_post_op_attr(found.entry_id, Some(&found.attributes));
                }
                Err(status) => {
                    writer.write_u32(status);
                }
            }
            Some(writer.into_bytes())
        }
        4 => {
            let entry_id = reader.read_fh().ok()?;
            let requested_access = reader.read_u32().ok()?;
            let mut writer = XdrWriter::new();
            match read_attributes(folder, entry_id) {
                Ok(attributes) => {
                    let allowed = allowed_access_bits(&attributes);
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u32(requested_access & allowed);
                }
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        5 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            match read_attributes(folder, entry_id) {
                Ok(attributes) => match folder.read_link(entry_id) {
                    Ok(link_target) => {
                        writer.write_u32(NFS3_OK);
                        writer.write_post_op_attr(entry_id, Some(&attributes));
                        let target_text = match link_target {
                            Some(target_names) => {
                                let joined = target_names.join("/");
                                if joined.is_empty() {
                                    ".".to_string()
                                } else {
                                    joined
                                }
                            }
                            None => {
                                writer.write_u32(NFS3ERR_INVAL);
                                return Some(writer.into_bytes());
                            }
                        };
                        writer.write_string(&target_text);
                    }
                    Err(error) => writer.write_u32(session_folder_error_status(&error)),
                },
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        6 => {
            let entry_id = reader.read_fh().ok()?;
            let offset = reader.read_u64().ok()?;
            let requested_byte_count = reader.read_u32().ok()? as u64;
            let mut writer = XdrWriter::new();
            let attributes = match read_attributes(folder, entry_id) {
                Ok(attributes) => attributes,
                Err(status) => {
                    writer.write_u32(status);
                    return Some(writer.into_bytes());
                }
            };
            let mut output_bytes = Vec::new();
            match folder.read_file_range(entry_id, offset, requested_byte_count, &mut output_bytes)
            {
                Ok(()) => {
                    let eof = offset + output_bytes.len() as u64 >= attributes.file_length_bytes;
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u32(output_bytes.len() as u32);
                    writer.write_bool(eof);
                    writer.write_opaque(&output_bytes);
                }
                Err(error) => writer.write_u32(session_folder_error_status(&error)),
            }
            Some(writer.into_bytes())
        }
        7 => {
            let entry_id = reader.read_fh().ok()?;
            let offset = reader.read_u64().ok()?;
            let _count = reader.read_u32().ok()?;
            let stable_how = reader.read_u32().ok()?;
            let data_bytes = reader.read_opaque().ok()?;
            let mut writer = XdrWriter::new();
            let before_attributes = read_attributes(folder, entry_id).ok();
            match folder.write_file_range(entry_id, offset, &data_bytes) {
                Ok(()) => {
                    if stable_how != 0 {
                        if let Err(error) = folder.sync_file(entry_id) {
                            writer.write_u32(session_folder_error_status(&error));
                            writer.write_wcc(
                                before_attributes
                                    .as_ref()
                                    .map(|attributes| (entry_id, attributes)),
                                None,
                            );
                            return Some(writer.into_bytes());
                        }
                    }
                    let after_attributes = read_attributes(folder, entry_id).ok();
                    writer.write_u32(NFS3_OK);
                    writer.write_wcc(
                        before_attributes
                            .as_ref()
                            .map(|attributes| (entry_id, attributes)),
                        after_attributes
                            .as_ref()
                            .map(|attributes| (entry_id, attributes)),
                    );
                    writer.write_u32(data_bytes.len() as u32);
                    writer.write_u32(0);
                    writer.write_u64(shared.write_verifier);
                }
                Err(error) => {
                    let status = session_folder_error_status(&error);
                    writer.write_u32(status);
                    writer.write_wcc(
                        before_attributes
                            .as_ref()
                            .map(|attributes| (entry_id, attributes)),
                        None,
                    );
                }
            }
            Some(writer.into_bytes())
        }
        8 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let create_how = reader.read_u32().ok()?;
            let sattr = match create_how {
                0 | 1 => reader.read_sattr3().ok()?,
                2 => {
                    let _verifier = reader.read_u64().ok()?;
                    Sattr3::default()
                }
                _ => return None,
            };
            let unix_mode = sattr.mode.unwrap_or(0o644);
            let mut writer = XdrWriter::new();
            let is_replayed = take_replay_mark(shared, |mark| {
                *mark
                    == ReplayMark::Create {
                        parent_entry_id,
                        entry_name: entry_name.clone(),
                    }
            });
            if is_replayed {
                let before_attributes = read_attributes(folder, parent_entry_id).ok();
                match lookup_child(folder, parent_entry_id, &entry_name) {
                    Ok(found) => {
                        let after_attributes = read_attributes(folder, parent_entry_id).ok();
                        writer.write_u32(NFS3_OK);
                        writer.write_post_op_fh(Some(found.entry_id));
                        writer.write_post_op_attr(found.entry_id, Some(&found.attributes));
                        writer.write_wcc(
                            before_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                            after_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                        );
                    }
                    Err(status) => writer.write_u32(status),
                }
                return Some(writer.into_bytes());
            }
            if create_how == 1 && lookup_child(folder, parent_entry_id, &entry_name).is_ok() {
                writer.write_u32(NFS3ERR_EXIST);
                return Some(writer.into_bytes());
            }
            let create_result = folder.create_file(parent_entry_id, &entry_name, unix_mode);
            write_create_result(folder, parent_entry_id, create_result, &mut writer);
            Some(writer.into_bytes())
        }
        9 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let sattr = reader.read_sattr3().ok()?;
            let unix_mode = sattr.mode.unwrap_or(0o755);
            let mut writer = XdrWriter::new();
            let is_replayed = take_replay_mark(shared, |mark| {
                *mark
                    == ReplayMark::Create {
                        parent_entry_id,
                        entry_name: entry_name.clone(),
                    }
            });
            if is_replayed {
                let before_attributes = read_attributes(folder, parent_entry_id).ok();
                match lookup_child(folder, parent_entry_id, &entry_name) {
                    Ok(found) => {
                        let after_attributes = read_attributes(folder, parent_entry_id).ok();
                        writer.write_u32(NFS3_OK);
                        writer.write_post_op_fh(Some(found.entry_id));
                        writer.write_post_op_attr(found.entry_id, Some(&found.attributes));
                        writer.write_wcc(
                            before_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                            after_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                        );
                    }
                    Err(status) => writer.write_u32(status),
                }
                return Some(writer.into_bytes());
            }
            let create_result = folder.create_folder(parent_entry_id, &entry_name, unix_mode);
            write_create_result(folder, parent_entry_id, create_result, &mut writer);
            Some(writer.into_bytes())
        }
        10 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let _sattr = reader.read_sattr3().ok()?;
            let target_text = reader.read_string().ok()?;
            let link_target = if let Some(absolute_target) = target_text.strip_prefix('/') {
                CreatedLinkTarget::SessionMachinePath {
                    path_names: split_link_names(absolute_target),
                }
            } else {
                CreatedLinkTarget::Relative {
                    target_names: split_link_names(&target_text),
                }
            };
            let mut writer = XdrWriter::new();
            let create_result = folder.create_link(parent_entry_id, &entry_name, &link_target);
            write_create_result(folder, parent_entry_id, create_result, &mut writer);
            Some(writer.into_bytes())
        }
        12 | 13 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            let before_attributes = read_attributes(folder, parent_entry_id).ok();
            let is_replayed = take_replay_mark(shared, |mark| {
                *mark
                    == ReplayMark::Delete {
                        parent_entry_id,
                        entry_name: entry_name.clone(),
                    }
            });
            if is_replayed {
                let after_attributes = read_attributes(folder, parent_entry_id).ok();
                writer.write_u32(NFS3_OK);
                writer.write_wcc(
                    before_attributes
                        .as_ref()
                        .map(|attributes| (parent_entry_id, attributes)),
                    after_attributes
                        .as_ref()
                        .map(|attributes| (parent_entry_id, attributes)),
                );
                return Some(writer.into_bytes());
            }
            let child = lookup_child(folder, parent_entry_id, &entry_name);
            match child {
                Ok(found) => match folder.delete_entry(found.entry_id) {
                    Ok(()) => {
                        let after_attributes = read_attributes(folder, parent_entry_id).ok();
                        writer.write_u32(NFS3_OK);
                        writer.write_wcc(
                            before_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                            after_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                        );
                    }
                    Err(error) => {
                        writer.write_u32(session_folder_error_status(&error));
                        writer.write_wcc(
                            before_attributes
                                .as_ref()
                                .map(|attributes| (parent_entry_id, attributes)),
                            None,
                        );
                    }
                },
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        14 => {
            let old_parent_entry_id = reader.read_fh().ok()?;
            let old_entry_name = reader.read_string().ok()?;
            let new_parent_entry_id = reader.read_fh().ok()?;
            let new_entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            let before_attributes = read_attributes(folder, old_parent_entry_id).ok();
            let is_replayed = take_replay_mark(shared, |mark| {
                *mark
                    == ReplayMark::Rename {
                        old_parent_entry_id,
                        old_entry_name: old_entry_name.clone(),
                        new_parent_entry_id,
                        new_entry_name: new_entry_name.clone(),
                    }
            });
            if is_replayed {
                let after_attributes = read_attributes(folder, new_parent_entry_id).ok();
                writer.write_u32(NFS3_OK);
                writer.write_wcc(
                    before_attributes
                        .as_ref()
                        .map(|attributes| (old_parent_entry_id, attributes)),
                    after_attributes
                        .as_ref()
                        .map(|attributes| (new_parent_entry_id, attributes)),
                );
                return Some(writer.into_bytes());
            }
            let child = lookup_child(folder, old_parent_entry_id, &old_entry_name);
            match child {
                Ok(found) => {
                    match folder.rename_entry(found.entry_id, new_parent_entry_id, &new_entry_name)
                    {
                        Ok(_) => {
                            let after_attributes =
                                read_attributes(folder, new_parent_entry_id).ok();
                            writer.write_u32(NFS3_OK);
                            writer.write_wcc(
                                before_attributes
                                    .as_ref()
                                    .map(|attributes| (old_parent_entry_id, attributes)),
                                after_attributes
                                    .as_ref()
                                    .map(|attributes| (new_parent_entry_id, attributes)),
                            );
                        }
                        Err(error) => {
                            writer.write_u32(session_folder_error_status(&error));
                            writer.write_wcc(
                                before_attributes
                                    .as_ref()
                                    .map(|attributes| (old_parent_entry_id, attributes)),
                                None,
                            );
                        }
                    }
                }
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        15 => {
            let _file_entry_id = reader.read_fh().ok()?;
            let _parent_entry_id = reader.read_fh().ok()?;
            let _entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            writer.write_u32(NFS3ERR_NOTSUPP);
            Some(writer.into_bytes())
        }
        16 | 17 => {
            let folder_entry_id = reader.read_fh().ok()?;
            let cookie = reader.read_u64().ok()?;
            let _cookieverifier = reader.read_u64().ok()?;
            let count = reader.read_u32().ok()? as usize;
            let is_plus = procedure == 17;
            let mut writer = XdrWriter::new();
            let folder_attributes = match read_attributes(folder, folder_entry_id) {
                Ok(attributes) => attributes,
                Err(status) => {
                    writer.write_u32(status);
                    return Some(writer.into_bytes());
                }
            };
            let listing = match folder.list_folder(folder_entry_id) {
                Ok(listing) => listing,
                Err(error) => {
                    writer.write_u32(session_folder_error_status(&error));
                    return Some(writer.into_bytes());
                }
            };
            let entry_names: Vec<String> = listing
                .entries
                .iter()
                .map(|entry| entry.entry_name.clone())
                .collect();
            let entry_ids = match folder.assign_listed_entry_ids(folder_entry_id, &entry_names) {
                Ok(entry_ids) => entry_ids,
                Err(error) => {
                    writer.write_u32(session_folder_error_status(&error));
                    return Some(writer.into_bytes());
                }
            };
            let mut directory_entries: Vec<(u64, String, FileServiceAttributes)> = listing
                .entries
                .into_iter()
                .zip(entry_ids)
                .map(|(entry, entry_id)| (entry_id, entry.entry_name, entry.attributes))
                .collect();
            directory_entries.sort_by_key(|(entry_id, _, _)| *entry_id);
            writer.write_u32(NFS3_OK);
            writer.write_post_op_attr(folder_entry_id, Some(&folder_attributes));
            writer.write_u64(0);
            let mut used_bytes = 0usize;
            let mut wrote_entry = false;
            let mut is_eof = true;
            for (entry_id, entry_name, attributes) in directory_entries {
                if entry_id <= cookie {
                    continue;
                }
                let entry_byte_count =
                    24 + padded_length(entry_name.len()) + if is_plus { 24 + 128 } else { 0 };
                if wrote_entry && used_bytes + entry_byte_count > count {
                    is_eof = false;
                    break;
                }
                used_bytes += entry_byte_count;
                wrote_entry = true;
                writer.write_bool(true);
                writer.write_u64(entry_id);
                writer.write_string(&entry_name);
                writer.write_u64(entry_id);
                if is_plus {
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_post_op_fh(Some(entry_id));
                }
            }
            writer.write_bool(false);
            writer.write_bool(is_eof);
            Some(writer.into_bytes())
        }
        18 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            match read_attributes(folder, entry_id) {
                Ok(attributes) => {
                    let (total_bytes, free_bytes, available_bytes) =
                        folder_space(folder.state_folder_path());
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u64(total_bytes);
                    writer.write_u64(free_bytes);
                    writer.write_u64(available_bytes);
                    writer.write_u64(1_000_000);
                    writer.write_u64(1_000_000);
                    writer.write_u64(1_000_000);
                    writer.write_u32(0);
                }
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        19 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            match read_attributes(folder, entry_id) {
                Ok(attributes) => {
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u32(FSINFO_MAX_TRANSFER_BYTE_COUNT);
                    writer.write_u32(FSINFO_MAX_TRANSFER_BYTE_COUNT);
                    writer.write_u32(4096);
                    writer.write_u32(FSINFO_MAX_TRANSFER_BYTE_COUNT);
                    writer.write_u32(FSINFO_MAX_TRANSFER_BYTE_COUNT);
                    writer.write_u32(4096);
                    writer.write_u32(8192);
                    writer.write_u64(i64::MAX as u64);
                    writer.write_u32(1);
                    writer.write_u32(0);
                    writer.write_u32(0x0001 | 0x0002 | 0x0008);
                }
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        20 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            match read_attributes(folder, entry_id) {
                Ok(attributes) => {
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u32(1);
                    writer.write_u32(255);
                    writer.write_bool(true);
                    writer.write_bool(false);
                    writer.write_bool(false);
                    writer.write_bool(true);
                }
                Err(status) => writer.write_u32(status),
            }
            Some(writer.into_bytes())
        }
        21 => {
            let entry_id = reader.read_fh().ok()?;
            let _offset = reader.read_u64().ok()?;
            let _count = reader.read_u32().ok()?;
            let mut writer = XdrWriter::new();
            match folder.sync_file(entry_id) {
                Ok(()) => match read_attributes(folder, entry_id) {
                    Ok(attributes) => {
                        writer.write_u32(NFS3_OK);
                        writer.write_wcc(None, Some((entry_id, &attributes)));
                        writer.write_u64(shared.write_verifier);
                    }
                    Err(status) => {
                        writer.write_u32(status);
                        writer.write_wcc(None, None);
                    }
                },
                Err(error) => {
                    writer.write_u32(session_folder_error_status(&error));
                    writer.write_wcc(None, None);
                }
            }
            Some(writer.into_bytes())
        }
        _ => None,
    }
}

fn write_create_result(
    folder: &SessionFolder,
    parent_entry_id: u64,
    create_result: Result<crate::session_folder::FoundEntry, SessionFolderError>,
    writer: &mut XdrWriter,
) {
    let before_attributes = read_attributes(folder, parent_entry_id).ok();
    match create_result {
        Ok(found) => {
            let after_attributes = read_attributes(folder, parent_entry_id).ok();
            writer.write_u32(NFS3_OK);
            writer.write_post_op_fh(Some(found.entry_id));
            writer.write_post_op_attr(found.entry_id, Some(&found.attributes));
            writer.write_wcc(
                before_attributes
                    .as_ref()
                    .map(|attributes| (parent_entry_id, attributes)),
                after_attributes
                    .as_ref()
                    .map(|attributes| (parent_entry_id, attributes)),
            );
        }
        Err(error) => {
            writer.write_u32(session_folder_error_status(&error));
            writer.write_wcc(
                before_attributes
                    .as_ref()
                    .map(|attributes| (parent_entry_id, attributes)),
                None,
            );
        }
    }
}

fn attributes_for_wcc(folder: &SessionFolder, entry_id: u64, writer: &mut XdrWriter) {
    match read_attributes(folder, entry_id) {
        Ok(attributes) => writer.write_wcc(None, Some((entry_id, &attributes))),
        Err(_) => writer.write_wcc(None, None),
    }
}

fn read_attributes(folder: &SessionFolder, entry_id: u64) -> Result<FileServiceAttributes, u32> {
    folder
        .read_entry_attributes(entry_id)
        .map_err(|error| session_folder_error_status(&error))
}

fn lookup_child(
    folder: &SessionFolder,
    parent_entry_id: u64,
    entry_name: &str,
) -> Result<crate::session_folder::FoundEntry, u32> {
    if entry_name.is_empty() || entry_name.contains('/') || entry_name.contains('\0') {
        return Err(NFS3ERR_INVAL);
    }
    if entry_name.len() > 255 {
        return Err(NFS3ERR_NAMETOOLONG);
    }
    if entry_name == "." {
        let attributes = read_attributes(folder, parent_entry_id)?;
        return Ok(crate::session_folder::FoundEntry {
            entry_id: parent_entry_id,
            attributes,
        });
    }
    if entry_name == ".." {
        let parent_id = folder
            .parent_entry_id(parent_entry_id)
            .unwrap_or(ROOT_ENTRY_ID);
        let attributes = read_attributes(folder, parent_id)?;
        return Ok(crate::session_folder::FoundEntry {
            entry_id: parent_id,
            attributes,
        });
    }
    folder
        .lookup_entry(parent_entry_id, entry_name)
        .map_err(|error| session_folder_error_status(&error))
}

fn session_folder_error_status(error: &SessionFolderError) -> u32 {
    match error {
        SessionFolderError::Refused(refusal) => refusal_status(refusal),
        SessionFolderError::StaleEntryId => NFS3ERR_STALE,
        SessionFolderError::NoCertificateFingerprint
        | SessionFolderError::UnknownStateFormat { .. }
        | SessionFolderError::StateFolder(_)
        | SessionFolderError::MalformedAnswer { .. }
        | SessionFolderError::OutboxEntryNotFound
        | SessionFolderError::OutboxEntrySending
        | SessionFolderError::LocalFileNotFound => NFS3ERR_IO,
        SessionFolderError::Unreachable => NFS3ERR_IO,
        SessionFolderError::GrantRefused { .. } => NFS3ERR_ACCES,
        SessionFolderError::NoSpaceOnViewerDisk => NFS3ERR_NOSPC,
    }
}

fn refusal_status(refusal: &FileServiceRefusal) -> u32 {
    match refusal {
        FileServiceRefusal::InvalidName => NFS3ERR_INVAL,
        FileServiceRefusal::NotFound => NFS3ERR_NOENT,
        FileServiceRefusal::NotFolder => NFS3ERR_NOTDIR,
        FileServiceRefusal::NotRegularFile => NFS3ERR_INVAL,
        FileServiceRefusal::NotLink => NFS3ERR_INVAL,
        FileServiceRefusal::Changed => NFS3ERR_STALE,
        FileServiceRefusal::Exists => NFS3ERR_EXIST,
        FileServiceRefusal::NotEmpty => NFS3ERR_NOTEMPTY,
        FileServiceRefusal::CrossDevice => NFS3ERR_XDEV,
        FileServiceRefusal::RenameUnsupportedByFileSystem => NFS3ERR_NOTSUPP,
        FileServiceRefusal::NotWritable { reason } => match reason {
            koshi_ipc::file_service::NotWritableReason::NoWriteAccess => NFS3ERR_ACCES,
            koshi_ipc::file_service::NotWritableReason::ReadOnlyFileSystem => NFS3ERR_ROFS,
            koshi_ipc::file_service::NotWritableReason::NoSpace => NFS3ERR_NOSPC,
            koshi_ipc::file_service::NotWritableReason::HeldOpenByAnotherProgram => NFS3ERR_PERM,
            koshi_ipc::file_service::NotWritableReason::RestorePending => NFS3ERR_PERM,
        },
        FileServiceRefusal::InvalidWrittenRanges => NFS3ERR_INVAL,
        FileServiceRefusal::LinkTargetNotContained => NFS3ERR_INVAL,
        FileServiceRefusal::PermissionDenied => NFS3ERR_PERM,
        FileServiceRefusal::IoError { .. } => NFS3ERR_IO,
    }
}

fn allowed_access_bits(attributes: &FileServiceAttributes) -> u32 {
    let mut allowed = 1 | 4 | 8 | 16;
    if attributes.entry_kind == FileEntryKind::Directory {
        allowed |= 2;
    }
    if attributes.unix_mode & 0o111 != 0 || attributes.entry_kind == FileEntryKind::Directory {
        allowed |= 32;
    }
    allowed
}

fn split_link_names(target_text: &str) -> Vec<String> {
    if target_text.is_empty() {
        return Vec::new();
    }
    target_text
        .split('/')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn folder_space(path: &Path) -> (u64, u64, u64) {
    let path_bytes = match std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(bytes) => bytes,
        Err(_) => return (0, 0, 0),
    };
    let mut statistics = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path_bytes and statistics point to valid values for this call.
    let status = unsafe { libc::statvfs(path_bytes.as_ptr(), statistics.as_mut_ptr()) };
    if status != 0 {
        return (0, 0, 0);
    }
    // SAFETY: statvfs returned success and initialized statistics.
    let statistics = unsafe { statistics.assume_init() };
    let block_size = statistics.f_frsize;
    let total_blocks = statistics.f_blocks as u64;
    let free_blocks = statistics.f_bfree as u64;
    let available_blocks = statistics.f_bavail as u64;
    (
        total_blocks.saturating_mul(block_size),
        free_blocks.saturating_mul(block_size),
        available_blocks.saturating_mul(block_size),
    )
}

#[derive(Debug, Clone, Default)]
struct Sattr3 {
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    atime: Option<(u32, u32)>,
    mtime: Option<(u32, u32)>,
}

impl Sattr3 {
    fn sets_unsupported_attribute(&self) -> bool {
        self.uid.is_some() || self.gid.is_some()
    }
}

fn padded_length(byte_count: usize) -> usize {
    (byte_count + 3) & !3
}

struct XdrReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> XdrReader<'a> {
    fn new(bytes: &'a [u8]) -> XdrReader<'a> {
        XdrReader { bytes, position: 0 }
    }

    fn read_u32(&mut self) -> Result<u32, ()> {
        let slice = self.take(4)?;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, ()> {
        let high = self.read_u32()? as u64;
        let low = self.read_u32()? as u64;
        Ok((high << 32) | low)
    }

    fn read_bool(&mut self) -> Result<bool, ()> {
        Ok(self.read_u32()? != 0)
    }

    fn take(&mut self, byte_count: usize) -> Result<&'a [u8], ()> {
        let end_position = self.position.checked_add(byte_count).ok_or(())?;
        if end_position > self.bytes.len() {
            return Err(());
        }
        let slice = &self.bytes[self.position..end_position];
        self.position = end_position;
        Ok(slice)
    }

    fn skip_padded(&mut self, byte_count: usize) -> Result<(), ()> {
        let padded_byte_count = padded_length(byte_count);
        self.take(padded_byte_count).map(|_| ())
    }

    fn read_opaque(&mut self) -> Result<Vec<u8>, ()> {
        let byte_count = self.read_u32()? as usize;
        let slice = self.take(byte_count)?;
        let padding_byte_count = padded_length(byte_count) - byte_count;
        self.take(padding_byte_count)?;
        Ok(slice.to_vec())
    }

    fn read_string(&mut self) -> Result<String, ()> {
        let bytes = self.read_opaque()?;
        String::from_utf8(bytes).map_err(|_| ())
    }

    fn read_fh(&mut self) -> Result<u64, ()> {
        let handle_bytes = self.read_opaque()?;
        if handle_bytes.len() != FILE_HANDLE_BYTES {
            return Err(());
        }
        let mut value_bytes = [0u8; 8];
        value_bytes.copy_from_slice(&handle_bytes);
        Ok(u64::from_be_bytes(value_bytes))
    }

    fn read_sattr3(&mut self) -> Result<Sattr3, ()> {
        let mut sattr = Sattr3::default();
        if self.read_bool()? {
            sattr.mode = Some(self.read_u32()? & 0o7777);
        }
        if self.read_bool()? {
            sattr.uid = Some(self.read_u32()?);
        }
        if self.read_bool()? {
            sattr.gid = Some(self.read_u32()?);
        }
        if self.read_bool()? {
            sattr.size = Some(self.read_u64()?);
        }
        let atime_how = self.read_u32()?;
        if atime_how == 2 {
            let seconds = self.read_u32()?;
            let nanoseconds = self.read_u32()?;
            sattr.atime = Some((seconds, nanoseconds));
        } else if atime_how != 0 {
            return Err(());
        }
        let mtime_how = self.read_u32()?;
        if mtime_how == 2 {
            let seconds = self.read_u32()?;
            let nanoseconds = self.read_u32()?;
            sattr.mtime = Some((seconds, nanoseconds));
        } else if mtime_how != 0 {
            return Err(());
        }
        Ok(sattr)
    }
}

struct XdrWriter {
    bytes: Vec<u8>,
}

impl XdrWriter {
    fn new() -> XdrWriter {
        XdrWriter { bytes: Vec::new() }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn write_u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn write_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn write_bool(&mut self, value: bool) {
        self.write_u32(u32::from(value));
    }

    fn write_opaque(&mut self, value: &[u8]) {
        self.write_u32(value.len() as u32);
        self.bytes.extend_from_slice(value);
        let padding_byte_count = padded_length(value.len()) - value.len();
        self.bytes
            .extend(std::iter::repeat_n(0u8, padding_byte_count));
    }

    fn write_string(&mut self, value: &str) {
        self.write_opaque(value.as_bytes());
    }

    fn write_fh(&mut self, entry_id: u64) {
        self.write_opaque(&entry_id.to_be_bytes());
    }

    fn write_post_op_fh(&mut self, entry_id: Option<u64>) {
        match entry_id {
            Some(entry_id) => {
                self.write_bool(true);
                self.write_fh(entry_id);
            }
            None => self.write_bool(false),
        }
    }

    fn write_post_op_attr(&mut self, entry_id: u64, attributes: Option<&FileServiceAttributes>) {
        match attributes {
            Some(attributes) => {
                self.write_bool(true);
                self.write_fattr3(entry_id, attributes);
            }
            None => self.write_bool(false),
        }
    }

    fn write_fattr3(&mut self, entry_id: u64, attributes: &FileServiceAttributes) {
        let (file_type, mode_type_bits) = match attributes.entry_kind {
            FileEntryKind::RegularFile => (1u32, 0o100000),
            FileEntryKind::Directory => (2, 0o040000),
            FileEntryKind::SymbolicLink => (5, 0o120000),
            FileEntryKind::Socket => (6, 0o140000),
            FileEntryKind::Fifo => (7, 0o010000),
            FileEntryKind::Device | FileEntryKind::Other => (3, 0o020000),
        };
        // SAFETY: geteuid and getegid have no preconditions.
        let uid = unsafe { libc::geteuid() };
        // SAFETY: getegid has no preconditions.
        let gid = unsafe { libc::getegid() };
        let modified_seconds = attributes.modified_time_unix_ns / 1_000_000_000;
        let modified_nanoseconds = attributes.modified_time_unix_ns % 1_000_000_000;
        self.write_u32(file_type);
        self.write_u32(mode_type_bits | (attributes.unix_mode & 0o7777));
        self.write_u32(1);
        self.write_u32(uid);
        self.write_u32(gid);
        self.write_u64(attributes.file_length_bytes);
        self.write_u64(attributes.file_length_bytes);
        self.write_u32(0);
        self.write_u32(0);
        self.write_u64(0);
        self.write_u64(entry_id);
        self.write_u32(modified_seconds as u32);
        self.write_u32(modified_nanoseconds as u32);
        self.write_u32(modified_seconds as u32);
        self.write_u32(modified_nanoseconds as u32);
        self.write_u32(modified_seconds as u32);
        self.write_u32(modified_nanoseconds as u32);
    }

    fn write_wcc(
        &mut self,
        before: Option<(u64, &FileServiceAttributes)>,
        after: Option<(u64, &FileServiceAttributes)>,
    ) {
        match before {
            Some((entry_id, attributes)) => {
                self.write_bool(true);
                self.write_fattr3(entry_id, attributes);
            }
            None => self.write_bool(false),
        }
        match after {
            Some((entry_id, attributes)) => {
                self.write_bool(true);
                self.write_fattr3(entry_id, attributes);
            }
            None => self.write_bool(false),
        }
    }
}

#[cfg(test)]
mod tests;
