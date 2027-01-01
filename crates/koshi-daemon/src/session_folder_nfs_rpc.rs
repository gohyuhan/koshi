//! NFSv3 protocol encoding, decoding, and call handling for a session folder.
//!
//! The macOS mount code in `session_folder_nfs` serves these replies on a Unix
//! socket.

use std::cell::Cell;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use koshi_ipc::file_service::{
    CreatedLinkTarget, EntryTime, EntryTimes, FileEntryKind, FileServiceAttributes,
    FileServiceRefusal,
};

use crate::session_folder::running_changes::run_without_change_wait;
use crate::session_folder::write_log::compute_unix_nanoseconds;
use crate::session_folder::{
    log_input_output_error, FoundEntry, SaveRefusalReason, SessionFolder, SessionFolderError,
    ROOT_ENTRY_ID,
};
use crate::session_folder_change_threads::ChangeThreads;

const RPC_VERSION: u32 = 2;
const NFS_PROGRAM: u32 = 100_003;
const MOUNT_PROGRAM: u32 = 100_005;
const NFS_VERSION: u32 = 3;
const MOUNT_VERSION: u32 = 3;

/// The procedure of each program that carries nothing. The system's NFS client
/// calls it as the system account to learn whether the server answers.
const NULL_PROCEDURE: u32 = 0;

const SYSTEM_ACCOUNT_USER_ID: u32 = 0;
/// The NFS procedures that the system account may call: `GETATTR`, `LOOKUP`,
/// `ACCESS` and `FSSTAT`. The macOS file event service runs as the system
/// account and reads the attributes of each changed file with them before it
/// tells an app about the change. No call here reads, lists or writes a file.
const SYSTEM_ACCOUNT_PROCEDURES: [u32; 4] = [1, 3, 4, 18];

/// The NFS procedures that change an entry on the server: `SETATTR`, `CREATE`,
/// `MKDIR`, `SYMLINK`, `REMOVE`, `RMDIR` and `RENAME`.
const CHANGE_PROCEDURES: [u32; 7] = [2, 8, 9, 10, 12, 13, 14];

const NFS3_OK: u32 = 0;
const NFS3ERR_PERM: u32 = 1;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_FBIG: u32 = 27;

/// The name of each NFSv3 procedure, at its number.
const NFS_PROCEDURE_NAMES: [&str; 22] = [
    "null",
    "getattr",
    "setattr",
    "lookup",
    "access",
    "readlink",
    "read",
    "write",
    "create",
    "mkdir",
    "symlink",
    "mknod",
    "remove",
    "rmdir",
    "rename",
    "link",
    "readdir",
    "readdirplus",
    "fsstat",
    "fsinfo",
    "pathconf",
    "commit",
];

thread_local! {
    /// The name of the NFS procedure that this thread answers.
    static CURRENT_NFS_PROCEDURE: Cell<&'static str> = const { Cell::new("unknown") };
}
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
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_NOT_SYNC: u32 = 10002;
const NFS3ERR_JUKEBOX: u32 = 10008;
/// The macOS error number `ENOTSUP`, "Operation not supported". The macOS NFS
/// client gives an app a status below 1000 as its error number. It gives
/// `EIO` for the status `NFS3ERR_NOTSUPP` (10004).
const MACOS_ENOTSUP: u32 = 45;
/// The macOS error number `EHOSTDOWN`, "Host is down".
const MACOS_EHOSTDOWN: u32 = 64;

const ACCESS3_READ: u32 = 0x01;
const ACCESS3_LOOKUP: u32 = 0x02;
const ACCESS3_MODIFY: u32 = 0x04;
const ACCESS3_EXTEND: u32 = 0x08;
const ACCESS3_DELETE: u32 = 0x10;
const ACCESS3_EXECUTE: u32 = 0x20;

pub(crate) const MAX_RECORD_BYTE_COUNT: usize = 4 * 1024 * 1024;
const FILE_HANDLE_BYTES: usize = 8;
const FSINFO_MAX_TRANSFER_BYTE_COUNT: u32 = 65536;
/// How long a rename or a delete waits for the send of the file before it
/// answers [`NFS3ERR_JUKEBOX`], which makes the system call again after some
/// seconds. It is shorter than the 10 seconds of the `timeo` mount option.
pub(crate) const SEND_WAIT_LIMIT: Duration = Duration::from_secs(8);
/// The most replay marks that stand at the same time.
const MAX_REPLAY_MARK_COUNT: usize = 1024;
/// The start of the name that the system's NFS client gives a deleted file
/// that an app still holds open.
const DELETED_OPEN_FILE_NAME_PREFIX: &str = ".nfs.";

pub(crate) struct SharedServer {
    pub(crate) folder: Arc<SessionFolder>,
    pub(crate) write_verifier: u64,
    pub(crate) change_threads: ChangeThreads,
    replay_marks: Mutex<Vec<StoredReplayMark>>,
}

impl SharedServer {
    pub(crate) fn new(folder: Arc<SessionFolder>, write_verifier: u64) -> Self {
        Self {
            folder,
            write_verifier,
            change_threads: ChangeThreads::default(),
            replay_marks: Mutex::new(Vec::new()),
        }
    }
}

struct StoredReplayMark {
    mark: ReplayMark,
    /// Whether the system stopped waiting for the marked call.
    is_abandoned: bool,
}

/// One call that this process makes on its own mount to raise change events.
/// The server answers it from what the session folder shows and sends nothing
/// to the session machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayMark {
    /// Set the length of a file to the length it has.
    SetattrSize { entry_id: u64, size: u64 },
    /// Set the mode of an entry to the mode it has.
    SetattrMode { entry_id: u64, mode: u32 },
    /// Delete an entry that the session machine deleted. Until the call ends,
    /// the entry stands under its name with `last_attributes`.
    Delete {
        parent_entry_id: u64,
        entry_name: String,
        entry_id: u64,
        last_attributes: FileServiceAttributes,
    },
}

