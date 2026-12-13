//! The call server of a file service connection: one handler thread per
//! call stream, serving the read calls of `koshi_ipc::file_service`.
//!
//! Each call writes one record and ends its write direction. The handler
//! reads that record, dispatches on it, writes the answer records, and
//! ends its write direction. A byte range answer streams the file's
//! bytes between its head and trailer records. A folder listing answer
//! streams one folder at a time: the requested folder as it is read,
//! each subfolder whole or not at all.
//!
//! At most [`MAX_RUNNING_CALL_COUNT`] calls run at once on one
//! connection. A call over that count is refused at once and its stream
//! ends. Nothing waits.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use koshi_ipc::file_service::{
    read_file_service_record, validate_path_names, write_file_service_record, FileEntryKind,
    FileServiceAnswer, FileServiceAttributes, FileServiceCall, FileServiceEntry,
    FileServiceRefusal, MAX_FOLDER_ENTRIES_PER_RECORD, MAX_RUNNING_CALL_COUNT,
    MAX_SUBTREE_ENTRY_COUNT,
};
use koshi_ipc::forward_stream::{CallStreamHandler, StreamSocket};

/// The state one file service connection's calls share.
///
/// A call server stands per connection. It records when each folder was
/// listed, for the subtree rule of a listing. It counts the calls that
/// run now.
pub(crate) struct FileServiceCallServer {
    /// When each folder name list was last listed on this connection.
    last_listed_folder_times: Mutex<HashMap<Vec<String>, Instant>>,
    /// The running-call gate of this connection.
    running_call_slots: Arc<RunningCallSlots>,
}

/// The running-call gate of one call server. At most
/// [`MAX_RUNNING_CALL_COUNT`] calls hold a slot. After a close, every
/// acquire answers Closed.
struct RunningCallSlots {
    state: Mutex<RunningCallSlotState>,
    changed: Condvar,
}

struct RunningCallSlotState {
    running_call_count: u32,
    is_closed: bool,
}

/// One held call slot. Dropping it frees the slot.
struct RunningCallSlotGuard {
    slots: Arc<RunningCallSlots>,
}

/// The outcome of one non-blocking slot take.
enum TryAcquireOutcome {
    /// The slot stands taken.
    Acquired(RunningCallSlotGuard),
    /// Every slot stands taken.
    TooManyRunningCalls,
    /// The gate is closed.
    Closed,
}

