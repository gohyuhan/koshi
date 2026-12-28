//! The macOS NFSv3 file system over one session folder.
//!
//! The router serves NFSv3 on a Unix socket in the runtime directory, which
//! this account alone can open. It mounts the folder with
//! `/sbin/mount_nfs`. The system's NFS client connects to the socket as the
//! system account, and any other peer is disconnected. Each request names the
//! account of the app that made the call, and a request of another account is
//! refused, except a read of attributes by the system account. Each file handle
//! is an entry id of the session folder.
//!
//! One thread repeats each change of the session machine on the mount, and the
//! system raises its change events for those calls. The server answers them
//! from what the folder shows and sends nothing to the session machine.

use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use koshi_ipc::file_service::FileEntryKind;

use crate::session_folder::{
    SessionFolder, SessionMachineChange, SessionMachineChangeKind, ROOT_ENTRY_ID,
};
use crate::session_folder_change_replay::{
    check_call, open_replay_entry, open_replay_folder, remove_replay_entry, to_c_name,
};
use crate::session_folder_mount_table::parse_mounted_session_folder_paths;
use crate::session_folder_nfs_rpc::{
    can_wait_for_send, handle_rpc_record, load_or_create_write_verifier, run_marked_call,
    ReplayMark, SharedServer, MAX_RECORD_BYTE_COUNT, SEND_WAIT_LIMIT,
};

/// The bit of a record mark that names the last part of a record (RFC 5531,
/// section 11).
const LAST_FRAGMENT_BIT: u32 = 0x8000_0000;

/// The requests of one connection that run at the same time.
const NFS_WORKER_COUNT: usize = 8;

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
    /// The saved server addresses at mount time.
    pub server_addresses: koshi_ipc::remote_servers::ServerAddresses,
    /// The saved server name at mount time.
    pub saved_server_name: Option<String>,
}

/// A running NFS server. Dropping it ends its connections and its threads, and
/// removes its socket file.
struct NfsServerHandle {
    accept_thread: Option<JoinHandle<()>>,
    listener: Arc<UnixListener>,
    socket_path: PathBuf,
    /// Dropping it ends the accept thread.
    wake_sender: Option<UnixStream>,
    shared: Arc<SharedServer>,
}

