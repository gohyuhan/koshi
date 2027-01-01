//! Tests for the dialling side: which strings count as an address, which saved
//! names are refused, what a lookup that finds no single saved server says,
//! which saved server is refused before any dial, which answer to a Hello reads as a refusal a repeat dial cannot change, what
//! an open link makes of each frame a server can answer a listing with, what
//! one sweep of the saved servers reports, how the lock that guards a
//! change to the saved-server store behaves, which saved names a store
//! load drops, how a handle follows a saved server whose addresses change, and
//! which reached address it saves.

use std::io::Write;
use std::net::TcpListener;
use std::time::SystemTime;

use koshi_core::command::{CliExitCode, CommandResult};
use koshi_core::discovery::{ServerKind, ServerVersionReport, ServerVersionRow, SessionOverview};
use koshi_core::event::RejectReason;
use koshi_core::ids::{CommandId, SessionId};
use koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT;
use koshi_ipc::error::ServerAddressFailure;
use koshi_ipc::protocol::{IpcErrorCode, IpcErrorPayload, IpcResponse, IpcResult, ProcessImageId};
use koshi_ipc::wire::MaybeKnown;
use koshi_test_support::fixtures::{
    build_session_overview, PREVIOUS_RELEASE_MALFORMED_REQUEST_ANSWER_TEXT,
};
use koshi_test_support::tcp_port::find_unassigned_loopback_address;

use koshi_ipc::remote_servers::{PendingInvite, PendingJoin, SERVER_STORE_FORMAT};

use super::*;

#[test]
fn an_address_is_a_host_and_a_port_number() {
    assert!(is_server_address("laptop.local:7654"));
    assert!(is_server_address("127.0.0.1:22"));
    assert!(is_server_address("[::1]:7654"));
}

#[test]
fn a_plain_word_is_not_an_address() {
    assert!(!is_server_address("work"));
    assert!(!is_server_address("my-desktop"));
    assert!(!is_server_address("laptop.local"), "a host with no port");
    assert!(!is_server_address("laptop.local:"), "a colon and no port");
    assert!(
        !is_server_address("laptop.local:door"),
        "text where the port goes"
    );
    assert!(!is_server_address(":7654"), "a port and no host");
    assert!(
        !is_server_address("laptop.local:99999"),
        "a number too large for a port"
    );
}

#[test]
fn an_address_takes_the_whole_range_of_port_numbers_and_nothing_outside_it() {
    assert!(is_server_address("desk.local:0"), "the lowest port number");
    assert!(
        is_server_address("desk.local:65535"),
        "the highest port number"
    );
    assert!(
        !is_server_address("desk.local:65536"),
        "one past the highest port number"
    );
    assert!(!is_server_address("desk.local:-1"), "a port below zero");
    assert!(!is_server_address(""), "nothing at all");
}

#[test]
fn a_saved_name_shaped_like_an_address_is_refused() {
    let refusal =
        validate_saved_server_name("target.example:7654").expect_err("an address shape is refused");
    let CliError::InvalidArgs { detail } = refusal else {
        panic!("a name that cannot be saved is a bad argument, not a runtime failure");
    };
    assert_eq!(
        detail,
        "target.example:7654 is the shape of an address, and a saved name must not be: \
         a lookup would take it for the server listening there. Pick a plain name."
    );
}

/// The refusal of a saved name that has the shape of a secret.
const SECRET_SHAPED_NAME_DETAIL: &str =
    "a saved name must not be 64 hex characters, the shape of a secret. Pick a plain name.";

/// The texts a pasted secret arrives as: the 64 lowercase hex characters
/// alone, and with whitespace around them.
fn build_secret_shaped_texts() -> [String; 3] {
    let secret_text = ConnectionToken::generate().expose_secret().to_string();
    [
        secret_text.clone(),
        format!(" {secret_text}"),
        format!("\t{secret_text}\n"),
    ]
}

#[test]
fn a_saved_name_that_is_a_secret_once_trimmed_is_refused_without_repeating_it() {
    for secret_shaped_name in build_secret_shaped_texts() {
        let refusal = validate_saved_server_name(&secret_shaped_name)
            .expect_err("a name with the shape of a secret is refused");

        let CliError::InvalidArgs { detail } = refusal else {
            panic!("a name that cannot be saved is a bad argument, not a runtime failure");
        };
        assert_eq!(detail, SECRET_SHAPED_NAME_DETAIL, "{secret_shaped_name:?}");
        assert!(!detail.contains(secret_shaped_name.trim()));
    }
    validate_saved_server_name(&"A".repeat(64)).expect("uppercase hex is not a secret's shape");
    validate_saved_server_name(&"a".repeat(63)).expect("63 characters is not a secret's shape");
    validate_saved_server_name(&format!("{} b", "a".repeat(64)))
        .expect("a secret and more text is not a secret's shape");
}

#[test]
fn an_empty_saved_name_is_refused() {
    let refusal = validate_saved_server_name("").expect_err("an empty name is refused");

    let CliError::InvalidArgs { detail } = refusal else {
        panic!("a name that cannot be saved is a bad argument, not a runtime failure");
    };
    assert_eq!(detail, "a saved name must not be empty. Pick a plain name.");
}

#[test]
fn a_saved_name_holding_a_control_or_invisible_formatting_character_is_refused_without_repeating_it(
) {
    for saved_server_name in ["desk\u{1b}[2J", "desk\u{7}", "\u{202E}ksed", "desk\u{2028}"] {
        let refusal = validate_saved_server_name(saved_server_name)
            .expect_err("a name with a refused character is refused");

        let CliError::InvalidArgs { detail } = refusal else {
            panic!("a name that cannot be saved is a bad argument, not a runtime failure");
        };
        assert_eq!(
            detail,
            "a saved name must not hold a control character or an invisible formatting \
             character. Pick a plain name."
        );
    }
}

#[test]
fn a_saved_server_label_takes_out_each_refused_character_of_the_name_or_the_address() {
    let mut saved_server = build_saved_server();
    saved_server.server_name = Some("desk\u{1b}[2J\u{202E}".to_string());
    assert_eq!(format_saved_server_label(&saved_server), "desk[2J");

    saved_server.server_name = None;
    saved_server.server_addresses = build_single_address("desk\u{7}.local:7654");
    assert_eq!(format_saved_server_label(&saved_server), "desk.local:7654");

    assert_eq!(format_saved_server_label(&build_saved_server()), "work");
}

#[test]
fn a_plain_saved_name_is_taken() {
    validate_saved_server_name("work").expect("a plain name is fine");
    validate_saved_server_name("desk").expect("a plain name is fine");
    validate_saved_server_name("laptop.local")
        .expect("a host with no port is not an address shape");
}

#[test]
fn the_dial_timeout_is_ten_seconds_and_the_reply_timeout_twenty() {
    assert_eq!(DIAL_TIMEOUT_DURATION, Duration::from_secs(10));
    assert_eq!(REPLY_TIMEOUT_DURATION, Duration::from_secs(20));
}

/// The address list that holds `server_address` alone.
fn build_single_address(server_address: &str) -> ServerAddresses {
    ServerAddresses::from_single_address(server_address.to_string())
}

/// Build a saved server named `work` at `desk.local:7654`.
fn build_saved_server() -> SavedServer {
    SavedServer {
        server_name: Some("work".to_string()),
        server_addresses: build_single_address("desk.local:7654"),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    }
}

/// A saved server named `desk` at `desk.local:7655`, holding a secret of its
/// own.
fn build_second_saved_server() -> SavedServer {
    SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: build_single_address("desk.local:7655"),
        ..build_saved_server()
    }
}

#[test]
fn a_selector_that_two_saved_servers_answer_to_is_refused() {
    let refusal = build_ambiguous_saved_server_error("laptop.local:7654");
    let CliError::InvalidArgs { detail } = refusal else {
        panic!("an ambiguous selector is a bad argument");
    };
    assert_eq!(
        detail,
        "More than one saved server answers to laptop.local:7654. Run `koshi remote list` and name the one you mean."
    );
}

#[test]
fn an_address_nothing_is_saved_under_is_refused_naming_the_invite() {
    let refusal = build_saved_server_not_found_error("laptop.local:7654");

    let CliError::InvalidArgs { detail } = refusal else {
        panic!("an address that is not saved is a bad argument, not a runtime failure");
    };
    assert_eq!(
        detail,
        "laptop.local:7654 is not saved. Run `koshi invite` on that machine, then `koshi join --invite` on this one."
    );
}

#[test]
fn a_plain_word_nothing_is_saved_under_is_refused_rather_than_dialled() {
    let refusal = build_saved_server_not_found_error("work");

    let CliError::InvalidArgs { detail } = refusal else {
        panic!("a selector that names nothing is a bad argument, not a runtime failure");
    };
    assert_eq!(
        detail,
        "No saved server is named work. Run `koshi remote list`."
    );
}

#[test]
fn a_secret_shaped_word_nothing_is_saved_under_is_refused_without_repeating_it() {
    for secret_shaped_selector in build_secret_shaped_texts() {
        let refusal = build_saved_server_not_found_error(&secret_shaped_selector);

        let CliError::InvalidArgs { detail } = refusal else {
            panic!("a selector that names nothing is a bad argument, not a runtime failure");
        };
        assert_eq!(
            detail,
            "No saved server is named by the 64 hex characters given, the shape of a secret, and a secret is never given here. Run `koshi remote list`.",
            "{secret_shaped_selector:?}"
        );
        assert!(!detail.contains(secret_shaped_selector.trim()));
    }
}

#[test]
fn a_secret_shaped_word_more_than_one_saved_server_answers_to_is_refused_without_repeating_it() {
    for secret_shaped_selector in build_secret_shaped_texts() {
        let refusal = build_ambiguous_saved_server_error(&secret_shaped_selector);

        let CliError::InvalidArgs { detail } = refusal else {
            panic!("an ambiguous selector is a bad argument");
        };
        assert_eq!(
            detail,
            "More than one saved server answers to the 64 hex characters given. Run `koshi remote list` and name the one you mean.",
            "{secret_shaped_selector:?}"
        );
        assert!(!detail.contains(secret_shaped_selector.trim()));
    }
}

#[test]
fn a_selector_with_nothing_in_it_names_no_saved_server() {
    let refusal = build_saved_server_not_found_error("");

    let CliError::InvalidArgs { detail } = refusal else {
        panic!("a selector that names nothing is a bad argument, not a runtime failure");
    };
    assert_eq!(
        detail,
        "No saved server is named . Run `koshi remote list`."
    );
}

#[test]
fn a_dial_failure_hands_back_the_error_it_carries_unchanged() {
    let unreachable_dial_error = DialError::Unreachable(CliError::IpcUnavailable {
        detail: "the connect to desk.local:7654 was refused".to_string(),
    });
    assert_eq!(
        CliError::from(unreachable_dial_error).to_string(),
        "IPC unavailable: the connect to desk.local:7654 was refused"
    );

    let refused_dial_error = DialError::Refused(CliError::Runtime {
        detail: "the server desk.local:7654 did not admit the connection".to_string(),
    });
    assert_eq!(
        CliError::from(refused_dial_error).to_string(),
        "the server desk.local:7654 did not admit the connection"
    );
}

#[test]
fn a_welcome_naming_a_remote_protocol_version_this_build_speaks_opens_the_connection() {
    for remote_protocol_version in [MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION] {
        let server_frame = RemoteServerFrame::Welcome {
            remote_protocol_version,
            access_term: None,
        };
        parse_remote_welcome("desk.local:7654", &server_frame).unwrap_or_else(|_| {
            panic!(
                "remote protocol version {remote_protocol_version} is inside the range this build \
                 speaks"
            )
        });
    }
}

#[test]
fn a_welcome_naming_a_remote_protocol_version_this_build_does_not_speak_is_refused() {
    let server_frame = RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION + 1,
        access_term: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("the remote protocol version is too new");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(
        detail,
        format!(
            "server desk.local:7654 settled on remote protocol version {}, which this koshi does \
             not speak: it speaks {MIN_REMOTE_PROTOCOL_VERSION} to {REMOTE_PROTOCOL_VERSION}",
            REMOTE_PROTOCOL_VERSION + 1
        )
    );
}

