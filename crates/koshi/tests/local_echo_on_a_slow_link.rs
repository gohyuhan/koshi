//! What a terminal that views a session on another machine draws for typed text
//! before the session's answer arrives.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. A `koshi join --remote` client on a pseudo terminal
//! reaches that port through a relay that delays each byte. The client's pane
//! runs a shell that prints `ready> ` and OSC 133 `B` as its prompt. A test reads
//! the client's own screen while the relay keeps back what the session sends, so
//! text that appears then was drawn by the client alone.

mod common;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use koshi_core::process::SpawnSpec;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_terminal::style::UnderlineStyle;
use tempfile::TempDir;

#[cfg(unix)]
use common::build_shell_spawn_spec;
use common::link_relay::{start_link_relay, LinkRelay};
use common::session_connection::{create_pane, wait_for_session_connection};
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand, TERMINAL_SIZE};
use common::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access,
    resolve_runtime_directory_under_home, start_router_with_remote_access,
    write_saved_server_store, RunningRouter, RunningSessions, WAIT_DURATION,
};

/// What the pane's shell prints before each line it reads.
const PROMPT: &str = "ready> ";

/// What the pane's shell prints before it reads a line it does not show.
const HIDDEN_PROMPT: &str = "Password:";

/// The delay of each direction in a test that needs no longer one: a round trip
/// of 180 ms.
const ONE_WAY_DELAY: Duration = Duration::from_millis(90);

/// How long the session waits after an input before it calls the input settled.
const SETTLE_DURATION: Duration = Duration::from_millis(50);

/// The pane's shell. It shows typed text, and reads one line per prompt:
///
/// - `password` prints [`HIDDEN_PROMPT`] and reads a line it does not show;
/// - `three-keys` shows three keys, then does the same with no Enter between them,
///   and makes the file `hidden` in `home_directory` once it shows no more keys;
/// - any other line does nothing.
#[cfg(unix)]
fn build_marked_shell_spawn_spec(home_directory: &Path) -> SpawnSpec {
    build_shell_spawn_spec(&format!(
        r#"while :; do
    printf '{PROMPT}\033]133;B\007'
    read -r line
    case "$line" in
    password)
        stty -echo; printf '{HIDDEN_PROMPT}'; read -r hidden; stty echo; echo;;
    three-keys)
        stty -icanon; dd bs=1 count=3 >/dev/null 2>&1
        stty -echo; printf '\n{HIDDEN_PROMPT}'; : > '{}/hidden'
        read -r hidden; stty echo icanon; echo;;
    esac
done"#,
        home_directory.display()
    ))
}

/// The pane's shell: PowerShell, with the same prompt and the same two words.
#[cfg(windows)]
fn build_marked_shell_spawn_spec(home_directory: &Path) -> SpawnSpec {
    use koshi_core::process::ShellKind;

    let shell_script = format!(
        r#"function prompt {{ "{PROMPT}$([char]27)]133;B$([char]7)" }}
function Read-HiddenLine {{
    Write-Host -NoNewline '{HIDDEN_PROMPT}'
    New-Item -ItemType File -Force '{}\hidden' | Out-Null
    while ([Console]::ReadKey($true).Key -ne 'Enter') {{ }}
    Write-Host
}}
function password {{ Read-HiddenLine }}
function three-keys {{
    1..3 | ForEach-Object {{ Write-Host -NoNewline ([Console]::ReadKey($true).KeyChar) }}
    Write-Host
    Read-HiddenLine
}}"#,
        home_directory.display()
    );
    let program = std::path::PathBuf::from("powershell.exe");
    SpawnSpec {
        environment_variable_removals: Default::default(),
        shell_kind: ShellKind::from_program(&program),
        program,
        arguments: [
            "-NoLogo",
            "-NoProfile",
            "-NoExit",
            "-Command",
            &shell_script,
        ]
        .map(str::to_string)
        .to_vec(),
        working_directory: None,
        environment_variables: Default::default(),
    }
}

/// A client whose pane runs the marked shell, behind a relay. The fields drop
/// in this order: the client, the relay, the session, the router, the home.
struct SlowLink {
    terminal_client: TerminalKoshiCommand,
    link_relay: LinkRelay,
    one_way_delay: Duration,
    _session_processes: RunningSessions,
    _router: RunningRouter,
    home_directory: TempDir,
}

