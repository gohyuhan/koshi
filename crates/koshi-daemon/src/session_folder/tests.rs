//! Tests for opening a session folder: the fingerprint refusal,
//! the format gate, private modes, the torn-fetch store decision,
//! and the drive-machine root listing builder.

use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::SystemTime;

use koshi_ipc::file_service::{
    read_file_service_record, write_file_service_record, EntryChangeKind, FileServiceAnswer,
    FileServiceAttributes, FileServiceCall, FileServiceStreamKind,
};
use koshi_ipc::forward_stream::{
    CallStreamHandler, ForwardStreamEngine, ForwardStreamRole, StreamSocket,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{
    resolve_server_store_path, PendingInvite, PendingJoin, SavedServer, ServerAddresses,
    ServerStore,
};
use koshi_ipc::remote_wire::{
    RemoteClientFrame, RemoteServerFrame, CONNECTION_LIMIT_MESSAGE, CONNECTION_NOT_SERVED_MESSAGE,
    REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
};
use koshi_ipc::router::ROUTER_RESTARTING_MESSAGE;
use koshi_ipc::tls::{
    build_remote_crypto_provider, compute_certificate_fingerprint, run_tls_handshake,
    split_tls_stream,
};
use koshi_link::file_service_client::FileRangeAnswer;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

use koshi_ipc::file_service::WrittenRange;

use super::*;
use crate::session_folder_change_threads::{ChangeThreads, MAX_CHANGE_THREAD_COUNT};

const TEST_FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn make_saved_server(certificate_fingerprint: Option<String>) -> SavedServer {
    SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:4242".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint,
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        pending_join: None,
    }
}

fn server_state_folder_path(state_directory: &Path) -> PathBuf {
    let server_key = koshi_ipc::session_folder::compute_fnv1a_64_hex(TEST_FINGERPRINT.as_bytes());
    state_directory.join("session-folders").join(server_key)
}

fn sorted_entry_names(folder_path: &Path) -> Vec<String> {
    let mut entry_names: Vec<String> = std::fs::read_dir(folder_path)
        .expect("the folder reads")
        .map(|folder_entry| {
            folder_entry
                .expect("the folder entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entry_names.sort();
    entry_names
}

/// The folder that the fake desk answers for an entry whose folder has no
/// attributes of its own: no watch covers it.
fn build_unwatched_folder() -> FolderWatchState {
    FolderWatchState {
        folder_attributes: FileServiceAttributes {
            entry_kind: FileEntryKind::Directory,
            file_length_bytes: 0,
            file_version: "folder-version-1".to_string(),
            unix_mode: 0o755,
            modified_time_unix_ns: 1,
            entry_identity_key: String::new(),
        },
        change_watch_number: None,
    }
}

/// The attributes of a regular file of mode `0o644`.
fn make_file_attributes(
    file_version: &str,
    file_length_bytes: u64,
    entry_identity_key: &str,
) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes,
        file_version: file_version.to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: entry_identity_key.to_string(),
    }
}

/// How the fake desk loses the answer of one rename or delete.
#[derive(Clone, Copy, PartialEq)]
enum LostAnswer {
    /// The change takes place. Its stream ends with no answer.
    StreamEnds,
    /// The change takes place. The connection ends.
    LinkEnds,
    /// The connection ends, and the change does not take place.
    LinkEndsBeforeChange,
    /// The connection ends. The rename takes place just before the second read
    /// of its new path after that.
    LinkEndsAndRenameRunsLate,
}

/// A rename that runs at the last of `remaining_read_count` reads of its new
/// path.
struct LateRename {
    from_path_names: Vec<String>,
    to_path_names: Vec<String>,
    remaining_read_count: usize,
}

/// The changes that the fake desk was asked for.
#[derive(Default)]
struct FakeDeskChanges {
    /// While it is `true`, no change gets its answer.
    has_held_changes: AtomicBool,
    /// Whether a rename takes place before it is held.
    is_rename_applied_first: AtomicBool,
    started_change_count: AtomicUsize,
    /// How the next rename or delete loses its answer.
    lost_answer: Mutex<Option<LostAnswer>>,
    late_rename: Mutex<Option<LateRename>>,
    renamed_paths: Mutex<Vec<(Vec<String>, Vec<String>)>>,
    deleted_paths: Mutex<Vec<Vec<String>>>,
    /// How many bytes of each range come from the file. The rest are zero bytes,
    /// and the file has another version after them. `None` while each range is
    /// whole.
    short_range_byte_count: Mutex<Option<u64>>,
}

impl FakeDeskChanges {
    /// Count one change, and wait while the changes are held.
    fn hold_change(&self) {
        self.started_change_count.fetch_add(1, Ordering::SeqCst);
        while self.has_held_changes.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Move the entry in `path_attributes` at `version-2`, and note the rename.
    fn apply_rename(
        &self,
        path_attributes: &Mutex<HashMap<Vec<String>, Option<FileServiceAttributes>>>,
        from_path_names: &[String],
        to_path_names: &[String],
    ) {
        lock(&self.renamed_paths).push((from_path_names.to_vec(), to_path_names.to_vec()));
        let mut path_attributes = lock(path_attributes);
        if let Some(Some(mut moved_attributes)) = path_attributes.remove(from_path_names) {
            moved_attributes.file_version = "version-2".to_string();
            path_attributes.insert(from_path_names.to_vec(), None);
            path_attributes.insert(to_path_names.to_vec(), Some(moved_attributes));
        }
    }

    /// Count one read of `path_names` for the late rename, and run it at its
    /// last one.
    fn run_late_rename(
        &self,
        path_attributes: &Mutex<HashMap<Vec<String>, Option<FileServiceAttributes>>>,
        path_names: &[String],
    ) {
        let mut late_rename = lock(&self.late_rename);
        let Some(waiting_rename) = late_rename.as_mut() else {
            return;
        };
        if waiting_rename.to_path_names != path_names {
            return;
        }
        waiting_rename.remaining_read_count -= 1;
        if waiting_rename.remaining_read_count == 0 {
            self.apply_rename(
                path_attributes,
                &waiting_rename.from_path_names,
                &waiting_rename.to_path_names,
            );
            *late_rename = None;
        }
    }
}

/// Lets the held changes of a fake desk go when it drops.
struct HeldChanges<'a>(&'a FakeDeskChanges);

impl Drop for HeldChanges<'_> {
    fn drop(&mut self) {
        self.0.has_held_changes.store(false, Ordering::SeqCst);
    }
}

/// One fake desk TLS file service listener for tests.
struct FakeDeskServer {
    address: String,
    certificate_fingerprint: String,
    range_read_count: Arc<AtomicUsize>,
    file_changes: Arc<FakeDeskChanges>,
    should_stop: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FakeDeskServer {
    fn drop(&mut self) {
        self.should_stop.store(true, Ordering::SeqCst);
        if let Some(accept_thread) = self.accept_thread.take() {
            let _ = accept_thread.join();
        }
    }
}

fn serve_fake_desk_connection(
    mut socket: TcpStream,
    server_config: Arc<ServerConfig>,
    range_read_count: Arc<AtomicUsize>,
    range_version: Arc<Mutex<String>>,
    path_attributes: Arc<Mutex<HashMap<Vec<String>, Option<FileServiceAttributes>>>>,
    first_refusal_message: Arc<Mutex<Option<String>>>,
    file_changes: Arc<FakeDeskChanges>,
) {
    let link_socket = Arc::new(socket.try_clone().expect("the link socket clones"));
    let server_connection =
        ServerConnection::new(server_config).expect("the fake desk server connection makes");
    let mut tls_connection = rustls::Connection::Server(server_connection);
    if run_tls_handshake(
        &mut tls_connection,
        &mut socket,
        Instant::now() + Duration::from_secs(5),
    )
    .is_err()
    {
        return;
    }
    let Ok((reader, writer)) = split_tls_stream(tls_connection, socket) else {
        return;
    };
    let (mut frame_reader, mut frame_writer) =
        koshi_ipc::transport::build_frame_halves(Box::new(reader), Box::new(writer));
    let Ok(opening_frame) = frame_reader.recv::<RemoteClientFrame>() else {
        return;
    };
    if !matches!(opening_frame, RemoteClientFrame::FileServiceHello { .. }) {
        return;
    }
    if let Some(message) = lock(&first_refusal_message).take() {
        let _ = frame_writer.send(&RemoteServerFrame::Refused {
            message,
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        });
        return;
    }
    if frame_writer
        .send(&RemoteServerFrame::FileServiceAdmitted {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        })
        .is_err()
    {
        return;
    }
    let call_stream_handler: CallStreamHandler = Arc::new(
        move |mut stream_socket: StreamSocket, stream_kind| match stream_kind {
            FileServiceStreamKind::Call => {
                let call_range_read_count = Arc::clone(&range_read_count);
                let call_range_version = Arc::clone(&range_version);
                let call_path_attributes = Arc::clone(&path_attributes);
                let call_file_changes = Arc::clone(&file_changes);
                let call_link_socket = Arc::clone(&link_socket);
                std::thread::spawn(move || {
                    let Ok(call) = read_file_service_record::<FileServiceCall>(&mut stream_socket)
                    else {
                        return;
                    };
                    match call {
                        FileServiceCall::ListRoots => {
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::Roots {
                                    root_path_name_lists: vec![Vec::new()],
                                },
                            );
                        }
                        FileServiceCall::Rename {
                            from_path_names,
                            to_path_names,
                            ..
                        } => {
                            let is_applied_first = call_file_changes
                                .is_rename_applied_first
                                .load(Ordering::SeqCst);
                            let apply_rename = || {
                                call_file_changes.apply_rename(
                                    &call_path_attributes,
                                    &from_path_names,
                                    &to_path_names,
                                );
                            };
                            if is_applied_first {
                                apply_rename();
                            }
                            call_file_changes.hold_change();
                            let lost_answer = lock(&call_file_changes.lost_answer).take();
                            match lost_answer {
                                Some(LostAnswer::LinkEndsBeforeChange) => {}
                                Some(LostAnswer::LinkEndsAndRenameRunsLate) => {
                                    *lock(&call_file_changes.late_rename) = Some(LateRename {
                                        from_path_names,
                                        to_path_names,
                                        remaining_read_count: 2,
                                    });
                                    let _ = call_link_socket.shutdown(std::net::Shutdown::Both);
                                    return;
                                }
                                _ if is_applied_first => {}
                                _ => apply_rename(),
                            }
                            if let Some(lost_answer) = lost_answer {
                                if lost_answer != LostAnswer::StreamEnds {
                                    let _ = call_link_socket.shutdown(std::net::Shutdown::Both);
                                }
                                return;
                            }
                            let entry_name = to_path_names.last().cloned().unwrap_or_default();
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::Attributes {
                                    entry_name,
                                    attributes: FileServiceAttributes {
                                        entry_kind: FileEntryKind::RegularFile,
                                        file_length_bytes: 4,
                                        file_version: "version-2".to_string(),
                                        unix_mode: 0o644,
                                        modified_time_unix_ns: 1,
                                        entry_identity_key: String::new(),
                                    },
                                    parent_folder: None,
                                },
                            );
                        }
                        FileServiceCall::ReadAttributes { path_names } => {
                            call_file_changes.run_late_rename(&call_path_attributes, &path_names);
                            let folder_path_names =
                                &path_names[..path_names.len().saturating_sub(1)];
                            let mut parent_folder = build_unwatched_folder();
                            let overridden_attributes = {
                                let attributes = call_path_attributes
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner());
                                if let Some(Some(folder_attributes)) =
                                    attributes.get(folder_path_names)
                                {
                                    parent_folder.folder_attributes = folder_attributes.clone();
                                }
                                if attributes.is_empty() {
                                    None
                                } else {
                                    Some(attributes.get(&path_names).cloned().unwrap_or(None))
                                }
                            };
                            if let Some(overridden_attributes) = overridden_attributes {
                                match overridden_attributes {
                                    Some(attributes) => {
                                        let entry_name =
                                            path_names.last().cloned().unwrap_or_default();
                                        let _ = write_file_service_record(
                                            &mut stream_socket,
                                            &FileServiceAnswer::Attributes {
                                                entry_name,
                                                attributes,
                                                parent_folder: Some(Box::new(parent_folder)),
                                            },
                                        );
                                    }
                                    None => {
                                        let _ = write_file_service_record(
                                            &mut stream_socket,
                                            &FileServiceAnswer::Refused {
                                                refusal: FileServiceRefusal::NotFound,
                                            },
                                        );
                                    }
                                }
                            } else {
                                let (entry_name, entry_kind, file_length_bytes, unix_mode) =
                                    match path_names.last() {
                                        None => (String::new(), FileEntryKind::Directory, 0, 0o755),
                                        Some(entry_name) => (
                                            entry_name.clone(),
                                            FileEntryKind::RegularFile,
                                            4,
                                            0o644,
                                        ),
                                    };
                                let _ = write_file_service_record(
                                    &mut stream_socket,
                                    &FileServiceAnswer::Attributes {
                                        entry_name,
                                        attributes: FileServiceAttributes {
                                            entry_kind,
                                            file_length_bytes,
                                            file_version: "version-1".to_string(),
                                            unix_mode,
                                            modified_time_unix_ns: 1,
                                            entry_identity_key: String::new(),
                                        },
                                        parent_folder: Some(Box::new(parent_folder)),
                                    },
                                );
                            }
                        }
                        FileServiceCall::ReadRange { byte_count, .. } => {
                            call_range_read_count.fetch_add(1, Ordering::SeqCst);
                            let version = call_range_version
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner())
                                .clone();
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::RangeHead {
                                    file_version: version.clone(),
                                    byte_count,
                                },
                            );
                            let short_range_byte_count =
                                *lock(&call_file_changes.short_range_byte_count);
                            let file_byte_count = short_range_byte_count.unwrap_or(byte_count);
                            let mut block_bytes = vec![b'b'; file_byte_count as usize];
                            block_bytes.resize(byte_count as usize, 0);
                            let _ = std::io::Write::write_all(&mut stream_socket, &block_bytes);
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::RangeTrailer {
                                    file_version: match short_range_byte_count {
                                        Some(_) => "shorter-version".to_string(),
                                        None => version,
                                    },
                                    file_byte_count,
                                },
                            );
                        }
                        FileServiceCall::CreateFile { path_names, .. } => {
                            call_file_changes.hold_change();
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::Attributes {
                                    entry_name: path_names.last().cloned().unwrap_or_default(),
                                    attributes: make_file_attributes("version-2", 0, ""),
                                    parent_folder: None,
                                },
                            );
                        }
                        FileServiceCall::Delete { path_names, .. } => {
                            call_file_changes.hold_change();
                            if let Some(attributes) =
                                lock(&call_path_attributes).get_mut(&path_names)
                            {
                                *attributes = None;
                            }
                            lock(&call_file_changes.deleted_paths).push(path_names);
                            if let Some(lost_answer) = lock(&call_file_changes.lost_answer).take() {
                                if lost_answer != LostAnswer::StreamEnds {
                                    let _ = call_link_socket.shutdown(std::net::Shutdown::Both);
                                }
                                return;
                            }
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::Deleted,
                            );
                        }
                        FileServiceCall::SetUnixMode { unix_mode, .. } => {
                            call_file_changes.hold_change();
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::UnixModeSet {
                                    attributes: FileServiceAttributes {
                                        unix_mode,
                                        ..make_file_attributes("version-2", 4, "")
                                    },
                                    replaced_version: Some("version-1".to_string()),
                                },
                            );
                        }
                        _ => {
                            let _ = write_file_service_record(
                                &mut stream_socket,
                                &FileServiceAnswer::Refused {
                                    refusal: FileServiceRefusal::InvalidWrittenRanges,
                                },
                            );
                        }
                    }
                    let _ = stream_socket.shutdown_write();
                    let mut drain_bytes = [0u8; 64];
                    loop {
                        match std::io::Read::read(&mut stream_socket, &mut drain_bytes) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                });
                true
            }
            FileServiceStreamKind::Watch => {
                std::thread::spawn(move || {
                    let mut stream_socket = stream_socket;
                    let mut drain_bytes = [0u8; 64];
                    loop {
                        match std::io::Read::read(&mut stream_socket, &mut drain_bytes) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                });
                true
            }
        },
    );
    let Ok(engine) = ForwardStreamEngine::try_new_file_service(
        ForwardStreamRole::Router,
        Some(call_stream_handler),
    ) else {
        return;
    };
    let Some(link_generation) = engine.claim_link_generation() else {
        return;
    };
    if engine
        .attach_link(link_generation, frame_reader, frame_writer)
        .is_none()
    {
        return;
    }
    engine.wait_for_link_drop(link_generation);
}

fn spawn_fake_desk(range_version: &str) -> FakeDeskServer {
    spawn_fake_desk_with_path_attributes(range_version, HashMap::new())
}

