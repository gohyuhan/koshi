//! Runs a program of this machine, reads what it prints, and stops it at a
//! deadline.

use std::fmt;
use std::io::ErrorKind;
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::sync::Mutex;
use std::time::Instant;

use koshi_core::text::sanitize_reported_text;

use crate::open_file_limit::restore_open_file_limit_in_child;

#[cfg(test)]
mod tests;

/// Held while a program starts. macOS marks a new pipe close-on-exec in a second
/// step, and a program that another thread starts between the two steps inherits
/// the pipe. With the lock, no run of [`run_tool_by_deadline`] inherits the pipe
/// of another run.
#[cfg(target_os = "macos")]
static TOOL_START_LOCK: Mutex<()> = Mutex::new(());

/// Why a program gave no output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolRunError {
    /// The program did not start.
    NotStarted {
        /// The kind of the start error. [`ErrorKind::NotFound`] when there is
        /// no such program.
        error_kind: ErrorKind,
        /// What failed.
        error_detail: String,
    },
    /// The program did not finish by the deadline, and was stopped.
    TimedOut,
    /// The program printed more than the caller allows, and was stopped.
    OutputTooLarge,
    /// The program started and failed.
    Failed {
        /// What failed. It holds nothing the program printed.
        error_detail: String,
    },
}

impl fmt::Display for ToolRunError {
    /// `the program did not finish in time`, `the program printed too much`,
    /// or the detail of the failure.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolRunError::TimedOut => formatter.write_str("the program did not finish in time"),
            ToolRunError::OutputTooLarge => formatter.write_str("the program printed too much"),
            ToolRunError::NotStarted { error_detail, .. }
            | ToolRunError::Failed { error_detail } => formatter.write_str(error_detail),
        }
    }
}

/// Run `tool_command`, named `tool_name` in errors, and hand back what it
/// printed on its standard output until it exited. Its standard error is
/// discarded. `tool_input` is its whole standard input; `None` gives it an
/// empty one.
///
/// A program that has not exited at `deadline`, or that printed more than
/// `max_output_byte_count` bytes, is killed and reaped.
///
/// On Unix the output ends when the program exits, also while a process that
/// it started holds the output open: `sleep 30 & printf abc` gives `abc` when
/// the shell exits. On Windows the program gets no console window, and its
/// output ends when every process that holds it closed it.
///
/// # Errors
/// [`ToolRunError::NotStarted`] when the program cannot start,
/// [`ToolRunError::TimedOut`] at the deadline,
/// [`ToolRunError::OutputTooLarge`] past `max_output_byte_count`, and
/// [`ToolRunError::Failed`] when a thread cannot start, the input cannot be
/// written, the output cannot be read, or the program exits with a failure.
pub(crate) fn run_tool_by_deadline(
    mut tool_command: Command,
    tool_name: &str,
    tool_input: Option<Vec<u8>>,
    max_output_byte_count: u64,
    deadline: Instant,
) -> Result<Vec<u8>, ToolRunError> {
    let standard_input = match tool_input {
        Some(_) => Stdio::piped(),
        None => Stdio::null(),
    };
    restore_open_file_limit_in_child(&mut tool_command)
        .stdin(standard_input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        tool_command.creation_flags(CREATE_NO_WINDOW);
    }
    let start_result = {
        #[cfg(target_os = "macos")]
        let _start_guard = TOOL_START_LOCK.lock().expect("tool start lock");
        tool_command.spawn()
    };
    let mut tool_process = start_result.map_err(|start_error| ToolRunError::NotStarted {
        error_kind: start_error.kind(),
        error_detail: format!(
            "{tool_name} cannot start: {}",
            sanitize_reported_text(&start_error.to_string())
        ),
    })?;
    let output_bytes = match platform::exchange_with_tool(
        &mut tool_process,
        tool_name,
        tool_input.unwrap_or_default(),
        max_output_byte_count,
        deadline,
    ) {
        Ok(output_bytes) => output_bytes,
        Err(run_error) => {
            let _ = tool_process.kill();
            let _ = tool_process.wait();
            return Err(run_error);
        }
    };
    let exit_status = tool_process
        .wait()
        .map_err(|wait_error| build_failure(wait_error.to_string()))?;
    if !exit_status.success() {
        return Err(build_failure(format!(
            "{tool_name} ended with {exit_status}"
        )));
    }
    Ok(output_bytes)
}

/// The error of a program that started and failed, with `error_detail`
/// sanitized.
fn build_failure(error_detail: String) -> ToolRunError {
    ToolRunError::Failed {
        error_detail: sanitize_reported_text(&error_detail),
    }
}

/// The error of a write to the input of `tool_name` that failed.
fn build_input_failure(tool_name: &str, write_error: &std::io::Error) -> ToolRunError {
    build_failure(format!(
        "{tool_name} input cannot be written: {write_error}"
    ))
}

