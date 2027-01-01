//! `koshi join --remote desk` collects the invite that `koshi invite --tailscale
//! laptop` left on `desk`, saves `desk` and opens its sessions.
//!
//! Two test homes stand for two machines, `desk` and `laptop`. Each one has a
//! stand-in `tailscale` that prints its own status, and both devices are at
//! loopback there. No connection leaves this machine. A server that answers in a
//! chosen way is a TLS server that the test runs.

mod common;

use std::ffi::OsStr;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::SystemTime;

use koshi_core::command::CliExitCode;
use koshi_core::notification::end_sentence;
use koshi_ipc::invite_code::{parse_invite_code, InviteAddress, InviteCode};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{
    resolve_server_store_path, SavedServer, ServerAddresses, ServerStore,
};
use koshi_ipc::remote_wire::{
    RemoteServerFrame, RemoteSessionListing, CONNECTION_LIMIT_MESSAGE,
    CONNECTION_NOT_SERVED_MESSAGE, REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
};
use koshi_test_support::tcp_port::find_unassigned_port;
use serde_json::json;
use tempfile::TempDir;

use common::tailscale_stand_in::{
    build_device_json, build_tailscale_search_path, count_tailscale_runs, run_koshi_with_tailscale,
    write_tailscale_status, BOB_USER_ID, EVE_USER_ID, TAILSCALE_DIRECTORY_VARIABLE_NAME,
};
use common::terminal_client::start_terminal_koshi_command;
use common::{
    build_saved_server, build_short_test_directory, connect_to_router, create_session,
    resolve_data_directory_under_home, resolve_runtime_directory_under_home, wait_for_client_count,
    write_saved_server_store, write_test_config, KoshiRunOutput, RouterStartedByClient,
    RunningSessions,
};
use koshi_test_support::stand_in_remote_server::spawn_stand_in_remote_server;

/// How many free ports a scene tries before it gives up.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// The refusal of `desk` when no invite waits for `laptop`, for the server named
/// `server_reference` on `laptop`.
fn build_no_invite_text(server_reference: &str) -> String {
    format!(
        "desk has no invite for laptop. Run `koshi invite --tailscale laptop` on desk, then `koshi join --remote {server_reference}` here."
    )
}

/// The machine `desk`: a test home whose router listens on every IPv4 address.
struct Desk {
    /// Ends the router when it drops.
    _router: RouterStartedByClient,
    home_directory: TempDir,
    port: u16,
}

impl Desk {
    /// Start `desk` with an invite that waits for `laptop`. Tries a new port each
    /// time another program took it.
    fn start_with_invite() -> Desk {
        for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
            let home_directory = build_short_test_directory();
            let port = find_unassigned_port(&[Ipv4Addr::UNSPECIFIED.into()]);
            write_test_config(
                home_directory.path(),
                &format!("version 2\nremote-listen \"0.0.0.0:{port}\"\n"),
            );
            write_tailscale_status(
                home_directory.path(),
                "Running",
                &build_device_json(
                    "nDesk",
                    "desk.example-tailnet.ts.net.",
                    Ipv4Addr::LOCALHOST,
                    BOB_USER_ID,
                ),
                &build_device_json(
                    "nLaptop",
                    "laptop.example-tailnet.ts.net.",
                    Ipv4Addr::LOCALHOST,
                    BOB_USER_ID,
                ),
            );
            let desk = Desk {
                _router: RouterStartedByClient {
                    runtime_directory: resolve_runtime_directory_under_home(home_directory.path()),
                },
                home_directory,
                port,
            };
            if desk
                .run_koshi(&["invite", "--tailscale", "laptop"])
                .exit_code
                == Some(0)
            {
                return desk;
            }
        }
        panic!("no free port opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
    }

    /// Run `koshi <arguments>` on `desk`.
    fn run_koshi(&self, arguments: &[&str]) -> KoshiRunOutput {
        run_koshi_with_tailscale(self.home_directory.path(), arguments)
    }

    /// Run `koshi <arguments>` on `desk`, which must succeed.
    fn run_koshi_well(&self, arguments: &[&str]) -> KoshiRunOutput {
        let run_output = self.run_koshi(arguments);
        assert_eq!(run_output.exit_code, Some(0), "{run_output:?}");
        run_output
    }