fn spawn_fake_desk_with_path_attributes(
    range_version: &str,
    path_attributes: HashMap<Vec<String>, Option<FileServiceAttributes>>,
) -> FakeDeskServer {
    spawn_fake_desk_with_first_refusal(range_version, path_attributes, None)
}

/// A fake desk that refuses its first file service connection with
/// `first_refusal_message`, and admits every later one. `None` admits every one.
fn spawn_fake_desk_with_first_refusal(
    range_version: &str,
    path_attributes: HashMap<Vec<String>, Option<FileServiceAttributes>>,
    first_refusal_message: Option<&str>,
) -> FakeDeskServer {
    let first_refusal_message = Arc::new(Mutex::new(first_refusal_message.map(str::to_string)));
    let generated_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("the fake desk certificate generates");
    let certificate_der_bytes = generated_certificate.cert.der().to_vec();
    let certificate_fingerprint = compute_certificate_fingerprint(&certificate_der_bytes);
    let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        generated_certificate.signing_key.serialize_der(),
    ));
    let server_config = ServerConfig::builder_with_provider(build_remote_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the fake desk TLS 1.3 config builds")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate_der_bytes)],
            private_key,
        )
        .expect("the fake desk certificate config builds");
    let server_config = Arc::new(server_config);
    let listener = TcpListener::bind("127.0.0.1:0").expect("the fake desk binds");
    let address = listener
        .local_addr()
        .expect("the fake desk address reads")
        .to_string();
    listener
        .set_nonblocking(true)
        .expect("the fake desk listener turns nonblocking");
    let should_stop = Arc::new(AtomicBool::new(false));
    let range_read_count = Arc::new(AtomicUsize::new(0));
    let range_version = Arc::new(Mutex::new(range_version.to_string()));
    let path_attributes = Arc::new(Mutex::new(path_attributes));
    let file_changes = Arc::new(FakeDeskChanges::default());
    let thread_file_changes = Arc::clone(&file_changes);
    let should_thread_stop = Arc::clone(&should_stop);
    let thread_range_read_count = Arc::clone(&range_read_count);
    let accept_thread = std::thread::spawn(move || {
        while !should_thread_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((socket, _)) => {
                    let _ = socket.set_nonblocking(false);
                    let connection_server_config = Arc::clone(&server_config);
                    let connection_range_read_count = Arc::clone(&thread_range_read_count);
                    let connection_range_version = Arc::clone(&range_version);
                    let connection_path_attributes = Arc::clone(&path_attributes);
                    let connection_first_refusal_message = Arc::clone(&first_refusal_message);
                    let connection_file_changes = Arc::clone(&thread_file_changes);
                    std::thread::spawn(move || {
                        serve_fake_desk_connection(
                            socket,
                            connection_server_config,
                            connection_range_read_count,
                            connection_range_version,
                            connection_path_attributes,
                            connection_first_refusal_message,
                            connection_file_changes,
                        );
                    });
                }
                Err(accept_error) if accept_error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
    });
    FakeDeskServer {
        address,
        certificate_fingerprint,
        range_read_count,
        file_changes,
        should_stop,
        accept_thread: Some(accept_thread),
    }
}

fn make_fake_desk_saved_server(fake_desk: &FakeDeskServer) -> SavedServer {
    SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address(fake_desk.address.clone()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some(fake_desk.certificate_fingerprint.clone()),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        pending_join: None,
    }
}

/// The folder of a listing answer that watch 1 covers.
fn make_watched_folder() -> FolderWatchState {
    FolderWatchState {
        folder_attributes: synthetic_drive_root_attributes(),
        change_watch_number: Some(1),
    }
}

fn store_kept_file_attributes(
    folder: &SessionFolder,
    entry_name: &str,
    file_length_bytes: u64,
    file_version: &str,
) {
    let mut kept = lock(&folder.shared.kept_entries);
    kept.set_current_connection_generation(1);
    let started = kept.read_stamp();
    kept.store_listing_answer(
        &[ListedFolder {
            folder_path_names: Vec::new(),
            entries: vec![FileServiceEntry {
                entry_name: entry_name.to_string(),
                attributes: FileServiceAttributes {
                    entry_kind: FileEntryKind::RegularFile,
                    file_length_bytes,
                    file_version: file_version.to_string(),
                    unix_mode: 0o644,
                    modified_time_unix_ns: 1,
                    entry_identity_key: String::new(),
                },
            }],
            folder: make_watched_folder(),
            unrepresentable_entry_names: Vec::new(),
        }],
        1,
        started,
    );
}

/// A change that watch 1 reports for `entry_name` in `folder_path_names`.
fn make_change_record(folder_path_names: &[&str], entry_name: &str) -> FileServiceWatchRecord {
    FileServiceWatchRecord::EntryChanged {
        watch_number: 1,
        folder_path_names: folder_path_names
            .iter()
            .map(|folder_name| folder_name.to_string())
            .collect(),
        entry_name: entry_name.to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: Some(make_file_attributes("v2", 5, "")),
        folder_attributes: None,
    }
}

#[test]
fn a_reported_change_reaches_the_apps_only_from_a_folder_that_the_viewer_asked_for() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "known")
        .expect("the id assigns");
    {
        let mut kept_entries = lock(&folder.shared.kept_entries);
        kept_entries.set_current_connection_generation(1);
        let started = kept_entries.read_stamp();
        // The viewer keeps the listing, and its system has no id for the folder.
        kept_entries.store_listing_answer(
            &[ListedFolder {
                folder_path_names: vec!["docs".to_string(), "drafts".to_string()],
                entries: Vec::new(),
                folder: make_watched_folder(),
                unrepresentable_entry_names: Vec::new(),
            }],
            1,
            started,
        );
    }
    for folder_path_names in [
        ["known"].as_slice(),
        ["docs", "drafts"].as_slice(),
        ["other"].as_slice(),
        ["docs", "other"].as_slice(),
    ] {
        take_watch_record(
            &folder.shared,
            lock(&folder.shared.connection_slot),
            make_change_record(folder_path_names, "notes.md"),
        );
    }
    let stamp_before_invalid_record = lock(&folder.shared.kept_entries).read_stamp();
    take_watch_record(
        &folder.shared,
        lock(&folder.shared.connection_slot),
        make_change_record(&[".."], "notes.md"),
    );
    assert_eq!(
        lock(&folder.shared.kept_entries).read_stamp(),
        stamp_before_invalid_record
    );

    let changed_paths: Vec<String> = folder
        .shared
        .change_queue
        .take_waiting_changes()
        .into_iter()
        .map(|change| change.path_names.join("/"))
        .collect();
    assert_eq!(changed_paths, ["known/notes.md", "docs/drafts/notes.md"]);
    assert_eq!(folder.known_entry_id_for_path(&["other".to_string()]), None);
    folder.close();
}

#[test]
fn a_file_that_the_folder_made_in_a_folder_with_no_id_reaches_the_apps() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let path_names = ["docs", "drafts", "a.md"].map(str::to_string);
    folder.send_created_entry(&path_names, FileEntryKind::RegularFile);
    assert_eq!(
        folder.shared.change_queue.take_waiting_changes(),
        [SessionMachineChange {
            path_names: path_names.to_vec(),
            change_kind: SessionMachineChangeKind::Created {
                entry_kind: FileEntryKind::RegularFile,
            },
        }]
    );
    folder.close();
}

#[test]
fn send_one_outbox_entry_waits_while_a_pending_rename_exists() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let source_path = vec!["source.txt".to_string()];
    let destination_path = vec!["destination.txt".to_string()];
    let mut path_attributes = HashMap::new();
    path_attributes.insert(source_path.clone(), None);
    let fake_desk = spawn_fake_desk_with_path_attributes("version-2", path_attributes);
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let source_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
        .expect("the source id assigns");
    folder
        .shared
        .spool
        .write(&source_path, "version-1", 4, Some(0o644), 0, b"ABCD")
        .expect("the source edit lands");
    folder
        .shared
        .spool
        .drain(|finished_write| {
            folder
                .shared
                .outbox
                .merge_finished_write(finished_write, OutboxEntryState::WaitingToSend)
                .map(|_| ())
                .map_err(|_| ())
        })
        .map_err(|_| ())
        .expect("the spool drains");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    let pending_rename = PendingRename {
        entry_id: source_id,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: "destination.txt".to_string(),
        from_path_names: source_path.clone(),
        to_path_names: destination_path,
        replaced_entry_id: None,
        source_attributes: make_file_attributes("version-1", 4, "source-identity"),
        replaced_spool_file_numbers: Vec::new(),
        replaced_outbox_entry_numbers: Vec::new(),
    };
    folder
        .shared
        .queue_change(pending_rename.build_change())
        .leave_unsettled(Box::new(pending_rename));

    send_one_outbox_entry(&folder.shared, entry_number)
        .expect("the sender waits for the pending rename");
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(
        outbox_entries[0].outbox_state,
        OutboxEntryState::WaitingToSend
    );
    assert_eq!(outbox_entries[0].path_names, source_path);
    assert_eq!(fake_desk.range_read_count.load(Ordering::SeqCst), 0);
    folder.close();
}

#[test]
fn a_rename_in_a_folder_that_closes_ends_and_the_unsent_edit_stays() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-2");
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let source_path = vec!["report.txt".to_string()];
    let source_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "report.txt")
        .expect("the source id assigns");
    folder
        .shared
        .spool
        .write(&source_path, "version-1", 4, Some(0o644), 0, b"AB")
        .expect("the source edit lands");

    let rename_result = folder.rename_entry(source_id, ROOT_ENTRY_ID, "notes.txt", None);

    assert!(
        matches!(rename_result, Err(SessionFolderError::OutboxEntrySending)),
        "{rename_result:?}"
    );
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(outbox_entries[0].path_names, source_path);
    assert_eq!(
        outbox_entries[0].outbox_state,
        OutboxEntryState::WaitingToSend
    );
    assert_eq!(
        folder
            .shared
            .resolve_entry_path_names(source_id)
            .expect("the source path resolves"),
        source_path
    );
    folder.close();
}

#[test]
fn a_read_fully_covered_by_local_edits_needs_no_desk() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-2");
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    store_kept_file_attributes(&folder, "notes.txt", 4, "version-1");
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    folder
        .write_file_range(entry_id, 0, b"WXYZ")
        .expect("the write lands");
    folder.sync_file(entry_id).expect("the sync lands");
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 4, &mut read_bytes)
        .expect("the read lands");
    assert_eq!(read_bytes, b"WXYZ".to_vec());
    assert_eq!(fake_desk.range_read_count.load(Ordering::SeqCst), 0);
    assert!(matches!(
        &*lock(&folder.shared.connection_slot),
        ConnectionSlot::Idle
    ));
    folder.close();
}

#[test]
fn a_read_of_an_uncovered_block_after_desk_changed_returns_changed() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-2");
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let path_names = vec!["notes.txt".to_string()];
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    let block_size = RANGE_CACHE_BLOCK_BYTE_COUNT;
    let base_length = block_size * 2;
    folder
        .shared
        .spool
        .write(&path_names, "version-1", base_length, Some(0o644), 0, b"X")
        .expect("the local edit lands");
    let mut read_bytes = Vec::new();
    let read_start = Instant::now();
    let read_result = folder.read_file_range(entry_id, block_size, block_size, &mut read_bytes);
    let read_elapsed = read_start.elapsed();
    match read_result {
        Err(SessionFolderError::Refused(FileServiceRefusal::Changed)) => {}
        other => panic!("expected Refused(Changed), got {other:?}"),
    }
    assert!(read_elapsed < UNREACHABLE_READ_WAIT_DURATION);
    assert_eq!(read_bytes, Vec::<u8>::new());
    assert_eq!(fake_desk.range_read_count.load(Ordering::SeqCst), 1);
    folder.close();
}

#[test]
fn format_file_holding_2_fails_open_with_unknown_state_format_and_changes_nothing() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let server_folder_path = server_state_folder_path(state_directory.path());
    std::fs::create_dir_all(&server_folder_path).expect("the server folder makes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server_folder_path, std::fs::Permissions::from_mode(0o700))
            .expect("the folder mode sets");
    }
    std::fs::write(server_folder_path.join("format"), "2\n").expect("the format writes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let open_result = SessionFolder::open(state_directory.path(), &saved_server);
    match open_result {
        Err(SessionFolderError::UnknownStateFormat { found_text }) => {
            assert_eq!(found_text, "2\n");
        }
        other => panic!("the open outcome is {:?}", other.map(|_| "opened")),
    }
    assert_eq!(sorted_entry_names(&server_folder_path), ["format"]);
    assert_eq!(
        std::fs::read_to_string(server_folder_path.join("format")).expect("the format reads"),
        "2\n"
    );
}

#[test]
fn saved_server_without_fingerprint_fails_open_and_creates_no_folder() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(None);
    let open_result = SessionFolder::open(state_directory.path(), &saved_server);
    assert!(matches!(
        open_result,
        Err(SessionFolderError::NoCertificateFingerprint)
    ));
    assert_eq!(
        sorted_entry_names(state_directory.path()),
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn state_folder_is_mode_0700_and_files_are_mode_0600_on_unix() {
    use std::os::unix::fs::PermissionsExt;

    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let server_folder_path = server_state_folder_path(state_directory.path());
    let folder_mode = std::fs::metadata(&server_folder_path)
        .expect("the folder metadata reads")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(folder_mode, 0o700);
    let format_mode = std::fs::metadata(server_folder_path.join("format"))
        .expect("the format metadata reads")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(format_mode, 0o600);
    assert_eq!(
        std::fs::read_to_string(server_folder_path.join("format")).expect("the format reads"),
        "1\n"
    );
    let cache_mode = std::fs::metadata(server_folder_path.join("cache"))
        .expect("the cache metadata reads")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(cache_mode, 0o700);
    folder.close();
}

#[test]
fn torn_fetch_rejects_bytes_and_marks_attributes_unknown() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let path_names = vec!["notes.txt".to_string()];
    lock(&folder.shared.kept_entries).store_entry_attributes(
        &path_names,
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::RegularFile,
            file_length_bytes: 5,
            file_version: "v1".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
            entry_identity_key: String::new(),
        },
    );
    let fetched_bytes = b"hello".to_vec();
    let torn_answer = FileRangeAnswer {
        head_file_version: "v1".to_string(),
        trailer_file_version: "v2".to_string(),
        byte_count_read: 5,
    };
    let cached_whole = folder.shared.cache_fetched_range_if_whole(
        &path_names,
        "v1",
        &torn_answer,
        5,
        0,
        &fetched_bytes,
    );
    assert!(!cached_whole);
    assert_eq!(
        folder
            .shared
            .range_cache
            .read_block(&path_names, "v1", 0, 5),
        None
    );
    // A whole fetch under the same version caches its block.
    lock(&folder.shared.kept_entries).store_entry_attributes(
        &path_names,
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::RegularFile,
            file_length_bytes: 5,
            file_version: "v1".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
            entry_identity_key: String::new(),
        },
    );
    let whole_answer = FileRangeAnswer {
        head_file_version: "v1".to_string(),
        trailer_file_version: "v1".to_string(),
        byte_count_read: 5,
    };
    let cached_whole = folder.shared.cache_fetched_range_if_whole(
        &path_names,
        "v1",
        &whole_answer,
        5,
        0,
        &fetched_bytes,
    );
    assert!(cached_whole);
    assert_eq!(
        folder
            .shared
            .range_cache
            .read_block(&path_names, "v1", 0, 5),
        Some(b"hello".to_vec())
    );
    folder.close();
}

#[test]
fn drive_machine_root_listing_holds_drive_names_with_their_attributes() {
    let drive_path_name_lists = vec![vec!["C".to_string()], vec!["D".to_string()]];
    let mut attributes_by_drive_name: HashMap<String, FileServiceAttributes> = HashMap::new();
    attributes_by_drive_name.insert(
        "C".to_string(),
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::Directory,
            file_length_bytes: 0,
            file_version: "c-v1".to_string(),
            unix_mode: 0o755,
            modified_time_unix_ns: 3,
            entry_identity_key: String::new(),
        },
    );
    attributes_by_drive_name.insert(
        "D".to_string(),
        FileServiceAttributes {
            entry_kind: koshi_ipc::file_service::FileEntryKind::Directory,
            file_length_bytes: 0,
            file_version: "d-v1".to_string(),
            unix_mode: 0o755,
            modified_time_unix_ns: 4,
            entry_identity_key: String::new(),
        },
    );
    let folder_listing =
        build_drive_root_listing(&drive_path_name_lists, &attributes_by_drive_name)
            .expect("the listing builds");
    assert_eq!(folder_listing.entries.len(), 2);
    assert_eq!(folder_listing.entries[0].entry_name, "C");
    assert_eq!(folder_listing.entries[0].attributes.file_version, "c-v1");
    assert_eq!(folder_listing.entries[1].entry_name, "D");
    assert_eq!(folder_listing.entries[1].attributes.file_version, "d-v1");
    assert_eq!(
        folder_listing.unrepresentable_entry_names,
        Vec::<String>::new()
    );
    let missing_attributes = build_drive_root_listing(
        &drive_path_name_lists,
        &HashMap::from([("C".to_string(), attributes_by_drive_name["C"].clone())]),
    );
    assert!(missing_attributes.is_none());
}

