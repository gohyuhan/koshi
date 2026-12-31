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

use common::saved_desk::{
    format_screen, wait_for_screen, SavedDesk, CLEAR_ALL_LABEL, OPEN_CENTER_KEY,
};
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

/// Type `koshi join --remote <server_reference> <session id>` and Enter in
/// the pane.
fn type_remote_join(
    terminal_client: &mut TerminalKoshiCommand,
    server_reference: &str,
    session_id: SessionId,
) {
    terminal_client.type_text(&format!(
        "\"{}\" join --remote {server_reference} {session_id}\r",
        env!("CARGO_BIN_EXE_koshi")
    ));
}

/// Join the session of `saved_desk` from a terminal of this machine, with no
/// server between them.
fn join_as_local_client(saved_desk: &SavedDesk) -> TerminalKoshiCommand {
    let terminal_client = start_terminal_koshi_command(
        saved_desk.home_directory.path(),
        &["join", &saved_desk.session_id.to_string()],
        &[],
    );
    wait_for_client_count(saved_desk, saved_desk.session_id, 1);
    terminal_client
}

/// Open the notification center, which holds the question whether the terminal
/// moves, and type `answer_key`.
fn answer_move_question(terminal_client: &mut TerminalKoshiCommand, answer_key: &str) {
    wait_for_screen(terminal_client, "showed the question", |screen_text| {
        screen_text.contains("asks")
    });
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(terminal_client, "opened the center", |screen_text| {
        screen_text.contains(CLEAR_ALL_LABEL)
    });
    terminal_client.type_text(answer_key);
}

#[test]
fn a_join_of_a_saved_server_typed_in_a_local_pane_moves_only_after_yes() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let first_session_id = saved_desk.session_id;
    let (second_session_id, _second_session) = start_second_session(&saved_desk);
    let mut terminal_client = join_as_local_client(&saved_desk);
    echo_in_pane(&mut terminal_client, "first");

    type_remote_join(&mut terminal_client, "desk", second_session_id);
    wait_for_screen(&terminal_client, "showed the question", |screen_text| {
        screen_text.contains("asks")
    });
    assert_eq!(count_clients(&saved_desk, second_session_id), 0);

    answer_move_question(&mut terminal_client, "y");

    wait_for_client_count(&saved_desk, first_session_id, 0);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    echo_in_pane(&mut terminal_client, "second");
}

#[test]
fn a_denied_move_stays_and_the_next_request_asks_nothing() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let (second_session_id, _second_session) = start_second_session(&saved_desk);
    let mut terminal_client = join_as_local_client(&saved_desk);
    echo_in_pane(&mut terminal_client, "first");

    type_remote_join(&mut terminal_client, "desk", second_session_id);
    answer_move_question(&mut terminal_client, "n");
    // The keys pressed while any column of the center is drawn stay with it. A
    // middle row of the empty pane holds its two borders and spaces alone.
    wait_for_screen(&terminal_client, "closed the center", |screen_text| {
        screen_text.lines().nth(15).is_some_and(|screen_row| {
            screen_row.trim_end().starts_with('│')
                && screen_row.trim_end().ends_with('│')
                && screen_row.chars().filter(|&cell| cell != ' ').count() == 2
        })
    });
    type_until_the_pane_takes_keys(&mut terminal_client);
    type_remote_join(&mut terminal_client, "desk", second_session_id);
    echo_in_pane(&mut terminal_client, "stayed");

    let screen_text = format_screen(&terminal_client);
    assert!(
        !screen_text.contains("asks"),
        "a second question is on the screen:\n{screen_text}"
    );
    assert_eq!(count_clients(&saved_desk, second_session_id), 0);
}

#[test]
fn a_server_that_is_not_saved_is_named_to_the_person_and_nothing_moves() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let (second_session_id, _second_session) = start_second_session(&saved_desk);
    let mut terminal_client = join_as_local_client(&saved_desk);

    type_remote_join(&mut terminal_client, "attic", second_session_id);
    wait_for_screen(&terminal_client, "named the server", |screen_text| {
        screen_text.contains("saved")
    });
    echo_in_pane(&mut terminal_client, "stayed");

    assert_eq!(
        count_clients(&saved_desk, saved_desk.session_id),
        1,
        "the terminal left its session"
    );
    assert_eq!(count_clients(&saved_desk, second_session_id), 0);
}

#[test]
fn a_target_that_does_not_answer_keeps_the_pane_until_it_does() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let first_session_id = saved_desk.session_id;
    let (second_session_id, second_session) = start_second_session(&saved_desk);
    let mut terminal_client = join_as_local_client(&saved_desk);
    let second_process_id = second_session.session_addresses[0].process_id;
    send_signal(second_process_id, libc::SIGSTOP);

    type_join(&mut terminal_client, second_session_id);
    wait_for_screen(&terminal_client, "said the move is slow", |screen_text| {
        screen_text.contains("Moving to")
    });
    // Keys and the notification center stay with the session on the screen.
    echo_in_pane(&mut terminal_client, "waiting");
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(&terminal_client, "opened the center", |screen_text| {
        screen_text.contains(CLEAR_ALL_LABEL)
    });
    send_signal(second_process_id, libc::SIGCONT);

    wait_for_client_count(&saved_desk, first_session_id, 0);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    // The center of the left session is not open over the target.
    echo_in_pane(&mut terminal_client, "second");
    assert!(!format_screen(&terminal_client).contains(CLEAR_ALL_LABEL));
}

/// Send `signal_number` to the process `process_id`, which this test's router
/// started.
fn send_signal(process_id: u32, signal_number: libc::c_int) {
    let process_id = libc::pid_t::try_from(process_id).expect("the id fits pid_t");
    // SAFETY: `kill` takes a process id and a signal number, and reads no
    // memory of this process.
    assert_eq!(unsafe { libc::kill(process_id, signal_number) }, 0);
}

/// Type `z` until the pane shows one, then clear the line. A key read before
/// the client records that the center left its screen goes to no one.
fn type_until_the_pane_takes_keys(terminal_client: &mut TerminalKoshiCommand) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    while !format_screen(terminal_client).contains("$ z") {
        assert!(Instant::now() < wait_deadline, "the pane never took a key");
        terminal_client.type_text("z");
        thread::sleep(POLL_INTERVAL_DURATION);
    }
    // Ctrl+U empties the shell's line.
    terminal_client.type_text("\x15");
}
