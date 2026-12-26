//! Tests for running a program: its input, its output, the limit of its
//! output, its exit, and its deadline.

use super::*;

use std::time::Duration;

/// Run the shell script `script_text` as the program `sh` with `tool_input`,
/// for at most `timeout`.
#[cfg(unix)]
fn run_script(
    script_text: &str,
    tool_input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Vec<u8>, ToolRunError> {
    let mut script_command = Command::new("/bin/sh");
    script_command.args(["-c", script_text]);
    run_tool_by_deadline(
        script_command,
        "sh",
        tool_input,
        u64::MAX,
        Instant::now() + timeout,
    )
}

#[cfg(unix)]
#[test]
fn a_tool_that_prints_and_exits_gives_its_output() {
    assert_eq!(
        run_script("printf abc", None, Duration::from_secs(5)),
        Ok(b"abc".to_vec())
    );
    assert_eq!(
        run_script("printf abc; exit 3", None, Duration::from_secs(5)),
        Err(ToolRunError::Failed {
            error_detail: "sh ended with exit status: 3".to_string()
        })
    );
}

#[cfg(unix)]
#[test]
fn a_tool_reads_its_whole_input_then_the_end_of_input() {
    // Longer than a pipe holds: the program and the writer run side by side.
    let tool_input = vec![b'a'; 1024 * 1024];
    let count_script = r#"printf %d "$(wc -c)""#;

    assert_eq!(
        run_script(count_script, Some(tool_input), Duration::from_secs(30)),
        Ok(b"1048576".to_vec())
    );
    assert_eq!(
        run_script(count_script, None, Duration::from_secs(5)),
        Ok(b"0".to_vec())
    );
}

#[cfg(unix)]
#[test]
fn a_tool_that_exits_gives_its_output_while_another_program_holds_the_output_open() {
    assert_eq!(
        run_script("sleep 30 & printf abc", None, Duration::from_secs(20)),
        Ok(b"abc".to_vec())
    );
}

#[cfg(unix)]
#[test]
fn a_tool_that_closes_its_input_and_runs_on_fails_before_the_deadline() {
    let tool_result = run_script(
        "exec <&-; sleep 30",
        Some(vec![b'a'; 1024 * 1024]),
        Duration::from_secs(20),
    );

    assert_eq!(
        tool_result,
        Err(ToolRunError::Failed {
            error_detail: format!(
                "sh input cannot be written: {}",
                std::io::Error::from_raw_os_error(libc::EPIPE)
            ),
        })
    );
}

#[cfg(unix)]
#[test]
fn a_tool_that_closes_its_output_and_does_not_exit_is_killed_at_the_deadline() {
    let started_at = Instant::now();

    let tool_result = run_script(
        "printf abc; exec >&-; sleep 30",
        None,
        Duration::from_millis(300),
    );

    assert_eq!(tool_result, Err(ToolRunError::TimedOut));
    assert!(started_at.elapsed() < Duration::from_secs(10));
}

#[cfg(unix)]
#[test]
fn a_tool_that_never_reads_its_input_is_killed_at_the_deadline() {
    let started_at = Instant::now();

    let tool_result = run_script(
        "exec sleep 30",
        Some(vec![b'a'; 1024 * 1024]),
        Duration::from_millis(300),
    );

    assert_eq!(tool_result, Err(ToolRunError::TimedOut));
    assert!(started_at.elapsed() < Duration::from_secs(10));
}

/// Run `command_text` with `cmd /C` as the program `cmd` with `tool_input`,
/// for at most `max_output_byte_count` bytes and `timeout`.
#[cfg(windows)]
fn run_command_text(
    command_text: &str,
    tool_input: Option<Vec<u8>>,
    max_output_byte_count: u64,
    timeout: Duration,
) -> Result<Vec<u8>, ToolRunError> {
    let mut shell_command = Command::new("cmd");
    shell_command.args(["/C", command_text]);
    run_tool_by_deadline(
        shell_command,
        "cmd",
        tool_input,
        max_output_byte_count,
        Instant::now() + timeout,
    )
}

#[cfg(windows)]
#[test]
fn a_windows_tool_gives_its_output_its_failure_and_reads_its_input() {
    assert_eq!(
        run_command_text("echo abc", None, 5, Duration::from_secs(20)),
        Ok(b"abc\r\n".to_vec())
    );
    assert_eq!(
        run_command_text("echo abc& exit 3", None, 100, Duration::from_secs(20)),
        Err(ToolRunError::Failed {
            error_detail: "cmd ended with exit code: 3".to_string()
        })
    );
    assert_eq!(
        run_command_text(
            "findstr b",
            Some(b"abc\r\nxyz\r\n".to_vec()),
            100,
            Duration::from_secs(20)
        ),
        Ok(b"abc\r\n".to_vec())
    );
}

#[cfg(windows)]
#[test]
fn a_windows_tool_past_its_output_limit_or_its_deadline_is_killed() {
    assert_eq!(
        run_command_text("echo abc", None, 4, Duration::from_secs(20)),
        Err(ToolRunError::OutputTooLarge)
    );
    let mut wait_command = Command::new("ping");
    wait_command.args(["-n", "30", "127.0.0.1"]);
    let started_at = Instant::now();

    let tool_result = run_tool_by_deadline(
        wait_command,
        "ping",
        None,
        u64::MAX,
        Instant::now() + Duration::from_millis(300),
    );

    assert_eq!(tool_result, Err(ToolRunError::TimedOut));
    assert!(started_at.elapsed() < Duration::from_secs(10));
}

#[cfg(unix)]
#[test]
fn a_tool_that_prints_while_it_reads_its_input_gives_its_whole_output() {
    let tool_input = vec![b'a'; 1024 * 1024];

    assert_eq!(
        run_script(
            "exec cat",
            Some(tool_input.clone()),
            Duration::from_secs(30)
        ),
        Ok(tool_input)
    );
}

#[cfg(unix)]
#[test]
fn a_tool_that_exited_before_the_first_read_gives_its_whole_output() {
    use std::io::{Seek, Write};

    let mut tool_process = Command::new("true").spawn().expect("true starts");
    tool_process.wait().expect("true exits");
    // A file stands in for the output that a pipe still holds. It takes more
    // than two reads.
    let mut output_file = tempfile::tempfile().expect("a test file");
    output_file
        .write_all(&[0; 40000])
        .expect("the output is written");
    output_file
        .rewind()
        .expect("the file is read from its start");
    tool_process.stdout = Some(std::os::fd::OwnedFd::from(output_file).into());

    assert_eq!(
        platform::exchange_with_tool(
            &mut tool_process,
            "true",
            Vec::new(),
            40000,
            Instant::now() + Duration::from_secs(20),
        ),
        Ok(vec![0; 40000])
    );
}

#[cfg(unix)]
#[test]
fn a_tool_that_ends_before_it_read_its_input_fails() {
    // `sleep` gets a copy of the input of the shell. It holds that input open
    // and reads nothing.
    assert_eq!(
        run_script(
            "exec 3<&0; sleep 30 <&3 & exit 0",
            Some(vec![b'a'; 1024 * 1024]),
            Duration::from_secs(20)
        ),
        Err(ToolRunError::Failed {
            error_detail: "sh ended before it read its whole input".to_string()
        })
    );
}

#[cfg(unix)]
#[test]
fn a_tool_that_is_stopped_is_killed_and_reaped() {
    let test_directory = tempfile::tempdir().expect("a test directory");
    let process_id_path = test_directory.path().join("process-id");
    for (program_text, max_output_byte_count, timeout, run_error) in [
        (
            "sleep 30",
            u64::MAX,
            Duration::from_secs(2),
            ToolRunError::TimedOut,
        ),
        (
            "yes",
            1024,
            Duration::from_secs(20),
            ToolRunError::OutputTooLarge,
        ),
    ] {
        let mut script_command = Command::new("/bin/sh");
        script_command
            .args(["-c", &format!("echo $$ > \"$0\"; exec {program_text}")])
            .arg(&process_id_path);

        assert_eq!(
            run_tool_by_deadline(
                script_command,
                "sh",
                None,
                max_output_byte_count,
                Instant::now() + timeout,
            ),
            Err(run_error)
        );

        let process_id: libc::pid_t = std::fs::read_to_string(&process_id_path)
            .expect("the script wrote its process id")
            .trim()
            .parse()
            .expect("a process id is a number");
        // SAFETY: signal 0 sends nothing and only looks the process up.
        let lookup_status = unsafe { libc::kill(process_id, 0) };
        assert_eq!(lookup_status, -1, "{program_text}");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH),
            "{program_text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_tool_prints_at_most_the_allowed_byte_count() {
    let run_limited_script = |script_text: &str, max_output_byte_count: u64| {
        let mut script_command = Command::new("/bin/sh");
        script_command.args(["-c", script_text]);
        run_tool_by_deadline(
            script_command,
            "sh",
            None,
            max_output_byte_count,
            Instant::now() + Duration::from_secs(20),
        )
    };
    let started_at = Instant::now();

    assert_eq!(run_limited_script("printf abc", 3), Ok(b"abc".to_vec()));
    assert_eq!(
        run_limited_script("printf abcd", 3),
        Err(ToolRunError::OutputTooLarge)
    );
    // The program that prints without end is killed at the limit, before its
    // deadline.
    assert_eq!(
        run_limited_script("exec yes", 1024 * 1024),
        Err(ToolRunError::OutputTooLarge)
    );
    assert!(started_at.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_program_that_does_not_exist_is_not_started() {
    let run_result = run_tool_by_deadline(
        Command::new("koshi-no-such-program"),
        "koshi-no-such-program",
        None,
        u64::MAX,
        Instant::now() + Duration::from_secs(5),
    );

    let Err(ToolRunError::NotStarted {
        error_kind,
        error_detail,
    }) = run_result
    else {
        panic!("got {run_result:?}");
    };
    assert_eq!(error_kind, ErrorKind::NotFound);
    assert!(
        error_detail.starts_with("koshi-no-such-program cannot start: "),
        "got {error_detail}"
    );
}

#[test]
fn each_run_error_names_what_happened() {
    assert_eq!(
        ToolRunError::TimedOut.to_string(),
        "the program did not finish in time"
    );
    assert_eq!(
        ToolRunError::OutputTooLarge.to_string(),
        "the program printed too much"
    );
    assert_eq!(
        ToolRunError::NotStarted {
            error_kind: ErrorKind::NotFound,
            error_detail: "sh cannot start: gone".to_string()
        }
        .to_string(),
        "sh cannot start: gone"
    );
    assert_eq!(
        ToolRunError::Failed {
            error_detail: "sh ended with exit status: 1".to_string()
        }
        .to_string(),
        "sh ended with exit status: 1"
    );
}
