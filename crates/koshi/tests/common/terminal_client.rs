//! A `koshi attach` client on a pseudo terminal, the way a user runs it in a
//! terminal window, and the router that such a client starts.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use koshi_core::ids::SessionId;
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::router::resolve_router_endpoint_path;

use super::{
    build_koshi_command_under_home, terminate_process, RunningClient, POLL_INTERVAL_DURATION,
    WAIT_DURATION,
};

/// The router serving `runtime_directory`, which the attaching client started
/// on finding none running. Dropping it ends the process the router endpoint
/// file names, and does nothing when that file cannot be read.
pub struct RouterStartedByClient {
    pub runtime_directory: PathBuf,
}

impl Drop for RouterStartedByClient {
    fn drop(&mut self) {
        let Ok(router_endpoint) =
            EndpointFile::load_from_path(&resolve_router_endpoint_path(&self.runtime_directory))
        else {
            return;
        };
        terminate_process(router_endpoint.process_id);
    }
}

/// The bytes `koshi attach` writes to its terminal when it enters its modes.
pub const APPLICATION_MODE_SETUP_BYTES: &[u8] =
    b"\x1b[?1049h\x1b[?7l\x1b[>31u\x1b[?1003h\x1b[?1006h\x1b[?2004h\x1b[?1004h";

/// A `koshi attach` client whose three standard streams are the follower side
/// of a pseudo terminal, and the bytes a thread has read from the leader side
/// so far.
pub struct TerminalAttachingClient {
    pub running_client: RunningClient,
    pub terminal_output_bytes: Arc<Mutex<Vec<u8>>>,
    /// One follower descriptor this test holds open. Every byte the client
    /// wrote stays readable on the leader side after the client exits.
    _follower_terminal: OwnedFd,
}

impl TerminalAttachingClient {
    /// Wait until the bytes read from the terminal satisfy
    /// `is_terminal_output_done`, for [`WAIT_DURATION`] at most.
    ///
    /// # Panics
    /// When [`WAIT_DURATION`] passes first. The message names `expectation`
    /// and the last 200 bytes read.
    pub fn wait_for_terminal_output(
        &self,
        expectation: &str,
        is_terminal_output_done: impl Fn(&[u8]) -> bool,
    ) {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            {
                let terminal_output_bytes = self
                    .terminal_output_bytes
                    .lock()
                    .expect("the terminal output lock");
                if is_terminal_output_done(&terminal_output_bytes) {
                    return;
                }
                let tail_start = terminal_output_bytes.len().saturating_sub(200);
                assert!(
                    Instant::now() < wait_deadline,
                    "the terminal output never {expectation}; it ends with {:?}",
                    String::from_utf8_lossy(&terminal_output_bytes[tail_start..])
                );
            }
            std::thread::sleep(POLL_INTERVAL_DURATION);
        }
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

/// Start the `koshi` binary as a client attaching to `session_id` on a pseudo
/// terminal of 24 rows and 80 columns, the way a user types `koshi attach <id>`
/// in a terminal window. The client runs in a process group of its own, and
/// this test process is in another group of the same session.
///
/// The client's environment has no `SSH_CONNECTION` and no `SSH_TTY`, and then
/// each of `environment_variables`.
pub fn start_terminal_attaching_client(
    home_directory: &Path,
    session_id: SessionId,
    environment_variables: &[(&str, &OsStr)],
) -> TerminalAttachingClient {
    let mut leader_descriptor: libc::c_int = -1;
    let mut follower_descriptor: libc::c_int = -1;
    let mut terminal_window_size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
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
        .arg("attach")
        .arg(session_id.to_string())
        .stdin(Stdio::from(clone_follower()))
        .stdout(Stdio::from(clone_follower()))
        .stderr(Stdio::from(clone_follower()))
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY")
        .envs(environment_variables.iter().copied())
        .process_group(0)
        .spawn()
        .expect("the koshi binary starts");
    let terminal_output_bytes = Arc::new(Mutex::new(Vec::new()));
    let reader_output_bytes = Arc::clone(&terminal_output_bytes);
    std::thread::spawn(move || {
        let mut leader_reader = File::from(leader_terminal);
        let mut read_bytes = [0_u8; 4096];
        while let Ok(read_byte_count) = leader_reader.read(&mut read_bytes) {
            if read_byte_count == 0 {
                return;
            }
            reader_output_bytes
                .lock()
                .expect("the terminal output lock")
                .extend_from_slice(&read_bytes[..read_byte_count]);
        }
    });
    TerminalAttachingClient {
        running_client: RunningClient { child_process },
        terminal_output_bytes,
        _follower_terminal: follower_terminal,
    }
}
