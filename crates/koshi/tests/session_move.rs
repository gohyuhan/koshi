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

use koshi_core::command::CliExitCode;
use koshi_core::ids::SessionId;
use koshi_core::process::PtySize;
use koshi_ipc::protocol::{IpcRequestKind, IpcResult};
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_terminal::grid::state::Cell;
use tempfile::TempDir;

use common::link_relay::{start_link_relay, LinkRelay};
use common::saved_desk::{
    format_screen, wait_for_screen, SavedDesk, CLEAR_ALL_LABEL, OPEN_CENTER_KEY,
};
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    build_saved_server, build_short_test_directory, connect_to_router, create_session,
    grant_device_access, resolve_runtime_directory_under_home, start_router_with_remote_access,
    wait_for_attached_client_count, write_saved_server_store, RunningRouter, RunningSessions,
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

/// A terminal of this machine on the first session, and a second session whose
/// server does not run until [`resume`](Self::resume).
struct StoppedTarget {
    saved_desk: SavedDesk,
    second_session_id: SessionId,
    second_session: RunningSessions,
    terminal_client: TerminalKoshiCommand,
}

impl StoppedTarget {
    fn start() -> Self {
        let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
        let (second_session_id, second_session) = start_second_session(&saved_desk);
        let terminal_client = join_as_local_client(&saved_desk);
        send_signal(
            second_session.session_addresses[0].process_id,
            libc::SIGSTOP,
        );
        StoppedTarget {
            saved_desk,
            second_session_id,
            second_session,
            terminal_client,
        }
    }

    /// Type the join of the stopped session and wait until the move says that
    /// it is slow.
    fn start_move(&mut self) {
        type_join(&mut self.terminal_client, self.second_session_id);
        wait_for_screen(
            &self.terminal_client,
            "said the move is slow",
            |screen_text| screen_text.contains("Moving"),
        );
    }

    /// Let the target run, and wait until the terminal is on it.
    fn resume(&mut self) {
        send_signal(
            self.second_session.session_addresses[0].process_id,
            libc::SIGCONT,
        );
        wait_for_client_count(&self.saved_desk, self.saved_desk.session_id, 0);
        wait_for_client_count(&self.saved_desk, self.second_session_id, 1);
    }
}

#[test]
fn a_terminal_resized_during_a_move_arrives_with_its_new_size() {
    let mut stopped_target = StoppedTarget::start();
    stopped_target.start_move();

    let resized_terminal_size = PtySize {
        column_count: 100,
        row_count: 30,
    };
    stopped_target.terminal_client.resize(resized_terminal_size);
    stopped_target.resume();

    // The pane is the terminal less the tab bar, the status bar and its frame.
    stopped_target.terminal_client.type_text("stty size\r");
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let terminal_screen = stopped_target
            .terminal_client
            .terminal_output
            .build_terminal_screen(resized_terminal_size);
        let screen_grid = terminal_screen.get_terminal_state().get_active_grid();
        let screen_text: String = (0..resized_terminal_size.row_count)
            .flat_map(|row_index| {
                (0..resized_terminal_size.column_count)
                    .filter_map(move |column_index| screen_grid.get_cell(row_index, column_index))
            })
            .map(Cell::get_character)
            .collect();
        if screen_text.contains("26 98") {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "the pane never took the new size: {screen_text}"
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}

#[test]
fn a_key_sequence_begun_before_a_move_does_not_finish_on_the_target() {
    let mut stopped_target = StoppedTarget::start();
    stopped_target.start_move();

    // Ctrl+P begins `<C-p> n`, which opens a pane.
    stopped_target.terminal_client.type_text("\x10");
    stopped_target.resume();

    echo_in_pane(&mut stopped_target.terminal_client, "arrived");
    let screen_text = format_screen(&stopped_target.terminal_client);
    assert_eq!(
        screen_text.matches('╭').count(),
        1,
        "a pane opened:\n{screen_text}"
    );
}

#[test]
fn a_drag_held_during_a_move_leaves_nothing_behind_on_the_target() {
    let mut stopped_target = StoppedTarget::start();
    stopped_target.start_move();

    // A press in the pane and a motion with the button held.
    stopped_target
        .terminal_client
        .type_text("\x1b[<0;10;5M\x1b[<32;30;8M");
    stopped_target.resume();
    stopped_target
        .terminal_client
        .type_text("\x1b[<32;40;9M\x1b[<0;40;9m");

    echo_in_pane(&mut stopped_target.terminal_client, "arrived");
}

#[test]
fn the_shown_session_restarting_during_a_move_does_not_stop_it() {
    let mut stopped_target = StoppedTarget::start();
    stopped_target.start_move();

    let runtime_directory =
        resolve_runtime_directory_under_home(stopped_target.saved_desk.home_directory.path());
    let (mut control_connection, _) = common::session_connection::wait_for_session_connection(
        &runtime_directory,
        stopped_target.saved_desk.session_id,
    );
    assert_eq!(
        common::session_connection::send_session_request(
            &mut control_connection,
            3,
            IpcRequestKind::Restart,
        ),
        IpcResult::Restarting
    );
    drop(control_connection);
    stopped_target.resume();

    echo_in_pane(&mut stopped_target.terminal_client, "arrived");
}

#[test]
fn a_target_brings_its_own_title_and_cursor() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let first_session_id = saved_desk.session_id;
    let (second_session_id, _second_session) = start_second_session(&saved_desk);
    let mut terminal_client = join_as_local_client(&saved_desk);

    type_join(&mut terminal_client, second_session_id);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    // A title, a steady underline cursor, and then a program that waits.
    terminal_client.type_text("printf '\\033]2;target-title\\007\\033[4 q'; sleep 600\r");
    wait_for_screen(&terminal_client, "showed the title", |screen_text| {
        screen_text.contains("─ target-title") || screen_text.contains(" target-title ")
    });
    // The pane holds a program, so the move back is typed at the command line
    // of the first session.
    terminal_client.type_text("\x03");
    type_join(&mut terminal_client, first_session_id);
    wait_for_client_count(&saved_desk, first_session_id, 1);
    let written_byte_count = terminal_client.read_terminal_text().len();

    type_join(&mut terminal_client, second_session_id);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    wait_for_screen(&terminal_client, "showed the title again", |screen_text| {
        screen_text.contains("target-title")
    });

    let arrival_text = terminal_client.read_terminal_text()[written_byte_count..].to_string();
    assert!(arrival_text.contains("\x1b[4 q"), "{arrival_text:?}");
}

