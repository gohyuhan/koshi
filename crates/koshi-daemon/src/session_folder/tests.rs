//! Tests for opening a session folder: the fingerprint refusal,
//! the format gate, private modes, the torn-fetch store decision,
//! and the drive-machine root listing builder.

use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::SystemTime;

use koshi_ipc::file_service::{
    write_file_service_record, EntryChangeKind, EntryTime, FileServiceAnswer,
    FileServiceAttributes, FileServiceCall, FileServiceStreamKind, NumberedAnswer,
};
use koshi_ipc::forward_stream::{
    CallStreamHandler, ForwardStreamEngine, ForwardStreamRole, StreamSocket, StreamUrgency,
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

use super::outbox::DeskMayHold;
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
        access_end: None,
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

/// Write one answer record with the answer number 0.
fn write_answer_record(stream_socket: &mut StreamSocket, answer: FileServiceAnswer) {
    let numbered_answer = NumberedAnswer {
        answer_number: 0,
        answer,
    };
    let _ = write_file_service_record(stream_socket, &numbered_answer);
}

/// Lose the answer of a change that took place.
fn end_answer(lost_answer: LostAnswer, stream_socket: &mut StreamSocket, link_socket: &TcpStream) {
    if lost_answer == LostAnswer::AnswerIsMalformed {
        write_answer_record(
            stream_socket,
            FileServiceAnswer::Roots {
                root_path_name_lists: Vec::new(),
            },
        );
    } else {
        let _ = link_socket.shutdown(std::net::Shutdown::Both);
    }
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

/// A regular file as desk gave it before any connection stood.
fn make_answered_file(file_version: &str, file_length_bytes: u64) -> AnsweredFile {
    AnsweredFile {
        attributes: make_file_attributes(file_version, file_length_bytes, ""),
        connection_generation: 0,
        started: 0,
    }
}

/// How the fake desk loses the answer of one rename or delete.
#[derive(Clone, Copy, PartialEq)]
enum LostAnswer {
    /// The change takes place. The connection stands, and the answer cannot be
    /// read.
    AnswerIsMalformed,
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
    /// Each attribute read, save, delete and rename, in order, such as
    /// `delete notes.txt`.
    calls: Mutex<Vec<String>>,
    /// How the next create, rename or delete loses its answer. A create whose
    /// answer is lost leaves an empty file, which `created_file` records, and
    /// each create after it is refused with `Exists`.
    lost_answer: Mutex<Option<LostAnswer>>,
    /// The create request id and the path of the create whose answer was lost.
    /// A create or a `FindCreatedFile` with that id and path gives the file
    /// while its version is `created-version`.
    created_file: Mutex<Option<(CreateRequestId, Vec<String>)>>,
    /// The create request id of each create call, in order.
    create_request_ids: Mutex<Vec<CreateRequestId>>,
    late_rename: Mutex<Option<LateRename>>,
    renamed_paths: Mutex<Vec<(Vec<String>, Vec<String>)>>,
    deleted_paths: Mutex<Vec<Vec<String>>>,
    /// How many bytes of each range come from the file. The rest are zero bytes,
    /// and the file has another version after them. `None` while each range is
    /// whole.
    short_range_byte_count: Mutex<Option<u64>>,
    /// Why each create of a file is refused. `None` while each one takes place.
    create_refusal: Mutex<Option<FileServiceRefusal>>,
    /// Why each attribute change is refused. `None` while each one takes place.
    attributes_refusal: Mutex<Option<FileServiceRefusal>>,
    /// The version that each attribute change gives. `None` while it is
    /// `version-2`.
    attributes_version: Mutex<Option<String>>,
    /// The version that each attribute change names.
    attributes_known_versions: Mutex<Vec<Option<String>>>,
    /// The folder of each listing call, and whether the call asks for its
    /// subfolders.
    listed_folders: Mutex<Vec<(Vec<String>, bool)>>,
    /// The paths of each small files call.
    small_file_calls: Mutex<Vec<Vec<Vec<String>>>>,
    /// The answer ends after this many files of a small files call. `None`
    /// while each call gets its whole answer.
    answered_small_file_count: Mutex<Option<usize>>,
    /// How long desk takes before the first answer of a small files call.
    small_file_answer_delay: Mutex<Duration>,
}

/// The attributes at `path_names` of the fake desk when the create
/// `create_request_id` made the file there ([`FakeDeskChanges::created_file`])
/// and its version is still `created-version`, or `None`.
fn find_fake_created_file(
    file_changes: &FakeDeskChanges,
    path_attributes: &Mutex<HashMap<Vec<String>, Option<FileServiceAttributes>>>,
    create_request_id: CreateRequestId,
    path_names: &[String],
) -> Option<FileServiceAttributes> {
    let is_created_path = lock(&file_changes.created_file).as_ref()
        == Some(&(create_request_id, path_names.to_vec()));
    if !is_created_path {
        return None;
    }
    lock(path_attributes)
        .get(path_names)
        .cloned()
        .flatten()
        .filter(|attributes| attributes.file_version == "created-version")
}

impl FakeDeskChanges {
    fn note_call(&self, call_name: &str, path_names: &[String]) {
        lock(&self.calls).push(format!("{call_name} {}", path_names.join("/")));
    }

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

/// Why the fake desk refuses a change of the entry `path_names`, which must be at
/// `named_version`. Nothing is refused on a desk that names no entry.
fn find_version_refusal(
    path_attributes: &Mutex<HashMap<Vec<String>, Option<FileServiceAttributes>>>,
    path_names: &[String],
    named_version: Option<&str>,
) -> Option<FileServiceRefusal> {
    let path_attributes = lock(path_attributes);
    if path_attributes.is_empty() {
        return None;
    }
    match path_attributes.get(path_names).cloned().flatten() {
        None => Some(FileServiceRefusal::NotFound),
        Some(attributes) => named_version
            .is_some_and(|named_version| named_version != attributes.file_version)
            .then_some(FileServiceRefusal::Changed),
    }
}

/// The top folder of the fake desk that is on another disk: a rename into it
/// is refused with `CrossDevice`.
const OTHER_DISK_FOLDER_NAME: &str = "other-disk";

/// Why the fake desk refuses a rename to `to_path_names` that replaces the entry
/// at `replaced_version`. A rename into [`OTHER_DISK_FOLDER_NAME`] gets
/// `CrossDevice`.
fn find_rename_refusal(
    path_attributes: &Mutex<HashMap<Vec<String>, Option<FileServiceAttributes>>>,
    from_path_names: &[String],
    to_path_names: &[String],
    replaced_version: Option<&str>,
    source_identity_key: Option<&str>,
) -> Option<FileServiceRefusal> {
    if let Some(refusal) = find_version_refusal(path_attributes, from_path_names, None) {
        return Some(refusal);
    }
    let path_attributes = lock(path_attributes);
    let source_attributes = path_attributes.get(from_path_names)?.as_ref()?;
    if source_identity_key.is_some_and(|key| key != source_attributes.entry_identity_key) {
        return Some(FileServiceRefusal::Changed);
    }
    if to_path_names.first().map(String::as_str) == Some(OTHER_DISK_FOLDER_NAME) {
        return Some(FileServiceRefusal::CrossDevice);
    }
    let replaced_attributes = path_attributes.get(to_path_names).cloned().flatten();
    match (replaced_attributes, replaced_version) {
        (None, None) => None,
        (None, Some(_)) => Some(FileServiceRefusal::NotFound),
        (Some(_), None) => Some(FileServiceRefusal::Exists),
        (Some(attributes), Some(replaced_version)) => {
            (attributes.file_version != replaced_version).then_some(FileServiceRefusal::Changed)
        }
    }
}

/// The path of each file that a small files call names.
fn list_small_file_paths(folders: &[SmallFilesOfFolder]) -> Vec<Vec<String>> {
    folders
        .iter()
        .flat_map(|folder| {
            folder.file_names.iter().map(|file_name| {
                let mut path_names = folder.folder_path_names.clone();
                path_names.push(file_name.clone());
                path_names
            })
        })
        .collect()
}

/// Answer one file of a small files call: as many `b` bytes as its attributes say,
/// at their version. A file with no attributes is not found.
fn write_small_file_answer(
    stream_socket: &mut StreamSocket,
    file_attributes: Option<FileServiceAttributes>,
) {
    let Some(file_attributes) = file_attributes else {
        write_answer_record(
            stream_socket,
            FileServiceAnswer::Refused {
                refusal: FileServiceRefusal::NotFound,
            },
        );
        return;
    };
    let byte_count = file_attributes.file_length_bytes;
    write_answer_record(
        stream_socket,
        FileServiceAnswer::RangeHead {
            file_version: file_attributes.file_version.clone(),
            byte_count,
        },
    );
    let _ = std::io::Write::write_all(stream_socket, &vec![b'b'; byte_count as usize]);
    write_answer_record(
        stream_socket,
        FileServiceAnswer::RangeTrailer {
            file_version: file_attributes.file_version,
            file_byte_count: byte_count,
        },
    );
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
    first_refusal: Arc<Mutex<Option<RemoteServerFrame>>>,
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
    if let Some(refusal_frame) = lock(&first_refusal).take() {
        let _ = frame_writer.send(&refusal_frame);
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
            FileServiceStreamKind::Call { call } => {
                let call_range_read_count = Arc::clone(&range_read_count);
                let call_range_version = Arc::clone(&range_version);
                let call_path_attributes = Arc::clone(&path_attributes);
                let call_file_changes = Arc::clone(&file_changes);
                let call_link_socket = Arc::clone(&link_socket);
                std::thread::spawn(move || {
                    match call {
                        FileServiceCall::ListRoots => {
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::Roots {
                                    root_path_name_lists: vec![Vec::new()],
                                },
                            );
                        }
                        FileServiceCall::Rename {
                            from_path_names,
                            to_path_names,
                            replaced_version,
                            source_identity_key,
                        } => {
                            call_file_changes.note_call("rename", &from_path_names);
                            if let Some(refusal) = find_rename_refusal(
                                &call_path_attributes,
                                &from_path_names,
                                &to_path_names,
                                replaced_version.as_deref(),
                                source_identity_key.as_deref(),
                            ) {
                                write_answer_record(
                                    &mut stream_socket,
                                    FileServiceAnswer::Refused { refusal },
                                );
                                return;
                            }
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
                                end_answer(lost_answer, &mut stream_socket, &call_link_socket);
                                return;
                            }
                            let entry_name = to_path_names.last().cloned().unwrap_or_default();
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::Attributes {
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
                            call_file_changes.note_call("read", &path_names);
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
                                        write_answer_record(
                                            &mut stream_socket,
                                            FileServiceAnswer::Attributes {
                                                entry_name,
                                                attributes,
                                                parent_folder: Some(Box::new(parent_folder)),
                                            },
                                        );
                                    }
                                    None => {
                                        write_answer_record(
                                            &mut stream_socket,
                                            FileServiceAnswer::Refused {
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
                                write_answer_record(
                                    &mut stream_socket,
                                    FileServiceAnswer::Attributes {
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
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::RangeHead {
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
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::RangeTrailer {
                                    file_version: match short_range_byte_count {
                                        Some(_) => "shorter-version".to_string(),
                                        None => version,
                                    },
                                    file_byte_count,
                                },
                            );
                        }
                        FileServiceCall::ListFolder {
                            path_names,
                            should_include_subfolders,
                            ..
                        } => {
                            lock(&call_file_changes.listed_folders)
                                .push((path_names, should_include_subfolders));
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::Refused {
                                    refusal: FileServiceRefusal::TooManyEntries,
                                },
                            );
                        }
                        FileServiceCall::ReadSmallFiles { folders } => {
                            let file_paths = list_small_file_paths(&folders);
                            lock(&call_file_changes.small_file_calls).push(file_paths.clone());
                            let answered_file_count =
                                *lock(&call_file_changes.answered_small_file_count);
                            let answer_delay = *lock(&call_file_changes.small_file_answer_delay);
                            std::thread::sleep(answer_delay);
                            for file_path in file_paths
                                .iter()
                                .take(answered_file_count.unwrap_or(usize::MAX))
                            {
                                let file_attributes = lock(&call_path_attributes)
                                    .get(file_path)
                                    .cloned()
                                    .flatten();
                                write_small_file_answer(&mut stream_socket, file_attributes);
                            }
                        }
                        FileServiceCall::CreateFolder { path_names, .. } => {
                            call_file_changes.note_call("create folder", &path_names);
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::FolderCreated {
                                    folder: make_watched_folder(),
                                },
                            );
                        }
                        FileServiceCall::CreateFile {
                            path_names,
                            create_request_id,
                            ..
                        } => {
                            call_file_changes.note_call("create", &path_names);
                            call_file_changes.hold_change();
                            lock(&call_file_changes.create_request_ids).push(create_request_id);
                            if let Some(created_attributes) = find_fake_created_file(
                                &call_file_changes,
                                &call_path_attributes,
                                create_request_id,
                                &path_names,
                            ) {
                                write_answer_record(
                                    &mut stream_socket,
                                    FileServiceAnswer::Attributes {
                                        entry_name: path_names.last().cloned().unwrap_or_default(),
                                        attributes: created_attributes,
                                        parent_folder: None,
                                    },
                                );
                                return;
                            }
                            let create_refusal = lock(&call_file_changes.create_refusal).clone();
                            if let Some(refusal) = create_refusal {
                                write_answer_record(
                                    &mut stream_socket,
                                    FileServiceAnswer::Refused { refusal },
                                );
                                return;
                            }
                            let created_attributes = make_file_attributes("created-version", 0, "");
                            if let Some(lost_answer) = lock(&call_file_changes.lost_answer).take() {
                                *lock(&call_file_changes.created_file) =
                                    Some((create_request_id, path_names.clone()));
                                lock(&call_path_attributes)
                                    .insert(path_names, Some(created_attributes));
                                *lock(&call_file_changes.create_refusal) =
                                    Some(FileServiceRefusal::Exists);
                                end_answer(lost_answer, &mut stream_socket, &call_link_socket);
                                return;
                            }
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::Attributes {
                                    entry_name: path_names.last().cloned().unwrap_or_default(),
                                    attributes: created_attributes,
                                    parent_folder: None,
                                },
                            );
                        }
                        FileServiceCall::WriteSessionFile {
                            path_names,
                            base_version,
                            file_length_bytes,
                            ..
                        } => {
                            call_file_changes.note_call("save", &path_names);
                            let answer = match find_version_refusal(
                                &call_path_attributes,
                                &path_names,
                                Some(&base_version),
                            ) {
                                Some(refusal) => FileServiceAnswer::Refused { refusal },
                                None => FileServiceAnswer::Saved {
                                    attributes: make_file_attributes(
                                        "version-2",
                                        file_length_bytes,
                                        "",
                                    ),
                                },
                            };
                            write_answer_record(&mut stream_socket, answer);
                        }
                        FileServiceCall::Delete {
                            path_names,
                            deleted_version,
                        } => {
                            call_file_changes.note_call("delete", &path_names);
                            if let Some(refusal) = find_version_refusal(
                                &call_path_attributes,
                                &path_names,
                                deleted_version.as_deref(),
                            ) {
                                write_answer_record(
                                    &mut stream_socket,
                                    FileServiceAnswer::Refused { refusal },
                                );
                                return;
                            }
                            call_file_changes.hold_change();
                            if let Some(attributes) =
                                lock(&call_path_attributes).get_mut(&path_names)
                            {
                                *attributes = None;
                            }
                            lock(&call_file_changes.deleted_paths).push(path_names);
                            if let Some(lost_answer) = lock(&call_file_changes.lost_answer).take() {
                                end_answer(lost_answer, &mut stream_socket, &call_link_socket);
                                return;
                            }
                            write_answer_record(&mut stream_socket, FileServiceAnswer::Deleted);
                        }
                        FileServiceCall::SetAttributes {
                            unix_mode,
                            known_version,
                            ..
                        } => {
                            call_file_changes.hold_change();
                            lock(&call_file_changes.attributes_known_versions)
                                .push(known_version.clone());
                            let attributes_refusal =
                                lock(&call_file_changes.attributes_refusal).clone();
                            let answer = match attributes_refusal {
                                Some(refusal) => FileServiceAnswer::Refused { refusal },
                                None => FileServiceAnswer::AttributesSet {
                                    attributes: FileServiceAttributes {
                                        unix_mode: unix_mode.unwrap_or(0o644),
                                        ..make_file_attributes(
                                            lock(&call_file_changes.attributes_version)
                                                .as_deref()
                                                .unwrap_or("version-2"),
                                            4,
                                            "",
                                        )
                                    },
                                    replaced_version: Some(
                                        known_version.unwrap_or_else(|| "version-1".to_string()),
                                    ),
                                },
                            };
                            write_answer_record(&mut stream_socket, answer);
                        }
                        FileServiceCall::FindCreatedFile {
                            path_names,
                            create_request_id,
                        } => {
                            call_file_changes.note_call("find created", &path_names);
                            let answer = match find_fake_created_file(
                                &call_file_changes,
                                &call_path_attributes,
                                create_request_id,
                                &path_names,
                            ) {
                                Some(created_attributes) => FileServiceAnswer::Attributes {
                                    entry_name: path_names.last().cloned().unwrap_or_default(),
                                    attributes: created_attributes,
                                    parent_folder: None,
                                },
                                None => FileServiceAnswer::Refused {
                                    refusal: FileServiceRefusal::NotFound,
                                },
                            };
                            write_answer_record(&mut stream_socket, answer);
                        }
                        _ => {
                            write_answer_record(
                                &mut stream_socket,
                                FileServiceAnswer::Refused {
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
/// `first_refusal`, and admits every later one. `None` admits every one.
fn spawn_fake_desk_with_first_refusal(
    range_version: &str,
    path_attributes: HashMap<Vec<String>, Option<FileServiceAttributes>>,
    first_refusal: Option<RemoteServerFrame>,
) -> FakeDeskServer {
    let first_refusal = Arc::new(Mutex::new(first_refusal));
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
                    let connection_first_refusal = Arc::clone(&first_refusal);
                    let connection_file_changes = Arc::clone(&thread_file_changes);
                    std::thread::spawn(move || {
                        serve_fake_desk_connection(
                            socket,
                            connection_server_config,
                            connection_range_read_count,
                            connection_range_version,
                            connection_path_attributes,
                            connection_first_refusal,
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
        access_end: None,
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
    kept.set_current_connection(1, Arc::default());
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
        last_answer_number: 0,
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
        kept_entries.set_current_connection(1, Arc::default());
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
        .drain(
            |_| true,
            |finished_write| {
                folder
                    .shared
                    .outbox
                    .merge_finished_write(finished_write, OutboxEntryState::WaitingToSend)
                    .map(|_| ())
                    .map_err(|_| ())
            },
        )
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
    lock(&folder.shared.kept_entries).store_changed_attributes(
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
    lock(&folder.shared.kept_entries).store_changed_attributes(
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
        classify_call_failure(FileServiceCallError::CallTimedOut),
        CallFailure::FailCall(SessionFolderError::Unreachable)
    ));
    for not_sent_reason in [
        CallNotSentReason::SlotWaitTimedOut,
        CallNotSentReason::StreamLimitReached,
    ] {
        assert!(matches!(
            classify_call_failure(FileServiceCallError::NotSent(not_sent_reason)),
            CallFailure::FailCall(SessionFolderError::Unreachable)
        ));
    }
}

#[test]
fn an_ended_connection_ends_the_connection() {
    assert!(matches!(
        classify_call_failure(FileServiceCallError::ConnectionEnded),
        CallFailure::EndConnection
    ));
    assert!(matches!(
        classify_call_failure(FileServiceCallError::NotSent(
            CallNotSentReason::ConnectionEnded
        )),
        CallFailure::EndConnection
    ));
}

#[test]
fn refused_call_fails_with_the_exact_refusal() {
    assert!(matches!(
        classify_call_failure(FileServiceCallError::Refused(FileServiceRefusal::NotFound)),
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
    assert!(matches!(
        classify_root_kind_failure(&FileServiceCallError::NotSent(
            CallNotSentReason::ConnectionEnded
        )),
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
fn a_change_goes_into_the_outbox_when_its_dial_finds_no_desk() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open(state_directory.path(), &server).expect("the folder opens");
    let expired = Instant::now() - UNREACHABLE_READ_WAIT_DURATION;
    let path_names = vec!["new.md".to_string()];

    let mut queue_call_count = 0;
    let change_route = folder.shared.route_change(&[&path_names], expired, || {
        queue_call_count += 1;
        Ok((queue_call_count == 2).then_some("queued"))
    });
    assert!(matches!(change_route, Ok(ChangeRoute::Outbox("queued"))));
    assert_eq!(queue_call_count, 2);

    let change_route = folder
        .shared
        .route_change::<()>(&[&path_names], expired, || Ok(None));
    assert!(matches!(change_route, Err(SessionFolderError::Unreachable)));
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
fn a_folder_with_a_waiting_edit_answers_at_once_while_the_dial_of_desk_fails() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = SavedServer {
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:1".to_string()),
        ..make_saved_server(Some(TEST_FINGERPRINT.to_string()))
    };
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    stop_outbox_sender(&folder);
    store_outbox_edit(
        &folder,
        &["notes.txt".to_string()],
        1,
        b"X",
        &OutboxEntryState::WaitingToSend,
    );
    let started_at = Instant::now();

    let root_attributes = folder
        .read_entry_attributes(ROOT_ENTRY_ID)
        .expect("the root answers");
    let listing = folder.list_folder(ROOT_ENTRY_ID).expect("the root lists");
    *lock(&folder.shared.connection_slot) = ConnectionSlot::Dialing;
    let root_attributes_during_dial = folder
        .read_entry_attributes(ROOT_ENTRY_ID)
        .expect("the root answers during a dial of another caller");
    folder.shared.set_slot_idle();

    let call_duration = started_at.elapsed();
    assert!(
        call_duration < Duration::from_secs(5),
        "the calls took {call_duration:?}"
    );
    assert_eq!(root_attributes.entry_kind, FileEntryKind::Directory);
    assert_eq!(root_attributes_during_dial, root_attributes);
    let entry_names: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.entry_name.as_str())
        .collect();
    assert_eq!((entry_names, listing.is_partial), (vec!["notes.txt"], true));
    assert!(folder.shared.is_redial_due.load(Ordering::SeqCst));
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

/// The error text of the first dial and of the second one in a new folder of a
/// desk that refuses its first connection with `refusal_message` and
/// `remote_protocol_version`. `None` for a dial that got a connection.
fn dial_after_first_refusal(
    refusal_message: &str,
    remote_protocol_version: Option<u32>,
) -> [Option<String>; 2] {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_first_refusal(
        "version-1",
        HashMap::new(),
        Some(RemoteServerFrame::Refused {
            message: refusal_message.to_string(),
            remote_protocol_version,
            server_remote_protocol_versions: None,
        }),
    );
    let desk_address = fake_desk.address.clone();
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    let dial_error_texts = [(); 2].map(|()| {
        folder
            .shared
            .wait_for_connection(Instant::now(), true, false)
            .err()
            .map(|dial_error| dial_error.to_string().replace(&desk_address, "desk:7654"))
    });
    folder.close();
    dial_error_texts
}

#[test]
fn a_refusal_that_says_nothing_against_the_secret_does_not_latch() {
    for refusal_message in [
        CONNECTION_LIMIT_MESSAGE,
        CONNECTION_NOT_SERVED_MESSAGE,
        ROUTER_RESTARTING_MESSAGE,
    ] {
        assert_eq!(
            dial_after_first_refusal(refusal_message, None),
            [None, None],
            "{refusal_message}"
        );
    }
}

#[test]
fn a_refused_secret_latches_and_names_the_step_that_gives_a_new_one() {
    let access_refusal = Some(
        "the server desk:7654 did not admit the connection: the token expired, was revoked, was \
         never granted on that machine, or opens one session only. `koshi invite --list` on that \
         machine shows when each grant expires or was revoked. for access to the whole machine, \
         run `koshi invite` there, then `koshi join --invite` on this machine"
            .to_string(),
    );
    assert_eq!(
        dial_after_first_refusal(REMOTE_REFUSED, Some(REMOTE_PROTOCOL_VERSION)),
        [access_refusal.clone(), access_refusal]
    );
}

#[test]
fn a_server_of_an_older_release_is_named_and_dialled_again() {
    assert_eq!(
        dial_after_first_refusal(REMOTE_REFUSED, None),
        [
            Some(format!(
                "the koshi on desk:7654 cannot read this request: it runs an older release than \
                 this koshi {}. update koshi on desk:7654",
                env!("CARGO_PKG_VERSION")
            )),
            None
        ]
    );
}

#[test]
fn the_outbox_sender_waits_after_a_refusal_for_the_release() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_first_refusal(
        "version-1",
        HashMap::new(),
        Some(RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }),
    );
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    let first_dial = folder
        .shared
        .wait_for_connection(Instant::now(), true, false);
    assert!(first_dial.is_err());

    // This desk admits the next dial, and the sender does not make one.
    std::thread::sleep(REDIAL_WAIT_DURATION + Duration::from_secs(1));

    assert!(folder.shared.is_server_unreachable.load(Ordering::SeqCst));
    folder.close();
}

#[test]
fn a_closed_folder_opens_again_while_a_copy_of_its_lock_file_stays_open() {
    let directory = tempfile::tempdir().unwrap();
    let server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let first = SessionFolder::open(directory.path(), &server).expect("the folder opens");
    // A program that starts now holds such a copy until its own program runs.
    let copied_lock_file = first
        .state_lease
        .read()
        .unwrap()
        .as_ref()
        .expect("the open folder holds its lease")
        .0
        .try_clone()
        .expect("the lock file copies");

    first.close();

    let second = SessionFolder::open(directory.path(), &server).expect("the folder opens again");
    drop(copied_lock_file);
    second.close();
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
    lock(&folder.shared.id_file_writers).ids_append_file = Some(std::fs::File::open(path).unwrap());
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
    lock(&folder.shared.id_file_writers).ids_append_file = None;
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
fn failed_id_write_restores_the_id_table_and_keeps_served_versions() {
    let directory = tempfile::tempdir().unwrap();
    let folder = SessionFolder::open(
        directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .unwrap();
    let notes_path_names = vec!["notes.txt".to_string()];
    let other_path_names = vec!["other.txt".to_string()];
    let notes_entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .unwrap();
    let served_versions_file_path = folder.shared.served_versions_file_path.clone();
    std::fs::write(&served_versions_file_path, "").unwrap();
    lock(&folder.shared.id_file_writers)
        .served_versions
        .append_file = Some(std::fs::File::open(&served_versions_file_path).unwrap());
    folder
        .shared
        .record_served_file(&notes_path_names, &make_file_attributes("version-1", 4, ""));
    let ids_path = folder.shared.ids_file_path.clone();
    lock(&folder.shared.id_file_writers).ids_append_file =
        Some(std::fs::File::open(&ids_path).unwrap());
    let blocked_path = ids_path.with_extension("new");
    std::fs::create_dir(&blocked_path).unwrap();
    assert!(matches!(
        folder.shared.assign_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Err(SessionFolderError::StateFolder(_))
    ));
    std::fs::remove_dir(&blocked_path).unwrap();
    let expected_served_file = ServedFile {
        file_version: "version-1".to_string(),
        file_length_bytes: 4,
        unix_mode: 0o644,
    };
    assert_eq!(
        folder.shared.find_served_file(&notes_path_names),
        Some(expected_served_file.clone())
    );
    assert_eq!(folder.shared.find_served_file(&other_path_names), None);
    let reopened_table = IdTable::open(&ids_path).unwrap();
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "other.txt"),
        None
    );
    assert_eq!(
        reopened_table.find_served_file(&notes_path_names),
        Some(&expected_served_file)
    );
    assert_eq!(reopened_table.find_served_file(&other_path_names), None);
}

#[test]
fn failed_id_write_restores_the_served_version_of_a_removed_entry() {
    let directory = tempfile::tempdir().unwrap();
    let folder = SessionFolder::open(
        directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .unwrap();
    let notes_path_names = vec!["notes.txt".to_string()];
    let notes_entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "notes.txt")
        .unwrap();
    folder
        .shared
        .record_served_file(&notes_path_names, &make_file_attributes("version-1", 4, ""));
    lock(&folder.shared.id_table).remove_entry_subtree(notes_entry_id);
    assert_eq!(folder.shared.find_served_file(&notes_path_names), None);
    let ids_path = folder.shared.ids_file_path.clone();
    lock(&folder.shared.id_file_writers).ids_append_file =
        Some(std::fs::File::open(&ids_path).unwrap());
    let blocked_path = ids_path.with_extension("new");
    std::fs::create_dir(&blocked_path).unwrap();
    assert!(matches!(
        folder.shared.assign_entry_id(ROOT_ENTRY_ID, "other.txt"),
        Err(SessionFolderError::StateFolder(_))
    ));
    std::fs::remove_dir(&blocked_path).unwrap();
    let expected_served_file = ServedFile {
        file_version: "version-1".to_string(),
        file_length_bytes: 4,
        unix_mode: 0o644,
    };
    assert_eq!(
        lock(&folder.shared.id_table).find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        folder.shared.find_served_file(&notes_path_names),
        Some(expected_served_file.clone())
    );
    let reopened_table = IdTable::open(&ids_path).unwrap();
    assert_eq!(
        reopened_table.find_entry_id(ROOT_ENTRY_ID, "notes.txt"),
        Some(notes_entry_id)
    );
    assert_eq!(
        reopened_table.find_served_file(&notes_path_names),
        Some(&expected_served_file)
    );
}

#[test]
fn local_file_lives_in_local_store_without_desk_and_unmount_clears_mounted_state() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let created = folder.create_test_local_file(".DS_Store", 0o644);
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
fn a_local_file_of_a_name_the_viewer_does_not_keep_moves_to_the_outbox_at_the_next_open() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let download_directory = tempfile::tempdir().expect("the download folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let first =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the first folder opens");
    let created = first.create_test_local_file("desktop.ini", 0o640);
    first
        .write_file_range(created.entry_id, 0, b"[.ShellClassInfo]")
        .expect("the local write lands");
    first.close();

    let second = SessionFolder::open(state_directory.path(), &saved_server)
        .expect("the second folder opens");
    let path_names = vec!["desktop.ini".to_string()];

    assert_eq!(second.shared.local_store.lookup(&path_names), None);
    let Some(WaitingName::File(waiting_attributes)) =
        second.shared.outbox.find_waiting_name(&path_names)
    else {
        panic!("the outbox holds no new file at desktop.ini");
    };
    assert_eq!(waiting_attributes.unix_mode, 0o640);
    let kept_copies = second.keep_waiting_copies(download_directory.path());
    assert_eq!(kept_copies.len(), 1);
    assert_eq!(kept_copies[0].path_names, path_names);
    let kept_copy_path = kept_copies[0]
        .copy_result
        .clone()
        .expect("the waiting file is kept");
    assert_eq!(
        std::fs::read(kept_copy_path).expect("the kept copy reads"),
        b"[.ShellClassInfo]"
    );
    second.close();
}

#[test]
fn a_file_that_desk_has_under_a_name_of_the_viewer_s_own_system_looks_up_from_desk() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([
            (Vec::new(), Some(build_unwatched_folder().folder_attributes)),
            (
                vec![".DS_Store".to_string()],
                Some(make_file_attributes("version-1", 6, "")),
            ),
        ]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);

    let found = folder
        .lookup_entry(ROOT_ENTRY_ID, ".DS_Store")
        .expect("the file of desk looks up");

    assert_eq!(found.attributes.file_length_bytes, 6);
    assert_eq!(
        folder.shared.local_store.lookup(&[".DS_Store".to_string()]),
        None
    );
    folder.close();
}

#[test]
fn a_local_file_whose_name_desk_lists_leaves_the_local_store_and_the_listing_shows_desk_s_file() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    folder.create_test_local_file("notes.txt", 0o644);
    folder.create_test_local_file("._notes.txt", 0o644);
    let desk_listing = FolderListing {
        entries: vec![FileServiceEntry {
            entry_name: "notes.txt".to_string(),
            attributes: make_file_attributes("version-1", 4, ""),
        }],
        unrepresentable_entry_names: Vec::new(),
        is_partial: false,
    };

    let listing = folder.present_listing(&[], desk_listing);

    let listed_names_and_lengths: Vec<(&str, u64)> = listing
        .entries
        .iter()
        .map(|folder_entry| {
            (
                folder_entry.entry_name.as_str(),
                folder_entry.attributes.file_length_bytes,
            )
        })
        .collect();
    assert_eq!(
        listed_names_and_lengths,
        [("._notes.txt", 0), ("notes.txt", 4)]
    );
    assert_eq!(
        folder.shared.local_store.lookup(&["notes.txt".to_string()]),
        None
    );
    folder.close();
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
    let created = second.create_test_local_file(".DS_Store", 0o644);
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
        ranges: logged_ranges,
        entry_times: EntryTimes::default(),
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
        ranges: vec![SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 1 << 40,
            data_offset_in_log: None,
        }],
        entry_times: EntryTimes::default(),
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
        ranges: vec![SnapshotRange {
            start_offset_byte_count: 100,
            byte_count: byte_count as u64,
            data_offset_in_log: Some(0),
        }],
        entry_times: EntryTimes::default(),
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
        kept.set_current_connection(1, Arc::default());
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
    finish_outbox_save(
        &folder.shared,
        entry_number,
        &sent,
        Some(&make_answered_file("v2", 10)),
        true,
        true,
    )
    .unwrap();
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
    finish_outbox_save(
        &folder.shared,
        entry_number,
        &newest,
        Some(&make_answered_file("v3", 5)),
        true,
        true,
    )
    .unwrap();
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
        entry_kind: OutboxEntryKind::Edit,
        new_unix_mode: None,
        moved_from: None,
        replaced_entry_number: None,
        desk_may_hold: None,
        desk_may_lack: false,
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
            entry_kind: OutboxEntryKind::Edit,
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
        entry_kind: OutboxEntryKind::Edit,
        new_unix_mode: None,
        moved_from: None,
        replaced_entry_number: None,
        desk_may_hold: None,
        desk_may_lack: false,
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
            entry_kind: OutboxEntryKind::Edit,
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
            entry_kind: OutboxEntryKind::Edit,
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
            file_length_bytes: expected_bytes.len() as u64,
            written_ranges,
            entry_times: EntryTimes::default(),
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
    wait_for_settled_renames(&folder);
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

/// The sender thread asks a desk that does not answer about a pending rename
/// while the folder unmounts.
#[test]
fn unmount_while_a_rename_settles_keeps_the_pending_rename() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = make_saved_server(Some(TEST_FINGERPRINT.to_string()));
    let folder = SessionFolder::open_resumed(state_directory.path(), &saved_server)
        .expect("the folder opens");
    let pending_rename_path = folder.shared.find_pending_rename_path(1);
    let entry_id = folder
        .shared
        .assign_entry_id(ROOT_ENTRY_ID, "source.txt")
        .expect("the source id assigns");
    folder.close();
    drop(folder);
    let pending_rename = PendingRename {
        entry_id,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: "destination.txt".to_string(),
        from_path_names: vec!["source.txt".to_string()],
        to_path_names: vec!["destination.txt".to_string()],
        replaced_entry_id: None,
        source_attributes: make_file_attributes("version-1", 4, "source-identity"),
        replaced_spool_file_numbers: Vec::new(),
        replaced_outbox_entry_numbers: Vec::new(),
    };
    write_pending_rename(&pending_rename_path, &pending_rename).expect("the pending rename writes");

    let folder = SessionFolder::open_resumed(state_directory.path(), &saved_server)
        .expect("the folder resumes");
    // A thread that holds the rename stands in for the sender thread.
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    folder.shared.wake_outbox_sender();
    let sender_handle = lock(&folder.shared.sender_thread_handle)
        .take()
        .expect("the sender thread runs");
    sender_handle.join().expect("the sender thread ends");
    let (change_ticket, claimed_rename) = folder
        .shared
        .take_unsettled_rename(0)
        .expect("the rename is unsettled");
    let shared = Arc::clone(&folder.shared);
    let settling_handle = std::thread::spawn(move || {
        while !shared.is_closed.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(200));
        change_ticket.leave_unsettled(claimed_rename);
    });
    *lock(&folder.shared.sender_thread_handle) = Some(settling_handle);

    folder.unmount().expect("the unmount finishes");

    assert!(pending_rename_path.exists());
    assert!(folder.shared.ids_file_path.exists());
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

    let unreachable_server = make_saved_server(Some(fake_desk.certificate_fingerprint.clone()));
    let resumed = SessionFolder::open_resumed(state_directory.path(), &unreachable_server)
        .expect("the folder resumes");
    let held_names: Vec<String> = resumed
        .list_folder(ROOT_ENTRY_ID)
        .expect("the folder lists with desk away")
        .entries
        .into_iter()
        .map(|folder_entry| folder_entry.entry_name)
        .collect();
    assert_eq!(held_names, ["destination.txt", "source.txt"]);
    resumed.unmount().expect("the unmount finishes");
    assert!(pending_rename_path.exists());
    assert!(resumed.shared.state_folder_path.join("spool").exists());
    assert!(resumed.list_outbox_entries().is_empty());

    let folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder reopens");
    wait_for_settled_renames(&folder);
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

#[test]
fn a_write_held_behind_a_rename_is_sent_once_the_rename_settles_after_a_router_restart() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let source_path = vec!["source.txt".to_string()];
    let destination_path = vec!["destination.txt".to_string()];
    let mut path_attributes = HashMap::new();
    path_attributes.insert(source_path.clone(), None);
    path_attributes.insert(
        destination_path.clone(),
        Some(FileServiceAttributes {
            entry_kind: FileEntryKind::RegularFile,
            file_length_bytes: 4,
            file_version: "version-2".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
            entry_identity_key: "source-identity".to_string(),
        }),
    );
    let fake_desk = spawn_fake_desk_with_path_attributes("version-2", path_attributes);
    let saved_server = make_fake_desk_saved_server(&fake_desk);
    let unreachable_server = make_saved_server(Some(fake_desk.certificate_fingerprint.clone()));
    let source_id;
    let pending_rename_path;
    {
        let folder =
            SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
        stop_outbox_sender(&folder);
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
        folder.close();
    }
    write_pending_rename(
        &pending_rename_path,
        &PendingRename {
            entry_id: source_id,
            new_parent_entry_id: ROOT_ENTRY_ID,
            new_entry_name: "destination.txt".to_string(),
            from_path_names: source_path.clone(),
            to_path_names: destination_path.clone(),
            replaced_entry_id: None,
            source_attributes: make_file_attributes("version-1", 4, "source-identity"),
            replaced_spool_file_numbers: Vec::new(),
            replaced_outbox_entry_numbers: Vec::new(),
        },
    )
    .expect("the pending rename writes");
    {
        let offline_folder = SessionFolder::open(state_directory.path(), &unreachable_server)
            .expect("the folder opens with desk away");
        assert!(offline_folder.list_outbox_entries().is_empty());
        assert_eq!(
            read_unowned_spool_writes(&offline_folder.shared.state_folder_path)
                .expect("the file reads")
                .paths_held_for_rename,
            vec![source_path.clone()]
        );
        offline_folder.close();
    }

    let resumed = SessionFolder::open_resumed(state_directory.path(), &saved_server)
        .expect("the folder resumes");
    wait_for_settled_renames(&resumed);

    let entries = resumed.list_outbox_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path_names, destination_path);
    assert!(!pending_rename_path.exists());
    assert_eq!(
        read_unowned_spool_writes(&resumed.shared.state_folder_path)
            .expect("the file reads")
            .paths_held_for_rename,
        Vec::<Vec<String>>::new()
    );
    resumed.close();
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
fn viewer_link_target_with_a_dotdot_after_a_name_is_refused() {
    let parent_names = vec!["home".to_string(), "user".to_string(), "esc".to_string()];
    let target_names = vec![
        "d".to_string(),
        "up".to_string(),
        "..".to_string(),
        "..".to_string(),
        "canary.txt".to_string(),
    ];
    assert_eq!(
        contained_viewer_link_target_names(&parent_names, &target_names),
        None
    );
    assert_eq!(
        contained_viewer_link_target_names(
            &parent_names,
            &["a".to_string(), "..".to_string(), "b".to_string()]
        ),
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
        .drain(
            |_| true,
            |finished_write| {
                folder
                    .shared
                    .outbox
                    .merge_finished_write(finished_write, outbox_state.clone())
                    .map(|_| ())
                    .map_err(|_| ())
            },
        )
        .map_err(|_| ())
        .expect("the spool drains");
}

#[test]
fn an_edit_that_holds_times_alone_is_sent_to_a_file_that_changed_on_desk() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["notes.txt".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-5",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-5", 9, "")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_times = EntryTimes {
        accessed_time: None,
        modified_time: Some(EntryTime::UnixNanoseconds(7)),
    };
    folder
        .shared
        .spool
        .set_times(&path_names, "version-1", 4, Some(0o644), entry_times)
        .expect("the times land");
    folder
        .shared
        .move_spooled_edit_to_outbox(&path_names)
        .expect("the edit moves");
    let entry_number = folder.list_outbox_entries()[0].entry_number;

    send_one_outbox_entry(&folder.shared, entry_number).expect("the times are sent");

    let started_change_count = &fake_desk.file_changes.started_change_count;
    assert_eq!(started_change_count.load(Ordering::SeqCst), 1);
    assert_eq!(folder.list_outbox_entries(), Vec::new());
    folder.close();
}

/// Give `notes.txt`, which has 4 bytes, the mode `0o644` and `version-1`, the
/// mode `0o600` in the outbox.
fn store_outbox_mode(folder: &SessionFolder, path_names: &[String]) {
    folder
        .shared
        .outbox
        .set_file_attributes(
            path_names,
            &make_file_attributes("version-1", 4, ""),
            Some(0o600),
            EntryTimes::default(),
        )
        .expect("the mode lands");
}

/// Whether `signal_receiver` holds the signal that desk saved an edit.
fn has_edit_saved_signal(signal_receiver: &mpsc::Receiver<SessionFolderSignal>) -> bool {
    signal_receiver.try_iter().any(|session_folder_signal| {
        matches!(session_folder_signal, SessionFolderSignal::EditSaved { .. })
    })
}

#[test]
fn a_mode_change_that_desk_refuses_waits_and_is_not_reported_as_saved() {
    let path_names = vec!["notes.txt".to_string()];
    for (refusal, expected_state) in [
        (
            FileServiceRefusal::PermissionDenied,
            OutboxEntryState::Refused {
                refusal_reason: SaveRefusalReason::PermissionDenied,
            },
        ),
        (FileServiceRefusal::Changed, OutboxEntryState::ChangedOnDesk),
        (FileServiceRefusal::NotFound, OutboxEntryState::GoneFromDesk),
    ] {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-1");
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let (signal_sender, signal_receiver) = mpsc::channel();
        folder.set_signal_listener(Arc::new(move |session_folder_signal| {
            let _ = signal_sender.send(session_folder_signal);
        }));
        store_outbox_mode(&folder, &path_names);
        let entry_number = folder.list_outbox_entries()[0].entry_number;
        *lock(&fake_desk.file_changes.attributes_refusal) = Some(refusal);

        send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

        assert_eq!(folder.list_outbox_entries()[0].outbox_state, expected_state);
        let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
        assert_eq!(snapshot.meta.find_changed_mode(), Some(0o600));
        assert_eq!(snapshot.meta.base_version, "version-1");
        assert_eq!(
            *lock(&fake_desk.file_changes.attributes_known_versions),
            [Some("version-1".to_string())]
        );
        assert!(!has_edit_saved_signal(&signal_receiver));
        folder.close();
    }
}

#[test]
fn a_new_file_after_a_lost_create_leaves_an_empty_file_that_its_create_did_not_make_and_waits() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["new.txt".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-1", 0, "new.txt")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    *lock(&fake_desk.file_changes.create_refusal) = Some(FileServiceRefusal::Exists);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, Some(CreateRequestId([7; 16])))
        .expect("the new file lands");
    let entry_number = folder.list_outbox_entries()[0].entry_number;

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(
        folder.list_outbox_entries()[0].outbox_state,
        OutboxEntryState::ChangedOnDesk
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.create_request_ids),
        [CreateRequestId([7; 16])]
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.attributes_known_versions),
        Vec::<Option<String>>::new()
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.deleted_paths),
        Vec::<Vec<String>>::new()
    );
    folder.close();
}

#[test]
fn a_new_file_leaves_an_empty_file_that_another_program_made_on_desk_and_waits() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["app.lock".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-1", 0, "app.lock")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    *lock(&fake_desk.file_changes.create_refusal) = Some(FileServiceRefusal::Exists);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, None)
        .expect("the new file lands");
    let entry_number = folder.list_outbox_entries()[0].entry_number;

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(
        folder.list_outbox_entries()[0].outbox_state,
        OutboxEntryState::ChangedOnDesk
    );
    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(
        snapshot.meta.entry_kind,
        OutboxEntryKind::NewFile {
            name_time_unix_ns: 1
        }
    );
    assert_eq!(snapshot.meta.desk_may_hold, None);
    assert_eq!(
        *lock(&fake_desk.file_changes.attributes_known_versions),
        Vec::<Option<String>>::new()
    );
    folder.close();
}

#[test]
fn a_new_file_whose_create_answer_is_lost_takes_the_empty_file_that_the_create_made() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["new.txt".to_string()];
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, None)
        .expect("the new file lands");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    *lock(&fake_desk.file_changes.lost_answer) = Some(LostAnswer::LinkEnds);

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(snapshot.meta.entry_kind, OutboxEntryKind::Edit);
    assert_eq!(snapshot.meta.base_version, "created-version");
    assert_eq!(snapshot.meta.desk_may_hold, None);
    let create_request_ids = lock(&fake_desk.file_changes.create_request_ids).clone();
    assert_eq!(create_request_ids.len(), 2);
    assert_eq!(create_request_ids[0], create_request_ids[1]);
    assert_eq!(
        *lock(&fake_desk.file_changes.attributes_known_versions),
        Vec::<Option<String>>::new()
    );
    folder.close();
}

#[test]
fn a_new_file_whose_create_answer_cannot_be_read_takes_the_empty_file_at_the_next_send() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["new.txt".to_string()];
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, None)
        .expect("the new file lands");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    *lock(&fake_desk.file_changes.lost_answer) = Some(LostAnswer::AnswerIsMalformed);

    let send_result = send_one_outbox_entry(&folder.shared, entry_number);

    assert!(
        matches!(send_result, Err(SessionFolderError::MalformedAnswer { .. })),
        "{send_result:?}"
    );
    let first_create_request_id = lock(&fake_desk.file_changes.create_request_ids)[0];
    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(
        snapshot.meta.desk_may_hold,
        Some(DeskMayHold::CreatedFile {
            create_request_id: first_create_request_id,
        })
    );

    send_one_outbox_entry(&folder.shared, entry_number).expect("the second send ends");

    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(snapshot.meta.entry_kind, OutboxEntryKind::Edit);
    assert_eq!(snapshot.meta.base_version, "created-version");
    assert_eq!(snapshot.meta.desk_may_hold, None);
    assert_eq!(
        *lock(&fake_desk.file_changes.create_request_ids),
        [first_create_request_id, first_create_request_id]
    );
    folder.close();
}

/// Dial `folder`, close its connection, end its watch reader, and leave the
/// closed connection in the slot as the live one. The next call meets the
/// closed connection.
fn leave_closed_connection_in_slot(folder: &SessionFolder) {
    let live_connection = folder
        .shared
        .ensure_live_connection(Instant::now())
        .expect("the connection stands");
    live_connection.connection.close();
    folder.shared.join_watch_reader();
    *lock(&folder.shared.connection_slot) = ConnectionSlot::Live {
        connection: live_connection.connection,
        connection_generation: live_connection.connection_generation,
    };
}

#[test]
fn a_new_file_whose_create_was_never_sent_leaves_an_empty_file_that_another_program_made() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["app.lock".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-1", 0, "app.lock")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    *lock(&fake_desk.file_changes.create_refusal) = Some(FileServiceRefusal::Exists);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, None)
        .expect("the new file lands");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    // The closed connection ends the create before its request is written, and
    // the send dials again.
    leave_closed_connection_in_slot(&folder);

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(
        folder.list_outbox_entries()[0].outbox_state,
        OutboxEntryState::ChangedOnDesk
    );
    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(snapshot.meta.desk_may_hold, None);
    assert_eq!(
        *lock(&fake_desk.file_changes.attributes_known_versions),
        Vec::<Option<String>>::new()
    );
    folder.close();
}

#[test]
fn a_create_that_was_never_sent_is_refused_by_an_empty_file_that_another_program_made() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            vec!["app.lock".to_string()],
            Some(make_file_attributes("version-1", 0, "app.lock")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    *lock(&fake_desk.file_changes.create_refusal) = Some(FileServiceRefusal::Exists);
    // The closed connection ends the create before its request is written, and
    // the create dials again.
    leave_closed_connection_in_slot(&folder);

    let create_result = folder.create_file(ROOT_ENTRY_ID, "app.lock", 0o600);

    assert!(
        matches!(
            create_result,
            Err(SessionFolderError::Refused(FileServiceRefusal::Exists))
        ),
        "{create_result:?}"
    );
    folder.close();
}

#[test]
fn a_lost_create_that_desk_no_longer_finds_waits_as_changed_and_keeps_its_create_request_id() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["new.txt".to_string()];
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, None)
        .expect("the new file lands");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    *lock(&fake_desk.file_changes.lost_answer) = Some(LostAnswer::AnswerIsMalformed);
    let send_result = send_one_outbox_entry(&folder.shared, entry_number);
    assert!(
        matches!(send_result, Err(SessionFolderError::MalformedAnswer { .. })),
        "{send_result:?}"
    );
    let first_create_request_id = lock(&fake_desk.file_changes.create_request_ids)[0];
    *lock(&fake_desk.file_changes.created_file) = None;

    send_one_outbox_entry(&folder.shared, entry_number).expect("the second send ends");

    assert_eq!(
        folder.list_outbox_entries()[0].outbox_state,
        OutboxEntryState::ChangedOnDesk
    );
    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(
        snapshot.meta.desk_may_hold,
        Some(DeskMayHold::CreatedFile {
            create_request_id: first_create_request_id,
        })
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.create_request_ids),
        [first_create_request_id, first_create_request_id]
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.attributes_known_versions),
        Vec::<Option<String>>::new()
    );
    folder.close();
}

#[test]
fn a_deleted_new_file_deletes_the_empty_file_that_its_lost_create_made() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["new.txt".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("created-version", 0, "new.txt")),
        )]),
    );
    *lock(&fake_desk.file_changes.created_file) =
        Some((CreateRequestId([7; 16]), path_names.clone()));
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, Some(CreateRequestId([7; 16])))
        .expect("the new file lands");
    folder
        .shared
        .outbox
        .delete_file(
            &path_names,
            &make_file_attributes("created-version", 0, "new.txt"),
            2,
            false,
        )
        .expect("the new file is deleted");
    let entry_number = folder.list_outbox_entries()[0].entry_number;

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(*lock(&fake_desk.file_changes.deleted_paths), [path_names]);
    assert_eq!(folder.list_outbox_entries(), Vec::new());
    folder.close();
}

