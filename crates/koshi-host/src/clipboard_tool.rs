//! Runs a clipboard program of this machine, such as `pbpaste` or `wl-paste`,
//! and stops it at a deadline.

use std::fmt;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

use crate::viewer_tools::find_real_viewer_tool;
use koshi_core::text::sanitize_reported_text;

/// Why a clipboard program did not do its work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardToolError {
    /// The program is not on this process's `PATH`.
    NotFound {
        /// The name of the program, such as `pbcopy`.
        tool_name: &'static str,
    },
    /// The program did not finish by the deadline, and was stopped.
    TimedOut,
    /// The program did not start, or it failed.
    Failed {
        /// What failed.
        error_detail: String,
    },
}

impl fmt::Display for ClipboardToolError {
    /// `pbcopy is not installed`, `the clipboard did not answer in time`, or
    /// the detail of the failure.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClipboardToolError::NotFound { tool_name } => {
                write!(formatter, "{tool_name} is not installed")
            }
            ClipboardToolError::TimedOut => {
                formatter.write_str("the clipboard did not answer in time")
            }
            ClipboardToolError::Failed { error_detail } => formatter.write_str(error_detail),
        }
    }
}

/// Run `tool_name`, found by [`find_real_viewer_tool`] on this process's
/// `PATH`, with `tool_arguments` and `tool_input` ([`run_tool_by_deadline`]).
/// On macOS the program runs with `LC_ALL=en_US.UTF-8`: `pbcopy` and
/// `pbpaste` then read and write UTF-8.
///
/// # Errors
/// [`ClipboardToolError::NotFound`] when the program is not found, and what
/// [`run_tool_by_deadline`] gives.
pub(crate) fn run_clipboard_tool(
    tool_name: &'static str,
    tool_arguments: &[&str],
    tool_input: Option<Vec<u8>>,
    deadline: Instant,
) -> Result<Vec<u8>, ClipboardToolError> {
    let path_entries = std::env::var_os("PATH");
    let tool_path = find_real_viewer_tool(tool_name, path_entries.as_deref())
        .ok_or(ClipboardToolError::NotFound { tool_name })?;
    let mut tool_command = Command::new(tool_path);
    tool_command.args(tool_arguments);
    if cfg!(target_os = "macos") {
        tool_command.env("LC_ALL", "en_US.UTF-8");
    }
    run_tool_by_deadline(tool_command, tool_name, tool_input, deadline)
}

