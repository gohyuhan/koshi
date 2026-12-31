//! Tests for the Linux FUSE session folder file system.

use super::*;

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};

use crate::session_folder::ROOT_ENTRY_ID;
use koshi_ipc::file_service::NotWritableReason;

fn create_test_unlinked_file(directory: &Path, file_name: &str) -> UnlinkedFile {
    let backing_path = directory.join(file_name);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&backing_path)
        .expect("the test unlinked file creates");
    UnlinkedFile {
        backing_file: file,
        backing_path,
    }
}

#[test]
fn a_thread_that_leaves_the_shared_descriptors_closes_them_for_itself_alone() {
    let directory = tempfile::tempdir().expect("the test folder makes");
    let shared_file = fs::File::create(directory.path().join("shared")).expect("the file opens");
    let shared_descriptor = shared_file.as_raw_fd();
    let own_file_path = directory.path().join("own");

    std::thread::spawn(move || {
        leave_shared_descriptors().expect("the thread leaves the descriptors");
        // SAFETY: F_GETFD takes no pointer.
        let flags = unsafe { libc::fcntl(shared_descriptor, libc::F_GETFD) };
        assert_eq!(flags, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        fs::write(own_file_path, b"own").expect("the thread opens files of its own");
    })
    .join()
    .expect("the thread ends");

    shared_file.set_len(3).expect("the file stays open here");
    assert_eq!(
        fs::read(directory.path().join("own")).expect("the file reads"),
        b"own"
    );
}

#[test]
fn unlinked_file_sparse_write_read_and_truncate_stay_disk_backed() {
    let directory = tempfile::tempdir().expect("the test folder makes");
    let unlinked_file = create_test_unlinked_file(directory.path(), "unlinked-1");
    let sparse_offset = 1 << 20;
    unlinked_file
        .write_at(sparse_offset, b"z")
        .expect("the sparse write lands");
    assert_eq!(
        unlinked_file.length_bytes().expect("the length reads"),
        sparse_offset + 1
    );
    assert_eq!(
        unlinked_file.read_at(0, 4).expect("the hole reads"),
        [0, 0, 0, 0]
    );
    assert_eq!(
        unlinked_file
            .read_at(sparse_offset, 1)
            .expect("the written byte reads"),
        b"z".to_vec()
    );
    unlinked_file
        .truncate(2)
        .expect("the unlinked file truncates");
    assert_eq!(unlinked_file.length_bytes().expect("the length reads"), 2);
    assert_eq!(
        unlinked_file
            .read_at(0, 4)
            .expect("the shortened file reads"),
        [0, 0]
    );
    let backing_path = unlinked_file.backing_path.clone();
    drop(unlinked_file);
    assert!(!backing_path.exists());
}

#[test]
fn unmount_carried_mount_accepts_a_path_that_is_not_mounted() {
    let directory = tempfile::tempdir().expect("the test folder makes");
    assert!(unmount_carried_mount(directory.path()).is_ok());
}

#[test]
fn only_the_fuse_mounts_of_koshi_are_listed_with_their_decoded_paths() {
    let mountinfo_text = "28 1 0:25 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
        92 28 0:55 / /home/user/koshi/desk rw,nodev - fuse.koshi koshi rw\n\
        93 28 0:56 / /home/user/koshi/my\\040desk rw,nodev shared:7 master:1 - fuse.koshi koshi rw\n\
        94 28 0:57 / /home/user/koshi/other rw,nodev - fuse.sshfs other: rw\n\
        95 28 0:58 / /home/user/fuse.koshi rw - tmpfs tmpfs rw\n";
    assert_eq!(
        parse_koshi_mount_paths(mountinfo_text),
        vec![
            PathBuf::from("/home/user/koshi/desk"),
            PathBuf::from("/home/user/koshi/my desk"),
        ]
    );
}

#[test]
fn mountinfo_path_decodes_octal_escapes() {
    assert_eq!(
        decode_mountinfo_path("/home/user/koshi/my\\040folder"),
        b"/home/user/koshi/my folder".to_vec()
    );
}

fn build_test_file_system(
    folder: &Arc<SessionFolder>,
    unlinked_file_directory: &Path,
) -> SharedFileSystem {
    SharedFileSystem(Arc::new(SessionFolderFileSystem {
        folder: Arc::clone(folder),
        change_replay: Arc::new(ChangeReplay::default()),
        directory_entries_by_handle: Mutex::new(HashMap::new()),
        next_directory_handle: AtomicU64::new(1),
        file_handles_by_id: Mutex::new(HashMap::new()),
        next_file_handle: AtomicU64::new(1),
        unlinked_file_directory: unlinked_file_directory.to_path_buf(),
        next_unlinked_file_number: AtomicU64::new(1),
        change_threads: ChangeThreads::default(),
    }))
}

/// A folder of a server that takes no connection.
fn open_folder_of_unreachable_server(state_directory: &Path) -> SessionFolder {
    let saved_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:1".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    SessionFolder::open(state_directory, &saved_server).expect("the folder opens")
}

#[test]
fn a_truncate_that_has_to_wait_for_a_rename_leaves_the_file_as_it_is() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let (held_rename, folder, file_entry_id) =
        SessionFolder::open_with_edited_test_file_in_rename(test_directory.path());
    let file_system = build_test_file_system(&folder, test_directory.path());
    let truncate = || {
        file_system.set_entry_attributes(
            file_entry_id,
            true,
            None,
            Some(0),
            EntryTimes::default(),
            None,
        )
    };

    assert!(run_without_change_wait(truncate).is_none());
    assert_eq!(folder.read_unfinished_test_edit_length(), Some(4));

    drop(held_rename);
    folder.close();
}

