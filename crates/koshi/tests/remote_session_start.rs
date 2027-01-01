//! `koshi --remote desk` and `koshi join --remote desk` start a session on
//! `desk`: what each one prints, over how many connections, what the session
//! starts with, and which secrets start none.
//!
//! Each test runs a router under a fresh test home. The same home saves that
//! router's remote port as `desk`, behind a relay that counts the connections
//! and delays every byte.

mod common;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use koshi_core::command::CliExitCode;
use koshi_core::ids::SessionId;
use koshi_core::session_start::SessionStartId;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::{
    RemoteClientFrame, RemoteRequest, RemoteRequestAnswer, RemoteServerFrame, RemoteSessionListing,
    RemoteSessionRow, StartedSession, REMOTE_PROTOCOL_VERSION,
};
use koshi_ipc::transport::Connection;
use serde_json::Value;
use tempfile::TempDir;

use common::link_relay::{start_link_relay, LinkRelay};
#[cfg(unix)]
use common::saved_desk::wait_for_screen;
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access,
    resolve_config_directory_under_home, resolve_runtime_directory_under_home,
    run_koshi_under_home, start_router_with_remote_access, write_saved_server_store,
    KoshiRunOutput, RunningRouter, POLL_INTERVAL_DURATION, WAIT_DURATION,
};
use koshi_test_support::stand_in_remote_server::spawn_recording_remote_server;

/// A machine saved as `desk` that runs no session until a test starts one.
/// Dropping it ends every session, then the relay, the router and the home.
struct Desk {
    link_relay: LinkRelay,
    router_connection: Connection,
    _router: RunningRouter,
    home_directory: TempDir,
}

impl Drop for Desk {
    fn drop(&mut self) {
        for session_id_text in self.list_local_field_texts("session_id") {
            run_koshi_under_home(
                self.home_directory.path(),
                &["kill-session", &session_id_text],
            );
        }
    }
}

impl Desk {
    /// Start the router, and save the server as `desk` with the secret of a
    /// device named `viewer` on `token_scope`. Each byte takes
    /// `one_way_delay` to arrive.
    fn start(token_scope: TokenScope, one_way_delay: Duration) -> Desk {
        let home_directory = build_short_test_directory();
        // A login shell of any kind finds its login files here. An empty
        // `.zshrc` keeps zsh from asking to write one.
        for login_file_name in [".profile", ".zprofile", ".bash_profile"] {
            std::fs::write(
                home_directory.path().join(login_file_name),
                "export KOSHI_LOGIN_MARKER=from-login\n",
            )
            .expect("write a login file");
        }
        std::fs::write(home_directory.path().join(".zshrc"), "").expect("write .zshrc");
        let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
        let (router, mut router_connection, listener_address, certificate_fingerprint) =
            start_router_with_remote_access(home_directory.path(), &runtime_directory, "");
        let connection_token =
            grant_device_access(&mut router_connection, "viewer", token_scope, None);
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
        Desk {
            link_relay,
            router_connection,
            _router: router,
            home_directory,
        }
    }

    fn run_koshi(&self, arguments: &[&str]) -> KoshiRunOutput {
        run_koshi_under_home(self.home_directory.path(), arguments)
    }

    /// The value of `field_name` in each row `koshi list-sessions` prints on
    /// this machine itself, as JSON text.
    fn list_local_field_texts(&self, field_name: &str) -> Vec<String> {
        let list_output = self.run_koshi(&["list-sessions", "--format", "json"]);
        let listed_rows: Vec<Value> = serde_json::from_str(&list_output.standard_output)
            .unwrap_or_else(|_| panic!("a JSON array: {list_output:?}"));
        listed_rows
            .iter()
            // The listing also sweeps the saved server, which is this machine.
            .filter(|listed_row| listed_row["server_name_or_address"].is_null())
            .map(|listed_row| match &listed_row[field_name] {
                Value::String(field_text) => field_text.clone(),
                field_value => field_value.to_string(),
            })
            .collect()
    }

