//! What the tests in this directory share: ending a process the test did not
//! spawn, taking a copy of the `koshi` binary under test, building the command
//! that runs that binary under a test home, starting it as a router or as a
//! [`SessionProcess`], speaking to the router it serves, and the shell command
//! a test pane runs.
//! [`in_process_session`] runs one session server on a thread of the test
//! process. [`session_connection`] speaks to a session server either way.
//! [`session_folder_desk`] starts a desk router and opens session folders on it.
//! [`saved_desk`] saves a running session's server as `desk`, and reads the
//! screen of a client that joins it.
//! [`link_relay`] delays, holds or drops the bytes between a viewer and the
//! router's remote port.
//! [`tailscale_stand_in`] gives koshi a `tailscale` that prints the status a test
//! wrote.
//! `terminal_client` runs a `koshi` command on a pseudo terminal.
//! [`RouterStartedByClient`] ends a router that such a command started.
//! [`RunningClient`] holds a `koshi` client the test started, and the waits
//! below read what it did. [`spawn_stand_in_remote_server`] answers each remote
//! connection with the frames a test gives it, and
//! [`spawn_scripted_remote_server`] answers each connection with frames of its
//! own.
//! [`write_saved_server_store`] writes the saved-server store under a test
//! home, and [`list_saved_server_records`] reads it.
//! [`run_koshi_under_home`] runs one `koshi` command to its end and returns
//! what it printed and its exit code.
//!
//! Every test binary declaring `mod common;` compiles all of it. No single
//! binary uses every helper, and an unused helper is allowed here.
#![allow(dead_code)]

pub mod in_process_session;
pub mod link_relay;
pub mod saved_desk;
pub mod session_connection;
pub mod session_folder_desk;
pub mod tailscale_stand_in;
#[cfg(unix)]
pub mod terminal_client;
#[cfg(windows)]
#[path = "terminal_client_windows.rs"]
pub mod terminal_client;

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use koshi_core::ids::SessionId;
use koshi_core::process::{PtySize, ShellKind, SpawnSpec};
use koshi_host::process_tree::{self, ProcessRecord};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload, ProcessImageId};
use koshi_ipc::remote_servers::{
    resolve_server_store_path, SavedServer, ServerAddresses, ServerStore,
};
use koshi_ipc::remote_tokens::{hash_connection_token, TokenScope};
use koshi_ipc::remote_wire::{
    open_remote_connection, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::router::{
    resolve_router_endpoint_path, RemotePort, RouterRequest, RouterRequestKind, RouterResponse,
    RouterResult, SessionAddress, SessionSelector, MIN_ROUTER_PROTOCOL_VERSION,
};
use koshi_ipc::tls;
use koshi_ipc::transport::{build_frame_halves, Connection};
use koshi_link::router_ends::RouterEndLog;
use koshi_link::session_end::list_pane_holder_records;
use koshi_terminal::engine::TerminalEngine;
use koshi_test_support::fixtures::start_program_process;
use koshi_test_support::tcp_port::find_unassigned_loopback_address;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};
use tempfile::TempDir;

/// How long a poll waits for something a started process or a session server
/// has to do before the test calls it a failure: 20 seconds.
pub const WAIT_DURATION: Duration = Duration::from_secs(20);

/// How long a poll pauses between attempts: 100 milliseconds.
pub const POLL_INTERVAL_DURATION: Duration = Duration::from_millis(100);

/// The display name a test starts a session server under, standing in for the
/// one the router generates.
pub const SESSION_SERVER_NAME: &str = "workspace";

/// The least a runtime file's access time leads the test's clock by: 29 days.
/// The router and each session server set the access times of the files they
/// keep 30 days after their own clock, and a test reads its clock less than a
/// day after the server started.
pub const EARLIEST_ACCESS_TIME_LEAD_DURATION: Duration = Duration::from_secs(29 * 24 * 60 * 60);

