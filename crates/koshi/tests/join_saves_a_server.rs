//! `koshi join --invite` takes the code `koshi invite` printed, saves the server and opens
//! its sessions.
//!
//! Two test homes stand for two machines. The first runs the real router and
//! `koshi invite`. The second runs `koshi join --invite` with that code. The code names
//! the loopback address, and no connection leaves this machine. A server that
//! drops a connection or refuses a code in a chosen way is a TLS server that the
//! test runs.

mod common;

use std::io::Write;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use koshi_core::command::CliExitCode;
use koshi_core::notification::end_sentence;
use koshi_ipc::invite_code::{parse_invite_code, InviteAddress, InviteCode};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_invites::InviteRefusal;
use koshi_ipc::remote_servers::{resolve_server_store_path, SavedServer, ServerStore};
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::remote_wire::{
    open_remote_connection, RemoteClientFrame, RemoteServerFrame, RemoteSessionListing,
    MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION,
};
use koshi_test_support::tcp_port::find_unassigned_port;
use tempfile::TempDir;

use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory,
    connect_to_router, create_session, resolve_data_directory_under_home,
    resolve_runtime_directory_under_home, run_koshi_under_home, wait_for_client_count,
    write_saved_server_store, write_test_config, KoshiRunOutput, RouterStartedByClient,
    RunningSessions,
};
use koshi_test_support::stand_in_remote_server::spawn_scripted_remote_server;

/// How many free ports a scene tries before it gives up.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// The answer to a use of a code that got its grant.
const INVITE_REDEEMED: RemoteServerFrame = RemoteServerFrame::InviteRedeemed {
    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
};

/// The answer to a connection whose secret is admitted.
const WELCOME: RemoteServerFrame = RemoteServerFrame::Welcome {
    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
    access_term: None,
};

/// The machine that serves: a test home whose router listens on every IPv4
/// address. The router ends before the home is removed.
struct ServingMachine {
    /// Ends the router when it drops.
    _router: RouterStartedByClient,
    home_directory: TempDir,
}

impl ServingMachine {
    /// Start the machine and make its first code. Tries a new port each time
    /// another program took it.
    fn start_with_invite() -> (ServingMachine, InviteCode) {
        for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
            let home_directory = build_short_test_directory();
            let listen_ip_address = Ipv4Addr::UNSPECIFIED;
            let listen_port = find_unassigned_port(&[listen_ip_address.into()]);
            write_test_config(
                home_directory.path(),
                &format!("version 2\nremote-listen \"{listen_ip_address}:{listen_port}\"\n"),
            );
            let serving_machine = ServingMachine {
                _router: RouterStartedByClient {
                    runtime_directory: resolve_runtime_directory_under_home(home_directory.path()),
                },
                home_directory,
            };
            let invite_output = serving_machine.run_koshi(&["invite"]);
            if invite_output.exit_code == Some(0) {
                return (serving_machine, build_loopback_code(&invite_output));
            }
        }
        panic!("no free port opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
    }

    /// Run `koshi <arguments>` on this machine.
    fn run_koshi(&self, arguments: &[&str]) -> KoshiRunOutput {
        run_koshi_under_home(self.home_directory.path(), arguments)
    }

    /// Make one more code.
    fn create_invite_code(&self) -> InviteCode {
        build_loopback_code(&self.run_koshi(&["invite"]))
    }
}

/// The code `invite_output` printed, for the machine `desk` at `127.0.0.1`.
fn build_loopback_code(invite_output: &KoshiRunOutput) -> InviteCode {
    assert_eq!(invite_output.exit_code, Some(0), "{invite_output:?}");
    InviteCode {
        host_name: Some("desk".to_string()),
        invite_addresses: vec![InviteAddress::IpAddress(Ipv4Addr::LOCALHOST.into())],
        ..parse_invite_code(&invite_output.standard_output).expect("the printed code reads")
    }
}

/// The code of the machine `desk` at the loopback address `server_address`,
/// which presents the certificate with `certificate_fingerprint`.
fn build_stand_in_code(server_address: &str, certificate_fingerprint: &str) -> InviteCode {
    let (_, port_text) = server_address
        .rsplit_once(':')
        .expect("the address has a port");
    InviteCode {
        certificate_fingerprint: certificate_fingerprint.to_string(),
        invite_secret: ConnectionToken::generate(),
        port: port_text.parse().expect("a port number"),
        host_name: Some("desk".to_string()),
        invite_addresses: vec![InviteAddress::IpAddress(Ipv4Addr::LOCALHOST.into())],
    }
}

/// The text of `invite_code`.
fn format_code(invite_code: &InviteCode) -> String {
    invite_code
        .format_invite_code()
        .expect("the code is written")
}

/// Run `koshi join --invite` under `home_directory` with `input_text` piped into it.
fn run_piped_join(home_directory: &Path, input_text: &str) -> KoshiRunOutput {
    run_piped_join_with(home_directory, &[], input_text)
}

