//! Tests for the file service call server: one test per call and per
//! refusal, one per row of entry kind, the stored-name rule, torn and
//! padded reads, hard links, swapped paths, the subtree rule, and the
//! running-call refusal.

use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use tempfile::TempDir;

use super::*;
use koshi_ipc::file_service::{
    read_file_service_record, FileServiceAnswer, FileServiceCall, FileServiceRefusal,
    NumberedAnswer,
};

/// One call server for tests, with no write journal and no watches.
fn create_test_call_server() -> Arc<FileServiceCallServer> {
    let watch_registry = watch::create_watch_registry_with_limit(0);
    let (commits_ended_sender, _commits_ended_receiver) = mpsc::channel();
    let write_context = write::create_write_context(None, commits_ended_sender);
    let mut server = create_call_server(&watch_registry, &write_context);
    Arc::get_mut(&mut server)
        .expect("the fresh server is unique")
        .subtree_listing_window_duration = Duration::from_secs(3600);
    Arc::get_mut(&mut server)
        .expect("the fresh server is unique")
        .subtree_walk_duration = Duration::from_secs(3600);
    server
}

/// One connected pair of stream sockets.
pub(super) fn connected_pair() -> (StreamSocket, StreamSocket) {
    #[cfg(unix)]
    {
        let (first_end, second_end) =
            std::os::unix::net::UnixStream::pair().expect("the socket pair connects");
        (
            StreamSocket::from_unix_stream(first_end),
            StreamSocket::from_unix_stream(second_end),
        )
    }
    #[cfg(windows)]
    {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
        let listener_address = listener.local_addr().expect("the listener address");
        let client_stream =
            std::net::TcpStream::connect(listener_address).expect("connect to the pair");
        let (server_stream, _) = listener.accept().expect("accept the pair");
        (
            StreamSocket::from_tcp_stream(client_stream),
            StreamSocket::from_tcp_stream(server_stream),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        unreachable!()
    }
}

/// Start one call on a server thread and hand back the client end.
fn start_call(
    server: &Arc<FileServiceCallServer>,
    call: &FileServiceCall,
) -> (StreamSocket, std::thread::JoinHandle<()>) {
    let (client_end, server_end) = connected_pair();
    let served_server = Arc::clone(server);
    let served_call = call.clone();
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, &served_call, server_end);
    });
    let _ = client_end.shutdown_write();
    (client_end, server_thread)
}

/// Read one answer record, without its number.
pub(super) fn read_answer_record(client_end: &mut impl Read) -> io::Result<FileServiceAnswer> {
    read_file_service_record::<NumberedAnswer>(client_end)
        .map(|numbered_answer| numbered_answer.answer)
}

/// Make one call and read its one answer record.
fn exchange_call(server: &Arc<FileServiceCallServer>, call: &FileServiceCall) -> FileServiceAnswer {
    let (mut client_end, server_thread) = start_call(server, call);
    let answer = read_answer_record(&mut client_end).expect("the answer record reads");
    server_thread.join().expect("the call thread ends");
    answer
}

/// One folder of a listing answer, as the records carried it.
#[derive(Debug)]
pub(super) struct ListedFolder {
    folder_path_names: Vec<String>,
    pub(super) entries: Vec<FileServiceEntry>,
    unrepresentable_entry_names: Vec<String>,
    change_watch_number: Option<u64>,
}

/// Make one listing call and read its whole record sequence.
pub(super) fn exchange_listing(
    server: &Arc<FileServiceCallServer>,
    path_names: &[String],
) -> Result<Vec<ListedFolder>, FileServiceRefusal> {
    exchange_listing_call(server, path_names, false)
}

/// Make one listing call with `should_include_subfolders`, and read its whole
/// record sequence.
fn exchange_listing_call(
    server: &Arc<FileServiceCallServer>,
    path_names: &[String],
    should_include_subfolders: bool,
) -> Result<Vec<ListedFolder>, FileServiceRefusal> {
    let (mut client_end, server_thread) = start_call(
        server,
        &FileServiceCall::ListFolder {
            path_names: path_names.to_vec(),
            maximum_entry_count: None,
            should_include_subfolders,
        },
    );
    let mut listed_folders: Vec<ListedFolder> = Vec::new();
    let outcome = loop {
        let answer = read_answer_record(&mut client_end).expect("the listing record reads");
        match answer {
            FileServiceAnswer::FolderEntries {
                folder_path_names,
                entries,
                unrepresentable_entry_names,
            } => {
                assert!(
                    entries.len() + unrepresentable_entry_names.len()
                        <= MAX_LISTED_NAME_COUNT_PER_RECORD
                );
                if let Some(last_folder) = listed_folders.last_mut() {
                    let last_folder: &mut ListedFolder = last_folder;
                    if last_folder.folder_path_names == folder_path_names {
                        last_folder.entries.extend(entries);
                        last_folder
                            .unrepresentable_entry_names
                            .extend(unrepresentable_entry_names);
                        continue;
                    }
                }
                listed_folders.push(ListedFolder {
                    folder_path_names,
                    entries,
                    unrepresentable_entry_names,
                    change_watch_number: None,
                });
            }
            FileServiceAnswer::FolderListed {
                folder_path_names,
                folder:
                    FolderWatchState {
                        change_watch_number,
                        ..
                    },
            } => {
                if let Some(last_folder) = listed_folders.last_mut() {
                    if last_folder.folder_path_names == folder_path_names {
                        last_folder.change_watch_number = change_watch_number;
                        continue;
                    }
                }
                listed_folders.push(ListedFolder {
                    folder_path_names,
                    entries: Vec::new(),
                    unrepresentable_entry_names: Vec::new(),
                    change_watch_number,
                });
            }
            FileServiceAnswer::ListingEnd => break Ok(listed_folders),
            FileServiceAnswer::Refused { refusal } => break Err(refusal),
            other_answer => panic!("the listing record is {other_answer:?}"),
        }
    };
    server_thread.join().expect("the call thread ends");
    outcome
}

/// Make one range call and read its head, bytes and trailer.
fn exchange_range(
    server: &Arc<FileServiceCallServer>,
    path_names: &[String],
    start_offset_byte_count: u64,
    byte_count: u64,
) -> (FileServiceAnswer, Vec<u8>, Option<FileServiceAnswer>) {
    let (mut client_end, server_thread) = start_call(
        server,
        &FileServiceCall::ReadRange {
            path_names: path_names.to_vec(),
            start_offset_byte_count,
            byte_count,
        },
    );
    let head_answer = read_answer_record(&mut client_end).expect("the head record reads");
    let mut range_bytes: Vec<u8> = Vec::new();
    let trailer_answer = match &head_answer {
        FileServiceAnswer::RangeHead {
            byte_count: announced_byte_count,
            ..
        } => {
            range_bytes = vec![0u8; *announced_byte_count as usize];
            client_end
                .read_exact(&mut range_bytes)
                .expect("the range bytes read");
            Some(read_answer_record(&mut client_end).expect("the trailer record reads"))
        }
        _ => None,
    };
    server_thread.join().expect("the call thread ends");
    (head_answer, range_bytes, trailer_answer)
}

/// The path names of `path` from its root, plus `extra_names`.
pub(super) fn path_names_of(path: &Path, extra_names: &[&str]) -> Vec<String> {
    let (parent_path, final_name) = match (path.parent(), path.file_name()) {
        (Some(parent_path), Some(final_name)) => (
            parent_path.to_path_buf(),
            Some(final_name.to_string_lossy().into_owned()),
        ),
        _ => (path.to_path_buf(), None),
    };
    let canonical_parent_path = std::fs::canonicalize(&parent_path).unwrap_or(parent_path);
    let mut path_names = component_names_of(&canonical_parent_path);
    if let Some(final_name) = final_name {
        path_names.push(final_name);
    }
    for extra_name in extra_names {
        path_names.push(extra_name.to_string());
    }
    path_names
}

/// The stored names of `path`'s components, from a canonical path.
fn component_names_of(path: &Path) -> Vec<String> {
    let mut path_names: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_chars = drive_text.chars();
                if let (Some(drive_letter), Some(':')) =
                    (drive_text_chars.next(), drive_text_chars.next())
                {
                    if drive_text_chars.next().is_none() {
                        path_names.push(drive_letter.to_ascii_uppercase().to_string());
                    }
                }
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => path_names.push("..".to_string()),
            Component::Normal(name) => {
                path_names.push(name.to_string_lossy().into_owned());
            }
        }
    }
    path_names
}

fn write_file(path: &Path, content_bytes: &[u8]) {
    std::fs::write(path, content_bytes).expect("the test file writes");
}

#[cfg(unix)]
fn make_symlink(target_path: &Path, link_path: &Path) {
    std::os::unix::fs::symlink(target_path, link_path).expect("the symlink makes");
}

#[cfg(windows)]
fn make_symlink(target_path: &Path, link_path: &Path) {
    let resolved_target_path = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        match link_path.parent() {
            Some(link_parent_path) => link_parent_path.join(target_path),
            None => target_path.to_path_buf(),
        }
    };
    if resolved_target_path.is_dir() {
        std::os::windows::fs::symlink_dir(target_path, link_path).expect("the symlink makes");
    } else {
        std::os::windows::fs::symlink_file(target_path, link_path).expect("the symlink makes");
    }
}

#[cfg(unix)]
fn make_fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let path_bytes = path.as_os_str().as_bytes().to_vec();
    let path_cstring = std::ffi::CString::new(path_bytes).expect("the fifo path is a string");
    // SAFETY: `path_cstring` holds the path bytes with a trailing NUL.
    let make_result = unsafe { libc::mkfifo(path_cstring.as_ptr(), 0o600) };
    assert_eq!(make_result, 0, "the fifo makes");
}

#[cfg(unix)]
#[test]
fn list_roots_on_unix_gives_one_empty_root() {
    let server = create_test_call_server();
    assert_eq!(
        exchange_call(&server, &FileServiceCall::ListRoots),
        FileServiceAnswer::Roots {
            root_path_name_lists: vec![Vec::<String>::new()],
        }
    );
}

#[cfg(windows)]
#[test]
fn list_roots_on_windows_gives_one_root_per_present_drive() {
    let server = create_test_call_server();
    let answer = exchange_call(&server, &FileServiceCall::ListRoots);
    let FileServiceAnswer::Roots {
        root_path_name_lists,
    } = answer
    else {
        panic!("the answer is {answer:?}");
    };
    assert!(root_path_name_lists.iter().any(|root_names| {
        root_names.len() == 1
            && root_names[0]
                .chars()
                .all(|letter| letter.is_ascii_alphabetic())
    }));
    assert!(!root_path_name_lists.contains(&Vec::<String>::new()));
}

#[cfg(windows)]
#[test]
fn listing_a_drive_root_opens_the_uppercase_drive_and_reads_its_entries() {
    let test_directory = TempDir::new().expect("the directory opens");
    let drive = path_names_of(test_directory.path(), &[])[0].clone();
    let (names, drive_folder) =
        open_listed_folder(&[drive.to_ascii_lowercase()]).expect("the drive opens");
    assert_eq!(names, vec![drive]);
    let mut entries = read_folder_entries(drive_folder).expect("the drive reads");
    entries
        .next()
        .expect("the drive contains the test folder")
        .expect("the first entry reads");
}

fn make_listing_fixture() -> (TempDir, PathBuf) {
    let test_directory = TempDir::new().expect("the test directory makes");
    let folder_path = test_directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    write_file(&folder_path.join("b.txt"), b"bb");
    write_file(&folder_path.join("a.txt"), b"a");
    std::fs::create_dir(folder_path.join("sub")).expect("the subfolder makes");
    make_symlink(&folder_path.join("a.txt"), &folder_path.join("link.txt"));
    (test_directory, folder_path)
}