/// End the process with id `process_id`, whatever it is doing.
#[cfg(unix)]
pub fn terminate_process(process_id: u32) {
    let _ = Command::new("kill")
        .arg("-KILL")
        .arg(process_id.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// End the process with id `process_id`, whatever it is doing, and return
/// once it is gone or [`WAIT_DURATION`] has passed. Nothing happens when no
/// process has that id.
#[cfg(windows)]
pub fn terminate_process(process_id: u32) {
    let Some(process_record) = process_tree::find_process_record(process_id) else {
        return;
    };
    let process_records = std::slice::from_ref(&process_record);
    process_tree::stop_processes(process_records, Duration::ZERO);
    let _ = process_tree::wait_for_processes_to_end(process_records, WAIT_DURATION);
}

/// End every process in `root_records` and every process under them, and return
/// once each of them is gone or [`WAIT_DURATION`] has passed.
fn end_process_trees(root_records: Vec<ProcessRecord>) {
    if root_records.is_empty() {
        return;
    }
    let mut tree_records = process_tree::list_member_records(
        &root_records,
        &process_tree::list_process_records().unwrap_or_default(),
    );
    tree_records.extend(root_records);
    process_tree::stop_processes(&tree_records, Duration::ZERO);
    let _ = process_tree::wait_for_processes_to_end(&tree_records, WAIT_DURATION);
}

/// End the process with id `process_id` and every process under it, as
/// [`end_process_trees`] does. Nothing happens when no process has that id.
fn end_process_tree(process_id: u32) {
    end_process_trees(Vec::from_iter(process_tree::find_process_record(
        process_id,
    )));
}

/// End every process holding a pane of the session `session_id`, which serves
/// `runtime_directory`, and every process under them, as [`end_process_trees`]
/// does. The pane holders are the ones [`list_pane_holder_records`] finds: the
/// PTY supervisors on Windows, and none on Linux and macOS, where a session
/// server holds its own panes.
fn end_session_pane_holders(runtime_directory: &Path, session_id: SessionId) {
    end_process_trees(list_pane_holder_records(runtime_directory, session_id));
}

/// A process the test did not start itself, held by its process id. Dropping it
/// ends that process.
pub struct RunningProcess {
    pub process_id: u32,
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        terminate_process(self.process_id);
    }
}

/// The session servers a test made a router start in `runtime_directory`, one
/// per session address. Dropping it ends each session server with the programs
/// of its panes, then the processes holding that session's panes
/// ([`end_session_pane_holders`]).
pub struct RunningSessions {
    pub runtime_directory: PathBuf,
    pub session_addresses: Vec<SessionAddress>,
}

impl Drop for RunningSessions {
    fn drop(&mut self) {
        for session_address in &self.session_addresses {
            end_process_tree(session_address.process_id);
            end_session_pane_holders(&self.runtime_directory, session_address.session_id);
        }
    }
}

/// A session server the test started as its own `koshi serve-session`
/// process, serving `session_id` in `runtime_directory`. Dropping it ends that
/// process with the programs of its panes, then the processes holding the
/// session's panes ([`end_session_pane_holders`]).
pub struct SessionProcess {
    pub child_process: Child,
    pub runtime_directory: PathBuf,
    pub session_id: SessionId,
}

impl SessionProcess {
    /// End the process outright — `SIGKILL` on Unix, `TerminateProcess` on
    /// Windows — and collect it. The session server writes no frame of any
    /// kind after this.
    pub fn terminate_session_server(&mut self) {
        self.child_process
            .kill()
            .expect("the session server can be ended");
        self.child_process
            .wait()
            .expect("the ended session server is collected");
    }

    /// True once the process the test started has ended.
    pub fn has_session_server_exited(&mut self) -> bool {
        self.child_process
            .try_wait()
            .expect("the session server's state can be read")
            .is_some()
    }

    /// `it is still running` while the process runs. Once it has ended: `it
    /// exited <status>: <what it wrote to its error stream>`, for a failure
    /// message. An error stream that is not a pipe reads as empty.
    pub fn format_process_status(&mut self) -> String {
        let Some(exit_status) = self
            .child_process
            .try_wait()
            .expect("the session server's state can be read")
        else {
            return "it is still running".to_string();
        };
        let mut server_error_text = String::new();
        if let Some(stderr_pipe) = self.child_process.stderr.as_mut() {
            let _ = stderr_pipe.read_to_string(&mut server_error_text);
        }
        format!("it exited {exit_status}: {}", server_error_text.trim())
    }

    /// Read the endpoint file `session_id`'s server writes in
    /// `runtime_directory` every [`POLL_INTERVAL_DURATION`], and hand back the
    /// first one that reads.
    ///
    /// # Panics
    /// When none reads within [`WAIT_DURATION`]. The message carries
    /// [`SessionProcess::format_process_status`].
    pub fn wait_for_session_endpoint(
        &mut self,
        runtime_directory: &Path,
        session_id: SessionId,
    ) -> EndpointFile {
        let endpoint_file_path =
            EndpointFile::resolve_endpoint_file_path(runtime_directory, session_id);
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            if let Ok(endpoint_file) = EndpointFile::load_from_path(&endpoint_file_path) {
                return endpoint_file;
            }
            assert!(
                Instant::now() < wait_deadline,
                "no session server advertised {session_id}; {}",
                self.format_process_status()
            );
            std::thread::sleep(POLL_INTERVAL_DURATION);
        }
    }

    /// Poll [`SessionProcess::has_session_server_exited`] every
    /// [`POLL_INTERVAL_DURATION`], and hand back whether the process ended
    /// within [`WAIT_DURATION`].
    pub fn wait_for_session_server_exit(&mut self) -> bool {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            if self.has_session_server_exited() {
                return true;
            }
            if Instant::now() >= wait_deadline {
                return false;
            }
            std::thread::sleep(POLL_INTERVAL_DURATION);
        }
    }
}

impl Drop for SessionProcess {
    fn drop(&mut self) {
        if !self.has_session_server_exited() {
            end_process_tree(self.child_process.id());
        }
        let _ = self.child_process.wait();
        end_session_pane_holders(&self.runtime_directory, self.session_id);
    }
}

/// How many of the last lines a router wrote on its error stream a
/// [`RunningRouter`] keeps: 20.
const ROUTER_ERROR_TAIL_LINE_COUNT: usize = 20;

/// A router the test started. Dropping it ends that router.
///
/// A thread reads the router's error stream until it ends, and keeps the last
/// [`ROUTER_ERROR_TAIL_LINE_COUNT`] lines, as [`start_error_stream_reader`]
/// states.
pub struct RunningRouter {
    child_process: Child,
    /// The last lines the router wrote on its error stream, oldest first.
    error_tail_lines: Arc<Mutex<VecDeque<String>>>,
    /// Gives `Disconnected` once the thread that reads the error stream has
    /// ended.
    error_stream_end_receiver: Receiver<()>,
}

impl RunningRouter {
    /// The id of the router process.
    pub fn get_process_id(&self) -> u32 {
        self.child_process.id()
    }

    /// The exit status of the router process, or `None` while it runs.
    pub fn find_router_exit_status(&mut self) -> Option<ExitStatus> {
        self.child_process
            .try_wait()
            .expect("the router's state can be read")
    }

    /// True once the router process has ended.
    pub fn has_router_exited(&mut self) -> bool {
        self.find_router_exit_status().is_some()
    }

    /// Wait until the thread that reads the router's error stream has ended,
    /// or until `wait_deadline` passes.
    pub fn wait_for_error_stream_end(&self, wait_deadline: Instant) {
        let _ = self
            .error_stream_end_receiver
            .recv_timeout(wait_deadline.saturating_duration_since(Instant::now()));
    }

    /// The last lines the router wrote on its error stream, oldest first and
    /// one per line, or `(nothing)` when it wrote none.
    pub fn format_error_tail(&self) -> String {
        let error_tail_lines = self
            .error_tail_lines
            .lock()
            .expect("the router's error lines");
        if error_tail_lines.is_empty() {
            return "(nothing)".to_string();
        }
        error_tail_lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<&str>>()
            .join("\n")
    }
}

/// Read `error_stream` on a thread of its own until it ends, and hand back
/// the last [`ROUTER_ERROR_TAIL_LINE_COUNT`] lines it held, oldest first, with
/// the receiver that gives `Disconnected` once the thread has ended.
///
/// Each kept line drops its line break, and bytes that are not UTF-8 read as
/// U+FFFD. A read that fails ends the thread and closes the stream, and a
/// write into it then fails at once.
fn start_error_stream_reader(
    error_stream: ChildStderr,
) -> (Arc<Mutex<VecDeque<String>>>, Receiver<()>) {
    let error_tail_lines = Arc::new(Mutex::new(VecDeque::new()));
    let (error_stream_end_sender, error_stream_end_receiver) = mpsc::channel::<()>();
    let reader_tail_lines = Arc::clone(&error_tail_lines);
    std::thread::Builder::new()
        .name("router-error-stream".to_string())
        .spawn(move || {
            let _error_stream_end_sender = error_stream_end_sender;
            let mut error_stream_reader = BufReader::new(error_stream);
            let mut line_bytes = Vec::new();
            loop {
                line_bytes.clear();
                match error_stream_reader.read_until(b'\n', &mut line_bytes) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let line_text = String::from_utf8_lossy(&line_bytes)
                    .trim_end_matches(['\n', '\r'])
                    .to_string();
                let mut tail_lines = reader_tail_lines.lock().expect("the router's error lines");
                if tail_lines.len() == ROUTER_ERROR_TAIL_LINE_COUNT {
                    tail_lines.pop_front();
                }
                tail_lines.push_back(line_text);
            }
        })
        .expect("the thread that reads the router's error stream starts");
    (error_tail_lines, error_stream_end_receiver)
}