#[test]
fn a_truncate_gives_the_attributes_with_the_new_length() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let (_fake_desk, folder, file_entry_id) =
        SessionFolder::open_with_shrinking_test_file(test_directory.path());
    let folder = Arc::new(folder);
    let file_system = build_test_file_system(&folder, test_directory.path());

    let attributes = run_without_change_wait(|| {
        file_system.set_entry_attributes(
            file_entry_id,
            true,
            None,
            Some(1),
            EntryTimes::default(),
            None,
        )
    })
    .expect("the truncate waits for no change")
    .expect("the truncate lands");

    assert_eq!(attributes.file_length_bytes, 1);
    assert_eq!(folder.read_unfinished_test_edit_length(), Some(1));
    folder.close();
}

#[test]
fn a_length_change_by_path_needs_the_write_bit_and_one_by_handle_does_not() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let folder = Arc::new(open_folder_of_unreachable_server(test_directory.path()));
    let file_entry_id = folder
        .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o444)
        .expect("the file is made")
        .entry_id;
    let file_system = build_test_file_system(&folder, test_directory.path());
    let read_mode_and_length = || {
        let attributes = folder
            .read_entry_attributes(file_entry_id)
            .expect("the attributes read");
        (attributes.unix_mode, attributes.file_length_bytes)
    };

    for unix_mode in [None, Some(0o600)] {
        let set_result = file_system.set_entry_attributes(
            file_entry_id,
            false,
            unix_mode,
            Some(3),
            EntryTimes::default(),
            None,
        );
        assert_eq!(
            set_result.map_err(i32::from).map(|_| ()),
            Err(libc::EACCES),
            "{unix_mode:?}"
        );
        assert_eq!(read_mode_and_length(), (0o444, 0));
    }
    file_system
        .set_entry_attributes(
            file_entry_id,
            true,
            None,
            Some(3),
            EntryTimes::default(),
            None,
        )
        .expect("the length is set through the open file");
    assert_eq!(read_mode_and_length(), (0o444, 3));
    folder.close();
}

#[test]
fn a_time_change_gives_the_attributes_with_the_new_time() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let folder = Arc::new(open_folder_of_unreachable_server(test_directory.path()));
    let file_entry_id = folder
        .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o644)
        .expect("the file is made")
        .entry_id;
    let file_system = build_test_file_system(&folder, test_directory.path());
    let old_time = UNIX_EPOCH - Duration::new(1, 500_000_000);
    let entry_times = EntryTimes {
        accessed_time: None,
        modified_time: Some(build_entry_time(TimeOrNow::SpecificTime(old_time))),
    };

    for file_length_bytes in [None, Some(3)] {
        let attributes = file_system
            .set_entry_attributes(
                file_entry_id,
                true,
                None,
                file_length_bytes,
                entry_times,
                None,
            )
            .expect("the time is set");
        assert_eq!(attributes.modified_time_unix_ns, -1_500_000_000);
        assert_eq!(file_attr(file_entry_id, &attributes).mtime, old_time);
        assert_eq!(attributes.file_length_bytes, file_length_bytes.unwrap_or(0));
    }
    folder.close();
}

