//! Tests for `koshi invite`: how its arguments parse, what the router is
//! asked, what an invite for a Tailscale device prints, and every case that makes
//! no invite.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use koshi_core::ids::SessionId;
use koshi_host::host_addresses::HostAddress;
use koshi_ipc::invite_code::{parse_invite_code, InviteAddress};
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload};

use super::*;
use crate::cli::{Cli, CliCommand, OutputFormat};
use crate::output::RemoteListenNote;

/// The command that `argv` parses to.
fn parse_command(argv: &[&str]) -> CliCommand {
    Cli::try_parse_from(argv)
        .expect("argv must parse")
        .command
        .expect("argv must carry a subcommand")
}

/// The invite that `koshi invite` with no argument asks for.
fn build_bare_invite() -> CliCommand {
    CliCommand::Invite {
        invited_identity: None,
        session_reference: None,
        grant_expiry: Expiry::After(Duration::from_secs(86_400)),
        should_draw_qr: false,
        should_cancel: false,
        should_list: false,
        revoked_identity: None,
        tailscale_device_word: None,
        output_format: OutputFormat::Table,
    }
}

/// The address and port `address_text` names.
fn parse_listen_address(address_text: &str) -> SocketAddr {
    address_text.parse().expect("an address literal")
}

/// An open port on `remote_listen_address` of the machine `host_name`, which
/// has the addresses `host_address_texts`.
fn build_connect_target(
    remote_listen_address: &str,
    host_name: Option<&str>,
    host_address_texts: &[&str],
) -> ConnectTarget {
    ConnectTarget {
        remote_listen_address: parse_listen_address(remote_listen_address),
        host_addresses: host_address_texts
            .iter()
            .map(|host_address_text| HostAddress {
                ip_address: host_address_text.parse().expect("an address literal"),
                interface_name: "en0".to_string(),
            })
            .collect(),
        host_name: host_name.map(str::to_string),
        certificate_fingerprint: "ab".repeat(32),
    }
}

/// The address `address_text` in a code.
pub(crate) fn build_ip_address(address_text: &str) -> InviteAddress {
    InviteAddress::IpAddress(address_text.parse().expect("an address literal"))
}

/// The text of the [`CliError::Runtime`] `cli_error`.
fn get_runtime_detail(cli_error: CliError) -> String {
    let CliError::Runtime { detail } = cli_error else {
        panic!("expected a runtime error, got {cli_error:?}");
    };
    detail
}

/// The answer to a [`RouterRequestKind::CreateInvite`].
fn build_invite_created() -> RouterResult {
    RouterResult::InviteCreated {
        invite_secret: ConnectionToken::from_secret("cd".repeat(32)),
    }
}

/// [`prepare_invite`] with no name, for the whole machine, with no end, and a
/// router that must not be asked.
fn prepare_refused_invite(remote_ready: RemoteReady) -> String {
    get_runtime_detail(
        prepare_invite(
            None,
            TokenScope::HostWide,
            Expiry::Never,
            remote_ready,
            |_| {},
            |router_request_kind| panic!("the router was asked for {router_request_kind:?}"),
        )
        .expect_err("no code can be made"),
    )
}

#[test]
fn an_invite_with_no_argument_names_nothing_and_ends_the_access_after_24_hours() {
    assert_eq!(parse_command(&["koshi", "invite"]), build_bare_invite());
}

#[test]
fn an_invite_takes_a_name_a_session_and_an_expiry() {
    let CliCommand::Invite {
        invited_identity,
        session_reference,
        grant_expiry,
        ..
    } = parse_command(&[
        "koshi",
        "invite",
        "Bob's laptop",
        "--session",
        "work",
        "--expires",
        "7d",
    ])
    else {
        panic!("argv must parse as an invite")
    };
    assert_eq!(invited_identity, Some("Bob's laptop".to_string()));
    assert_eq!(
        session_reference,
        Some(SessionReference::SessionName("work".to_string()))
    );
    assert_eq!(grant_expiry, Expiry::After(Duration::from_secs(7 * 86_400)));
}

