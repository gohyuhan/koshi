//! Tests for the forward port lock: taking a held port, the holder line,
//! letting go, and the wait for a release by a holder that let go or ended.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

use super::*;

/// A child process that runs for 600 s unless it is ended.
fn spawn_long_running_child() -> Child {
    #[cfg(unix)]
    let mut child_command = Command::new("sleep");
    #[cfg(unix)]
    child_command.arg("600");
    #[cfg(windows)]
    let mut child_command = Command::new("ping");
    #[cfg(windows)]
    child_command.args(["-n", "600", "127.0.0.1"]);
    child_command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the child process starts")
}

/// The start time of the process `process_id`, read again until it is
/// readable or 5 s pass.
fn wait_for_process_start(process_id: u32) -> SystemTime {
    let wait_end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(process_record) = koshi_host::process_tree::find_process_record(process_id) {
            return process_record.started_at;
        }
        assert!(
            std::time::Instant::now() < wait_end,
            "process {process_id} never became readable"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The text of the lock file of `port` in `port_lock_directory`.
fn read_lock_file_text(port_lock_directory: &Path, port: u16) -> String {
    std::fs::read_to_string(resolve_forward_port_lock_path(port_lock_directory, port))
        .expect("read the lock file")
}

/// The text of the lock file `port_lock` holds, read through its own open
/// file.
fn read_held_lock_text(port_lock: &ForwardPortLock) -> String {
    let mut lock_file = &port_lock.lock_file;
    lock_file
        .seek(SeekFrom::Start(0))
        .expect("seek to the start of the lock file");
    let mut holder_text = String::new();
    lock_file
        .read_to_string(&mut holder_text)
        .expect("read the held lock file");
    holder_text
}

/// Start a thread that waits for the release of `port` in
/// `port_lock_directory`, and return the queue its outcome lands on.
fn start_release_wait(port_lock_directory: &Path, port: u16) -> mpsc::Receiver<Result<(), String>> {
    let (outcome_sender, outcome_receiver) = mpsc::channel();
    let waited_directory = port_lock_directory.to_path_buf();
    std::thread::spawn(move || {
        let _ = outcome_sender.send(
            wait_for_forward_port_release(&waited_directory, port)
                .map_err(|wait_error| wait_error.to_string()),
        );
    });
    outcome_receiver
}

#[test]
fn a_held_port_is_not_taken_again_until_its_holder_lets_go() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let held_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the lock")
        .expect("the lock is free");

    assert_eq!(
        ForwardPortLock::try_take(port_lock_directory.path(), 5173)
            .expect("try the lock again")
            .map(|_| ()),
        None
    );
    assert_eq!(
        ForwardPortLock::try_take(port_lock_directory.path(), 8000)
            .expect("take another port")
            .map(|_| ()),
        Some(()),
        "each port has its own lock"
    );
    drop(held_lock);
    assert_eq!(
        ForwardPortLock::try_take(port_lock_directory.path(), 5173)
            .expect("take the lock after the release")
            .map(|_| ()),
        Some(())
    );
}

#[test]
fn a_taken_lock_names_this_process_and_letting_go_empties_it() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let held_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the lock")
        .expect("the lock is free");

    assert_eq!(
        parse_holder_line(&read_held_lock_text(&held_lock)),
        Some((
            std::process::id(),
            wait_for_process_start(std::process::id())
        ))
    );
    drop(held_lock);
    assert_eq!(read_lock_file_text(port_lock_directory.path(), 5173), "");
}

#[test]
fn a_release_wait_returns_once_the_holder_lets_go() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let held_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the lock")
        .expect("the lock is free");
    let outcome_receiver = start_release_wait(port_lock_directory.path(), 5173);
    assert_eq!(
        outcome_receiver.recv_timeout(Duration::from_millis(500)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the wait holds while the holder holds the port"
    );

    drop(held_lock);

    assert_eq!(
        outcome_receiver.recv_timeout(Duration::from_secs(15)),
        Ok(Ok(()))
    );
}

#[test]
fn a_release_by_a_holder_that_did_not_let_go_waits_for_its_process_to_end() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let mut ended_holder = spawn_long_running_child();
    let ended_holder_start = wait_for_process_start(ended_holder.id());
    let mut lock_file =
        open_lock_file(port_lock_directory.path(), 5173).expect("open the lock file");
    lock_file.lock().expect("lock the file");
    lock_file
        .write_all(format_holder_line(ended_holder.id(), Some(ended_holder_start)).as_bytes())
        .expect("write the holder line");
    let first_outcome_receiver = start_release_wait(port_lock_directory.path(), 5173);
    let second_outcome_receiver = start_release_wait(port_lock_directory.path(), 5173);

    drop(lock_file);

    for outcome_receiver in [&first_outcome_receiver, &second_outcome_receiver] {
        assert_eq!(
            outcome_receiver.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "each wait holds while the holder's process runs"
        );
    }
    assert_eq!(
        ForwardPortLock::try_take(port_lock_directory.path(), 5173)
            .expect("read the lock file")
            .map(|_| ()),
        None,
        "the port is not taken while the holder's process runs"
    );
    ended_holder.kill().expect("kill the holder");
    for outcome_receiver in [&first_outcome_receiver, &second_outcome_receiver] {
        assert_eq!(
            outcome_receiver.recv_timeout(Duration::from_secs(15)),
            Ok(Ok(()))
        );
    }
    let _ = ended_holder.wait();
    assert_eq!(
        read_lock_file_text(port_lock_directory.path(), 5173),
        format_holder_line(ended_holder.id(), Some(ended_holder_start)),
        "the waits leave the holder line in the file"
    );
    let taken_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the lock")
        .expect("the port is free once the holder's process ended");
    assert_eq!(
        parse_holder_line(&read_held_lock_text(&taken_lock)),
        find_own_process_start().map(|own_start| (std::process::id(), own_start)),
        "the new holder writes its own line"
    );
    drop(taken_lock);
}

#[test]
fn a_holder_line_that_names_this_process_is_not_waited_on() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    std::fs::write(
        resolve_forward_port_lock_path(port_lock_directory.path(), 5173),
        format_holder_line(std::process::id(), find_own_process_start()),
    )
    .expect("write the lock file");
    let outcome_receiver = start_release_wait(port_lock_directory.path(), 5173);
    assert_eq!(
        outcome_receiver.recv_timeout(Duration::from_secs(15)),
        Ok(Ok(()))
    );
    let taken_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the lock")
        .expect("a line naming this process does not hold the port");
    drop(taken_lock);
}

#[test]
fn a_release_with_a_line_that_names_no_holder_waits_for_nothing_more() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    for holder_text in ["", "garbage", "2 5000 0", "1 5000", "1 5000 0 7"] {
        std::fs::write(
            resolve_forward_port_lock_path(port_lock_directory.path(), 5173),
            holder_text,
        )
        .expect("write the lock file");
        let outcome_receiver = start_release_wait(port_lock_directory.path(), 5173);
        assert_eq!(
            outcome_receiver.recv_timeout(Duration::from_secs(15)),
            Ok(Ok(())),
            "{holder_text:?}"
        );
    }
}

#[test]
fn holder_lines_read_back_as_written() {
    let started_at = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_700);
    assert_eq!(
        format_holder_line(5000, Some(started_at)),
        "1 5000 1700000000123456700\n"
    );
    assert_eq!(format_holder_line(5000, None), "1 5000 0\n");
    assert_eq!(
        parse_holder_line("1 5000 1700000000123456700\n"),
        Some((5000, started_at))
    );
}
