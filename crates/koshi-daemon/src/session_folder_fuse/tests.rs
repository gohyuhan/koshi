//! Tests for the Linux FUSE session folder file system.

use super::*;

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};

use crate::session_folder::ROOT_ENTRY_ID;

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

#[test]
fn a_request_runs_on_its_own_thread_only_while_a_delete_holds_its_entry() {
    let test_directory = tempfile::tempdir().expect("the test folder makes");
    let saved_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:1".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: UNIX_EPOCH,
        last_used_at: None,
        pending_join: None,
    };
    let folder = Arc::new(
        SessionFolder::open(test_directory.path(), &saved_server).expect("the folder opens"),
    );
    let file_system = SharedFileSystem(Arc::new(SessionFolderFileSystem {
        folder: Arc::clone(&folder),
        change_replay: Arc::new(ChangeReplay::default()),
        directory_entries_by_handle: Mutex::new(HashMap::new()),
        next_directory_handle: AtomicU64::new(1),
        file_handles_by_id: Mutex::new(HashMap::new()),
        next_file_handle: AtomicU64::new(1),
        unlinked_file_directory: test_directory.path().to_path_buf(),
        next_unlinked_file_number: AtomicU64::new(1),
        change_threads: ChangeThreads::default(),
    }));
    let entry_ids = folder
        .assign_listed_entry_ids(
            ROOT_ENTRY_ID,
            &["held.txt".to_string(), "other.txt".to_string()],
        )
        .expect("the ids assign");
    let find_request_thread = |entry_id| {
        let (thread_sender, thread_receiver) = std::sync::mpsc::channel();
        file_system.run_request(entry_id, move |_| {
            let _ = thread_sender.send(std::thread::current().id());
        });
        thread_receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the request runs")
    };
    let request_thread = std::thread::current().id();

    assert_eq!(find_request_thread(entry_ids[0]), request_thread);
    let held_delete = folder.hold_test_delete(&["held.txt".to_string()]);
    assert_ne!(find_request_thread(entry_ids[0]), request_thread);
    assert_eq!(find_request_thread(entry_ids[1]), request_thread);
    drop(held_delete);
    assert_eq!(find_request_thread(entry_ids[0]), request_thread);
    folder.close();
}
