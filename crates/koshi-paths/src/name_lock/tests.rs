//! Tests for name byte locks, with a second process that holds one.

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

use super::*;

/// The variable that names the lock file the helper process locks.
const LOCK_PATH_VARIABLE: &str = "KOSHI_TEST_NAME_LOCK_PATH";

/// The text the helper process prints once it holds the lock. The test
/// harness may print the test's name before it on the same line.
const LOCKED_MARKER: &str = "name byte locked";

/// The name byte the helper process locks.
const HELD_NAME_OFFSET: u64 = 4_000_000_000;

/// Run in a child process by
/// `a_name_byte_another_process_holds_is_refused_until_that_process_ends`:
/// lock [`HELD_NAME_OFFSET`] of the file `KOSHI_TEST_NAME_LOCK_PATH` names,
/// print [`LOCKED_MARKER`], and hold the lock until standard input closes.
#[test]
#[ignore = "runs only as the child process of another test"]
fn hold_a_name_byte_for_the_parent_process() {
    let lock_path = std::env::var_os(LOCK_PATH_VARIABLE).expect("the lock path variable");
    let name_lock_file = NameLockFile::open(Path::new(&lock_path)).expect("the lock file");
    assert!(name_lock_file
        .try_lock_name_byte(HELD_NAME_OFFSET)
        .expect("the lock call"));
    println!("{LOCKED_MARKER}");
    let mut standard_input_bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut standard_input_bytes)
        .expect("read standard input");
}

#[test]
fn a_name_byte_another_process_holds_is_refused_until_that_process_ends() {
    let lock_directory = tempfile::tempdir().expect("a temporary folder");
    let lock_path = lock_directory.path().join("download-names.lock");
    let mut holder_process = Command::new(std::env::current_exe().expect("this test binary"))
        .args([
            "--ignored",
            "--exact",
            "name_lock::tests::hold_a_name_byte_for_the_parent_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOCK_PATH_VARIABLE, &lock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the holder process");
    let holder_output = BufReader::new(holder_process.stdout.take().expect("the output pipe"));
    let mut holder_lines = holder_output.lines();
    while !holder_lines
        .next()
        .expect("the holder prints its marker")
        .expect("a line")
        .ends_with(LOCKED_MARKER)
    {}
    let name_lock_file = NameLockFile::open(&lock_path).expect("the lock file");

    assert!(!name_lock_file
        .try_lock_name_byte(HELD_NAME_OFFSET)
        .expect("the lock call"));
    assert!(name_lock_file
        .try_lock_name_byte(HELD_NAME_OFFSET + 1)
        .expect("the lock call"));

    drop(holder_process.stdin.take());
    assert!(holder_process.wait().expect("the holder ends").success());
    assert!(name_lock_file
        .try_lock_name_byte(HELD_NAME_OFFSET)
        .expect("the lock call"));
}

#[test]
fn a_free_name_byte_is_locked_and_an_offset_past_2_63_is_refused() {
    let lock_directory = tempfile::tempdir().expect("a temporary folder");
    let name_lock_file = NameLockFile::open(&lock_directory.path().join("download-names.lock"))
        .expect("the lock file");

    assert!(name_lock_file.try_lock_name_byte(7).expect("the lock call"));
    let offset_error = name_lock_file
        .try_lock_name_byte(1 << 63)
        .expect_err("an offset past 2^63");
    assert_eq!(offset_error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        offset_error.to_string(),
        "a name byte lies past the last offset a lock reaches"
    );
}