/// Run `koshi join --invite <more_arguments>` under `home_directory` with
/// `input_text` piped into it.
fn run_piped_join_with(
    home_directory: &Path,
    more_arguments: &[&str],
    input_text: &str,
) -> KoshiRunOutput {
    let mut join_process = build_koshi_command_under_home(home_directory)
        .args(["join", "--invite"])
        .args(more_arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the koshi binary starts");
    join_process
        .stdin
        .take()
        .expect("the input is a pipe")
        .write_all(input_text.as_bytes())
        .expect("koshi reads its input");
    let process_output = join_process.wait_with_output().expect("koshi ends");
    KoshiRunOutput {
        standard_output: String::from_utf8(process_output.stdout).expect("UTF-8 stdout"),
        standard_error: String::from_utf8(process_output.stderr).expect("UTF-8 stderr"),
        exit_code: process_output.status.code(),
    }
}

/// What a join that saved the server `server_name` prints with no terminal.
fn build_joined_output(server_name: &str) -> KoshiRunOutput {
    KoshiRunOutput {
        standard_output: format!(
            "Saved {server_name}. Run `koshi join --remote {server_name}` to open its \
             sessions, or `koshi --headless --remote {server_name}` to start one.\n"
        ),
        standard_error: String::new(),
        exit_code: Some(0),
    }
}

/// What a join that failed with `error_text` prints.
fn build_failed_output(error_text: &str, cli_exit_code: CliExitCode) -> KoshiRunOutput {
    KoshiRunOutput {
        standard_output: String::new(),
        standard_error: format!("koshi: {}\n", end_sentence(error_text)),
        exit_code: Some(cli_exit_code.get_exit_code()),
    }
}

/// The servers that the machine at `home_directory` saved.
fn load_saved_servers(home_directory: &Path) -> Vec<SavedServer> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(
        &resolve_data_directory_under_home(home_directory),
    ))
    .expect("the saved servers are read")
    .saved_servers
}

/// The one server that the machine at `home_directory` saved.
fn load_saved_server(home_directory: &Path) -> SavedServer {
    let mut saved_servers = load_saved_servers(home_directory);
    assert_eq!(saved_servers.len(), 1, "{saved_servers:?}");
    saved_servers.remove(0)
}

/// Use `invite_code` as a device that made `granted_token`, and give the
/// answer.
fn use_code_as_device(
    invite_code: &InviteCode,
    device_name: &str,
    granted_token: &ConnectionToken,
) -> RemoteServerFrame {
    open_remote_connection(
        &invite_code.list_server_addresses(),
        &invite_code.certificate_fingerprint,
        &RemoteClientFrame::RedeemInvite {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            invite_secret: invite_code.invite_secret.clone(),
            device_name: device_name.to_string(),
            granted_token_hash: hash_connection_token(granted_token),
            previous_token_hash: None,
        },
        Duration::from_secs(10),
        None,
        None,
        || {},
    )
    .expect("the server answers")
    .opening_answer
}