    fn start_terminal(&self, arguments: &[&str]) -> TerminalKoshiCommand {
        start_terminal_koshi_command(self.home_directory.path(), arguments, &[])
    }

    /// Wait until this machine runs `session_count` sessions.
    fn wait_for_session_count(&self, session_count: usize) {
        let wait_deadline = Instant::now() + WAIT_DURATION;
        loop {
            let session_ids = self.list_local_field_texts("session_id");
            if session_ids.len() == session_count {
                return;
            }
            assert!(
                Instant::now() < wait_deadline,
                "desk never ran {session_count} sessions; it runs {session_ids:?}"
            );
            std::thread::sleep(POLL_INTERVAL_DURATION);
        }
    }
}

/// The session id in the one line a headless start prints.
fn read_started_session_id(start_output: &KoshiRunOutput) -> String {
    assert_eq!(start_output.standard_error, "");
    assert_eq!(start_output.exit_code, Some(0));
    let session_id_text = start_output
        .standard_output
        .strip_prefix("[SESSION ID]: ")
        .and_then(|line_rest| line_rest.strip_suffix('\n'))
        .unwrap_or_else(|| panic!("no session id in {start_output:?}"));
    koshi_core::ids::parse_prefixed_uuid(session_id_text, "session")
        .unwrap_or_else(|_| panic!("no session id in {start_output:?}"));
    session_id_text.to_string()
}

/// The refusal a command prints on standard error, and its exit code.
fn build_failed_output(error_text: &str, cli_exit_code: CliExitCode) -> KoshiRunOutput {
    KoshiRunOutput {
        standard_output: String::new(),
        standard_error: format!("koshi: {error_text}.\n"),
        exit_code: Some(cli_exit_code.get_exit_code()),
    }
}

/// Each headless start makes one session over one connection, on a link of 180
/// ms. The session keeps the name of the device, also after the servers of
/// `desk` restart. A session started on `desk` itself names none.
#[test]
fn a_headless_start_makes_a_session_that_names_the_device_that_started_it() {
    let mut desk = Desk::start(TokenScope::HostWide, Duration::from_millis(90));

    let mut started_session_ids = Vec::new();
    for connection_count in [1, 2] {
        let started_at = Instant::now();
        let start_output = desk.run_koshi(&["--headless", "--remote", "desk"]);
        println!(
            "180 ms round trip, koshi --headless --remote desk: {:?}",
            started_at.elapsed()
        );
        started_session_ids.push(read_started_session_id(&start_output));
        assert_eq!(
            desk.link_relay.count_relayed_connections(),
            connection_count
        );
    }
    let local_session = create_session(&mut desk.router_connection);

    let list_started_by = |desk: &Desk| {
        let mut started_by_by_session: Vec<(String, String)> = desk
            .list_local_field_texts("session_id")
            .into_iter()
            .zip(desk.list_local_field_texts("started_by"))
            .collect();
        started_by_by_session.sort();
        started_by_by_session
    };
    let mut expected_started_by = vec![
        (started_session_ids[0].clone(), "viewer".to_string()),
        (started_session_ids[1].clone(), "viewer".to_string()),
        (local_session.session_id.to_string(), "null".to_string()),
    ];
    expected_started_by.sort();
    assert_eq!(list_started_by(&desk), expected_started_by);

    let restart_output = desk.run_koshi(&["restart-servers"]);
    assert_eq!(restart_output.exit_code, Some(0), "{restart_output:?}");
    assert_eq!(list_started_by(&desk), expected_started_by);
}

/// `koshi --remote desk` opens the new session in this terminal. Its shell runs
/// in the home folder, with what the login shell of the account exports. The
/// session stays when the terminal goes.
#[cfg(unix)]
#[test]
fn a_start_opens_a_session_in_the_home_folder_with_the_login_environment() {
    let desk = Desk::start(TokenScope::HostWide, Duration::ZERO);

    let mut terminal_start = desk.start_terminal(&["--remote", "desk"]);
    terminal_start.type_text("[ . -ef \"$HOME\" ] && echo at\"\"-home:$KOSHI_LOGIN_MARKER\r");
    wait_for_screen(
        &terminal_start,
        "showed the login environment",
        |screen_text| screen_text.contains("at-home:from-login"),
    );
    // Counted before a listing: `list-sessions` dials `desk` too.
    assert_eq!(desk.link_relay.count_relayed_connections(), 1);

    drop(terminal_start);
    desk.wait_for_session_count(1);
}