#[test]
fn the_mounted_root_is_named_from_itself() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let (folder_path_names, entry_name) = split_replay_path(&[]);
    let root_descriptor =
        open_replay_folder(test_directory.path(), folder_path_names).expect("the root opens");
    set_present_times(&root_descriptor, entry_name).expect("the root takes its own time");
}

#[test]
fn a_request_leaves_its_thread_only_when_a_rename_stands_in_its_way() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let folder = Arc::new(open_folder_of_unreachable_server(test_directory.path()));
    let file_system = build_test_file_system(&folder, test_directory.path());
    let start_request = |request: fn(&SessionFolder)| {
        let (thread_sender, thread_receiver) = std::sync::mpsc::channel();
        file_system.run_request(
            move |file_system| {
                request(&file_system.folder);
                std::thread::current().id()
            },
            move |_, request_thread| {
                let _ = thread_sender.send(request_thread);
            },
        );
        thread_receiver
    };
    let test_thread = std::thread::current().id();

    let held_rename = folder.hold_test_rename("held.txt", "renamed.txt");
    let held_lookup = start_request(|folder| {
        let _ = folder.lookup_entry(ROOT_ENTRY_ID, "renamed.txt");
    });
    assert_eq!(
        held_lookup.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    assert_eq!(start_request(|_| {}).try_recv(), Ok(test_thread));

    drop(held_rename);
    assert_ne!(
        held_lookup
            .recv_timeout(Duration::from_secs(20))
            .expect("the lookup ends"),
        test_thread
    );
    folder.close();
}

#[test]
fn a_folder_with_no_write_or_no_search_access_takes_no_name_change() {
    for root_unix_mode in [0o555, 0o600] {
        let test_directory = tempfile::tempdir().expect("the test folder makes");
        let (_fake_desk, folder) =
            SessionFolder::open_with_test_root_mode(test_directory.path(), root_unix_mode);
        let file_system = build_test_file_system(&folder, test_directory.path());
        let open_folder_id = folder
            .lookup_entry(ROOT_ENTRY_ID, "open")
            .expect("the folder looks up")
            .entry_id;
        let make_file = |entry_name: &str| {
            file_system
                .make_named_entry(false, ROOT_ENTRY_ID, entry_name, |folder| {
                    folder.create_file(ROOT_ENTRY_ID, entry_name, 0o644)
                })
                .map(|_| ())
        };
        let rename = |from_folder_id, from_name, to_folder_id, to_name| {
            file_system.rename_named_entry(from_folder_id, from_name, to_folder_id, to_name, None)
        };
        let change_results = [
            ("a file of the viewer's own system", make_file(".DS_Store")),
            ("a file", make_file("new.txt")),
            (
                "a delete",
                file_system.delete_named_entry(ROOT_ENTRY_ID, "notes.txt", false, None),
            ),
            (
                "a folder delete",
                file_system.delete_named_entry(ROOT_ENTRY_ID, "open", true, None),
            ),
            (
                "a rename out",
                rename(ROOT_ENTRY_ID, "notes.txt", open_folder_id, "notes.txt"),
            ),
            (
                "a rename in",
                rename(open_folder_id, "absent.txt", ROOT_ENTRY_ID, "moved.txt"),
            ),
        ];
        for (change_name, change_result) in change_results {
            assert_eq!(
                change_result.map_err(i32::from),
                Err(libc::EACCES),
                "{root_unix_mode:o} {change_name}"
            );
        }
        for (entry_name, is_present) in [
            ("notes.txt", true),
            (".DS_Store", false),
            ("new.txt", false),
        ] {
            assert_eq!(
                folder.lookup_entry(ROOT_ENTRY_ID, entry_name).is_ok(),
                is_present,
                "{root_unix_mode:o} {entry_name}"
            );
        }
        folder.close();
    }
}

