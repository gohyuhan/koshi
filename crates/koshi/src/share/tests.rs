//! Tests for the `share` verbs: how an expiry argument parses, how the three
//! subcommands parse, what each answer renders to, the order the secret is
//! written and flushed in, the refusal inside a pane someone watches from
//! another machine, the revoke that narrows to one session, the connect
//! commands for each listen address, the host addresses each listen
//! address lists, and the sessions a `--session` flag can name.

use super::*;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clap::Parser;
use koshi_core::client::{ClientOrigin, TerminalFocus};
use koshi_core::discovery::{ClientDiscovery, SessionDiscovery, SessionOverview};
use koshi_core::geometry::Size;
use koshi_core::ids::{ClientId, OwnedSessionId, PaneId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload};
use koshi_ipc::remote_tokens::TokenEntry;
use koshi_link::in_session::InSessionContext;
use tempfile::TempDir;
use uuid::Uuid;

use crate::cli::{parse_expiry, Cli, CliCommand, OutputFormat};

/// The help a `share` verb is refused with in a pane someone watches from
/// another machine.
const WATCHED_FROM_ANOTHER_MACHINE_HELP: &str =
    "someone is attached to this session from another machine, and they see this pane. Run \
     `koshi share` from a terminal outside koshi.";

/// The one message every expiry value that is not a count and a unit comes
/// back with.
const EXPECTED_EXPIRY_ERROR: &str =
    "expected a length such as 30s, 15m, 24h or 7d, or the word never";

/// The one message every expiry longer than 36500 days comes back with.
const TOO_LONG_EXPIRY_ERROR: &str =
    "a token lasts at most 36500d; use never for a token that does not expire";

/// The certificate fingerprint every `RemoteReady::On` in these tests carries.
const TEST_CERTIFICATE_FINGERPRINT: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The parsed `share` subcommand of `argv`.
fn parse_share_command(argv: &[&str]) -> ShareCommand {
    match Cli::try_parse_from(argv)
        .expect("argv must parse")
        .command
        .expect("argv must carry a subcommand")
    {
        CliCommand::Share { command } => command,
        unexpected_cli_command => {
            panic!("argv must parse as a share verb, got {unexpected_cli_command:?}")
        }
    }
}

/// The IP address and port `address_text` names, such as `192.0.2.20:7654`.
fn parse_listen_address(address_text: &str) -> SocketAddr {
    address_text.parse().expect("an address literal")
}

/// The session id `session-0192f0c1-2345-7000-8000-000000000001`.
fn build_fixed_session_id() -> SessionId {
    SessionId::from_uuid(
        Uuid::parse_str("0192f0c1-2345-7000-8000-000000000001").expect("literal UUID is valid"),
    )
}

/// The moment `elapsed_seconds` after the Unix epoch.
fn build_timestamp_at_seconds(elapsed_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(elapsed_seconds)
}

#[test]
fn every_unit_of_an_expiry_parses_to_its_own_span() {
    assert_eq!(
        parse_expiry("30s"),
        Ok(Expiry::After(Duration::from_secs(30)))
    );
    assert_eq!(
        parse_expiry("15m"),
        Ok(Expiry::After(Duration::from_secs(900)))
    );
    assert_eq!(
        parse_expiry("24h"),
        Ok(Expiry::After(Duration::from_secs(86_400)))
    );
    assert_eq!(
        parse_expiry("7d"),
        Ok(Expiry::After(Duration::from_secs(604_800)))
    );
    assert_eq!(parse_expiry("never"), Ok(Expiry::Never));
}