/// What a request that equals a mark is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarkedRequest {
    /// The request of a marked call that runs.
    Running,
    /// The request of a marked call that the system stopped waiting for, or
    /// the same request of an app.
    Abandoned,
}

/// Run `replay_call`, one call on the mount, with `mark` standing until the
/// call ends. When the system stops waiting for the server, the mark stays as
/// [`MarkedRequest::Abandoned`], and one request takes it.
///
/// # Errors
/// The error of `replay_call`.
pub(crate) fn run_marked_call(
    shared: &SharedServer,
    mark: ReplayMark,
    replay_call: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    {
        let mut marks = lock_replay_marks(shared);
        while marks.len() >= MAX_REPLAY_MARK_COUNT {
            marks.remove(0);
        }
        marks.push(StoredReplayMark {
            mark: mark.clone(),
            is_abandoned: false,
        });
    }
    let call_result = replay_call();
    let is_abandoned = call_result.as_ref().is_err_and(|call_error| {
        matches!(
            call_error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        )
    });
    let mut marks = lock_replay_marks(shared);
    if let Some(mark_index) = marks
        .iter()
        .position(|stored| !stored.is_abandoned && stored.mark == mark)
    {
        if is_abandoned {
            marks[mark_index].is_abandoned = true;
        } else {
            marks.remove(mark_index);
        }
    }
    call_result
}

/// Remove the mark that `matches`, and say what its request is. The mark of a
/// running call goes before an abandoned one.
pub(crate) fn take_replay_mark(
    shared: &SharedServer,
    matches: impl Fn(&ReplayMark) -> bool,
) -> Option<MarkedRequest> {
    let mut marks = lock_replay_marks(shared);
    for (is_abandoned, marked_request) in [
        (false, MarkedRequest::Running),
        (true, MarkedRequest::Abandoned),
    ] {
        let mark_index = marks
            .iter()
            .position(|stored| stored.is_abandoned == is_abandoned && matches(&stored.mark));
        if let Some(mark_index) = mark_index {
            marks.remove(mark_index);
            return Some(marked_request);
        }
    }
    None
}

/// The entry of the running [`ReplayMark::Delete`] that `matches`.
fn find_entry_in_deletion(
    shared: &SharedServer,
    matches: impl Fn(u64, &str, u64) -> bool,
) -> Option<FoundEntry> {
    lock_replay_marks(shared)
        .iter()
        .filter(|stored| !stored.is_abandoned)
        .find_map(|stored| match &stored.mark {
            ReplayMark::Delete {
                parent_entry_id,
                entry_name,
                entry_id,
                last_attributes,
            } if matches(*parent_entry_id, entry_name, *entry_id) => Some(FoundEntry {
                entry_id: *entry_id,
                attributes: last_attributes.clone(),
            }),
            _ => None,
        })
}

/// Take the mark of the delete of `entry_name` in `parent_entry_id`.
fn take_delete_mark(
    shared: &SharedServer,
    parent_entry_id: u64,
    entry_name: &str,
) -> Option<MarkedRequest> {
    take_replay_mark(shared, |mark| {
        matches!(
            mark,
            ReplayMark::Delete {
                parent_entry_id: marked_parent_entry_id,
                entry_name: marked_entry_name,
                ..
            } if *marked_parent_entry_id == parent_entry_id && marked_entry_name == entry_name
        )
    })
}

fn lock_replay_marks(shared: &SharedServer) -> MutexGuard<'_, Vec<StoredReplayMark>> {
    shared
        .replay_marks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The seconds and the nanoseconds that NFSv3 carries for a time. A time before
/// 1970 gives 0 and 0, and one after 2106 gives the last second it can carry.
fn nfs_time_pair(modified_time_unix_ns: i64) -> (u32, u32) {
    let Ok(modified_time_unix_ns) = u64::try_from(modified_time_unix_ns) else {
        return (0, 0);
    };
    let seconds = u32::try_from(modified_time_unix_ns / 1_000_000_000).unwrap_or(u32::MAX);
    let nanoseconds = (modified_time_unix_ns % 1_000_000_000) as u32;
    (seconds, nanoseconds)
}

/// The time that the system's NFS client asks for with the low 32 bits
/// `low_seconds` of its second count: of the times with these bits, the one
/// nearest to `now_unix_seconds`.
///
/// Example: in 2026, `0xffff_ffff` is one second before 1970, and
/// `0x8000_0000` is in 2038.
fn resolve_requested_seconds(low_seconds: u32, now_unix_seconds: i64) -> i64 {
    let distance_from_now = low_seconds.wrapping_sub(now_unix_seconds as u32) as i32;
    now_unix_seconds + i64::from(distance_from_now)
}

pub(crate) fn load_or_create_write_verifier(state_folder_path: &Path) -> u64 {
    let verifier_path = state_folder_path.join("nfs-write-verifier");
    if let Ok(bytes) = fs::read(&verifier_path) {
        if bytes.len() == 8 {
            let mut verifier_bytes = [0u8; 8];
            verifier_bytes.copy_from_slice(&bytes);
            return u64::from_be_bytes(verifier_bytes);
        }
    }
    let mut verifier_bytes = [0u8; 8];
    if getrandom::fill(&mut verifier_bytes).is_err() {
        return 0;
    }
    if fs::write(&verifier_path, verifier_bytes).is_err() {
        return 0;
    }
    u64::from_be_bytes(verifier_bytes)
}

/// Whether `record_bytes` is an NFS call of one of [`CHANGE_PROCEDURES`].
pub(crate) fn is_change_call(record_bytes: &[u8]) -> bool {
    let mut reader = XdrReader::new(record_bytes);
    let mut header_fields = [0u32; 6];
    for header_field in &mut header_fields {
        let Ok(field_value) = reader.read_u32() else {
            return false;
        };
        *header_field = field_value;
    }
    let [_transaction_id, _message_type, _rpc_version, program, _version, procedure] =
        header_fields;
    program == NFS_PROGRAM && CHANGE_PROCEDURES.contains(&procedure)
}