impl Drop for NfsServerHandle {
    fn drop(&mut self) {
        drop(self.wake_sender.take());
        if let Some(accept_thread) = self.accept_thread.take() {
            let _ = accept_thread.join();
        }
        if let Err(remove_error) = fs::remove_file(&self.socket_path) {
            tracing::warn!(%remove_error, "the NFS socket file was not removed");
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
        let descriptor = server.listener.as_raw_fd();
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

/// List the NFS session folder mounts under
/// `session_folders_directory`.
pub fn list_mounted_session_folder_paths(
    session_folders_directory: &Path,
) -> io::Result<Vec<PathBuf>> {
    let mount_output = std::process::Command::new("/sbin/mount").output()?;
    let mount_text = String::from_utf8_lossy(&mount_output.stdout);
    Ok(parse_mounted_session_folder_paths(
        &mount_text,
        session_folders_directory,
    ))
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
///
/// # Errors
/// The text of a folder that is mounted already, of a mount folder, socket or
/// thread that could not be created, and of a mount that the system refused.
pub fn mount_session_folder(
    session_folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    changes: Receiver<SessionMachineChange>,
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
    let _ = session_folder.create_file(ROOT_ENTRY_ID, ".metadata_never_index", 0o644);
    let socket_path = resolve_nfs_socket_path(session_folder.state_folder_path())?;
    let listener = bind_nfs_listener(&socket_path)
        .map_err(|bind_error| format!("the NFS listener could not bind: {bind_error}"))?;
    let server = start_nfs_server(Arc::clone(&session_folder), listener, socket_path.clone())
        .map_err(|server_error| format!("the NFS server could not start: {server_error}"))?;
    let mount_status = std::process::Command::new("/sbin/mount_nfs")
        .arg("-o")
        .arg(format_mount_options(&socket_path))
        .arg(format!("<{}>:/", socket_path.display()))
        .arg(&mount_path)
        .status()
        .map_err(|start_error| format!("mount_nfs could not start: {start_error}"))?;
    if !mount_status.success() {
        return Err(format!("mount_nfs exited with {mount_status}"));
    }
    session_folder.note_mounted(Instant::now());
    start_watch_thread(session_folder, mount_path, server, changes)
}

/// The options of `/sbin/mount_nfs` for the server at `socket_path`.
/// `ticotsord` names a Unix stream socket.
fn format_mount_options(socket_path: &Path) -> String {
    let socket_path = socket_path.display();
    format!(
        "vers=3,proto=ticotsord,port={socket_path},mountport={socket_path},noac,locallocks,soft,\
         intr,noacl,timeo=100,retrans=1,deadtimeout=60"
    )
}

/// Serve a mount that the previous router process made, over the listener
/// descriptor it carried.
///
/// # Errors
/// The text of a descriptor that is no bound Unix listener, and of a thread
/// that could not start.
pub fn mount_session_folder_with_descriptor(
    session_folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    listener_descriptor: OwnedFd,
    changes: Receiver<SessionMachineChange>,
) -> Result<MountedSessionFolder, String> {
    koshi_ipc::forward_stream::set_descriptor_close_on_exec(listener_descriptor.as_raw_fd(), true)
        .map_err(|error| format!("the carried NFS listener descriptor failed: {error}"))?;
    let listener = UnixListener::from(listener_descriptor);
    let socket_path = listener
        .local_addr()
        .map_err(|address_error| {
            format!("the carried NFS listener address failed: {address_error}")
        })?
        .as_pathname()
        .map(Path::to_path_buf)
        .ok_or_else(|| "the carried NFS listener has no socket file".to_string())?;
    if !session_folder.is_mounted() {
        session_folder.note_mounted(Instant::now());
    }
    let server = start_nfs_server(Arc::clone(&session_folder), listener, socket_path)
        .map_err(|server_error| format!("the NFS server could not start: {server_error}"))?;
    start_watch_thread(session_folder, mount_path, server, changes)
}

/// Start the thread that repeats each of `changes` on `mount_path`. A thread
/// that does not start unmounts the folder.
fn start_watch_thread(
    session_folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    server: NfsServerHandle,
    changes: Receiver<SessionMachineChange>,
) -> Result<MountedSessionFolder, String> {
    let watch_folder = Arc::clone(&session_folder);
    let watch_shared = Arc::clone(&server.shared);
    let watch_mount_path = mount_path.clone();
    let watch_thread = match std::thread::Builder::new()
        .name("koshi-session-folder-watch".to_string())
        .spawn(move || {
            run_watch_loop(watch_folder, watch_mount_path, watch_shared, changes);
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

/// Repeat each of `changes` on the mount, in their order, until the sender of
/// the changes is gone. A change whose calls fail raises no event.
fn run_watch_loop(
    folder: Arc<SessionFolder>,
    mount_path: PathBuf,
    shared: Arc<SharedServer>,
    changes: Receiver<SessionMachineChange>,
) {
    while let Ok(change) = changes.recv() {
        if let Err(replay_error) = replay_change(&folder, &mount_path, &shared, &change) {
            tracing::debug!(%replay_error, "a change on the session machine raised no change event");
        }
    }
}

/// Repeat `change` on the mount:
///
/// - New bytes: set the file to the length it has, or as for new attributes
///   when the file does not open for writing.
/// - New attributes, or a new entry: set the entry to the mode it has. A new
///   regular file is as for new bytes.
/// - A removed entry: delete it.
fn replay_change(
    folder: &SessionFolder,
    mount_path: &Path,
    shared: &SharedServer,
    change: &SessionMachineChange,
) -> io::Result<()> {
    let folder_descriptor = open_replay_folder(mount_path, &change.folder_path_names)?;
    let entry_name = &change.entry_name;
    match &change.change_kind {
        SessionMachineChangeKind::ContentChanged
        | SessionMachineChangeKind::Created {
            entry_kind: FileEntryKind::RegularFile,
        } => set_present_length(shared, &folder_descriptor, entry_name)
            .or_else(|_| set_present_mode(shared, &folder_descriptor, entry_name)),
        SessionMachineChangeKind::Created { .. } | SessionMachineChangeKind::AttributesChanged => {
            set_present_mode(shared, &folder_descriptor, entry_name)
        }
        SessionMachineChangeKind::Removed { last_attributes } => {
            let parent_entry_id = read_entry_status(&folder_descriptor, ".")?.st_ino;
            let entry_id = *folder
                .assign_listed_entry_ids(parent_entry_id, std::slice::from_ref(entry_name))
                .map_err(io::Error::other)?
                .first()
                .ok_or_else(|| io::Error::other("the removed entry got no id"))?;
            let mark = ReplayMark::Delete {
                parent_entry_id,
                entry_name: entry_name.clone(),
                entry_id,
                last_attributes: last_attributes.clone(),
            };
            let is_folder = last_attributes.entry_kind == FileEntryKind::Directory;
            run_marked_call(shared, mark, || {
                remove_replay_entry(&folder_descriptor, entry_name, is_folder)
            })
        }
    }
}

/// Set the file `entry_name` to the length it has.
fn set_present_length(
    shared: &SharedServer,
    folder_descriptor: &OwnedFd,
    entry_name: &str,
) -> io::Result<()> {
    let changed_file = open_replay_entry(folder_descriptor, entry_name, libc::O_WRONLY)?;
    let metadata = changed_file.metadata()?;
    let mark = ReplayMark::SetattrSize {
        entry_id: metadata.ino(),
        size: metadata.len(),
    };
    run_marked_call(shared, mark, || changed_file.set_len(metadata.len()))
}

/// Set the entry `entry_name` to the mode it has. A link is not followed.
fn set_present_mode(
    shared: &SharedServer,
    folder_descriptor: &OwnedFd,
    entry_name: &str,
) -> io::Result<()> {
    let entry_status = read_entry_status(folder_descriptor, entry_name)?;
    let mode = entry_status.st_mode & 0o7777;
    let entry_name = to_c_name(entry_name)?;
    let mark = ReplayMark::SetattrMode {
        entry_id: entry_status.st_ino,
        mode: u32::from(mode),
    };
    run_marked_call(shared, mark, || {
        // SAFETY: the descriptor is open and the name is NUL-terminated.
        check_call(unsafe {
            libc::fchmodat(
                folder_descriptor.as_raw_fd(),
                entry_name.as_ptr(),
                mode,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
    })
}

/// The status of the entry `entry_name`. A link is not followed.
fn read_entry_status(folder_descriptor: &OwnedFd, entry_name: &str) -> io::Result<libc::stat> {
    let entry_name = to_c_name(entry_name)?;
    // SAFETY: libc::stat is valid when every field is zero.
    let mut entry_status: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open, the name is NUL-terminated, and
    // `entry_status` is writable for the call.
    check_call(unsafe {
        libc::fstatat(
            folder_descriptor.as_raw_fd(),
            entry_name.as_ptr(),
            &mut entry_status,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    Ok(entry_status)
}

/// The socket path of the folder whose state is at `state_folder_path`:
/// `folder-<name of the state folder>.sock` in the runtime directory, such as
/// `/tmp/koshi-501/folder-0123456789abcdef.sock`.
///
/// # Errors
/// The text of a runtime directory that is not this account's alone, and of a
/// path with a comma or a `>`, which `/sbin/mount_nfs` does not take.
fn resolve_nfs_socket_path(state_folder_path: &Path) -> Result<PathBuf, String> {
    let runtime_directory = koshi_paths::resolve_runtime_directory()
        .ok_or_else(|| "this machine has no runtime directory".to_string())?;
    koshi_paths::ensure_private_directory(&runtime_directory).map_err(|directory_error| {
        format!(
            "the runtime directory {} is not private: {directory_error}",
            runtime_directory.display()
        )
    })?;
    build_nfs_socket_path(&runtime_directory, state_folder_path)
}

fn build_nfs_socket_path(
    runtime_directory: &Path,
    state_folder_path: &Path,
) -> Result<PathBuf, String> {
    let state_folder_name = state_folder_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let socket_path = runtime_directory.join(format!("folder-{state_folder_name}.sock"));
    let is_taken_by_mount_tool = socket_path
        .to_str()
        .is_some_and(|socket_path_text| !socket_path_text.contains([',', '>']));
    if !is_taken_by_mount_tool {
        return Err(format!(
            "the macOS mount command does not take the runtime directory {}: its path holds a \
             comma, a \">\" or a byte that is not UTF-8",
            runtime_directory.display()
        ));
    }
    Ok(socket_path)
}

/// Bind `socket_path` in place of a socket file that a killed router left.
fn bind_nfs_listener(socket_path: &Path) -> io::Result<UnixListener> {
    match fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => {}
        Err(remove_error) => return Err(remove_error),
    }
    UnixListener::bind(socket_path)
}

fn start_nfs_server(
    folder: Arc<SessionFolder>,
    listener: UnixListener,
    socket_path: PathBuf,
) -> io::Result<NfsServerHandle> {
    let write_verifier = load_or_create_write_verifier(folder.state_folder_path());
    let shared = Arc::new(SharedServer::new(folder, write_verifier));
    let listener = Arc::new(listener);
    let (wake_sender, wake_receiver) = UnixStream::pair()?;
    let accept_listener = Arc::clone(&listener);
    let accept_shared = Arc::clone(&shared);
    let accept_thread = std::thread::Builder::new()
        .name("koshi-session-folder-nfs".to_string())
        .spawn(move || run_accept_loop(&accept_listener, &wake_receiver, &accept_shared))?;
    Ok(NfsServerHandle {
        accept_thread: Some(accept_thread),
        listener,
        socket_path,
        wake_sender: Some(wake_sender),
        shared,
    })
}

/// Serve each connection of the system's NFS client that `listener` takes,
/// until the other end of `wake_receiver` closes. Then end the connections.
fn run_accept_loop(
    listener: &UnixListener,
    wake_receiver: &UnixStream,
    shared: &Arc<SharedServer>,
) {
    let mut open_connections: Vec<Weak<NfsConnection>> = Vec::new();
    loop {
        let mut poll_descriptors =
            [listener.as_raw_fd(), wake_receiver.as_raw_fd()].map(|polled_descriptor| {
                libc::pollfd {
                    fd: polled_descriptor,
                    events: libc::POLLIN,
                    revents: 0,
                }
            });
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
        match listener.accept() {
            Ok((stream, _peer_address)) => {
                if !koshi_host::socket_table::is_unix_peer_owned_by_system_account(&stream) {
                    continue;
                }
                open_connections.retain(|open_connection| open_connection.strong_count() > 0);
                let connection = Arc::new(NfsConnection::new(stream));
                open_connections.push(Arc::downgrade(&connection));
                if let Err(spawn_error) = start_connection_workers(&connection, shared) {
                    tracing::warn!(%spawn_error, "an NFS connection could not be served");
                    connection.close();
                }
            }
            Err(accept_error) if accept_error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    for open_connection in open_connections {
        if let Some(connection) = open_connection.upgrade() {
            connection.close();
        }
    }
}

/// One connection of the system's NFS client.
struct NfsConnection {
    stream: UnixStream,
    /// Held while one request record is read.
    read_lock: Mutex<()>,
    /// Held while one reply record is written.
    write_lock: Mutex<()>,
}

impl NfsConnection {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            read_lock: Mutex::new(()),
            write_lock: Mutex::new(()),
        }
    }

    /// End every read and write of the connection.
    fn close(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Read the next request record. `None` when the connection ended, and for
    /// a record that comes in parts or is longer than
    /// [`MAX_RECORD_BYTE_COUNT`].
    fn read_record(&self) -> Option<Vec<u8>> {
        let _read_guard = self
            .read_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut length_bytes = [0u8; 4];
        (&self.stream).read_exact(&mut length_bytes).ok()?;
        let record_mark = u32::from_be_bytes(length_bytes);
        let is_last_fragment = record_mark & LAST_FRAGMENT_BIT != 0;
        let record_byte_count = (record_mark & !LAST_FRAGMENT_BIT) as usize;
        if !is_last_fragment || record_byte_count > MAX_RECORD_BYTE_COUNT {
            return None;
        }
        let mut record_bytes = vec![0u8; record_byte_count];
        (&self.stream).read_exact(&mut record_bytes).ok()?;
        Some(record_bytes)
    }

    fn write_record(&self, record_bytes: &[u8]) -> io::Result<()> {
        let record_byte_count = u32::try_from(record_bytes.len()).map_err(io::Error::other)?;
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (&self.stream).write_all(&(record_byte_count | LAST_FRAGMENT_BIT).to_be_bytes())?;
        (&self.stream).write_all(record_bytes)
    }
}

/// Start [`NFS_WORKER_COUNT`] threads that answer the requests of
/// `connection`. While the folder has an unsent edit, a request that can wait for
/// the send of an edit runs as [`ChangeThreads::run`] states. A reply can pass
/// the reply of an earlier request.
///
/// [`ChangeThreads::run`]: crate::session_folder_change_threads::ChangeThreads::run
fn start_connection_workers(
    connection: &Arc<NfsConnection>,
    shared: &Arc<SharedServer>,
) -> io::Result<()> {
    for _ in 0..NFS_WORKER_COUNT {
        let worker_connection = Arc::clone(connection);
        let worker_shared = Arc::clone(shared);
        std::thread::Builder::new()
            .name("koshi-session-folder-nfs-client".to_string())
            .spawn(move || {
                while let Some(request_bytes) = worker_connection.read_record() {
                    if can_wait_for_send(&request_bytes) && worker_shared.folder.has_unsent_edit() {
                        let change_connection = Arc::clone(&worker_connection);
                        let change_shared = Arc::clone(&worker_shared);
                        worker_shared.change_threads.run(
                            Some(SEND_WAIT_LIMIT),
                            move |send_wait_limit| {
                                answer_request(
                                    &change_connection,
                                    &change_shared,
                                    &request_bytes,
                                    send_wait_limit,
                                );
                            },
                        );
                    } else {
                        answer_request(
                            &worker_connection,
                            &worker_shared,
                            &request_bytes,
                            Some(SEND_WAIT_LIMIT),
                        );
                    }
                }
                worker_connection.close();
            })?;
    }
    Ok(())
}

/// Answer the request `request_bytes` of `connection`, which waits for the send
/// of an edit for `send_wait_limit` at most. A reply that cannot be written
/// closes the connection.
fn answer_request(
    connection: &NfsConnection,
    shared: &SharedServer,
    request_bytes: &[u8],
    send_wait_limit: Option<Duration>,
) {
    let Some(response_bytes) = handle_rpc_record(request_bytes, shared, send_wait_limit) else {
        return;
    };
    if connection.write_record(&response_bytes).is_err() {
        connection.close();
    }
}

#[cfg(test)]
mod tests;