#[test]
fn a_deleted_new_file_leaves_an_empty_file_that_its_lost_create_did_not_make() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["app.lock".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-1", 0, "app.lock")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .outbox
        .create_file(&path_names, 0o600, 1, Some(CreateRequestId([7; 16])))
        .expect("the new file lands");
    folder
        .shared
        .outbox
        .delete_file(
            &path_names,
            &make_file_attributes("version-1", 0, "app.lock"),
            2,
            false,
        )
        .expect("the new file is deleted");
    let entry_number = folder.list_outbox_entries()[0].entry_number;

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(
        *lock(&fake_desk.file_changes.deleted_paths),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        ["find created app.lock".to_string()]
    );
    assert_eq!(folder.list_outbox_entries(), Vec::new());
    folder.close();
}

#[test]
fn an_edit_whose_mode_desk_refuses_waits_on_the_saved_bytes_and_can_be_sent_again() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["notes.txt".to_string()];
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let (signal_sender, signal_receiver) = mpsc::channel();
    folder.set_signal_listener(Arc::new(move |session_folder_signal| {
        let _ = signal_sender.send(session_folder_signal);
    }));
    store_outbox_edit(
        &folder,
        &path_names,
        1,
        b"X",
        &OutboxEntryState::WaitingToSend,
    );
    store_outbox_mode(&folder, &path_names);
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    *lock(&fake_desk.file_changes.attributes_refusal) = Some(FileServiceRefusal::PermissionDenied);

    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(
        folder.list_outbox_entries()[0].outbox_state,
        OutboxEntryState::Refused {
            refusal_reason: SaveRefusalReason::PermissionDenied,
        }
    );
    let snapshot = folder.shared.outbox.snapshot(entry_number).unwrap();
    assert_eq!(snapshot.meta.base_version, "version-2");
    assert_eq!(snapshot.meta.base_unix_mode, Some(0o644));
    assert_eq!(snapshot.meta.find_changed_mode(), Some(0o600));
    assert!(!has_edit_saved_signal(&signal_receiver));

    *lock(&fake_desk.file_changes.attributes_refusal) = None;
    folder
        .answer_waiting_edit(
            entry_number,
            &path_names,
            snapshot.revision,
            &WaitingEditAnswer::Send,
            "laptop",
        )
        .expect("the answer is taken");
    send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");

    assert_eq!(folder.list_outbox_entries(), Vec::new());
    assert!(has_edit_saved_signal(&signal_receiver));
    folder.close();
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
        .shared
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