#[test]
fn a_welcome_naming_a_remote_protocol_version_older_than_this_build_speaks_is_refused() {
    let server_frame = RemoteServerFrame::Welcome {
        remote_protocol_version: MIN_REMOTE_PROTOCOL_VERSION - 1,
        access_term: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("the remote protocol version is too old");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(
        detail,
        format!(
            "server desk.local:7654 settled on remote protocol version {}, which this koshi does \
             not speak: it speaks {MIN_REMOTE_PROTOCOL_VERSION} to {REMOTE_PROTOCOL_VERSION}",
            MIN_REMOTE_PROTOCOL_VERSION - 1
        )
    );
}

#[test]
fn a_session_listing_where_a_welcome_belongs_is_refused() {
    let server_frame = RemoteServerFrame::Sessions(RemoteSessionListing {
        session_rows: Vec::new(),
        has_whole_machine_grant: true,
        unanswered_session_count: 0,
    });

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("a listing is not a welcome");

    // Every refusal `parse_remote_welcome` builds carries
    // `CliError::Runtime`.
    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(
        detail,
        "desk.local:7654 answered with an unexpected Sessions reply"
    );
}

#[test]
fn a_saved_server_holding_no_fingerprint_is_refused_before_any_dial() {
    let mut saved_server = build_saved_server();
    saved_server.certificate_fingerprint = None;
    // An address nothing listens on: a dial there ends unreachable, so the
    // exact refusal below proves no dial was made.
    saved_server.server_addresses = build_single_address("127.0.0.1:1");

    let refusal = connect_saved_server(&saved_server, None, None, None)
        .expect_err("a saved server with no fingerprint is refused");

    let DialError::Refused(CliError::InvalidArgs { detail }) = refusal else {
        panic!("a saved server with no fingerprint is a bad argument, not an unreachable one");
    };
    assert_eq!(
        detail,
        "work holds no certificate fingerprint, so it is not dialled. Run `koshi invite` on that machine, then `koshi join --invite` on this one."
    );
}

#[test]
fn a_refusal_naming_the_settled_version_names_expiry_and_no_old_koshi() {
    let server_frame = RemoteServerFrame::Refused {
        message: remote_wire::REMOTE_REFUSED.to_string(),
        remote_protocol_version: Some(2),
        server_remote_protocol_versions: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("a refusal is not a welcome");

    let DialError::Refused(CliError::AccessRefused { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(
        detail,
        "the server desk.local:7654 did not admit the connection: the token expired, was \
         revoked, or was never granted on that machine. `koshi invite --list` on that machine shows when each \
         grant expires or was revoked. to get access again, run `koshi invite` there, \
         then `koshi join --invite` on this machine"
    );
}

#[test]
fn a_version_refusal_from_an_older_server_names_the_step_on_that_machine() {
    let server_frame = RemoteServerFrame::Refused {
        message: "any sentence the server wrote".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: Some((2, 2)),
    };
    let Err(DialError::Refused(CliError::OutdatedServer { detail })) =
        parse_remote_welcome("desk.local:7654", &server_frame)
    else {
        panic!("a version refusal is refused");
    };
    assert_eq!(
        detail,
        format!(
            "the koshi on desk.local:7654 runs an older release than this koshi {}, so the two \
             cannot connect. update koshi on desk.local:7654 to {}",
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_VERSION"),
        )
    );
}

#[test]
fn a_version_refusal_from_a_newer_server_names_the_step_on_this_machine() {
    let server_frame = RemoteServerFrame::Refused {
        message: "any sentence the server wrote".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: Some((5, 5)),
    };
    let Err(DialError::Refused(CliError::OutdatedKoshi { detail })) =
        parse_remote_welcome("desk.local:7654", &server_frame)
    else {
        panic!("a version refusal is refused");
    };
    assert_eq!(
        detail,
        format!(
            "the koshi on desk.local:7654 runs a newer release than this koshi {}, so the two \
             cannot connect. update koshi on this machine to the release desk.local:7654 runs",
            env!("CARGO_PKG_VERSION"),
        )
    );
}

#[test]
fn a_version_refusal_without_the_server_range_names_an_older_release_and_the_step() {
    let server_frame = RemoteServerFrame::Refused {
        message: "the caller speaks remote protocol versions 3 to 3, this koshi speaks 2 to 2"
            .to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };
    let Err(DialError::Refused(CliError::OutdatedServer { detail })) =
        parse_remote_welcome("desk.local:7654", &server_frame)
    else {
        panic!("a refusal is refused");
    };
    assert_eq!(
        detail,
        format!(
            "the koshi on desk.local:7654 runs an older release than this koshi {}, so the two \
             cannot connect. update koshi on desk.local:7654 to {}",
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_VERSION"),
        )
    );
}

#[test]
fn a_refusal_naming_no_version_names_the_token_first_and_an_old_koshi_last() {
    let server_frame = RemoteServerFrame::Refused {
        message: remote_wire::REMOTE_REFUSED.to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("a refusal is not a welcome");

    let DialError::Refused(CliError::AccessRefused { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(
        detail,
        "the server desk.local:7654 did not admit the connection: the token expired, was \
         revoked, or was never granted on that machine, or that machine runs koshi 0.3.0 or 0.4.0, which cannot read \
         this koshi's request. `koshi invite --list` on that machine shows when each grant \
         expires or was revoked. to get access again, run `koshi invite` there, \
         then `koshi join --invite` on this machine. if that machine runs koshi 0.3.0 or 0.4.0, update koshi \
         there"
    );
}

/// A `Refused` frame with [`remote_wire::REMOTE_REFUSED`].
fn build_remote_refusal_frame(remote_protocol_version: Option<u32>) -> RemoteServerFrame {
    RemoteServerFrame::Refused {
        message: remote_wire::REMOTE_REFUSED.to_string(),
        remote_protocol_version,
        server_remote_protocol_versions: None,
    }
}

#[test]
fn a_server_that_cannot_read_an_opening_frame_is_named_as_an_older_release() {
    let lasting_refusal = find_lasting_refusal("desk:7654", &build_remote_refusal_frame(None));

    let Some(CliError::OutdatedServer { detail }) = lasting_refusal else {
        panic!("expected an older server, got {lasting_refusal:?}");
    };
    assert_eq!(
        detail,
        format!(
            "the koshi on desk:7654 cannot read this request: it runs an older release than this \
             koshi {}. update koshi on desk:7654",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn a_secret_that_opens_no_forward_and_no_folder_names_a_token_of_one_session() {
    let lasting_refusal = find_lasting_refusal("desk:7654", &build_remote_refusal_frame(Some(4)));

    let Some(CliError::AccessRefused { detail }) = lasting_refusal else {
        panic!("expected a refused secret, got {lasting_refusal:?}");
    };
    assert_eq!(
        detail,
        "the server desk:7654 did not admit the connection: the token expired, was revoked, was \
         never granted on that machine, or opens one session only. `koshi invite --list` on that \
         machine shows when each grant expires or was revoked. for access to the whole machine, \
         run `koshi invite` there, then `koshi join --invite` on this machine"
    );
}

#[test]
fn a_refusal_that_names_other_versions_is_lasting_and_a_full_server_is_not() {
    let build_version_refusal = |server_versions| RemoteServerFrame::Refused {
        message: "any sentence the server wrote".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: Some(server_versions),
    };
    assert!(matches!(
        find_lasting_refusal("desk:7654", &build_version_refusal((3, 3))),
        Some(CliError::OutdatedServer { .. })
    ));
    assert!(matches!(
        find_lasting_refusal("desk:7654", &build_version_refusal((5, 5))),
        Some(CliError::OutdatedKoshi { .. })
    ));
    for refusal_message in [
        remote_wire::CONNECTION_LIMIT_MESSAGE,
        remote_wire::CONNECTION_NOT_SERVED_MESSAGE,
        ROUTER_RESTARTING_MESSAGE,
    ] {
        let refusal_frame = RemoteServerFrame::Refused {
            message: refusal_message.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        };
        assert!(
            find_lasting_refusal("desk:7654", &refusal_frame).is_none(),
            "{refusal_message}"
        );
    }
}

#[test]
fn a_refusal_that_says_nothing_against_the_secret_lets_the_next_dial_run() {
    for refusal_message in [
        remote_wire::CONNECTION_LIMIT_MESSAGE,
        remote_wire::CONNECTION_NOT_SERVED_MESSAGE,
        ROUTER_RESTARTING_MESSAGE,
    ] {
        let server_frame = RemoteServerFrame::Refused {
            message: refusal_message.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        };

        let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
            .expect_err("a refusal is not a welcome");

        let DialError::Unreachable(CliError::Runtime { detail }) = refusal else {
            panic!("the next dial may succeed, got {refusal:?}");
        };
        assert_eq!(
            detail,
            format!("{refusal_message} (server desk.local:7654)")
        );
    }
}

#[test]
fn a_transfer_connection_a_full_server_refuses_does_not_say_that_the_attach_ended() {
    let refusal = read_transfer_connection_answers(
        &mut build_frame_reader(Vec::new()),
        RemoteServerFrame::Refused {
            message: remote_wire::CONNECTION_LIMIT_MESSAGE.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        },
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("a full server refuses");

    let DialError::Unreachable(CliError::Runtime { detail }) = refusal else {
        panic!("the next dial may succeed, got {refusal:?}");
    };
    assert_eq!(
        detail,
        format!(
            "{} (server desk.local:7654)",
            remote_wire::CONNECTION_LIMIT_MESSAGE
        )
    );
}

#[test]
fn any_other_refusal_keeps_the_servers_own_sentence_and_names_the_server() {
    let server_frame = RemoteServerFrame::Refused {
        message: "the session is gone".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("a refusal is not a welcome");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(detail, "the session is gone (server desk.local:7654)");
}

#[test]
fn a_certificate_that_is_not_the_expected_one_is_refused_naming_how_to_join_again() {
    // The TLS layer names no saved server; the dial of a saved record names
    // it. A certificate failure exits with `CliExitCode::IpcUnavailable`.
    let certificate_mismatch_error = classify_dial_failure(
        IpcError::CertificateMismatch {
            server_address: "desk.local:7654".to_string(),
            expected_certificate_fingerprint: "aa".repeat(32),
            presented_certificate_fingerprint: "bb".repeat(32),
            saved_server_label: None,
        },
        "work",
    );

    let DialError::Refused(CliError::ServerCertificateMismatch { detail }) =
        certificate_mismatch_error
    else {
        panic!("a certificate that is not the expected one is an IPC failure the dial refuses");
    };
    assert_eq!(
        detail,
        format!(
            "the certificate desk.local:7654 presented is not the expected one: expected \
             sha256:{}, presented sha256:{}. the secret was not sent. if that machine was installed again, \
             run `koshi remote forget work` here and `koshi invite` there, then `koshi join \
             --invite` here",
            "aa".repeat(32),
            "bb".repeat(32)
        )
    );
}

#[test]
fn a_connection_closed_during_the_handshake_is_unreachable_so_a_redial_dials_again() {
    let handshake_closed_error = classify_dial_failure(
        IpcError::TlsHandshakeClosed {
            server_address: "desk.local:7654".to_string(),
        },
        "work",
    );

    let DialError::Unreachable(CliError::IpcUnavailable { detail }) = handshake_closed_error else {
        panic!("a connection closed during the handshake can open on the next dial");
    };
    assert_eq!(
        detail,
        IpcError::TlsHandshakeClosed {
            server_address: "desk.local:7654".to_string(),
        }
        .to_string()
    );
}

#[test]
fn a_sweep_answer_names_its_server_whatever_it_says() {
    assert_eq!(
        get_reach_server_label(&Reach::Failed {
            server_label: "desk".to_string(),
            failure_message: "the certificate desk.local:7654 presented is not the expected one"
                .to_string(),
        }),
        "desk"
    );
}

// The hidden-line reader over an in-memory stream: Enter ends the entry,
// backspace removes the last byte, Ctrl-C interrupts it, and end of stream
// ends the entry where it stands.
#[test]
fn read_hidden_terminal_line_edits_and_terminators() {
    let mut plain_line_bytes = std::io::Cursor::new(b"secret\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut plain_line_bytes).unwrap(),
        "secret"
    );

    let mut carriage_terminated_line_bytes = std::io::Cursor::new(b"secret\rrest".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut carriage_terminated_line_bytes).unwrap(),
        "secret"
    );

    let mut backspaced_line_bytes = std::io::Cursor::new(b"secrex\x7ft\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut backspaced_line_bytes).unwrap(),
        "secret"
    );

    let mut interrupted_line_bytes = std::io::Cursor::new(b"sec\x03ret\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut interrupted_line_bytes)
            .expect_err("Ctrl-C interrupts the entry")
            .kind(),
        io::ErrorKind::Interrupted
    );

    let mut ended_line_bytes = std::io::Cursor::new(b"secret".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut ended_line_bytes).unwrap(),
        "secret"
    );
}

// `0x04` ends the entry where `\r` and `\n` do, and the bytes after it stay
// unread.
#[test]
fn read_hidden_terminal_line_ends_at_end_of_transmission() {
    let mut transmitted_line_bytes = std::io::Cursor::new(b"secret\x04rest".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut transmitted_line_bytes).unwrap(),
        "secret"
    );
}

// Enter with nothing before it is an empty answer, not an entry that ended.
#[test]
fn read_hidden_terminal_line_takes_an_answer_with_nothing_in_it() {
    let mut empty_line_bytes = std::io::Cursor::new(b"\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut empty_line_bytes).unwrap(),
        ""
    );
}

// End of stream with nothing typed is `UnexpectedEof`, not an empty answer.
#[test]
fn read_hidden_terminal_line_reports_an_entry_that_ended_before_anything_was_typed() {
    let mut empty_input_bytes = std::io::Cursor::new(Vec::new());
    assert_eq!(
        read_hidden_terminal_line(&mut empty_input_bytes)
            .expect_err("the input ended")
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
}

// The sweep completion: every asked server comes back as exactly one entry,
// sorted by server name.
#[test]
fn a_server_not_heard_from_comes_back_unanswered() {
    let received_reaches = vec![Reach::Reached {
        server_label: "desk".to_string(),
        remote_session_listing: build_empty_session_listing(),
    }];
    let requested_server_labels = vec!["desk".to_string(), "work".to_string()];

    assert_eq!(
        complete_reach_results(received_reaches, requested_server_labels),
        vec![
            Reach::Reached {
                server_label: "desk".to_string(),
                remote_session_listing: build_empty_session_listing(),
            },
            Reach::Unanswered {
                server_label: "work".to_string(),
            },
        ]
    );
}

#[test]
fn a_sweep_with_every_server_heard_adds_nothing_and_sorts_by_server() {
    let received_reaches = vec![
        Reach::Failed {
            server_label: "work".to_string(),
            failure_message: "this server did not admit the connection".to_string(),
        },
        Reach::Reached {
            server_label: "desk".to_string(),
            remote_session_listing: build_empty_session_listing(),
        },
    ];
    let requested_server_labels = vec!["desk".to_string(), "work".to_string()];

    assert_eq!(
        complete_reach_results(received_reaches, requested_server_labels),
        vec![
            Reach::Reached {
                server_label: "desk".to_string(),
                remote_session_listing: build_empty_session_listing(),
            },
            Reach::Failed {
                server_label: "work".to_string(),
                failure_message: "this server did not admit the connection".to_string(),
            },
        ]
    );
}

#[test]
fn a_sweep_that_heard_nothing_reports_every_asked_server() {
    let requested_server_labels = vec!["work".to_string(), "desk".to_string()];

    assert_eq!(
        complete_reach_results(Vec::new(), requested_server_labels),
        vec![
            Reach::Unanswered {
                server_label: "desk".to_string(),
            },
            Reach::Unanswered {
                server_label: "work".to_string(),
            },
        ]
    );
}

/// An in-memory byte source standing in for the server's half of a link. The
/// deadline and the idle timeout are taken and ignored.
struct ServerFrameByteStream(std::io::Cursor<Vec<u8>>);

impl Read for ServerFrameByteStream {
    fn read(&mut self, byte_buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(byte_buffer)
    }
}

impl koshi_ipc::transport::Deadlined for ServerFrameByteStream {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

/// A shared byte buffer that keeps every write for a reader.
type SharedWrittenByteBufferHandle = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

/// An in-memory byte sink standing in for this client's half of a link,
/// keeping every written byte. The deadline and the idle timeout are taken and
/// ignored.
struct SharedWrittenByteBuffer(SharedWrittenByteBufferHandle);

impl Write for SharedWrittenByteBuffer {
    fn write(&mut self, byte_buffer: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("no other holder panics")
            .extend(byte_buffer);
        Ok(byte_buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl koshi_ipc::transport::Deadlined for SharedWrittenByteBuffer {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

/// Build a link reading `server_frame_bytes` as the bytes the server sent,
/// together with the buffer this side's own writes go into.
fn build_remote_link(server_frame_bytes: Vec<u8>) -> (RemoteLink, SharedWrittenByteBufferHandle) {
    use koshi_ipc::transport::build_frame_halves;

    let written_bytes: SharedWrittenByteBufferHandle =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (frame_reader, frame_writer) = build_frame_halves(
        Box::new(ServerFrameByteStream(std::io::Cursor::new(
            server_frame_bytes,
        ))),
        Box::new(SharedWrittenByteBuffer(written_bytes.clone())),
    );
    (
        RemoteLink {
            frame_reader,
            frame_writer,
            server_address: "desk.local:7654".to_string(),
            local_address: TEST_LOCAL_ADDRESS,
            access_term: None,
        },
        written_bytes,
    )
}

/// The address a test link leaves from.
const TEST_LOCAL_ADDRESS: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 40000);

/// Serialize `server_frame` as the bytes a server sends.
fn serialize_server_frame(server_frame: &impl serde::Serialize) -> Vec<u8> {
    let (remote_link, written_bytes) = build_remote_link(Vec::new());
    let mut frame_writer = remote_link.frame_writer;
    frame_writer
        .send(server_frame)
        .expect("a buffer takes every byte");
    let server_frame_bytes = written_bytes
        .lock()
        .expect("the frame writer is finished")
        .clone();
    server_frame_bytes
}

/// Deserialize the one client frame held in `client_frame_bytes`.
fn deserialize_client_frame(client_frame_bytes: Vec<u8>) -> RemoteClientFrame {
    let (mut remote_link, _) = build_remote_link(client_frame_bytes);
    remote_link
        .frame_reader
        .recv()
        .expect("the frame deserializes")
}

/// The listing of a secret of the whole machine on a server that runs no
/// session.
fn build_empty_session_listing() -> RemoteSessionListing {
    RemoteSessionListing {
        session_rows: Vec::new(),
        has_whole_machine_grant: true,
        unanswered_session_count: 0,
    }
}

/// A link whose server side already answered `server_frame`, and whose own writes
/// go into a kept buffer nobody reads.
fn build_link_with_server_response(server_frame: &RemoteServerFrame) -> RemoteLink {
    build_remote_link(serialize_server_frame(server_frame)).0
}

#[test]
fn listed_rows_arrive_exactly_as_the_server_sent_them() {
    // The listing carries the name bytes the server sent, unfiltered.
    let session_id = SessionId::new();
    let mut remote_link =
        build_link_with_server_response(&RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: vec![RemoteSessionRow {
                session_id,
                session_name: "dev\x1b[2K".to_string(),
                started_by: None,
            }],
            has_whole_machine_grant: true,
            unanswered_session_count: 0,
        }));

    assert_eq!(
        list_remote_sessions(&mut remote_link).expect("the sessions frame is the answer"),
        RemoteSessionListing {
            session_rows: vec![RemoteSessionRow {
                session_id,
                session_name: "dev\x1b[2K".to_string(),
                started_by: None,
            }],
            ..build_empty_session_listing()
        }
    );
}

#[test]
fn a_listing_keeps_the_order_the_server_holds_its_sessions_in() {
    let session_rows: Vec<RemoteSessionRow> = ["S-quiet-lake", "S-loud-river", "S-still-bay"]
        .into_iter()
        .map(|session_name| RemoteSessionRow {
            session_id: SessionId::new(),
            session_name: session_name.to_string(),
            started_by: None,
        })
        .collect();
    let mut remote_link =
        build_link_with_server_response(&RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: session_rows.clone(),
            has_whole_machine_grant: true,
            unanswered_session_count: 0,
        }));

    assert_eq!(
        list_remote_sessions(&mut remote_link).expect("the sessions frame is the answer"),
        RemoteSessionListing {
            session_rows,
            ..build_empty_session_listing()
        }
    );
}

#[test]
fn a_server_holding_no_session_lists_nothing() {
    let mut remote_link =
        build_link_with_server_response(&RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: Vec::new(),
            has_whole_machine_grant: true,
            unanswered_session_count: 0,
        }));

    assert_eq!(
        list_remote_sessions(&mut remote_link).expect("an empty listing is an answer"),
        build_empty_session_listing()
    );
}

#[test]
fn a_refused_listing_carries_the_sentence_the_server_sent() {
    let mut remote_link = build_link_with_server_response(&RemoteServerFrame::Refused {
        message: "the session is gone".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    });

    let refusal = list_remote_sessions(&mut remote_link).expect_err("the listing is refused");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a refusal the server sent is a runtime failure, not a transport one");
    };
    assert_eq!(detail, "the session is gone");
}

#[test]
fn a_welcome_where_a_listing_belongs_is_refused() {
    let mut remote_link = build_link_with_server_response(&RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    });

    let refusal = list_remote_sessions(&mut remote_link).expect_err("a welcome is not a listing");

    let DialError::Refused(CliError::IpcUnavailable { detail }) = refusal else {
        panic!("a frame this request cannot use is a refused transport failure");
    };
    assert_eq!(
        detail,
        "the server answered with an unexpected Welcome reply"
    );
}

#[test]
fn a_server_that_hangs_up_before_it_answers_reports_the_peer_disconnected() {
    let (mut remote_link, _) = build_remote_link(Vec::new());

    let refusal = list_remote_sessions(&mut remote_link).expect_err("nothing answers");

    let DialError::Unreachable(CliError::IpcUnavailable { detail }) = refusal else {
        panic!("a link that ended is a transport failure a new dial can get past");
    };
    assert_eq!(detail, "ipc peer disconnected");
}

#[test]
fn attaching_writes_one_attach_frame_naming_the_session_and_its_link_timeout() {
    // Whole milliseconds go up; a timeout past `u32::MAX` milliseconds goes up
    // as `u32::MAX`.
    for (link_timeout, expected_link_timeout_ms) in [
        (Duration::from_secs(30), 30_000),
        (Duration::from_micros(20_000_999), 20_000),
        (Duration::from_millis(u64::from(u32::MAX)), u32::MAX),
        (Duration::from_millis(u64::from(u32::MAX) + 1), u32::MAX),
    ] {
        let session_id = SessionId::new();
        let (remote_link, written_bytes) = build_remote_link(Vec::new());

        let (_frame_reader, frame_writer) = attach_remote_session(
            remote_link,
            SessionSelector::SessionId(session_id),
            link_timeout,
        )
        .expect("the attach is written");
        drop(frame_writer);

        let sent_frame_bytes = written_bytes
            .lock()
            .expect("the frame writer is finished")
            .clone();
        assert_eq!(
            deserialize_client_frame(sent_frame_bytes),
            RemoteClientFrame::Attach {
                session_selector: SessionSelector::SessionId(session_id),
                link_timeout_ms: Some(expected_link_timeout_ms),
            }
        );
    }
}

// A saved server holding no certificate fingerprint is never dialled by the
// sweep.
#[test]
fn a_record_with_no_certificate_fingerprint_is_unchecked_and_is_not_dialled() {
    let mut saved_server = build_saved_server();
    saved_server.certificate_fingerprint = None;
    // An address nothing listens on: a dial would have to fail, and this
    // returns before one is made.
    saved_server.server_addresses = build_single_address("127.0.0.1:1");

    assert_eq!(
        probe_saved_server(&saved_server, Instant::now()),
        (
            Reach::Unchecked {
                server_label: "work".to_string(),
            },
            Vec::new()
        )
    );
}

/// The time a sweep test gives a dial that fails before it: 10 seconds.
const PROBE_DEADLINE_DURATION: Duration = Duration::from_secs(10);

#[test]
fn a_saved_server_that_refuses_the_connection_fails_with_the_dials_own_message() {
    let mut saved_server = build_saved_server();
    let closed_address = find_unassigned_loopback_address().to_string();
    saved_server.server_addresses = build_single_address(&closed_address);

    assert_eq!(
        probe_saved_server(&saved_server, Instant::now() + PROBE_DEADLINE_DURATION),
        (
            Reach::Failed {
                server_label: "work".to_string(),
                failure_message: format!(
                    "IPC unavailable: {closed_address} refused the connection: nothing is \
                 listening on that port. if remote access is not enabled on that machine, run \
                 `koshi invite` there to open the port"
                ),
            },
            Vec::new()
        )
    );
}

#[test]
fn a_saved_server_whose_address_cannot_be_looked_up_fails_with_the_dials_own_message() {
    let mut saved_server = build_saved_server();
    saved_server.server_addresses = build_single_address("127.0.0.1:seven");

    assert_eq!(
        probe_saved_server(&saved_server, Instant::now() + PROBE_DEADLINE_DURATION),
        (
            Reach::Failed {
                server_label: "work".to_string(),
                failure_message: "IPC unavailable: ipc transport error: 127.0.0.1:seven could not \
                              be looked up: invalid port value"
                    .to_string(),
            },
            Vec::new()
        )
    );
}

#[test]
fn a_saved_server_that_closes_during_the_handshake_fails_with_the_dials_own_message() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let mut saved_server = build_saved_server();
    let listening_address = listener
        .local_addr()
        .expect("read the bound address")
        .to_string();
    saved_server.server_addresses = build_single_address(&listening_address);
    let closing_thread = std::thread::spawn(move || {
        // Accepted, and closed before a byte is answered.
        let _ = listener.accept();
    });

    assert_eq!(
        probe_saved_server(&saved_server, Instant::now() + PROBE_DEADLINE_DURATION),
        (
            Reach::Failed {
                server_label: "work".to_string(),
                failure_message: format!(
                    "IPC unavailable: {}",
                    IpcError::TlsHandshakeClosed {
                        server_address: listening_address,
                    }
                ),
            },
            Vec::new()
        )
    );
    let _ = closing_thread.join();
}

#[test]
fn a_saved_server_that_answers_nothing_by_the_deadline_is_unanswered() {
    // Bound and never accepted: the operating system's backlog completes the
    // TCP connection, so the dial waits in the handshake until the deadline.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let mut saved_server = build_saved_server();
    let listening_address = listener
        .local_addr()
        .expect("read the bound address")
        .to_string();
    saved_server.server_addresses = build_single_address(&listening_address);

    assert_eq!(
        probe_saved_server(&saved_server, Instant::now() + Duration::from_millis(200)),
        (
            Reach::Unanswered {
                server_label: "work".to_string(),
            },
            Vec::new()
        )
    );
}

// Every entry the sweep produces sorts by server name, whatever it says.
#[test]
fn an_unchecked_server_takes_its_place_among_the_answers() {
    let received_reaches = vec![
        Reach::Unchecked {
            server_label: "work".to_string(),
        },
        Reach::Reached {
            server_label: "desk".to_string(),
            remote_session_listing: build_empty_session_listing(),
        },
    ];

    assert_eq!(
        complete_reach_results(
            received_reaches,
            vec!["desk".to_string(), "work".to_string()]
        ),
        vec![
            Reach::Reached {
                server_label: "desk".to_string(),
                remote_session_listing: build_empty_session_listing(),
            },
            Reach::Unchecked {
                server_label: "work".to_string(),
            },
        ]
    );
}

// Backspace at the start of an entry removes nothing, and both backspace
// bytes reach the same place.
#[test]
fn read_hidden_terminal_line_takes_a_backspace_before_anything_was_typed() {
    let mut leading_backspace_bytes = std::io::Cursor::new(b"\x7f\x08secret\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut leading_backspace_bytes).unwrap(),
        "secret"
    );

    let mut trailing_backspace_bytes = std::io::Cursor::new(b"secretxy\x08\x7f\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut trailing_backspace_bytes).unwrap(),
        "secret"
    );
}

// Bytes that are not UTF-8 come back as the replacement character, and the
// entry goes on.
#[test]
fn read_hidden_terminal_line_replaces_bytes_that_are_not_utf_8() {
    let mut non_utf8_secret_bytes = std::io::Cursor::new(b"se\xffcret\n".to_vec());
    assert_eq!(
        read_hidden_terminal_line(&mut non_utf8_secret_bytes).unwrap(),
        "se\u{fffd}cret"
    );
}

/// How long a lock test waits before it reads the lock as held: 50 ms.
const TEST_LOCK_WAIT_DURATION: Duration = Duration::from_millis(50);

/// The detail a lock test expects when the lock is held at the deadline.
const TEST_HELD_LOCK_DETAIL: &str = "another test holds the lock";

#[test]
fn a_lock_taken_where_nothing_exists_makes_the_file_and_the_directory() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let lock_file_path = test_directory.path().join("remote").join("servers.lock");

    let held_lock_file = acquire_store_lock(
        &lock_file_path,
        TEST_LOCK_WAIT_DURATION,
        TEST_HELD_LOCK_DETAIL,
    )
    .expect("nothing else holds it");

    assert!(
        lock_file_path.is_file(),
        "the lock file is made where it was missing"
    );
    drop(held_lock_file);
}

/// The lock directory carries mode `0700` and the lock file mode `0600`.
#[cfg(unix)]
#[test]
fn a_lock_and_the_directory_holding_it_are_readable_by_their_owner_alone() {
    use std::os::unix::fs::PermissionsExt;

    let test_directory = tempfile::tempdir().expect("a temp directory");
    let lock_directory_path = test_directory.path().join("remote");
    let lock_file_path = lock_directory_path.join("servers.lock");

    let held_lock_file = acquire_store_lock(
        &lock_file_path,
        TEST_LOCK_WAIT_DURATION,
        TEST_HELD_LOCK_DETAIL,
    )
    .expect("nothing else holds it");

    let get_file_mode = |file_path: &std::path::Path| {
        file_path
            .metadata()
            .expect("it was just made")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(
        get_file_mode(&lock_directory_path),
        0o700,
        "nobody else may list the directory"
    );
    assert_eq!(
        get_file_mode(&lock_file_path),
        0o600,
        "nobody else may open the lock"
    );
    drop(held_lock_file);
}

/// A second caller finds the lock held and gets an error after the wait.
#[test]
fn a_lock_another_holder_keeps_is_refused_after_the_wait() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let lock_file_path = test_directory.path().join("servers.lock");
    let held_lock_file = acquire_store_lock(
        &lock_file_path,
        TEST_LOCK_WAIT_DURATION,
        TEST_HELD_LOCK_DETAIL,
    )
    .expect("nothing else holds it");

    assert_eq!(
        acquire_store_lock(
            &lock_file_path,
            TEST_LOCK_WAIT_DURATION,
            TEST_HELD_LOCK_DETAIL
        )
        .expect_err("the first holder has it"),
        TEST_HELD_LOCK_DETAIL
    );
    drop(held_lock_file);
}

/// A wait of nothing tries the lock once and reports it held.
#[test]
fn a_lock_another_holder_keeps_is_refused_with_no_wait_at_all() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let lock_file_path = test_directory.path().join("servers.lock");
    let held_lock_file = acquire_store_lock(&lock_file_path, Duration::ZERO, TEST_HELD_LOCK_DETAIL)
        .expect("nothing else holds it");

    assert_eq!(
        acquire_store_lock(&lock_file_path, Duration::ZERO, TEST_HELD_LOCK_DETAIL)
            .expect_err("the first holder has it"),
        TEST_HELD_LOCK_DETAIL
    );
    drop(held_lock_file);
}

/// A file where the directory belongs stops the lock, and the failure names
/// the directory that could not be made.
#[test]
fn a_lock_whose_directory_cannot_be_made_names_that_directory() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let blocking_file_path = test_directory.path().join("remote");
    std::fs::write(&blocking_file_path, b"a file where the directory belongs")
        .expect("the file is written");
    let create_directory_error =
        std::fs::create_dir_all(&blocking_file_path).expect_err("a file is in the way");

    let refusal_detail = acquire_store_lock(
        &blocking_file_path.join("servers.lock"),
        TEST_LOCK_WAIT_DURATION,
        TEST_HELD_LOCK_DETAIL,
    )
    .expect_err("a file is in the way");

    assert_eq!(
        refusal_detail,
        format!(
            "{} could not be made: {create_directory_error}",
            blocking_file_path.display()
        )
    );
}

/// A lock its holder released is taken by the next caller.
#[test]
fn a_lock_its_holder_released_is_taken_by_the_next_caller() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let lock_file_path = test_directory.path().join("servers.lock");

    let first_held_lock_file = acquire_store_lock(
        &lock_file_path,
        TEST_LOCK_WAIT_DURATION,
        TEST_HELD_LOCK_DETAIL,
    )
    .expect("nothing else holds it");
    drop(first_held_lock_file);

    let second_held_lock_file = acquire_store_lock(
        &lock_file_path,
        TEST_LOCK_WAIT_DURATION,
        TEST_HELD_LOCK_DETAIL,
    )
    .expect("the first holder let it go");
    drop(second_held_lock_file);
}

/// A refusal the server sends in answer to a listing passes through
/// `sanitize_reported_text` before it is returned: control bytes are dropped.
#[test]
fn a_refused_listing_loses_what_a_terminal_would_act_on() {
    let mut remote_link = build_link_with_server_response(&RemoteServerFrame::Refused {
        message: "\u{1b}[2Jthe session\u{7f} is gone".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    });

    let refusal = list_remote_sessions(&mut remote_link).expect_err("the listing is refused");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a refusal the server sent is a runtime failure, not a transport one");
    };
    assert_eq!(detail, "[2Jthe session is gone");
}

