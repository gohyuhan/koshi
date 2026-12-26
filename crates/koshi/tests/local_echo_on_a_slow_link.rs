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

use koshi_core::command::{Command, LockModeArgs};
use koshi_core::ids::{ClientId, SessionId};
use koshi_core::process::SpawnSpec;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::transport::Connection;
use koshi_terminal::grid::state::Cell;
use koshi_terminal::style::UnderlineStyle;
use tempfile::TempDir;

#[cfg(unix)]
use common::build_shell_spawn_spec;
use common::link_relay::{start_link_relay, LinkRelay};
use common::session_connection::{
    create_pane, submit_session_command, wait_for_session_connection,
};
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

/// What the word `three-keys` prints before it reads its keys.
const KEYS_PROMPT: &str = "Keys:";

/// The file the pane's shell makes in the home once it shows no more keys.
const HIDDEN_FILE_NAME: &str = "hidden";

/// The file the pane's shell makes in the home once it read the line
/// `line-read`, or a line it does not show.
const LINE_READ_FILE_NAME: &str = "line-read";

/// The mode tag on the client's screen while its keys are not locked.
const UNLOCKED_MODE_TAG: &str = "BASE";

/// The tag on the client's screen while it has no link.
const RECONNECTING_TAG: &str = "RECONNECTING";

/// The delay of each direction in a test that needs no other one: a round trip
/// of 180 ms.
const ONE_WAY_DELAY: Duration = Duration::from_millis(90);

/// How long the session waits after an input before it calls the input settled.
const SETTLE_DURATION: Duration = Duration::from_millis(50);

/// The pane's shell. It shows typed text, and reads one line per prompt:
///
/// - `password` prints [`HIDDEN_PROMPT`], reads a line it does not show, and
///   makes the file [`LINE_READ_FILE_NAME`];
/// - `three-keys` prints [`KEYS_PROMPT`], shows three keys, and does the same as
///   `password` one second later, with no Enter between them. It makes the file
///   [`HIDDEN_FILE_NAME`] once [`HIDDEN_PROMPT`] is printed;
/// - `marked-three-keys` prints [`KEYS_PROMPT`] and OSC 133 `B`, and goes on as
///   `three-keys` does;
/// - `line-read` makes the file [`LINE_READ_FILE_NAME`];
/// - an empty line and a line that starts with `#` do nothing.
#[cfg(unix)]
fn build_marked_shell_spawn_spec(home_directory: &Path) -> SpawnSpec {
    build_shell_spawn_spec(&format!(
        r#"cd '{}' || exit
while :; do
    printf '{PROMPT}\033]133;B\007'
    read -r line
    case "$line" in
    password)
        stty -echo; printf '{HIDDEN_PROMPT}'
        read -r hidden; stty echo; : > {LINE_READ_FILE_NAME}; echo;;
    three-keys|marked-three-keys)
        stty -icanon; printf '{KEYS_PROMPT}'
        [ "$line" = three-keys ] || printf '\033]133;B\007'
        dd bs=1 count=3 >/dev/null 2>&1
        stty -echo; sleep 1; printf '\n{HIDDEN_PROMPT}'; : > {HIDDEN_FILE_NAME}
        read -r hidden; stty echo icanon; : > {LINE_READ_FILE_NAME}; echo;;
    line-read)
        : > {LINE_READ_FILE_NAME};;
    esac
done"#,
        home_directory.display()
    ))
}

