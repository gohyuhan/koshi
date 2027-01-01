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

/// The mode tag on the client's screen while its keys are locked.
const LOCKED_MODE_TAG: &str = "LOCK";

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
/// - `flood` prints `y` lines until Ctrl+C;
/// - an empty line and a line that starts with `#` do nothing.
#[cfg(unix)]
fn build_marked_shell_spawn_spec(home_directory: &Path) -> SpawnSpec {
    build_shell_spawn_spec(&format!(
        r#"cd '{}' || exit
trap : INT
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
    flood)
        yes;;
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
                slow_link.is_text_on_screen(LOCKED_MODE_TAG) == is_locked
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

/// Measurements on a release build. Each prints its numbers. Run one with
/// `cargo test --release -p koshi --test local_echo_on_a_slow_link -- --ignored --nocapture <name>`.
#[cfg(unix)]
mod measurements {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::process::Command;

    use koshi_terminal::engine::TerminalEngine;

    use super::*;

    /// The times of one measurement, printed as median and worst.
    fn print_times(setup: &str, mut times: Vec<Duration>) {
        times.sort_unstable();
        eprintln!(
            "{setup}: median {:?}, worst {:?}, {} samples",
            times[times.len() / 2],
            times[times.len() - 1],
            times.len()
        );
    }

    /// The time from each of `key_count` keys to its character on the screen.
    fn time_keys(
        slow_link: &mut SlowLink,
        round_trip: Duration,
        key_count: usize,
    ) -> Vec<Duration> {
        let mut typed_text = String::new();
        ('a'..='z')
            .cycle()
            .take(key_count)
            .map(|character| {
                typed_text.push(character);
                let started_at = Instant::now();
                slow_link.terminal_client.type_text(&character.to_string());
                while slow_link
                    .find_line_after(PROMPT)
                    .is_none_or(|(line_text, _)| line_text != typed_text)
                {
                    assert!(
                        started_at.elapsed() < WAIT_DURATION,
                        "{typed_text} never showed"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                let key_time = started_at.elapsed();
                thread::sleep(round_trip + SETTLE_DURATION * 2);
                key_time
            })
            .collect()
    }

    #[test]
    #[ignore = "a measurement"]
    fn keystroke_to_glyph_time() {
        for round_trip_ms in [0, 50, 180] {
            let round_trip = Duration::from_millis(round_trip_ms);
            for (predictions, local_echo_line) in [("on", ""), ("off", "local-echo \"never\"\n")] {
                for run in 1..=3 {
                    let mut slow_link = SlowLink::start(round_trip / 2, local_echo_line);
                    // The toast of the attach covers part of the line and withdraws in this wait.
                    thread::sleep(Duration::from_secs(8));
                    let times = time_keys(&mut slow_link, round_trip, 20);
                    print_times(
                        &format!(
                            "round trip {round_trip_ms} ms, predictions {predictions}, run {run}"
                        ),
                        times,
                    );
                }
            }
        }
    }

    /// A server that reads each connection to its end, then answers one byte.
    fn start_sink() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port for the sink");
        let sink_address = listener.local_addr().expect("the sink address");
        thread::spawn(move || {
            for connection in listener.incoming() {
                let mut connection = connection.expect("the sink accepts");
                thread::spawn(move || {
                    let mut read_buffer = vec![0u8; 64 * 1024];
                    while connection.read(&mut read_buffer).expect("the sink reads") > 0 {}
                    let _ = connection.write_all(b"k");
                });
            }
        });
        sink_address
    }

    /// The time to send `byte_count` bytes to the sink behind `address` and to
    /// hear that the sink read them all.
    fn time_transfer(address: SocketAddr, byte_count: usize) -> Duration {
        let mut connection = TcpStream::connect(address).expect("the forwarded port connects");
        let block = vec![0x5au8; 64 * 1024];
        let started_at = Instant::now();
        for _ in 0..byte_count / block.len() {
            connection.write_all(&block).expect("the bytes are sent");
        }
        connection
            .shutdown(std::net::Shutdown::Write)
            .expect("the send ends");
        let mut answer = [0u8; 1];
        connection
            .read_exact(&mut answer)
            .expect("the sink answers");
        started_at.elapsed()
    }

    #[test]
    #[ignore = "a measurement"]
    fn forward_throughput_and_frame_delay() {
        const BYTE_COUNT: usize = 1 << 30;
        let mebibytes_per_second = |time: Duration| (BYTE_COUNT >> 20) as f64 / time.as_secs_f64();
        for round_trip_ms in [0, 50, 180] {
            let round_trip = Duration::from_millis(round_trip_ms);
            let sink_address = start_sink();
            for run in 1..=3 {
                let plain_relay = start_link_relay(sink_address, round_trip / 2);
                let plain_time = time_transfer(plain_relay.relay_address, BYTE_COUNT);

                let mut slow_link = SlowLink::start(round_trip / 2, "local-echo \"never\"\n");
                // The toast of the attach covers part of the line and withdraws in this wait.
                thread::sleep(Duration::from_secs(8));
                let listen_port = TcpListener::bind("127.0.0.1:0")
                    .expect("a free port")
                    .local_addr()
                    .expect("its address")
                    .port();
                let listen_address = SocketAddr::from(([127, 0, 0, 1], listen_port));
                let forward_command = start_terminal_koshi_command(
                    slow_link.home_directory.path(),
                    &[
                        "forward",
                        "-L",
                        &format!("{listen_port}:127.0.0.1:{}", sink_address.port()),
                        "--remote",
                        "desk",
                    ],
                    &[],
                );
                forward_command.wait_for_terminal_text(&listen_port.to_string());
                let transfer_thread =
                    thread::spawn(move || time_transfer(listen_address, BYTE_COUNT));
                let mut key_times = Vec::new();
                while !transfer_thread.is_finished() && key_times.len() < 200 {
                    // Each key starts a new line, so the line holds that key alone.
                    key_times.extend(time_keys(&mut slow_link, round_trip, 1));
                    slow_link.terminal_client.type_text("\r");
                    slow_link.wait_for_line_after(PROMPT, ("", false));
                }
                let forward_time = transfer_thread.join().expect("the transfer ends");
                eprintln!(
                    "round trip {round_trip_ms} ms, 1 GiB, run {run}: koshi forward {:.1} MiB/s, \
                     the relay alone {:.1} MiB/s",
                    mebibytes_per_second(forward_time),
                    mebibytes_per_second(plain_time)
                );
                print_times(
                    &format!(
                        "round trip {round_trip_ms} ms, run {run}, key to glyph during the forward"
                    ),
                    key_times,
                );
            }
        }
    }

    /// The screen of the client, fed each byte the client wrote one time.
    struct FollowedScreen {
        terminal_engine: TerminalEngine,
        read_byte_count: usize,
    }

    impl FollowedScreen {
        fn has_prompt(&mut self, slow_link: &SlowLink) -> bool {
            let output_bytes = slow_link
                .terminal_client
                .terminal_output
                .read_output_bytes();
            let _ = self
                .terminal_engine
                .process_pty_output(&output_bytes[self.read_byte_count..]);
            self.read_byte_count = output_bytes.len();
            let grid = self.terminal_engine.get_terminal_state().get_active_grid();
            (0..TERMINAL_SIZE.row_count).any(|row_index| {
                (0..TERMINAL_SIZE.column_count)
                    .filter_map(|column_index| grid.get_cell(row_index, column_index))
                    .map(Cell::get_character)
                    .collect::<String>()
                    .contains(PROMPT)
            })
        }

        fn wait_for_prompt(&mut self, slow_link: &SlowLink, is_shown: bool) -> Duration {
            let started_at = Instant::now();
            while self.has_prompt(slow_link) != is_shown {
                assert!(
                    started_at.elapsed() < WAIT_DURATION,
                    "the prompt stayed {}",
                    if is_shown { "away" } else { "on the screen" }
                );
                thread::sleep(Duration::from_millis(1));
            }
            started_at.elapsed()
        }
    }

    #[test]
    #[ignore = "a measurement"]
    fn prompt_after_ctrl_c_on_flooding_output() {
        let slow_link = &mut SlowLink::start(Duration::ZERO, "");
        let mut screen = FollowedScreen {
            terminal_engine: TerminalEngine::from_pty_size(TERMINAL_SIZE),
            read_byte_count: 0,
        };
        let times = (0..200)
            .map(|_| {
                screen.wait_for_prompt(slow_link, true);
                slow_link.terminal_client.type_text("flood\r");
                screen.wait_for_prompt(slow_link, false);
                thread::sleep(Duration::from_millis(100));
                slow_link.terminal_client.type_text("\u{3}");
                screen.wait_for_prompt(slow_link, true)
            })
            .collect::<Vec<_>>();
        let slow_count = times
            .iter()
            .filter(|time| **time > Duration::from_millis(500))
            .count();
        print_times("prompt after Ctrl+C", times);
        eprintln!("{slow_count} of 200 took more than 500 ms");
    }

    /// The process id of each process under this test process.
    fn list_descendant_process_ids() -> Vec<String> {
        let process_table = Command::new("ps")
            .args(["-axo", "pid=,ppid="])
            .output()
            .expect("ps runs");
        let process_table = String::from_utf8_lossy(&process_table.stdout).into_owned();
        let mut process_ids = vec![std::process::id().to_string()];
        let mut parent_index = 0;
        while parent_index < process_ids.len() {
            for line in process_table.lines() {
                let mut fields = line.split_whitespace();
                if let (Some(process_id), Some(parent_id)) = (fields.next(), fields.next()) {
                    if parent_id == process_ids[parent_index] {
                        process_ids.push(process_id.to_string());
                    }
                }
            }
            parent_index += 1;
        }
        process_ids.split_off(1)
    }

    fn print_process_table(columns: &str, process_ids: &[String]) {
        let ps_output = Command::new("ps")
            .args(["-o", columns, "-p", &process_ids.join(",")])
            .output()
            .expect("ps runs");
        eprintln!("{}", String::from_utf8_lossy(&ps_output.stdout));
    }

    /// `KOSHI_PROBE_FLOOD_SECONDS` sets how long the output floods, 600 by
    /// default.
    #[test]
    #[ignore = "a measurement, on macOS"]
    fn idle_wake_ups_and_memory() {
        let flood_seconds = std::env::var("KOSHI_PROBE_FLOOD_SECONDS")
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or(600);
        let slow_link = &mut SlowLink::start(Duration::ZERO, "");
        thread::sleep(Duration::from_secs(10));
        let process_ids = list_descendant_process_ids();
        eprintln!("before the idle minute:");
        print_process_table("pid,time,rss,command", &process_ids);
        // The second sample holds the wake-ups of the 60 seconds before it.
        let top = Command::new("top")
            .args([
                "-l",
                "2",
                "-s",
                "60",
                "-c",
                "d",
                "-stats",
                "pid,idlew,csw,command",
            ])
            .output()
            .expect("top runs");
        let top = String::from_utf8_lossy(&top.stdout).into_owned();
        let second_sample = &top[top.rfind("PID").expect("top prints a header")..];
        eprintln!("idle wake-ups and context switches in 60 s:");
        for line in second_sample.lines() {
            let process_id = line.split_whitespace().next().unwrap_or_default();
            if process_id == "PID" || process_ids.iter().any(|id| id == process_id) {
                eprintln!("{line}");
            }
        }
        eprintln!("after the idle minute:");
        print_process_table("pid,time,rss,command", &process_ids);

        slow_link.terminal_client.type_text("flood\r");
        thread::sleep(Duration::from_secs(flood_seconds));
        eprintln!("after {flood_seconds} s of output:");
        print_process_table("pid,time,rss,command", &list_descendant_process_ids());
        slow_link.terminal_client.type_text("\u{3}");
    }
}