#[test]
fn list_folder_answers_every_entry_with_attributes() {
    let (_test_directory, folder_path) = make_listing_fixture();
    let server = create_test_call_server();
    let folder_names = path_names_of(&folder_path, &[]);
    let listed_folders = exchange_listing(&server, &folder_names).expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    let listed_folder = &listed_folders[0];
    assert_eq!(listed_folder.folder_path_names, folder_names);
    assert_eq!(listed_folder.change_watch_number, None);
    assert!(listed_folder.unrepresentable_entry_names.is_empty());
    let mut entry_names: Vec<&str> = listed_folder
        .entries
        .iter()
        .map(|entry| entry.entry_name.as_str())
        .collect();
    entry_names.sort_unstable();
    assert_eq!(entry_names, ["a.txt", "b.txt", "link.txt", "sub"]);
    let a_entry = listed_folder
        .entries
        .iter()
        .find(|entry| entry.entry_name == "a.txt")
        .expect("the a entry lists");
    assert_eq!(a_entry.attributes.entry_kind, FileEntryKind::RegularFile);
    assert_eq!(a_entry.attributes.file_length_bytes, 1);
    let link_entry = listed_folder
        .entries
        .iter()
        .find(|entry| entry.entry_name == "link.txt")
        .expect("the link entry lists");
    assert_eq!(
        link_entry.attributes.entry_kind,
        FileEntryKind::SymbolicLink
    );
    let (_, a_attributes) = read_entry_attributes(&path_names_of(&folder_path, &["a.txt"]))
        .expect("the attributes read");
    assert_eq!(a_entry.attributes, a_attributes);
}

#[test]
fn read_attributes_carries_the_kind_and_length_of_each_entry_kind() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"12345");
    let folder_path = test_directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let link_path = test_directory.path().join("link");
    make_symlink(&file_path, &link_path);
    let server = create_test_call_server();

    let (file_name, file_attributes) =
        read_entry_attributes(&path_names_of(&file_path, &[])).expect("the file attributes read");
    assert_eq!(file_name, "file.txt");
    assert_eq!(file_attributes.entry_kind, FileEntryKind::RegularFile);
    assert_eq!(file_attributes.file_length_bytes, 5);
    assert!(!file_attributes.file_version.is_empty());

    let (_folder_name, folder_attributes) =
        read_entry_attributes(&path_names_of(&folder_path, &[])).expect("the folder attributes");
    assert_eq!(folder_attributes.entry_kind, FileEntryKind::Directory);

    let (_link_name, link_attributes) =
        read_entry_attributes(&path_names_of(&link_path, &[])).expect("the link attributes read");
    assert_eq!(link_attributes.entry_kind, FileEntryKind::SymbolicLink);

    let missing_answer = exchange_call(
        &server,
        &FileServiceCall::ReadAttributes {
            path_names: path_names_of(&test_directory.path().join("missing.txt"), &[]),
        },
    );
    assert!(matches!(
        missing_answer,
        FileServiceAnswer::EntryAbsent { .. }
    ));
}

#[test]
fn read_attributes_of_a_missing_path_answers_not_found() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadAttributes {
            path_names: path_names_of(&test_directory.path().join("missing"), &[]),
        },
    );
    assert!(matches!(answer, FileServiceAnswer::EntryAbsent { .. }));
}

#[test]
fn read_calls_answer_invalid_name_for_each_shared_invalid_name() {
    let server = create_test_call_server();
    for invalid_names in [
        vec!["".to_string()],
        vec![".".to_string()],
        vec!["..".to_string()],
        vec!["a/b".to_string()],
        vec!["a\\b".to_string()],
        vec!["a\0b".to_string()],
    ] {
        let answer = exchange_call(
            &server,
            &FileServiceCall::ReadAttributes {
                path_names: invalid_names.clone(),
            },
        );
        assert_eq!(
            answer,
            FileServiceAnswer::Refused {
                refusal: FileServiceRefusal::InvalidName
            },
            "names {invalid_names:?}"
        );
    }
}

#[cfg(windows)]
#[test]
fn read_calls_answer_invalid_name_when_the_drive_name_is_not_one_letter() {
    let server = create_test_call_server();
    for invalid_names in [
        vec!["CA".to_string(), "x".to_string()],
        vec!["1".to_string(), "x".to_string()],
        vec![],
    ] {
        let answer = exchange_call(
            &server,
            &FileServiceCall::ReadAttributes {
                path_names: invalid_names.clone(),
            },
        );
        assert_eq!(
            answer,
            FileServiceAnswer::Refused {
                refusal: FileServiceRefusal::InvalidName
            },
            "names {invalid_names:?}"
        );
    }
}

#[cfg(windows)]
#[test]
fn read_calls_answer_invalid_name_for_each_windows_invalid_name() {
    let server = create_test_call_server();
    for invalid_name in ["a:b", "a*b", "CON", "file.", "file "] {
        let answer = exchange_call(
            &server,
            &FileServiceCall::ReadAttributes {
                path_names: vec!["C".to_string(), invalid_name.to_string()],
            },
        );
        assert_eq!(
            answer,
            FileServiceAnswer::Refused {
                refusal: FileServiceRefusal::InvalidName
            },
            "name {invalid_name:?}"
        );
    }
}

#[test]
fn list_folder_on_a_regular_file_answers_not_folder() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"x");
    let server = create_test_call_server();
    let listing_result = exchange_listing(&server, &path_names_of(&file_path, &[]));
    assert_eq!(
        listing_result.expect_err("the listing is refused"),
        FileServiceRefusal::NotFolder
    );
}

#[test]
fn list_folder_on_a_symlink_answers_not_folder() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let folder_path = test_directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let link_path = test_directory.path().join("link");
    make_symlink(&folder_path, &link_path);
    let server = create_test_call_server();
    let listing_result = exchange_listing(&server, &path_names_of(&link_path, &[]));
    assert_eq!(
        listing_result.expect_err("the listing is refused"),
        FileServiceRefusal::NotFolder
    );
}

#[test]
fn read_range_on_a_folder_answers_not_regular_file() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let server = create_test_call_server();
    let (head_answer, range_bytes, trailer_answer) =
        exchange_range(&server, &path_names_of(test_directory.path(), &[]), 0, 4);
    assert_eq!(
        head_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotRegularFile
        }
    );
    assert!(range_bytes.is_empty());
    assert!(trailer_answer.is_none());
}

#[test]
fn read_range_on_a_symlink_answers_not_regular_file() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"1234");
    let link_path = test_directory.path().join("link");
    make_symlink(&file_path, &link_path);
    let server = create_test_call_server();
    let (head_answer, range_bytes, _) =
        exchange_range(&server, &path_names_of(&link_path, &[]), 0, 4);
    assert_eq!(
        head_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotRegularFile
        }
    );
    assert!(range_bytes.is_empty());
}

#[test]
fn read_link_on_a_regular_file_answers_not_link() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"x");
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: path_names_of(&file_path, &[]),
        },
    );
    assert_eq!(
        answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotLink
        }
    );
}

fn patterned_bytes(byte_count: usize) -> Vec<u8> {
    (0..byte_count)
        .map(|byte_index| (byte_index % 251) as u8)
        .collect()
}

#[test]
fn read_range_returns_the_exact_bytes_of_the_asked_range() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_content = patterned_bytes(512);
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, &file_content);
    let server = create_test_call_server();
    let (head_answer, range_bytes, trailer_answer) =
        exchange_range(&server, &path_names_of(&file_path, &[]), 10, 100);
    let FileServiceAnswer::RangeHead {
        file_version,
        byte_count,
    } = &head_answer
    else {
        panic!("the head answer is {head_answer:?}");
    };
    assert_eq!(*byte_count, 100);
    assert_eq!(range_bytes, file_content[10..110]);
    assert_eq!(
        trailer_answer,
        Some(FileServiceAnswer::RangeTrailer {
            file_version: file_version.clone(),
            file_byte_count: 100,
        })
    );
}

#[test]
fn read_range_past_end_of_file_reads_to_end_of_file() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, b"0123456789");
    let server = create_test_call_server();
    let (head_answer, range_bytes, _) =
        exchange_range(&server, &path_names_of(&file_path, &[]), 5, 1000);
    let FileServiceAnswer::RangeHead {
        byte_count: announced_byte_count,
        ..
    } = &head_answer
    else {
        panic!("the head answer is {head_answer:?}");
    };
    assert_eq!(*announced_byte_count, 5);
    assert_eq!(range_bytes, b"56789");
}

#[test]
fn read_range_at_end_of_file_reads_zero_bytes_with_equal_versions() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, b"0123456789");
    let (_, attributes_before) =
        read_entry_attributes(&path_names_of(&file_path, &[])).expect("the attributes read");
    let server = create_test_call_server();
    let (head_answer, range_bytes, trailer_answer) =
        exchange_range(&server, &path_names_of(&file_path, &[]), 10, 10);
    assert_eq!(
        head_answer,
        FileServiceAnswer::RangeHead {
            file_version: attributes_before.file_version.clone(),
            byte_count: 0,
        }
    );
    assert!(range_bytes.is_empty());
    assert_eq!(
        trailer_answer,
        Some(FileServiceAnswer::RangeTrailer {
            file_version: attributes_before.file_version,
            file_byte_count: 0,
        })
    );
}

#[test]
fn file_version_changes_when_the_file_length_changes() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, b"1234");
    let file_names = path_names_of(&file_path, &[]);
    let (_, first_attributes) =
        read_entry_attributes(&file_names).expect("the first attributes read");
    let mut appended_file = std::fs::OpenOptions::new()
        .append(true)
        .open(&file_path)
        .expect("the file opens for append");
    appended_file.write_all(b"x").expect("the byte appends");
    drop(appended_file);
    let (_, second_attributes) =
        read_entry_attributes(&file_names).expect("the second attributes read");
    assert_ne!(
        first_attributes.file_version,
        second_attributes.file_version
    );
    assert_eq!(second_attributes.file_length_bytes, 5);
}

#[test]
fn file_version_is_stable_across_reads_of_one_unchanged_file() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, b"1234");
    let file_names = path_names_of(&file_path, &[]);
    let (_, first_attributes) =
        read_entry_attributes(&file_names).expect("the first attributes read");
    let (_, second_attributes) =
        read_entry_attributes(&file_names).expect("the second attributes read");
    assert_eq!(
        first_attributes.file_version,
        second_attributes.file_version
    );
}

/// A writer that changes one file on its first write, then sinks.
struct MutatingWriter {
    file_path: PathBuf,
    has_mutated: bool,
    sink_bytes: Vec<u8>,
}

impl Write for MutatingWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if !self.has_mutated {
            self.has_mutated = true;
            let mut appended_file = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.file_path)?;
            appended_file.write_all(b"x")?;
        }
        self.sink_bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A writer that truncates one file on its first write, then sinks.
struct TruncatingWriter {
    file_path: PathBuf,
    has_mutated: bool,
    sink_bytes: Vec<u8>,
}

impl Write for TruncatingWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if !self.has_mutated {
            self.has_mutated = true;
            let truncating_file = std::fs::OpenOptions::new()
                .write(true)
                .open(&self.file_path)?;
            truncating_file.set_len(1000)?;
        }
        self.sink_bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn read_range_reports_a_changed_trailer_version_when_the_file_changes_mid_read() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, &vec![b'a'; 8192]);
    let (_, attributes_before) =
        read_entry_attributes(&path_names_of(&file_path, &[])).expect("the attributes read");
    let mut opened_file = std::fs::File::open(&file_path).expect("the file opens");
    let mut mutating_writer = MutatingWriter {
        file_path: file_path.clone(),
        has_mutated: false,
        sink_bytes: Vec::new(),
    };
    let (version_after, file_byte_count) =
        copy_range_to_writer(&mut opened_file, 0, 8192, &mut mutating_writer)
            .expect("the range copies");
    assert_ne!(version_after, attributes_before.file_version);
    assert_eq!(file_byte_count, 8192);
    assert_eq!(mutating_writer.sink_bytes.len(), 8192);
}

#[test]
fn copy_range_pads_zero_bytes_after_a_read_error() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, b"never read");
    let mut write_only_file = std::fs::OpenOptions::new()
        .write(true)
        .open(&file_path)
        .expect("the file opens");
    let mut sink_bytes = Vec::new();
    let copy_result = copy_range_to_writer(&mut write_only_file, 0, 10, &mut sink_bytes);
    assert!(
        matches!(copy_result, Err(RangeCopyError::File(_))),
        "{copy_result:?}"
    );
    assert_eq!(sink_bytes, [0; 10]);
}