impl Drop for RunningRouter {
    fn drop(&mut self) {
        let _ = self.child_process.kill();
        let _ = self.child_process.wait();
    }
}

/// A fresh directory under a short base: `/tmp` on Unix, the temporary
/// directory on Windows. Removed when the test drops it.
///
/// The name is one letter and six random characters, so on Unix the directory
/// is `/tmp/k` plus six characters — 12 bytes — and a home built here serves
/// `<home_directory>/run`, 16 bytes. The longest name a test binds in a runtime
/// directory is the session socket, `session-<uuid>.sock` at 49 bytes, which
/// makes the bound path 66 bytes against the 103 bytes a Unix socket address
/// holds.
pub fn build_short_test_directory() -> TempDir {
    #[cfg(unix)]
    let base_directory = PathBuf::from("/tmp");
    #[cfg(windows)]
    let base_directory = std::env::temp_dir();
    tempfile::Builder::new()
        .prefix("k")
        .tempdir_in(base_directory)
        .expect("a temporary directory")
}

/// Run `shell_script` through `/bin/sh -c` on Unix and `cmd.exe /C` on
/// Windows.
pub fn build_shell_spawn_spec(shell_script: &str) -> SpawnSpec {
    #[cfg(unix)]
    let (shell_program_path, shell_command_flag) = (PathBuf::from("/bin/sh"), "-c");
    #[cfg(windows)]
    let (shell_program_path, shell_command_flag) = (PathBuf::from("cmd.exe"), "/C");
    SpawnSpec {
        environment_variable_removals: Default::default(),
        shell_kind: ShellKind::from_program(&shell_program_path),
        program: shell_program_path,
        arguments: vec![shell_command_flag.to_string(), shell_script.to_string()],
        working_directory: None,
        environment_variables: BTreeMap::new(),
    }
}

/// Copy the `koshi` binary into `directory` and hand back the copy's path. A
/// test that renames its binary or changes its mode owns that file alone. On
/// Unix, `cp` writes the copy: this process never holds the copy open for
/// writing, and no program that it forks at that moment does.
pub fn copy_koshi_binary(directory: &Path) -> PathBuf {
    let binary_path = directory.join(if cfg!(windows) { "koshi.exe" } else { "koshi" });
    #[cfg(windows)]
    std::fs::copy(env!("CARGO_BIN_EXE_koshi"), &binary_path).expect("the koshi binary is copied");
    #[cfg(unix)]
    {
        let copy_status = std::process::Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_koshi"))
            .arg(&binary_path)
            .status()
            .expect("cp runs");
        assert!(copy_status.success(), "the koshi binary is copied");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755))
            .expect("the copy runs");
    }
    binary_path
}

/// The runtime directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` serves when no `--runtime-dir` names one: `run/` inside the
/// home directory.
pub fn resolve_runtime_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join("run")
}

/// The config directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` reads: macOS derives it from the home directory alone.
#[cfg(target_os = "macos")]
pub fn resolve_config_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join("Library/Application Support/koshi")
}

/// The config directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` reads: `.config/koshi` inside the home directory.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn resolve_config_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join(".config/koshi")
}

/// The config directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` reads: `AppData\Roaming\koshi\config` inside the home
/// directory, under the `APPDATA` that command sets.
#[cfg(windows)]
pub fn resolve_config_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory
        .join("AppData")
        .join("Roaming")
        .join("koshi")
        .join("config")
}

/// The data directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` reads: macOS derives it from the home directory alone.
#[cfg(target_os = "macos")]
pub fn resolve_data_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join("Library/Application Support/koshi")
}

/// The data directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` reads: `.local/share/koshi` inside the home directory,
/// under the `XDG_DATA_HOME` that command sets.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn resolve_data_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join(".local/share/koshi")
}

/// The data directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` reads: `AppData\Roaming\koshi\data` inside the home
/// directory, under the `APPDATA` that command sets.
#[cfg(windows)]
pub fn resolve_data_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory
        .join("AppData")
        .join("Roaming")
        .join("koshi")
        .join("data")
}

/// The log directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` writes its log files in: `logs` in the state directory,
/// which macOS derives from the home directory alone.
#[cfg(target_os = "macos")]
pub fn resolve_log_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join("Library/Application Support/koshi/logs")
}

/// The log directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` writes its log files in: `.local/state/koshi/logs` inside
/// the home directory, under the `XDG_STATE_HOME` that command sets.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn resolve_log_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory.join(".local/state/koshi/logs")
}

/// The log directory a `koshi` started by [`build_koshi_command_at`] with
/// `home_directory` writes its log files in: `AppData\Local\koshi\data\logs`
/// inside the home directory, under the `LOCALAPPDATA` that command sets.
#[cfg(windows)]
pub fn resolve_log_directory_under_home(home_directory: &Path) -> PathBuf {
    home_directory
        .join("AppData")
        .join("Local")
        .join("koshi")
        .join("data")
        .join("logs")
}

/// Write `config_text` as the `koshi.kdl` a process started under
/// `home_directory` reads.
pub fn write_test_config(home_directory: &Path, config_text: &str) {
    let config_directory = resolve_config_directory_under_home(home_directory);
    std::fs::create_dir_all(&config_directory).expect("a config directory under the test home");
    std::fs::write(config_directory.join("koshi.kdl"), config_text)
        .expect("the config file is written");
}

