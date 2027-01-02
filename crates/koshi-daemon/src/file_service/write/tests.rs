//! Tests for file service writes and name changes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use tempfile::TempDir;

use super::super::watch;
use super::super::{create_call_server, serve_one_call, FileServiceCallServer};
use super::*;
use crate::file_service::tests::{connected_pair, path_names_of, read_answer_record};
use crate::session_folder::write_log::compute_unix_nanoseconds;
use koshi_ipc::file_service::{
    FileServiceAnswer, FileServiceCall, FileServiceRefusal, NotWritableReason,
};
use koshi_test_support::timed_stream_socket::TimedStreamSocket;

/// A file length that no test volume has free.
const LENGTH_ABOVE_ANY_FREE_SPACE: u64 = 1 << 60;

/// Longer than one tick of the clock that stamps file change times.
const FILE_SYSTEM_CLOCK_TICK_WAIT: Duration = Duration::from_millis(20);

struct WriteTestServer {
    server: Arc<FileServiceCallServer>,
    _state_directory: TempDir,
    _commits_ended_receiver: mpsc::Receiver<crate::router::RouterEvent>,
}

fn create_write_test_server() -> WriteTestServer {
    let state_directory = TempDir::new().expect("the state directory makes");
    let write_journal = super::super::write_journal::WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("run"),
    )
    .expect("the journal opens");
    let (commits_ended_sender, commits_ended_receiver) = mpsc::channel();
    let write_context = super::create_write_context(Some(write_journal), commits_ended_sender);
    let watch_registry = watch::create_watch_registry_with_limit(0);
    let mut server = create_call_server(&watch_registry, &write_context);
    Arc::get_mut(&mut server)
        .expect("the fresh server is unique")
        .subtree_listing_window_duration = Duration::from_secs(3600);
    WriteTestServer {
        server,
        _state_directory: state_directory,
        _commits_ended_receiver: commits_ended_receiver,
    }
}

/// The journal folder of the test server's router.
fn journal_folder_of(test_server: &WriteTestServer) -> PathBuf {
    test_server
        .server
        .write_context
        .write_journal
        .as_ref()
        .expect("the test server has a journal")
        .journal_folder()
        .to_path_buf()
}

/// Wait until the write journal holds a staging file of exactly
/// `expected_byte_count` bytes: the server received that many range
/// bytes and stands before its commit gate.
fn wait_for_staging_byte_count(test_server: &WriteTestServer, expected_byte_count: u64) {
    let journal_folder = journal_folder_of(test_server);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(journal_entries) = std::fs::read_dir(&journal_folder) {
            for journal_entry in journal_entries.flatten() {
                let entry_name = journal_entry.file_name().to_string_lossy().into_owned();
                if entry_name.ends_with(".staging") {
                    if let Ok(metadata) = std::fs::metadata(journal_entry.path()) {
                        if metadata.len() == expected_byte_count {
                            return;
                        }
                    }
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the staging file never reached {expected_byte_count} bytes"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn exchange_call_with_bytes(
    server: &Arc<FileServiceCallServer>,
    call: &FileServiceCall,
    range_bytes: &[u8],
) -> Option<FileServiceAnswer> {
    let (client_end, server_end) = connected_pair();
    let mut client_end = TimedStreamSocket::from_stream_socket(client_end, Duration::from_secs(20));
    let served_server = Arc::clone(server);
    let served_call = call.clone();
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, &served_call, server_end);
    });
    if !range_bytes.is_empty() {
        client_end
            .write_all(range_bytes)
            .expect("the range bytes write");
    }
    let _ = client_end.shutdown_write();
    let answer = read_answer_record(&mut client_end).ok();
    server_thread.join().expect("the call thread ends");
    answer
}

fn exchange_call(
    server: &Arc<FileServiceCallServer>,
    call: &FileServiceCall,
) -> Option<FileServiceAnswer> {
    exchange_call_with_bytes(server, call, &[])
}

/// The answer of a save after which the file `path_names` is as it is now.
fn saved_answer(path_names: &[String]) -> Option<FileServiceAnswer> {
    let (_, attributes) =
        super::super::read_entry_attributes(path_names).expect("the attributes read");
    Some(FileServiceAnswer::Saved { attributes })
}

fn refused_answer(refusal: FileServiceRefusal) -> Option<FileServiceAnswer> {
    Some(FileServiceAnswer::Refused { refusal })
}

fn write_call(
    path_names: &[String],
    base_version: &str,
    file_length_bytes: u64,
    ranges: &[(u64, u64)],
) -> FileServiceCall {
    FileServiceCall::WriteSessionFile {
        path_names: path_names.to_vec(),
        base_version: base_version.to_string(),
        file_length_bytes,
        written_ranges: ranges
            .iter()
            .map(|(start_offset_byte_count, byte_count)| WrittenRange {
                start_offset_byte_count: *start_offset_byte_count,
                byte_count: *byte_count,
            })
            .collect(),
        entry_times: EntryTimes::default(),
    }
}

fn make_file(directory: &Path, name: &str, contents: &[u8]) -> PathBuf {
    let file_path = directory.join(name);
    std::fs::write(&file_path, contents).expect("the fixture file writes");
    file_path
}

fn version_of(path_names: &[String]) -> String {
    super::super::read_entry_attributes(path_names)
        .expect("the attributes read")
        .1
        .file_version
}

fn identity_key_of(path_names: &[String]) -> String {
    super::super::read_entry_attributes(path_names)
        .expect("the attributes read")
        .1
        .entry_identity_key
}

#[test]
fn a_write_saves_new_bytes_and_answers_the_new_version() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[test]
fn a_write_with_a_stale_base_version_answers_changed_and_keeps_the_old_bytes() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    std::fs::write(&file_path, b"ABCDEFGHIJKL").expect("the other writer writes");
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"ABCDEFGHIJKL"
    );
}

#[cfg(unix)]
#[test]
fn a_write_after_the_modified_time_is_restored_answers_changed() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let metadata_before = std::fs::metadata(&file_path).expect("the metadata reads");
    std::thread::sleep(FILE_SYSTEM_CLOCK_TICK_WAIT);
    std::fs::write(&file_path, b"ABCDEFGHIJ").expect("the touch writes");
    use std::os::unix::fs::MetadataExt;
    let times = [
        libc::timespec {
            tv_sec: metadata_before.atime(),
            tv_nsec: metadata_before.atime_nsec(),
        },
        libc::timespec {
            tv_sec: metadata_before.mtime(),
            tv_nsec: metadata_before.mtime_nsec(),
        },
    ];
    let path_c_string =
        std::ffi::CString::new(file_path.as_os_str().as_encoded_bytes()).expect("the path fits");
    // SAFETY: the path bytes end at a NUL and the times block has two entries.
    let restore_result =
        unsafe { libc::utimensat(libc::AT_FDCWD, path_c_string.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(restore_result, 0);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"ABCDEFGHIJ"
    );
}

#[test]
fn a_write_to_a_missing_target_answers_not_found() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let path_names = path_names_of(&directory.path().join("missing.txt"), &[]);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, "unix:0:0:0:0:0:0:0", 4, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::NotFound));
}

/// Set or clear the read-only state of `file_path`: the write bits on Unix, the
/// read-only attribute on Windows.
#[allow(clippy::permissions_set_readonly_false)]
fn set_file_read_only(file_path: &Path, is_read_only: bool) {
    let mut permissions = std::fs::metadata(file_path)
        .expect("the metadata reads")
        .permissions();
    permissions.set_readonly(is_read_only);
    std::fs::set_permissions(file_path, permissions).expect("the permissions set");
}

/// Whether `file_path` refuses a write by its mode or its read-only attribute.
fn is_file_read_only(file_path: &Path) -> bool {
    std::fs::metadata(file_path)
        .expect("the metadata reads")
        .permissions()
        .readonly()
}

#[test]
fn a_write_to_an_own_read_only_file_saves_the_bytes_and_keeps_the_file_read_only() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    set_file_read_only(&file_path, true);
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 12, &[(0, 4), (10, 2)]),
        b"WXYZKL",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghijKL"
    );
    assert!(is_file_read_only(&file_path));
    assert_eq!(
        list_names_ending_with(&journal_folder_of(&test_server), &[".journal", ".staging"]),
        Vec::<String>::new()
    );
    set_file_read_only(&file_path, false);
}

#[cfg(unix)]
#[test]
fn a_write_to_an_own_file_keeps_each_of_its_mode_bits() {
    use std::os::unix::fs::PermissionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    for unix_mode in [0o000, 0o200, 0o400, 0o444, 0o555, 0o466] {
        let file_path = make_file(directory.path(), &format!("{unix_mode:o}"), b"abcdefghij");
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(unix_mode))
            .expect("the mode sets");
        let path_names = path_names_of(&file_path, &[]);
        let base_version = version_of(&path_names);
        let answer = exchange_call_with_bytes(
            &test_server.server,
            &write_call(&path_names, &base_version, 10, &[(0, 4)]),
            b"WXYZ",
        );
        assert_eq!(answer, saved_answer(&path_names), "{unix_mode:o}");
        let saved_mode = std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .permissions()
            .mode();
        assert_eq!(saved_mode & 0o7777, unix_mode);
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600))
            .expect("the mode sets");
        assert_eq!(
            std::fs::read(&file_path).expect("the file reads"),
            b"WXYZefghij",
            "{unix_mode:o}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_write_to_a_file_of_another_account_answers_no_write_access_before_the_bytes() {
    // SAFETY: `geteuid` takes no argument and never fails.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let test_server = create_write_test_server();
    let file_path = std::fs::canonicalize("/etc/hosts").expect("the hosts file stands");
    let old_bytes = std::fs::read(&file_path).expect("the hosts file reads");
    let path_names = path_names_of(&file_path, &[]);
    let file_length_bytes = old_bytes.len() as u64;
    let answer = exchange_call(
        &test_server.server,
        &write_call(
            &path_names,
            &version_of(&path_names),
            file_length_bytes,
            &[(0, file_length_bytes)],
        ),
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess
        })
    );
}

#[test]
fn a_failed_save_of_a_read_only_file_answers_its_new_version_and_the_next_save_arrives() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    set_file_read_only(&file_path, true);
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    std::thread::sleep(FILE_SYSTEM_CLOCK_TICK_WAIT);
    let first_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(
            &path_names,
            &base_version,
            LENGTH_ABOVE_ANY_FREE_SPACE,
            &[(0, 4)],
        ),
        b"WXYZ",
    );
    let (_, undone_attributes) =
        super::super::read_entry_attributes(&path_names).expect("the attributes read");
    let undone_version = undone_attributes.file_version.clone();
    assert_ne!(undone_version, base_version);
    assert_eq!(
        first_answer,
        Some(FileServiceAnswer::SaveUndone {
            refusal: FileServiceRefusal::NotWritable {
                reason: NotWritableReason::NoSpace
            },
            restored_attributes: undone_attributes,
        })
    );
    assert!(is_file_read_only(&file_path));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert_eq!(
        list_names_ending_with(&journal_folder_of(&test_server), &[".journal"]),
        Vec::<String>::new()
    );
    let second_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &undone_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(second_answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    set_file_read_only(&file_path, false);
}

#[test]
fn a_failed_save_that_left_the_version_answers_the_refusal_alone() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(
            &path_names,
            &base_version,
            LENGTH_ABOVE_ANY_FREE_SPACE,
            &[(0, 4)],
        ),
        b"WXYZ",
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace
        })
    );
    assert_eq!(version_of(&path_names), base_version);
}

#[test]
fn two_saves_of_one_read_only_file_answer_saved_then_changed() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    set_file_read_only(&file_path, true);
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    std::thread::sleep(FILE_SYSTEM_CLOCK_TICK_WAIT);
    let write_threads: Vec<_> = [b"WXYZ", b"QRST"]
        .into_iter()
        .map(|range_bytes| {
            let server = Arc::clone(&test_server.server);
            let call = write_call(&path_names, &base_version, 10, &[(0, 4)]);
            std::thread::spawn(move || {
                let answer = exchange_call_with_bytes(&server, &call, range_bytes);
                (answer, range_bytes)
            })
        })
        .collect();
    let (saved_writes, other_writes): (Vec<_>, Vec<_>) = write_threads
        .into_iter()
        .map(|write_thread| write_thread.join().expect("the write ends"))
        .partition(|(answer, _)| *answer == saved_answer(&path_names));
    assert_eq!(saved_writes.len(), 1);
    assert_eq!(other_writes.len(), 1);
    assert_eq!(
        other_writes[0].0,
        refused_answer(FileServiceRefusal::Changed)
    );
    let mut expected_bytes = saved_writes[0].1.to_vec();
    expected_bytes.extend_from_slice(b"efghij");
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        expected_bytes
    );
    assert!(is_file_read_only(&file_path));
    set_file_read_only(&file_path, false);
}