#[test]
fn an_expiry_that_is_not_a_count_and_a_unit_is_refused_with_one_message() {
    assert_eq!(parse_expiry(""), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("12"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("12x"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("h"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("-1h"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(
        parse_expiry("NEVER"),
        Err(EXPECTED_EXPIRY_ERROR.to_string())
    );
}

#[test]
fn an_expiry_whose_unit_is_a_multi_byte_character_is_refused_and_never_panics() {
    // The unit is read as a whole character: `30é` is refused, and the string
    // is never split inside `é`.
    assert_eq!(parse_expiry("30é"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("30日"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("é"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
}

#[test]
fn an_expiry_wrapped_in_whitespace_is_refused() {
    assert_eq!(parse_expiry(" 1h"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("1 h"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("1h "), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(
        parse_expiry(" never"),
        Err(EXPECTED_EXPIRY_ERROR.to_string())
    );
}

#[test]
fn leading_zeros_in_a_count_read_as_the_same_span() {
    assert_eq!(
        parse_expiry("007h"),
        Ok(Expiry::After(Duration::from_secs(7 * 3600)))
    );
}

#[test]
fn a_count_of_zero_parses_and_makes_a_grant_that_never_works() {
    // A zero span is taken as written: the grant runs out at the instant it
    // is made, and the token it prints admits nothing.
    assert_eq!(parse_expiry("0s"), Ok(Expiry::After(Duration::ZERO)));
    assert_eq!(parse_expiry("0h"), Ok(Expiry::After(Duration::ZERO)));
    assert_eq!(parse_expiry("0d"), Ok(Expiry::After(Duration::ZERO)));
}

#[test]
fn a_count_written_with_a_leading_plus_reads_as_that_count() {
    assert_eq!(
        parse_expiry("+1h"),
        Ok(Expiry::After(Duration::from_secs(3600)))
    );
    assert_eq!(
        parse_expiry("+30s"),
        Ok(Expiry::After(Duration::from_secs(30)))
    );
}

#[test]
fn an_expiry_of_exactly_36500_days_parses_in_every_unit() {
    // 36500 days is 876000 hours, 52560000 minutes and 3153600000 seconds.
    let maximum_expiry = Ok(Expiry::After(Duration::from_secs(3_153_600_000)));
    assert_eq!(parse_expiry("36500d"), maximum_expiry);
    assert_eq!(parse_expiry("876000h"), maximum_expiry);
    assert_eq!(parse_expiry("52560000m"), maximum_expiry);
    assert_eq!(parse_expiry("3153600000s"), maximum_expiry);
}

#[test]
fn an_expiry_over_36500_days_is_refused_with_the_limit_and_never() {
    for refused_text in [
        "3153600001s",
        "52560001m",
        "876001h",
        "36501d",
        "99999999999999d",
        "10000000000000000000s",
    ] {
        assert_eq!(
            parse_expiry(refused_text),
            Err(TOO_LONG_EXPIRY_ERROR.to_string()),
            "for {refused_text:?}"
        );
    }
}

#[test]
fn an_expiry_past_u64_seconds_is_refused_with_the_limit_and_never() {
    // 213503982334601 days is the most days that fit in u64 seconds;
    // 213503982334602 days and u64::MAX days do not. 18446744073709551616 is
    // one more than u64::MAX, so the count itself does not fit.
    for refused_text in [
        "213503982334601d",
        "213503982334602d",
        "18446744073709551615d",
        "18446744073709551616s",
        "99999999999999999999999999999s",
    ] {
        assert_eq!(
            parse_expiry(refused_text),
            Err(TOO_LONG_EXPIRY_ERROR.to_string()),
            "for {refused_text:?}"
        );
    }
}

#[test]
fn an_overflowing_count_with_a_stray_character_is_refused_as_not_a_length() {
    // The count is checked for digits before it is read as a number: a
    // count too large for u64 that also holds a letter is not a length.
    assert_eq!(
        parse_expiry("99999999999999999999x9s"),
        Err(EXPECTED_EXPIRY_ERROR.to_string())
    );
    assert_eq!(parse_expiry("+s"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
    assert_eq!(parse_expiry("++1h"), Err(EXPECTED_EXPIRY_ERROR.to_string()));
}

#[test]
fn a_bare_grant_covers_every_session_and_lasts_a_day() {
    assert_eq!(
        parse_share_command(&["koshi", "share", "grant", "alice"]),
        ShareCommand::Grant {
            identity: "alice".to_string(),
            session_reference: None,
            token_expiry: Expiry::After(Duration::from_secs(86_400)),
        }
    );
}

#[test]
fn a_grant_takes_a_session_name_and_a_never_expiry() {
    assert_eq!(
        parse_share_command(&[
            "koshi",
            "share",
            "grant",
            "alice",
            "--session",
            "quiet-lake",
            "--expires",
            "never",
        ]),
        ShareCommand::Grant {
            identity: "alice".to_string(),
            session_reference: Some(SessionReference::SessionName("quiet-lake".to_string())),
            token_expiry: Expiry::Never,
        }
    );
}

#[test]
fn a_grant_with_an_expiry_over_36500_days_is_a_usage_error_naming_the_limit() {
    let parse_error = Cli::try_parse_from([
        "koshi",
        "share",
        "grant",
        "alice",
        "--expires",
        "99999999999999d",
    ])
    .expect_err("an expiry over 36500 days must not parse");
    assert_eq!(parse_error.kind(), clap::error::ErrorKind::ValueValidation);
    assert_eq!(
        std::error::Error::source(&parse_error).map(ToString::to_string),
        Some(TOO_LONG_EXPIRY_ERROR.to_string())
    );
}

#[test]
fn a_listing_takes_the_json_format_flag() {
    assert_eq!(
        parse_share_command(&["koshi", "share", "list", "--format", "json"]),
        ShareCommand::List {
            session_reference: None,
            output_format: OutputFormat::Json,
        }
    );
}

#[test]
fn a_grant_block_with_no_terminal_to_ask_in_names_the_line_to_add_and_share_open() {
    let connection_token = ConnectionToken::from_secret("f00d");
    let rendered_output =
        output::render_share_grant(&connection_token, "alice", &TokenScope::HostWide, false)
            + &output::render_remote_ready(
                Some("alice"),
                &RemoteReady::NoTerminal {
                    router_config_file_path: Some(PathBuf::from("koshi-config/koshi.kdl")),
                },
            );

    assert_eq!(
        rendered_output,
        "anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n\
         koshi.kdl names no remote listen address, and there is no terminal to ask in. Add \
         `remote-listen \"0.0.0.0:7654\"` to koshi-config/koshi.kdl, then run `koshi share \
         open`. This token cannot be used to connect until the port opens.\n"
    );
    assert_eq!(
        output::render_remote_ready(
            None,
            &RemoteReady::NoTerminal {
                router_config_file_path: None,
            }
        ),
        "koshi.kdl names no remote listen address, and there is no terminal to ask in. Add \
         `remote-listen \"0.0.0.0:7654\"` to koshi.kdl, then run `koshi share open`.\n"
    );
}

#[test]
fn a_grant_block_after_a_no_names_share_open() {
    let connection_token = ConnectionToken::from_secret("f00d");
    let rendered_output =
        output::render_share_grant(&connection_token, "alice", &TokenScope::HostWide, false)
            + &output::render_remote_ready(Some("alice"), &RemoteReady::Off);

    assert_eq!(
        rendered_output,
        "anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n\
         the port stays closed. Run `koshi share open` to open it. This token cannot be used \
         to connect until the port opens.\n"
    );
}

#[test]
fn a_grant_block_with_remote_access_on_ends_with_the_command_that_connects() {
    let connection_token = ConnectionToken::from_secret("f00d");
    let rendered_output =
        output::render_share_grant(&connection_token, "alice", &TokenScope::HostWide, false)
            + &output::render_remote_ready(
                Some("alice"),
                &RemoteReady::On {
                    remote_listen_address: parse_listen_address("192.0.2.20:7654"),
                    host_addresses: Vec::new(),
                    host_name: Some("desk".to_string()),
                    certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
                    notes: Vec::new(),
                },
            );

    assert_eq!(
        rendered_output,
        format!(
            "anyone holding this token can run anything you can.\n\
             f00d\n\
             Everyone attached to a session this grant reaches sees the name alice.\n\
             connect from another machine:\n\
             \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
             this machine accepts connections on 192.0.2.20 only; the other machine must \
             connect to that address.\n"
        )
    );
}

#[test]
fn a_grant_block_that_replaced_one_opens_with_the_grant_that_stopped() {
    let connection_token = ConnectionToken::from_secret("f00d");
    let rendered_output = output::render_share_grant(
        &connection_token,
        "alice",
        &TokenScope::Session(build_fixed_session_id()),
        true,
    ) + &output::render_remote_ready(Some("alice"), &RemoteReady::Off);

    assert_eq!(
        rendered_output,
        "the token alice already held on session-0192f0c1-2345-7000-8000-000000000001 stopped \
         working.\n\
         anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n\
         the port stays closed. Run `koshi share open` to open it. This token cannot be used \
         to connect until the port opens.\n"
    );
}

#[test]
fn a_revoke_names_every_grant_it_stopped() {
    assert_eq!(
        output::render_share_revoke(&[
            TokenScope::HostWide,
            TokenScope::Session(build_fixed_session_id()),
        ]),
        "the grant on host stopped working.\n\
         the grant on session-0192f0c1-2345-7000-8000-000000000001 stopped working.\n"
    );
}

#[test]
fn a_revoke_that_stopped_nothing_says_the_identity_holds_no_grant() {
    assert_eq!(
        output::render_share_revoke(&[]),
        "this identity holds no grant.\n"
    );
}

/// A live host-wide grant and a revoked session-scoped one.
fn build_sample_token_entries() -> Vec<TokenEntry> {
    vec![
        TokenEntry {
            identity: "alice".to_string(),
            scope: TokenScope::HostWide,
            issued_at: build_timestamp_at_seconds(1_000),
            expires_at: Some(build_timestamp_at_seconds(87_400)),
            last_used_at: Some(build_timestamp_at_seconds(2_000)),
            revoked_at: None,
        },
        TokenEntry {
            identity: "bob".to_string(),
            scope: TokenScope::Session(build_fixed_session_id()),
            issued_at: build_timestamp_at_seconds(3_000),
            expires_at: None,
            last_used_at: None,
            revoked_at: Some(build_timestamp_at_seconds(4_000)),
        },
    ]
}

#[test]
fn a_listing_renders_one_table_row_per_grant_with_absent_times_as_a_dash() {
    assert_eq!(
        output::render_share_list(&build_sample_token_entries(), OutputFormat::Table),
        "identity  scope                                         issued                expires               last_used             revoked\n\
         alice     host                                          1970-01-01T00:16:40Z  1970-01-02T00:16:40Z  1970-01-01T00:33:20Z  -\n\
         bob       session-0192f0c1-2345-7000-8000-000000000001  1970-01-01T00:50:00Z  -                     -                     1970-01-01T01:06:40Z\n"
    );
}

#[test]
fn share_list_table_shows_an_identity_with_a_tab_on_one_line() {
    let token_entry = TokenEntry {
        identity: "bob\tsmith".to_string(),
        scope: TokenScope::HostWide,
        issued_at: build_timestamp_at_seconds(1_000),
        expires_at: None,
        last_used_at: None,
        revoked_at: None,
    };

    assert_eq!(
        output::render_share_list(&[token_entry], OutputFormat::Table),
        "identity  scope  issued                expires  last_used  revoked\n\
         bobsmith  host   1970-01-01T00:16:40Z  -        -          -\n"
    );
}

#[test]
fn a_listing_renders_every_grant_as_json_with_the_words_ids_and_times_the_table_prints() {
    assert_eq!(
        output::render_share_list(&build_sample_token_entries(), OutputFormat::Json),
        r#"[
  {
    "identity": "alice",
    "scope": "host",
    "issued_at": "1970-01-01T00:16:40Z",
    "expires_at": "1970-01-02T00:16:40Z",
    "last_used_at": "1970-01-01T00:33:20Z",
    "revoked_at": null
  },
  {
    "identity": "bob",
    "scope": "session-0192f0c1-2345-7000-8000-000000000001",
    "issued_at": "1970-01-01T00:50:00Z",
    "expires_at": null,
    "last_used_at": null,
    "revoked_at": "1970-01-01T01:06:40Z"
  }
]
"#
    );
}

#[test]
fn an_empty_listing_is_the_header_row_alone_and_an_empty_json_array() {
    assert_eq!(
        output::render_share_list(&[], OutputFormat::Table),
        "identity  scope  issued  expires  last_used  revoked\n"
    );
    assert_eq!(output::render_share_list(&[], OutputFormat::Json), "[]\n");
}

#[test]
fn a_grant_block_names_the_label_people_see_for_its_identity() {
    let connection_token = ConnectionToken::from_secret("f00d");
    for (token_identity, expected_name_line) in [
        (
            "bob",
            "Everyone attached to a session this grant reaches sees the name bob.\n",
        ),
        (
            "Bob\tSmith\u{1b}\n",
            "Everyone attached to a session this grant reaches sees the name Bob Smith.\n",
        ),
        (
            "   ",
            "Everyone attached to a session this grant reaches sees a generated name.\n",
        ),
    ] {
        let secret_block = output::render_share_grant(
            &connection_token,
            token_identity,
            &TokenScope::HostWide,
            false,
        );

        assert_eq!(
            secret_block,
            format!(
                "anyone holding this token can run anything you can.\nf00d\n{expected_name_line}"
            ),
            "identity {token_identity:?}"
        );
    }
}

#[test]
fn the_secret_block_stands_on_its_own_and_says_nothing_about_connecting() {
    // The block renders whole on its own, and names nothing about connecting.
    let connection_token = ConnectionToken::from_secret("f00d");
    let secret_block =
        output::render_share_grant(&connection_token, "alice", &TokenScope::HostWide, false);

    assert_eq!(
        secret_block,
        "anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n"
    );
    assert!(
        !secret_block.contains("connect"),
        "the secret block promises nothing about reaching anything"
    );
    assert_eq!(secret_block.matches("f00d").count(), 1);
}

/// What a grant to `alice` closes with when the remote listener serves on
/// `192.0.2.20:7654` and this machine goes by `host_name`.
fn render_one_address_remote_ready_for_host_name(host_name: Option<&str>) -> String {
    output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address("192.0.2.20:7654"),
            host_addresses: Vec::new(),
            host_name: host_name.map(str::to_string),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    )
}

/// The block [`render_one_address_remote_ready_for_host_name`] gives when its
/// connect command carries `save_as_option`, such as ` --save-as desk` or the
/// empty string.
fn build_one_address_remote_ready_text(save_as_option: &str) -> String {
    format!(
        "connect from another machine:\n\
         \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
         sha256:{TEST_CERTIFICATE_FINGERPRINT}{save_as_option} [SESSION]\n\
         set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
         this machine accepts connections on 192.0.2.20 only; the other machine must \
         connect to that address.\n"
    )
}

#[test]
fn a_machine_with_no_host_name_offers_no_saved_name_and_never_the_grant_identity() {
    assert_eq!(
        render_one_address_remote_ready_for_host_name(None),
        build_one_address_remote_ready_text("")
    );
}

#[test]
fn a_host_name_with_capitals_digits_dots_hyphens_and_underscores_is_offered_as_it_reads() {
    for offered_host_name in ["Desk-01.lan", "build_box", "mylocalhost.example", "7desk"] {
        assert_eq!(
            render_one_address_remote_ready_for_host_name(Some(offered_host_name)),
            build_one_address_remote_ready_text(&format!(" --save-as {offered_host_name}")),
            "{offered_host_name}"
        );
    }
}

#[test]
fn a_host_name_a_shell_reads_as_more_than_one_plain_word_is_not_offered_as_a_saved_name() {
    for refused_host_name in [
        "",
        "my desk",
        "desk$(id)",
        "desk;id",
        "'desk'",
        "-desk",
        ".desk",
        "d\u{e9}sk",
        "desk:22",
    ] {
        assert_eq!(
            render_one_address_remote_ready_for_host_name(Some(refused_host_name)),
            build_one_address_remote_ready_text(""),
            "{refused_host_name:?}"
        );
    }
}

#[test]
fn a_host_name_that_names_the_loopback_host_is_not_offered_as_a_saved_name() {
    for refused_host_name in [
        "localhost",
        "LocalHost",
        "localhost.localdomain",
        "box.localhost",
    ] {
        assert_eq!(
            render_one_address_remote_ready_for_host_name(Some(refused_host_name)),
            build_one_address_remote_ready_text(""),
            "{refused_host_name}"
        );
    }
}

#[test]
fn a_host_name_shaped_like_a_secret_is_not_offered_as_a_saved_name() {
    let secret_shaped_host_name = "f00d".repeat(16);
    assert_eq!(
        render_one_address_remote_ready_for_host_name(Some(&secret_shaped_host_name)),
        build_one_address_remote_ready_text("")
    );
}

#[test]
fn a_router_that_could_not_answer_leaves_the_state_unread_rather_than_off() {
    // `resolve_remote_ready_or_unknown` maps a failed request to `Unknown`, and passes every
    // answer through unchanged.
    let failed_remote_ready = resolve_remote_ready_or_unknown(Err(CliError::IpcUnavailable {
        detail: "the router is not running".to_string(),
    }));
    assert_eq!(failed_remote_ready, RemoteReady::Unknown);

    let answered_remote_ready = resolve_remote_ready_or_unknown(Ok(RemoteReady::On {
        remote_listen_address: parse_listen_address("192.0.2.20:7654"),
        host_addresses: Vec::new(),
        host_name: Some("desk".to_string()),
        certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
        notes: Vec::new(),
    }));
    assert_eq!(
        answered_remote_ready,
        RemoteReady::On {
            remote_listen_address: parse_listen_address("192.0.2.20:7654"),
            host_addresses: Vec::new(),
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
        "an answer is passed through as it stands"
    );

    let off_remote_ready = resolve_remote_ready_or_unknown(Ok(RemoteReady::Off));
    assert_eq!(
        off_remote_ready,
        RemoteReady::Off,
        "including a machine that really is off"
    );
}

/// Write a `koshi.kdl` in `config_directory` with a `remote-listen` line
/// naming `remote_listen_text`, or none for `None`, and hand back its path.
fn write_koshi_config(config_directory: &Path, remote_listen_text: Option<&str>) -> PathBuf {
    let config_file_path = config_directory.join("koshi.kdl");
    let config_text = match remote_listen_text {
        Some(remote_listen_text) => format!("version 2\nremote-listen \"{remote_listen_text}\"\n"),
        None => "version 2\n".to_string(),
    };
    std::fs::write(&config_file_path, config_text).expect("the koshi.kdl is written");
    config_file_path
}

/// A `RemoteStatus` answer for a router that read `router_listen_text` from
/// `router_config_file_path` when it started, holding no connection from
/// another machine.
fn build_remote_status(
    router_listen_text: Option<&str>,
    router_config_file_path: Option<&Path>,
    is_remote_access_enabled: bool,
    is_listening: bool,
    certificate_fingerprint: Option<String>,
) -> RouterResult {
    RouterResult::RemoteStatus {
        remote_listen_address: router_listen_text.map(parse_listen_address),
        config_file_path: router_config_file_path.map(Path::to_path_buf),
        is_remote_access_enabled,
        is_listening,
        certificate_fingerprint,
        remote_connection_count: 0,
    }
}

/// What one `resolve_remote_access_ready` call asked, sent, and gave.
struct RemoteAccessExchange {
    /// What the call gave.
    remote_ready: Result<RemoteReady, CliError>,
    /// Every question the call asked.
    asked_prompt_texts: Vec<String>,
    /// The address of every open request the call sent.
    requested_addresses: Vec<Option<SocketAddr>>,
}

/// Run `resolve_remote_access_ready` on a machine that goes by `desk`, against
/// a router that answers the status request with `remote_status` and an open
/// request with `open_answer`. The operator answers the question with
/// `confirm_answer`. This koshi read `configured_address` from
/// `config_file_path`.
fn exchange_remote_access(
    config_file_path: Option<&Path>,
    configured_address: Option<SocketAddr>,
    remote_status: RouterResult,
    confirm_answer: Option<bool>,
    open_answer: RouterResult,
) -> RemoteAccessExchange {
    let mut asked_prompt_texts = Vec::new();
    let mut requested_addresses = Vec::new();
    let remote_ready = resolve_remote_access_ready(
        config_file_path,
        configured_address,
        Some("desk".to_string()),
        |prompt_text| {
            asked_prompt_texts.push(prompt_text.to_string());
            confirm_answer
        },
        |router_request_kind| match router_request_kind {
            RouterRequestKind::RemoteStatus => Ok(remote_status.clone()),
            RouterRequestKind::OpenRemotePort {
                remote_listen_address,
            } => {
                requested_addresses.push(remote_listen_address);
                Ok(open_answer.clone())
            }
            unexpected_request_kind => panic!("unexpected request {unexpected_request_kind:?}"),
        },
    );
    RemoteAccessExchange {
        remote_ready,
        asked_prompt_texts,
        requested_addresses,
    }
}

/// The router's answer once it listens on `listen_address_text`.
fn build_remote_enabled(listen_address_text: &str) -> RouterResult {
    RouterResult::RemoteEnabled {
        remote_listen_address: parse_listen_address(listen_address_text),
        certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
    }
}

/// The router's answer to an open request it refuses with `refusal_text`.
fn build_open_refusal(refusal_text: &str) -> RouterResult {
    RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: refusal_text.to_string(),
    })
}

/// A `RemoteStatus` answer for a router that has remote access off, listens on
/// nothing, and read no address from `router_config_file_path`.
fn build_closed_remote_status(router_config_file_path: Option<&Path>) -> RouterResult {
    build_remote_status(None, router_config_file_path, false, false, None)
}

/// A `RemoteStatus` answer for a router that listens on `listen_address_text`.
fn build_open_remote_status(
    listen_address_text: &str,
    router_config_file_path: Option<&Path>,
) -> RouterResult {
    build_remote_status(
        Some(listen_address_text),
        router_config_file_path,
        true,
        true,
        Some(TEST_CERTIFICATE_FINGERPRINT.to_string()),
    )
}

/// The open port at `listen_address_text`, one address of this machine, with
/// `notes`.
fn build_remote_ready_on(listen_address_text: &str, notes: Vec<RemoteListenNote>) -> RemoteReady {
    RemoteReady::On {
        remote_listen_address: parse_listen_address(listen_address_text),
        host_addresses: Vec::new(),
        host_name: Some("desk".to_string()),
        certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
        notes,
    }
}

/// The text of the `koshi.kdl` at `config_file_path`.
fn read_config_text(config_file_path: &Path) -> String {
    std::fs::read_to_string(config_file_path).expect("the koshi.kdl reads")
}

#[test]
fn a_port_open_on_the_named_address_is_neither_asked_about_nor_opened_again() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = write_koshi_config(config_directory.path(), Some("192.0.2.20:7654"));

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        Some(parse_listen_address("192.0.2.20:7654")),
        build_open_remote_status("192.0.2.20:7654", Some(&config_file_path)),
        None,
        build_open_refusal("the port is open"),
    );

    assert_eq!(
        exchange.remote_ready.expect("the router answers"),
        build_remote_ready_on("192.0.2.20:7654", Vec::new())
    );
    assert_eq!(exchange.asked_prompt_texts, Vec::<String>::new());
    assert_eq!(exchange.requested_addresses, Vec::new());
}

#[test]
fn a_serving_router_that_names_no_fingerprint_gives_no_connect_command() {
    let exchange = exchange_remote_access(
        None,
        Some(parse_listen_address("192.0.2.20:7654")),
        build_remote_status(Some("192.0.2.20:7654"), None, true, true, None),
        None,
        build_open_refusal("the port is open"),
    );

    let remote_ready_error = exchange
        .remote_ready
        .expect_err("a connect command needs a fingerprint");
    let CliError::Runtime { detail } = remote_ready_error else {
        panic!("expected a runtime failure, got {remote_ready_error:?}");
    };
    assert_eq!(
        detail,
        "the router serves the remote listen address 192.0.2.20:7654 and named no certificate \
         fingerprint"
    );
}

#[test]
fn a_named_address_opens_with_no_question_and_leaves_its_file_as_it_is() {
    // A loopback address opens the same way as any other one.
    for listen_address_text in ["192.0.2.20:7654", "127.0.0.1:7654"] {
        let config_directory = TempDir::new().expect("a config directory");
        let config_file_path =
            write_koshi_config(config_directory.path(), Some(listen_address_text));
        let config_text = read_config_text(&config_file_path);
        for router_listen_text in [Some(listen_address_text), None] {
            let exchange = exchange_remote_access(
                Some(&config_file_path),
                Some(parse_listen_address(listen_address_text)),
                build_remote_status(
                    router_listen_text,
                    Some(&config_file_path),
                    false,
                    false,
                    None,
                ),
                None,
                build_remote_enabled(listen_address_text),
            );

            assert_eq!(
                exchange.remote_ready.expect("the router answers"),
                build_remote_ready_on(listen_address_text, Vec::new()),
                "{listen_address_text}, the router read {router_listen_text:?}"
            );
            assert_eq!(exchange.asked_prompt_texts, Vec::<String>::new());
            assert_eq!(
                exchange.requested_addresses,
                vec![Some(parse_listen_address(listen_address_text))]
            );
            assert_eq!(read_config_text(&config_file_path), config_text);
        }
    }
}

#[test]
fn a_changed_address_is_sent_to_a_router_that_listens_on_the_old_one() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = write_koshi_config(config_directory.path(), Some("192.0.2.21:7654"));

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        Some(parse_listen_address("192.0.2.21:7654")),
        build_open_remote_status("192.0.2.20:7654", Some(&config_file_path)),
        None,
        build_remote_enabled("192.0.2.21:7654"),
    );

    assert_eq!(
        exchange.remote_ready.expect("the router answers"),
        build_remote_ready_on("192.0.2.21:7654", Vec::new())
    );
    assert_eq!(exchange.asked_prompt_texts, Vec::<String>::new());
    assert_eq!(
        exchange.requested_addresses,
        vec![Some(parse_listen_address("192.0.2.21:7654"))]
    );
}

#[test]
fn a_refused_open_carries_the_routers_sentence_and_whether_a_port_was_open() {
    let open_refusal = "the remote listener could not open 192.0.2.21:7654: Address already in \
                        use (os error 48)";
    let closed_status = build_closed_remote_status(None);
    let closed_enabled_status = build_remote_status(None, None, true, false, None);
    let open_status = build_open_remote_status("192.0.2.20:7654", None);
    for (remote_status, is_remote_access_enabled, was_listening, expected_grant_text) in [
        (
            closed_status,
            false,
            false,
            "remote access stays off, and the port did not open: the remote listener could not \
             open 192.0.2.21:7654: Address already in use (os error 48). Run `koshi share open` \
             once that is fixed. This token cannot be used to connect until the port opens.\n",
        ),
        (
            closed_enabled_status,
            true,
            false,
            "remote access is on, and the port did not open: the remote listener could not open \
             192.0.2.21:7654: Address already in use (os error 48). Run `koshi share open` once \
             that is fixed. This token cannot be used to connect until the port opens.\n",
        ),
        (
            open_status,
            true,
            true,
            "remote access is on, and the port did not open: the remote listener could not open \
             192.0.2.21:7654: Address already in use (os error 48). Run `koshi share open` once \
             that is fixed.\n",
        ),
    ] {
        let exchange = exchange_remote_access(
            None,
            Some(parse_listen_address("192.0.2.21:7654")),
            remote_status,
            None,
            build_open_refusal(open_refusal),
        );

        let remote_ready = exchange.remote_ready.expect("the router answers");
        assert_eq!(
            remote_ready,
            RemoteReady::Blocked {
                is_remote_access_enabled,
                was_listening,
                open_refusal: open_refusal.to_string(),
            }
        );
        assert_eq!(
            output::render_remote_ready(Some("alice"), &remote_ready),
            expected_grant_text
        );
    }
}

#[test]
fn a_yes_with_no_address_named_opens_the_port_and_saves_the_line() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = write_koshi_config(config_directory.path(), None);

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        build_closed_remote_status(Some(&config_file_path)),
        Some(true),
        build_remote_enabled("192.0.2.20:7654"),
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        exchange.asked_prompt_texts,
        vec!["Let other machines connect to desk on port 7654? [Y/n] ".to_string()]
    );
    assert_eq!(exchange.requested_addresses, vec![None]);
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::AddressSaved {
                config_file_path: config_file_path.clone()
            }]
        )
    );
    assert_eq!(
        read_config_text(&config_file_path),
        "version 2\nremote-listen \"192.0.2.20:7654\"\n"
    );
    assert_eq!(
        output::render_remote_ready(None, &remote_ready),
        format!(
            "connect from another machine:\n\
             \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret `koshi share grant` printed, or paste it when \
             asked.\n\
             this machine accepts connections on 192.0.2.20 only; the other machine must connect \
             to that address.\n\
             saved `remote-listen \"192.0.2.20:7654\"` in {}, so the port opens each time koshi \
             starts.\n",
            config_file_path.display()
        )
    );
}

#[test]
fn the_question_names_this_machine_without_its_control_characters() {
    for (host_name, expected_prompt_text) in [
        (
            None,
            "Let other machines connect to this machine on port 7654? [Y/n] ",
        ),
        (
            Some("de\u{1b}sk".to_string()),
            "Let other machines connect to desk on port 7654? [Y/n] ",
        ),
    ] {
        let mut asked_prompt_texts = Vec::new();
        let remote_ready = resolve_remote_access_ready(
            None,
            None,
            host_name,
            |prompt_text| {
                asked_prompt_texts.push(prompt_text.to_string());
                Some(false)
            },
            |_| Ok(build_closed_remote_status(None)),
        )
        .expect("the router answers");

        assert_eq!(remote_ready, RemoteReady::Off);
        assert_eq!(asked_prompt_texts, vec![expected_prompt_text.to_string()]);
    }
}

#[test]
fn a_no_and_a_missing_terminal_open_nothing_and_write_nothing() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = config_directory.path().join("koshi.kdl");
    for (confirm_answer, expected_remote_ready) in [
        (Some(false), RemoteReady::Off),
        (
            None,
            RemoteReady::NoTerminal {
                router_config_file_path: Some(config_file_path.clone()),
            },
        ),
    ] {
        let exchange = exchange_remote_access(
            Some(&config_file_path),
            None,
            build_closed_remote_status(Some(&config_file_path)),
            confirm_answer,
            build_remote_enabled("192.0.2.20:7654"),
        );

        assert_eq!(
            exchange.remote_ready.expect("the router answers"),
            expected_remote_ready
        );
        assert_eq!(exchange.asked_prompt_texts.len(), 1);
        assert_eq!(exchange.requested_addresses, Vec::new());
        assert!(!config_file_path.exists());
    }
}

#[test]
fn a_port_the_router_chose_is_named_as_not_the_default_one() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = config_directory.path().join("koshi.kdl");

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        build_closed_remote_status(Some(&config_file_path)),
        Some(true),
        build_remote_enabled("192.0.2.20:50123"),
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:50123",
            vec![
                RemoteListenNote::DefaultPortTaken,
                RemoteListenNote::AddressSaved {
                    config_file_path: config_file_path.clone()
                }
            ]
        )
    );
    assert!(
        output::render_remote_ready(None, &remote_ready).ends_with(&format!(
            "to that address.\n\
         port 7654 could not be opened, so the router took port 50123.\n\
         saved `remote-listen \"192.0.2.20:50123\"` in {}, so the port opens each time koshi \
         starts.\n",
            config_file_path.display()
        ))
    );
}