#[test]
fn a_code_saves_the_server_and_the_same_code_works_again_until_a_revoke() {
    let (serving_machine, invite_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    let code_text = format_code(&invite_code);

    assert_eq!(
        run_piped_join(joining_home.path(), &code_text),
        build_joined_output("desk")
    );
    let joined_server = load_saved_server(joining_home.path());
    assert_eq!(joined_server.server_name.as_deref(), Some("desk"));
    assert_eq!(
        joined_server.server_addresses.list_addresses(),
        [format!("127.0.0.1:{}", invite_code.port)]
    );
    assert_eq!(
        joined_server.last_reached_address,
        Some(format!("127.0.0.1:{}", invite_code.port))
    );
    assert_eq!(joined_server.pending_join, None);

    assert_eq!(
        run_piped_join(joining_home.path(), &code_text),
        build_joined_output("desk"),
        "the device that used the code can give it again"
    );
    assert_eq!(
        load_saved_server(joining_home.path()).connection_token,
        joined_server.connection_token
    );
    let listing_output = run_koshi_under_home(joining_home.path(), &["list-sessions"]);
    assert_eq!(listing_output.standard_error, "", "desk admits the secret");

    let device_name = koshi_ipc::remote_invites::clean_device_name(
        &koshi_pty::working_directory::get_local_hostname().unwrap_or_default(),
    );
    let revoke_output = serving_machine.run_koshi(&["invite", "--revoke", &device_name]);
    assert_eq!(revoke_output.exit_code, Some(0), "{revoke_output:?}");
    assert_eq!(
        run_piped_join(joining_home.path(), &code_text),
        build_failed_output(
            "the access that this code gave has ended. Run `koshi invite` on desk again.",
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(
        run_piped_join(
            joining_home.path(),
            &format_code(&serving_machine.create_invite_code())
        ),
        build_joined_output("desk"),
        "a new code gives access again"
    );
    let rejoined_server = load_saved_server(joining_home.path());
    assert_ne!(
        rejoined_server.connection_token,
        joined_server.connection_token
    );
    assert_eq!(rejoined_server.added_at, joined_server.added_at);
}

#[test]
fn a_code_with_line_breaks_and_spaces_joins() {
    let (_serving_machine, invite_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    let code_text = format_code(&invite_code);

    assert_eq!(
        run_piped_join(
            joining_home.path(),
            &format!("  {}\r\n  {} \n\n", &code_text[..40], &code_text[40..])
        ),
        build_joined_output("desk")
    );
}

#[test]
fn a_text_that_is_no_code_of_this_build_saves_nothing() {
    let joining_home = build_short_test_directory();
    let code_text = format_code(&build_stand_in_code("127.0.0.1:1", &"ab".repeat(32)));
    let not_whole_text = "This is not a whole koshi invite code. Copy it again.";

    for (input_text, expected_text) in [
        ("", not_whole_text),
        ("hello", not_whole_text),
        (&code_text[..code_text.len() - 4], not_whole_text),
        (
            "koshi-invite/2:AAAA",
            "This code has format 2, and this koshi reads format 1. Install the same koshi version on both machines.",
        ),
    ] {
        assert_eq!(
            run_piped_join(joining_home.path(), input_text),
            build_failed_output(expected_text, CliExitCode::RuntimeAction),
            "for {input_text:?}"
        );
    }
    assert_eq!(load_saved_servers(joining_home.path()), Vec::new());
}

#[test]
fn a_code_on_the_command_line_is_refused_and_not_repeated() {
    let joining_home = build_short_test_directory();
    let code_text = format_code(&build_stand_in_code("127.0.0.1:1", &"ab".repeat(32)));

    assert_eq!(
        run_koshi_under_home(joining_home.path(), &["join", "--invite", &code_text]),
        build_failed_output(
            "invalid arguments: a code is not given on the command line, where the other accounts of this machine can read it. Run `koshi join --invite` alone and paste the code when it asks",
            CliExitCode::UsageOrConfig
        )
    );
    assert_eq!(load_saved_servers(joining_home.path()), Vec::new());
}

#[test]
fn a_code_another_device_used_and_a_cancelled_code_save_nothing() {
    let (serving_machine, used_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    assert_eq!(
        use_code_as_device(&used_code, "phone", &ConnectionToken::generate()),
        INVITE_REDEEMED
    );
    let cancelled_code = serving_machine.create_invite_code();
    let cancel_output = serving_machine.run_koshi(&["invite", "--cancel"]);
    assert_eq!(cancel_output.exit_code, Some(0), "{cancel_output:?}");

    for (invite_code, expected_text) in [
        (
            used_code,
            "phone used this code. Run `koshi invite` on desk again.",
        ),
        (
            cancelled_code,
            "desk does not know this code. Run `koshi invite` on desk again.",
        ),
    ] {
        assert_eq!(
            run_piped_join(joining_home.path(), &format_code(&invite_code)),
            build_failed_output(expected_text, CliExitCode::RuntimeAction)
        );
        assert_eq!(load_saved_servers(joining_home.path()), Vec::new());
    }
}

/// A machine that sent `invite_code` and lost the link before the answer came:
/// the server holds the grant, and the machine at `joining_home` still waits.
/// Gives the lasting secret of that join.
fn lose_join_answer(joining_home: &Path, invite_code: &InviteCode) -> ConnectionToken {
    let mut server_store = ServerStore::new();
    let waiting_server = server_store.save_pending_join(invite_code, None, SystemTime::now());
    write_saved_server_store(joining_home, server_store.saved_servers);
    assert_eq!(
        use_code_as_device(invite_code, "laptop", &waiting_server.connection_token),
        INVITE_REDEEMED
    );
    waiting_server.connection_token
}

#[test]
fn a_join_whose_answer_was_lost_finishes_with_the_same_code() {
    let (serving_machine, invite_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    let granted_token = lose_join_answer(joining_home.path(), &invite_code);

    assert_eq!(
        run_piped_join(joining_home.path(), &format_code(&invite_code)),
        build_joined_output("desk")
    );

    let joined_server = load_saved_server(joining_home.path());
    assert_eq!(joined_server.connection_token, granted_token);
    assert_eq!(joined_server.pending_join, None);
    let grant_listing = serving_machine.run_koshi(&["invite", "--list"]);
    assert_eq!(
        grant_listing.standard_output.matches("laptop").count(),
        1,
        "{grant_listing:?}"
    );
}

#[test]
fn a_join_whose_answer_was_lost_finishes_with_the_next_connection_to_the_saved_server() {
    for listing_arguments in [
        &["list-sessions", "--remote", "desk"][..],
        &["list-sessions"][..],
    ] {
        let (_serving_machine, invite_code) = ServingMachine::start_with_invite();
        let joining_home = build_short_test_directory();
        let granted_token = lose_join_answer(joining_home.path(), &invite_code);

        let listing_output = run_koshi_under_home(joining_home.path(), listing_arguments);

        assert_eq!(listing_output.standard_error, "", "{listing_arguments:?}");
        assert_eq!(listing_output.exit_code, Some(0));
        let joined_server = load_saved_server(joining_home.path());
        assert_eq!(joined_server.connection_token, granted_token);
        assert_eq!(joined_server.pending_join, None);
    }
}

#[test]
fn a_link_cut_before_the_answer_keeps_the_code_and_the_same_code_finishes_the_join() {
    let (server_address, certificate_fingerprint) =
        spawn_scripted_remote_server(vec![Vec::new(), vec![INVITE_REDEEMED]].into_iter());
    let invite_code = build_stand_in_code(&server_address, &certificate_fingerprint);
    let joining_home = build_short_test_directory();

    let cut_output = run_piped_join(joining_home.path(), &format_code(&invite_code));

    assert_eq!(
        cut_output.exit_code,
        Some(CliExitCode::IpcUnavailable.get_exit_code()),
        "{cut_output:?}"
    );
    assert!(
        cut_output.standard_error.ends_with(
            "\n  this machine keeps the code: `koshi join --remote desk` finishes the join \
             once desk answers. A code works for 10 minutes.\n"
        ),
        "{cut_output:?}"
    );
    let waiting_server = load_saved_server(joining_home.path());
    assert!(waiting_server.is_saved_by_pending_join());
    let remote_listing = run_koshi_under_home(joining_home.path(), &["remote", "list"]);
    assert!(
        remote_listing.standard_output.contains("join not finished"),
        "{remote_listing:?}"
    );

    assert_eq!(
        run_piped_join(joining_home.path(), &format_code(&invite_code)),
        build_joined_output("desk")
    );
    let joined_server = load_saved_server(joining_home.path());
    assert_eq!(
        joined_server.connection_token,
        waiting_server.connection_token
    );
    assert_eq!(joined_server.pending_join, None);
}

#[test]
fn a_join_finishes_on_an_attach_and_a_server_with_no_session_stays_saved() {
    let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
        vec![
            Vec::new(),
            vec![INVITE_REDEEMED],
            vec![
                WELCOME,
                RemoteServerFrame::Sessions(RemoteSessionListing {
                    session_rows: Vec::new(),
                    has_whole_machine_grant: true,
                    unanswered_session_count: 0,
                }),
            ],
        ]
        .into_iter(),
    );
    let invite_code = build_stand_in_code(&server_address, &certificate_fingerprint);
    let joining_home = build_short_test_directory();
    run_piped_join(joining_home.path(), &format_code(&invite_code));

    let attach_output = run_koshi_under_home(joining_home.path(), &["join", "--remote", "desk"]);

    assert_eq!(
        attach_output.exit_code,
        Some(CliExitCode::SessionNotFound.get_exit_code()),
        "{attach_output:?}"
    );
    assert_eq!(
        load_saved_server(joining_home.path()).pending_join,
        None,
        "the attach finished the join"
    );
}

#[test]
fn a_code_that_gives_nothing_keeps_the_access_of_a_join_whose_answer_was_lost() {
    let (serving_machine, used_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    let granted_token = lose_join_answer(joining_home.path(), &used_code);
    let cancelled_code = serving_machine.create_invite_code();
    let cancel_output = serving_machine.run_koshi(&["invite", "--cancel"]);
    assert_eq!(cancel_output.exit_code, Some(0), "{cancel_output:?}");

    assert_eq!(
        run_piped_join(joining_home.path(), &format_code(&cancelled_code)),
        build_joined_output("desk")
    );

    let joined_server = load_saved_server(joining_home.path());
    assert_eq!(joined_server.connection_token, granted_token);
    assert_eq!(joined_server.pending_join, None);
    let listing_output =
        run_koshi_under_home(joining_home.path(), &["list-sessions", "--remote", "desk"]);
    assert_eq!(listing_output.standard_error, "");
    assert_eq!(listing_output.exit_code, Some(0));
}

#[test]
fn an_ended_code_saves_nothing_and_a_grant_the_server_could_not_save_keeps_the_code() {
    for (invite_refusal, expected_text, is_server_kept) in [
        (
            InviteRefusal::CodeEnded,
            "this code ended. Run `koshi invite` on desk again.",
            false,
        ),
        (
            InviteRefusal::JoinNotSaved,
            "desk could not save the access of this machine. The code still works for 10 \
             minutes after it was made: run `koshi join --invite` with it again",
            true,
        ),
    ] {
        let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
            vec![vec![RemoteServerFrame::InviteRefused { invite_refusal }]].into_iter(),
        );
        let joining_home = build_short_test_directory();

        assert_eq!(
            run_piped_join(
                joining_home.path(),
                &format_code(&build_stand_in_code(
                    &server_address,
                    &certificate_fingerprint
                ))
            ),
            build_failed_output(expected_text, CliExitCode::RuntimeAction)
        );
        let waiting_joins: Vec<bool> = load_saved_servers(joining_home.path())
            .iter()
            .map(SavedServer::is_saved_by_pending_join)
            .collect();
        assert_eq!(
            waiting_joins,
            if is_server_kept { vec![true] } else { vec![] }
        );
    }
}

#[test]
fn a_refused_new_code_leaves_the_saved_server_with_the_secret_it_had() {
    let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
        vec![vec![RemoteServerFrame::InviteRefused {
            invite_refusal: InviteRefusal::CodeEnded,
        }]]
        .into_iter(),
    );
    let joining_home = build_short_test_directory();
    let known_server = build_saved_server(
        "work",
        server_address.clone(),
        Some(certificate_fingerprint.clone()),
    );
    write_saved_server_store(joining_home.path(), vec![known_server.clone()]);

    assert_eq!(
        run_piped_join(
            joining_home.path(),
            &format_code(&build_stand_in_code(
                &server_address,
                &certificate_fingerprint
            ))
        ),
        build_failed_output(
            "this code ended. Run `koshi invite` on work again.",
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(load_saved_server(joining_home.path()), known_server);
}

/// The answer to a code that ended.
const CODE_ENDED: RemoteServerFrame = RemoteServerFrame::InviteRefused {
    invite_refusal: InviteRefusal::CodeEnded,
};

/// Save `work`, a server at `server_address` with an earlier secret, under
/// `joining_home`, with one join pending for each code of `waiting_codes`. Gives
/// `work` as it was before the joins, and the lasting secret the joins ask for.
fn write_server_with_waiting_codes(
    joining_home: &Path,
    server_address: &str,
    waiting_codes: &[&InviteCode],
) -> (SavedServer, ConnectionToken) {
    let known_server = build_saved_server(
        "work",
        server_address.to_string(),
        Some(waiting_codes[0].certificate_fingerprint.clone()),
    );
    let mut server_store = ServerStore::new();
    server_store.saved_servers = vec![known_server.clone()];
    for waiting_code in waiting_codes {
        server_store.save_pending_join(waiting_code, None, SystemTime::now());
    }
    let pending_join = server_store.saved_servers[0]
        .pending_join
        .clone()
        .expect("the join is pending");
    write_saved_server_store(joining_home, server_store.saved_servers);
    (known_server, pending_join.granted_token)
}

#[test]
fn a_refused_code_joins_with_an_earlier_code_that_still_waits() {
    let (server_address, certificate_fingerprint) =
        spawn_scripted_remote_server(vec![vec![CODE_ENDED], vec![INVITE_REDEEMED]].into_iter());
    let first_code = build_stand_in_code(&server_address, &certificate_fingerprint);
    let second_code = build_stand_in_code(&server_address, &certificate_fingerprint);
    let joining_home = build_short_test_directory();
    let (known_server, granted_token) =
        write_server_with_waiting_codes(joining_home.path(), &server_address, &[&first_code]);

    assert_eq!(
        run_piped_join(joining_home.path(), &format_code(&second_code)),
        build_joined_output("work")
    );

    let joined_server = load_saved_server(joining_home.path());
    assert_ne!(granted_token, known_server.connection_token);
    assert_eq!(joined_server.connection_token, granted_token);
    assert_eq!(joined_server.pending_join, None);
}

#[test]
fn a_join_saves_the_address_that_answered_when_only_a_refused_code_has_it() {
    let (server_address, certificate_fingerprint) =
        spawn_scripted_remote_server(vec![vec![CODE_ENDED], vec![INVITE_REDEEMED]].into_iter());
    let closed_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    let closed_address = format!("{}:{closed_port}", Ipv4Addr::LOCALHOST);
    let joining_home = build_short_test_directory();
    write_server_with_waiting_codes(
        joining_home.path(),
        &closed_address,
        &[&build_stand_in_code(
            &closed_address,
            &certificate_fingerprint,
        )],
    );

    assert_eq!(
        run_piped_join(
            joining_home.path(),
            &format_code(&build_stand_in_code(
                &server_address,
                &certificate_fingerprint
            ))
        ),
        build_joined_output("work")
    );

    assert_eq!(
        load_saved_server(joining_home.path())
            .server_addresses
            .list_addresses(),
        [server_address, closed_address]
    );
}

#[test]
fn a_connection_sends_every_waiting_code_until_the_server_takes_one() {
    for listing_arguments in [
        &["list-sessions", "--remote", "work"][..],
        &["list-sessions"][..],
    ] {
        let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
            vec![
                vec![CODE_ENDED],
                vec![INVITE_REDEEMED],
                vec![
                    WELCOME,
                    RemoteServerFrame::Sessions(RemoteSessionListing {
                        session_rows: Vec::new(),
                        has_whole_machine_grant: true,
                        unanswered_session_count: 0,
                    }),
                ],
            ]
            .into_iter(),
        );
        let first_code = build_stand_in_code(&server_address, &certificate_fingerprint);
        let second_code = build_stand_in_code(&server_address, &certificate_fingerprint);
        let joining_home = build_short_test_directory();
        let (_, granted_token) = write_server_with_waiting_codes(
            joining_home.path(),
            &server_address,
            &[&first_code, &second_code],
        );

        let listing_output = run_koshi_under_home(joining_home.path(), listing_arguments);

        assert_eq!(listing_output.standard_error, "", "{listing_arguments:?}");
        let joined_server = load_saved_server(joining_home.path());
        assert_eq!(joined_server.connection_token, granted_token);
        assert_eq!(joined_server.pending_join, None);
    }
}

#[test]
fn a_join_whose_every_code_is_refused_names_the_new_code_and_leaves_the_server_as_it_was() {
    let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
        vec![
            vec![CODE_ENDED],
            vec![RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::UnknownCode,
            }],
        ]
        .into_iter(),
    );
    let first_code = build_stand_in_code(&server_address, &certificate_fingerprint);
    let second_code = build_stand_in_code(&server_address, &certificate_fingerprint);
    let joining_home = build_short_test_directory();
    let (known_server, _) =
        write_server_with_waiting_codes(joining_home.path(), &server_address, &[&first_code]);

    assert_eq!(
        run_piped_join(joining_home.path(), &format_code(&second_code)),
        build_failed_output(
            "this code ended. Run `koshi invite` on work again.",
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(load_saved_server(joining_home.path()), known_server);
}

#[test]
fn a_connection_whose_waiting_code_is_refused_uses_the_access_the_server_gave_before() {
    let (serving_machine, invite_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    assert_eq!(
        run_piped_join(joining_home.path(), &format_code(&invite_code)),
        build_joined_output("desk")
    );
    let joined_server = load_saved_server(joining_home.path());
    let cancelled_code = serving_machine.create_invite_code();
    let cancel_output = serving_machine.run_koshi(&["invite", "--cancel"]);
    assert_eq!(cancel_output.exit_code, Some(0), "{cancel_output:?}");
    let mut server_store = ServerStore::new();
    server_store.saved_servers = vec![joined_server.clone()];
    server_store.save_pending_join(&cancelled_code, None, SystemTime::now());
    write_saved_server_store(joining_home.path(), server_store.saved_servers);

    let listing_output =
        run_koshi_under_home(joining_home.path(), &["list-sessions", "--remote", "desk"]);

    assert_eq!(listing_output.standard_error, "");
    assert_eq!(listing_output.exit_code, Some(0));
    let listed_server = load_saved_server(joining_home.path());
    assert_eq!(listed_server.pending_join, None);
    assert_eq!(
        listed_server.connection_token,
        joined_server.connection_token
    );
}

#[test]
fn a_second_machine_of_one_name_gets_a_number_and_a_line_says_so() {
    let (server_address, certificate_fingerprint) =
        spawn_scripted_remote_server(vec![vec![INVITE_REDEEMED]].into_iter());
    let joining_home = build_short_test_directory();
    let other_server = build_saved_server("desk", server_address.clone(), Some("ab".repeat(32)));
    write_saved_server_store(joining_home.path(), vec![other_server.clone()]);

    let join_output = run_piped_join(
        joining_home.path(),
        &format_code(&build_stand_in_code(
            &server_address,
            &certificate_fingerprint,
        )),
    );

    assert_eq!(
        join_output.standard_output,
        "Another saved server is named desk, so this one is desk-2.\n\
         Saved desk-2. Run `koshi join --remote desk-2` to open its sessions, or `koshi \
         --headless --remote desk-2` to start one.\n"
    );
    let saved_servers = load_saved_servers(joining_home.path());
    assert_eq!(saved_servers.len(), 2);
    assert_eq!(saved_servers[0], other_server);
    assert_eq!(saved_servers[1].server_name.as_deref(), Some("desk-2"));
}

/// The machine at `server_address` saved three times: `desk-home`, a server with
/// no name at `192.0.2.30:7654`, and `desk-tailnet`, used last.
fn build_three_records_of_one_machine(
    server_address: &str,
    certificate_fingerprint: &str,
) -> Vec<SavedServer> {
    let build_record = |server_name: &str, record_address: &str| {
        build_saved_server(
            server_name,
            record_address.to_string(),
            Some(certificate_fingerprint.to_string()),
        )
    };
    vec![
        build_record("desk-home", server_address),
        SavedServer {
            server_name: None,
            ..build_record("", "192.0.2.30:7654")
        },
        SavedServer {
            last_used_at: Some(SystemTime::UNIX_EPOCH),
            ..build_record("desk-tailnet", "192.0.2.20:7654")
        },
    ]
}

/// The lines that name each server of [`build_three_records_of_one_machine`] that
/// becomes part of `desk-tailnet`.
const MERGING_LINES: &str =
    "desk-home is the same machine as desk-tailnet. Once desk-tailnet lets \
    this machine in, desk-home becomes part of desk-tailnet and is no longer saved. Use \
    desk-tailnet in its place.\n\
    192.0.2.30:7654 is the same machine as desk-tailnet. Once desk-tailnet lets this machine in, \
    192.0.2.30:7654 becomes part of desk-tailnet and is no longer saved. Use desk-tailnet in its \
    place.\n";

#[test]
fn records_of_one_machine_become_one_and_a_line_names_each_of_them() {
    let (server_address, certificate_fingerprint) =
        spawn_scripted_remote_server(vec![vec![INVITE_REDEEMED]].into_iter());
    let joining_home = build_short_test_directory();
    write_saved_server_store(
        joining_home.path(),
        build_three_records_of_one_machine(&server_address, &certificate_fingerprint),
    );

    let join_output = run_piped_join(
        joining_home.path(),
        &format_code(&build_stand_in_code(
            &server_address,
            &certificate_fingerprint,
        )),
    );

    assert_eq!(
        join_output.standard_output,
        format!(
            "{MERGING_LINES}Saved desk-tailnet. Run `koshi join --remote desk-tailnet` to open \
             its sessions, or `koshi --headless --remote desk-tailnet` to start one.\n"
        )
    );
    assert_eq!(
        load_saved_server(joining_home.path())
            .server_addresses
            .list_addresses(),
        [
            server_address,
            "192.0.2.20:7654".to_string(),
            "192.0.2.30:7654".to_string()
        ]
    );
}

#[test]
fn a_join_with_no_answer_names_the_records_that_a_later_connection_merges() {
    let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
        vec![
            Vec::new(),
            vec![INVITE_REDEEMED],
            vec![
                WELCOME,
                RemoteServerFrame::Sessions(RemoteSessionListing {
                    session_rows: Vec::new(),
                    has_whole_machine_grant: true,
                    unanswered_session_count: 0,
                }),
            ],
        ]
        .into_iter(),
    );
    let joining_home = build_short_test_directory();
    write_saved_server_store(
        joining_home.path(),
        build_three_records_of_one_machine(&server_address, &certificate_fingerprint),
    );

    let join_output = run_piped_join(
        joining_home.path(),
        &format_code(&build_stand_in_code(
            &server_address,
            &certificate_fingerprint,
        )),
    );

    assert_eq!(
        join_output.exit_code,
        Some(CliExitCode::IpcUnavailable.get_exit_code()),
        "{join_output:?}"
    );
    assert_eq!(join_output.standard_output, MERGING_LINES);
    assert_eq!(load_saved_servers(joining_home.path()).len(), 3);

    run_koshi_under_home(
        joining_home.path(),
        &["list-sessions", "--remote", "desk-tailnet"],
    );

    assert_eq!(
        load_saved_server(joining_home.path())
            .server_name
            .as_deref(),
        Some("desk-tailnet")
    );
}

#[test]
fn a_code_of_this_machine_saves_nothing_and_names_the_local_attach() {
    let (serving_machine, invite_code) = ServingMachine::start_with_invite();

    assert_eq!(
        run_piped_join(
            serving_machine.home_directory.path(),
            &format_code(&invite_code)
        ),
        build_failed_output(
            "this code is from this machine. Run `koshi join` to open its sessions",
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(
        load_saved_servers(serving_machine.home_directory.path()),
        Vec::new()
    );
}

/// The question `koshi join --invite` asks in a terminal.
const CODE_QUESTION: &str = "Paste the code from `koshi invite`: ";

/// The question `koshi join --invite` asks after a text that is not a whole code.
const REST_QUESTION: &str = "This is not a whole koshi invite code. Paste the rest of it, or the \
                             whole code again: ";

/// Start `koshi join --invite` in a terminal under `joining_home`, and wait for its
/// question.
fn start_terminal_join(joining_home: &Path) -> TerminalKoshiCommand {
    let terminal_join = start_terminal_koshi_command(joining_home, &["join", "--invite"], &[]);
    terminal_join.wait_for_terminal_text(CODE_QUESTION);
    terminal_join
}

#[test]
fn a_code_pasted_in_a_terminal_in_two_parts_is_not_shown_and_opens_the_session() {
    let (serving_machine, invite_code) = ServingMachine::start_with_invite();
    let runtime_directory =
        resolve_runtime_directory_under_home(serving_machine.home_directory.path());
    let created_session = create_session(&mut connect_to_router(&runtime_directory));
    let session_id = created_session.session_id;
    let _session_processes = RunningSessions {
        runtime_directory: runtime_directory.clone(),
        session_addresses: vec![created_session],
    };
    let joining_home = build_short_test_directory();
    let code_text = format_code(&invite_code);
    let (first_part, last_part) = code_text.split_at(80);

    let mut terminal_join = start_terminal_join(joining_home.path());
    terminal_join.type_text(&format!("{first_part}\r"));
    terminal_join.wait_for_terminal_text(REST_QUESTION);
    terminal_join.type_text(&format!("{last_part}\r"));
    terminal_join.wait_for_terminal_text("Saved desk. Opening its sessions.");
    wait_for_client_count(&runtime_directory, session_id, 1, || {
        terminal_join.read_terminal_text()
    });

    let terminal_text = terminal_join.read_terminal_text();
    assert!(!terminal_text.contains(&first_part[..40]));
    assert!(!terminal_text.contains(&last_part[..20]));
    assert_eq!(load_saved_server(joining_home.path()).pending_join, None);
}

#[test]
fn a_join_of_a_machine_with_no_session_asks_to_start_one_and_no_starts_none() {
    let (serving_machine, invite_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();

    let mut terminal_join = start_terminal_join(joining_home.path());
    terminal_join.type_text(&format!("{}\r", format_code(&invite_code)));
    terminal_join.wait_for_terminal_text("Saved desk. Opening its sessions.");
    terminal_join.wait_for_terminal_text("desk runs no session. Start one? [Y/n] ");
    terminal_join.type_text("n\r");

    assert_eq!(terminal_join.wait_for_exit().code(), Some(0));
    let runtime_directory =
        resolve_runtime_directory_under_home(serving_machine.home_directory.path());
    assert_eq!(
        koshi_link::ipc_client::list_advertised_sessions(&runtime_directory),
        Ok(Vec::new())
    );
    assert_eq!(
        load_saved_server(joining_home.path())
            .server_name
            .as_deref(),
        Some("desk")
    );
}

#[test]
fn an_interrupt_at_the_question_saves_nothing() {
    let joining_home = build_short_test_directory();

    let mut terminal_join = start_terminal_join(joining_home.path());
    terminal_join.type_text("\u{3}");

    terminal_join.wait_for_terminal_text("koshi: Stopped. Nothing was saved.");
    assert_eq!(
        terminal_join.wait_for_exit().code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
    assert_eq!(load_saved_servers(joining_home.path()), Vec::new());
}

#[test]
fn a_typed_address_reaches_a_machine_that_no_address_of_the_code_reaches() {
    let (_serving_machine, invite_code) = ServingMachine::start_with_invite();
    let joining_home = build_short_test_directory();
    let server_address = invite_code.list_server_addresses().remove(0);
    let unreachable_code = InviteCode {
        port: 1,
        ..invite_code
    };

    assert_eq!(
        run_piped_join_with(
            joining_home.path(),
            &["--remote", &server_address],
            &format_code(&unreachable_code)
        ),
        build_joined_output("desk")
    );
    let joined_server = load_saved_server(joining_home.path());
    assert_eq!(
        joined_server.server_addresses.list_addresses(),
        [server_address.clone(), "127.0.0.1:1".to_string()]
    );
    assert_eq!(joined_server.last_reached_address, Some(server_address));
}

#[test]
fn a_typed_address_that_is_no_address_is_refused_before_the_code_is_read() {
    let joining_home = build_short_test_directory();

    assert_eq!(
        run_piped_join_with(joining_home.path(), &["--remote", "desk"], ""),
        build_failed_output(
            "invalid arguments: with --invite, --remote takes the address of the machine that \
             made the code, such as desk.example.com:7654, not `desk`",
            CliExitCode::UsageOrConfig
        )
    );
}

#[test]
fn the_command_a_terminal_of_koshi_0_7_runs_after_a_restart_joins_its_session() {
    let home_directory = build_short_test_directory();
    let _router = RouterStartedByClient {
        runtime_directory: resolve_runtime_directory_under_home(home_directory.path()),
    };
    let session_id_text = "session-11111111-1111-4111-8111-111111111111";

    let released_output = run_koshi_under_home(home_directory.path(), &["attach", session_id_text]);

    assert_eq!(
        released_output,
        run_koshi_under_home(home_directory.path(), &["join", session_id_text])
    );
    assert_eq!(
        released_output.exit_code,
        Some(CliExitCode::IpcUnavailable.get_exit_code()),
        "{released_output:?}"
    );
    for remote_arguments in [
        &["--remote", "desk"][..],
        &["--remote", "desk", session_id_text],
    ] {
        let printed_command_output = run_koshi_under_home(
            home_directory.path(),
            &[&["attach"], remote_arguments].concat(),
        );
        assert_eq!(
            printed_command_output,
            run_koshi_under_home(
                home_directory.path(),
                &[&["join"], remote_arguments].concat()
            )
        );
        assert!(
            printed_command_output.standard_error.contains("desk"),
            "{printed_command_output:?}"
        );
    }
    assert_eq!(
        run_koshi_under_home(home_directory.path(), &["attach"]),
        build_failed_output(
            "invalid arguments: `koshi attach` is now `koshi join`. It takes the same session and the same `--remote`",
            CliExitCode::UsageOrConfig
        )
    );
}
