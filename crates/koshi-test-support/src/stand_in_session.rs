//! A process that stands in for a running session: a copy of the test binary,
//! saved under the file name of koshi, with children of its own.
//!
//! A test binary that starts one holds an ignored test whose body is
//! [`run_stand_in_session`](crate::stand_in_session::run_stand_in_session), and
//! names that test to
//! [`start_stand_in_session`](crate::stand_in_session::start_stand_in_session).

use std::path::Path;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use koshi_host::process_tree::{self, ProcessRecord};

use crate::fixtures::start_program_process;

/// The environment variable that makes [`run_stand_in_session`] start its
/// children and wait.
const STAND_IN_SESSION_VARIABLE: &str = "KOSHI_TEST_STAND_IN_SESSION";

/// The number of children a stand-in session starts.
pub const STAND_IN_CHILD_COUNT: usize = 2;

/// A child process that runs for 600 s: `/bin/sleep 600` on Linux and macOS,
/// `ping` 600 times on Windows. On Linux and macOS the spawn searches no
/// `PATH` directory, and starts no process other than the child.
pub fn spawn_long_running_child() -> Child {
    let mut child_command = if cfg!(windows) {
        let mut child_command = ProcessCommand::new("ping");
        child_command.args(["-n", "600", "127.0.0.1"]);
        child_command
    } else {
        let mut child_command = ProcessCommand::new("/bin/sleep");
        child_command.arg("600");
        child_command
    };
    child_command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the child process starts")
}

/// The body of a stand-in session process: it starts
/// [`STAND_IN_CHILD_COUNT`] children from [`spawn_long_running_child`] and
/// waits 600 s. In a process that [`start_stand_in_session`] did not start, it
/// does nothing.
pub fn run_stand_in_session() {
    if std::env::var_os(STAND_IN_SESSION_VARIABLE).is_none() {
        return;
    }
    let _children: Vec<Child> = (0..STAND_IN_CHILD_COUNT)
        .map(|_| spawn_long_running_child())
        .collect();
    std::thread::sleep(Duration::from_secs(600));
}

/// The command that runs the ignored test `stand_in_test_name`, such as
/// `session_end::tests::run_stand_in_session_process`, in a copy of this test
/// binary saved as `program_file_name` in `program_directory`, with no
/// input and its output discarded. Start it with [`start_program_process`].
pub fn build_stand_in_command(
    program_directory: &Path,
    program_file_name: &str,
    stand_in_test_name: &str,
) -> ProcessCommand {
    let program_path = program_directory.join(program_file_name);
    std::fs::copy(
        std::env::current_exe().expect("the test binary has a path"),
        &program_path,
    )
    .expect("the test binary is copied");
    let mut stand_in_command = ProcessCommand::new(&program_path);
    stand_in_command
        .args([
            "--exact",
            stand_in_test_name,
            "--ignored",
            "--test-threads=1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    stand_in_command
}

/// A stand-in session process: a copy of this test binary saved as
/// `program_file_name` in `program_directory`, running the ignored test
/// `stand_in_test_name`, whose body is [`run_stand_in_session`]. Hands back the process, its record, and
/// the records of its children once all of them run.
pub fn start_stand_in_session(
    program_directory: &Path,
    program_file_name: &str,
    stand_in_test_name: &str,
) -> (Child, ProcessRecord, Vec<ProcessRecord>) {
    let mut child = start_program_process(
        build_stand_in_command(program_directory, program_file_name, stand_in_test_name)
            .env(STAND_IN_SESSION_VARIABLE, "1"),
    );
    let wait_end = Instant::now() + Duration::from_secs(10);
    let started_records = loop {
        if let Some(child_record) = process_tree::find_process_record(child.id()) {
            let member_records = process_tree::list_member_records(
                std::slice::from_ref(&child_record),
                &process_tree::list_process_records().expect("the process list is readable"),
            );
            if member_records.len() == STAND_IN_CHILD_COUNT {
                break Some((child_record, member_records));
            }
        }
        if Instant::now() >= wait_end {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let Some((child_record, member_records)) = started_records else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the stand-in session never started its children");
    };
    assert_eq!(child_record.executable_name, program_file_name);
    (child, child_record, member_records)
}

/// End a stand-in session process and its children.
pub fn end_stand_in_session(mut child: Child, member_records: &[ProcessRecord]) {
    let _ = child.kill();
    let _ = child.wait();
    process_tree::stop_processes(member_records, Duration::ZERO);
}

/// The file name a stand-in session runs under: `koshi` or `koshi.exe` for a
/// session, and another name for a process that is not koshi.
pub fn format_stand_in_file_name(is_koshi: bool) -> &'static str {
    match (is_koshi, cfg!(windows)) {
        (true, true) => "koshi.exe",
        (true, false) => "koshi",
        (false, true) => "other.exe",
        (false, false) => "other",
    }
}