/// Read one range answer from `client_end`: the bytes and the trailer, or the
/// refusal.
fn read_range_answer(
    client_end: &mut impl Read,
) -> Result<(Vec<u8>, FileServiceAnswer), FileServiceRefusal> {
    match read_answer_record(client_end).expect("the head record reads") {
        FileServiceAnswer::RangeHead { byte_count, .. } => {
            let mut range_bytes = vec![0; byte_count as usize];
            client_end
                .read_exact(&mut range_bytes)
                .expect("the bytes read");
            let trailer_answer = read_answer_record(client_end).expect("the trailer record reads");
            Ok((range_bytes, trailer_answer))
        }
        FileServiceAnswer::Refused { refusal } => Err(refusal),
        other_answer => panic!("the head record is {other_answer:?}"),
    }
}

#[test]
fn read_small_files_answers_each_file_in_order_and_goes_on_after_a_refusal() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let first_folder = test_directory.path().join("first");
    let second_folder = test_directory.path().join("second");
    std::fs::create_dir(&first_folder).expect("the first folder makes");
    std::fs::create_dir(&second_folder).expect("the second folder makes");
    let long_content = patterned_bytes(MAX_SMALL_FILE_BYTE_COUNT as usize + 1);
    write_file(&first_folder.join("a.txt"), b"first a");
    write_file(&first_folder.join("empty.txt"), b"");
    write_file(&first_folder.join("long.bin"), &long_content);
    write_file(&second_folder.join("a.txt"), b"second a");
    let server = create_test_call_server();
    let name_list = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let (mut client_end, server_thread) = start_call(
        &server,
        &FileServiceCall::ReadSmallFiles {
            folders: vec![
                SmallFilesOfFolder {
                    folder_path_names: path_names_of(&first_folder, &[]),
                    file_names: name_list(&["a.txt", "gone.txt", "empty.txt", "long.bin", ".."]),
                },
                SmallFilesOfFolder {
                    folder_path_names: path_names_of(&second_folder, &[]),
                    file_names: name_list(&["a.txt"]),
                },
            ],
        },
    );
    let answers: Vec<Result<Vec<u8>, FileServiceRefusal>> = (0..6)
        .map(|_| read_range_answer(&mut client_end).map(|(range_bytes, _)| range_bytes))
        .collect();
    assert_eq!(
        answers,
        [
            Ok(b"first a".to_vec()),
            Err(FileServiceRefusal::NotFound),
            Ok(Vec::new()),
            Ok(long_content[..MAX_SMALL_FILE_BYTE_COUNT as usize].to_vec()),
            Err(FileServiceRefusal::InvalidName),
            Ok(b"second a".to_vec()),
        ]
    );
    assert_eq!(client_end.read(&mut [0; 1]).expect("the stream ends"), 0);
    server_thread.join().expect("the call thread ends");
}

#[test]
fn copy_range_pads_zero_bytes_after_a_short_read() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_content = patterned_bytes(200_000);
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, &file_content);
    let (_, attributes_before) =
        read_entry_attributes(&path_names_of(&file_path, &[])).expect("the attributes read");
    let mut opened_file = std::fs::File::open(&file_path).expect("the file opens");
    let mut truncating_writer = TruncatingWriter {
        file_path: file_path.clone(),
        has_mutated: false,
        sink_bytes: Vec::new(),
    };
    let (version_after, file_byte_count) =
        copy_range_to_writer(&mut opened_file, 0, 200_000, &mut truncating_writer)
            .expect("the range copies");
    assert_ne!(version_after, attributes_before.file_version);
    assert_eq!(file_byte_count, 64 * 1024);
    let mut expected_bytes = file_content[..64 * 1024].to_vec();
    expected_bytes.resize(200_000, 0);
    assert_eq!(truncating_writer.sink_bytes, expected_bytes);
}

#[test]
fn open_verified_answers_changed_when_the_path_becomes_a_symlink_after_the_lstat() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let stood_file_path = test_directory.path().join("stood.txt");
    write_file(&stood_file_path, b"stood");
    let other_file_path = test_directory.path().join("other.txt");
    write_file(&other_file_path, b"other content");
    let (_, stood_attributes) =
        read_entry_attributes(&path_names_of(&stood_file_path, &[])).expect("the attributes read");
    let resolved_before_swap =
        resolve_entry_path(&path_names_of(&stood_file_path, &[])).expect("the path resolves");
    let named_identity_key = stat_entry(&resolved_before_swap)
        .expect("the stat reads")
        .identity_key;
    let _ = stood_attributes;
    std::fs::remove_file(&stood_file_path).expect("the stood file leaves");
    make_symlink(&other_file_path, &stood_file_path);
    let open_result = open_verified_regular_file_at(
        &resolved_before_swap.parent_folder,
        "stood.txt",
        &named_identity_key,
        FileOpenAccess::Read,
    );
    assert!(
        matches!(open_result, Err(FileServiceRefusal::Changed)),
        "the open result is {open_result:?}"
    );
}

#[test]
fn open_verified_answers_changed_when_the_path_becomes_another_regular_file_after_the_lstat() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let stood_file_path = test_directory.path().join("stood.txt");
    write_file(&stood_file_path, b"stood");
    let other_file_path = test_directory.path().join("other.txt");
    write_file(&other_file_path, b"other content, longer");
    let resolved_before_swap =
        resolve_entry_path(&path_names_of(&stood_file_path, &[])).expect("the path resolves");
    let named_identity_key = stat_entry(&resolved_before_swap)
        .expect("the stat reads")
        .identity_key;
    std::fs::rename(&other_file_path, &stood_file_path).expect("the other file replaces");
    let open_result = open_verified_regular_file_at(
        &resolved_before_swap.parent_folder,
        "stood.txt",
        &named_identity_key,
        FileOpenAccess::Read,
    );
    assert!(
        matches!(open_result, Err(FileServiceRefusal::Changed)),
        "the open result is {open_result:?}"
    );
}

#[cfg(unix)]
#[test]
fn open_verified_answers_changed_when_the_path_becomes_a_fifo_after_the_lstat() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let stood_file_path = test_directory.path().join("stood.txt");
    write_file(&stood_file_path, b"stood");
    let resolved_before_swap =
        resolve_entry_path(&path_names_of(&stood_file_path, &[])).expect("the path resolves");
    let named_identity_key = stat_entry(&resolved_before_swap)
        .expect("the stat reads")
        .identity_key;
    std::fs::remove_file(&stood_file_path).expect("the stood file leaves");
    make_fifo(&stood_file_path);
    let open_result = open_verified_regular_file_at(
        &resolved_before_swap.parent_folder,
        "stood.txt",
        &named_identity_key,
        FileOpenAccess::Read,
    );
    assert!(
        matches!(open_result, Err(FileServiceRefusal::Changed)),
        "the open result is {open_result:?}"
    );
}

#[test]
fn two_hard_links_read_the_same_bytes_with_the_same_version() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let first_file_path = test_directory.path().join("first.bin");
    write_file(&first_file_path, b"shared bytes");
    let second_file_path = test_directory.path().join("second.bin");
    std::fs::hard_link(&first_file_path, &second_file_path).expect("the hard link makes");
    let server = create_test_call_server();
    let first_names = path_names_of(&first_file_path, &[]);
    let second_names = path_names_of(&second_file_path, &[]);
    let (_, first_attributes) =
        read_entry_attributes(&first_names).expect("the first attributes read");
    let (_, second_attributes) =
        read_entry_attributes(&second_names).expect("the second attributes read");
    assert_eq!(
        first_attributes.file_version,
        second_attributes.file_version
    );
    let (_, first_bytes, _) = exchange_range(&server, &first_names, 0, 100);
    let (_, second_bytes, _) = exchange_range(&server, &second_names, 0, 100);
    assert_eq!(first_bytes, b"shared bytes");
    assert_eq!(second_bytes, b"shared bytes");
}

/// The mode that the listing of `folder_path` and one attribute read both
/// answer for `entry_name`.
fn read_answered_mode(folder_path: &Path, entry_name: &str) -> u32 {
    let server = create_test_call_server();
    let listed_folders =
        exchange_listing(&server, &path_names_of(folder_path, &[])).expect("the listing answers");
    let listed_entry = listed_folders[0]
        .entries
        .iter()
        .find(|folder_entry| folder_entry.entry_name == entry_name)
        .expect("the entry lists");
    let (_, read_attributes) = read_entry_attributes(&path_names_of(folder_path, &[entry_name]))
        .expect("the attributes read");
    assert_eq!(listed_entry.attributes, read_attributes);
    read_attributes.unix_mode
}

#[cfg(unix)]
#[test]
fn a_file_of_the_host_account_shows_its_own_mode() {
    use std::os::unix::fs::PermissionsExt;
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"text");
    for unix_mode in [0o644, 0o444, 0o600, 0o200, 0o755, 0o070] {
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(unix_mode))
            .expect("the mode sets");
        assert_eq!(
            read_answered_mode(test_directory.path(), "file.txt"),
            unix_mode,
            "{unix_mode:o}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_file_of_root_shows_the_access_of_the_host_account_in_its_owner_bits() {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata("/etc/hosts").expect("the hosts file reads");
    // SAFETY: `geteuid` takes no argument and never fails.
    let account_user_id = unsafe { libc::geteuid() };
    if account_user_id == 0 || metadata.uid() != 0 || metadata.mode() & 0o777 != 0o644 {
        return;
    }
    let real_folder = std::fs::canonicalize("/etc").expect("the folder resolves");
    assert_eq!(read_answered_mode(&real_folder, "hosts"), 0o444);
}

#[cfg(windows)]
#[test]
fn a_windows_entry_shows_a_write_bit_when_its_access_and_its_attribute_allow_a_write() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"text");
    std::fs::create_dir(test_directory.path().join("folder")).expect("the folder makes");
    assert_eq!(read_answered_mode(test_directory.path(), "file.txt"), 0o666);
    assert_eq!(read_answered_mode(test_directory.path(), "folder"), 0o777);

    let set_read_only = |is_read_only: bool| {
        let mut permissions = std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .permissions();
        permissions.set_readonly(is_read_only);
        std::fs::set_permissions(&file_path, permissions).expect("the attribute sets");
    };
    set_read_only(true);
    assert_eq!(read_answered_mode(test_directory.path(), "file.txt"), 0o444);
    set_read_only(false);

    let icacls_status = std::process::Command::new("icacls")
        .arg(&file_path)
        .args(["/deny", "*S-1-1-0:(WD)"])
        .stdout(std::process::Stdio::null())
        .status()
        .expect("icacls starts");
    assert!(icacls_status.success());
    assert_eq!(read_answered_mode(test_directory.path(), "file.txt"), 0o444);
}

#[cfg(windows)]
#[test]
fn a_windows_mode_loses_each_bit_that_the_effective_access_does_not_give() {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_SUBDIRECTORY, FILE_ALL_ACCESS, FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE,
        FILE_GENERIC_READ, FILE_WRITE_DATA,
    };
    const READ_AND_EXECUTE: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
    for (entry_kind, unix_mode, effective_access, is_volume_read_only, account_mode) in [
        (
            FileEntryKind::RegularFile,
            0o666,
            Some(FILE_ALL_ACCESS),
            false,
            0o666,
        ),
        (
            FileEntryKind::RegularFile,
            0o666,
            Some(FILE_ALL_ACCESS),
            true,
            0o444,
        ),
        (
            FileEntryKind::RegularFile,
            0o444,
            Some(FILE_ALL_ACCESS),
            false,
            0o444,
        ),
        (
            FileEntryKind::RegularFile,
            0o666,
            Some(READ_AND_EXECUTE),
            false,
            0o444,
        ),
        (
            FileEntryKind::RegularFile,
            0o666,
            Some(FILE_WRITE_DATA),
            false,
            0o222,
        ),
        (FileEntryKind::RegularFile, 0o666, Some(0), false, 0),
        (FileEntryKind::RegularFile, 0o666, None, false, 0o666),
        (FileEntryKind::RegularFile, 0o444, None, false, 0o444),
        (FileEntryKind::RegularFile, 0o666, None, true, 0o444),
        (
            FileEntryKind::Directory,
            0o777,
            Some(FILE_ALL_ACCESS),
            false,
            0o777,
        ),
        (
            FileEntryKind::Directory,
            0o777,
            Some(FILE_ALL_ACCESS),
            true,
            0o555,
        ),
        (
            FileEntryKind::Directory,
            0o777,
            Some(READ_AND_EXECUTE),
            false,
            0o555,
        ),
        (
            FileEntryKind::Directory,
            0o777,
            Some(READ_AND_EXECUTE | FILE_ADD_SUBDIRECTORY),
            false,
            0o777,
        ),
        (
            FileEntryKind::Directory,
            0o777,
            Some(READ_AND_EXECUTE | FILE_DELETE_CHILD),
            false,
            0o777,
        ),
        (FileEntryKind::SymbolicLink, 0o666, Some(0), true, 0o666),
    ] {
        assert_eq!(
            compute_windows_account_mode(
                entry_kind,
                unix_mode,
                effective_access,
                is_volume_read_only
            ),
            account_mode,
            "{entry_kind:?} {unix_mode:o} {effective_access:?} {is_volume_read_only}"
        );
    }
}

