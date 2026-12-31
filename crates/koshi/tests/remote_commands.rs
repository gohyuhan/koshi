//! Commands typed with `--remote desk`: what each one prints and does on the
//! machine it names, over how many connections, and what a secret of one session
//! reaches.
//!
//! Each test runs a router and its sessions under a fresh test home. The same
//! home saves that router's remote port as `desk`, behind a relay that counts
//! the connections and delays every byte.

mod common;

use std::time::{Duration, Instant};

use koshi_core::command::CliExitCode;
use koshi_core::ids::{ClientId, SessionId};
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::transport::Connection;
use serde_json::Value;
use tempfile::TempDir;

use common::link_relay::{start_link_relay, LinkRelay};
use common::saved_desk::wait_for_screen;
use common::session_connection::{attach_client_on_connection, open_session_connection};
use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access,
    resolve_runtime_directory_under_home, run_koshi_under_home, start_router_with_remote_access,
    wait_for_client_count, wait_for_session_lookup_refusal, write_saved_server_store,
    KoshiRunOutput, RunningRouter, RunningSessions,
};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::router::SessionSelector;

/// A machine with sessions, saved as `desk`. The fields drop in this order: the
/// relay, the sessions, the router, the home.
struct Desk {
    link_relay: LinkRelay,
    session_processes: RunningSessions,
    router_connection: Connection,
    _router: RunningRouter,
    home_directory: TempDir,
}

impl Desk {
    /// Start a router with `session_count` sessions. The saved secret opens what
    /// `build_token_scope` gives for the id of the first one. Each byte takes
    /// `one_way_delay` to arrive.
    fn start(
        session_count: usize,
        build_token_scope: impl Fn(SessionId) -> TokenScope,
        one_way_delay: Duration,
    ) -> Desk {
        let home_directory = build_short_test_directory();
        let runtime_directory = resolve_runtime_directory_under_home(home_directory.path());
        let (router, mut router_connection, listener_address, certificate_fingerprint) =
            start_router_with_remote_access(home_directory.path(), &runtime_directory, "");
        let mut session_processes = RunningSessions {
            runtime_directory,
            session_addresses: Vec::new(),
        };
        for _ in 0..session_count {
            session_processes
                .session_addresses
                .push(create_session(&mut router_connection));
        }
        let connection_token = grant_device_access(
            &mut router_connection,
            "viewer",
            build_token_scope(session_processes.session_addresses[0].session_id),
            None,
        );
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
            session_processes,
            router_connection,
            _router: router,
            home_directory,
        }
    }

    fn get_session_id(&self, session_index: usize) -> SessionId {
        self.session_processes.session_addresses[session_index].session_id
    }

    /// Run `koshi <arguments> --remote desk`.
    fn run_remote(&self, arguments: &[&str]) -> KoshiRunOutput {
        run_koshi_under_home(
            self.home_directory.path(),
            &[arguments, &["--remote", "desk"]].concat(),
        )
    }

    /// The rows that `koshi <arguments> --format json --remote desk` prints.
    fn list_remote_rows(&self, arguments: &[&str]) -> Vec<Value> {
        let run_output = self.run_remote(&[arguments, &["--format", "json"]].concat());
        assert_eq!(run_output.standard_error, "", "{arguments:?}");
        assert_eq!(run_output.exit_code, Some(0), "{arguments:?}");
        serde_json::from_str(&run_output.standard_output).expect("a JSON array")
    }

    /// Run `koshi join --remote desk <session_argument>` on a pseudo terminal.
    fn join(&self, session_argument: &str) -> TerminalKoshiCommand {
        start_terminal_koshi_command(
            self.home_directory.path(),
            &["join", "--remote", "desk", session_argument],
            &[],
        )
    }

    /// End the session at `session_index` with `koshi kill-session` on this
    /// machine, and wait until its router lists it no more.
    fn end_session(&mut self, session_index: usize) {
        let session_id = self.get_session_id(session_index);
        let kill_output = run_koshi_under_home(
            self.home_directory.path(),
            &["kill-session", &session_id.to_string()],
        );
        assert_eq!(kill_output.exit_code, Some(0), "{kill_output:?}");
        wait_for_session_lookup_refusal(
            &mut self.router_connection,
            &SessionSelector::SessionId(session_id),
        );
    }

    /// Attach a client to the session at `session_index` on this machine. It
    /// stays attached while its connection lives.
    fn attach_client(&self, session_index: usize) -> (Connection, ClientId) {
        let session_id = self.get_session_id(session_index);
        let session_endpoint =
            EndpointFile::load_from_path(&EndpointFile::resolve_endpoint_file_path(
                &self.session_processes.runtime_directory,
                session_id,
            ))
            .expect("the session advertises itself");
        let mut client_connection = open_session_connection(&session_endpoint);
        let client_id = attach_client_on_connection(&mut client_connection, session_id);
        (client_connection, client_id)
    }
}