#[test]
fn an_open_port_no_file_names_is_kept_and_saved_with_no_question() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = write_koshi_config(config_directory.path(), None);

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        build_open_remote_status("192.0.2.20:50123", Some(&config_file_path)),
        None,
        build_open_refusal("the port is open"),
    );

    assert_eq!(
        exchange.remote_ready.expect("the router answers"),
        build_remote_ready_on(
            "192.0.2.20:50123",
            vec![RemoteListenNote::AddressSaved {
                config_file_path: config_file_path.clone()
            }]
        )
    );
    assert_eq!(exchange.asked_prompt_texts, Vec::<String>::new());
    assert_eq!(exchange.requested_addresses, Vec::new());
    assert_eq!(
        read_config_text(&config_file_path),
        "version 2\nremote-listen \"192.0.2.20:50123\"\n"
    );
}

#[test]
fn a_line_added_while_the_question_waited_is_kept_and_named() {
    // This koshi read a `koshi.kdl` with no address; the file names one by the
    // time the port is open.
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = write_koshi_config(config_directory.path(), Some("192.0.2.21:7654"));

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        build_closed_remote_status(Some(&config_file_path)),
        Some(true),
        build_remote_enabled("192.0.2.20:7654"),
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::ConfigMismatched(
                ConfigMismatch::FileChanged {
                    config_file_path: config_file_path.clone(),
                    configured_address: Some(parse_listen_address("192.0.2.21:7654")),
                }
            )]
        )
    );
    assert_eq!(
        read_config_text(&config_file_path),
        "version 2\nremote-listen \"192.0.2.21:7654\"\n"
    );
    assert!(
        output::render_remote_ready(None, &remote_ready).ends_with(&format!(
        "{} names the remote listen address 192.0.2.21:7654, and the running router listens on \
         the remote listen address 192.0.2.20:7654. Run `koshi share open` to listen on that \
         address.\n",
        config_file_path.display()
    ))
    );
}