    /// The word that leads to `desk` from `laptop`: `desk:<port>`.
    fn format_server_reference(&self) -> String {
        format!("desk:{}", self.port)
    }
}

/// The machine `laptop`: a test home with no koshi config.
struct Laptop {
    home_directory: TempDir,
}

impl Laptop {
    /// `laptop` with a running Tailscale, where bob owns `desk` too.
    fn new() -> Laptop {
        let laptop = Laptop {
            home_directory: build_short_test_directory(),
        };
        laptop.write_status("Running", Ipv4Addr::LOCALHOST, BOB_USER_ID);
        laptop
    }

    /// Write the status of the Tailscale on `laptop`: its state, the address of
    /// `laptop`, and the owner of `desk`.
    fn write_status(
        &self,
        backend_state: &str,
        laptop_ip_address: Ipv4Addr,
        desk_owner_user_id: i64,
    ) {
        write_tailscale_status(
            self.home_directory.path(),
            backend_state,
            &build_device_json(
                "nLaptop",
                "laptop.example-tailnet.ts.net.",
                laptop_ip_address,
                BOB_USER_ID,
            ),
            &build_device_json(
                "nDesk",
                "desk.example-tailnet.ts.net.",
                Ipv4Addr::LOCALHOST,
                desk_owner_user_id,
            ),
        );
    }

    /// Run `koshi <arguments>` on `laptop`.
    fn run_koshi(&self, arguments: &[&str]) -> KoshiRunOutput {
        run_koshi_with_tailscale(self.home_directory.path(), arguments)
    }

    /// Run `koshi join --remote <server_reference>` on `laptop`.
    fn join(&self, server_reference: &str) -> KoshiRunOutput {
        self.run_koshi(&["join", "--remote", server_reference])
    }

    /// How many times koshi asked the Tailscale on `laptop`.
    fn count_tailscale_runs(&self) -> usize {
        count_tailscale_runs(self.home_directory.path())
    }

    /// The servers that `laptop` saved.
    fn load_saved_servers(&self) -> Vec<SavedServer> {
        ServerStore::load_server_store_from_path(&resolve_server_store_path(
            &resolve_data_directory_under_home(self.home_directory.path()),
        ))
        .expect("the saved servers are read")
        .saved_servers
    }

    /// The one server that `laptop` saved.
    fn load_saved_server(&self) -> SavedServer {
        let mut saved_servers = self.load_saved_servers();
        assert_eq!(saved_servers.len(), 1, "{saved_servers:?}");
        saved_servers.remove(0)
    }

    /// Check that the secret of the server saved as `desk` is admitted.
    fn assert_desk_admits_the_secret(&self) {
        let listing_output = self.run_koshi(&["list-sessions", "--remote", "desk"]);
        assert_eq!(listing_output.standard_error, "");
        assert_eq!(listing_output.exit_code, Some(0));
    }
}

/// What a join that saved `desk` prints with no terminal.
fn build_joined_output() -> KoshiRunOutput {
    KoshiRunOutput {
        standard_output:
            "Saved desk. Run `koshi join --remote desk` to open its sessions, or `koshi \
                          --headless --remote desk` to start one.\n"
                .to_string(),
        standard_error: String::new(),
        exit_code: Some(0),
    }
}

/// The failure of a command for the server `server_label`, which runs no
/// session.
fn format_no_session_text(server_label: &str) -> String {
    format!("{server_label} runs no session. `koshi --headless --remote {server_label}` starts one")
}

/// What a command that failed with `error_text` prints.
fn build_failed_output(error_text: &str, cli_exit_code: CliExitCode) -> KoshiRunOutput {
    KoshiRunOutput {
        standard_output: String::new(),
        standard_error: format!("koshi: {}\n", end_sentence(error_text)),
        exit_code: Some(cli_exit_code.get_exit_code()),
    }
}