#[test]
fn an_invite_takes_an_expiry_of_never() {
    let CliCommand::Invite { grant_expiry, .. } =
        parse_command(&["koshi", "invite", "--expires", "never"])
    else {
        panic!("argv must parse as an invite")
    };
    assert_eq!(grant_expiry, Expiry::Never);
}

#[test]
fn a_cancel_a_listing_and_a_revoke_parse_with_what_each_one_takes() {
    let work_session = Some(SessionReference::SessionName("work".to_string()));
    let default_expiry = Expiry::After(Duration::from_secs(86_400));

    assert_eq!(
        parse_command(&["koshi", "invite", "--cancel"]),
        CliCommand::Invite {
            invited_identity: None,
            session_reference: None,
            grant_expiry: default_expiry,
            should_draw_qr: false,
            should_cancel: true,
            should_list: false,
            revoked_identity: None,
            tailscale_device_word: None,
            output_format: OutputFormat::Table,
        }
    );
    assert_eq!(
        parse_command(&[
            "koshi",
            "invite",
            "--list",
            "--session",
            "work",
            "--format",
            "json"
        ]),
        CliCommand::Invite {
            invited_identity: None,
            session_reference: work_session.clone(),
            grant_expiry: default_expiry,
            should_draw_qr: false,
            should_cancel: false,
            should_list: true,
            revoked_identity: None,
            tailscale_device_word: None,
            output_format: OutputFormat::Json,
        }
    );
    assert_eq!(
        parse_command(&["koshi", "invite", "--revoke", "laptop", "--session", "work"]),
        CliCommand::Invite {
            invited_identity: None,
            session_reference: work_session,
            grant_expiry: default_expiry,
            should_draw_qr: false,
            should_cancel: false,
            should_list: false,
            revoked_identity: Some("laptop".to_string()),
            tailscale_device_word: None,
            output_format: OutputFormat::Table,
        }
    );
}

#[test]
fn an_invite_for_a_tailscale_device_takes_a_name_a_session_and_an_expiry() {
    assert_eq!(
        parse_command(&[
            "koshi",
            "invite",
            "bob",
            "--tailscale",
            "laptop",
            "--session",
            "work",
            "--expires",
            "never",
        ]),
        CliCommand::Invite {
            invited_identity: Some("bob".to_string()),
            session_reference: Some(SessionReference::SessionName("work".to_string())),
            grant_expiry: Expiry::Never,
            should_draw_qr: false,
            should_cancel: false,
            should_list: false,
            revoked_identity: None,
            tailscale_device_word: Some("laptop".to_string()),
            output_format: OutputFormat::Table,
        }
    );
}

#[test]
fn arguments_that_do_not_go_together_and_a_blank_name_are_usage_errors() {
    for (argv, expected_error_kind) in [
        (
            vec!["koshi", "invite", "--tailscale", "laptop", "--cancel"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--tailscale", "laptop", "--list"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec![
                "koshi",
                "invite",
                "--tailscale",
                "laptop",
                "--revoke",
                "bob",
            ],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec![
                "koshi",
                "invite",
                "--tailscale",
                "laptop",
                "--format",
                "json",
            ],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--tailscale"],
            clap::error::ErrorKind::InvalidValue,
        ),
        (
            vec!["koshi", "invite", "--tailscale", ""],
            clap::error::ErrorKind::InvalidValue,
        ),
        (
            vec!["koshi", "invite", "bob", "--cancel"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--cancel", "--session", "work"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--cancel", "--expires", "never"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "bob", "--list"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--list", "--expires", "7d"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--list", "--cancel"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "bob", "--revoke", "alice"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--revoke", "alice", "--expires", "7d"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--revoke", "alice", "--cancel"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--qr", "--tailscale", "laptop"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--qr", "--cancel"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--qr", "--list"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--qr", "--revoke", "alice"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--revoke", "alice", "--list"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--format", "json"],
            clap::error::ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "invite", "--revoke", "alice", "--format", "json"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "bob", "--format", "json"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--cancel", "--format", "json"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--expires", "7d", "--format", "json"],
            clap::error::ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "invite", "--revoke"],
            clap::error::ErrorKind::InvalidValue,
        ),
        (
            vec!["koshi", "invite", "  "],
            clap::error::ErrorKind::ValueValidation,
        ),
        (
            vec!["koshi", "invite", "\u{1b}"],
            clap::error::ErrorKind::ValueValidation,
        ),
        (
            vec!["koshi", "invite", "--expires", "36501d"],
            clap::error::ErrorKind::ValueValidation,
        ),
    ] {
        assert_eq!(
            Cli::try_parse_from(&argv)
                .expect_err("argv must be refused")
                .kind(),
            expected_error_kind,
            "{argv:?}"
        );
    }
}