#[test]
fn a_refused_dial_loses_what_a_terminal_would_act_on() {
    let server_frame = RemoteServerFrame::Refused {
        message: "\u{1b}[2Jthe session\u{7f} is gone".to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("a refusal is not a welcome");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(detail, "[2Jthe session is gone (server desk.local:7654)");
}

#[test]
fn a_refusal_longer_than_the_cap_is_cut_to_it() {
    let server_frame = RemoteServerFrame::Refused {
        message: "n".repeat(MAX_REPORTED_TEXT_BYTE_COUNT + 100),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };

    let refusal = parse_remote_welcome("desk.local:7654", &server_frame)
        .expect_err("a refusal is not a welcome");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a server that answered gives every dial after it the same answer");
    };
    assert_eq!(
        detail,
        format!(
            "{} (server desk.local:7654)",
            "n".repeat(MAX_REPORTED_TEXT_BYTE_COUNT)
        )
    );
}

#[test]
fn a_bare_ipv6_literal_is_not_an_address() {
    // The host before the last colon of `2001:db8::1` still holds a colon: only
    // the bracketed form is an IPv6 address shape.
    assert!(!is_server_address("::1"));
    assert!(!is_server_address("2001:db8::1"));
    assert!(!is_server_address("desk.local:+7654"), "a port is digits");
}