#[test]
fn a_file_that_cannot_be_changed_leaves_the_port_open_and_names_the_line() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = config_directory.path().join("koshi.kdl");
    std::fs::write(&config_file_path, "pane {\n").expect("the koshi.kdl is written");

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        build_closed_remote_status(Some(&config_file_path)),
        Some(true),
        build_remote_enabled("192.0.2.20:7654"),
    );

    let save_error = format!(
        "config failed: {} is not KDL; add remote-listen by hand",
        config_file_path.display()
    );
    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::AddressNotSaved {
                config_file_path: config_file_path.clone(),
                save_error: save_error.clone(),
            }]
        )
    );
    assert_eq!(read_config_text(&config_file_path), "pane {\n");
    assert!(
        output::render_remote_ready(None, &remote_ready).ends_with(&format!(
            "the port is open until the router ends, because {} was not changed: {save_error}. To \
         open it each time koshi starts, add `remote-listen \"192.0.2.20:7654\"` to that file.\n",
            config_file_path.display()
        ))
    );
}

#[test]
fn a_router_that_names_no_file_takes_this_koshis_address_and_saves_nothing() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = config_directory.path().join("koshi.kdl");
    for (configured_address, confirm_answer, expected_notes) in [
        (
            Some(parse_listen_address("192.0.2.20:7654")),
            None,
            Vec::new(),
        ),
        (None, Some(true), vec![RemoteListenNote::NoConfigFile]),
    ] {
        let exchange = exchange_remote_access(
            Some(&config_file_path),
            configured_address,
            build_closed_remote_status(None),
            confirm_answer,
            build_remote_enabled("192.0.2.20:7654"),
        );

        assert_eq!(
            exchange.remote_ready.expect("the router answers"),
            build_remote_ready_on("192.0.2.20:7654", expected_notes)
        );
        assert_eq!(exchange.requested_addresses, vec![configured_address]);
        assert!(!config_file_path.exists());
    }
    assert!(output::render_remote_ready(
        None,
        &build_remote_ready_on("192.0.2.20:7654", vec![RemoteListenNote::NoConfigFile])
    )
    .ends_with(
        "the port is open until the router ends, because the router names no koshi.kdl that it \
         reads.\n"
    ));
}