/// The reply to one request record, or `None` for a record that gets no reply:
/// one that is no request, or that names no account. A rename, a delete, a
/// mode change and a time change wait for the send of an edit for `send_wait_limit` at most, then
/// answer [`NFS3ERR_JUKEBOX`]. So does a request that has to wait for a change
/// while no change thread is free.
///
/// An NFS call of an account other than this one is refused, except
/// [`NULL_PROCEDURE`], and except a call of the system account that is in
/// [`SYSTEM_ACCOUNT_PROCEDURES`]. The mount program answers every account: the
/// system's NFS client calls it as the system account, and its answer is the
/// constant handle of the root folder.
pub(crate) fn handle_rpc_record(
    record_bytes: &[u8],
    shared: &SharedServer,
    send_wait_limit: Option<Duration>,
) -> Option<Vec<u8>> {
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
        return Some(encode_reply_version_mismatch(transaction_id));
    }
    if program == NFS_PROGRAM && !is_procedure_allowed(procedure, caller_user_id, current_user_id())
    {
        return Some(encode_reply_auth_error(transaction_id));
    }
    let expected_version = match program {
        NFS_PROGRAM => NFS_VERSION,
        MOUNT_PROGRAM => MOUNT_VERSION,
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
        NFS_PROGRAM => handle_nfs_call(procedure, &mut reader, shared, send_wait_limit),
        MOUNT_PROGRAM => handle_mount_call(procedure, &mut reader),
        _ => return Some(encode_program_unavailable(transaction_id)),
    };
    match result_bytes {
        Some(result_bytes) => Some(encode_success_reply(transaction_id, &result_bytes)),
        None => Some(encode_reply_garbage_args(transaction_id)),
    }
}