#[test]
fn call_timeout_fails_the_call_alone_with_unreachable() {
    assert!(matches!(
        classify_call_failure(FileServiceCallError::CallTimedOut, true),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::CallTimedOut, false),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::StreamLimitReached, true),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
}

#[test]
fn connection_ended_on_dead_link_ends_the_connection_only() {
    assert!(matches!(
        classify_call_failure(FileServiceCallError::ConnectionEnded, false),
        CallFailure::EndConnection
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::ConnectionEnded, true),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
}

#[test]
fn refused_call_fails_with_the_exact_refusal() {
    assert!(matches!(
        classify_call_failure(
            FileServiceCallError::Refused(FileServiceRefusal::NotFound),
            true
        ),
        CallFailure::FailCall(SessionFolderError::Refused(FileServiceRefusal::NotFound))
    ));
}

#[test]
fn root_kind_refusal_ends_the_dial_with_the_refusal() {
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::Refused(FileServiceRefusal::NotFound)),
        RootKindFailure::EndDial(SessionFolderError::Refused(FileServiceRefusal::NotFound))
    ));
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::MalformedAnswer {
            error_detail: "bad roots".to_string(),
        }),
        RootKindFailure::EndDial(SessionFolderError::MalformedAnswer {
            error_detail: detail
        }) if detail == "bad roots"
    ));
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::CallTimedOut),
        RootKindFailure::EndDial(SessionFolderError::Unreachable)
    ));
}

#[test]
fn root_kind_connection_ended_retries_the_dial() {
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::ConnectionEnded),
        RootKindFailure::RetryDial
    ));
}

#[test]
fn ensure_live_connection_rejects_an_expired_wait_without_changing_the_slot() {
    let directory = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open(directory.path(), &server).unwrap();
    *lock(&folder.shared.connection_slot) = ConnectionSlot::Dialing;
    let expired = Instant::now() - UNREACHABLE_READ_WAIT_DURATION;
    assert!(matches!(
        folder.shared.ensure_live_connection(expired),
        Err(SessionFolderError::Unreachable)
    ));
    assert!(matches!(
        *lock(&folder.shared.connection_slot),
        ConnectionSlot::Dialing
    ));
    *lock(&folder.shared.connection_slot) = ConnectionSlot::Idle;
    assert!(matches!(
        folder.shared.ensure_live_connection(expired),
        Err(SessionFolderError::Unreachable)
    ));
}

#[test]
fn a_call_ends_at_its_deadline_while_a_server_with_a_pending_join_does_not_answer() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    // The listener takes connections and never answers the TLS handshake.
    let silent_listener = TcpListener::bind("127.0.0.1:0").expect("the silent server binds");
    let waiting_server = SavedServer {
        server_addresses: ServerAddresses::from_single_address(
            silent_listener
                .local_addr()
                .expect("the silent server address reads")
                .to_string(),
        ),
        pending_join: Some(PendingJoin {
            newest_invite: PendingInvite {
                invite_secret: ConnectionToken::generate(),
                invite_addresses: Vec::new(),
            },
            earlier_invites: Vec::new(),
            granted_token: ConnectionToken::generate(),
        }),
        ..make_saved_server(Some(TEST_FINGERPRINT.to_string()))
    };
    ServerStore {
        saved_servers: vec![waiting_server.clone()],
        ..ServerStore::new()
    }
    .write_server_store_to_path(&resolve_server_store_path(state_directory.path()))
    .expect("the store is written");
    let folder =
        SessionFolder::open(state_directory.path(), &waiting_server).expect("the folder opens");
    let started_at = Instant::now();
    // One second of the wait window of the call is left.
    let call_start = started_at + Duration::from_secs(1) - UNREACHABLE_READ_WAIT_DURATION;

    assert!(matches!(
        folder.shared.ensure_live_connection(call_start),
        Err(SessionFolderError::Unreachable)
    ));

    let call_duration = started_at.elapsed();
    assert!(
        call_duration < Duration::from_secs(5),
        "the call took {call_duration:?}"
    );
    folder.close();
}

#[test]
fn a_folder_that_dials_past_a_dead_address_saves_the_one_it_reached() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let saved_server = SavedServer {
        server_addresses: ServerAddresses::try_from(vec![
            "127.0.0.1:1".to_string(),
            fake_desk.address.clone(),
        ])
        .expect("two addresses"),
        ..make_fake_desk_saved_server(&fake_desk)
    };
    let saved_server_store_path = resolve_server_store_path(state_directory.path());
    ServerStore {
        saved_servers: vec![saved_server.clone()],
        ..ServerStore::new()
    }
    .write_server_store_to_path(&saved_server_store_path)
    .expect("the store is written");
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");

    folder
        .shared
        .ensure_live_connection(Instant::now())
        .map(drop)
        .expect("the folder dials the second address");

    assert_eq!(
        ServerStore::load_server_store_from_path(&saved_server_store_path)
            .expect("the store is read")
            .saved_servers[0]
            .last_reached_address,
        Some(fake_desk.address.clone())
    );
    folder.close();
}

#[test]
fn a_refusal_that_says_nothing_against_the_secret_does_not_latch() {
    for (first_refusal_message, is_latched) in [
        (CONNECTION_LIMIT_MESSAGE, false),
        (CONNECTION_NOT_SERVED_MESSAGE, false),
        (ROUTER_RESTARTING_MESSAGE, false),
        (REMOTE_REFUSED, true),
    ] {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_first_refusal(
            "version-1",
            HashMap::new(),
            Some(first_refusal_message),
        );
        let folder = SessionFolder::open(
            state_directory.path(),
            &make_fake_desk_saved_server(&fake_desk),
        )
        .expect("the folder opens");

        let dial_result = folder.shared.ensure_live_connection(Instant::now());

        match dial_result {
            Ok(_) => assert!(!is_latched, "{first_refusal_message}"),
            Err(SessionFolderError::GrantRefused { message }) => {
                assert!(is_latched, "{first_refusal_message}");
                assert_eq!(message, first_refusal_message);
            }
            Err(folder_error) => panic!("{first_refusal_message}: {folder_error}"),
        }
        folder.close();
    }
}

#[test]
fn exclusive_state_lease_ends_at_close_or_drop() {
    let directory = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let open = || SessionFolder::open(directory.path(), &server);
    let first = open().unwrap();
    let SessionFolderError::StateFolder(lock_error) = open().err().unwrap() else {
        panic!("expected a lease conflict")
    };
    assert_eq!(lock_error.kind(), io::ErrorKind::WouldBlock);
    let id = first
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "folder")
        .unwrap();
    first.close();
    assert!(matches!(
        first.list_folder(ROOT_ENTRY_ID),
        Err(SessionFolderError::Unreachable)
    ));
    let second = open().unwrap();
    assert_eq!(
        second
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "folder")
            .unwrap(),
        id
    );
    drop(second);
    assert_eq!(
        open().unwrap().shared.resolve_entry_path_names(id).unwrap(),
        ["folder"]
    );
}

#[test]
fn unwritable_id_snapshot_stops_id_publication() {
    let directory = tempfile::tempdir().unwrap();
    let folder = SessionFolder::open(
        directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .unwrap();
    let path = &folder.shared.ids_file_path;
    *lock(&folder.shared.id_append_lock) = Some(std::fs::File::open(path).unwrap());
    let blocked_path = path.with_extension("new");
    std::fs::create_dir(&blocked_path).unwrap();
    for entry_name in ["a", "a", "b"] {
        assert!(matches!(
            folder.shared.assign_entry_id(ROOT_ENTRY_ID, entry_name),
            Err(SessionFolderError::StateFolder(_))
        ));
    }
    std::fs::remove_dir(blocked_path).unwrap();
}

#[test]
fn failed_append_open_leaves_no_unsaved_id() {
    let directory = tempfile::tempdir().unwrap();
    let folder = SessionFolder::open(
        directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .unwrap();
    let ids_path = folder.shared.ids_file_path.clone();
    let saved_ids = std::fs::read(&ids_path).unwrap();
    *lock(&folder.shared.id_append_lock) = None;
    std::fs::remove_file(&ids_path).unwrap();
    std::fs::create_dir(&ids_path).unwrap();
    assert!(matches!(
        folder.shared.assign_entry_id(ROOT_ENTRY_ID, "a"),
        Err(SessionFolderError::StateFolder(_))
    ));
    assert_eq!(
        lock(&folder.shared.id_table).find_entry_id(ROOT_ENTRY_ID, "a"),
        None
    );
    std::fs::remove_dir(&ids_path).unwrap();
    std::fs::write(&ids_path, saved_ids).unwrap();
    let entry_id = folder.shared.assign_entry_id(ROOT_ENTRY_ID, "a").unwrap();
    assert_eq!(
        folder.shared.resolve_entry_path_names(entry_id).unwrap(),
        ["a".to_string()]
    );
}

#[test]
fn local_file_lives_in_local_store_without_desk_and_unmount_clears_mounted_state() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let created = folder
        .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o644)
        .expect("the local file creates");
    assert_eq!(created.attributes.entry_kind, FileEntryKind::RegularFile);
    assert_eq!(created.attributes.file_length_bytes, 0);
    assert_eq!(created.attributes.unix_mode & 0o111, 0);
    folder
        .write_file_range(created.entry_id, 1, b"xy")
        .expect("the local write lands");
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(created.entry_id, 0, 4, &mut read_bytes)
        .expect("the local read lands");
    assert_eq!(read_bytes, [0, b'x', b'y']);
    folder
        .truncate_file(created.entry_id, 2)
        .expect("the local truncate lands");
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(created.entry_id, 0, 4, &mut read_bytes)
        .expect("the local read lands");
    assert_eq!(read_bytes, [0, b'x']);

    let spooled_path = vec![
        "home".to_string(),
        "user".to_string(),
        "notes.txt".to_string(),
    ];
    folder
        .shared
        .spool
        .write(&spooled_path, "version-1", 3, Some(0o644), 0, b"hey")
        .expect("the spool write lands");
    folder.unmount().expect("the unmount finishes");

    let server_folder_path = server_state_folder_path(state_directory.path());
    assert_eq!(
        sorted_entry_names(&server_folder_path),
        ["format", "outbox"]
    );
    drop(folder);
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder reopens");
    let entries = folder.list_outbox_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].outbox_state, OutboxEntryState::NeedsChoice);

    let shown = folder
        .answer_waiting_edit(
            entries[0].entry_number,
            &spooled_path,
            entries[0].revision,
            &WaitingEditAnswer::Show,
            "laptop",
        )
        .expect("the show answers");
    assert_eq!(
        shown,
        WaitingEditOutcome::Shown(ShownEdit {
            path_names: spooled_path.clone(),
            file_length_bytes: 3,
            first_written_ranges: vec![WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 3,
            }],
            written_range_count: 1,
        })
    );
    assert_eq!(folder.list_outbox_entries().len(), 1);

    folder
        .answer_waiting_edit(
            entries[0].entry_number,
            &spooled_path,
            entries[0].revision,
            &WaitingEditAnswer::Discard,
            "laptop",
        )
        .expect("the discard answers");
    assert!(folder.list_outbox_entries().is_empty());
}

#[test]
fn open_resumed_with_idle_minutes_keeps_spooled_writes_and_the_idle_minutes() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let spooled_path = vec!["home".to_string(), "user".to_string(), "note".to_string()];
    folder
        .shared
        .spool
        .write(&spooled_path, "version-1", 3, Some(0o644), 0, b"hey")
        .expect("the spool write lands");
    folder.close();

    let resumed =
        SessionFolder::open_resumed_with_idle_minutes(state_directory.path(), &saved_server, 7)
            .expect("the folder resumes");
    assert_eq!(resumed.idle_minutes(), 7);
    assert!(resumed.list_outbox_entries().is_empty());
    resumed.close();
    let reopened =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder reopens");
    let entries = reopened.list_outbox_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].outbox_state, OutboxEntryState::NeedsChoice);
    reopened.close();
}

#[test]
fn an_attached_terminal_holds_the_folder_until_it_detaches() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open_with_idle_minutes(state_directory.path(), &saved_server, 10)
        .expect("the folder opens");
    let start = Instant::now();
    assert!(!folder.is_mounted());
    assert!(!folder.should_attempt_idle_unmount(start));
    folder.note_mounted(start);
    folder.set_attached_terminal_count(1, start);
    assert!(folder.is_mounted());
    assert_eq!(folder.next_idle_unmount_at(), None);
    assert!(!folder.should_attempt_idle_unmount(start + Duration::from_secs(601)));
    folder.set_attached_terminal_count(0, start + Duration::from_secs(10));
    assert!(!folder.should_attempt_idle_unmount(start + Duration::from_secs(60)));
    assert!(folder.should_attempt_idle_unmount(start + Duration::from_secs(610)));
    folder.note_idle_unmount_refused(start + Duration::from_secs(610));
    assert!(!folder.should_attempt_idle_unmount(start + Duration::from_secs(611)));
    assert!(folder.should_attempt_idle_unmount(start + Duration::from_secs(1210)));
    folder.unmount().expect("the unmount finishes");
    assert!(!folder.is_mounted());
}

#[test]
fn closed_handle_unmount_keeps_the_next_handle_state() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let first =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the first folder opens");
    first.close();
    let second = SessionFolder::open(state_directory.path(), &saved_server)
        .expect("the second folder opens");
    let created = second
        .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o644)
        .expect("the local file creates");
    second
        .write_file_range(created.entry_id, 0, b"xy")
        .expect("the local write lands");
    first
        .unmount()
        .expect("the close-ended handle unmount is a no-op");
    let mut read_bytes = Vec::new();
    second
        .read_file_range(created.entry_id, 0, 2, &mut read_bytes)
        .expect("the second folder still reads");
    assert_eq!(read_bytes, b"xy");
}

#[test]
fn wire_ranges_clip_zero_ranges_to_old_length_and_omit_later_zeros() {
    let logged_ranges = vec![
        SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 10,
            data_offset_in_log: None,
        },
        SnapshotRange {
            start_offset_byte_count: 10,
            byte_count: 1 << 40,
            data_offset_in_log: None,
        },
    ];
    let snapshot = LogSnapshot {
        file_length_bytes: 10 + (1 << 40),
        ranges: logged_ranges,
    };
    let wire_ranges = build_send_wire_ranges(&snapshot, 5).expect("the ranges build");
    assert_eq!(
        wire_ranges,
        vec![SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 5,
            data_offset_in_log: None,
        }]
    );
    let huge_extension = LogSnapshot {
        file_length_bytes: 1 << 40,
        ranges: vec![SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 1 << 40,
            data_offset_in_log: None,
        }],
    };
    assert!(build_send_wire_ranges(&huge_extension, 0)
        .expect("the ranges build")
        .is_empty());
}

#[test]
fn comparing_range_writer_streams_match_and_detects_a_changed_byte() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("log.data");
    let byte_count = COMPARE_CHUNK_BYTE_COUNT * 2 + 7;
    let local_bytes: Vec<u8> = (0..byte_count).map(|index| (index % 251) as u8).collect();
    std::fs::write(&data_file_path, &local_bytes).expect("the log data writes");
    let data_file = std::fs::File::open(&data_file_path).expect("the log data opens");
    let snapshot = LogSnapshot {
        file_length_bytes: 100 + byte_count as u64,
        ranges: vec![SnapshotRange {
            start_offset_byte_count: 100,
            byte_count: byte_count as u64,
            data_offset_in_log: Some(0),
        }],
    };
    let mut matching_writer = ComparingRangeWriter {
        source: RangeSource::new(&data_file, &snapshot.ranges),
        remaining_byte_count: byte_count as u64,
        is_changed: false,
        local_error: None,
    };
    for desk_chunk in local_bytes.chunks(COMPARE_CHUNK_BYTE_COUNT / 2) {
        matching_writer
            .write_all(desk_chunk)
            .expect("the compare accepts the chunk");
    }
    assert!(!matching_writer.is_changed);
    assert_eq!(matching_writer.remaining_byte_count, 0);
    let requested = byte_count as u64;
    assert_eq!(
        matching_writer.check_answer(Err(FileServiceCallError::ConnectionEnded), "v1", requested),
        Err(FileServiceCallError::ConnectionEnded)
    );
    for (head, trailer, count, expected) in [
        ("v1", "v1", requested, ContentCompareOutcome::SameContent),
        ("v2", "v1", requested, ContentCompareOutcome::ChangedOnDesk),
        ("v1", "v2", requested, ContentCompareOutcome::ChangedOnDesk),
        (
            "v1",
            "v1",
            requested - 1,
            ContentCompareOutcome::ChangedOnDesk,
        ),
    ] {
        let reply = FileRangeAnswer {
            head_file_version: head.into(),
            trailer_file_version: trailer.into(),
            byte_count_read: count,
        };
        assert_eq!(
            matching_writer.check_answer(Ok(reply), "v1", requested),
            Ok(expected)
        );
    }

    let mut changed_writer = ComparingRangeWriter {
        source: RangeSource::new(&data_file, &snapshot.ranges),
        remaining_byte_count: byte_count as u64,
        is_changed: false,
        local_error: None,
    };
    let mut desk_bytes = local_bytes.clone();
    desk_bytes[COMPARE_CHUNK_BYTE_COUNT + 3] ^= 0xff;
    for desk_chunk in desk_bytes.chunks(COMPARE_CHUNK_BYTE_COUNT) {
        changed_writer
            .write_all(desk_chunk)
            .expect("the compare drains the chunk");
    }
    assert!(changed_writer.is_changed);
}