impl SlowLink {
    /// Attach a client whose `koshi.kdl` holds `local_echo_line`, and wait for the
    /// shell's third prompt.
    fn start(one_way_delay: Duration, local_echo_line: &str) -> Self {
        let home_directory = build_short_test_directory();
        let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
        let (router, mut router_connection, listener_address, certificate_fingerprint) =
            start_router_with_remote_access(
                home_directory.path(),
                &runtime_directory,
                local_echo_line,
            );
        let created_session = create_session(&mut router_connection);
        let session_id = created_session.session_id;
        let session_processes = RunningSessions {
            runtime_directory: runtime_directory.clone(),
            session_addresses: vec![created_session],
        };
        let connection_token =
            grant_device_access(&mut router_connection, "viewer", TokenScope::HostWide, None);
        let link_relay = start_link_relay(listener_address, one_way_delay);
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
        let terminal_client = start_terminal_koshi_command(
            home_directory.path(),
            &["join", "--remote", "desk", &session_id.to_string()],
            &[],
        );
        let attach_deadline = Instant::now() + WAIT_DURATION;
        let client_id = loop {
            let session_overview = koshi_link::discovery::fetch_session_overview(
                &runtime_directory,
                None,
                session_id,
                None,
                None,
            )
            .expect("the session server describes itself");
            if let Some(client_discovery) = session_overview.clients.first() {
                break client_discovery.client_id;
            }
            assert!(Instant::now() < attach_deadline, "no client attached");
            thread::sleep(Duration::from_millis(20));
        };
        let (mut control_connection, _) =
            wait_for_session_connection(&runtime_directory, session_id);
        create_pane(
            &mut control_connection,
            session_id,
            client_id,
            Some(build_marked_shell_spawn_spec(home_directory.path())),
        );
        let mut slow_link = SlowLink {
            terminal_client,
            link_relay,
            one_way_delay,
            _session_processes: session_processes,
            _router: router,
            home_directory,
        };
        slow_link.wait_for_line_after(PROMPT, "");
        slow_link.wait_until_settled();
        for _ in 0..2 {
            slow_link.terminal_client.type_text("\r");
            slow_link.wait_until_settled();
        }
        slow_link
    }

    /// Wait until every typed key is settled, and the client read the frame that
    /// says so.
    fn wait_until_settled(&self) {
        thread::sleep(self.one_way_delay * 2 + SETTLE_DURATION + Duration::from_millis(600));
    }

    /// The text after the last `prompt_text` on the client's screen, up to the
    /// pane's border and without trailing blanks, and whether its first character
    /// is underlined. `None` while no row shows `prompt_text`.
    fn find_line_after(&self, prompt_text: &str) -> Option<(String, bool)> {
        let terminal_screen = self
            .terminal_client
            .terminal_output
            .build_terminal_screen(TERMINAL_SIZE);
        let screen_grid = terminal_screen.get_terminal_state().get_active_grid();
        (0..TERMINAL_SIZE.row_count).rev().find_map(|row_index| {
            let row_cells: Vec<_> = (0..TERMINAL_SIZE.column_count)
                .filter_map(|column_index| screen_grid.get_cell(row_index, column_index))
                .collect();
            let row_characters: Vec<char> =
                row_cells.iter().map(|cell| cell.get_character()).collect();
            let prompt_characters: Vec<char> = prompt_text.chars().collect();
            let prompt_column = row_characters
                .windows(prompt_characters.len())
                .rposition(|window| window == prompt_characters)?;
            let line_column = prompt_column + prompt_characters.len();
            let line_text: String = row_characters[line_column..]
                .iter()
                .take_while(|character| **character != '│')
                .collect();
            let is_underlined = row_cells[line_column]
                .get_style()
                .get_attributes()
                .get_underline_style()
                != UnderlineStyle::None;
            Some((line_text.trim_end().to_string(), is_underlined))
        })
    }

    /// Whether a row of the client's screen holds `expected_text`.
    fn is_text_on_screen(&self, expected_text: &str) -> bool {
        self.find_line_after(expected_text).is_some()
    }