#[test]
fn a_save_keeps_the_file_identity_and_its_hard_links() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let link_path = directory.path().join("notes-link.txt");
    std::fs::hard_link(&file_path, &link_path).expect("the hard link makes");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name");
    let identity_before = find_entry_in_change_folder(&change_folder, entry_name)
        .expect("the entry stats")
        .identity_key;
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    assert_eq!(
        std::fs::read(&link_path).expect("the link reads"),
        b"WXYZefghij"
    );
    assert_eq!(
        find_entry_in_change_folder(&change_folder, entry_name)
            .expect("the entry stats")
            .identity_key,
        identity_before
    );
}

#[cfg(unix)]
#[test]
fn a_write_in_a_read_only_folder_writes_in_place() {
    use std::os::unix::fs::PermissionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o555))
        .expect("the folder mode sets");
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))
        .expect("the folder mode restores");
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[test]
fn two_writes_with_one_base_version_answer_saved_then_changed() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let first_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(first_answer, saved_answer(&path_names));
    let second_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"QRST",
    );
    assert_eq!(second_answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_write_target_answers_not_regular_file_without_blocking() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let fifo_path = directory.path().join("pipe");
    let fifo_c_string =
        std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).expect("the path fits");
    // SAFETY: the path bytes end at a NUL.
    let mkfifo_result = unsafe { libc::mkfifo(fifo_c_string.as_ptr(), 0o644) };
    assert_eq!(mkfifo_result, 0);
    let path_names = path_names_of(&fifo_path, &[]);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, "any", 4, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::NotRegularFile));
}

#[test]
fn a_truncate_with_no_ranges_and_an_extend_with_a_gap_() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 4, &[]),
        b"",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"abcd");
    let extend_base = version_of(&path_names);
    let extend_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &extend_base, 10, &[(8, 2)]),
        b"YZ",
    );
    assert_eq!(extend_answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcd\0\0\0\0YZ"
    );
}

#[test]
fn a_write_with_invalid_ranges_answers_invalid_written_ranges() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4), (3, 1)]),
        b"WXYZQ",
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::InvalidWrittenRanges)
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

#[test]
fn a_write_stream_that_ends_before_the_total_bytes_answers_nothing_and_deletes_the_staging_file() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WX",
    );
    assert_eq!(answer, None);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    let staging_leftovers: Vec<String> = std::fs::read_dir(journal_folder_of(&test_server))
        .expect("the journal folder reads")
        .filter_map(|journal_entry| journal_entry.ok())
        .map(|journal_entry| journal_entry.file_name().to_string_lossy().into_owned())
        .filter(|entry_name| entry_name.ends_with(".staging"))
        .collect();
    assert_eq!(staging_leftovers, Vec::<String>::new());
}

#[test]
fn a_closed_commit_gate_ends_the_write_stream_with_no_answer() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    test_server
        .server
        .write_context
        .commit_gate
        .close_to_new_commits();
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, None);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

#[cfg(unix)]
#[test]
fn a_saved_file_keeps_the_mode() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o640))
        .expect("the mode sets");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .mode()
            & 0o7777,
        0o640
    );
}

/// The answer of a `CreateFolder` call that made `folder_path` on a server with
/// no watches.
fn unwatched_folder_answer(folder_path: &Path) -> Option<FileServiceAnswer> {
    let (_, folder_attributes) =
        super::super::read_entry_attributes(&path_names_of(folder_path, &[]))
            .expect("the attributes read");
    Some(FileServiceAnswer::FolderCreated {
        folder: FolderWatchState {
            folder_attributes,
            change_watch_number: None,
        },
    })
}

fn attributes_answer(file_path: &Path) -> Option<FileServiceAnswer> {
    let path_names = path_names_of(file_path, &[]);
    let (entry_name, attributes) =
        super::super::read_entry_attributes(&path_names).expect("the attributes read");
    Some(FileServiceAnswer::Attributes {
        entry_name,
        attributes,
        parent_folder: None,
    })
}

#[test]
fn create_file_and_create_folder_answer_the_new_entry_attributes() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("new.txt");
    let folder_path = directory.path().join("new-folder");
    let file_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: path_names_of(&file_path, &[]),
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(file_answer, attributes_answer(&file_path));
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"");
    let folder_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFolder {
            path_names: path_names_of(&folder_path, &[]),
            unix_mode: 0o777,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(folder_answer, unwatched_folder_answer(&folder_path));
    assert!(folder_path.is_dir());
}

#[cfg(unix)]
#[test]
fn create_strips_special_permission_bits() {
    use std::os::unix::fs::PermissionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("setuid.txt");
    let folder_path = directory.path().join("sticky-folder");
    let file_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: path_names_of(&file_path, &[]),
            unix_mode: 0o4777,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(file_answer, attributes_answer(&file_path));
    let folder_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFolder {
            path_names: path_names_of(&folder_path, &[]),
            unix_mode: 0o1777,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(folder_answer, unwatched_folder_answer(&folder_path));
    assert_eq!(
        std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .permissions()
            .mode()
            & 0o7000,
        0
    );
    assert_eq!(
        std::fs::metadata(&folder_path)
            .expect("the metadata reads")
            .permissions()
            .mode()
            & 0o7000,
        0
    );
}

#[test]
fn a_create_over_a_standing_name_answers_exists() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "stood.txt", b"x");
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: path_names_of(&file_path, &[]),
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Exists));
    let folder_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFolder {
            path_names: path_names_of(&file_path, &[]),
            unix_mode: 0o777,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(folder_answer, refused_answer(FileServiceRefusal::Exists));
}

#[test]
fn a_name_of_256_bytes_answers_invalid_name() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let long_name = "a".repeat(256);
    let mut path_names = path_names_of(directory.path(), &[]);
    path_names.push(long_name);
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: path_names.clone(),
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::InvalidName));
}

#[cfg(windows)]
#[test]
fn a_windows_name_with_a_colon_answers_invalid_name() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let mut path_names = path_names_of(directory.path(), &[]);
    path_names.push("a:b".to_string());
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names,
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::InvalidName));
}

#[test]
fn create_link_with_a_relative_target_inside_the_folder() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    make_file(directory.path(), "notes.txt", b"x");
    let link_path = directory.path().join("link.txt");
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateLink {
            path_names: path_names_of(&link_path, &[]),
            link_target: CreatedLinkTarget::Relative {
                target_names: vec!["notes.txt".to_string()],
            },
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(answer, attributes_answer(&link_path));
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(&link_path).expect("the link reads"),
        PathBuf::from("notes.txt")
    );
}

#[test]
fn create_link_climbing_above_the_root_answers_link_target_not_contained() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let link_path = directory.path().join("link.txt");
    let parent_names = path_names_of(directory.path(), &[]);
    let climb_count = if cfg!(windows) {
        parent_names.len()
    } else {
        parent_names.len() + 1
    };
    let target_names: Vec<String> = std::iter::repeat_n("..".to_string(), climb_count).collect();
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateLink {
            path_names: path_names_of(&link_path, &[]),
            link_target: CreatedLinkTarget::Relative { target_names },
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::LinkTargetNotContained)
    );
}

#[test]
fn delete_answers_deleted_and_a_non_empty_folder_answers_not_empty() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "gone.txt", b"x");
    let path_names = path_names_of(&file_path, &[]);
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Delete {
            path_names: path_names.clone(),
            deleted_version: Some(version_of(&path_names)),
        },
    );
    assert_eq!(answer, Some(FileServiceAnswer::Deleted));
    assert!(!file_path.exists());
    let folder_path = directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    make_file(&folder_path, "inside.txt", b"x");
    let folder_names = path_names_of(&folder_path, &[]);
    let folder_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Delete {
            path_names: folder_names.clone(),
            deleted_version: Some(version_of(&folder_names)),
        },
    );
    assert_eq!(folder_answer, refused_answer(FileServiceRefusal::NotEmpty));
}

#[test]
fn a_delete_with_the_wrong_version_answers_changed() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "stood.txt", b"x");
    let path_names = path_names_of(&file_path, &[]);
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Delete {
            path_names: path_names.clone(),
            deleted_version: Some("stale-version".to_string()),
        },
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Changed));
    assert!(file_path.exists());
}

#[test]
fn a_delete_without_a_version_removes_an_empty_folder_and_refuses_a_file() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let folder_path = directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let file_path = make_file(directory.path(), "stood.txt", b"x");
    let mut delete_answers = Vec::new();
    for entry_path in [&folder_path, &file_path] {
        delete_answers.push(exchange_call(
            &test_server.server,
            &FileServiceCall::Delete {
                path_names: path_names_of(entry_path, &[]),
                deleted_version: None,
            },
        ));
    }
    assert_eq!(
        delete_answers,
        [
            Some(FileServiceAnswer::Deleted),
            refused_answer(FileServiceRefusal::NotFolder)
        ]
    );
    assert!(!folder_path.exists());
    assert!(file_path.exists());
}

#[test]
fn a_rename_takes_place_only_for_the_entry_that_its_identity_key_names() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = make_file(directory.path(), "from.txt", b"from");
    let to_path = directory.path().join("to.txt");
    let from_names = path_names_of(&from_path, &[]);
    let mut to_names = path_names_of(directory.path(), &[]);
    to_names.push("to.txt".to_string());
    let rename_with_key = |identity_key: String| {
        exchange_call(
            &test_server.server,
            &FileServiceCall::Rename {
                from_path_names: from_names.clone(),
                to_path_names: to_names.clone(),
                replaced_version: None,
                source_identity_key: Some(identity_key),
            },
        )
    };
    let identity_key = identity_key_of(&from_names);
    assert_eq!(
        rename_with_key("other-identity".to_string()),
        refused_answer(FileServiceRefusal::Changed)
    );
    assert!(!to_path.exists());
    assert_eq!(rename_with_key(identity_key), attributes_answer(&to_path));
    assert!(!from_path.exists());
}

#[test]
fn a_rename_collision_answers_exists_and_a_matching_replace_succeeds() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = make_file(directory.path(), "from.txt", b"from");
    let to_path = make_file(directory.path(), "to.txt", b"to");
    let from_names = path_names_of(&from_path, &[]);
    let to_names = path_names_of(&to_path, &[]);
    let collision_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: from_names.clone(),
            to_path_names: to_names.clone(),
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(collision_answer, refused_answer(FileServiceRefusal::Exists));
    let mismatch_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: from_names.clone(),
            to_path_names: to_names.clone(),
            replaced_version: Some("stale-version".to_string()),
            source_identity_key: None,
        },
    );
    assert_eq!(mismatch_answer, refused_answer(FileServiceRefusal::Changed));
    let replace_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: from_names.clone(),
            to_path_names: to_names.clone(),
            replaced_version: Some(version_of(&to_names)),
            source_identity_key: None,
        },
    );
    assert_eq!(replace_answer, attributes_answer(&to_path));
    assert_eq!(std::fs::read(&to_path).expect("the file reads"), b"from");
    assert!(!from_path.exists());
}

#[cfg(unix)]
fn set_mode(entry_path: &Path, unix_mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(entry_path, std::fs::Permissions::from_mode(unix_mode))
        .expect("the mode is set");
}

#[cfg(unix)]
fn read_unix_mode(entry_path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(entry_path)
        .expect("the metadata reads")
        .permissions()
        .mode()
        & 0o7777
}

fn ask_for_mode(
    test_server: &WriteTestServer,
    entry_path: &Path,
    unix_mode: u32,
) -> Option<FileServiceAnswer> {
    exchange_call(
        &test_server.server,
        &FileServiceCall::SetAttributes {
            path_names: path_names_of(entry_path, &[]),
            known_version: None,
            unix_mode: Some(unix_mode),
            entry_times: EntryTimes::default(),
        },
    )
}

fn ask_for_times(
    test_server: &WriteTestServer,
    entry_path: &Path,
    entry_times: EntryTimes,
) -> Option<FileServiceAnswer> {
    exchange_call(
        &test_server.server,
        &FileServiceCall::SetAttributes {
            path_names: path_names_of(entry_path, &[]),
            known_version: None,
            unix_mode: None,
            entry_times,
        },
    )
}