#[test]
fn one_command_on_each_machine_saves_desk_and_later_joins_ask_no_tailscale() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();

    assert_eq!(
        laptop.join(&desk.format_server_reference()),
        build_joined_output()
    );

    let saved_desk = laptop.load_saved_server();
    let desk_address = format!("127.0.0.1:{}", desk.port);
    assert_eq!(saved_desk.server_name.as_deref(), Some("desk"));
    assert_eq!(
        saved_desk.server_addresses.get_first_address(),
        desk_address
    );
    assert_eq!(saved_desk.last_reached_address, Some(desk_address));
    assert_eq!(saved_desk.pending_join, None);
    assert_eq!(laptop.count_tailscale_runs(), 1);

    laptop.write_status("Stopped", Ipv4Addr::LOCALHOST, BOB_USER_ID);
    laptop.assert_desk_admits_the_secret();
    assert_eq!(
        laptop.join("desk"),
        build_failed_output(
            &format_no_session_text("desk"),
            CliExitCode::SessionNotFound
        ),
        "desk admits laptop and runs no session"
    );
    assert_eq!(
        laptop.count_tailscale_runs(),
        1,
        "a saved name runs no Tailscale program"
    );
}

#[test]
fn a_device_with_no_invite_saves_nothing_and_names_the_command() {
    let desk = Desk::start_with_invite();
    desk.run_koshi_well(&["invite", "--cancel"]);
    let laptop = Laptop::new();
    let server_reference = desk.format_server_reference();

    assert_eq!(
        laptop.join(&server_reference),
        build_failed_output(
            &build_no_invite_text(&server_reference),
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(laptop.load_saved_servers(), Vec::new());
}

#[test]
fn a_new_invite_brings_back_a_device_whose_access_ended_also_from_the_local_network() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();
    assert_eq!(
        laptop.join(&desk.format_server_reference()),
        build_joined_output()
    );
    // Only the address of the local network answers, and no device of the
    // tailnet holds it. The other one leads to the device `desk`, and `desk`
    // listens on no IPv6 address.
    let mut desk_device = build_device_json(
        "nDesk",
        "desk.example-tailnet.ts.net.",
        Ipv4Addr::LOCALHOST,
        BOB_USER_ID,
    );
    desk_device["TailscaleIPs"] = json!([Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST]);
    write_tailscale_status(
        laptop.home_directory.path(),
        "Running",
        &build_device_json(
            "nLaptop",
            "laptop.example-tailnet.ts.net.",
            Ipv4Addr::LOCALHOST,
            BOB_USER_ID,
        ),
        &desk_device,
    );
    let mut saved_desk = laptop.load_saved_server();
    let local_address = format!("localhost:{}", desk.port);
    saved_desk.server_addresses =
        ServerAddresses::try_from(vec![local_address.clone(), format!("[::1]:{}", desk.port)])
            .expect("two addresses");
    saved_desk.last_reached_address = Some(local_address.clone());
    write_saved_server_store(laptop.home_directory.path(), vec![saved_desk.clone()]);
    desk.run_koshi_well(&["invite", "--revoke", "laptop"]);

    assert_eq!(
        laptop.join("desk"),
        build_failed_output(
            &format!(
                "the server {local_address} did not admit the connection: the token expired, was \
                 revoked, or was never granted on that machine. `koshi invite --list` on that machine \
                 shows when each grant expires or was revoked. to get access again, run `koshi \
                 invite` there, then `koshi join --invite` on this machine\n  {}",
                build_no_invite_text("desk")
            ),
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(laptop.load_saved_server(), saved_desk);

    desk.run_koshi_well(&["invite", "--tailscale", "laptop"]);
    assert_eq!(laptop.join("desk"), build_joined_output());
    let rejoined_desk = laptop.load_saved_server();
    assert_ne!(rejoined_desk.connection_token, saved_desk.connection_token);
    assert_eq!(rejoined_desk.added_at, saved_desk.added_at);
    laptop.assert_desk_admits_the_secret();
}

#[test]
fn a_saved_server_that_is_full_or_could_not_check_the_secret_is_asked_for_no_invite() {
    for refusal_message in [CONNECTION_LIMIT_MESSAGE, CONNECTION_NOT_SERVED_MESSAGE] {
        let (server_address, certificate_fingerprint) =
            spawn_stand_in_remote_server(vec![RemoteServerFrame::Refused {
                message: refusal_message.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            }]);
        let laptop = Laptop::new();
        let saved_desk = build_saved_server(
            "desk",
            server_address.clone(),
            Some(certificate_fingerprint),
        );
        write_saved_server_store(laptop.home_directory.path(), vec![saved_desk.clone()]);

        assert_eq!(
            laptop.join("desk"),
            build_failed_output(
                &format!("{refusal_message} (server {server_address})"),
                CliExitCode::RuntimeAction
            )
        );
        assert_eq!(laptop.count_tailscale_runs(), 0, "no invite was looked for");
        assert_eq!(laptop.load_saved_server(), saved_desk);
    }
}

#[test]
fn a_device_with_another_certificate_than_the_saved_one_gives_no_new_invite() {
    let (refusing_address, saved_fingerprint) =
        spawn_stand_in_remote_server(vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
            server_remote_protocol_versions: None,
        }]);
    let (device_address, device_fingerprint) = spawn_stand_in_remote_server(Vec::new());
    let local_address = refusing_address.replace("127.0.0.1", "localhost");
    let laptop = Laptop::new();
    let saved_desk = SavedServer {
        server_addresses: ServerAddresses::try_from(vec![
            local_address.clone(),
            device_address.clone(),
        ])
        .expect("two addresses"),
        ..build_saved_server("desk", String::new(), Some(saved_fingerprint.clone()))
    };
    write_saved_server_store(laptop.home_directory.path(), vec![saved_desk.clone()]);

    let refused_output = laptop.join("desk");

    let (access_text, collect_text) = refused_output
        .standard_error
        .split_once("\n  ")
        .expect("the refusal and the reason of the collect");
    assert!(
        access_text.starts_with(&format!(
            "koshi: the server {local_address} did not admit the connection: "
        )),
        "{access_text}"
    );
    assert_eq!(
        collect_text,
        format!(
            "IPC unavailable: the certificate {device_address} presented is not the expected one: \
             expected sha256:{saved_fingerprint}, presented sha256:{device_fingerprint}. the \
             secret was not sent. if that machine was installed again, run `koshi remote forget \
             desk` here and `koshi invite` there, then `koshi join --invite` here.\n"
        )
    );
    assert_eq!(laptop.load_saved_server(), saved_desk);
}

#[test]
fn a_code_that_ended_before_desk_answered_does_not_stop_a_new_invite() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();
    let ended_code = InviteCode {
        host_name: Some("desk".to_string()),
        invite_secret: ConnectionToken::generate(),
        invite_addresses: vec![InviteAddress::IpAddress(Ipv4Addr::LOCALHOST.into())],
        ..parse_invite_code(&desk.run_koshi_well(&["invite"]).standard_output)
            .expect("the printed code reads")
    };
    let mut server_store = ServerStore::new();
    server_store.save_pending_join(&ended_code, None, SystemTime::UNIX_EPOCH);
    write_saved_server_store(laptop.home_directory.path(), server_store.saved_servers);

    assert_eq!(laptop.join("desk"), build_joined_output());
    assert_eq!(laptop.load_saved_server().pending_join, None);
    laptop.assert_desk_admits_the_secret();
}

