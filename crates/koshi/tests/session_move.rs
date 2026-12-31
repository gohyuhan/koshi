//! A `koshi join` typed in a pane, on a real terminal with real session
//! servers.
//!
//! A router runs as its own process and starts two sessions. A `koshi join`
//! client on a pseudo terminal joins the first one, and `koshi join <second>`
//! is typed in its pane. The test reads the client's own screen and asks each
//! session server which clients it holds.

#![cfg(unix)]

mod common;

use std::thread;
use std::time::Instant;

use koshi_core::ids::SessionId;
use koshi_ipc::remote_tokens::TokenScope;

use common::saved_desk::{format_screen, wait_for_screen, SavedDesk};
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    connect_to_router, create_session, resolve_runtime_directory_under_home, RunningSessions,
    POLL_INTERVAL_DURATION, WAIT_DURATION,
};

/// The bytes that enter and leave the alternate screen.
const ENTER_ALTERNATE_SCREEN: &str = "\x1b[?1049h";
const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";

/// Start a second session of the home of `saved_desk`. It ends when the guard
/// drops.
fn start_second_session(saved_desk: &SavedDesk) -> (SessionId, RunningSessions) {
    let runtime_directory = resolve_runtime_directory_under_home(saved_desk.home_directory.path());
    let created_session = create_session(&mut connect_to_router(&runtime_directory));
    (
        created_session.session_id,
        RunningSessions {
            runtime_directory,
            session_addresses: vec![created_session],
        },
    )
}

/// How many clients the session `session_id` holds.
fn count_clients(saved_desk: &SavedDesk, session_id: SessionId) -> usize {
    koshi_link::discovery::fetch_session_overview(
        &resolve_runtime_directory_under_home(saved_desk.home_directory.path()),
        None,
        session_id,
        None,
        None,
    )
    .expect("the session describes itself")
    .clients
    .len()
}

/// Wait until the session `session_id` holds `client_count` clients.
fn wait_for_client_count(saved_desk: &SavedDesk, session_id: SessionId, client_count: usize) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    while count_clients(saved_desk, session_id) != client_count {
        assert!(
            Instant::now() < wait_deadline,
            "the session never held {client_count} clients"
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// Type `koshi join <session id>` and Enter in the pane.
fn type_join(terminal_client: &mut TerminalKoshiCommand, session_id: SessionId) {
    terminal_client.type_text(&format!(
        "\"{}\" join {session_id}\r",
        env!("CARGO_BIN_EXE_koshi")
    ));
}

/// Type an `echo` in the pane and wait for the line it prints, `<word>-42`.
/// The typed line itself does not hold that text.
fn echo_in_pane(terminal_client: &mut TerminalKoshiCommand, word: &str) {
    terminal_client.type_text(&format!("echo {word}-$((40+2))\r"));
    let printed_line = format!("{word}-42");
    wait_for_screen(terminal_client, "showed the printed line", |screen_text| {
        screen_text.contains(&printed_line)
    });
}

#[test]
fn a_join_typed_in_a_pane_moves_the_terminal_there_and_back() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let first_session_id = saved_desk.session_id;
    let (second_session_id, _second_session) = start_second_session(&saved_desk);
    let mut terminal_client = start_terminal_koshi_command(
        saved_desk.home_directory.path(),
        &["join", &first_session_id.to_string()],
        &[],
    );
    wait_for_client_count(&saved_desk, first_session_id, 1);
    echo_in_pane(&mut terminal_client, "first");

    type_join(&mut terminal_client, second_session_id);
    wait_for_client_count(&saved_desk, first_session_id, 0);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    echo_in_pane(&mut terminal_client, "second");
    // No cell of the left session stays on the screen.
    let screen_text = format_screen(&terminal_client);
    assert!(
        !screen_text.contains("first-42"),
        "the left session is still on the screen:\n{screen_text}"
    );

    type_join(&mut terminal_client, first_session_id);
    wait_for_client_count(&saved_desk, second_session_id, 0);
    wait_for_client_count(&saved_desk, first_session_id, 1);
    wait_for_screen(
        &terminal_client,
        "showed the first session",
        |screen_text| screen_text.contains("first-42") && !screen_text.contains("second-42"),
    );

    // The terminal never left the alternate screen.
    let terminal_text = terminal_client.read_terminal_text();
    assert_eq!(terminal_text.matches(ENTER_ALTERNATE_SCREEN).count(), 1);
    assert_eq!(terminal_text.matches(LEAVE_ALTERNATE_SCREEN).count(), 0);
}

#[test]
fn a_join_typed_in_a_pane_of_a_saved_server_moves_to_a_session_of_that_server() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let first_session_id = saved_desk.session_id;
    let (second_session_id, _second_session) = start_second_session(&saved_desk);
    let mut terminal_client = saved_desk.join();
    wait_for_client_count(&saved_desk, first_session_id, 1);
    echo_in_pane(&mut terminal_client, "first");

    type_join(&mut terminal_client, second_session_id);
    wait_for_client_count(&saved_desk, first_session_id, 0);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    echo_in_pane(&mut terminal_client, "second");

    let screen_text = format_screen(&terminal_client);
    assert!(
        !screen_text.contains("first-42"),
        "the left session is still on the screen:\n{screen_text}"
    );
    let terminal_text = terminal_client.read_terminal_text();
    assert_eq!(terminal_text.matches(ENTER_ALTERNATE_SCREEN).count(), 1);
    assert_eq!(terminal_text.matches(LEAVE_ALTERNATE_SCREEN).count(), 0);
}