#[test]
fn a_router_reading_another_file_opens_the_address_that_file_names() {
    let router_config_directory = TempDir::new().expect("the router's config directory");
    let router_config_file_path =
        write_koshi_config(router_config_directory.path(), Some("192.0.2.20:7654"));
    let config_directory = TempDir::new().expect("this koshi's config directory");
    let config_file_path = write_koshi_config(config_directory.path(), Some("127.0.0.1:7654"));

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        Some(parse_listen_address("127.0.0.1:7654")),
        build_closed_remote_status(Some(&router_config_file_path)),
        None,
        build_remote_enabled("192.0.2.20:7654"),
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        exchange.requested_addresses,
        vec![Some(parse_listen_address("192.0.2.20:7654"))]
    );
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::ConfigMismatched(
                ConfigMismatch::OtherFile {
                    router_config_file_path: Some(router_config_file_path.clone()),
                    config_file_path: Some(config_file_path.clone()),
                    configured_address: Some(parse_listen_address("127.0.0.1:7654")),
                }
            )]
        )
    );
    assert!(
        output::render_remote_ready(None, &remote_ready).ends_with(&format!(
        "the running router reads {}, which names the remote listen address 192.0.2.20:7654, and \
         this koshi reads {}, which names the remote listen address 127.0.0.1:7654. Set \
         remote-listen in {}, then run `koshi share open`.\n",
        router_config_file_path.display(),
        config_file_path.display(),
        router_config_file_path.display()
    ))
    );
}

#[test]
fn a_router_reading_another_file_with_no_address_takes_this_koshis_and_saves_it_there() {
    let router_config_directory = TempDir::new().expect("the router's config directory");
    let router_config_file_path = write_koshi_config(router_config_directory.path(), None);
    let config_directory = TempDir::new().expect("this koshi's config directory");
    let config_file_path = write_koshi_config(config_directory.path(), Some("192.0.2.20:7654"));
    let config_text = read_config_text(&config_file_path);

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        Some(parse_listen_address("192.0.2.20:7654")),
        build_closed_remote_status(Some(&router_config_file_path)),
        None,
        build_remote_enabled("192.0.2.20:7654"),
    );

    assert_eq!(
        exchange.requested_addresses,
        vec![Some(parse_listen_address("192.0.2.20:7654"))]
    );
    assert_eq!(
        exchange.remote_ready.expect("the router answers"),
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::AddressSaved {
                config_file_path: router_config_file_path.clone()
            }]
        )
    );
    assert_eq!(
        read_config_text(&router_config_file_path),
        "version 2\nremote-listen \"192.0.2.20:7654\"\n"
    );
    assert_eq!(read_config_text(&config_file_path), config_text);
}

#[test]
fn a_mismatch_check_finds_nothing_while_both_reads_agree() {
    let router_config_file_path = Path::new("router-config/koshi.kdl");
    let config_file_path = Path::new("koshi-config/koshi.kdl");
    let listen_address = Some(parse_listen_address("127.0.0.1:7654"));

    for (router_file, router_configured_address, case_name) in [
        (
            Some(config_file_path),
            listen_address,
            "one file, one address",
        ),
        (
            Some(router_config_file_path),
            listen_address,
            "two files naming the router's address",
        ),
        (
            None,
            None,
            "a router naming no file, and this file naming its address",
        ),
    ] {
        assert_eq!(
            find_config_mismatch(
                listen_address,
                router_file,
                router_configured_address,
                Some(config_file_path),
                listen_address
            ),
            None,
            "{case_name}"
        );
    }
    assert_eq!(
        find_config_mismatch(None, None, None, None, None),
        None,
        "no file and no address anywhere"
    );
}

#[test]
fn a_mismatch_check_names_the_routers_file_before_this_koshis() {
    let router_config_file_path = PathBuf::from("router-config/koshi.kdl");

    assert_eq!(
        find_config_mismatch(
            Some(parse_listen_address("127.0.0.1:7654")),
            Some(&router_config_file_path),
            Some(parse_listen_address("0.0.0.0:7654")),
            Some(Path::new("koshi-config/koshi.kdl")),
            Some(parse_listen_address("192.0.2.20:7654")),
        ),
        Some(ConfigMismatch::FileChanged {
            config_file_path: router_config_file_path,
            configured_address: Some(parse_listen_address("0.0.0.0:7654")),
        })
    );
}

#[test]
fn the_routers_address_comes_from_its_own_file_or_the_read_this_koshi_made_of_it() {
    let config_directory = TempDir::new().expect("a config directory");
    let config_file_path = write_koshi_config(config_directory.path(), Some("192.0.2.20:7654"));
    let missing_config_file_path = config_directory.path().join("missing").join("koshi.kdl");
    let configured_address = Some(parse_listen_address("192.0.2.21:7654"));

    assert_eq!(
        read_router_configured_address(
            Some(&config_file_path),
            Some(&config_file_path),
            configured_address
        ),
        configured_address,
        "the same file is not read again"
    );
    assert_eq!(
        read_router_configured_address(
            Some(&config_file_path),
            Some(&missing_config_file_path),
            configured_address
        ),
        Some(parse_listen_address("192.0.2.20:7654")),
        "another file is read"
    );
    assert_eq!(
        read_router_configured_address(
            Some(&missing_config_file_path),
            Some(&config_file_path),
            configured_address
        ),
        None,
        "a missing file names no address"
    );
    assert_eq!(
        read_router_configured_address(None, Some(&config_file_path), configured_address),
        None,
        "a router that names no file"
    );
}

#[test]
fn a_mismatch_fact_says_what_the_router_listens_on_or_read_when_it_started() {
    let router_listen_address = Some(parse_listen_address("127.0.0.1:7654"));
    let file_changed = ConfigMismatch::FileChanged {
        config_file_path: PathBuf::from("router-config/koshi.kdl"),
        configured_address: None,
    };
    let unnamed_router_file = ConfigMismatch::OtherFile {
        router_config_file_path: None,
        config_file_path: Some(PathBuf::from("koshi-config/koshi.kdl")),
        configured_address: None,
    };
    let no_own_file = ConfigMismatch::OtherFile {
        router_config_file_path: Some(PathBuf::from("router-config/koshi.kdl")),
        config_file_path: None,
        configured_address: None,
    };
    for (config_mismatch, is_listening, expected_fact) in [
        (
            &file_changed,
            true,
            "router-config/koshi.kdl names no remote listen address, and the running router \
             listens on the remote listen address 127.0.0.1:7654",
        ),
        (
            &file_changed,
            false,
            "router-config/koshi.kdl names no remote listen address, and the running router read \
             the remote listen address 127.0.0.1:7654 from it when it started",
        ),
        (
            &unnamed_router_file,
            true,
            "the running router does not name the koshi.kdl it reads, and listens on the remote \
             listen address 127.0.0.1:7654; this koshi reads koshi-config/koshi.kdl, which names \
             no remote listen address",
        ),
        (
            &unnamed_router_file,
            false,
            "the running router does not name the koshi.kdl it reads, and read the remote listen \
             address 127.0.0.1:7654 when it started; this koshi reads koshi-config/koshi.kdl, \
             which names no remote listen address",
        ),
        (
            &no_own_file,
            true,
            "the running router reads router-config/koshi.kdl, which names the remote listen \
             address 127.0.0.1:7654, and this koshi reads no koshi.kdl",
        ),
    ] {
        assert_eq!(
            output::render_config_mismatch_fact(
                config_mismatch,
                router_listen_address,
                is_listening
            ),
            expected_fact
        );
    }
}

#[test]
fn remote_access_that_could_not_be_read_says_so_rather_than_saying_it_is_off() {
    // `Unknown` renders its own block, not the `Off` one.
    let rendered_text = output::render_remote_ready(Some("alice"), &RemoteReady::Unknown);

    assert_eq!(
        rendered_text,
        "this machine's remote access could not be read, so whether this token can connect is \
         unknown; check the reason printed above, then run `koshi share open`, which prints how \
         to connect.\n"
    );
    assert!(
        !rendered_text.contains("stays off"),
        "an unread state is not the same as switched off: {rendered_text}"
    );
}

/// What one output sink has been told so far.
#[derive(Default)]
struct WrittenOutput {
    /// Every byte written, in order.
    written_bytes: Vec<u8>,
    /// How many of them had been written when `flush` was last called, or
    /// `None` when it never was.
    flushed_byte_count: Option<usize>,
}

/// A sink the test can read while `write_share_grant` is still writing to it, and
/// which remembers where its flushes fell.
#[derive(Clone)]
struct OutputRecorder(std::rc::Rc<std::cell::RefCell<WrittenOutput>>);

impl OutputRecorder {
    fn new() -> OutputRecorder {
        OutputRecorder(std::rc::Rc::new(std::cell::RefCell::new(
            WrittenOutput::default(),
        )))
    }

    /// Everything written so far, as text.
    fn get_written_text(&self) -> String {
        String::from_utf8(self.0.borrow().written_bytes.clone()).expect("the bytes written so far")
    }

    /// Everything that had been flushed by the last flush, as text. Empty when
    /// nothing has been flushed.
    fn get_flushed_text(&self) -> String {
        let written_output = self.0.borrow();
        let flushed_byte_count = written_output.flushed_byte_count.unwrap_or(0);
        String::from_utf8(written_output.written_bytes[..flushed_byte_count].to_vec())
            .expect("the bytes flushed so far")
    }
}