#[test]
fn sync_preserves_overwrites_and_newer_truncates_during_a_save() {
    let folder_path = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open(folder_path.path(), &server).unwrap();
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let path = vec!["notes.txt".to_string()];
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, &path[0])
        .unwrap();
    {
        let mut kept = lock(&folder.shared.kept_entries);
        kept.set_current_connection_generation(1);
        let started = kept.read_stamp();
        kept.store_listing_answer(
            &[ListedFolder {
                folder_path_names: Vec::new(),
                entries: vec![FileServiceEntry {
                    entry_name: path[0].clone(),
                    attributes: FileServiceAttributes {
                        entry_kind: FileEntryKind::RegularFile,
                        file_length_bytes: 100,
                        file_version: "v1".into(),
                        unix_mode: 0o644,
                        modified_time_unix_ns: 1,
                        entry_identity_key: String::new(),
                    },
                }],
                folder: make_watched_folder(),
                unrepresentable_entry_names: Vec::new(),
            }],
            1,
            started,
        );
    }
    let reply = FileRangeAnswer {
        head_file_version: "v1".into(),
        trailer_file_version: "v1".into(),
        byte_count_read: 100,
    };
    assert!(folder
        .shared
        .cache_fetched_range_if_whole(&path, "v1", &reply, 100, 0, &[b'a'; 100]));
    folder.truncate_file(entry_id, 10).unwrap();
    folder.write_file_range(entry_id, 0, b"XYZ").unwrap();
    let before_sync = folder.shared.describe_local_edits(&path).unwrap();
    assert_eq!(before_sync.logical_length_bytes, 10);
    folder.sync_file(entry_id).unwrap();
    let mut fetched_bytes = *b"aaaaaaaaaa";
    assert!(folder
        .overlay_local_edits(&path, &before_sync, 0, 10, &[], &mut fetched_bytes)
        .unwrap());
    assert_eq!(&fetched_bytes, b"XYZaaaaaaa");
    folder.write_file_range(entry_id, 0, b"Q").unwrap();
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 100, &mut read_bytes)
        .unwrap();
    assert_eq!(read_bytes, b"QYZaaaaaaa");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    let sent = folder.shared.outbox.snapshot(entry_number).unwrap();
    folder.truncate_file(entry_id, 5).unwrap();
    assert!(!folder
        .overlay_local_edits(&path, &before_sync, 0, 10, &[], &mut fetched_bytes)
        .unwrap());
    assert_eq!(&fetched_bytes, b"XYZaaaaaaa");
    folder.sync_file(entry_id).unwrap();
    folder.write_file_range(entry_id, 1, b"!").unwrap();
    finish_outbox_save(&folder.shared, entry_number, &sent, "v2", true).unwrap();
    assert_eq!(
        folder.shared.describe_local_edits(&path),
        Some(SpoolDescription {
            base_version: "v2".into(),
            base_file_length_bytes: 10,
            base_unix_mode: Some(0o644),
            logical_length_bytes: 5
        })
    );
    folder.sync_file(entry_id).unwrap();
    let newest = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(newest.finished_write.file_length_bytes, 5);
    assert_eq!(newest.finished_write.range_bytes().unwrap(), b"Q!Z");
    finish_outbox_save(&folder.shared, entry_number, &newest, "v3", true).unwrap();
    assert_eq!(folder.shared.outbox.entry_meta_for_path(&path), None);
    folder.close();
}

#[test]
fn overlay_local_edits_refuses_when_a_skipped_range_lost_its_coverage() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let path = vec!["notes.txt".to_string()];
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    let block_size = RANGE_CACHE_BLOCK_BYTE_COUNT;
    let spool_bytes = vec![b'x'; block_size as usize];
    folder
        .shared
        .spool
        .write(
            &path,
            "version-1",
            block_size * 2,
            Some(0o644),
            block_size,
            &spool_bytes,
        )
        .expect("the spool write lands");
    folder.sync_file(entry_id).expect("the sync lands");
    let expected_edits = folder
        .shared
        .describe_local_edits(&path)
        .expect("the outbox edit describes");
    assert_eq!(
        expected_edits,
        SpoolDescription {
            base_version: "version-1".into(),
            base_file_length_bytes: block_size * 2,
            base_unix_mode: Some(0o644),
            logical_length_bytes: block_size * 2,
        }
    );
    let skipped_range = block_size..block_size * 2;
    let skipped_ranges = [skipped_range];
    let mut covered_bytes = vec![b'.'; (block_size * 2) as usize];
    assert!(folder
        .overlay_local_edits(
            &path,
            &expected_edits,
            0,
            block_size * 2,
            &skipped_ranges,
            &mut covered_bytes,
        )
        .expect("the overlay runs"));
    let mut expected_covered_bytes = vec![b'.'; (block_size * 2) as usize];
    expected_covered_bytes[block_size as usize..].fill(b'x');
    assert_eq!(covered_bytes, expected_covered_bytes);
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    folder
        .shared
        .outbox
        .remove_entry(entry_number)
        .expect("the outbox entry discards");
    folder
        .shared
        .spool
        .write(&path, "version-1", block_size * 2, Some(0o644), 0, b"Z")
        .expect("the spool write lands");
    assert_eq!(
        folder.shared.describe_local_edits(&path),
        Some(expected_edits.clone())
    );
    let mut uncovered_bytes = vec![b'.'; (block_size * 2) as usize];
    assert!(!folder
        .overlay_local_edits(
            &path,
            &expected_edits,
            0,
            block_size * 2,
            &skipped_ranges,
            &mut uncovered_bytes,
        )
        .expect("the overlay runs"));
    assert_eq!(uncovered_bytes, vec![b'.'; (block_size * 2) as usize]);
    folder.close();
}

#[test]
fn an_adoption_interrupted_after_the_data_moved_keeps_every_byte() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let server_folder_path = server_state_folder_path(state_directory.path());
    let spool_folder_path = server_folder_path.join("spool");
    let outbox_folder_path = server_folder_path.join("outbox");
    std::fs::create_dir_all(&spool_folder_path).expect("the spool folder makes");
    std::fs::create_dir_all(&outbox_folder_path).expect("the outbox folder makes");
    let outbox_data_path = outbox_folder_path.join("1.data");
    {
        let mut log =
            write_log::WriteLog::create(outbox_data_path.clone()).expect("the log creates");
        log.commit_append(
            |log| log.append_write(0, b"abc", 4, &outbox_folder_path),
            || Ok(()),
        )
        .expect("the first commit lands");
        log.commit_append(
            |log| log.append_write(3, b"d", 4, &outbox_folder_path),
            || Ok(()),
        )
        .expect("the second commit lands");
    }
    let mut damaged_log_bytes = std::fs::read(&outbox_data_path).expect("the log reads");
    damaged_log_bytes[0] = b'X';
    std::fs::write(&outbox_data_path, &damaged_log_bytes).expect("the damaged log writes");
    let reason_text =
        "the spool data could not be read: the write log is damaged before its last commit"
            .to_string();
    let outbox_meta = outbox::OutboxMeta {
        path_names: vec!["notes.txt".to_string()],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 4,
        base_unix_mode: Some(0o644),
        file_length_bytes: 0,
        outbox_state: OutboxEntryState::Unreadable {
            reason_text: reason_text.clone(),
        },
    };
    spool::write_meta_file(&outbox_folder_path.join("1.meta"), &outbox_meta)
        .expect("the outbox meta writes");
    let spool_meta = spool::SpoolMeta {
        path_names: vec!["notes.txt".to_string()],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 4,
        base_unix_mode: Some(0o644),
    };
    spool::write_meta_file(&spool_folder_path.join("1.meta"), &spool_meta)
        .expect("the spool meta writes");
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    assert_eq!(
        folder.list_outbox_entries(),
        vec![OutboxEntrySummary {
            entry_number: 1,
            path_names: vec!["notes.txt".to_string()],
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    assert_eq!(
        std::fs::read(&outbox_data_path).expect("the outbox data reads"),
        damaged_log_bytes
    );
    assert_eq!(sorted_entry_names(&spool_folder_path), Vec::<String>::new());
    folder.close();
}

#[test]
fn an_adoption_interrupted_after_the_meta_was_written_adopts_once() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let server_folder_path = server_state_folder_path(state_directory.path());
    let spool_folder_path = server_folder_path.join("spool");
    let outbox_folder_path = server_folder_path.join("outbox");
    std::fs::create_dir_all(&spool_folder_path).expect("the spool folder makes");
    std::fs::create_dir_all(&outbox_folder_path).expect("the outbox folder makes");
    let spool_data_path = spool_folder_path.join("1.data");
    {
        let mut log =
            write_log::WriteLog::create(spool_data_path.clone()).expect("the log creates");
        log.commit_append(
            |log| log.append_write(0, b"abc", 4, &spool_folder_path),
            || Ok(()),
        )
        .expect("the first commit lands");
        log.commit_append(
            |log| log.append_write(3, b"d", 4, &spool_folder_path),
            || Ok(()),
        )
        .expect("the second commit lands");
    }
    let mut spool_log_bytes = std::fs::read(&spool_data_path).expect("the log reads");
    spool_log_bytes[0] = b'X';
    std::fs::write(&spool_data_path, &spool_log_bytes).expect("the damaged log writes");
    let spool_meta = spool::SpoolMeta {
        path_names: vec!["notes.txt".to_string()],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 4,
        base_unix_mode: Some(0o644),
    };
    spool::write_meta_file(&spool_folder_path.join("1.meta"), &spool_meta)
        .expect("the spool meta writes");
    let reason_text =
        "the spool data could not be read: the write log is damaged before its last commit"
            .to_string();
    let outbox_meta = outbox::OutboxMeta {
        path_names: vec!["notes.txt".to_string()],
        base_version: "version-1".to_string(),
        base_file_length_bytes: 4,
        base_unix_mode: Some(0o644),
        file_length_bytes: 0,
        outbox_state: OutboxEntryState::Unreadable {
            reason_text: reason_text.clone(),
        },
    };
    spool::write_meta_file(&outbox_folder_path.join("1.meta"), &outbox_meta)
        .expect("the outbox meta writes");
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    assert_eq!(
        folder.list_outbox_entries(),
        vec![OutboxEntrySummary {
            entry_number: 2,
            path_names: vec!["notes.txt".to_string()],
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: reason_text.clone(),
            },
        }]
    );
    assert_eq!(
        std::fs::read(outbox_folder_path.join("2.data")).expect("the outbox data reads"),
        spool_log_bytes
    );
    assert_eq!(
        sorted_entry_names(&outbox_folder_path),
        ["2.data", "2.meta"]
    );
    assert_eq!(sorted_entry_names(&spool_folder_path), Vec::<String>::new());
    folder.close();
}

#[test]
fn a_folder_with_a_damaged_spool_log_opens_lists_one_unreadable_entry_and_discards_it() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let server_folder_path = server_state_folder_path(state_directory.path());
    {
        let folder =
            SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
        folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
        let path_names = vec!["notes.txt".to_string()];
        folder
            .shared
            .spool
            .write(&path_names, "version-1", 4, Some(0o644), 0, b"abcd")
            .expect("the spool write lands");
        folder
            .shared
            .spool
            .write(&path_names, "version-1", 4, Some(0o644), 2, b"XY")
            .expect("the second spool write lands");
        folder.close();
    }
    let spool_data_path = server_folder_path.join("spool").join("1.data");
    let mut log_bytes = std::fs::read(&spool_data_path).expect("the spool log reads");
    log_bytes[0] = b'X';
    std::fs::write(&spool_data_path, log_bytes).expect("the damaged spool log writes");
    let folder = SessionFolder::open(state_directory.path(), &saved_server)
        .expect("the folder opens with a damaged spool log");
    let entries = folder.list_outbox_entries();
    assert_eq!(
        entries,
        vec![OutboxEntrySummary {
            entry_number: 1,
            path_names: vec!["notes.txt".to_string()],
            revision: 0,
            base_version: String::new(),
            file_length_bytes: 0,
            outbox_state: OutboxEntryState::Unreadable {
                reason_text: "the spool data could not be read: the write log is damaged before its last commit"
                    .to_string(),
            },
        }]
    );
    let entry_number = entries[0].entry_number;
    assert_eq!(
        folder
            .answer_waiting_edit(
                entry_number,
                &["notes.txt".to_string()],
                0,
                &WaitingEditAnswer::Discard,
                "laptop",
            )
            .expect("the discard answers"),
        WaitingEditOutcome::Applied
    );
    assert_eq!(
        folder.list_outbox_entries(),
        Vec::<OutboxEntrySummary>::new()
    );
    let outbox_folder_path = server_folder_path.join("outbox");
    assert!(!outbox_folder_path.join("1.meta").exists());
    assert!(!outbox_folder_path.join("1.data").exists());
    folder.close();
}

#[test]
fn adjacent_log_records_stream_as_one_four_mib_file_range() {
    let folder = tempfile::tempdir().unwrap();
    let mut log = write_log::WriteLog::create(folder.path().join("edits.data")).unwrap();
    let mut expected_bytes = Vec::new();
    for block_index in 0..1024 {
        let block = [(block_index % 251) as u8; 4096];
        log.commit_append(
            |log| log.append_write(expected_bytes.len() as u64, &block, 0, folder.path()),
            || Ok(()),
        )
        .unwrap();
        expected_bytes.extend_from_slice(&block);
    }
    let snapshot = log.snapshot();
    let ranges = build_send_wire_ranges(&snapshot, 0).unwrap();
    let written_ranges = write_log::merge_file_ranges(&ranges);
    assert_eq!(
        written_ranges,
        vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4 * 1024 * 1024
        }]
    );
    let mut record = Vec::new();
    koshi_ipc::file_service::write_file_service_record(
        &mut record,
        &koshi_ipc::file_service::FileServiceCall::WriteSessionFile {
            path_names: vec!["file".into()],
            base_version: "v1".into(),
            file_length_bytes: snapshot.file_length_bytes,
            written_ranges,
        },
    )
    .unwrap();
    assert!(record.len() <= koshi_ipc::file_service::MAX_CALL_RECORD_BYTE_COUNT as usize + 4);
    let data_file = log.try_clone_data_file().unwrap();
    let mut source = RangeSource::new(&data_file, &ranges);
    for expected_chunk in expected_bytes.chunks(65001) {
        let mut actual_chunk = vec![0; expected_chunk.len()];
        source.read_exact(&mut actual_chunk).unwrap();
        assert_eq!(actual_chunk, expected_chunk);
    }
    assert_eq!(source.read(&mut [0]).unwrap(), 0);
}

