//! Tests of the router end log: which ends count, what the file holds, and
//! who waits for its lock.

use std::sync::mpsc;

use super::*;

/// How long a test waits to see that a locked log stays locked.
const LOCKED_WAIT_DURATION: Duration = Duration::from_millis(200);

fn moment_at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn read_log_text(runtime_directory: &Path) -> String {
    std::fs::read_to_string(resolve_router_end_log_path(runtime_directory)).expect("the log reads")
}

#[test]
fn the_third_end_in_five_minutes_stops_the_restart() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let mut router_end_log = RouterEndLog::lock(runtime_directory.path()).expect("the log opens");
    let end_seconds = [1_000, 1_100, 1_299];
    let mut can_start_answers = Vec::new();

    for (router_index, seconds) in end_seconds.into_iter().enumerate() {
        let router_token = ConnectionToken::from_secret(format!("router-{router_index}"));
        can_start_answers.push(
            router_end_log
                .count_router_end(Some(&router_token), moment_at(seconds))
                .expect("the end is counted"),
        );
    }

    assert_eq!(can_start_answers, vec![true, true, false]);
}

#[test]
fn an_end_leaves_the_log_after_five_minutes() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let mut router_end_log = RouterEndLog::lock(runtime_directory.path()).expect("the log opens");
    for seconds in [1_000, 1_001] {
        assert!(router_end_log
            .count_router_end(None, moment_at(seconds))
            .expect("the end is counted"));
    }

    let can_start = router_end_log
        .count_router_end(None, moment_at(1_300))
        .expect("the end is counted");

    drop(router_end_log);
    assert!(can_start);
    assert_eq!(
        read_log_text(runtime_directory.path()),
        "1\n1001000 -\n1300000 -\n"
    );
}

#[test]
fn an_end_after_the_clock_reading_leaves_the_log() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let mut router_end_log = RouterEndLog::lock(runtime_directory.path()).expect("the log opens");
    for _ in 0..3 {
        router_end_log
            .count_router_end(None, moment_at(9_000))
            .expect("the end is counted");
    }

    let can_start = router_end_log
        .count_router_end(None, moment_at(1_000))
        .expect("the end is counted");

    drop(router_end_log);
    assert!(can_start);
    assert_eq!(read_log_text(runtime_directory.path()), "1\n1000000 -\n");
}

#[test]
fn the_end_of_one_router_counts_once() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let router_token = ConnectionToken::from_secret("router-secret");

    for seconds in [1_000, 1_001, 1_002, 1_003] {
        let mut router_end_log =
            RouterEndLog::lock(runtime_directory.path()).expect("the log opens");
        assert!(router_end_log
            .count_router_end(Some(&router_token), moment_at(seconds))
            .expect("the end is counted"));
    }

    assert_eq!(
        read_log_text(runtime_directory.path()),
        format!("1\n1000000 {}\n", hash_connection_token(&router_token))
    );
}

#[test]
fn a_router_that_ended_before_it_answered_counts_each_time() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let mut router_end_log = RouterEndLog::lock(runtime_directory.path()).expect("the log opens");
    let can_start_answers: Vec<bool> = (0..3)
        .map(|_| {
            router_end_log
                .count_router_end(None, moment_at(1_000))
                .expect("the end is counted")
        })
        .collect();

    assert_eq!(can_start_answers, vec![true, true, false]);
}

#[test]
fn a_log_of_another_format_or_with_damaged_lines_counts_what_it_can_read() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let log_path = resolve_router_end_log_path(runtime_directory.path());
    for (log_bytes, expected_log_text) in [
        (b"2\n1000000 -\n999000 -\n".as_slice(), "1\n1000000 -\n"),
        (b"\xff\xfe".as_slice(), "1\n1000000 -\n"),
        (
            b"1\nnot-a-time -\n999000\n999000 -\n".as_slice(),
            "1\n999000 -\n1000000 -\n",
        ),
    ] {
        std::fs::write(&log_path, log_bytes).expect("the log is written");

        let can_start = RouterEndLog::lock(runtime_directory.path())
            .expect("the log opens")
            .count_router_end(None, moment_at(1_000))
            .expect("the end is counted");

        assert!(can_start);
        assert_eq!(read_log_text(runtime_directory.path()), expected_log_text);
    }
}

#[test]
fn a_second_log_opens_once_the_first_one_is_dropped() {
    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let first_log = RouterEndLog::lock(runtime_directory.path()).expect("the log opens");
    let (opened_sender, opened_receiver) = mpsc::channel();
    let waiting_directory = runtime_directory.path().to_path_buf();
    let waiting_thread = std::thread::spawn(move || {
        let _second_log = RouterEndLog::lock(&waiting_directory).expect("the log opens");
        opened_sender.send(()).expect("the test listens");
    });

    assert_eq!(
        opened_receiver.recv_timeout(LOCKED_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    drop(first_log);
    opened_receiver.recv().expect("the second log opens");
    waiting_thread.join().expect("the thread ends");
}

#[cfg(unix)]
#[test]
fn only_this_user_can_read_the_log() {
    use std::os::unix::fs::PermissionsExt;

    let runtime_directory = tempfile::tempdir().expect("a test directory");
    let _router_end_log = RouterEndLog::lock(runtime_directory.path()).expect("the log opens");

    let log_mode = std::fs::metadata(resolve_router_end_log_path(runtime_directory.path()))
        .expect("the log is there")
        .permissions()
        .mode();
    assert_eq!(log_mode & 0o777, 0o600);
}