#[test]
fn a_code_that_waits_in_a_saved_server_is_used_when_its_device_is_named() {
    let desk = Desk::start_with_invite();
    desk.run_koshi_well(&["invite", "--cancel"]);
    let waiting_code = InviteCode {
        invite_addresses: vec![InviteAddress::IpAddress(Ipv4Addr::LOCALHOST.into())],
        ..parse_invite_code(&desk.run_koshi_well(&["invite"]).standard_output)
            .expect("the printed code reads")
    };
    let laptop = Laptop::new();
    let mut server_store = ServerStore {
        saved_servers: vec![build_saved_server(
            "office",
            "127.0.0.1:1".to_string(),
            Some(waiting_code.certificate_fingerprint.clone()),
        )],
        ..ServerStore::new()
    };
    server_store.save_pending_join(&waiting_code, None, SystemTime::UNIX_EPOCH);
    write_saved_server_store(laptop.home_directory.path(), server_store.saved_servers);

    let server_reference = desk.format_server_reference();
    assert_eq!(
        laptop.join(&server_reference),
        build_failed_output(
            &format_no_session_text(&server_reference),
            CliExitCode::SessionNotFound
        ),
        "desk took the code of office and runs no session"
    );

    let saved_office = laptop.load_saved_server();
    assert_eq!(saved_office.server_name.as_deref(), Some("office"));
    assert_eq!(saved_office.pending_join, None);
}