/// Every access question that desk asks for one entry of another account, one
/// of its own and one when desk runs as root.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn the_account_access_comes_from_the_owner_bits_or_from_the_access_check() {
    const ACCOUNT_USER_ID: libc::uid_t = 1000;
    const OTHER_USER_ID: libc::uid_t = 2000;
    const REGULAR_FILE: libc::mode_t = libc::S_IFREG;
    use EntryWriteState::{FollowsFolder, Protected, Unknown};
    let compute = |account_user_id, owner_user_id, mode, is_read_only, write_state, can_write| {
        let asked_access_modes = std::cell::RefCell::new(Vec::new());
        let access_bits = compute_account_access_bits(
            &FolderAccess {
                account_user_id,
                is_read_only,
            },
            mode,
            owner_user_id,
            write_state,
            |access_mode| {
                asked_access_modes.borrow_mut().push(access_mode);
                access_mode == libc::R_OK || access_mode == libc::W_OK && can_write
            },
        );
        (access_bits, asked_access_modes.into_inner())
    };
    let every_question = vec![libc::R_OK, libc::W_OK, libc::X_OK];
    for (account_user_id, owner_user_id, mode, is_read_only, write_state, can_write, expected) in [
        (
            ACCOUNT_USER_ID,
            ACCOUNT_USER_ID,
            0o644,
            false,
            FollowsFolder,
            false,
            (0o600, vec![]),
        ),
        (
            ACCOUNT_USER_ID,
            ACCOUNT_USER_ID,
            0o444,
            false,
            FollowsFolder,
            true,
            (0o400, vec![]),
        ),
        (
            ACCOUNT_USER_ID,
            ACCOUNT_USER_ID,
            0o644,
            true,
            FollowsFolder,
            true,
            (0o400, vec![]),
        ),
        (
            ACCOUNT_USER_ID,
            ACCOUNT_USER_ID,
            0o644,
            false,
            Protected,
            true,
            (0o400, vec![]),
        ),
        (
            ACCOUNT_USER_ID,
            ACCOUNT_USER_ID,
            0o644,
            true,
            Unknown,
            true,
            (0o600, vec![libc::W_OK]),
        ),
        (
            ACCOUNT_USER_ID,
            ACCOUNT_USER_ID,
            0o644,
            false,
            Unknown,
            false,
            (0o400, vec![libc::W_OK]),
        ),
        (
            ACCOUNT_USER_ID,
            OTHER_USER_ID,
            0o664,
            false,
            FollowsFolder,
            true,
            (0o600, every_question.clone()),
        ),
        (
            ACCOUNT_USER_ID,
            OTHER_USER_ID,
            0o644,
            false,
            FollowsFolder,
            false,
            (0o400, every_question),
        ),
        (
            0,
            OTHER_USER_ID,
            0o644,
            false,
            FollowsFolder,
            false,
            (0o600, vec![]),
        ),
        (0, 0, 0o444, false, FollowsFolder, true, (0o400, vec![])),
    ] {
        assert_eq!(
            compute(
                account_user_id,
                owner_user_id,
                REGULAR_FILE | mode,
                is_read_only,
                write_state,
                can_write
            ),
            expected,
            "{account_user_id} {owner_user_id} {mode:o} {is_read_only}"
        );
    }
    assert_eq!(
        compute(
            ACCOUNT_USER_ID,
            OTHER_USER_ID,
            libc::S_IFLNK | 0o777,
            true,
            Protected,
            false
        ),
        (0o700, vec![])
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_entry_lists_as_fifo_with_length_zero_and_no_access_bits() {
    let test_directory = TempDir::new().expect("the test directory makes");
    make_fifo(&test_directory.path().join("pipe"));
    let server = create_test_call_server();
    let listed_folders = exchange_listing(&server, &path_names_of(test_directory.path(), &[]))
        .expect("the listing answers");
    let fifo_entry = listed_folders[0]
        .entries
        .iter()
        .find(|entry| entry.entry_name == "pipe")
        .expect("the fifo entry lists");
    assert_eq!(fifo_entry.attributes.entry_kind, FileEntryKind::Fifo);
    assert_eq!(fifo_entry.attributes.file_length_bytes, 0);
    assert_eq!(fifo_entry.attributes.unix_mode & 0o666, 0);
}

#[cfg(unix)]
#[test]
fn read_range_on_a_fifo_answers_not_regular_file_without_blocking() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let fifo_path = test_directory.path().join("pipe");
    make_fifo(&fifo_path);
    let server = create_test_call_server();
    let fifo_names = path_names_of(&fifo_path, &[]);
    let (result_sender, result_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let (head_answer, range_bytes, _) = exchange_range(&server, &fifo_names, 0, 4);
        let _ = result_sender.send((head_answer, range_bytes));
    });
    let (head_answer, range_bytes) = result_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the fifo read answers promptly");
    assert_eq!(
        head_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotRegularFile
        }
    );
    assert!(range_bytes.is_empty());
}

#[cfg(unix)]
#[test]
fn a_socket_entry_lists_as_socket_with_length_zero() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let socket_path = test_directory.path().join("app.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket_path).expect("the socket binds");
    let server = create_test_call_server();
    let listed_folders = exchange_listing(&server, &path_names_of(test_directory.path(), &[]))
        .expect("the listing answers");
    let socket_entry = listed_folders[0]
        .entries
        .iter()
        .find(|entry| entry.entry_name == "app.sock")
        .expect("the socket entry lists");
    assert_eq!(socket_entry.attributes.entry_kind, FileEntryKind::Socket);
    assert_eq!(socket_entry.attributes.file_length_bytes, 0);
    assert_eq!(socket_entry.attributes.unix_mode & 0o666, 0);
}

#[cfg(unix)]
#[test]
fn a_device_path_answers_device_kind_with_length_zero() {
    let (_entry_name, attributes) =
        read_entry_attributes(&path_names_of(Path::new("/dev"), &["null"]))
            .expect("the device attributes read");
    assert_eq!(attributes.entry_kind, FileEntryKind::Device);
    assert_eq!(attributes.file_length_bytes, 0);
    assert_eq!(attributes.unix_mode & 0o666, 0);
}

#[test]
fn read_link_to_a_parent_folder_answers_the_contained_names() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let subfolder_path = test_directory.path().join("sub");
    std::fs::create_dir(&subfolder_path).expect("the subfolder makes");
    let link_path = subfolder_path.join("uplink");
    make_symlink(Path::new(".."), &link_path);
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: path_names_of(&link_path, &[]),
        },
    );
    assert_eq!(
        answer,
        FileServiceAnswer::LinkTarget {
            contained_link_target_names: Some(vec!["..".to_string()])
        }
    );
}

#[test]
fn read_link_through_a_link_to_the_root_then_past_it_answers_no_contained_names() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let folder_path = test_directory.path().join("d");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    make_symlink(Path::new("/"), &folder_path.join("up"));
    let link_path = test_directory.path().join("evil");
    make_symlink(Path::new("d/up/../../canary.txt"), &link_path);
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: path_names_of(&link_path, &[]),
        },
    );
    assert_eq!(
        answer,
        FileServiceAnswer::LinkTarget {
            contained_link_target_names: None
        }
    );
}

#[test]
fn read_link_with_a_dotdot_after_a_folder_name_answers_the_folder_s_sibling() {
    let test_directory = TempDir::new().expect("the test directory makes");
    std::fs::create_dir(test_directory.path().join("a")).expect("the folder makes");
    write_file(&test_directory.path().join("b"), b"b");
    let link_path = test_directory.path().join("sibling");
    make_symlink(Path::new("a/../b"), &link_path);
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: path_names_of(&link_path, &[]),
        },
    );
    assert_eq!(
        answer,
        FileServiceAnswer::LinkTarget {
            contained_link_target_names: Some(vec!["b".to_string()])
        }
    );
}

#[test]
fn read_link_with_an_absolute_target_answers_relative_contained_names() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let subfolder_path = test_directory.path().join("sub");
    std::fs::create_dir(&subfolder_path).expect("the subfolder makes");
    let canonical_directory =
        std::fs::canonicalize(test_directory.path()).expect("the directory canonicalizes");
    let target_path = canonical_directory.join("other.txt");
    write_file(&target_path, b"other");
    let link_path = subfolder_path.join("abslink");
    make_symlink(&target_path, &link_path);
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: path_names_of(&link_path, &[]),
        },
    );
    assert_eq!(
        answer,
        FileServiceAnswer::LinkTarget {
            contained_link_target_names: Some(vec!["..".to_string(), "other.txt".to_string()])
        }
    );
}

#[test]
fn wrong_case_name_is_not_found_for_every_call_kind() {
    let test_directory = TempDir::new().expect("the test directory makes");
    write_file(&test_directory.path().join("README.md"), b"x");
    let project_folder = test_directory.path().join("proj");
    std::fs::create_dir(&project_folder).expect("the project folder makes");
    write_file(&project_folder.join("a.txt"), b"x");
    let server = create_test_call_server();

    let wrong_case_file_names = path_names_of(test_directory.path(), &["readme.md"]);
    let attributes_answer = exchange_call(
        &server,
        &FileServiceCall::ReadAttributes {
            path_names: wrong_case_file_names.clone(),
        },
    );
    assert!(matches!(
        attributes_answer,
        FileServiceAnswer::EntryAbsent { .. }
    ));
    let (range_head, range_bytes, _) = exchange_range(&server, &wrong_case_file_names, 0, 4);
    assert_eq!(
        range_head,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFound
        }
    );
    assert!(range_bytes.is_empty());
    let link_answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: wrong_case_file_names.clone(),
        },
    );
    assert_eq!(
        link_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFound
        }
    );
    let listed_folders = exchange_listing(&server, &path_names_of(&project_folder, &[]))
        .expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(
        listed_folders[0].folder_path_names,
        path_names_of(&project_folder, &[])
    );
    let listed_entry_names: Vec<&str> = listed_folders[0]
        .entries
        .iter()
        .map(|entry| entry.entry_name.as_str())
        .collect();
    assert_eq!(listed_entry_names, ["a.txt"]);
    assert_eq!(
        listed_folders[0].unrepresentable_entry_names,
        Vec::<String>::new()
    );
    let mut wrong_case_folder_names = path_names_of(&project_folder, &[]);
    if let Some(last_name) = wrong_case_folder_names.last_mut() {
        *last_name = "PROJ".to_string();
    }
    let wrong_folder_listing = exchange_listing(&server, &wrong_case_folder_names);
    assert_eq!(
        wrong_folder_listing.expect_err("the wrong case listing is refused"),
        FileServiceRefusal::NotFound
    );

    let (stored_name, _) = read_entry_attributes(&path_names_of(
        &test_directory.path().join("README.md"),
        &[],
    ))
    .expect("the stored name reads");
    assert_eq!(stored_name, "README.md");
}

#[test]
fn wrong_case_parent_name_is_not_found() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let project_folder = test_directory.path().join("proj");
    std::fs::create_dir(&project_folder).expect("the project folder makes");
    write_file(&project_folder.join("a.txt"), b"x");
    let mut wrong_case_names = path_names_of(&project_folder, &["a.txt"]);
    let project_name_index = wrong_case_names.len() - 2;
    wrong_case_names[project_name_index] = "PROJ".to_string();
    let server = create_test_call_server();
    let answer = exchange_call(
        &server,
        &FileServiceCall::ReadAttributes {
            path_names: wrong_case_names,
        },
    );
    assert_eq!(
        answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFound
        }
    );
}