/// The `koshi` binary at `binary_path`, set to keep its files under
/// `home_directory` rather than in the developer's own directories, and stripped
/// of the pane identity so it runs as a CLI outside any session. Standard input
/// is closed, and both output streams are pipes the test reads. The runtime directory the child serves is
/// [`resolve_runtime_directory_under_home`].
///
/// `HOME` and `USERPROFILE` name `home_directory`. On Unix other than macOS,
/// `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_RUNTIME_DIR`
/// name `.config`, `.local/share`, `.local/state` and `.xdg-runtime` inside
/// it. On Windows, `APPDATA` and `LOCALAPPDATA` name `AppData\Roaming` and
/// `AppData\Local` inside it. On every platform the config, data and state
/// directories the child resolves, and the runtime directories of koshi 0.1.0
/// and 0.2.0 it walks, all sit inside `home_directory`.
///
/// The child runs in `home_directory`, so a pane it opens starts there. On Unix
/// `SHELL` names `/bin/sh`, and `ENV`, `BASH_ENV` and `ZDOTDIR` are removed: a
/// pane runs the system shell and reads no startup file the developer's
/// environment names.
pub fn build_koshi_command_at(binary_path: &Path, home_directory: &Path) -> Command {
    let mut process_command = Command::new(binary_path);
    let (environment_variables, removed_variable_names) =
        build_koshi_child_environment(home_directory);
    process_command.current_dir(home_directory);
    for (variable_name, variable_value) in &environment_variables {
        process_command.env(variable_name, variable_value);
    }
    for removed_variable_name in &removed_variable_names {
        process_command.env_remove(removed_variable_name);
    }
    process_command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process_command
}

/// The environment of one koshi child under `home_directory`: the
/// variables to set, and the names to remove, in that order.
///
/// `HOME` and `USERPROFILE` name `home_directory`, and
/// `KOSHI_RUNTIME_DIR` names its runtime directory. On Unix `SHELL`
/// names `/bin/sh`. On Unix other than macOS the `XDG_*` variables
/// name `.config`, `.local/share`, `.local/state` and `.xdg-runtime`
/// inside it. On Windows `APPDATA` and `LOCALAPPDATA` name
/// `AppData\Roaming` and `AppData\Local` inside it. Removed on every
/// platform: the pane identity variables a pane carries (`KOSHI`,
/// `KOSHI_SESSION_ID`, `KOSHI_CLIENT_ID`, `KOSHI_PANE_ID`,
/// `KOSHI_SOCKET`), `KOSHI_REJOIN_CERTIFICATE_FINGERPRINT`,
/// `KOSHI_REJOIN_CLIENT_ID` and `KOSHI_REJOIN_TOKEN`, so `InSessionContext::from_env` finds no
/// `KOSHI` marker. On Unix also `ENV`, `BASH_ENV` and `ZDOTDIR`.
///
/// One caller applies the sets to a `Command`; a caller whose spawn
/// API can only set variables (a pane `SpawnSpec`) applies the sets
/// as its overlay and the removals to its own process environment
/// for the duration of the spawn, because the child inherits it.
pub fn build_koshi_child_environment(
    home_directory: &Path,
) -> (
    Vec<(std::ffi::OsString, std::ffi::OsString)>,
    Vec<&'static str>,
) {
    let mut environment_variables: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![
        ("HOME".into(), home_directory.as_os_str().to_os_string()),
        (
            "USERPROFILE".into(),
            home_directory.as_os_str().to_os_string(),
        ),
        (
            "KOSHI_RUNTIME_DIR".into(),
            resolve_runtime_directory_under_home(home_directory).into_os_string(),
        ),
    ];
    #[cfg(unix)]
    environment_variables.push(("SHELL".into(), "/bin/sh".into()));
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        environment_variables.push((
            "XDG_CONFIG_HOME".into(),
            home_directory.join(".config").into_os_string(),
        ));
        environment_variables.push((
            "XDG_DATA_HOME".into(),
            home_directory.join(".local/share").into_os_string(),
        ));
        environment_variables.push((
            "XDG_STATE_HOME".into(),
            home_directory.join(".local/state").into_os_string(),
        ));
        environment_variables.push((
            "XDG_RUNTIME_DIR".into(),
            home_directory.join(".xdg-runtime").into_os_string(),
        ));
    }
    #[cfg(windows)]
    {
        environment_variables.push((
            "APPDATA".into(),
            home_directory
                .join("AppData")
                .join("Roaming")
                .into_os_string(),
        ));
        environment_variables.push((
            "LOCALAPPDATA".into(),
            home_directory
                .join("AppData")
                .join("Local")
                .into_os_string(),
        ));
    }
    let pane_variable_names = [
        "KOSHI",
        "KOSHI_SESSION_ID",
        "KOSHI_CLIENT_ID",
        "KOSHI_PANE_ID",
        "KOSHI_SOCKET",
        "KOSHI_REJOIN_CERTIFICATE_FINGERPRINT",
        "KOSHI_REJOIN_CLIENT_ID",
        "KOSHI_REJOIN_TOKEN",
    ];
    #[cfg(unix)]
    let shell_startup_variable_names: &[&'static str] = &["ENV", "BASH_ENV", "ZDOTDIR"];
    #[cfg(not(unix))]
    let shell_startup_variable_names: &[&'static str] = &[];
    let removed_variable_names: Vec<&'static str> = pane_variable_names
        .into_iter()
        .chain(shell_startup_variable_names.iter().copied())
        .collect();
    (environment_variables, removed_variable_names)
}

/// [`build_koshi_command_at`], run from the binary this build produced.
pub fn build_koshi_command_under_home(home_directory: &Path) -> Command {
    build_koshi_command_at(Path::new(env!("CARGO_BIN_EXE_koshi")), home_directory)
}

/// What one `koshi` run printed, and the code it exited with.
#[derive(Debug, PartialEq, Eq)]
pub struct KoshiRunOutput {
    pub standard_output: String,
    pub standard_error: String,
    pub exit_code: Option<i32>,
}

/// Run `koshi <arguments>` under `home_directory` and collect its output.
pub fn run_koshi_under_home(home_directory: &Path, arguments: &[&str]) -> KoshiRunOutput {
    let process_output = build_koshi_command_under_home(home_directory)
        .args(arguments)
        .output()
        .expect("run koshi");
    KoshiRunOutput {
        standard_output: String::from_utf8(process_output.stdout).expect("UTF-8 stdout"),
        standard_error: String::from_utf8(process_output.stderr).expect("UTF-8 stderr"),
        exit_code: process_output.status.code(),
    }
}

/// The `keybinding.kdl` path a `koshi` under `home_directory` reads, with its
/// config directory created.
pub fn create_keybinding_file_path(home_directory: &Path) -> PathBuf {
    let config_directory = resolve_config_directory_under_home(home_directory);
    std::fs::create_dir_all(&config_directory).expect("create config directory");
    config_directory.join("keybinding.kdl")
}

/// Start one session's server under `home_directory`, serving
/// `runtime_directory`, under the identity the router would have handed it:
/// `serve-session <session_id> workspace`. Standard output is closed; the error
/// stream stays a pipe.
pub fn start_session_server_under_home(
    home_directory: &Path,
    runtime_directory: &Path,
    session_id: SessionId,
) -> SessionProcess {
    SessionProcess {
        child_process: start_program_process(
            build_koshi_command_under_home(home_directory)
                .arg("serve-session")
                .arg(session_id.to_string())
                .arg(SESSION_SERVER_NAME)
                .arg("--runtime-dir")
                .arg(runtime_directory)
                .stdout(Stdio::null()),
        ),
        runtime_directory: runtime_directory.to_path_buf(),
        session_id,
    }
}

/// Start the binary at `binary_path` as the router serving `runtime_directory`,
/// under `home_directory` as [`build_koshi_command_at`] sets it. Every session
/// server the router starts inherits that home. Standard output is closed. The
/// error stream is a pipe that [`start_error_stream_reader`] reads until it
/// ends.
pub fn start_router_from_binary(
    binary_path: &Path,
    home_directory: &Path,
    runtime_directory: &Path,
) -> RunningRouter {
    let mut child_process = start_program_process(
        build_koshi_command_at(binary_path, home_directory)
            .arg("serve-router")
            .arg("--runtime-dir")
            .arg(runtime_directory)
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    );
    let error_stream = child_process
        .stderr
        .take()
        .expect("the router's error stream is a pipe");
    let (error_tail_lines, error_stream_end_receiver) = start_error_stream_reader(error_stream);
    RunningRouter {
        child_process,
        error_tail_lines,
        error_stream_end_receiver,
    }
}

/// [`start_router_from_binary`], run from the binary this build produced.
pub fn start_router_process(home_directory: &Path, runtime_directory: &Path) -> RunningRouter {
    start_router_from_binary(
        Path::new(env!("CARGO_BIN_EXE_koshi")),
        home_directory,
        runtime_directory,
    )
}

/// Open a connection to the router serving `runtime_directory`, with its
/// handshake already done, retrying until one answers.
pub fn connect_to_router(runtime_directory: &Path) -> Connection {
    wait_for_router_hello(runtime_directory).0
}

/// The id of the process image of the router serving `runtime_directory`. A
/// restart changes it, also one that keeps the process id.
pub fn read_router_process_image_id(runtime_directory: &Path) -> ProcessImageId {
    wait_for_router_hello(runtime_directory)
        .1
        .expect("a router of this build names its image")
}

/// The connection of [`connect_to_router`], and the process image id the
/// router named in its Hello.
fn wait_for_router_hello(runtime_directory: &Path) -> (Connection, Option<ProcessImageId>) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        if let Some(connection_and_image_id) = try_connect_to_router(runtime_directory) {
            return connection_and_image_id;
        }
        assert!(
            Instant::now() < wait_deadline,
            "no router answered in {}",
            runtime_directory.display()
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// One attempt at opening a router connection: read the endpoint file,
/// connect, and send the Hello that opens the connection.
///
/// `None` means no router answered yet. A router that has just replaced
/// another writes its own endpoint file a moment after it binds, so a Hello
/// carrying the older file's token is refused; the next attempt reads the new
/// file.
fn try_connect_to_router(runtime_directory: &Path) -> Option<(Connection, Option<ProcessImageId>)> {
    let router_endpoint_file =
        EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory)).ok()?;
    let mut connection = Connection::connect(&router_endpoint_file.socket_address).ok()?;
    let hello_request = RouterRequest {
        request_id: 1,
        request_kind: RouterRequestKind::build_hello_request(
            MIN_ROUTER_PROTOCOL_VERSION,
            router_endpoint_file.connection_token,
        ),
    };
    connection.send(&hello_request).ok()?;
    let router_response: RouterResponse = connection.recv().ok()?;
    match router_response.answer_result {
        RouterResult::Hello {
            process_image_id, ..
        } => Some((connection, process_image_id)),
        RouterResult::Error(_) => None,
        unexpected_result => panic!("the Hello was answered with {unexpected_result:?}"),
    }
}

