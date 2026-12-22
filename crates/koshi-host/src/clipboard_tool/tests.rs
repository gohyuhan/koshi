//! Tests for running a clipboard program: its input, its output, its exit, and
//! its deadline.

use super::*;

use std::time::Duration;

/// Run the shell script `script_text` as the program `sh` with `tool_input`,
/// for at most `timeout`.
fn run_script(
    script_text: &str,
    tool_input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Vec<u8>, ClipboardToolError> {
    let mut script_command = Command::new("/bin/sh");
    script_command.args(["-c", script_text]);
    run_tool_by_deadline(script_command, "sh", tool_input, Instant::now() + timeout)
}

#[test]
fn a_tool_that_prints_and_exits_gives_its_output() {
    assert_eq!(
        run_script("printf abc", None, Duration::from_secs(5)),
        Ok(b"abc".to_vec())
    );
    assert_eq!(
        run_script("printf abc; exit 3", None, Duration::from_secs(5)),
        Err(ClipboardToolError::Failed {
            error_detail: "sh ended with exit status: 3".to_string()
        })
    );
}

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

#[test]
fn a_tool_that_closes_its_output_and_does_not_exit_is_killed_at_the_deadline() {
    let started_at = Instant::now();

    let tool_result = run_script(
        "printf abc; exec >&-; sleep 30",
        None,
        Duration::from_millis(300),
    );

    assert_eq!(tool_result, Err(ClipboardToolError::TimedOut));
    assert!(started_at.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_tool_that_never_reads_its_input_is_killed_at_the_deadline() {
    let started_at = Instant::now();

    let tool_result = run_script(
        "exec sleep 30",
        Some(vec![b'a'; 1024 * 1024]),
        Duration::from_millis(300),
    );

    assert_eq!(tool_result, Err(ClipboardToolError::TimedOut));
    assert!(started_at.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_tool_that_is_not_installed_is_not_found() {
    assert_eq!(
        run_clipboard_tool(
            "koshi-no-such-clipboard-tool",
            &[],
            None,
            Instant::now() + Duration::from_secs(5)
        ),
        Err(ClipboardToolError::NotFound {
            tool_name: "koshi-no-such-clipboard-tool"
        })
    );
}

#[test]
fn each_tool_error_names_what_happened() {
    assert_eq!(
        ClipboardToolError::NotFound {
            tool_name: "pbcopy"
        }
        .to_string(),
        "pbcopy is not installed"
    );
    assert_eq!(
        ClipboardToolError::TimedOut.to_string(),
        "the clipboard did not answer in time"
    );
    assert_eq!(
        ClipboardToolError::Failed {
            error_detail: "pbcopy ended with exit status: 1".to_string()
        }
        .to_string(),
        "pbcopy ended with exit status: 1"
    );
}