/// The access time and the modification time of `entry_path`, in nanoseconds
/// since 1970. A link is not followed.
fn read_entry_times(entry_path: &Path) -> (i64, i64) {
    let metadata = std::fs::symlink_metadata(entry_path).expect("the metadata reads");
    (
        compute_unix_nanoseconds(metadata.accessed().expect("an access time")),
        compute_unix_nanoseconds(metadata.modified().expect("a modification time")),
    )
}

/// The entry times that hold the modification time `unix_nanoseconds` alone.
fn modified_at(unix_nanoseconds: i64) -> EntryTimes {
    EntryTimes {
        accessed_time: None,
        modified_time: Some(EntryTime::UnixNanoseconds(unix_nanoseconds)),
    }
}

#[cfg(unix)]
#[test]
fn a_mode_change_gives_the_entry_exactly_the_asked_mode() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "run.sh", b"exit 0");
    for (mode_before, requested_mode, mode_after) in [
        (0o644, 0o600, 0o600),
        (0o600, 0o644, 0o644),
        (0o755, 0o644, 0o644),
        (0o711, 0o600, 0o600),
        (0o755, 0o444, 0o444),
        (0o644, 0o755, 0o755),
        (0o755, 0o000, 0o000),
    ] {
        set_mode(&file_path, mode_before);
        let answer = ask_for_mode(&test_server, &file_path, requested_mode);
        let Some(FileServiceAnswer::AttributesSet { attributes, .. }) = answer else {
            panic!("{mode_before:o} with {requested_mode:o} answered {answer:?}");
        };
        assert_eq!(
            (attributes.unix_mode, read_unix_mode(&file_path)),
            (mode_after, mode_after),
            "{mode_before:o} with {requested_mode:o}"
        );
    }

    let folder_path = directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    set_mode(&folder_path, 0o755);
    ask_for_mode(&test_server, &folder_path, 0o700);
    assert_eq!(read_unix_mode(&folder_path), 0o700);
}

#[test]
fn an_attribute_change_that_names_a_version_leaves_another_entry_unchanged() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "build.sh", b"mine");
    let path_names = path_names_of(&file_path, &[]);
    let known_version = version_of(&path_names);
    let set_known_time = |unix_nanoseconds| {
        exchange_call(
            &test_server.server,
            &FileServiceCall::SetAttributes {
                path_names: path_names.clone(),
                known_version: Some(known_version.clone()),
                unix_mode: None,
                entry_times: modified_at(unix_nanoseconds),
            },
        )
    };

    std::fs::write(&file_path, b"changed bytes").expect("the file changes");
    let answer = set_known_time(1_000_000_000);
    assert!(
        matches!(answer, Some(FileServiceAnswer::AttributesSet { .. })),
        "{answer:?}"
    );
    assert_eq!(read_entry_times(&file_path).1, 1_000_000_000);

    let new_file_path = make_file(directory.path(), "new.sh", b"theirs");
    std::fs::rename(&new_file_path, &file_path).expect("the new file takes the name");
    let (_, new_file_time) = read_entry_times(&file_path);
    assert_eq!(
        set_known_time(2_000_000_000),
        refused_answer(FileServiceRefusal::Changed)
    );
    assert_eq!(read_entry_times(&file_path).1, new_file_time);
}

#[cfg(unix)]
#[test]
fn a_mode_change_keeps_or_clears_a_special_bit_and_never_adds_one() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let folder_path = directory.path().join("shared");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    set_mode(&folder_path, 0o1755);
    ask_for_mode(&test_server, &folder_path, 0o1777);
    assert_eq!(read_unix_mode(&folder_path), 0o1777);
    ask_for_mode(&test_server, &folder_path, 0o755);
    assert_eq!(read_unix_mode(&folder_path), 0o755);

    let file_path = make_file(directory.path(), "tool", b"tool");
    set_mode(&file_path, 0o755);
    for special_bit in [0o4000, 0o2000, 0o1000] {
        assert_eq!(
            ask_for_mode(&test_server, &file_path, special_bit | 0o644),
            refused_answer(FileServiceRefusal::PermissionDenied)
        );
        assert_eq!(read_unix_mode(&file_path), 0o755);
    }
}

#[cfg(unix)]
#[test]
fn a_mode_change_of_a_link_is_refused_and_leaves_its_target() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let target_path = make_file(directory.path(), "target.txt", b"target");
    set_mode(&target_path, 0o644);
    let link_path = directory.path().join("link");
    std::os::unix::fs::symlink(&target_path, &link_path).expect("the link makes");
    assert_eq!(
        ask_for_mode(&test_server, &link_path, 0o600),
        refused_answer(FileServiceRefusal::PermissionDenied)
    );
    assert_eq!(read_unix_mode(&target_path), 0o644);
}

#[cfg(unix)]
#[test]
fn a_mode_change_names_the_version_it_replaced_and_a_mode_the_file_has_writes_nothing() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "a.txt", b"a");
    set_mode(&file_path, 0o644);
    let path_names = path_names_of(&file_path, &[]);
    let first_version = version_of(&path_names);
    std::thread::sleep(FILE_SYSTEM_CLOCK_TICK_WAIT);
    for (requested_mode, is_version_kept) in [(0o644, true), (0o600, false)] {
        let answer = ask_for_mode(&test_server, &file_path, requested_mode);
        let Some(FileServiceAnswer::AttributesSet {
            attributes,
            replaced_version,
        }) = answer
        else {
            panic!("{requested_mode:o} answered {answer:?}");
        };
        assert_eq!(replaced_version.as_ref(), Some(&first_version));
        assert_eq!(attributes.file_version, version_of(&path_names));
        assert_eq!(attributes.file_version == first_version, is_version_kept);
    }
}

/// Give `entry_path` an access time and then several modification times, and
/// check that it has exactly these times and stays the same entry.
fn assert_takes_exact_times(test_server: &WriteTestServer, entry_path: &Path) {
    let path_names = path_names_of(entry_path, &[]);
    let accessed_time_unix_ns = 1_500_000_000_000_000_000;
    ask_for_times(
        test_server,
        entry_path,
        EntryTimes {
            accessed_time: Some(EntryTime::UnixNanoseconds(accessed_time_unix_ns)),
            modified_time: None,
        },
    );
    for modified_time_unix_ns in [
        -1_500_000_000,
        0,
        1_600_000_000_123_456_700,
        2_208_988_800_000_000_000,
    ] {
        let version_before = version_of(&path_names);
        let identity_key_before = identity_key_of(&path_names);
        let answer = ask_for_times(test_server, entry_path, modified_at(modified_time_unix_ns));
        let Some(FileServiceAnswer::AttributesSet {
            attributes,
            replaced_version,
        }) = answer
        else {
            panic!("{modified_time_unix_ns} answered {answer:?}");
        };
        assert_eq!(attributes.modified_time_unix_ns, modified_time_unix_ns);
        assert_eq!(attributes.file_version, version_of(&path_names));
        assert_eq!(attributes.entry_identity_key, identity_key_before);
        assert_eq!(replaced_version, Some(version_before));
        assert_eq!(
            read_entry_times(entry_path),
            (accessed_time_unix_ns, modified_time_unix_ns)
        );
    }
}

#[test]
fn a_time_change_gives_an_entry_exactly_the_asked_times() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "a.txt", b"a");
    let folder_path = directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    assert_takes_exact_times(&test_server, &folder_path);
    assert_takes_exact_times(&test_server, &file_path);
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"a");
}

#[cfg(unix)]
#[test]
fn a_time_change_of_a_link_leaves_the_times_of_its_target() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let target_path = make_file(directory.path(), "target.txt", b"target");
    let link_path = directory.path().join("link");
    std::os::unix::fs::symlink(&target_path, &link_path).expect("the link makes");
    let target_times = read_entry_times(&target_path);
    assert_takes_exact_times(&test_server, &link_path);
    assert_eq!(read_entry_times(&target_path), target_times);
}

#[test]
fn a_time_change_to_now_uses_the_clock_of_the_session_machine() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "a.txt", b"a");
    ask_for_times(&test_server, &file_path, modified_at(0));
    let clock_tick_ns = FILE_SYSTEM_CLOCK_TICK_WAIT.as_nanos() as i64;
    let earliest_time = compute_unix_nanoseconds(std::time::SystemTime::now()) - clock_tick_ns;
    ask_for_times(
        &test_server,
        &file_path,
        EntryTimes {
            accessed_time: None,
            modified_time: Some(EntryTime::Now),
        },
    );
    let latest_time = compute_unix_nanoseconds(std::time::SystemTime::now()) + clock_tick_ns;
    let (_, modified_time_unix_ns) = read_entry_times(&file_path);
    assert!((earliest_time..=latest_time).contains(&modified_time_unix_ns));
}

#[test]
fn a_time_change_of_a_missing_name_answers_not_found() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    assert_eq!(
        ask_for_times(
            &test_server,
            &directory.path().join("missing.txt"),
            modified_at(0)
        ),
        refused_answer(FileServiceRefusal::NotFound)
    );
}

#[test]
fn a_save_gives_the_file_the_times_of_its_edit() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let identity_key = identity_key_of(&path_names);
    let accessed_time_unix_ns = 1_500_000_000_000_000_000;
    for (modified_time_unix_ns, written_bytes, saved_bytes) in [
        (-1_500_000_000, b"WXYZ", b"WXYZefghij"),
        (1_600_000_000_123_456_700, b"1234", b"1234efghij"),
    ] {
        let mut save_call = write_call(&path_names, &version_of(&path_names), 10, &[(0, 4)]);
        if let FileServiceCall::WriteSessionFile { entry_times, .. } = &mut save_call {
            *entry_times = EntryTimes {
                accessed_time: Some(EntryTime::UnixNanoseconds(accessed_time_unix_ns)),
                modified_time: Some(EntryTime::UnixNanoseconds(modified_time_unix_ns)),
            };
        }
        let answer = exchange_call_with_bytes(&test_server.server, &save_call, written_bytes);
        assert_eq!(
            read_entry_times(&file_path),
            (accessed_time_unix_ns, modified_time_unix_ns)
        );
        assert_eq!(answer, saved_answer(&path_names));
        assert_eq!(identity_key_of(&path_names), identity_key);
        assert_eq!(
            std::fs::read(&file_path).expect("the file reads"),
            saved_bytes
        );
    }
}

/// The stat of a new file.
fn make_entry_stat(directory: &TempDir) -> EntryStat {
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let change_target =
        resolve_change_target(&path_names_of(&file_path, &[])).expect("the target resolves");
    find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
        .expect("the entry stats")
}

