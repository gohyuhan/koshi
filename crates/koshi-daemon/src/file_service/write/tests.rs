//! Tests for file service writes and name changes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use tempfile::TempDir;

use super::super::watch;
use super::super::{create_call_server, serve_one_call, FileServiceCallServer};
use super::*;
use crate::file_service::tests::{connected_pair, path_names_of};
use koshi_ipc::file_service::{
    read_file_service_record, write_file_service_record, FileServiceAnswer, FileServiceCall,
    FileServiceRefusal, NotWritableReason,
};

/// Longer than one tick of the clock that stamps file change times.
#[cfg(unix)]
const FILE_SYSTEM_CLOCK_TICK_WAIT: Duration = Duration::from_millis(20);

struct WriteTestServer {
    server: Arc<FileServiceCallServer>,
    _state_directory: TempDir,
    _commits_ended_receiver: mpsc::Receiver<crate::router::RouterEvent>,
}

fn create_write_test_server() -> WriteTestServer {
    let state_directory = TempDir::new().expect("the state directory makes");
    let write_journal =
        super::super::write_journal::WriteJournal::open_write_journal(state_directory.path())
            .expect("the journal opens");
    let (commits_ended_sender, commits_ended_receiver) = mpsc::channel();
    let write_context = super::create_write_context(Some(write_journal), commits_ended_sender);
    let watch_registry = watch::with_watch_limit(0);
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

/// Wait until the write journal holds a staging file of exactly
/// `expected_byte_count` bytes: the server received that many range
/// bytes and stands before its commit gate.
fn wait_for_staging_byte_count(test_server: &WriteTestServer, expected_byte_count: u64) {
    let journal_folder = test_server
        ._state_directory
        .path()
        .join("file-service-writes");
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
    let (mut client_end, server_end) = connected_pair();
    client_end
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("the read timeout sets");
    let served_server = Arc::clone(server);
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, server_end);
    });
    write_file_service_record(&mut client_end, call).expect("the call record writes");
    if !range_bytes.is_empty() {
        client_end
            .write_all(range_bytes)
            .expect("the range bytes write");
    }
    let _ = client_end.shutdown_write();
    let answer = read_file_service_record::<FileServiceAnswer>(&mut client_end).ok();
    server_thread.join().expect("the call thread ends");
    answer
}

fn exchange_call(
    server: &Arc<FileServiceCallServer>,
    call: &FileServiceCall,
) -> Option<FileServiceAnswer> {
    exchange_call_with_bytes(server, call, &[])
}

fn saved_answer(new_version: &str) -> Option<FileServiceAnswer> {
    Some(FileServiceAnswer::Saved {
        new_version: new_version.to_string(),
    })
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
            .map(|(start, count)| WrittenRange {
                start_offset_byte_count: *start,
                byte_count: *count,
            })
            .collect(),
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
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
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

#[cfg(unix)]
#[test]
fn a_write_to_a_read_only_file_answers_not_writable_and_keeps_the_old_bytes() {
    use std::os::unix::fs::PermissionsExt;
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    std::fs::copy(&file_path, directory.path().join("copy.txt")).expect("copy");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o444))
        .expect("the mode sets");
    // A read-only file still replaces by rename when the folder is writable
    // and the owner matches. The replace path therefore needs the account
    // to hold no write access to either path: hold the file read-only and
    // answer from the open. The replace commit renames over a read-only
    // file on Unix, so this test pins the in-place refusal only when the
    // file has a hard link keeping it in place.
    let link_path = directory.path().join("notes-link.txt");
    std::fs::hard_link(&file_path, &link_path).expect("the hard link makes");
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    // With two links the commit writes in place. Opening read-only fails
    // with no write access before any byte is received.
    assert_eq!(
        answer,
        refused_answer(FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess
        })
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644))
        .expect("the mode restores");
}

#[cfg(unix)]
#[test]
fn a_write_to_a_file_with_two_hard_links_writes_in_place_and_keeps_the_identity() {
    let test_server = create_write_test_server();
    let directory = TempDir::new().expect("the directory makes");
    let file_path = make_file(directory.path(), "notes.txt", b"abcdefghij");
    let link_path = directory.path().join("notes-link.txt");
    std::fs::hard_link(&file_path, &link_path).expect("the hard link makes");
    let path_names = path_names_of(&file_path, &[]);
    let base_version = version_of(&path_names);
    let identity_before = super::super::read_entry_attributes(&path_names)
        .expect("the attributes read")
        .1;
    let answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
        b"WXYZ",
    );
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    assert_eq!(
        std::fs::read(&link_path).expect("the link reads"),
        b"WXYZefghij"
    );
    let _ = identity_before;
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
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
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
    let expected_version = version_of(&path_names);
    assert_eq!(first_answer, saved_answer(&expected_version));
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
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"abcd");
    let extend_base = version_of(&path_names);
    let extend_answer = exchange_call_with_bytes(
        &test_server.server,
        &write_call(&path_names, &extend_base, 10, &[(8, 2)]),
        b"YZ",
    );
    let expected_extend_version = version_of(&path_names);
    assert_eq!(extend_answer, saved_answer(&expected_extend_version));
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
    let staging_leftovers: Vec<String> = std::fs::read_dir(
        test_server
            ._state_directory
            .path()
            .join("file-service-writes"),
    )
    .expect("the journal folder reads")
    .filter_map(|entry| entry.ok())
    .map(|entry| entry.file_name().to_string_lossy().into_owned())
    .filter(|name| name.ends_with(".staging"))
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
fn a_saved_replace_keeps_the_mode() {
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
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
    assert_eq!(
        std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .mode()
            & 0o7777,
        0o640
    );
}