/// The claim of a block of `block_byte_count` bytes at `answer_byte_offset` in
/// the answer of the call `call_number` of `call_urgency`.
fn build_claim(
    call_urgency: &CallUrgency,
    call_number: u64,
    answer_byte_offset: u64,
    block_byte_count: u64,
) -> RangeFetchClaim {
    RangeFetchClaim {
        call_number,
        call_urgency: call_urgency.clone(),
        answer_byte_offset,
        block_byte_count,
    }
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
    let call_urgency = CallUrgency::background();
    lock(&folder.shared.in_flight_range_fetches).insert(
        fetch_key.clone(),
        build_claim(&call_urgency, block_index, 0, RANGE_CACHE_BLOCK_BYTE_COUNT),
    );
    read_ahead_calls
        .waiting_calls
        .push_back(ReadAheadCall::FileBlocks {
            fetch_keys: vec![fetch_key],
            byte_count: RANGE_CACHE_BLOCK_BYTE_COUNT,
            call_urgency,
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
    // The new blocks go into one call: a link that moves 7 blocks in 500 ms.
    lock(&folder.shared.read_ahead)
        .note_call(7 * RANGE_CACHE_BLOCK_BYTE_COUNT, Duration::from_millis(500));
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
        .flat_map(ReadAheadCall::list_fetch_keys)
        .map(|fetch_key| (fetch_key.path_names[0].clone(), fetch_key.block_index))
        .collect();
    let expected_blocks: Vec<(String, u64)> = (1..64)
        .map(|block_index| ("old.txt".to_string(), block_index))
        .chain((2..6).map(|block_index| ("new.txt".to_string(), block_index)))
        .collect();
    assert_eq!(waiting_blocks, expected_blocks);
    let mut claimed_blocks: Vec<(String, u64)> = lock(&folder.shared.in_flight_range_fetches)
        .keys()
        .map(|fetch_key| (fetch_key.path_names[0].clone(), fetch_key.block_index))
        .collect();
    claimed_blocks.sort();
    let mut expected_claims = expected_blocks;
    expected_claims.sort();
    assert_eq!(claimed_blocks, expected_claims);
    folder.close();
}

#[test]
fn a_waiting_read_ahead_call_gets_a_thread_while_the_running_ones_fetch() {
    // The running threads, how many of them fetch, and how many threads start
    // for one new call.
    let rows = [
        (0, 0, 1),
        (1, 0, 0),
        (1, 1, 1),
        (
            MAX_READ_AHEAD_CALL_COUNT - 1,
            MAX_READ_AHEAD_CALL_COUNT - 1,
            1,
        ),
        (MAX_READ_AHEAD_CALL_COUNT, MAX_READ_AHEAD_CALL_COUNT, 0),
    ];
    for (running_thread_count, fetching_thread_count, started_thread_count) in rows {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let folder = SessionFolder::open(
            state_directory.path(),
            &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
        )
        .expect("the folder opens");
        {
            let mut read_ahead_calls = lock(&folder.shared.read_ahead_calls);
            read_ahead_calls.running_thread_count = running_thread_count;
            read_ahead_calls.fetching_thread_count = fetching_thread_count;
        }

        folder
            .shared
            .queue_read_ahead_calls(vec![ReadAheadCall::FileBlocks {
                fetch_keys: vec![RangeFetchKey {
                    path_names: vec!["a.bin".to_string()],
                    file_version: "version-1".to_string(),
                    block_index: 0,
                }],
                byte_count: RANGE_CACHE_BLOCK_BYTE_COUNT,
                call_urgency: CallUrgency::background(),
            }]);

        assert_eq!(
            lock(&folder.shared.read_ahead_calls).thread_handles.len(),
            started_thread_count,
            "{running_thread_count} running, {fetching_thread_count} fetching"
        );
        folder.close();
    }
}

#[test]
fn a_held_block_of_the_read_window_stays_in_the_cache_longer_than_other_blocks() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let read_path = vec!["read.bin".to_string()];
    let other_path = vec!["other.txt".to_string()];
    store_first_block(&folder, &read_path, "version-1", b"aaaa");
    store_first_block(&folder, &other_path, "version-1", b"bbbb");
    assert_eq!(
        folder.shared.range_cache.find_first_block_to_leave(),
        Some((read_path.clone(), 0))
    );

    let is_claimed = folder.shared.claim_block_ahead(
        &RangeFetchKey {
            path_names: read_path,
            file_version: "version-1".to_string(),
            block_index: 0,
        },
        build_claim(&CallUrgency::background(), 0, 0, 4),
    );

    assert!(!is_claimed);
    assert_eq!(
        folder.shared.range_cache.find_first_block_to_leave(),
        Some((other_path, 0))
    );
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
        .shared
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
        .map(|waiting_call| waiting_call.list_fetch_keys()[0].block_index)
        .collect();
    assert_eq!(waiting_block_indexes, [1]);
    folder.close();
}

/// The folder `repo` of a fake desk, with the files `file_names` of 4 bytes at
/// `version-1` in each of the folders `folder_names`. The viewer keeps every
/// listing, and the connection stands.
struct SmallFileFixture {
    folder: SessionFolder,
    fake_desk: FakeDeskServer,
    folder_entry_ids: Vec<u64>,
    _state_directory: tempfile::TempDir,
}

impl SmallFileFixture {
    /// `changed_file` names a file that desk has at `version-9`, though the
    /// listing holds `version-1`.
    fn new(folder_names: &[String], file_names: &[String], changed_file: Option<&str>) -> Self {
        let mut path_attributes = HashMap::new();
        for folder_name in folder_names {
            for file_name in file_names {
                let file_version = if changed_file == Some(file_name.as_str()) {
                    "version-9"
                } else {
                    "version-1"
                };
                path_attributes.insert(
                    vec![folder_name.clone(), file_name.clone()],
                    Some(make_file_attributes(file_version, 4, file_name)),
                );
            }
        }
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_path_attributes("version-1", path_attributes);
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        folder
            .shared
            .ensure_live_connection(Instant::now())
            .expect("the fake desk answers");
        let make_listing =
            |folder_path_names: Vec<String>, entries: Vec<FileServiceEntry>| ListedFolder {
                folder_path_names,
                entries,
                unrepresentable_entry_names: Vec::new(),
                folder: make_watched_folder(),
            };
        let folder_entries = folder_names
            .iter()
            .map(|folder_name| FileServiceEntry {
                entry_name: folder_name.clone(),
                attributes: build_unwatched_folder().folder_attributes,
            })
            .collect();
        let mut listed_folders = vec![make_listing(Vec::new(), folder_entries)];
        for folder_name in folder_names {
            let file_entries = file_names
                .iter()
                .map(|file_name| FileServiceEntry {
                    entry_name: file_name.clone(),
                    attributes: make_file_attributes("version-1", 4, file_name),
                })
                .collect();
            listed_folders.push(make_listing(vec![folder_name.clone()], file_entries));
        }
        {
            let mut kept_entries = lock(&folder.shared.kept_entries);
            let started = kept_entries.read_stamp();
            kept_entries.store_listing_answer(&listed_folders, 1, started);
        }
        let folder_entry_ids = folder_names
            .iter()
            .map(|folder_name| assign_root_entry_id(&folder, folder_name))
            .collect();
        SmallFileFixture {
            folder,
            fake_desk,
            folder_entry_ids,
            _state_directory: state_directory,
        }
    }

    /// The bytes of one file, as an app reads them.
    fn read_file(&self, folder_index: usize, file_name: &str) -> Vec<u8> {
        let entry_id = self
            .folder
            .shared
            .assign_entry_id(self.folder_entry_ids[folder_index], file_name)
            .expect("the id assigns");
        let mut read_bytes = Vec::new();
        self.folder
            .read_file_range(entry_id, 0, 4096, &mut read_bytes)
            .expect("the read lands");
        read_bytes
    }

    fn get_range_read_count(&self) -> usize {
        self.fake_desk.range_read_count.load(Ordering::SeqCst)
    }

    /// The file names of each small files call.
    fn list_small_file_calls(&self) -> Vec<Vec<String>> {
        lock(&self.fake_desk.file_changes.small_file_calls)
            .iter()
            .map(|file_paths| file_paths.iter().map(|path| path[1].clone()).collect())
            .collect()
    }

    /// Wait until no call fetches a block.
    fn wait_for_calls_to_end(&self) {
        let wait_start = Instant::now();
        while !lock(&self.folder.shared.in_flight_range_fetches).is_empty() {
            assert!(wait_start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn make_names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn one_file_of_a_folder_causes_no_call_for_another_file() {
    let fixture = SmallFileFixture::new(&make_names(&["src"]), &make_names(&["a", "b", "c"]), None);
    for _ in 0..2 {
        assert_eq!(fixture.read_file(0, "a"), b"bbbb");
    }
    assert_eq!(fixture.get_range_read_count(), 1);
    assert_eq!(fixture.list_small_file_calls(), Vec::<Vec<String>>::new());
    fixture.folder.close();
}

#[test]
fn the_second_file_brings_the_rest_of_the_folder_with_one_call() {
    let fixture = SmallFileFixture::new(
        &make_names(&["src"]),
        &make_names(&["a", "b", "c", "d"]),
        None,
    );
    for file_name in ["a", "b"] {
        assert_eq!(fixture.read_file(0, file_name), b"bbbb");
    }
    fixture.wait_for_calls_to_end();
    for file_name in ["c", "d"] {
        assert_eq!(fixture.read_file(0, file_name), b"bbbb");
    }
    assert_eq!(fixture.get_range_read_count(), 2);
    assert_eq!(fixture.list_small_file_calls(), [["c", "d"]]);
    fixture.folder.close();
}

#[test]
fn a_read_waits_for_a_call_that_is_slow_to_answer_and_reads_no_file_twice() {
    let fixture = SmallFileFixture::new(
        &make_names(&["src"]),
        &make_names(&["a", "b", "c", "d"]),
        None,
    );
    *lock(&fixture.fake_desk.file_changes.small_file_answer_delay) = Duration::from_millis(1200);
    for file_name in ["a", "b", "c", "d"] {
        assert_eq!(fixture.read_file(0, file_name), b"bbbb");
    }
    assert_eq!(fixture.get_range_read_count(), 2);
    assert_eq!(fixture.list_small_file_calls(), [["c", "d"]]);
    fixture.folder.close();
}

#[test]
fn a_cut_small_files_call_keeps_the_files_that_arrived_whole() {
    let fixture = SmallFileFixture::new(
        &make_names(&["src"]),
        &make_names(&["a", "b", "c", "d"]),
        None,
    );
    *lock(&fixture.fake_desk.file_changes.answered_small_file_count) = Some(1);
    fixture.read_file(0, "a");
    fixture.read_file(0, "b");
    fixture.wait_for_calls_to_end();

    let has_block = |file_name: &str| {
        fixture.folder.shared.range_cache.has_block(
            &make_names(&["src", file_name]),
            "version-1",
            0,
        )
    };
    assert_eq!(["b", "c", "d"].map(has_block), [true, true, false]);
    assert_eq!(fixture.read_file(0, "d"), b"bbbb");
    fixture.folder.close();
}

#[test]
fn a_file_that_changed_since_its_listing_is_read_at_its_new_version() {
    let fixture = SmallFileFixture::new(
        &make_names(&["src"]),
        &make_names(&["a", "b", "c", "d"]),
        Some("c"),
    );
    fixture.read_file(0, "a");
    fixture.read_file(0, "b");
    fixture.wait_for_calls_to_end();

    let has_block = |file_name: &str, file_version: &str| {
        fixture.folder.shared.range_cache.has_block(
            &make_names(&["src", file_name]),
            file_version,
            0,
        )
    };
    assert!(!has_block("c", "version-1"));
    assert!(!has_block("c", "version-9"));
    assert!(has_block("d", "version-1"));
    assert_eq!(
        lock(&fixture.folder.shared.kept_entries)
            .plan_read_entry_attributes(&make_names(&["src", "c"])),
        KeptEntryPlan::AskDesk
    );
    fixture.folder.close();
}

#[test]
fn eighteen_hundred_small_files_arrive_with_at_most_twenty_calls() {
    let folder_names: Vec<String> = (0..100).map(|number| format!("d{number:03}")).collect();
    let file_names: Vec<String> = (0..18).map(|number| format!("{number:02}.txt")).collect();
    let fixture = SmallFileFixture::new(&folder_names, &file_names, None);
    // Each read starts after every call ended. A read of a file that a running
    // call still fetches can fetch it alone as well
    // (`wait_for_claimed_block`).
    for folder_index in 0..folder_names.len() {
        for file_name in &file_names {
            assert_eq!(fixture.read_file(folder_index, file_name), b"bbbb");
            fixture.wait_for_calls_to_end();
        }
    }
    let small_file_calls = fixture.list_small_file_calls();
    let fetched_file_count =
        fixture.get_range_read_count() + small_file_calls.iter().map(Vec::len).sum::<usize>();
    assert_eq!(fetched_file_count, 1800);
    let call_count = fixture.get_range_read_count() + small_file_calls.len();
    assert!(call_count <= 20, "{call_count} calls");
    fixture.folder.close();
}

#[test]
fn the_third_folder_of_one_parent_lists_the_parent_with_its_subfolders_once() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .ensure_live_connection(Instant::now())
        .expect("the fake desk answers");
    let look_up_in = |parent_entry_id: u64, folder_name: &str| {
        let folder_entry_id = folder
            .shared
            .assign_entry_id(parent_entry_id, folder_name)
            .expect("the id assigns");
        folder
            .lookup_entry(folder_entry_id, "notes.txt")
            .expect("the file is found");
    };
    let list_subfolder_listings = || -> Vec<Vec<String>> {
        lock(&fake_desk.file_changes.listed_folders)
            .iter()
            .filter(|(_, should_include_subfolders)| *should_include_subfolders)
            .map(|(path_names, _)| path_names.clone())
            .collect()
    };

    for folder_name in ["a", "b", "c", "d"] {
        look_up_in(ROOT_ENTRY_ID, folder_name);
    }
    let repo_entry_id = assign_root_entry_id(&folder, "repo");
    for folder_name in ["a", "b"] {
        look_up_in(repo_entry_id, folder_name);
    }
    assert_eq!(list_subfolder_listings(), Vec::<Vec<String>>::new());
    for folder_name in ["c", "d", "e", "f"] {
        look_up_in(repo_entry_id, folder_name);
    }
    let wait_start = Instant::now();
    while list_subfolder_listings().is_empty() {
        assert!(wait_start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    folder.close();
    assert_eq!(list_subfolder_listings(), [["repo"]]);
}

fn make_small_file(path: &[&str], byte_count: u64) -> SmallFile {
    SmallFile {
        path_names: make_names(path),
        file_version: "version-1".to_string(),
        byte_count,
    }
}

#[test]
fn a_read_takes_its_small_file_out_of_a_call_that_waits_for_a_thread() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let small_files = vec![
        make_small_file(&["src", "a"], 4),
        make_small_file(&["src", "b"], 4),
    ];
    let fetch_keys: Vec<RangeFetchKey> = small_files.iter().map(build_small_file_key).collect();
    let call_urgency = CallUrgency::background();
    for (file_index, fetch_key) in fetch_keys.iter().enumerate() {
        let claim = build_claim(&call_urgency, 0, 4 * file_index as u64, 4);
        assert!(folder.shared.claim_block_ahead(fetch_key, claim));
    }
    {
        let mut read_ahead_calls = lock(&folder.shared.read_ahead_calls);
        read_ahead_calls.running_thread_count = MAX_READ_AHEAD_CALL_COUNT;
        read_ahead_calls
            .waiting_calls
            .push_back(ReadAheadCall::SmallFiles {
                small_files: small_files.clone(),
                call_urgency: call_urgency.clone(),
            });
    }
    let list_waiting_keys = || -> Vec<Vec<RangeFetchKey>> {
        lock(&folder.shared.read_ahead_calls)
            .waiting_calls
            .iter()
            .map(ReadAheadCall::list_fetch_keys)
            .collect()
    };
    let list_claimed_keys = || -> Vec<RangeFetchKey> {
        lock(&folder.shared.in_flight_range_fetches)
            .keys()
            .cloned()
            .collect()
    };

    assert_eq!(
        folder
            .shared
            .wait_for_claimed_block(&fetch_keys[0], Instant::now()),
        ClaimedBlockWait::Ended
    );
    assert_eq!(list_waiting_keys(), [vec![fetch_keys[1].clone()]]);
    assert_eq!(list_claimed_keys(), [fetch_keys[1].clone()]);

    assert_eq!(
        folder
            .shared
            .wait_for_claimed_block(&fetch_keys[1], Instant::now()),
        ClaimedBlockWait::Ended
    );
    assert_eq!(list_waiting_keys(), Vec::<Vec<RangeFetchKey>>::new());
    assert_eq!(list_claimed_keys(), Vec::<RangeFetchKey>::new());
    folder.close();
}

#[test]
fn a_read_raises_the_running_call_that_fetches_its_block_and_leaves_its_claim() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let claimed_key = build_small_file_key(&make_small_file(&["src", "b"], 4));
    let other_key = build_small_file_key(&make_small_file(&["src", "c"], 4));
    let claimed_call_urgency = CallUrgency::background();
    let other_call_urgency = CallUrgency::background();
    assert!(folder
        .shared
        .claim_block_ahead(&claimed_key, build_claim(&claimed_call_urgency, 0, 0, 4)));
    assert!(folder
        .shared
        .claim_block_ahead(&other_key, build_claim(&other_call_urgency, 1, 0, 4)));
    // A read that started 10 seconds ago has no wait left, and returns at once.
    let read_start = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .expect("this clock reaches back 10 seconds");

    let claimed_block_wait = folder
        .shared
        .wait_for_claimed_block(&claimed_key, read_start);

    assert_eq!(claimed_block_wait, ClaimedBlockWait::Ended);
    assert_eq!(
        [&claimed_call_urgency, &other_call_urgency].map(CallUrgency::get_stream_urgency),
        [StreamUrgency::Foreground, StreamUrgency::Background]
    );
    let mut claimed_keys: Vec<RangeFetchKey> = lock(&folder.shared.in_flight_range_fetches)
        .keys()
        .cloned()
        .collect();
    claimed_keys.sort_by_key(|fetch_key| fetch_key.path_names.clone());
    assert_eq!(claimed_keys, [claimed_key, other_key]);
    folder.close();
}

#[test]
fn a_read_fetches_its_block_alone_only_while_the_bytes_before_it_take_longer_than_a_round_trip() {
    let fixture = SmallFileFixture::new(&make_names(&["src"]), &make_names(&["a", "b", "c"]), None);
    let [first_key, second_key, third_key] =
        ["a", "b", "c"].map(|name| build_small_file_key(&make_small_file(&["src", name], 4)));
    let call_urgency = CallUrgency::background();
    // One call: `a` of 8 bytes, `b` of 4 bytes, then `c` of 12 bytes.
    for (fetch_key, answer_byte_offset, block_byte_count) in [
        (&first_key, 0, 8),
        (&second_key, 8, 4),
        (&third_key, 12, 12),
    ] {
        let claim = build_claim(&call_urgency, 0, answer_byte_offset, block_byte_count);
        assert!(fixture.folder.shared.claim_block_ahead(fetch_key, claim));
    }
    // A read that started 10 seconds ago has no wait left.
    let read_start = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .expect("this clock reaches back 10 seconds");
    let shared = &fixture.folder.shared;
    let round_trip_duration = match &*lock(&shared.connection_slot) {
        ConnectionSlot::Live { connection, .. } => connection.find_round_trip_duration(),
        _ => None,
    };
    let round_trip_duration = round_trip_duration.expect("the dial measured a round trip");
    assert!(
        round_trip_duration < Duration::from_secs(1),
        "{round_trip_duration:?}"
    );

    // 1 byte per second moves no byte in a round trip under 1 second: 8 bytes
    // before `b` of 4 bytes.
    lock(&shared.read_ahead).note_call(1, Duration::from_secs(1));
    assert_eq!(
        shared.wait_for_claimed_block(&second_key, read_start),
        ClaimedBlockWait::FetchAlone
    );
    assert_eq!(call_urgency.get_stream_urgency(), StreamUrgency::Background);
    // 12 bytes of `c` against 12 bytes before it: not more, so the read waits.
    assert_eq!(
        shared.wait_for_claimed_block(&third_key, read_start),
        ClaimedBlockWait::Ended
    );
    assert_eq!(call_urgency.get_stream_urgency(), StreamUrgency::Foreground);
    // A link that moves more than 4 bytes in the round trip: the read waits.
    lock(&shared.read_ahead).note_call(u64::MAX, Duration::from_micros(1));
    assert_eq!(
        shared.wait_for_claimed_block(&second_key, read_start),
        ClaimedBlockWait::Ended
    );
    // No measured rate: the read waits.
    *lock(&shared.read_ahead) = ReadAhead::default();
    assert_eq!(
        shared.wait_for_claimed_block(&second_key, read_start),
        ClaimedBlockWait::Ended
    );
    // No live connection: the read waits.
    lock(&shared.read_ahead).note_call(1, Duration::from_secs(1));
    let previous_slot =
        std::mem::replace(&mut *lock(&shared.connection_slot), ConnectionSlot::Idle);
    let ConnectionSlot::Live { connection, .. } = previous_slot else {
        panic!("the connection stands");
    };
    connection.close();
    assert_eq!(
        shared.wait_for_claimed_block(&second_key, read_start),
        ClaimedBlockWait::Ended
    );
    assert_eq!(lock(&shared.in_flight_range_fetches).len(), 3);
    lock(&shared.in_flight_range_fetches).clear();
    fixture.folder.close();
}

#[test]
fn a_read_waits_once_the_answer_brought_the_bytes_before_its_block() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    let [first_key, second_key] =
        ["a", "b"].map(|name| build_small_file_key(&make_small_file(&["src", name], 4)));
    let call_urgency = CallUrgency::background();
    assert!(folder
        .shared
        .claim_block_ahead(&first_key, build_claim(&call_urgency, 0, 0, 8)));
    assert!(folder
        .shared
        .claim_block_ahead(&second_key, build_claim(&call_urgency, 0, 8, 4)));
    let read_start = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .expect("this clock reaches back 10 seconds");

    folder
        .shared
        .finish_range_fetch_blocks(std::slice::from_ref(&first_key));

    assert_eq!(
        folder
            .shared
            .wait_for_claimed_block(&second_key, read_start),
        ClaimedBlockWait::Ended
    );
    assert_eq!(call_urgency.get_stream_urgency(), StreamUrgency::Foreground);
    folder.close();
}

#[test]
fn a_read_of_a_small_file_behind_more_bytes_in_a_call_gets_it_with_its_own_call() {
    let fixture = SmallFileFixture::new(&make_names(&["src"]), &make_names(&["a", "b"]), None);
    let [first_key, second_key] =
        ["a", "b"].map(|name| build_small_file_key(&make_small_file(&["src", name], 4)));
    let call_urgency = CallUrgency::background();
    // A call that no thread runs claims `a` as 8 bytes, then `b`. At 1 byte per
    // second the link moves no byte in the round trip.
    lock(&fixture.folder.shared.read_ahead).note_call(1, Duration::from_secs(1));
    assert!(fixture
        .folder
        .shared
        .claim_block_ahead(&first_key, build_claim(&call_urgency, 0, 0, 8)));
    assert!(fixture
        .folder
        .shared
        .claim_block_ahead(&second_key, build_claim(&call_urgency, 0, 8, 4)));

    assert_eq!(fixture.read_file(0, "b"), b"bbbb");

    assert_eq!(fixture.get_range_read_count(), 1);
    assert_eq!(call_urgency.get_stream_urgency(), StreamUrgency::Background);
    let mut claimed_keys: Vec<RangeFetchKey> = lock(&fixture.folder.shared.in_flight_range_fetches)
        .keys()
        .cloned()
        .collect();
    claimed_keys.sort_by_key(|fetch_key| fetch_key.path_names.clone());
    assert_eq!(claimed_keys, [first_key, second_key]);
    lock(&fixture.folder.shared.in_flight_range_fetches).clear();
    fixture.folder.close();
}

#[test]
fn a_small_files_call_frees_the_block_of_each_file_that_its_answer_brought() {
    let fixture = SmallFileFixture::new(&make_names(&["src"]), &make_names(&["a", "b", "c"]), None);
    *lock(&fixture.fake_desk.file_changes.answered_small_file_count) = Some(1);
    let small_files = ["a", "b", "c"].map(|name| make_small_file(&["src", name], 4));
    let fetch_keys = small_files.each_ref().map(build_small_file_key);
    let call_urgency = CallUrgency::background();
    for (file_index, fetch_key) in fetch_keys.iter().enumerate() {
        let claim = build_claim(&call_urgency, 0, 4 * file_index as u64, 4);
        assert!(fixture.folder.shared.claim_block_ahead(fetch_key, claim));
    }

    let answer_byte_count =
        fixture
            .folder
            .shared
            .fetch_small_files(&small_files, Instant::now(), &call_urgency);

    assert_eq!(answer_byte_count, 4);
    let mut claimed_keys: Vec<RangeFetchKey> = lock(&fixture.folder.shared.in_flight_range_fetches)
        .keys()
        .cloned()
        .collect();
    claimed_keys.sort_by_key(|fetch_key| fetch_key.path_names.clone());
    assert_eq!(claimed_keys, [fetch_keys[1].clone(), fetch_keys[2].clone()]);
    fixture.folder.close();
}

#[test]
fn read_ahead_blocks_go_into_calls_of_the_blocks_that_the_link_moves_in_half_a_second() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_saved_server(Some(TEST_FINGERPRINT.to_string())),
    )
    .expect("the folder opens");
    lock(&folder.shared.read_ahead_calls).running_thread_count = MAX_READ_AHEAD_CALL_COUNT;
    // 256 KiB in 250 ms is 512 KiB in 500 ms: calls of 2 blocks.
    lock(&folder.shared.read_ahead)
        .note_call(RANGE_CACHE_BLOCK_BYTE_COUNT, Duration::from_millis(250));
    let path_names = vec!["big.bin".to_string()];
    let file_length_bytes = 100 * RANGE_CACHE_BLOCK_BYTE_COUNT;

    for read_block_index in 0..2 {
        folder.shared.start_read_ahead(
            &path_names,
            "version-1",
            file_length_bytes,
            read_block_index..read_block_index + 1,
        );
    }

    let read_ahead_calls = lock(&folder.shared.read_ahead_calls);
    let call_block_indexes: Vec<Vec<u64>> = read_ahead_calls
        .waiting_calls
        .iter()
        .map(|waiting_call| {
            waiting_call
                .list_fetch_keys()
                .iter()
                .map(|fetch_key| fetch_key.block_index)
                .collect()
        })
        .collect();
    assert_eq!(call_block_indexes, [vec![2, 3], vec![4, 5]]);
    let ReadAheadCall::FileBlocks {
        fetch_keys: first_call_keys,
        call_urgency: first_call_urgency,
        ..
    } = &read_ahead_calls.waiting_calls[0]
    else {
        panic!("{:?}", read_ahead_calls.waiting_calls[0]);
    };
    let first_call_keys = first_call_keys.clone();
    let first_call_urgency = first_call_urgency.clone();
    drop(read_ahead_calls);
    // Each block holds the urgency of its own call: a raise through the claim
    // of block 3 reaches the call of blocks 2 and 3 alone.
    lock(&folder.shared.in_flight_range_fetches)[&first_call_keys[1]]
        .call_urgency
        .raise();
    let claimed_urgencies: Vec<(u64, StreamUrgency)> = {
        let claims = lock(&folder.shared.in_flight_range_fetches);
        let mut claimed_urgencies: Vec<(u64, StreamUrgency)> = claims
            .iter()
            .map(|(fetch_key, claim)| {
                (
                    fetch_key.block_index,
                    claim.call_urgency.get_stream_urgency(),
                )
            })
            .collect();
        claimed_urgencies.sort_by_key(|(block_index, _)| *block_index);
        claimed_urgencies
    };
    assert_eq!(
        claimed_urgencies,
        [
            (2, StreamUrgency::Foreground),
            (3, StreamUrgency::Foreground),
            (4, StreamUrgency::Background),
            (5, StreamUrgency::Background),
        ]
    );
    assert_eq!(
        first_call_urgency.get_stream_urgency(),
        StreamUrgency::Foreground
    );
    folder.close();
}

#[test]
fn small_files_split_into_calls_by_answer_bytes_cache_bytes_and_record_length() {
    let list_call_lengths = |small_files: &[SmallFile], max_answer_byte_count: u64| -> Vec<usize> {
        let calls = split_small_files_into_calls(small_files.to_vec(), max_answer_byte_count);
        let mut split_files = Vec::new();
        let mut call_lengths = Vec::new();
        for call in calls {
            let ReadAheadCall::SmallFiles {
                small_files,
                call_urgency,
            } = call
            else {
                panic!("{call:?}");
            };
            assert_eq!(call_urgency.get_stream_urgency(), StreamUrgency::Background);
            let mut record_bytes = Vec::new();
            write_file_service_record(
                &mut record_bytes,
                &FileServiceCall::ReadSmallFiles {
                    folders: group_small_files_by_folder(&small_files),
                },
            )
            .expect("the record encodes");
            assert!(record_bytes.len() - 4 <= MAX_CALL_RECORD_BYTE_COUNT as usize);
            call_lengths.push(small_files.len());
            split_files.extend(small_files);
        }
        assert_eq!(split_files, small_files);
        call_lengths
    };
    let make_files = |file_count: usize, name_filler: &str, byte_count: u64| -> Vec<SmallFile> {
        (0..file_count)
            .map(|file_number| {
                make_small_file(
                    &["src", &format!("{name_filler}{file_number:03}")],
                    byte_count,
                )
            })
            .collect()
    };
    let seven_blocks = 7 * RANGE_CACHE_BLOCK_BYTE_COUNT;
    assert_eq!(list_call_lengths(&[], seven_blocks), Vec::<usize>::new());
    assert_eq!(
        list_call_lengths(&make_files(513, "", 1), seven_blocks),
        [512, 1]
    );
    assert_eq!(
        list_call_lengths(
            &make_files(9, "", RANGE_CACHE_BLOCK_BYTE_COUNT),
            seven_blocks
        ),
        [7, 2]
    );
    assert_eq!(
        list_call_lengths(
            &make_files(3, "", RANGE_CACHE_BLOCK_BYTE_COUNT),
            RANGE_CACHE_BLOCK_BYTE_COUNT
        ),
        [1, 1, 1]
    );
    // Two files of 100 KiB fit 256 KiB, and a third does not.
    assert_eq!(
        list_call_lengths(&make_files(5, "", 100 * 1024), RANGE_CACHE_BLOCK_BYTE_COUNT),
        [2, 2, 1]
    );
    // A file larger than the answer bytes of a call goes into a call alone.
    assert_eq!(
        list_call_lengths(&make_files(2, "", RANGE_CACHE_BLOCK_BYTE_COUNT), 1024),
        [1, 1]
    );
    // A name of 1 003 bytes takes 1 007 bytes of the record.
    assert_eq!(
        list_call_lengths(&make_files(40, &"n".repeat(1000), 1), seven_blocks),
        [32, 8]
    );
    // Each `\u{1}` takes 6 bytes of the record.
    assert_eq!(
        list_call_lengths(&make_files(20, &"\u{1}".repeat(300), 1), seven_blocks),
        [17, 3]
    );
}

impl SessionFolder {
    /// Create the empty file `entry_name` with `unix_mode` in the local store,
    /// at the root, as a macOS viewer creates `.DS_Store` while desk is
    /// unreachable, and give its entry.
    pub(crate) fn create_test_local_file(&self, entry_name: &str, unix_mode: u32) -> FoundEntry {
        let path_names = vec![entry_name.to_string()];
        let attributes = self
            .shared
            .local_store
            .create(&path_names, unix_mode)
            .expect("the local file makes");
        let entry_id = self
            .shared
            .assign_entry_id(ROOT_ENTRY_ID, entry_name)
            .expect("the entry gets an id");
        FoundEntry {
            entry_id,
            attributes: self.present_attributes(&path_names, attributes),
        }
    }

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

/// Wait until the outbox sender of `folder` settled every rename.
fn wait_for_settled_renames(folder: &SessionFolder) {
    let wait_start = Instant::now();
    while folder.shared.running_changes.has_change(|_| true) && wait_start.elapsed() < LONG_HOLD {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!folder.shared.running_changes.has_change(|_| true));
}

/// A folder of `fake_desk` whose sender takes no edit.
fn open_folder_without_sender(state_directory: &Path, fake_desk: &FakeDeskServer) -> SessionFolder {
    let folder = SessionFolder::open(state_directory, &make_fake_desk_saved_server(fake_desk))
        .expect("the folder opens");
    stop_outbox_sender(&folder);
    folder
}

/// Let go of the state folder of `folder` as a router that replaces its
/// process image does: the lock goes, and nothing of the folder finishes.
fn release_folder_as_a_restart_does(folder: SessionFolder) {
    stop_outbox_sender(&folder);
    folder
        .state_lease
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    std::mem::forget(folder);
}

/// End the outbox sender of `folder`, and wait for its thread.
fn stop_outbox_sender(folder: &SessionFolder) {
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    folder.shared.wake_outbox_sender();
    if let Some(sender_handle) = lock(&folder.shared.sender_thread_handle).take() {
        sender_handle.join().expect("the sender thread ends");
    }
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
        .put_block(
            path_names,
            file_version,
            0,
            block_bytes,
            None,
            || 0,
            |_, _| false,
        )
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
    folder
        .shared
        .ensure_live_connection(Instant::now())
        .expect("desk answers");

    let shown_attributes = folder
        .set_attributes(entry_id, Some(0o700), EntryTimes::default(), None)
        .expect("the mode is set");
    let edit_modified_time = folder
        .shared
        .outbox
        .find_modified_time(&path_names)
        .expect("the edit has a time");

    assert_eq!(
        shown_attributes,
        FileServiceAttributes {
            unix_mode: 0o700,
            modified_time_unix_ns: edit_modified_time,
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

    folder.shared.move_cached_file_versions(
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
fn a_save_moves_the_cached_bytes_only_when_it_replaced_the_version_of_the_edit() {
    for (has_newer_edit, is_saved_over_base, old_block, new_block) in [
        (true, true, None, Some(b"bXbb".to_vec())),
        (true, false, Some(b"bbbb".to_vec()), None),
        (false, true, None, Some(b"bXbb".to_vec())),
        (false, false, Some(b"bbbb".to_vec()), None),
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
            Some(&make_answered_file("version-2", 4)),
            is_saved_over_base,
            true,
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
                    None,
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
            .drain(
                |_| true,
                |finished_write| {
                    folder
                        .shared
                        .outbox
                        .merge_finished_write(finished_write, OutboxEntryState::WaitingToSend)
                        .map(|_| ())
                        .map_err(|_| ())
                },
            )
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

    let mode_result = folder.set_attributes(
        entry_id,
        Some(0o600),
        EntryTimes::default(),
        Some(Duration::ZERO),
    );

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
        |folder, entry_id| {
            folder
                .set_attributes(entry_id, Some(0o600), EntryTimes::default(), None)
                .map(|_| ())
        },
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

/// The record of watch 1 that the root entry `entry_name` got the attributes
/// `attributes`, or went, by a change of its name.
fn make_name_record(
    entry_name: &str,
    change_kind: EntryChangeKind,
    attributes: Option<FileServiceAttributes>,
) -> FileServiceWatchRecord {
    FileServiceWatchRecord::EntryChanged {
        watch_number: 1,
        folder_path_names: Vec::new(),
        entry_name: entry_name.to_string(),
        change_kind,
        attributes,
        folder_attributes: None,
        last_answer_number: 0,
    }
}

/// Take `watch_records` from desk, one after the other.
fn take_watch_records(folder: &SessionFolder, watch_records: Vec<FileServiceWatchRecord>) {
    for watch_record in watch_records {
        take_watch_record(
            &folder.shared,
            lock(&folder.shared.connection_slot),
            watch_record,
        );
    }
}

/// The names and the kinds of the changes that wait for the apps.
fn take_reported_changes(folder: &SessionFolder) -> Vec<(String, SessionMachineChangeKind)> {
    folder
        .shared
        .change_queue
        .take_waiting_changes()
        .into_iter()
        .map(|change| (change.path_names.join("/"), change.change_kind))
        .collect()
}

#[test]
fn an_own_change_of_a_name_that_desk_reports_before_its_answer_is_no_change_for_the_apps() {
    type OwnChange = fn(&SessionFolder, u64) -> Result<(), SessionFolderError>;
    let own_changes: [(OwnChange, Vec<FileServiceWatchRecord>); 3] = [
        (
            |folder, entry_id| {
                folder
                    .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
                    .map(|_| ())
            },
            vec![
                make_name_record("notes.txt", EntryChangeKind::Renamed, None),
                make_name_record(
                    "renamed.txt",
                    EntryChangeKind::Renamed,
                    Some(make_file_attributes("version-2", 4, "")),
                ),
            ],
        ),
        (
            |folder, entry_id| folder.delete_entry(entry_id, None),
            vec![make_name_record(
                "notes.txt",
                EntryChangeKind::Removed,
                None,
            )],
        ),
        (
            |folder, _| {
                folder
                    .create_file(ROOT_ENTRY_ID, "new.txt", 0o644)
                    .map(|_| ())
            },
            vec![make_name_record(
                "new.txt",
                EntryChangeKind::Created,
                Some(make_file_attributes("created-version", 0, "")),
            )],
        ),
    ];
    for (own_change, own_records) in own_changes {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-1");
        let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
        let entry_id = assign_root_entry_id(&folder, "notes.txt");
        let other_attributes = make_file_attributes("version-1", 4, "");

        run_during_change(
            &fake_desk,
            || own_change(&folder, entry_id),
            || {
                take_watch_records(&folder, own_records);
                take_watch_records(
                    &folder,
                    vec![make_name_record(
                        "theirs.txt",
                        EntryChangeKind::Created,
                        Some(other_attributes),
                    )],
                );
                assert_eq!(
                    take_reported_changes(&folder),
                    [(
                        "theirs.txt".to_string(),
                        SessionMachineChangeKind::Created {
                            entry_kind: FileEntryKind::RegularFile,
                        }
                    )]
                );
            },
        )
        .expect("the change takes place");

        assert_eq!(take_reported_changes(&folder), []);
        folder.close();
    }
}

#[test]
fn a_waiting_name_change_that_desk_reports_before_its_answer_is_no_change_for_the_apps() {
    type QueueChange = fn(&Outbox, &[String]) -> Result<(), OutboxError>;
    let queued_changes: [(&str, QueueChange, FileServiceWatchRecord); 2] = [
        (
            "notes.txt",
            |outbox, path_names| {
                outbox.delete_file(
                    path_names,
                    &make_file_attributes("version-1", 4, ""),
                    1,
                    false,
                )
            },
            make_name_record("notes.txt", EntryChangeKind::Removed, None),
        ),
        (
            "new.txt",
            |outbox, path_names| outbox.create_file(path_names, 0o644, 1, None),
            make_name_record(
                "new.txt",
                EntryChangeKind::Created,
                Some(make_file_attributes("created-version", 0, "")),
            ),
        ),
    ];
    for (entry_name, queue_change, own_record) in queued_changes {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-1");
        let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
        queue_change(&folder.shared.outbox, &[entry_name.to_string()]).expect("the change lands");
        let entry_number = folder.list_outbox_entries()[0].entry_number;

        run_during_change(
            &fake_desk,
            || send_one_outbox_entry(&folder.shared, entry_number),
            || take_watch_records(&folder, vec![own_record]),
        )
        .expect("the send ends");

        assert_eq!(take_reported_changes(&folder), [], "{entry_name}");
        folder.close();
    }
}

#[test]
fn a_change_of_another_person_during_an_own_change_of_the_name_reaches_the_apps_after_it() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    run_during_change(
        &fake_desk,
        || folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None),
        || {
            take_watch_records(
                &folder,
                vec![make_name_record(
                    "renamed.txt",
                    EntryChangeKind::ContentChanged,
                    Some(make_file_attributes("version-3", 9, "")),
                )],
            );
            assert_eq!(take_reported_changes(&folder), []);
        },
    )
    .expect("the rename takes place");

    assert_eq!(
        take_reported_changes(&folder),
        [(
            "renamed.txt".to_string(),
            SessionMachineChangeKind::ContentChanged
        )]
    );
    assert_eq!(
        folder
            .lookup_entry(ROOT_ENTRY_ID, "renamed.txt")
            .expect("the file is found")
            .attributes,
        make_file_attributes("version-3", 9, "")
    );
    folder.close();
}

/// The changes that reach the apps after `own_change` of `notes.txt` at `version-1`,
/// which sets its mode, during which desk reported that the file got
/// `reported_attributes`. The mode change gives the file `version-3`.
fn list_changes_after_own_mode_change(
    own_change: impl FnOnce(&SessionFolder) -> Result<(), SessionFolderError> + Send,
    reported_attributes: FileServiceAttributes,
) -> Vec<(String, SessionMachineChangeKind)> {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    *lock(&fake_desk.file_changes.attributes_version) = Some("version-3".to_string());
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    run_during_change(
        &fake_desk,
        || own_change(&folder),
        || {
            take_watch_records(
                &folder,
                vec![make_name_record(
                    "notes.txt",
                    EntryChangeKind::ContentChanged,
                    Some(reported_attributes),
                )],
            );
            assert_eq!(take_reported_changes(&folder), []);
        },
    )
    .expect("the change takes place");
    let reported_changes = take_reported_changes(&folder);
    folder.close();
    reported_changes
}

#[test]
fn the_version_between_the_save_and_the_mode_change_of_one_edit_is_no_change_for_the_apps() {
    let send_edit = |folder: &SessionFolder| {
        let path_names = vec!["notes.txt".to_string()];
        assign_root_entry_id(folder, "notes.txt");
        store_outbox_edit(
            folder,
            &path_names,
            1,
            b"X",
            &OutboxEntryState::WaitingToSend,
        );
        store_outbox_mode(folder, &path_names);
        let entry_number = folder.list_outbox_entries()[0].entry_number;
        send_one_outbox_entry(&folder.shared, entry_number)
    };
    for (reported_version, expected_changes) in [
        ("version-2", vec![]),
        ("version-3", vec![]),
        (
            "their-version",
            vec![(
                "notes.txt".to_string(),
                SessionMachineChangeKind::ContentChanged,
            )],
        ),
    ] {
        assert_eq!(
            list_changes_after_own_mode_change(
                send_edit,
                make_file_attributes(reported_version, 4, "")
            ),
            expected_changes,
            "{reported_version}"
        );
    }
}

#[test]
fn a_mode_change_that_desk_reports_before_its_answer_is_no_change_for_the_apps() {
    let set_mode = |folder: &SessionFolder| {
        let entry_id = assign_root_entry_id(folder, "notes.txt");
        folder
            .set_attributes(entry_id, Some(0o600), EntryTimes::default(), None)
            .map(|_| ())
    };
    let own_attributes = FileServiceAttributes {
        unix_mode: 0o600,
        ..make_file_attributes("version-3", 4, "")
    };
    assert_eq!(
        list_changes_after_own_mode_change(set_mode, own_attributes),
        []
    );
    assert_eq!(
        list_changes_after_own_mode_change(set_mode, make_file_attributes("their-version", 9, "")),
        [(
            "notes.txt".to_string(),
            SessionMachineChangeKind::ContentChanged
        )]
    );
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

/// Rename `notes.txt` to `renamed.txt` on a desk that runs the rename and gives
/// no answer that can be read. Gives the id of the file.
fn rename_without_answer(folder: &SessionFolder, fake_desk: &FakeDeskServer) -> u64 {
    let entry_id = assign_root_entry_id(folder, "notes.txt");
    *lock(&fake_desk.file_changes.lost_answer) = Some(LostAnswer::AnswerIsMalformed);
    let rename_result = folder.rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None);
    assert!(
        matches!(
            rename_result,
            Err(SessionFolderError::MalformedAnswer { .. })
        ),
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
fn the_sender_settles_every_pending_rename_after_an_open() {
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

    let reopened = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder reopens");
    wait_for_settled_renames(&reopened);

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

/// The spooled length of `notes.txt`, and the state of its outbox entry.
fn read_edit_places(folder: &SessionFolder) -> (Option<u64>, Option<OutboxEntryState>) {
    let path_names = ["notes.txt".to_string()];
    let spooled_length = folder
        .shared
        .spool
        .describe(&path_names)
        .map(|unfinished_edit| unfinished_edit.logical_length_bytes);
    let outbox_state = folder
        .shared
        .outbox
        .entry_meta_for_path(&path_names)
        .map(|outbox_meta| outbox_meta.outbox_state);
    (spooled_length, outbox_state)
}

#[test]
fn a_file_that_was_only_cut_is_finished_after_its_quiet_time() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder.truncate_file(entry_id, 2).expect("the cut lands");
    let earliest_finish_time = Instant::now() + QUIET_FINISH_DURATION;
    folder
        .finish_file_when_quiet(entry_id)
        .expect("the quiet time starts");
    let latest_finish_time = Instant::now() + QUIET_FINISH_DURATION;

    let next_finish_time = folder
        .shared
        .finish_quiet_files(Instant::now())
        .expect("the file still waits");
    assert!((earliest_finish_time..=latest_finish_time).contains(&next_finish_time));
    assert_eq!(read_edit_places(&folder), (Some(2), None));

    assert_eq!(folder.shared.finish_quiet_files(next_finish_time), None);
    assert_eq!(
        read_edit_places(&folder),
        (None, Some(OutboxEntryState::WaitingToSend))
    );
    folder.close();
}

#[test]
fn a_file_that_waits_for_its_quiet_time_is_finished_after_a_router_restart() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder.truncate_file(entry_id, 2).expect("the cut lands");
    folder
        .finish_file_when_quiet(entry_id)
        .expect("the quiet time starts");
    release_folder_as_a_restart_does(folder);

    let resumed = SessionFolder::open_resumed(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder resumes");
    stop_outbox_sender(&resumed);

    assert_eq!(
        resumed
            .shared
            .finish_quiet_files(Instant::now() + QUIET_FINISH_DURATION),
        None
    );
    assert_eq!(
        read_edit_places(&resumed),
        (None, Some(OutboxEntryState::WaitingToSend))
    );
    resumed.close();
}

#[test]
fn a_resumed_open_moves_a_held_write_whose_rename_is_no_longer_pending_into_the_outbox() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder
        .write_file_range(entry_id, 0, b"ABC")
        .expect("the write lands");
    let unowned_spool_writes_path = folder
        .shared
        .state_folder_path
        .join(UNOWNED_SPOOL_WRITES_FILE_NAME);
    folder.close();
    drop(folder);
    replace_state_file(
        &unowned_spool_writes_path,
        br#"{"paths_held_for_rename":[["notes.txt"]],"quiet_entry_ids":[]}"#,
    )
    .expect("the file writes");

    let resumed = SessionFolder::open_resumed(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder resumes");
    stop_outbox_sender(&resumed);

    assert_eq!(
        read_edit_places(&resumed),
        (None, Some(OutboxEntryState::NeedsChoice))
    );
    assert_eq!(
        read_unowned_spool_writes(&resumed.shared.state_folder_path).expect("the file reads"),
        UnownedSpoolWrites::default()
    );
    resumed.unmount().expect("the unmount finishes");
    assert!(!unowned_spool_writes_path.exists());
}

#[test]
fn a_write_or_a_sync_ends_the_quiet_time_of_a_file() {
    type EndQuietTime = fn(&SessionFolder, u64) -> Result<(), SessionFolderError>;
    type EditPlaces = (Option<u64>, Option<OutboxEntryState>);
    let rows: [(&str, EndQuietTime, EditPlaces); 3] = [
        (
            "write",
            |folder, entry_id| folder.write_file_range(entry_id, 0, b"ABC"),
            (Some(3), None),
        ),
        (
            "sync",
            |folder, entry_id| folder.sync_file(entry_id),
            (None, Some(OutboxEntryState::WaitingToSend)),
        ),
        (
            "synced write",
            |folder, entry_id| folder.write_and_sync_file_range(entry_id, 0, b"ABC"),
            (None, Some(OutboxEntryState::WaitingToSend)),
        ),
    ];
    for (row_name, end_quiet_time, expected_places) in rows {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-1");
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let entry_id = assign_root_entry_id(&folder, "notes.txt");
        folder.truncate_file(entry_id, 2).expect("the cut lands");
        folder
            .finish_file_when_quiet(entry_id)
            .expect("the quiet time starts");

        end_quiet_time(&folder, entry_id).expect(row_name);

        let after_quiet_time = Instant::now() + QUIET_FINISH_DURATION;
        assert_eq!(
            folder.shared.finish_quiet_files(after_quiet_time),
            None,
            "{row_name}"
        );
        assert_eq!(read_edit_places(&folder), expected_places, "{row_name}");
        folder.close();
    }
}

#[test]
fn a_file_with_no_unfinished_edit_starts_no_quiet_time() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder
        .finish_file_when_quiet(entry_id)
        .expect("the call changes nothing");
    assert!(lock(&folder.shared.quiet_finish_time_by_entry_id).is_empty());
    assert!(matches!(
        folder.finish_file_when_quiet(entry_id + 100),
        Err(SessionFolderError::StaleEntryId)
    ));
    folder.close();
}

#[test]
fn a_folder_that_closes_finishes_each_file_that_waits_for_its_quiet_time() {
    type CloseFolder = fn(&SessionFolder);
    let rows: [(&str, CloseFolder); 2] = [
        ("close", |folder| folder.close()),
        ("unmount", |folder| {
            folder.unmount().expect("the folder unmounts");
        }),
    ];
    for (row_name, close_folder) in rows {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk("version-1");
        let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
        let entry_id = assign_root_entry_id(&folder, "notes.txt");
        folder.truncate_file(entry_id, 2).expect("the cut lands");
        folder
            .finish_file_when_quiet(entry_id)
            .expect("the quiet time starts");

        close_folder(&folder);

        assert_eq!(
            read_edit_places(&folder),
            (None, Some(OutboxEntryState::WaitingToSend)),
            "{row_name}"
        );
    }
}

#[test]
fn the_sender_wakes_at_the_end_of_a_quiet_time() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = SessionFolder::open(
        state_directory.path(),
        &make_fake_desk_saved_server(&fake_desk),
    )
    .expect("the folder opens");
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder.truncate_file(entry_id, 2).expect("the cut lands");
    folder
        .finish_file_when_quiet(entry_id)
        .expect("the quiet time starts");

    let deadline = Instant::now() + Duration::from_secs(15);
    while read_edit_places(&folder).0.is_some() {
        assert!(Instant::now() < deadline, "the edit was never finished");
        std::thread::sleep(Duration::from_millis(20));
    }
    folder.close();
}

#[test]
fn a_refusal_is_reported_to_one_write_and_again_after_the_next_refusal() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let path_names = ["notes.txt".to_string()];
    let refused_state = OutboxEntryState::Refused {
        refusal_reason: SaveRefusalReason::NoWriteAccess,
    };
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    store_outbox_edit(&folder, &path_names, 0, b"A", &refused_state);
    let write_reports_refusal =
        || match folder.write_file_range_and_report_refusal(entry_id, 0, b"B") {
            Ok(()) => false,
            Err(SessionFolderError::SaveRefused {
                refusal_reason: SaveRefusalReason::NoWriteAccess,
            }) => true,
            Err(write_error) => panic!("the write failed: {write_error}"),
        };
    assert!(write_reports_refusal());
    assert!(!write_reports_refusal());

    folder.sync_file(entry_id).expect("the edit is finished");
    let [outbox_entry] = folder
        .shared
        .outbox
        .list_entries()
        .try_into()
        .expect("one edit");
    let send_claim = folder
        .shared
        .outbox
        .claim_entry(outbox_entry.entry_number, &OutboxEntryState::WaitingToSend)
        .expect("the send starts");
    set_outbox_entry_state_if_revision(
        &folder.shared,
        send_claim,
        outbox_entry.revision,
        refused_state,
    )
    .expect("desk refuses again");
    assert!(write_reports_refusal());
    assert!(!write_reports_refusal());
    folder.close();
}

/// Open a folder that is connected to `fake_desk` and holds a watched listing of
/// its root with `notes.txt` at `kept_version` alone.
fn open_folder_with_known_file(
    state_directory: &Path,
    fake_desk: &FakeDeskServer,
    kept_version: &str,
) -> SessionFolder {
    let folder = open_folder_without_sender(state_directory, fake_desk);
    folder
        .shared
        .ensure_live_connection(Instant::now())
        .expect("the folder connects");
    store_kept_file_attributes(&folder, "notes.txt", 4, kept_version);
    folder
}

#[test]
fn a_change_of_a_known_file_asks_desk_for_nothing_else() {
    type FileChange = fn(&SessionFolder, u64) -> Result<(), SessionFolderError>;
    let file_changes: [(FileChange, &str); 3] = [
        (
            |folder, entry_id| {
                folder
                    .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
                    .map(|_| ())
            },
            "rename notes.txt",
        ),
        (
            |folder, entry_id| folder.delete_entry(entry_id, None),
            "delete notes.txt",
        ),
        (
            |folder, _| {
                store_outbox_edit(
                    folder,
                    &["notes.txt".to_string()],
                    1,
                    b"X",
                    &OutboxEntryState::WaitingToSend,
                );
                let entry_number = folder.list_outbox_entries()[0].entry_number;
                send_one_outbox_entry(&folder.shared, entry_number)
            },
            "save notes.txt",
        ),
    ];
    for (file_change, call) in file_changes {
        let state_directory = tempfile::tempdir().expect("the temp folder makes");
        let fake_desk = spawn_fake_desk_with_path_attributes(
            "version-1",
            HashMap::from([(
                vec!["notes.txt".to_string()],
                Some(make_file_attributes("version-1", 4, "")),
            )]),
        );
        let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
        let entry_id = assign_root_entry_id(&folder, "notes.txt");

        file_change(&folder, entry_id).expect("the change takes place");

        assert_eq!(*lock(&fake_desk.file_changes.calls), [call]);
        assert_eq!(folder.list_outbox_entries(), []);
        folder.close();
    }
}

#[test]
fn a_file_that_desk_saved_shows_the_attributes_of_the_save_with_no_other_call() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["notes.txt".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-1", 4, "")),
        )]),
    );
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    store_outbox_edit(
        &folder,
        &path_names,
        1,
        b"X",
        &OutboxEntryState::WaitingToSend,
    );
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    send_one_outbox_entry(&folder.shared, entry_number).expect("the save ends");

    let found_entry = folder
        .lookup_entry(ROOT_ENTRY_ID, "notes.txt")
        .expect("the file is found");

    assert_eq!(
        found_entry.attributes,
        make_file_attributes("version-2", 4, "")
    );
    assert_eq!(*lock(&fake_desk.file_changes.calls), ["save notes.txt"]);
    folder.close();
}

#[test]
fn a_change_of_a_file_that_desk_changed_first_names_the_version_on_desk() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-0");
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    folder
        .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
        .expect("the rename takes place");
    store_kept_file_attributes(&folder, "renamed.txt", 4, "version-0");
    folder
        .delete_entry(entry_id, None)
        .expect("the delete takes place");

    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        [
            "rename notes.txt",
            "read renamed.txt",
            "read notes.txt",
            "rename notes.txt",
            "delete renamed.txt",
            "read renamed.txt",
            "delete renamed.txt",
        ]
    );
    folder.close();
}

