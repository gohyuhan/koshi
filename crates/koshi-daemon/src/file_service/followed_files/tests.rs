//! Tests for the files that a macOS file service follows one by one.

use std::io::Write;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};

use tempfile::TempDir;

use super::*;

/// How long a test waits for a report that comes.
const REPORT_WAIT: Duration = Duration::from_secs(10);

/// How long a test waits before it states that no report comes.
const SILENCE_WAIT: Duration = Duration::from_millis(500);

/// Followed files that hold at most `maximum_file_count_per_list` files in each
/// list, and the paths they report.
fn start_test_files(maximum_file_count_per_list: usize) -> (FollowedFiles, Receiver<PathBuf>) {
    let (report_sender, report_receiver) = channel();
    let followed_files = FollowedFiles::start(maximum_file_count_per_list, move |file_path| {
        let _ = report_sender.send(file_path);
    })
    .expect("the following starts");
    (followed_files, report_receiver)
}

/// A new file `file_name` in `directory`, open for writing, and its path.
fn create_open_file(directory: &TempDir, file_name: &str) -> (File, PathBuf) {
    let file_path = directory.path().join(file_name);
    let open_file = File::create(&file_path).expect("the file is made");
    (open_file, file_path)
}

/// Read reports until none comes for [`SILENCE_WAIT`].
fn drain_reports(report_receiver: &Receiver<PathBuf>) -> Vec<PathBuf> {
    let mut reported_paths = Vec::new();
    while let Ok(reported_path) = report_receiver.recv_timeout(SILENCE_WAIT) {
        reported_paths.push(reported_path);
    }
    reported_paths
}

/// The followed paths of one list, the one used longest ago first.
fn list_paths(followed_files: &FollowedFiles, follow_reason: FollowReason) -> Vec<PathBuf> {
    lock(&followed_files.lists)
        .list_mut(follow_reason)
        .path_by_use_number
        .values()
        .cloned()
        .collect()
}

#[test]
fn each_write_to_an_open_file_is_reported_and_a_read_is_not() {
    let directory = TempDir::new().expect("the directory is made");
    let (mut open_file, file_path) = create_open_file(&directory, "log.txt");
    let (followed_files, report_receiver) = start_test_files(4);
    followed_files.follow(&file_path, FollowReason::Read);

    for _ in 0..2 {
        open_file.write_all(b"line").expect("the file is written");
        assert_eq!(
            report_receiver.recv_timeout(REPORT_WAIT),
            Ok(file_path.clone())
        );
        drain_reports(&report_receiver);
    }
    open_file.set_len(2).expect("the file is cut");
    assert_eq!(
        report_receiver.recv_timeout(REPORT_WAIT),
        Ok(file_path.clone())
    );
    drain_reports(&report_receiver);

    assert_eq!(std::fs::read(&file_path).expect("the file reads"), b"li");
    assert_eq!(
        report_receiver.recv_timeout(SILENCE_WAIT),
        Err(RecvTimeoutError::Timeout)
    );
}

#[test]
fn many_writes_in_one_interval_give_few_reports() {
    let directory = TempDir::new().expect("the directory is made");
    let (mut open_file, file_path) = create_open_file(&directory, "log.txt");
    let (followed_files, report_receiver) = start_test_files(4);
    followed_files.follow(&file_path, FollowReason::Read);

    let write_start = std::time::Instant::now();
    for _ in 0..5000 {
        open_file.write_all(b"line").expect("the file is written");
    }
    let interval_count = write_start.elapsed().as_millis() / REPORT_INTERVAL.as_millis();
    let report_count = drain_reports(&report_receiver).len() as u128;
    assert!(
        (1..=interval_count + 2).contains(&report_count),
        "{report_count} reports in {interval_count} intervals"
    );
}