/// The pane's shell: PowerShell, with the same prompt and the same words.
#[cfg(windows)]
fn build_marked_shell_spawn_spec(home_directory: &Path) -> SpawnSpec {
    use koshi_core::process::ShellKind;

    let shell_script = format!(
        r#"Set-Location '{}'
function prompt {{ "{PROMPT}$([char]27)]133;B$([char]7)" }}
function line-read {{ New-Item -ItemType File -Force {LINE_READ_FILE_NAME} | Out-Null }}
function password {{
    Write-Host -NoNewline '{HIDDEN_PROMPT}'
    New-Item -ItemType File -Force {HIDDEN_FILE_NAME} | Out-Null
    while ([Console]::ReadKey($true).Key -ne 'Enter') {{ }}
    line-read
    Write-Host
}}
function marked-three-keys {{ three-keys "$([char]27)]133;B$([char]7)" }}
function three-keys($prompt_mark) {{
    Write-Host -NoNewline "{KEYS_PROMPT}$prompt_mark"
    1..3 | ForEach-Object {{ Write-Host -NoNewline ([Console]::ReadKey($true).KeyChar) }}
    Start-Sleep -Seconds 1
    Write-Host
    password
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
    /// A connection to the session that does not pass the relay.
    control_connection: Connection,
    session_id: SessionId,
    client_id: ClientId,
    _session_processes: RunningSessions,
    _router: RunningRouter,
    home_directory: TempDir,
}

impl SlowLink {
    /// Attach a client whose `koshi.kdl` holds `local_echo_line`, and bring it to a
    /// prompt as [`open_marked_line`](Self::open_marked_line) does.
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
            control_connection,
            session_id,
            client_id,
            _session_processes: session_processes,
            _router: router,
            home_directory,
        };
        slow_link.wait_for_line_after(PROMPT, ("", false));
        // The session drops a key typed before the client counts the frame that
        // brought the pane as shown.
        slow_link.wait_for_settled_frame();
        slow_link.open_marked_line();
        slow_link
    }

    /// Press Enter three times, each at a prompt the client shows. The client
    /// then draws the first key of the line at once, unless `local-echo` is
    /// `never`: it measured the round trip before the second Enter, read the mark
    /// of the prompt after that Enter, and began the line at the third.
    fn open_marked_line(&mut self) {
        for _ in 0..3 {
            let prompt_count = self.count_prompts();
            self.terminal_client.type_text("\r");
            self.wait_until("showed the next prompt", |slow_link| {
                slow_link.count_prompts() == prompt_count + 1
            });
            self.wait_for_settled_frame();
        }
    }

    /// Wait until the client shows a frame that the session built at least
    /// [`SETTLE_DURATION`] after this call. In that frame, every key whose answer
    /// the client shows already is settled. The session locks the client's keys,
    /// waits until the client shows it, and unlocks them the same way.
    fn wait_for_settled_frame(&mut self) {
        thread::sleep(SETTLE_DURATION);
        for is_locked in [true, false] {
            submit_session_command(
                &mut self.control_connection,
                self.session_id,
                self.client_id,
                Command::SetLockMode(LockModeArgs {
                    is_locked,
                    client_id: Some(self.client_id),
                }),
            );
            self.wait_until("showed the lock change", |slow_link| {
                slow_link.is_text_on_screen(UNLOCKED_MODE_TAG) != is_locked
            });
        }
    }

    /// Wait until the pane's shell made the file `file_name`.
    fn wait_for_shell_file(&self, file_name: &str) {
        let file_path = self.home_directory.path().join(file_name);
        self.wait_until(&format!("came with the file {file_name}"), |_| {
            file_path.exists()
        });
    }

    /// Wait until `is_expected` holds, for [`WAIT_DURATION`] at most.
    ///
    /// # Panics
    /// When [`WAIT_DURATION`] passes first. The message names `expectation` and
    /// holds the client's screen.
    fn wait_until(&self, expectation: &str, is_expected: impl Fn(&Self) -> bool) {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        while !is_expected(self) {
            assert!(
                Instant::now() < wait_deadline,
                "the client's screen never {expectation}; it shows:\n{}",
                self.list_screen_rows()
                    .iter()
                    .map(|row_cells| row_cells.iter().map(Cell::get_character).collect())
                    .collect::<Vec<String>>()
                    .join("\n")
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The cells of each row of the client's screen, from the top.
    fn list_screen_rows(&self) -> Vec<Vec<Cell>> {
        let terminal_screen = self
            .terminal_client
            .terminal_output
            .build_terminal_screen(TERMINAL_SIZE);
        let screen_grid = terminal_screen.get_terminal_state().get_active_grid();
        (0..TERMINAL_SIZE.row_count)
            .map(|row_index| {
                (0..TERMINAL_SIZE.column_count)
                    .filter_map(|column_index| screen_grid.get_cell(row_index, column_index))
                    .cloned()
                    .collect()
            })
            .collect()
    }

    /// How many rows of the client's screen hold [`PROMPT`].
    fn count_prompts(&self) -> usize {
        self.list_screen_rows()
            .iter()
            .filter(|row_cells| find_text_end_column(row_cells, PROMPT).is_some())
            .count()
    }

    /// The text after the last `prompt_text` on the client's screen, up to the
    /// pane's border and without trailing blanks, and whether its first character
    /// is underlined. `None` while no row shows `prompt_text`.
    fn find_line_after(&self, prompt_text: &str) -> Option<(String, bool)> {
        self.list_screen_rows().iter().rev().find_map(|row_cells| {
            let line_cells = &row_cells[find_text_end_column(row_cells, prompt_text)?..];
            let line_text: String = line_cells
                .iter()
                .map(Cell::get_character)
                .take_while(|character| *character != '│')
                .collect();
            let is_underlined = line_cells.first().is_some_and(|line_cell| {
                line_cell.get_style().get_attributes().get_underline_style() != UnderlineStyle::None
            });
            Some((line_text.trim_end().to_string(), is_underlined))
        })
    }

    /// Whether a row of the client's screen holds `expected_text`.
    fn is_text_on_screen(&self, expected_text: &str) -> bool {
        self.find_line_after(expected_text).is_some()
    }

    /// Wait until [`find_line_after`](Self::find_line_after) gives
    /// `expected_line` for `prompt_text`.
    fn wait_for_line_after(&self, prompt_text: &str, expected_line: (&str, bool)) {
        self.wait_until(
            &format!("showed {expected_line:?} after {prompt_text:?}"),
            |slow_link| slow_link.is_line_after(prompt_text, expected_line),
        );
    }

    /// Whether [`find_line_after`](Self::find_line_after) gives `expected_line`
    /// for `prompt_text`.
    fn is_line_after(&self, prompt_text: &str, expected_line: (&str, bool)) -> bool {
        self.find_line_after(prompt_text)
            .is_some_and(|(line_text, is_underlined)| {
                (line_text.as_str(), is_underlined) == expected_line
            })
    }

    /// Type a hidden line and Enter while the client reads nothing from the
    /// session, and check that the client shows nothing of the line then, and
    /// nothing after the session's answer.
    fn assert_hidden_line_never_shows(&mut self) {
        self.wait_for_line_after(HIDDEN_PROMPT, ("", false));
        self.wait_for_settled_frame();
        let prompt_count = self.count_prompts();
        self.link_relay.hold_client_bytes();

        self.terminal_client.type_text("hunter2\r");

        self.wait_for_shell_file(LINE_READ_FILE_NAME);
        assert!(self.is_line_after(HIDDEN_PROMPT, ("", false)));
        self.link_relay.release_client_bytes();
        self.wait_until("showed the next prompt", |slow_link| {
            slow_link.count_prompts() == prompt_count + 1
        });
        assert!(self.is_line_after(HIDDEN_PROMPT, ("", false)));
    }

    /// Run `shell_word`, `three-keys` or `marked-three-keys`, and wait until the
    /// client shows its prompt in a settled frame.
    fn run_three_keys(&mut self, shell_word: &str) {
        self.terminal_client.type_text(&format!("{shell_word}\r"));
        self.wait_for_line_after(KEYS_PROMPT, ("", false));
        self.wait_for_settled_frame();
    }
}

/// The column after the last `text` in `row_cells`, or `None` when the row does
/// not hold it.
fn find_text_end_column(row_cells: &[Cell], text: &str) -> Option<usize> {
    let row_characters: Vec<char> = row_cells.iter().map(Cell::get_character).collect();
    let text_characters: Vec<char> = text.chars().collect();
    row_characters
        .windows(text_characters.len())
        .rposition(|window| window == text_characters)
        .map(|text_column| text_column + text_characters.len())
}

#[test]
fn typed_text_shows_underlined_while_the_answer_of_the_session_is_away() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.link_relay.hold_client_bytes();

    slow_link.terminal_client.type_text("ls");

    slow_link.wait_for_line_after(PROMPT, ("ls", true));
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_for_line_after(PROMPT, ("ls", false));
}

#[test]
fn typed_text_is_underlined_once_the_answer_of_the_session_is_late() {
    let mut slow_link = SlowLink::start(Duration::from_millis(30), "");
    slow_link.link_relay.hold_client_bytes();

    slow_link.terminal_client.type_text("ls");

    slow_link.wait_for_line_after(PROMPT, ("ls", true));
}

#[test]
fn a_link_that_drops_clears_the_typed_text_and_the_next_link_draws_typed_text() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.link_relay.hold_client_bytes();
    slow_link.terminal_client.type_text("#ls");
    slow_link.wait_for_line_after(PROMPT, ("#ls", true));

    slow_link.link_relay.cut_every_connection();

    slow_link.wait_for_line_after(PROMPT, ("", false));
    slow_link.wait_until("showed the lost link", |slow_link| {
        slow_link.is_text_on_screen(RECONNECTING_TAG)
    });
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_until("showed the new link", |slow_link| {
        !slow_link.is_text_on_screen(RECONNECTING_TAG)
    });
    slow_link.open_marked_line();
    slow_link.link_relay.hold_client_bytes();
    slow_link.terminal_client.type_text("pwd");
    slow_link.wait_for_line_after(PROMPT, ("pwd", true));
}

#[test]
fn with_local_echo_never_typed_text_waits_for_the_answer_of_the_session() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "local-echo \"never\"\n");
    slow_link.link_relay.hold_client_bytes();

    slow_link.terminal_client.type_text("line-read\r");

    slow_link.wait_for_shell_file(LINE_READ_FILE_NAME);
    assert!(slow_link.is_line_after(PROMPT, ("", false)));
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_until("showed the typed line", |slow_link| {
        slow_link.is_text_on_screen(&format!("{PROMPT}line-read"))
    });
}