/// A profile name is read on `desk`.
#[test]
fn a_start_with_a_profile_opens_the_profile_of_the_server() {
    let desk = Desk::start(TokenScope::HostWide, Duration::ZERO);
    let profile_directory =
        resolve_config_directory_under_home(desk.home_directory.path()).join("profile");
    std::fs::create_dir_all(&profile_directory).expect("make the profile folder");
    std::fs::write(
        profile_directory.join("two.kdl"),
        "version 2\ntab { pane }\ntab { pane }\n",
    )
    .expect("write the profile");

    let start_output = desk.run_koshi(&["--headless", "--profile", "two", "--remote", "desk"]);
    let session_id = read_started_session_id(&start_output);

    let tab_output = desk.run_koshi(&["list-tabs", "--format", "json", "--remote", "desk"]);
    let listed_tabs: Vec<Value> =
        serde_json::from_str(&tab_output.standard_output).expect("a JSON array");
    assert_eq!(
        listed_tabs
            .iter()
            .map(|listed_tab| listed_tab["session_id"].as_str())
            .collect::<Vec<_>>(),
        [Some(session_id.as_str()), Some(session_id.as_str())]
    );
}

/// A join of a machine with no session asks once. `n` and the end of input
/// start nothing, and Enter starts one and opens it.
#[test]
fn a_join_of_a_machine_with_no_session_starts_one_on_yes_alone() {
    let desk = Desk::start(TokenScope::HostWide, Duration::ZERO);
    let question = "desk runs no session. Start one? [Y/n] ";

    // Ctrl+Z ends the input of a Windows console, and Ctrl+D ends it elsewhere.
    let end_of_input = if cfg!(windows) { "\u{1a}" } else { "\u{4}" };

    for refusing_input in ["n\r", end_of_input] {
        let mut terminal_join = desk.start_terminal(&["join", "--remote", "desk"]);
        terminal_join.wait_for_terminal_text(question);
        terminal_join.type_text(refusing_input);
        assert_eq!(
            terminal_join.wait_for_exit().code(),
            Some(0),
            "{refusing_input:?}"
        );
        desk.wait_for_session_count(0);
    }

    let mut terminal_join = desk.start_terminal(&["join", "--remote", "desk"]);
    terminal_join.wait_for_terminal_text(question);
    terminal_join.type_text("\r");
    desk.wait_for_session_count(1);
    assert_eq!(desk.list_local_field_texts("started_by"), ["viewer"]);
}

#[test]
fn the_list_of_two_sessions_ends_with_a_row_that_starts_one() {
    let mut desk = Desk::start(TokenScope::HostWide, Duration::ZERO);
    create_session(&mut desk.router_connection);
    create_session(&mut desk.router_connection);

    let mut terminal_join = desk.start_terminal(&["join", "--remote", "desk"]);
    terminal_join.wait_for_terminal_text("3) new session on desk");
    terminal_join.wait_for_terminal_text("attach to which session? [1-3] ");
    terminal_join.type_text("3\r");

    desk.wait_for_session_count(3);
}

#[test]
fn a_command_with_no_terminal_starts_nothing_and_names_the_headless_start() {
    let desk = Desk::start(TokenScope::HostWide, Duration::ZERO);

    assert_eq!(
        desk.run_koshi(&["--remote", "desk"]),
        build_failed_output(
            "invalid arguments: this terminal cannot open a session. `koshi --headless --remote desk` starts one",
            CliExitCode::UsageOrConfig
        )
    );
    assert_eq!(desk.link_relay.count_relayed_connections(), 0);

    assert_eq!(
        desk.run_koshi(&["join", "--remote", "desk"]),
        build_failed_output(
            "desk runs no session. `koshi --headless --remote desk` starts one",
            CliExitCode::SessionNotFound
        )
    );

    assert_eq!(
        desk.run_koshi(&["--headless", "--allow-other-users", "--remote", "desk"]),
        build_failed_output(
            "invalid arguments: --allow-other-users does not work with --remote: only the other \
             machine decides which of its accounts reach a session",
            CliExitCode::UsageOrConfig
        )
    );
    desk.wait_for_session_count(0);
}