#[test]
fn a_save_of_a_file_that_desk_changed_first_is_read_at_the_next_send() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["notes.txt".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-5",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-5", 9, "")),
        )]),
    );
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    store_outbox_edit(
        &folder,
        &path_names,
        1,
        b"X",
        &OutboxEntryState::WaitingToSend,
    );
    let entry_number = folder.list_outbox_entries()[0].entry_number;

    let mut outbox_states = Vec::new();
    for _ in 0..2 {
        send_one_outbox_entry(&folder.shared, entry_number).expect("the send ends");
        outbox_states.push(folder.list_outbox_entries()[0].outbox_state.clone());
    }

    assert_eq!(
        outbox_states,
        [
            OutboxEntryState::WaitingToSend,
            OutboxEntryState::ChangedOnDesk
        ]
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        ["save notes.txt", "read notes.txt"]
    );
    folder.close();
}

#[test]
fn a_delete_or_a_rename_of_a_file_that_desk_no_longer_has_is_refused() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["other.txt"]);
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let entry_id = assign_root_entry_id(&folder, "notes.txt");

    for change_result in [
        folder.delete_entry(entry_id, None),
        folder
            .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
            .map(|_| ()),
    ] {
        assert!(
            matches!(
                change_result,
                Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
            ),
            "{change_result:?}"
        );
    }
    assert_eq!(
        *lock(&fake_desk.file_changes.renamed_paths),
        Vec::<(Vec<String>, Vec<String>)>::new()
    );
    folder.close();
}

