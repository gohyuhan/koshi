//! Tests for the Linux FUSE session folder file system.

use super::*;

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
fn mountinfo_path_decodes_octal_escapes() {
    assert_eq!(
        decode_mountinfo_path("/home/user/koshi/my\\040folder"),
        b"/home/user/koshi/my folder".to_vec()
    );
}