impl std::io::Write for OutputRecorder {
    fn write(&mut self, output_bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .borrow_mut()
            .written_bytes
            .extend_from_slice(output_bytes);
        Ok(output_bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut written_output = self.0.borrow_mut();
        written_output.flushed_byte_count = Some(written_output.written_bytes.len());
        Ok(())
    }
}

#[test]
fn the_secret_is_written_before_anything_that_could_prompt_or_fail() {
    // Read from inside the closure: the secret is in `output_writer` before
    // `resolve_remote_ready` runs.
    let connection_token = ConnectionToken::from_secret("f00d");
    let mut output_recorder = OutputRecorder::new();
    let recorder_snapshot = output_recorder.clone();
    let output_seen_before_prompt = std::cell::RefCell::new(String::new());

    write_share_grant(
        &mut output_recorder,
        &connection_token,
        "alice",
        &TokenScope::HostWide,
        false,
        || {
            *output_seen_before_prompt.borrow_mut() = recorder_snapshot.get_written_text();
            RemoteReady::Off
        },
    )
    .expect("writing to a buffer");

    assert!(
        output_seen_before_prompt.borrow().contains("f00d"),
        "the secret was already written when the offer ran, and got: {:?}",
        output_seen_before_prompt.borrow()
    );
    assert_eq!(
        output_recorder.get_written_text(),
        "anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n\
         the port stays closed. Run `koshi share open` to open it. This token cannot \
         be used to connect until the port opens.\n"
    );
}

#[test]
fn the_secret_is_flushed_before_anything_that_could_prompt_or_fail() {
    // Read from inside the closure: the whole secret block has been flushed,
    // not only written.
    let connection_token = ConnectionToken::from_secret("f00d");
    let mut output_recorder = OutputRecorder::new();
    let recorder_snapshot = output_recorder.clone();
    let flushed_output_before_prompt = std::cell::RefCell::new(String::new());

    write_share_grant(
        &mut output_recorder,
        &connection_token,
        "alice",
        &TokenScope::HostWide,
        false,
        || {
            *flushed_output_before_prompt.borrow_mut() = recorder_snapshot.get_flushed_text();
            RemoteReady::Off
        },
    )
    .expect("writing to a buffer");

    assert_eq!(
        *flushed_output_before_prompt.borrow(),
        "anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n",
        "the whole secret block was flushed before the offer ran"
    );
}

// --- Where a share verb may run ---

/// One attached client record at `client_id`, connected from `client_origin`.
fn build_client_discovery(client_id: ClientId, client_origin: ClientOrigin) -> ClientDiscovery {
    ClientDiscovery {
        client_id,
        label: "C-swift-otter".to_string(),
        color_index: 0,
        session_id: SessionId::new(),
        attached_at: SystemTime::UNIX_EPOCH,
        viewport_size: Size {
            column_count: 80,
            row_count: 24,
        },
        active_tab_id: TabId::new(),
        focused_pane_id: None,
        lock_mode: LockMode::Normal,
        origin: client_origin,
        pane_area: None,
        terminal_focus: TerminalFocus::Unreported,
    }
}

/// One session overview holding `client_records`, with no tabs and no panes.
fn build_session_overview_with_clients(
    session_id: SessionId,
    client_records: Vec<ClientDiscovery>,
) -> SessionOverview {
    SessionOverview {
        session: SessionDiscovery {
            session_id,
            session_name: "quiet-lake".to_string(),
            created_at: SystemTime::UNIX_EPOCH,
            attached_client_ids: client_records
                .iter()
                .map(|client_record| client_record.client_id)
                .collect(),
            pane_count: 0,
        },
        tabs: Vec::new(),
        panes: Vec::new(),
        clients: client_records,
    }
}

/// A pane environment naming `session_id` and no designated client, which is
/// what a session server's first pane carries.
fn build_in_session_context(session_id: SessionId) -> InSessionContext {
    InSessionContext {
        session_id,
        client_id: None,
        pane_id: PaneId::new(),
    }
}

#[test]
fn a_pane_of_a_session_watched_only_from_this_machine_keeps_share() {
    let session_id = SessionId::new();
    let session_overview = build_session_overview_with_clients(
        session_id,
        vec![
            build_client_discovery(ClientId::new(), ClientOrigin::Local { is_same_user: true }),
            build_client_discovery(
                ClientId::new(),
                ClientOrigin::Local {
                    is_same_user: false,
                },
            ),
        ],
    );

    refuse_while_watched_from_another_machine(&build_in_session_context(session_id), |_| {
        Ok(session_overview.clone())
    })
    .expect("a session nobody reaches over the network keeps `koshi share`");
}

#[test]
fn a_pane_of_a_remotely_watched_session_refuses_share() {
    let session_id = SessionId::new();
    let session_overview = build_session_overview_with_clients(
        session_id,
        vec![
            build_client_discovery(ClientId::new(), ClientOrigin::Local { is_same_user: true }),
            build_client_discovery(
                ClientId::new(),
                ClientOrigin::Remote {
                    has_whole_machine_grant: false,
                },
            ),
        ],
    );

    let share_error = refuse_while_watched_from_another_machine(
        &build_in_session_context(session_id),
        |asked_session_id| {
            assert_eq!(
                asked_session_id, session_id,
                "the pane's own session is the one asked"
            );
            Ok(session_overview.clone())
        },
    )
    .expect_err("a remotely watched session refuses the verb");

    let CliError::CommandRejected { reason, help } = share_error else {
        panic!("expected a rejection, got {share_error:?}");
    };
    assert_eq!(reason, RejectReason::Unauthorized);
    assert_eq!(help, Some(WATCHED_FROM_ANOTHER_MACHINE_HELP.to_string()));
}

#[test]
fn a_session_answer_that_does_not_decode_refuses_share() {
    let session_id = SessionId::new();

    let share_error =
        refuse_while_watched_from_another_machine(&build_in_session_context(session_id), |_| {
            Err(CliError::IpcUnavailable {
                detail: "missing field `origin`".to_string(),
            })
        })
        .expect_err("an answer that does not decode refuses the verb");

    let CliError::CommandRejected { reason, help } = share_error else {
        panic!("expected a rejection, got {share_error:?}");
    };
    assert_eq!(reason, RejectReason::Unauthorized);
    assert_eq!(
        help,
        Some(
            "this session could not say who is attached to it, so whether anyone sees this \
             pane from another machine is unknown: IPC unavailable: missing field `origin`. \
             Run `koshi share` from a terminal outside koshi."
                .to_string()
        )
    );
}

#[test]
fn a_pane_of_a_session_nobody_is_attached_to_keeps_share() {
    let session_id = SessionId::new();

    refuse_while_watched_from_another_machine(&build_in_session_context(session_id), |_| {
        Ok(build_session_overview_with_clients(session_id, Vec::new()))
    })
    .expect("a session with no attached client keeps `koshi share`");
}

#[test]
fn a_session_that_cannot_be_asked_refuses_share() {
    let session_id = SessionId::new();

    let share_error =
        refuse_while_watched_from_another_machine(&build_in_session_context(session_id), |_| {
            Err(CliError::SessionNotFound {
                session_name: session_id.to_string(),
            })
        })
        .expect_err("a session that cannot be asked refuses the verb");

    let CliError::CommandRejected { reason, help } = share_error else {
        panic!("expected a rejection, got {share_error:?}");
    };
    assert_eq!(reason, RejectReason::Unauthorized);
    assert_eq!(
        help,
        Some(format!(
            "this session could not say who is attached to it, so whether anyone sees this \
             pane from another machine is unknown: session {session_id} is not running. Run \
             `koshi share` from a terminal outside koshi."
        ))
    );
}

/// A stand-in router: answers control-plane requests from canned data and
/// records the scope each `RevokeToken` named. Opens no socket and starts no
/// process.
struct StandInRouter {
    token_entries: Vec<TokenEntry>,
    should_refuse_host_wide: bool,
    requested_revoke_scopes: Vec<Option<TokenScope>>,
}

impl StandInRouter {
    /// A router holding `token_entries`, answering every `RevokeToken`.
    fn from_token_entries(token_entries: Vec<TokenEntry>) -> Self {
        StandInRouter {
            token_entries,
            should_refuse_host_wide: false,
            requested_revoke_scopes: Vec::new(),
        }
    }

    /// The same router, refusing a `RevokeToken` that names
    /// [`TokenScope::HostWide`].
    fn with_host_wide_refusal(mut self) -> Self {
        self.should_refuse_host_wide = true;
        self
    }