/// Ask the router for `request_kind` on an open connection, as request `2`, and
/// hand back its answer.
pub fn send_router_request(
    connection: &mut Connection,
    request_kind: RouterRequestKind,
) -> RouterResult {
    let router_request = RouterRequest {
        request_id: 2,
        request_kind,
    };
    connection
        .send(&router_request)
        .expect("the router reads the request");
    let router_response: RouterResponse =
        connection.recv().expect("the router answers the request");
    assert_eq!(router_response.request_id, Some(2));
    router_response.answer_result
}

/// How many loopback ports [`start_router_with_remote_access`] tries before it
/// gives up switching remote access on.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// Write the `koshi.kdl` of `home_directory`, start a router under it serving
/// `runtime_directory`, and switch its remote access on. Hands back the
/// router, a connection to it, the address its remote listener serves, and
/// the fingerprint of the certificate that listener presents.
///
/// `koshi.kdl` holds `version 2`, a free loopback port as `remote-listen`, and
/// then `remote_config_text`, such as `remote-reconnect #false` and a line
/// break. Another program can take the port before the router binds it. A router
/// that answers the
/// switch with anything else than `RemotePortOpen` is ended, and the next try
/// writes a new port.
///
/// # Panics
/// When no try out of [`MAX_ADDRESS_ATTEMPT_COUNT`] switches remote access on.
/// The message holds the last answer.
pub fn start_router_with_remote_access(
    home_directory: &Path,
    runtime_directory: &Path,
    remote_config_text: &str,
) -> (RunningRouter, Connection, SocketAddr, String) {
    let mut last_router_result = None;
    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        let remote_listen_address = find_unassigned_loopback_address();
        write_test_config(
            home_directory,
            &format!(
                "version 2\n\
                 remote-listen \"{remote_listen_address}\"\n\
                 {remote_config_text}"
            ),
        );
        let router = start_router_process(home_directory, runtime_directory);
        let mut router_connection = connect_to_router(runtime_directory);
        match send_router_request(
            &mut router_connection,
            RouterRequestKind::OpenConfiguredRemotePort {
                is_default_port_approved: false,
            },
        ) {
            RouterResult::RemotePortOpen {
                remote_port:
                    RemotePort {
                        remote_listen_address,
                        certificate_fingerprint,
                    },
                ..
            } => {
                return (
                    router,
                    router_connection,
                    remote_listen_address,
                    certificate_fingerprint,
                )
            }
            router_result => last_router_result = Some(router_result),
        }
    }
    panic!(
        "remote access was not switched on in {MAX_ADDRESS_ATTEMPT_COUNT} tries; \
         the last answer was {last_router_result:?}"
    );
}

