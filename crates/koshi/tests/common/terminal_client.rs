//! A `koshi` command on a pseudo terminal, the way a user runs it in a
//! terminal window.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Instant;

use koshi_core::process::PtySize;

use super::{
    build_koshi_command_under_home, RunningClient, TerminalOutput, POLL_INTERVAL_DURATION,
    WAIT_DURATION,
};

/// The size of the pseudo terminal.
pub const TERMINAL_SIZE: PtySize = PtySize {
    column_count: 80,
    row_count: 24,
};

/// The bytes `koshi join` writes to its terminal when it enters its modes.
pub const APPLICATION_MODE_SETUP_BYTES: &[u8] =
    b"\x1b[?1049h\x1b[?7l\x1b[>31u\x1b[?1003h\x1b[?1006h\x1b[?2004h\x1b[?1004h";

/// A `koshi` command whose three standard streams are the follower side of a
/// pseudo terminal, and what a thread has read from the leader side so far.
pub struct TerminalKoshiCommand {
    pub running_client: RunningClient,
    pub terminal_output: Arc<TerminalOutput>,
    /// The leader side: bytes written here are what the user types.
    leader_terminal: File,
    /// One follower descriptor this test holds open. Every byte the client
    /// wrote stays readable on the leader side after the client exits.
    _follower_terminal: OwnedFd,
}

impl TerminalKoshiCommand {
    /// Type `typed_text` in the terminal.
    ///
    /// # Panics
    /// When the terminal takes no bytes.
    pub fn type_text(&mut self, typed_text: &str) {
        self.leader_terminal
            .write_all(typed_text.as_bytes())
            .expect("the terminal takes the typed text");
    }

    /// Give the terminal `terminal_size` and tell the command, as a terminal
    /// window that changes its size does.
    ///
    /// # Panics
    /// When the terminal refuses the size or the command is gone.
    pub fn resize(&self, terminal_size: PtySize) {
        let terminal_window_size = libc::winsize {
            ws_row: terminal_size.row_count,
            ws_col: terminal_size.column_count,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `TIOCSWINSZ` reads one `winsize`, which outlives the call.
        let resize_answer = unsafe {
            libc::ioctl(
                self.leader_terminal.as_raw_fd(),
                libc::TIOCSWINSZ,
                &raw const terminal_window_size,
            )
        };
        assert_eq!(resize_answer, 0, "the terminal refused the size");
        let client_process_id = libc::pid_t::try_from(self.running_client.child_process.id())
            .expect("the id fits pid_t");
        // SAFETY: `kill` takes a process id and a signal number, and reads no
        // memory of this process.
        assert_eq!(unsafe { libc::kill(client_process_id, libc::SIGWINCH) }, 0);
    }

    /// Everything the command wrote to its terminal so far, as text.
    pub fn read_terminal_text(&self) -> String {
        decode_terminal_text(&self.terminal_output.read_output_bytes())
    }

    /// Wait until [`read_terminal_text`](Self::read_terminal_text) holds
    /// `expected_text`, as [`TerminalOutput::wait_for_output_bytes`] waits.
    pub fn wait_for_terminal_text(&self, expected_text: &str) {
        self.terminal_output
            .wait_for_output_bytes(&format!("showed {expected_text:?}"), |output_bytes| {
                decode_terminal_text(output_bytes).contains(expected_text)
            });
    }

    /// Wait for the client to exit, for [`WAIT_DURATION`] at most.
    ///
    /// # Panics
    /// When [`WAIT_DURATION`] passes first.
    pub fn wait_for_exit(&mut self) -> ExitStatus {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            if let Some(exit_status) = self
                .running_client
                .child_process
                .try_wait()
                .expect("the client's state can be read")
            {
                return exit_status;
            }
            assert!(Instant::now() < wait_deadline, "the client kept running");
            std::thread::sleep(POLL_INTERVAL_DURATION);
        }
    }
}

/// `output_bytes` as text.
fn decode_terminal_text(output_bytes: &[u8]) -> String {
    String::from_utf8_lossy(output_bytes).into_owned()
}

/// Start `koshi <arguments>` on a pseudo terminal of [`TERMINAL_SIZE`], the way a
/// user types it in a terminal window. The client runs in a process group of its
/// own, and this test process is in another group of the same session.
///
/// The client's environment has no `SSH_CONNECTION` and no `SSH_TTY`, and then
/// each of `environment_variables`.
pub fn start_terminal_koshi_command(
    home_directory: &Path,
    arguments: &[&str],
    environment_variables: &[(&str, &OsStr)],
) -> TerminalKoshiCommand {
    start_sized_terminal_koshi_command(
        home_directory,
        arguments,
        environment_variables,
        TERMINAL_SIZE,
    )
}

/// [`start_terminal_koshi_command`] on a pseudo terminal of `terminal_size`.
pub fn start_sized_terminal_koshi_command(
    home_directory: &Path,
    arguments: &[&str],
    environment_variables: &[(&str, &OsStr)],
    terminal_size: PtySize,
) -> TerminalKoshiCommand {
    let mut leader_descriptor: libc::c_int = -1;
    let mut follower_descriptor: libc::c_int = -1;
    let mut terminal_window_size = libc::winsize {
        ws_row: terminal_size.row_count,
        ws_col: terminal_size.column_count,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `openpty` writes the two descriptors it opens into the two
    // integers. A null name and a null `termios` are allowed, and the window
    // size outlives the call.
    let open_result = unsafe {
        libc::openpty(
            &mut leader_descriptor,
            &mut follower_descriptor,
            std::ptr::null_mut(),
            std::ptr::null_mut::<libc::termios>(),
            &raw mut terminal_window_size,
        )
    };
    assert_eq!(
        open_result,
        0,
        "openpty failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `openpty` opened both descriptors for this process, and each one
    // is owned here once.
    let (leader_terminal, follower_terminal) = unsafe {
        (
            OwnedFd::from_raw_fd(leader_descriptor),
            OwnedFd::from_raw_fd(follower_descriptor),
        )
    };
    let clone_follower = || {
        follower_terminal
            .try_clone()
            .expect("the follower descriptor is duplicated")
    };
    let child_process = build_koshi_command_under_home(home_directory)
        .args(arguments)
        .stdin(Stdio::from(clone_follower()))
        .stdout(Stdio::from(clone_follower()))
        .stderr(Stdio::from(clone_follower()))
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY")
        .envs(environment_variables.iter().copied())
        .process_group(0)
        .spawn()
        .expect("the koshi binary starts");
    let terminal_output = Arc::new(TerminalOutput::default());
    let reader_output = Arc::clone(&terminal_output);
    let leader_terminal = File::from(leader_terminal);
    let mut leader_reader = leader_terminal
        .try_clone()
        .expect("the leader descriptor is duplicated");
    std::thread::spawn(move || {
        let mut read_bytes = [0_u8; 4096];
        while let Ok(read_byte_count) = leader_reader.read(&mut read_bytes) {
            if read_byte_count == 0 {
                return;
            }
            reader_output.append_output_bytes(&read_bytes[..read_byte_count]);
        }
    });
    TerminalKoshiCommand {
        running_client: RunningClient { child_process },
        terminal_output,
        leader_terminal,
        _follower_terminal: follower_terminal,
    }
}