#[test]
fn a_selector_reads_in_a_message_as_its_id_or_its_display_name() {
    let session_id = SessionId::new();

    assert_eq!(
        format_session_selector_name(&SessionSelector::SessionId(session_id)),
        session_id.to_string()
    );
    assert_eq!(
        format_session_selector_name(&SessionSelector::SessionName(String::from("quiet-lake"))),
        "quiet-lake"
    );
}

/// The bytes of a `Bridged` frame carrying `transfer_ticket`, then
/// `session_frame_bytes`.
fn build_bridged_frame_bytes(
    transfer_ticket: Option<ConnectionToken>,
    session_frame_bytes: Vec<u8>,
) -> Vec<u8> {
    let mut frame_bytes = serialize_server_frame(&RemoteServerFrame::Bridged { transfer_ticket });
    frame_bytes.extend(session_frame_bytes);
    frame_bytes
}

/// The reading half of a link whose server side sent `server_frame_bytes`.
fn build_frame_reader(server_frame_bytes: Vec<u8>) -> FrameReader {
    build_remote_link(server_frame_bytes).0.frame_reader
}

#[test]
fn a_forwarded_answer_carrying_the_restarting_sentence_reads_as_restarting() {
    let mut frame_reader =
        build_frame_reader(serialize_server_frame(&RemoteServerFrame::Refused {
            message: ROUTER_RESTARTING_MESSAGE.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Restarting(CliError::IpcUnavailable { detail })) = forwarded_answer_result
    else {
        panic!("expected a restarting answer, got {forwarded_answer_result:?}");
    };
    assert_eq!(detail, ROUTER_RESTARTING_MESSAGE);
}

#[test]
fn a_forwarded_refusal_carrying_the_not_answering_sentence_names_that_session() {
    let mut frame_reader =
        build_frame_reader(serialize_server_frame(&RemoteServerFrame::Refused {
            message: remote_wire::SESSION_NOT_ANSWERING_MESSAGE.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Refused(CliError::Runtime { detail })) = forwarded_answer_result else {
        panic!("expected a refusal, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        detail,
        "session quiet-lake did not answer on desk.local:7654"
    );
}

/// What an Attach for the session name `quiet-lake` on `desk` ends with when the
/// server answers `remote_session_listing` in a `SessionNotReached`.
fn read_missing_session_error(remote_session_listing: RemoteSessionListing) -> DialError {
    let mut frame_reader = build_frame_reader(serialize_server_frame(
        &RemoteServerFrame::SessionNotReached(remote_session_listing),
    ));
    read_forwarded_hello_answer(
        &mut frame_reader,
        "desk",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    )
    .expect_err("the server runs no such session")
}

/// One listing row per name in `session_names`.
fn build_named_session_rows(session_names: &[&str]) -> Vec<RemoteSessionRow> {
    session_names
        .iter()
        .map(|session_name| RemoteSessionRow {
            session_id: SessionId::new(),
            session_name: (*session_name).to_string(),
            started_by: None,
        })
        .collect()
}

#[test]
fn an_attach_to_a_session_that_does_not_run_names_the_server_and_its_sessions() {
    let listed_error_by_listing = [
        (
            RemoteSessionListing {
                session_rows: build_named_session_rows(&[
                    "amber-fox",
                    "blue\x1b[2K-owl",
                    "red",
                    "red",
                ]),
                ..build_empty_session_listing()
            },
            "desk runs no session quiet-lake. Running sessions: amber-fox, blue[2K-owl, red. `koshi --remote desk` starts a new one.",
        ),
        (
            build_empty_session_listing(),
            "desk runs no session quiet-lake, and no other session. `koshi --remote desk` starts one.",
        ),
        (
            RemoteSessionListing {
                has_whole_machine_grant: false,
                ..build_empty_session_listing()
            },
            "desk runs no session quiet-lake. This machine can open one session there, and it ended. For new access, run `koshi invite` on desk, then `koshi join --invite` here.",
        ),
    ];

    for (remote_session_listing, expected_detail) in listed_error_by_listing {
        let dial_error = read_missing_session_error(remote_session_listing);
        let DialError::Refused(CliError::RemoteSessionNotRunning { detail }) = dial_error else {
            panic!("expected a session that does not run, got {dial_error:?}");
        };
        assert_eq!(detail, expected_detail);
    }
}

#[test]
fn an_attach_while_a_session_gives_no_answer_can_be_dialled_again() {
    for (unanswered_session_count, expected_detail) in [
        (
            1,
            "Cannot tell whether desk runs session quiet-lake: 1 session there did not answer. Try again in a moment.",
        ),
        (
            2,
            "Cannot tell whether desk runs session quiet-lake: 2 sessions there did not answer. Try again in a moment.",
        ),
    ] {
        let dial_error = read_missing_session_error(RemoteSessionListing {
            session_rows: build_named_session_rows(&["amber-fox"]),
            unanswered_session_count,
            ..build_empty_session_listing()
        });
        let DialError::Unreachable(CliError::Runtime { detail }) = dial_error else {
            panic!("expected a dial that can succeed again, got {dial_error:?}");
        };
        assert_eq!(detail, expected_detail);
    }
}

#[test]
fn a_server_with_no_session_names_the_next_command() {
    for (remote_session_listing, expected_message) in [
        (
            build_empty_session_listing(),
            "desk runs no session. `koshi --remote desk` starts one.",
        ),
        (
            RemoteSessionListing {
                has_whole_machine_grant: false,
                ..build_empty_session_listing()
            },
            "desk runs no session. This machine can open one session there, and it ended. For new access, run `koshi invite` on desk, then `koshi join --invite` here.",
        ),
        (
            RemoteSessionListing {
                unanswered_session_count: 1,
                ..build_empty_session_listing()
            },
            "Cannot tell whether desk runs a session: 1 session there did not answer. Try again in a moment.",
        ),
    ] {
        assert_eq!(
            build_no_session_error("desk", None, &remote_session_listing).to_string(),
            expected_message
        );
    }
}

#[test]
fn a_listing_note_counts_the_sessions_that_gave_no_answer() {
    assert_eq!(format_unanswered_session_note("desk", 0), None);
    assert_eq!(
        format_unanswered_session_note("desk", 1).as_deref(),
        Some("desk: 1 session did not answer, so it is not listed")
    );
    assert_eq!(
        format_unanswered_session_note("desk", 3).as_deref(),
        Some("desk: 3 sessions did not answer, so they are not listed")
    );
}

#[test]
fn any_other_forwarded_refusal_carries_the_sentence_of_the_server() {
    let mut frame_reader =
        build_frame_reader(serialize_server_frame(&RemoteServerFrame::Refused {
            message: remote_wire::REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Refused(CliError::Runtime { detail })) = forwarded_answer_result else {
        panic!("expected a refusal, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        detail,
        "desk.local:7654 did not open session quiet-lake: this server did not admit the connection"
    );
}

#[test]
fn a_forwarded_session_answer_parses_as_the_session_response() {
    let session_refusal = IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: "the session is ending".to_string(),
    };
    let mut frame_reader = build_frame_reader(build_bridged_frame_bytes(
        Some(ConnectionToken::from_secret("ticket")),
        serialize_server_frame(&IpcResponse {
            request_id: Some(1),
            answer_result: IpcResult::Error(session_refusal.clone()),
        }),
    ));

    let forwarded_hello_answer = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    )
    .expect("a session answer is handed back");

    assert_eq!(
        forwarded_hello_answer.hello_response,
        IncomingResponse {
            request_id: Some(1),
            answer_result: MaybeKnown::Known(IpcResult::Error(session_refusal)),
        }
    );
    assert_eq!(
        forwarded_hello_answer.transfer_ticket,
        Some(ConnectionToken::from_secret("ticket"))
    );
}

#[test]
fn a_first_forwarded_frame_that_is_neither_a_refusal_nor_bridged_is_refused() {
    let mut frame_reader =
        build_frame_reader(serialize_server_frame(&RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        }));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Refused(CliError::IpcUnavailable { detail })) = forwarded_answer_result
    else {
        panic!("expected a refusal, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        detail,
        "the server answered the attach with a frame this attach cannot read"
    );
}

#[test]
fn a_link_that_ends_after_bridged_is_unreachable() {
    let mut frame_reader = build_frame_reader(build_bridged_frame_bytes(None, Vec::new()));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Unreachable(unreachable_error)) = forwarded_answer_result else {
        panic!("expected an unreachable answer, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        unreachable_error.to_string(),
        build_ipc_unavailable_error(IpcError::Disconnected).to_string()
    );
}

#[test]
fn a_forwarded_answer_that_parses_as_neither_is_refused_naming_the_parse_error() {
    let welcome_frame = RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    };
    let response_parse_error = serde_json::from_str::<IncomingResponse>(
        &serde_json::to_string(&welcome_frame).expect("a frame serializes"),
    )
    .expect_err("a Welcome is no session answer");
    let mut frame_reader = build_frame_reader(build_bridged_frame_bytes(
        None,
        serialize_server_frame(&welcome_frame),
    ));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Refused(CliError::IpcUnavailable { detail })) = forwarded_answer_result
    else {
        panic!("expected a refusal, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        detail,
        format!("the server answered with a frame this attach cannot read: {response_parse_error}")
    );
}

#[test]
fn a_forwarded_answer_quoting_escape_bytes_is_refused_with_them_filtered_out() {
    let mut frame_reader = build_frame_reader(build_bridged_frame_bytes(
        None,
        serialize_server_frame(
            &RawValue::from_string(r#"{"request_id":1,"\u001b[2Jx":1}"#.to_string())
                .expect("the answer is JSON"),
        ),
    ));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Refused(CliError::IpcUnavailable { detail })) = forwarded_answer_result
    else {
        panic!("expected a refusal, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        detail,
        "the server answered with a frame this attach cannot read: unknown field `[2Jx`, \
         expected `request_id` or `answer_result` at line 1 column 28"
    );
}

#[test]
fn a_forwarded_answer_from_a_session_of_koshi_0_4_0_names_the_step_on_the_serving_machine() {
    let mut frame_reader = build_frame_reader(build_bridged_frame_bytes(
        None,
        serialize_server_frame(
            &RawValue::from_string(PREVIOUS_RELEASE_MALFORMED_REQUEST_ANSWER_TEXT.to_string())
                .expect("the answer is JSON"),
        ),
    ));

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Refused(CliError::Runtime { detail })) = forwarded_answer_result else {
        panic!("expected a refusal, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        detail,
        "Session quiet-lake answered in the format of koshi 0.4.0 or older, which this koshi cannot talk to. On the machine that serves it, the user who started it runs: koshi restart-servers"
    );
}

#[test]
fn a_link_that_ends_before_the_forwarded_answer_is_unreachable() {
    let mut frame_reader = build_frame_reader(Vec::new());

    let forwarded_answer_result = read_forwarded_hello_answer(
        &mut frame_reader,
        "desk.local:7654",
        &SessionSelector::SessionName(String::from("quiet-lake")),
    );

    let Err(DialError::Unreachable(unreachable_error)) = forwarded_answer_result else {
        panic!("expected an unreachable answer, got {forwarded_answer_result:?}");
    };
    assert_eq!(
        unreachable_error.to_string(),
        build_ipc_unavailable_error(IpcError::Disconnected).to_string()
    );
}

/// A dial that answers each of `dial_answers` in turn, and counts the dials
/// in `dial_count`. A dial past the last answer panics.
fn build_scripted_dial(
    dial_answers: Vec<Result<u32, DialError>>,
    dial_count: &std::cell::Cell<usize>,
) -> impl FnMut() -> Result<u32, DialError> + '_ {
    let mut dial_answers = dial_answers.into_iter();
    move || {
        dial_count.set(dial_count.get() + 1);
        dial_answers
            .next()
            .expect("no dial past the scripted answers")
    }
}

/// A [`CliError`] carrying `detail`, for a scripted dial answer.
fn build_dial_error_detail(detail: &str) -> CliError {
    CliError::IpcUnavailable {
        detail: detail.to_string(),
    }
}

#[test]
fn a_first_dial_that_is_not_restarting_is_the_answer_and_nothing_is_dialed_again() {
    let dial_count = std::cell::Cell::new(0);

    let dial_result = dial_through_router_restart(
        Duration::from_secs(30),
        build_scripted_dial(
            vec![Err(DialError::Unreachable(build_dial_error_detail(
                "connection refused",
            )))],
            &dial_count,
        ),
    );

    let Err(DialError::Unreachable(unreachable_error)) = dial_result else {
        panic!("expected the first answer, got {dial_result:?}");
    };
    assert_eq!(
        unreachable_error.to_string(),
        "IPC unavailable: connection refused"
    );
    assert_eq!(dial_count.get(), 1);
}

#[test]
fn a_restarting_answer_is_dialed_through_a_closed_port_until_a_dial_joins() {
    let dial_count = std::cell::Cell::new(0);

    let dial_result = dial_through_router_restart(
        Duration::from_secs(30),
        build_scripted_dial(
            vec![
                Err(DialError::Restarting(build_dial_error_detail(
                    ROUTER_RESTARTING_MESSAGE,
                ))),
                Err(DialError::Unreachable(build_dial_error_detail(
                    "connection refused",
                ))),
                Err(DialError::Restarting(build_dial_error_detail(
                    ROUTER_RESTARTING_MESSAGE,
                ))),
                Ok(7),
            ],
            &dial_count,
        ),
    );

    assert_eq!(dial_result.expect("the last dial joins"), 7);
    assert_eq!(dial_count.get(), 4);
}

#[test]
fn a_refusal_after_a_restarting_answer_ends_the_dialing() {
    let dial_count = std::cell::Cell::new(0);

    let dial_result = dial_through_router_restart(
        Duration::from_secs(30),
        build_scripted_dial(
            vec![
                Err(DialError::Restarting(build_dial_error_detail(
                    ROUTER_RESTARTING_MESSAGE,
                ))),
                Err(DialError::Refused(build_dial_error_detail(
                    "the certificate is not the expected one",
                ))),
            ],
            &dial_count,
        ),
    );

    let Err(DialError::Refused(refusal)) = dial_result else {
        panic!("expected the refusal, got {dial_result:?}");
    };
    assert_eq!(
        refusal.to_string(),
        "IPC unavailable: the certificate is not the expected one"
    );
    assert_eq!(dial_count.get(), 2);
}

#[test]
fn a_restart_window_that_has_passed_hands_back_the_last_dials_answer() {
    let dial_count = std::cell::Cell::new(0);

    let dial_result = dial_through_router_restart(
        Duration::ZERO,
        build_scripted_dial(
            vec![
                Err(DialError::Restarting(build_dial_error_detail(
                    ROUTER_RESTARTING_MESSAGE,
                ))),
                Err(DialError::Unreachable(build_dial_error_detail(
                    "connection refused",
                ))),
            ],
            &dial_count,
        ),
    );

    let Err(DialError::Unreachable(unreachable_error)) = dial_result else {
        panic!("expected the last dial's answer, got {dial_result:?}");
    };
    assert_eq!(
        unreachable_error.to_string(),
        "IPC unavailable: connection refused"
    );
    assert_eq!(dial_count.get(), 2);
}

#[test]
fn a_session_refusal_while_restarting_is_a_restarting_dial_and_every_other_refusal_is_refused() {
    let restarting_dial = DialError::from_session_refusal(CliError::SessionRestarting {
        detail: "The session is restarting. Ask again in a moment.".to_string(),
    });
    let refused_dial = DialError::from_session_refusal(CliError::IpcUnavailable {
        detail: "the token presented does not match this Koshi's".to_string(),
    });

    let DialError::Restarting(CliError::SessionRestarting { detail }) = restarting_dial else {
        panic!("expected a restarting dial, got {restarting_dial:?}");
    };
    assert_eq!(detail, "The session is restarting. Ask again in a moment.");
    let DialError::Refused(CliError::IpcUnavailable { detail }) = refused_dial else {
        panic!("expected a refused dial, got {refused_dial:?}");
    };
    assert_eq!(detail, "the token presented does not match this Koshi's");
}

/// The saved-server store bytes `v0.5.0` writes: three servers, the first
/// named with `secret_text`, the second with `secret_text` between a space and
/// a line break, and the third named `work`.
fn build_previous_release_store_text(secret_text: &str) -> String {
    let second_fingerprint = "ab".repeat(32);
    let third_fingerprint = "cd".repeat(32);
    format!(
        r#"{{"store_format":2,"saved_servers":[{{"server_name":"{secret_text}","server_address":"desk.local:7654","connection_token":"first-secret","added_at":{{"secs_since_epoch":10,"nanos_since_epoch":0}},"last_used_at":null}},{{"server_name":" {secret_text}\n","server_address":"laptop.local:7654","connection_token":"second-secret","certificate_fingerprint":"{second_fingerprint}","added_at":{{"secs_since_epoch":20,"nanos_since_epoch":0}},"last_used_at":{{"secs_since_epoch":30,"nanos_since_epoch":0}}}},{{"server_name":"work","server_address":"work.local:7654","connection_token":"third-secret","certificate_fingerprint":"{third_fingerprint}","added_at":{{"secs_since_epoch":40,"nanos_since_epoch":0}},"last_used_at":null}}]}}"#
    )
}

#[test]
fn a_saved_name_with_the_shape_of_a_secret_or_a_refused_character_is_dropped_on_load_and_written_back(
) {
    let secret_text = ConnectionToken::generate().expose_secret().to_string();
    // `\u001b` is the JSON escape of the escape character `ESC`.
    for dropped_name_json_text in [secret_text.as_str(), "desk\\u001b[2J"] {
        let test_directory = tempfile::tempdir().expect("a temp directory");
        let saved_server_store_path = test_directory.path().join("servers.json");
        std::fs::write(
            &saved_server_store_path,
            build_previous_release_store_text(dropped_name_json_text),
        )
        .expect("the previous release's store is written");

        let loaded_server_store =
            load_locked_saved_server_store(&saved_server_store_path).expect("the store loads");

        let expected_server_store = ServerStore {
            saved_servers: vec![
                SavedServer {
                    server_name: None,
                    server_addresses: build_single_address("desk.local:7654"),
                    last_reached_address: None,
                    connection_token: ConnectionToken::from_secret("first-secret"),
                    certificate_fingerprint: None,
                    added_at: SystemTime::UNIX_EPOCH + Duration::from_secs(10),
                    last_used_at: None,
                    access_end: None,
                    pending_join: None,
                },
                SavedServer {
                    server_name: None,
                    server_addresses: build_single_address("laptop.local:7654"),
                    last_reached_address: None,
                    connection_token: ConnectionToken::from_secret("second-secret"),
                    certificate_fingerprint: Some("ab".repeat(32)),
                    added_at: SystemTime::UNIX_EPOCH + Duration::from_secs(20),
                    last_used_at: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(30)),
                    access_end: None,
                    pending_join: None,
                },
                SavedServer {
                    server_name: Some("work".to_string()),
                    server_addresses: build_single_address("work.local:7654"),
                    last_reached_address: None,
                    connection_token: ConnectionToken::from_secret("third-secret"),
                    certificate_fingerprint: Some("cd".repeat(32)),
                    added_at: SystemTime::UNIX_EPOCH + Duration::from_secs(40),
                    last_used_at: None,
                    access_end: None,
                    pending_join: None,
                },
            ],
            ..ServerStore::new()
        };
        assert_eq!(loaded_server_store, expected_server_store);
        let expected_store_path = test_directory.path().join("expected-servers.json");
        expected_server_store
            .write_server_store_to_path(&expected_store_path)
            .expect("the expected store is written");
        let written_store_bytes =
            std::fs::read(&saved_server_store_path).expect("the store is read back");
        assert_eq!(
            written_store_bytes,
            std::fs::read(&expected_store_path).expect("the expected store is read back")
        );
        assert!(!String::from_utf8_lossy(&written_store_bytes).contains(dropped_name_json_text));
    }
}

#[test]
fn a_store_holding_no_secret_shaped_name_is_loaded_without_being_written() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_store_path = test_directory.path().join("servers.json");
    // Spaced unlike the bytes `write_server_store_to_path` writes.
    let spaced_store_text = r#"{ "store_format": 3, "saved_servers": [ { "server_name": "work", "server_addresses": [ "desk.local:7654" ], "connection_token": "first-secret", "added_at": { "secs_since_epoch": 10, "nanos_since_epoch": 0 }, "last_used_at": null } ] }"#;
    std::fs::write(&saved_server_store_path, spaced_store_text).expect("the store is written");

    let loaded_server_store =
        load_locked_saved_server_store(&saved_server_store_path).expect("the store loads");

    assert_eq!(
        loaded_server_store.saved_servers[0].server_name.as_deref(),
        Some("work")
    );
    assert_eq!(
        std::fs::read_to_string(&saved_server_store_path).expect("the store is read back"),
        spaced_store_text
    );
}

#[test]
fn a_format_1_store_naming_a_server_with_a_secret_loads_with_the_name_dropped() {
    let test_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_store_path = test_directory.path().join("servers.json");
    let secret_text = ConnectionToken::generate().expose_secret().to_string();
    std::fs::write(
        &saved_server_store_path,
        format!(
            r#"{{"format":1,"records":[{{"name":"{secret_text}","address":"desk.local:7654","secret":"old-secret","added_at":{{"secs_since_epoch":10,"nanos_since_epoch":0}},"last_used_at":null}}]}}"#
        ),
    )
    .expect("the format 1 store is written");

    let loaded_server_store =
        load_locked_saved_server_store(&saved_server_store_path).expect("the store loads");

    let expected_server_store = ServerStore {
        saved_servers: vec![SavedServer {
            server_name: None,
            server_addresses: build_single_address("desk.local:7654"),
            last_reached_address: None,
            connection_token: ConnectionToken::from_secret("old-secret"),
            certificate_fingerprint: None,
            added_at: SystemTime::UNIX_EPOCH + Duration::from_secs(10),
            last_used_at: None,
            access_end: None,
            pending_join: None,
        }],
        ..ServerStore::new()
    };
    assert_eq!(loaded_server_store, expected_server_store);
    assert_eq!(
        ServerStore::load_server_store_from_path(&saved_server_store_path)
            .expect("the store on disk reads"),
        expected_server_store
    );
}

/// The bytes of each frame in `server_frames`, one after another.
fn serialize_server_frames(server_frames: &[RemoteServerFrame]) -> Vec<u8> {
    server_frames
        .iter()
        .flat_map(serialize_server_frame)
        .collect()
}

/// The bytes of a session's Hello answer that accepts the connection.
fn serialize_accepted_hello_answer() -> Vec<u8> {
    serialize_server_frame(&IpcResponse {
        request_id: Some(1),
        answer_result: IpcResult::Hello {
            protocol_version: PROTOCOL_VERSION,
            build_version: "0.9.9".to_string(),
            process_image_id: ProcessImageId::generate(),
        },
    })
}

/// The selector every transfer connection test names: `quiet-lake`.
fn build_transfer_session_selector() -> SessionSelector {
    SessionSelector::SessionName(String::from("quiet-lake"))
}

/// The Welcome a server speaking this build's remote protocol sends.
fn build_current_welcome() -> RemoteServerFrame {
    RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    }
}

#[test]
fn a_transfer_connection_reports_each_wait_then_opens_on_the_welcome_and_the_session_answer() {
    let mut server_frame_bytes = serialize_server_frames(&[
        RemoteServerFrame::TransferWaiting {
            live_transfer_connection_count: 4,
        },
        build_current_welcome(),
    ]);
    server_frame_bytes.extend(serialize_accepted_hello_answer());
    let mut frame_reader = build_frame_reader(server_frame_bytes);
    let mut reported_wait_counts = Vec::new();

    read_transfer_connection_answers(
        &mut frame_reader,
        RemoteServerFrame::TransferWaiting {
            live_transfer_connection_count: 4,
        },
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |live_transfer_connection_count| reported_wait_counts.push(live_transfer_connection_count),
    )
    .expect("a Welcome and an accepting Hello answer open the connection");

    assert_eq!(reported_wait_counts, vec![4, 4]);
}

#[test]
fn a_transfer_ticket_no_live_attach_holds_is_refused_naming_the_ended_attach() {
    let mut frame_reader = build_frame_reader(Vec::new());

    let refusal = read_transfer_connection_answers(
        &mut frame_reader,
        RemoteServerFrame::Refused {
            message: remote_wire::REMOTE_REFUSED.to_string(),
            remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
            server_remote_protocol_versions: None,
        },
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("an unknown ticket is refused");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("expected a refusal, got {refusal:?}");
    };
    assert_eq!(
        detail,
        "desk did not admit the transfer connection: the attach that \
         holds its ticket has ended"
    );
}

#[test]
fn a_transfer_connection_refused_while_the_router_restarts_reads_as_restarting() {
    let mut frame_reader = build_frame_reader(Vec::new());

    let refusal = read_transfer_connection_answers(
        &mut frame_reader,
        RemoteServerFrame::Refused {
            message: ROUTER_RESTARTING_MESSAGE.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        },
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("a restarting router refuses");

    let DialError::Restarting(CliError::IpcUnavailable { detail }) = refusal else {
        panic!("expected a restarting answer, got {refusal:?}");
    };
    assert_eq!(detail, ROUTER_RESTARTING_MESSAGE);
}

#[test]
fn a_transfer_connection_whose_session_does_not_answer_after_the_welcome_names_that_session() {
    let mut frame_reader =
        build_frame_reader(serialize_server_frame(&RemoteServerFrame::Refused {
            message: SESSION_NOT_ANSWERING_MESSAGE.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }));

    let refusal = read_transfer_connection_answers(
        &mut frame_reader,
        build_current_welcome(),
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("a session that does not answer refuses");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("expected a refusal, got {refusal:?}");
    };
    assert_eq!(detail, "session quiet-lake did not answer on desk");
}

#[test]
fn a_transfer_connection_whose_session_refuses_the_hello_carries_that_refusal() {
    let mut frame_reader = build_frame_reader(serialize_server_frame(&IpcResponse {
        request_id: Some(1),
        answer_result: IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::BadToken,
            message: "this ticket is bound to another client".to_string(),
        }),
    }));

    let refusal = read_transfer_connection_answers(
        &mut frame_reader,
        build_current_welcome(),
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("a refused Hello refuses the connection");

    let DialError::Refused(CliError::ConnectionTokenRefused { detail }) = refusal else {
        panic!("expected a token refusal, got {refusal:?}");
    };
    assert_eq!(detail, "this ticket is bound to another client");
}

#[test]
fn a_transfer_connection_whose_welcome_names_a_version_this_build_does_not_speak_is_refused() {
    let mut frame_reader = build_frame_reader(Vec::new());

    let refusal = read_transfer_connection_answers(
        &mut frame_reader,
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION + 1,
            access_term: None,
        },
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("an unknown version is refused");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("expected a refusal, got {refusal:?}");
    };
    assert_eq!(
        detail,
        format!(
            "server desk.local:7654 settled on remote protocol version {}, which this koshi \
             does not speak: it speaks {MIN_REMOTE_PROTOCOL_VERSION} to {REMOTE_PROTOCOL_VERSION}",
            REMOTE_PROTOCOL_VERSION + 1
        )
    );
}