/// Whether the NFS call `procedure` of the account `caller_user_id` is answered
/// in the session folder of the account `folder_user_id`:
///
/// - [`NULL_PROCEDURE`] is answered for every account;
/// - the account of the folder gets every procedure;
/// - the system account gets [`SYSTEM_ACCOUNT_PROCEDURES`].
fn is_procedure_allowed(procedure: u32, caller_user_id: u32, folder_user_id: u32) -> bool {
    procedure == NULL_PROCEDURE
        || caller_user_id == folder_user_id
        || (caller_user_id == SYSTEM_ACCOUNT_USER_ID
            && SYSTEM_ACCOUNT_PROCEDURES.contains(&procedure))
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

/// The reply `MSG_DENIED`, `AUTH_ERROR`, `AUTH_BADCRED` (RFC 5531, section 9).
fn encode_reply_auth_error(transaction_id: u32) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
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

/// The reply `MSG_DENIED`, `RPC_MISMATCH` with [`RPC_VERSION`] as the lowest and
/// the highest version (RFC 5531, section 9).
fn encode_reply_version_mismatch(transaction_id: u32) -> Vec<u8> {
    let mut writer = XdrWriter::new();
    writer.write_u32(transaction_id);
    writer.write_u32(1);
    writer.write_u32(1);
    writer.write_u32(0);
    writer.write_u32(RPC_VERSION);
    writer.write_u32(RPC_VERSION);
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

fn handle_mount_call(procedure: u32, reader: &mut XdrReader) -> Option<Vec<u8>> {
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
    send_wait_limit: Option<Duration>,
) -> Option<Vec<u8>> {
    let folder = &shared.folder;
    let procedure_name = usize::try_from(procedure)
        .ok()
        .and_then(|procedure_index| NFS_PROCEDURE_NAMES.get(procedure_index));
    CURRENT_NFS_PROCEDURE.set(procedure_name.copied().unwrap_or("unknown"));
    match procedure {
        0 => Some(Vec::new()),
        1 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            match read_shown_attributes(shared, entry_id) {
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
            let guard_time = if has_guard {
                Some((reader.read_u32().ok()?, reader.read_u32().ok()?))
            } else {
                None
            };
            let mode_request = sattr.mode.and_then(|mode| {
                take_replay_mark(shared, |mark| {
                    *mark == ReplayMark::SetattrMode { entry_id, mode }
                })
            });
            let size_request = sattr.size.and_then(|size| {
                take_replay_mark(shared, |mark| {
                    *mark == ReplayMark::SetattrSize { entry_id, size }
                })
            });
            let mut writer = XdrWriter::new();
            if [mode_request, size_request].contains(&Some(MarkedRequest::Abandoned)) {
                writer.write_u32(NFS3ERR_JUKEBOX);
                writer.write_wcc(None, None);
                return Some(writer.into_bytes());
            }
            let new_unix_mode = sattr.mode.filter(|_| mode_request.is_none());
            let new_size = sattr.size.filter(|_| size_request.is_none());
            let entry_times = sattr.entry_times();
            let is_replayed_call = (mode_request.is_some() || size_request.is_some())
                && new_unix_mode.is_none()
                && new_size.is_none()
                && entry_times.is_empty()
                && !sattr.has_other_owner();
            if is_replayed_call {
                write_changed_attributes(&mut writer, folder, entry_id, None);
                return Some(writer.into_bytes());
            }
            let before_attributes = match read_attributes(folder, entry_id) {
                Ok(attributes) => attributes,
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_wcc(None, None);
                    return Some(writer.into_bytes());
                }
            };
            if let Some(guard_time) = guard_time {
                let current_time = nfs_time_pair(before_attributes.modified_time_unix_ns);
                if current_time != guard_time {
                    writer.write_u32(NFS3ERR_NOT_SYNC);
                    writer.write_wcc(Some(&before_attributes), None);
                    return Some(writer.into_bytes());
                }
            }
            if sattr.has_other_owner() {
                writer.write_u32(NFS3ERR_PERM);
                writer.write_wcc(Some(&before_attributes), None);
                return Some(writer.into_bytes());
            }
            let set_attributes = |unix_mode: Option<u32>, entry_times: EntryTimes| {
                if unix_mode.is_none() && entry_times.is_empty() {
                    return Ok(());
                }
                folder
                    .set_attributes(entry_id, unix_mode, entry_times, send_wait_limit)
                    .map(|_| ())
            };
            let set_result = set_attributes(new_unix_mode, EntryTimes::default())
                .and_then(|()| {
                    new_size.map_or(Ok(()), |new_size| folder.truncate_file(entry_id, new_size))
                })
                .and_then(|()| set_attributes(None, entry_times))
                .and_then(|()| folder.finish_file_when_quiet(entry_id));
            if let Err(folder_error) = set_result {
                writer.write_u32(session_folder_error_status(&folder_error));
                writer.write_wcc(Some(&before_attributes), None);
                return Some(writer.into_bytes());
            }
            write_changed_attributes(&mut writer, folder, entry_id, Some(&before_attributes));
            Some(writer.into_bytes())
        }
        3 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            let entry_in_deletion =
                find_entry_in_deletion(shared, |deleted_parent_entry_id, deleted_name, _| {
                    deleted_parent_entry_id == parent_entry_id && deleted_name == entry_name
                });
            let lookup_result = match entry_in_deletion {
                Some(found) => Ok(found),
                None => lookup_child(folder, parent_entry_id, &entry_name),
            };
            match lookup_result {
                Ok(found) => {
                    writer.write_u32(NFS3_OK);
                    writer.write_fh(found.entry_id);
                    writer.write_post_op_attr(found.entry_id, Some(&found.attributes));
                    writer.write_post_op_attr_for_entry(folder, parent_entry_id);
                }
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr(parent_entry_id, None);
                }
            }
            Some(writer.into_bytes())
        }
        4 => {
            let entry_id = reader.read_fh().ok()?;
            let requested_access = reader.read_u32().ok()?;
            let mut writer = XdrWriter::new();
            match read_shown_attributes(shared, entry_id) {
                Ok(attributes) => {
                    let allowed = allowed_access_bits(&attributes);
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u32(requested_access & allowed);
                }
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr_for_entry(folder, entry_id);
                }
            }
            Some(writer.into_bytes())
        }
        5 => {
            let entry_id = reader.read_fh().ok()?;
            let mut writer = XdrWriter::new();
            let attributes = match read_attributes(folder, entry_id) {
                Ok(attributes) => attributes,
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr_for_entry(folder, entry_id);
                    return Some(writer.into_bytes());
                }
            };
            let target_names = match folder.read_link(entry_id) {
                Ok(Some(target_names)) => target_names,
                Ok(None) => {
                    writer.write_u32(NFS3ERR_INVAL);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    return Some(writer.into_bytes());
                }
                Err(folder_error) => {
                    writer.write_u32(session_folder_error_status(&folder_error));
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    return Some(writer.into_bytes());
                }
            };
            let target_text = if target_names.is_empty() {
                ".".to_string()
            } else {
                target_names.join("/")
            };
            writer.write_u32(NFS3_OK);
            writer.write_post_op_attr(entry_id, Some(&attributes));
            writer.write_string(&target_text);
            Some(writer.into_bytes())
        }
        6 => {
            let entry_id = reader.read_fh().ok()?;
            let offset = reader.read_u64().ok()?;
            let requested_byte_count =
                u64::from(reader.read_u32().ok()?).min(u64::from(FSINFO_MAX_TRANSFER_BYTE_COUNT));
            let mut writer = XdrWriter::new();
            let attributes = match read_attributes(folder, entry_id) {
                Ok(attributes) => attributes,
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr_for_entry(folder, entry_id);
                    return Some(writer.into_bytes());
                }
            };
            let mut output_bytes = Vec::new();
            match folder.read_file_range(entry_id, offset, requested_byte_count, &mut output_bytes)
            {
                Ok(()) => {
                    let output_byte_count = output_bytes.len() as u64;
                    let eof = output_byte_count < requested_byte_count
                        || offset.saturating_add(output_byte_count) >= attributes.file_length_bytes;
                    writer.write_u32(NFS3_OK);
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                    writer.write_u32(output_bytes.len() as u32);
                    writer.write_bool(eof);
                    writer.write_opaque(&output_bytes);
                }
                Err(folder_error) => {
                    writer.write_u32(session_folder_error_status(&folder_error));
                    writer.write_post_op_attr(entry_id, Some(&attributes));
                }
            }
            Some(writer.into_bytes())
        }
        7 => {
            let entry_id = reader.read_fh().ok()?;
            let offset = reader.read_u64().ok()?;
            let _requested_byte_count = reader.read_u32().ok()?;
            let stable_how = reader.read_u32().ok()?;
            let data_bytes = reader.read_opaque().ok()?;
            let mut writer = XdrWriter::new();
            let before_attributes = read_optional_attributes(folder, entry_id);
            if stable_how > 2 {
                writer.write_u32(NFS3ERR_INVAL);
                writer.write_wcc(before_attributes.as_ref(), None);
                return Some(writer.into_bytes());
            }
            let write_result = if stable_how == 0 {
                folder.write_file_range_and_report_refusal(entry_id, offset, &data_bytes)
            } else {
                folder.write_and_sync_file_range(entry_id, offset, &data_bytes)
            };
            match write_result {
                Ok(()) => {
                    write_changed_attributes(
                        &mut writer,
                        folder,
                        entry_id,
                        before_attributes.as_ref(),
                    );
                    writer.write_u32(data_bytes.len() as u32);
                    writer.write_u32(stable_how);
                    writer.write_u64(shared.write_verifier);
                }
                Err(folder_error) => {
                    let status = session_folder_error_status(&folder_error);
                    writer.write_u32(status);
                    writer.write_wcc(before_attributes.as_ref(), None);
                }
            }
            Some(writer.into_bytes())
        }
        8 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let create_how = reader.read_u32().ok()?;
            let mut exclusive_verifier = None;
            let sattr = match create_how {
                0 | 1 => reader.read_sattr3().ok()?,
                2 => {
                    exclusive_verifier = Some(reader.read_u64().ok()?);
                    Sattr3::default()
                }
                _ => return None,
            };
            let unix_mode = sattr.mode.unwrap_or(0o644);
            let mut writer = XdrWriter::new();
            let parent_before = read_optional_attributes(folder, parent_entry_id);
            let existing = lookup_child(folder, parent_entry_id, &entry_name);
            let mut reused_entry = None;
            match create_how {
                0 => match existing {
                    Ok(found) => {
                        if found.attributes.entry_kind == FileEntryKind::Directory {
                            write_create_failure(
                                &mut writer,
                                NFS3ERR_ISDIR,
                                parent_before.as_ref(),
                            );
                            return Some(writer.into_bytes());
                        }
                        if found.attributes.entry_kind != FileEntryKind::RegularFile {
                            write_create_failure(
                                &mut writer,
                                NFS3ERR_EXIST,
                                parent_before.as_ref(),
                            );
                            return Some(writer.into_bytes());
                        }
                        reused_entry = Some(found);
                    }
                    Err(NFS3ERR_NOENT) => {}
                    Err(status) => {
                        write_create_failure(&mut writer, status, parent_before.as_ref());
                        return Some(writer.into_bytes());
                    }
                },
                1 => match existing {
                    Ok(_) => {
                        write_create_failure(&mut writer, NFS3ERR_EXIST, parent_before.as_ref());
                        return Some(writer.into_bytes());
                    }
                    Err(NFS3ERR_NOENT) => {}
                    Err(status) => {
                        write_create_failure(&mut writer, status, parent_before.as_ref());
                        return Some(writer.into_bytes());
                    }
                },
                2 => match existing {
                    Ok(found) => {
                        let verifier = exclusive_verifier.unwrap_or(0);
                        let is_same_create = found.attributes.entry_kind
                            == FileEntryKind::RegularFile
                            && folder.is_exclusive_create_verifier(found.entry_id, verifier);
                        if !is_same_create {
                            write_create_failure(
                                &mut writer,
                                NFS3ERR_EXIST,
                                parent_before.as_ref(),
                            );
                            return Some(writer.into_bytes());
                        }
                        reused_entry = Some(found);
                    }
                    Err(NFS3ERR_NOENT) => {}
                    Err(status) => {
                        write_create_failure(&mut writer, status, parent_before.as_ref());
                        return Some(writer.into_bytes());
                    }
                },
                _ => return None,
            }
            let create_result = match reused_entry {
                Some(found) => Ok(found),
                None => {
                    let create_result = folder.create_file(parent_entry_id, &entry_name, unix_mode);
                    if let (Ok(found), Some(verifier)) = (&create_result, exclusive_verifier) {
                        if let Err(store_error) =
                            folder.store_exclusive_create_verifier(found.entry_id, verifier)
                        {
                            write_create_failure(
                                &mut writer,
                                session_folder_error_status(&SessionFolderError::StateFolder(
                                    store_error,
                                )),
                                parent_before.as_ref(),
                            );
                            return Some(writer.into_bytes());
                        }
                    }
                    create_result
                }
            };
            let create_result = create_result
                .and_then(|found| set_created_attributes(folder, found, &sattr, send_wait_limit));
            write_create_reply(
                &mut writer,
                folder,
                parent_entry_id,
                parent_before.as_ref(),
                create_result,
            );
            Some(writer.into_bytes())
        }
        9 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let sattr = reader.read_sattr3().ok()?;
            let unix_mode = sattr.mode.unwrap_or(0o755);
            let mut writer = XdrWriter::new();
            let parent_before = read_optional_attributes(folder, parent_entry_id);
            let create_result = folder
                .create_folder(parent_entry_id, &entry_name, unix_mode)
                .and_then(|found| set_created_attributes(folder, found, &sattr, send_wait_limit));
            write_create_reply(
                &mut writer,
                folder,
                parent_entry_id,
                parent_before.as_ref(),
                create_result,
            );
            Some(writer.into_bytes())
        }
        10 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let sattr = reader.read_sattr3().ok()?;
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
            let parent_before = read_optional_attributes(folder, parent_entry_id);
            let create_result = folder
                .create_link(parent_entry_id, &entry_name, &link_target)
                .and_then(|found| set_created_attributes(folder, found, &sattr, send_wait_limit));
            write_create_reply(
                &mut writer,
                folder,
                parent_entry_id,
                parent_before.as_ref(),
                create_result,
            );
            Some(writer.into_bytes())
        }
        12 | 13 => {
            let parent_entry_id = reader.read_fh().ok()?;
            let entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            if let Some(marked_request) = take_delete_mark(shared, parent_entry_id, &entry_name) {
                writer.write_u32(match marked_request {
                    MarkedRequest::Running => NFS3_OK,
                    MarkedRequest::Abandoned => NFS3ERR_JUKEBOX,
                });
                writer.write_wcc(None, None);
                return Some(writer.into_bytes());
            }
            let before_attributes = read_optional_attributes(folder, parent_entry_id);
            let child = lookup_child(folder, parent_entry_id, &entry_name);
            match child {
                Ok(found) => match folder.delete_entry(found.entry_id, send_wait_limit) {
                    Ok(()) => write_changed_attributes(
                        &mut writer,
                        folder,
                        parent_entry_id,
                        before_attributes.as_ref(),
                    ),
                    Err(folder_error) => {
                        writer.write_u32(session_folder_error_status(&folder_error));
                        writer.write_wcc(before_attributes.as_ref(), None);
                    }
                },
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_wcc(before_attributes.as_ref(), None);
                }
            }
            Some(writer.into_bytes())
        }
        14 => {
            let old_parent_entry_id = reader.read_fh().ok()?;
            let old_entry_name = reader.read_string().ok()?;
            let new_parent_entry_id = reader.read_fh().ok()?;
            let new_entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            // The system renames a deleted file that an app holds open. It
            // takes "no such entry" as the end of the delete.
            let marked_request = new_entry_name
                .starts_with(DELETED_OPEN_FILE_NAME_PREFIX)
                .then(|| take_delete_mark(shared, old_parent_entry_id, &old_entry_name))
                .flatten();
            if let Some(marked_request) = marked_request {
                writer.write_u32(match marked_request {
                    MarkedRequest::Running => NFS3ERR_NOENT,
                    MarkedRequest::Abandoned => NFS3ERR_JUKEBOX,
                });
                writer.write_wcc(None, None);
                writer.write_wcc(None, None);
                return Some(writer.into_bytes());
            }
            let old_before = read_optional_attributes(folder, old_parent_entry_id);
            let new_before = read_optional_attributes(folder, new_parent_entry_id);
            match lookup_child(folder, old_parent_entry_id, &old_entry_name) {
                Ok(found) => {
                    match folder.rename_entry(
                        found.entry_id,
                        new_parent_entry_id,
                        &new_entry_name,
                        send_wait_limit,
                    ) {
                        Ok(_) => {
                            let old_after = read_optional_attributes(folder, old_parent_entry_id);
                            let new_after = read_optional_attributes(folder, new_parent_entry_id);
                            writer.write_u32(NFS3_OK);
                            writer.write_wcc(
                                old_before.as_ref(),
                                old_after
                                    .as_ref()
                                    .map(|attributes| (old_parent_entry_id, attributes)),
                            );
                            writer.write_wcc(
                                new_before.as_ref(),
                                new_after
                                    .as_ref()
                                    .map(|attributes| (new_parent_entry_id, attributes)),
                            );
                        }
                        Err(folder_error) => {
                            writer.write_u32(session_folder_error_status(&folder_error));
                            writer.write_wcc(old_before.as_ref(), None);
                            writer.write_wcc(new_before.as_ref(), None);
                        }
                    }
                }
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_wcc(old_before.as_ref(), None);
                    writer.write_wcc(new_before.as_ref(), None);
                }
            }
            Some(writer.into_bytes())
        }
        15 => {
            let file_entry_id = reader.read_fh().ok()?;
            let parent_entry_id = reader.read_fh().ok()?;
            let _entry_name = reader.read_string().ok()?;
            let mut writer = XdrWriter::new();
            let file_attributes = read_optional_attributes(folder, file_entry_id);
            let parent_before = read_optional_attributes(folder, parent_entry_id);
            writer.write_u32(MACOS_ENOTSUP);
            writer.write_post_op_attr(file_entry_id, file_attributes.as_ref());
            writer.write_wcc(parent_before.as_ref(), None);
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
                    writer.write_post_op_attr_for_entry(folder, folder_entry_id);
                    return Some(writer.into_bytes());
                }
            };
            // A partial listing is answered as the error alone.
            let listing = match folder.list_folder(folder_entry_id) {
                Ok(listing) if listing.is_partial => {
                    writer.write_u32(MACOS_EHOSTDOWN);
                    writer.write_post_op_attr(folder_entry_id, Some(&folder_attributes));
                    return Some(writer.into_bytes());
                }
                Ok(listing) => listing,
                Err(folder_error) => {
                    writer.write_u32(session_folder_error_status(&folder_error));
                    writer.write_post_op_attr(folder_entry_id, Some(&folder_attributes));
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
                Err(folder_error) => {
                    writer.write_u32(session_folder_error_status(&folder_error));
                    writer.write_post_op_attr(folder_entry_id, Some(&folder_attributes));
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
            let mut has_written_entry = false;
            let mut is_eof = true;
            for (entry_id, entry_name, attributes) in directory_entries {
                if entry_id <= cookie {
                    continue;
                }
                let entry_byte_count =
                    24 + padded_length(entry_name.len()) + if is_plus { 24 + 128 } else { 0 };
                if has_written_entry && used_bytes + entry_byte_count > count {
                    is_eof = false;
                    break;
                }
                used_bytes += entry_byte_count;
                has_written_entry = true;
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
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr_for_entry(folder, entry_id);
                }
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
                    writer.write_u32(0x0002 | 0x0008);
                }
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr_for_entry(folder, entry_id);
                }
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
                Err(status) => {
                    writer.write_u32(status);
                    writer.write_post_op_attr_for_entry(folder, entry_id);
                }
            }
            Some(writer.into_bytes())
        }
        21 => {
            let entry_id = reader.read_fh().ok()?;
            let _offset = reader.read_u64().ok()?;
            let _count = reader.read_u32().ok()?;
            let mut writer = XdrWriter::new();
            match folder.sync_file(entry_id) {
                Ok(()) => {
                    write_changed_attributes(&mut writer, folder, entry_id, None);
                    writer.write_u64(shared.write_verifier);
                }
                Err(folder_error) => {
                    writer.write_u32(session_folder_error_status(&folder_error));
                    writer.write_wcc(None, None);
                }
            }
            Some(writer.into_bytes())
        }
        _ => None,
    }
}