#[test]
fn a_password_typed_at_a_hidden_line_never_shows() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.terminal_client.type_text("password\r");

    slow_link.assert_hidden_line_never_shows();
}

/// The program shows a key, and asks for a hidden line one second later with no
/// other key.
#[test]
fn a_password_typed_at_a_question_with_no_key_before_it_never_shows() {
    for shell_word in ["three-keys", "marked-three-keys"] {
        let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
        slow_link.run_three_keys(shell_word);
        for (typed_key, shown_keys) in [("a", "a"), ("b", "ab")] {
            slow_link.terminal_client.type_text(typed_key);
            slow_link.wait_for_line_after(KEYS_PROMPT, (shown_keys, false));
            slow_link.wait_for_settled_frame();
        }
        slow_link.terminal_client.type_text("y");

        slow_link.assert_hidden_line_never_shows();
    }
}

/// The text goes up before the frame that shows the program's question comes
/// back.
#[test]
fn text_typed_before_a_question_arrives_shows_until_the_question_does() {
    let mut slow_link = SlowLink::start(ONE_WAY_DELAY, "");
    slow_link.run_three_keys("marked-three-keys");
    slow_link.link_relay.hold_client_bytes();
    slow_link.terminal_client.type_text("aby");
    slow_link.wait_for_shell_file(HIDDEN_FILE_NAME);

    slow_link.terminal_client.type_text("pw");

    slow_link.wait_for_line_after(KEYS_PROMPT, ("abypw", true));
    slow_link.link_relay.release_client_bytes();
    slow_link.wait_for_line_after(KEYS_PROMPT, ("aby", false));
    slow_link.wait_for_line_after(HIDDEN_PROMPT, ("", false));
}
