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
                    connect_target: ConnectTarget {
                        remote_listen_address: parse_listen_address("192.0.2.20:7654"),
                        host_addresses: Vec::new(),
                        host_name: Some("desk".to_string()),
                        certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
                    },
                    remote_listen_notes: Vec::new(),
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address("192.0.2.20:7654"),
                host_addresses: Vec::new(),
                host_name: host_name.map(str::to_string),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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

/// What one `resolve_remote_access_ready` call asked, sent, and gave.
struct RemoteAccessExchange {
    /// What the call gave.
    remote_ready: Result<RemoteReady, CliError>,
    /// Every question the call asked.
    asked_prompt_texts: Vec<String>,
    /// Every request the call sent.
    sent_requests: Vec<RouterRequestKind>,
}

/// Run `resolve_remote_access_ready` on a machine that goes by `desk`, for a
/// koshi that reads `config_file_path`. The router gives `router_results` in
/// order, and the operator answers the question with `confirm_answer`.
fn exchange_remote_access(
    config_file_path: Option<&Path>,
    confirm_answer: Option<bool>,
    router_results: Vec<RouterResult>,
) -> RemoteAccessExchange {
    let mut asked_prompt_texts = Vec::new();
    let mut sent_requests = Vec::new();
    let mut router_results = router_results.into_iter();
    let remote_ready = resolve_remote_access_ready(
        config_file_path,
        Some("desk".to_string()),
        |prompt_text| {
            asked_prompt_texts.push(prompt_text.to_string());
            confirm_answer
        },
        |build_request_kind| {
            sent_requests.push(build_request_kind());
            Ok(router_results.next().expect("one answer per request"))
        },
    );
    assert_eq!(router_results.next(), None, "every answer was asked for");
    RemoteAccessExchange {
        remote_ready,
        asked_prompt_texts,
        sent_requests,
    }
}

/// A `koshi.kdl` that holds `config_text`, in a folder of its own that lasts
/// as long as the first value.
fn write_command_config_file(config_text: &str) -> (TempDir, PathBuf) {
    let config_directory = TempDir::new().expect("this koshi's config directory");
    let config_file_path = config_directory.path().join("koshi.kdl");
    std::fs::write(&config_file_path, config_text).expect("the koshi.kdl is written");
    (config_directory, config_file_path)
}

/// The open request of a koshi that reads `config_file_path`, whose
/// `remote-listen` line says `remote_listen_setting`, with the operator's yes
/// or without it.
fn build_open_request(
    config_file_path: Option<&Path>,
    remote_listen_setting: RemoteListenSetting,
    is_default_port_approved: bool,
) -> RouterRequestKind {
    RouterRequestKind::OpenConfiguredRemotePort {
        is_default_port_approved,
        command_config_file: config_file_path.map(|config_file_path| CommandConfigFile {
            config_file_path: config_file_path.to_path_buf(),
            remote_listen_setting,
        }),
    }
}

/// The port open on `listen_address_text`.
fn build_remote_port(listen_address_text: &str) -> RemotePort {
    RemotePort {
        remote_listen_address: parse_listen_address(listen_address_text),
        certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
    }
}

/// The answer of a router that reads `router_config_file_path`, whose port is
/// open on `listen_address_text` and which opened no default port.
fn build_open_result(
    listen_address_text: &str,
    router_config_file_path: Option<&Path>,
    address_save: RemoteAddressSave,
) -> RouterResult {
    RouterResult::RemotePortOpen {
        remote_port: build_remote_port(listen_address_text),
        has_default_port_failed: false,
        config_file: router_config_file_path.map(|router_config_file_path| {
            Box::new(RouterConfigFile {
                config_file_path: router_config_file_path.to_path_buf(),
                address_save,
            })
        }),
    }
}

/// How to connect to the port at `listen_address_text`, one address of this
/// machine.
fn build_connect_target(listen_address_text: &str) -> ConnectTarget {
    ConnectTarget {
        remote_listen_address: parse_listen_address(listen_address_text),
        host_addresses: Vec::new(),
        host_name: Some("desk".to_string()),
        certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
    }
}

/// The open port at `listen_address_text`, one address of this machine, with
/// `remote_listen_notes`.
fn build_remote_ready_on(
    listen_address_text: &str,
    remote_listen_notes: Vec<RemoteListenNote>,
) -> RemoteReady {
    RemoteReady::On {
        connect_target: build_connect_target(listen_address_text),
        remote_listen_notes,
    }
}

/// A `remote-listen` line that names `listen_address_text`.
fn build_address_setting(listen_address_text: &str) -> RemoteListenSetting {
    RemoteListenSetting::Address(parse_listen_address(listen_address_text))
}