#[test]
fn a_mode_change_to_the_mode_the_viewer_sees_keeps_the_mode_of_the_entry() {
    let directory = TempDir::new().expect("the directory makes");
    let mut entry_stat = make_entry_stat(&directory);
    for (entry_kind, unix_mode, account_unix_mode, requested_mode, changed_mode) in [
        (FileEntryKind::RegularFile, 0o644, 0o444, 0o444, 0o644),
        (FileEntryKind::RegularFile, 0o755, 0o555, 0o555, 0o755),
        (FileEntryKind::RegularFile, 0o755, 0o555, 0o444, 0o444),
        (FileEntryKind::RegularFile, 0o644, 0o444, 0o600, 0o600),
        (FileEntryKind::Directory, 0o755, 0o555, 0o555, 0o755),
        (FileEntryKind::Directory, 0o755, 0o555, 0o700, 0o700),
    ] {
        entry_stat.entry_kind = entry_kind;
        entry_stat.unix_mode = unix_mode;
        entry_stat.account_unix_mode = account_unix_mode;
        assert_eq!(
            compute_changed_mode(&entry_stat, requested_mode),
            changed_mode,
            "{entry_kind:?} {unix_mode:o} {requested_mode:o}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_save_changes_the_mode_of_an_own_file_that_the_mode_alone_closes() {
    let directory = TempDir::new().expect("the directory makes");
    let mut entry_stat = make_entry_stat(&directory);
    let own_user_id = entry_stat.owner_user_id;
    for (owner_user_id, unix_mode, changed_mode) in [
        (own_user_id, 0o444, Some(0o644)),
        (own_user_id, 0o000, Some(0o600)),
        (own_user_id, 0o4555, Some(0o4755)),
        (own_user_id, 0o644, None),
        (own_user_id + 1, 0o444, None),
    ] {
        entry_stat.owner_user_id = owner_user_id;
        entry_stat.unix_mode = unix_mode;
        assert_eq!(
            find_mode_change_for_save(&entry_stat),
            changed_mode.map(|changed_mode| RecordedModeChange {
                original_mode: unix_mode,
                changed_mode,
            }),
            "{unix_mode:o}"
        );
    }
}

#[cfg(windows)]
#[test]
fn a_save_changes_the_mode_of_a_read_only_file_that_the_account_may_write() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_DATA, FILE_WRITE_DATA};
    let directory = TempDir::new().expect("the directory makes");
    let mut entry_stat = make_entry_stat(&directory);
    for (effective_access, unix_mode, changed_mode) in [
        (Some(FILE_READ_DATA | FILE_WRITE_DATA), 0o444, Some(0o666)),
        (None, 0o444, Some(0o666)),
        (Some(FILE_READ_DATA), 0o444, None),
        (Some(FILE_READ_DATA | FILE_WRITE_DATA), 0o666, None),
    ] {
        entry_stat.effective_access = effective_access;
        entry_stat.unix_mode = unix_mode;
        assert_eq!(
            find_mode_change_for_save(&entry_stat),
            changed_mode.map(|changed_mode| RecordedModeChange {
                original_mode: unix_mode,
                changed_mode,
            }),
            "{effective_access:?} {unix_mode:o}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_mode_change_of_a_name_that_holds_another_entry_changes_no_mode() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "tool", b"old");
    set_mode(&file_path, 0o755);
    let change_target =
        resolve_change_target(&path_names_of(&file_path, &[])).expect("the target resolves");
    let find_tool = || {
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry is found")
    };
    let set_tool_mode = |entry_stat: &EntryStat| {
        set_mode_in_change_folder(
            &change_target.change_folder,
            &change_target.entry_name,
            entry_stat,
            0o4755,
        )
    };

    let first_stat = find_tool();
    let replacement_path = make_file(directory.path(), "tool.new", b"new");
    set_mode(&replacement_path, 0o755);
    std::fs::rename(&replacement_path, &file_path).expect("the replacement moves");
    assert_eq!(set_tool_mode(&first_stat), Err(FileServiceRefusal::Changed));
    assert_eq!(read_unix_mode(&file_path), 0o755);

    let second_stat = find_tool();
    set_mode(&file_path, 0o700);
    assert_eq!(
        set_tool_mode(&second_stat),
        Err(FileServiceRefusal::Changed)
    );
    assert_eq!(read_unix_mode(&file_path), 0o700);

    let third_stat = find_tool();
    std::fs::remove_file(&file_path).expect("the file goes");
    assert_eq!(set_tool_mode(&third_stat), Err(FileServiceRefusal::Changed));
    let target_path = make_file(directory.path(), "target", b"target");
    set_mode(&target_path, 0o755);
    std::os::unix::fs::symlink(&target_path, &file_path).expect("the link makes");
    assert_eq!(set_tool_mode(&third_stat), Err(FileServiceRefusal::Changed));
    assert_eq!(read_unix_mode(&target_path), 0o755);
}

#[cfg(unix)]
#[test]
fn a_file_and_a_folder_that_their_owner_cannot_read_take_a_mode() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "locked.txt", b"locked");
    let folder_path = directory.path().join("locked");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    for (entry_path, mode_before, requested_mode) in [
        (&file_path, 0o000, 0o644),
        (&file_path, 0o200, 0o600),
        (&folder_path, 0o300, 0o700),
        (&folder_path, 0o000, 0o755),
    ] {
        set_mode(entry_path, mode_before);
        let answer = ask_for_mode(&test_server, entry_path, requested_mode);
        assert!(
            matches!(answer, Some(FileServiceAnswer::AttributesSet { .. })),
            "{mode_before:o} answered {answer:?}"
        );
        assert_eq!(read_unix_mode(entry_path), requested_mode);
    }
}

#[cfg(windows)]
#[test]
fn a_mode_without_a_write_bit_makes_a_file_read_only_and_a_write_bit_ends_that() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "a.txt", b"a");
    for (requested_mode, is_read_only) in
        [(0o644, false), (0o444, true), (0o400, true), (0o600, false)]
    {
        let answer = ask_for_mode(&test_server, &file_path, requested_mode);
        assert!(
            matches!(answer, Some(FileServiceAnswer::AttributesSet { .. })),
            "{answer:?}"
        );
        let permissions = std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .permissions();
        assert_eq!(permissions.readonly(), is_read_only, "{requested_mode:o}");
    }
}

#[cfg(unix)]
#[test]
fn a_file_that_replaces_a_program_keeps_its_own_mode() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    for (moved_mode, replaced_mode) in [(0o644, 0o755), (0o600, 0o755), (0o755, 0o644)] {
        let from_path = make_file(directory.path(), "new.tmp", b"new");
        let to_path = make_file(directory.path(), "run.sh", b"old");
        set_mode(&from_path, moved_mode);
        set_mode(&to_path, replaced_mode);
        let to_names = path_names_of(&to_path, &[]);
        let answer = exchange_call(
            &test_server.server,
            &FileServiceCall::Rename {
                from_path_names: path_names_of(&from_path, &[]),
                to_path_names: to_names.clone(),
                replaced_version: Some(version_of(&to_names)),
                source_identity_key: None,
            },
        );
        assert_eq!(answer, attributes_answer(&to_path));
        assert_eq!(
            read_unix_mode(&to_path),
            moved_mode,
            "{moved_mode:o} over {replaced_mode:o}"
        );
    }
}

#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_rename_that_only_changes_case_succeeds() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = make_file(directory.path(), "readme.md", b"case");
    let to_path = directory.path().join("README.md");
    let from_names = path_names_of(&from_path, &[]);
    let to_names = {
        let mut names = path_names_of(directory.path(), &[]);
        names.push("README.md".to_string());
        names
    };
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: from_names,
            to_path_names: to_names,
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(answer, attributes_answer(&to_path));
    assert_eq!(std::fs::read(&to_path).expect("the file reads"), b"case");
}

#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_case_only_different_name_is_not_found_for_a_write_and_exists_for_a_create() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "README.md", b"case");
    let mut other_case_names = path_names_of(directory.path(), &[]);
    other_case_names.push("readme.md".to_string());
    let write_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&other_case_names, "any", 4, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(write_answer, refused_answer(FileServiceRefusal::NotFound));
    let create_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: other_case_names,
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    assert_eq!(create_answer, refused_answer(FileServiceRefusal::Exists));
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"case");
}

#[cfg(windows)]
#[test]
fn a_write_to_a_file_held_open_answers_held_open_by_another_program() {
    use std::os::windows::fs::OpenOptionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "held.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let _held_file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&file_path)
        .expect("the held file opens");
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram
        })
    );
}

#[test]
fn a_commit_permit_holder_makes_a_second_commit_on_the_same_identity_wait_then_answer_changed() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name").clone();
    let entry_stat =
        find_entry_in_change_folder(&change_folder, &entry_name).expect("the entry stats");
    let _held_permit = test_server
        .server
        .write_context
        .commit_gate
        .start_commit(std::slice::from_ref(&entry_stat.identity_key))
        .expect("the permit takes");
    let served_server = Arc::clone(&test_server.server);
    let writer_path_names = path_names.clone();
    let writer_base_version = base_version.clone();
    let second_thread = std::thread::spawn(move || {
        exchange_call_with_bytes(
            &served_server,
            &write_call(&writer_path_names, &writer_base_version, 10, &[(0, 4)]),
            b"WXYZ",
        )
    });
    wait_for_staging_byte_count(&test_server, 4);
    std::fs::write(&file_path, b"ABCDEFGHIJKL").expect("the other writer writes");
    drop(_held_permit);
    let second_answer = second_thread.join().expect("the second write ends");
    assert_eq!(second_answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"ABCDEFGHIJKL"
    );
}

/// One held restore: a journal record whose staging file holds no old
/// bytes, replayed once at start and deferred, with its hold seeded in
/// the write context.
struct HeldRestoreFixture {
    test_server: WriteTestServer,
    _directory: TempDir,
    file_path: PathBuf,
    staging_path: PathBuf,
    record_path: PathBuf,
    half_written_version: String,
}

/// Append the old bytes `abcd` of the backed-up range (0, 4) to the
/// staging file of a held restore fixture.
fn append_backup_to_staging_file(staging_path: &Path) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(staging_path)
        .and_then(|mut staging_file| staging_file.write_all(b"abcd"))
        .expect("the backup writes");
}

fn create_held_restore_fixture() -> HeldRestoreFixture {
    let state_directory = TempDir::new().expect("the state directory makes");
    let write_journal = super::super::write_journal::WriteJournal::open_write_journal(
        state_directory.path(),
        &state_directory.path().join("run"),
    )
    .expect("the journal opens");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"WXYZefghijZZ");
    let path_names = path_names_of(&file_path, &[]);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name");
    let entry_stat =
        find_entry_in_change_folder(&change_folder, entry_name).expect("the entry stats");
    let half_written_version = entry_stat.file_version.clone();
    let write_id = write_journal.create_write_id().expect("the id makes");
    let staging_path = write_journal.resolve_staging_path(&write_id);
    let record_path = write_journal
        .journal_folder()
        .join(format!("{write_id}.journal"));
    std::fs::write(&staging_path, b"WXYZZZ").expect("the staging writes");
    write_journal
        .record_write_step(
            &write_id,
            &super::super::write_journal::JournaledWriteStep::WritingInPlace {
                target_path_names: path_names.clone(),
                target_identity: super::super::write_journal::RecordedFileIdentity::from_entry_stat(
                    &entry_stat,
                ),
                base_version: "stale-base-version".to_string(),
                old_file_length_bytes: 10,
                file_length_bytes: 12,
                written_ranges: vec![
                    WrittenRange {
                        start_offset_byte_count: 0,
                        byte_count: 4,
                    },
                    WrittenRange {
                        start_offset_byte_count: 10,
                        byte_count: 2,
                    },
                ],
                backed_up_ranges: vec![WrittenRange {
                    start_offset_byte_count: 0,
                    byte_count: 4,
                }],
                mode_change: None,
            },
            SyncStrength::Durable,
        )
        .expect("the record writes");
    let replay_counts = write_journal.replay_write_journal();
    assert_eq!(replay_counts.deferred_record_count, 1);
    let (commits_ended_sender, commits_ended_receiver) = mpsc::channel();
    let write_context = super::create_write_context(Some(write_journal), commits_ended_sender);
    let watch_registry = watch::create_watch_registry_with_limit(0);
    let mut server = create_call_server(&watch_registry, &write_context);
    Arc::get_mut(&mut server)
        .expect("the fresh server is unique")
        .subtree_listing_window_duration = Duration::from_secs(3600);
    HeldRestoreFixture {
        test_server: WriteTestServer {
            server,
            _state_directory: state_directory,
            _commits_ended_receiver: commits_ended_receiver,
        },
        _directory: directory,
        file_path,
        staging_path,
        record_path,
        half_written_version,
    }
}

#[test]
fn a_save_checks_for_a_restore_that_started_during_its_upload() {
    let fixture = create_held_restore_fixture();
    let path_names = path_names_of(&fixture.file_path, &[]);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_stat =
        find_entry_in_change_folder(&change_folder, "notes.txt").expect("the entry stats");
    let hold_key = RecordedFileIdentity::from_entry_stat(&entry_stat).restore_hold_key();
    let write_context = &fixture.test_server.server.write_context;
    let permit = write_context
        .commit_gate
        .start_commit(&[entry_stat.identity_key])
        .expect("the first save holds the file");
    write_context.clear_restore_hold(&hold_key);
    let server = Arc::clone(&fixture.test_server.server);
    let call = write_call(&path_names, &fixture.half_written_version, 12, &[(0, 4)]);
    let upload = std::thread::spawn(move || exchange_call_with_bytes(&server, &call, b"QRST"));
    wait_for_staging_byte_count(&fixture.test_server, 4);
    write_context.add_restore_hold(hold_key, fixture.record_path.clone());
    drop(permit);
    assert_eq!(
        upload.join().expect("the upload ends"),
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::RestorePending
        })
    );
    assert_eq!(std::fs::read(&fixture.file_path).unwrap(), b"WXYZefghijZZ");
    assert_eq!(std::fs::read(&fixture.staging_path).unwrap(), b"WXYZZZ");
}