#[test]
fn a_port_no_other_machine_reaches_makes_no_code_and_asks_the_router_nothing() {
    for (listen_address, address_kind) in [
        ("127.0.0.1:7654", "a loopback address"),
        ("[::1]:7654", "a loopback address"),
        ("[::ffff:127.0.0.1]:7654", "a loopback address"),
        ("[fe80::1]:7654", "an IPv6 link-local address"),
    ] {
        assert_eq!(
            prepare_refused_invite(RemoteReady::On {
                connect_target: build_connect_target(listen_address, Some("desk"), &[]),
                remote_listen_notes: Vec::new(),
            }),
            format!(
                "the router listens on {listen_address}, {address_kind}, so no other machine can \
                 use a code. Set remote-listen in koshi.kdl to an address of this machine, such \
                 as 0.0.0.0:7654, then run `koshi invite` again"
            )
        );
    }
    assert_eq!(
        prepare_refused_invite(RemoteReady::On {
            connect_target: build_connect_target("0.0.0.0:7654", Some("desk"), &[]),
            remote_listen_notes: Vec::new(),
        }),
        "this machine has no network address right now, so no other machine can use a code. \
         Connect it to a network, then run `koshi invite` again"
    );
}

#[test]
fn a_port_that_did_not_open_makes_no_code_and_names_koshi_invite() {
    assert_eq!(
        prepare_refused_invite(RemoteReady::Off),
        "the port stays closed. Run `koshi invite` to open it. No invite was made."
    );
    assert_eq!(
        prepare_refused_invite(RemoteReady::NoTerminal {
            router_config_file_path: Some(PathBuf::from("/home/user/koshi.kdl")),
        }),
        "koshi.kdl names no remote listen address, and there is no terminal to ask in. Add \
         `remote-listen \"0.0.0.0:7654\"` to /home/user/koshi.kdl, then run `koshi invite`. No \
         invite was made."
    );
    assert_eq!(
        prepare_refused_invite(RemoteReady::Blocked {
            is_remote_access_enabled: false,
            open_refusal: "the port is in use".to_string(),
            connect_target: None,
        }),
        "remote access stays off, and the port did not open: the port is in use. Run `koshi \
         invite` once that is fixed. No invite was made."
    );
    assert_eq!(
        prepare_refused_invite(RemoteReady::Blocked {
            is_remote_access_enabled: true,
            open_refusal: "the port is\u{1b}[2J in use".to_string(),
            connect_target: None,
        }),
        "remote access is on, and the port did not open: the port is[2J in use. Run `koshi \
         invite` once that is fixed. No invite was made."
    );
    assert_eq!(
        prepare_refused_invite(RemoteReady::NoTerminal {
            router_config_file_path: None,
        }),
        "koshi.kdl names no remote listen address, and there is no terminal to ask in. Add \
         `remote-listen \"0.0.0.0:7654\"` to koshi.kdl, then run `koshi invite`. No invite was \
         made."
    );
}