/// A `remote-listen` line that names no IP address and port.
fn build_invalid_setting() -> RemoteListenSetting {
    RemoteListenSetting::Invalid {
        config_error: "line 2, column 1: ignored `remote-listen`; fix or delete that line"
            .to_string(),
    }
}

#[test]
fn an_open_port_is_neither_asked_about_nor_requested_twice() {
    let config_file_path = Path::new("koshi-config/koshi.kdl");
    for (named_text, listen_address_text) in [
        ("192.0.2.20:7654", "192.0.2.20:7654"),
        ("127.0.0.1:0", "127.0.0.1:49152"),
    ] {
        let exchange = exchange_remote_access(
            Some(config_file_path),
            None,
            vec![build_open_result(
                listen_address_text,
                Some(config_file_path),
                RemoteAddressSave::Unneeded(build_address_setting(named_text)),
            )],
        );

        assert_eq!(
            exchange.remote_ready.expect("the router answers"),
            build_remote_ready_on(listen_address_text, Vec::new())
        );
        assert_eq!(exchange.asked_prompt_texts, Vec::<String>::new());
        assert_eq!(
            exchange.sent_requests,
            vec![build_open_request(
                Some(config_file_path),
                RemoteListenSetting::Unset,
                false
            )]
        );
    }
}

#[test]
fn a_yes_sends_the_request_again_with_the_approval() {
    let config_file_path = Path::new("koshi-config/koshi.kdl");

    let exchange = exchange_remote_access(
        Some(config_file_path),
        Some(true),
        vec![
            RouterResult::RemotePortQuestion {
                config_file_path: Some(config_file_path.to_path_buf()),
            },
            build_open_result(
                "192.0.2.20:7654",
                Some(config_file_path),
                RemoteAddressSave::Saved,
            ),
        ],
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::AddressSaved {
                config_file_path: config_file_path.to_path_buf(),
            }]
        )
    );
    assert_eq!(
        exchange.asked_prompt_texts,
        vec!["Let other machines connect to desk on port 7654? [Y/n] ".to_string()]
    );
    assert_eq!(
        exchange.sent_requests,
        vec![
            build_open_request(Some(config_file_path), RemoteListenSetting::Unset, false),
            build_open_request(Some(config_file_path), RemoteListenSetting::Unset, true),
        ]
    );
    assert!(output::render_remote_ready(None, &remote_ready).ends_with(
        "saved `remote-listen \"192.0.2.20:7654\"` in koshi-config/koshi.kdl, so the port opens \
         each time koshi starts.\n"
    ));
}

#[test]
fn a_no_and_a_missing_terminal_send_nothing_more() {
    let router_config_file_path = PathBuf::from("router-config/koshi.kdl");
    for (confirm_answer, expected_remote_ready) in [
        (Some(false), RemoteReady::Off),
        (
            None,
            RemoteReady::NoTerminal {
                router_config_file_path: Some(router_config_file_path.clone()),
            },
        ),
    ] {
        let exchange = exchange_remote_access(
            None,
            confirm_answer,
            vec![RouterResult::RemotePortQuestion {
                config_file_path: Some(router_config_file_path.clone()),
            }],
        );

        assert_eq!(
            exchange.remote_ready.expect("the router answers"),
            expected_remote_ready
        );
        assert_eq!(
            exchange.sent_requests,
            vec![build_open_request(None, RemoteListenSetting::Unset, false)]
        );
    }
}

#[test]
fn the_question_names_the_host_without_control_characters_or_says_this_machine() {
    for (host_name, expected_machine_name) in [
        (None, "this machine"),
        (Some("de\u{1b}[31msk".to_string()), "de[31msk"),
    ] {
        let mut asked_prompt_text = String::new();
        let remote_ready = resolve_remote_access_ready(
            None,
            host_name,
            |prompt_text| {
                asked_prompt_text = prompt_text.to_string();
                Some(false)
            },
            |_| {
                Ok(RouterResult::RemotePortQuestion {
                    config_file_path: None,
                })
            },
        )
        .expect("the router answers");

        assert_eq!(remote_ready, RemoteReady::Off);
        assert_eq!(
            asked_prompt_text,
            format!("Let other machines connect to {expected_machine_name} on port 7654? [Y/n] ")
        );
    }
}