    /// Answer one request, recording the scope of every `RevokeToken`.
    ///
    /// `ListTokens` answers with the held entries. `RevokeToken` answers with the scope of each
    /// held grant it stopped, by the rule
    /// [`TokenStore::revoke_token_grants`](koshi_ipc::remote_tokens::TokenStore::revoke_token_grants)
    /// uses: the identity matches, the grant still stands, and a named scope matches exactly. A
    /// request that matches nothing answers `Revoked([])`, as the router does when a `--session`
    /// revoke finds no grant scoped to that session.
    fn submit_router_request(
        &mut self,
        router_request_kind: RouterRequestKind,
    ) -> Result<RouterResult, CliError> {
        match router_request_kind {
            RouterRequestKind::ListTokens { .. } => {
                Ok(RouterResult::Tokens(self.token_entries.clone()))
            }
            RouterRequestKind::RevokeToken { identity, scope } => {
                self.requested_revoke_scopes.push(scope.clone());
                if self.should_refuse_host_wide && scope == Some(TokenScope::HostWide) {
                    return Ok(RouterResult::Error(IpcErrorPayload {
                        code: IpcErrorCode::Unknown,
                        message: "the token store could not be written".to_string(),
                    }));
                }
                let current_time = SystemTime::now();
                let revoked_scopes: Vec<TokenScope> = self
                    .token_entries
                    .iter()
                    .filter(|token_entry| {
                        token_entry.identity == identity
                            && token_entry.is_active_at(current_time)
                            && scope
                                .as_ref()
                                .is_none_or(|requested_scope| *requested_scope == token_entry.scope)
                    })
                    .map(|token_entry| token_entry.scope.clone())
                    .collect();
                self.token_entries.retain(|token_entry| {
                    token_entry.identity != identity
                        || scope
                            .as_ref()
                            .is_some_and(|requested_scope| *requested_scope != token_entry.scope)
                });
                Ok(RouterResult::Revoked(revoked_scopes))
            }
            unexpected_router_request => {
                panic!("unexpected control-plane request: {unexpected_router_request:?}")
            }
        }
    }
}

/// One token listing row, live unless `expiration_time` is already past.
fn build_token_entry(
    identity: &str,
    token_scope: TokenScope,
    expiration_time: Option<SystemTime>,
) -> TokenEntry {
    TokenEntry {
        identity: identity.to_string(),
        scope: token_scope,
        issued_at: SystemTime::UNIX_EPOCH,
        expires_at: expiration_time,
        last_used_at: None,
        revoked_at: None,
    }
}

// --- A revoke that narrowed to one session ---

#[test]
fn the_host_wide_warning_names_the_grant_and_what_stopping_both_costs() {
    let rendered_text =
        crate::output::render_revoke_host_wide_warning("alice", &TokenScope::HostWide);

    assert_eq!(
        rendered_text,
        "alice also holds a host-wide grant, which reaches host.\n\
         stopping the grant on host alone leaves alice reaching it through the host-wide one.\n\
         stopping both leaves alice reaching no session on this machine, not just host.\n"
    );
}

/// Run [`revoke_share_grants`] for `identity` narrowed to `session_scope`
/// against `stand_in_router`, answering the confirm with `is_confirmed`, and
/// hand back the scope each `RevokeToken` named.
fn run_session_revoke(
    identity: &str,
    session_scope: TokenScope,
    mut stand_in_router: StandInRouter,
    is_confirmed: bool,
) -> Vec<Option<TokenScope>> {
    revoke_share_grants(
        identity,
        Some(&session_scope),
        |_| is_confirmed,
        |router_request_kind| stand_in_router.submit_router_request(router_request_kind),
    )
    .expect("the router answers");
    stand_in_router.requested_revoke_scopes
}

#[test]
fn a_confirmed_session_revoke_stops_the_host_wide_grant_with_it() {
    let session_scope = TokenScope::Session(SessionId::new());
    let requested_revoke_scopes = run_session_revoke(
        "alice",
        session_scope.clone(),
        StandInRouter::from_token_entries(vec![
            build_token_entry("alice", session_scope.clone(), None),
            build_token_entry("alice", TokenScope::HostWide, None),
        ]),
        true,
    );

    assert_eq!(
        requested_revoke_scopes,
        vec![Some(session_scope), Some(TokenScope::HostWide)],
        "the session grant stops first, then the host-wide one that reaches it"
    );
}

#[test]
fn a_session_revoke_that_stops_nothing_still_cascades_to_the_host_wide_grant() {
    // alice holds only a host-wide grant: the session revoke stops nothing,
    // and the host-wide revoke still follows.
    let session_scope = TokenScope::Session(SessionId::new());
    let requested_revoke_scopes = run_session_revoke(
        "alice",
        session_scope.clone(),
        StandInRouter::from_token_entries(vec![build_token_entry(
            "alice",
            TokenScope::HostWide,
            None,
        )]),
        true,
    );

    assert_eq!(
        requested_revoke_scopes,
        vec![Some(session_scope), Some(TokenScope::HostWide)],
        "nothing stopped on the session scope, and the host-wide grant still stopped"
    );
}

#[test]
fn a_refused_confirm_stops_neither_grant() {
    let requested_revoke_scopes = run_session_revoke(
        "alice",
        TokenScope::Session(SessionId::new()),
        StandInRouter::from_token_entries(vec![build_token_entry(
            "alice",
            TokenScope::HostWide,
            None,
        )]),
        false,
    );

    assert_eq!(
        requested_revoke_scopes,
        Vec::new(),
        "a no leaves both grants standing"
    );
}

#[test]
fn a_session_revoke_asks_with_the_host_wide_warning_before_the_question() {
    let session_id = SessionId::new();
    let session_scope = TokenScope::Session(session_id);
    let mut stand_in_router = StandInRouter::from_token_entries(vec![build_token_entry(
        "alice",
        TokenScope::HostWide,
        None,
    )]);
    let mut asked_questions: Vec<String> = Vec::new();

    revoke_share_grants(
        "alice",
        Some(&session_scope),
        |question_text| {
            asked_questions.push(question_text.to_string());
            false
        },
        |router_request_kind| stand_in_router.submit_router_request(router_request_kind),
    )
    .expect("the router answers");

    assert_eq!(
        asked_questions,
        vec![format!(
            "alice also holds a host-wide grant, which reaches {session_id}.\n\
             stopping the grant on {session_id} alone leaves alice reaching it through the \
             host-wide one.\n\
             stopping both leaves alice reaching no session on this machine, not just \
             {session_id}.\n\
             stop both the grant on that session and alice's host-wide grant? [y/N] "
        )]
    );
}

#[test]
fn a_session_revoke_with_no_host_wide_grant_asks_nothing_and_stops_that_one() {
    let session_scope = TokenScope::Session(SessionId::new());
    let requested_revoke_scopes = run_session_revoke(
        "alice",
        session_scope.clone(),
        StandInRouter::from_token_entries(vec![build_token_entry(
            "bob",
            TokenScope::HostWide,
            None,
        )]),
        false,
    );

    assert_eq!(
        requested_revoke_scopes,
        vec![Some(session_scope)],
        "another identity's host-wide grant prompts nothing, and the answer is not asked for"
    );
}

#[test]
fn a_revoked_host_wide_grant_prompts_nothing() {
    let session_scope = TokenScope::Session(SessionId::new());
    let mut revoked_token_entry = build_token_entry("alice", TokenScope::HostWide, None);
    revoked_token_entry.revoked_at = Some(SystemTime::UNIX_EPOCH);
    let requested_revoke_scopes = run_session_revoke(
        "alice",
        session_scope.clone(),
        StandInRouter::from_token_entries(vec![revoked_token_entry]),
        false,
    );

    assert_eq!(requested_revoke_scopes, vec![Some(session_scope)]);
}

#[test]
fn an_expired_host_wide_grant_prompts_nothing() {
    let session_scope = TokenScope::Session(SessionId::new());
    let expired_time = SystemTime::now() - Duration::from_secs(60);
    let requested_revoke_scopes = run_session_revoke(
        "alice",
        session_scope.clone(),
        StandInRouter::from_token_entries(vec![build_token_entry(
            "alice",
            TokenScope::HostWide,
            Some(expired_time),
        )]),
        false,
    );

    assert_eq!(requested_revoke_scopes, vec![Some(session_scope)]);
}

#[test]
fn a_refused_second_revoke_reports_the_grant_left_standing() {
    // The router refuses the host-wide revoke: the error names the grant still
    // standing and the command that stops it.
    let session_scope = TokenScope::Session(SessionId::new());
    let mut stand_in_router = StandInRouter::from_token_entries(vec![build_token_entry(
        "alice",
        TokenScope::HostWide,
        None,
    )])
    .with_host_wide_refusal();

    let revoke_error = revoke_share_grants(
        "alice",
        Some(&session_scope),
        |_| true,
        |router_request_kind| stand_in_router.submit_router_request(router_request_kind),
    )
    .expect_err("the second revoke was refused");

    assert_eq!(
        revoke_error.to_string(),
        "alice's host-wide grant is still standing, and still reaches that session: the token \
         store could not be written\n  run `koshi share revoke alice` to stop it"
    );
    assert_eq!(
        stand_in_router.requested_revoke_scopes,
        vec![Some(session_scope), Some(TokenScope::HostWide)],
        "both revokes were attempted"
    );
}

#[test]
fn a_revoke_naming_no_session_stops_everything_without_asking() {
    let mut stand_in_router = StandInRouter::from_token_entries(vec![build_token_entry(
        "alice",
        TokenScope::HostWide,
        None,
    )]);

    revoke_share_grants(
        "alice",
        None,
        |_| panic!("a bare revoke asks nothing"),
        |router_request_kind| stand_in_router.submit_router_request(router_request_kind),
    )
    .expect("the router answers");

    assert_eq!(
        stand_in_router.requested_revoke_scopes,
        vec![None],
        "one request, naming no scope, which stops every grant the identity holds"
    );
}

#[test]
fn a_router_refusal_is_reported_with_the_routers_own_message() {
    let router_error = build_router_refusal(&RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::NotFound,
        message: "this caller may not grant tokens".to_string(),
    }));

    assert_eq!(router_error.to_string(), "this caller may not grant tokens");
}

/// A reply of a kind the request cannot produce is reported as an unexpected
/// reply, naming its wire name.
#[test]
fn a_reply_the_request_cannot_produce_is_reported_by_its_wire_name() {
    let router_error = build_router_refusal(&RouterResult::Restarting);

    assert_eq!(
        router_error.to_string(),
        "IPC unavailable: the router answered with an unexpected Restarting reply"
    );
}

/// A [`HostAddress`] on `interface_name` for the address `ip_address_text`.
fn build_host_address(ip_address_text: &str, interface_name: &str) -> HostAddress {
    HostAddress {
        ip_address: ip_address_text.parse().expect("an address literal"),
        interface_name: interface_name.to_string(),
    }
}

#[test]
fn a_listener_on_every_ipv4_address_names_each_address_of_this_machine_with_its_interface() {
    let rendered_output = output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address("0.0.0.0:7654"),
            host_addresses: vec![
                build_host_address("192.0.2.20", "en0"),
                build_host_address("198.51.100.2", "utun3"),
            ],
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    );

    assert_eq!(
        rendered_output,
        format!(
            "connect from another machine, at the address of this one it can reach:\n\
             \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]   # en0\n\
             \x20 koshi attach --remote 198.51.100.2:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]   # utun3\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n"
        )
    );
}