/// The error of a read of the output of `tool_name` that failed.
fn build_output_failure(tool_name: &str, read_error: &std::io::Error) -> ToolRunError {
    build_failure(format!("{tool_name} output cannot be read: {read_error}"))
}

#[cfg(unix)]
mod platform {
    use std::io::{ErrorKind, PipeReader, Read, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::process::Child;
    use std::time::{Duration, Instant};

    use super::{build_failure, build_input_failure, build_output_failure, ToolRunError};

    /// The longest single read of the output, in bytes.
    const OUTPUT_CHUNK_BYTE_COUNT: usize = 16 * 1024;

    /// Write `tool_input` to the program and close its input, and read its
    /// output until the program exited and nothing is left to read.
    ///
    /// One loop waits for the output, the exit and room in the input at once.
    /// A thread of its own waits for the exit.
    ///
    /// # Errors
    /// [`ToolRunError::TimedOut`] at `deadline`,
    /// [`ToolRunError::OutputTooLarge`] past `max_output_byte_count`, and
    /// [`ToolRunError::Failed`] when the exit cannot be watched, a read or a
    /// write fails, or the program exits before its whole input is written.
    /// The program can still run then.
    pub(super) fn exchange_with_tool(
        tool_process: &mut Child,
        tool_name: &str,
        tool_input: Vec<u8>,
        max_output_byte_count: u64,
        deadline: Instant,
    ) -> Result<Vec<u8>, ToolRunError> {
        let describe_watch_error = |watch_error: std::io::Error| {
            build_failure(format!("{tool_name} cannot be watched: {watch_error}"))
        };
        let exit_reader = watch_tool_exit(tool_process.id()).map_err(describe_watch_error)?;
        let mut input_writer = tool_process.stdin.take();
        if let Some(input_writer) = &input_writer {
            set_nonblocking(input_writer.as_raw_fd()).map_err(describe_watch_error)?;
        }
        let mut output_reader = tool_process.stdout.take();
        let mut unwritten_input = tool_input.as_slice();
        let mut output_bytes = Vec::new();
        let mut output_chunk = vec![0; OUTPUT_CHUNK_BYTE_COUNT];
        let mut has_exited = false;
        loop {
            if unwritten_input.is_empty() {
                input_writer = None;
            }
            let remaining_duration = deadline.saturating_duration_since(Instant::now());
            if remaining_duration.is_zero() {
                return Err(ToolRunError::TimedOut);
            }
            let wait_duration = if has_exited {
                Duration::ZERO
            } else {
                remaining_duration
            };
            let wait_result = wait_for_descriptors(
                [
                    (Some(exit_reader.as_raw_fd()), libc::POLLIN),
                    (output_reader.as_ref().map(AsRawFd::as_raw_fd), libc::POLLIN),
                    (input_writer.as_ref().map(AsRawFd::as_raw_fd), libc::POLLOUT),
                ],
                wait_duration,
            );
            let [is_exit_ready, is_output_ready, is_input_ready] = match wait_result {
                Ok(ready_descriptors) => ready_descriptors,
                Err(wait_error) if wait_error.kind() == ErrorKind::Interrupted => continue,
                Err(wait_error) => return Err(describe_watch_error(wait_error)),
            };
            if has_exited && !is_output_ready {
                break;
            }
            has_exited = is_exit_ready;
            if let Some(ready_output_reader) = output_reader.as_mut().filter(|_| is_output_ready) {
                match ready_output_reader.read(&mut output_chunk) {
                    Ok(0) => output_reader = None,
                    Ok(read_byte_count) => {
                        output_bytes.extend_from_slice(&output_chunk[..read_byte_count]);
                    }
                    Err(read_error) if read_error.kind() == ErrorKind::Interrupted => {}
                    Err(read_error) => return Err(build_output_failure(tool_name, &read_error)),
                }
                if output_bytes.len() as u64 > max_output_byte_count {
                    return Err(ToolRunError::OutputTooLarge);
                }
            }
            if let Some(ready_input_writer) = input_writer.as_mut().filter(|_| is_input_ready) {
                match ready_input_writer.write(unwritten_input) {
                    Ok(written_byte_count) => {
                        unwritten_input = &unwritten_input[written_byte_count..];
                    }
                    Err(write_error)
                        if matches!(
                            write_error.kind(),
                            ErrorKind::Interrupted | ErrorKind::WouldBlock
                        ) => {}
                    Err(write_error) => return Err(build_input_failure(tool_name, &write_error)),
                }
            }
        }
        if !unwritten_input.is_empty() {
            return Err(build_failure(format!(
                "{tool_name} ended before it read its whole input"
            )));
        }
        Ok(output_bytes)
    }

    /// A reader that holds one byte once the child `process_id` exited. The
    /// child stays unreaped.
    ///
    /// # Errors
    /// The error of a pipe or a thread that cannot be made.
    fn watch_tool_exit(process_id: u32) -> std::io::Result<PipeReader> {
        let (exit_reader, mut exit_writer) = std::io::pipe()?;
        std::thread::Builder::new().spawn(move || {
            // The wait fails only when the child is already reaped.
            let _ = wait_for_exit_without_reaping(process_id);
            // The write fails only when nobody waits for the exit any more.
            let _ = exit_writer.write_all(&[0]);
        })?;
        Ok(exit_reader)
    }

    /// Make each write to the pipe `file_descriptor` return at once.
    ///
    /// # Errors
    /// The error `fcntl` gives.
    fn set_nonblocking(file_descriptor: RawFd) -> std::io::Result<()> {
        // SAFETY: `fcntl` with `F_SETFL` takes an integer and touches no
        // memory of this process.
        let set_status = unsafe { libc::fcntl(file_descriptor, libc::F_SETFL, libc::O_NONBLOCK) };
        if set_status == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Wait until one of `watched_descriptors`, each with the `poll` events to
    /// wait for, is ready, and tell which ones are. A descriptor whose other end
    /// is closed is ready. `None` is never ready. All are `false` after
    /// `wait_duration`, rounded up to a millisecond.
    ///
    /// # Errors
    /// The error `poll` gives. [`ErrorKind::Interrupted`] after a signal.
    fn wait_for_descriptors(
        watched_descriptors: [(Option<RawFd>, libc::c_short); 3],
        wait_duration: Duration,
    ) -> std::io::Result<[bool; 3]> {
        let mut poll_entries = watched_descriptors.map(|(file_descriptor, events)| libc::pollfd {
            // `poll` skips an entry whose descriptor is negative.
            fd: file_descriptor.unwrap_or(-1),
            events,
            revents: 0,
        });
        let wait_ms =
            i32::try_from(wait_duration.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
        // SAFETY: `poll_entries` is a writable array of as many entries as the
        // call is told, and it outlives the call.
        let ready_count = unsafe {
            libc::poll(
                poll_entries.as_mut_ptr(),
                poll_entries.len() as libc::nfds_t,
                wait_ms,
            )
        };
        if ready_count == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(poll_entries.map(|poll_entry| poll_entry.revents != 0))
    }

    /// Block until the child `process_id` exits, and leave it unreaped: its
    /// id stays its own until its `Child` waits for it (`waitid` with
    /// `WEXITED | WNOWAIT`). An interrupted wait waits again.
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
}

#[cfg(windows)]
mod platform {
    use std::io::{Read, Write};
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use std::process::Child;
    use std::sync::mpsc;
    use std::time::Instant;

    use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};

    use super::{build_failure, build_input_failure, build_output_failure, ToolRunError};

    /// Write `tool_input` to the program and close its input, read its output to
    /// the end, and wait for its exit. One thread does all three in this order.
    /// The program must read its input to the end before it prints more than its
    /// output pipe holds.
    ///
    /// # Errors
    /// [`ToolRunError::TimedOut`] at `deadline`,
    /// [`ToolRunError::OutputTooLarge`] past `max_output_byte_count`, and
    /// [`ToolRunError::Failed`] when the thread cannot start, or a read or a
    /// write fails. The program can still run then.
    pub(super) fn exchange_with_tool(
        tool_process: &mut Child,
        tool_name: &str,
        tool_input: Vec<u8>,
        max_output_byte_count: u64,
        deadline: Instant,
    ) -> Result<Vec<u8>, ToolRunError> {
        let input_writer = tool_process.stdin.take();
        let output_reader = tool_process
            .stdout
            .take()
            .expect("the program was started with its standard output piped");
        let exchange_tool_name = tool_name.to_string();
        let exchange_input_and_output = move || {
            if let Some(mut input_writer) = input_writer {
                input_writer.write_all(&tool_input).map_err(|write_error| {
                    build_input_failure(&exchange_tool_name, &write_error)
                })?;
            }
            let mut output_bytes = Vec::new();
            output_reader
                .take(max_output_byte_count.saturating_add(1))
                .read_to_end(&mut output_bytes)
                .map_err(|read_error| build_output_failure(&exchange_tool_name, &read_error))?;
            if output_bytes.len() as u64 > max_output_byte_count {
                return Err(ToolRunError::OutputTooLarge);
            }
            Ok(output_bytes)
        };
        let (output_sender, output_receiver) = mpsc::channel();
        tool_process
            .as_handle()
            .try_clone_to_owned()
            .and_then(|exit_handle| {
                std::thread::Builder::new().spawn(move || {
                    let output_result = exchange_input_and_output();
                    if output_result.is_ok() {
                        // SAFETY: `exit_handle` is an open process handle that
                        // this thread owns until the call returns.
                        unsafe { WaitForSingleObject(exit_handle.as_raw_handle(), INFINITE) };
                    }
                    let _ = output_sender.send(output_result);
                })
            })
            .map_err(|watch_error| {
                build_failure(format!("{tool_name} cannot be watched: {watch_error}"))
            })?;
        output_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(Err(ToolRunError::TimedOut))
    }
}
