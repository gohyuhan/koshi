//! The call server of a file service connection: one handler thread per
//! call stream, serving the calls of `koshi_ipc::file_service`.
//!
//! Each call writes one record and ends its write direction. The handler
//! reads that record, dispatches on it, writes the answer records, and
//! ends its write direction. A byte range answer streams the file's
//! bytes between its head and trailer records. A folder listing answer
//! streams one folder at a time: the requested folder as it is read,
//! each subfolder whole or not at all.
//!
//! The stream engine holds at most
//! [`MAX_RUNNING_CALL_COUNT`](koshi_ipc::file_service::MAX_RUNNING_CALL_COUNT)
//! calls still answering on one connection. An open over that count is
//! refused at once. The handler reads the call record under its own
//! byte cap and read deadline.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use koshi_ipc::file_service::{
    read_file_service_record_with_cap, validate_one_path_name, validate_path_names,
    write_file_service_record, FileEntryKind, FileServiceAnswer, FileServiceAttributes,
    FileServiceCall, FileServiceEntry, FileServiceRefusal, FileServiceStreamKind, FolderWatchState,
    NumberedAnswer, SmallFilesOfFolder, MAX_CALL_RECORD_BYTE_COUNT,
    MAX_LISTED_NAME_COUNT_PER_RECORD, MAX_SMALL_FILE_BYTE_COUNT, MAX_SUBFOLDER_ENTRY_COUNT,
};

#[cfg(target_os = "macos")]
mod followed_files;
#[cfg(target_os = "macos")]
mod macos_entry_attributes;
pub(crate) mod watch;
pub(crate) mod write;
pub(crate) mod write_journal;
use koshi_ipc::forward_stream::{CallStreamHandler, StreamSocket};
#[cfg(target_os = "macos")]
use macos_entry_attributes::{stat_held_entry, stat_named_entry, BulkFolderEntries};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
};

/// How long the call record read waits for the whole record: 2 seconds.
const CALL_RECORD_READ_TIMEOUT_DURATION: Duration = Duration::from_secs(2);

/// The state one file service connection's calls share.
///
/// A call server stands per connection. It records when each folder was
/// listed, for the subtree rule of a listing.
pub(crate) struct FileServiceCallServer {
    /// When each folder name list was last listed on this connection.
    last_listed_folder_times: Mutex<HashMap<Vec<String>, Instant>>,
    /// How long a listed folder counts for the subtree rule.
    subtree_listing_window_duration: Duration,
    /// The router-wide watch registry.
    pub(crate) watch_registry: Arc<watch::FileServiceWatchRegistry>,
    /// The watch connection of this call server, when its watch stream stands.
    pub(crate) connection_watch_slot: Mutex<Option<Arc<watch::ConnectionWatches>>>,
    /// The write context of the router.
    pub(crate) write_context: Arc<write::FileServiceWriteContext>,
    /// The number of the connection's last answer record. 0 before the first.
    last_answer_number: AtomicU64,
}

impl FileServiceCallServer {
    /// Whether `folder_path_names` was listed within the subtree window.
    fn is_recently_listed(&self, folder_path_names: &[String]) -> bool {
        let last_listed_times = self
            .last_listed_folder_times
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        match last_listed_times.get(folder_path_names) {
            Some(listed_at) => listed_at.elapsed() < self.subtree_listing_window_duration,
            None => false,
        }
    }

    /// Drop every listing time older than the subtree window.
    fn prune_listings(&self) {
        let now = Instant::now();
        let mut last_listed_times = self
            .last_listed_folder_times
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        last_listed_times.retain(|_, listed_at| {
            now.duration_since(*listed_at) < self.subtree_listing_window_duration
        });
    }

    /// Record the listing of each folder in `folder_path_name_lists` at
    /// the current instant.
    fn record_listings(&self, folder_path_name_lists: &[Vec<String>]) {
        let now = Instant::now();
        let mut last_listed_times = self
            .last_listed_folder_times
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        for folder_path_names in folder_path_name_lists {
            last_listed_times.insert(folder_path_names.clone(), now);
        }
    }
}

/// One call server for one file service connection.
pub(crate) fn create_call_server(
    watch_registry: &Arc<watch::FileServiceWatchRegistry>,
    write_context: &Arc<write::FileServiceWriteContext>,
) -> Arc<FileServiceCallServer> {
    Arc::new(FileServiceCallServer {
        last_listed_folder_times: Mutex::new(HashMap::new()),
        subtree_listing_window_duration:
            koshi_ipc::file_service::LAST_LISTED_PARENT_WINDOW_DURATION,
        watch_registry: Arc::clone(watch_registry),
        connection_watch_slot: Mutex::new(None),
        write_context: Arc::clone(write_context),
        last_answer_number: AtomicU64::new(0),
    })
}

/// The engine handler that serves the call streams of `server`. The
/// handler returns promptly: a watch stream registers its
/// connection here, then spawns its serving thread, and a call
/// stream spawns its serving thread here.
pub(crate) fn call_stream_handler_for(server: &Arc<FileServiceCallServer>) -> CallStreamHandler {
    let served_server = Arc::clone(server);
    Arc::new(
        move |stream_socket: StreamSocket, stream_kind| match stream_kind {
            FileServiceStreamKind::Call => {
                let call_server = Arc::clone(&served_server);
                std::thread::Builder::new()
                    .name("koshi-file-service-call".to_string())
                    .spawn(move || serve_one_call(&call_server, stream_socket))
                    .is_ok()
            }
            FileServiceStreamKind::Watch => {
                watch::spawn_watch_stream_serving(&served_server, stream_socket).is_some()
            }
        },
    )
}

/// The length and payload of one call share a single deadline.
struct CallRecordReader<'a> {
    stream_socket: &'a StreamSocket,
    read_deadline: Instant,
}

impl Read for CallRecordReader<'_> {
    fn read(&mut self, call_bytes: &mut [u8]) -> io::Result<usize> {
        self.stream_socket
            .read_before(call_bytes, self.read_deadline)
    }
}

/// Serve one call stream. The call record reads under
/// [`MAX_CALL_RECORD_BYTE_COUNT`] and
/// [`CALL_RECORD_READ_TIMEOUT_DURATION`]. A record past the cap or past
/// the deadline ends the stream with no answer. Every exit shuts the
/// write half down. After the answer, the stream reads and drops
/// incoming bytes until the client ends its write direction: at most
/// the range byte count the call announces, each read under
/// [`CALL_RECORD_READ_TIMEOUT_DURATION`]. The stream engine refuses an
/// open over the running-call count before any handler thread starts.
pub(crate) fn serve_one_call(server: &Arc<FileServiceCallServer>, mut stream_socket: StreamSocket) {
    let mut call_reader = CallRecordReader {
        stream_socket: &stream_socket,
        read_deadline: Instant::now() + CALL_RECORD_READ_TIMEOUT_DURATION,
    };
    let call = match read_file_service_record_with_cap(&mut call_reader, MAX_CALL_RECORD_BYTE_COUNT)
    {
        Ok(call) if Instant::now() < call_reader.read_deadline => call,
        _ => {
            let _ = stream_socket.shutdown_write();
            return;
        }
    };
    if let Err(refusal) = dispatch_call(server, &call, &mut stream_socket) {
        let _ = write_answer(
            server,
            &mut stream_socket,
            FileServiceAnswer::Refused { refusal },
        );
    }
    let _ = stream_socket.shutdown_write();
    drain_unread_call_bytes(&stream_socket, compute_announced_range_byte_count(&call));
}

/// The range byte count one call announces after its record: the sum
/// of the written range lengths of a `WriteSessionFile` call, 0 for
/// every other call.
fn compute_announced_range_byte_count(call: &FileServiceCall) -> u64 {
    match call {
        FileServiceCall::WriteSessionFile { written_ranges, .. } => written_ranges
            .iter()
            .fold(0, |byte_count: u64, written_range| {
                byte_count.saturating_add(written_range.byte_count)
            }),
        _ => 0,
    }
}

/// Read and drop incoming bytes until the client ends its write
/// direction, a read fails or waits past
/// [`CALL_RECORD_READ_TIMEOUT_DURATION`], or more than
/// `announced_byte_count` bytes arrive. Reads nothing when
/// `announced_byte_count` is 0.
fn drain_unread_call_bytes(stream_socket: &StreamSocket, announced_byte_count: u64) {
    if announced_byte_count == 0 {
        return;
    }
    let mut dropped_bytes = vec![0u8; 64 * 1024];
    let mut dropped_byte_count: u64 = 0;
    while dropped_byte_count <= announced_byte_count {
        let read_deadline = Instant::now() + CALL_RECORD_READ_TIMEOUT_DURATION;
        match stream_socket.read_before(&mut dropped_bytes, read_deadline) {
            Ok(0) => return,
            Ok(read_byte_count) => dropped_byte_count += read_byte_count as u64,
            Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Dispatch one call. `Ok` means the answer records stand written.
fn dispatch_call(
    server: &FileServiceCallServer,
    call: &FileServiceCall,
    stream_socket: &mut StreamSocket,
) -> Result<(), FileServiceRefusal> {
    match call {
        FileServiceCall::ListRoots => write_answer(
            server,
            stream_socket,
            FileServiceAnswer::Roots {
                root_path_name_lists: list_root_path_name_lists(),
            },
        ),
        FileServiceCall::ReadAttributes { path_names } => {
            let answer = answer_read_attributes_call(server, path_names)?;
            write_answer(server, stream_socket, answer)
        }
        FileServiceCall::ListFolder {
            path_names,
            maximum_entry_count,
            should_include_subfolders,
        } => match serve_list_folder_call(
            server,
            path_names,
            *maximum_entry_count,
            *should_include_subfolders,
            stream_socket,
        ) {
            ListServeOutcome::Answered | ListServeOutcome::StreamEnded => Ok(()),
            ListServeOutcome::Refused(refusal) => Err(refusal),
        },
        FileServiceCall::ReadSmallFiles { folders } => {
            serve_read_small_files_call(server, folders, stream_socket)
        }
        FileServiceCall::ReadRange {
            path_names,
            start_offset_byte_count,
            byte_count,
        } => match serve_read_range_call(
            server,
            path_names,
            *start_offset_byte_count,
            *byte_count,
            stream_socket,
        ) {
            RangeServeOutcome::Answered | RangeServeOutcome::StreamEnded => Ok(()),
            RangeServeOutcome::Refused(refusal) => Err(refusal),
        },
        FileServiceCall::ReadLink { path_names } => {
            let contained_link_target_names = read_link_target_names(path_names)?;
            write_answer(
                server,
                stream_socket,
                FileServiceAnswer::LinkTarget {
                    contained_link_target_names,
                },
            )
        }
        FileServiceCall::WriteSessionFile {
            path_names,
            base_version,
            file_length_bytes,
            written_ranges,
            entry_times,
        } => {
            let write_outcome = write::serve_write_session_file_call(
                &server.write_context,
                path_names,
                base_version,
                *file_length_bytes,
                written_ranges,
                *entry_times,
                stream_socket,
            );
            serve_write_outcome(server, write_outcome, stream_socket)
        }
        FileServiceCall::CreateFile {
            path_names,
            unix_mode,
        } => serve_name_change_outcome(
            server,
            write::serve_create_file_call(&server.write_context, path_names, *unix_mode),
            stream_socket,
        ),
        FileServiceCall::CreateFolder {
            path_names,
            unix_mode,
        } => {
            let outcome =
                write::serve_create_folder_call(&server.write_context, path_names, *unix_mode);
            let outcome = match outcome {
                write::CallServeOutcome::Answered(FileServiceAnswer::Attributes {
                    attributes,
                    ..
                }) => write::CallServeOutcome::Answered(FileServiceAnswer::FolderCreated {
                    folder: watch_created_folder(server, path_names, attributes),
                }),
                other_outcome => other_outcome,
            };
            serve_name_change_outcome(server, outcome, stream_socket)
        }
        FileServiceCall::SetAttributes {
            path_names,
            known_version,
            unix_mode,
            entry_times,
        } => serve_write_outcome(
            server,
            write::serve_set_attributes_call(
                &server.write_context,
                path_names,
                known_version.as_deref(),
                *unix_mode,
                *entry_times,
            ),
            stream_socket,
        ),
        FileServiceCall::CreateLink {
            path_names,
            link_target,
        } => serve_name_change_outcome(
            server,
            write::serve_create_link_call(&server.write_context, path_names, link_target),
            stream_socket,
        ),
        FileServiceCall::Delete {
            path_names,
            deleted_version,
        } => serve_name_change_outcome(
            server,
            write::serve_delete_call(
                &server.write_context,
                path_names,
                deleted_version.as_deref(),
            ),
            stream_socket,
        ),
        FileServiceCall::Rename {
            from_path_names,
            to_path_names,
            replaced_version,
            source_identity_key,
        } => serve_name_change_outcome(
            server,
            write::serve_rename_call(
                &server.write_context,
                from_path_names,
                to_path_names,
                replaced_version.as_deref(),
                source_identity_key.as_deref(),
            ),
            stream_socket,
        ),
    }
}

/// Number the answer of one write call outcome, end its commit, write the answer,
/// and delete the staging file of the outcome.
fn serve_write_outcome(
    server: &FileServiceCallServer,
    write_outcome: write::WriteCallOutcome,
    stream_socket: &mut StreamSocket,
) -> Result<(), FileServiceRefusal> {
    let answer = match write_outcome.outcome {
        write::CallServeOutcome::Answered(answer) => Some(answer),
        write::CallServeOutcome::Refused(refusal) => Some(FileServiceAnswer::Refused { refusal }),
        write::CallServeOutcome::StreamEnded => None,
    };
    let numbered_answer = answer.map(|answer| number_answer(server, answer));
    drop(write_outcome.commit_permit);
    let write_result = numbered_answer.map_or(Ok(()), |numbered_answer| {
        write_numbered_answer(stream_socket, &numbered_answer)
    });
    if let Some(staging_path) = &write_outcome.staging_path_to_delete_after_answer {
        let _ = std::fs::remove_file(staging_path);
    }
    write_result
}

/// Write the answer of one name-change call outcome.
fn serve_name_change_outcome(
    server: &FileServiceCallServer,
    outcome: write::CallServeOutcome,
    stream_socket: &mut StreamSocket,
) -> Result<(), FileServiceRefusal> {
    match outcome {
        write::CallServeOutcome::Answered(answer) => write_answer(server, stream_socket, answer),
        write::CallServeOutcome::Refused(refusal) => Err(refusal),
        write::CallServeOutcome::StreamEnded => Ok(()),
    }
}

/// Give `answer` the next answer number of the connection.
fn number_answer(server: &FileServiceCallServer, answer: FileServiceAnswer) -> NumberedAnswer {
    NumberedAnswer {
        answer_number: server.last_answer_number.fetch_add(1, Ordering::SeqCst) + 1,
        answer,
    }
}

/// Write one answer record with the next answer number of the connection.
fn write_answer(
    server: &FileServiceCallServer,
    stream_socket: &mut StreamSocket,
    answer: FileServiceAnswer,
) -> Result<(), FileServiceRefusal> {
    write_numbered_answer(stream_socket, &number_answer(server, answer))
}

/// Write one answer record. A write failure reads as an `IoError` refusal: the
/// stream is ending either way.
fn write_numbered_answer(
    stream_socket: &mut StreamSocket,
    numbered_answer: &NumberedAnswer,
) -> Result<(), FileServiceRefusal> {
    write_file_service_record(stream_socket, numbered_answer).map_err(|write_error| {
        FileServiceRefusal::IoError {
            error_detail: write_error.to_string(),
        }
    })
}

/// Whether this machine's file paths name one root per drive letter.
fn has_drive_roots() -> bool {
    cfg!(windows)
}

/// One resolved entry path: the held parent folder handle, the stored
/// names, and the final entry name. `entry_name` is `None` only for a
/// root itself.
///
/// A path resolves through held folder handles, one name at a time.
/// No step follows a link. On a one-root machine the parent handle of
/// a top-level name is a handle on `/`. On macOS `/tmp`, `/var` and
/// `/etc` are links, so a path through `tmp` answers `NotFolder` at
/// that level. The viewer reaches such a folder through `ReadLink` on
/// `tmp` itself and its own next call.
struct ResolvedEntryPath {
    /// The held handle of the parent folder.
    parent_folder: File,
    /// The names as the serving machine stores them.
    stored_path_names: Vec<String>,
    /// The final entry name as stored. `None` at a root.
    entry_name: Option<String>,
    /// The final entry, opened relative to its parent. Windows only.
    #[cfg(windows)]
    entry_handle: File,
}

/// Resolve `path_names` through held folder handles, confirming at
/// every level that each name is the stored name. A name the disk
/// resolves only by case is `NotFound` at that level. A link at any
/// level is never followed.
///
/// # Errors
/// [`FileServiceRefusal::InvalidName`] on an invalid name.
/// [`FileServiceRefusal::NotFound`] when a level has no entry under
/// the exact stored name, or a middle level is missing.
/// [`FileServiceRefusal::NotFolder`] when a middle level is a link or
/// a non-folder.
fn resolve_entry_path(path_names: &[String]) -> Result<ResolvedEntryPath, FileServiceRefusal> {
    let drive_letter = validate_path_names(path_names, has_drive_roots())?;
    #[cfg(unix)]
    {
        let _ = drive_letter;
        resolve_entry_path_unix(path_names)
    }
    #[cfg(windows)]
    {
        resolve_entry_path_windows(path_names, drive_letter)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = drive_letter;
        Err(FileServiceRefusal::IoError {
            error_detail: "no path resolution on this platform".to_string(),
        })
    }
}

/// Open the folder that holds the entry at `path_names`, for traversal, and
/// answer it with its stored names. A root answers itself. The entry itself
/// can be missing.
///
/// # Errors
/// The errors of [`resolve_entry_path`] for the folder.
fn open_parent_folder(path_names: &[String]) -> Result<(Vec<String>, File), FileServiceRefusal> {
    let drive_letter = validate_path_names(path_names, has_drive_roots())?;
    let folder_path_names = parent_path_names(path_names);
    #[cfg(unix)]
    {
        let _ = drive_letter;
        let folder_file = open_searched_folder_unix(&folder_path_names)?;
        Ok((folder_path_names, folder_file))
    }
    #[cfg(windows)]
    {
        let drive_letter = drive_letter.ok_or(FileServiceRefusal::InvalidName)?;
        let folder_file = open_searched_folder_windows(drive_letter, &folder_path_names[1..])?;
        let mut stored_path_names = folder_path_names;
        stored_path_names[0] = drive_letter.to_string();
        Ok((stored_path_names, folder_file))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (drive_letter, folder_path_names);
        Err(FileServiceRefusal::IoError {
            error_detail: "no folder open on this platform".to_string(),
        })
    }
}

/// The parent name list of `path_names`. The root is its own parent on a
/// drive machine; the empty list is its own parent on a one-root
/// machine.
fn parent_path_names(path_names: &[String]) -> Vec<String> {
    if has_drive_roots() {
        if path_names.len() <= 1 {
            path_names.to_vec()
        } else {
            path_names[..path_names.len() - 1].to_vec()
        }
    } else if path_names.is_empty() {
        Vec::new()
    } else {
        path_names[..path_names.len() - 1].to_vec()
    }
}

/// Whether `path_names` names a root itself.
fn is_root_path_names(path_names: &[String]) -> bool {
    path_names.is_empty() || (has_drive_roots() && path_names.len() == 1)
}

/// Open a parent for path traversal without requesting its listing.
#[cfg(any(target_os = "linux", target_os = "android"))]
const FOLDER_SEARCH_ACCESS: libc::c_int = libc::O_PATH;
#[cfg(target_os = "macos")]
const FOLDER_SEARCH_ACCESS: libc::c_int = libc::O_SEARCH;
#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_os = "macos"))
))]
const FOLDER_SEARCH_ACCESS: libc::c_int = libc::O_RDONLY;