#[test]
fn a_rename_of_a_new_file_that_desk_does_not_have_waits_for_its_send() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["other.txt"]);
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    folder
        .shared
        .outbox
        .create_file(&["new.txt".to_string()], 0o600, 1, None)
        .expect("the new file lands");
    let entry_id = assign_root_entry_id(&folder, "new.txt");

    let rename_result = folder.rename_entry(
        entry_id,
        ROOT_ENTRY_ID,
        "renamed.txt",
        Some(Duration::from_millis(20)),
    );

    assert!(
        matches!(rename_result, Err(SessionFolderError::OutboxEntrySending)),
        "{rename_result:?}"
    );
    folder.close();
}

#[test]
fn a_move_that_desk_cannot_rename_keeps_the_old_file_until_desk_saved_the_whole_copy() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let old_path_names = vec!["notes.txt".to_string()];
    let new_path_names = vec![OTHER_DISK_FOLDER_NAME.to_string(), "notes.txt".to_string()];
    let desk_attributes = make_file_attributes("version-1", 0, "notes.txt");
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(old_path_names.clone(), Some(desk_attributes.clone()))]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let outbox = &folder.shared.outbox;
    outbox
        .set_file_attributes(
            &old_path_names,
            &desk_attributes,
            None,
            EntryTimes::default(),
        )
        .expect("the file gets an entry");
    outbox
        .rename_file(
            &old_path_names,
            &new_path_names,
            &desk_attributes,
            None,
            1,
            false,
        )
        .expect("the move is stored");
    let (copy_number, _) = outbox
        .find_entry_meta(&new_path_names)
        .expect("the moved file waits");
    let (deletion_number, _) = outbox
        .find_entry_meta(&old_path_names)
        .expect("the deletion waits");

    send_one_outbox_entry(&folder.shared, copy_number).expect("the rename is refused");
    send_one_outbox_entry(&folder.shared, copy_number).expect("the copy is created");
    send_one_outbox_entry(&folder.shared, deletion_number).expect("the deletion waits");

    let (_, copy_meta) = outbox
        .find_entry_meta(&new_path_names)
        .expect("the copy waits");
    assert_eq!(copy_meta.entry_kind, OutboxEntryKind::Edit);
    assert_eq!(copy_meta.base_version, "created-version");
    assert_eq!(
        copy_meta
            .moved_from
            .map(|moved_file| (moved_file.path_names, moved_file.desk_move)),
        Some((old_path_names.clone(), outbox::DeskMove::Copy))
    );
    let (_, deletion_meta) = outbox
        .find_entry_meta(&old_path_names)
        .expect("the deletion still waits");
    assert_eq!(
        deletion_meta.entry_kind,
        OutboxEntryKind::Deletion {
            name_time_unix_ns: 1
        }
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        [
            "rename notes.txt",
            "read notes.txt",
            "read other-disk/notes.txt",
            "create other-disk/notes.txt"
        ]
    );

    let copy_revision = outbox
        .snapshot(copy_number)
        .expect("the copy reads")
        .revision;
    let is_copy_done = outbox
        .finish_save(
            copy_number,
            copy_revision,
            &outbox::SavedEdit {
                file_version: "version-2",
                file_length_bytes: 0,
                changed_unix_mode: None,
                is_mode_saved: true,
            },
        )
        .expect("the copy is saved");
    send_one_outbox_entry(&folder.shared, deletion_number).expect("the deletion is sent");

    assert!(is_copy_done);
    assert!(outbox.is_empty());
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        [
            "rename notes.txt",
            "read notes.txt",
            "read other-disk/notes.txt",
            "create other-disk/notes.txt",
            "delete notes.txt"
        ]
    );
    folder.close();
}