#[test]
fn a_failed_restore_holds_the_file_until_its_record_replays() {
    let fixture = create_held_restore_fixture();
    let path_names = path_names_of(&fixture.file_path, &[]);
    let held_answer = exchange_call_with_bytes(
        &fixture.test_server.server,
        &write_call(&path_names, &fixture.half_written_version, 10, &[(0, 4)]),
        b"QRST",
    );
    assert_eq!(
        held_answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::RestorePending
        })
    );
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"WXYZefghijZZ"
    );
    append_backup_to_staging_file(&fixture.staging_path);
    let replayed_answer = exchange_call_with_bytes(
        &fixture.test_server.server,
        &write_call(&path_names, &fixture.half_written_version, 10, &[(0, 4)]),
        b"QRST",
    );
    assert_eq!(replayed_answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!fixture.record_path.exists());
    assert!(!fixture.staging_path.exists());
    let restored_version = version_of(&path_names);
    let second_answer = exchange_call_with_bytes(
        &fixture.test_server.server,
        &write_call(&path_names, &restored_version, 10, &[(0, 4)]),
        b"QRST",
    );
    assert_eq!(second_answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"QRSTefghij"
    );
}

#[test]
fn a_second_record_for_the_same_file_does_not_replace_a_pending_restore() {
    let fixture = create_held_restore_fixture();
    let path_names = path_names_of(&fixture.file_path, &[]);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_stat =
        find_entry_in_change_folder(&change_folder, "notes.txt").expect("the entry stats");
    let write_context = &fixture.test_server.server.write_context;
    write_context.add_restore_hold(
        RecordedFileIdentity::from_entry_stat(&entry_stat).restore_hold_key(),
        fixture.record_path.with_file_name("retired.journal"),
    );
    let answer = exchange_call(
        &fixture.test_server.server,
        &FileServiceCall::Delete {
            path_names,
            deleted_version: Some(fixture.half_written_version),
        },
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::RestorePending
        })
    );
    assert_eq!(std::fs::read(fixture.file_path).unwrap(), b"WXYZefghijZZ");
}

#[test]
fn a_rename_refuses_a_pending_restore_at_either_name() {
    let fixture = create_held_restore_fixture();
    let other_path = fixture.file_path.with_file_name("other.txt");
    std::fs::write(&other_path, b"other").unwrap();
    for (source_path, destination_path) in [
        (&fixture.file_path, &other_path),
        (&other_path, &fixture.file_path),
    ] {
        let destination_names = path_names_of(destination_path, &[]);
        let answer = exchange_call(
            &fixture.test_server.server,
            &FileServiceCall::Rename {
                from_path_names: path_names_of(source_path, &[]),
                replaced_version: Some(version_of(&destination_names)),
                source_identity_key: None,
                to_path_names: destination_names,
            },
        );
        assert_eq!(
            answer,
            refused_answer(FileServiceRefusal::NotWritable {
                reason: NotWritableReason::RestorePending
            })
        );
        assert_eq!(std::fs::read(&fixture.file_path).unwrap(), b"WXYZefghijZZ");
        assert_eq!(std::fs::read(&other_path).unwrap(), b"other");
    }
}

#[test]
fn a_delete_of_a_held_file_answers_restore_pending() {
    let fixture = create_held_restore_fixture();
    let path_names = path_names_of(&fixture.file_path, &[]);
    let answer = exchange_call(
        &fixture.test_server.server,
        &FileServiceCall::Delete {
            path_names: path_names.clone(),
            deleted_version: Some(fixture.half_written_version.clone()),
        },
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::RestorePending
        })
    );
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"WXYZefghijZZ"
    );
}

#[test]
fn two_calls_on_a_held_file_replay_its_record_once() {
    let fixture = create_held_restore_fixture();
    append_backup_to_staging_file(&fixture.staging_path);
    let path_names = path_names_of(&fixture.file_path, &[]);
    let release_barrier = Arc::new(std::sync::Barrier::new(3));
    let mut call_threads = Vec::new();
    for _call_index in 0..2 {
        let served_server = Arc::clone(&fixture.test_server.server);
        let call_path_names = path_names.clone();
        let call_base_version = fixture.half_written_version.clone();
        let thread_release_barrier = Arc::clone(&release_barrier);
        call_threads.push(std::thread::spawn(move || {
            thread_release_barrier.wait();
            exchange_call_with_bytes(
                &served_server,
                &write_call(&call_path_names, &call_base_version, 10, &[(0, 4)]),
                b"QRST",
            )
        }));
    }
    release_barrier.wait();
    for call_thread in call_threads {
        let call_answer = call_thread.join().expect("the call thread ends");
        assert_eq!(call_answer, refused_answer(FileServiceRefusal::Changed));
    }
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!fixture.record_path.exists());
    assert!(!fixture.staging_path.exists());
}

#[test]
fn a_held_file_replays_its_record_only_under_its_commit_permit() {
    let fixture = create_held_restore_fixture();
    append_backup_to_staging_file(&fixture.staging_path);
    let path_names = path_names_of(&fixture.file_path, &[]);
    let change_target = resolve_change_target(&path_names).expect("the target resolves");
    let entry_stat =
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry stats");
    let commit_permit = fixture
        .test_server
        .server
        .write_context
        .commit_gate
        .start_commit(std::slice::from_ref(&entry_stat.identity_key))
        .expect("the test takes the commit permit");
    let (answer_sender, answer_receiver) = std::sync::mpsc::channel();
    let served_server = Arc::clone(&fixture.test_server.server);
    let call_path_names = path_names.clone();
    let call_base_version = fixture.half_written_version.clone();
    let call_thread = std::thread::spawn(move || {
        let call_answer = exchange_call_with_bytes(
            &served_server,
            &write_call(&call_path_names, &call_base_version, 10, &[(0, 4)]),
            b"QRST",
        );
        answer_sender
            .send(call_answer)
            .expect("the call answer sends");
    });
    assert_eq!(
        answer_receiver.recv_timeout(Duration::from_millis(300)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "the call waits for the commit permit before it replays"
    );
    assert!(fixture.record_path.exists());
    drop(commit_permit);
    assert_eq!(
        answer_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the call answers after the permit is released"),
        refused_answer(FileServiceRefusal::Changed)
    );
    call_thread.join().expect("the call thread ends");
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert!(!fixture.record_path.exists());
}

#[cfg(windows)]
#[test]
fn a_save_while_another_program_holds_the_file_for_writing_answers_held_open() {
    use std::os::windows::fs::OpenOptionsExt;
    let test_server = create_write_test_server();
    let write_journal = test_server
        .server
        .write_context
        .write_journal
        .as_ref()
        .expect("the test server has a journal");
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "held.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let change_target = resolve_change_target(&path_names).expect("the target resolves");
    let entry_stat =
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry stats");
    let _held_file = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
        .open(&file_path)
        .expect("the held file opens");
    let commit_open_result = open_verified_regular_file_for_commit_at(
        &change_target.change_folder.folder,
        &change_target.entry_name,
        &entry_stat.identity_key,
    );
    assert_eq!(
        commit_open_result.map(|_| ()),
        Err(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram
        })
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert_eq!(
        list_names_ending_with(write_journal.journal_folder(), &[".journal"]),
        Vec::<String>::new()
    );
}

#[ignore = "needs a small volume; run by the full-disk CI step"]
#[test]
fn full_disk_write_answers_no_space_and_keeps_the_old_file() {
    #[cfg(target_os = "linux")]
    run_full_disk_test_linux();
    #[cfg(target_os = "macos")]
    run_full_disk_test_macos();
    #[cfg(windows)]
    run_full_disk_test_windows();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        panic!("the full-disk test has no volume helper on this platform");
    }
}

#[cfg(target_os = "linux")]
fn run_full_disk_test_linux() {
    let mount_directory = TempDir::new().expect("the mount directory makes");
    let mount_status = std::process::Command::new("mount")
        .args([
            "-t",
            "tmpfs",
            "-o",
            "size=1m",
            "tmpfs",
            mount_directory.path().to_str().expect("the path fits"),
        ])
        .status()
        .expect("the mount runs");
    assert!(mount_status.success(), "the tmpfs mount succeeds as root");
    let _mount_guard = FullDiskMountGuard {
        mount_path: mount_directory.path().to_path_buf(),
    };
    let file_path = mount_directory.path().join("notes.txt");
    std::fs::write(&file_path, b"abcdefghij").expect("the fixture writes");
    assert_full_disk_write_refused(&file_path);
}

#[cfg(target_os = "macos")]
fn run_full_disk_test_macos() {
    let mount_directory = TempDir::new().expect("the mount directory makes");
    let image_path = mount_directory.path().join("ramdisk.dmg");
    let create_status = std::process::Command::new("hdiutil")
        .args([
            "create",
            "-size",
            "1m",
            "-fs",
            "HFS+",
            "-volname",
            "koshi-ramdisk",
            image_path.to_str().expect("the path fits"),
        ])
        .status()
        .expect("the image create runs");
    assert!(create_status.success(), "the ramdisk image creates");
    let mountpoint = mount_directory.path().join("mounted");
    std::fs::create_dir(&mountpoint).expect("the mountpoint makes");
    let attach_status = std::process::Command::new("hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-mountpoint",
            mountpoint.to_str().expect("the path fits"),
            image_path.to_str().expect("the path fits"),
        ])
        .status()
        .expect("the attach runs");
    assert!(attach_status.success(), "the ramdisk attaches with sudo");
    let _mount_guard = FullDiskMountGuard {
        mount_path: mountpoint.clone(),
    };
    let file_path = mountpoint.join("notes.txt");
    std::fs::write(&file_path, b"abcdefghij").expect("the fixture writes");
    assert_full_disk_write_refused(&file_path);
}

#[cfg(windows)]
fn run_full_disk_test_windows() {
    let directory = TempDir::new().expect("the directory makes");
    let (drive_letter, _virtual_disk_guard) =
        attach_windows_virtual_disk(directory.path(), 16, "ntfs");
    let file_path = PathBuf::from(format!("{drive_letter}:\\notes.txt"));
    std::fs::write(&file_path, b"abcdefghij").expect("the fixture writes");
    assert_full_disk_write_refused(&file_path);
}

/// Attach a new virtual disk of `size_megabytes` inside `directory`,
/// formatted as `file_system` (`ntfs` or `fat32`), at the highest free
/// drive letter from `D` to `Y`. Runs `diskpart`, which needs admin.
/// The call waits until no other test holds a virtual disk. The returned
/// guard detaches the disk.
#[cfg(windows)]
fn attach_windows_virtual_disk(
    directory: &Path,
    size_megabytes: u32,
    file_system: &str,
) -> (char, VirtualDiskGuard) {
    let virtual_disk_turn = VIRTUAL_DISK_TURN_LOCK
        .lock()
        .unwrap_or_else(|poisoned_lock| poisoned_lock.into_inner());
    let vhd_path = directory.join("volume.vhd");
    let drive_letter = ('D'..='Y')
        .rev()
        .find(|drive_letter| !Path::new(&format!("{drive_letter}:\\")).exists())
        .expect("a drive letter is free");
    let attach_script_path = directory.join("attach.txt");
    let detach_script_path = directory.join("detach.txt");
    std::fs::write(
        &attach_script_path,
        format!(
            "create vdisk file=\"{vhd}\" maximum={size_megabytes} type=expandable\nselect vdisk file=\"{vhd}\"\nattach vdisk\ncreate partition primary\nformat fs={file_system} quick\nassign letter={drive_letter}\n",
            vhd = vhd_path.display()
        ),
    )
    .expect("the attach script writes");
    std::fs::write(
        &detach_script_path,
        format!(
            "select vdisk file=\"{}\"\ndetach vdisk\n",
            vhd_path.display()
        ),
    )
    .expect("the detach script writes");
    let attach_status = std::process::Command::new("diskpart")
        .arg("/s")
        .arg(&attach_script_path)
        .status()
        .expect("diskpart runs");
    let virtual_disk_guard = VirtualDiskGuard {
        detach_script_path,
        _virtual_disk_turn: virtual_disk_turn,
    };
    assert!(
        attach_status.success(),
        "the virtual disk attaches and mounts as admin"
    );
    (drive_letter, virtual_disk_guard)
}

/// Held by the one test that has a virtual disk attached, from the
/// drive letter pick until the detach.
#[cfg(windows)]
static VIRTUAL_DISK_TURN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Detaches a test virtual disk when dropped, then gives up the virtual
/// disk turn.
#[cfg(windows)]
struct VirtualDiskGuard {
    detach_script_path: PathBuf,
    _virtual_disk_turn: std::sync::MutexGuard<'static, ()>,
}

#[cfg(windows)]
impl Drop for VirtualDiskGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("diskpart")
            .arg("/s")
            .arg(&self.detach_script_path)
            .status();
    }
}