/// The value of `field_name` in each of `listed_rows`, as text.
fn list_field_texts(listed_rows: &[Value], field_name: &str) -> Vec<String> {
    listed_rows
        .iter()
        .map(|listed_row| {
            listed_row[field_name]
                .as_str()
                .unwrap_or_else(|| panic!("no text `{field_name}` in {listed_row}"))
                .to_string()
        })
        .collect()
}

/// Every command takes one connection, whether the machine runs one session or
/// ten. The time each one takes is printed.
#[test]
fn a_remote_command_opens_one_connection_with_one_session_and_with_ten() {
    for session_count in [1, 10] {
        let desk = Desk::start(
            session_count,
            |_| TokenScope::HostWide,
            Duration::from_millis(90),
        );
        let first_session_text = desk.get_session_id(0).to_string();
        let (_client_connection, client_id) = desk.attach_client(0);
        let client_text = client_id.to_string();
        for (command_index, arguments) in [
            &["list-sessions"][..],
            &["list-clients"],
            &["list-panes"],
            &["list-tabs"],
            &["inspect", "session", &first_session_text],
            &["server-version"],
            &["new-tab", "--session", &first_session_text],
            &["new-pane", "--client", &client_text],
            &["detach", &client_text],
            &["kill-session", &first_session_text],
        ]
        .into_iter()
        .enumerate()
        {
            let started_at = Instant::now();
            let run_output = desk.run_remote(arguments);
            println!(
                "{session_count} sessions, 180 ms round trip, koshi {}: {:?}",
                arguments.join(" "),
                started_at.elapsed()
            );
            assert_eq!(
                run_output.standard_error,
                "",
                "koshi {}",
                arguments.join(" ")
            );
            assert_eq!(
                run_output.exit_code,
                Some(0),
                "koshi {}",
                arguments.join(" ")
            );
            assert_eq!(
                desk.link_relay.count_relayed_connections(),
                command_index + 1,
                "koshi {}",
                arguments.join(" ")
            );
        }
    }
}

/// The ids that the listings print with `--remote` work in the commands that
/// take them with `--remote`.
#[test]
fn a_client_that_the_remote_listing_names_is_detached_by_its_id() {
    let desk = Desk::start(2, |_| TokenScope::HostWide, Duration::ZERO);
    let (_first_connection, first_client_id) = desk.attach_client(0);
    let (_second_connection, second_client_id) = desk.attach_client(1);

    let mut listed_client_ids =
        list_field_texts(&desk.list_remote_rows(&["list-clients"]), "client_id");
    listed_client_ids.sort();
    let mut expected_client_ids = vec![first_client_id.to_string(), second_client_id.to_string()];
    expected_client_ids.sort();
    assert_eq!(listed_client_ids, expected_client_ids);

    // A detach that names nothing says where the ids are.
    assert_eq!(
        desk.run_remote(&["detach"]),
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: "koshi: invalid arguments: koshi detach --remote needs an id; `koshi \
                             list-clients --remote desk` prints them\n"
                .to_string(),
            exit_code: Some(CliExitCode::UsageOrConfig.get_exit_code()),
        }
    );

    assert_eq!(
        desk.run_remote(&["detach", &second_client_id.to_string()]),
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: String::new(),
            exit_code: Some(0),
        }
    );
    let runtime_directory = &desk.session_processes.runtime_directory;
    wait_for_client_count(runtime_directory, desk.get_session_id(1), 0, String::new);
    wait_for_client_count(runtime_directory, desk.get_session_id(0), 1, String::new);
}

#[test]
fn a_secret_of_one_session_ends_and_lists_that_session_alone() {
    let mut desk = Desk::start(2, TokenScope::Session, Duration::ZERO);
    let (granted_session_id, other_session_id) = (desk.get_session_id(0), desk.get_session_id(1));

    for listing_verb in ["list-tabs", "list-panes"] {
        assert_eq!(
            list_field_texts(&desk.list_remote_rows(&[listing_verb]), "session_id"),
            [granted_session_id.to_string()],
            "{listing_verb}"
        );
    }
    assert_eq!(
        desk.run_remote(&["kill-session", &other_session_id.to_string()]),
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: format!("koshi: desk: session {other_session_id} is not running\n"),
            exit_code: Some(CliExitCode::SessionNotFound.get_exit_code()),
        }
    );

    // The only session the secret reaches is the one a bare command ends.
    let kill_output = desk.run_remote(&["kill-session"]);
    assert_eq!(kill_output.standard_error, "");
    assert_eq!(kill_output.exit_code, Some(0));
    wait_for_session_lookup_refusal(
        &mut desk.router_connection,
        &SessionSelector::SessionId(granted_session_id),
    );
    wait_for_client_count(
        &desk.session_processes.runtime_directory,
        other_session_id,
        0,
        String::new,
    );
}

