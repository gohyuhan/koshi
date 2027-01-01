//! A session on a server that a test home saved as `desk`, and the screen of a
//! `koshi join --remote desk` client on a pseudo terminal.

use std::ffi::OsStr;
use std::thread;
use std::time::{Duration, Instant};

use koshi_core::ids::SessionId;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_terminal::grid::state::Cell;
use tempfile::TempDir;

use super::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand, TERMINAL_SIZE};
use super::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access_for,
    resolve_config_directory_under_home, resolve_runtime_directory_under_home,
    start_router_with_remote_access, write_saved_server_store, RunningRouter, RunningSessions,
    POLL_INTERVAL_DURATION, WAIT_DURATION,
};

/// The bytes a terminal sends for `<A-n>`, which opens the notification center.
pub const OPEN_CENTER_KEY: &str = "\x1bn";

/// The label on the last row of the open notification center.
pub const CLEAR_ALL_LABEL: &str = "Clear all";

/// Whether `screen_text` shows the whole top border of the notification center.
/// A center that still slides in shows no right corner.
pub fn is_center_in_place(screen_text: &str) -> bool {
    screen_text.lines().any(|screen_row| {
        screen_row.contains("╭ Notifications") && screen_row.trim_end().ends_with("✕ ╮")
    })
}

/// A session on a server that this home saved as `desk`. The fields drop in
/// this order: the session, the router, the home.
pub struct SavedDesk {
    pub session_id: SessionId,
    _session_processes: RunningSessions,
    _router: RunningRouter,
    pub home_directory: TempDir,
}

impl SavedDesk {
    /// Start the router and one session, and save the server as `desk` with a
    /// secret that opens what `build_token_scope` gives for the session's id.
    pub fn start(build_token_scope: impl Fn(SessionId) -> TokenScope) -> Self {
        Self::start_with_access_for(build_token_scope, None)
    }

    /// [`start`](Self::start), with a secret that works for
    /// `grant_lifetime_duration`, or with no end for `None`.
    pub fn start_with_access_for(
        build_token_scope: impl Fn(SessionId) -> TokenScope,
        grant_lifetime_duration: Option<Duration>,
    ) -> Self {
        let home_directory = build_short_test_directory();
        let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
        let (router, mut router_connection, listener_address, certificate_fingerprint) =
            start_router_with_remote_access(home_directory.path(), &runtime_directory, "");
        let created_session = create_session(&mut router_connection);
        let session_id = created_session.session_id;
        let session_processes = RunningSessions {
            runtime_directory,
            session_addresses: vec![created_session],
        };
        let connection_token = grant_device_access_for(
            &mut router_connection,
            "viewer",
            build_token_scope(session_id),
            None,
            grant_lifetime_duration,
        );
        write_saved_server_store(
            home_directory.path(),
            vec![SavedServer {
                connection_token,
                ..build_saved_server(
                    "desk",
                    listener_address.to_string(),
                    Some(certificate_fingerprint),
                )
            }],
        );
        SavedDesk {
            session_id,
            _session_processes: session_processes,
            _router: router,
            home_directory,
        }
    }

    /// The id of the router process.
    pub fn get_router_process_id(&self) -> u32 {
        self._router.get_process_id()
    }

    /// The id of the process of the session.
    pub fn get_session_process_id(&self) -> u32 {
        self._session_processes.session_addresses[0].process_id
    }

    /// Join the session with `koshi join --remote desk` on a pseudo terminal.
    pub fn join(&self) -> TerminalKoshiCommand {
        self.join_with_environment(&[])
    }

    /// [`join`](Self::join), with `environment_variables` set for the client.
    pub fn join_with_environment(
        &self,
        environment_variables: &[(&str, &OsStr)],
    ) -> TerminalKoshiCommand {
        start_terminal_koshi_command(
            self.home_directory.path(),
            &["join", "--remote", "desk", &self.session_id.to_string()],
            environment_variables,
        )
    }

    /// The text of this home's `koshi.kdl`.
    pub fn read_config_text(&self) -> String {
        std::fs::read_to_string(
            resolve_config_directory_under_home(self.home_directory.path()).join("koshi.kdl"),
        )
        .expect("koshi.kdl is read")
    }

    /// Wait until this home's `koshi.kdl` reads `expected_config_text`, for
    /// [`WAIT_DURATION`] at most, and assert that it does.
    pub fn assert_config_text_becomes(&self, expected_config_text: &str) {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        while self.read_config_text() != expected_config_text && Instant::now() < wait_deadline {
            thread::sleep(POLL_INTERVAL_DURATION);
        }
        assert_eq!(self.read_config_text(), expected_config_text);
    }
}

/// The rows of the client's screen, from the top, joined by line breaks.
pub fn format_screen(terminal_client: &TerminalKoshiCommand) -> String {
    let terminal_screen = terminal_client
        .terminal_output
        .build_terminal_screen(TERMINAL_SIZE);
    let screen_grid = terminal_screen.get_terminal_state().get_active_grid();
    (0..TERMINAL_SIZE.row_count)
        .map(|row_index| {
            (0..TERMINAL_SIZE.column_count)
                .filter_map(|column_index| screen_grid.get_cell(row_index, column_index))
                .map(Cell::get_character)
                .collect::<String>()
        })
        .collect::<Vec<String>>()
        .join("\n")
}

/// Wait until the client's screen satisfies `is_expected_screen`.
///
/// # Panics
/// When [`WAIT_DURATION`] passes first. The message names `expectation` and
/// holds the client's screen.
pub fn wait_for_screen(
    terminal_client: &TerminalKoshiCommand,
    expectation: &str,
    is_expected_screen: impl Fn(&str) -> bool,
) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let screen_text = format_screen(terminal_client);
        if is_expected_screen(&screen_text) {
            return;
        }
        assert!(
            Instant::now() < wait_deadline,
            "the client's screen never {expectation}; it shows:\n{screen_text}"
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}