#[test]
fn a_folder_with_write_and_search_access_takes_name_changes() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let (_fake_desk, folder) =
        SessionFolder::open_with_test_root_mode(test_directory.path(), 0o300);
    let file_system = build_test_file_system(&folder, test_directory.path());
    file_system
        .make_named_entry(false, ROOT_ENTRY_ID, ".DS_Store", |folder| {
            folder.create_file(ROOT_ENTRY_ID, ".DS_Store", 0o644)
        })
        .expect("the file is made");
    file_system
        .delete_named_entry(ROOT_ENTRY_ID, ".DS_Store", false, None)
        .expect("the file goes");
    file_system
        .rename_named_entry(ROOT_ENTRY_ID, "notes.txt", ROOT_ENTRY_ID, "moved.txt", None)
        .expect("the file moves");
    assert!(folder.lookup_entry(ROOT_ENTRY_ID, "moved.txt").is_ok());
    folder.close();
}

#[test]
fn a_replayed_create_finds_the_entry_of_desk_in_a_folder_with_no_write_access() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let (_fake_desk, folder) =
        SessionFolder::open_with_test_root_mode(test_directory.path(), 0o555);
    let file_system = build_test_file_system(&folder, test_directory.path());
    let found = file_system
        .make_named_entry(true, ROOT_ENTRY_ID, "notes.txt", |_| {
            panic!("a replay makes no entry")
        })
        .expect("the entry is found");
    assert_eq!(found.attributes.file_length_bytes, 4);
    folder.close();
}

#[test]
fn a_name_that_the_viewer_answers_itself_needs_search_access_to_its_folder() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    for (root_unix_mode, lookup_error) in [(0o600, Some(libc::EACCES)), (0o500, None)] {
        let state_directory = test_directory.path().join(format!("{root_unix_mode:o}"));
        fs::create_dir(&state_directory).expect("the state folder makes");
        let (_fake_desk, folder) =
            SessionFolder::open_with_test_root_mode(&state_directory, root_unix_mode);
        folder
            .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o644)
            .expect("the file is made");
        let file_system = build_test_file_system(&folder, &state_directory);
        assert_eq!(
            file_system
                .look_up_entry(ROOT_ENTRY_ID, ".DS_Store")
                .err()
                .map(i32::from),
            lookup_error,
            "{root_unix_mode:o}"
        );
        folder.close();
    }
}

/// The attributes of a file with `unix_mode`.
fn build_file_attributes(unix_mode: u32) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 0,
        file_version: "version-1".to_string(),
        entry_identity_key: "file-1".to_string(),
        unix_mode,
        modified_time_unix_ns: 0,
    }
}

#[test]
fn an_open_needs_each_access_that_its_flags_name() {
    let read_and_write = AccessFlags::R_OK | AccessFlags::W_OK;
    for (open_flags, needed_access) in [
        (libc::O_RDONLY, AccessFlags::R_OK),
        (libc::O_WRONLY | libc::O_APPEND, AccessFlags::W_OK),
        (libc::O_RDWR | libc::O_NONBLOCK, read_and_write),
        (libc::O_ACCMODE, read_and_write),
    ] {
        assert_eq!(
            find_opened_access(OpenFlags(open_flags)),
            needed_access,
            "{open_flags:o}"
        );
    }
}

#[test]
fn only_the_owner_bits_give_access() {
    let every_access = AccessFlags::R_OK | AccessFlags::W_OK | AccessFlags::X_OK;
    for (unix_mode, needed_access, is_allowed) in [
        (0o644, AccessFlags::W_OK, true),
        (0o444, AccessFlags::R_OK, true),
        (0o444, AccessFlags::W_OK, false),
        (0o466, AccessFlags::W_OK, false),
        (0o200, AccessFlags::R_OK, false),
        (0o600, AccessFlags::X_OK, false),
        (0o700, every_access, true),
        (0o000, AccessFlags::F_OK, true),
    ] {
        let check_result = check_shown_access(&build_file_attributes(unix_mode), needed_access);
        assert_eq!(
            check_result.map_err(i32::from),
            if is_allowed {
                Ok(())
            } else {
                Err(libc::EACCES)
            },
            "{unix_mode:o} {needed_access}"
        );
    }
}