/// Write four bytes into a new file of `folder_path` as a save does, hold the
/// written handle for 3 seconds, and check that the version read before its
/// close is the version of the file after it. FAT32 keeps times in steps of 2
/// seconds.
#[cfg(windows)]
fn assert_close_keeps_the_saved_version(folder_path: &Path) {
    let file_path = make_file(folder_path, "held.txt", b"abcdefghij");
    let staging_directory = TempDir::new().expect("the staging directory makes");
    let staging_path = make_file(staging_directory.path(), "write.staging", b"WXYZ");
    let mut staging_file = File::open(&staging_path).expect("the staging file opens");
    let mut target_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file_path)
        .expect("the target opens");
    apply_in_place_ranges(
        &mut target_file,
        &mut staging_file,
        &[WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4,
        }],
        10,
        EntryTimes::default(),
        SyncStrength::Durable,
    )
    .expect("the ranges write");
    let saved_version = file_version_of_opened_file(&target_file).expect("the version reads");
    std::thread::sleep(Duration::from_secs(3));
    drop(target_file);
    assert_eq!(version_of(&path_names_of(&file_path, &[])), saved_version);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[cfg(windows)]
#[test]
fn a_saved_version_stays_when_the_written_handle_closes_later_on_ntfs() {
    let directory = TempDir::new().expect("the directory makes");
    assert_close_keeps_the_saved_version(directory.path());
}

#[cfg(windows)]
#[test]
#[ignore = "needs admin for a virtual disk; run by the virtual disk CI step"]
fn virtual_disk_fat32_saved_version_stays_when_the_written_handle_closes_later() {
    let directory = TempDir::new().expect("the directory makes");
    let (drive_letter, _virtual_disk_guard) =
        attach_windows_virtual_disk(directory.path(), 64, "fat32");
    assert_close_keeps_the_saved_version(Path::new(&format!("{drive_letter}:\\")));
}

#[cfg(windows)]
#[test]
#[ignore = "needs admin for a virtual disk; run by the virtual disk CI step"]
fn virtual_disk_fat32_lists_saves_renames_and_deletes_and_refuses_a_case_only_rename() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let (drive_letter, _virtual_disk_guard) =
        attach_windows_virtual_disk(directory.path(), 64, "fat32");
    let folder_path = PathBuf::from(format!("{drive_letter}:\\work"));
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let notes_path = make_file(&folder_path, "notes.txt", b"abcdefghij");
    let draft_path = make_file(&folder_path, "draft.txt", b"draft");
    let notes_names = path_names_of(&notes_path, &[]);
    let listed_folders = crate::file_service::tests::exchange_listing(
        &test_server.server,
        &path_names_of(&folder_path, &[]),
    )
    .expect("the listing answers");
    let listed_version = listed_folders[0]
        .entries
        .iter()
        .find(|listed_entry| listed_entry.entry_name == "notes.txt")
        .expect("the notes entry lists")
        .attributes
        .file_version
        .clone();
    assert_eq!(listed_version, version_of(&notes_names));
    let save_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&notes_names, &listed_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(save_answer, saved_answer(&notes_names));
    assert_eq!(
        std::fs::read(&notes_path).expect("the file reads"),
        b"WXYZefghij"
    );
    let final_path = folder_path.join("final.txt");
    let rename_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: path_names_of(&draft_path, &[]),
            to_path_names: path_names_of(&final_path, &[]),
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(rename_answer, attributes_answer(&final_path));
    assert!(!draft_path.exists());
    let collision_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: path_names_of(&final_path, &[]),
            to_path_names: notes_names.clone(),
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(collision_answer, refused_answer(FileServiceRefusal::Exists));
    let case_only_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: notes_names.clone(),
            to_path_names: path_names_of(&folder_path, &["NOTES.txt"]),
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(
        case_only_answer,
        refused_answer(FileServiceRefusal::RenameUnsupportedByFileSystem)
    );
    let final_names = path_names_of(&final_path, &[]);
    let delete_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Delete {
            path_names: final_names.clone(),
            deleted_version: Some(version_of(&final_names)),
        },
    );
    assert_eq!(delete_answer, Some(FileServiceAnswer::Deleted));
    assert!(!final_path.exists());
    assert_eq!(
        std::fs::read(&notes_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct FullDiskMountGuard {
    mount_path: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for FullDiskMountGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount")
            .arg(&self.mount_path)
            .status();
    }
}

#[cfg(target_os = "macos")]
impl Drop for FullDiskMountGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.mount_path)
            .status();
    }
}

fn assert_full_disk_write_refused(file_path: &Path) {
    let test_server = create_write_test_server();
    let path_names = path_names_of(file_path, &[]);
    let base_version = version_of(&path_names);
    let large_byte_count = 32 * 1024 * 1024u64;
    let range_bytes = vec![b'x'; large_byte_count as usize];
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(
            &path_names,
            &base_version,
            large_byte_count,
            &[(0, large_byte_count)],
        ),
        &range_bytes,
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace
        })
    );
    assert_eq!(
        std::fs::read(file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

#[cfg(windows)]
#[test]
fn a_save_on_windows_keeps_the_identity_and_its_named_stream() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let named_stream_path_text = format!("{}:extra", file_path.display());
    std::fs::write(&named_stream_path_text, b"kept-stream").expect("the named stream writes");
    let path_names = path_names_of(&file_path, &[]);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name").clone();
    let identity_before = find_entry_in_change_folder(&change_folder, &entry_name)
        .expect("the entry stats")
        .identity_key;
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        find_entry_in_change_folder(&change_folder, &entry_name)
            .expect("the entry stats")
            .identity_key,
        identity_before
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    assert_eq!(
        std::fs::read(&named_stream_path_text).expect("the named stream reads"),
        b"kept-stream"
    );
}

#[cfg(unix)]
#[test]
fn a_link_swapped_after_the_open_answers_changed_and_the_link_target_keeps_its_bytes() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let victim_path = make_file(directory.path(), "victim.txt", b"victim-bytes");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let change_folder =
        open_change_folder(&parent_path_names(&path_names)).expect("the folder opens");
    let entry_name = path_names.last().expect("the entry name").clone();
    let entry_stat =
        find_entry_in_change_folder(&change_folder, &entry_name).expect("the entry stats");
    let held_permit = test_server
        .server
        .write_context
        .commit_gate
        .start_commit(std::slice::from_ref(&entry_stat.identity_key))
        .expect("the permit takes");
    let (client_end, server_end) = connected_pair();
    let mut client_end = TimedStreamSocket::from_stream_socket(client_end, Duration::from_secs(20));
    let served_server = Arc::clone(&test_server.server);
    let served_call = write_call(&path_names, &base_version, 10, &[(0, 4)]);
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, &served_call, server_end);
    });
    client_end
        .write_all(b"WXYZ")
        .expect("the range bytes write");
    wait_for_staging_byte_count(&test_server, 4);
    std::fs::remove_file(&file_path).expect("the target removes");
    std::os::unix::fs::symlink(&victim_path, &file_path).expect("the link takes the target place");
    drop(held_permit);
    let _ = client_end.shutdown_write();
    let answer = read_answer_record(&mut client_end).expect("the answer reads");
    server_thread.join().expect("the call thread ends");
    assert_eq!(
        answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::Changed
        }
    );
    assert_eq!(
        std::fs::read(&victim_path).expect("the victim reads"),
        b"victim-bytes"
    );
    assert_eq!(
        std::fs::read_link(&file_path).expect("the link reads"),
        victim_path
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_extended_attribute_survives_a_save() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_c_string =
        std::ffi::CString::new(file_path.as_os_str().as_encoded_bytes()).expect("the path fits");
    let name_c_string = std::ffi::CString::new("user.koshi-test").expect("the name fits");
    let kept_bytes = b"kept";
    #[cfg(target_os = "linux")]
    // SAFETY: the path and name bytes end at a NUL and the value block has the given size.
    let set_result = unsafe {
        libc::setxattr(
            path_c_string.as_ptr(),
            name_c_string.as_ptr(),
            kept_bytes.as_ptr().cast(),
            kept_bytes.len(),
            0,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: the path and name bytes end at a NUL and the value block has the given size.
    let set_result = unsafe {
        libc::setxattr(
            path_c_string.as_ptr(),
            name_c_string.as_ptr(),
            kept_bytes.as_ptr().cast(),
            kept_bytes.len(),
            0,
            0,
        )
    };
    if set_result != 0 {
        let set_error = std::io::Error::last_os_error();
        assert_eq!(
            set_error.raw_os_error(),
            Some(libc::ENOTSUP),
            "the file system refuses xattrs for another reason: {set_error}"
        );
        return;
    }
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    let mut read_back_bytes = [0u8; 64];
    #[cfg(target_os = "linux")]
    // SAFETY: the path and name bytes end at a NUL and the buffer has the given size.
    let read_result = unsafe {
        libc::getxattr(
            path_c_string.as_ptr(),
            name_c_string.as_ptr(),
            read_back_bytes.as_mut_ptr().cast(),
            read_back_bytes.len(),
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: the path and name bytes end at a NUL and the buffer has the given size.
    let read_result = unsafe {
        libc::getxattr(
            path_c_string.as_ptr(),
            name_c_string.as_ptr(),
            read_back_bytes.as_mut_ptr().cast(),
            read_back_bytes.len(),
            0,
            0,
        )
    };
    assert_eq!(read_result, kept_bytes.len() as isize);
    assert_eq!(&read_back_bytes[..read_result as usize], kept_bytes);
}

#[test]
fn a_path_with_a_parent_name_answers_invalid_name_and_changes_nothing() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let inner_path = directory.path().join("inner");
    std::fs::create_dir(&inner_path).expect("the inner folder makes");
    let kept_path = make_file(&inner_path, "kept.txt", b"kept");
    let kept_names = path_names_of(&kept_path, &[]);
    let escaping_names = path_names_of(&inner_path, &["..", "outside.txt"]);
    let parent_names = path_names_of(&inner_path, &[".."]);
    let create_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: escaping_names,
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    let delete_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Delete {
            path_names: parent_names.clone(),
            deleted_version: Some(version_of(&kept_names)),
        },
    );
    let rename_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: kept_names.clone(),
            to_path_names: parent_names,
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(
        create_answer,
        refused_answer(FileServiceRefusal::InvalidName)
    );
    assert_eq!(
        delete_answer,
        refused_answer(FileServiceRefusal::InvalidName)
    );
    assert_eq!(
        rename_answer,
        refused_answer(FileServiceRefusal::InvalidName)
    );
    assert!(!directory.path().join("outside.txt").exists());
    assert_eq!(
        std::fs::read(&kept_path).expect("the kept file reads"),
        b"kept"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_with_write_and_search_but_no_read_permission_takes_a_create_and_a_save() {
    use std::os::unix::fs::PermissionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let folder_path = directory.path().join("drop-box");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let file_path = make_file(&folder_path, "notes.txt", b"abcdefghij");
    let created_path = folder_path.join("new.txt");
    let path_names = path_names_of(&file_path, &[]);
    let created_names = path_names_of(&created_path, &[]);
    let base_version = version_of(&path_names);
    std::fs::set_permissions(&folder_path, std::fs::Permissions::from_mode(0o311))
        .expect("the folder mode sets");
    let create_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFile {
            path_names: created_names,
            unix_mode: 0o666,
            create_request_id: CreateRequestId([7; 16]),
        },
    );
    let save_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    std::fs::set_permissions(&folder_path, std::fs::Permissions::from_mode(0o755))
        .expect("the folder mode restores");
    assert_eq!(create_answer, attributes_answer(&created_path));
    assert_eq!(save_answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[test]
fn a_backup_holds_only_the_overwritten_old_bytes_and_puts_them_back() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    assert_eq!(
        list_backed_up_ranges(
            &[WrittenRange {
                start_offset_byte_count: 8,
                byte_count: 6,
            }],
            10,
            14,
        ),
        vec![WrittenRange {
            start_offset_byte_count: 8,
            byte_count: 2,
        }]
    );
    let backed_up_ranges = list_backed_up_ranges(
        &[WrittenRange {
            start_offset_byte_count: 4,
            byte_count: 4,
        }],
        10,
        6,
    );
    assert_eq!(
        backed_up_ranges,
        vec![
            WrittenRange {
                start_offset_byte_count: 4,
                byte_count: 4,
            },
            WrittenRange {
                start_offset_byte_count: 6,
                byte_count: 4,
            },
        ]
    );
    let mut target_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file_path)
        .expect("the target opens");
    let staging_path = directory.path().join("notes.staging");
    std::fs::write(&staging_path, b"WX").expect("the staging file writes");
    write_backup_into_staging_file(
        &mut target_file,
        &backed_up_ranges,
        &staging_path,
        2,
        SyncStrength::Durable,
    )
    .expect("the backup writes");
    assert_eq!(
        std::fs::read(&staging_path).expect("the staging file reads"),
        b"WXefghghij"
    );
    std::fs::write(&file_path, b"abcdWX").expect("the in-place write lands");
    let mut staging_file = open_verified_staging_file(&staging_path, 2, &backed_up_ranges)
        .expect("the complete staging file opens");
    restore_backed_up_bytes(
        &mut target_file,
        10,
        &mut staging_file,
        2,
        &backed_up_ranges,
    )
    .expect("the old bytes go back");
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

/// The staged write of the range `(0, 4)` holding `staged_bytes`, over a
/// file of 10 bytes that stays 10 bytes long.
fn create_staged_write<'call>(
    write_journal: &WriteJournal,
    written_ranges: &'call [WrittenRange],
    staged_bytes: Option<&[u8]>,
) -> StagedWrite<'call> {
    let write_id = write_journal.create_write_id().expect("the write id makes");
    let staging_path = write_journal.resolve_staging_path(&write_id);
    if let Some(staged_bytes) = staged_bytes {
        std::fs::write(&staging_path, staged_bytes).expect("the staging file writes");
    }
    StagedWrite {
        write_id,
        staging_path,
        written_ranges,
        staged_byte_count: written_ranges
            .iter()
            .map(|written_range| written_range.byte_count)
            .sum(),
        old_file_length_bytes: 10,
        file_length_bytes: 10,
        entry_times: EntryTimes::default(),
    }
}

/// The names in `folder_path` that end with one of `name_endings`.
fn list_names_ending_with(folder_path: &Path, name_endings: &[&str]) -> Vec<String> {
    let mut entry_names: Vec<String> = std::fs::read_dir(folder_path)
        .expect("the folder reads")
        .filter_map(|folder_entry| folder_entry.ok())
        .map(|folder_entry| folder_entry.file_name().to_string_lossy().into_owned())
        .filter(|entry_name| {
            name_endings
                .iter()
                .any(|name_ending| entry_name.ends_with(name_ending))
        })
        .collect();
    entry_names.sort();
    entry_names
}

/// One staged commit of `WXYZ` over the first four bytes of a file that holds
/// `abcdefghij`.
struct StagedCommitFixture {
    test_server: WriteTestServer,
    directory: TempDir,
    file_path: PathBuf,
    path_names: Vec<String>,
    change_target: ChangeTarget,
    entry_stat: EntryStat,
}

fn create_staged_commit_fixture() -> StagedCommitFixture {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let change_target = resolve_change_target(&path_names).expect("the target resolves");
    let entry_stat =
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry stats");
    StagedCommitFixture {
        test_server: create_write_test_server(),
        directory,
        file_path,
        path_names,
        change_target,
        entry_stat,
    }
}

impl StagedCommitFixture {
    /// Make the target read-only.
    fn set_target_read_only(&mut self) {
        set_file_read_only(&self.file_path, true);
        self.entry_stat = find_entry_in_change_folder(
            &self.change_target.change_folder,
            &self.change_target.entry_name,
        )
        .expect("the entry stats");
    }

    /// Replay the journal, and assert that the target is read-only, that it holds
    /// `abcdefghij`, and that no record stands.
    fn assert_replay_leaves_the_old_read_only_file(&self) {
        self.write_journal().replay_write_journal();
        assert_eq!(
            std::fs::read(&self.file_path).expect("the file reads"),
            b"abcdefghij"
        );
        assert!(is_file_read_only(&self.file_path));
        assert_eq!(
            list_names_ending_with(self.write_journal().journal_folder(), &[".journal"]),
            Vec::<String>::new()
        );
        set_file_read_only(&self.file_path, false);
    }

    fn write_journal(&self) -> &WriteJournal {
        let write_journal = &self.test_server.server.write_context.write_journal;
        write_journal
            .as_ref()
            .expect("the test server has a journal")
    }

    /// Run `check_commit` on the commit. The staging file holds `staged_bytes`,
    /// or does not stand with `None`.
    fn with_staged_commit(
        &self,
        staged_bytes: Option<&[u8]>,
        check_commit: impl FnOnce(&StagedCommit<'_>),
    ) {
        let written_ranges = [WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4,
        }];
        let staged_write = create_staged_write(self.write_journal(), &written_ranges, staged_bytes);
        check_commit(&StagedCommit {
            write_context: &self.test_server.server.write_context,
            write_journal: self.write_journal(),
            change_target: &self.change_target,
            path_names: &self.path_names,
            entry_stat: &self.entry_stat,
            base_version: &self.entry_stat.file_version,
            staged_write: &staged_write,
            sync_strength: SyncStrength::Durable,
        });
    }
}

#[test]
fn a_change_after_the_open_refuses_the_commit_before_the_first_target_write() {
    let fixture = create_staged_commit_fixture();
    fixture.with_staged_commit(Some(b"WXYZ"), |staged_commit| {
        let mut commit_target = CommitTarget {
            target_file: std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fixture.file_path)
                .expect("the target opens"),
            commit_version: fixture.entry_stat.file_version.clone(),
            mode_change: None,
        };
        std::fs::write(&fixture.file_path, b"ABCDEFGHIJKL").expect("the other writer writes");
        let prepare_result = staged_commit.prepare_commit(&mut commit_target);
        assert_eq!(prepare_result.map(|_| ()), Err(FileServiceRefusal::Changed));
    });
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"ABCDEFGHIJKL"
    );
    assert_eq!(
        list_names_ending_with(fixture.directory.path(), &[""]),
        vec!["notes.txt".to_string()]
    );
}