#[test]
fn a_join_with_no_terminal_names_the_command_for_the_session_the_person_named() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();

    assert_eq!(
        laptop.run_koshi(&["join", "--remote", &desk.format_server_reference(), "web"]),
        KoshiRunOutput {
            standard_output: "Saved desk. Run `koshi join --remote desk web` to open that \
                              session.\n"
                .to_string(),
            standard_error: String::new(),
            exit_code: Some(0),
        }
    );
}

#[test]
fn every_other_remote_command_keeps_its_refusal_and_asks_no_tailscale() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();

    for command_arguments in [
        ["list-sessions", "--remote", "desk"],
        ["new-pane", "--remote", "desk"],
    ] {
        assert_eq!(
            laptop.run_koshi(&command_arguments),
            build_failed_output(
                "invalid arguments: No saved server is named desk. Run `koshi remote list`.",
                CliExitCode::UsageOrConfig
            )
        );
    }
    assert_eq!(laptop.count_tailscale_runs(), 0);
    assert_eq!(
        laptop.join(&desk.format_server_reference()),
        build_joined_output(),
        "the invite still waits"
    );
}

#[test]
fn a_word_that_names_no_device_or_a_device_of_another_owner_is_refused() {
    let laptop = Laptop::new();
    assert_eq!(
        laptop.join("work"),
        build_failed_output(
            "invalid arguments: No saved server and no Tailscale device is named work. Run `koshi remote list` or `tailscale status`.",
            CliExitCode::UsageOrConfig
        )
    );
    assert_eq!(
        laptop.join("192.0.2.20:7654"),
        build_failed_output(
            "invalid arguments: 192.0.2.20:7654 is not saved. Run `koshi invite` on that machine, then `koshi join --invite` on this one.",
            CliExitCode::UsageOrConfig
        )
    );
    laptop.write_status("Running", Ipv4Addr::LOCALHOST, EVE_USER_ID);
    assert_eq!(
        laptop.join("desk"),
        build_failed_output(
            "invalid arguments: desk (eve@example.com) and this machine do not have the same \
             owner in Tailscale. To join it, give its whole name: `koshi join --remote \
             desk.example-tailnet.ts.net`",
            CliExitCode::UsageOrConfig
        )
    );
    assert_eq!(laptop.load_saved_servers(), Vec::new());
}

#[test]
fn a_server_saved_under_another_name_at_the_address_of_the_device_is_used() {
    let (server_address, certificate_fingerprint) = spawn_stand_in_remote_server(vec![
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        },
        RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: Vec::new(),
            has_whole_machine_grant: true,
            unanswered_session_count: 0,
        }),
    ]);
    let laptop = Laptop::new();
    write_saved_server_store(
        laptop.home_directory.path(),
        vec![build_saved_server(
            "office",
            server_address.clone(),
            Some(certificate_fingerprint),
        )],
    );
    let server_reference = server_address.replace("127.0.0.1", "desk");

    assert_eq!(
        laptop.join(&server_reference),
        build_failed_output(
            &format_no_session_text(&server_reference),
            CliExitCode::SessionNotFound
        )
    );
    let saved_office = laptop.load_saved_server();
    assert_eq!(saved_office.server_name.as_deref(), Some("office"));
    assert!(saved_office.last_used_at.is_some());
}

#[test]
fn an_answer_that_is_no_invite_of_that_server_saves_nothing() {
    let foreign_code = InviteCode {
        certificate_fingerprint: "ab".repeat(32),
        invite_secret: ConnectionToken::generate(),
        port: 7654,
        host_name: Some("desk".to_string()),
        invite_addresses: vec![InviteAddress::IpAddress(Ipv4Addr::LOCALHOST.into())],
    };
    let older_release_text = format!(
        "the koshi on desk cannot read the request for an invite: it runs an older release than \
         this koshi {}. update koshi on desk",
        env!("CARGO_PKG_VERSION")
    );
    for (answer_frame, expected_text) in [
        (
            RemoteServerFrame::InviteCollected {
                invite_code: foreign_code,
            },
            "desk gave an invite for another certificate than its own, so koshi did not use it",
        ),
        (
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            },
            older_release_text.as_str(),
        ),
    ] {
        let (server_address, _) = spawn_stand_in_remote_server(vec![answer_frame]);
        let laptop = Laptop::new();

        assert_eq!(
            laptop.join(&server_address.replace("127.0.0.1", "desk")),
            build_failed_output(expected_text, CliExitCode::RuntimeAction)
        );
        assert_eq!(laptop.load_saved_servers(), Vec::new());
    }
}