/// Open the root for traversal or for listing the root itself.
#[cfg(unix)]
fn open_root_folder(access_flags: libc::c_int) -> Result<File, FileServiceRefusal> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(access_flags | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/")
        .map_err(map_io_error_to_refusal)
}

/// Open one child folder relative to `parent_folder`, following no
/// link. A link or a non-folder at the name answers `NotFolder`.
/// Unix only.
#[cfg(unix)]
fn open_child_folder_unix(
    parent_folder: &File,
    entry_name: &str,
    access_flags: libc::c_int,
) -> Result<File, FileServiceRefusal> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let entry_name_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    // SAFETY: `parent_folder` is an open folder handle. The name bytes
    // end at the string's NUL. `O_NOFOLLOW` refuses a link at the name.
    let opened_descriptor = unsafe {
        libc::openat(
            parent_folder.as_raw_fd(),
            entry_name_c_string.as_ptr(),
            access_flags | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
    };
    if opened_descriptor < 0 {
        return Err(refuse_for_open_error(&io::Error::last_os_error()));
    }
    // SAFETY: `opened_descriptor` is a new owned descriptor from the
    // open call above.
    Ok(unsafe { File::from_raw_fd(opened_descriptor) })
}

/// Open a child folder for listing without following links.
/// A link or a non-folder answers `NotFolder`.
fn open_child_folder(parent_folder: &File, entry_name: &str) -> Result<File, FileServiceRefusal> {
    #[cfg(unix)]
    {
        open_child_folder_unix(parent_folder, entry_name, libc::O_RDONLY)
    }
    #[cfg(windows)]
    {
        open_child_folder_windows(
            parent_folder,
            entry_name,
            FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY,
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent_folder, entry_name);
        Err(FileServiceRefusal::IoError {
            error_detail: "no folder open on this platform".to_string(),
        })
    }
}

/// The C string of one entry name, or `None` when the name holds a NUL
/// byte. Unix only.
#[cfg(unix)]
fn c_string_for_entry_name(entry_name: &str) -> Option<std::ffi::CString> {
    std::ffi::CString::new(entry_name.as_bytes()).ok()
}

/// Map one open failure at a folder name to its refusal. Unix only.
#[cfg(unix)]
fn refuse_for_open_error(open_error: &io::Error) -> FileServiceRefusal {
    match open_error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => FileServiceRefusal::NotFolder,
        _ => map_io_error_to_refusal(io::Error::from(open_error.kind())),
    }
}

/// Walk `path_names` from a held root handle. Unix only.
#[cfg(unix)]
fn resolve_entry_path_unix(path_names: &[String]) -> Result<ResolvedEntryPath, FileServiceRefusal> {
    let Some((final_name, middle_path_names)) = path_names.split_last() else {
        return Ok(ResolvedEntryPath {
            parent_folder: open_root_folder(libc::O_RDONLY)?,
            stored_path_names: Vec::new(),
            entry_name: None,
        });
    };
    let parent_folder = open_searched_folder_unix(middle_path_names)?;
    check_stored_name_unix(&parent_folder, final_name)?;
    Ok(ResolvedEntryPath {
        parent_folder,
        stored_path_names: path_names.to_vec(),
        entry_name: Some(final_name.clone()),
    })
}

/// Open the folder at `folder_path_names` for traversal, from a held root
/// handle, confirming the stored name at every level. Unix only.
#[cfg(unix)]
fn open_searched_folder_unix(folder_path_names: &[String]) -> Result<File, FileServiceRefusal> {
    let mut current_folder = open_root_folder(FOLDER_SEARCH_ACCESS)?;
    for folder_name in folder_path_names {
        check_stored_name_unix(&current_folder, folder_name)?;
        current_folder =
            open_child_folder_unix(&current_folder, folder_name, FOLDER_SEARCH_ACCESS)?;
    }
    Ok(current_folder)
}

/// Confirm that `requested_name` in `parent_folder` is the stored
/// name, on macOS: `getattrlistat` on the held handle answers the
/// stored name.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands under the
/// exact stored name.
#[cfg(target_os = "macos")]
fn check_stored_name_unix(
    parent_folder: &File,
    requested_name: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_name_c_string =
        c_string_for_entry_name(requested_name).ok_or(FileServiceRefusal::InvalidName)?;
    let attribute_list = libc::attrlist {
        bitmapcount: 5,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut attribute_buffer = vec![0u8; 4096];
    // SAFETY: `parent_folder` is an open folder handle. The name bytes
    // end at the string's NUL. `attribute_list` asks for one attribute,
    // the entry name. `attribute_buffer` is writable storage of the
    // size given. `FSOPT_NOFOLLOW` names the entry itself.
    let list_result = unsafe {
        libc::getattrlistat(
            parent_folder.as_raw_fd(),
            entry_name_c_string.as_ptr(),
            std::ptr::addr_of!(attribute_list).cast_mut().cast(),
            attribute_buffer.as_mut_ptr().cast(),
            attribute_buffer.len(),
            libc::FSOPT_NOFOLLOW as libc::c_ulong,
        )
    };
    if list_result < 0 {
        let list_error = io::Error::last_os_error();
        return Err(match list_error.kind() {
            io::ErrorKind::NotFound => FileServiceRefusal::NotFound,
            _ => FileServiceRefusal::IoError {
                error_detail: list_error.to_string(),
            },
        });
    }
    let stored_name_bytes = stored_name_bytes_from_reply(&attribute_buffer)?;
    if stored_name_bytes == requested_name.as_bytes() {
        Ok(())
    } else {
        Err(FileServiceRefusal::NotFound)
    }
}

/// The stored name bytes of one `getattrlist` reply that asked for
/// `ATTR_CMN_NAME` alone. The reply opens with a length word. The one
/// attrreference follows it, and its data offset counts from the
/// attrreference. The name must lie inside the reply length.
///
/// # Errors
/// [`FileServiceRefusal::IoError`] on a malformed reply.
#[cfg(target_os = "macos")]
fn stored_name_bytes_from_reply(attribute_buffer: &[u8]) -> Result<Vec<u8>, FileServiceRefusal> {
    fn malformed_reply() -> FileServiceRefusal {
        FileServiceRefusal::IoError {
            error_detail: "the name attribute reply is malformed".to_string(),
        }
    }
    let reply_length_bytes = attribute_buffer.get(0..4).ok_or_else(malformed_reply)?;
    let reply_length_word: [u8; 4] = reply_length_bytes
        .try_into()
        .map_err(|_| malformed_reply())?;
    let reply_length = u32::from_ne_bytes(reply_length_word) as usize;
    if reply_length < 12 || reply_length > attribute_buffer.len() {
        return Err(malformed_reply());
    }
    let name_offset_bytes = attribute_buffer.get(4..8).ok_or_else(malformed_reply)?;
    let name_offset_word: [u8; 4] = name_offset_bytes
        .try_into()
        .map_err(|_| malformed_reply())?;
    let name_data_offset = i32::from_ne_bytes(name_offset_word);
    let name_length_bytes = attribute_buffer.get(8..12).ok_or_else(malformed_reply)?;
    let name_length_word: [u8; 4] = name_length_bytes
        .try_into()
        .map_err(|_| malformed_reply())?;
    let name_data_length = u32::from_ne_bytes(name_length_word) as usize;
    if name_data_offset < 0 {
        return Err(malformed_reply());
    }
    let name_start_byte_index = 4usize.saturating_add(name_data_offset as usize);
    let name_end_byte_index = name_start_byte_index.saturating_add(name_data_length);
    if name_end_byte_index > reply_length {
        return Err(malformed_reply());
    }
    let mut stored_name_bytes =
        attribute_buffer[name_start_byte_index..name_end_byte_index].to_vec();
    if stored_name_bytes.last() == Some(&0) {
        stored_name_bytes.pop();
    }
    Ok(stored_name_bytes)
}

/// Check the stored name without following links. If the alternate
/// spelling names the same file with multiple links, compare individual
/// letters. When the lookups cannot establish case sensitivity, check
/// the exact name in the held directory.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands under the
/// exact stored name. [`FileServiceRefusal::PermissionDenied`] when
/// the name requires a directory check and the parent denies listing.
#[cfg(all(unix, not(target_os = "macos")))]
fn check_stored_name_unix(
    parent_folder: &File,
    requested_name: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let requested_stat = stat_at(parent_folder, requested_name)?;
    let probe_name = case_probe_name(requested_name);
    if probe_name == requested_name {
        return Ok(());
    }
    let can_distinguish_case = |alternate_name: &str| match stat_at(parent_folder, alternate_name) {
        Ok(alternate_stat) => {
            alternate_stat.device_number != requested_stat.device_number
                || alternate_stat.file_number != requested_stat.file_number
        }
        Err(FileServiceRefusal::NotFound) => true,
        Err(_) => false,
    };
    if can_distinguish_case(&probe_name) {
        return Ok(());
    }
    if requested_stat.link_count > 1
        && requested_stat.mode & libc::S_IFMT != libc::S_IFDIR
        && requested_name.is_ascii()
    {
        // Each lookup switches the case of one more ASCII letter.
        let mut alternate_name = requested_name.to_string();
        for (letter_index, letter) in requested_name.bytes().enumerate() {
            if !letter.is_ascii_alphabetic() {
                continue;
            }
            let alternate_letter = &mut alternate_name[letter_index..=letter_index];
            if letter.is_ascii_lowercase() {
                alternate_letter.make_ascii_uppercase();
            } else {
                alternate_letter.make_ascii_lowercase();
            }
            if alternate_name != probe_name && can_distinguish_case(&alternate_name) {
                return Ok(());
            }
        }
    }
    let held_folder_path = format!("/proc/self/fd/{}", parent_folder.as_raw_fd());
    let folder_entries = std::fs::read_dir(&held_folder_path).map_err(map_io_error_to_refusal)?;
    for folder_entry in folder_entries {
        let folder_entry = folder_entry.map_err(map_io_error_to_refusal)?;
        if folder_entry.file_name() == requested_name {
            return Ok(());
        }
    }
    Err(FileServiceRefusal::NotFound)
}

/// The case probe for one requested name: the whole name upper-cased,
/// or lower-cased where upper-casing changes nothing. A name with no
/// case probes as itself.
#[cfg(all(unix, not(target_os = "macos")))]
fn case_probe_name(name: &str) -> String {
    let uppercased_name = name.to_uppercase();
    if uppercased_name != name {
        uppercased_name
    } else {
        name.to_lowercase()
    }
}

/// The owner bits of a mode: read, write and execute.
#[cfg(unix)]
const OWNER_ACCESS_BITS: libc::mode_t = 0o700;

/// One entry stat read on Unix: the device number, the file number,
/// the mode, what the host account may do with the entry as the owner
/// bits of a mode, the owner, the link count, the length, the modified
/// and changed times, and the birth time where the file system reports
/// one.
#[cfg(unix)]
struct UnixEntryStat {
    device_number: u64,
    file_number: u64,
    mode: libc::mode_t,
    account_access_bits: libc::mode_t,
    owner_user_id: libc::uid_t,
    #[cfg(not(target_os = "macos"))]
    link_count: u64,
    file_length_bytes: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
    birth_time: Option<(i64, u32)>,
}

/// What desk knows about the access to the entries of one folder before it
/// looks at an entry.
#[cfg(all(unix, not(target_os = "macos")))]
struct FolderAccess {
    /// The account that desk runs as.
    account_user_id: libc::uid_t,
    /// Whether the file system of the folder takes no write.
    is_read_only: bool,
}

/// Read the [`FolderAccess`] of the open folder `folder_descriptor`. A folder
/// whose file system cannot be asked reads as read-only.
#[cfg(all(unix, not(target_os = "macos")))]
fn read_folder_access(folder_descriptor: libc::c_int) -> FolderAccess {
    // SAFETY: an all-zero `statvfs` is a valid empty result buffer.
    let mut volume_stats = unsafe { std::mem::zeroed::<libc::statvfs>() };
    // SAFETY: the folder is open and the stats block is writable storage.
    let stat_result = unsafe { libc::fstatvfs(folder_descriptor, &mut volume_stats) };
    FolderAccess {
        // SAFETY: `geteuid` takes no argument and never fails.
        account_user_id: unsafe { libc::geteuid() },
        is_read_only: stat_result != 0 || volume_stats.f_flag & libc::ST_RDONLY != 0,
    }
}

/// How much of the answer about writes one stat gave.
#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryWriteState {
    /// The entry is immutable or append-only.
    Protected,
    /// The entry is on the file system of its folder and is neither immutable
    /// nor append-only.
    FollowsFolder,
    /// The stat does not say.
    Unknown,
}

/// What the host account may do with an entry, as the owner bits of a mode.
///
/// - A link gives its own owner bits.
/// - An entry of the host account, and every entry when desk runs as `root`,
///   gives its owner bits.
/// - Every other entry gives what `can_access` answers for `R_OK`, `W_OK` and
///   `X_OK`.
///
/// The write bit goes when the entry or its file system takes no write.
/// `can_access(W_OK)` answers that for [`EntryWriteState::Unknown`].
#[cfg(all(unix, not(target_os = "macos")))]
fn compute_account_access_bits(
    folder_access: &FolderAccess,
    mode: libc::mode_t,
    owner_user_id: libc::uid_t,
    entry_write_state: EntryWriteState,
    can_access: impl Fn(libc::c_int) -> bool,
) -> libc::mode_t {
    let owner_bits = mode & OWNER_ACCESS_BITS;
    if mode & libc::S_IFMT == libc::S_IFLNK {
        return owner_bits;
    }
    let account_user_id = folder_access.account_user_id;
    let has_owner_bits = account_user_id == 0 || account_user_id == owner_user_id;
    let mut access_bits = if has_owner_bits {
        owner_bits
    } else {
        [
            (libc::R_OK, libc::S_IRUSR),
            (libc::W_OK, libc::S_IWUSR),
            (libc::X_OK, libc::S_IXUSR),
        ]
        .into_iter()
        .filter(|(access_mode, _)| can_access(*access_mode))
        .fold(0, |access_bits, (_, owner_bit)| access_bits | owner_bit)
    };
    let can_take_writes = match entry_write_state {
        EntryWriteState::Protected => false,
        EntryWriteState::FollowsFolder => !folder_access.is_read_only,
        EntryWriteState::Unknown => !has_owner_bits || can_access(libc::W_OK),
    };
    if !can_take_writes {
        access_bits &= !libc::S_IWUSR;
    }
    access_bits
}

/// One entry stat from one `libc::stat`, which carries no birth time.
#[cfg(all(unix, not(target_os = "macos")))]
#[allow(clippy::unnecessary_cast)]
fn unix_entry_stat_from_stat(
    entry_stat: &libc::stat,
    folder_access: &FolderAccess,
    can_access: impl Fn(libc::c_int) -> bool,
) -> UnixEntryStat {
    UnixEntryStat {
        device_number: entry_stat.st_dev as u64,
        file_number: entry_stat.st_ino,
        mode: entry_stat.st_mode,
        account_access_bits: compute_account_access_bits(
            folder_access,
            entry_stat.st_mode,
            entry_stat.st_uid,
            EntryWriteState::Unknown,
            can_access,
        ),
        owner_user_id: entry_stat.st_uid,
        link_count: entry_stat.st_nlink as u64,
        file_length_bytes: entry_stat.st_size.max(0) as u64,
        modified_seconds: entry_stat.st_mtime,
        modified_nanoseconds: entry_stat.st_mtime_nsec,
        changed_seconds: entry_stat.st_ctime,
        changed_nanoseconds: entry_stat.st_ctime_nsec,
        birth_time: None,
    }
}