/// Let a device in on `scope` under the name `identity`: make an invite, use it
/// on the remote port as `koshi join --invite` does, and hand back the lasting
/// secret of the device. The remote port must be open.
///
/// `previous_token` is the secret the device held before. Its grant ends.
///
/// # Panics
/// When the router makes no invite, or the invite gives no grant.
pub fn grant_device_access(
    router_connection: &mut Connection,
    identity: &str,
    scope: TokenScope,
    previous_token: Option<&ConnectionToken>,
) -> ConnectionToken {
    grant_device_access_for(router_connection, identity, scope, previous_token, None)
}

/// Let a device in as [`grant_device_access`] does, for
/// `grant_lifetime_duration`, or with no end for `None`.
///
/// # Panics
/// When the router makes no invite, or the invite gives no grant.
pub fn grant_device_access_for(
    router_connection: &mut Connection,
    identity: &str,
    scope: TokenScope,
    previous_token: Option<&ConnectionToken>,
    grant_lifetime_duration: Option<Duration>,
) -> ConnectionToken {
    let invite_result = send_router_request(
        router_connection,
        RouterRequestKind::CreateInvite {
            invited_identity: Some(identity.to_string()),
            scope,
            expires_in: grant_lifetime_duration,
            tailscale_node_id: None,
        },
    );
    let RouterResult::InviteCreated { invite_secret } = invite_result else {
        panic!("the invite was answered with {invite_result:?}");
    };
    let port_result = send_router_request(
        router_connection,
        RouterRequestKind::OpenConfiguredRemotePort {
            is_default_port_approved: false,
        },
    );
    let RouterResult::RemotePortOpen { remote_port, .. } = port_result else {
        panic!("the port was answered with {port_result:?}");
    };
    let granted_token = ConnectionToken::generate();
    let opening_answer = open_remote_connection(
        &[remote_port.remote_listen_address.to_string()],
        &remote_port.certificate_fingerprint,
        &RemoteClientFrame::RedeemInvite {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            invite_secret,
            device_name: identity.to_string(),
            granted_token_hash: hash_connection_token(&granted_token),
            previous_token_hash: previous_token.map(hash_connection_token),
        },
        WAIT_DURATION,
        None,
        None,
        || {},
    )
    .expect("the remote port answers")
    .opening_answer;
    assert_eq!(
        opening_answer,
        RemoteServerFrame::InviteRedeemed {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        }
    );
    granted_token
}

/// Ask the router for a new session and hand back where it listens.
pub fn create_session(connection: &mut Connection) -> SessionAddress {
    match send_router_request(
        connection,
        RouterRequestKind::CreateSession {
            profile: None,
            working_directory: None,
            is_other_user_access_allowed: None,
            environment: None,
            is_claim_required: None,
        },
    ) {
        RouterResult::Created(session_address) => session_address,
        unexpected_result => panic!("creating a session was answered with {unexpected_result:?}"),
    }
}

/// Send the router an `AttachLookup` for the session `session_selector` names,
/// and hand back the answer.
pub fn send_attach_lookup(
    connection: &mut Connection,
    session_selector: &SessionSelector,
) -> RouterResult {
    send_router_request(
        connection,
        RouterRequestKind::AttachLookup {
            session_selector: session_selector.clone(),
        },
    )
}

/// Send [`send_attach_lookup`] for `session_selector` until the answer is an
/// error, and hand back that error. Fails the test when every answer within
/// [`WAIT_DURATION`] names a session.
pub fn wait_for_session_lookup_refusal(
    connection: &mut Connection,
    session_selector: &SessionSelector,
) -> RouterResult {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let lookup_result = send_attach_lookup(connection, session_selector);
        if matches!(lookup_result, RouterResult::Error(_)) {
            return lookup_result;
        }
        assert!(
            Instant::now() < wait_deadline,
            "the router kept finding {session_selector:?}"
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// The refusal the router answers a lookup of `session_id` with when it holds
/// no such session.
pub fn build_no_such_session_result(session_id: SessionId) -> RouterResult {
    RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::NotFound,
        message: format!("no session {session_id} is running"),
    })
}

/// Wait until the session that starts the next router lets go of the end log
/// of `runtime_directory`: that router then answers, and the process that
/// started it has ended.
pub fn wait_for_end_log_release(runtime_directory: &Path) {
    drop(RouterEndLog::lock(runtime_directory).expect("the end log opens"));
}

/// The router serving `runtime_directory`, which a command started on finding
/// none running. Dropping it ends the process the router endpoint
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

/// The bytes a command wrote to its terminal so far. Shared by the thread that
/// reads the terminal and the test, which waits until the bytes hold something.
#[derive(Default)]
pub struct TerminalOutput {
    /// Every byte in the order it arrived, escape sequences included.
    output_bytes: Mutex<Vec<u8>>,
    /// Signalled each time `output_bytes` grows.
    output_arrived: Condvar,
}

impl TerminalOutput {
    /// Add `arrived_bytes` at the end, and wake every wait.
    pub fn append_output_bytes(&self, arrived_bytes: &[u8]) {
        self.output_bytes
            .lock()
            .expect("the terminal output lock")
            .extend_from_slice(arrived_bytes);
        self.output_arrived.notify_all();
    }

    /// Every byte that arrived so far.
    pub fn read_output_bytes(&self) -> Vec<u8> {
        self.output_bytes
            .lock()
            .expect("the terminal output lock")
            .clone()
    }

    /// The screen of a terminal of `terminal_size` that read every byte.
    pub fn build_terminal_screen(&self, terminal_size: PtySize) -> TerminalEngine {
        let mut terminal_engine = TerminalEngine::from_pty_size(terminal_size);
        let _device_query_replies = terminal_engine.process_pty_output(&self.read_output_bytes());
        terminal_engine
    }