impl RunningCallSlots {
    fn new() -> RunningCallSlots {
        RunningCallSlots {
            state: Mutex::new(RunningCallSlotState {
                running_call_count: 0,
                is_closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Take one slot without waiting. `TooManyRunningCalls` when every
    /// slot stands taken. `Closed` when the gate is closed.
    fn try_acquire(self: &Arc<RunningCallSlots>) -> TryAcquireOutcome {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if state.is_closed {
            return TryAcquireOutcome::Closed;
        }
        if state.running_call_count >= MAX_RUNNING_CALL_COUNT {
            return TryAcquireOutcome::TooManyRunningCalls;
        }
        state.running_call_count += 1;
        TryAcquireOutcome::Acquired(RunningCallSlotGuard {
            slots: Arc::clone(self),
        })
    }

    /// Close the gate. After a close, every acquire answers Closed.
    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        state.is_closed = true;
        drop(state);
        self.changed.notify_all();
    }
}

impl Drop for RunningCallSlotGuard {
    fn drop(&mut self) {
        let mut state = self
            .slots
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        state.running_call_count = state.running_call_count.saturating_sub(1);
        drop(state);
        self.slots.changed.notify_one();
    }
}

impl FileServiceCallServer {
    /// Close the gate of this call server.
    pub(crate) fn close(&self) {
        self.running_call_slots.close();
    }

    /// Whether `folder_path_names` was listed within the subtree window.
    fn was_listed_recently(&self, folder_path_names: &[String]) -> bool {
        let last_listed_times = self
            .last_listed_folder_times
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        match last_listed_times.get(folder_path_names) {
            Some(listed_at) => {
                listed_at.elapsed() < koshi_ipc::file_service::LAST_LISTED_PARENT_WINDOW_DURATION
            }
            None => false,
        }
    }

    /// Record the listing of each folder in `folder_path_name_lists` at
    /// the current instant, and prune entries older than the window.
    fn record_listings(&self, folder_path_name_lists: &[Vec<String>]) {
        let now = Instant::now();
        let mut last_listed_times = self
            .last_listed_folder_times
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        last_listed_times.retain(|_, listed_at| {
            now.duration_since(*listed_at)
                < koshi_ipc::file_service::LAST_LISTED_PARENT_WINDOW_DURATION
        });
        for folder_path_names in folder_path_name_lists {
            last_listed_times.insert(folder_path_names.clone(), now);
        }
    }
}

/// One call server for one file service connection.
pub(crate) fn create_call_server() -> Arc<FileServiceCallServer> {
    Arc::new(FileServiceCallServer {
        last_listed_folder_times: Mutex::new(HashMap::new()),
        running_call_slots: Arc::new(RunningCallSlots::new()),
    })
}

/// The engine handler that serves the call streams of `server`.
pub(crate) fn call_stream_handler_for(server: &Arc<FileServiceCallServer>) -> CallStreamHandler {
    let served_server = Arc::clone(server);
    Arc::new(move |stream_socket: StreamSocket| {
        serve_one_call(&served_server, stream_socket);
    })
}

/// Serve one call stream. The call record reads first, and the
/// running slot takes second. A closed server shuts the write half
/// down with no answer. A full server writes one
/// `TooManyRunningCalls` refusal record, then shuts the write half
/// down. Every exit shuts the write half down. The slot frees when
/// the call ends.
pub(crate) fn serve_one_call(server: &Arc<FileServiceCallServer>, mut stream_socket: StreamSocket) {
    let call = match read_file_service_record(&mut stream_socket) {
        Ok(call) => call,
        Err(_) => {
            let _ = stream_socket.shutdown_write();
            return;
        }
    };
    let _slot_guard = match server.running_call_slots.try_acquire() {
        TryAcquireOutcome::Acquired(slot_guard) => slot_guard,
        TryAcquireOutcome::TooManyRunningCalls => {
            let _ = write_file_service_record(
                &mut stream_socket,
                &FileServiceAnswer::Refused {
                    refusal: FileServiceRefusal::TooManyRunningCalls,
                },
            );
            let _ = stream_socket.shutdown_write();
            return;
        }
        TryAcquireOutcome::Closed => {
            let _ = stream_socket.shutdown_write();
            return;
        }
    };
    if let Err(refusal) = dispatch_call(server, &call, &mut stream_socket) {
        let _ =
            write_file_service_record(&mut stream_socket, &FileServiceAnswer::Refused { refusal });
    }
    let _ = stream_socket.shutdown_write();
}

/// Dispatch one call. `Ok` means the answer records stand written.
fn dispatch_call(
    server: &FileServiceCallServer,
    call: &FileServiceCall,
    stream_socket: &mut StreamSocket,
) -> Result<(), FileServiceRefusal> {
    match call {
        FileServiceCall::ListRoots => write_answer(
            stream_socket,
            &FileServiceAnswer::Roots {
                root_path_name_lists: list_root_path_name_lists(),
            },
        ),
        FileServiceCall::ReadAttributes { path_names } => {
            let (entry_name, attributes) = read_entry_attributes(path_names)?;
            write_answer(
                stream_socket,
                &FileServiceAnswer::Attributes {
                    entry_name,
                    attributes,
                },
            )
        }
        FileServiceCall::ListFolder { path_names } => {
            match serve_list_folder_call(server, path_names, stream_socket) {
                ListServeOutcome::Answered | ListServeOutcome::StreamEnded => Ok(()),
                ListServeOutcome::Refused(refusal) => Err(refusal),
            }
        }
        FileServiceCall::ReadRange {
            path_names,
            start_offset_byte_count,
            byte_count,
        } => match serve_read_range_call(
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
                stream_socket,
                &FileServiceAnswer::LinkTarget {
                    contained_link_target_names,
                },
            )
        }
    }
}

/// Write one answer record. A write failure reads as an `IoError`
/// refusal: the stream is ending either way.
fn write_answer(
    stream_socket: &mut StreamSocket,
    answer: &FileServiceAnswer,
) -> Result<(), FileServiceRefusal> {
    write_file_service_record(stream_socket, answer).map_err(|write_error| {
        FileServiceRefusal::IoError {
            error_detail: write_error.to_string(),
        }
    })
}

/// Whether this machine's file paths name one root per drive letter.
fn has_drive_roots() -> bool {
    cfg!(windows)
}

/// One resolved path: the machine path and its stored names.
struct ResolvedSessionPath {
    /// The machine path the stored names join to.
    path: PathBuf,
    /// The names as the serving machine stores them.
    stored_path_names: Vec<String>,
}

/// Resolve `path_names` to a machine path, confirming at every level
/// that each name is the stored name. A name the disk resolves only by
/// case is `NotFound` at that level.
///
/// # Errors
/// [`FileServiceRefusal::InvalidName`] on an invalid name.
/// [`FileServiceRefusal::NotFound`] when a level has no entry under the
/// exact stored name.
fn resolve_stored_path(path_names: &[String]) -> Result<ResolvedSessionPath, FileServiceRefusal> {
    let drive_letter = validate_path_names(path_names, has_drive_roots())?;
    #[cfg(windows)]
    {
        let Some(drive_letter) = drive_letter else {
            return Err(FileServiceRefusal::InvalidName);
        };
        // The verbatim form carries paths past the legacy length
        // limit. The validated names hold no `.` or `..` segment.
        let mut current_path = PathBuf::from(format!("\\\\?\\{drive_letter}:\\"));
        let mut stored_path_names = vec![drive_letter.to_string()];
        for path_name in &path_names[1..] {
            check_stored_name(&current_path, path_name)?;
            current_path.push(path_name);
            stored_path_names.push(path_name.clone());
        }
        Ok(ResolvedSessionPath {
            path: current_path,
            stored_path_names,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = drive_letter;
        let mut current_path = PathBuf::from("/");
        let mut stored_path_names: Vec<String> = Vec::new();
        for path_name in path_names {
            check_stored_name(&current_path, path_name)?;
            current_path.push(path_name);
            stored_path_names.push(path_name.clone());
        }
        Ok(ResolvedSessionPath {
            path: current_path,
            stored_path_names,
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

/// Confirm that `requested_name` in `parent_path` is the stored name.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands under the
/// exact stored name.
#[cfg(target_os = "macos")]
fn check_stored_name(parent_path: &Path, requested_name: &str) -> Result<(), FileServiceRefusal> {
    use std::os::unix::ffi::OsStrExt;
    let candidate_path = parent_path.join(requested_name);
    let candidate_c_string = match std::ffi::CString::new(candidate_path.as_os_str().as_bytes()) {
        Ok(candidate_c_string) => candidate_c_string,
        Err(_) => return Err(FileServiceRefusal::InvalidName),
    };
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
    // SAFETY: `candidate_c_string` holds a NUL-terminated path.
    // `attribute_list` asks for one attribute, the entry name.
    // `attribute_buffer` is writable storage of the size given.
    // `FSOPT_NOFOLLOW` names the entry itself, never its target.
    let list_result = unsafe {
        libc::getattrlist(
            candidate_c_string.as_ptr(),
            std::ptr::addr_of!(attribute_list).cast_mut().cast(),
            attribute_buffer.as_mut_ptr().cast(),
            attribute_buffer.len(),
            libc::FSOPT_NOFOLLOW,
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
    // The reply opens with a length word: the length of the attribute
    // data copied into the buffer. The one attrreference follows it,
    // and its data offset counts from the attrreference. The name must
    // lie inside the reply length.
    let malformed_reply = || FileServiceRefusal::IoError {
        error_detail: "the name attribute reply is malformed".to_string(),
    };
    let reply_length_bytes = match attribute_buffer.get(0..4) {
        Some(reply_length_bytes) => reply_length_bytes,
        None => return Err(malformed_reply()),
    };
    let reply_length_word: [u8; 4] = match reply_length_bytes.try_into() {
        Ok(reply_length_word) => reply_length_word,
        Err(_) => return Err(malformed_reply()),
    };
    let reply_length = u32::from_ne_bytes(reply_length_word) as usize;
    if reply_length < 12 || reply_length > attribute_buffer.len() {
        return Err(malformed_reply());
    }
    let name_offset_bytes = match attribute_buffer.get(4..8) {
        Some(name_offset_bytes) => name_offset_bytes,
        None => return Err(malformed_reply()),
    };
    let name_offset_word: [u8; 4] = match name_offset_bytes.try_into() {
        Ok(name_offset_word) => name_offset_word,
        Err(_) => return Err(malformed_reply()),
    };
    let name_data_offset = i32::from_ne_bytes(name_offset_word);
    let name_length_bytes = match attribute_buffer.get(8..12) {
        Some(name_length_bytes) => name_length_bytes,
        None => return Err(malformed_reply()),
    };
    let name_length_word: [u8; 4] = match name_length_bytes.try_into() {
        Ok(name_length_word) => name_length_word,
        Err(_) => return Err(malformed_reply()),
    };
    let name_data_length = u32::from_ne_bytes(name_length_word) as usize;
    if name_data_offset < 0 {
        return Err(malformed_reply());
    }
    let name_start_byte_index = 4usize.saturating_add(name_data_offset as usize);
    let name_end_byte_index = name_start_byte_index.saturating_add(name_data_length);
    if name_end_byte_index > reply_length {
        return Err(malformed_reply());
    }
    let mut stored_name_bytes = &attribute_buffer[name_start_byte_index..name_end_byte_index];
    if stored_name_bytes.last() == Some(&0) {
        stored_name_bytes = &stored_name_bytes[..stored_name_bytes.len() - 1];
    }
    if stored_name_bytes == requested_name.as_bytes() {
        Ok(())
    } else {
        Err(FileServiceRefusal::NotFound)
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

/// Confirm that `requested_name` in `parent_path` is the stored name,
/// on a Unix disk that is not macOS. The first look reaches the entry.
/// A case-swapped look at the same entry proves the folder ignores
/// case, and a directory scan for the exact name decides.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands under the
/// exact stored name.
#[cfg(all(unix, not(target_os = "macos")))]
fn check_stored_name(parent_path: &Path, requested_name: &str) -> Result<(), FileServiceRefusal> {
    use std::os::unix::fs::MetadataExt;
    let candidate_path = parent_path.join(requested_name);
    let requested_metadata =
        std::fs::symlink_metadata(&candidate_path).map_err(map_io_error_to_refusal)?;
    let swapped_name = case_probe_name(requested_name);
    if swapped_name == requested_name {
        return Ok(());
    }
    let swapped_metadata = match std::fs::symlink_metadata(parent_path.join(&swapped_name)) {
        Ok(swapped_metadata) => swapped_metadata,
        Err(_) => return Ok(()),
    };
    if swapped_metadata.dev() != requested_metadata.dev()
        || swapped_metadata.ino() != requested_metadata.ino()
    {
        return Ok(());
    }
    let folder_entries = std::fs::read_dir(parent_path).map_err(map_io_error_to_refusal)?;
    for folder_entry in folder_entries {
        let folder_entry = folder_entry.map_err(map_io_error_to_refusal)?;
        if folder_entry.file_name() == requested_name {
            return Ok(());
        }
    }
    Err(FileServiceRefusal::NotFound)
}

/// The probe name for one requested name: the whole name upper-cased,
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

/// Confirm that `requested_name` in `parent_path` is the stored name,
/// on Windows. `FindFirstFileExW` with `FindExInfoBasic` answers the
/// stored name in `cFileName`.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands under the
/// exact stored name.
#[cfg(windows)]
fn check_stored_name(parent_path: &Path, requested_name: &str) -> Result<(), FileServiceRefusal> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
        FIND_FIRST_EX_CASE_SENSITIVE, WIN32_FIND_DATAW,
    };
    let candidate_path = parent_path.join(requested_name);
    let candidate_wide: Vec<u16> = candidate_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut find_data = WIN32_FIND_DATAW::default();
    // SAFETY: `candidate_wide` is NUL-terminated and outlives the call.
    // `find_data` is writable storage of the structure the level names.
    // The search filter pointer stays null, as every search operation
    // here needs none.
    let find_handle = unsafe {
        FindFirstFileExW(
            candidate_wide.as_ptr(),
            FindExInfoBasic,
            (&raw mut find_data).cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_CASE_SENSITIVE,
        )
    };
    if find_handle == INVALID_HANDLE_VALUE {
        let find_error = io::Error::last_os_error();
        return Err(match find_error.raw_os_error() {
            Some(2 | 3) => FileServiceRefusal::NotFound,
            _ => FileServiceRefusal::IoError {
                error_detail: find_error.to_string(),
            },
        });
    }
    let stored_name_length = find_data
        .cFileName
        .iter()
        .position(|name_character| *name_character == 0)
        .unwrap_or(find_data.cFileName.len());
    let stored_name = std::ffi::OsString::from_wide(&find_data.cFileName[..stored_name_length]);
    // SAFETY: `find_handle` is the search handle the call above handed
    // back, and it closes exactly once here.
    unsafe {
        FindClose(find_handle);
    }
    match stored_name.to_str() {
        Some(stored_name) if stored_name == requested_name => Ok(()),
        _ => Err(FileServiceRefusal::NotFound),
    }
}

/// Look at the entry at `path` without following a link there.
///
/// # Errors
/// The mapped refusal of the look failure.
fn look_at_entry(path: &Path) -> Result<std::fs::Metadata, FileServiceRefusal> {
    std::fs::symlink_metadata(path).map_err(map_io_error_to_refusal)
}

/// The kind of one entry, from its own metadata. A link names itself.
fn entry_kind_of(metadata: &std::fs::Metadata) -> FileEntryKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        FileEntryKind::SymbolicLink
    } else if file_type.is_dir() {
        FileEntryKind::Directory
    } else if file_type.is_file() {
        FileEntryKind::RegularFile
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if file_type.is_socket() {
                FileEntryKind::Socket
            } else if file_type.is_fifo() {
                FileEntryKind::Fifo
            } else if file_type.is_block_device() || file_type.is_char_device() {
                FileEntryKind::Device
            } else {
                FileEntryKind::Other
            }
        }
        #[cfg(not(unix))]
        {
            FileEntryKind::Other
        }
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

/// The mode an answer carries for one kind and raw mode. A socket, a
/// FIFO and a device carry no read or write bit.
fn answered_unix_mode(entry_kind: FileEntryKind, raw_mode: u32) -> u32 {
    if matches!(
        entry_kind,
        FileEntryKind::Socket | FileEntryKind::Fifo | FileEntryKind::Device
    ) {
        raw_mode & !0o666
    } else {
        raw_mode
    }
}

/// The permission bits one entry carries, from its metadata.
fn raw_unix_mode_of_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mode() & 0o7777
    }
    #[cfg(windows)]
    {
        if metadata.permissions().readonly() {
            0o444
        } else {
            0o666
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        0
    }
}

/// The modified time of one entry as nanoseconds since the Unix epoch.
/// A time before the epoch reads as zero.
fn modified_time_unix_ns(metadata: &std::fs::Metadata) -> u64 {
    match metadata.modified() {
        Ok(modified_time) => match modified_time.duration_since(std::time::UNIX_EPOCH) {
            Ok(elapsed) => u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
            Err(_) => 0,
        },
        Err(_) => 0,
    }
}

/// The version string of one entry, from its metadata. Unix only.
#[cfg(unix)]
fn format_file_version_of_metadata(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "unix:{}:{}:{}:{}:{}:{}:{}",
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
    format!("{}:{}", metadata.dev(), metadata.ino())
}

/// The identity and version of one Windows entry, from an open handle.
#[cfg(windows)]
struct SingleEntryIdentity {
    identity_key: String,
    formatted_version: String,
}

/// Open `path` itself with attributes-only access. Windows only. The
/// handle shares read, write and delete, so an entry another program
/// holds open still answers.
#[cfg(windows)]
fn open_attributes_only(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// The volume serial number and file id of the entry an open Windows
/// file holds.
#[cfg(windows)]
fn get_file_id_info(
    opened_file: &File,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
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
    if is_id_read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(id_info)
}

/// The identity of the entry an open Windows file holds.
#[cfg(windows)]
fn windows_identity_of_file(opened_file: &File) -> io::Result<SingleEntryIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };
    let file_length_bytes = opened_file.metadata()?.len();
    let id_info = get_file_id_info(opened_file)?;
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
    let file_id_hex: String = id_info
        .FileId
        .Identifier
        .iter()
        .map(|identifier_byte| format!("{identifier_byte:02x}"))
        .collect();
    let identity_key = format!("{}:{file_id_hex}", id_info.VolumeSerialNumber);
    let formatted_version = format!(
        "windows:{}:{file_id_hex}:{}:{}:{file_length_bytes}",
        id_info.VolumeSerialNumber, basic_info.LastWriteTime, basic_info.ChangeTime
    );
    Ok(SingleEntryIdentity {
        identity_key,
        formatted_version,
    })
}

/// The version string of one Windows entry, from an attributes-only
/// open of the entry itself.
///
/// # Errors
/// The mapped refusal of the open or identity failure.
#[cfg(windows)]
fn windows_file_version_at_path(path: &Path) -> Result<String, FileServiceRefusal> {
    let opened_file = open_attributes_only(path).map_err(map_io_error_to_refusal)?;
    let identity = windows_identity_of_file(&opened_file).map_err(map_io_error_to_refusal)?;
    Ok(identity.formatted_version)
}

/// The attributes of the entry at `resolved_path`, from metadata
/// already read.
///
/// # Errors
/// The mapped refusal of an identity failure on Windows.
fn attributes_of_entry(
    resolved_path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<FileServiceAttributes, FileServiceRefusal> {
    let entry_kind = entry_kind_of(metadata);
    let file_version = version_of_entry(resolved_path, metadata)?;
    Ok(FileServiceAttributes {
        entry_kind,
        file_length_bytes: answered_file_length(entry_kind, metadata.len()),
        file_version,
        unix_mode: answered_unix_mode(entry_kind, raw_unix_mode_of_metadata(metadata)),
        modified_time_unix_ns: modified_time_unix_ns(metadata),
    })
}

/// The version string of one entry.
fn version_of_entry(
    resolved_path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<String, FileServiceRefusal> {
    #[cfg(unix)]
    {
        let _ = resolved_path;
        Ok(format_file_version_of_metadata(metadata))
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        windows_file_version_at_path(resolved_path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (resolved_path, metadata);
        Err(FileServiceRefusal::IoError {
            error_detail: "no file version on this platform".to_string(),
        })
    }
}

/// The stored name of the entry at `path_names`, and its attributes.
///
/// # Errors
/// [`FileServiceRefusal::NotFound`] when no entry stands at the path
/// under the exact stored names.
fn read_entry_attributes(
    path_names: &[String],
) -> Result<(String, FileServiceAttributes), FileServiceRefusal> {
    let resolved = resolve_stored_path(path_names)?;
    let metadata = look_at_entry(&resolved.path)?;
    let attributes = attributes_of_entry(&resolved.path, &metadata)?;
    let entry_name = match resolved.stored_path_names.last() {
        Some(stored_name) => stored_name.clone(),
        None => String::new(),
    };
    Ok((entry_name, attributes))
}

/// One outcome of reading one folder entry.
enum FolderEntryOutcome {
    /// One entry, with its attributes.
    Entry(FileServiceEntry),
    /// One name the wire cannot carry, or whose attributes cannot be
    /// read, in lossy UTF-8. The entry itself is skipped.
    Unrepresentable(String),
}

/// Iterates one folder's entries without pooling the folder. Each entry
/// is looked at once.
enum FolderEntryIterator {
    #[cfg(unix)]
    Unix(std::fs::ReadDir),
    #[cfg(windows)]
    Windows(WindowsFolderEntries),
    #[cfg(not(any(unix, windows)))]
    Unsupported,
}

/// Open the entry iterator of the folder at `folder_path`.
///
/// # Errors
/// The mapped refusal of the open failure.
fn open_folder_entry_iterator(
    folder_path: &Path,
) -> Result<FolderEntryIterator, FileServiceRefusal> {
    #[cfg(unix)]
    {
        let read_dir = std::fs::read_dir(folder_path).map_err(map_io_error_to_refusal)?;
        Ok(FolderEntryIterator::Unix(read_dir))
    }
    #[cfg(windows)]
    {
        Ok(FolderEntryIterator::Windows(WindowsFolderEntries::open(
            folder_path,
        )?))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = folder_path;
        Err(FileServiceRefusal::IoError {
            error_detail: "no folder listing on this platform".to_string(),
        })
    }
}

impl Iterator for FolderEntryIterator {
    type Item = Result<FolderEntryOutcome, FileServiceRefusal>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            #[cfg(unix)]
            FolderEntryIterator::Unix(read_dir) => unix_next_folder_entry(read_dir),
            #[cfg(windows)]
            FolderEntryIterator::Windows(windows_entries) => windows_entries.next_entry(),
            #[cfg(not(any(unix, windows)))]
            FolderEntryIterator::Unsupported => None,
        }
    }
}

/// The next entry of one Unix folder. `DirEntry::metadata` looks at the
/// entry itself and follows no link.
///
/// An entry that vanishes before its look is skipped here. An entry
/// whose look fails for another reason, and an entry whose name is not
/// valid UTF-8, answer `Unrepresentable` in lossy UTF-8.
#[cfg(unix)]
fn unix_next_folder_entry(
    read_dir: &mut std::fs::ReadDir,
) -> Option<Result<FolderEntryOutcome, FileServiceRefusal>> {
    loop {
        let folder_entry = read_dir.next()?;
        let folder_entry = match folder_entry {
            Ok(folder_entry) => folder_entry,
            Err(read_error) => return Some(Err(map_io_error_to_refusal(read_error))),
        };
        let entry_name_os = folder_entry.file_name();
        let Some(entry_name) = entry_name_os.to_str().map(str::to_string) else {
            return Some(Ok(FolderEntryOutcome::Unrepresentable(
                entry_name_os.to_string_lossy().into_owned(),
            )));
        };
        let entry_metadata = match folder_entry.metadata() {
            Ok(entry_metadata) => entry_metadata,
            Err(look_error) if look_error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                return Some(Ok(FolderEntryOutcome::Unrepresentable(
                    entry_name_os.to_string_lossy().into_owned(),
                )));
            }
        };
        let entry_kind = entry_kind_of(&entry_metadata);
        return Some(Ok(FolderEntryOutcome::Entry(FileServiceEntry {
            entry_name,
            attributes: FileServiceAttributes {
                entry_kind,
                file_length_bytes: answered_file_length(entry_kind, entry_metadata.len()),
                file_version: format_file_version_of_metadata(&entry_metadata),
                unix_mode: answered_unix_mode(
                    entry_kind,
                    raw_unix_mode_of_metadata(&entry_metadata),
                ),
                modified_time_unix_ns: modified_time_unix_ns(&entry_metadata),
            },
        })));
    }
}

/// The Windows folder entry iterator. Entries come from
/// `GetFileInformationByHandleEx` with `FileIdExtdDirectoryInfo` on the
/// folder handle, one buffer at a time.
#[cfg(windows)]
struct WindowsFolderEntries {
    folder_file: File,
    volume_serial_number: u64,
    buffer: Vec<u8>,
    offset: usize,
    is_finished: bool,
}

#[cfg(windows)]
impl WindowsFolderEntries {
    /// Open the folder at `folder_path` for enumeration.
    ///
    /// # Errors
    /// The mapped refusal of the open or volume serial failure.
    fn open(folder_path: &Path) -> Result<WindowsFolderEntries, FileServiceRefusal> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let folder_file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(folder_path)
            .map_err(map_io_error_to_refusal)?;
        let volume_serial_number = get_file_id_info(&folder_file)
            .map_err(map_io_error_to_refusal)?
            .VolumeSerialNumber;
        Ok(WindowsFolderEntries {
            folder_file,
            volume_serial_number,
            buffer: Vec::new(),
            offset: 0,
            is_finished: false,
        })
    }

    /// The next entry, or `None` at the end of the folder. The `.` and
    /// `..` entries this enumeration yields for a non-root folder
    /// never stand in the answer: they are skipped here.
    fn next_entry(&mut self) -> Option<Result<FolderEntryOutcome, FileServiceRefusal>> {
        loop {
            if self.offset < self.buffer.len() {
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
            FileIdExtdDirectoryInfo, GetFileInformationByHandleEx,
        };
        if self.buffer.is_empty() {
            self.buffer.resize(64 * 1024, 0);
        }
        loop {
            // SAFETY: the folder handle is open for as long as
            // `folder_file` lives. The buffer is writable storage of
            // the size given.
            let read_result = unsafe {
                GetFileInformationByHandleEx(
                    self.folder_file.as_raw_handle(),
                    FileIdExtdDirectoryInfo,
                    self.buffer.as_mut_ptr().cast(),
                    self.buffer.len() as u32,
                )
            };
            if read_result != 0 {
                self.offset = 0;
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
                Some(234) if self.buffer.len() < 1024 * 1024 => {
                    self.buffer.resize(self.buffer.len() * 2, 0);
                }
                _ => return Err(map_io_error_to_refusal(read_error)),
            }
        }
    }

    /// Parse the entry at the current offset and advance past it.
    fn parse_entry_at_offset(&mut self) -> Result<FolderEntryOutcome, FileServiceRefusal> {
        // `FILE_ID_EXTD_DIR_INFO` layout, in bytes: NextEntryOffset 0,
        // FileIndex 4, CreationTime 8, LastAccessTime 16,
        // LastWriteTime 24, ChangeTime 32, EndOfFile 40,
        // AllocationSize 48, FileAttributes 56, FileNameLength 60,
        // EaSize 64, ReparsePointTag 68, FileId 72..88, FileName 88.
        const NEXT_ENTRY_OFFSET_BYTE_INDEX: usize = 0;
        const LAST_WRITE_TIME_BYTE_INDEX: usize = 24;
        const CHANGE_TIME_BYTE_INDEX: usize = 32;
        const END_OF_FILE_BYTE_INDEX: usize = 40;
        const FILE_ATTRIBUTES_BYTE_INDEX: usize = 56;
        const FILE_NAME_LENGTH_BYTE_INDEX: usize = 60;
        const FILE_ID_BYTE_INDEX: usize = 72;
        const FILE_NAME_BYTE_INDEX: usize = 88;
        let entry_bytes = &self.buffer[self.offset..];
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
        let last_write_time = read_i64(LAST_WRITE_TIME_BYTE_INDEX);
        let change_time = read_i64(CHANGE_TIME_BYTE_INDEX);
        let file_id_bytes = table_bytes(entry_bytes, FILE_ID_BYTE_INDEX, 16);
        let file_id_hex: String = file_id_bytes
            .iter()
            .map(|identifier_byte| format!("{identifier_byte:02x}"))
            .collect();
        let name_wide_characters: Vec<u16> =
            table_bytes(entry_bytes, FILE_NAME_BYTE_INDEX, file_name_length)
                .chunks_exact(2)
                .map(|character_bytes| u16::from_ne_bytes([character_bytes[0], character_bytes[1]]))
                .collect();
        if next_entry_offset == 0 {
            self.offset = self.buffer.len();
        } else {
            self.offset += next_entry_offset;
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
        let file_version = format!(
            "windows:{}:{file_id_hex}:{last_write_time}:{change_time}:{file_length_bytes}",
            self.volume_serial_number
        );
        let raw_mode = if file_attributes & 0x1 != 0 {
            0o444
        } else {
            0o666
        };
        Ok(FolderEntryOutcome::Entry(FileServiceEntry {
            entry_name,
            attributes: FileServiceAttributes {
                entry_kind,
                file_length_bytes: answered_file_length(entry_kind, file_length_bytes),
                file_version,
                unix_mode: answered_unix_mode(entry_kind, raw_mode),
                modified_time_unix_ns: file_time_ticks_to_unix_ns(last_write_time),
            },
        }))
    }
}

/// One FILETIME tick count (100-nanosecond intervals since 1601) as
/// nanoseconds since the Unix epoch. Windows only.
#[cfg(windows)]
fn file_time_ticks_to_unix_ns(file_time_ticks: i64) -> u64 {
    const UNIX_EPOCH_IN_FILE_TIME_TICKS: i64 = 116_444_736_000_000_000;
    let unix_time_ticks = file_time_ticks.saturating_sub(UNIX_EPOCH_IN_FILE_TIME_TICKS);
    if unix_time_ticks <= 0 {
        0
    } else {
        (unix_time_ticks as u64).saturating_mul(100)
    }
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
/// read, complete whatever its size. Each subfolder joins the answer
/// only when its whole listing fits in what is left of the subtree cap.
/// The root never carries a subtree.
///
/// # Behaviour by state
/// - The path names no folder: `NotFolder`, before any record.
/// - A subfolder cannot be opened or fits not: it is absent from the
///   answer. Its own first listing answers for it.
fn serve_list_folder_call(
    server: &FileServiceCallServer,
    path_names: &[String],
    stream_socket: &mut StreamSocket,
) -> ListServeOutcome {
    let resolved = match resolve_stored_path(path_names) {
        Ok(resolved) => resolved,
        Err(refusal) => return ListServeOutcome::Refused(refusal),
    };
    let metadata = match look_at_entry(&resolved.path) {
        Ok(metadata) => metadata,
        Err(refusal) => return ListServeOutcome::Refused(refusal),
    };
    if entry_kind_of(&metadata) != FileEntryKind::Directory {
        return ListServeOutcome::Refused(FileServiceRefusal::NotFolder);
    }
    let folder_path_names = resolved.stored_path_names.clone();
    let should_include_subtree = !is_root_path_names(&folder_path_names)
        && server.was_listed_recently(&parent_path_names(&folder_path_names));
    let mut answered_entry_count: usize = 0;
    let requested_subfolders = match stream_one_folder(
        stream_socket,
        &folder_path_names,
        &resolved.path,
        &mut answered_entry_count,
    ) {
        Ok(subfolder_paths) => subfolder_paths,
        Err(StreamFolderError::StreamEnded) => return ListServeOutcome::StreamEnded,
        Err(StreamFolderError::Refused(refusal)) => {
            return ListServeOutcome::Refused(refusal);
        }
    };
    server.record_listings(std::slice::from_ref(&folder_path_names));
    if should_include_subtree {
        let mut folders_to_list: VecDeque<(Vec<String>, PathBuf)> = VecDeque::new();
        let mut folders_seen: HashSet<Vec<String>> = HashSet::new();
        for subfolder_path in requested_subfolders {
            if folders_seen.insert(subfolder_path.0.clone()) {
                folders_to_list.push_back(subfolder_path);
            }
        }
        folders_seen.insert(folder_path_names.clone());
        while let Some((subfolder_path_names, subfolder_path)) = folders_to_list.pop_front() {
            let remaining_entry_count =
                MAX_SUBTREE_ENTRY_COUNT.saturating_sub(answered_entry_count);
            if remaining_entry_count == 0 {
                break;
            }
            let collected = match collect_one_folder(
                &subfolder_path_names,
                &subfolder_path,
                remaining_entry_count,
            ) {
                Ok(collected) => collected,
                Err(_) => continue,
            };
            let Some(collected_folder) = collected else {
                continue;
            };
            let CollectedFolder {
                entries: subfolder_entries,
                unrepresentable_entry_names: unrepresentable_names,
                subfolder_path_name_lists: sub_subfolders,
            } = collected_folder;
            let subfolder_entry_count = subfolder_entries.len();
            for entries_chunk in subfolder_entries.chunks(MAX_FOLDER_ENTRIES_PER_RECORD) {
                if write_answer(
                    stream_socket,
                    &FileServiceAnswer::FolderEntries {
                        folder_path_names: subfolder_path_names.clone(),
                        entries: entries_chunk.to_vec(),
                    },
                )
                .is_err()
                {
                    return ListServeOutcome::StreamEnded;
                }
            }
            if write_answer(
                stream_socket,
                &FileServiceAnswer::FolderListed {
                    folder_path_names: subfolder_path_names.clone(),
                    has_change_watch: false,
                    unrepresentable_entry_names: unrepresentable_names,
                },
            )
            .is_err()
            {
                return ListServeOutcome::StreamEnded;
            }
            answered_entry_count += subfolder_entry_count;
            server.record_listings(std::slice::from_ref(&subfolder_path_names));
            for sub_subfolder_path in sub_subfolders {
                if folders_seen.insert(sub_subfolder_path.0.clone()) {
                    folders_to_list.push_back(sub_subfolder_path);
                }
            }
        }
    }
    match write_answer(stream_socket, &FileServiceAnswer::ListingEnd) {
        Ok(()) => ListServeOutcome::Answered,
        Err(_) => ListServeOutcome::StreamEnded,
    }
}

/// How streaming one folder ended before its `FolderListed` record.
enum StreamFolderError {
    /// The folder could not be opened. No record stands written.
    Refused(FileServiceRefusal),
    /// The stream ends here: a write failed, or the entry iterator
    /// failed. No `FolderListed` and no `ListingEnd` follow. The
    /// viewer reads the ending as a failed call.
    StreamEnded,
}

/// Stream the requested folder: its entries in read order, chunked at
/// the record cap, then its `FolderListed` record. Returns the stored
/// paths of its subfolders in read order.
fn stream_one_folder(
    stream_socket: &mut StreamSocket,
    folder_path_names: &[String],
    folder_path: &Path,
    answered_entry_count: &mut usize,
) -> Result<Vec<(Vec<String>, PathBuf)>, StreamFolderError> {
    let entry_iterator =
        open_folder_entry_iterator(folder_path).map_err(StreamFolderError::Refused)?;
    stream_folder_entries(
        stream_socket,
        folder_path_names,
        folder_path,
        entry_iterator,
        answered_entry_count,
    )
}

/// Stream one folder's entries from `entry_iterator`. An iterator
/// error ends the stream at once: entries already written stand, the
/// open chunk is dropped, and no `FolderListed` follows.
fn stream_folder_entries(
    stream_socket: &mut StreamSocket,
    folder_path_names: &[String],
    folder_path: &Path,
    entry_iterator: impl Iterator<Item = Result<FolderEntryOutcome, FileServiceRefusal>>,
    answered_entry_count: &mut usize,
) -> Result<Vec<(Vec<String>, PathBuf)>, StreamFolderError> {
    let mut entries_chunk: Vec<FileServiceEntry> = Vec::new();
    let mut unrepresentable_entry_names: Vec<String> = Vec::new();
    let mut subfolder_paths: Vec<(Vec<String>, PathBuf)> = Vec::new();
    for entry_outcome in entry_iterator {
        let folder_entry_outcome = match entry_outcome {
            Ok(folder_entry_outcome) => folder_entry_outcome,
            Err(_) => return Err(StreamFolderError::StreamEnded),
        };
        match folder_entry_outcome {
            FolderEntryOutcome::Entry(folder_entry) => {
                if folder_entry.attributes.entry_kind == FileEntryKind::Directory {
                    let mut subfolder_path_names = folder_path_names.to_vec();
                    subfolder_path_names.push(folder_entry.entry_name.clone());
                    let subfolder_path = folder_path.join(&folder_entry.entry_name);
                    subfolder_paths.push((subfolder_path_names, subfolder_path));
                }
                entries_chunk.push(folder_entry);
                *answered_entry_count += 1;
                if entries_chunk.len() >= MAX_FOLDER_ENTRIES_PER_RECORD {
                    let full_chunk = std::mem::take(&mut entries_chunk);
                    write_answer(
                        stream_socket,
                        &FileServiceAnswer::FolderEntries {
                            folder_path_names: folder_path_names.to_vec(),
                            entries: full_chunk,
                        },
                    )
                    .map_err(|_| StreamFolderError::StreamEnded)?;
                }
            }
            FolderEntryOutcome::Unrepresentable(unrepresentable_name) => {
                unrepresentable_entry_names.push(unrepresentable_name);
            }
        }
    }
    if !entries_chunk.is_empty() {
        write_answer(
            stream_socket,
            &FileServiceAnswer::FolderEntries {
                folder_path_names: folder_path_names.to_vec(),
                entries: entries_chunk,
            },
        )
        .map_err(|_| StreamFolderError::StreamEnded)?;
    }
    write_answer(
        stream_socket,
        &FileServiceAnswer::FolderListed {
            folder_path_names: folder_path_names.to_vec(),
            has_change_watch: false,
            unrepresentable_entry_names,
        },
    )
    .map_err(|_| StreamFolderError::StreamEnded)?;
    Ok(subfolder_paths)
}

/// One subfolder read whole for a subtree answer.
struct CollectedFolder {
    /// The folder's entries, in read order.
    entries: Vec<FileServiceEntry>,
    /// The names the wire cannot carry, in read order.
    unrepresentable_entry_names: Vec<String>,
    /// The stored paths of the folder's subfolders, in read order.
    subfolder_path_name_lists: Vec<(Vec<String>, PathBuf)>,
}

/// Read one subfolder whole, holding at most `entry_limit` entries.
/// Returns `None` when the folder holds more than the limit or cannot
/// be read whole.
fn collect_one_folder(
    folder_path_names: &[String],
    folder_path: &Path,
    entry_limit: usize,
) -> Result<Option<CollectedFolder>, FileServiceRefusal> {
    let mut entry_iterator = open_folder_entry_iterator(folder_path)?;
    let mut folder_entries: Vec<FileServiceEntry> = Vec::new();
    let mut unrepresentable_entry_names: Vec<String> = Vec::new();
    let mut subfolder_path_name_lists: Vec<(Vec<String>, PathBuf)> = Vec::new();
    for entry_outcome in &mut entry_iterator {
        match entry_outcome {
            Ok(FolderEntryOutcome::Entry(folder_entry)) => {
                if folder_entry.attributes.entry_kind == FileEntryKind::Directory {
                    let mut subfolder_path_names = folder_path_names.to_vec();
                    subfolder_path_names.push(folder_entry.entry_name.clone());
                    let subfolder_path = folder_path.join(&folder_entry.entry_name);
                    subfolder_path_name_lists.push((subfolder_path_names, subfolder_path));
                }
                folder_entries.push(folder_entry);
                if folder_entries.len() > entry_limit {
                    return Ok(None);
                }
            }
            Ok(FolderEntryOutcome::Unrepresentable(unrepresentable_name)) => {
                unrepresentable_entry_names.push(unrepresentable_name);
            }
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(CollectedFolder {
        entries: folder_entries,
        unrepresentable_entry_names,
        subfolder_path_name_lists,
    }))
}

/// How one byte range call ended on the serving side.
enum RangeServeOutcome {
    /// Head, bytes and trailer stand written.
    Answered,
    /// The call was refused before the head record. The refusal record
    /// follows.
    Refused(FileServiceRefusal),
    /// The head record stands written and the stream ends here. No
    /// refusal record follows a head record.
    StreamEnded,
}

/// Serve one byte range call: head record, raw bytes, trailer record.
fn serve_read_range_call(
    path_names: &[String],
    start_offset_byte_count: u64,
    byte_count: u64,
    stream_socket: &mut StreamSocket,
) -> RangeServeOutcome {
    let resolved = match resolve_stored_path(path_names) {
        Ok(resolved) => resolved,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    let metadata = match look_at_entry(&resolved.path) {
        Ok(metadata) => metadata,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    if entry_kind_of(&metadata) != FileEntryKind::RegularFile {
        return RangeServeOutcome::Refused(FileServiceRefusal::NotRegularFile);
    }
    let expected_identity_key = match identity_key_of_entry(&resolved.path, &metadata) {
        Ok(identity_key) => identity_key,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    let (mut opened_file, opened_metadata) =
        match open_verified_regular_file(&resolved.path, &expected_identity_key) {
            Ok(opened) => opened,
            Err(refusal) => return RangeServeOutcome::Refused(refusal),
        };
    let opened_version = match version_of_opened_entry(&opened_file, &opened_metadata) {
        Ok(version) => version,
        Err(refusal) => return RangeServeOutcome::Refused(refusal),
    };
    let file_length_bytes = opened_metadata.len();
    let announced_byte_count =
        byte_count.min(file_length_bytes.saturating_sub(start_offset_byte_count));
    if write_answer(
        stream_socket,
        &FileServiceAnswer::RangeHead {
            file_version: opened_version,
            byte_count: announced_byte_count,
        },
    )
    .is_err()
    {
        return RangeServeOutcome::StreamEnded;
    }
    let trailer_file_version = match copy_range_to_writer(
        &mut opened_file,
        start_offset_byte_count,
        announced_byte_count,
        stream_socket,
    ) {
        Ok(trailer_file_version) => trailer_file_version,
        Err(_) => return RangeServeOutcome::StreamEnded,
    };
    if write_answer(
        stream_socket,
        &FileServiceAnswer::RangeTrailer {
            file_version: trailer_file_version,
        },
    )
    .is_err()
    {
        return RangeServeOutcome::StreamEnded;
    }
    RangeServeOutcome::Answered
}

/// The identity key of one entry.
fn identity_key_of_entry(
    resolved_path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<String, FileServiceRefusal> {
    #[cfg(unix)]
    {
        let _ = resolved_path;
        Ok(identity_key_of_metadata(metadata))
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        let opened_file = open_attributes_only(resolved_path).map_err(map_io_error_to_refusal)?;
        let identity = windows_identity_of_file(&opened_file).map_err(map_io_error_to_refusal)?;
        Ok(identity.identity_key)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (resolved_path, metadata);
        Err(FileServiceRefusal::IoError {
            error_detail: "no file identity on this platform".to_string(),
        })
    }
}

/// The version string of the entry an open file holds.
/// The version string of one opened entry, from the metadata the
/// verified open already read. Unix reads it from that metadata.
/// Windows reads it from the open handle.
fn version_of_opened_entry(
    opened_file: &File,
    opened_metadata: &std::fs::Metadata,
) -> Result<String, FileServiceRefusal> {
    #[cfg(unix)]
    {
        let _ = opened_file;
        Ok(format_file_version_of_metadata(opened_metadata))
    }
    #[cfg(windows)]
    {
        let _ = opened_metadata;
        let identity = windows_identity_of_file(opened_file).map_err(map_io_error_to_refusal)?;
        Ok(identity.formatted_version)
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
        let identity = windows_identity_of_file(opened_file).map_err(map_io_error_to_refusal)?;
        Ok(identity.formatted_version)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = opened_file;
        Err(FileServiceRefusal::IoError {
            error_detail: "no file version on this platform".to_string(),
        })
    }
}

/// Copy `announced_byte_count` bytes of `opened_file` to `writer`, from
/// the offset. Returns the version after the copy.
///
/// A read that ends before the announced count pads the rest of the
/// count with zero bytes, then the caller writes the trailer. The
/// trailer carries the version read after the copy. It differs from
/// the head version when the length changed.
///
/// # Errors
/// The mapped refusal of a seek, read, write or identity failure. A
/// read error ends the copy here: the caller ends the stream with no
/// trailer.
fn copy_range_to_writer(
    opened_file: &mut File,
    start_offset_byte_count: u64,
    announced_byte_count: u64,
    writer: &mut impl Write,
) -> Result<String, FileServiceRefusal> {
    opened_file
        .seek(SeekFrom::Start(start_offset_byte_count))
        .map_err(map_io_error_to_refusal)?;
    let mut remaining_byte_count = announced_byte_count;
    let mut transfer_buffer = [0u8; 64 * 1024];
    while remaining_byte_count > 0 {
        let wanted_byte_count =
            usize::try_from(remaining_byte_count.min(transfer_buffer.len() as u64))
                .unwrap_or(transfer_buffer.len());
        let read_byte_count = opened_file
            .read(&mut transfer_buffer[..wanted_byte_count])
            .map_err(map_io_error_to_refusal)?;
        if read_byte_count == 0 {
            let zero_chunk = [0u8; 8192];
            while remaining_byte_count > 0 {
                let padding_byte_count =
                    usize::try_from(remaining_byte_count.min(zero_chunk.len() as u64))
                        .unwrap_or(zero_chunk.len());
                writer
                    .write_all(&zero_chunk[..padding_byte_count])
                    .map_err(map_io_error_to_refusal)?;
                remaining_byte_count -= padding_byte_count as u64;
            }
            break;
        }
        writer
            .write_all(&transfer_buffer[..read_byte_count])
            .map_err(map_io_error_to_refusal)?;
        remaining_byte_count -= read_byte_count as u64;
    }
    file_version_of_opened_file(opened_file)
}

/// The contained target names of the link at `path_names`.
///
/// # Errors
/// [`FileServiceRefusal::NotLink`] when the path names no link.
fn read_link_target_names(
    path_names: &[String],
) -> Result<Option<Vec<String>>, FileServiceRefusal> {
    let resolved = resolve_stored_path(path_names)?;
    let metadata = look_at_entry(&resolved.path)?;
    if entry_kind_of(&metadata) != FileEntryKind::SymbolicLink {
        return Err(FileServiceRefusal::NotLink);
    }
    let raw_target_path = std::fs::read_link(&resolved.path).map_err(map_io_error_to_refusal)?;
    let Some(raw_link_target) = raw_link_target_of(&raw_target_path) else {
        return Ok(None);
    };
    let link_parent_path_names = parent_path_names(&resolved.stored_path_names);
    Ok(contain_link_target_names(
        &link_parent_path_names,
        &raw_link_target,
        has_drive_roots(),
    ))
}

/// Open `path` as a regular file, without following a link at `path`,
/// and verify the opened file is the entry `expected_identity_key`
/// named.
///
/// # Errors
/// [`FileServiceRefusal::Changed`] when the opened file is not the
/// named entry or not a regular file.
fn open_verified_regular_file(
    path: &Path,
    expected_identity_key: &str,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    #[cfg(unix)]
    {
        unix_open_verified_regular_file(path, expected_identity_key)
    }
    #[cfg(windows)]
    {
        windows_open_verified_regular_file(path, expected_identity_key)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, expected_identity_key);
        Err(FileServiceRefusal::IoError {
            error_detail: "no file open on this platform".to_string(),
        })
    }
}

/// The Unix no-follow open. On Linux the first open takes an `O_PATH`
/// descriptor and a second open through `/proc/self/fd` reads the
/// named file itself.
#[cfg(unix)]
fn unix_open_verified_regular_file(
    path: &Path,
    expected_identity_key: &str,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "linux")]
    let open_flags =
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let open_flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    let first_opened_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(open_flags)
        .open(path)
        .map_err(map_unix_open_error)?;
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
        use std::os::unix::io::AsRawFd;
        let proc_fd_path = format!("/proc/self/fd/{}", first_opened_file.as_raw_fd());
        // Opens the `/proc/self/fd` link of the `O_PATH` descriptor,
        // which names the file that descriptor holds. The identity check
        // after the open compares that file with the expected identity.
        let reading_file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
            .open(proc_fd_path)
            .map_err(map_unix_open_error)?;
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

/// Map one Unix open failure to its refusal.
#[cfg(unix)]
fn map_unix_open_error(open_error: io::Error) -> FileServiceRefusal {
    match open_error.raw_os_error() {
        Some(libc::ELOOP) => FileServiceRefusal::Changed,
        Some(libc::ENOENT) => FileServiceRefusal::NotFound,
        Some(libc::EACCES | libc::EPERM) => FileServiceRefusal::PermissionDenied,
        _ => map_io_error_to_refusal(open_error),
    }
}

/// The Windows no-follow open for reading: the link itself opens, read
/// access stands, sharing is read, write and delete, and the identity
/// must stand equal to the named entry's.
#[cfg(windows)]
fn windows_open_verified_regular_file(
    path: &Path,
    expected_identity_key: &str,
) -> Result<(File, std::fs::Metadata), FileServiceRefusal> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let opened_file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(map_windows_open_error)?;
    let opened_identity =
        windows_identity_of_file(&opened_file).map_err(map_io_error_to_refusal)?;
    let opened_metadata = opened_file.metadata().map_err(map_io_error_to_refusal)?;
    if opened_identity.identity_key != expected_identity_key
        || entry_kind_of(&opened_metadata) != FileEntryKind::RegularFile
    {
        return Err(FileServiceRefusal::Changed);
    }
    Ok((opened_file, opened_metadata))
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
    let target_text = target_path.to_string_lossy();
    let stripped_path;
    let effective_path: &Path = match target_text.strip_prefix("\\??\\") {
        Some(without_prefix) => {
            stripped_path = PathBuf::from(without_prefix);
            &stripped_path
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
        Some(drive_letter) => RawLinkTargetKind::AbsoluteFromDrive { drive_letter },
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
/// - A relative target resolves against the parent names. A `..` that
///   would climb above the root is dropped.
/// - An absolute target resolves from its root, then relocates against
///   the parent names. A target on another drive climbs to the session
///   folder root first.
/// - A UNC target answers `None`.
fn contain_link_target_names(
    link_parent_path_names: &[String],
    raw_link_target: &RawLinkTarget,
    has_drive_roots: bool,
) -> Option<Vec<String>> {
    if raw_link_target.kind == RawLinkTargetKind::Unc {
        return None;
    }
    let parent_drive_letter = if has_drive_roots {
        let first_name = link_parent_path_names.first()?;
        let mut first_name_chars = first_name.chars();
        let drive_letter = first_name_chars.next()?;
        if first_name_chars.next().is_some() || !drive_letter.is_ascii_alphabetic() {
            return None;
        }
        Some(drive_letter.to_ascii_uppercase())
    } else {
        None
    };
    let target_names_from_root: Vec<String> = match raw_link_target.kind {
        RawLinkTargetKind::Unc => return None,
        RawLinkTargetKind::Relative => resolve_relative_names(
            link_parent_path_names,
            &raw_link_target.names,
            has_drive_roots,
        ),
        RawLinkTargetKind::AbsoluteFromRoot => resolve_from_root_names(&raw_link_target.names),
        RawLinkTargetKind::AbsoluteFromDrive { drive_letter } => {
            if !has_drive_roots {
                return None;
            }
            let mut resolved_names = vec![drive_letter.to_ascii_uppercase().to_string()];
            resolved_names.extend(resolve_from_root_names(&raw_link_target.names));
            resolved_names
        }
        RawLinkTargetKind::RootRelativeToLinkDrive => {
            if !has_drive_roots {
                return None;
            }
            let mut resolved_names = vec![parent_drive_letter?.to_string()];
            resolved_names.extend(resolve_from_root_names(&raw_link_target.names));
            resolved_names
        }
    };
    Some(make_relative_to_parent(
        link_parent_path_names,
        &target_names_from_root,
        has_drive_roots,
    ))
}

/// Resolve a relative target's names against the parent names. A `..`
/// at the floor is dropped. The floor is the drive letter with drive
/// roots, and the root without.
fn resolve_relative_names(
    link_parent_path_names: &[String],
    raw_link_target_names: &[String],
    has_drive_roots: bool,
) -> Vec<String> {
    let floor_length = if has_drive_roots { 1 } else { 0 };
    let mut resolved_names: Vec<String> = link_parent_path_names.to_vec();
    for raw_name in raw_link_target_names {
        match raw_name.as_str() {
            "." => {}
            ".." => {
                if resolved_names.len() > floor_length {
                    resolved_names.pop();
                }
            }
            name => resolved_names.push(name.to_string()),
        }
    }
    resolved_names
}

/// Resolve names from a root. A `..` at the root is dropped.
fn resolve_from_root_names(raw_names: &[String]) -> Vec<String> {
    let mut resolved_names: Vec<String> = Vec::new();
    for raw_name in raw_names {
        match raw_name.as_str() {
            "." => {}
            ".." => {
                resolved_names.pop();
            }
            name => resolved_names.push(name.to_string()),
        }
    }
    resolved_names
}

/// Names that name `target_names_from_root` relative to the parent
/// names. With drive roots and a different drive, the climb reaches the
/// session folder root, which stands above every drive root.
fn make_relative_to_parent(
    link_parent_path_names: &[String],
    target_names_from_root: &[String],
    has_drive_roots: bool,
) -> Vec<String> {
    if has_drive_roots {
        let parent_drive = link_parent_path_names.first().map(String::as_str);
        let target_drive = target_names_from_root.first().map(String::as_str);
        let same_drive = match (parent_drive, target_drive) {
            (Some(parent_drive), Some(target_drive)) => {
                parent_drive.eq_ignore_ascii_case(target_drive)
            }
            _ => false,
        };
        if !same_drive {
            let mut relative_names = vec!["..".to_string(); link_parent_path_names.len()];
            relative_names.extend(target_names_from_root.iter().cloned());
            return relative_names;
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
    let mut relative_names =
        vec!["..".to_string(); link_parent_path_names.len() - common_prefix_length];
    relative_names.extend(
        target_names_from_root[common_prefix_length..]
            .iter()
            .cloned(),
    );
    relative_names
}

#[cfg(test)]
mod tests;