#[test]
fn a_new_folder_shows_its_names_with_no_call() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let made_folder = folder
        .create_folder(ROOT_ENTRY_ID, "made", 0o755)
        .expect("the folder is made");
    let missing_file = folder.lookup_entry(made_folder.entry_id, "notes.txt");
    assert!(
        matches!(
            missing_file,
            Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
        ),
        "{missing_file:?}"
    );
    folder
        .create_file(made_folder.entry_id, "notes.txt", 0o644)
        .expect("the file is made");

    let folder_listing = folder
        .list_folder(made_folder.entry_id)
        .expect("the folder lists");

    let listed_names: Vec<String> = folder_listing
        .entries
        .into_iter()
        .map(|listed_entry| listed_entry.entry_name)
        .collect();
    assert_eq!(listed_names, ["notes.txt"]);
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        ["create folder made", "create made/notes.txt"]
    );
    folder.close();
}

#[test]
fn a_file_that_was_saved_and_renamed_is_read_with_no_call() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-9");
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let entry_id = folder
        .create_file(ROOT_ENTRY_ID, "notes.lock", 0o644)
        .expect("the file is made")
        .entry_id;
    folder
        .write_file_range(entry_id, 0, b"abcd")
        .expect("the write lands");
    folder.sync_file(entry_id).expect("the file syncs");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    send_one_outbox_entry(&folder.shared, entry_number).expect("the save ends");
    folder
        .rename_entry(entry_id, ROOT_ENTRY_ID, "renamed.txt", None)
        .expect("the rename takes place");

    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 4, &mut read_bytes)
        .expect("the file reads");

    assert_eq!(read_bytes, b"abcd");
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        ["create notes.lock", "save notes.lock", "rename notes.lock"]
    );
    assert_eq!(fake_desk.range_read_count.load(Ordering::SeqCst), 0);
    folder.close();
}