/// `statx` one name in a held folder, without following links.
/// `ENOSYS` and `EPERM` answer the `fstatat` stat with no birth time.
/// Linux only.
///
/// # Errors
/// The first failed call.
#[cfg(target_os = "linux")]
fn statx_unix_entry_stat(
    folder_descriptor: libc::c_int,
    entry_name_pointer: *const libc::c_char,
    statx_flags: libc::c_int,
    folder_access: &FolderAccess,
    can_access: impl Fn(libc::c_int) -> bool,
) -> io::Result<UnixEntryStat> {
    // SAFETY: an all-zero `statx` is a valid empty result buffer.
    let mut statx_result = unsafe { std::mem::zeroed::<libc::statx>() };
    // SAFETY: the folder descriptor is open, the name bytes end at a
    // NUL, and the result block is writable storage of the size the
    // call fills.
    let statx_result_code = unsafe {
        libc::statx(
            folder_descriptor,
            entry_name_pointer,
            statx_flags,
            libc::STATX_BASIC_STATS | libc::STATX_BTIME,
            &mut statx_result,
        )
    };
    if statx_result_code != 0 {
        return Err(io::Error::last_os_error());
    }
    let device_number = libc::makedev(statx_result.stx_dev_major, statx_result.stx_dev_minor);
    let birth_time = if statx_result.stx_mask & libc::STATX_BTIME != 0 {
        birth_time_from_seconds_and_nanoseconds(
            statx_result.stx_btime.tv_sec,
            statx_result.stx_btime.tv_nsec as u32,
        )
    } else {
        None
    };
    let mode = libc::mode_t::from(statx_result.stx_mode);
    let protection_attributes = (libc::STATX_ATTR_IMMUTABLE | libc::STATX_ATTR_APPEND) as u64;
    let mount_root_attribute = libc::STATX_ATTR_MOUNT_ROOT as u64;
    let answered_attributes = statx_result.stx_attributes_mask;
    let are_all_attributes_answered = answered_attributes
        & (protection_attributes | mount_root_attribute)
        == protection_attributes | mount_root_attribute;
    let entry_write_state = if statx_result.stx_attributes & protection_attributes != 0 {
        EntryWriteState::Protected
    } else if are_all_attributes_answered && statx_result.stx_attributes & mount_root_attribute == 0
    {
        EntryWriteState::FollowsFolder
    } else {
        EntryWriteState::Unknown
    };
    Ok(UnixEntryStat {
        device_number: device_number as u64,
        file_number: statx_result.stx_ino,
        mode,
        account_access_bits: compute_account_access_bits(
            folder_access,
            mode,
            statx_result.stx_uid,
            entry_write_state,
            can_access,
        ),
        owner_user_id: statx_result.stx_uid,
        link_count: u64::from(statx_result.stx_nlink),
        file_length_bytes: statx_result.stx_size,
        modified_seconds: statx_result.stx_mtime.tv_sec,
        modified_nanoseconds: statx_result.stx_mtime.tv_nsec as i64,
        changed_seconds: statx_result.stx_ctime.tv_sec,
        changed_nanoseconds: statx_result.stx_ctime.tv_nsec as i64,
        birth_time,
    })
}

/// Whether one failed `statx` call names a kernel or a policy with no
/// `statx`. Linux only.
#[cfg(target_os = "linux")]
fn is_statx_unavailable(statx_error: &io::Error) -> bool {
    matches!(
        statx_error.raw_os_error(),
        Some(error_number) if error_number == libc::ENOSYS || error_number == libc::EPERM
    )
}

/// Stat one name in a held folder, without following links.
///
/// # Errors
/// The first failed call.
#[cfg(all(unix, not(target_os = "macos")))]
fn stat_named_entry(
    folder_descriptor: libc::c_int,
    entry_name_pointer: *const libc::c_char,
) -> io::Result<UnixEntryStat> {
    stat_folder_entry(
        folder_descriptor,
        entry_name_pointer,
        &read_folder_access(folder_descriptor),
    )
}

/// Stat one name in a held folder whose [`FolderAccess`] is
/// `folder_access`, without following links.
///
/// # Errors
/// The first failed call.
#[cfg(all(unix, not(target_os = "macos")))]
fn stat_folder_entry(
    folder_descriptor: libc::c_int,
    entry_name_pointer: *const libc::c_char,
    folder_access: &FolderAccess,
) -> io::Result<UnixEntryStat> {
    let can_access = |access_mode: libc::c_int| {
        // SAFETY: the folder descriptor is open and the name bytes end at a
        // NUL.
        let access_result = unsafe {
            libc::faccessat(
                folder_descriptor,
                entry_name_pointer,
                access_mode,
                libc::AT_EACCESS,
            )
        };
        access_result == 0
    };
    #[cfg(target_os = "linux")]
    match statx_unix_entry_stat(
        folder_descriptor,
        entry_name_pointer,
        libc::AT_SYMLINK_NOFOLLOW,
        folder_access,
        can_access,
    ) {
        Ok(entry_stat) => return Ok(entry_stat),
        Err(statx_error) if is_statx_unavailable(&statx_error) => {}
        Err(statx_error) => return Err(statx_error),
    }
    // SAFETY: an all-zero `stat` is a valid empty result buffer.
    let mut entry_stat_block = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: the folder descriptor is open, the name bytes end at a
    // NUL, and the result block is writable storage of the size the
    // call fills.
    let stat_result = unsafe {
        libc::fstatat(
            folder_descriptor,
            entry_name_pointer,
            &mut entry_stat_block,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if stat_result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unix_entry_stat_from_stat(
        &entry_stat_block,
        folder_access,
        can_access,
    ))
}

/// Stat the entry that `entry_descriptor` holds.
///
/// # Errors
/// The first failed call.
#[cfg(all(unix, not(target_os = "macos")))]
fn stat_held_entry(entry_descriptor: libc::c_int) -> io::Result<UnixEntryStat> {
    let entry_access = read_folder_access(entry_descriptor);
    let can_access = |access_mode: libc::c_int| {
        let held_entry_path = format!("/proc/self/fd/{entry_descriptor}");
        let Some(held_entry_c_string) = c_string_for_entry_name(&held_entry_path) else {
            return false;
        };
        // SAFETY: the path bytes end at a NUL.
        let access_result = unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                held_entry_c_string.as_ptr(),
                access_mode,
                libc::AT_EACCESS,
            )
        };
        access_result == 0
    };
    #[cfg(target_os = "linux")]
    match statx_unix_entry_stat(
        entry_descriptor,
        c"".as_ptr(),
        libc::AT_EMPTY_PATH,
        &entry_access,
        can_access,
    ) {
        Ok(entry_stat) => return Ok(entry_stat),
        Err(statx_error) if is_statx_unavailable(&statx_error) => {}
        Err(statx_error) => return Err(statx_error),
    }
    // SAFETY: an all-zero `stat` is a valid empty result buffer.
    let mut entry_stat_block = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: the entry descriptor is open and the result block is
    // writable storage of the size the call fills.
    let stat_result = unsafe { libc::fstat(entry_descriptor, &mut entry_stat_block) };
    if stat_result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unix_entry_stat_from_stat(
        &entry_stat_block,
        &entry_access,
        can_access,
    ))
}

/// Stat one name in a held folder, without following links.
/// Unix only.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when the name stands in no entry.
#[cfg(unix)]
fn stat_at(parent_folder: &File, entry_name: &str) -> Result<UnixEntryStat, FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let entry_name_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    stat_named_entry(parent_folder.as_raw_fd(), entry_name_c_string.as_ptr())
        .map_err(map_io_error_to_refusal)
}

/// Open a drive root folder in verbatim form. Windows only.
#[cfg(windows)]
fn open_drive_root_folder(
    drive_letter: char,
    desired_access: u32,
) -> Result<File, FileServiceRefusal> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let root_path = PathBuf::from(format!("\\\\?\\{drive_letter}:\\"));
    std::fs::OpenOptions::new()
        .access_mode(desired_access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root_path)
        .map_err(map_windows_open_error)
}

/// Walk `path_names` from a held drive-root handle. Windows only.
#[cfg(windows)]
fn resolve_entry_path_windows(
    path_names: &[String],
    drive_letter: Option<char>,
) -> Result<ResolvedEntryPath, FileServiceRefusal> {
    let Some(drive_letter) = drive_letter else {
        return Err(FileServiceRefusal::InvalidName);
    };
    let mut stored_path_names = vec![drive_letter.to_string()];
    let Some((final_name, middle_path_names)) = path_names[1..].split_last() else {
        let root_folder = open_drive_root_folder(drive_letter, FILE_READ_ATTRIBUTES)?;
        let entry_handle = root_folder.try_clone().map_err(map_io_error_to_refusal)?;
        return Ok(ResolvedEntryPath {
            parent_folder: root_folder,
            stored_path_names,
            entry_name: None,
            entry_handle,
        });
    };
    let parent_folder = open_searched_folder_windows(drive_letter, middle_path_names)?;
    let entry_handle =
        open_relative_to_folder(&parent_folder, final_name, false, FILE_READ_ATTRIBUTES)?;
    check_stored_name_of_handle(&entry_handle, final_name)?;
    stored_path_names.extend_from_slice(&path_names[1..]);
    Ok(ResolvedEntryPath {
        parent_folder,
        stored_path_names,
        entry_name: Some(final_name.clone()),
        entry_handle,
    })
}

/// Open the folder that `folder_names` names under the root of
/// `drive_letter`, confirming the stored name at every level. Windows only.
#[cfg(windows)]
fn open_searched_folder_windows(
    drive_letter: char,
    folder_names: &[String],
) -> Result<File, FileServiceRefusal> {
    let mut current_folder = open_drive_root_folder(drive_letter, FILE_READ_ATTRIBUTES)?;
    for folder_name in folder_names {
        let child_folder =
            open_child_folder_windows(&current_folder, folder_name, FILE_READ_ATTRIBUTES)?;
        check_stored_name_of_handle(&child_folder, folder_name)?;
        current_folder = child_folder;
    }
    Ok(current_folder)
}

/// Open a child folder with `desired_access` relative to `parent_folder`.
/// A reparse point answers `NotFolder`. Windows only.
#[cfg(windows)]
fn open_child_folder_windows(
    parent_folder: &File,
    entry_name: &str,
    desired_access: u32,
) -> Result<File, FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let opened_folder = open_relative_to_folder(parent_folder, entry_name, true, desired_access)?;
    let basic_info = get_file_basic_info(&opened_folder).map_err(map_io_error_to_refusal)?;
    if basic_info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(FileServiceRefusal::NotFolder);
    }
    Ok(opened_folder)
}

/// Map one NTSTATUS from a relative open to its refusal. Windows only.
#[cfg(windows)]
fn map_open_status_to_refusal(create_status: i32) -> FileServiceRefusal {
    use windows_sys::Win32::Foundation::{
        STATUS_ACCESS_DENIED, STATUS_LOCK_NOT_GRANTED, STATUS_MEDIA_WRITE_PROTECTED,
        STATUS_NOT_A_DIRECTORY, STATUS_NOT_SAME_DEVICE, STATUS_OBJECT_NAME_COLLISION,
        STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
        STATUS_SHARING_VIOLATION,
    };
    match create_status {
        status
            if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND =>
        {
            FileServiceRefusal::NotFound
        }
        status if status == STATUS_ACCESS_DENIED => FileServiceRefusal::PermissionDenied,
        status if status == STATUS_NOT_A_DIRECTORY => FileServiceRefusal::NotFolder,
        status if status == STATUS_OBJECT_NAME_COLLISION => FileServiceRefusal::Exists,
        status if status == STATUS_OBJECT_NAME_INVALID => FileServiceRefusal::InvalidName,
        status if status == STATUS_SHARING_VIOLATION || status == STATUS_LOCK_NOT_GRANTED => {
            FileServiceRefusal::NotWritable {
                reason: koshi_ipc::file_service::NotWritableReason::HeldOpenByAnotherProgram,
            }
        }
        status if status == STATUS_MEDIA_WRITE_PROTECTED => FileServiceRefusal::NotWritable {
            reason: koshi_ipc::file_service::NotWritableReason::ReadOnlyFileSystem,
        },
        status if status == STATUS_NOT_SAME_DEVICE => FileServiceRefusal::CrossDevice,
        _ => FileServiceRefusal::IoError {
            error_detail: format!("NTSTATUS {create_status:#010x}"),
        },
    }
}

/// Open `entry_name` relative to `parent_folder` with `NtCreateFile`
/// at one disposition, following no link. With `should_require_folder`,
/// only a folder opens; without it, an entry of any kind opens.
/// Windows only.
///
/// # Errors
/// The NTSTATUS of the failed open.
#[cfg(windows)]
fn open_relative_with_disposition(
    parent_folder: &File,
    entry_name: &str,
    should_require_folder: bool,
    desired_access: u32,
    create_disposition: u32,
) -> Result<File, i32> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    open_relative_with_disposition_and_share_mode(
        parent_folder,
        entry_name,
        should_require_folder,
        desired_access,
        create_disposition,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

/// Open `entry_name` relative to `parent_folder` with `NtCreateFile`
/// at one disposition and one share mode, following no link.
/// Windows only.
///
/// # Errors
/// The NTSTATUS of the failed open.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn open_relative_with_disposition_and_share_mode(
    parent_folder: &File,
    entry_name: &str,
    should_require_folder: bool,
    desired_access: u32,
    create_disposition: u32,
    share_mode: u32,
) -> Result<File, i32> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let mut opened_handle: HANDLE = std::ptr::null_mut();
    let mut io_status_block = IO_STATUS_BLOCK::default();
    let create_options = FILE_OPEN_REPARSE_POINT
        | FILE_SYNCHRONOUS_IO_NONALERT
        | if should_require_folder {
            FILE_DIRECTORY_FILE
        } else {
            0
        };
    // SAFETY: the object attributes live through the call.
    // `opened_handle` and `io_status_block` are writable storage of the
    // sizes the call fills.
    call_with_object_attributes(parent_folder, entry_name, |object_attributes| unsafe {
        NtCreateFile(
            &raw mut opened_handle,
            desired_access | SYNCHRONIZE,
            object_attributes,
            &raw mut io_status_block,
            std::ptr::null(),
            0,
            share_mode,
            create_disposition,
            create_options,
            std::ptr::null(),
            0,
        )
    })?;
    // SAFETY: a negative status opened no handle. A zero or positive
    // status handed back this handle, owned now by the returned file.
    Ok(File::from(unsafe {
        OwnedHandle::from_raw_handle(opened_handle)
    }))
}

/// Run `native_call` with the object attributes that name `entry_name` in
/// `parent_folder`, in any case. Windows only.
///
/// # Errors
/// The negative NTSTATUS that `native_call` answers, and
/// `STATUS_OBJECT_NAME_INVALID` for a name over 32767 UTF-16 units.
#[cfg(windows)]
fn call_with_object_attributes(
    parent_folder: &File,
    entry_name: &str,
    native_call: impl FnOnce(*const windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES) -> i32,
) -> Result<(), i32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Win32::Foundation::{
        OBJ_CASE_INSENSITIVE, STATUS_OBJECT_NAME_INVALID, UNICODE_STRING,
    };
    let mut entry_name_wide_characters: Vec<u16> = entry_name.encode_utf16().collect();
    if entry_name_wide_characters.len() > 32767 {
        return Err(STATUS_OBJECT_NAME_INVALID);
    }
    let unicode_entry_name = UNICODE_STRING {
        Length: (entry_name_wide_characters.len() * 2) as u16,
        MaximumLength: (entry_name_wide_characters.len() * 2) as u16,
        Buffer: entry_name_wide_characters.as_mut_ptr(),
    };
    let object_attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent_folder.as_raw_handle(),
        ObjectName: std::ptr::addr_of!(unicode_entry_name),
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let call_status = native_call(&raw const object_attributes);
    if call_status < 0 {
        return Err(call_status);
    }
    Ok(())
}

/// The access rights that the host account has to the entry that
/// `opened_file` holds. `None` when the file system does not answer. The
/// read-only attribute does not change the answer. Windows only.
#[cfg(windows)]
fn read_effective_access_of_file(opened_file: &File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileStatInformation, NtQueryInformationFile, FILE_STAT_INFORMATION,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let mut stat_information = FILE_STAT_INFORMATION::default();
    let mut io_status_block = IO_STATUS_BLOCK::default();
    // SAFETY: the handle is open for as long as `opened_file` lives, and both
    // blocks are writable storage of the sizes given.
    let query_status = unsafe {
        NtQueryInformationFile(
            opened_file.as_raw_handle(),
            &raw mut io_status_block,
            (&raw mut stat_information).cast(),
            std::mem::size_of::<FILE_STAT_INFORMATION>() as u32,
            FileStatInformation,
        )
    };
    (query_status >= 0).then_some(stat_information.EffectiveAccess)
}

/// The access rights that the host account has to `entry_name` in
/// `parent_folder`, read without an open of the entry. `None` when the file
/// system does not answer. The read-only attribute does not change the answer.
/// Windows only.
#[cfg(windows)]
fn read_effective_access_by_name(parent_folder: &File, entry_name: &str) -> Option<u32> {
    use windows_sys::Wdk::Storage::FileSystem::{
        FileStatInformation, NtQueryInformationByName, FILE_STAT_INFORMATION,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let mut stat_information = FILE_STAT_INFORMATION::default();
    let mut io_status_block = IO_STATUS_BLOCK::default();
    // SAFETY: the object attributes live through the call, and both blocks are
    // writable storage of the sizes given.
    call_with_object_attributes(parent_folder, entry_name, |object_attributes| unsafe {
        NtQueryInformationByName(
            object_attributes,
            &raw mut io_status_block,
            (&raw mut stat_information).cast(),
            std::mem::size_of::<FILE_STAT_INFORMATION>() as u32,
            FileStatInformation,
        )
    })
    .ok()?;
    Some(stat_information.EffectiveAccess)
}

/// Whether the volume of `opened_file` takes no write. A volume that cannot be
/// asked reads as one that takes none. Windows only.
#[cfg(windows)]
fn is_volume_read_only(opened_file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    use windows_sys::Win32::System::SystemServices::FILE_READ_ONLY_VOLUME;
    let mut file_system_flags = 0u32;
    // SAFETY: the handle is open for as long as `opened_file` lives, and
    // `file_system_flags` is writable storage. The null pointers name answers
    // that are not asked for.
    let is_volume_read = unsafe {
        GetVolumeInformationByHandleW(
            opened_file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut file_system_flags,
            std::ptr::null_mut(),
            0,
        )
    };
    is_volume_read == 0 || file_system_flags & FILE_READ_ONLY_VOLUME != 0
}

/// The mode of one Windows entry from its attributes alone: `0o777` for a
/// folder, `0o444` for a read-only entry of another kind, else `0o666`.
/// Windows only.
#[cfg(windows)]
fn compute_windows_unix_mode(entry_kind: FileEntryKind, file_attributes: u32) -> u32 {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY;
    if entry_kind == FileEntryKind::Directory {
        0o777
    } else if file_attributes & FILE_ATTRIBUTE_READONLY != 0 {
        0o444
    } else {
        0o666
    }
}

/// `unix_mode` without each bit that `effective_access` does not give the host
/// account, and without write bits on a read-only volume. A link keeps its
/// mode. A folder keeps its write bits when the account may add an entry to it
/// or delete one from it. With no `effective_access`, which is what a network
/// drive answers, `unix_mode` alone decides on a volume that takes writes.
/// Windows only.
#[cfg(windows)]
fn compute_windows_account_mode(
    entry_kind: FileEntryKind,
    unix_mode: u32,
    effective_access: Option<u32>,
    is_volume_read_only: bool,
) -> u32 {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_DELETE_CHILD, FILE_READ_DATA, FILE_TRAVERSE,
        FILE_WRITE_DATA,
    };
    if entry_kind == FileEntryKind::SymbolicLink {
        return unix_mode;
    }
    let mut account_mode = unix_mode;
    if is_volume_read_only {
        account_mode &= !0o222;
    }
    let Some(effective_access) = effective_access else {
        return account_mode;
    };
    let write_rights = if entry_kind == FileEntryKind::Directory {
        FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_DELETE_CHILD
    } else {
        FILE_WRITE_DATA
    };
    if effective_access & FILE_READ_DATA == 0 {
        account_mode &= !0o444;
    }
    if effective_access & write_rights == 0 {
        account_mode &= !0o222;
    }
    if effective_access & FILE_TRAVERSE == 0 {
        account_mode &= !0o111;
    }
    account_mode
}