#[test]
fn a_replaced_file_is_let_go_and_the_new_one_is_followed_at_its_next_use() {
    let directory = TempDir::new().expect("the directory is made");
    let (mut first_file, file_path) = create_open_file(&directory, "log.txt");
    let (mut second_file, new_path) = create_open_file(&directory, "log.txt.new");
    let (followed_files, report_receiver) = start_test_files(4);
    followed_files.follow(&file_path, FollowReason::Read);

    std::fs::rename(&new_path, &file_path).expect("the file is replaced");
    followed_files.follow(&file_path, FollowReason::Changed);
    drain_reports(&report_receiver);
    first_file
        .write_all(b"old")
        .expect("the old file is written");
    assert_eq!(drain_reports(&report_receiver), Vec::<PathBuf>::new());
    second_file
        .write_all(b"new")
        .expect("the new file is written");
    assert_eq!(
        report_receiver.recv_timeout(REPORT_WAIT),
        Ok(file_path.clone())
    );

    std::fs::remove_file(&file_path).expect("the file is deleted");
    let deadline = std::time::Instant::now() + REPORT_WAIT;
    while !lock(&followed_files.lists).path_by_follow_number.is_empty() {
        assert!(std::time::Instant::now() < deadline, "the file is followed");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(list_paths(&followed_files, FollowReason::Changed).is_empty());
}

#[test]
fn a_full_list_lets_go_of_the_file_used_longest_ago_and_leaves_the_other_list() {
    let directory = TempDir::new().expect("the directory is made");
    let open_files: Vec<(File, PathBuf)> = (0..6)
        .map(|file_index| create_open_file(&directory, &format!("file-{file_index}")))
        .collect();
    let path_of = |file_index: usize| open_files[file_index].1.clone();
    let (followed_files, _report_receiver) = start_test_files(2);

    followed_files.follow(&path_of(0), FollowReason::Read);
    followed_files.follow(&path_of(1), FollowReason::Read);
    // A change of a read file counts as a use, and the file stays a read one.
    followed_files.follow(&path_of(0), FollowReason::Changed);
    followed_files.follow(&path_of(2), FollowReason::Read);
    for file_index in 3..6 {
        followed_files.follow(&path_of(file_index), FollowReason::Changed);
    }
    assert_eq!(
        list_paths(&followed_files, FollowReason::Read),
        [path_of(0), path_of(2)]
    );
    assert_eq!(
        list_paths(&followed_files, FollowReason::Changed),
        [path_of(4), path_of(5)]
    );

    // A changed file that a viewer then reads moves to the read files.
    followed_files.follow(&path_of(4), FollowReason::Read);
    assert_eq!(
        list_paths(&followed_files, FollowReason::Read),
        [path_of(2), path_of(4)]
    );
    assert_eq!(
        list_paths(&followed_files, FollowReason::Changed),
        [path_of(5)]
    );
    assert_eq!(lock(&followed_files.lists).path_by_follow_number.len(), 3);

    followed_files.clear();
    assert!(lock(&followed_files.lists).path_by_follow_number.is_empty());
}

#[test]
fn only_a_regular_file_is_followed_and_a_limit_of_0_follows_none() {
    let directory = TempDir::new().expect("the directory is made");
    let (_open_file, file_path) = create_open_file(&directory, "log.txt");
    let link_path = directory.path().join("link");
    std::os::unix::fs::symlink(&file_path, &link_path).expect("the link is made");
    let (followed_files, _report_receiver) = start_test_files(4);
    for other_path in [
        directory.path().to_path_buf(),
        link_path,
        directory.path().join("missing"),
    ] {
        followed_files.follow(&other_path, FollowReason::Read);
    }
    assert!(lock(&followed_files.lists).path_by_follow_number.is_empty());

    let (no_files, _report_receiver) = start_test_files(0);
    no_files.follow(&file_path, FollowReason::Read);
    assert!(lock(&no_files.lists).path_by_follow_number.is_empty());
}

#[test]
fn a_drop_ends_the_report_thread() {
    let (followed_files, report_receiver) = start_test_files(4);
    drop(followed_files);
    assert_eq!(
        report_receiver.recv_timeout(REPORT_WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
}