#[test]
fn the_router_is_asked_for_what_was_typed_and_the_code_holds_what_the_port_serves() {
    let session_scope = TokenScope::Session(SessionId::new());
    let config_file_path = PathBuf::from("/home/user/koshi.kdl");
    let mut port_notes = String::new();

    let prepared_invite = prepare_invite(
        Some("bob"),
        session_scope.clone(),
        Expiry::After(Duration::from_secs(3_600)),
        RemoteReady::On {
            connect_target: build_connect_target("0.0.0.0:7655", Some("desk"), &["192.0.2.20"]),
            remote_listen_notes: vec![
                RemoteListenNote::DefaultPortTaken,
                RemoteListenNote::AddressSaved { config_file_path },
            ],
        },
        |notes| port_notes.push_str(notes),
        |router_request_kind| {
            assert_eq!(
                router_request_kind,
                RouterRequestKind::CreateInvite {
                    invited_identity: Some("bob".to_string()),
                    scope: session_scope,
                    expires_in: Some(Duration::from_secs(3_600)),
                    tailscale_node_id: None,
                }
            );
            Ok(build_invite_created())
        },
    )
    .expect("the code is made");

    assert_eq!(prepared_invite.host_name, Some("desk".to_string()));
    assert_eq!(
        port_notes,
        "port 7654 could not be opened, so the router took port 7655.\n\
         saved `remote-listen \"0.0.0.0:7655\"` in /home/user/koshi.kdl, so the port opens each \
         time koshi starts.\n"
    );
    assert_eq!(
        parse_invite_code(&prepared_invite.invite_code_text),
        Ok(InviteCode {
            certificate_fingerprint: "ab".repeat(32),
            invite_secret: ConnectionToken::from_secret("cd".repeat(32)),
            port: 7655,
            host_name: Some("desk".to_string()),
            invite_addresses: vec![
                build_ip_address("192.0.2.20"),
                InviteAddress::HostName("desk.local".to_string()),
            ],
        })
    );
}

#[test]
fn a_port_that_did_not_move_gives_a_code_for_the_port_that_is_open() {
    let mut port_notes = String::new();
    let prepared_invite = prepare_invite(
        None,
        TokenScope::HostWide,
        Expiry::Never,
        RemoteReady::Blocked {
            is_remote_access_enabled: true,
            open_refusal: "the port is\u{1b}[31m in use".to_string(),
            connect_target: Some(build_connect_target(
                "192.0.2.20:7654",
                Some("localhost"),
                &[],
            )),
        },
        |notes| port_notes.push_str(notes),
        |router_request_kind| {
            assert_eq!(
                router_request_kind,
                RouterRequestKind::CreateInvite {
                    invited_identity: None,
                    scope: TokenScope::HostWide,
                    expires_in: None,
                    tailscale_node_id: None,
                }
            );
            Ok(build_invite_created())
        },
    )
    .expect("the code is made");

    assert_eq!(
        port_notes,
        "the port did not move: the port is[31m in use. It is still open on 192.0.2.20:7654.\n"
    );
    assert_eq!(
        prepared_invite.host_name, None,
        "localhost names no machine to another one"
    );
    assert_eq!(
        parse_invite_code(&prepared_invite.invite_code_text)
            .expect("the code reads")
            .host_name,
        None
    );
}

#[test]
fn a_code_with_no_room_for_an_address_says_how_to_choose_one() {
    let host_address_texts: Vec<String> = (1..=16)
        .map(|last_octet| format!("192.0.2.{last_octet}"))
        .collect();
    let host_address_texts: Vec<&str> = host_address_texts.iter().map(String::as_str).collect();
    let mut port_notes = String::new();

    prepare_invite(
        None,
        TokenScope::HostWide,
        Expiry::Never,
        RemoteReady::On {
            connect_target: build_connect_target("0.0.0.0:7654", Some("desk"), &host_address_texts),
            remote_listen_notes: Vec::new(),
        },
        |notes| port_notes.push_str(notes),
        |_| Ok(build_invite_created()),
    )
    .expect("the code is made");

    assert_eq!(
        port_notes,
        "the code has no room for 1 network address of this machine. If the other machine cannot \
         connect, set remote-listen in koshi.kdl to the address it can reach, then run `koshi \
         invite` again.\n"
    );
}