#[test]
fn a_transfer_connection_that_ends_after_the_welcome_is_unreachable() {
    let mut frame_reader = build_frame_reader(Vec::new());

    let refusal = read_transfer_connection_answers(
        &mut frame_reader,
        build_current_welcome(),
        "desk.local:7654",
        "desk",
        &build_transfer_session_selector(),
        |_| panic!("no wait is reported"),
    )
    .expect_err("a link that ends is unreachable");

    let DialError::Unreachable(CliError::IpcUnavailable { detail }) = refusal else {
        panic!("expected an unreachable link, got {refusal:?}");
    };
    assert_eq!(detail, "ipc peer disconnected");
}

/// The addresses `server_addresses` names, in that order.
fn build_server_addresses(server_addresses: &[&str]) -> ServerAddresses {
    ServerAddresses::try_from(
        server_addresses
            .iter()
            .map(|server_address| (*server_address).to_string())
            .collect::<Vec<String>>(),
    )
    .expect("the addresses follow the rules")
}

/// Write a store holding `saved_servers` under `private_data_directory`.
fn write_saved_servers(private_data_directory: &Path, saved_servers: Vec<SavedServer>) {
    ServerStore {
        saved_servers,
        ..ServerStore::new()
    }
    .write_server_store_to_path(&resolve_server_store_path(private_data_directory))
    .expect("the store is written");
}