/// The disk path of one listed folder, found in the fixture tree at
/// `fixture_root`. Every folder of the tree stands in the map under
/// its `path_names_of` names. A listed folder outside the map fails
/// the test.
fn disk_path_of_listed_folder(fixture_root: &Path, listed_folder_path_names: &[String]) -> PathBuf {
    let mut folders_to_walk: VecDeque<PathBuf> = VecDeque::new();
    folders_to_walk.push_back(fixture_root.to_path_buf());
    while let Some(folder_path) = folders_to_walk.pop_front() {
        if path_names_of(&folder_path, &[]) == listed_folder_path_names {
            return folder_path;
        }
        let folder_entries = std::fs::read_dir(&folder_path).expect("the fixture folder reads");
        for folder_entry in folder_entries.flatten() {
            let is_plain_folder = folder_entry
                .file_type()
                .map(|kind| kind.is_dir() && !kind.is_symlink())
                .unwrap_or(false);
            if is_plain_folder {
                folders_to_walk.push_back(folder_entry.path());
            }
        }
    }
    panic!("the listed folder {listed_folder_path_names:?} is not in the fixture");
}

fn count_entries_under(folder_path: &Path) -> usize {
    let mut entry_count = 0;
    let mut folders_to_walk: VecDeque<PathBuf> = VecDeque::new();
    folders_to_walk.push_back(folder_path.to_path_buf());
    while let Some(folder) = folders_to_walk.pop_front() {
        let Ok(folder_entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for folder_entry in folder_entries.flatten() {
            entry_count += 1;
            let is_plain_folder = folder_entry
                .file_type()
                .map(|kind| kind.is_dir() && !kind.is_symlink())
                .unwrap_or(false);
            if is_plain_folder {
                folders_to_walk.push_back(folder_entry.path());
            }
        }
    }
    entry_count
}

fn make_subtree_fixture() -> (TempDir, PathBuf, PathBuf) {
    let test_directory = TempDir::new().expect("the test directory makes");
    let work_path = test_directory.path().join("work");
    let project_path = work_path.join("proj");
    std::fs::create_dir_all(&project_path).expect("the project folder makes");
    for folder_index in 0..40 {
        let subfolder_path = project_path.join(format!("d{folder_index:02}"));
        std::fs::create_dir(&subfolder_path).expect("the subfolder makes");
        for file_index in 0..100 {
            write_file(&subfolder_path.join(format!("f{file_index:03}.txt")), b"x");
        }
    }
    (test_directory, work_path, project_path)
}

#[test]
fn list_folder_with_a_recent_parent_listing_carries_a_4000_file_subtree_in_one_answer() {
    let (_test_directory, work_path, project_path) = make_subtree_fixture();
    let expected_entry_count = count_entries_under(&project_path);
    assert_eq!(expected_entry_count, 4040);
    let server = create_test_call_server();
    let _parent_folders =
        exchange_listing(&server, &path_names_of(&work_path, &[])).expect("the parent lists");
    let listed_folders =
        exchange_listing(&server, &path_names_of(&project_path, &[])).expect("the listing answers");
    let total_entry_count: usize = listed_folders
        .iter()
        .map(|listed_folder| listed_folder.entries.len())
        .sum();
    assert_eq!(total_entry_count, expected_entry_count);
    assert_eq!(listed_folders.len(), 41);
    assert_eq!(listed_folders[0].entries.len(), 40);
    for listed_folder in &listed_folders {
        let folder_path_on_disk =
            disk_path_of_listed_folder(&project_path, &listed_folder.folder_path_names);
        let direct_count = std::fs::read_dir(&folder_path_on_disk)
            .expect("the listed folder reads")
            .count();
        assert_eq!(
            listed_folder.entries.len(),
            direct_count,
            "folder {} is whole",
            folder_path_on_disk.display()
        );
    }
}

#[test]
fn list_folder_without_a_recent_parent_listing_carries_only_its_entries() {
    let (_test_directory, _work_path, project_path) = make_subtree_fixture();
    let server = create_test_call_server();
    let listed_folders =
        exchange_listing(&server, &path_names_of(&project_path, &[])).expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].entries.len(), 40);
    assert!(listed_folders[0]
        .entries
        .iter()
        .all(|entry| entry.entry_name.starts_with('d')));
}

#[test]
fn list_folder_that_asks_for_subfolders_carries_them_without_a_parent_listing() {
    let (_test_directory, _work_path, project_path) = make_subtree_fixture();
    let server = create_test_call_server();
    let listed_folders = exchange_listing_call(&server, &path_names_of(&project_path, &[]), true)
        .expect("the listing answers");
    let entry_counts: Vec<usize> = listed_folders
        .iter()
        .map(|listed_folder| listed_folder.entries.len())
        .collect();
    let mut expected_entry_counts = vec![100; 41];
    expected_entry_counts[0] = 40;
    assert_eq!(entry_counts, expected_entry_counts);
}

#[test]
fn list_folder_adds_no_subfolder_after_the_walk_time_ended() {
    let (_test_directory, _work_path, project_path) = make_subtree_fixture();
    let mut server = create_test_call_server();
    Arc::get_mut(&mut server)
        .expect("the fresh server is unique")
        .subtree_walk_duration = Duration::ZERO;
    let listed_folders = exchange_listing_call(&server, &path_names_of(&project_path, &[]), true)
        .expect("the listing answers");
    let entry_counts: Vec<usize> = listed_folders
        .iter()
        .map(|listed_folder| listed_folder.entries.len())
        .collect();
    assert_eq!(entry_counts, [40]);
}

#[test]
fn list_folder_subtree_includes_only_whole_subfolders_within_the_cap() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let work_path = test_directory.path().join("work");
    let project_path = work_path.join("proj");
    let first_subfolder = project_path.join("sub_a");
    let second_subfolder = project_path.join("sub_b");
    std::fs::create_dir_all(&first_subfolder).expect("the folders make");
    std::fs::create_dir_all(&second_subfolder).expect("the folders make");
    for file_index in 0..9995 {
        write_file(&project_path.join(format!("f{file_index:05}.txt")), b"x");
    }
    write_file(&first_subfolder.join("only.txt"), b"x");
    for file_name in ["one.txt", "two.txt", "three.txt"] {
        write_file(&second_subfolder.join(file_name), b"x");
    }
    let server = create_test_call_server();
    let _parent_folders =
        exchange_listing(&server, &path_names_of(&work_path, &[])).expect("the parent lists");
    let listed_folders =
        exchange_listing(&server, &path_names_of(&project_path, &[])).expect("the listing answers");
    // The requested folder stands whole: 9995 files and 2 subfolders.
    assert_eq!(listed_folders[0].entries.len(), 9997);
    let total_entry_count: usize = listed_folders
        .iter()
        .map(|listed_folder| listed_folder.entries.len())
        .sum();
    // Two outcomes stand, by read order: [proj, sub_a] at a total of
    // 9 998, or [proj, sub_b] at a total of 10 000.
    let listed_folder_name_set: HashSet<Vec<String>> = listed_folders
        .iter()
        .map(|listed_folder| listed_folder.folder_path_names.clone())
        .collect();
    let project_path_names = path_names_of(&project_path, &[]);
    let first_subfolder_path_names = path_names_of(&first_subfolder, &[]);
    let second_subfolder_path_names = path_names_of(&second_subfolder, &[]);
    let outcome_with_first_subfolder = (
        HashSet::from([project_path_names.clone(), first_subfolder_path_names]),
        9_998,
    );
    let outcome_with_second_subfolder = (
        HashSet::from([project_path_names, second_subfolder_path_names]),
        10_000,
    );
    assert!(
        (listed_folder_name_set == outcome_with_first_subfolder.0
            && total_entry_count == outcome_with_first_subfolder.1)
            || (listed_folder_name_set == outcome_with_second_subfolder.0
                && total_entry_count == outcome_with_second_subfolder.1),
        "the listed folders are {listed_folder_name_set:?} at a total of {total_entry_count}"
    );
    for listed_folder in &listed_folders {
        let folder_path_on_disk =
            disk_path_of_listed_folder(&project_path, &listed_folder.folder_path_names);
        let direct_count = std::fs::read_dir(&folder_path_on_disk)
            .expect("the listed folder reads")
            .count();
        assert_eq!(
            listed_folder.entries.len(),
            direct_count,
            "folder {} is whole",
            folder_path_on_disk.display()
        );
    }
}

#[cfg(unix)]
#[test]
fn list_folder_reports_a_name_it_cannot_carry_once_per_folder() {
    use std::os::unix::ffi::OsStringExt;
    let test_directory = TempDir::new().expect("the test directory makes");
    let invalid_name_path = test_directory
        .path()
        .join(std::ffi::OsString::from_vec(vec![0xff, b'x']));
    // A disk that stores names as UTF-8 refuses the invalid name at
    // creation. The report under test then has no fixture on this disk.
    match std::fs::write(&invalid_name_path, b"hidden") {
        Ok(()) => {}
        Err(create_error) => {
            assert_eq!(create_error.raw_os_error(), Some(92));
            return;
        }
    }
    write_file(&test_directory.path().join("visible.txt"), b"shown");
    let server = create_test_call_server();
    let listed_folders = exchange_listing(&server, &path_names_of(test_directory.path(), &[]))
        .expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(
        listed_folders[0].unrepresentable_entry_names,
        ["\u{fffd}x".to_string()]
    );
    let entry_names: Vec<&str> = listed_folders[0]
        .entries
        .iter()
        .map(|entry| entry.entry_name.as_str())
        .collect();
    assert_eq!(entry_names, ["visible.txt"]);
}

#[cfg(unix)]
#[test]
fn list_folder_reports_entries_it_cannot_stat_as_unrepresentable() {
    use std::os::unix::fs::PermissionsExt;
    let test_directory = TempDir::new().expect("the test directory makes");
    let folder_path = test_directory.path().join("locked");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    write_file(&folder_path.join("inside.txt"), b"x");
    std::fs::set_permissions(&folder_path, std::fs::Permissions::from_mode(0o400))
        .expect("the folder mode changes");
    let server = create_test_call_server();
    let listed_result = exchange_listing(&server, &path_names_of(&folder_path, &[]));
    let _restore_result =
        std::fs::set_permissions(&folder_path, std::fs::Permissions::from_mode(0o700));
    let listed_folders = listed_result.expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert!(listed_folders[0].entries.is_empty());
    assert_eq!(
        listed_folders[0].unrepresentable_entry_names,
        ["inside.txt".to_string()]
    );
}

fn relative_target(names: &[&str]) -> RawLinkTarget {
    RawLinkTarget {
        names: names.iter().map(|name| name.to_string()).collect(),
        kind: RawLinkTargetKind::Relative,
    }
}

fn name_list(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// A standing entry reader for a target that no `..` climbs: it reads no
/// entry.
fn read_no_standing_entry(path_names: &[String]) -> StandingEntry {
    panic!("the entry at {path_names:?} is read");
}

/// A standing entry reader that answers from `standing_entries`, and
/// `StandingEntry::Other` for every other path.
fn build_standing_entry_reader(
    standing_entries: Vec<(Vec<String>, StandingEntry)>,
) -> impl FnMut(&[String]) -> StandingEntry {
    move |path_names: &[String]| {
        standing_entries
            .iter()
            .find(|(entry_path_names, _)| entry_path_names == path_names)
            .map_or(StandingEntry::Other, |(_, standing_entry)| {
                standing_entry.clone()
            })
    }
}

#[test]
fn contained_link_target_keeps_a_relative_target_that_stays_inside() {
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user"]),
            &relative_target(&["notes.md"]),
            false,
            &mut read_no_standing_entry,
        ),
        Some(name_list(&["notes.md"]))
    );
}

#[test]
fn contained_link_target_climbs_to_a_parent_folder() {
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user"]),
            &relative_target(&["..", "shared", "a.md"]),
            false,
            &mut read_no_standing_entry,
        ),
        Some(name_list(&["..", "shared", "a.md"]))
    );
}

