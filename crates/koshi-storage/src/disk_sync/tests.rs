//! Tests for the file sync: a written file and a folder sync at each strength,
//! and a sync that the system refuses returns its error.

use std::io::Write;

use super::*;

const SYNC_STRENGTHS: [SyncStrength; 2] = [SyncStrength::Durable, SyncStrength::Ordered];

#[test]
fn a_written_file_syncs_and_keeps_its_bytes() {
    let directory = tempfile::tempdir().expect("the temp folder makes");
    for sync_strength in SYNC_STRENGTHS {
        let file_path = directory.path().join(format!("{sync_strength:?}"));
        let mut written_file = File::create(&file_path).expect("the file makes");
        written_file.write_all(b"abc").expect("the bytes write");

        sync_file(&written_file, sync_strength).expect("the file syncs");

        assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"abc");
    }
}

#[cfg(unix)]
#[test]
fn a_folder_syncs() {
    let directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = File::open(directory.path()).expect("the folder opens");
    for sync_strength in SYNC_STRENGTHS {
        sync_file(&folder, sync_strength).expect("the folder syncs");
    }
}

#[cfg(unix)]
#[test]
fn a_sync_that_the_system_refuses_returns_its_error() {
    let (read_end, _write_end) = std::io::pipe().expect("the pipe makes");
    let pipe_file = File::from(std::os::fd::OwnedFd::from(read_end));
    for sync_strength in SYNC_STRENGTHS {
        let sync_error = sync_file(&pipe_file, sync_strength).expect_err("a pipe does not sync");
        assert!(sync_error.raw_os_error().is_some(), "{sync_error:?}");
    }
}