/// Open `entry_name` relative to `parent_folder` with `NtCreateFile`,
/// following no link. With `should_require_folder`, only a folder opens;
/// without it, an entry of any kind opens. Windows only.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] for a missing name,
/// [`FileServiceRefusal::NotFolder`] when a folder open meets a
/// non-folder, [`FileServiceRefusal::PermissionDenied`] on access
/// refused, and [`FileServiceRefusal::IoError`] otherwise.
#[cfg(windows)]
fn open_relative_to_folder(
    parent_folder: &File,
    entry_name: &str,
    should_require_folder: bool,
    desired_access: u32,
) -> Result<File, FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    open_relative_to_folder_with_share_mode(
        parent_folder,
        entry_name,
        should_require_folder,
        desired_access,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

/// Open `entry_name` relative to `parent_folder` at one share mode,
/// following no link. Windows only.
///
/// # Errors
/// The refusals of [`open_relative_to_folder`].
#[cfg(windows)]
fn open_relative_to_folder_with_share_mode(
    parent_folder: &File,
    entry_name: &str,
    should_require_folder: bool,
    desired_access: u32,
    share_mode: u32,
) -> Result<File, FileServiceRefusal> {
    use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
    open_relative_with_disposition_and_share_mode(
        parent_folder,
        entry_name,
        should_require_folder,
        desired_access,
        FILE_OPEN,
        share_mode,
    )
    .map_err(map_open_status_to_refusal)
}

/// Confirm that the entry `opened_file` holds carries the stored name
/// `requested_name` as its last component. Windows only. The name comes
/// from `FileNameInfo`. If that name differs, such as a short name
/// on FAT32, the last
/// component of [`windows_final_path_of_file`] decides.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] on a case-only match.
#[cfg(windows)]
fn check_stored_name_of_handle(
    opened_file: &File,
    requested_name: &str,
) -> Result<(), FileServiceRefusal> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    use windows_sys::Win32::Storage::FileSystem::{FileNameInfo, GetFileInformationByHandleEx};
    let mut name_info_bytes = vec![0u8; 4096];
    let name_length_bytes = loop {
        // SAFETY: the handle is open for as long as `opened_file` lives,
        // and `name_info_bytes` is writable storage of the size given.
        let is_name_read = unsafe {
            GetFileInformationByHandleEx(
                opened_file.as_raw_handle(),
                FileNameInfo,
                name_info_bytes.as_mut_ptr().cast(),
                name_info_bytes.len() as u32,
            )
        };

        let name_length_bytes = u32::from_ne_bytes(
            name_info_bytes[..4]
                .try_into()
                .expect("the buffer holds a length"),
        ) as usize;
        if is_name_read != 0 {
            break name_length_bytes;
        }
        let name_error = io::Error::last_os_error();
        if name_error.raw_os_error() != Some(ERROR_MORE_DATA as i32)
            || name_length_bytes > u16::MAX as usize
            || name_length_bytes + 4 <= name_info_bytes.len()
        {
            return Err(map_io_error_to_refusal(name_error));
        }
        name_info_bytes.resize(4 + name_length_bytes, 0);
    };
    let name_wide_bytes =
        name_info_bytes
            .get(4..4 + name_length_bytes)
            .ok_or(FileServiceRefusal::IoError {
                error_detail: "the name info reply is malformed".to_string(),
            })?;
    let name_wide_characters: Vec<u16> = name_wide_bytes
        .chunks_exact(2)
        .map(|character_bytes| u16::from_ne_bytes([character_bytes[0], character_bytes[1]]))
        .collect();
    let full_stored_path =
        String::from_utf16(&name_wide_characters).map_err(|_| FileServiceRefusal::IoError {
            error_detail: "the name info reply is malformed".to_string(),
        })?;
    if full_stored_path.rsplit('\\').next() == Some(requested_name) {
        return Ok(());
    }
    let normalized_path = windows_final_path_of_file(opened_file)?;
    match normalized_path.rsplit('\\').next() {
        Some(stored_name) if stored_name == requested_name => Ok(()),
        _ => Err(FileServiceRefusal::NotFound),
    }
}

/// The normalized final path of the entry an open Windows file holds,
/// from `GetFinalPathNameByHandleW` with `FILE_NAME_NORMALIZED` and
/// `VOLUME_NAME_DOS`: `\\?\Y:\p\notes.txt`. Each component is the
/// stored long name in its stored case.
#[cfg(windows)]
fn windows_final_path_of_file(opened_file: &File) -> Result<String, FileServiceRefusal> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };
    let mut path_buffer = vec![0u16; 1024];
    loop {
        // SAFETY: the handle is open and the buffer is writable storage.
        let written_count = unsafe {
            GetFinalPathNameByHandleW(
                opened_file.as_raw_handle(),
                path_buffer.as_mut_ptr(),
                path_buffer.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if written_count == 0 {
            return Err(FileServiceRefusal::IoError {
                error_detail: io::Error::last_os_error().to_string(),
            });
        }
        if (written_count as usize) < path_buffer.len() {
            path_buffer.truncate(written_count as usize);
            return String::from_utf16(&path_buffer).map_err(|_| FileServiceRefusal::IoError {
                error_detail: "the final path is malformed".to_string(),
            });
        }
        path_buffer.resize(written_count as usize + 2, 0);
    }
}

/// Map one Windows open failure to its refusal.
#[cfg(windows)]
fn map_windows_open_error(open_error: io::Error) -> FileServiceRefusal {
    match open_error.raw_os_error() {
        Some(2 | 3) => FileServiceRefusal::NotFound,
        Some(5) => FileServiceRefusal::PermissionDenied,
        Some(123) => FileServiceRefusal::InvalidName,
        _ => map_io_error_to_refusal(open_error),
    }
}

/// The bytes at `start_byte_index..start_byte_index + length`, or an
/// empty slice past the end. Windows only.
#[cfg(windows)]
fn table_bytes(bytes: &[u8], start_byte_index: usize, length: usize) -> &[u8] {
    match bytes.get(start_byte_index..start_byte_index + length) {
        Some(selected_bytes) => selected_bytes,
        None => &[],
    }
}

/// The volume serial number and the 16-byte file id of one entry.
#[cfg(windows)]
struct WindowsFileIdentity {
    volume_serial_number: u64,
    file_id_bytes: [u8; 16],
}

#[cfg(windows)]
impl WindowsFileIdentity {
    /// The file id as 32 lowercase hex characters, byte by byte.
    fn format_file_id_hex(&self) -> String {
        self.file_id_bytes
            .iter()
            .map(|identifier_byte| format!("{identifier_byte:02x}"))
            .collect()
    }
}

/// The 16 file id bytes of a 64-bit file id: its 8 little-endian bytes,
/// then 8 zero bytes. NTFS gives the same 16 bytes from `FileIdInfo`.
#[cfg(windows)]
fn widen_windows_file_id(file_id: u64) -> [u8; 16] {
    let mut file_id_bytes = [0u8; 16];
    file_id_bytes[..8].copy_from_slice(&file_id.to_le_bytes());
    file_id_bytes
}

/// Whether one failed `GetFileInformationByHandleEx` call names an
/// information class that the file system does not hold: error 1
/// (`ERROR_INVALID_FUNCTION`), 50 (`ERROR_NOT_SUPPORTED`) or 87
/// (`ERROR_INVALID_PARAMETER`). FAT32 and exFAT answer 87 for
/// `FileIdInfo` and `FileIdExtdDirectoryInfo`.
#[cfg(windows)]
fn is_information_class_unsupported(information_error: &io::Error) -> bool {
    matches!(information_error.raw_os_error(), Some(1 | 50 | 87))
}

/// Read the identity of the entry an open Windows file holds. It comes
/// from `FileIdInfo`. If the file system holds no `FileIdInfo`, it
/// comes from `GetFileInformationByHandle`: the 32-bit volume serial
/// number and the 64-bit file index through [`widen_windows_file_id`].
#[cfg(windows)]
fn read_windows_file_identity(opened_file: &File) -> io::Result<WindowsFileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO,
    };
    let mut id_info = FILE_ID_INFO::default();
    // SAFETY: the handle is open for as long as `opened_file` lives,
    // and `id_info` is writable storage of the size given.
    let is_id_read = unsafe {
        GetFileInformationByHandleEx(
            opened_file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id_info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if is_id_read != 0 {
        return Ok(WindowsFileIdentity {
            volume_serial_number: id_info.VolumeSerialNumber,
            file_id_bytes: id_info.FileId.Identifier,
        });
    }
    let id_error = io::Error::last_os_error();
    if !is_information_class_unsupported(&id_error) {
        return Err(id_error);
    }
    let mut by_handle_info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for as long as `opened_file` lives,
    // and `by_handle_info` is writable storage of the size given.
    let is_info_read =
        unsafe { GetFileInformationByHandle(opened_file.as_raw_handle(), &raw mut by_handle_info) };
    if is_info_read == 0 {
        return Err(io::Error::last_os_error());
    }
    let file_index =
        (u64::from(by_handle_info.nFileIndexHigh) << 32) | u64::from(by_handle_info.nFileIndexLow);
    Ok(WindowsFileIdentity {
        volume_serial_number: u64::from(by_handle_info.dwVolumeSerialNumber),
        file_id_bytes: widen_windows_file_id(file_index),
    })
}

/// The file basic information of the entry an open Windows file holds.
#[cfg(windows)]
fn get_file_basic_info(
    opened_file: &File,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::FILE_BASIC_INFO> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };
    let mut basic_info = FILE_BASIC_INFO::default();
    // SAFETY: the handle is open for as long as `opened_file` lives,
    // and `basic_info` is writable storage of the size given.
    let is_basic_read = unsafe {
        GetFileInformationByHandleEx(
            opened_file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut basic_info).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if is_basic_read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(basic_info)
}

/// One entry's stat: kind, length, mode, modified time, version and
/// identity key, from one look at the entry.
///
/// `unix_mode` is the mode that the file system holds. `account_unix_mode` is
/// that mode with the owner bits that say what the host account may do.
pub(crate) struct EntryStat {
    entry_kind: FileEntryKind,
    file_length_bytes: u64,
    unix_mode: u32,
    account_unix_mode: u32,
    /// The account that owns the entry.
    #[cfg(unix)]
    owner_user_id: libc::uid_t,
    /// The access rights of the host account, where the file system answers
    /// them.
    #[cfg(windows)]
    effective_access: Option<u32>,
    modified_time_unix_ns: i64,
    file_version: String,
    identity_key: String,
    volume_number: String,
    file_number: String,
    birth_time: Option<(i64, u32)>,
}

impl EntryStat {
    /// The attributes this stat carries in an answer.
    fn attributes(&self) -> FileServiceAttributes {
        FileServiceAttributes {
            entry_kind: self.entry_kind,
            file_length_bytes: answered_file_length(self.entry_kind, self.file_length_bytes),
            file_version: self.file_version.clone(),
            entry_identity_key: self.identity_key.clone(),
            unix_mode: answered_unix_mode(self.entry_kind, self.account_unix_mode),
            modified_time_unix_ns: self.modified_time_unix_ns,
        }
    }
}

/// Stat the resolved entry without following a link at its final name.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when the entry stands in no folder
/// entry under the stored name.
fn stat_entry(resolved: &ResolvedEntryPath) -> Result<EntryStat, FileServiceRefusal> {
    #[cfg(unix)]
    {
        stat_entry_unix(resolved)
    }
    #[cfg(windows)]
    {
        windows_entry_stat_of_file(&resolved.entry_handle)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = resolved;
        Err(FileServiceRefusal::IoError {
            error_detail: "no entry stat on this platform".to_string(),
        })
    }
}

/// Stat one resolved entry. Unix only.
#[cfg(unix)]
fn stat_entry_unix(resolved: &ResolvedEntryPath) -> Result<EntryStat, FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    let unix_entry_stat = match &resolved.entry_name {
        Some(entry_name) => stat_at(&resolved.parent_folder, entry_name)?,
        None => {
            stat_held_entry(resolved.parent_folder.as_raw_fd()).map_err(map_io_error_to_refusal)?
        }
    };
    Ok(entry_stat_from_unix_stat(&unix_entry_stat))
}

/// One entry stat from one Unix stat.
#[cfg(unix)]
fn entry_stat_from_unix_stat(unix_entry_stat: &UnixEntryStat) -> EntryStat {
    let entry_kind = match unix_entry_stat.mode & libc::S_IFMT {
        libc::S_IFREG => FileEntryKind::RegularFile,
        libc::S_IFDIR => FileEntryKind::Directory,
        libc::S_IFLNK => FileEntryKind::SymbolicLink,
        libc::S_IFSOCK => FileEntryKind::Socket,
        libc::S_IFIFO => FileEntryKind::Fifo,
        libc::S_IFBLK | libc::S_IFCHR => FileEntryKind::Device,
        _ => FileEntryKind::Other,
    };
    let file_length_bytes = unix_entry_stat.file_length_bytes;
    // `mode_t` is `u16` on macOS and `u32` on Linux.
    #[allow(clippy::useless_conversion)]
    let unix_mode = u32::from(unix_entry_stat.mode) & 0o7777;
    #[allow(clippy::useless_conversion)]
    let account_unix_mode =
        unix_mode & !u32::from(OWNER_ACCESS_BITS) | u32::from(unix_entry_stat.account_access_bits);
    let birth_time_text = format_birth_time(unix_entry_stat.birth_time);
    EntryStat {
        entry_kind,
        file_length_bytes,
        unix_mode,
        account_unix_mode,
        owner_user_id: unix_entry_stat.owner_user_id,
        modified_time_unix_ns: unix_time_to_nanoseconds(
            unix_entry_stat.modified_seconds,
            unix_entry_stat.modified_nanoseconds,
        ),
        file_version: format!(
            "unix:{}:{}:{birth_time_text}:{}:{}:{}:{}:{file_length_bytes}",
            unix_entry_stat.device_number,
            unix_entry_stat.file_number,
            unix_entry_stat.modified_seconds,
            unix_entry_stat.modified_nanoseconds,
            unix_entry_stat.changed_seconds,
            unix_entry_stat.changed_nanoseconds
        ),
        identity_key: format!(
            "{}:{}:{birth_time_text}",
            unix_entry_stat.device_number, unix_entry_stat.file_number
        ),
        volume_number: unix_entry_stat.device_number.to_string(),
        file_number: unix_entry_stat.file_number.to_string(),
        birth_time: unix_entry_stat.birth_time,
    }
}

/// One birth time from raw epoch seconds and nanoseconds. A raw
/// `(0, 0)` pair reads as no birth time.
#[cfg(any(unix, windows))]
fn birth_time_from_seconds_and_nanoseconds(
    birth_seconds: i64,
    birth_nanoseconds: u32,
) -> Option<(i64, u32)> {
    if birth_seconds == 0 && birth_nanoseconds == 0 {
        None
    } else {
        Some((birth_seconds, birth_nanoseconds))
    }
}

/// One birth time as `<seconds>.<nanoseconds>`, or `-` with none.
fn format_birth_time(birth_time: Option<(i64, u32)>) -> String {
    match birth_time {
        Some((birth_seconds, birth_nanoseconds)) => {
            format!("{birth_seconds}.{birth_nanoseconds}")
        }
        None => "-".to_string(),
    }
}

/// The birth time of one metadata read. `None` where the file system
/// reports no birth time.
#[cfg(unix)]
fn birth_time_of_metadata(metadata: &std::fs::Metadata) -> Option<(i64, u32)> {
    let created_time = metadata.created().ok()?;
    let (birth_seconds, birth_nanoseconds) =
        match created_time.duration_since(std::time::UNIX_EPOCH) {
            Ok(elapsed_duration) => (
                elapsed_duration.as_secs() as i64,
                elapsed_duration.subsec_nanos(),
            ),
            Err(before_epoch_error) => {
                let before_duration = before_epoch_error.duration();
                if before_duration.subsec_nanos() == 0 {
                    (-(before_duration.as_secs() as i64), 0)
                } else {
                    (
                        -(before_duration.as_secs() as i64) - 1,
                        1_000_000_000 - before_duration.subsec_nanos(),
                    )
                }
            }
        };
    birth_time_from_seconds_and_nanoseconds(birth_seconds, birth_nanoseconds)
}