#[test]
fn a_listener_on_every_ipv6_address_names_each_address_in_brackets() {
    let rendered_output = output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address("[::]:7654"),
            host_addresses: vec![build_host_address("2001:db8::20", "Wi-Fi")],
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    );

    assert_eq!(
        rendered_output,
        format!(
            "connect from another machine, at the address of this one it can reach:\n\
             \x20 koshi attach --remote [2001:db8::20]:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]   # Wi-Fi\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n"
        )
    );
}

#[test]
fn an_interface_name_is_printed_without_its_control_characters() {
    let rendered_output = output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address("0.0.0.0:7654"),
            host_addresses: vec![build_host_address("192.0.2.20", "en0\u{1b}]0;x\u{7}")],
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    );

    assert_eq!(
        rendered_output,
        format!(
            "connect from another machine, at the address of this one it can reach:\n\
             \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]   # en0]0;x\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n"
        )
    );
}

#[test]
fn a_listener_on_every_address_of_a_machine_with_none_names_a_placeholder() {
    let rendered_output = output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address("0.0.0.0:7654"),
            host_addresses: Vec::new(),
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    );

    assert_eq!(
        rendered_output,
        format!(
            "this machine has no network address right now. Connect from another machine with:\n\
             \x20 koshi attach --remote <this machine's address>:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n"
        )
    );
}

#[test]
fn a_listener_on_one_address_names_it_as_the_only_one_and_offers_the_host_name_as_the_saved_name() {
    let rendered_output = output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address("192.0.2.20:7654"),
            host_addresses: Vec::new(),
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    );

    assert_eq!(
        rendered_output,
        format!(
            "connect from another machine:\n\
             \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
             this machine accepts connections on 192.0.2.20 only; the other machine must \
             connect to that address.\n"
        )
    );
}

/// What a grant to `alice` closes with when the remote listener serves on
/// `remote_listen_address_text`, and this machine goes by `desk` and has
/// `host_addresses`.
fn render_serving_remote_ready_for_alice(
    remote_listen_address_text: &str,
    host_addresses: Vec<HostAddress>,
) -> String {
    output::render_remote_ready(
        Some("alice"),
        &RemoteReady::On {
            remote_listen_address: parse_listen_address(remote_listen_address_text),
            host_addresses,
            host_name: Some("desk".to_string()),
            certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            notes: Vec::new(),
        },
    )
}

#[test]
fn a_listener_on_ipv4_loopback_names_the_command_for_this_machine_with_its_fingerprint() {
    assert_eq!(
        render_serving_remote_ready_for_alice("127.0.0.1:7654", Vec::new()),
        format!(
            "connect from this machine:\n\
             \x20 koshi attach --remote 127.0.0.1:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
             the router listens on 127.0.0.1:7654, a loopback address, so no other machine can \
             connect to it. To let another machine connect, set remote-listen in koshi.kdl to an \
             address of this machine, such as 0.0.0.0:7654, then run `koshi share open`.\n"
        )
    );
}

#[test]
fn a_listener_on_another_ipv4_loopback_address_names_the_command_for_this_machine() {
    assert_eq!(
        render_serving_remote_ready_for_alice("127.0.0.2:7654", Vec::new()),
        format!(
            "connect from this machine:\n\
             \x20 koshi attach --remote 127.0.0.2:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
             the router listens on 127.0.0.2:7654, a loopback address, so no other machine can \
             connect to it. To let another machine connect, set remote-listen in koshi.kdl to an \
             address of this machine, such as 0.0.0.0:7654, then run `koshi share open`.\n"
        )
    );
}

#[test]
fn a_listener_on_ipv6_loopback_names_the_command_for_this_machine_in_brackets() {
    assert_eq!(
        render_serving_remote_ready_for_alice("[::1]:7654", Vec::new()),
        format!(
            "connect from this machine:\n\
             \x20 koshi attach --remote [::1]:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
             the router listens on [::1]:7654, a loopback address, so no other machine can \
             connect to it. To let another machine connect, set remote-listen in koshi.kdl to an \
             address of this machine, such as 0.0.0.0:7654, then run `koshi share open`.\n"
        )
    );
}

#[test]
fn a_listener_on_ipv4_mapped_loopback_names_the_ipv4_command_for_this_machine() {
    assert_eq!(
        render_serving_remote_ready_for_alice("[::ffff:127.0.0.1]:7654", Vec::new()),
        format!(
            "connect from this machine:\n\
             \x20 koshi attach --remote 127.0.0.1:7654 --certificate-fingerprint \
             sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
             set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
             the router listens on [::ffff:127.0.0.1]:7654, a loopback address, so no other machine can \
             connect to it. To let another machine connect, set remote-listen in koshi.kdl to an \
             address of this machine, such as 0.0.0.0:7654, then run `koshi share open`.\n"
        )
    );
}

#[test]
fn a_listener_on_one_ipv4_mapped_address_renders_as_its_ipv4_form() {
    let expected_output = format!(
        "connect from another machine:\n\
         \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
         sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]\n\
         set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n\
         this machine accepts connections on 192.0.2.20 only; the other machine must \
         connect to that address.\n"
    );

    assert_eq!(
        render_serving_remote_ready_for_alice("[::ffff:192.0.2.20]:7654", Vec::new()),
        expected_output
    );
    assert_eq!(
        render_serving_remote_ready_for_alice("192.0.2.20:7654", Vec::new()),
        expected_output
    );
}

#[test]
fn a_listener_on_ipv4_mapped_every_address_names_each_ipv4_address_of_this_machine() {
    let expected_output = format!(
        "connect from another machine, at the address of this one it can reach:\n\
         \x20 koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint \
         sha256:{TEST_CERTIFICATE_FINGERPRINT} --save-as desk [SESSION]   # en0\n\
         set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n"
    );

    assert_eq!(
        render_serving_remote_ready_for_alice(
            "[::ffff:0.0.0.0]:7654",
            vec![build_host_address("192.0.2.20", "en0")]
        ),
        expected_output
    );
    assert_eq!(
        render_serving_remote_ready_for_alice(
            "0.0.0.0:7654",
            vec![build_host_address("192.0.2.20", "en0")]
        ),
        expected_output
    );
}

#[test]
fn list_host_addresses_for_listen_address_reads_nothing_for_one_address() {
    for remote_listen_address in [
        "192.0.2.20:7654",
        "[2001:db8::20]:7654",
        "127.0.0.1:7654",
        "[::ffff:192.0.2.20]:7654",
        "[::ffff:127.0.0.1]:7654",
    ] {
        assert_eq!(
            list_host_addresses_for_listen_address(
                parse_listen_address(remote_listen_address),
                || panic!("one address lists no machine address"),
            ),
            Vec::new(),
            "{remote_listen_address}"
        );
    }
}

#[test]
fn list_host_addresses_for_listen_address_keeps_the_family_of_the_listen_address_in_order() {
    let list_machine_addresses = || {
        vec![
            build_host_address("2001:db8::20", "en0"),
            build_host_address("192.0.2.20", "en0"),
            build_host_address("2001:db8::5", "utun3"),
            build_host_address("198.51.100.2", "utun3"),
        ]
    };

    assert_eq!(
        list_host_addresses_for_listen_address(
            parse_listen_address("0.0.0.0:7654"),
            list_machine_addresses
        ),
        vec![
            build_host_address("192.0.2.20", "en0"),
            build_host_address("198.51.100.2", "utun3"),
        ]
    );
    assert_eq!(
        list_host_addresses_for_listen_address(
            parse_listen_address("[::]:7654"),
            list_machine_addresses
        ),
        vec![
            build_host_address("2001:db8::20", "en0"),
            build_host_address("2001:db8::5", "utun3"),
        ]
    );
}

#[test]
fn list_host_addresses_for_listen_address_reads_the_ipv4_addresses_for_ipv4_mapped_every_address() {
    assert_eq!(
        list_host_addresses_for_listen_address(
            parse_listen_address("[::ffff:0.0.0.0]:7654"),
            || {
                vec![
                    build_host_address("2001:db8::20", "en0"),
                    build_host_address("192.0.2.20", "en0"),
                    build_host_address("198.51.100.2", "utun3"),
                ]
            }
        ),
        vec![
            build_host_address("192.0.2.20", "en0"),
            build_host_address("198.51.100.2", "utun3"),
        ]
    );
}

#[test]
fn a_session_scope_reads_no_session_of_another_user() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    #[cfg(unix)]
    let own_user_id = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(runtime_directory.path())
            .expect("read the runtime directory")
            .uid()
    };
    #[cfg(windows)]
    let own_user_id = 1000;
    let other_user_id = own_user_id + 1;
    let session_id = SessionId::new();

    assert_eq!(
        resolve_token_scope(runtime_directory.path(), None).expect("no flag reads nothing"),
        None
    );
    let other_user_scope = resolve_token_scope(
        runtime_directory.path(),
        Some(&SessionReference::OwnedSessionId(OwnedSessionId {
            owner_user_id: other_user_id,
            session_id,
        })),
    );
    let Err(CliError::SessionNotFound { session_name }) = other_user_scope else {
        panic!("expected SessionNotFound, got {other_user_scope:?}");
    };
    assert_eq!(session_name, format!("{other_user_id}/{session_id}"));
    #[cfg(unix)]
    {
        let own_user_scope = resolve_token_scope(
            runtime_directory.path(),
            Some(&SessionReference::OwnedSessionId(OwnedSessionId {
                owner_user_id: own_user_id,
                session_id,
            })),
        );
        let Err(CliError::InvalidArgs { detail }) = own_user_scope else {
            panic!("expected InvalidArgs, got {own_user_scope:?}");
        };
        assert_eq!(
            detail,
            format!(
                "{own_user_id}/{session_id} names a session of yours; name it by its id alone: \
                 `{session_id}`"
            )
        );
    }
}