#[test]
fn the_free_port_note_follows_the_routers_answer_and_not_the_port_number() {
    // Another command opened port 9000 while this one waited for its answer.
    let config_file_path = Path::new("koshi-config/koshi.kdl");
    for has_default_port_failed in [false, true] {
        let exchange = exchange_remote_access(
            Some(config_file_path),
            Some(true),
            vec![
                RouterResult::RemotePortQuestion {
                    config_file_path: Some(config_file_path.to_path_buf()),
                },
                RouterResult::RemotePortOpen {
                    remote_port: build_remote_port("192.0.2.20:9000"),
                    has_default_port_failed,
                    config_file: Some(Box::new(RouterConfigFile {
                        config_file_path: config_file_path.to_path_buf(),
                        address_save: RemoteAddressSave::Unneeded(build_address_setting(
                            "192.0.2.20:9000",
                        )),
                    })),
                },
            ],
        );

        let remote_ready = exchange.remote_ready.expect("the router answers");
        let expected_notes = if has_default_port_failed {
            vec![RemoteListenNote::DefaultPortTaken]
        } else {
            Vec::new()
        };
        assert_eq!(
            remote_ready,
            build_remote_ready_on("192.0.2.20:9000", expected_notes)
        );
        assert_eq!(
            output::render_remote_ready(None, &remote_ready)
                .ends_with("port 7654 could not be opened, so the router took port 9000.\n"),
            has_default_port_failed
        );
    }
}

#[test]
fn a_refusal_names_the_port_that_is_still_open_with_its_connect_command() {
    let open_refusal = "the remote listener could not open 192.0.2.21:7655: Address already in \
                        use (os error 48)";
    for (is_remote_access_enabled, open_address_text, expected_grant_text) in [
        (
            false,
            None,
            format!(
                "remote access stays off, and the port did not open: {open_refusal}. Run `koshi \
                 share open` once that is fixed. This token cannot be used to connect until the \
                 port opens.\n"
            ),
        ),
        (
            true,
            None,
            format!(
                "remote access is on, and the port did not open: {open_refusal}. Run `koshi share \
                 open` once that is fixed. This token cannot be used to connect until the port \
                 opens.\n"
            ),
        ),
        (
            true,
            Some("192.0.2.20:7654"),
            format!(
                "remote access is on, and the port did not move: {open_refusal}. Run `koshi share \
                 open` once that is fixed.\n\
                 the port is still open on 192.0.2.20:7654.\n{}",
                build_one_address_remote_ready_text(" --save-as desk")
            ),
        ),
    ] {
        let exchange = exchange_remote_access(
            None,
            None,
            vec![RouterResult::RemotePortRefused {
                open_refusal: open_refusal.to_string(),
                is_remote_access_enabled,
                remote_port: open_address_text.map(build_remote_port),
            }],
        );

        let remote_ready = exchange.remote_ready.expect("the router answers");
        assert_eq!(
            remote_ready,
            RemoteReady::Blocked {
                is_remote_access_enabled,
                open_refusal: open_refusal.to_string(),
                connect_target: open_address_text.map(build_connect_target),
            }
        );
        assert_eq!(
            output::render_remote_ready(Some("alice"), &remote_ready),
            expected_grant_text
        );
        assert!(!output::render_remote_ready(None, &remote_ready).contains("This token"));
    }
}

#[test]
fn a_router_that_refuses_the_request_itself_is_an_error_with_its_sentence() {
    let exchange = exchange_remote_access(
        None,
        None,
        vec![RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::UnsupportedKind,
            message: "this router has no request kind named OpenConfiguredRemotePort; it \
                      runs koshi 0.7.0 from /opt/koshi; use that koshi for it"
                .to_string(),
        })],
    );

    let request_error = exchange.remote_ready.expect_err("the router refuses");
    let CliError::Runtime { detail } = request_error else {
        panic!("expected a runtime failure, got {request_error:?}");
    };
    assert_eq!(
        detail,
        "this router has no request kind named OpenConfiguredRemotePort; it runs koshi 0.7.0 \
         from /opt/koshi; use that koshi for it"
    );
}