#[test]
fn an_edit_starts_from_the_version_that_the_last_read_gave_after_desk_changed_the_file() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk_with_files(&["notes.txt"]);
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let path = vec!["notes.txt".to_string()];
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    let reply = FileRangeAnswer {
        head_file_version: "version-1".into(),
        trailer_file_version: "version-1".into(),
        byte_count_read: 4,
    };
    assert!(folder
        .shared
        .cache_fetched_range_if_whole(&path, "version-1", &reply, 4, 0, b"abcd"));
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 4, &mut read_bytes)
        .expect("the read ends");
    assert_eq!(read_bytes, b"abcd");

    store_kept_file_attributes(&folder, "notes.txt", 7, "version-2");
    folder
        .write_file_range(entry_id, 0, b"WX")
        .expect("the write ends");

    let spooled = folder
        .shared
        .spool
        .describe(&path)
        .expect("the edit is spooled");
    assert_eq!(
        (
            spooled.base_version.as_str(),
            spooled.base_file_length_bytes
        ),
        ("version-1", 4)
    );
    folder.close();
}

#[test]
fn a_rename_over_a_file_that_desk_changed_since_the_last_read_waits_in_the_outbox() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_with_known_file(state_directory.path(), &fake_desk, "version-1");
    let path = vec!["notes.txt".to_string()];
    let notes_id = assign_root_entry_id(&folder, "notes.txt");
    let reply = FileRangeAnswer {
        head_file_version: "version-1".into(),
        trailer_file_version: "version-1".into(),
        byte_count_read: 4,
    };
    assert!(folder
        .shared
        .cache_fetched_range_if_whole(&path, "version-1", &reply, 4, 0, b"abcd"));
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(notes_id, 0, 4, &mut read_bytes)
        .expect("the read ends");
    assert_eq!(read_bytes, b"abcd");
    store_kept_file_attributes(&folder, "notes.txt", 7, "version-2");
    let new_id = folder
        .create_file(ROOT_ENTRY_ID, "notes.new", 0o644)
        .expect("the file is made")
        .entry_id;
    folder
        .write_file_range(new_id, 0, b"WXYZ")
        .expect("the write lands");
    folder.sync_file(new_id).expect("the file syncs");
    let entry_number = folder.list_outbox_entries()[0].entry_number;
    send_one_outbox_entry(&folder.shared, entry_number).expect("the create ends");
    send_one_outbox_entry(&folder.shared, entry_number).expect("the save ends");
    assert_eq!(folder.list_outbox_entries().len(), 0);

    folder
        .rename_entry(new_id, ROOT_ENTRY_ID, "notes.txt", None)
        .expect("the rename takes place");

    let (_, outbox_meta) = folder
        .shared
        .outbox
        .find_entry_meta(&path)
        .expect("the edit of notes.txt waits");
    assert_eq!(
        (
            &outbox_meta.entry_kind,
            outbox_meta.base_version.as_str(),
            outbox_meta.base_file_length_bytes
        ),
        (&OutboxEntryKind::Edit, "version-1", 4)
    );
    assert_eq!(
        *lock(&fake_desk.file_changes.calls),
        ["create notes.new", "save notes.new"]
    );
    folder.close();
}