/// One file version with its volume field removed. Two versions of
/// one entry compare equal here across a device number change.
pub(crate) fn file_version_without_volume(file_version: &str) -> String {
    let mut version_fields: Vec<&str> = file_version.split(':').collect();
    if version_fields.len() > 1 {
        version_fields.remove(1);
    }
    version_fields.join(":")
}

/// Whether `file_version` is a version of the entry that `identity_key` names.
/// A version holds the identity key of its entry after its first field:
/// `unix:16:25:7.0:9:0:9:0:4` is a version of the entry `16:25:7.0`.
pub(crate) fn is_version_of_entry(file_version: &str, identity_key: &str) -> bool {
    file_version
        .split_once(':')
        .and_then(|(_, version_fields)| version_fields.strip_prefix(identity_key))
        .is_some_and(|change_fields| change_fields.starts_with(':'))
}

/// Seconds and nanoseconds since the epoch as one nanosecond count, negative
/// before the epoch. A time outside `i64` gives the nearest count in it.
#[cfg(unix)]
fn unix_time_to_nanoseconds(seconds: i64, nanoseconds: i64) -> i64 {
    seconds
        .saturating_mul(1_000_000_000)
        .saturating_add(nanoseconds)
}

/// One entry stat from the open Windows file that holds the entry.
/// The volume serial and file id, the times, the length and the
/// attributes all come from this one handle.
#[cfg(windows)]
fn windows_entry_stat_of_file(opened_file: &File) -> Result<EntryStat, FileServiceRefusal> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut by_handle_info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for as long as `opened_file` lives,
    // and `by_handle_info` is writable storage of the size given.
    let is_info_read =
        unsafe { GetFileInformationByHandle(opened_file.as_raw_handle(), &raw mut by_handle_info) };
    if is_info_read == 0 {
        return Err(map_io_error_to_refusal(io::Error::last_os_error()));
    }
    let file_identity = read_windows_file_identity(opened_file).map_err(map_io_error_to_refusal)?;
    let basic_info = get_file_basic_info(opened_file).map_err(map_io_error_to_refusal)?;
    let file_attributes = by_handle_info.dwFileAttributes;
    let entry_kind = if file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        FileEntryKind::SymbolicLink
    } else if file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        FileEntryKind::Directory
    } else if file_attributes & FILE_ATTRIBUTE_DEVICE != 0 {
        FileEntryKind::Device
    } else {
        FileEntryKind::RegularFile
    };
    let file_length_bytes =
        ((u64::from(by_handle_info.nFileSizeHigh)) << 32) | u64::from(by_handle_info.nFileSizeLow);
    let file_id_hex = file_identity.format_file_id_hex();
    let modified_time_unix_ns = file_time_ticks_to_unix_ns(basic_info.LastWriteTime);
    let birth_time = file_time_ticks_to_birth_time(basic_info.CreationTime);
    let birth_time_text = format_birth_time(birth_time);
    let unix_mode = compute_windows_unix_mode(entry_kind, file_attributes);
    let effective_access = read_effective_access_of_file(opened_file);
    Ok(EntryStat {
        entry_kind,
        file_length_bytes,
        unix_mode,
        account_unix_mode: compute_windows_account_mode(
            entry_kind,
            unix_mode,
            effective_access,
            is_volume_read_only(opened_file),
        ),
        effective_access,
        modified_time_unix_ns,
        file_version: format!(
            "windows:{}:{file_id_hex}:{birth_time_text}:{}:{}:{file_length_bytes}",
            file_identity.volume_serial_number, basic_info.LastWriteTime, basic_info.ChangeTime
        ),
        identity_key: format!(
            "{}:{file_id_hex}:{birth_time_text}",
            file_identity.volume_serial_number
        ),
        volume_number: file_identity.volume_serial_number.to_string(),
        file_number: file_id_hex,
        birth_time,
    })
}

/// The kind of one entry, from its own metadata. A link names itself.
#[cfg(unix)]
fn entry_kind_of(metadata: &std::fs::Metadata) -> FileEntryKind {
    use std::os::unix::fs::FileTypeExt;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        FileEntryKind::SymbolicLink
    } else if file_type.is_dir() {
        FileEntryKind::Directory
    } else if file_type.is_file() {
        FileEntryKind::RegularFile
    } else if file_type.is_socket() {
        FileEntryKind::Socket
    } else if file_type.is_fifo() {
        FileEntryKind::Fifo
    } else if file_type.is_block_device() || file_type.is_char_device() {
        FileEntryKind::Device
    } else {
        FileEntryKind::Other
    }
}

/// The length an answer carries for one kind.
fn answered_file_length(entry_kind: FileEntryKind, metadata_length: u64) -> u64 {
    match entry_kind {
        FileEntryKind::RegularFile | FileEntryKind::Directory | FileEntryKind::SymbolicLink => {
            metadata_length
        }
        FileEntryKind::Socket
        | FileEntryKind::Fifo
        | FileEntryKind::Device
        | FileEntryKind::Other => 0,
    }
}

/// The mode an answer carries for one kind and the mode of the host
/// account. A socket, a FIFO and a device carry no read or write bit.
fn answered_unix_mode(entry_kind: FileEntryKind, account_unix_mode: u32) -> u32 {
    if matches!(
        entry_kind,
        FileEntryKind::Socket | FileEntryKind::Fifo | FileEntryKind::Device
    ) {
        account_unix_mode & !0o666
    } else {
        account_unix_mode
    }
}

/// The version string of one opened entry's metadata. Unix only.
#[cfg(unix)]
fn format_file_version_of_metadata(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let birth_time_text = format_birth_time(birth_time_of_metadata(metadata));
    format!(
        "unix:{}:{}:{birth_time_text}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
        metadata.len()
    )
}

/// The identity key of one entry, from its metadata. Unix only.
#[cfg(unix)]
fn identity_key_of_metadata(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let birth_time_text = format_birth_time(birth_time_of_metadata(metadata));
    format!("{}:{}:{birth_time_text}", metadata.dev(), metadata.ino())
}

/// The stored name of the entry at `path_names`, and its attributes.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands at the path
/// under the exact stored names.
fn read_entry_attributes(
    path_names: &[String],
) -> Result<(String, FileServiceAttributes), FileServiceRefusal> {
    let resolved = resolve_entry_path(path_names)?;
    let entry_stat = stat_entry(&resolved)?;
    let entry_name = match resolved.stored_path_names.last() {
        Some(stored_name) => stored_name.clone(),
        None => String::new(),
    };
    Ok((entry_name, entry_stat.attributes()))
}

/// The attributes of one open folder.
///
/// # Errors
/// The mapped refusal of the read failure.
fn read_open_folder_attributes(
    folder_file: &File,
) -> Result<FileServiceAttributes, FileServiceRefusal> {
    Ok(stat_held_file(folder_file)?.attributes())
}

/// Stat the entry that `held_file` holds.
///
/// # Errors
/// The mapped refusal of the read failure.
fn stat_held_file(held_file: &File) -> Result<EntryStat, FileServiceRefusal> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let unix_entry_stat =
            stat_held_entry(held_file.as_raw_fd()).map_err(map_io_error_to_refusal)?;
        Ok(entry_stat_from_unix_stat(&unix_entry_stat))
    }
    #[cfg(windows)]
    {
        windows_entry_stat_of_file(held_file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = held_file;
        Err(FileServiceRefusal::IoError {
            error_detail: "no entry stat on this platform".to_string(),
        })
    }
}

/// Watch the folder `path_names`, which this connection made with
/// `created_attributes`, and answer it. A folder that cannot be watched, that
/// already holds a name, or that another folder replaced gives
/// `created_attributes` and no watch.
fn watch_created_folder(
    server: &FileServiceCallServer,
    path_names: &[String],
    created_attributes: FileServiceAttributes,
) -> FolderWatchState {
    let unwatched_folder = |folder_attributes| FolderWatchState {
        folder_attributes,
        change_watch_number: None,
    };
    let Ok((folder_path_names, folder_file)) = open_listed_folder(path_names) else {
        return unwatched_folder(created_attributes);
    };
    let watch_registry = &server.watch_registry;
    let change_watch_number = watch_registry
        .add_folder_watches(
            server,
            &[(folder_path_names.clone(), &folder_file)],
            watch_registry.take_listing_start_sequence(),
        )
        .first()
        .copied()
        .flatten();
    let watched_attributes = read_open_folder_attributes(&folder_file)
        .ok()
        .filter(|attributes| {
            attributes.entry_identity_key == created_attributes.entry_identity_key
        });
    let is_empty = read_folder_entries(folder_file)
        .is_ok_and(|mut entry_iterator| entry_iterator.next().is_none());
    match watched_attributes {
        Some(folder_attributes) if is_empty => FolderWatchState {
            folder_attributes,
            change_watch_number,
        },
        _ => {
            watch_registry.end_folder_watch(server, &folder_path_names, change_watch_number);
            unwatched_folder(created_attributes)
        }
    }
}

/// Answer one `ReadAttributes` call. The call watches the entry's folder for
/// the connection, reads the folder's own attributes, then reads the entry. A
/// root is its own folder.
///
/// # Errors
/// The errors of [`resolve_entry_path`]. A missing entry in a folder that
/// stands answers `EntryAbsent` instead of an error.
fn answer_read_attributes_call(
    server: &FileServiceCallServer,
    path_names: &[String],
) -> Result<FileServiceAnswer, FileServiceRefusal> {
    let (folder_path_names, folder_file) = open_parent_folder(path_names)?;
    let watch_registry = &server.watch_registry;
    let change_watch_number = watch_registry
        .add_folder_watches(
            server,
            &[(folder_path_names, &folder_file)],
            watch_registry.take_listing_start_sequence(),
        )
        .first()
        .copied()
        .flatten();
    let parent_folder = FolderWatchState {
        folder_attributes: read_open_folder_attributes(&folder_file)?,
        change_watch_number,
    };
    match read_entry_attributes(path_names) {
        Ok((entry_name, attributes)) => Ok(FileServiceAnswer::Attributes {
            entry_name,
            attributes,
            parent_folder: Some(Box::new(parent_folder)),
        }),
        Err(FileServiceRefusal::NotFound) => Ok(FileServiceAnswer::EntryAbsent { parent_folder }),
        Err(refusal) => Err(refusal),
    }
}

/// One outcome of reading one folder entry.
#[derive(Debug)]
enum FolderEntryOutcome {
    /// One entry, with its attributes.
    Entry(FileServiceEntry),
    /// One name the wire cannot carry, or whose attributes cannot be
    /// read, in lossy UTF-8. The entry itself is skipped.
    Unrepresentable(String),
}

/// Iterates one held folder's entries. Each entry is looked at once,
/// by name inside the held folder.
enum FolderEntryIterator {
    #[cfg(target_os = "macos")]
    Macos(BulkFolderEntries),
    #[cfg(all(unix, not(target_os = "macos")))]
    Unix(UnixFolderEntries),
    #[cfg(windows)]
    Windows(WindowsFolderEntries),
    #[cfg(not(any(unix, windows)))]
    Unsupported,
}

impl Iterator for FolderEntryIterator {
    type Item = Result<FolderEntryOutcome, FileServiceRefusal>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            #[cfg(target_os = "macos")]
            FolderEntryIterator::Macos(bulk_entries) => next_bulk_entry(bulk_entries),
            #[cfg(all(unix, not(target_os = "macos")))]
            FolderEntryIterator::Unix(unix_entries) => unix_entries.next_entry(),
            #[cfg(windows)]
            FolderEntryIterator::Windows(windows_entries) => windows_entries.next_entry(),
            #[cfg(not(any(unix, windows)))]
            FolderEntryIterator::Unsupported => None,
        }
    }
}

/// The outcome of one entry of a Unix folder: its attributes, or
/// `Unrepresentable` for a stat that failed and for a name that is not
/// valid UTF-8. `None` for an entry that is gone.
#[cfg(unix)]
fn build_folder_entry_outcome(
    entry_name_bytes: Vec<u8>,
    unix_entry_stat: io::Result<UnixEntryStat>,
) -> Option<FolderEntryOutcome> {
    let lossy_entry_name = |name_bytes: &[u8]| String::from_utf8_lossy(name_bytes).into_owned();
    let unix_entry_stat = match unix_entry_stat {
        Ok(unix_entry_stat) => unix_entry_stat,
        Err(stat_error) if stat_error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => {
            return Some(FolderEntryOutcome::Unrepresentable(lossy_entry_name(
                &entry_name_bytes,
            )))
        }
    };
    Some(match String::from_utf8(entry_name_bytes) {
        Ok(entry_name) => FolderEntryOutcome::Entry(FileServiceEntry {
            entry_name,
            attributes: entry_stat_from_unix_stat(&unix_entry_stat).attributes(),
        }),
        Err(utf8_error) => {
            FolderEntryOutcome::Unrepresentable(lossy_entry_name(utf8_error.as_bytes()))
        }
    })
}

/// The next entry of one macOS folder, or `None` at its end. An entry that is
/// gone is skipped.
#[cfg(target_os = "macos")]
fn next_bulk_entry(
    bulk_entries: &mut BulkFolderEntries,
) -> Option<Result<FolderEntryOutcome, FileServiceRefusal>> {
    loop {
        match bulk_entries.read_next_entry() {
            Ok(Some((entry_name_bytes, unix_entry_stat))) => {
                if let Some(entry_outcome) =
                    build_folder_entry_outcome(entry_name_bytes, unix_entry_stat)
                {
                    return Some(Ok(entry_outcome));
                }
            }
            Ok(None) => return None,
            Err(read_error) => return Some(Err(map_io_error_to_refusal(read_error))),
        }
    }
}