#[test]
fn a_file_that_does_not_name_the_open_port_gives_one_note_with_its_step() {
    let config_file_path = PathBuf::from("koshi-config/koshi.kdl");
    let listens_clause =
        "and the running router listens on the remote listen address 192.0.2.20:7654";
    for (remote_listen_setting, expected_line) in [
        (
            build_address_setting("192.0.2.21:7654"),
            format!(
                "koshi-config/koshi.kdl names the remote listen address 192.0.2.21:7654, \
                 {listens_clause}. Run `koshi share open` to listen on that address.\n"
            ),
        ),
        (
            RemoteListenSetting::Unset,
            format!(
                "koshi-config/koshi.kdl names no remote listen address, {listens_clause}. Add \
                 `remote-listen \"192.0.2.20:7654\"` to that file to open the port each time \
                 koshi starts, or run `koshi restart-servers` to close it.\n"
            ),
        ),
        (
            build_invalid_setting(),
            format!(
                "koshi-config/koshi.kdl gives no remote listen address that can be used: line 2, \
                 column 1: ignored `remote-listen`; fix or delete that line, {listens_clause}. \
                 Run `koshi share open` once that is fixed.\n"
            ),
        ),
    ] {
        let exchange = exchange_remote_access(
            Some(&config_file_path),
            None,
            vec![build_open_result(
                "192.0.2.20:7654",
                Some(&config_file_path),
                RemoteAddressSave::Unneeded(remote_listen_setting.clone()),
            )],
        );

        let remote_ready = exchange.remote_ready.expect("the router answers");
        assert_eq!(
            remote_ready,
            build_remote_ready_on(
                "192.0.2.20:7654",
                vec![RemoteListenNote::ConfigMismatched(
                    ConfigMismatch::FileChanged {
                        config_file_path: config_file_path.clone(),
                        remote_listen_setting,
                    }
                )]
            )
        );
        let rendered_text = output::render_remote_ready(None, &remote_ready);
        assert!(rendered_text.ends_with(&expected_line), "{rendered_text}");
    }
}

#[test]
fn a_line_that_was_not_saved_gives_the_reason_and_the_line_alone() {
    let config_file_path = PathBuf::from("koshi-config/koshi.kdl");

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        vec![build_open_result(
            "192.0.2.20:7654",
            Some(&config_file_path),
            RemoteAddressSave::Failed {
                save_error: "disk full".to_string(),
            },
        )],
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::AddressNotSaved {
                config_file_path,
                save_error: "disk full".to_string(),
            }]
        )
    );
    assert!(output::render_remote_ready(None, &remote_ready).ends_with(
        "the port is open until the router ends, because koshi-config/koshi.kdl was not changed: \
         disk full. To open it each time koshi starts, add `remote-listen \"192.0.2.20:7654\"` \
         to that file.\n"
    ));
}

#[test]
fn a_router_that_names_no_file_is_noted_unless_this_koshis_file_names_the_port() {
    for (config_text, is_noted) in [
        ("version 2\nremote-listen \"192.0.2.20:7654\"\n", false),
        ("version 2\n", true),
    ] {
        let (_config_directory, config_file_path) = write_command_config_file(config_text);
        let expected_notes = if is_noted {
            vec![RemoteListenNote::ConfigMismatched(
                ConfigMismatch::UnnamedRouterFile {
                    config_file_path: Some(config_file_path.clone()),
                    remote_listen_setting: RemoteListenSetting::Unset,
                },
            )]
        } else {
            Vec::new()
        };
        let exchange = exchange_remote_access(
            Some(&config_file_path),
            None,
            vec![build_open_result(
                "192.0.2.20:7654",
                None,
                RemoteAddressSave::Unneeded(RemoteListenSetting::Unset),
            )],
        );

        let remote_ready = exchange.remote_ready.expect("the router answers");
        assert_eq!(
            remote_ready,
            build_remote_ready_on("192.0.2.20:7654", expected_notes)
        );
        let expected_text = format!(
            "{}{}",
            output::render_remote_ready(
                None,
                &build_remote_ready_on("192.0.2.20:7654", Vec::new())
            ),
            if is_noted {
                "the port is open until the router ends, because the router names no koshi.kdl \
                 that it reads.\n"
            } else {
                ""
            }
        );
        assert_eq!(
            output::render_remote_ready(None, &remote_ready),
            expected_text
        );
    }
}

#[test]
fn a_router_reading_another_file_names_both_files() {
    let router_config_file_path = PathBuf::from("router-config/koshi.kdl");
    let (_config_directory, config_file_path) =
        write_command_config_file("version 2\nremote-listen \"127.0.0.1:7654\"\n");

    let exchange = exchange_remote_access(
        Some(&config_file_path),
        None,
        vec![build_open_result(
            "192.0.2.20:7654",
            Some(&router_config_file_path),
            RemoteAddressSave::Unneeded(build_address_setting("192.0.2.20:7654")),
        )],
    );

    let remote_ready = exchange.remote_ready.expect("the router answers");
    assert_eq!(
        remote_ready,
        build_remote_ready_on(
            "192.0.2.20:7654",
            vec![RemoteListenNote::ConfigMismatched(
                ConfigMismatch::FilesDisagree {
                    router_config_file_path,
                    router_setting: build_address_setting("192.0.2.20:7654"),
                    config_file_path: config_file_path.clone(),
                    configured_setting: build_address_setting("127.0.0.1:7654"),
                }
            )]
        )
    );
    assert!(
        output::render_remote_ready(None, &remote_ready).ends_with(&format!(
            "the running router reads router-config/koshi.kdl, which names the remote listen \
             address 192.0.2.20:7654, and listens on the remote listen address 192.0.2.20:7654; \
             this koshi reads {}, which names the remote listen address 127.0.0.1:7654. To make \
             the two files agree, write `remote-listen \"127.0.0.1:7654\"` in \
             router-config/koshi.kdl, or delete the `remote-listen` line from {}, then run \
             `koshi share open`.\n",
            config_file_path.display(),
            config_file_path.display()
        ))
    );
}