#[test]
fn pending_rename_recovery_does_not_overwrite_an_unrelated_destination() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let source_path = vec!["source.txt".to_string()];
    let destination_path = vec!["destination.txt".to_string()];
    let source_attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 4,
        file_version: "version-3".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: "source-identity".to_string(),
    };
    let destination_attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 4,
        file_version: "version-2".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: "other-identity".to_string(),
    };
    let mut path_attributes = HashMap::new();
    path_attributes.insert(source_path.clone(), Some(source_attributes.clone()));
    path_attributes.insert(
        destination_path.clone(),
        Some(destination_attributes.clone()),
    );
    let fake_desk = spawn_fake_desk_with_path_attributes("version-2", path_attributes);
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let source_id;
    let pending_rename_path;
    {
        let folder =
            SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
        folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
        pending_rename_path = folder.shared.find_pending_rename_path(1);
        source_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
            .expect("the source id assigns");
        folder
            .shared
            .spool
            .write(&source_path, "version-1", 4, Some(0o644), 0, b"ABCD")
            .expect("the source edit lands");
        folder
            .shared
            .spool
            .write(&destination_path, "version-1", 4, Some(0o644), 0, b"WXYZ")
            .expect("the destination edit lands");
        folder.close();
    }
    let pending_rename = PendingRename {
        entry_id: source_id,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: "destination.txt".to_string(),
        from_path_names: source_path.clone(),
        to_path_names: destination_path.clone(),
        replaced_entry_id: None,
        source_attributes: make_file_attributes("version-1", 4, "source-identity"),
        replaced_spool_file_numbers: Vec::new(),
        replaced_outbox_entry_numbers: Vec::new(),
    };
    write_pending_rename(&pending_rename_path, &pending_rename).expect("the pending rename writes");

    let folder = SessionFolder::open_resumed(state_directory.path(), &saved_server)
        .expect("the folder reopens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let attributes = folder
        .read_entry_attributes(source_id)
        .expect("the source attributes read");
    assert_eq!(attributes.entry_identity_key, "source-identity");
    assert_eq!(attributes.file_version, "version-3");
    let destination = folder
        .lookup_entry(ROOT_ENTRY_ID, "destination.txt")
        .expect("the destination is found");
    assert_eq!(destination.attributes.entry_identity_key, "other-identity");
    assert_ne!(destination.entry_id, source_id);
    assert_eq!(
        folder
            .shared
            .resolve_entry_path_names(source_id)
            .expect("the source path resolves"),
        source_path
    );
    assert_eq!(
        folder.shared.spool.describe(&source_path),
        Some(SpoolDescription {
            base_version: "version-1".to_string(),
            base_file_length_bytes: 4,
            base_unix_mode: Some(0o644),
            logical_length_bytes: 4,
        })
    );
    assert_eq!(
        folder.shared.spool.describe(&destination_path),
        Some(SpoolDescription {
            base_version: "version-1".to_string(),
            base_file_length_bytes: 4,
            base_unix_mode: Some(0o644),
            logical_length_bytes: 4,
        })
    );
    assert!(!pending_rename_path.exists());
    assert!(!folder.shared.running_changes.has_unsettled_rename());
    folder.close();
}

#[test]
fn pending_rename_recovery_after_remote_move_keeps_source_edits_and_drops_replaced_destination() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let source_path = vec!["source.txt".to_string()];
    let destination_path = vec!["destination.txt".to_string()];
    let destination_attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 4,
        file_version: "version-2".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: "source-identity".to_string(),
    };
    let mut path_attributes = HashMap::new();
    path_attributes.insert(source_path.clone(), None);
    path_attributes.insert(destination_path.clone(), Some(destination_attributes));
    let fake_desk = spawn_fake_desk_with_path_attributes("version-2", path_attributes);
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let source_id;
    let destination_id;
    let replaced_spool_file_numbers;
    let pending_rename_path;
    {
        let folder =
            SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
        folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
        pending_rename_path = folder.shared.find_pending_rename_path(1);
        source_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
            .expect("the source id assigns");
        destination_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "destination.txt")
            .expect("the destination id assigns");
        folder
            .shared
            .spool
            .write(&source_path, "version-1", 4, Some(0o644), 0, b"ABCD")
            .expect("the source edit lands");
        folder
            .shared
            .spool
            .write(&destination_path, "version-1", 4, Some(0o644), 0, b"WXYZ")
            .expect("the destination edit lands");
        replaced_spool_file_numbers = folder
            .shared
            .spool
            .destination_file_numbers(&source_path, &destination_path);
        assert_eq!(replaced_spool_file_numbers.len(), 1);
        folder.close();
    }
    let pending_rename = PendingRename {
        entry_id: source_id,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: "destination.txt".to_string(),
        from_path_names: source_path.clone(),
        to_path_names: destination_path.clone(),
        replaced_entry_id: Some(destination_id),
        source_attributes: make_file_attributes("version-1", 4, "source-identity"),
        replaced_spool_file_numbers,
        replaced_outbox_entry_numbers: Vec::new(),
    };
    write_pending_rename(&pending_rename_path, &pending_rename).expect("the pending rename writes");

    let folder = SessionFolder::open_resumed(state_directory.path(), &saved_server)
        .expect("the folder reopens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let attributes = folder
        .read_entry_attributes(source_id)
        .expect("the moved attributes read");
    assert_eq!(attributes.entry_identity_key, "source-identity");
    assert_eq!(attributes.file_version, "version-2");
    assert_eq!(attributes.file_length_bytes, 4);
    assert_eq!(
        folder
            .shared
            .resolve_entry_path_names(source_id)
            .expect("the source path resolves"),
        destination_path
    );
    assert!(matches!(
        folder.shared.resolve_entry_path_names(destination_id),
        Err(SessionFolderError::StaleEntryId)
    ));
    assert_eq!(folder.shared.spool.describe(&source_path), None);
    assert_eq!(
        folder.shared.spool.describe(&destination_path),
        Some(SpoolDescription {
            base_version: "version-2".to_string(),
            base_file_length_bytes: 4,
            base_unix_mode: Some(0o644),
            logical_length_bytes: 4,
        })
    );
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(source_id, 0, 4, &mut read_bytes)
        .expect("the moved edit reads");
    assert_eq!(read_bytes, b"ABCD".to_vec());
    assert!(!pending_rename_path.exists());
    assert!(!folder.shared.running_changes.has_unsettled_rename());
    folder.close();
}

#[test]
fn normal_reopen_recovers_a_completed_rename_before_draining_spools() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let source_path = vec!["source.txt".to_string()];
    let destination_path = vec!["destination.txt".to_string()];
    let destination_attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 4,
        file_version: "version-2".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: "source-identity".to_string(),
    };
    let mut path_attributes = HashMap::new();
    path_attributes.insert(source_path.clone(), None);
    path_attributes.insert(destination_path.clone(), Some(destination_attributes));
    let fake_desk = spawn_fake_desk_with_path_attributes("version-2", path_attributes);
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let source_id;
    let destination_id;
    let replaced_spool_file_numbers;
    let pending_rename_path;
    {
        let folder =
            SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
        folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
        pending_rename_path = folder.shared.find_pending_rename_path(1);
        source_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
            .expect("the source id assigns");
        destination_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "destination.txt")
            .expect("the destination id assigns");
        folder
            .shared
            .spool
            .write(&source_path, "version-1", 4, Some(0o644), 0, b"ABCD")
            .expect("the source edit lands");
        folder
            .shared
            .spool
            .write(&destination_path, "version-1", 4, Some(0o644), 0, b"WXYZ")
            .expect("the destination edit lands");
        replaced_spool_file_numbers = folder
            .shared
            .spool
            .destination_file_numbers(&source_path, &destination_path);
        assert_eq!(replaced_spool_file_numbers.len(), 1);
        folder.close();
    }
    let pending_rename = PendingRename {
        entry_id: source_id,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: "destination.txt".to_string(),
        from_path_names: source_path.clone(),
        to_path_names: destination_path.clone(),
        replaced_entry_id: Some(destination_id),
        source_attributes: make_file_attributes("version-1", 4, "source-identity"),
        replaced_spool_file_numbers,
        replaced_outbox_entry_numbers: Vec::new(),
    };
    write_pending_rename(&pending_rename_path, &pending_rename).expect("the pending rename writes");

    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder reopens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let attributes = folder
        .read_entry_attributes(source_id)
        .expect("the moved attributes read");
    assert_eq!(attributes.entry_identity_key, "source-identity");
    assert_eq!(attributes.file_version, "version-2");
    assert_eq!(
        folder
            .shared
            .resolve_entry_path_names(source_id)
            .expect("the source path resolves"),
        destination_path
    );
    assert!(matches!(
        folder.shared.resolve_entry_path_names(destination_id),
        Err(SessionFolderError::StaleEntryId)
    ));
    assert_eq!(folder.shared.spool.describe(&source_path), None);
    assert_eq!(folder.shared.spool.describe(&destination_path), None);
    let entries = folder.list_outbox_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path_names, destination_path);
    assert_eq!(entries[0].base_version, "version-2");
    assert_eq!(entries[0].file_length_bytes, 4);
    assert_eq!(entries[0].outbox_state, OutboxEntryState::NeedsChoice);
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(source_id, 0, 4, &mut read_bytes)
        .expect("the moved edit reads");
    assert_eq!(read_bytes, b"ABCD".to_vec());
    assert!(!pending_rename_path.exists());
    assert!(!folder.shared.running_changes.has_unsettled_rename());
    folder.close();
}

#[test]
fn unmount_with_a_pending_rename_keeps_spools_for_the_next_open() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let source_path = vec!["source.txt".to_string()];
    let destination_path = vec!["destination.txt".to_string()];
    let destination_attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 4,
        file_version: "version-2".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: "source-identity".to_string(),
    };
    let mut path_attributes = HashMap::new();
    path_attributes.insert(source_path.clone(), None);
    path_attributes.insert(destination_path.clone(), Some(destination_attributes));
    let fake_desk = spawn_fake_desk_with_path_attributes("version-2", path_attributes);
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let source_id;
    let destination_id;
    let replaced_spool_file_numbers;
    let pending_rename_path;
    {
        let folder =
            SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
        folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
        pending_rename_path = folder.shared.find_pending_rename_path(1);
        source_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
            .expect("the source id assigns");
        destination_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "destination.txt")
            .expect("the destination id assigns");
        folder
            .shared
            .spool
            .write(&source_path, "version-1", 4, Some(0o644), 0, b"ABCD")
            .expect("the source edit lands");
        folder
            .shared
            .spool
            .write(&destination_path, "version-1", 4, Some(0o644), 0, b"WXYZ")
            .expect("the destination edit lands");
        replaced_spool_file_numbers = folder
            .shared
            .spool
            .destination_file_numbers(&source_path, &destination_path);
        assert_eq!(replaced_spool_file_numbers.len(), 1);
        folder.close();
    }
    let pending_rename = PendingRename {
        entry_id: source_id,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: "destination.txt".to_string(),
        from_path_names: source_path.clone(),
        to_path_names: destination_path.clone(),
        replaced_entry_id: Some(destination_id),
        source_attributes: make_file_attributes("version-1", 4, "source-identity"),
        replaced_spool_file_numbers,
        replaced_outbox_entry_numbers: Vec::new(),
    };
    write_pending_rename(&pending_rename_path, &pending_rename).expect("the pending rename writes");

    let resumed = SessionFolder::open_resumed(state_directory.path(), &saved_server)
        .expect("the folder resumes");
    resumed.unmount().expect("the unmount finishes");
    assert!(pending_rename_path.exists());
    assert!(resumed.shared.state_folder_path.join("spool").exists());
    assert!(resumed.list_outbox_entries().is_empty());

    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder reopens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let entries = folder.list_outbox_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path_names, destination_path);
    assert_eq!(entries[0].outbox_state, OutboxEntryState::NeedsChoice);
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(source_id, 0, 4, &mut read_bytes)
        .expect("the moved edit reads");
    assert_eq!(read_bytes, b"ABCD".to_vec());
    assert!(!pending_rename_path.exists());
    folder.close();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs /dev/fuse and fusermount3"]
fn a_mounted_session_folder_reads_a_locally_written_file() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-2");
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let folder = Arc::new(
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens"),
    );
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    store_kept_file_attributes(&folder, "notes.txt", 4, "version-1");
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    folder
        .write_file_range(entry_id, 0, b"WXYZ")
        .expect("the write lands");
    folder.sync_file(entry_id).expect("the sync lands");
    let mount_directory = tempfile::tempdir().expect("the mount folder makes");
    let mut mounted = crate::session_folder_fuse::mount_session_folder(
        Arc::clone(&folder),
        mount_directory.path().to_path_buf(),
    )
    .expect("the folder mounts");
    let read_bytes =
        std::fs::read(mount_directory.path().join("notes.txt")).expect("the file reads");
    assert_eq!(read_bytes, b"WXYZ".to_vec());
    // A desktop opens a new mount by itself, and the system then refuses an
    // unmount that is not forced.
    mounted
        .unmount_with_system_command(true)
        .expect("the folder unmounts");
}

#[test]
fn a_single_name_is_a_root_only_on_a_machine_with_drive_roots() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let drive_path = ["C".to_string()];
    let folder_path = ["C".to_string(), "work".to_string()];
    for (root_kind, is_drive_a_root) in [(RootKind::OneRoot, false), (RootKind::DriveRoots, true)] {
        *lock(&folder.shared.root_kind) = Some(root_kind);
        assert!(folder.shared.is_root_path(&[]));
        assert_eq!(folder.shared.is_root_path(&drive_path), is_drive_a_root);
        assert!(!folder.shared.is_root_path(&folder_path));
    }
    folder.close();
}

#[test]
fn the_root_of_a_machine_with_drive_roots_takes_no_new_entry() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    *lock(&folder.shared.root_kind) = Some(RootKind::DriveRoots);

    let root_attributes = folder
        .read_entry_attributes(ROOT_ENTRY_ID)
        .expect("the attributes read");

    assert_eq!(root_attributes.entry_kind, FileEntryKind::Directory);
    assert_eq!(root_attributes.unix_mode, 0o555);
    folder.close();
}

#[test]
fn viewer_link_target_inside_root_is_kept() {
    let parent_names = vec!["folder".to_string(), "child".to_string()];
    let target_names = vec!["..".to_string(), "peer".to_string()];
    assert_eq!(
        contained_viewer_link_target_names(&parent_names, &target_names),
        Some(target_names)
    );
}

#[test]
fn viewer_link_target_above_root_is_refused() {
    let parent_names = vec!["folder".to_string()];
    let target_names = vec!["..".to_string(), "..".to_string(), "outside".to_string()];
    assert_eq!(
        contained_viewer_link_target_names(&parent_names, &target_names),
        None
    );
}

#[test]
fn viewer_link_target_with_separator_or_dot_is_refused() {
    let parent_names = vec!["folder".to_string()];
    assert_eq!(
        contained_viewer_link_target_names(&parent_names, &["../peer".to_string()]),
        None
    );
    assert_eq!(
        contained_viewer_link_target_names(&parent_names, &[".".to_string()]),
        None
    );
}

#[test]
fn remove_entry_subtree_id_removes_descendant_ids_and_their_verifiers() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let folder_entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "folder")
        .expect("the folder id assigns");
    let child_entry_id = folder
        .shared
        .assign_entry_id(folder_entry_id, "child.txt")
        .expect("the child id assigns");
    folder
        .store_exclusive_create_verifier(folder_entry_id, 76)
        .expect("the folder verifier stores");
    folder
        .store_exclusive_create_verifier(child_entry_id, 77)
        .expect("the child verifier stores");
    folder
        .shared
        .remove_entry_subtree_id(folder_entry_id)
        .expect("the subtree removes");
    assert_eq!(folder.parent_entry_id(child_entry_id), None);
    assert_eq!(folder.parent_entry_id(folder_entry_id), None);
    for removed_entry_id in [folder_entry_id, child_entry_id] {
        assert!(!folder
            .state_folder_path()
            .join("nfs-create-verifiers")
            .join(removed_entry_id.to_string())
            .exists());
    }
}

#[test]
fn replacing_rename_removes_replaced_exclusive_create_verifier() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let source_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
        .expect("the source id assigns");
    let replaced_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "destination.txt")
        .expect("the destination id assigns");
    let replaced_child_id = folder
        .shared
        .assign_entry_id(replaced_id, "stale.txt")
        .expect("the replaced child id assigns");
    folder
        .store_exclusive_create_verifier(replaced_id, 88)
        .expect("the verifier stores");
    folder
        .store_exclusive_create_verifier(replaced_child_id, 89)
        .expect("the child verifier stores");
    folder
        .shared
        .move_entry_id(
            source_id,
            ROOT_ENTRY_ID,
            "destination.txt",
            Some(replaced_id),
        )
        .expect("the entry moves");
    assert_eq!(folder.parent_entry_id(replaced_child_id), None);
    for removed_entry_id in [replaced_id, replaced_child_id] {
        assert!(!folder
            .state_folder_path()
            .join("nfs-create-verifiers")
            .join(removed_entry_id.to_string())
            .exists());
    }
}

/// Write `edit_bytes` at `start_offset_byte_count` of the file `path_names`,
/// which has 4 bytes at `version-1`, and move every spooled write to the
/// outbox in `outbox_state`.
fn store_outbox_edit(
    folder: &SessionFolder,
    path_names: &[String],
    start_offset_byte_count: u64,
    edit_bytes: &[u8],
    outbox_state: &OutboxEntryState,
) {
    folder
        .shared
        .spool
        .write(
            path_names,
            "version-1",
            4,
            Some(0o644),
            start_offset_byte_count,
            edit_bytes,
        )
        .expect("the edit lands");
    folder
        .shared
        .spool
        .drain(|finished_write| {
            folder
                .shared
                .outbox
                .merge_finished_write(finished_write, outbox_state.clone())
                .map(|_| ())
                .map_err(|_| ())
        })
        .map_err(|_| ())
        .expect("the spool drains");
}

