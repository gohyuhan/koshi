//! Which terminal a `koshi` command acts for, from real terminals and scripts
//! against a real router and session server.
//!
//! A script opens a tab and runs a command in a session with no terminal, on
//! the machine that runs the session and with `--remote desk`. A command typed
//! in a pane that three terminals show acts for the terminal that typed it.

mod common;

use std::path::Path;
use std::thread;
use std::time::Instant;

use koshi_core::command::CliExitCode;
use koshi_core::discovery::SessionOverview;
use koshi_core::ids::{ClientId, LayoutAreaId, TabId};
use koshi_ipc::remote_tokens::TokenScope;

use common::saved_desk::{format_screen, SavedDesk};
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    resolve_runtime_directory_under_home, run_koshi_under_home, KoshiRunOutput,
    POLL_INTERVAL_DURATION, WAIT_DURATION,
};

/// What the session of `saved_desk` reports about itself.
fn read_session_overview(saved_desk: &SavedDesk) -> SessionOverview {
    koshi_link::discovery::fetch_session_overview(
        &resolve_runtime_directory_under_home(saved_desk.home_directory.path()),
        None,
        saved_desk.session_id,
        None,
        None,
    )
    .expect("the session server describes itself")
}

/// Poll the session's overview until `is_expected_overview` holds, and return
/// that overview.
///
/// # Panics
/// When [`WAIT_DURATION`] passes first. The message names `expectation`.
fn wait_for_session_overview(
    saved_desk: &SavedDesk,
    expectation: &str,
    is_expected_overview: impl Fn(&SessionOverview) -> bool,
) -> SessionOverview {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let session_overview = read_session_overview(saved_desk);
        if is_expected_overview(&session_overview) {
            return session_overview;
        }
        assert!(
            Instant::now() < wait_deadline,
            "the session never {expectation}: {session_overview:?}"
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// The tab the client `client_id` views, or `None` when it is not attached.
fn find_viewed_tab_id(session_overview: &SessionOverview, client_id: ClientId) -> Option<TabId> {
    session_overview
        .clients
        .iter()
        .find(|client| client.client_id == client_id)
        .map(|client| client.active_tab_id)
}

/// Join the session on a pseudo terminal with `koshi join <arguments>`, and
/// return the terminal with the id of its client.
fn join_session(saved_desk: &SavedDesk, arguments: &[&str]) -> (TerminalKoshiCommand, ClientId) {
    let known_client_ids: Vec<ClientId> = read_session_overview(saved_desk)
        .clients
        .iter()
        .map(|client| client.client_id)
        .collect();
    let session_argument = saved_desk.session_id.to_string();
    let mut join_arguments = vec!["join", session_argument.as_str()];
    join_arguments.extend(arguments);
    let terminal_client =
        start_terminal_koshi_command(saved_desk.home_directory.path(), &join_arguments, &[]);
    let session_overview =
        wait_for_session_overview(saved_desk, "took the new terminal", |session_overview| {
            session_overview.clients.len() == known_client_ids.len() + 1
        });
    let client_id = session_overview
        .clients
        .iter()
        .map(|client| client.client_id)
        .find(|client_id| !known_client_ids.contains(client_id))
        .expect("the new terminal is attached");
    (terminal_client, client_id)
}

/// Type `koshi <command_text>` and Enter in the terminal.
fn type_koshi_command(terminal_client: &mut TerminalKoshiCommand, command_text: &str) {
    terminal_client.type_text(&format!(
        "\"{}\" {command_text}\r",
        env!("CARGO_BIN_EXE_koshi")
    ));
}

/// The arguments of a command that writes the file `marker_path`.
fn build_marker_command_arguments(marker_path: &Path) -> Vec<String> {
    let shell_arguments = if cfg!(windows) {
        ["cmd", "/c"]
    } else {
        ["sh", "-c"]
    };
    let write_marker_command = format!("echo done> {}", marker_path.display());
    shell_arguments
        .map(str::to_string)
        .into_iter()
        .chain([write_marker_command])
        .collect()
}

#[test]
fn a_script_opens_a_tab_and_runs_a_command_in_a_session_with_no_terminal() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let home_directory = saved_desk.home_directory.path();
    let session_argument = saved_desk.session_id.to_string();
    let first_session_overview = read_session_overview(&saved_desk);
    assert_eq!(first_session_overview.clients, Vec::new());
    assert_eq!(first_session_overview.tabs.len(), 1);

    for (run_index, server_arguments) in
        [&[][..], &["--remote", "desk"][..]].into_iter().enumerate()
    {
        let mut new_tab_arguments = vec!["new-tab", "--session", session_argument.as_str()];
        new_tab_arguments.extend(server_arguments);
        let new_tab_output = run_koshi_under_home(home_directory, &new_tab_arguments);
        let session_overview = read_session_overview(&saved_desk);
        assert_eq!(session_overview.tabs.len(), 2 + run_index);
        let new_tab_id = session_overview.tabs[1 + run_index].tab_id;
        let new_pane_id = session_overview
            .panes
            .iter()
            .find(|pane| pane.layout_area_id == LayoutAreaId::Tab(new_tab_id))
            .expect("the new tab holds a pane")
            .pane_id;
        assert_eq!(
            new_tab_output,
            KoshiRunOutput {
                standard_output: format!("[TAB ID]: {new_tab_id}\n[PANE ID]: {new_pane_id}\n"),
                standard_error: String::new(),
                exit_code: Some(0),
            },
            "koshi {}",
            new_tab_arguments.join(" ")
        );

        let marker_path = home_directory.join(format!("marker-{run_index}"));
        let marker_command_arguments = build_marker_command_arguments(&marker_path);
        let mut run_arguments = vec!["run", "--session", session_argument.as_str()];
        run_arguments.extend(server_arguments);
        run_arguments.push("--");
        run_arguments.extend(marker_command_arguments.iter().map(String::as_str));
        let run_output = run_koshi_under_home(home_directory, &run_arguments);
        assert_eq!(
            (run_output.standard_error.as_str(), run_output.exit_code),
            ("", Some(0)),
            "koshi {}",
            run_arguments.join(" ")
        );
        let marker_deadline = Instant::now() + WAIT_DURATION;
        while !marker_path.exists() {
            assert!(
                Instant::now() < marker_deadline,
                "koshi {} never ran its command",
                run_arguments.join(" ")
            );
            thread::sleep(POLL_INTERVAL_DURATION);
        }
    }

    // A command that only changes a view needs a terminal, and says so.
    let next_tab_output = run_koshi_under_home(home_directory, &["next-tab"]);
    assert_eq!(next_tab_output.standard_output, "");
    assert!(
        next_tab_output
            .standard_error
            .contains("the command acts on an attached terminal. Attach one first"),
        "{}",
        next_tab_output.standard_error
    );
    assert_eq!(
        next_tab_output.exit_code,
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
}

#[test]
fn a_command_typed_in_a_shared_pane_acts_for_the_terminal_that_typed_it() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let (mut alice_terminal, alice_client_id) = join_session(&saved_desk, &["--remote", "desk"]);
    let (mut bob_terminal, bob_client_id) = join_session(&saved_desk, &[]);
    let (mut carol_terminal, carol_client_id) = join_session(&saved_desk, &[]);
    let first_tab_id = read_session_overview(&saved_desk).tabs[0].tab_id;
    let ready_deadline = Instant::now() + WAIT_DURATION;
    while !format_screen(&bob_terminal).contains("PANE-READY") {
        assert!(Instant::now() < ready_deadline, "the pane never took input");
        bob_terminal.type_text("echo PANE-READY\r");
        thread::sleep(POLL_INTERVAL_DURATION * 20);
    }

    type_koshi_command(&mut bob_terminal, "new-tab");
    let two_tab_overview =
        wait_for_session_overview(&saved_desk, "opened a tab", |session_overview| {
            session_overview.tabs.len() == 2
        });
    let second_tab_id = two_tab_overview.tabs[1].tab_id;
    assert_eq!(
        [alice_client_id, bob_client_id, carol_client_id]
            .map(|client_id| find_viewed_tab_id(&two_tab_overview, client_id)),
        [first_tab_id, second_tab_id, first_tab_id].map(Some)
    );

    type_koshi_command(&mut alice_terminal, "next-tab");
    let alice_moved_overview =
        wait_for_session_overview(&saved_desk, "moved a view", |session_overview| {
            find_viewed_tab_id(session_overview, alice_client_id) != Some(first_tab_id)
        });
    assert_eq!(
        [alice_client_id, bob_client_id, carol_client_id]
            .map(|client_id| find_viewed_tab_id(&alice_moved_overview, client_id)),
        [second_tab_id, second_tab_id, first_tab_id].map(Some)
    );

    type_koshi_command(&mut carol_terminal, "detach");
    let carol_left_overview =
        wait_for_session_overview(&saved_desk, "let a terminal go", |session_overview| {
            session_overview.clients.len() == 2
        });
    assert_eq!(
        [alice_client_id, bob_client_id, carol_client_id]
            .map(|client_id| find_viewed_tab_id(&carol_left_overview, client_id)),
        [Some(second_tab_id), Some(second_tab_id), None]
    );
    assert!(carol_terminal.wait_for_exit().success());
}