#[test]
fn a_served_version_comes_back_after_the_folder_closes_and_opens_again() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec!["notes.txt".to_string()];
    let fake_desk = spawn_fake_desk_with_path_attributes(
        "version-1",
        HashMap::from([(
            path_names.clone(),
            Some(make_file_attributes("version-1", 4, "")),
        )]),
    );
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let entry_id = assign_root_entry_id(&folder, "notes.txt");
    let mut read_bytes = Vec::new();
    folder
        .read_file_range(entry_id, 0, 4, &mut read_bytes)
        .expect("the read lands");
    folder.close();
    drop(folder);

    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);

    assert_eq!(
        folder.shared.find_served_file(&path_names),
        Some(ServedFile {
            file_version: "version-1".to_string(),
            file_length_bytes: 4,
            unix_mode: 0o644,
        })
    );
    folder.close();
}

#[test]
fn a_rename_moves_the_served_version_only_from_the_version_it_started_at_with_the_same_bytes() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let fake_desk = spawn_fake_desk("version-1");
    let folder = open_folder_without_sender(state_directory.path(), &fake_desk);
    let to_path_names = vec!["notes.bak".to_string()];
    assign_root_entry_id(&folder, "notes.bak");
    let read_attributes = make_file_attributes("version-1", 4, "");
    for (source_attributes, answered_attributes, expected_version) in [
        (
            make_file_attributes("version-2", 4, ""),
            make_file_attributes("version-2-renamed", 4, ""),
            "version-1",
        ),
        (
            read_attributes.clone(),
            make_file_attributes("version-1-renamed", 9, ""),
            "version-1",
        ),
        (
            read_attributes.clone(),
            make_file_attributes("version-1-renamed", 4, ""),
            "version-1-renamed",
        ),
    ] {
        folder
            .shared
            .record_served_file(&to_path_names, &read_attributes);

        folder.shared.settle_renamed_served_file(
            &to_path_names,
            &source_attributes,
            &answered_attributes,
        );

        assert_eq!(
            folder
                .shared
                .find_served_file(&to_path_names)
                .map(|served_file| served_file.file_version),
            Some(expected_version.to_string()),
            "{} renamed as {}",
            source_attributes.file_version,
            answered_attributes.file_version
        );
    }
    folder.close();
}