#[test]
fn an_open_port_that_makes_no_code_still_reports_what_changed() {
    let mut port_notes = String::new();

    let invite_error = prepare_invite(
        None,
        TokenScope::HostWide,
        Expiry::Never,
        RemoteReady::On {
            connect_target: build_connect_target("0.0.0.0:7654", Some("desk"), &[]),
            remote_listen_notes: vec![RemoteListenNote::AddressSaved {
                config_file_path: PathBuf::from("/home/user/koshi.kdl"),
            }],
        },
        |notes| port_notes.push_str(notes),
        |router_request_kind| panic!("the router was asked for {router_request_kind:?}"),
    )
    .expect_err("the machine has no address");

    assert_eq!(
        port_notes,
        "saved `remote-listen \"0.0.0.0:7654\"` in /home/user/koshi.kdl, so the port opens each \
         time koshi starts.\n"
    );
    assert_eq!(
        get_runtime_detail(invite_error),
        "this machine has no network address right now, so no other machine can use a code. \
         Connect it to a network, then run `koshi invite` again"
    );
}

#[test]
fn a_router_that_refuses_the_invite_is_quoted_and_no_code_is_made() {
    let invite_refusal = prepare_invite(
        None,
        TokenScope::HostWide,
        Expiry::Never,
        RemoteReady::On {
            connect_target: build_connect_target("192.0.2.20:7654", Some("desk"), &[]),
            remote_listen_notes: Vec::new(),
        },
        |_| {},
        |_| {
            Ok(RouterResult::Error(IpcErrorPayload {
                code: IpcErrorCode::RequestFailed,
                message: "16 invites wait for a device".to_string(),
            }))
        },
    )
    .expect_err("the router refused");

    assert_eq!(
        get_runtime_detail(invite_refusal),
        "16 invites wait for a device"
    );
}

#[test]
fn the_lines_around_a_code_name_the_machine_the_session_and_the_end_of_the_access() {
    assert_eq!(
        output::render_invite_warning(Some("desk"), None),
        "Anyone with this code can run anything you can on desk, also when no session runs there.\n"
    );
    assert_eq!(
        output::render_invite_warning(None, None),
        "Anyone with this code can run anything you can on this machine, also when no session runs \
         there.\n"
    );
    assert_eq!(
        output::render_invite_steps(None, Expiry::Never),
        "On the other machine, run `koshi join --invite` and paste this code.\n\
         It works once, for 10 minutes. Cancel it with `koshi invite --cancel`.\n\
         The device then keeps access until `koshi invite --revoke` stops it. `koshi invite --list` \
         names it.\n"
    );
    assert_eq!(
        output::render_invite_steps(
            Some(&SessionReference::SessionName("work".to_string())),
            Expiry::After(Duration::from_secs(7 * 86_400)),
        ),
        "On the other machine, run `koshi join --invite` and paste this code.\n\
         It works once, for 10 minutes. Cancel it with `koshi invite --cancel`.\n\
         It reaches session work only.\n\
         The device then keeps access for 7d, or until `koshi invite --revoke` stops it. `koshi \
         invite --list` names it.\n\
         For a device of your own, add `--expires never`: its access then has no end.\n"
    );
}

#[test]
fn a_cancel_says_how_many_invites_waited() {
    for (cancelled_invite_count, expected_line) in [
        (0, "no invite was waiting.\n"),
        (1, "1 invite was cancelled.\n"),
        (2, "2 invites were cancelled.\n"),
    ] {
        assert_eq!(
            output::render_cancelled_invites(cancelled_invite_count),
            expected_line
        );
    }
}