#[test]
fn an_answer_reads_the_edit_it_claimed_and_refuses_a_file_that_an_app_wrote_again() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let path_names = vec!["notes.txt".to_string()];
    store_outbox_edit(
        &folder,
        &path_names,
        1,
        b"X",
        &OutboxEntryState::ChangedOnDesk,
    );
    store_outbox_edit(
        &folder,
        &path_names,
        6,
        b"Z",
        &OutboxEntryState::ChangedOnDesk,
    );
    let outbox_entry = folder.list_outbox_entries()[0].clone();
    let (outbox_claim, snapshot) = folder
        .claim_finished_edit(&outbox_entry)
        .expect("the answer claims the edit");
    folder
        .check_edit_unchanged(&outbox_entry)
        .expect("no app wrote");

    folder
        .shared
        .spool
        .write(&path_names, "version-1", 4, Some(0o644), 0, b"QQQQ")
        .expect("an app writes again");

    let kept_path = state_directory.path().join("kept.txt");
    let mut kept_file = std::fs::File::create(&kept_path).expect("the kept file is made");
    folder
        .copy_whole_edit(&snapshot, &mut kept_file)
        .expect("the claimed edit copies");
    assert_eq!(
        std::fs::read(&kept_path).expect("the kept file reads"),
        b"bXbb\0\0Z"
    );
    let uncovered_write = folder
        .collect_uncovered_ranges(outbox_entry.entry_number, &snapshot)
        .expect("the other bytes are read");
    assert_eq!(
        uncovered_write
            .finished_write
            .range_bytes()
            .expect("the other bytes read"),
        b"bbb"
    );
    let whole_edits_path = folder.shared.state_folder_path.join("whole-edits");
    assert_eq!(
        sorted_entry_names(&whole_edits_path),
        [format!("{}.data", outbox_entry.entry_number)]
    );
    drop(uncovered_write);
    assert_eq!(sorted_entry_names(&whole_edits_path), Vec::<String>::new());

    let spooled_check = folder.check_edit_unchanged(&outbox_entry);
    assert!(
        matches!(spooled_check, Err(SessionFolderError::EditInUse)),
        "{spooled_check:?}"
    );
    store_outbox_edit(
        &folder,
        &path_names,
        0,
        b"W",
        &OutboxEntryState::ChangedOnDesk,
    );
    assert_eq!(folder.shared.spool.describe(&path_names), None);
    let saved_check = folder.check_edit_unchanged(&outbox_entry);
    assert!(
        matches!(saved_check, Err(SessionFolderError::EditInUse)),
        "{saved_check:?}"
    );
    drop(outbox_claim);
    folder.close();
}

#[test]
fn open_removes_the_whole_edit_logs_that_a_killed_process_left() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let whole_edits_path = server_state_folder_path(state_directory.path()).join("whole-edits");
    std::fs::create_dir_all(&whole_edits_path).expect("the old folder is made");
    std::fs::write(whole_edits_path.join("7.data"), b"left over").expect("the old log is made");

    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");

    assert!(!whole_edits_path.exists());
    folder.close();
}

/// Queue one read-ahead call for the block `block_index` of `path_names` at
/// `version-1`, with its claim. No thread takes it: every thread place counts
/// as taken.
fn queue_read_ahead_call(folder: &SessionFolder, path_names: &[String], block_index: u64) {
    let fetch_key = RangeFetchKey {
        path_names: path_names.to_vec(),
        file_version: "version-1".to_string(),
        block_index,
    };
    let mut read_ahead_calls = lock(&folder.shared.read_ahead_calls);
    read_ahead_calls.running_thread_count = MAX_READ_AHEAD_CALL_COUNT;
    lock(&folder.shared.in_flight_range_fetches).insert(fetch_key.clone());
    read_ahead_calls.waiting_calls.push_back(ReadAheadCall {
        fetch_keys: vec![fetch_key],
        byte_count: RANGE_CACHE_BLOCK_BYTE_COUNT,
    });
}

#[test]
fn a_full_read_ahead_queue_drops_its_oldest_call_and_frees_the_blocks() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let old_path = vec!["old.txt".to_string()];
    for block_index in 0..64 {
        queue_read_ahead_call(&folder, &old_path, block_index);
    }

    let new_path = vec!["new.txt".to_string()];
    let file_length_bytes = 100 * RANGE_CACHE_BLOCK_BYTE_COUNT;
    for read_block_index in 0..2 {
        folder.shared.start_read_ahead(
            &new_path,
            "version-1",
            file_length_bytes,
            read_block_index..read_block_index + 1,
        );
    }

    let waiting_blocks: Vec<(String, u64)> = lock(&folder.shared.read_ahead_calls)
        .waiting_calls
        .iter()
        .flat_map(|waiting_call| &waiting_call.fetch_keys)
        .map(|fetch_key| (fetch_key.path_names[0].clone(), fetch_key.block_index))
        .collect();
    let expected_blocks: Vec<(String, u64)> = (1..64)
        .map(|block_index| ("old.txt".to_string(), block_index))
        .chain((2..6).map(|block_index| ("new.txt".to_string(), block_index)))
        .collect();
    assert_eq!(waiting_blocks, expected_blocks);
    let mut claimed_blocks: Vec<(String, u64)> = lock(&folder.shared.in_flight_range_fetches)
        .iter()
        .map(|fetch_key| (fetch_key.path_names[0].clone(), fetch_key.block_index))
        .collect();
    claimed_blocks.sort();
    let mut expected_claims = expected_blocks;
    expected_claims.sort();
    assert_eq!(claimed_blocks, expected_claims);
    folder.close();
}

#[test]
fn a_read_runs_the_waiting_read_ahead_call_that_holds_its_block() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    let path_names = vec!["notes.txt".to_string()];
    let file_length_bytes = 2 * RANGE_CACHE_BLOCK_BYTE_COUNT;
    folder
        .shared
        .ensure_live_connection(Instant::now())
        .expect("the fake desk answers");
    queue_read_ahead_call(&folder, &path_names, 0);
    queue_read_ahead_call(&folder, &path_names, 1);
    let mut read_bytes = vec![0; 4];

    let read_outcome = folder
        .read_version_blocks(
            &FileVersionRange {
                path_names: &path_names,
                file_version: "version-1",
                file_length_bytes,
                byte_range: 0..4,
            },
            &[],
            &mut read_bytes,
            Instant::now(),
        )
        .expect("the read lands");

    assert_eq!(
        read_outcome,
        VersionReadOutcome::Read {
            skipped_ranges: Vec::new()
        }
    );
    assert_eq!(read_bytes, b"bbbb");
    assert_eq!(fake_desk.range_read_count.load(Ordering::SeqCst), 1);
    let waiting_block_indexes: Vec<u64> = lock(&folder.shared.read_ahead_calls)
        .waiting_calls
        .iter()
        .map(|waiting_call| waiting_call.fetch_keys[0].block_index)
        .collect();
    assert_eq!(waiting_block_indexes, [1]);
    folder.close();
}

impl SessionFolder {
    /// Give the file `path_names` an edit that no app finished.
    #[cfg(target_os = "macos")]
    pub(crate) fn write_unfinished_test_edit(&self, path_names: &[String]) {
        self.shared
            .spool
            .write(path_names, "version-1", 4, Some(0o644), 0, b"A")
            .expect("the edit lands");
    }

    /// A folder whose file `notes.txt` has the unfinished edit `Abbb` while its
    /// rename to `renamed.txt` runs. Desk moved the file already, so a read of
    /// its attributes has to wait for the rename. Hands back what keeps that
    /// state, the folder and the entry id of the file.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn open_with_edited_test_file_in_rename(
        state_directory: &Path,
    ) -> (impl Sized, Arc<SessionFolder>, u64) {
        let fake_desk = spawn_fake_desk_with_files(&["renamed.txt"]);
        let folder = Arc::new(open_folder_without_sender(state_directory, &fake_desk));
        let file_entry_id = assign_root_entry_id(&folder, "notes.txt");
        folder
            .shared
            .spool
            .write(
                &["notes.txt".to_string()],
                "version-1",
                4,
                Some(0o644),
                0,
                b"A",
            )
            .expect("the edit lands");
        let held_rename = folder.hold_test_rename("notes.txt", "renamed.txt");
        ((held_rename, fake_desk), folder, file_entry_id)
    }

    /// A folder that sends nothing, whose file `notes.txt` has 4 bytes and an edit
    /// that desk refused with `refusal_reason`. Hands back the desk that serves
    /// it, the folder and the entry id of the file.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn open_with_refused_test_edit(
        state_directory: &Path,
        refusal_reason: SaveRefusalReason,
    ) -> (impl Sized, Arc<SessionFolder>, u64) {
        let fake_desk = spawn_fake_desk("version-1");
        let folder = Arc::new(open_folder_without_sender(state_directory, &fake_desk));
        let file_entry_id = assign_root_entry_id(&folder, "notes.txt");
        store_outbox_edit(
            &folder,
            &["notes.txt".to_string()],
            0,
            b"A",
            &OutboxEntryState::Refused { refusal_reason },
        );
        (fake_desk, folder, file_entry_id)
    }

    /// A folder whose root shows `root_unix_mode`, and holds the file `notes.txt`
    /// and the folder `open` of mode `0o755`. Desk watches no folder, and it
    /// refuses no change. Hands back the desk that serves it, and the folder.
    #[cfg(target_os = "linux")]
    pub(crate) fn open_with_test_root_mode(
        state_directory: &Path,
        root_unix_mode: u32,
    ) -> (impl Sized, Arc<SessionFolder>) {
        let build_folder_attributes = |unix_mode| FileServiceAttributes {
            unix_mode,
            ..build_unwatched_folder().folder_attributes
        };
        let path_attributes = HashMap::from([
            (Vec::new(), Some(build_folder_attributes(root_unix_mode))),
            (
                vec!["open".to_string()],
                Some(build_folder_attributes(0o755)),
            ),
            (
                vec!["notes.txt".to_string()],
                Some(make_file_attributes("version-1", 4, "")),
            ),
        ]);
        let fake_desk = spawn_fake_desk_with_path_attributes("version-1", path_attributes);
        let folder = Arc::new(open_folder_without_sender(state_directory, &fake_desk));
        (fake_desk, folder)
    }

    /// The length that the unfinished edit of `notes.txt` gives the file. `None`
    /// with no such edit.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn read_unfinished_test_edit_length(&self) -> Option<u64> {
        self.shared
            .spool
            .describe(&["notes.txt".to_string()])
            .map(|unfinished_edit| unfinished_edit.logical_length_bytes)
    }

    /// A folder whose file `notes.txt` has 4 bytes, and loses its last 2 bytes
    /// during each read. Hands back the desk that serves it, the folder and the
    /// entry id of the file.
    pub(crate) fn open_with_shrinking_test_file(
        state_directory: &Path,
    ) -> (impl Sized, SessionFolder, u64) {
        let fake_desk = spawn_fake_desk("version-1");
        *lock(&fake_desk.file_changes.short_range_byte_count) = Some(2);
        let folder = SessionFolder::open(state_directory, &make_fake_desk_saved_server(&fake_desk))
            .expect("the folder opens");
        let file_entry_id = folder
            .lookup_entry(ROOT_ENTRY_ID, "notes.txt")
            .expect("the file looks up")
            .entry_id;
        (fake_desk, folder, file_entry_id)
    }

    /// Start a rename in the root folder, which runs until the returned value
    /// drops.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn hold_test_rename(
        &self,
        from_entry_name: &str,
        to_entry_name: &str,
    ) -> impl Sized {
        self.shared
            .start_change(
                FolderChange::Rename {
                    from_path_names: vec![from_entry_name.to_string()],
                    to_path_names: vec![to_entry_name.to_string()],
                },
                ChangeTurn::from_wait_limit(None),
            )
            .map(Some)
            .expect("the rename starts")
    }
}

#[test]
fn a_rename_forgets_the_failed_send_of_an_earlier_rename_once_desk_answers() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    let path_names = vec!["notes.txt".to_string()];
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    store_outbox_edit(
        &folder,
        &path_names,
        0,
        b"A",
        &OutboxEntryState::WaitingToSend,
    );
    folder.shared.outbox.note_every_send_failed();

    let rename_result = folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None);

    assert!(
        matches!(rename_result, Err(SessionFolderError::OutboxEntrySending)),
        "{rename_result:?}"
    );
    assert!(!folder.shared.outbox.has_failed_send_under(&path_names));
    folder.close();
}

/// A folder of `fake_desk` whose sender takes no edit.
fn open_folder_without_sender(state_directory: &Path, fake_desk: &FakeDeskServer) -> SessionFolder {
    let folder = SessionFolder::open(state_directory, &make_fake_desk_saved_server(fake_desk))
        .expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    folder.shared.wake_outbox_sender();
    if let Some(sender_handle) = lock(&folder.shared.sender_thread_handle).take() {
        sender_handle.join().expect("the sender thread ends");
    }
    folder
}

/// Store `block_bytes` as the first cached block of `path_names` at
/// `file_version`.
fn store_first_block(
    folder: &SessionFolder,
    path_names: &[String],
    file_version: &str,
    block_bytes: &[u8],
) {
    folder
        .shared
        .range_cache
        .put_block(path_names, file_version, 0, block_bytes, || 0, |_, _| false)
        .expect("the block stores");
}

/// The first cached block, of 4 bytes, of `path_names` at `file_version`.
fn read_first_block(
    folder: &SessionFolder,
    path_names: &[String],
    file_version: &str,
) -> Option<Vec<u8>> {
    folder
        .shared
        .range_cache
        .read_block(path_names, file_version, 0, 4)
}

/// The version that the local edit of `path_names` started from.
fn read_edit_base_version(folder: &SessionFolder, path_names: &[String]) -> Option<String> {
    folder
        .shared
        .describe_local_edits(path_names)
        .map(|edit| edit.base_version)
}

#[test]
fn a_mode_change_keeps_the_cached_bytes_that_a_waiting_edit_needs() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-9");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let path_names = vec!["notes.txt".to_string()];
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    store_first_block(&folder, &path_names, "version-1", b"bbbb");
    store_outbox_edit(
        &folder,
        &path_names,
        1,
        b"X",
        &OutboxEntryState::ChangedOnDesk,
    );

    let shown_attributes = folder
        .set_unix_mode(entry_id, 0o700, None)
        .expect("the mode is set");

    assert_eq!(
        shown_attributes,
        FileServiceAttributes {
            unix_mode: 0o600,
            ..make_file_attributes("version-2", 4, "")
        }
    );
    assert_eq!(
        read_edit_base_version(&folder, &path_names).as_deref(),
        Some("version-2")
    );
    assert_eq!(read_first_block(&folder, &path_names, "version-1"), None);
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    let snapshot = folder
        .shared
        .outbox
        .snapshot(entry_number)
        .expect("the entry reads");
    let kept_path = state_directory.path().join("kept.txt");
    let mut kept_file = std::fs::File::create(&kept_path).expect("the kept file is made");
    folder
        .copy_whole_edit(&snapshot, &mut kept_file)
        .expect("the cache gives the other bytes");
    assert_eq!(
        std::fs::read(&kept_path).expect("the kept file reads"),
        b"bXbb"
    );
    folder.close();
}

#[test]
fn a_rename_takes_the_cached_bytes_of_an_edit_along() {
    for (desk_version, moved_base_version) in
        [("version-1", "version-2"), ("version-5", "version-1")]
    {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let path_names = vec!["notes.txt".to_string()];
        let moved_path_names = vec!["renamed.txt".to_string()];
        let fake_desk = spawn_fake_desk_with_path_attributes(
            "version-9",
            HashMap::from([(
                path_names.clone(),
                Some(make_file_attributes(desk_version, 4, "")),
            )]),
        );
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let entry_id = folder
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
            .expect("the id assigns");
        store_first_block(&folder, &path_names, "version-1", b"bbbb");
        store_outbox_edit(
            &folder,
            &path_names,
            1,
            b"X",
            &OutboxEntryState::ChangedOnDesk,
        );

        folder
            .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
            .expect("the file is renamed");

        assert_eq!(
            read_edit_base_version(&folder, &moved_path_names).as_deref(),
            Some(moved_base_version)
        );
        assert_eq!(
            read_first_block(&folder, &moved_path_names, moved_base_version).as_deref(),
            Some(b"bbbb".as_slice())
        );
        assert_eq!(read_first_block(&folder, &path_names, "version-1"), None);
        folder.close();
    }
}