/// One Unix folder's entries, read from a held folder handle through
/// `fdopendir`. The `.` and `..` entries the stream yields are
/// skipped. Each entry is statted by name inside the held folder.
#[cfg(all(unix, not(target_os = "macos")))]
struct UnixFolderEntries {
    dir_stream: *mut libc::DIR,
    folder_access: FolderAccess,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl UnixFolderEntries {
    /// Take ownership of the folder and open its directory stream.
    ///
    /// # Errors
    /// The mapped refusal of the stream open failure.
    fn open(folder_file: File) -> Result<UnixFolderEntries, FileServiceRefusal> {
        use std::os::fd::IntoRawFd;
        let folder_descriptor = folder_file.into_raw_fd();
        let folder_access = read_folder_access(folder_descriptor);
        // SAFETY: `folder_descriptor` is a new owned descriptor on a
        // folder. The stream takes its ownership.
        let dir_stream = unsafe { libc::fdopendir(folder_descriptor) };
        if dir_stream.is_null() {
            let open_error = io::Error::last_os_error();
            // SAFETY: the descriptor is still ours to close.
            unsafe {
                libc::close(folder_descriptor);
            }
            return Err(map_io_error_to_refusal(open_error));
        }
        Ok(UnixFolderEntries {
            dir_stream,
            folder_access,
        })
    }

    /// The next entry, or `None` at the end of the folder. An entry
    /// that vanishes before its stat is skipped.
    fn next_entry(&mut self) -> Option<Result<FolderEntryOutcome, FileServiceRefusal>> {
        loop {
            clear_readdir_errno();
            // SAFETY: `dir_stream` is an open stream this iterator owns.
            let dir_entry_pointer = unsafe { libc::readdir(self.dir_stream) };
            if dir_entry_pointer.is_null() {
                let read_error = io::Error::last_os_error();
                if read_error.raw_os_error() == Some(0) {
                    return None;
                }
                return Some(Err(map_io_error_to_refusal(read_error)));
            }
            // SAFETY: `dir_entry_pointer` points at the entry the call
            // above handed back. Its name bytes end at a NUL.
            let entry_name_bytes =
                unsafe { std::ffi::CStr::from_ptr((*dir_entry_pointer).d_name.as_ptr()) }
                    .to_bytes()
                    .to_vec();
            if entry_name_bytes == b"." || entry_name_bytes == b".." {
                continue;
            }
            // SAFETY: `dir_stream` is the stream of the held folder.
            let folder_descriptor = unsafe { libc::dirfd(self.dir_stream) };
            // SAFETY: `folder_descriptor` is the held folder. The name
            // bytes end at the NUL inside the entry the stream holds.
            let entry_name_pointer = unsafe { (*dir_entry_pointer).d_name.as_ptr() };
            let unix_entry_stat =
                stat_folder_entry(folder_descriptor, entry_name_pointer, &self.folder_access);
            if let Some(entry_outcome) =
                build_folder_entry_outcome(entry_name_bytes, unix_entry_stat)
            {
                return Some(Ok(entry_outcome));
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for UnixFolderEntries {
    fn drop(&mut self) {
        // SAFETY: `dir_stream` is the stream this iterator opened and
        // nothing else closes it.
        unsafe {
            libc::closedir(self.dir_stream);
        }
    }
}

/// Zero the thread's error number before one `readdir` call. Linux only.
#[cfg(all(unix, not(target_os = "macos")))]
fn clear_readdir_errno() {
    // SAFETY: `__errno_location` names the thread's error storage.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

/// The directory information class a Windows folder enumeration reads.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsDirectoryInfoClass {
    /// `FileIdExtdDirectoryInfo`, with 16-byte file ids.
    IdExtd,
    /// `FileIdBothDirectoryInfo`, with 64-bit file ids, for a file
    /// system that holds no `FileIdExtdDirectoryInfo`, such as FAT32 and
    /// exFAT.
    IdBoth,
}

/// The Windows folder entry iterator. Entries come from
/// `GetFileInformationByHandleEx` on the folder handle, one buffer at a
/// time: `FileIdExtdDirectoryInfo`, or `FileIdBothDirectoryInfo` when
/// the first read finds that class unsupported.
#[cfg(windows)]
struct WindowsFolderEntries {
    folder_file: File,
    volume_serial_number: u64,
    is_volume_read_only: bool,
    directory_info_class: WindowsDirectoryInfoClass,
    directory_info_bytes: Vec<u8>,
    next_entry_byte_index: usize,
    is_finished: bool,
}

#[cfg(windows)]
impl WindowsFolderEntries {
    /// Open the enumeration on `folder_file`, a held folder handle.
    ///
    /// # Errors
    /// The mapped refusal of the volume serial read failure.
    fn open(folder_file: File) -> Result<WindowsFolderEntries, FileServiceRefusal> {
        let volume_serial_number = read_windows_file_identity(&folder_file)
            .map_err(map_io_error_to_refusal)?
            .volume_serial_number;
        let is_volume_read_only = is_volume_read_only(&folder_file);
        Ok(WindowsFolderEntries {
            folder_file,
            volume_serial_number,
            is_volume_read_only,
            directory_info_class: WindowsDirectoryInfoClass::IdExtd,
            directory_info_bytes: Vec::new(),
            next_entry_byte_index: 0,
            is_finished: false,
        })
    }

    /// The next entry, or `None` at the end of the folder. The `.` and
    /// `..` entries this enumeration yields for a non-root folder
    /// never stand in the answer: they are skipped here.
    fn next_entry(&mut self) -> Option<Result<FolderEntryOutcome, FileServiceRefusal>> {
        loop {
            if self.next_entry_byte_index < self.directory_info_bytes.len() {
                match self.parse_entry_at_offset() {
                    Ok(FolderEntryOutcome::Entry(folder_entry))
                        if folder_entry.entry_name == "." || folder_entry.entry_name == ".." =>
                    {
                        continue;
                    }
                    other_outcome => return Some(other_outcome),
                }
            }
            if self.is_finished {
                return None;
            }
            match self.refill_buffer() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(refill_refusal) => return Some(Err(refill_refusal)),
            }
        }
    }

    /// Read the next batch of entries into the buffer. `true` when a
    /// batch stands. `false` at the end of the folder.
    fn refill_buffer(&mut self) -> Result<bool, FileServiceRefusal> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileIdBothDirectoryInfo, FileIdExtdDirectoryInfo, GetFileInformationByHandleEx,
        };
        let is_first_read = self.directory_info_bytes.is_empty();
        if is_first_read {
            self.directory_info_bytes.resize(64 * 1024, 0);
        }
        loop {
            let information_class = match self.directory_info_class {
                WindowsDirectoryInfoClass::IdExtd => FileIdExtdDirectoryInfo,
                WindowsDirectoryInfoClass::IdBoth => FileIdBothDirectoryInfo,
            };
            // SAFETY: the folder handle is open for as long as
            // `folder_file` lives. The buffer is writable storage of
            // the size given.
            let read_result = unsafe {
                GetFileInformationByHandleEx(
                    self.folder_file.as_raw_handle(),
                    information_class,
                    self.directory_info_bytes.as_mut_ptr().cast(),
                    self.directory_info_bytes.len() as u32,
                )
            };
            if read_result != 0 {
                self.next_entry_byte_index = 0;
                return Ok(true);
            }
            let read_error = io::Error::last_os_error();
            use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES};
            match read_error.raw_os_error() {
                Some(error_code)
                    if error_code == ERROR_NO_MORE_FILES as i32
                        || error_code == ERROR_FILE_NOT_FOUND as i32 =>
                {
                    self.is_finished = true;
                    return Ok(false);
                }
                Some(234) if self.directory_info_bytes.len() < 1024 * 1024 => {
                    self.directory_info_bytes
                        .resize(self.directory_info_bytes.len() * 2, 0);
                }
                _ if is_first_read
                    && self.directory_info_class == WindowsDirectoryInfoClass::IdExtd
                    && is_information_class_unsupported(&read_error) =>
                {
                    self.directory_info_class = WindowsDirectoryInfoClass::IdBoth;
                }
                _ => return Err(map_io_error_to_refusal(read_error)),
            }
        }
    }

    /// Parse the entry at the current offset and advance past it.
    fn parse_entry_at_offset(&mut self) -> Result<FolderEntryOutcome, FileServiceRefusal> {
        use std::mem::offset_of;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ID_BOTH_DIR_INFO, FILE_ID_EXTD_DIR_INFO,
        };
        const NEXT_ENTRY_OFFSET_BYTE_INDEX: usize =
            offset_of!(FILE_ID_EXTD_DIR_INFO, NextEntryOffset);
        const CREATION_TIME_EXTD_BYTE_INDEX: usize =
            offset_of!(FILE_ID_EXTD_DIR_INFO, CreationTime);
        const CREATION_TIME_BOTH_BYTE_INDEX: usize =
            offset_of!(FILE_ID_BOTH_DIR_INFO, CreationTime);
        const LAST_WRITE_TIME_BYTE_INDEX: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, LastWriteTime);
        const CHANGE_TIME_BYTE_INDEX: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, ChangeTime);
        const END_OF_FILE_BYTE_INDEX: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, EndOfFile);
        const FILE_ATTRIBUTES_BYTE_INDEX: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, FileAttributes);
        const FILE_NAME_LENGTH_BYTE_INDEX: usize =
            offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength);
        let (file_id_byte_index, file_name_byte_index, creation_time_byte_index) =
            match self.directory_info_class {
                WindowsDirectoryInfoClass::IdExtd => (
                    offset_of!(FILE_ID_EXTD_DIR_INFO, FileId),
                    offset_of!(FILE_ID_EXTD_DIR_INFO, FileName),
                    CREATION_TIME_EXTD_BYTE_INDEX,
                ),
                WindowsDirectoryInfoClass::IdBoth => (
                    offset_of!(FILE_ID_BOTH_DIR_INFO, FileId),
                    offset_of!(FILE_ID_BOTH_DIR_INFO, FileName),
                    CREATION_TIME_BOTH_BYTE_INDEX,
                ),
            };
        let entry_bytes = &self.directory_info_bytes[self.next_entry_byte_index..];
        let read_u32 = |byte_index: usize| -> u32 {
            u32::from_ne_bytes(
                table_bytes(entry_bytes, byte_index, 4)
                    .try_into()
                    .unwrap_or([0; 4]),
            )
        };
        let read_i64 = |byte_index: usize| -> i64 {
            i64::from_ne_bytes(
                table_bytes(entry_bytes, byte_index, 8)
                    .try_into()
                    .unwrap_or([0; 8]),
            )
        };
        let next_entry_offset = read_u32(NEXT_ENTRY_OFFSET_BYTE_INDEX) as usize;
        let file_attributes = read_u32(FILE_ATTRIBUTES_BYTE_INDEX);
        let file_name_length = read_u32(FILE_NAME_LENGTH_BYTE_INDEX) as usize;
        let file_length_bytes = read_i64(END_OF_FILE_BYTE_INDEX).max(0) as u64;
        let creation_time = read_i64(creation_time_byte_index);
        let last_write_time = read_i64(LAST_WRITE_TIME_BYTE_INDEX);
        let change_time = read_i64(CHANGE_TIME_BYTE_INDEX);
        let file_identity = WindowsFileIdentity {
            volume_serial_number: self.volume_serial_number,
            file_id_bytes: match self.directory_info_class {
                WindowsDirectoryInfoClass::IdExtd => {
                    table_bytes(entry_bytes, file_id_byte_index, 16)
                        .try_into()
                        .unwrap_or([0; 16])
                }
                WindowsDirectoryInfoClass::IdBoth => widen_windows_file_id(u64::from_ne_bytes(
                    table_bytes(entry_bytes, file_id_byte_index, 8)
                        .try_into()
                        .unwrap_or([0; 8]),
                )),
            },
        };
        let file_id_hex = file_identity.format_file_id_hex();
        let name_wide_characters: Vec<u16> =
            table_bytes(entry_bytes, file_name_byte_index, file_name_length)
                .chunks_exact(2)
                .map(|character_bytes| u16::from_ne_bytes([character_bytes[0], character_bytes[1]]))
                .collect();
        if next_entry_offset == 0 {
            self.next_entry_byte_index = self.directory_info_bytes.len();
        } else {
            self.next_entry_byte_index += next_entry_offset;
        }
        let entry_name = match String::from_utf16(&name_wide_characters) {
            Ok(entry_name) => entry_name,
            Err(_) => {
                return Ok(FolderEntryOutcome::Unrepresentable(
                    String::from_utf16_lossy(&name_wide_characters),
                ));
            }
        };
        let entry_kind = if file_attributes & 0x400 != 0 {
            FileEntryKind::SymbolicLink
        } else if file_attributes & 0x10 != 0 {
            FileEntryKind::Directory
        } else {
            FileEntryKind::RegularFile
        };
        let birth_time_text = format_birth_time(file_time_ticks_to_birth_time(creation_time));
        let file_version = format!(
            "windows:{}:{file_id_hex}:{birth_time_text}:{last_write_time}:{change_time}:{file_length_bytes}",
            file_identity.volume_serial_number
        );
        let account_unix_mode = compute_windows_account_mode(
            entry_kind,
            compute_windows_unix_mode(entry_kind, file_attributes),
            read_effective_access_by_name(&self.folder_file, &entry_name),
            self.is_volume_read_only,
        );
        Ok(FolderEntryOutcome::Entry(FileServiceEntry {
            entry_name,
            attributes: FileServiceAttributes {
                entry_kind,
                file_length_bytes: answered_file_length(entry_kind, file_length_bytes),
                file_version,
                entry_identity_key: format!(
                    "{}:{file_id_hex}:{birth_time_text}",
                    file_identity.volume_serial_number
                ),
                unix_mode: answered_unix_mode(entry_kind, account_unix_mode),
                modified_time_unix_ns: file_time_ticks_to_unix_ns(last_write_time),
            },
        }))
    }
}

/// One FILETIME tick count as Unix epoch seconds and nanoseconds.
/// A zero tick count answers `None`. Windows only.
#[cfg(windows)]
fn file_time_ticks_to_birth_time(file_time_ticks: i64) -> Option<(i64, u32)> {
    if file_time_ticks == 0 {
        return None;
    }
    const UNIX_EPOCH_IN_FILE_TIME_TICKS: i64 = 116_444_736_000_000_000;
    let unix_time_ticks = file_time_ticks - UNIX_EPOCH_IN_FILE_TIME_TICKS;
    birth_time_from_seconds_and_nanoseconds(
        unix_time_ticks.div_euclid(10_000_000),
        unix_time_ticks.rem_euclid(10_000_000) as u32 * 100,
    )
}

/// One FILETIME tick count (100-nanosecond intervals since 1601) as
/// nanoseconds since the Unix epoch, negative before it. A time outside `i64`
/// gives the nearest count in it. Windows only.
#[cfg(windows)]
fn file_time_ticks_to_unix_ns(file_time_ticks: i64) -> i64 {
    const UNIX_EPOCH_IN_FILE_TIME_TICKS: i64 = 116_444_736_000_000_000;
    file_time_ticks
        .saturating_sub(UNIX_EPOCH_IN_FILE_TIME_TICKS)
        .saturating_mul(100)
}

/// How one folder listing call ended on the serving side.
enum ListServeOutcome {
    /// The records stand written, ending with `ListingEnd`.
    Answered,
    /// The call was refused before its first record.
    Refused(FileServiceRefusal),
    /// Records stand written and the stream ends here.
    StreamEnded,
}

/// Serve one folder listing call. The requested folder streams as it is
/// read, complete whatever its size. The subfolders join the answer when
/// `should_include_subfolders` is `true` or the folder's parent was listed inside the
/// subtree window. Each subfolder joins only when its whole listing fits in
/// what is left of the subtree cap. The root never carries a subtree.
///
/// # Behaviour by state
/// - The path names no folder: `NotFolder`, before any record.
/// - The folder holds more than `maximum_entry_count` entries:
///   `TooManyEntries`, before any watch and any record.
/// - A subfolder cannot be opened or fits not: it is absent from the
///   answer. Its own first listing answers for it.
fn serve_list_folder_call(
    server: &FileServiceCallServer,
    path_names: &[String],
    maximum_entry_count: Option<u64>,
    should_include_subfolders: bool,
    stream_socket: &mut StreamSocket,
) -> ListServeOutcome {
    let (folder_path_names, folder_file) = match open_listed_folder(path_names) {
        Ok(listed_folder) => listed_folder,
        Err(refusal) => return ListServeOutcome::Refused(refusal),
    };
    if maximum_entry_count.is_some_and(|entry_count| {
        has_more_entries(&watch::build_watch_path(&folder_path_names), entry_count)
    }) {
        return ListServeOutcome::Refused(FileServiceRefusal::TooManyEntries);
    }
    server.prune_listings();
    let should_include_subtree = !is_root_path_names(&folder_path_names)
        && (should_include_subfolders
            || server.is_recently_listed(&parent_path_names(&folder_path_names)));
    let watch_registry = &server.watch_registry;
    let listing_start_sequence = watch_registry.take_listing_start_sequence();
    let requested_watch_number = watch_registry
        .add_folder_watches(
            server,
            &[(folder_path_names.clone(), &folder_file)],
            listing_start_sequence,
        )
        .first()
        .copied()
        .flatten();
    let opened_listing = read_open_folder_attributes(&folder_file)
        .and_then(|folder_attributes| Ok((folder_attributes, read_folder_entries(folder_file)?)));
    let (folder_attributes, entry_iterator) = match opened_listing {
        Ok(opened_listing) => opened_listing,
        Err(refusal) => {
            watch_registry.end_folder_watch(server, &folder_path_names, requested_watch_number);
            return ListServeOutcome::Refused(refusal);
        }
    };
    let requested_folder = FolderWatchState {
        folder_attributes,
        change_watch_number: requested_watch_number,
    };
    let mut folders_to_list = VecDeque::new();
    let mut remaining_entry_count = MAX_SUBFOLDER_ENTRY_COUNT;
    if stream_folder_entries(
        server,
        stream_socket,
        &folder_path_names,
        entry_iterator,
        should_include_subtree.then_some(&mut folders_to_list),
        &mut remaining_entry_count,
    )
    .is_err()
        || write_folder_listed(server, stream_socket, &folder_path_names, requested_folder).is_err()
    {
        return ListServeOutcome::StreamEnded;
    }
    server.record_listings(std::slice::from_ref(&folder_path_names));
    let mut folders_seen = HashSet::new();
    while remaining_entry_count > 0 && !folders_to_list.is_empty() {
        let mut opened_folders: Vec<(Vec<String>, File)> = Vec::new();
        while opened_folders.len() < watch::MAX_WATCH_INSTALL_BATCH_FOLDER_COUNT {
            let Some(subfolder_names) = folders_to_list.pop_front() else {
                break;
            };
            if !folders_seen.insert(subfolder_names.clone()) {
                continue;
            }
            if let Ok(opened_folder) = open_listed_folder(&subfolder_names) {
                opened_folders.push(opened_folder);
            }
        }
        let batch_watch_numbers = {
            let batch_folders: Vec<(Vec<String>, &File)> = opened_folders
                .iter()
                .map(|(stored_names, subfolder_file)| (stored_names.clone(), subfolder_file))
                .collect();
            watch_registry.add_folder_watches(server, &batch_folders, listing_start_sequence)
        };
        for ((stored_names, subfolder_file), subfolder_watch_number) in
            opened_folders.into_iter().zip(batch_watch_numbers)
        {
            let collected_folder =
                read_open_folder_attributes(&subfolder_file).and_then(|folder_attributes| {
                    let entries = read_folder_entries(subfolder_file)?
                        .take(remaining_entry_count + 1)
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok((folder_attributes, entries))
                });
            let (folder_attributes, entries) = match collected_folder {
                Ok(collected_folder) if collected_folder.1.len() <= remaining_entry_count => {
                    collected_folder
                }
                _ => {
                    watch_registry.end_folder_watch(server, &stored_names, subfolder_watch_number);
                    continue;
                }
            };
            remaining_entry_count -= entries.len();
            for entry_outcome in &entries {
                if let FolderEntryOutcome::Entry(folder_entry) = entry_outcome {
                    if folder_entry.attributes.entry_kind == FileEntryKind::Directory {
                        let mut child_names = stored_names.clone();
                        child_names.push(folder_entry.entry_name.clone());
                        folders_to_list.push_back(child_names);
                    }
                }
            }
            let mut unbudgeted_entry_count = usize::MAX;
            if stream_folder_entries(
                server,
                stream_socket,
                &stored_names,
                entries.into_iter().map(Ok),
                None,
                &mut unbudgeted_entry_count,
            )
            .is_err()
                || write_folder_listed(
                    server,
                    stream_socket,
                    &stored_names,
                    FolderWatchState {
                        folder_attributes,
                        change_watch_number: subfolder_watch_number,
                    },
                )
                .is_err()
            {
                return ListServeOutcome::StreamEnded;
            }
            server.record_listings(std::slice::from_ref(&stored_names));
        }
    }
    match write_answer(server, stream_socket, FileServiceAnswer::ListingEnd) {
        Ok(()) => ListServeOutcome::Answered,
        Err(_) => ListServeOutcome::StreamEnded,
    }
}

/// Write the `FolderListed` record that closes one folder listing.
fn write_folder_listed(
    server: &FileServiceCallServer,
    stream_socket: &mut StreamSocket,
    folder_path_names: &[String],
    folder: FolderWatchState,
) -> Result<(), FileServiceRefusal> {
    write_answer(
        server,
        stream_socket,
        FileServiceAnswer::FolderListed {
            folder_path_names: folder_path_names.to_vec(),
            folder,
        },
    )
}

/// Whether the folder at `folder_path` holds more than `entry_count` names.
/// Reads at most `entry_count` + 1 names and no attributes. A folder that
/// cannot be read answers `false`.
fn has_more_entries(folder_path: &Path, entry_count: u64) -> bool {
    let entry_count = usize::try_from(entry_count).unwrap_or(usize::MAX);
    std::fs::read_dir(folder_path)
        .is_ok_and(|mut folder_entries| folder_entries.nth(entry_count).is_some())
}

/// Open one folder for listing through its stored names, following no
/// link. Answers its stored names and its handle. A non-directory
/// answers `NotFolder`.
fn open_listed_folder(path_names: &[String]) -> Result<(Vec<String>, File), FileServiceRefusal> {
    #[cfg(windows)]
    if path_names.len() == 1 {
        let drive_letter =
            validate_path_names(path_names, true)?.ok_or(FileServiceRefusal::InvalidName)?;
        let root =
            open_drive_root_folder(drive_letter, FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)?;
        return Ok((vec![drive_letter.to_string()], root));
    }
    let resolved = resolve_entry_path(path_names)?;
    if stat_entry(&resolved)?.entry_kind != FileEntryKind::Directory {
        return Err(FileServiceRefusal::NotFolder);
    }
    let folder_file = match &resolved.entry_name {
        Some(entry_name) => open_child_folder(&resolved.parent_folder, entry_name)?,
        None => resolved.parent_folder,
    };
    Ok((resolved.stored_path_names, folder_file))
}