#[test]
fn a_refused_save_gives_the_error_of_its_reason() {
    for (refusal_reason, errno) in [
        (SaveRefusalReason::NoWriteAccess, libc::EACCES),
        (SaveRefusalReason::PermissionDenied, libc::EACCES),
        (SaveRefusalReason::ReadOnlyFileSystem, libc::EROFS),
        (SaveRefusalReason::NoSpace, libc::ENOSPC),
        (SaveRefusalReason::HeldOpenByAnotherProgram, libc::EBUSY),
        (SaveRefusalReason::RestorePending, libc::EBUSY),
        (SaveRefusalReason::TooLargeForOneRequest, libc::EFBIG),
        (SaveRefusalReason::OtherRefusal, libc::EIO),
    ] {
        let save_error = SessionFolderError::SaveRefused { refusal_reason };
        assert_eq!(
            i32::from(session_folder_error_to_errno("write", save_error)),
            errno,
            "{refusal_reason:?}"
        );
    }
}

fn list_every_folder_error() -> Vec<SessionFolderError> {
    vec![
        SessionFolderError::NoCertificateFingerprint,
        SessionFolderError::UnknownStateFormat {
            found_text: "2\n".to_string(),
        },
        SessionFolderError::StateFolder(std::io::Error::other("disk")),
        SessionFolderError::StaleEntryId,
        SessionFolderError::Unreachable,
        SessionFolderError::GrantRefused {
            message: "no grant".to_string(),
        },
        SessionFolderError::MalformedAnswer {
            error_detail: "bytes".to_string(),
        },
        SessionFolderError::NoSpaceOnViewerDisk,
        SessionFolderError::OutboxEntryNotFound,
        SessionFolderError::OutboxEntrySending,
        SessionFolderError::AnswerNotOffered,
        SessionFolderError::EditChanged,
        SessionFolderError::EditInUse,
        SessionFolderError::EditIncomplete,
        SessionFolderError::LocalFileNotFound,
    ]
}

#[test]
fn each_folder_error_gives_one_error_number() {
    let error_numbers: Vec<i32> = list_every_folder_error()
        .into_iter()
        .map(|folder_error| i32::from(session_folder_error_to_errno("read", folder_error)))
        .collect();

    assert_eq!(
        error_numbers,
        [
            libc::EIO,
            libc::EIO,
            libc::EIO,
            libc::ESTALE,
            libc::EHOSTDOWN,
            libc::EACCES,
            libc::EIO,
            libc::ENOSPC,
            libc::ESTALE,
            libc::EBUSY,
            libc::EBUSY,
            libc::EBUSY,
            libc::EBUSY,
            libc::EBUSY,
            libc::ENOENT,
        ]
    );
}

#[test]
fn each_refusal_of_desk_gives_one_error_number() {
    let error_numbers: Vec<i32> = [
        FileServiceRefusal::InvalidName,
        FileServiceRefusal::NotFound,
        FileServiceRefusal::NotFolder,
        FileServiceRefusal::TooManyEntries,
        FileServiceRefusal::NotRegularFile,
        FileServiceRefusal::NotLink,
        FileServiceRefusal::Changed,
        FileServiceRefusal::Exists,
        FileServiceRefusal::NotEmpty,
        FileServiceRefusal::CrossDevice,
        FileServiceRefusal::RenameUnsupportedByFileSystem,
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::ReadOnlyFileSystem,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::RestorePending,
        },
        FileServiceRefusal::InvalidWrittenRanges,
        FileServiceRefusal::LinkTargetNotContained,
        FileServiceRefusal::PermissionDenied,
        FileServiceRefusal::IoError {
            error_detail: "disk".to_string(),
        },
    ]
    .iter()
    .map(|refusal| i32::from(refusal_to_errno(refusal)))
    .collect();

    assert_eq!(
        error_numbers,
        [
            libc::EINVAL,
            libc::ENOENT,
            libc::ENOTDIR,
            libc::EFBIG,
            libc::EISDIR,
            libc::EINVAL,
            libc::ESTALE,
            libc::EEXIST,
            libc::ENOTEMPTY,
            libc::EXDEV,
            libc::ENOSYS,
            libc::EACCES,
            libc::EROFS,
            libc::ENOSPC,
            libc::EBUSY,
            libc::EBUSY,
            libc::EINVAL,
            libc::EINVAL,
            libc::EACCES,
            libc::EIO,
        ]
    );
}