/// The disk lost the bytes of the backup and kept its length, and the first four
/// bytes of the upload are the ones that the target has.
#[test]
fn a_replay_of_a_commit_that_stopped_before_its_backup_was_on_disk_changes_no_byte() {
    let mut fixture = create_staged_commit_fixture();
    fixture.set_target_read_only();
    fixture.with_staged_commit(Some(b"abcd"), |staged_commit| {
        let Ok(commit_target) = staged_commit.open_commit_target() else {
            panic!("the target opens");
        };
        drop(commit_target);
        std::fs::write(&staged_commit.staged_write.staging_path, b"abcd\0\0\0\0")
            .expect("the staging file writes");
    });
    fixture.assert_replay_leaves_the_old_read_only_file();
}

#[test]
fn a_replay_of_a_read_only_file_that_was_half_written_puts_the_old_bytes_back() {
    let mut fixture = create_staged_commit_fixture();
    fixture.set_target_read_only();
    fixture.with_staged_commit(Some(b"WXYZ"), |staged_commit| {
        let Ok(mut commit_target) = staged_commit.open_commit_target() else {
            panic!("the target opens");
        };
        staged_commit
            .prepare_commit(&mut commit_target)
            .expect("the commit prepares");
        commit_target
            .target_file
            .seek(SeekFrom::Start(0))
            .expect("the target seeks");
        commit_target
            .target_file
            .write_all(b"WX")
            .expect("the target writes");
    });
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"WXcdefghij"
    );
    fixture.assert_replay_leaves_the_old_read_only_file();
}

/// The target file of the commit is a socket, which no system syncs.
#[cfg(unix)]
#[test]
fn a_commit_whose_mode_does_not_reach_the_disk_keeps_its_record_until_a_replay_syncs_it() {
    let mut fixture = create_staged_commit_fixture();
    fixture.set_target_read_only();
    let write_context = &fixture.test_server.server.write_context;
    fixture.with_staged_commit(Some(b"WXYZ"), |staged_commit| {
        let Ok(opened_target) = staged_commit.open_commit_target() else {
            panic!("the target opens");
        };
        let (unsynced_socket, _peer_socket) =
            std::os::unix::net::UnixStream::pair().expect("the sockets make");
        let commit_target = CommitTarget {
            target_file: File::from(std::os::fd::OwnedFd::from(unsynced_socket)),
            ..opened_target
        };
        assert!(commit_target.target_file.sync_all().is_err());
        let CommitFailure::Undone { refusal, .. } =
            staged_commit.end_unwritten_commit(&commit_target, FileServiceRefusal::NotFound)
        else {
            panic!("the commit is undone");
        };
        assert_eq!(refusal, FileServiceRefusal::NotFound);
    });
    assert_eq!(
        list_names_ending_with(fixture.write_journal().journal_folder(), &[".journal"]).len(),
        1
    );
    assert!(write_context
        .find_restore_holds(&fixture.entry_stat)
        .is_some());

    assert!(write_context
        .start_entry_commit(&[&fixture.entry_stat])
        .is_ok());
    assert!(write_context
        .find_restore_holds(&fixture.entry_stat)
        .is_none());
    fixture.assert_replay_leaves_the_old_read_only_file();
}

#[test]
fn an_in_place_commit_with_no_staging_file_refuses_before_any_write_or_record() {
    let fixture = create_staged_commit_fixture();
    fixture.with_staged_commit(None, |staged_commit| {
        let Err(CommitFailure::Refused(refusal)) = staged_commit.commit() else {
            panic!("the commit is refused at the base version");
        };
        assert_eq!(refusal, FileServiceRefusal::NotFound);
    });
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert_eq!(
        list_names_ending_with(fixture.write_journal().journal_folder(), &[".journal"]),
        Vec::<String>::new()
    );
}

#[test]
fn a_rolled_back_commit_puts_the_old_bytes_back_and_answers_their_version() {
    let fixture = create_staged_commit_fixture();
    fixture.with_staged_commit(Some(b"WXYZ"), |staged_commit| {
        let Ok(mut commit_target) = staged_commit.open_commit_target() else {
            panic!("the target opens");
        };
        let mut staging_file = staged_commit
            .prepare_commit(&mut commit_target)
            .expect("the commit prepares");
        apply_in_place_ranges(
            &mut commit_target.target_file,
            &mut staging_file,
            staged_commit.staged_write.written_ranges,
            staged_commit.staged_write.file_length_bytes,
            staged_commit.staged_write.entry_times,
            staged_commit.sync_strength,
        )
        .expect("the ranges write");
        assert_eq!(
            std::fs::read(&fixture.file_path).expect("the file reads"),
            b"WXYZefghij"
        );
        let refusal = FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace,
        };
        let commit_failure = staged_commit.roll_back(
            &mut commit_target.target_file,
            &mut staging_file,
            refusal.clone(),
        );
        let CommitFailure::Undone {
            refusal: undone_refusal,
            undone_version,
        } = commit_failure
        else {
            panic!("the commit is undone");
        };
        assert_eq!(undone_refusal, refusal);
        assert_eq!(undone_version, version_of(&fixture.path_names));
    });
    assert_eq!(
        std::fs::read(&fixture.file_path).expect("the file reads"),
        b"abcdefghij"
    );
    assert_eq!(
        list_names_ending_with(fixture.write_journal().journal_folder(), &[".journal"]),
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn a_restore_ends_only_the_changed_mode_of_its_own_commit() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let change_target = resolve_change_target(&path_names).expect("the target resolves");
    let identity_key =
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry stats")
            .identity_key;
    for (original_mode, changed_mode, found_mode, restored_mode) in [
        (0o444, 0o644, 0o644, 0o444),
        (0o444, 0o644, 0o444, 0o444),
        (0o000, 0o600, 0o600, 0o000),
        (0o000, 0o600, 0o000, 0o000),
        (0o200, 0o600, 0o200, 0o200),
        (0o444, 0o644, 0o640, 0o640),
        (0o444, 0o644, 0o000, 0o000),
    ] {
        set_mode(&file_path, found_mode);
        assert_eq!(
            restore_recorded_mode(
                &change_target.change_folder,
                &change_target.entry_name,
                &identity_key,
                RecordedModeChange {
                    original_mode,
                    changed_mode,
                },
            ),
            Ok(()),
            "{original_mode:o} {found_mode:o}"
        );
        assert_eq!(
            read_unix_mode(&file_path),
            restored_mode,
            "{original_mode:o} {found_mode:o}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_folder_that_the_account_cannot_read_needs_no_sync() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"x");
    let change_target =
        resolve_change_target(&path_names_of(&file_path, &[])).expect("the target resolves");
    assert!(sync_change_folder(&change_target.change_folder).is_ok());
    set_mode(directory.path(), 0o300);
    let sync_result = sync_change_folder(&change_target.change_folder);
    set_mode(directory.path(), 0o700);
    assert!(sync_result.is_ok(), "{sync_result:?}");
}

#[test]
fn a_delete_whose_entry_changed_after_its_check_answers_changed_and_keeps_the_entry() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "stood.txt", b"x");
    let path_names = path_names_of(&file_path, &[]);
    let change_target = resolve_change_target(&path_names).expect("the target resolves");
    let entry_stat =
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry stats");
    std::fs::write(&file_path, b"xy").expect("the other writer writes");
    assert_eq!(
        delete_verified_entry(
            &change_target,
            &entry_stat.identity_key,
            Some(&entry_stat.file_version)
        ),
        Err(FileServiceRefusal::Changed)
    );
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"xy");
}