/// Start reading the entries of one open folder.
fn read_folder_entries(folder_file: File) -> Result<FolderEntryIterator, FileServiceRefusal> {
    #[cfg(target_os = "macos")]
    {
        Ok(FolderEntryIterator::Macos(BulkFolderEntries::new(
            folder_file,
        )))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Ok(FolderEntryIterator::Unix(UnixFolderEntries::open(
            folder_file,
        )?))
    }
    #[cfg(windows)]
    {
        Ok(FolderEntryIterator::Windows(WindowsFolderEntries::open(
            folder_file,
        )?))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = folder_file;
        Ok(FolderEntryIterator::Unsupported)
    }
}

/// Write at most 1024 names per record. A name that breaks a rule of
/// [`validate_one_path_name`] goes with the unrepresentable names. The caller
/// ends the listing with `FolderListed`. Each name uses one place in the subtree budget.
/// The requested folder continues after the budget reaches zero.
/// An iterator or write error ends the stream.
fn stream_folder_entries(
    server: &FileServiceCallServer,
    stream_socket: &mut StreamSocket,
    folder_path_names: &[String],
    entry_iterator: impl Iterator<Item = Result<FolderEntryOutcome, FileServiceRefusal>>,
    mut folders_to_list: Option<&mut VecDeque<Vec<String>>>,
    remaining_entry_count: &mut usize,
) -> Result<(), FileServiceRefusal> {
    let mut entries = Vec::new();
    let mut unrepresentable_entry_names = Vec::new();
    for entry_outcome in entry_iterator {
        *remaining_entry_count = remaining_entry_count.saturating_sub(1);
        if *remaining_entry_count == 0 {
            folders_to_list = None;
        }
        match entry_outcome? {
            FolderEntryOutcome::Entry(folder_entry)
                if validate_one_path_name(&folder_entry.entry_name, has_drive_roots()).is_err() =>
            {
                unrepresentable_entry_names.push(folder_entry.entry_name);
            }
            FolderEntryOutcome::Entry(folder_entry) => {
                if let (FileEntryKind::Directory, Some(pending_folders)) =
                    (&folder_entry.attributes.entry_kind, &mut folders_to_list)
                {
                    let mut subfolder_names = folder_path_names.to_vec();
                    subfolder_names.push(folder_entry.entry_name.clone());
                    pending_folders.push_back(subfolder_names);
                }
                entries.push(folder_entry);
            }
            FolderEntryOutcome::Unrepresentable(entry_name) => {
                unrepresentable_entry_names.push(entry_name);
            }
        }
        if entries.len() + unrepresentable_entry_names.len() == MAX_LISTED_NAME_COUNT_PER_RECORD {
            write_answer(
                server,
                stream_socket,
                FileServiceAnswer::FolderEntries {
                    folder_path_names: folder_path_names.to_vec(),
                    entries: std::mem::take(&mut entries),
                    unrepresentable_entry_names: std::mem::take(&mut unrepresentable_entry_names),
                },
            )?;
        }
    }
    if !entries.is_empty() || !unrepresentable_entry_names.is_empty() {
        write_answer(
            server,
            stream_socket,
            FileServiceAnswer::FolderEntries {
                folder_path_names: folder_path_names.to_vec(),
                entries,
                unrepresentable_entry_names,
            },
        )?;
    }
    Ok(())
}

/// How one byte range call ended on the serving side.
enum RangeServeOutcome {
    /// Head, bytes and trailer stand written.
    Answered,
    /// The file does not open or does not read. The refusal record follows, in
    /// place of the head record or after the raw bytes.
    Refused(FileServiceRefusal),
    /// The viewer took no more bytes. The stream ends here.
    StreamEnded,
}

/// Serve one small files call: the whole range answer of each file, in the order
/// of the call.
///
/// # Errors
/// The write error of a refusal record.
fn serve_read_small_files_call(
    server: &FileServiceCallServer,
    folders: &[SmallFilesOfFolder],
    stream_socket: &mut StreamSocket,
) -> Result<(), FileServiceRefusal> {
    for folder in folders {
        let mut path_names = folder.folder_path_names.clone();
        for file_name in &folder.file_names {
            path_names.push(file_name.clone());
            let range_outcome = serve_read_range_call(
                server,
                &path_names,
                0,
                MAX_SMALL_FILE_BYTE_COUNT,
                stream_socket,
            );
            path_names.pop();
            match range_outcome {
                RangeServeOutcome::Answered => {}
                RangeServeOutcome::Refused(refusal) => {
                    write_answer(
                        server,
                        stream_socket,
                        FileServiceAnswer::Refused { refusal },
                    )?;
                }
                RangeServeOutcome::StreamEnded => return Ok(()),
            }
        }
    }
    Ok(())
}

/// Serve one byte range call: head record, raw bytes, trailer record.
fn serve_read_range_call(
    server: &FileServiceCallServer,
    path_names: &[String],
    start_offset_byte_count: u64,
    byte_count: u64,
    stream_socket: &mut StreamSocket,
) -> RangeServeOutcome {
    let resolved = match resolve_entry_path(path_names) {
        Ok(resolved) => resolved,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    let entry_stat = match stat_entry(&resolved) {
        Ok(entry_stat) => entry_stat,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    if entry_stat.entry_kind != FileEntryKind::RegularFile {
        return RangeServeOutcome::Refused(FileServiceRefusal::NotRegularFile);
    }
    let Some(entry_name) = &resolved.entry_name else {
        return RangeServeOutcome::Refused(FileServiceRefusal::NotRegularFile);
    };
    #[cfg(target_os = "macos")]
    server.watch_registry.follow_read_file(path_names);
    let (mut opened_file, opened_metadata) = match open_verified_regular_file_at(
        &resolved.parent_folder,
        entry_name,
        &entry_stat.identity_key,
        FileOpenAccess::Read,
    ) {
        Ok(opened) => opened,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    let (opened_version, file_length_bytes) =
        match version_and_length_of_opened_entry(&opened_file, &opened_metadata) {
            Ok(version_and_length) => version_and_length,
            Err(refusal) => return RangeServeOutcome::Refused(refusal),
        };
    let announced_byte_count =
        byte_count.min(file_length_bytes.saturating_sub(start_offset_byte_count));
    if write_answer(
        server,
        stream_socket,
        FileServiceAnswer::RangeHead {
            file_version: opened_version,
            byte_count: announced_byte_count,
        },
    )
    .is_err()
    {
        return RangeServeOutcome::StreamEnded;
    }
    let (trailer_file_version, file_byte_count) = match copy_range_to_writer(
        &mut opened_file,
        start_offset_byte_count,
        announced_byte_count,
        stream_socket,
    ) {
        Ok(version_and_byte_count) => version_and_byte_count,
        Err(RangeCopyError::File(refusal)) => return RangeServeOutcome::Refused(refusal),
        Err(RangeCopyError::Writer) => return RangeServeOutcome::StreamEnded,
    };
    if write_answer(
        server,
        stream_socket,
        FileServiceAnswer::RangeTrailer {
            file_version: trailer_file_version,
            file_byte_count,
        },
    )
    .is_err()
    {
        return RangeServeOutcome::StreamEnded;
    }
    RangeServeOutcome::Answered
}

/// The version and length of one opened entry, from one read. Unix
/// reads both from the metadata the verified open already read.
/// Windows reads both from the one opened handle.
fn version_and_length_of_opened_entry(
    opened_file: &File,
    opened_metadata: &std::fs::Metadata,
) -> Result<(String, u64), FileServiceRefusal> {
    #[cfg(unix)]
    {
        let _ = opened_file;
        Ok((
            format_file_version_of_metadata(opened_metadata),
            opened_metadata.len(),
        ))
    }
    #[cfg(windows)]
    {
        let _ = opened_metadata;
        let entry_stat = windows_entry_stat_of_file(opened_file)?;
        Ok((entry_stat.file_version, entry_stat.file_length_bytes))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (opened_file, opened_metadata);
        Err(FileServiceRefusal::IoError {
            error_detail: "no file version on this platform".to_string(),
        })
    }
}

fn file_version_of_opened_file(opened_file: &File) -> Result<String, FileServiceRefusal> {
    #[cfg(unix)]
    {
        let metadata = opened_file.metadata().map_err(map_io_error_to_refusal)?;
        Ok(format_file_version_of_metadata(&metadata))
    }
    #[cfg(windows)]
    {
        Ok(windows_entry_stat_of_file(opened_file)?.file_version)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = opened_file;
        Err(FileServiceRefusal::IoError {
            error_detail: "no file version on this platform".to_string(),
        })
    }
}

/// Why one range copy failed.
#[derive(Debug, PartialEq, Eq)]
enum RangeCopyError {
    /// The file did not read. The writer holds the announced count of bytes.
    File(FileServiceRefusal),
    /// The writer took no more bytes.
    Writer,
}

/// Copy `announced_byte_count` bytes of `opened_file` to `writer`, from
/// the offset. Returns the version after the copy, and how many of the copied
/// bytes the file held.
///
/// A read that ends before the announced count pads the rest of the
/// count with zero bytes, then the caller writes the trailer. The
/// trailer carries the version read after the copy. It differs from
/// the head version when the length changed.
///
/// # Errors
/// [`RangeCopyError::File`] for a seek, read or version failure, after the rest
/// of the count is padded with zero bytes. [`RangeCopyError::Writer`] for a
/// write failure.
fn copy_range_to_writer(
    opened_file: &mut File,
    start_offset_byte_count: u64,
    announced_byte_count: u64,
    writer: &mut impl Write,
) -> Result<(String, u64), RangeCopyError> {
    let mut read_refusal = opened_file
        .seek(SeekFrom::Start(start_offset_byte_count))
        .err()
        .map(map_io_error_to_refusal);
    let mut remaining_byte_count = announced_byte_count;
    let mut file_byte_count = 0;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = if read_refusal.is_some() {
            0
        } else {
            opened_file
                .read(&mut transfer_buffer[..wanted_byte_count])
                .unwrap_or_else(|read_error| {
                    read_refusal = Some(map_io_error_to_refusal(read_error));
                    0
                })
        };
        if read_byte_count == 0 {
            io::copy(&mut io::repeat(0).take(remaining_byte_count), writer)
                .map_err(|_| RangeCopyError::Writer)?;
            break;
        }
        writer
            .write_all(&transfer_buffer[..read_byte_count])
            .map_err(|_| RangeCopyError::Writer)?;
        file_byte_count += read_byte_count as u64;
        remaining_byte_count -= read_byte_count as u64;
    }
    if let Some(refusal) = read_refusal {
        return Err(RangeCopyError::File(refusal));
    }
    let file_version = file_version_of_opened_file(opened_file).map_err(RangeCopyError::File)?;
    Ok((file_version, file_byte_count))
}

/// The contained target names of the link at `path_names`.
///
/// # Errors
/// [`FileServiceRefusal::NotLink`] when the path names no link.
fn read_link_target_names(
    path_names: &[String],
) -> Result<Option<Vec<String>>, FileServiceRefusal> {
    let resolved = resolve_entry_path(path_names)?;
    let entry_stat = stat_entry(&resolved)?;
    if entry_stat.entry_kind != FileEntryKind::SymbolicLink {
        return Err(FileServiceRefusal::NotLink);
    }
    let Some(raw_link_target) = read_link_target_of_entry(&resolved)? else {
        return Ok(None);
    };
    let link_parent_path_names = parent_path_names(&resolved.stored_path_names);
    Ok(contain_link_target_names(
        &link_parent_path_names,
        &raw_link_target,
        has_drive_roots(),
    ))
}

/// Read the link target. A target outside the supported namespace returns `None`.
fn read_link_target_of_entry(
    resolved: &ResolvedEntryPath,
) -> Result<Option<RawLinkTarget>, FileServiceRefusal> {
    #[cfg(unix)]
    {
        Ok(raw_link_target_of(&read_link_target_unix(resolved)?))
    }
    #[cfg(windows)]
    {
        read_reparse_target_of_entry(&resolved.entry_handle)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = resolved;
        Err(FileServiceRefusal::IoError {
            error_detail: "no link read on this platform".to_string(),
        })
    }
}

/// `readlinkat` the final name in its held parent folder. Unix only.
#[cfg(unix)]
fn read_link_target_unix(resolved: &ResolvedEntryPath) -> Result<PathBuf, FileServiceRefusal> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStringExt;
    let Some(entry_name) = &resolved.entry_name else {
        return Err(FileServiceRefusal::NotLink);
    };
    let entry_name_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    let mut target_bytes = vec![0u8; 1024];
    loop {
        // SAFETY: `parent_folder` is an open folder handle. The name
        // bytes end at the string's NUL. `target_bytes` is writable
        // storage of the size given.
        let read_byte_count = unsafe {
            libc::readlinkat(
                resolved.parent_folder.as_raw_fd(),
                entry_name_c_string.as_ptr(),
                target_bytes.as_mut_ptr().cast(),
                target_bytes.len(),
            )
        };
        if read_byte_count < 0 {
            return Err(map_io_error_to_refusal(io::Error::last_os_error()));
        }
        if (read_byte_count as usize) < target_bytes.len() {
            target_bytes.truncate(read_byte_count as usize);
            return Ok(PathBuf::from(std::ffi::OsString::from_vec(target_bytes)));
        }
        if target_bytes.len() >= 1024 * 1024 {
            return Err(FileServiceRefusal::IoError {
                error_detail: "the link target is too long".to_string(),
            });
        }
        target_bytes.resize(target_bytes.len() * 2, 0);
    }
}

/// Read the link's substitute name and its relative flag from the open entry.
#[cfg(windows)]
fn read_reparse_target_of_entry(
    opened_file: &File,
) -> Result<Option<RawLinkTarget>, FileServiceRefusal> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut reparse_bytes = vec![0u8; 16 * 1024];
    let mut bytes_returned: u32 = 0;
    // SAFETY: the handle is open for as long as `opened_file` lives.
    // The output buffer is writable storage of the size given.
    let is_read = unsafe {
        DeviceIoControl(
            opened_file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            reparse_bytes.as_mut_ptr().cast(),
            reparse_bytes.len() as u32,
            &raw mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if is_read == 0 {
        return Err(map_io_error_to_refusal(io::Error::last_os_error()));
    }

    parse_reparse_target(&reparse_bytes[..bytes_returned as usize])
}

/// Decode a Windows symbolic link or junction. An absolute target outside
/// the drive namespace has no contained name. Invalid offsets, lengths or
/// flags return an I/O error.
#[cfg(windows)]
fn parse_reparse_target(reparse_bytes: &[u8]) -> Result<Option<RawLinkTarget>, FileServiceRefusal> {
    const SYMLINK_REPARSE_TAG: u32 = 0xA000_000C;
    const MOUNT_POINT_REPARSE_TAG: u32 = 0xA000_0003;
    const SYMLINK_FLAG_RELATIVE: u32 = 1;
    let malformed_reply = || FileServiceRefusal::IoError {
        error_detail: "the reparse reply is malformed".to_string(),
    };
    if reparse_bytes.len() < 16 {
        return Err(malformed_reply());
    }
    let read_u16 = |byte_index: usize| {
        u16::from_le_bytes([reparse_bytes[byte_index], reparse_bytes[byte_index + 1]]) as usize
    };
    let tag = u32::from_le_bytes(
        reparse_bytes[..4]
            .try_into()
            .map_err(|_| malformed_reply())?,
    );
    let declared_length = 8 + read_u16(4);
    let (path_start, is_relative) = match tag {
        SYMLINK_REPARSE_TAG if reparse_bytes.len() >= 20 => {
            let flags = u32::from_le_bytes(
                reparse_bytes[16..20]
                    .try_into()
                    .map_err(|_| malformed_reply())?,
            );
            match flags {
                0 => (20, false),
                SYMLINK_FLAG_RELATIVE => (20, true),
                _ => return Err(malformed_reply()),
            }
        }
        MOUNT_POINT_REPARSE_TAG => (16, false),
        _ => return Err(malformed_reply()),
    };
    let name_offset = read_u16(8);
    let name_length = read_u16(10);
    if !name_offset.is_multiple_of(2) || name_length == 0 || !name_length.is_multiple_of(2) {
        return Err(malformed_reply());
    }
    let name_bytes = reparse_bytes
        .get(path_start..declared_length)
        .and_then(|paths| paths.get(name_offset..name_offset + name_length))
        .ok_or_else(malformed_reply)?;
    let name_units: Vec<u16> = name_bytes
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect();
    let target_name = String::from_utf16(&name_units).map_err(|_| malformed_reply())?;
    if target_name.contains('\0') {
        return Err(malformed_reply());
    }
    let Some(target) = raw_link_target_of(Path::new(&target_name)) else {
        return Ok(None);
    };
    if is_relative != matches!(target.kind, RawLinkTargetKind::Relative) {
        return Err(malformed_reply());
    }
    Ok(Some(target))
}

/// The access one verified regular file open asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileOpenAccess {
    /// Read access.
    Read,
    /// Read and write access.
    ReadWrite,
}

/// Open `entry_name` in `parent_folder` as a regular file, without
/// following a link at the name, and verify the opened file is the
/// entry `expected_identity_key` named. Returns the file and the
/// metadata read from it at the open.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] when the opened file is not the
/// named entry or not a regular file.
fn open_verified_regular_file_at(
    parent_folder: &File,
    entry_name: &str,
    expected_identity_key: &str,
    file_open_access: FileOpenAccess,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    #[cfg(unix)]
    {
        unix_open_verified_regular_file_at(
            parent_folder,
            entry_name,
            expected_identity_key,
            file_open_access,
        )
    }
    #[cfg(windows)]
    {
        windows_open_verified_regular_file_at(
            parent_folder,
            entry_name,
            expected_identity_key,
            file_open_access,
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (
            parent_folder,
            entry_name,
            expected_identity_key,
            file_open_access,
        );
        Err(FileServiceRefusal::IoError {
            error_detail: "no file open on this platform".to_string(),
        })
    }
}

/// The Unix no-follow open relative to a held folder. On Linux the
/// first open takes an `O_PATH` descriptor and a second open through
/// `/proc/self/fd` reads the named file itself.
#[cfg(unix)]
fn unix_open_verified_regular_file_at(
    parent_folder: &File,
    entry_name: &str,
    expected_identity_key: &str,
    file_open_access: FileOpenAccess,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let entry_name_c_string =
        c_string_for_entry_name(entry_name).ok_or(FileServiceRefusal::InvalidName)?;
    #[cfg(target_os = "linux")]
    let open_flags =
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let open_flags = libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | libc::O_NOCTTY
        | libc::O_CLOEXEC
        | if file_open_access == FileOpenAccess::ReadWrite {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
    // SAFETY: `parent_folder` is an open folder handle. The name bytes
    // end at the string's NUL.
    let opened_descriptor = unsafe {
        libc::openat(
            parent_folder.as_raw_fd(),
            entry_name_c_string.as_ptr(),
            open_flags,
            0,
        )
    };
    if opened_descriptor < 0 {
        return Err(map_unix_open_error_for_access(
            io::Error::last_os_error(),
            file_open_access,
        ));
    }
    // SAFETY: `opened_descriptor` is a new owned descriptor from the
    // open call above.
    let first_opened_file = unsafe { File::from_raw_fd(opened_descriptor) };
    let first_metadata = first_opened_file
        .metadata()
        .map_err(map_io_error_to_refusal)?;
    if identity_key_of_metadata(&first_metadata) != expected_identity_key
        || entry_kind_of(&first_metadata) != FileEntryKind::RegularFile
    {
        return Err(FileServiceRefusal::Changed);
    }
    #[cfg(target_os = "linux")]
    {
        let proc_fd_path = format!("/proc/self/fd/{}", first_opened_file.as_raw_fd());
        // Opens the `/proc/self/fd` link of the `O_PATH` descriptor,
        // which names the file that descriptor holds. The identity check
        // after the open compares that file with the expected identity.
        let reading_file = std::fs::OpenOptions::new()
            .read(true)
            .write(file_open_access == FileOpenAccess::ReadWrite)
            .open(&proc_fd_path)
            .map_err(|open_error| map_unix_open_error_for_access(open_error, file_open_access))?;
        let reading_metadata = reading_file.metadata().map_err(map_io_error_to_refusal)?;
        if identity_key_of_metadata(&reading_metadata) != expected_identity_key
            || entry_kind_of(&reading_metadata) != FileEntryKind::RegularFile
        {
            return Err(FileServiceRefusal::Changed);
        }
        Ok((reading_file, reading_metadata))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((first_opened_file, first_metadata))
    }
}

/// Map one Unix open failure for one open access to its refusal.
#[cfg(unix)]
fn map_unix_open_error_for_access(
    open_error: io::Error,
    file_open_access: FileOpenAccess,
) -> FileServiceRefusal {
    if file_open_access == FileOpenAccess::ReadWrite {
        return match open_error.raw_os_error() {
            Some(libc::EACCES | libc::EPERM) => FileServiceRefusal::NotWritable {
                reason: koshi_ipc::file_service::NotWritableReason::NoWriteAccess,
            },
            Some(libc::EROFS) => FileServiceRefusal::NotWritable {
                reason: koshi_ipc::file_service::NotWritableReason::ReadOnlyFileSystem,
            },
            Some(libc::ETXTBSY) => FileServiceRefusal::NotWritable {
                reason: koshi_ipc::file_service::NotWritableReason::HeldOpenByAnotherProgram,
            },
            Some(libc::ELOOP) => FileServiceRefusal::Changed,
            Some(libc::ENOENT) => FileServiceRefusal::NotFound,
            _ => map_io_error_to_refusal(open_error),
        };
    }
    match open_error.raw_os_error() {
        Some(libc::ELOOP) => FileServiceRefusal::Changed,
        Some(libc::ENOENT) => FileServiceRefusal::NotFound,
        Some(libc::EACCES | libc::EPERM) => FileServiceRefusal::PermissionDenied,
        _ => map_io_error_to_refusal(open_error),
    }
}

/// Open `entry_name` in `parent_folder` for one write commit,
/// without following a link at the name, and verify the opened file
/// is the entry `expected_identity_key` named. On Windows the open
/// carries share mode `FILE_SHARE_READ | FILE_SHARE_DELETE`: no
/// other program writes the entry while this handle stands.
///
/// # Errors
/// [`FileServiceRefusal::NotWritable`] with
/// `HeldOpenByAnotherProgram` on Windows when another program holds
/// the entry open for writing, and the errors of
/// `open_verified_regular_file_at` otherwise.
pub(crate) fn open_verified_regular_file_for_commit_at(
    parent_folder: &File,
    entry_name: &str,
    expected_identity_key: &str,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    #[cfg(unix)]
    {
        unix_open_verified_regular_file_at(
            parent_folder,
            entry_name,
            expected_identity_key,
            FileOpenAccess::ReadWrite,
        )
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
        windows_open_verified_regular_file_at_with_share_mode(
            parent_folder,
            entry_name,
            expected_identity_key,
            FileOpenAccess::ReadWrite,
            Some(FILE_SHARE_READ | FILE_SHARE_DELETE),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent_folder, entry_name, expected_identity_key);
        Err(FileServiceRefusal::IoError {
            error_detail: "no file open on this platform".to_string(),
        })
    }
}

/// The Windows no-follow relative open for reading: the link itself
/// opens, read access stands, sharing is read, write and delete, and
/// the identity must stand equal to the named entry's.
#[cfg(windows)]
fn windows_open_verified_regular_file_at(
    parent_folder: &File,
    entry_name: &str,
    expected_identity_key: &str,
    file_open_access: FileOpenAccess,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    windows_open_verified_regular_file_at_with_share_mode(
        parent_folder,
        entry_name,
        expected_identity_key,
        file_open_access,
        None,
    )
}

/// The Windows no-follow relative open at one share mode. `None`
/// shares read, write and delete.
#[cfg(windows)]
fn windows_open_verified_regular_file_at_with_share_mode(
    parent_folder: &File,
    entry_name: &str,
    expected_identity_key: &str,
    file_open_access: FileOpenAccess,
    share_mode: Option<u32>,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, READ_CONTROL,
    };
    let desired_access = if file_open_access == FileOpenAccess::ReadWrite {
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | READ_CONTROL
    } else {
        FILE_GENERIC_READ
    };
    let effective_share_mode =
        share_mode.unwrap_or(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    let opened_file = open_relative_to_folder_with_share_mode(
        parent_folder,
        entry_name,
        false,
        desired_access,
        effective_share_mode,
    )
    .map_err(|refusal| {
        if file_open_access == FileOpenAccess::ReadWrite
            && refusal == FileServiceRefusal::PermissionDenied
        {
            FileServiceRefusal::NotWritable {
                reason: koshi_ipc::file_service::NotWritableReason::NoWriteAccess,
            }
        } else {
            refusal
        }
    })?;
    let opened_stat = windows_entry_stat_of_file(&opened_file)?;
    if opened_stat.identity_key != expected_identity_key
        || opened_stat.entry_kind != FileEntryKind::RegularFile
    {
        return Err(FileServiceRefusal::Changed);
    }
    let opened_metadata = opened_file.metadata().map_err(map_io_error_to_refusal)?;
    Ok((opened_file, opened_metadata))
}

/// Map one file system failure to its refusal. The error detail is the
/// OS error text. It never holds a path.
fn map_io_error_to_refusal(io_error: io::Error) -> FileServiceRefusal {
    match io_error.kind() {
        io::ErrorKind::NotFound => FileServiceRefusal::NotFound,
        io::ErrorKind::PermissionDenied => FileServiceRefusal::PermissionDenied,
        _ => FileServiceRefusal::IoError {
            error_detail: io_error.to_string(),
        },
    }
}

/// The root name lists of this machine: one empty list here, one list
/// per drive letter on a drive machine.
fn list_root_path_name_lists() -> Vec<Vec<String>> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
        // SAFETY: `GetLogicalDrives` takes no argument and writes
        // nothing. It answers the drive bitmask.
        let drive_mask = unsafe { GetLogicalDrives() };
        let mut root_path_name_lists: Vec<Vec<String>> = Vec::new();
        for drive_letter_index in 0..26u32 {
            if drive_mask & (1 << drive_letter_index) != 0 {
                let drive_letter =
                    char::from_u32(u32::from(b'A') + drive_letter_index).unwrap_or('A');
                root_path_name_lists.push(vec![drive_letter.to_string()]);
            }
        }
        root_path_name_lists
    }
    #[cfg(not(windows))]
    {
        vec![Vec::new()]
    }
}

/// How a raw link target path stands to its root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum RawLinkTargetKind {
    /// The target names a place relative to the link's parent folder.
    Relative,
    /// The target names a place from the root of a serving machine with
    /// one root. Its names hold no root marker.
    AbsoluteFromRoot,
    /// The target names a place from a drive root. `names` holds the
    /// names after the drive letter.
    AbsoluteFromDrive {
        /// The drive letter the target belongs to.
        drive_letter: char,
    },
    /// The target names a place from the root of the link's own drive.
    /// Its names hold no drive letter.
    RootRelativeToLinkDrive,
    /// The target names a UNC place on another machine.
    Unc,
}