/// The `laptop` of bob, on a tailnet where this machine is `desk` at
/// `100.101.102.103` and `fd7a:115c:a1e0::1`.
fn build_invited_device() -> InvitedTailscaleDevice {
    InvitedTailscaleDevice {
        tailscale_node_id: "nLaptop".to_string(),
        device_name: "laptop".to_string(),
        owner_login_name: Some("bob@example.com".to_string()),
        server_name: "desk".to_string(),
        server_ip_addresses: vec![
            "100.101.102.103".parse().expect("an address literal"),
            "fd7a:115c:a1e0::1".parse().expect("an address literal"),
        ],
    }
}

/// [`prepare_tailscale_invite`] for the whole machine with no end, on the open
/// port `remote_listen_address`. Gives its result and what the router was asked.
fn prepare_device_invite(
    invited_identity: Option<&str>,
    invited_device: &InvitedTailscaleDevice,
    remote_listen_address: &str,
    router_result: RouterResult,
) -> (Result<ConnectTarget, CliError>, Option<RouterRequestKind>) {
    let mut asked_request_kind = None;
    let prepare_result = prepare_tailscale_invite(
        invited_identity,
        TokenScope::HostWide,
        Expiry::Never,
        invited_device,
        RemoteReady::On {
            connect_target: build_connect_target(remote_listen_address, Some("desk"), &[]),
            remote_listen_notes: Vec::new(),
        },
        |_| {},
        |router_request_kind| {
            asked_request_kind = Some(router_request_kind);
            Ok(router_result)
        },
    );
    (prepare_result, asked_request_kind)
}

#[test]
fn an_invite_for_a_tailscale_device_names_its_node_and_takes_its_name() {
    let mut spaced_device = build_invited_device();
    spaced_device.device_name = "Bob's laptop".to_string();
    for (invited_identity, invited_device, expected_identity) in [
        (None, build_invited_device(), "laptop"),
        (None, spaced_device, "Bob-s-laptop"),
        (Some("Bob at work"), build_invited_device(), "Bob at work"),
    ] {
        let (prepare_result, asked_request_kind) = prepare_device_invite(
            invited_identity,
            &invited_device,
            "0.0.0.0:7654",
            build_invite_created(),
        );

        assert_eq!(
            prepare_result
                .expect("the invite is made")
                .remote_listen_address,
            parse_listen_address("0.0.0.0:7654")
        );
        assert_eq!(
            asked_request_kind,
            Some(RouterRequestKind::CreateInvite {
                invited_identity: Some(expected_identity.to_string()),
                scope: TokenScope::HostWide,
                expires_in: None,
                tailscale_node_id: Some("nLaptop".to_string()),
            })
        );
    }
}

#[test]
fn a_port_the_device_reaches_through_tailscale_gets_an_invite_and_every_other_does_not() {
    for remote_listen_address in [
        "0.0.0.0:7654",
        "[::]:7654",
        "[::ffff:0.0.0.0]:7654",
        "100.101.102.103:7654",
        "[::ffff:100.101.102.103]:7654",
        "[fd7a:115c:a1e0::1]:7654",
    ] {
        prepare_device_invite(
            None,
            &build_invited_device(),
            remote_listen_address,
            build_invite_created(),
        )
        .0
        .unwrap_or_else(|cli_error| panic!("{remote_listen_address}: {cli_error}"));
    }
    for remote_listen_address in ["127.0.0.1:7655", "192.0.2.20:7655", "[2001:db8::20]:7655"] {
        let (prepare_result, asked_request_kind) = prepare_device_invite(
            None,
            &build_invited_device(),
            remote_listen_address,
            build_invite_created(),
        );
        assert_eq!(
            get_runtime_detail(prepare_result.expect_err("the device cannot connect")),
            format!(
                "the router listens on {remote_listen_address}, which is not a Tailscale address \
                 of this machine. Set remote-listen in koshi.kdl to 100.101.102.103:7655 or \
                 [fd7a:115c:a1e0::1]:7655 or 0.0.0.0:7655, then run this command again"
            )
        );
        assert_eq!(asked_request_kind, None);
    }

    let mut ipv4_device = build_invited_device();
    ipv4_device.server_ip_addresses.truncate(1);
    prepare_device_invite(None, &ipv4_device, "[::]:7654", build_invite_created())
        .0
        .expect_err("the IPv6 port has no Tailscale address");
}