/// Write the store of [`build_previous_release_store_text`] for `home` under
/// `private_data_directory`.
fn write_previous_release_store(private_data_directory: &Path) {
    let saved_server_store_path = resolve_server_store_path(private_data_directory);
    std::fs::create_dir_all(
        saved_server_store_path
            .parent()
            .expect("the remote directory"),
    )
    .expect("the directory is made");
    std::fs::write(
        &saved_server_store_path,
        build_previous_release_store_text("home"),
    )
    .expect("the previous release's store is written");
}

#[test]
fn a_handle_follows_a_server_whose_every_address_changes_one_edit_at_a_time() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        build_single_address("192.0.2.20:7654"),
        None,
    );
    let cloned_handle = saved_server_handle.clone();

    for server_addresses in [
        build_server_addresses(&["192.0.2.20:7654"]),
        build_server_addresses(&["192.0.2.20:7654", "100.101.102.103:7654"]),
        build_server_addresses(&["100.101.102.103:7654"]),
    ] {
        let saved_server = SavedServer {
            server_addresses: server_addresses.clone(),
            ..build_saved_server()
        };
        write_saved_servers(
            data_directory.path(),
            vec![build_second_saved_server(), saved_server.clone()],
        );
        assert_eq!(saved_server_handle.refresh_saved_server(), Ok(saved_server));
        assert_eq!(cloned_handle.list_known_addresses(), server_addresses);
    }
    assert_eq!(cloned_handle.refresh_server_reference(), "work");
}

#[test]
fn a_handle_lists_the_addresses_the_store_holds_now_in_dial_order() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        build_single_address("192.0.2.20:7654"),
        None,
    );
    write_saved_servers(
        data_directory.path(),
        vec![SavedServer {
            server_addresses: build_server_addresses(&["192.0.2.20:7654", "100.101.102.103:7654"]),
            last_reached_address: Some("100.101.102.103:7654".to_string()),
            ..build_saved_server()
        }],
    );

    assert_eq!(
        saved_server_handle.refresh_dial_addresses(),
        ["100.101.102.103:7654", "192.0.2.20:7654"]
    );
}

#[test]
fn a_handle_of_a_forgotten_server_says_so_and_keeps_the_addresses_it_knew() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let known_addresses = build_server_addresses(&["192.0.2.20:7654", "desk.local:7654"]);
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        known_addresses.clone(),
        None,
    );

    let lookup_error = saved_server_handle
        .refresh_saved_server()
        .expect_err("the store holds no server");

    assert_eq!(
        lookup_error.to_string(),
        "the server at 192.0.2.20:7654, desk.local:7654 is not saved any more: it was forgotten, \
         saved under another address, or replaced by another machine"
    );
    assert_eq!(saved_server_handle.list_known_addresses(), known_addresses);
    assert_eq!(
        saved_server_handle.refresh_dial_addresses(),
        ["192.0.2.20:7654", "desk.local:7654"]
    );
    assert_eq!(
        saved_server_handle.refresh_server_reference(),
        "192.0.2.20:7654"
    );
}

#[test]
fn a_handle_whose_addresses_belong_to_two_servers_names_neither() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let known_addresses = build_server_addresses(&["desk.local:7654", "desk.local:7655"]);
    write_saved_servers(
        data_directory.path(),
        vec![build_saved_server(), build_second_saved_server()],
    );

    assert_eq!(
        SavedServerHandle::from_store_directory(
            data_directory.path().to_path_buf(),
            known_addresses.clone(),
            None,
        )
        .refresh_saved_server(),
        Err(SavedServerAtAddressError::SavedMoreThanOnce {
            server_addresses: known_addresses
        })
    );
}

#[test]
fn a_lookup_holds_the_known_addresses_from_before_it_reads_the_store() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    write_previous_release_store(data_directory.path());
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        build_single_address("desk.local:7654"),
        None,
    );
    let cloned_handle = saved_server_handle.clone();
    // A store of the previous release is read under the store lock, so the
    // lookup stays inside its read while this test holds that lock.
    let held_store_lock =
        acquire_saved_server_store_lock(data_directory.path(), STORE_LOCK_TIMEOUT_DURATION)
            .expect("the lock");

    let reading_lookup = std::thread::spawn(move || cloned_handle.refresh_saved_server());
    while saved_server_handle.known_server.try_lock().is_ok() {
        assert!(
            !reading_lookup.is_finished(),
            "the lookup read the store without holding the known addresses"
        );
        std::thread::yield_now();
    }
    drop(held_store_lock);

    assert_eq!(
        reading_lookup
            .join()
            .expect("the lookup ends")
            .expect("the server is saved")
            .server_addresses,
        build_single_address("desk.local:7654")
    );
}