#[test]
fn a_mismatch_check_compares_each_setting_with_the_routers_address() {
    let config_file_path = Path::new("koshi-config/koshi.kdl");
    for (router_listen_text, is_listening, router_setting, is_mismatch) in [
        (None, false, RemoteListenSetting::Unset, false),
        (
            Some("127.0.0.1:7654"),
            true,
            build_address_setting("127.0.0.1:7654"),
            false,
        ),
        (
            Some("127.0.0.1:49152"),
            true,
            build_address_setting("127.0.0.1:0"),
            false,
        ),
        (
            Some("127.0.0.1:0"),
            false,
            build_address_setting("127.0.0.1:0"),
            false,
        ),
        (
            Some("127.0.0.1:7654"),
            false,
            build_address_setting("127.0.0.1:0"),
            true,
        ),
        (
            Some("[fe80::1%2]:7654"),
            true,
            build_address_setting("[fe80::1%3]:7654"),
            true,
        ),
        (None, false, build_address_setting("127.0.0.1:7654"), true),
        (
            Some("127.0.0.1:7654"),
            true,
            RemoteListenSetting::Unset,
            true,
        ),
        (Some("127.0.0.1:7654"), true, build_invalid_setting(), true),
        (None, false, build_invalid_setting(), true),
    ] {
        let config_mismatch = find_config_mismatch(
            router_listen_text.map(parse_listen_address),
            is_listening,
            Some(config_file_path),
            &router_setting,
            Some(&CommandConfigFile {
                config_file_path: config_file_path.to_path_buf(),
                remote_listen_setting: RemoteListenSetting::Unset,
            }),
        );
        assert_eq!(
            config_mismatch,
            is_mismatch.then(|| ConfigMismatch::FileChanged {
                config_file_path: config_file_path.to_path_buf(),
                remote_listen_setting: router_setting.clone(),
            }),
            "{router_listen_text:?}, listening {is_listening}, {router_setting:?}"
        );
    }
}

#[test]
fn a_mismatch_check_names_two_files_that_disagree_whatever_the_router_listens_on() {
    let router_config_file_path = Path::new("router-config/koshi.kdl");
    let command_config_file = CommandConfigFile {
        config_file_path: PathBuf::from("koshi-config/koshi.kdl"),
        remote_listen_setting: build_address_setting("127.0.0.1:7654"),
    };
    for (router_listen_text, is_listening) in [
        (None, false),
        (Some("127.0.0.1:7654"), false),
        (Some("127.0.0.1:7654"), true),
        (Some("192.0.2.20:7655"), true),
    ] {
        for router_setting in [
            RemoteListenSetting::Unset,
            build_address_setting("127.0.0.1:0"),
            build_address_setting("192.0.2.20:7655"),
        ] {
            assert_eq!(
                find_config_mismatch(
                    router_listen_text.map(parse_listen_address),
                    is_listening,
                    Some(router_config_file_path),
                    &router_setting,
                    Some(&command_config_file),
                ),
                Some(ConfigMismatch::FilesDisagree {
                    router_config_file_path: router_config_file_path.to_path_buf(),
                    router_setting: router_setting.clone(),
                    config_file_path: command_config_file.config_file_path.clone(),
                    configured_setting: build_address_setting("127.0.0.1:7654"),
                }),
                "{router_listen_text:?}, listening {is_listening}, {router_setting:?}"
            );
        }
    }
}