#[test]
fn contained_link_target_is_none_when_it_climbs_past_the_root() {
    assert_eq!(
        contain_link_target_names(
            &name_list(&["linkparent"]),
            &relative_target(&["..", "..", "x"]),
            false,
            &mut read_no_standing_entry,
        ),
        None
    );
    assert_eq!(
        contain_link_target_names(
            &name_list(&[]),
            &relative_target(&[".."]),
            false,
            &mut read_no_standing_entry,
        ),
        None
    );
}

#[test]
fn contained_link_target_cancels_a_dotdot_after_a_folder_name() {
    let mut read_standing_entry = build_standing_entry_reader(vec![(
        name_list(&["home", "user", "a"]),
        StandingEntry::Folder,
    )]);
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user"]),
            &relative_target(&["a", "..", "b"]),
            false,
            &mut read_standing_entry,
        ),
        Some(name_list(&["b"]))
    );
}

#[test]
fn contained_link_target_is_none_when_a_climbed_name_is_missing_or_a_file() {
    let mut read_standing_entry =
        build_standing_entry_reader(vec![(name_list(&["notes.txt"]), StandingEntry::Other)]);
    for raw_names in [
        ["missing", "..", "notes.txt"],
        ["notes.txt", "..", "other.txt"],
    ] {
        assert_eq!(
            contain_link_target_names(
                &name_list(&[]),
                &relative_target(&raw_names),
                false,
                &mut read_standing_entry,
            ),
            None,
            "{raw_names:?}"
        );
    }
}

#[test]
fn contained_link_target_follows_a_link_before_the_dotdot_after_it() {
    let mut read_standing_entry = build_standing_entry_reader(vec![
        (name_list(&["home"]), StandingEntry::Folder),
        (name_list(&["home", "user"]), StandingEntry::Folder),
        (
            name_list(&["home", "user", "esc", "d"]),
            StandingEntry::Folder,
        ),
        (
            name_list(&["home", "user", "esc", "d", "up"]),
            StandingEntry::Link(RawLinkTarget {
                names: name_list(&["home", "user"]),
                kind: RawLinkTargetKind::AbsoluteFromRoot,
            }),
        ),
    ]);
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user", "esc"]),
            &relative_target(&["d", "up", "..", "notes.txt"]),
            false,
            &mut read_standing_entry,
        ),
        Some(name_list(&["..", "..", "notes.txt"]))
    );
}

#[test]
fn contained_link_target_is_none_when_a_link_to_the_root_is_climbed_past_it() {
    let mut read_standing_entry = build_standing_entry_reader(vec![
        (
            name_list(&["home", "user", "esc", "d"]),
            StandingEntry::Folder,
        ),
        (
            name_list(&["home", "user", "esc", "d", "up"]),
            StandingEntry::Link(RawLinkTarget {
                names: Vec::new(),
                kind: RawLinkTargetKind::AbsoluteFromRoot,
            }),
        ),
    ]);
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user", "esc"]),
            &relative_target(&["d", "up", "..", "..", "canary.txt"]),
            false,
            &mut read_standing_entry,
        ),
        None
    );
}

#[test]
fn contained_link_target_is_none_when_links_loop() {
    let mut read_standing_entry = build_standing_entry_reader(vec![
        (
            name_list(&["a"]),
            StandingEntry::Link(relative_target(&["b"])),
        ),
        (
            name_list(&["b"]),
            StandingEntry::Link(relative_target(&["a"])),
        ),
    ]);
    assert_eq!(
        contain_link_target_names(
            &name_list(&[]),
            &relative_target(&["a", "..", "x"]),
            false,
            &mut read_standing_entry,
        ),
        None
    );
}

#[test]
fn contained_link_target_resolves_an_inner_dotdot_in_an_absolute_target() {
    let mut read_standing_entry = build_standing_entry_reader(vec![
        (name_list(&["x"]), StandingEntry::Folder),
        (name_list(&["x", "a"]), StandingEntry::Folder),
    ]);
    let raw_target = RawLinkTarget {
        names: name_list(&["x", "a", "..", "b"]),
        kind: RawLinkTargetKind::AbsoluteFromRoot,
    };
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user"]),
            &raw_target,
            false,
            &mut read_standing_entry,
        ),
        Some(name_list(&["..", "..", "x", "b"]))
    );
}

#[test]
fn contained_link_target_turns_an_absolute_unix_target_relative() {
    let raw_target = RawLinkTarget {
        names: name_list(&["etc", "hosts"]),
        kind: RawLinkTargetKind::AbsoluteFromRoot,
    };
    assert_eq!(
        contain_link_target_names(
            &name_list(&["home", "user"]),
            &raw_target,
            false,
            &mut read_no_standing_entry,
        ),
        Some(name_list(&["..", "..", "etc", "hosts"]))
    );
}

#[test]
fn contained_link_target_turns_a_cross_drive_target_relative() {
    let raw_target = RawLinkTarget {
        names: name_list(&["x", "y"]),
        kind: RawLinkTargetKind::AbsoluteFromDrive { drive_letter: 'D' },
    };
    assert_eq!(
        contain_link_target_names(
            &name_list(&["C", "a"]),
            &raw_target,
            true,
            &mut read_no_standing_entry,
        ),
        Some(name_list(&["..", "..", "D", "x", "y"]))
    );
}

#[test]
fn contained_link_target_keeps_a_root_relative_target_on_its_drive() {
    let raw_target = RawLinkTarget {
        names: name_list(&["Windows", "win.ini"]),
        kind: RawLinkTargetKind::RootRelativeToLinkDrive,
    };
    assert_eq!(
        contain_link_target_names(
            &name_list(&["C", "a"]),
            &raw_target,
            true,
            &mut read_no_standing_entry,
        ),
        Some(name_list(&["..", "Windows", "win.ini"]))
    );
}

#[test]
fn contained_link_target_stays_at_a_drive_root_for_a_dotdot_there() {
    assert_eq!(
        contain_link_target_names(
            &name_list(&["C", "a"]),
            &relative_target(&["..", "..", "x"]),
            true,
            &mut read_no_standing_entry,
        ),
        Some(name_list(&["..", "x"]))
    );
}

#[test]
fn contained_link_target_is_none_for_a_unc_target() {
    let raw_target = RawLinkTarget {
        names: name_list(&["host", "share", "f"]),
        kind: RawLinkTargetKind::Unc,
    };
    assert_eq!(
        contain_link_target_names(
            &name_list(&["C", "a"]),
            &raw_target,
            true,
            &mut read_no_standing_entry,
        ),
        None
    );
}

#[cfg(windows)]
#[test]
fn raw_link_target_of_strips_the_ntfs_prefix() {
    let raw_target =
        raw_link_target_of(Path::new(r"\??\D:\x\y")).expect("the junction target parses");
    assert_eq!(
        raw_target.kind,
        RawLinkTargetKind::AbsoluteFromDrive { drive_letter: 'D' }
    );
    assert_eq!(raw_target.names, ["x", "y"]);
}

/// An iterator that yields one entry, then an error forever.
struct ErrAfterOneEntry {
    poll_count: Arc<std::sync::atomic::AtomicUsize>,
    step: usize,
}

impl Iterator for ErrAfterOneEntry {
    type Item = Result<FolderEntryOutcome, FileServiceRefusal>;

    fn next(&mut self) -> Option<Self::Item> {
        self.poll_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.step += 1;
        if self.step == 1 {
            Some(Ok(FolderEntryOutcome::Entry(FileServiceEntry {
                entry_name: "a.txt".to_string(),
                attributes: FileServiceAttributes {
                    entry_kind: FileEntryKind::RegularFile,
                    file_length_bytes: 1,
                    file_version: "v1".to_string(),
                    unix_mode: 0o644,
                    modified_time_unix_ns: 0,
                    entry_identity_key: String::new(),
                },
            })))
        } else {
            Some(Err(FileServiceRefusal::IoError {
                error_detail: "boom".to_string(),
            }))
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn a_known_file_reads_through_a_search_only_parent() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(windows)]
    use std::process::Command;
    let test_directory = TempDir::new().expect("the directory opens");
    let parent = test_directory.path().join("private");
    std::fs::create_dir(&parent).expect("the parent opens");
    write_file(&parent.join("notes.txt"), b"notes");
    let parent_names = path_names_of(&parent, &[]);
    let file_names = path_names_of(&parent, &["notes.txt"]);
    #[cfg(unix)]
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111))
        .expect("only search is permitted");
    #[cfg(windows)]
    assert!(Command::new("icacls.exe")
        .arg(&parent)
        .args(["/deny", "*S-1-1-0:(RD)"])
        .output()
        .expect("the folder denies listing")
        .status
        .success());
    let local_bytes = std::fs::read(parent.join("notes.txt"));
    let local_listing = std::fs::read_dir(&parent);
    let server = create_test_call_server();
    let (range_head, file_bytes, _) = exchange_range(&server, &file_names, 0, 5);
    let listing = exchange_listing(&server, &parent_names);
    #[cfg(unix)]
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))
        .expect("the parent permissions reset");
    #[cfg(windows)]
    assert!(Command::new("icacls.exe")
        .arg(&parent)
        .args(["/remove:d", "*S-1-1-0"])
        .output()
        .expect("the parent permissions reset")
        .status
        .success());
    assert_eq!(local_bytes.expect("the known file reads"), b"notes");
    assert_eq!(
        local_listing.expect_err("listing is denied").kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(file_bytes, b"notes", "{range_head:?}");
    assert_eq!(
        listing.expect_err("the parent cannot be listed"),
        FileServiceRefusal::PermissionDenied
    );
}

#[cfg(target_os = "linux")]
#[test]
fn both_hard_link_names_read_through_a_search_only_parent() {
    use std::os::unix::fs::PermissionsExt;
    let test_directory = TempDir::new().expect("the directory opens");
    let parent = test_directory.path();
    write_file(&parent.join("notes.txt"), b"notes");
    std::fs::hard_link(parent.join("notes.txt"), parent.join("NOTES.TXT"))
        .expect("both spellings name the same file");
    write_file(&parent.join("a"), b"one");
    std::fs::hard_link(parent.join("a"), parent.join("A"))
        .expect("both single letters name the same file");
    let single_letter_names = path_names_of(parent, &["a"]);
    let server = create_test_call_server();
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o111))
        .expect("only search is permitted");
    let lower = exchange_range(&server, &path_names_of(parent, &["notes.txt"]), 0, 5);
    let upper = exchange_range(&server, &path_names_of(parent, &["NOTES.TXT"]), 0, 5);
    let mixed = read_entry_attributes(&path_names_of(parent, &["Notes.txt"]));
    let ambiguous = read_entry_attributes(&single_letter_names);
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
        .expect("the parent permissions reset");
    assert_eq!(lower.1, b"notes", "{:?}", lower.0);
    assert_eq!(upper.1, b"notes", "{:?}", upper.0);
    assert_eq!(mixed, Err(FileServiceRefusal::NotFound));
    assert_eq!(ambiguous, Err(FileServiceRefusal::PermissionDenied));
    let (stored_name, _) =
        read_entry_attributes(&single_letter_names).expect("the listing proves the name");
    assert_eq!(stored_name, "a");
}

#[test]
fn a_prefetched_folder_with_1025_files_answers_every_name_once() {
    let test_directory = TempDir::new().expect("the directory opens");
    let project = test_directory.path().join("project");
    let child = project.join("child");
    std::fs::create_dir_all(&child).expect("the folders open");
    let expected_names: Vec<String> = (0..1025)
        .map(|file_index| format!("f{file_index:04}"))
        .collect();
    for file_name in &expected_names {
        write_file(&child.join(file_name), b"x");
    }
    let server = create_test_call_server();
    exchange_listing(&server, &path_names_of(test_directory.path(), &[]))
        .expect("the parent lists");
    let folders =
        exchange_listing(&server, &path_names_of(&project, &[])).expect("the project lists");
    assert_eq!(folders.len(), 2);
    assert_eq!(folders[1].folder_path_names, path_names_of(&child, &[]));
    let mut actual_names: Vec<_> = folders[1]
        .entries
        .iter()
        .map(|entry| entry.entry_name.clone())
        .collect();
    actual_names.sort_unstable();
    assert_eq!(actual_names, expected_names);
    assert!(folders[1].unrepresentable_entry_names.is_empty());
}