#[test]
fn a_router_that_refuses_an_invite_for_a_tailscale_device_is_quoted() {
    let (prepare_result, _) = prepare_device_invite(
        None,
        &build_invited_device(),
        "0.0.0.0:7654",
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::RequestFailed,
            message: "16 invites wait for a device".to_string(),
        }),
    );

    assert_eq!(
        get_runtime_detail(prepare_result.expect_err("the router refused")),
        "16 invites wait for a device"
    );
}

#[test]
fn the_lines_of_a_tailscale_invite_name_the_device_the_command_and_the_access() {
    assert_eq!(
        output::render_tailscale_invite(
            &build_invited_device(),
            &build_connect_target("0.0.0.0:7654", Some("desk"), &[]),
            None,
            Expiry::After(Duration::from_secs(86_400)),
        ),
        "This invite is for laptop, a device of bob@example.com. It can run anything you can on \
         desk, also when no session runs there.\n\
         On laptop, run `koshi join --remote desk` within 10 minutes. Cancel the invite with \
         `koshi invite --cancel`.\n\
         The device then keeps access for 1d, or until `koshi invite --revoke` stops it. `koshi \
         invite --list` names it.\n\
         For a device of your own, add `--expires never`: its access then has no end.\n"
    );

    let mut unowned_device = build_invited_device();
    unowned_device.owner_login_name = None;
    unowned_device.server_name = "desk.example-tailnet.ts.net".to_string();
    assert_eq!(
        output::render_tailscale_invite(
            &unowned_device,
            &build_connect_target("0.0.0.0:7655", None, &[]),
            Some(&SessionReference::SessionName("work".to_string())),
            Expiry::Never,
        ),
        "This invite is for laptop. It can run anything you can on this machine.\n\
         On laptop, run `koshi join --remote desk.example-tailnet.ts.net:7655` within 10 \
         minutes. Cancel the invite with `koshi invite --cancel`.\n\
         It reaches session work only.\n\
         The device then keeps access until `koshi invite --revoke` stops it. `koshi invite \
         --list` names it.\n"
    );
}

/// The text of a code that `koshi invite` makes for a machine named
/// `host_name` with `invite_addresses`.
pub(crate) fn build_invite_code_text(
    host_name: &str,
    invite_addresses: Vec<InviteAddress>,
) -> String {
    InviteCode {
        certificate_fingerprint: "ab".repeat(32),
        invite_secret: ConnectionToken::from_secret("cd".repeat(32)),
        port: 7654,
        host_name: Some(host_name.to_string()),
        invite_addresses,
    }
    .format_invite_code()
    .expect("an invented code writes")
}

/// The longest code `koshi invite` makes: a host name of 253 bytes, 15 IPv6
/// addresses and the `.local` name of 253 bytes.
pub(crate) fn build_longest_invite_code_text() -> String {
    let host_label = "h".repeat(247);
    let mut invite_addresses: Vec<InviteAddress> = (1..=15)
        .map(|address_number| build_ip_address(&format!("2001:db8::{address_number:x}")))
        .collect();
    invite_addresses.push(InviteAddress::HostName(format!("{host_label}.local")));
    build_invite_code_text(&format!("{host_label}.local"), invite_addresses)
}