/// Give the entry `found` the length and the times that its create call asks
/// for. An entry that the call gives neither keeps the attributes of `found`.
fn set_created_attributes(
    folder: &SessionFolder,
    mut found: FoundEntry,
    sattr: &Sattr3,
    send_wait_limit: Option<Duration>,
) -> Result<FoundEntry, SessionFolderError> {
    if found.attributes.entry_kind == FileEntryKind::RegularFile {
        if let Some(new_size) = sattr.size {
            folder.truncate_file(found.entry_id, new_size)?;
            folder.finish_file_when_quiet(found.entry_id)?;
            found.attributes.file_length_bytes = new_size;
        }
    }
    let entry_times = sattr.entry_times();
    if !entry_times.is_empty() {
        found.attributes =
            folder.set_attributes(found.entry_id, None, entry_times, send_wait_limit)?;
    }
    Ok(found)
}

fn write_create_reply(
    writer: &mut XdrWriter,
    folder: &SessionFolder,
    parent_entry_id: u64,
    parent_before: Option<&FileServiceAttributes>,
    create_result: Result<FoundEntry, SessionFolderError>,
) {
    let found = match create_result {
        Ok(found) => found,
        Err(folder_error) => {
            write_create_failure(
                writer,
                session_folder_error_status(&folder_error),
                parent_before,
            );
            return;
        }
    };
    let parent_after = read_optional_attributes(folder, parent_entry_id);
    writer.write_u32(NFS3_OK);
    writer.write_post_op_fh(Some(found.entry_id));
    writer.write_post_op_attr(found.entry_id, Some(&found.attributes));
    writer.write_wcc(
        parent_before,
        parent_after
            .as_ref()
            .map(|attributes| (parent_entry_id, attributes)),
    );
}

