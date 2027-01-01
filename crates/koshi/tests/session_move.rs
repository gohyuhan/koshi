//! A `koshi join` typed in a pane, on a real terminal with real session
//! servers.
//!
//! A router runs as its own process and starts two sessions. A `koshi join`
//! client on a pseudo terminal joins the first one, and `koshi join <second>`
//! is typed in its pane. The test reads the client's own screen and asks each
//! session server which clients it holds.
//!
//! The same terminal moves from the session list too, opened with `<A-o>`, and
//! what every process holds is counted after many moves.

#![cfg(unix)]

mod common;

use std::thread;
use std::time::{Duration, Instant};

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
    format_screen, is_center_in_place, wait_for_screen, SavedDesk, OPEN_CENTER_KEY,
};
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    build_saved_server, build_short_test_directory, connect_to_router, create_session,
    grant_device_access, resolve_runtime_directory_under_home, start_router_with_remote_access,
    wait_for_attached_client_count, write_saved_server_store, RunningRouter, RunningSessions,
    POLL_INTERVAL_DURATION, WAIT_DURATION,
};

/// The title on the top border of the open notification center.
const CENTER_TITLE_TEXT: &str = "╭ Notifications";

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
        is_center_in_place(screen_text)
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
        screen_text.contains(CENTER_TITLE_TEXT)
    });
    send_signal(second_process_id, libc::SIGCONT);

    wait_for_client_count(&saved_desk, first_session_id, 0);
    wait_for_client_count(&saved_desk, second_session_id, 1);
    // The center of the left session is not open over the target.
    echo_in_pane(&mut terminal_client, "second");
    assert!(!format_screen(&terminal_client).contains(CENTER_TITLE_TEXT));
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

/// The bytes a terminal sends for `<A-o>`, which opens the session list.
const OPEN_LIST_KEY: &str = "\x1bo";

/// The bytes of the keys the list reads.
const ENTER_KEY: &str = "\r";
const DOWN_KEY: &str = "\x1b[B";

/// The title on the top border of the open session list.
const LIST_TITLE_TEXT: &str = "╭ Sessions";

/// The name of the session `session_id`.
fn fetch_session_name(saved_desk: &SavedDesk, session_id: SessionId) -> String {
    koshi_link::discovery::fetch_session_overview(
        &resolve_runtime_directory_under_home(saved_desk.home_directory.path()),
        None,
        session_id,
        None,
        None,
    )
    .expect("the session describes itself")
    .session
    .session_name
}

/// `screen_text` with no blank. The cell after a wide character, such as one of
/// a Japanese session name, reads as a blank.
fn join_wide_characters(screen_text: &str) -> String {
    screen_text.replace(' ', "")
}

/// Open the session list and filter it to `session_name`. Waits until the
/// rows of this machine and of `desk` both name it.
fn find_in_session_list(terminal_client: &mut TerminalKoshiCommand, session_name: &str) {
    terminal_client.type_text(OPEN_LIST_KEY);
    wait_for_screen(terminal_client, "opened the list", |screen_text| {
        screen_text.contains(LIST_TITLE_TEXT)
    });
    terminal_client.type_text(&format!("/{session_name}"));
    let find_text = join_wide_characters(&format!("Find: {session_name}▏"));
    let session_name_text = join_wide_characters(session_name);
    wait_for_screen(
        terminal_client,
        "listed the session on both machines",
        |screen_text| {
            join_wide_characters(screen_text).contains(&find_text)
                && join_wide_characters(screen_text)
                    .matches(&session_name_text)
                    .count()
                    >= 3
        },
    );
}

/// Wait until the tab bar names the session `session_name` and no list is
/// open.
fn wait_for_shown_session(terminal_client: &TerminalKoshiCommand, session_name: &str) {
    wait_for_screen(terminal_client, "showed the session", |screen_text| {
        screen_text.lines().next().is_some_and(|tab_bar| {
            join_wide_characters(tab_bar).contains(&join_wide_characters(session_name))
        }) && !screen_text.contains(LIST_TITLE_TEXT)
    });
}

/// Two sessions of one home, both saved as `desk` too, and a terminal of this
/// machine on the first one.
struct ListedSessions {
    saved_desk: SavedDesk,
    session_names: [String; 2],
    session_ids: [SessionId; 2],
    second_session: RunningSessions,
    terminal_client: TerminalKoshiCommand,
}