    /// Wait until the bytes satisfy `is_expected_output`, for [`WAIT_DURATION`] at
    /// most. The bytes are checked once at the start, and once each time more
    /// arrive.
    ///
    /// # Panics
    /// When [`WAIT_DURATION`] passes first. The message names `expectation` and
    /// the last 200 bytes.
    pub fn wait_for_output_bytes(
        &self,
        expectation: &str,
        is_expected_output: impl Fn(&[u8]) -> bool,
    ) {
        let output_bytes = self.output_bytes.lock().expect("the terminal output lock");
        let (output_bytes, wait_result) = self
            .output_arrived
            .wait_timeout_while(output_bytes, WAIT_DURATION, |output_bytes| {
                !is_expected_output(output_bytes)
            })
            .expect("the terminal output lock");
        let tail_start = output_bytes.len().saturating_sub(200);
        assert!(
            !wait_result.timed_out(),
            "the terminal output never {expectation}; it ends with {:?}",
            String::from_utf8_lossy(&output_bytes[tail_start..])
        );
    }
}

/// A `koshi` client the test started. Dropping it ends the process.
pub struct RunningClient {
    pub child_process: Child,
}

impl Drop for RunningClient {
    fn drop(&mut self) {
        let _ = self.child_process.kill();
        let _ = self.child_process.wait();
    }
}

/// `the client exited <status>: <what it wrote to its error stream>` once
/// `running_client` has ended, for a failure message. `None` while it runs,
/// or while its state cannot be read.
pub fn format_client_exit(running_client: &mut RunningClient) -> Option<String> {
    let exit_status = running_client.child_process.try_wait().ok().flatten()?;
    let mut client_error_text = String::new();
    if let Some(client_error_stream) = running_client.child_process.stderr.as_mut() {
        let _ = client_error_stream.read_to_string(&mut client_error_text);
    }
    Some(format!(
        "the client exited {exit_status}: {}",
        client_error_text.trim()
    ))
}

/// [`wait_for_client_count`] for a client that runs with pipes. The message of
/// the panic names how `running_client` exited, when it has.
pub fn wait_for_attached_client_count(
    runtime_directory: &Path,
    session_id: SessionId,
    client_count: usize,
    running_client: &mut RunningClient,
) {
    wait_for_client_count(runtime_directory, session_id, client_count, || {
        format_client_exit(running_client)
            .unwrap_or_else(|| "the client is still running".to_string())
    });
}

/// Poll the overview of session `session_id` in `runtime_directory` every
/// [`POLL_INTERVAL_DURATION`] until it lists `client_count` attached clients.
///
/// # Panics
/// When the overview cannot be read, or lists another count after
/// [`WAIT_DURATION`]. The message ends with what `describe_client` gives.
pub fn wait_for_client_count(
    runtime_directory: &Path,
    session_id: SessionId,
    client_count: usize,
    mut describe_client: impl FnMut() -> String,
) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let session_overview = koshi_link::discovery::fetch_session_overview(
            runtime_directory,
            None,
            session_id,
            None,
            None,
        )
        .expect("the session server describes itself");
        if session_overview.clients.len() == client_count {
            return;
        }
        assert!(
            Instant::now() < wait_deadline,
            "session {session_id} lists {} clients, not {client_count}; {}",
            session_overview.clients.len(),
            describe_client()
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// Wait until `running_client`, a `koshi join` whose output is a pipe, writes
/// the first byte of its output. The client paints only after it reads the
/// answer to its attach. The session lists the client before that.
///
/// Takes that first byte. The rest of the output stays in the pipe.
///
/// # Panics
/// When the client ends first, or has written nothing after
/// [`WAIT_DURATION`]. The message names how the client exited, when it has.
pub fn wait_for_client_paint(running_client: &mut RunningClient) {
    let mut client_output_stream = running_client
        .child_process
        .stdout
        .take()
        .expect("the client's output is a pipe");
    let (output_stream_sender, output_stream_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        if client_output_stream.read_exact(&mut [0; 1]).is_ok() {
            let _ = output_stream_sender.send(client_output_stream);
        }
    });
    let Ok(client_output_stream) = output_stream_receiver.recv_timeout(WAIT_DURATION) else {
        panic!(
            "the client painted nothing; {}",
            format_client_exit(running_client)
                .unwrap_or_else(|| "the client is still running".to_string())
        );
    };
    running_client.child_process.stdout = Some(client_output_stream);
}

/// Wait for `running_client` to end, polling every [`POLL_INTERVAL_DURATION`],
/// and hand back its exit status and its error stream.
///
/// # Panics
/// When it still runs after [`WAIT_DURATION`], or its error stream is not a
/// pipe of UTF-8 text.
pub fn wait_for_client_exit(running_client: &mut RunningClient) -> (ExitStatus, String) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    let exit_status = loop {
        if let Some(exit_status) = running_client
            .child_process
            .try_wait()
            .expect("the client's state can be read")
        {
            break exit_status;
        }
        assert!(Instant::now() < wait_deadline, "the client kept running");
        std::thread::sleep(POLL_INTERVAL_DURATION);
    };
    let mut client_error_text = String::new();
    running_client
        .child_process
        .stderr
        .take()
        .expect("the client's errors are a pipe")
        .read_to_string(&mut client_error_text)
        .expect("the client's errors read as text");
    (exit_status, client_error_text)
}

/// What `running_client` wrote to its standard output, read to the end.
///
/// # Panics
/// When its standard output is not a pipe of UTF-8 text.
pub fn read_client_output_text(running_client: &mut RunningClient) -> String {
    let mut client_output_text = String::new();
    running_client
        .child_process
        .stdout
        .take()
        .expect("the client's output is a pipe")
        .read_to_string(&mut client_output_text)
        .expect("the client's output reads as text");
    client_output_text
}

/// Start a TLS server on a loopback port that presents a certificate made for
/// this call, and serve every connection it accepts, one after another, on a
/// thread of its own. For each frame of `answer_frames`, in order, the thread
/// reads one client frame, then sends that answer frame. A connection ends
/// after the last answer, or at the first handshake, read or write that fails,
/// and the thread then accepts the next one. After the last answer, a thread
/// of the connection's own closes it with
/// [`tls::close_tcp_stream_after_last_frame`], waiting at most
/// [`WAIT_DURATION`] for the client to close. The thread ends when an accept
/// fails.
///
/// Returns the server's address and the fingerprint of its certificate.
pub fn spawn_stand_in_remote_server(answer_frames: Vec<RemoteServerFrame>) -> (String, String) {
    spawn_scripted_remote_server(std::iter::repeat(answer_frames))
}

