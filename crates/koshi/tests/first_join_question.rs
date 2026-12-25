//! The question that the first join to a saved server asks, answered on a real
//! terminal.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. A `koshi join --remote desk` client on a pseudo
//! terminal joins it. The test reads the client's own screen, answers the
//! question with a key, and reads the `koshi.kdl` that the client writes.

mod common;

use std::thread;
use std::time::Instant;

use koshi_core::ids::SessionId;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_terminal::grid::state::Cell;
use tempfile::TempDir;

use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand, TERMINAL_SIZE};
use common::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access,
    resolve_config_directory_under_home, resolve_runtime_directory_under_home,
    start_router_with_remote_access, write_saved_server_store, RunningRouter, RunningSessions,
    POLL_INTERVAL_DURATION, WAIT_DURATION,
};

/// The start of the question on the client's screen, as the first row of text
/// of its toast and its card shows it.
const QUESTION_START: &str = "Let desk act on";

/// The answers in the top border of the question's toast and card.
const QUESTION_ANSWERS: &str = " Allow Deny";

/// The start of the session's notice that this client joined, as the first row
/// of text of its card shows it.
const JOIN_NOTICE_START: &str = "viewer (";

/// The label on the last row of the open notification center.
const CLEAR_ALL_LABEL: &str = "Clear all";

/// The bytes a terminal sends for `<A-n>`, which opens the notification center.
const OPEN_CENTER_KEY: &str = "\x1bn";

/// A session on a server that this home saved as `desk`. The fields drop in
/// this order: the session, the router, the home.
struct SavedDesk {
    session_id: SessionId,
    _session_processes: RunningSessions,
    _router: RunningRouter,
    home_directory: TempDir,
}

impl SavedDesk {
    /// Start the router and one session, and save the server as `desk` with a
    /// secret that opens what `build_token_scope` gives for the session's id.
    fn start(build_token_scope: impl Fn(SessionId) -> TokenScope) -> Self {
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
        let connection_token = grant_device_access(
            &mut router_connection,
            "viewer",
            build_token_scope(session_id),
            None,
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

    /// Join the session with `koshi join --remote desk` on a pseudo terminal.
    fn join(&self) -> TerminalKoshiCommand {
        start_terminal_koshi_command(
            self.home_directory.path(),
            &["join", "--remote", "desk", &self.session_id.to_string()],
            &[],
        )
    }

    /// The text of this home's `koshi.kdl`.
    fn read_config_text(&self) -> String {
        std::fs::read_to_string(
            resolve_config_directory_under_home(self.home_directory.path()).join("koshi.kdl"),
        )
        .expect("koshi.kdl is read")
    }

    /// Wait until this home's `koshi.kdl` reads `expected_config_text`, for
    /// [`WAIT_DURATION`] at most, and assert that it does.
    fn assert_config_text_becomes(&self, expected_config_text: &str) {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        while self.read_config_text() != expected_config_text && Instant::now() < wait_deadline {
            thread::sleep(POLL_INTERVAL_DURATION);
        }
        assert_eq!(self.read_config_text(), expected_config_text);
    }
}

/// The rows of the client's screen, from the top, joined by line breaks.
fn format_screen(terminal_client: &TerminalKoshiCommand) -> String {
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
fn wait_for_screen(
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

/// Whether `screen_text` shows the question with its answers.
fn is_question_on_screen(screen_text: &str) -> bool {
    screen_text.contains(QUESTION_START) && screen_text.contains(QUESTION_ANSWERS)
}

/// Whether `screen_text` shows the open notification center with the session's
/// join notice and no question.
fn is_center_without_question(screen_text: &str) -> bool {
    screen_text.contains(CLEAR_ALL_LABEL)
        && screen_text.contains(JOIN_NOTICE_START)
        && !screen_text.contains(QUESTION_START)
}

/// Wait until `terminal_client` shows its session, open its notification
/// center, and wait until the center holds the session's join notice and no
/// question.
fn open_center_without_question(terminal_client: &mut TerminalKoshiCommand) {
    wait_for_screen(terminal_client, "showed the session", |screen_text| {
        screen_text.contains("BASE")
    });
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        terminal_client,
        "showed the center with no question",
        is_center_without_question,
    );
}

/// Join `desk` for the first time, wait until the question shows, open the
/// notification center, and answer with `answer_key`. Check that `koshi.kdl`
/// gains `expected_block_text` and nothing else. Then join again, and check
/// that the center of that client holds no question.
fn answer_first_join(answer_key: &str, expected_block_text: &str) {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let config_text_before = saved_desk.read_config_text();
    let mut first_client = saved_desk.join();
    wait_for_screen(&first_client, "showed the question", is_question_on_screen);
    assert_eq!(saved_desk.read_config_text(), config_text_before);

    first_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        &first_client,
        "showed the question in the center",
        |screen_text| screen_text.contains(CLEAR_ALL_LABEL) && is_question_on_screen(screen_text),
    );
    first_client.type_text(answer_key);

    wait_for_screen(
        &first_client,
        "dropped the answered question",
        is_center_without_question,
    );
    saved_desk.assert_config_text_becomes(&format!("{config_text_before}{expected_block_text}"));
    drop(first_client);

    open_center_without_question(&mut saved_desk.join());
}

#[test]
fn y_at_the_first_join_allows_the_server_and_the_next_join_asks_nothing() {
    answer_first_join(
        "y",
        "\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
         auto-forward-ports #true\n}\n",
    );
}

#[test]
fn n_at_the_first_join_denies_the_server_and_the_next_join_asks_nothing() {
    answer_first_join(
        "n",
        "\nremote-server \"desk\" {\n    allow-remote-actions #false\n}\n",
    );
}

#[test]
fn a_first_join_with_a_secret_for_one_session_asks_nothing() {
    let saved_desk = SavedDesk::start(TokenScope::Session);
    let config_text_before = saved_desk.read_config_text();
    let mut session_client = saved_desk.join();

    open_center_without_question(&mut session_client);

    assert_eq!(saved_desk.read_config_text(), config_text_before);
}