#[test]
fn mixed_names_share_one_record_limit_and_one_subtree_budget() {
    let (mut client_end, mut server_end) = connected_pair();
    let writer = std::thread::spawn(move || {
        let server = create_test_call_server();
        let folder_names = vec!["folder".to_string()];
        let entries = (0..1025).map(|name_index| {
            if name_index == 1 {
                return Ok(FolderEntryOutcome::Entry(FileServiceEntry {
                    entry_name: "child".to_string(),
                    attributes: FileServiceAttributes {
                        entry_kind: FileEntryKind::Directory,
                        file_length_bytes: 0,
                        file_version: "v1".to_string(),
                        unix_mode: 0o755,
                        modified_time_unix_ns: 0,
                        entry_identity_key: String::new(),
                    },
                }));
            }
            Ok(FolderEntryOutcome::Unrepresentable(format!(
                "name{name_index}"
            )))
        });
        let mut remaining_entry_count = 1026;
        let mut pending_folders = VecDeque::new();
        stream_folder_entries(
            &server,
            &mut server_end,
            &folder_names,
            entries,
            Some(&mut pending_folders),
            &mut remaining_entry_count,
        )
        .expect("the folder streams");
        assert_eq!(remaining_entry_count, 1);
        assert_eq!(
            pending_folders,
            [vec!["folder".to_string(), "child".to_string()]]
        );
    });
    let mut read_record = || read_answer_record(&mut client_end).expect("the record reads");
    let FileServiceAnswer::FolderEntries {
        folder_path_names,
        entries,
        unrepresentable_entry_names,
    } = read_record()
    else {
        panic!("expected the full record");
    };
    assert_eq!(folder_path_names, ["folder"]);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.entry_name.as_str())
            .collect::<Vec<_>>(),
        ["child"]
    );
    let expected_names: Vec<_> = (0..1024)
        .filter(|name_index| *name_index != 1)
        .map(|name_index| format!("name{name_index}"))
        .collect();
    assert_eq!(unrepresentable_entry_names, expected_names);
    assert_eq!(
        read_record(),
        FileServiceAnswer::FolderEntries {
            folder_path_names: vec!["folder".to_string()],
            entries: Vec::new(),
            unrepresentable_entry_names: vec!["name1024".to_string()],
        }
    );
    assert!(read_answer_record(&mut client_end).is_err());
    writer.join().expect("the writer exits");
}

#[cfg(windows)]
#[test]
fn a_junction_uses_its_substitute_name_with_an_empty_print_name() {
    let mut junction = vec![3, 0, 0, 0xa0, 30, 0, 0, 0, 0, 0, 22, 0, 0, 0, 0, 0];
    junction.extend(r"\??\C:\real".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(
        parse_reparse_target(&junction),
        Ok(Some(RawLinkTarget {
            kind: RawLinkTargetKind::AbsoluteFromDrive { drive_letter: 'C' },
            names: vec!["real".to_string()],
        }))
    );
}

#[cfg(windows)]
#[test]
fn a_relative_link_uses_its_flag_and_validates_the_substitute_range() {
    let mut link = vec![
        12, 0, 0, 0xa0, 22, 0, 0, 0, 2, 0, 8, 0, 0, 0, 2, 0, 1, 0, 0, 0,
    ];
    link.extend("xreal".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(
        parse_reparse_target(&link),
        Ok(Some(RawLinkTarget {
            kind: RawLinkTargetKind::Relative,
            names: vec!["real".to_string()],
        }))
    );
    let malformed = Err(FileServiceRefusal::IoError {
        error_detail: "the reparse reply is malformed".to_string(),
    });
    link[16] = 0;
    assert_eq!(parse_reparse_target(&link), malformed);
    link[16] = 1;
    link[10] = 9;
    assert_eq!(parse_reparse_target(&link), malformed);
    link[10] = 10;
    assert_eq!(parse_reparse_target(&link), malformed);
    assert_eq!(parse_reparse_target(&link[..12]), malformed);
}

#[test]
fn an_iterator_error_ends_the_listing_with_no_listing_end() {
    let (mut client_end, mut server_end) = connected_pair();
    let poll_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let thread_poll_count = Arc::clone(&poll_count);
    let (done_sender, done_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let server = create_test_call_server();
        let entry_iterator = ErrAfterOneEntry {
            poll_count: thread_poll_count,
            step: 0,
        };
        let folder_path_names = vec!["folder".to_string()];
        let mut remaining_entry_count = MAX_SUBFOLDER_ENTRY_COUNT;
        let stream_result = stream_folder_entries(
            &server,
            &mut server_end,
            &folder_path_names,
            entry_iterator,
            None,
            &mut remaining_entry_count,
        );
        let _ = done_sender.send(stream_result);
    });
    let stream_result = done_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the listing ends at the iterator error");
    assert_eq!(
        stream_result,
        Err(FileServiceRefusal::IoError {
            error_detail: "boom".to_string()
        })
    );
    assert_eq!(
        poll_count.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the iterator stops at its first error"
    );
    let first_record = read_answer_record(&mut client_end);
    assert_eq!(
        first_record.expect_err("no record stands written").kind(),
        io::ErrorKind::UnexpectedEof,
        "no FolderListed and no ListingEnd follow the error"
    );
}

#[cfg(windows)]
#[test]
fn a_windows_empty_folder_lists_completely() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let empty_folder = test_directory.path().join("empty");
    std::fs::create_dir(&empty_folder).expect("the empty folder makes");
    let server = create_test_call_server();
    let listed_folders =
        exchange_listing(&server, &path_names_of(&empty_folder, &[])).expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert!(listed_folders[0].entries.is_empty());
    assert!(listed_folders[0].unrepresentable_entry_names.is_empty());
}

#[cfg(windows)]
#[test]
fn a_windows_folder_of_three_files_lists_completely() {
    let test_directory = TempDir::new().expect("the test directory makes");
    for file_name in ["one.txt", "two.txt", "three.txt"] {
        write_file(&test_directory.path().join(file_name), b"x");
    }
    let server = create_test_call_server();
    let listed_folders = exchange_listing(&server, &path_names_of(test_directory.path(), &[]))
        .expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].entries.len(), 3);
}

#[cfg(windows)]
#[test]
fn a_long_windows_path_resolves_in_verbatim_form() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let mut deep_path = test_directory.path().to_path_buf();
    let mut deep_names: Vec<String> = Vec::new();
    for folder_index in 0..72 {
        let folder_name = format!("folder_number_{folder_index:02}_with_a_long_name");
        deep_path.push(&folder_name);
        deep_names.push(folder_name);
    }
    let verbatim_deep_path = PathBuf::from(format!("\\\\?\\{}", deep_path.display()));
    std::fs::create_dir_all(&verbatim_deep_path).expect("the deep folders make");
    write_file(&verbatim_deep_path.join("deep.txt"), b"x");
    let mut target_path_names = path_names_of(test_directory.path(), &[]);
    target_path_names.extend(deep_names);
    target_path_names.push("deep.txt".to_string());
    assert!(target_path_names.join("\\").encode_utf16().count() > 2100);
    let resolved = resolve_entry_path(&target_path_names).expect("the long path resolves");
    assert_eq!(resolved.entry_name.as_deref(), Some("deep.txt"));
    let (entry_name, attributes) =
        read_entry_attributes(&target_path_names).expect("the deep file reads");
    assert_eq!(entry_name, "deep.txt");
    assert_eq!(attributes.entry_kind, FileEntryKind::RegularFile);
}

#[cfg(windows)]
#[test]
fn a_windows_enumeration_never_yields_dot_entries() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let folder_path = test_directory.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    write_file(&folder_path.join("a.txt"), b"a");
    write_file(&folder_path.join("b.txt"), b"b");
    std::fs::create_dir(folder_path.join("sub")).expect("the subfolder makes");
    let (_, listed_folder) =
        open_listed_folder(&path_names_of(&folder_path, &[])).expect("the folder opens");
    let enumeration = read_folder_entries(listed_folder).expect("the folder reads");
    let mut entry_names: Vec<String> = Vec::new();
    for entry_outcome in enumeration {
        match entry_outcome.expect("the entry reads") {
            FolderEntryOutcome::Entry(folder_entry) => {
                entry_names.push(folder_entry.entry_name);
            }
            FolderEntryOutcome::Unrepresentable(_) => {}
        }
    }
    entry_names.sort_unstable();
    assert_eq!(entry_names, ["a.txt", "b.txt", "sub"]);
}

#[test]
fn version_and_length_of_an_opened_entry_come_from_one_read() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("data.bin");
    write_file(&file_path, b"0123456789");
    let opened_file = std::fs::File::open(&file_path).expect("the file opens");
    let opened_metadata = opened_file.metadata().expect("the metadata reads");
    let truncating_file = std::fs::OpenOptions::new()
        .write(true)
        .open(&file_path)
        .expect("the file opens for writing");
    truncating_file.set_len(4).expect("the length sets");
    let (version, length) = version_and_length_of_opened_entry(&opened_file, &opened_metadata)
        .expect("the version and length read");
    #[cfg(unix)]
    assert_eq!(length, 10);
    #[cfg(windows)]
    assert_eq!(length, 4);
    assert!(
        version.ends_with(&format!(":{length}")),
        "the version is {version} with length {length}"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_with_more_than_one_chunk_of_non_text_names_lists_completely() {
    use std::os::unix::ffi::OsStringExt;
    let test_directory = TempDir::new().expect("the test directory makes");
    let mut expected_unrepresentable_names: Vec<String> = Vec::new();
    for name_index in 0..1100 {
        let invalid_name_bytes = {
            let mut bytes = vec![0xff];
            bytes.extend_from_slice(format!("{name_index:04}").as_bytes());
            bytes
        };
        let invalid_name_path = test_directory
            .path()
            .join(std::ffi::OsString::from_vec(invalid_name_bytes.clone()));
        // A disk that stores names as UTF-8 refuses the invalid name
        // at creation. No fixture stands on such a disk.
        match std::fs::write(&invalid_name_path, b"hidden") {
            Ok(()) => {}
            Err(create_error) if create_error.raw_os_error() == Some(92) => return,
            Err(create_error) => panic!("the invalid name writes: {create_error:?}"),
        }
        expected_unrepresentable_names
            .push(String::from_utf8_lossy(&invalid_name_bytes).into_owned());
    }
    let server = create_test_call_server();
    let listed_folders = exchange_listing(&server, &path_names_of(test_directory.path(), &[]))
        .expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert!(listed_folders[0].entries.is_empty());
    let listed_unrepresentable_set: HashSet<&String> = listed_folders[0]
        .unrepresentable_entry_names
        .iter()
        .collect();
    let expected_unrepresentable_set: HashSet<&String> =
        expected_unrepresentable_names.iter().collect();
    assert_eq!(listed_unrepresentable_set, expected_unrepresentable_set);
    assert_eq!(listed_folders[0].unrepresentable_entry_names.len(), 1100);
}

#[cfg(unix)]
#[test]
fn non_text_names_count_toward_the_subtree_cap() {
    use std::os::unix::ffi::OsStringExt;
    let test_directory = TempDir::new().expect("the test directory makes");
    let work_path = test_directory.path().join("work");
    let project_path = work_path.join("proj");
    let subfolder_path = project_path.join("sub");
    std::fs::create_dir_all(&subfolder_path).expect("the folders make");
    for file_index in 0..9995 {
        write_file(&project_path.join(format!("f{file_index:05}.txt")), b"x");
    }
    for name_index in 0..5 {
        let invalid_name_bytes = {
            let mut bytes = vec![0xff];
            bytes.extend_from_slice(format!("{name_index}").as_bytes());
            bytes
        };
        let invalid_name_path =
            subfolder_path.join(std::ffi::OsString::from_vec(invalid_name_bytes));
        match std::fs::write(&invalid_name_path, b"hidden") {
            Ok(()) => {}
            Err(create_error) if create_error.raw_os_error() == Some(92) => return,
            Err(create_error) => panic!("the invalid name writes: {create_error:?}"),
        }
    }
    let server = create_test_call_server();
    let _parent_folders =
        exchange_listing(&server, &path_names_of(&work_path, &[])).expect("the parent lists");
    let listed_folders =
        exchange_listing(&server, &path_names_of(&project_path, &[])).expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].entries.len(), 9996);
    assert!(listed_folders[0].unrepresentable_entry_names.is_empty());
}