#[test]
fn a_secret_of_one_session_starts_none() {
    let desk = Desk::start(TokenScope::Session(SessionId::new()), Duration::ZERO);

    assert_eq!(
        desk.run_koshi(&["--headless", "--remote", "desk"]),
        build_failed_output(
            "this machine can open one session on desk and cannot start one",
            CliExitCode::RuntimeAction
        )
    );
    desk.wait_for_session_count(0);
}

/// The `Welcome` of a server of this build.
fn build_welcome() -> RemoteServerFrame {
    RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    }
}

/// A home that saved, as `desk`, a server that answers each connection with the
/// frames of `answer_frames_by_connection` in turn, and the frames it reads.
fn start_stand_in_desk(
    answer_frames_by_connection: Vec<Vec<RemoteServerFrame>>,
) -> (TempDir, mpsc::Receiver<RemoteClientFrame>) {
    let (client_frames_sender, client_frames) = mpsc::channel();
    let (server_address, certificate_fingerprint) = spawn_recording_remote_server(
        answer_frames_by_connection.into_iter(),
        client_frames_sender,
    );
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server(
            "desk",
            server_address,
            Some(certificate_fingerprint),
        )],
    );
    (home_directory, client_frames)
}

/// The id and the sent-again mark of each start request in `client_frames`.
fn list_start_requests(
    client_frames: &mpsc::Receiver<RemoteClientFrame>,
) -> Vec<(SessionStartId, bool)> {
    client_frames
        .try_iter()
        .filter_map(|client_frame| match client_frame {
            RemoteClientFrame::Request(remote_request) => match *remote_request {
                RemoteRequest::StartSession {
                    session_start_id,
                    is_sent_again,
                    ..
                } => Some((session_start_id, is_sent_again)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// A revoke ends no session that is ready, and the device starts no other one.
#[test]
fn a_revoke_leaves_the_started_session_running() {
    let desk = Desk::start(TokenScope::HostWide, Duration::ZERO);
    let session_id = read_started_session_id(&desk.run_koshi(&["--headless", "--remote", "desk"]));

    let revoke_output = desk.run_koshi(&["invite", "--revoke", "viewer"]);
    assert_eq!(revoke_output.exit_code, Some(0), "{revoke_output:?}");

    let refused_output = desk.run_koshi(&["--headless", "--remote", "desk"]);
    assert_eq!(refused_output.standard_output, "", "{refused_output:?}");
    assert_ne!(refused_output.exit_code, Some(0), "{refused_output:?}");
    assert_eq!(desk.list_local_field_texts("session_id"), [session_id]);
    assert_eq!(desk.list_local_field_texts("started_by"), ["viewer"]);
}

/// The listing a server gives a secret, with one row per name of
/// `session_names`.
fn build_listing(session_names: &[&str], has_whole_machine_grant: bool) -> RemoteSessionListing {
    RemoteSessionListing {
        session_rows: session_names
            .iter()
            .map(|session_name| RemoteSessionRow {
                session_id: SessionId::new(),
                session_name: session_name.to_string(),
                started_by: None,
            })
            .collect(),
        has_whole_machine_grant,
        unanswered_session_count: 0,
    }
}

/// The answer that names the session `session_id` as started.
fn build_started_answer(session_id: SessionId) -> RemoteServerFrame {
    RemoteServerFrame::RequestAnswer {
        request_result: Ok(Box::new(RemoteRequestAnswer::SessionStarted(
            StartedSession {
                session_id,
                session_name: "S-quiet-lake".to_string(),
            },
        ))),
        gap_notes: Vec::new(),
    }
}

#[test]
fn a_list_for_a_secret_that_starts_no_session_has_no_row_that_starts_one() {
    let (home_directory, _client_frames) = start_stand_in_desk(vec![vec![
        build_welcome(),
        RemoteServerFrame::Sessions(build_listing(&["S-amber-fox", "S-blue-owl"], false)),
    ]]);

    let terminal_join =
        start_terminal_koshi_command(home_directory.path(), &["join", "--remote", "desk"], &[]);

    terminal_join.wait_for_terminal_text("attach to which session? [1-2] ");
    assert!(!terminal_join
        .read_terminal_text()
        .contains("new session on"));
}

/// The session ends between its start and the attach on the same connection.
#[test]
fn a_started_session_that_ended_before_the_attach_is_reported_as_not_running() {
    let session_id = SessionId::new();
    let (home_directory, _client_frames) = start_stand_in_desk(vec![vec![
        build_welcome(),
        build_started_answer(session_id),
        RemoteServerFrame::SessionNotReached(build_listing(&[], true)),
    ]]);

    let mut terminal_start =
        start_terminal_koshi_command(home_directory.path(), &["--remote", "desk"], &[]);

    terminal_start.wait_for_terminal_text(&format!("desk runs no session {session_id}"));
    assert_eq!(
        terminal_start.wait_for_exit().code(),
        Some(CliExitCode::SessionNotFound.get_exit_code())
    );
}

/// The request leaves with the Hello, so a link that drops before the server
/// admits this machine also sends it again.
#[test]
fn a_start_whose_link_drops_before_the_welcome_is_sent_again() {
    let session_id = SessionId::new();
    let (home_directory, client_frames) = start_stand_in_desk(vec![
        // The server closes the connection and reads no frame of it.
        Vec::new(),
        vec![build_welcome(), build_started_answer(session_id)],
    ]);

    let start_output =
        run_koshi_under_home(home_directory.path(), &["--headless", "--remote", "desk"]);

    assert_eq!(
        read_started_session_id(&start_output),
        session_id.to_string()
    );
    assert_eq!(
        list_start_requests(&client_frames)
            .iter()
            .map(|(_, is_sent_again)| *is_sent_again)
            .collect::<Vec<bool>>(),
        [true]
    );
}

/// A link that drops after the request left dials again with the same id.
#[test]
fn a_start_with_no_answer_is_sent_again_under_the_same_id() {
    let session_id = SessionId::new();
    let (home_directory, client_frames) = start_stand_in_desk(vec![
        // The second frame answers the start request with no result.
        vec![build_welcome(), build_welcome()],
        vec![build_welcome(), build_started_answer(session_id)],
    ]);

    let start_output =
        run_koshi_under_home(home_directory.path(), &["--headless", "--remote", "desk"]);

    assert_eq!(
        read_started_session_id(&start_output),
        session_id.to_string()
    );
    let start_requests = list_start_requests(&client_frames);
    let session_start_id = start_requests[0].0;
    assert_eq!(
        start_requests,
        [(session_start_id, false), (session_start_id, true)]
    );
}

#[test]
fn a_start_with_no_answer_from_a_server_that_stays_away_says_it_can_have_started() {
    let (home_directory, _client_frames) = start_stand_in_desk(vec![vec![build_welcome()]]);

    let start_output =
        run_koshi_under_home(home_directory.path(), &["--headless", "--remote", "desk"]);

    assert_eq!(start_output.standard_output, "");
    assert_eq!(
        start_output.exit_code,
        Some(CliExitCode::IpcUnavailable.get_exit_code())
    );
    assert_eq!(
        start_output.standard_error.split(" (").next(),
        Some(
            "koshi: IPC unavailable: the link was lost after the request to start a session \
             left, so desk can have started it"
        )
    );
    assert_eq!(
        start_output.standard_error.rsplit("). ").next(),
        Some("`koshi join --remote desk` opens it.\n")
    );
}