#[test]
fn a_folder_rename_takes_the_cached_bytes_of_each_edit_under_it_along() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-9");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let build_path = |folder_name: &str| vec![folder_name.to_string(), "notes.txt".to_string()];
    for folder_name in ["docs", "docs-old"] {
        store_first_block(&folder, &build_path(folder_name), "version-1", b"bbbb");
        store_outbox_edit(
            &folder,
            &build_path(folder_name),
            1,
            b"X",
            &OutboxEntryState::ChangedOnDesk,
        );
    }

    folder.shared.move_cached_edit_bases(
        &PendingRename {
            entry_id: 2,
            new_parent_entry_id: ROOT_ENTRY_ID,
            new_entry_name: "papers".to_string(),
            from_path_names: vec!["docs".to_string()],
            to_path_names: vec!["papers".to_string()],
            replaced_entry_id: None,
            source_attributes: make_file_attributes("folder-version-1", 0, ""),
            replaced_spool_file_numbers: Vec::new(),
            replaced_outbox_entry_numbers: Vec::new(),
        },
        "folder-version-1",
        "folder-version-2",
    );

    assert_eq!(
        ["docs", "papers", "docs-old"].map(|folder_name| read_first_block(
            &folder,
            &build_path(folder_name),
            "version-1"
        )),
        [None, Some(b"bbbb".to_vec()), Some(b"bbbb".to_vec())]
    );
    folder.close();
}

#[test]
fn a_save_moves_the_cached_bytes_only_for_a_newer_edit_of_the_version_it_replaced() {
    for (has_newer_edit, is_saved_over_base, old_block, new_block) in [
        (true, true, None, Some(b"bXbb".to_vec())),
        (true, false, Some(b"bbbb".to_vec()), None),
        (false, true, Some(b"bbbb".to_vec()), None),
    ] {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-9");
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let path_names = vec!["notes.txt".to_string()];
        store_first_block(&folder, &path_names, "version-1", b"bbbb");
        store_outbox_edit(
            &folder,
            &path_names,
            1,
            b"X",
            &OutboxEntryState::WaitingToSend,
        );
        let entry_number = folder.list_outbox_entries()[0].entry_number;
        let snapshot = folder
            .shared
            .outbox
            .snapshot(entry_number)
            .expect("the entry reads");
        if has_newer_edit {
            folder
                .shared
                .spool
                .write(&path_names, "version-1", 4, Some(0o644), 3, b"Q")
                .expect("the newer edit lands");
        }

        finish_outbox_save(
            &folder.shared,
            entry_number,
            &snapshot,
            "version-2",
            is_saved_over_base,
        )
        .expect("the save ends");

        assert_eq!(
            read_edit_base_version(&folder, &path_names).as_deref(),
            has_newer_edit.then_some("version-2")
        );
        assert_eq!(
            [
                read_first_block(&folder, &path_names, "version-1"),
                read_first_block(&folder, &path_names, "version-2"),
            ],
            [old_block, new_block]
        );
        folder.close();
    }
}

#[test]
fn moved_blocks_hold_the_saved_bytes_at_the_new_length_of_the_file() {
    const BLOCK_BYTE_COUNT: usize = RANGE_CACHE_BLOCK_BYTE_COUNT as usize;
    let old_length_bytes = 2 * RANGE_CACHE_BLOCK_BYTE_COUNT + 4;
    let mut extended_block = vec![0; BLOCK_BYTE_COUNT];
    extended_block[..4].copy_from_slice(b"bbbb");
    for (new_length_bytes, new_blocks) in [
        (
            3 * RANGE_CACHE_BLOCK_BYTE_COUNT,
            [
                Some(vec![b'b'; BLOCK_BYTE_COUNT]),
                Some(vec![b'X'; BLOCK_BYTE_COUNT]),
                Some(extended_block),
            ],
        ),
        (2, [Some(b"bb".to_vec()), None, None]),
    ] {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-9");
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let path_names = vec!["notes.txt".to_string()];
        let range_cache = &folder.shared.range_cache;
        for (block_index, block_byte_count) in [(0, BLOCK_BYTE_COUNT), (2, 4)] {
            range_cache
                .put_block(
                    &path_names,
                    "version-1",
                    block_index,
                    &vec![b'b'; block_byte_count],
                    || 0,
                    |_, _| false,
                )
                .expect("the block stores");
        }
        let spool = &folder.shared.spool;
        spool
            .write(
                &path_names,
                "version-1",
                old_length_bytes,
                Some(0o644),
                RANGE_CACHE_BLOCK_BYTE_COUNT,
                &vec![b'X'; BLOCK_BYTE_COUNT],
            )
            .expect("the write lands");
        spool
            .truncate(
                &path_names,
                "version-1",
                old_length_bytes,
                Some(0o644),
                new_length_bytes,
            )
            .expect("the truncate lands");
        spool
            .drain(|finished_write| {
                folder
                    .shared
                    .outbox
                    .merge_finished_write(finished_write, OutboxEntryState::WaitingToSend)
                    .map(|_| ())
                    .map_err(|_| ())
            })
            .map_err(|_| ())
            .expect("the spool drains");
        let snapshot = folder
            .shared
            .outbox
            .snapshot(folder.list_outbox_entries()[0].entry_number)
            .expect("the entry reads");
        let new_version = DeskFileVersion {
            path_names: &path_names,
            file_version: "version-2",
            file_length_bytes: new_length_bytes,
        };

        folder.shared.move_cached_blocks(
            &DeskFileVersion {
                path_names: &path_names,
                file_version: "version-1",
                file_length_bytes: old_length_bytes,
            },
            &new_version,
            Some(&snapshot.finished_write),
        );

        let read_blocks = [0, 1, 2].map(|block_index| {
            range_cache.read_block(
                &path_names,
                "version-2",
                block_index,
                new_version.compute_block_byte_count(block_index),
            )
        });
        assert!(read_blocks == new_blocks, "length {new_length_bytes}");
        assert_eq!(
            range_cache.list_block_indexes(&path_names, "version-1"),
            Vec::<u64>::new()
        );
        folder.close();
    }
}

/// Answer the edit `X` at byte 1 of `notes.txt` with a copy beside the file.
/// `run_during_create` runs while desk makes the copy. Gives how the answer
/// ended.
fn save_copy_while_desk_creates_it(
    folder: &SessionFolder,
    fake_desk: &FakeDeskServer,
    run_during_create: impl FnOnce(),
) -> Result<WaitingEditOutcome, SessionFolderError> {
    store_outbox_edit(
        folder,
        &["notes.txt".to_string()],
        1,
        b"X",
        &OutboxEntryState::ChangedOnDesk,
    );
    let outbox_entry = folder.list_outbox_entries()[0].clone();
    run_during_change(
        fake_desk,
        || folder.send_whole_edit(&outbox_entry, &WaitingEditAnswer::SaveCopy, "laptop"),
        run_during_create,
    )
}

/// Run `change`, and run `run_while_held` while desk holds the answer of its
/// first call that changes an entry. Gives how the change ended.
fn run_during_change<ChangeEnd: Send>(
    fake_desk: &FakeDeskServer,
    change: impl FnOnce() -> ChangeEnd + Send,
    run_while_held: impl FnOnce(),
) -> ChangeEnd {
    let file_changes = &fake_desk.file_changes;
    let started_change_count = file_changes.started_change_count.load(Ordering::SeqCst);
    file_changes.has_held_changes.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let held_changes = HeldChanges(file_changes);
        let change_thread = scope.spawn(change);
        while file_changes.started_change_count.load(Ordering::SeqCst) == started_change_count
            && !change_thread.is_finished()
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        run_while_held();
        drop(held_changes);
        change_thread.join().expect("the change thread ends")
    })
}

#[test]
fn an_answer_holds_no_file_while_desk_creates_the_copy() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let shared = Arc::clone(&folder.shared);
    let mut has_free_files = false;

    let answer_result = save_copy_while_desk_creates_it(&folder, &fake_desk, || {
        let (guard_sender, guard_receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(shared.spool.lock_all_path_guards());
            let _ = guard_sender.send(());
        });
        has_free_files = guard_receiver.recv_timeout(Duration::from_secs(5)).is_ok();
    });

    assert!(has_free_files);
    assert!(
        matches!(answer_result, Ok(WaitingEditOutcome::Applied)),
        "{answer_result:?}"
    );
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(outbox_entries[0].path_names, ["notes (laptop).txt"]);
    assert_eq!(
        *lock(&fake_desk.file_changes.deleted_paths),
        Vec::<Vec<String>>::new()
    );
    folder.close();
}

#[test]
fn an_app_that_writes_during_an_answer_keeps_its_edit() {
    for (written_name, written_version, written_length_bytes, deleted_paths) in [
        (
            "notes.txt",
            "version-1",
            4,
            vec![vec!["notes (laptop).txt".to_string()]],
        ),
        ("notes (laptop).txt", "version-2", 0, Vec::new()),
    ] {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-1");
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let written_path_names = [written_name.to_string()];

        let answer_result = save_copy_while_desk_creates_it(&folder, &fake_desk, || {
            folder
                .shared
                .spool
                .write(
                    &written_path_names,
                    written_version,
                    written_length_bytes,
                    Some(0o644),
                    0,
                    b"Q",
                )
                .expect("the app writes");
        });

        assert!(
            matches!(answer_result, Err(SessionFolderError::EditInUse)),
            "{answer_result:?}"
        );
        assert_eq!(*lock(&fake_desk.file_changes.deleted_paths), deleted_paths);
        assert_eq!(
            folder
                .shared
                .spool
                .describe(&written_path_names)
                .map(|description| description.base_version)
                .as_deref(),
            Some(written_version)
        );
        let outbox_entries = folder.list_outbox_entries();
        assert_eq!(outbox_entries.len(), 1);
        assert_eq!(outbox_entries[0].path_names, ["notes.txt"]);
        assert_eq!(
            outbox_entries[0].outbox_state,
            OutboxEntryState::ChangedOnDesk
        );
        folder.close();
    }
}

#[test]
fn each_of_several_moved_programs_gives_its_execute_bits_to_the_file_at_its_name() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let build_path = |program_number: usize| vec![format!("program-{program_number}")];
    folder.shared.note_moved_program(&build_path(0), 0o755);
    folder.shared.note_moved_program(&build_path(1), 0o700);
    assert_eq!(
        [0, 1, 2].map(
            |program_number| folder.find_moved_execute_bits(&build_path(program_number), 0o644)
        ),
        [0o111, 0o100, 0]
    );

    folder.shared.note_moved_program(&build_path(0), 0o700);
    assert_eq!(folder.find_moved_execute_bits(&build_path(0), 0o644), 0o100);
    assert_eq!(lock(&folder.shared.moved_programs).len(), 2);

    for program_number in 2..=MAX_MOVED_PROGRAM_COUNT {
        folder
            .shared
            .note_moved_program(&build_path(program_number), 0o755);
    }
    assert_eq!(
        lock(&folder.shared.moved_programs).len(),
        MAX_MOVED_PROGRAM_COUNT
    );
    assert_eq!(
        [1, 0, MAX_MOVED_PROGRAM_COUNT].map(
            |program_number| folder.find_moved_execute_bits(&build_path(program_number), 0o644)
        ),
        [0, 0o100, 0o111]
    );
    folder.close();
}

#[test]
fn a_change_with_a_wait_limit_of_0_ends_at_once_while_a_send_runs() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    let path_names = vec!["notes.txt".to_string()];
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .expect("the id assigns");
    store_outbox_edit(
        &folder,
        &path_names,
        1,
        b"X",
        &OutboxEntryState::ChangedOnDesk,
    );
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    let outbox_claim = folder
        .shared
        .outbox
        .claim_entry(entry_number, &OutboxEntryState::ChangedOnDesk)
        .expect("the claim stands");

    let mode_result = folder.set_unix_mode(entry_id, 0o600, Some(Duration::ZERO));

    assert!(
        matches!(mode_result, Err(SessionFolderError::OutboxEntrySending)),
        "{mode_result:?}"
    );
    drop(outbox_claim);
    folder.close();
}

/// How a request that starts during a held change ended.
struct RequestDuringChange<RequestEnd, ChangeEnd> {
    has_ended_during_change: bool,
    request_end: RequestEnd,
    change_end: ChangeEnd,
}

/// Run `request` while desk holds the answer of `change`. The change goes on
/// once the request ends, and after `longest_hold` at most.
fn run_request_during_change<RequestEnd: Send, ChangeEnd: Send>(
    fake_desk: &FakeDeskServer,
    longest_hold: Duration,
    change: impl FnOnce() -> ChangeEnd + Send,
    request: impl FnOnce() -> RequestEnd + Send,
) -> RequestDuringChange<RequestEnd, ChangeEnd> {
    std::thread::scope(|scope| {
        let (end_sender, end_receiver) = std::sync::mpsc::channel();
        let mut early_request_end = None;
        let change_end = run_during_change(fake_desk, change, || {
            scope.spawn(move || {
                let _ = end_sender.send(request());
            });
            early_request_end = end_receiver.recv_timeout(longest_hold).ok();
        });
        RequestDuringChange {
            has_ended_during_change: early_request_end.is_some(),
            request_end: early_request_end
                .unwrap_or_else(|| end_receiver.recv().expect("the request ends")),
            change_end,
        }
    })
}

/// How long a change is held for a request that ends during it.
const LONG_HOLD: Duration = Duration::from_secs(5);

/// How long a change is held for a request that waits for it.
const SHORT_HOLD: Duration = Duration::from_millis(200);

/// A fake desk that holds the files `file_names` at `version-1`, 4 bytes long.
/// Each one has its first name as its identity.
fn spawn_fake_desk_with_files(file_names: &[&str]) -> FakeDeskServer {
    spawn_fake_desk_with_path_attributes(
        "version-1",
        file_names
            .iter()
            .map(|file_name| {
                (
                    vec![file_name.to_string()],
                    Some(make_file_attributes("version-1", 4, file_name)),
                )
            })
            .collect(),
    )
}

fn assign_root_entry_id(folder: &SessionFolder, entry_name: &str) -> u64 {
    folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, entry_name)
        .expect("the id assigns")
}

#[test]
fn work_on_another_file_does_not_wait_for_a_change() {
    type HeldChange = fn(&SessionFolder, u64) -> Result<(), SessionFolderError>;
    let held_changes: [HeldChange; 3] = [
        |folder, entry_id| {
            folder
                .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
                .map(|_| ())
        },
        |folder, entry_id| folder.delete_entry(entry_id, None),
        |folder, entry_id| folder.set_unix_mode(entry_id, 0o600, None).map(|_| ()),
    ];
    for held_change in held_changes {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_files(&["held.txt", "other.txt"]);
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let held_id = assign_root_entry_id(&folder, "held.txt");
        let other_id = assign_root_entry_id(&folder, "other.txt");
        let started_change_count = &fake_desk.file_changes.started_change_count;

        let ended = run_request_during_change(
            &fake_desk,
            LONG_HOLD,
            || held_change(&folder, held_id),
            || {
                folder.lookup_entry(ROOT_ENTRY_ID, "other.txt")?;
                folder.write_file_range(other_id, 0, b"WXYZ")?;
                let mut read_bytes = Vec::new();
                folder.read_file_range(other_id, 0, 4, &mut read_bytes)?;
                Ok::<_, SessionFolderError>(read_bytes)
            },
        );

        assert!(ended.has_ended_during_change);
        assert_eq!(ended.request_end.expect("the requests end"), b"WXYZ");
        ended.change_end.expect("the change ends");
        assert_eq!(started_change_count.load(Ordering::SeqCst), 1);
        folder.close();
    }
}

#[test]
fn two_changes_of_two_files_run_at_one_time() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["first.txt", "second.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let first_id = assign_root_entry_id(&folder, "first.txt");
    let second_id = assign_root_entry_id(&folder, "second.txt");
    let started_change_count = &fake_desk.file_changes.started_change_count;
    let mut has_both_started = false;

    std::thread::scope(|scope| {
        run_during_change(
            &fake_desk,
            || folder.rename_entry(first_id, ROOT_ENTRY_ID, "moved.txt", None),
            || {
                scope.spawn(|| folder.delete_entry(second_id, None));
                let hold_start = Instant::now();
                while !has_both_started && hold_start.elapsed() < LONG_HOLD {
                    has_both_started = started_change_count.load(Ordering::SeqCst) == 2;
                    std::thread::sleep(Duration::from_millis(1));
                }
            },
        )
        .expect("the rename ends");
    });

    assert!(has_both_started);
    assert_eq!(
        *lock(&fake_desk.file_changes.deleted_paths),
        [["second.txt"]]
    );
    folder.close();
}

#[test]
fn a_delete_of_a_file_that_is_renamed_waits_and_deletes_the_new_path() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    let ended = run_request_during_change(
        &fake_desk,
        SHORT_HOLD,
        || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || folder.delete_entry(entry_id, None),
    );

    assert!(!ended.has_ended_during_change);
    ended.change_end.expect("the rename ends");
    ended.request_end.expect("the delete ends");
    assert_eq!(
        *lock(&fake_desk.file_changes.deleted_paths),
        [["renamed.txt"]]
    );
    folder.close();
}