/// A handle of the server at `192.0.2.20:7654` and `100.101.102.103:7654`, and
/// the store under `private_data_directory` that holds it.
fn write_two_address_server(private_data_directory: &Path) -> SavedServerHandle {
    let server_addresses = build_server_addresses(&["192.0.2.20:7654", "100.101.102.103:7654"]);
    write_saved_servers(
        private_data_directory,
        vec![SavedServer {
            server_addresses: server_addresses.clone(),
            ..build_saved_server()
        }],
    );
    SavedServerHandle::from_store_directory(
        private_data_directory.to_path_buf(),
        server_addresses,
        None,
    )
}

#[test]
fn a_saved_reached_address_is_where_the_next_dial_starts() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_handle = write_two_address_server(data_directory.path());

    saved_server_handle.save_reached_address(
        &saved_server_handle.refresh_dial_addresses(),
        "100.101.102.103:7654",
    );

    assert_eq!(
        saved_server_handle.refresh_dial_addresses(),
        ["100.101.102.103:7654", "192.0.2.20:7654"]
    );
}

#[test]
fn a_reached_address_that_the_dial_started_with_is_not_written() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_handle = write_two_address_server(data_directory.path());

    saved_server_handle.save_reached_address(
        &saved_server_handle.refresh_dial_addresses(),
        "192.0.2.20:7654",
    );

    assert_eq!(
        saved_server_handle
            .refresh_saved_server()
            .expect("the server is saved")
            .last_reached_address,
        None
    );
}

#[test]
fn a_reached_address_is_not_saved_and_waits_for_nothing_while_another_koshi_holds_the_lock() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_handle = write_two_address_server(data_directory.path());
    let dial_addresses = saved_server_handle.refresh_dial_addresses();
    let _held_lock =
        acquire_saved_server_store_lock(data_directory.path(), STORE_LOCK_TIMEOUT_DURATION)
            .expect("the lock");

    let save_started_at = Instant::now();
    saved_server_handle.save_reached_address(&dial_addresses, "100.101.102.103:7654");

    assert!(save_started_at.elapsed() < STORE_LOCK_TIMEOUT_DURATION);
    assert_eq!(saved_server_handle.refresh_dial_addresses(), dial_addresses);
}

#[test]
fn a_reached_address_of_a_forgotten_server_writes_no_store() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        build_server_addresses(&["192.0.2.20:7654", "100.101.102.103:7654"]),
        None,
    );

    saved_server_handle.save_reached_address(
        &saved_server_handle.refresh_dial_addresses(),
        "100.101.102.103:7654",
    );

    assert!(!resolve_server_store_path(data_directory.path()).exists());
}

/// The message for the saved-server store at `saved_server_store_path` when it is
/// one format newer than this build reads.
fn format_newer_store_message(saved_server_store_path: &Path) -> String {
    format!(
        "the saved servers file at {} is from a newer koshi: it is in format {}, and this koshi reads format {SERVER_STORE_FORMAT}. Use the newer koshi.",
        saved_server_store_path.display(),
        SERVER_STORE_FORMAT + 1
    )
}

#[test]
fn a_store_from_a_newer_koshi_is_its_own_lookup_error_and_waits_for_no_lock() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_store_path = resolve_server_store_path(data_directory.path());
    write_saved_servers(data_directory.path(), vec![build_saved_server()]);
    // The fields are ones this build does not know.
    std::fs::write(
        &saved_server_store_path,
        format!(
            r#"{{"store_format":{},"servers":[{{"label":"work"}}]}}"#,
            SERVER_STORE_FORMAT + 1
        ),
    )
    .expect("a newer koshi writes the store");
    let _held_lock_file =
        acquire_saved_server_store_lock(data_directory.path(), STORE_LOCK_TIMEOUT_DURATION)
            .expect("another koshi holds the lock");
    let known_addresses = build_single_address("desk.local:7654");
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        known_addresses.clone(),
        None,
    );

    let lookup_error = saved_server_handle
        .refresh_saved_server()
        .expect_err("a newer store is refused");

    let newer_store_message = format_newer_store_message(&saved_server_store_path);
    assert_eq!(
        lookup_error,
        SavedServerAtAddressError::StoreFromNewerKoshi {
            store_error_detail: newer_store_message.clone()
        }
    );
    assert_eq!(saved_server_handle.list_known_addresses(), known_addresses);
    let CliError::OutdatedKoshi { detail } = CliError::from(lookup_error) else {
        panic!("a newer store says this koshi is outdated");
    };
    assert_eq!(detail, newer_store_message);
}

#[test]
fn a_store_from_a_newer_koshi_read_under_its_lock_says_this_koshi_is_outdated() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_store_path = resolve_server_store_path(data_directory.path());
    write_saved_servers(data_directory.path(), Vec::new());
    std::fs::write(
        &saved_server_store_path,
        format!(r#"{{"store_format":{}}}"#, SERVER_STORE_FORMAT + 1),
    )
    .expect("a newer koshi writes the store");

    let Err(CliError::OutdatedKoshi { detail }) =
        load_saved_server_store_under_lock(data_directory.path())
    else {
        panic!("a newer store says this koshi is outdated");
    };
    assert_eq!(detail, format_newer_store_message(&saved_server_store_path));
}

#[test]
fn every_other_lookup_error_is_a_runtime_error_with_its_message() {
    for (lookup_error, expected_detail) in [
        (
            SavedServerAtAddressError::NotSaved {
                server_addresses: build_single_address("desk.local:7654"),
            },
            "the server at desk.local:7654 is not saved any more: it was forgotten, saved under \
             another address, or replaced by another machine",
        ),
        (
            SavedServerAtAddressError::SavedMoreThanOnce {
                server_addresses: build_single_address("desk.local:7654"),
            },
            "more than one saved server is at desk.local:7654",
        ),
        (
            SavedServerAtAddressError::StoreUnreadable {
                store_error_detail: "Another koshi is changing the saved servers. Try again."
                    .to_string(),
            },
            "the saved servers could not be read: Another koshi is changing the saved servers. Try again.",
        ),
    ] {
        let CliError::Runtime { detail } = CliError::from(lookup_error) else {
            panic!("expected a runtime error reading {expected_detail}");
        };
        assert_eq!(detail, expected_detail);
    }
}

#[test]
fn a_store_that_cannot_be_read_is_not_a_forgotten_server() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_store_path = resolve_server_store_path(data_directory.path());
    write_saved_servers(data_directory.path(), Vec::new());
    std::fs::write(&saved_server_store_path, "not a store").expect("the store is damaged");

    assert_eq!(
        SavedServerHandle::from_store_directory(
            data_directory.path().to_path_buf(),
            build_single_address("desk.local:7654"),
            None,
        )
        .refresh_saved_server(),
        Err(SavedServerAtAddressError::StoreUnreadable {
            store_error_detail: format!(
                "the saved servers file at {} is unreadable: expected ident at line 1 column 2",
                saved_server_store_path.display()
            ),
        })
    );
}

#[test]
fn a_current_store_is_read_while_another_koshi_holds_its_lock() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    write_saved_servers(data_directory.path(), vec![build_second_saved_server()]);
    let _held_lock =
        acquire_saved_server_store_lock(data_directory.path(), STORE_LOCK_TIMEOUT_DURATION)
            .expect("the lock");

    let read_started_at = Instant::now();
    let server_store =
        load_saved_server_store_from_directory(data_directory.path()).expect("the store reads");

    assert_eq!(
        server_store.saved_servers[0].server_name.as_deref(),
        Some("desk")
    );
    assert!(read_started_at.elapsed() < STORE_LOCK_TIMEOUT_DURATION);
}

#[test]
fn a_format_2_store_is_converted_when_it_is_read_from_its_directory() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let saved_server_store_path = resolve_server_store_path(data_directory.path());
    write_previous_release_store(data_directory.path());

    let server_store =
        load_saved_server_store_from_directory(data_directory.path()).expect("the store reads");

    assert_eq!(
        server_store
            .saved_servers
            .iter()
            .map(|saved_server| saved_server.server_addresses.clone())
            .collect::<Vec<ServerAddresses>>(),
        ["desk.local:7654", "laptop.local:7654", "work.local:7654"].map(build_single_address)
    );
    assert_eq!(
        ServerStore::load_server_store_from_path(&saved_server_store_path)
            .expect("the store on disk is current"),
        server_store
    );
}

/// The failure of a dial of `desk.local:7654` and `desk.local:7655`, each with
/// another certificate, or the second one unanswered when
/// `is_second_address_silent`.
fn build_two_address_failure(is_second_address_silent: bool) -> IpcError {
    let build_mismatch = |server_address: &str| IpcError::CertificateMismatch {
        server_address: server_address.to_string(),
        expected_certificate_fingerprint: "aa".repeat(32),
        presented_certificate_fingerprint: "bb".repeat(32),
        saved_server_label: None,
    };
    IpcError::NoServerAddressAnswered {
        server_label: None,
        address_failures: vec![
            ServerAddressFailure {
                server_address: "desk.local:7654".to_string(),
                address_error: build_mismatch("desk.local:7654"),
            },
            ServerAddressFailure {
                server_address: "desk.local:7655".to_string(),
                address_error: if is_second_address_silent {
                    IpcError::ConnectTimedOut {
                        server_address: "desk.local:7655".to_string(),
                    }
                } else {
                    build_mismatch("desk.local:7655")
                },
            },
        ],
    }
}

#[test]
fn another_certificate_at_every_address_is_refused_and_at_one_address_is_dialled_again() {
    let another_certificate = format!("presented another certificate, sha256:{}", "bb".repeat(32));
    let fingerprint_step = "an address with another certificate got no secret. if that machine \
                            was installed again, run `koshi remote forget work` here and `koshi \
                            invite` there, then `koshi join --invite` here";

    let DialError::Refused(CliError::ServerCertificateMismatch { detail }) =
        classify_dial_failure(build_two_address_failure(false), "work")
    else {
        panic!("another certificate at every address ends the dialling");
    };
    assert_eq!(
        detail,
        format!(
            "work could not be reached: desk.local:7654 {another_certificate}; desk.local:7655 \
             {another_certificate}. {fingerprint_step}"
        )
    );

    let DialError::Unreachable(CliError::IpcUnavailable { detail }) =
        classify_dial_failure(build_two_address_failure(true), "work")
    else {
        panic!("a silent address can answer the next dial");
    };
    assert_eq!(
        detail,
        format!(
            "work could not be reached: desk.local:7654 {another_certificate}; desk.local:7655 timed \
             out. check that the machine is up and that both machines share a network, a VPN or \
             Tailscale, or that one address is public. if that machine runs a firewall, allow \
             koshi in it. {fingerprint_step}"
        )
    );
}

#[test]
fn a_saved_server_that_answers_at_no_address_fails_naming_each_one() {
    let first_address = find_unassigned_loopback_address().to_string();
    let saved_server = SavedServer {
        server_addresses: build_server_addresses(&[&first_address, "127.0.0.1:seven"]),
        ..build_saved_server()
    };

    assert_eq!(
        probe_saved_server(&saved_server, Instant::now() + PROBE_DEADLINE_DURATION),
        (
        Reach::Failed {
            server_label: "work".to_string(),
            failure_message: format!(
                "IPC unavailable: work could not be reached: {first_address} refused the connection; \
                 127.0.0.1:seven could not be looked up: invalid port value. check that the \
                 machine is up and that both machines share a network, a VPN or Tailscale, or \
                 that one address is public. run `koshi invite` on that machine if remote \
                 access is not enabled there"
            ),
        },
        Vec::new()
        )
    );
}

/// The text of the code of the machine `desk` at `192.0.2.20:7654`.
fn build_invite_code_text() -> String {
    InviteCode {
        certificate_fingerprint: "ab".repeat(32),
        invite_secret: ConnectionToken::from_secret("cd".repeat(32)),
        port: 7654,
        host_name: Some("desk".to_string()),
        invite_addresses: vec![koshi_ipc::invite_code::InviteAddress::IpAddress(
            "192.0.2.20".parse().expect("an address literal"),
        )],
    }
    .format_invite_code()
    .expect("the code is written")
}

/// What [`read_invite_code_lines`] gives for `entered_lines`, and each question
/// it asked. A read past the last line is the end of the input.
fn read_entered_lines(entered_lines: &[&str]) -> (Result<InviteCode, CliError>, Vec<String>) {
    let mut remaining_lines = entered_lines.iter();
    let mut asked_questions = Vec::new();
    let code_reading = read_invite_code_lines(
        || {
            remaining_lines
                .next()
                .map(|entered_line| (*entered_line).to_string())
                .ok_or_else(build_input_ended_error)
        },
        |question| asked_questions.push(question.to_string()),
    );
    (code_reading, asked_questions)
}

#[test]
fn a_typed_code_is_read_from_one_line_from_pieces_and_from_a_second_paste() {
    let code_text = build_invite_code_text();
    let expected_code = parse_invite_code(&code_text).expect("the code reads");
    let (first_part, last_part) = code_text.split_at(60);
    let (short_part, _) = code_text.split_at(5);
    let quoted_code_text = format!("  {code_text} \r");
    let spaced_first_part = format!("{first_part}  ");

    for (entered_lines, question_count) in [
        (vec![code_text.as_str()], 0),
        (vec![quoted_code_text.as_str()], 0),
        (vec![first_part, last_part], 1),
        (vec![spaced_first_part.as_str(), "", last_part], 2),
        (vec![first_part, code_text.as_str()], 1),
        (vec!["hello", code_text.as_str()], 1),
        (vec!["", code_text.as_str()], 1),
        (vec![short_part, &code_text[5..]], 1),
    ] {
        let (code_reading, asked_questions) = read_entered_lines(&entered_lines);

        assert_eq!(
            code_reading.expect("the lines hold a whole code"),
            expected_code,
            "for {entered_lines:?}"
        );
        assert_eq!(
            asked_questions,
            vec![
                "This is not a whole koshi invite code. Paste the rest of it, or the whole code \
                 again: ";
                question_count
            ]
        );
    }
}

