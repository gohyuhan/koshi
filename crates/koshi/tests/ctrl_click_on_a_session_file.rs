//! A Ctrl+click on a file path that a pane of another machine shows, from the
//! mouse bytes of a real terminal to the session's answer and back.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. A `koshi join --remote desk` client on a pseudo
//! terminal joins it. The client's runtime directory is a plain file, so the
//! client reaches no router that shows the folder of `desk`, and the clicked
//! file ends as a warning on the client's own screen. A click on a link whose
//! text names another file ends as a question there.

mod common;

use std::path::PathBuf;
use std::thread;
use std::time::Instant;

use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_terminal::grid::state::Cell;
use tempfile::TempDir;

use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand, TERMINAL_SIZE};
use common::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access,
    resolve_runtime_directory_under_home, start_router_with_remote_access,
    write_saved_server_store, RunningRouter, RunningSessions, POLL_INTERVAL_DURATION,
    WAIT_DURATION,
};

/// The start of the warning about the clicked file, as the first row of text of
/// its toast shows it.
const CLICKED_FILE_WARNING_START: &str = if cfg!(windows) {
    "this Windows"
} else {
    "could not open"
};

/// The rows of the client's screen, from the top.
fn list_screen_rows(terminal_client: &TerminalKoshiCommand) -> Vec<String> {
    let terminal_screen = terminal_client
        .terminal_output
        .build_terminal_screen(TERMINAL_SIZE);
    let screen_grid = terminal_screen.get_terminal_state().get_active_grid();
    (0..TERMINAL_SIZE.row_count)
        .map(|row_index| {
            (0..TERMINAL_SIZE.column_count)
                .filter_map(|column_index| screen_grid.get_cell(row_index, column_index))
                .map(Cell::get_character)
                .collect()
        })
        .collect()
}

/// Wait until a row of the client's screen holds `expected_text`, and return the
/// 1-based column and row of its first character.
///
/// # Panics
/// When [`WAIT_DURATION`] passes first. The message holds the client's screen.
fn wait_for_text_on_screen(
    terminal_client: &TerminalKoshiCommand,
    expected_text: &str,
) -> (usize, usize) {
    let wait_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let screen_rows = list_screen_rows(terminal_client);
        for (row_index, screen_row) in screen_rows.iter().enumerate() {
            if let Some(byte_index) = screen_row.find(expected_text) {
                let column_index = screen_row[..byte_index].chars().count();
                return (column_index + 1, row_index + 1);
            }
        }
        assert!(
            Instant::now() < wait_deadline,
            "the client's screen never showed {expected_text:?}; it shows:\n{}",
            screen_rows.join("\n")
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// A client of the session machine `desk`, and the processes behind it.
struct DeskViewer {
    terminal_client: TerminalKoshiCommand,
    clicked_file_path: PathBuf,
    _session_processes: RunningSessions,
    _router: RunningRouter,
    _home_directory: TempDir,
}

/// Start `desk` with one session and the file `notes.txt`, and join it from a
/// client whose shell prompt shows.
fn start_desk_viewer() -> DeskViewer {
    let home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
    // The server may not act on this machine. A click asks for no permission.
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(
            home_directory.path(),
            &runtime_directory,
            "remote-server \"desk\" {\n    allow-remote-actions #false\n}\n",
        );
    let created_session = create_session(&mut router_connection);
    let session_id = created_session.session_id;
    let session_processes = RunningSessions {
        runtime_directory,
        session_addresses: vec![created_session],
    };
    let connection_token =
        grant_device_access(&mut router_connection, "viewer", TokenScope::HostWide, None);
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
    let clicked_file_path = home_directory.path().join("notes.txt");
    std::fs::write(&clicked_file_path, "").expect("the file is written");
    let terminal_client = start_terminal_koshi_command(
        home_directory.path(),
        &["join", "--remote", "desk", &session_id.to_string()],
        &[("KOSHI_RUNTIME_DIR", clicked_file_path.as_os_str())],
    );
    wait_for_text_on_screen(&terminal_client, "BASE");
    DeskViewer {
        terminal_client,
        clicked_file_path,
        _session_processes: session_processes,
        _router: router,
        _home_directory: home_directory,
    }
}

/// Press and release the left button with Ctrl on the 1-based `screen_cell`, a
/// column and a row, as SGR mouse reports.
fn send_ctrl_click(terminal_client: &mut TerminalKoshiCommand, screen_cell: (usize, usize)) {
    let (screen_column, screen_row) = screen_cell;
    terminal_client.type_text(&format!(
        "\x1b[<16;{screen_column};{screen_row}M\x1b[<16;{screen_column};{screen_row}m"
    ));
}

#[test]
fn a_ctrl_click_on_a_session_file_path_makes_the_viewer_open_it() {
    let mut desk_viewer = start_desk_viewer();
    let terminal_client = &mut desk_viewer.terminal_client;
    let printed_path = format!("{}:12:", desk_viewer.clicked_file_path.display());
    terminal_client.type_text(&format!("echo {printed_path}\r"));
    let screen_cell = wait_for_text_on_screen(terminal_client, &printed_path);

    send_ctrl_click(terminal_client, screen_cell);

    wait_for_text_on_screen(terminal_client, CLICKED_FILE_WARNING_START);
}

// A Windows viewer opens no session file and asks no question.
#[cfg(unix)]
#[test]
fn a_ctrl_click_on_a_link_with_another_name_asks_and_names_the_file() {
    let mut desk_viewer = start_desk_viewer();
    let terminal_client = &mut desk_viewer.terminal_client;
    let clicked_file_path = desk_viewer.clicked_file_path.display();
    // The typed command holds no `report.pdf`, so only its output shows one.
    terminal_client.type_text(&format!(
        "printf '\\033]8;;file://{clicked_file_path}\\033\\\\%s.pdf\\033]8;;\\033\\\\\\n' report\r"
    ));
    let screen_cell = wait_for_text_on_screen(terminal_client, "report.pdf");

    send_ctrl_click(terminal_client, screen_cell);

    wait_for_text_on_screen(terminal_client, "Open notes.txt of");
}