#[test]
fn a_look_again_at_a_replaced_or_changed_entry_answers_changed() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "from.txt", b"from");
    let path_names = path_names_of(&file_path, &[]);
    let change_target = resolve_change_target(&path_names).expect("the target resolves");
    let entry_stat =
        find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the entry stats");
    std::fs::write(&file_path, b"from-longer").expect("the other writer writes");
    assert_eq!(
        verify_entry_unchanged(
            &change_target.change_folder,
            &change_target.entry_name,
            &entry_stat.identity_key,
            Some(&entry_stat.file_version),
        )
        .map(|_| ()),
        Err(FileServiceRefusal::Changed)
    );
    std::fs::remove_file(&file_path).expect("the old entry removes");
    let replacement_path = make_file(directory.path(), "replacement.txt", b"other");
    std::fs::rename(&replacement_path, &file_path).expect("another entry takes the name");
    assert_eq!(
        verify_entry_unchanged(
            &change_target.change_folder,
            &change_target.entry_name,
            &entry_stat.identity_key,
            None,
        )
        .map(|_| ()),
        Err(FileServiceRefusal::Changed)
    );
}

/// Run the no-replace rename fallback of one platform without a rename
/// call: [`rename_by_link`] for a file, [`rename_folder_after_free_check`]
/// for a folder.
#[cfg(unix)]
fn run_rename_fallback(
    test_server: &WriteTestServer,
    from_path_names: &[String],
    to_path_names: &[String],
) -> Result<(), FileServiceRefusal> {
    let source_target = resolve_change_target(from_path_names).expect("the source folder opens");
    let destination_target =
        resolve_change_target(to_path_names).expect("the destination folder opens");
    let source_stat =
        find_entry_in_change_folder(&source_target.change_folder, &source_target.entry_name)
            .expect("the source stats");
    let from_c_string =
        c_string_for_entry_name(&source_target.entry_name).expect("the source name converts");
    let to_c_string = c_string_for_entry_name(&destination_target.entry_name)
        .expect("the destination name converts");
    let rename_request = RenameRequest {
        source_target: &source_target,
        destination_target: &destination_target,
        from_path_names,
        to_path_names,
        source_stat: &source_stat,
        should_replace_destination: false,
    };
    if source_stat.entry_kind == FileEntryKind::Directory {
        rename_folder_after_free_check(&rename_request, &from_c_string, &to_c_string)
    } else {
        rename_by_link(
            &rename_request,
            &from_c_string,
            &to_c_string,
            test_server.server.write_context.write_journal.as_ref(),
        )
    }
}

#[cfg(unix)]
#[test]
fn a_rename_by_link_moves_the_file_and_leaves_no_journal_record() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = make_file(directory.path(), "draft.txt", b"draft-bytes");
    std::fs::create_dir(directory.path().join("done")).expect("the folder makes");
    let to_path = directory.path().join("done").join("final.txt");
    assert_eq!(
        run_rename_fallback(
            &test_server,
            &path_names_of(&from_path, &[]),
            &path_names_of(&to_path, &[]),
        ),
        Ok(())
    );
    assert!(!from_path.exists());
    assert_eq!(
        std::fs::read(&to_path).expect("the file reads"),
        b"draft-bytes"
    );
    assert_eq!(
        list_names_ending_with(&journal_folder_of(&test_server), &[".journal"]),
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn a_rename_by_link_onto_a_standing_name_answers_exists_and_keeps_both_files() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = make_file(directory.path(), "draft.txt", b"draft-bytes");
    let to_path = make_file(directory.path(), "final.txt", b"final-bytes");
    assert_eq!(
        run_rename_fallback(
            &test_server,
            &path_names_of(&from_path, &[]),
            &path_names_of(&to_path, &[]),
        ),
        Err(FileServiceRefusal::Exists)
    );
    assert_eq!(
        std::fs::read(&from_path).expect("the file reads"),
        b"draft-bytes"
    );
    assert_eq!(
        std::fs::read(&to_path).expect("the file reads"),
        b"final-bytes"
    );
    assert_eq!(
        list_names_ending_with(&journal_folder_of(&test_server), &[".journal"]),
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn a_rename_by_link_of_a_symbolic_link_moves_the_link_itself() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = directory.path().join("shortcut");
    std::os::unix::fs::symlink("missing-target", &from_path).expect("the link makes");
    let to_path = directory.path().join("renamed-shortcut");
    assert_eq!(
        run_rename_fallback(
            &test_server,
            &path_names_of(&from_path, &[]),
            &path_names_of(&to_path, &[]),
        ),
        Ok(())
    );
    assert!(std::fs::symlink_metadata(&from_path).is_err());
    assert_eq!(
        std::fs::read_link(&to_path).expect("the link reads"),
        PathBuf::from("missing-target")
    );
}

#[cfg(unix)]
#[test]
fn a_folder_rename_after_a_free_check_moves_the_folder_with_its_entries() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = directory.path().join("drafts");
    std::fs::create_dir(&from_path).expect("the folder makes");
    make_file(&from_path, "one.txt", b"one");
    let to_path = directory.path().join("archive");
    assert_eq!(
        run_rename_fallback(
            &test_server,
            &path_names_of(&from_path, &[]),
            &path_names_of(&to_path, &[]),
        ),
        Ok(())
    );
    assert!(!from_path.exists());
    assert_eq!(
        std::fs::read(to_path.join("one.txt")).expect("the file reads"),
        b"one"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_rename_after_a_free_check_onto_an_empty_folder_answers_exists() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = directory.path().join("drafts");
    std::fs::create_dir(&from_path).expect("the folder makes");
    make_file(&from_path, "one.txt", b"one");
    let to_path = directory.path().join("archive");
    std::fs::create_dir(&to_path).expect("the folder makes");
    assert_eq!(
        run_rename_fallback(
            &test_server,
            &path_names_of(&from_path, &[]),
            &path_names_of(&to_path, &[]),
        ),
        Err(FileServiceRefusal::Exists)
    );
    assert_eq!(
        std::fs::read(from_path.join("one.txt")).expect("the file reads"),
        b"one"
    );
    assert!(to_path.is_dir());
    assert_eq!(
        std::fs::read_dir(&to_path)
            .expect("the folder lists")
            .count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn a_rename_onto_another_hard_link_of_the_same_file_answers_unsupported_and_keeps_both_names() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let from_path = make_file(directory.path(), "draft.txt", b"draft-bytes");
    let to_path = directory.path().join("final.txt");
    std::fs::hard_link(&from_path, &to_path).expect("the link makes");
    let answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: path_names_of(&from_path, &[]),
            to_path_names: path_names_of(&to_path, &[]),
            replaced_version: None,
            source_identity_key: None,
        },
    );
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::RenameUnsupportedByFileSystem)
    );
    assert_eq!(
        std::fs::read(&from_path).expect("the file reads"),
        b"draft-bytes"
    );
    assert_eq!(
        std::fs::read(&to_path).expect("the file reads"),
        b"draft-bytes"
    );
}

#[test]
fn a_save_that_starts_while_another_save_of_the_same_file_receives_its_bytes_saves() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let (first_client, first_server_end) = connected_pair();
    let mut first_client =
        TimedStreamSocket::from_stream_socket(first_client, Duration::from_secs(20));
    let first_served_server = Arc::clone(&test_server.server);
    let served_call = write_call(&path_names, &base_version, 10, &[(0, 4)]);
    let first_server_thread = std::thread::spawn(move || {
        serve_one_call(&first_served_server, &served_call, first_server_end);
    });
    first_client
        .write_all(b"WX")
        .expect("the first half writes");
    wait_for_staging_byte_count(&test_server, 2);
    let second_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(4, 2)]),
        b"QR",
    );
    assert_eq!(second_answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdQRghij"
    );
    first_client
        .write_all(b"YZ")
        .expect("the second half writes");
    let _ = first_client.shutdown_write();
    let first_answer = read_answer_record(&mut first_client).ok();
    first_server_thread
        .join()
        .expect("the first call thread ends");
    assert_eq!(first_answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdQRghij"
    );
}

#[test]
fn a_refused_write_reads_every_announced_byte_before_the_stream_ends() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let range_byte_count: u64 = 4 * 1024 * 1024;
    let range_bytes = vec![b'W'; usize::try_from(range_byte_count).expect("the count fits")];
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(
            &path_names,
            "stale-base-version",
            range_byte_count,
            &[(0, range_byte_count)],
        ),
        &range_bytes,
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
}

#[test]
fn a_refused_write_drains_until_its_client_closes_the_stream() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let (client_end, server_end) = connected_pair();
    let mut client_end = TimedStreamSocket::from_stream_socket(client_end, Duration::from_secs(20));
    let served_server = Arc::clone(&test_server.server);
    let (served_sender, served_receiver) = mpsc::channel();
    let served_call = write_call(&path_names, "stale-base-version", 10, &[(0, 4)]);
    std::thread::spawn(move || {
        serve_one_call(&served_server, &served_call, server_end);
        let _ = served_sender.send(());
    });
    let answer = read_answer_record(&mut client_end).ok();
    assert_eq!(answer, refused_answer(FileServiceRefusal::Changed));
    assert_eq!(
        served_receiver.recv_timeout(Duration::from_millis(2500)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    drop(client_end);
    served_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the call ends when its client closes the stream");
}

#[test]
fn a_saved_write_leaves_no_staging_file_and_no_record() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 12, &[(0, 4), (10, 2)]),
        b"WXYZKL",
    );
    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghijKL"
    );
    assert_eq!(
        list_names_ending_with(&journal_folder_of(&test_server), &[".journal", ".staging"]),
        Vec::<String>::new()
    );
}

#[test]
fn range_bytes_that_come_seconds_after_the_call_are_saved() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let (client_end, server_end) = connected_pair();
    let mut client_end = TimedStreamSocket::from_stream_socket(client_end, Duration::from_secs(20));
    let served_server = Arc::clone(&test_server.server);
    let served_call = write_call(&path_names, &base_version, 10, &[(0, 4)]);
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, &served_call, server_end);
    });
    std::thread::sleep(Duration::from_millis(2500));
    client_end
        .write_all(b"WXYZ")
        .expect("the range bytes write");
    let _ = client_end.shutdown_write();
    let answer = read_answer_record(&mut client_end).ok();
    server_thread.join().expect("the call thread ends");

    assert_eq!(answer, saved_answer(&path_names));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
}

#[test]
fn a_file_renamed_over_a_created_file_is_not_taken_for_the_created_file() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("report.md");
    let replacement_path = make_file(directory.path(), "replacement.md", b"another program");
    let path_names = path_names_of(&file_path, &[]);
    let create_request_id = CreateRequestId([9; 16]);
    let write_context = &test_server.server.write_context;

    let create_outcome = serve_create_entry_call(
        write_context,
        &path_names,
        create_request_id,
        |change_target| {
            let created_attributes = create_file_in_change_folder(
                &change_target.change_folder,
                &change_target.entry_name,
                0o666,
            );
            std::fs::rename(&replacement_path, &file_path)
                .expect("another program renames its file over the new one");
            created_attributes.map(Some)
        },
    );
    let find_outcome = serve_find_created_file_call(write_context, &path_names, create_request_id);

    let CallServeOutcome::Answered(FileServiceAnswer::Attributes { attributes, .. }) =
        create_outcome
    else {
        panic!("the create answers the attributes of the file it made");
    };
    assert_ne!(
        attributes,
        read_entry_attributes(&path_names)
            .expect("the path reads")
            .1
    );
    let CallServeOutcome::Refused(find_refusal) = find_outcome else {
        panic!("the replacement is not the created file");
    };
    assert_eq!(find_refusal, FileServiceRefusal::NotFound);
    assert_eq!(
        std::fs::read(&file_path).expect("the replacement reads"),
        b"another program"
    );
}