#[test]
fn a_typed_code_of_another_format_ends_the_questions() {
    let (code_reading, asked_questions) = read_entered_lines(&["koshi-invite/2:AAAA"]);

    assert_eq!(
        code_reading.expect_err("format 2 is not read").to_string(),
        "This code has format 2, and this koshi reads format 1. Install the same koshi version on both machines."
    );
    assert_eq!(asked_questions, Vec::<String>::new());
}

#[test]
fn an_input_that_ends_inside_a_code_is_an_error() {
    let code_text = build_invite_code_text();

    let (code_reading, _) = read_entered_lines(&[&code_text[..60]]);

    assert_eq!(
        code_reading.expect_err("the code is not whole").to_string(),
        "invalid arguments: the input ended before the answer arrived"
    );
}

#[test]
fn a_piped_code_is_read_whole_over_several_lines_and_within_64_kib() {
    let code_text = build_invite_code_text();
    let expected_code = parse_invite_code(&code_text).expect("the code reads");
    let wrapped_code_text = format!("\n  {}\r\n  {}\n", &code_text[..60], &code_text[60..]);
    assert_eq!(
        read_piped_invite_code(wrapped_code_text.as_bytes()).expect("the input holds a code"),
        expected_code
    );

    let endless_input = io::repeat(b'A');
    for refused_reading in [
        read_piped_invite_code(&code_text.as_bytes()[..60]),
        read_piped_invite_code(&b""[..]),
        read_piped_invite_code(&[0xff, 0xfe][..]),
        read_piped_invite_code(endless_input),
    ] {
        assert_eq!(
            refused_reading
                .expect_err("the input holds no whole code")
                .to_string(),
            "This is not a whole koshi invite code. Copy it again."
        );
    }
}

#[test]
fn a_handle_follows_the_server_with_its_fingerprint_among_servers_at_one_address() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let shared_addresses = build_single_address("192.0.2.20:7654");
    let first_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: shared_addresses.clone(),
        certificate_fingerprint: Some("ab".repeat(32)),
        ..build_saved_server()
    };
    let second_server = SavedServer {
        server_name: Some("desk-2".to_string()),
        certificate_fingerprint: Some("cd".repeat(32)),
        ..first_server.clone()
    };
    write_saved_servers(
        data_directory.path(),
        vec![first_server.clone(), second_server.clone()],
    );
    let build_handle = |certificate_fingerprint: Option<String>| {
        SavedServerHandle::from_store_directory(
            data_directory.path().to_path_buf(),
            shared_addresses.clone(),
            certificate_fingerprint,
        )
    };

    assert_eq!(
        build_handle(Some("ab".repeat(32))).refresh_saved_server(),
        Ok(first_server)
    );
    assert_eq!(
        build_handle(Some("cd".repeat(32))).refresh_saved_server(),
        Ok(second_server)
    );
    assert_eq!(
        build_handle(None).refresh_saved_server(),
        Err(SavedServerAtAddressError::SavedMoreThanOnce {
            server_addresses: shared_addresses.clone()
        })
    );
    assert_eq!(
        build_handle(Some("ef".repeat(32))).refresh_saved_server(),
        Err(SavedServerAtAddressError::NotSaved {
            server_addresses: shared_addresses.clone()
        })
    );
}

#[test]
fn a_handle_does_not_take_another_machine_saved_at_the_address_of_its_server() {
    let data_directory = tempfile::tempdir().expect("a temp directory");
    let shared_addresses = build_single_address("192.0.2.20:7654");
    let first_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: shared_addresses.clone(),
        certificate_fingerprint: Some("ab".repeat(32)),
        ..build_saved_server()
    };
    let other_machine = SavedServer {
        server_name: Some("lab".to_string()),
        certificate_fingerprint: Some("cd".repeat(32)),
        ..first_server.clone()
    };
    let saved_server_handle = SavedServerHandle::from_store_directory(
        data_directory.path().to_path_buf(),
        shared_addresses.clone(),
        Some("ab".repeat(32)),
    );

    write_saved_servers(data_directory.path(), vec![other_machine]);
    assert_eq!(
        saved_server_handle.refresh_saved_server(),
        Err(SavedServerAtAddressError::NotSaved {
            server_addresses: shared_addresses
        })
    );
    assert_eq!(
        saved_server_handle.find_known_certificate_fingerprint(),
        Some("ab".repeat(32))
    );

    write_saved_servers(data_directory.path(), vec![first_server.clone()]);
    assert_eq!(saved_server_handle.refresh_saved_server(), Ok(first_server));
}

#[test]
fn a_waiting_join_no_address_answers_fails_the_probe_and_changes_nothing() {
    let pending_join = PendingJoin {
        newest_invite: PendingInvite {
            invite_secret: ConnectionToken::from_secret("the one-time secret"),
            invite_addresses: Vec::new(),
        },
        earlier_invites: Vec::new(),
        granted_token: ConnectionToken::from_secret("the lasting secret"),
    };
    let closed_address = find_unassigned_loopback_address().to_string();
    let saved_server = SavedServer {
        server_addresses: build_single_address(&closed_address),
        pending_join: Some(pending_join),
        ..build_saved_server()
    };

    let (reach, store_changes) =
        probe_saved_server(&saved_server, Instant::now() + PROBE_DEADLINE_DURATION);

    let Reach::Failed {
        failure_message, ..
    } = reach
    else {
        panic!("a closed port fails the probe: {reach:?}");
    };
    assert!(
        failure_message.contains(&closed_address),
        "{failure_message}"
    );
    assert_eq!(store_changes, Vec::new());
}

/// What [`read_request_answer`] gives for a server that answered
/// `server_frame`.
fn read_scripted_request_answer(
    server_frame: &RemoteServerFrame,
) -> Result<RequestAnswerParts, DialError> {
    let mut remote_link = build_link_with_server_response(server_frame);
    read_request_answer(&mut remote_link.frame_reader, "desk")
}

fn build_refusal_frame(message: &str) -> RemoteServerFrame {
    RemoteServerFrame::Refused {
        message: message.to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    }
}

#[test]
fn a_request_answer_gives_the_gap_notes_and_the_result_the_server_sent() {
    let request_failure = RemoteRequestFailure {
        exit_code: CliExitCode::SessionNotFound,
        message: "session ghost is not running".to_string(),
    };
    let (gap_notes, request_result) =
        read_scripted_request_answer(&RemoteServerFrame::RequestAnswer {
            gap_notes: vec!["session s did not answer".to_string()],
            request_result: Err(request_failure.clone()),
        })
        .expect("the server answered the request");
    assert_eq!(gap_notes, ["session s did not answer"]);
    assert_eq!(request_result, Err(request_failure));
}

/// A server that restarts ran nothing, so the request is sent again. Any other
/// refusal ends the command, and a frame of another kind leaves open whether the
/// request ran.
#[test]
fn a_frame_that_is_no_request_answer_says_whether_the_request_can_be_sent_again() {
    let Err(DialError::Restarting(CliError::Runtime { detail })) =
        read_scripted_request_answer(&build_refusal_frame(ROUTER_RESTARTING_MESSAGE))
    else {
        panic!("a restarting server is dialled again");
    };
    assert_eq!(detail, format!("desk: {ROUTER_RESTARTING_MESSAGE}"));

    let Err(DialError::Refused(CliError::Runtime { detail })) =
        read_scripted_request_answer(&build_refusal_frame("no\x1b[31m entry"))
    else {
        panic!("a refusal ends the command");
    };
    assert_eq!(
        detail,
        format!("desk: {}", sanitize_reported_text("no\x1b[31m entry"))
    );

    let Err(DialError::Refused(CliError::RemoteRequestUnanswered {
        server_label,
        detail,
    })) = read_scripted_request_answer(&RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    })
    else {
        panic!("a second Welcome answers no request");
    };
    assert_eq!(
        (server_label.as_str(), detail.as_str()),
        ("desk", "it answered Welcome")
    );

    let (mut ended_link, _) = build_remote_link(Vec::new());
    let Err(DialError::Refused(CliError::RemoteRequestUnanswered { detail, .. })) =
        read_request_answer(&mut ended_link.frame_reader, "desk")
    else {
        panic!("a link that ended answers no request");
    };
    assert_eq!(detail, "ipc peer disconnected");
}

#[test]
fn a_failure_message_keeps_its_first_eight_lines_with_their_control_characters_removed() {
    let failure_message = (1..=9)
        .map(|line_number| format!("line {line_number}\x1b[2J"))
        .collect::<Vec<String>>()
        .join("\n");
    let expected_message = (1..=8)
        .map(|line_number| sanitize_reported_text(&format!("line {line_number}\x1b[2J")))
        .collect::<Vec<String>>()
        .join("\n");
    let filtered_message = filter_failure_message(&failure_message);
    assert_eq!(filtered_message, expected_message);
    assert!(!filtered_message.contains('\x1b'));
}

/// A server controls every text in an answer. None of them reaches the terminal
/// with an escape character in it.
#[test]
fn every_text_of_a_request_answer_is_filtered() {
    let hostile_text = "a\x1b]0;title\x07b".to_string();
    let filtered_text = sanitize_reported_text(&hostile_text);
    let mut hostile_overview =
        build_session_overview(&hostile_text, SessionId::new(), &[], &[], &[]);
    assert_eq!(
        filter_request_answer_text(RemoteRequestAnswer::SessionEnded(
            SessionEndReport::Stopped {
                kill_session_failure: hostile_text.clone(),
                session_process_id: 5000,
                stopped_process_count: 1,
            }
        )),
        RemoteRequestAnswer::SessionEnded(SessionEndReport::Stopped {
            kill_session_failure: filtered_text.clone(),
            session_process_id: 5000,
            stopped_process_count: 1,
        })
    );
    let build_version_answer = |build_texts: [&str; 2]| {
        let [version, detail] = build_texts.map(str::to_string);
        RemoteRequestAnswer::ServerVersions(ServerVersionReport {
            server_version_rows: [
                ServerBuild::Running { version },
                ServerBuild::Unreachable { detail },
                ServerBuild::Unnamed,
            ]
            .map(|build| ServerVersionRow {
                server_kind: ServerKind::Router,
                session_id: None,
                build,
            })
            .to_vec(),
            unlisted_session_count: 0,
            unread_path_count: 0,
            gap_notes: Vec::new(),
        })
    };
    assert_eq!(
        filter_request_answer_text(build_version_answer([&hostile_text, &hostile_text])),
        build_version_answer([&filtered_text, &filtered_text])
    );
    let build_sessions_answer =
        |session_overview: &SessionOverview| RemoteRequestAnswer::Sessions {
            session_overviews: vec![session_overview.clone()],
            unasked_session_count: 1,
            unread_path_count: 2,
        };
    let filtered_answer = filter_request_answer_text(build_sessions_answer(&hostile_overview));
    crate::discovery::filter_session_overview_text(&mut hostile_overview);
    assert_eq!(filtered_answer, build_sessions_answer(&hostile_overview));
    assert!(!hostile_overview.session.session_name.contains('\x1b'));
    let build_rejection = |help: String| CommandResult::Rejected {
        command_id: CommandId::from_uuid(uuid::Uuid::nil()),
        reason: RejectReason::TargetNotFound,
        help: Some(help),
    };
    let RemoteRequestAnswer::CommandResult(CommandResult::Rejected {
        help: Some(filtered_help),
        ..
    }) = filter_request_answer_text(RemoteRequestAnswer::CommandResult(build_rejection(
        hostile_text,
    )))
    else {
        panic!("a rejection stays a rejection");
    };
    assert!(!filtered_help.contains('\x1b'), "{filtered_help:?}");
}

/// A request that went out with the Hello and got no answer is not dialled
/// again, and only a request that changes the server warns that it may have run.
#[test]
fn a_lost_request_is_refused_and_a_lost_read_says_only_that_no_answer_came() {
    let DialError::Refused(request_error) = classify_dial_failure(
        IpcError::RequestUnanswered {
            request_failure: Box::new(IpcError::Disconnected),
        },
        "desk",
    ) else {
        panic!("a request that may have run is not sent again");
    };
    assert_eq!(
        request_error.to_string(),
        "IPC unavailable: desk gave no answer (ipc peer disconnected). The command may have run there, so check before you run it again."
    );
    assert_eq!(
        build_lost_read_error(request_error).to_string(),
        "IPC unavailable: desk gave no answer: ipc peer disconnected"
    );
}

#[test]
fn a_stopped_start_sends_no_request_and_dials_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    listener
        .set_nonblocking(true)
        .expect("the listener does not block");
    let mut saved_server = build_saved_server();
    saved_server.server_addresses = build_single_address(
        &listener
            .local_addr()
            .expect("the bound loopback address")
            .to_string(),
    );
    let start_stop = TransferStop::default();
    start_stop.stop();

    let refusal = start_remote_session(
        &saved_server,
        None,
        &mut ProgressLine::silent(),
        Some(&start_stop),
    )
    .expect_err("a stopped start starts no session");

    let DialError::Refused(CliError::Runtime { detail }) = refusal else {
        panic!("a start stopped before its request is refused as stopped");
    };
    assert_eq!(detail, "work: the start was stopped");
    assert_eq!(
        listener
            .accept()
            .map(|_| ())
            .map_err(|accept_error| accept_error.kind()),
        Err(io::ErrorKind::WouldBlock)
    );
}