impl ListedSessions {
    fn start() -> Self {
        let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
        let (second_session_id, second_session) = start_second_session(&saved_desk);
        let session_ids = [saved_desk.session_id, second_session_id];
        let session_names =
            session_ids.map(|session_id| fetch_session_name(&saved_desk, session_id));
        let terminal_client = join_as_local_client(&saved_desk);
        wait_for_shown_session(&terminal_client, &session_names[0]);
        ListedSessions {
            saved_desk,
            session_names,
            session_ids,
            second_session,
            terminal_client,
        }
    }

    /// Move the terminal to the session `session_index` from the list: the row
    /// of this machine, or of `desk` when `is_through_server`.
    fn move_to(&mut self, session_index: usize, is_through_server: bool) {
        let session_name = self.session_names[session_index].clone();
        find_in_session_list(&mut self.terminal_client, &session_name);
        if is_through_server {
            // The last row that the filter leaves is a row of `desk`.
            self.terminal_client.type_text(&DOWN_KEY.repeat(8));
        }
        self.terminal_client.type_text(ENTER_KEY);
        wait_for_client_count(&self.saved_desk, self.session_ids[1 - session_index], 0);
        wait_for_client_count(&self.saved_desk, self.session_ids[session_index], 1);
        wait_for_shown_session(&self.terminal_client, &session_name);
    }

    /// What the terminal, both sessions and the router hold.
    fn count_held(&mut self) -> Vec<HeldResources> {
        [
            self.terminal_client.running_client.child_process.id(),
            self.saved_desk.get_session_process_id(),
            self.second_session.session_addresses[0].process_id,
            self.saved_desk.get_router_process_id(),
        ]
        .map(count_held_resources)
        .to_vec()
    }

    /// Wait until the terminal, both sessions and the router hold exactly
    /// `expected_held`.
    fn wait_for_held(&mut self, expected_held: &[HeldResources]) {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            let held = self.count_held();
            if held == expected_held {
                return;
            }
            assert!(
                Instant::now() < wait_deadline,
                "the terminal, the two sessions and the router hold {held:?}, \
                 and held {expected_held:?} before"
            );
            thread::sleep(POLL_INTERVAL_DURATION);
        }
    }

    /// The counts once two readings half a second apart are equal.
    fn count_settled_held(&mut self) -> Vec<HeldResources> {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        let mut held = self.count_held();
        loop {
            thread::sleep(Duration::from_millis(500));
            let next_held = self.count_held();
            if next_held == held {
                return held;
            }
            assert!(Instant::now() < wait_deadline, "the counts never settled");
            held = next_held;
        }
    }
}

/// What one process holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldResources {
    /// The processes it started that the system still lists.
    child_process_count: usize,
    thread_count: usize,
    /// The open descriptors: files, pipes and sockets.
    descriptor_count: usize,
    /// The open descriptors that are sockets.
    socket_count: usize,
}