fn write_create_failure(
    writer: &mut XdrWriter,
    status: u32,
    parent_before: Option<&FileServiceAttributes>,
) {
    writer.write_u32(status);
    writer.write_wcc(parent_before, None);
}

fn read_attributes(folder: &SessionFolder, entry_id: u64) -> Result<FileServiceAttributes, u32> {
    folder
        .read_entry_attributes(entry_id)
        .map_err(|folder_error| session_folder_error_status(&folder_error))
}

/// The attributes of `entry_id` that a reply can leave out. This read waits for
/// no change of an entry, and its request does not run again for it. `None` for
/// an entry that a running change moves, and for one that does not read.
fn read_optional_attributes(
    folder: &SessionFolder,
    entry_id: u64,
) -> Option<FileServiceAttributes> {
    run_without_change_wait(|| folder.read_entry_attributes(entry_id))?.ok()
}

/// Write `NFS3_OK` for a change of `entry_id` that took place, with the
/// attributes before it and the present ones.
fn write_changed_attributes(
    writer: &mut XdrWriter,
    folder: &SessionFolder,
    entry_id: u64,
    before_attributes: Option<&FileServiceAttributes>,
) {
    let after_attributes = read_optional_attributes(folder, entry_id);
    writer.write_u32(NFS3_OK);
    writer.write_wcc(
        before_attributes,
        after_attributes
            .as_ref()
            .map(|attributes| (entry_id, attributes)),
    );
}