#[test]
fn a_mismatch_check_with_two_files_that_agree_compares_the_routers_file_alone() {
    let router_config_file_path = Path::new("router-config/koshi.kdl");
    for (router_setting, configured_setting, is_mismatch) in [
        (
            build_address_setting("127.0.0.1:7654"),
            RemoteListenSetting::Unset,
            false,
        ),
        (
            build_address_setting("127.0.0.1:7654"),
            build_address_setting("127.0.0.1:7654"),
            false,
        ),
        (
            build_address_setting("127.0.0.1:7655"),
            build_address_setting("127.0.0.1:7655"),
            true,
        ),
        (RemoteListenSetting::Unset, RemoteListenSetting::Unset, true),
        // The router refuses this one for its own file.
        (
            build_invalid_setting(),
            build_address_setting("127.0.0.1:7654"),
            true,
        ),
    ] {
        assert_eq!(
            find_config_mismatch(
                Some(parse_listen_address("127.0.0.1:7654")),
                true,
                Some(router_config_file_path),
                &router_setting,
                Some(&CommandConfigFile {
                    config_file_path: PathBuf::from("koshi-config/koshi.kdl"),
                    remote_listen_setting: configured_setting.clone(),
                }),
            ),
            is_mismatch.then(|| ConfigMismatch::FileChanged {
                config_file_path: router_config_file_path.to_path_buf(),
                remote_listen_setting: router_setting.clone(),
            }),
            "{router_setting:?}, {configured_setting:?}"
        );
    }
}