/// The lines that `program` with `arguments` prints.
fn list_output_lines(program: &str, arguments: &[&str]) -> Vec<String> {
    let program_output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .unwrap_or_else(|run_error| panic!("{program} runs: {run_error}"));
    String::from_utf8_lossy(&program_output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

/// What the process `process_id` holds now.
fn count_held_resources(process_id: u32) -> HeldResources {
    let process_id_text = process_id.to_string();
    let child_process_count = list_output_lines("ps", &["-A", "-o", "ppid="])
        .iter()
        .filter(|parent_id| parent_id.trim() == process_id_text)
        .count();
    #[cfg(target_os = "linux")]
    let (thread_count, descriptor_targets) = {
        let count_entries = |folder_name: &str| {
            std::fs::read_dir(format!("/proc/{process_id}/{folder_name}"))
                .expect("the process runs")
                .count()
        };
        let descriptor_targets: Vec<bool> = std::fs::read_dir(format!("/proc/{process_id}/fd"))
            .expect("the process runs")
            .filter_map(|descriptor_entry| std::fs::read_link(descriptor_entry.ok()?.path()).ok())
            .map(|target| target.to_string_lossy().starts_with("socket:"))
            .collect();
        (count_entries("task"), descriptor_targets)
    };
    #[cfg(not(target_os = "linux"))]
    let (thread_count, descriptor_targets) = {
        // `ps -M` prints a header, then one line for each thread.
        let thread_count = list_output_lines("ps", &["-M", "-p", &process_id_text]).len() - 1;
        // `lsof -F ft` prints an `f` line and a `t` line for each file. A
        // numbered `f` line is an open descriptor.
        let mut is_descriptor = false;
        let mut descriptor_targets = Vec::new();
        for line in list_output_lines("lsof", &["-p", &process_id_text, "-F", "ft"]) {
            if let Some(descriptor_name) = line.strip_prefix('f') {
                is_descriptor = descriptor_name.parse::<u32>().is_ok();
            } else if let Some(file_type) = line.strip_prefix('t') {
                if is_descriptor {
                    descriptor_targets.push(matches!(file_type, "unix" | "IPv4" | "IPv6"));
                }
            }
        }
        (thread_count, descriptor_targets)
    };
    HeldResources {
        child_process_count,
        thread_count,
        descriptor_count: descriptor_targets.len(),
        socket_count: descriptor_targets
            .iter()
            .filter(|is_socket| **is_socket)
            .count(),
    }
}

#[test]
fn a_session_picked_in_the_list_takes_the_terminal_there_and_through_a_server() {
    let mut listed_sessions = ListedSessions::start();

    listed_sessions.move_to(1, false);
    echo_in_pane(&mut listed_sessions.terminal_client, "second");
    listed_sessions.move_to(0, true);
    echo_in_pane(&mut listed_sessions.terminal_client, "first");
    // The session name opens the list on the screen the terminal moved to.
    listed_sessions
        .terminal_client
        .type_text("\x1b[<0;3;1M\x1b[<0;3;1m");
    wait_for_screen(
        &listed_sessions.terminal_client,
        "opened the list",
        |screen_text| screen_text.contains(LIST_TITLE_TEXT),
    );

    let terminal_text = listed_sessions.terminal_client.read_terminal_text();
    assert_eq!(terminal_text.matches(ENTER_ALTERNATE_SCREEN).count(), 1);
    assert_eq!(terminal_text.matches(LEAVE_ALTERNATE_SCREEN).count(), 0);
}

#[test]
fn new_session_in_the_list_starts_a_session_here_and_on_a_server_and_moves_there() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let runtime_directory = resolve_runtime_directory_under_home(saved_desk.home_directory.path());
    let mut terminal_client = join_as_local_client(&saved_desk);
    let list_session_ids = || -> Vec<SessionId> {
        let census_plan = koshi_link::discovery::plan_session_census(&runtime_directory, None);
        koshi_link::discovery::fetch_planned_session_overviews_reporting(
            &runtime_directory,
            census_plan,
            Instant::now() + WAIT_DURATION,
            |_, _| {},
        )
        .sessions
        .iter()
        .map(|session_overview| session_overview.session.session_id)
        .collect()
    };
    let mut known_session_ids = vec![saved_desk.session_id];

    // `n` on the shown session starts one on this machine. The rows of `desk`
    // stand last, so the Down keys reach its `+ new session`.
    for start_keys in [
        "n".to_string(),
        format!("{}{ENTER_KEY}", DOWN_KEY.repeat(20)),
    ] {
        let shown_session_id = *known_session_ids.last().expect("a session is shown");
        terminal_client.type_text(OPEN_LIST_KEY);
        wait_for_screen(&terminal_client, "listed both machines", |screen_text| {
            screen_text.contains(LIST_TITLE_TEXT)
                && screen_text.matches("+ new session").count() == 2
        });
        terminal_client.type_text(&start_keys);
        wait_for_client_count(&saved_desk, shown_session_id, 0);
        let started_session_id = list_session_ids()
            .into_iter()
            .find(|session_id| !known_session_ids.contains(session_id))
            .expect("a session started");
        wait_for_client_count(&saved_desk, started_session_id, 1);
        let session_name = fetch_session_name(&saved_desk, started_session_id);
        wait_for_shown_session(&terminal_client, &session_name);
        known_session_ids.push(started_session_id);
    }
    echo_in_pane(&mut terminal_client, "started");

    for session_id in &known_session_ids[1..] {
        common::run_koshi_under_home(
            saved_desk.home_directory.path(),
            &["kill-session", &session_id.to_string()],
        );
    }
}

#[test]
fn a_pane_of_a_session_on_a_server_cannot_open_the_list() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let mut terminal_client = saved_desk.join();
    wait_for_client_count(&saved_desk, saved_desk.session_id, 1);

    terminal_client.type_text(&format!(
        "\"{}\" actions run core:toggle-session-list\r",
        env!("CARGO_BIN_EXE_koshi")
    ));

    wait_for_screen(&terminal_client, "refused the command", |screen_text| {
        screen_text.contains("command not permitted")
    });
    assert!(!format_screen(&terminal_client).contains(LIST_TITLE_TEXT));
}