/// The attributes of `entry_id` as the system sees them: the last ones of an
/// entry in deletion, and the present ones of every other entry.
fn read_shown_attributes(
    shared: &SharedServer,
    entry_id: u64,
) -> Result<FileServiceAttributes, u32> {
    match find_entry_in_deletion(shared, |_, _, deleted_entry_id| {
        deleted_entry_id == entry_id
    }) {
        Some(found) => Ok(found.attributes),
        None => read_attributes(&shared.folder, entry_id),
    }
}

fn lookup_child(
    folder: &SessionFolder,
    parent_entry_id: u64,
    entry_name: &str,
) -> Result<FoundEntry, u32> {
    if entry_name.is_empty() || entry_name.contains('/') || entry_name.contains('\0') {
        return Err(NFS3ERR_INVAL);
    }
    if entry_name.len() > 255 {
        return Err(NFS3ERR_NAMETOOLONG);
    }
    if entry_name == "." {
        let attributes = read_attributes(folder, parent_entry_id)?;
        return Ok(FoundEntry {
            entry_id: parent_entry_id,
            attributes,
        });
    }
    if entry_name == ".." {
        let parent_id = folder
            .parent_entry_id(parent_entry_id)
            .unwrap_or(ROOT_ENTRY_ID);
        let attributes = read_attributes(folder, parent_id)?;
        return Ok(FoundEntry {
            entry_id: parent_id,
            attributes,
        });
    }
    folder
        .lookup_entry(parent_entry_id, entry_name)
        .map_err(|folder_error| session_folder_error_status(&folder_error))
}

/// The status that a reply gives for `folder_error`. An `NFS3ERR_IO` goes to
/// the log with the procedure of the call that runs on this thread.
fn session_folder_error_status(folder_error: &SessionFolderError) -> u32 {
    let status = match folder_error {
        SessionFolderError::Refused(refusal) => refusal_status(refusal),
        SessionFolderError::StaleEntryId | SessionFolderError::OutboxEntryNotFound => NFS3ERR_STALE,
        SessionFolderError::Unreachable => MACOS_EHOSTDOWN,
        SessionFolderError::GrantRefused { .. } => NFS3ERR_ACCES,
        SessionFolderError::NoSpaceOnViewerDisk => NFS3ERR_NOSPC,
        SessionFolderError::LocalFileNotFound => NFS3ERR_NOENT,
        SessionFolderError::OutboxEntrySending => NFS3ERR_JUKEBOX,
        SessionFolderError::AnswerNotOffered
        | SessionFolderError::EditChanged
        | SessionFolderError::EditInUse
        | SessionFolderError::EditIncomplete => NFS3ERR_PERM,
        SessionFolderError::SaveRefused { refusal_reason } => match refusal_reason {
            SaveRefusalReason::NoWriteAccess | SaveRefusalReason::PermissionDenied => NFS3ERR_ACCES,
            SaveRefusalReason::ReadOnlyFileSystem => NFS3ERR_ROFS,
            SaveRefusalReason::NoSpace => NFS3ERR_NOSPC,
            SaveRefusalReason::HeldOpenByAnotherProgram | SaveRefusalReason::RestorePending => {
                NFS3ERR_PERM
            }
            SaveRefusalReason::TooLargeForOneRequest => NFS3ERR_FBIG,
            SaveRefusalReason::OtherRefusal => NFS3ERR_IO,
        },
        SessionFolderError::NoCertificateFingerprint
        | SessionFolderError::UnknownStateFormat { .. }
        | SessionFolderError::StateFolder(_)
        | SessionFolderError::MalformedAnswer { .. } => NFS3ERR_IO,
    };
    if status == NFS3ERR_IO {
        log_input_output_error(CURRENT_NFS_PROCEDURE.get(), folder_error);
    }
    status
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
        FileServiceRefusal::RenameUnsupportedByFileSystem => MACOS_ENOTSUP,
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
        FileServiceRefusal::TooManyEntries => NFS3ERR_FBIG,
        FileServiceRefusal::IoError { .. } => NFS3ERR_IO,
    }
}