#[test]
fn a_connection_that_does_not_leave_through_tailscale_asks_for_nothing() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();
    laptop.write_status("Running", Ipv4Addr::new(100, 101, 102, 104), BOB_USER_ID);

    assert_eq!(
        laptop.join(&desk.format_server_reference()),
        build_failed_output(
            &format!(
                "the connection to 127.0.0.1:{} did not go through Tailscale, so koshi closed it. \
                 To join with a code instead, run `koshi invite` on that machine, then `koshi \
                 join --invite` on this one",
                desk.port
            ),
            CliExitCode::RuntimeAction
        )
    );
    assert_eq!(laptop.load_saved_servers(), Vec::new());
    assert_eq!(
        count_tailscale_runs(desk.home_directory.path()),
        1,
        "desk was asked for no invite"
    );
}

#[test]
fn a_join_in_a_terminal_opens_the_named_session_of_the_device() {
    let desk = Desk::start_with_invite();
    let runtime_directory = resolve_runtime_directory_under_home(desk.home_directory.path());
    let created_sessions = {
        let mut router_connection = connect_to_router(&runtime_directory);
        vec![
            create_session(&mut router_connection),
            create_session(&mut router_connection),
        ]
    };
    let session_id = created_sessions[1].session_id;
    let _session_processes = RunningSessions {
        runtime_directory: runtime_directory.clone(),
        session_addresses: created_sessions,
    };
    let laptop = Laptop::new();

    let terminal_join = start_terminal_koshi_command(
        laptop.home_directory.path(),
        &[
            "join",
            "--remote",
            &desk.format_server_reference(),
            &session_id.to_string(),
        ],
        &[
            ("PATH", build_tailscale_search_path().as_os_str()),
            (
                TAILSCALE_DIRECTORY_VARIABLE_NAME,
                laptop.home_directory.path().as_ref() as &OsStr,
            ),
        ],
    );

    terminal_join.wait_for_terminal_text("Saved desk. Opening its sessions.");
    wait_for_client_count(&runtime_directory, session_id, 1, || {
        terminal_join.read_terminal_text()
    });
}

#[test]
fn a_join_that_names_a_session_asks_for_it_when_the_device_lists_none() {
    let desk = Desk::start_with_invite();
    let laptop = Laptop::new();

    let mut terminal_join = start_terminal_koshi_command(
        laptop.home_directory.path(),
        &["join", "--remote", &desk.format_server_reference(), "web"],
        &[
            ("PATH", build_tailscale_search_path().as_os_str()),
            (
                TAILSCALE_DIRECTORY_VARIABLE_NAME,
                laptop.home_directory.path().as_ref() as &OsStr,
            ),
        ],
    );

    terminal_join.wait_for_terminal_text("koshi: desk runs no session web, and no other session.");
    assert_eq!(
        terminal_join.wait_for_exit().code(),
        Some(CliExitCode::SessionNotFound.get_exit_code())
    );
}

#[test]
fn a_join_shows_that_it_looks_in_tailscale_while_tailscale_is_slow() {
    let laptop = Laptop::new();
    let hold_file_path = laptop.home_directory.path().join("tailscale-hold");
    std::fs::write(&hold_file_path, "").expect("the hold is written");

    let mut terminal_join = start_terminal_koshi_command(
        laptop.home_directory.path(),
        &["join", "--remote", "work"],
        &[
            ("PATH", build_tailscale_search_path().as_os_str()),
            (
                TAILSCALE_DIRECTORY_VARIABLE_NAME,
                laptop.home_directory.path().as_ref() as &OsStr,
            ),
        ],
    );
    terminal_join.wait_for_terminal_text("looking for work in Tailscale…");
    std::fs::remove_file(&hold_file_path).expect("the hold ends");

    terminal_join.wait_for_terminal_text("no Tailscale device is named work");
    assert_eq!(
        terminal_join.wait_for_exit().code(),
        Some(CliExitCode::UsageOrConfig.get_exit_code())
    );
}
