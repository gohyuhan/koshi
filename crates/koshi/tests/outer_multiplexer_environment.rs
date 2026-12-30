//! The environment of a pane whose session was started inside another terminal
//! multiplexer: a program in the pane reads that it runs in koshi and in no
//! other one.

mod common;

use std::process::Stdio;

use koshi_core::ids::SessionId;

use common::saved_desk::wait_for_screen;
use common::session_connection::wait_for_session_connection;
use common::terminal_client::start_terminal_koshi_command;
use common::{
    build_koshi_command_under_home, build_short_test_directory,
    resolve_runtime_directory_under_home, wait_for_client_count, RouterStartedByClient,
    SessionProcess, SESSION_SERVER_NAME,
};

/// The variables tmux sets for a program in its panes.
const TMUX_VARIABLES: [(&str, &str); 4] = [
    ("TMUX", "/tmp/tmux-1000/default,5000,0"),
    ("TMUX_PANE", "%0"),
    ("TERM_PROGRAM", "tmux"),
    ("TERM_PROGRAM_VERSION", "3.5a"),
];

/// Prints the four variables, each in brackets, and `none` for one not set.
#[cfg(unix)]
const PRINT_VARIABLES_LINE: &str = "printf '[%s]' \"${TMUX-none}\" \"${TMUX_PANE-none}\" \
     \"${TERM_PROGRAM-none}\" \"${TERM_PROGRAM_VERSION-none}\"\r";
#[cfg(unix)]
const EXPECTED_VARIABLES_TEXT: &str = "[none][none][none][none]";

/// Prints the four variables, each in brackets. `cmd.exe` prints the name of
/// one that is not set, between percent signs.
#[cfg(windows)]
const PRINT_VARIABLES_LINE: &str =
    "echo ;[%TMUX%][%TMUX_PANE%][%TERM_PROGRAM%][%TERM_PROGRAM_VERSION%]\r";
#[cfg(windows)]
const EXPECTED_VARIABLES_TEXT: &str =
    ";[%TMUX%][%TMUX_PANE%][%TERM_PROGRAM%][%TERM_PROGRAM_VERSION%]";

#[test]
fn a_pane_of_a_session_started_in_tmux_does_not_read_as_a_tmux_pane() {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let session_id = SessionId::new();
    let _router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let _session_process = SessionProcess {
        child_process: build_koshi_command_under_home(home_directory.path())
            .args([
                "serve-session",
                &session_id.to_string(),
                SESSION_SERVER_NAME,
            ])
            .arg("--runtime-dir")
            .arg(&runtime_directory)
            .envs(TMUX_VARIABLES)
            .stdout(Stdio::null())
            .spawn()
            .expect("the session server starts"),
        runtime_directory: runtime_directory.clone(),
        session_id,
    };
    wait_for_session_connection(&runtime_directory, session_id);
    let mut terminal_client = start_terminal_koshi_command(
        home_directory.path(),
        &["join", &session_id.to_string()],
        &[],
    );
    wait_for_client_count(&runtime_directory, session_id, 1, || {
        terminal_client.read_terminal_text()
    });

    terminal_client.type_text(PRINT_VARIABLES_LINE);

    wait_for_screen(
        &terminal_client,
        "printed four variables that are not set",
        |screen_text| {
            screen_text.lines().any(|screen_row| {
                screen_row
                    .trim_start_matches(|character: char| !character.is_ascii())
                    .starts_with(EXPECTED_VARIABLES_TEXT)
            })
        },
    );
}