#[test]
fn an_unknown_session_name_is_refused_with_the_names_of_the_sessions_that_run() {
    let desk = Desk::start(2, |_| TokenScope::HostWide, Duration::ZERO);
    let mut session_names =
        list_field_texts(&desk.list_remote_rows(&["list-sessions"]), "session_name");
    session_names.sort();

    for arguments in [
        &["list-panes", "--session", "ghost"][..],
        &["new-tab", "--session", "ghost"],
        &["kill-session", "ghost"],
        &["detach", "ghost"],
        &["server-version", "--session", "ghost"],
    ] {
        assert_eq!(
            desk.run_remote(arguments),
            KoshiRunOutput {
                standard_output: String::new(),
                standard_error: format!(
                    "koshi: desk: session ghost is not running; running sessions: {}\n",
                    session_names.join(", ")
                ),
                exit_code: Some(CliExitCode::SessionNotFound.get_exit_code()),
            },
            "koshi {}",
            arguments.join(" ")
        );
    }
}

#[test]
fn a_join_of_a_session_that_does_not_run_names_the_sessions_that_do() {
    let mut desk = Desk::start(2, |_| TokenScope::HostWide, Duration::ZERO);
    let mut session_names =
        list_field_texts(&desk.list_remote_rows(&["list-sessions"]), "session_name");
    session_names.sort();

    let mut terminal_join = desk.join("ghost");
    terminal_join.wait_for_terminal_text(&format!(
        "koshi: desk runs no session ghost; running sessions: {}; `koshi --remote desk` starts a new \
         one",
        session_names.join(", ")
    ));
    assert_eq!(
        terminal_join.wait_for_exit().code(),
        Some(CliExitCode::SessionNotFound.get_exit_code())
    );

    let ended_session_id = desk.get_session_id(0);
    desk.end_session(0);
    desk.end_session(1);
    let mut terminal_join = desk.join(&ended_session_id.to_string());
    terminal_join.wait_for_terminal_text(&format!(
        "koshi: desk runs no session {ended_session_id}, and no other session; `koshi \
         --remote desk` starts one"
    ));
    assert_eq!(
        terminal_join.wait_for_exit().code(),
        Some(CliExitCode::SessionNotFound.get_exit_code())
    );
}

#[test]
fn a_join_with_a_secret_of_one_session_names_that_session_alone() {
    let mut desk = Desk::start(2, TokenScope::Session, Duration::ZERO);
    let other_session_id = desk.get_session_id(1);
    let granted_session_name =
        list_field_texts(&desk.list_remote_rows(&["list-sessions"]), "session_name").remove(0);

    let terminal_join = desk.join(&other_session_id.to_string());
    terminal_join.wait_for_terminal_text(&format!(
        "koshi: desk runs no session {other_session_id}; running sessions: {granted_session_name}\r\n"
    ));

    desk.end_session(0);
    let terminal_join = desk.join(&granted_session_name);
    terminal_join.wait_for_terminal_text(&format!(
        "koshi: desk runs no session {granted_session_name}; this machine can open one session \
         there, and it ended; for new access, run `koshi invite` on desk, then `koshi join \
         --invite` here"
    ));
}

#[test]
fn a_terminal_whose_session_ends_while_the_link_is_down_says_so_and_exits_well() {
    let mut desk = Desk::start(1, |_| TokenScope::HostWide, Duration::ZERO);
    let session_id = desk.get_session_id(0);
    let mut terminal_join = desk.join(&session_id.to_string());
    wait_for_screen(&terminal_join, "showed the session", |screen_text| {
        screen_text.contains("BASE")
    });

    desk.link_relay.take_link_down();
    desk.end_session(0);
    desk.link_relay.bring_link_up();

    terminal_join.wait_for_terminal_text(&format!(
        "the session ended while the link was down\r\n  desk runs no session {session_id}, and no \
         other session; `koshi --remote desk` starts one"
    ));
    assert_eq!(terminal_join.wait_for_exit().code(), Some(0));
}

#[test]
fn doctor_with_remote_says_that_it_checks_the_machine_it_runs_on() {
    let home_directory = build_short_test_directory();
    assert_eq!(
        run_koshi_under_home(home_directory.path(), &["doctor", "--remote", "desk"]),
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: "koshi: invalid arguments: `koshi doctor` checks the machine it runs \
                             on; to check another machine, run it there\n"
                .to_string(),
            exit_code: Some(CliExitCode::UsageOrConfig.get_exit_code()),
        }
    );
}