/// Move a terminal of a saved server to a stopped session of that server, cut
/// the link, and let the target run again.
fn cut_the_link_during_a_move(app_config_text: &str) -> CutLink {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(home_directory.path(), &runtime_directory, app_config_text);
    let first_session = create_session(&mut router_connection);
    let second_session = create_session(&mut router_connection);
    let second_process_id = second_session.process_id;
    let second_session_id = second_session.session_id;
    let session_id = first_session.session_id;
    let session_processes = RunningSessions {
        runtime_directory,
        session_addresses: vec![first_session, second_session],
    };
    let connection_token =
        grant_device_access(&mut router_connection, "viewer", TokenScope::HostWide, None);
    let link_relay = start_link_relay(listener_address, std::time::Duration::ZERO);
    write_saved_server_store(
        home_directory.path(),
        vec![SavedServer {
            connection_token,
            ..build_saved_server(
                "desk",
                link_relay.relay_address.to_string(),
                Some(certificate_fingerprint),
            )
        }],
    );
    let mut terminal_client = start_terminal_koshi_command(
        home_directory.path(),
        &["join", "--remote", "desk", &session_id.to_string()],
        &[],
    );
    wait_for_attached_client_count(
        &session_processes.runtime_directory,
        session_id,
        1,
        &mut terminal_client.running_client,
    );
    echo_in_pane(&mut terminal_client, "first");

    send_signal(second_process_id, libc::SIGSTOP);
    type_join(&mut terminal_client, second_session_id);
    wait_for_screen(&terminal_client, "said the move is slow", |screen_text| {
        screen_text.contains("Moving")
    });
    link_relay.cut_every_connection();
    send_signal(second_process_id, libc::SIGCONT);
    CutLink {
        session_id,
        terminal_client,
        _link_relay: link_relay,
        session_processes,
        _router: router,
        _home_directory: home_directory,
    }
}

/// What [`cut_the_link_during_a_move`] leaves running. The fields drop in this
/// order: the client, the relay, the sessions, the router, the home.
struct CutLink {
    session_id: SessionId,
    terminal_client: TerminalKoshiCommand,
    _link_relay: LinkRelay,
    session_processes: RunningSessions,
    _router: RunningRouter,
    _home_directory: TempDir,
}

#[test]
fn a_link_that_drops_during_a_move_with_reconnect_on_comes_back_to_the_shown_session() {
    let mut cut_link = cut_the_link_during_a_move("remote-reconnect #true\n");

    wait_for_attached_client_count(
        &cut_link.session_processes.runtime_directory,
        cut_link.session_id,
        1,
        &mut cut_link.terminal_client.running_client,
    );
    echo_in_pane(&mut cut_link.terminal_client, "back");
}

#[test]
fn a_link_that_drops_during_a_move_with_reconnect_off_ends_the_terminal() {
    let mut cut_link = cut_the_link_during_a_move("remote-reconnect #false\n");

    assert_eq!(
        cut_link.terminal_client.wait_for_exit().code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
}