#[cfg(unix)]
#[test]
fn a_link_in_the_middle_of_a_path_answers_not_folder_for_every_call() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let real_folder = test_directory.path().join("real");
    std::fs::create_dir(&real_folder).expect("the real folder makes");
    write_file(&real_folder.join("notes.txt"), b"notes");
    let alias_path = test_directory.path().join("alias");
    make_symlink(&real_folder, &alias_path);
    let server = create_test_call_server();
    let through_alias_names = path_names_of(&alias_path, &["notes.txt"]);

    let attributes_answer = exchange_call(
        &server,
        &FileServiceCall::ReadAttributes {
            path_names: through_alias_names.clone(),
        },
    );
    assert_eq!(
        attributes_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFolder
        }
    );
    let listing_result = exchange_listing(&server, &through_alias_names);
    assert_eq!(
        listing_result.expect_err("the listing is refused"),
        FileServiceRefusal::NotFolder
    );
    let (range_head, range_bytes, _) = exchange_range(&server, &through_alias_names, 0, 4);
    assert_eq!(
        range_head,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFolder
        }
    );
    assert!(range_bytes.is_empty());
    let link_answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: through_alias_names,
        },
    );
    assert_eq!(
        link_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFolder
        }
    );

    let (alias_name, alias_attributes) =
        read_entry_attributes(&path_names_of(&alias_path, &[])).expect("the alias attributes read");
    assert_eq!(alias_name, "alias");
    assert_eq!(alias_attributes.entry_kind, FileEntryKind::SymbolicLink);
}

#[cfg(windows)]
#[test]
fn a_windows_link_in_the_middle_of_a_path_answers_not_folder_for_every_call() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let real_folder = test_directory.path().join("real");
    std::fs::create_dir(&real_folder).expect("the real folder makes");
    write_file(&real_folder.join("notes.txt"), b"notes");
    let alias_path = test_directory.path().join("alias");
    std::os::windows::fs::symlink_dir(&real_folder, &alias_path).expect("the symlink makes");
    let server = create_test_call_server();
    let through_alias_names = path_names_of(&alias_path, &["notes.txt"]);

    let attributes_answer = exchange_call(
        &server,
        &FileServiceCall::ReadAttributes {
            path_names: through_alias_names.clone(),
        },
    );
    assert_eq!(
        attributes_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFolder
        }
    );
    let listing_result = exchange_listing(&server, &through_alias_names);
    assert_eq!(
        listing_result.expect_err("the listing is refused"),
        FileServiceRefusal::NotFolder
    );
    let (range_head, range_bytes, _) = exchange_range(&server, &through_alias_names, 0, 4);
    assert_eq!(
        range_head,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFolder
        }
    );
    assert!(range_bytes.is_empty());
    let link_answer = exchange_call(
        &server,
        &FileServiceCall::ReadLink {
            path_names: through_alias_names,
        },
    );
    assert_eq!(
        link_answer,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFolder
        }
    );
}

#[cfg(unix)]
#[test]
fn a_folder_replaced_by_a_link_after_its_parent_opened_is_not_followed() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let parent_folder = test_directory.path().join("parent");
    let subfolder_path = parent_folder.join("sub");
    std::fs::create_dir_all(&subfolder_path).expect("the folders make");
    write_file(&subfolder_path.join("file.txt"), b"inside");
    let resolved_parent =
        resolve_entry_path(&path_names_of(&parent_folder, &[])).expect("the parent resolves");
    let held_parent_folder =
        open_child_folder(&resolved_parent.parent_folder, "parent").expect("the parent opens");
    let elsewhere_folder = test_directory.path().join("elsewhere");
    std::fs::create_dir(&elsewhere_folder).expect("the elsewhere folder makes");
    write_file(&elsewhere_folder.join("file.txt"), b"elsewhere");
    std::fs::remove_dir_all(&subfolder_path).expect("the subfolder leaves");
    make_symlink(&elsewhere_folder, &subfolder_path);
    let open_result = open_child_folder(&held_parent_folder, "sub");
    assert_eq!(open_result.map(|_| ()), Err(FileServiceRefusal::NotFolder));
}

#[cfg(windows)]
#[test]
fn a_windows_folder_replaced_by_a_link_after_its_parent_opened_is_not_followed() {
    let test_directory = TempDir::new().expect("the test directory makes");
    let parent_folder = test_directory.path().join("parent");
    let subfolder_path = parent_folder.join("sub");
    std::fs::create_dir_all(&subfolder_path).expect("the folders make");
    write_file(&subfolder_path.join("file.txt"), b"inside");
    let resolved_parent =
        resolve_entry_path(&path_names_of(&parent_folder, &[])).expect("the parent resolves");
    let held_parent_folder =
        open_child_folder(&resolved_parent.parent_folder, "parent").expect("the parent opens");
    let elsewhere_folder = test_directory.path().join("elsewhere");
    std::fs::create_dir(&elsewhere_folder).expect("the elsewhere folder makes");
    write_file(&elsewhere_folder.join("file.txt"), b"elsewhere");
    std::fs::remove_dir_all(&subfolder_path).expect("the subfolder leaves");
    std::os::windows::fs::symlink_dir(&elsewhere_folder, &subfolder_path)
        .expect("the symlink makes");
    let open_result = open_child_folder(&held_parent_folder, "sub");
    assert_eq!(open_result.map(|_| ()), Err(FileServiceRefusal::NotFolder));
}

#[cfg(windows)]
#[test]
fn a_short_windows_path_name_resolves_to_the_stored_long_name() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let test_directory = TempDir::new().expect("the test directory makes");
    let file_path = test_directory.path().join("file.txt");
    write_file(&file_path, b"x");
    let mut long_path_wide_characters: Vec<u16> = file_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut short_path_buffer = vec![0u16; 1024];
    // SAFETY: the input wide string is NUL-terminated and outlives the
    // call. The output buffer is writable storage of the size given.
    let short_path_length = unsafe {
        GetShortPathNameW(
            long_path_wide_characters.as_ptr(),
            short_path_buffer.as_mut_ptr(),
            short_path_buffer.len() as u32,
        )
    };
    assert!(short_path_length > 0 && (short_path_length as usize) < short_path_buffer.len());
    let _ = &mut long_path_wide_characters;
    let short_path = PathBuf::from(std::ffi::OsString::from_wide(
        &short_path_buffer[..short_path_length as usize],
    ));
    let short_path_names = path_names_of(&short_path, &[]);
    assert!(short_path_names
        .iter()
        .all(|path_name| !path_name.contains('~')));
    let (entry_name, attributes) =
        read_entry_attributes(&short_path_names).expect("the short path reads");
    assert_eq!(entry_name, "file.txt");
    assert_eq!(attributes.entry_kind, FileEntryKind::RegularFile);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_recreated_file_with_a_reused_file_number_has_a_new_identity() {
    use std::os::unix::fs::MetadataExt;
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    write_file(&file_path, b"x");
    let path_names = path_names_of(&file_path, &[]);
    let first_stat = stat_entry(&resolve_entry_path(&path_names).expect("the path resolves"))
        .expect("the entry stats");
    let first_file_number = std::fs::metadata(&file_path)
        .expect("the metadata reads")
        .ino();
    for _recreate_index in 0..1000 {
        std::fs::remove_file(&file_path).expect("the file removes");
        write_file(&file_path, b"x");
        let recreated_file_number = std::fs::metadata(&file_path)
            .expect("the metadata reads")
            .ino();
        if recreated_file_number == first_file_number {
            let recreated_stat =
                stat_entry(&resolve_entry_path(&path_names).expect("the path resolves"))
                    .expect("the entry stats");
            if !recreated_stat.identity_key.ends_with(":-") {
                assert_ne!(recreated_stat.identity_key, first_stat.identity_key);
            }
            return;
        }
    }
}

#[cfg(windows)]
#[test]
fn a_windows_listing_version_equals_the_handle_version() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    write_file(&file_path, b"x");
    let (_stored_names, folder_file) =
        open_listed_folder(&path_names_of(directory.path(), &[])).expect("the folder opens");
    let mut folder_entries = read_folder_entries(folder_file).expect("the entries read");
    let listed_version = loop {
        match folder_entries.next() {
            Some(Ok(FolderEntryOutcome::Entry(folder_entry)))
                if folder_entry.entry_name == "notes.txt" =>
            {
                break folder_entry.attributes.file_version;
            }
            Some(Ok(_)) => continue,
            other_outcome => panic!("the listing outcome is {other_outcome:?}"),
        }
    };
    let (_entry_name, attributes) =
        read_entry_attributes(&path_names_of(&file_path, &[])).expect("the attributes read");
    assert_eq!(listed_version, attributes.file_version);
}

#[cfg(unix)]
#[test]
fn a_listing_version_equals_the_handle_version() {
    let directory = TempDir::new().expect("the directory makes");
    let file_path = directory.path().join("notes.txt");
    write_file(&file_path, b"x");
    let path_names = path_names_of(&file_path, &[]);
    let change_target =
        write::resolve_change_target(&path_names).expect("the change target resolves");
    let listing_stat =
        write::find_entry_in_change_folder(&change_target.change_folder, &change_target.entry_name)
            .expect("the listing stat reads");
    let opened_file = std::fs::File::open(&file_path).expect("the file opens");
    let handle_version =
        file_version_of_opened_file(&opened_file).expect("the handle version reads");
    assert_eq!(listing_stat.file_version, handle_version);
}

#[cfg(unix)]
#[test]
fn a_name_that_a_path_cannot_hold_leaves_the_rest_of_the_listing() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_path = directory.path().join("units");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    std::fs::write(folder_path.join("kept.txt"), b"hi").expect("the file writes");
    std::fs::write(folder_path.join("dev\\x2dport"), b"hi").expect("the file writes");
    std::fs::create_dir(folder_path.join("dev\\x2dfolder")).expect("the folder makes");
    let server = create_test_call_server();
    let parent_names = path_names_of(directory.path(), &[]);
    let folder_names = path_names_of(directory.path(), &["units"]);
    server.record_listings(&[parent_names]);

    let listed_folders = exchange_listing(&server, &folder_names).expect("the folder lists");

    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].folder_path_names, folder_names);
    let entry_names: Vec<&str> = listed_folders[0]
        .entries
        .iter()
        .map(|folder_entry| folder_entry.entry_name.as_str())
        .collect();
    assert_eq!(entry_names, ["kept.txt"]);
    let mut hidden_names = listed_folders[0].unrepresentable_entry_names.clone();
    hidden_names.sort();
    assert_eq!(hidden_names, ["dev\\x2dfolder", "dev\\x2dport"]);
}

#[cfg(unix)]
#[test]
fn a_missing_entry_maps_to_not_found_and_an_input_output_error_keeps_its_text() {
    assert_eq!(
        map_io_error_to_refusal(io::Error::from_raw_os_error(libc::ENOENT)),
        FileServiceRefusal::NotFound
    );
    assert_eq!(
        map_io_error_to_refusal(io::Error::from_raw_os_error(libc::EIO)),
        FileServiceRefusal::IoError {
            error_detail: io::Error::from_raw_os_error(libc::EIO).to_string(),
        }
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_reclaimed_entry_on_macos_maps_to_not_found_in_every_mapping() {
    let reclaimed_error = || io::Error::from_raw_os_error(libc::EBADF);
    assert_eq!(
        map_io_error_to_refusal(reclaimed_error()),
        FileServiceRefusal::NotFound
    );
    assert_eq!(
        refuse_for_open_error(reclaimed_error()),
        FileServiceRefusal::NotFound
    );
    assert_eq!(
        write::map_unix_change_error(&reclaimed_error()),
        FileServiceRefusal::NotFound
    );
    assert!(build_folder_entry_outcome(b"gone.md".to_vec(), Err(reclaimed_error())).is_none());
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn a_bad_descriptor_error_off_macos_stays_an_input_output_error() {
    assert_eq!(
        map_io_error_to_refusal(io::Error::from_raw_os_error(libc::EBADF)),
        FileServiceRefusal::IoError {
            error_detail: io::Error::from_raw_os_error(libc::EBADF).to_string(),
        }
    );
}