#[test]
fn a_change_with_a_wait_limit_ends_during_a_change_of_the_same_file() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    let ended = run_request_during_change(
        &fake_desk,
        LONG_HOLD,
        || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || folder.delete_entry(entry_id, Some(Duration::from_millis(20))),
    );

    assert!(ended.has_ended_during_change);
    assert!(
        matches!(
            ended.request_end,
            Err(SessionFolderError::OutboxEntrySending)
        ),
        "{:?}",
        ended.request_end
    );
    ended.change_end.expect("the rename ends");
    folder.close();
}

#[test]
fn a_name_in_a_running_rename_answers_after_it_and_keeps_its_id() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    fake_desk
        .file_changes
        .is_rename_applied_first
        .store(true, Ordering::SeqCst);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    let ended = run_request_during_change(
        &fake_desk,
        SHORT_HOLD,
        || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || folder.lookup_entry(ROOT_ENTRY_ID, "renamed.txt"),
    );

    assert!(!ended.has_ended_during_change);
    ended.change_end.expect("the rename ends");
    assert_eq!(
        ended.request_end.expect("the name is found").entry_id,
        entry_id
    );
    folder.close();
}

#[test]
fn a_write_with_a_sync_gives_the_outbox_the_unfinished_edit_and_its_own_bytes() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder
        .write_file_range(entry_id, 0, b"WX")
        .expect("the write lands");
    assert_eq!(folder.list_outbox_entries(), Vec::new());

    folder
        .write_and_sync_file_range(entry_id, 2, b"YZ")
        .expect("the write lands");

    assert!(folder
        .shared
        .spool
        .describe(&["notes.txt".to_string()])
        .is_none());
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(outbox_entries[0].path_names, ["notes.txt"]);
    assert_eq!(
        outbox_entries[0].outbox_state,
        OutboxEntryState::WaitingToSend
    );
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 4, &mut read_bytes)
        .expect("the edit reads");
    assert_eq!(read_bytes, b"WXYZ");
    folder.close();
}

#[test]
fn a_list_and_a_create_wait_for_a_rename_of_a_name_that_they_use() {
    type WaitingRequest = fn(&SessionFolder);
    let waiting_requests: [WaitingRequest; 2] = [
        |folder| {
            let _ = folder.list_folder(ROOT_ENTRY_ID);
        },
        |folder| {
            let _ = folder.create_file(ROOT_ENTRY_ID, "renamed.txt", 0o644);
        },
    ];
    for waiting_request in waiting_requests {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let entry_id = assign_root_entry_id(&folder, "notes.txt");

        let ended = run_request_during_change(
            &fake_desk,
            SHORT_HOLD,
            || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
            || waiting_request(&folder),
        );

        assert!(!ended.has_ended_during_change);
        ended.change_end.expect("the rename ends");
        folder.close();
    }
}

#[test]
fn the_edit_base_change_count_takes_the_changes_of_the_spool_and_of_the_outbox() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let count_at_open = folder.shared.read_edit_base_change_count();

    store_outbox_edit(
        &folder,
        &["notes.txt".to_string()],
        1,
        b"X",
        &OutboxEntryState::ChangedOnDesk,
    );

    assert_eq!(folder.shared.spool.read_base_change_count(), 1);
    assert_eq!(folder.shared.outbox.read_base_change_count(), 1);
    assert_eq!(
        folder.shared.read_edit_base_change_count(),
        count_at_open + 2
    );
    folder.close();
}

#[test]
fn a_request_without_a_free_change_thread_ends_during_the_change_that_it_needs() {
    type BlockedRequest = fn(&SessionFolder, u64) -> Result<(), SessionFolderError>;
    let blocked_requests: [(&str, BlockedRequest); 7] = [
        ("lookup", |folder, _| {
            folder
                .lookup_entry(ROOT_ENTRY_ID, "renamed.txt")
                .map(|_| ())
        }),
        ("list", |folder, _| {
            folder.list_folder(ROOT_ENTRY_ID).map(|_| ())
        }),
        ("create", |folder, _| {
            folder
                .create_file(ROOT_ENTRY_ID, "renamed.txt", 0o644)
                .map(|_| ())
        }),
        ("write", |folder, replaced_id| {
            folder.write_file_range(replaced_id, 0, b"WXYZ")
        }),
        ("write and sync", |folder, replaced_id| {
            folder.write_and_sync_file_range(replaced_id, 0, b"WXYZ")
        }),
        ("truncate", |folder, replaced_id| {
            folder.truncate_file(replaced_id, 0)
        }),
        ("sync", |folder, replaced_id| folder.sync_file(replaced_id)),
    ];
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt", "renamed.txt"]);
    let folder = Arc::new(open_folder_without_sender(
        state_directory.path(),
        &fake_desk,
    ));
    let moved_id = assign_root_entry_id(&folder, "notes.txt");
    let replaced_id = assign_root_entry_id(&folder, "renamed.txt");
    let change_threads = ChangeThreads::default();
    let thread_gate = Arc::new(Mutex::new(()));
    let closed_gate = lock(&thread_gate);
    for _ in 0..MAX_CHANGE_THREAD_COUNT {
        let thread_gate = Arc::clone(&thread_gate);
        change_threads.run(None, move |_| drop(lock(&thread_gate)));
    }

    let ended = run_request_during_change(
        &fake_desk,
        LONG_HOLD,
        || folder.rename_entry(moved_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || {
            blocked_requests.map(|(request_name, blocked_request)| {
                let (end_sender, end_receiver) = std::sync::mpsc::channel();
                let request_folder = Arc::clone(&folder);
                change_threads.run(None, move |_| {
                    let _ = end_sender.send(blocked_request(&request_folder, replaced_id));
                });
                (request_name, end_receiver.recv().expect("the request ends"))
            })
        },
    );

    assert!(ended.has_ended_during_change);
    for (request_name, request_end) in ended.request_end {
        assert!(
            matches!(request_end, Err(SessionFolderError::OutboxEntrySending)),
            "{request_name}: {request_end:?}"
        );
    }
    ended.change_end.expect("the rename ends");
    drop(closed_gate);
    folder.close();
}

#[test]
fn a_file_that_desk_renamed_before_its_answer_is_read_at_the_new_path() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    fake_desk
        .file_changes
        .is_rename_applied_first
        .store(true, Ordering::SeqCst);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    let ended = run_request_during_change(
        &fake_desk,
        SHORT_HOLD,
        || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || folder.read_entry_attributes(entry_id),
    );

    assert!(!ended.has_ended_during_change);
    ended.change_end.expect("the rename ends");
    assert_eq!(
        ended
            .request_end
            .expect("the attributes read")
            .entry_identity_key,
        "notes.txt"
    );
    folder.close();
}

#[test]
fn an_edit_during_a_rename_moves_with_the_file_and_is_not_sent_to_the_old_path() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    let ended = run_request_during_change(
        &fake_desk,
        LONG_HOLD,
        || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || {
            folder.write_file_range(entry_id, 0, b"WXYZ")?;
            folder.sync_file(entry_id)?;
            let outbox_entry = folder.list_outbox_entries()[0].clone();
            send_one_outbox_entry(&folder.shared, outbox_entry.entry_number)?;
            Ok::<_, SessionFolderError>(outbox_entry.path_names)
        },
    );

    assert!(ended.has_ended_during_change);
    assert_eq!(ended.request_end.expect("the edit lands"), ["notes.txt"]);
    ended.change_end.expect("the rename ends");
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(outbox_entries[0].path_names, ["renamed.txt"]);
    assert_eq!(
        outbox_entries[0].outbox_state,
        OutboxEntryState::WaitingToSend
    );
    assert_eq!(
        read_edit_base_version(&folder, &["renamed.txt".to_string()]).as_deref(),
        Some("version-2")
    );
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 4, &mut read_bytes)
        .expect("the edit reads");
    assert_eq!(read_bytes, b"WXYZ");
    folder.close();
}

#[test]
fn a_write_to_a_file_that_goes_waits_and_finds_no_file() {
    type EndingChange = fn(&SessionFolder, u64, u64) -> Result<(), SessionFolderError>;
    let ending_changes: [EndingChange; 2] = [
        |folder, ended_id, _| folder.delete_entry(ended_id, None),
        |folder, _, source_id| {
            folder
                .rename_entry(source_id, ROOT_ENTRY_ID, "ended.txt", None)
                .map(|_| ())
        },
    ];
    for ending_change in ending_changes {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_files(&["ended.txt", "source.txt"]);
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let ended_id = assign_root_entry_id(&folder, "ended.txt");
        let source_id = assign_root_entry_id(&folder, "source.txt");

        let ended = run_request_during_change(
            &fake_desk,
            SHORT_HOLD,
            || ending_change(&folder, ended_id, source_id),
            || folder.write_file_range(ended_id, 0, b"WXYZ"),
        );

        assert!(!ended.has_ended_during_change);
        ended.change_end.expect("the change ends");
        assert!(
            matches!(ended.request_end, Err(SessionFolderError::StaleEntryId)),
            "{:?}",
            ended.request_end
        );
        assert!(folder
            .shared
            .spool
            .describe(&["ended.txt".to_string()])
            .is_none());
        folder.close();
    }
}

#[test]
fn a_rename_whose_connection_ends_takes_place_once() {
    for lost_answer in [
        LostAnswer::LinkEnds,
        LostAnswer::LinkEndsBeforeChange,
        LostAnswer::LinkEndsAndRenameRunsLate,
    ] {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let entry_id = assign_root_entry_id(&folder, "notes.txt");
        *lock(&fake_desk.file_changes.lost_answer) = Some(lost_answer);

        folder
            .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
            .expect("the rename takes place");

        assert_eq!(
            *lock(&fake_desk.file_changes.renamed_paths),
            [(
                vec!["notes.txt".to_string()],
                vec!["renamed.txt".to_string()]
            )]
        );
        assert_eq!(
            folder
                .shared
                .resolve_entry_path_names(entry_id)
                .expect("the path resolves"),
            ["renamed.txt"]
        );
        assert!(!folder.shared.running_changes.has_unsettled_rename());
        assert!(!folder.shared.find_pending_rename_path(1).exists());
        folder.close();
    }
}

#[test]
fn a_delete_whose_connection_ends_after_it_took_place_succeeds() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    *lock(&fake_desk.file_changes.lost_answer) = Some(LostAnswer::LinkEnds);

    folder
        .delete_entry(entry_id, None)
        .expect("the delete took place");

    assert_eq!(
        *lock(&fake_desk.file_changes.deleted_paths),
        [["notes.txt"]]
    );
    assert!(matches!(
        folder.shared.resolve_entry_path_names(entry_id),
        Err(SessionFolderError::StaleEntryId)
    ));
    folder.close();
}

/// Rename `notes.txt` to `renamed.txt` on a desk that runs the rename and does
/// not answer it. Gives the id of the file.
fn rename_without_answer(folder: &SessionFolder, fake_desk: &FakeDeskServer) -> u64 {
    let entry_id = assign_root_entry_id(folder, "notes.txt");
    *lock(&fake_desk.file_changes.lost_answer) = Some(LostAnswer::StreamEnds);
    let rename_result = folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None);
    assert!(
        matches!(rename_result, Err(SessionFolderError::Unreachable)),
        "{rename_result:?}"
    );
    entry_id
}

#[test]
fn a_rename_without_an_answer_is_settled_by_the_next_request_for_its_name() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = rename_without_answer(&folder, &fake_desk);
    assert!(folder.shared.running_changes.has_unsettled_rename());
    assert!(folder.shared.find_pending_rename_path(1).exists());

    let found_entry = folder
        .lookup_entry(ROOT_ENTRY_ID, "renamed.txt")
        .expect("the new name is found");

    assert_eq!(found_entry.entry_id, entry_id);
    assert!(!folder.shared.running_changes.has_unsettled_rename());
    assert!(!folder.shared.find_pending_rename_path(1).exists());
    folder.close();
}

#[test]
fn a_rename_without_an_answer_is_settled_with_no_request() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    let entry_id = rename_without_answer(&folder, &fake_desk);

    let wait_start = Instant::now();
    let find_path = || {
        folder
            .shared
            .resolve_entry_path_names(entry_id)
            .expect("the path resolves")
    };
    while find_path() != ["renamed.txt"] && wait_start.elapsed() < LONG_HOLD {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(find_path(), ["renamed.txt"]);
    folder.close();
}

#[test]
fn an_open_settles_every_pending_rename() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["moved.txt", "stays.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_ids = [("first.txt", "moved.txt"), ("stays.txt", "never.txt")].map(
        |(entry_name, new_entry_name)| {
            let entry_id = assign_root_entry_id(&folder, entry_name);
            let identity_key = if entry_name == "first.txt" {
                "moved.txt"
            } else {
                "stays.txt"
            };
            let pending_rename = PendingRename {
                entry_id,
                new_parent_entry_id: ROOT_ENTRY_ID,
                new_entry_name: new_entry_name.to_string(),
                from_path_names: vec![entry_name.to_string()],
                to_path_names: vec![new_entry_name.to_string()],
                replaced_entry_id: None,
                source_attributes: make_file_attributes("version-1", 4, identity_key),
                replaced_spool_file_numbers: Vec::new(),
                replaced_outbox_entry_numbers: Vec::new(),
            };
            write_pending_rename(
                &folder.shared.find_pending_rename_path(entry_id),
                &pending_rename,
            )
            .expect("the pending rename writes");
            entry_id
        },
    );
    let pending_renames_folder_path = folder
        .shared
        .state_folder_path
        .join(PENDING_RENAMES_FOLDER_NAME);
    folder.close();
    drop(folder);

    let reopened = open_folder_without_sender(state_directory.path(), &fake_desk);

    assert_eq!(
        entry_ids.map(|entry_id| {
            reopened
                .shared
                .resolve_entry_path_names(entry_id)
                .expect("the path resolves")
        }),
        [["moved.txt"], ["stays.txt"]]
    );
    assert_eq!(
        std::fs::read_dir(&pending_renames_folder_path)
            .expect("the folder reads")
            .count(),
        0
    );
    reopened.close();
}

#[test]
fn a_file_that_became_shorter_during_a_read_gives_no_byte_past_its_new_end() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let path_names = vec!["notes.txt".to_string()];
    let mut read_bytes = b"kept".to_vec();

    *lock(&fake_desk.file_changes.short_range_byte_count) = Some(2);
    folder
        .read_present_range(&path_names, 0, 4, &mut read_bytes, Instant::now())
        .expect("the shorter range reads");
    assert_eq!(read_bytes, b"keptbb");

    *lock(&fake_desk.file_changes.short_range_byte_count) = None;
    folder
        .read_present_range(&path_names, 0, 4, &mut read_bytes, Instant::now())
        .expect("the whole range reads");
    assert_eq!(read_bytes, b"keptbbbbbb");
    folder.close();
}

#[test]
fn an_unmount_keeps_the_cached_blocks_that_a_waiting_edit_started_from_and_no_other() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let edited_path = vec!["edited.txt".to_string()];
    let other_path = vec!["other.txt".to_string()];
    store_first_block(&folder, &edited_path, "version-1", b"base");
    store_first_block(&folder, &edited_path, "version-0", b"old!");
    store_first_block(&folder, &other_path, "version-1", b"read");
    folder
        .shared
        .spool
        .write(&edited_path, "version-1", 4, Some(0o644), 0, b"X")
        .expect("the edit lands");
    folder.unmount().expect("the folder unmounts");
    drop(folder);

    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    assert_eq!(
        read_first_block(&folder, &edited_path, "version-1"),
        Some(b"base".to_vec())
    );
    assert_eq!(read_first_block(&folder, &edited_path, "version-0"), None);
    assert_eq!(read_first_block(&folder, &other_path, "version-1"), None);

    let entry_number = folder.list_outbox_entries()[0].entry_number;
    folder
        .shared
        .outbox
        .remove_entry(entry_number)
        .expect("the edit goes");
    folder.unmount().expect("the folder unmounts again");
    assert_eq!(
        sorted_entry_names(folder.state_folder_path()),
        ["format", "outbox"]
    );
}

#[test]
fn a_new_file_has_the_mode_of_the_first_file_and_the_owner_can_edit_it() {
    for (base_unix_mode, new_unix_mode) in [
        (None, 0o600),
        (Some(0o600), 0o600),
        (Some(0o644), 0o644),
        (Some(0o755), 0o755),
        (Some(0o444), 0o644),
        (Some(0o4755), 0o755),
    ] {
        assert_eq!(compute_new_file_mode(base_unix_mode), new_unix_mode);
    }
}