/// Run `tool_command`, named `tool_name` in errors, and hand back what it
/// printed until it exited. `tool_input` is its whole standard input; `None`
/// gives it an empty one. A program with a `tool_input` prints only after it
/// read that input to the end: `cat` with 1 MiB of input runs into the
/// deadline.
///
/// The input and the output are Unix socket pairs. One thread writes the
/// input, shuts it down, then reads the output to its end. A second thread
/// waits for the exit without reaping it, then shuts both down. Each
/// shutdown ends the stream for every process that holds a copy of it:
/// `sleep 30 & printf abc` gives `abc` when the shell exits. A program that
/// has not exited at `deadline` is killed and reaped.
///
/// # Errors
/// [`ClipboardToolError::TimedOut`] at the deadline, and
/// [`ClipboardToolError::Failed`] when it or its thread cannot start, its
/// input cannot be written, its output cannot be read, or it exits with a
/// failure.
fn run_tool_by_deadline(
    mut tool_command: Command,
    tool_name: &str,
    tool_input: Option<Vec<u8>>,
    deadline: Instant,
) -> Result<Vec<u8>, ClipboardToolError> {
    let describe_start_error = |start_error: std::io::Error| ClipboardToolError::Failed {
        error_detail: format!(
            "{tool_name} cannot start: {}",
            sanitize_reported_text(&start_error.to_string())
        ),
    };
    let (mut input_writer, tool_input_end) = UnixStream::pair().map_err(describe_start_error)?;
    let (mut output_reader, tool_output_end) = UnixStream::pair().map_err(describe_start_error)?;
    let input_closer = input_writer.try_clone().map_err(describe_start_error)?;
    let output_closer = tool_output_end.try_clone().map_err(describe_start_error)?;
    let standard_input = match tool_input {
        Some(_) => Stdio::from(OwnedFd::from(tool_input_end)),
        None => Stdio::null(),
    };
    let mut tool_process = tool_command
        .stdin(standard_input)
        .stdout(Stdio::from(OwnedFd::from(tool_output_end)))
        .stderr(Stdio::null())
        .spawn()
        .map_err(describe_start_error)?;
    // Closes this process's copy of the tool's end of the input: a write to a
    // tool that closed its input fails.
    drop(tool_command);
    let tool_process_id = tool_process.id();
    let (output_sender, output_receiver) = mpsc::channel();
    let exit_tool_name = tool_name.to_string();
    let exit_error_sender = output_sender.clone();
    let wait_for_tool_exit = move || {
        if let Err(wait_error) = wait_for_exit_without_reaping(tool_process_id) {
            let _ = exit_error_sender.send(Err(format!(
                "{exit_tool_name} cannot be waited for: {wait_error}"
            )));
        }
        let _ = input_closer.shutdown(Shutdown::Write);
        let _ = output_closer.shutdown(Shutdown::Write);
    };
    let exchange_tool_name = tool_name.to_string();
    let exchange_with_tool = move || {
        if let Some(tool_input) = tool_input {
            input_writer.write_all(&tool_input).map_err(|write_error| {
                format!("{exchange_tool_name} input cannot be written: {write_error}")
            })?;
            // The shutdown fails only when the tool has exited or closed its
            // input.
            let _ = input_writer.shutdown(Shutdown::Write);
        }
        let mut output_bytes = Vec::new();
        output_reader
            .read_to_end(&mut output_bytes)
            .map_err(|read_error| {
                format!("{exchange_tool_name} output cannot be read: {read_error}")
            })?;
        Ok::<Vec<u8>, String>(output_bytes)
    };
    let watch_result = std::thread::Builder::new()
        .spawn(wait_for_tool_exit)
        .and_then(|_| {
            std::thread::Builder::new().spawn(move || {
                let _ = output_sender.send(exchange_with_tool());
            })
        });
    if let Err(watch_error) = watch_result {
        let _ = tool_process.kill();
        let _ = tool_process.wait();
        return Err(ClipboardToolError::Failed {
            error_detail: format!(
                "{tool_name} cannot be watched: {}",
                sanitize_reported_text(&watch_error.to_string())
            ),
        });
    }
    let remaining_duration = deadline.saturating_duration_since(Instant::now());
    let output_bytes = match output_receiver.recv_timeout(remaining_duration) {
        Ok(Ok(output_bytes)) => output_bytes,
        Ok(Err(error_detail)) => {
            let _ = tool_process.kill();
            let _ = tool_process.wait();
            return Err(ClipboardToolError::Failed {
                error_detail: sanitize_reported_text(&error_detail),
            });
        }
        Err(_) => {
            let _ = tool_process.kill();
            let _ = tool_process.wait();
            return Err(ClipboardToolError::TimedOut);
        }
    };
    let exit_status = tool_process
        .wait()
        .map_err(|wait_error| ClipboardToolError::Failed {
            error_detail: sanitize_reported_text(&wait_error.to_string()),
        })?;
    if !exit_status.success() {
        return Err(ClipboardToolError::Failed {
            error_detail: format!("{tool_name} ended with {exit_status}"),
        });
    }
    Ok(output_bytes)
}

/// Block until the child `process_id` exits, and leave it unreaped, so
/// its id stays its own until its `Child` waits for it
/// (`waitid` with `WEXITED | WNOWAIT`). An interrupted wait waits again.
///
/// # Errors
/// The error `waitid` gives for anything but `EINTR`.
fn wait_for_exit_without_reaping(process_id: u32) -> std::io::Result<()> {
    // SAFETY: `siginfo_t` is a plain C struct, and all zero bytes is a
    // valid value of it.
    let mut exit_info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `exit_info` is a writable `siginfo_t` that outlives the
        // call, and `WNOWAIT` leaves the child for its `Child` to reap.
        let wait_status = unsafe {
            libc::waitid(
                libc::P_PID,
                process_id as libc::id_t,
                &mut exit_info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if wait_status == 0 {
            return Ok(());
        }
        let wait_error = std::io::Error::last_os_error();
        if wait_error.kind() != std::io::ErrorKind::Interrupted {
            return Err(wait_error);
        }
    }
}

#[cfg(test)]
mod tests;