/// The `ACCESS` bits that the owner bits of `attributes` give. The folder of a
/// file decides whether the file can be deleted, so a file always gives
/// `DELETE`.
fn allowed_access_bits(attributes: &FileServiceAttributes) -> u32 {
    let is_folder = attributes.entry_kind == FileEntryKind::Directory;
    let mut allowed = 0;
    if attributes.unix_mode & 0o400 != 0 {
        allowed |= ACCESS3_READ;
    }
    if attributes.unix_mode & 0o200 != 0 {
        allowed |= ACCESS3_MODIFY | ACCESS3_EXTEND;
    }
    if attributes.unix_mode & 0o200 != 0 || !is_folder {
        allowed |= ACCESS3_DELETE;
    }
    if attributes.unix_mode & 0o100 != 0 {
        allowed |= if is_folder {
            ACCESS3_LOOKUP
        } else {
            ACCESS3_EXECUTE
        };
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

fn current_user_id() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn current_user_group_id() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getegid has no preconditions.
        unsafe { libc::getegid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn convert_block_count_to_u64<BlockCount: Into<u64>>(block_count: BlockCount) -> u64 {
    block_count.into()
}

fn folder_space(path: &Path) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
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
        let total_blocks = convert_block_count_to_u64(statistics.f_blocks);
        let free_blocks = convert_block_count_to_u64(statistics.f_bfree);
        let available_blocks = convert_block_count_to_u64(statistics.f_bavail);
        (
            total_blocks.saturating_mul(block_size),
            free_blocks.saturating_mul(block_size),
            available_blocks.saturating_mul(block_size),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        (0, 0, 0)
    }
}

#[derive(Debug, Clone, Default)]
struct Sattr3 {
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    atime: Option<EntryTime>,
    mtime: Option<EntryTime>,
}

impl Sattr3 {
    fn entry_times(&self) -> EntryTimes {
        EntryTimes {
            accessed_time: self.atime,
            modified_time: self.mtime,
        }
    }

    /// Whether the call asks for an owner or a group other than the ones that
    /// every entry shows.
    fn has_other_owner(&self) -> bool {
        self.uid.is_some_and(|user_id| user_id != current_user_id())
            || self
                .gid
                .is_some_and(|group_id| group_id != current_user_group_id())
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
        let mut handle_id_bytes = [0u8; 8];
        handle_id_bytes.copy_from_slice(&handle_bytes);
        Ok(u64::from_be_bytes(handle_id_bytes))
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
        sattr.atime = self.read_time_setting()?;
        sattr.mtime = self.read_time_setting()?;
        Ok(sattr)
    }

    fn read_time_setting(&mut self) -> Result<Option<EntryTime>, ()> {
        match self.read_u32()? {
            0 => Ok(None),
            1 => Ok(Some(EntryTime::Now)),
            2 => {
                let low_seconds = self.read_u32()?;
                let nanoseconds = self.read_u32()?;
                let now_unix_seconds =
                    compute_unix_nanoseconds(SystemTime::now()).div_euclid(1_000_000_000);
                let seconds = resolve_requested_seconds(low_seconds, now_unix_seconds);
                Ok(Some(EntryTime::UnixNanoseconds(
                    seconds
                        .saturating_mul(1_000_000_000)
                        .saturating_add(i64::from(nanoseconds)),
                )))
            }
            _ => Err(()),
        }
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

    fn write_u32(&mut self, encoded_number: u32) {
        self.bytes.extend_from_slice(&encoded_number.to_be_bytes());
    }

    fn write_u64(&mut self, encoded_number: u64) {
        self.bytes.extend_from_slice(&encoded_number.to_be_bytes());
    }

    fn write_bool(&mut self, is_set: bool) {
        self.write_u32(u32::from(is_set));
    }

    fn write_opaque(&mut self, opaque_bytes: &[u8]) {
        self.write_u32(opaque_bytes.len() as u32);
        self.bytes.extend_from_slice(opaque_bytes);
        let padding_byte_count = padded_length(opaque_bytes.len()) - opaque_bytes.len();
        self.bytes
            .extend(std::iter::repeat_n(0u8, padding_byte_count));
    }

    fn write_string(&mut self, string_text: &str) {
        self.write_opaque(string_text.as_bytes());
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
        let uid = current_user_id();
        let gid = current_user_group_id();
        let (modified_seconds, modified_nanoseconds) =
            nfs_time_pair(attributes.modified_time_unix_ns);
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
        for _ in ["access time", "modification time", "change time"] {
            self.write_u32(modified_seconds);
            self.write_u32(modified_nanoseconds);
        }
    }

    fn write_post_op_attr_for_entry(&mut self, folder: &SessionFolder, entry_id: u64) {
        self.write_post_op_attr(
            entry_id,
            read_optional_attributes(folder, entry_id).as_ref(),
        );
    }

    fn write_wcc(
        &mut self,
        before: Option<&FileServiceAttributes>,
        after: Option<(u64, &FileServiceAttributes)>,
    ) {
        match before {
            Some(attributes) => {
                self.write_bool(true);
                self.write_u64(attributes.file_length_bytes);
                let (modified_seconds, modified_nanoseconds) =
                    nfs_time_pair(attributes.modified_time_unix_ns);
                self.write_u32(modified_seconds);
                self.write_u32(modified_nanoseconds);
                self.write_u32(modified_seconds);
                self.write_u32(modified_nanoseconds);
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