    /// Wait until the client's screen shows `line_text` after the last
    /// `prompt_text`, and give back whether it is underlined.
    fn wait_for_line_after(&self, prompt_text: &str, line_text: &str) -> bool {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            let shown_line = self.find_line_after(prompt_text);
            if let Some((shown_text, is_underlined)) = &shown_line {
                if shown_text == line_text {
                    return *is_underlined;
                }
            }
            assert!(
                Instant::now() < wait_deadline,
                "the screen never showed {line_text:?} after {prompt_text:?}; it shows {shown_line:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn typed_text_shows_underlined_while_the_answer_of_the_session_is_away() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.link_relay.hold_client_bytes();

    slow_link.terminal_client.type_text("ls");

    assert!(slow_link.wait_for_line_after(PROMPT, "ls"));
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_until_settled();
    assert_eq!(
        slow_link.find_line_after(PROMPT),
        Some(("ls".to_string(), false))
    );
}

#[test]
fn typed_text_is_underlined_once_the_answer_of_the_session_is_late() {
    let mut slow_link = SlowLink::start(Duration::from_millis(30), "");
    slow_link.link_relay.hold_client_bytes();
    slow_link.terminal_client.type_text("ls");
    slow_link.wait_for_line_after(PROMPT, "ls");

    thread::sleep(Duration::from_secs(2));

    assert_eq!(
        slow_link.find_line_after(PROMPT),
        Some(("ls".to_string(), true))
    );
}

#[test]
fn a_link_that_drops_clears_the_typed_text_and_the_next_link_draws_it_again() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.link_relay.hold_client_bytes();
    slow_link.terminal_client.type_text("ls");
    slow_link.wait_for_line_after(PROMPT, "ls");
    slow_link.wait_until_settled();

    slow_link.link_relay.cut_every_connection();

    slow_link.wait_for_line_after(PROMPT, "");
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_for_line_after(PROMPT, "ls");
    slow_link.wait_until_settled();
    for _ in 0..2 {
        slow_link.terminal_client.type_text("\r");
        slow_link.wait_until_settled();
    }
    slow_link.link_relay.hold_client_bytes();
    slow_link.terminal_client.type_text("pwd");
    slow_link.wait_for_line_after(PROMPT, "pwd");
}

#[test]
fn with_local_echo_never_typed_text_waits_for_the_answer_of_the_session() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "local-echo \"never\"\n");
    slow_link.link_relay.hold_client_bytes();

    slow_link.terminal_client.type_text("ls");

    slow_link.wait_until_settled();
    assert_eq!(
        slow_link.find_line_after(PROMPT),
        Some((String::new(), false))
    );
    slow_link.link_relay.release_client_bytes();
    assert!(!slow_link.wait_for_line_after(PROMPT, "ls"));
}

#[test]
fn a_password_typed_at_a_hidden_line_never_shows() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.terminal_client.type_text("password\r");
    slow_link.wait_for_line_after(HIDDEN_PROMPT, "");
    slow_link.wait_until_settled();
    slow_link.link_relay.hold_client_bytes();

    slow_link.terminal_client.type_text("hunter2");

    slow_link.wait_until_settled();
    assert_eq!(
        slow_link.find_line_after(HIDDEN_PROMPT),
        Some((String::new(), false))
    );
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_until_settled();
    assert_eq!(
        slow_link.find_line_after(HIDDEN_PROMPT),
        Some((String::new(), false))
    );
}

/// The program hides typed text right after a key that it showed, and the text
/// goes up before the frame that says so comes back.
#[test]
fn text_hidden_with_no_key_before_it_shows_for_one_round_trip_and_50_ms_at_most() {
    let one_way_delay = Duration::from_millis(400);
    let mut slow_link = SlowLink::start(one_way_delay, "");
    slow_link.terminal_client.type_text("three-keys\r");
    slow_link.wait_until_settled();
    for shown_key in ["a", "b"] {
        slow_link.terminal_client.type_text(shown_key);
        slow_link.wait_until_settled();
    }
    slow_link.terminal_client.type_text("y");
    let hidden_path = slow_link.home_directory.path().join("hidden");
    let hide_deadline = Instant::now() + WAIT_DURATION;
    while !hidden_path.exists() {
        assert!(Instant::now() < hide_deadline, "the program hid nothing");
        thread::sleep(Duration::from_millis(2));
    }

    let typed_at = Instant::now();
    slow_link.terminal_client.type_text("pw");
    let wait_for_typed_text = |should_show: bool| {
        while slow_link.is_text_on_screen("abypw") != should_show {
            assert!(
                typed_at.elapsed() < WAIT_DURATION,
                "the typed text shows: {}",
                !should_show
            );
            thread::sleep(Duration::from_millis(5));
        }
        typed_at.elapsed()
    };
    let shown_after = wait_for_typed_text(true);
    let cleared_after = wait_for_typed_text(false);

    let longest_drawn_duration = one_way_delay * 2 + SETTLE_DURATION;
    println!("shown after {shown_after:?}, cleared after {cleared_after:?}");
    assert!(shown_after < one_way_delay);
    assert!(
        cleared_after < longest_drawn_duration + Duration::from_millis(500),
        "the typed text showed for {cleared_after:?}"
    );
    slow_link.wait_for_line_after(HIDDEN_PROMPT, "");
}