#[test]
fn moves_between_two_sessions_of_this_machine_leave_nothing_behind() {
    let mut listed_sessions = ListedSessions::start();
    listed_sessions.move_to(1, false);
    listed_sessions.move_to(0, false);
    let held_after_first_round_trip = listed_sessions.count_settled_held();

    for _ in 0..25 {
        listed_sessions.move_to(1, false);
        listed_sessions.move_to(0, false);
    }

    listed_sessions.wait_for_held(&held_after_first_round_trip);
}

#[test]
fn moves_between_this_machine_and_a_server_leave_nothing_behind() {
    let mut listed_sessions = ListedSessions::start();
    listed_sessions.move_to(1, true);
    listed_sessions.move_to(0, false);
    let held_after_first_round_trip = listed_sessions.count_settled_held();

    for _ in 0..25 {
        listed_sessions.move_to(1, true);
        listed_sessions.move_to(0, false);
    }

    listed_sessions.wait_for_held(&held_after_first_round_trip);
}

#[test]
fn cancelled_moves_leave_nothing_behind_and_no_client_on_the_target() {
    let mut listed_sessions = ListedSessions::start();
    let target_process_id = listed_sessions.second_session.session_addresses[0].process_id;
    let cancel_one_move = |listed_sessions: &mut ListedSessions| {
        let [shown_name, target_name] = listed_sessions.session_names.clone();
        find_in_session_list(&mut listed_sessions.terminal_client, &target_name);
        send_signal(target_process_id, libc::SIGSTOP);
        listed_sessions.terminal_client.type_text(ENTER_KEY);
        wait_for_screen(
            &listed_sessions.terminal_client,
            "closed the list",
            |screen_text| !screen_text.contains(LIST_TITLE_TEXT),
        );
        // Picking the session on the screen cancels the move.
        listed_sessions.terminal_client.type_text(OPEN_LIST_KEY);
        listed_sessions
            .terminal_client
            .type_text(&format!("/{shown_name}"));
        let find_text = join_wide_characters(&format!("Find: {shown_name}▏"));
        wait_for_screen(
            &listed_sessions.terminal_client,
            "found the shown session",
            |screen_text| join_wide_characters(screen_text).contains(&find_text),
        );
        listed_sessions.terminal_client.type_text(ENTER_KEY);
        wait_for_screen(
            &listed_sessions.terminal_client,
            "cancelled the move",
            |screen_text| {
                !screen_text.contains(LIST_TITLE_TEXT) && screen_text.contains("Cancelled")
            },
        );
        send_signal(target_process_id, libc::SIGCONT);
        wait_for_client_count(
            &listed_sessions.saved_desk,
            listed_sessions.session_ids[1],
            0,
        );
    };
    cancel_one_move(&mut listed_sessions);
    let held_after_first_cancel = listed_sessions.count_settled_held();

    for _ in 0..10 {
        cancel_one_move(&mut listed_sessions);
    }

    listed_sessions.wait_for_held(&held_after_first_cancel);
    assert_eq!(
        count_clients(&listed_sessions.saved_desk, listed_sessions.session_ids[0]),
        1
    );
}

#[test]
fn opening_and_closing_the_list_leaves_nothing_behind() {
    let mut listed_sessions = ListedSessions::start();
    let open_and_close = |listed_sessions: &mut ListedSessions| {
        let target_name = listed_sessions.session_names[1].clone();
        find_in_session_list(&mut listed_sessions.terminal_client, &target_name);
        // The first Alt+o closes the find with the list.
        listed_sessions.terminal_client.type_text(OPEN_LIST_KEY);
        wait_for_screen(
            &listed_sessions.terminal_client,
            "closed the list",
            |screen_text| !screen_text.contains(LIST_TITLE_TEXT),
        );
    };
    open_and_close(&mut listed_sessions);
    let held_after_first_open = listed_sessions.count_settled_held();

    for _ in 0..50 {
        open_and_close(&mut listed_sessions);
    }

    listed_sessions.wait_for_held(&held_after_first_open);
}