/// One raw link target, as the serving machine read it from the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawLinkTarget {
    /// The target's names. `..` entries stand as written. No name holds
    /// a separator.
    pub(crate) names: Vec<String>,
    /// How the target stands to its root.
    pub(crate) kind: RawLinkTargetKind,
}

/// The raw link target of one link target path, as read from the link.
/// `None` when a name in the target is not valid text.
fn raw_link_target_of(target_path: &Path) -> Option<RawLinkTarget> {
    #[cfg(unix)]
    {
        unix_raw_link_target_of(target_path)
    }
    #[cfg(windows)]
    {
        windows_raw_link_target_of(target_path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target_path;
        None
    }
}

/// The raw target of one Unix link target path.
#[cfg(unix)]
fn unix_raw_link_target_of(target_path: &Path) -> Option<RawLinkTarget> {
    use std::path::Component;
    let mut names: Vec<String> = Vec::new();
    let mut kind = RawLinkTargetKind::Relative;
    for component in target_path.components() {
        match component {
            Component::RootDir => kind = RawLinkTargetKind::AbsoluteFromRoot,
            Component::CurDir => {}
            Component::ParentDir => names.push("..".to_string()),
            Component::Normal(name) => names.push(name.to_str()?.to_string()),
            Component::Prefix(_) => return None,
        }
    }
    Some(RawLinkTarget { names, kind })
}

/// The raw target of one Windows link target path. A `\??\` prefix on a
/// junction target is stripped before the split.
#[cfg(windows)]
fn windows_raw_link_target_of(target_path: &Path) -> Option<RawLinkTarget> {
    use std::path::Component;
    let target_text = target_path.to_str()?;
    let effective_path = match target_text.strip_prefix("\\??\\") {
        Some(drive_path) => {
            let drive_path = Path::new(drive_path);
            if !drive_path.is_absolute() {
                return None;
            }
            drive_path
        }
        None => target_path,
    };
    let mut names: Vec<String> = Vec::new();
    let mut drive_letter: Option<char> = None;
    let mut has_root_dir = false;
    for component in effective_path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_chars = drive_text.chars();
                let parsed_drive_letter = match (drive_text_chars.next(), drive_text_chars.next()) {
                    (Some(letter), Some(':')) if drive_text_chars.next().is_none() => {
                        Some(letter.to_ascii_uppercase())
                    }
                    _ => None,
                };
                match parsed_drive_letter {
                    Some(parsed_drive_letter) => drive_letter = Some(parsed_drive_letter),
                    None => {
                        return Some(RawLinkTarget {
                            names: Vec::new(),
                            kind: RawLinkTargetKind::Unc,
                        });
                    }
                }
            }
            Component::RootDir => has_root_dir = true,
            Component::CurDir => {}
            Component::ParentDir => names.push("..".to_string()),
            Component::Normal(name) => names.push(name.to_str()?.to_string()),
        }
    }
    let kind = match drive_letter {
        Some(drive_letter) if has_root_dir => RawLinkTargetKind::AbsoluteFromDrive { drive_letter },
        Some(_) => return None,
        None if has_root_dir => RawLinkTargetKind::RootRelativeToLinkDrive,
        None => RawLinkTargetKind::Relative,
    };
    Some(RawLinkTarget { names, kind })
}

/// The contained form of one raw link target: names relative to the
/// link's parent folder, inside the session folder space. `None` when
/// the target names no place inside that space.
///
/// # Behaviour
/// - `link_parent_path_names` names real folders. A `..` in a relative
///   target cancels a parent name. A `..` after a name the target
///   itself carries stays in the answer as `..`.
/// - An absolute target relocates against the parent names. Its names
///   stand as written, inner `..` entries included. A target on
///   another drive climbs to the session folder root first.
/// - An answer that climbs above the session folder root answers
///   `None`. A UNC target answers `None`.
///
/// Example — parent names `["home", "user"]` with raw names
/// `["..", "shared", "a.md"]` relative answer
/// `["..", "shared", "a.md"]`. Parent names `[]` with raw names
/// `["missing", "..", "notes.txt"]` relative answer
/// `["missing", "..", "notes.txt"]`.
fn contain_link_target_names(
    link_parent_path_names: &[String],
    raw_link_target: &RawLinkTarget,
    has_drive_roots: bool,
) -> Option<Vec<String>> {
    let answer_names: Vec<String> = match raw_link_target.kind {
        RawLinkTargetKind::Unc => return None,
        RawLinkTargetKind::Relative => relative_contained_names(
            link_parent_path_names,
            &raw_link_target.names,
            has_drive_roots,
        ),
        RawLinkTargetKind::AbsoluteFromRoot => absolute_contained_names(
            link_parent_path_names,
            &raw_link_target.names,
            has_drive_roots,
        ),
        RawLinkTargetKind::AbsoluteFromDrive { drive_letter } => {
            if !has_drive_roots {
                return None;
            }
            let mut target_from_root = vec![drive_letter.to_ascii_uppercase().to_string()];
            target_from_root.extend(raw_link_target.names.iter().cloned());
            absolute_contained_names(link_parent_path_names, &target_from_root, has_drive_roots)
        }
        RawLinkTargetKind::RootRelativeToLinkDrive => {
            if !has_drive_roots {
                return None;
            }
            let first_parent_name = link_parent_path_names.first()?;
            let parent_drive_letter = first_parent_name
                .chars()
                .next()
                .filter(|letter| letter.is_ascii_alphabetic())?;
            if first_parent_name.chars().count() != 1 {
                return None;
            }
            let mut target_from_root = vec![parent_drive_letter.to_ascii_uppercase().to_string()];
            target_from_root.extend(raw_link_target.names.iter().cloned());
            absolute_contained_names(link_parent_path_names, &target_from_root, has_drive_roots)
        }
    };
    // The answer resolves against the parent folder on the viewer. Its
    // depth starts at the parent name count. A name raises the depth
    // by one. A `..` lowers it by one. Below zero stands outside the
    // session folder space.
    let mut depth = link_parent_path_names.len() as i64;
    for answer_name in &answer_names {
        if answer_name == ".." {
            depth -= 1;
            if depth < 0 {
                return None;
            }
        } else {
            depth += 1;
        }
    }
    Some(answer_names)
}

/// The contained answer for a relative target. A `..` cancels a parent
/// name while only cancelled parent names stand behind it. Any other
/// `..` stays in the answer as written.
fn relative_contained_names(
    link_parent_path_names: &[String],
    raw_link_target_names: &[String],
    has_drive_roots: bool,
) -> Vec<String> {
    let cancellable_parent_count = if has_drive_roots {
        link_parent_path_names.len().saturating_sub(1)
    } else {
        link_parent_path_names.len()
    };
    let mut cancelled_parent_count = 0usize;
    let mut remaining_names: Vec<String> = Vec::new();
    for raw_name in raw_link_target_names {
        match raw_name.as_str() {
            "." => {}
            ".." => {
                if remaining_names.is_empty() && cancelled_parent_count < cancellable_parent_count {
                    cancelled_parent_count += 1;
                } else {
                    remaining_names.push("..".to_string());
                }
            }
            name => remaining_names.push(name.to_string()),
        }
    }
    let mut answer_names = vec!["..".to_string(); cancelled_parent_count];
    answer_names.extend(remaining_names);
    answer_names
}

/// The contained answer for an absolute target. The target names stand
/// as written after the shared prefix with the parent names.
fn absolute_contained_names(
    link_parent_path_names: &[String],
    target_names_from_root: &[String],
    has_drive_roots: bool,
) -> Vec<String> {
    if has_drive_roots {
        let parent_drive = link_parent_path_names.first().map(String::as_str);
        let target_drive = target_names_from_root.first().map(String::as_str);
        let is_same_drive = match (parent_drive, target_drive) {
            (Some(parent_drive), Some(target_drive)) => {
                parent_drive.eq_ignore_ascii_case(target_drive)
            }
            _ => false,
        };
        if !is_same_drive {
            let mut answer_names = vec!["..".to_string(); link_parent_path_names.len()];
            answer_names.extend(target_names_from_root.iter().cloned());
            return answer_names;
        }
    }
    let mut common_prefix_length = 0;
    for (parent_name, target_name) in link_parent_path_names
        .iter()
        .zip(target_names_from_root.iter())
    {
        if parent_name == target_name {
            common_prefix_length += 1;
        } else {
            break;
        }
    }
    let mut answer_names =
        vec!["..".to_string(); link_parent_path_names.len() - common_prefix_length];
    answer_names.extend(
        target_names_from_root[common_prefix_length..]
            .iter()
            .cloned(),
    );
    answer_names
}

#[cfg(test)]
mod tests;