#[test]
fn a_mismatch_fact_says_what_the_router_listens_on_or_read_when_it_started() {
    let router_listen_address = Some(parse_listen_address("127.0.0.1:7654"));
    let file_changed = ConfigMismatch::FileChanged {
        config_file_path: PathBuf::from("router-config/koshi.kdl"),
        remote_listen_setting: RemoteListenSetting::Unset,
    };
    let unnamed_router_file = ConfigMismatch::UnnamedRouterFile {
        config_file_path: Some(PathBuf::from("koshi-config/koshi.kdl")),
        remote_listen_setting: RemoteListenSetting::Unset,
    };
    let no_file_at_all = ConfigMismatch::UnnamedRouterFile {
        config_file_path: None,
        remote_listen_setting: RemoteListenSetting::Unset,
    };
    let files_disagree = ConfigMismatch::FilesDisagree {
        router_config_file_path: PathBuf::from("router-config/koshi.kdl"),
        router_setting: RemoteListenSetting::Unset,
        config_file_path: PathBuf::from("koshi-config/koshi.kdl"),
        configured_setting: build_address_setting("192.0.2.20:7654"),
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
            &no_file_at_all,
            true,
            "the running router does not name the koshi.kdl it reads, and listens on the remote \
             listen address 127.0.0.1:7654; this koshi reads no koshi.kdl",
        ),
        (
            &files_disagree,
            true,
            "the running router reads router-config/koshi.kdl, which names no remote listen \
             address, and listens on the remote listen address 127.0.0.1:7654; this koshi reads \
             koshi-config/koshi.kdl, which names the remote listen address 192.0.2.20:7654",
        ),
        (
            &files_disagree,
            false,
            "the running router reads router-config/koshi.kdl, which names no remote listen \
             address, and read the remote listen address 127.0.0.1:7654 when it started; this \
             koshi reads koshi-config/koshi.kdl, which names the remote listen address \
             192.0.2.20:7654",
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
            Ok(RemoteReady::Off)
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
            Ok(RemoteReady::Off)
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

#[test]
fn a_grant_whose_router_gave_no_answer_says_that_the_state_is_not_known() {
    let mut output_recorder = OutputRecorder::new();

    write_share_grant(
        &mut output_recorder,
        &ConnectionToken::from_secret("f00d"),
        "alice",
        &TokenScope::HostWide,
        false,
        || {
            Err(CliError::IpcUnavailable {
                detail: "the router closed the connection".to_string(),
            })
        },
    )
    .expect("writing to a buffer");

    assert_eq!(
        output_recorder.get_written_text(),
        "anyone holding this token can run anything you can.\n\
         f00d\n\
         Everyone attached to a session this grant reaches sees the name alice.\n\
         this machine's remote access could not be read, so whether this token can connect is \
         unknown; check the reason printed above, then run `koshi share open`, which prints how \
         to connect.\n"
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address("0.0.0.0:7654"),
                host_addresses: vec![
                    build_host_address("192.0.2.20", "en0"),
                    build_host_address("198.51.100.2", "utun3"),
                ],
                host_name: Some("desk".to_string()),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address("[::]:7654"),
                host_addresses: vec![build_host_address("2001:db8::20", "Wi-Fi")],
                host_name: Some("desk".to_string()),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address("0.0.0.0:7654"),
                host_addresses: vec![build_host_address("192.0.2.20", "en0\u{1b}]0;x\u{7}")],
                host_name: Some("desk".to_string()),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address("0.0.0.0:7654"),
                host_addresses: Vec::new(),
                host_name: Some("desk".to_string()),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address("192.0.2.20:7654"),
                host_addresses: Vec::new(),
                host_name: Some("desk".to_string()),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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
            connect_target: ConnectTarget {
                remote_listen_address: parse_listen_address(remote_listen_address_text),
                host_addresses,
                host_name: Some("desk".to_string()),
                certificate_fingerprint: TEST_CERTIFICATE_FINGERPRINT.to_string(),
            },
            remote_listen_notes: Vec::new(),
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

#[test]
fn two_config_files_that_disagree_ask_nothing_and_name_both_files_and_the_step() {
    let router_config_file_path = PathBuf::from("router-config/koshi.kdl");
    let address_line = "remote-listen \"127.0.0.1:7654\"";
    for (router_config_file_path, router_setting, config_line, expected_text) in [
        (
            Some(router_config_file_path.clone()),
            RemoteListenSetting::Unset,
            address_line,
            "the port stays closed. The running router reads router-config/koshi.kdl, which names \
             no remote listen address; this koshi reads <PATH>, which names the remote listen \
             address 127.0.0.1:7654. To make the two files agree, write `remote-listen \
             \"127.0.0.1:7654\"` in router-config/koshi.kdl, or delete the `remote-listen` line \
             from <PATH>, then run `koshi share open`.",
        ),
        (
            Some(router_config_file_path.clone()),
            build_address_setting("0.0.0.0:7654"),
            address_line,
            "the port stays closed. The running router reads router-config/koshi.kdl, which names \
             the remote listen address 0.0.0.0:7654; this koshi reads <PATH>, which names the \
             remote listen address 127.0.0.1:7654. To make the two files agree, write \
             `remote-listen \"127.0.0.1:7654\"` in router-config/koshi.kdl, or delete the \
             `remote-listen` line from <PATH>, then run `koshi share open`.",
        ),
        (
            Some(router_config_file_path),
            RemoteListenSetting::Unset,
            "remote-listen \"desk:7654\"",
            "the port stays closed. The running router reads router-config/koshi.kdl, which names \
             no remote listen address; this koshi reads <PATH>, which gives no remote listen \
             address that can be used: its `remote-listen` line is not valid: `desk:7654` is not \
             an IP address and port, such as `192.0.2.20:7654`; fix or delete that line. To make \
             the two files agree, fix <PATH>, then run `koshi share open`.",
        ),
        (
            None,
            RemoteListenSetting::Unset,
            address_line,
            "the port stays closed. The running router reads no koshi.kdl; this koshi reads \
             <PATH>, which names the remote listen address 127.0.0.1:7654. End the koshi router \
             process, then run `koshi share open`. Every session keeps running, and the router \
             that starts reads that file.",
        ),
    ] {
        let (_config_directory, config_file_path) =
            write_command_config_file(&format!("version 2\n{config_line}\n"));
        let configured_setting = load_remote_listen_setting(&config_file_path);
        let expected_text =
            expected_text.replace("<PATH>", &config_file_path.display().to_string());
        let exchange = exchange_remote_access(
            Some(&config_file_path),
            Some(true),
            vec![RouterResult::RemotePortConfigFilesDisagree {
                config_file_path: router_config_file_path.clone(),
                remote_listen_setting: router_setting.clone(),
                remote_port: None,
            }],
        );

        let remote_ready = exchange.remote_ready.expect("the router answers");
        assert_eq!(
            remote_ready,
            RemoteReady::ConfigFilesDisagree {
                router_config_file_path,
                router_setting,
                config_file_path: config_file_path.clone(),
                configured_setting: configured_setting.clone(),
                connect_target: None,
            }
        );
        assert_eq!(exchange.asked_prompt_texts, Vec::<String>::new());
        assert_eq!(
            exchange.sent_requests,
            vec![build_open_request(
                Some(&config_file_path),
                configured_setting,
                false
            )]
        );
        assert_eq!(
            output::render_remote_ready(None, &remote_ready),
            format!("{expected_text}\n")
        );
        assert_eq!(
            output::render_remote_ready(Some("alice"), &remote_ready),
            format!("{expected_text} This token cannot be used to connect until the port opens.\n")
        );
    }
}

#[test]
fn a_port_that_does_not_move_for_two_config_files_is_named_with_its_connect_command() {
    let (_config_directory, config_file_path) =
        write_command_config_file("version 2\nremote-listen \"127.0.0.1:7654\"\n");
    let remote_ready = exchange_remote_access(
        Some(&config_file_path),
        None,
        vec![RouterResult::RemotePortConfigFilesDisagree {
            config_file_path: Some(PathBuf::from("router-config/koshi.kdl")),
            remote_listen_setting: build_address_setting("0.0.0.0:7654"),
            remote_port: Some(build_remote_port("192.0.2.20:7654")),
        }],
    )
    .remote_ready
    .expect("the router answers");

    let config_file_path = config_file_path.display();
    assert_eq!(
        output::render_remote_ready(Some("alice"), &remote_ready),
        format!(
            "the port did not move. The running router reads router-config/koshi.kdl, which names \
             the remote listen address 0.0.0.0:7654; this koshi reads {config_file_path}, which \
             names the remote listen address 127.0.0.1:7654. To make the two files agree, write \
             `remote-listen \"127.0.0.1:7654\"` in router-config/koshi.kdl, or delete the \
             `remote-listen` line from {config_file_path}, then run `koshi share open`.\n\
             the port is still open on 192.0.2.20:7654.\n{}",
            build_one_address_remote_ready_text(" --save-as desk")
        )
    );
}

#[test]
fn a_request_that_goes_out_again_carries_what_the_file_says_by_then() {
    let (_config_directory, config_file_path) = write_command_config_file("version 2\n");
    let mut sent_requests = Vec::new();

    let remote_ready = resolve_remote_access_ready(
        Some(&config_file_path),
        Some("desk".to_string()),
        |_| None,
        |build_request_kind| {
            // The router restarts, and the line is added meanwhile.
            sent_requests.push(build_request_kind());
            std::fs::write(
                &config_file_path,
                "version 2\nremote-listen \"127.0.0.1:7654\"\n",
            )
            .expect("the koshi.kdl is written");
            sent_requests.push(build_request_kind());
            Ok(RouterResult::RemotePortConfigFilesDisagree {
                config_file_path: None,
                remote_listen_setting: RemoteListenSetting::Unset,
                remote_port: None,
            })
        },
    )
    .expect("the router answers");

    assert_eq!(
        remote_ready,
        RemoteReady::ConfigFilesDisagree {
            router_config_file_path: None,
            router_setting: RemoteListenSetting::Unset,
            config_file_path: config_file_path.clone(),
            configured_setting: build_address_setting("127.0.0.1:7654"),
            connect_target: None,
        }
    );
    assert_eq!(
        sent_requests,
        vec![
            build_open_request(Some(&config_file_path), RemoteListenSetting::Unset, false),
            build_open_request(
                Some(&config_file_path),
                build_address_setting("127.0.0.1:7654"),
                false
            ),
        ]
    );
}

#[test]
fn a_disagreement_answer_to_a_koshi_with_no_config_file_is_an_error() {
    let exchange = exchange_remote_access(
        None,
        None,
        vec![RouterResult::RemotePortConfigFilesDisagree {
            config_file_path: None,
            remote_listen_setting: RemoteListenSetting::Unset,
            remote_port: None,
        }],
    );

    let Err(CliError::IpcUnavailable { detail }) = exchange.remote_ready else {
        panic!("expected IpcUnavailable, got {:?}", exchange.remote_ready);
    };
    assert_eq!(
        detail,
        "the router answered with an unexpected RemotePortConfigFilesDisagree reply"
    );
}

#[test]
fn a_line_added_while_the_question_waits_goes_out_with_the_approval() {
    let config_directory = TempDir::new().expect("this koshi's config directory");
    let config_file_path = config_directory.path().join("koshi.kdl");
    let mut sent_requests = Vec::new();

    let remote_ready = resolve_remote_access_ready(
        Some(&config_file_path),
        Some("desk".to_string()),
        |_| {
            std::fs::write(
                &config_file_path,
                "version 2\nremote-listen \"127.0.0.1:7654\"\n",
            )
            .expect("the koshi.kdl is written");
            Some(true)
        },
        |build_request_kind| {
            sent_requests.push(build_request_kind());
            Ok(if sent_requests.len() == 1 {
                RouterResult::RemotePortQuestion {
                    config_file_path: None,
                }
            } else {
                RouterResult::RemotePortConfigFilesDisagree {
                    config_file_path: None,
                    remote_listen_setting: RemoteListenSetting::Unset,
                    remote_port: None,
                }
            })
        },
    )
    .expect("the router answers");

    assert_eq!(
        remote_ready,
        RemoteReady::ConfigFilesDisagree {
            router_config_file_path: None,
            router_setting: RemoteListenSetting::Unset,
            config_file_path: config_file_path.clone(),
            configured_setting: build_address_setting("127.0.0.1:7654"),
            connect_target: None,
        }
    );
    assert_eq!(
        sent_requests,
        vec![
            build_open_request(Some(&config_file_path), RemoteListenSetting::Unset, false),
            build_open_request(
                Some(&config_file_path),
                build_address_setting("127.0.0.1:7654"),
                true
            ),
        ]
    );
}