/// The text a QR reader finds in `drawing`, read from its cells: each cell is
/// two modules, one above the other, dark where the cell draws its half. Each
/// module is 4 by 4 pixels, black or white.
fn decode_qr_drawing(drawing: &str) -> String {
    let module_rows: Vec<Vec<bool>> = drawing
        .lines()
        .flat_map(|drawing_line| {
            let cells = drawing_line
                .strip_prefix("\x1b[38;5;16;48;5;231m")
                .and_then(|cells| cells.strip_suffix("\x1b[0m"))
                .expect("each line is black on white and resets the colors");
            [['\u{2580}', '\u{2588}'], ['\u{2584}', '\u{2588}']].map(|dark_cells| {
                cells
                    .chars()
                    .map(|cell| dark_cells.contains(&cell))
                    .collect()
            })
        })
        .collect();
    let pixel_width = module_rows[0].len() * 4;
    let pixel_height = module_rows.len() * 4;
    let gray_levels = (0..pixel_width * pixel_height)
        .map(|pixel_index| {
            if module_rows[pixel_index / pixel_width / 4][pixel_index % pixel_width / 4] {
                0
            } else {
                255
            }
        })
        .collect();
    decode_qr_gray_levels(gray_levels, pixel_width as u32, pixel_height as u32)
}

/// The text a QR reader finds in a picture of `pixel_width` by
/// `pixel_height` pixels, given as one gray level a pixel, row by row.
pub(crate) fn decode_qr_gray_levels(
    gray_levels: Vec<u8>,
    pixel_width: u32,
    pixel_height: u32,
) -> String {
    rxing::helpers::detect_in_luma(
        gray_levels,
        pixel_width,
        pixel_height,
        Some(rxing::BarcodeFormat::QR_CODE),
    )
    .expect("the reader finds and decodes one QR code")
    .getText()
    .to_owned()
}

#[test]
fn the_drawn_qr_code_of_a_code_with_1_address_and_with_16_reads_back_as_the_code() {
    for (invite_code_text, expected_text_length, expected_screen_size) in [
        (
            build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]),
            123,
            Size {
                column_count: 49,
                row_count: 26,
            },
        ),
        (
            build_longest_invite_code_text(),
            1129,
            Size {
                column_count: 121,
                row_count: 62,
            },
        ),
    ] {
        assert_eq!(invite_code_text.len(), expected_text_length);

        let drawing = output::render_invite_qr_code(
            &invite_code_text,
            ErrorScreen::Sized(expected_screen_size),
        );

        assert_eq!(decode_qr_drawing(&drawing), invite_code_text);
        // The drawing fills every column the size names, and leaves one row
        // for the cursor. 27 bytes of each line set and reset the colors.
        assert_eq!(
            drawing.lines().count(),
            usize::from(expected_screen_size.row_count) - 1
        );
        for drawing_line in drawing.lines() {
            assert_eq!(
                drawing_line.chars().count() - "\x1b[38;5;16;48;5;231m\x1b[0m".len(),
                usize::from(expected_screen_size.column_count)
            );
        }
    }
}

#[test]
fn a_terminal_one_column_or_one_row_too_small_gets_no_part_of_the_qr_code() {
    let invite_code_text = build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]);
    for (column_count, row_count) in [(48, 26), (49, 25)] {
        assert_eq!(
            output::render_invite_qr_code(
                &invite_code_text,
                ErrorScreen::Sized(Size {
                    column_count,
                    row_count,
                }),
            ),
            format!(
                "no QR code: it needs a terminal of 49x26, and this one is \
                 {column_count}x{row_count}. The code above still works.\n"
            )
        );
    }
}

#[test]
fn standard_error_that_shows_no_drawing_gets_one_line() {
    let invite_code_text = build_invite_code_text("desk", vec![build_ip_address("192.0.2.20")]);
    assert_eq!(
        output::render_invite_qr_code(&invite_code_text, ErrorScreen::NotATerminal),
        "no QR code: standard error is not a terminal.\n"
    );
    assert_eq!(
        output::render_invite_qr_code(&invite_code_text, ErrorScreen::Undrawable),
        "no QR code: koshi cannot draw one on this terminal.\n"
    );
}