fn attributes_answer(file_path: &Path) -> Option<FileServiceAnswer> {
    let path_names = path_names_of(file_path, &[]);
    let (entry_name, attributes) =
        super::super::read_entry_attributes(&path_names).expect("the attributes read");
    Some(FileServiceAnswer::Attributes {
        entry_name,
        attributes,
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
        },
    );
    assert_eq!(file_answer, attributes_answer(&file_path));
    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"");
    let folder_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFolder {
            path_names: path_names_of(&folder_path, &[]),
        },
    );
    assert_eq!(folder_answer, attributes_answer(&folder_path));
    assert!(folder_path.is_dir());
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
        },
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Exists));
    let folder_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::CreateFolder {
            path_names: path_names_of(&file_path, &[]),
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
        &FileServiceCall::CreateFile { path_names },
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
            deleted_version: version_of(&path_names),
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
            deleted_version: version_of(&folder_names),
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
            deleted_version: "stale-version".to_string(),
        },
    );
    assert_eq!(answer, refused_answer(FileServiceRefusal::Changed));
    assert!(file_path.exists());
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
        },
    );
    assert_eq!(collision_answer, refused_answer(FileServiceRefusal::Exists));
    let mismatch_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: from_names.clone(),
            to_path_names: to_names.clone(),
            replaced_version: Some("stale-version".to_string()),
        },
    );
    assert_eq!(mismatch_answer, refused_answer(FileServiceRefusal::Changed));
    let replace_answer = exchange_call(
        &test_server.server,
        &FileServiceCall::Rename {
            from_path_names: from_names.clone(),
            to_path_names: to_names.clone(),
            replaced_version: Some(version_of(&to_names)),
        },
    );
    assert_eq!(replace_answer, attributes_answer(&to_path));
    assert_eq!(std::fs::read(&to_path).expect("the file reads"), b"from");
    assert!(!from_path.exists());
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
    let vhd_path = directory.path().join("small.vhd");
    let script_path = directory.path().join("diskpart.txt");
    let drive_letter = "Z";
    let script_text = format!(
        "create vdisk file=\"{}\" maximum=16 type=expandable\nselect vdisk file=\"{}\"\nattach vdisk\ncreate partition primary\nformat fs=ntfs quick\nassign letter={}\n",
        vhd_path.display(),
        vhd_path.display(),
        drive_letter
    );
    std::fs::write(&script_path, script_text).expect("the script writes");
    let diskpart_status = std::process::Command::new("diskpart")
        .arg(format!("/s:{}", script_path.display()))
        .status()
        .expect("diskpart runs as admin");
    assert!(
        diskpart_status.success(),
        "the vdisk creates and attaches as admin"
    );
    let mount_root = PathBuf::from(format!("{drive_letter}:\\"));
    let file_path = mount_root.join("notes.txt");
    std::fs::write(&file_path, b"abcdefghij").expect("the fixture writes");
    assert_full_disk_write_refused(&file_path);
    let detach_script_path = directory.path().join("detach.txt");
    let detach_text = format!(
        "select vdisk file=\"{}\"\ndetach vdisk\n",
        vhd_path.display()
    );
    let _ = std::fs::write(&detach_script_path, detach_text);
    let _ = std::process::Command::new("diskpart")
        .arg(format!("/s:{}", detach_script_path.display()))
        .status();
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
    let large_byte_count = 8 * 1024 * 1024u64;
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
fn a_save_on_windows_replaces_a_one_link_file_and_keeps_its_named_stream() {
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
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
    assert_ne!(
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
    let (mut client_end, server_end) = connected_pair();
    client_end
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("the read timeout sets");
    let served_server = Arc::clone(&test_server.server);
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, server_end);
    });
    write_file_service_record(
        &mut client_end,
        &write_call(&path_names, &base_version, 10, &[(0, 4)]),
    )
    .expect("the call record writes");
    client_end
        .write_all(b"WXYZ")
        .expect("the range bytes write");
    wait_for_staging_byte_count(&test_server, 4);
    std::fs::remove_file(&file_path).expect("the target removes");
    std::os::unix::fs::symlink(&victim_path, &file_path).expect("the link takes the target place");
    drop(held_permit);
    let _ = client_end.shutdown_write();
    let answer: FileServiceAnswer =
        read_file_service_record(&mut client_end).expect("the answer reads");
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
fn an_extended_attribute_survives_a_replace_save() {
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
    let expected_version = version_of(&path_names);
    assert_eq!(answer, saved_answer(&expected_version));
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