/// Start a TLS server on a loopback port as [`spawn_stand_in_remote_server`]
/// does, and answer the connection it accepts at position `N` with the answer
/// frames at position `N` of `answer_frames_by_connection`. The thread ends
/// after the last list, or when an accept fails.
///
/// Example — `vec![vec![Welcome], vec![Refused]].into_iter()` answers the
/// first Hello with `Welcome` and the second with `Refused`.
///
/// Returns the server's address and the fingerprint of its certificate.
pub fn spawn_scripted_remote_server(
    answer_frames_by_connection: impl Iterator<Item = Vec<RemoteServerFrame>> + Send + 'static,
) -> (String, String) {
    spawn_recording_remote_server(answer_frames_by_connection, std::sync::mpsc::channel().0)
}

/// [`spawn_scripted_remote_server`], and each client frame it reads goes to
/// `client_frames_sender`.
pub fn spawn_recording_remote_server(
    answer_frames_by_connection: impl Iterator<Item = Vec<RemoteServerFrame>> + Send + 'static,
    client_frames_sender: std::sync::mpsc::Sender<RemoteClientFrame>,
) -> (String, String) {
    let generated_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("the test certificate is generated");
    let certificate_der_bytes = generated_certificate.cert.der().to_vec();
    let certificate_fingerprint = tls::compute_certificate_fingerprint(&certificate_der_bytes);
    let server_config = ServerConfig::builder_with_provider(tls::build_remote_crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports every default protocol version")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate_der_bytes)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                generated_certificate.signing_key.serialize_der(),
            )),
        )
        .expect("the test certificate is usable");
    let server_listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let server_address = server_listener
        .local_addr()
        .expect("the bound loopback address")
        .to_string();

    let server_config = Arc::new(server_config);
    std::thread::spawn(move || {
        for answer_frames in answer_frames_by_connection {
            let Ok((socket, _)) = server_listener.accept() else {
                return;
            };
            serve_stand_in_connection(
                socket,
                &server_config,
                &answer_frames,
                &client_frames_sender,
            );
        }
    });
    (server_address, certificate_fingerprint)
}

/// Run the TLS handshake on `socket` with `server_config`, then, for each frame
/// of `answer_frames` in order, read one client frame and send that answer
/// frame. Returns after the last answer, or at the first handshake, read or
/// write that fails. After the last answer, a thread of its own closes the
/// connection with [`tls::close_tcp_stream_after_last_frame`].
fn serve_stand_in_connection(
    mut socket: TcpStream,
    server_config: &Arc<ServerConfig>,
    answer_frames: &[RemoteServerFrame],
    client_frames_sender: &std::sync::mpsc::Sender<RemoteClientFrame>,
) {
    let mut tls_connection = rustls::Connection::Server(
        ServerConnection::new(Arc::clone(server_config)).expect("the TLS server side starts"),
    );
    let handshake_deadline = Instant::now() + WAIT_DURATION;
    if tls::run_tls_handshake(&mut tls_connection, &mut socket, handshake_deadline).is_err() {
        return;
    }
    let closing_socket = socket.try_clone().expect("the test socket is duplicated");
    let (tls_reader, tls_writer) =
        tls::split_tls_stream(tls_connection, socket).expect("the TLS stream splits");
    let (mut frame_reader, mut frame_writer) =
        build_frame_halves(Box::new(tls_reader), Box::new(tls_writer));
    for answer_frame in answer_frames {
        let Ok(client_frame) = frame_reader.recv::<RemoteClientFrame>() else {
            return;
        };
        // A test that reads no frames holds no receiver.
        let _ = client_frames_sender.send(client_frame);
        if frame_writer.send(answer_frame).is_err() {
            return;
        }
    }
    std::thread::spawn(move || {
        tls::close_tcp_stream_after_last_frame(&closing_socket, WAIT_DURATION);
    });
}

/// A saved server named `server_name` at `server_address`, holding
/// `certificate_fingerprint` and the secret `test-secret`, saved at timestamp
/// `0` and never used.
pub fn build_saved_server(
    server_name: &str,
    server_address: String,
    certificate_fingerprint: Option<String>,
) -> SavedServer {
    SavedServer {
        server_name: Some(server_name.to_string()),
        server_addresses: ServerAddresses::from_single_address(server_address),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("test-secret"),
        certificate_fingerprint,
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    }
}

/// Write the saved-server store under `home_directory`, holding
/// `saved_servers` in that order.
///
/// # Panics
/// When the store cannot be written.
pub fn write_saved_server_store(home_directory: &Path, saved_servers: Vec<SavedServer>) {
    let server_store = ServerStore {
        saved_servers,
        ..ServerStore::new()
    };
    server_store
        .write_server_store_to_path(&resolve_server_store_path(
            &resolve_data_directory_under_home(home_directory),
        ))
        .expect("the saved-server store is written");
}

/// The name, the addresses separated by `, ` and the certificate fingerprint of
/// each server the saved-server store under `home_directory` holds, in store
/// order.
///
/// # Panics
/// When the store cannot be read.
pub fn list_saved_server_records(
    home_directory: &Path,
) -> Vec<(Option<String>, String, Option<String>)> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(
        &resolve_data_directory_under_home(home_directory),
    ))
    .expect("the saved-server store is read")
    .saved_servers
    .into_iter()
    .map(|saved_server| {
        (
            saved_server.server_name,
            saved_server.server_addresses.to_string(),
            saved_server.certificate_fingerprint,
        )
    })
    .collect()
}

/// Start the echo server on a loopback port: it echoes every chunk back
/// slowly enough for a cut to land mid-transfer, and ends its write side
/// at end of input.
pub fn start_echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo server");
    let echo_port = listener.local_addr().expect("the echo address").port();
    std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            let Ok(mut echo_stream) = accepted_stream else {
                continue;
            };
            let _ = echo_stream.set_read_timeout(Some(WAIT_DURATION));
            std::thread::spawn(move || {
                let mut read_buffer = [0u8; 32768];
                loop {
                    match echo_stream.read(&mut read_buffer) {
                        Ok(0) => {
                            let _ = echo_stream.shutdown(Shutdown::Write);
                            return;
                        }
                        Ok(read_byte_count) => {
                            if echo_stream
                                .write_all(&read_buffer[..read_byte_count])
                                .is_err()
                            {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => return,
                    }
                }
            });
        }
    });
    echo_port
}
