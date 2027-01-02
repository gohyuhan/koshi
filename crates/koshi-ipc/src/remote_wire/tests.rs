//! Tests for the frames a remote client and the machine serving it exchange
//! before any session is reached, and for what the frame decoder does with
//! bytes sent by a caller nobody has admitted yet.
//!
//! The decoder checks the length prefix before it makes a payload buffer,
//! and every frame ignores a field it does not know. The mutation tests
//! read a fixed, repeatable stream of corrupted frames and check three
//! properties on each one: no panic, no payload buffer made for a length past
//! the cap, and a stream still sitting on a frame boundary after a payload
//! that arrived whole and did not decode.
//!
//! The stream starts from a constant seed and steps by xorshift64, written out
//! in [`compute_next_number`]. Every machine reads the same corrupted frames.

use std::io::Cursor;

use koshi_core::action::ActionReference;
use koshi_core::command::{CliExitCode, SessionEndReport};
use koshi_core::command_target::{
    DetachTarget, SessionReference, SessionRequest, SessionTarget, TabReference,
};
use koshi_core::discovery::{ServerBuild, ServerKind, ServerVersionReport, ServerVersionRow};
use koshi_core::ids::{PaneId, SessionId};

use super::*;
use crate::error::IpcError;
use crate::invite_code::InviteAddress;
use crate::protocol::tests::build_fixed_test_uuid;
use crate::protocol::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use crate::transport::{read_message, BINARY_FRAME_FLAG, MAX_FRAME_BYTE_COUNT};

/// The number every mutation run starts from.
const MUTATION_SEED: u64 = 0x5ead_bead_0f15_1234;

/// How many corrupted frames one mutation run reads.
const MUTATION_ROUND_COUNT: usize = 2048;

/// Advances `mutation_state` by one xorshift64 step and returns the new value.
fn compute_next_number(mutation_state: &mut u64) -> u64 {
    let mut next_value = *mutation_state;
    next_value ^= next_value << 13;
    next_value ^= next_value >> 7;
    next_value ^= next_value << 17;
    *mutation_state = next_value;
    next_value
}

/// The Hello a real client opens with: the versions this build speaks, and a
/// secret the length every generated one has.
fn build_hello_frame() -> RemoteClientFrame {
    RemoteClientFrame::Hello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        minimum_protocol_version: MIN_PROTOCOL_VERSION,
        maximum_protocol_version: PROTOCOL_VERSION,
        connection_token: ConnectionToken::from_secret("7f".repeat(32)),
    }
}

/// `frame` as it travels: a 4-byte big-endian length, then the JSON frame payload bytes.
fn build_framed_remote_client_frame(frame: &RemoteClientFrame) -> Vec<u8> {
    let frame_payload_bytes = serde_json::to_vec(frame).expect("a remote client frame encodes");
    let frame_payload_byte_count = u32::try_from(frame_payload_bytes.len())
        .expect("a remote client frame fits a length prefix");
    let mut framed_remote_client_bytes = frame_payload_byte_count.to_be_bytes().to_vec();
    framed_remote_client_bytes.extend_from_slice(&frame_payload_bytes);
    framed_remote_client_bytes
}

/// Read one frame off `framed_input_bytes` and report what came back alongside how many
/// bytes the read consumed.
fn read_one_remote_client_frame(
    framed_input_bytes: Vec<u8>,
) -> (Result<RemoteClientFrame, IpcError>, u64) {
    let mut frame_cursor = Cursor::new(framed_input_bytes);
    let frame_read_result = read_message::<RemoteClientFrame>(&mut frame_cursor, false);
    let consumed_byte_count = frame_cursor.position();
    (frame_read_result, consumed_byte_count)
}

/// `frame_payload_bytes` as it travels: a 4-byte big-endian length, then the bytes as
/// given.
fn build_length_prefixed_payload(frame_payload_bytes: &[u8]) -> Vec<u8> {
    let frame_payload_byte_count = u32::try_from(frame_payload_bytes.len())
        .expect("a test frame payload fits a length prefix");
    let mut framed_payload_bytes = frame_payload_byte_count.to_be_bytes().to_vec();
    framed_payload_bytes.extend_from_slice(frame_payload_bytes);
    framed_payload_bytes
}

/// Returns the malformed-frame detail from `frame_read_result`. Panics on any other result.
fn get_malformed_detail(frame_read_result: Result<RemoteClientFrame, IpcError>) -> String {
    match frame_read_result {
        Err(IpcError::MalformedFrame { error_detail }) => error_detail,
        unexpected_frame_read_result => {
            panic!("expected a malformed frame, got {unexpected_frame_read_result:?}")
        }
    }
}

/// The use of an invite by `laptop`, which held a grant whose secret hashes to
/// `previous_token_hash`, or none for `None`.
fn build_redeem_invite_frame(previous_token_hash: Option<&str>) -> RemoteClientFrame {
    RemoteClientFrame::RedeemInvite {
        minimum_remote_version: 4,
        maximum_remote_version: 4,
        invite_secret: ConnectionToken::from_secret("k7QxSecret"),
        device_name: "laptop".to_string(),
        granted_token_hash: "ab12".to_string(),
        previous_token_hash: previous_token_hash.map(str::to_string),
    }
}

/// The collect of an invite by a device that holds a grant whose secret hashes
/// to `previous_token_hash`, or none for `None`.
fn build_collect_invite_frame(previous_token_hash: Option<&str>) -> RemoteClientFrame {
    RemoteClientFrame::CollectInvite {
        minimum_remote_version: 4,
        maximum_remote_version: 4,
        previous_token_hash: previous_token_hash.map(str::to_string),
    }
}

/// The code of the machine `desk` at `100.101.102.103:7654`.
fn build_test_invite_code() -> InviteCode {
    InviteCode {
        certificate_fingerprint: "ab".repeat(32),
        invite_secret: ConnectionToken::from_secret("cd".repeat(32)),
        port: 7654,
        host_name: Some("desk".to_string()),
        invite_addresses: vec![InviteAddress::IpAddress(
            "100.101.102.103".parse().expect("an address literal"),
        )],
    }
}

#[test]
fn every_frame_a_client_opens_with_reads_back_as_itself() {
    for frame in [
        build_hello_frame(),
        build_collect_invite_frame(None),
        build_collect_invite_frame(Some("cd34")),
        RemoteClientFrame::List,
        RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionName("quiet-lake".to_string()),
            link_timeout_ms: None,
        },
        RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionId(SessionId::new()),
            link_timeout_ms: Some(30_000),
        },
        build_redeem_invite_frame(None),
    ] {
        let framed_remote_client_bytes = build_framed_remote_client_frame(&frame);
        let (frame_read_result, consumed_byte_count) =
            read_one_remote_client_frame(framed_remote_client_bytes.clone());
        assert_eq!(frame_read_result.expect("a well-formed frame reads"), frame);
        assert_eq!(consumed_byte_count, framed_remote_client_bytes.len() as u64);
    }
}

#[test]
fn a_payload_on_a_variant_that_carries_none_is_a_malformed_frame() {
    let frame_payload_bytes = br#"{"List":{"extra":1}}"#;

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(build_length_prefixed_payload(frame_payload_bytes));
    assert_eq!(
        get_malformed_detail(frame_read_result),
        "invalid type: map, expected unit at line 1 column 8"
    );
    assert_eq!(consumed_byte_count, frame_payload_bytes.len() as u64 + 4);
}

#[test]
fn the_cap_an_unadmitted_caller_is_held_to_is_tighter_than_the_frame_cap() {
    const {
        assert!(REMOTE_HELLO_MAX_BYTE_COUNT < MAX_FRAME_BYTE_COUNT);
    }
}

#[test]
fn a_length_prefix_past_the_cap_is_refused_before_a_payload_buffer_is_made() {
    let mut mutation_state = MUTATION_SEED;
    for _ in 0..MUTATION_ROUND_COUNT {
        let claimed_frame_byte_count = MAX_FRAME_BYTE_COUNT
            + 1
            + (compute_next_number(&mut mutation_state)
                % u64::from(!BINARY_FRAME_FLAG - MAX_FRAME_BYTE_COUNT)) as u32;
        let frame_kind_bit = if compute_next_number(&mut mutation_state).is_multiple_of(2) {
            0
        } else {
            BINARY_FRAME_FLAG
        };
        let mut framed_remote_client_bytes = (claimed_frame_byte_count | frame_kind_bit)
            .to_be_bytes()
            .to_vec();
        framed_remote_client_bytes.extend_from_slice(b"a frame payload no read ever reaches");

        let (frame_read_result, consumed_byte_count) =
            read_one_remote_client_frame(framed_remote_client_bytes);
        let IpcError::FrameTooLarge {
            frame_byte_count,
            maximum_frame_byte_count,
        } = frame_read_result.expect_err("a length past the cap is refused")
        else {
            panic!(
                "a length of {claimed_frame_byte_count} past the cap is a frame-too-large refusal"
            );
        };
        assert_eq!(frame_byte_count, u64::from(claimed_frame_byte_count));
        assert_eq!(maximum_frame_byte_count, MAX_FRAME_BYTE_COUNT);
        assert_eq!(consumed_byte_count, 4, "only the length prefix was read");
    }
}

#[test]
fn a_corrupted_payload_leaves_the_stream_on_a_frame_boundary() {
    let mut mutation_state = MUTATION_SEED;
    let valid_hello_frame_bytes = build_framed_remote_client_frame(&build_hello_frame());
    let hello_payload_byte_count = valid_hello_frame_bytes.len() - 4;
    let mut malformed_frame_count = 0usize;

    for _ in 0..MUTATION_ROUND_COUNT {
        let mut mutated_hello_frame_bytes = valid_hello_frame_bytes.clone();
        let bit_flip_count = 1 + (compute_next_number(&mut mutation_state) % 4) as usize;
        for _ in 0..bit_flip_count {
            let flip_byte_index = 4
                + (compute_next_number(&mut mutation_state) % hello_payload_byte_count as u64)
                    as usize;
            mutated_hello_frame_bytes[flip_byte_index] ^=
                1 << (compute_next_number(&mut mutation_state) % 8);
        }
        // A second, well-formed frame follows the corrupted one. A decode
        // that consumed exactly its own frame reads this one back whole.
        mutated_hello_frame_bytes.extend_from_slice(&valid_hello_frame_bytes);

        let mut frame_cursor = Cursor::new(mutated_hello_frame_bytes);
        match read_message::<RemoteClientFrame>(&mut frame_cursor, false) {
            // A flip that happens to land on a byte the frame does not care
            // about still decodes; the stream is on a boundary either way.
            Ok(_) => {}
            Err(IpcError::MalformedFrame { .. }) => malformed_frame_count += 1,
            Err(unexpected_frame_read_error) => {
                panic!(
                    "a whole frame payload that does not decode is malformed, not {unexpected_frame_read_error}"
                )
            }
        }
        assert_eq!(
            frame_cursor.position(),
            valid_hello_frame_bytes.len() as u64,
            "the corrupted frame was consumed whole"
        );
        let following_frame = read_message::<RemoteClientFrame>(&mut frame_cursor, false)
            .expect("the frame after a corrupted one still reads");
        assert_eq!(following_frame, build_hello_frame());
    }

    assert!(
        malformed_frame_count > 0,
        "the run corrupted {MUTATION_ROUND_COUNT} payloads and none was refused"
    );
}

#[test]
fn a_mutated_length_prefix_is_refused_or_read_and_never_panics() {
    let mut mutation_state = MUTATION_SEED;
    let valid_hello_frame_bytes = build_framed_remote_client_frame(&build_hello_frame());
    let hello_payload_byte_count = (valid_hello_frame_bytes.len() - 4) as u32;
    let mut too_large_frame_count = 0usize;
    let mut binary_frame_count = 0usize;

    for _ in 0..MUTATION_ROUND_COUNT {
        let mut mutated_hello_frame_bytes = valid_hello_frame_bytes.clone();
        let claimed_frame_payload_byte_count =
            (compute_next_number(&mut mutation_state) % u64::from(u32::MAX)) as u32;
        mutated_hello_frame_bytes[..4]
            .copy_from_slice(&claimed_frame_payload_byte_count.to_be_bytes());

        let (frame_read_result, consumed_byte_count) =
            read_one_remote_client_frame(mutated_hello_frame_bytes);
        match frame_read_result {
            // The prefix named exactly the frame payload byte count that follows.
            Ok(decoded_frame) => {
                assert_eq!(claimed_frame_payload_byte_count, hello_payload_byte_count);
                assert_eq!(decoded_frame, build_hello_frame());
            }
            Err(IpcError::FrameTooLarge {
                frame_byte_count,
                maximum_frame_byte_count,
            }) => {
                too_large_frame_count += 1;
                assert!(
                    claimed_frame_payload_byte_count & !BINARY_FRAME_FLAG > MAX_FRAME_BYTE_COUNT
                );
                assert_eq!(
                    frame_byte_count,
                    u64::from(claimed_frame_payload_byte_count & !BINARY_FRAME_FLAG)
                );
                assert_eq!(maximum_frame_byte_count, MAX_FRAME_BYTE_COUNT);
                assert_eq!(consumed_byte_count, 4, "only the length prefix was read");
            }
            // Bit 31 marks a binary frame within the cap, which a reader of
            // client frames refuses after the length prefix.
            Err(IpcError::UnexpectedBinaryFrame) => {
                binary_frame_count += 1;
                assert_ne!(claimed_frame_payload_byte_count & BINARY_FRAME_FLAG, 0);
                assert!(
                    claimed_frame_payload_byte_count & !BINARY_FRAME_FLAG <= MAX_FRAME_BYTE_COUNT
                );
                assert_eq!(consumed_byte_count, 4, "only the length prefix was read");
            }
            // The prefix named fewer bytes than the frame payload holds: a whole frame
            // arrived and its bytes do not decode.
            Err(IpcError::MalformedFrame { .. }) => {
                assert!(claimed_frame_payload_byte_count < hello_payload_byte_count);
            }
            // The prefix named more bytes than the stream holds: the frame payload
            // never arrived whole.
            Err(IpcError::Disconnected) => {
                assert!(claimed_frame_payload_byte_count > hello_payload_byte_count);
            }
            Err(unexpected_frame_read_error) => {
                panic!("a mutated length prefix never reports {unexpected_frame_read_error}")
            }
        }
    }

    // The seeded run: 2 036 prefixes name a payload past the cap, and 8 set
    // bit 31 with a payload within it.
    assert_eq!(too_large_frame_count, 2036);
    assert_eq!(binary_frame_count, 8);
}

/// The refusal of a version range names this build's range, then the caller's,
/// then the step.
#[test]
fn a_remote_protocol_version_refusal_names_this_builds_range_then_the_callers_then_the_step() {
    assert_eq!(
        format_version_refusal(1, 2),
        "this server speaks remote protocol versions 4 to 4 and your koshi speaks 1 to 2. Install the same koshi version on both machines."
    );
}

#[test]
fn a_refusal_without_the_server_range_reads_as_none() {
    let previous_release_refusal: RemoteServerFrame = serde_json::from_str(
        r#"{"Refused":{"message":"this server did not admit the connection"}}"#,
    )
    .expect("a refusal without the range reads");
    assert_eq!(
        previous_release_refusal,
        RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }
    );
}

#[test]
fn the_grant_connection_limit_message_names_the_limit_per_grant() {
    assert_eq!(
        GRANT_CONNECTION_LIMIT_MESSAGE,
        format!(
            "this server holds {MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT} remote connections \
             for this invite; try again when one of them ends"
        )
    );
}

#[test]
fn only_a_refusal_that_says_nothing_against_the_secret_is_retryable() {
    for (refusal_message, is_retryable) in [
        (CONNECTION_LIMIT_MESSAGE, true),
        (GRANT_CONNECTION_LIMIT_MESSAGE, true),
        (CONNECTION_NOT_SERVED_MESSAGE, true),
        (ROUTER_RESTARTING_MESSAGE, true),
        (REMOTE_REFUSED, false),
        (SESSION_NOT_ANSWERING_MESSAGE, false),
        (&format_version_refusal(1, 2), false),
        ("", false),
    ] {
        assert_eq!(
            is_retryable_refusal(refusal_message),
            is_retryable,
            "{refusal_message}"
        );
    }
}

#[test]
fn this_build_speaks_remote_protocol_versions_four_to_four() {
    assert_eq!(MIN_REMOTE_PROTOCOL_VERSION, 4);
    assert_eq!(REMOTE_PROTOCOL_VERSION, 4);
}

/// Every client frame, pinned byte for byte. The version numbers are written
/// as literals: the shape is pinned apart from what this build speaks.
#[test]
fn every_client_frame_travels_as_these_exact_bytes() {
    for (frame, expected_frame_json) in [
        (
            RemoteClientFrame::Hello {
                minimum_remote_version: 2,
                maximum_remote_version: 2,
                minimum_protocol_version: 4,
                maximum_protocol_version: 4,
                connection_token: ConnectionToken::from_secret("k7QxSecret"),
            },
            r#"{"Hello":{"minimum_remote_version":2,"maximum_remote_version":2,"minimum_protocol_version":4,"maximum_protocol_version":4,"connection_token":"k7QxSecret"}}"#,
        ),
        (RemoteClientFrame::List, r#""List""#),
        (
            RemoteClientFrame::Attach {
                session_selector: SessionSelector::SessionName("quiet-lake".to_string()),
                link_timeout_ms: None,
            },
            r#"{"Attach":{"session_selector":{"SessionName":"quiet-lake"}}}"#,
        ),
        (
            RemoteClientFrame::Attach {
                session_selector: SessionSelector::SessionId(SessionId::from_uuid(
                    build_fixed_test_uuid(),
                )),
                link_timeout_ms: Some(30_000),
            },
            r#"{"Attach":{"session_selector":{"SessionId":"00000000-0000-0000-0000-000000000001"},"link_timeout_ms":30000}}"#,
        ),
        (
            RemoteClientFrame::ForwardHello {
                minimum_remote_version: 4,
                maximum_remote_version: 4,
                forward_credential: ForwardCredential::GrantSecret(ConnectionToken::from_secret(
                    "k7QxSecret",
                )),
                forward_return: None,
            },
            r#"{"ForwardHello":{"minimum_remote_version":4,"maximum_remote_version":4,"forward_credential":{"GrantSecret":"k7QxSecret"}}}"#,
        ),
        (
            RemoteClientFrame::ForwardHello {
                minimum_remote_version: 4,
                maximum_remote_version: 4,
                forward_credential: ForwardCredential::TransferTicket(
                    ConnectionToken::from_secret("k7QxSecret"),
                ),
                forward_return: Some(ForwardReturn {
                    forward_resume_token: ConnectionToken::from_secret("r3TurnToken"),
                    stream_resume: StreamResume {
                        stream_resume_counts: vec![StreamResumeCount {
                            stream_id: 7,
                            written_byte_count: 12345,
                            received_byte_count: 23456,
                            is_open: true,
                        }],
                        highest_seen_peer_stream_id: 8,
                    },
                }),
            },
            r#"{"ForwardHello":{"minimum_remote_version":4,"maximum_remote_version":4,"forward_credential":{"TransferTicket":"k7QxSecret"},"forward_return":{"forward_resume_token":"r3TurnToken","stream_resume":{"stream_resume_counts":[{"stream_id":7,"written_byte_count":12345,"received_byte_count":23456,"is_open":true}],"highest_seen_peer_stream_id":8}}}}"#,
        ),
        (
            build_redeem_invite_frame(None),
            r#"{"RedeemInvite":{"minimum_remote_version":4,"maximum_remote_version":4,"invite_secret":"k7QxSecret","device_name":"laptop","granted_token_hash":"ab12"}}"#,
        ),
        (
            build_redeem_invite_frame(Some("cd34")),
            r#"{"RedeemInvite":{"minimum_remote_version":4,"maximum_remote_version":4,"invite_secret":"k7QxSecret","device_name":"laptop","granted_token_hash":"ab12","previous_token_hash":"cd34"}}"#,
        ),
        (
            build_collect_invite_frame(None),
            r#"{"CollectInvite":{"minimum_remote_version":4,"maximum_remote_version":4}}"#,
        ),
        (
            build_collect_invite_frame(Some("cd34")),
            r#"{"CollectInvite":{"minimum_remote_version":4,"maximum_remote_version":4,"previous_token_hash":"cd34"}}"#,
        ),
        (
            RemoteClientFrame::Request(Box::new(RemoteRequest::RunInSession {
                session_target: SessionTarget {
                    session_reference: Some(SessionReference::SessionName(
                        "quiet-lake".to_string(),
                    )),
                    tab_reference: Some(TabReference::TabName("logs".to_string())),
                    session_choice_flags: vec!["--session <name-or-id>".to_string()],
                    ..SessionTarget::default()
                },
                source_client_id: None,
                session_request: SessionRequest::ClientAction(
                    ActionReference::from_core_action_name("toggle-notification-center")
                        .expect("the action name is valid"),
                ),
            })),
            r#"{"Request":{"RunInSession":{"session_target":{"session_reference":{"SessionName":"quiet-lake"},"pane_id":null,"tab_reference":{"TabName":"logs"},"client_id":null,"session_choice_flags":["--session <name-or-id>"]},"source_client_id":null,"session_request":{"ClientAction":"core:toggle-notification-center"}}}}"#,
        ),
        (
            RemoteClientFrame::Request(Box::new(RemoteRequest::ListPaneListeningPorts {
                session_reference: None,
                pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            })),
            r#"{"Request":{"ListPaneListeningPorts":{"session_reference":null,"pane_id":"00000000-0000-0000-0000-000000000001"}}}"#,
        ),
        (
            RemoteClientFrame::Request(Box::new(RemoteRequest::DescribeSessions {
                session_reference: Some(SessionReference::SessionId(SessionId::from_uuid(
                    build_fixed_test_uuid(),
                ))),
            })),
            r#"{"Request":{"DescribeSessions":{"session_reference":{"SessionId":"00000000-0000-0000-0000-000000000001"}}}}"#,
        ),
        (
            RemoteClientFrame::Request(Box::new(RemoteRequest::Detach {
                detach_target: DetachTarget::BareUuid(build_fixed_test_uuid()),
            })),
            r#"{"Request":{"Detach":{"detach_target":{"BareUuid":"00000000-0000-0000-0000-000000000001"}}}}"#,
        ),
        (
            RemoteClientFrame::Request(Box::new(RemoteRequest::KillSession {
                session_reference: None,
            })),
            r#"{"Request":{"KillSession":{"session_reference":null}}}"#,
        ),
        (
            RemoteClientFrame::Request(Box::new(RemoteRequest::ListServerVersions {
                session_reference: None,
            })),
            r#"{"Request":{"ListServerVersions":{"session_reference":null}}}"#,
        ),
    ] {
        assert_eq!(
            serde_json::to_string(&frame).expect("a client frame encodes"),
            expected_frame_json
        );
        assert_eq!(
            serde_json::from_str::<RemoteClientFrame>(expected_frame_json)
                .expect("the bytes read back"),
            frame
        );
    }
}

/// Every server frame, pinned byte for byte.
#[test]
fn every_server_frame_travels_as_these_exact_bytes() {
    for (frame, expected_frame_json) in [
        (
            RemoteServerFrame::Welcome {
                remote_protocol_version: 2,
                access_term: None,
            },
            r#"{"Welcome":{"remote_protocol_version":2,"access_term":null}}"#,
        ),
        (
            RemoteServerFrame::Welcome {
                remote_protocol_version: 2,
                access_term: Some(AccessTerm {
                    time_left_ms: 3_600_000,
                    lifetime_ms: 86_400_000,
                }),
            },
            r#"{"Welcome":{"remote_protocol_version":2,"access_term":{"time_left_ms":3600000,"lifetime_ms":86400000}}}"#,
        ),
        (
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            },
            r#"{"Refused":{"message":"this server did not admit the connection"}}"#,
        ),
        (
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: Some(2),
                server_remote_protocol_versions: None,
            },
            r#"{"Refused":{"message":"this server did not admit the connection","remote_protocol_version":2}}"#,
        ),
        (
            RemoteServerFrame::Refused {
                message: SESSION_NOT_ANSWERING_MESSAGE.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            },
            r#"{"Refused":{"message":"the session did not answer"}}"#,
        ),
        (
            RemoteServerFrame::Refused {
                message: format_version_refusal(2, 2),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((3, 3)),
            },
            r#"{"Refused":{"message":"this server speaks remote protocol versions 4 to 4 and your koshi speaks 2 to 2. Install the same koshi version on both machines.","server_remote_protocol_versions":[3,3]}}"#,
        ),
        (
            RemoteServerFrame::Sessions(RemoteSessionListing {
                session_rows: vec![RemoteSessionRow {
                    session_id: SessionId::from_uuid(build_fixed_test_uuid()),
                    session_name: "quiet-lake".to_string(),
                    started_by: None,
                }],
                has_whole_machine_grant: true,
                unanswered_session_count: 0,
            }),
            r#"{"Sessions":{"session_rows":[{"session_id":"00000000-0000-0000-0000-000000000001","session_name":"quiet-lake","started_by":null}],"has_whole_machine_grant":true,"unanswered_session_count":0}}"#,
        ),
        (
            RemoteServerFrame::Sessions(RemoteSessionListing {
                session_rows: Vec::new(),
                has_whole_machine_grant: true,
                unanswered_session_count: 0,
            }),
            r#"{"Sessions":{"session_rows":[],"has_whole_machine_grant":true,"unanswered_session_count":0}}"#,
        ),
        (
            RemoteServerFrame::SessionNotReached(RemoteSessionListing {
                session_rows: Vec::new(),
                has_whole_machine_grant: false,
                unanswered_session_count: 2,
            }),
            r#"{"SessionNotReached":{"session_rows":[],"has_whole_machine_grant":false,"unanswered_session_count":2}}"#,
        ),
        (
            RemoteServerFrame::ForwardAdmitted {
                remote_protocol_version: 4,
                forward_resume_token: ConnectionToken::from_secret("n3wResumeToken"),
                resumed_streams: None,
            },
            r#"{"ForwardAdmitted":{"remote_protocol_version":4,"forward_resume_token":"n3wResumeToken"}}"#,
        ),
        (
            RemoteServerFrame::ForwardAdmitted {
                remote_protocol_version: 4,
                forward_resume_token: ConnectionToken::from_secret("n3wResumeToken"),
                resumed_streams: Some(StreamResume {
                    stream_resume_counts: vec![StreamResumeCount {
                        stream_id: 9,
                        written_byte_count: 67890,
                        received_byte_count: 78901,
                        is_open: false,
                    }],
                    highest_seen_peer_stream_id: 11,
                }),
            },
            r#"{"ForwardAdmitted":{"remote_protocol_version":4,"forward_resume_token":"n3wResumeToken","resumed_streams":{"stream_resume_counts":[{"stream_id":9,"written_byte_count":67890,"received_byte_count":78901,"is_open":false}],"highest_seen_peer_stream_id":11}}}"#,
        ),
        (
            RemoteServerFrame::InviteRedeemed {
                remote_protocol_version: 4,
            },
            r#"{"InviteRedeemed":{"remote_protocol_version":4}}"#,
        ),
        (
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::UnknownCode,
            },
            r#"{"InviteRefused":{"invite_refusal":"UnknownCode"}}"#,
        ),
        (
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::CodeEnded,
            },
            r#"{"InviteRefused":{"invite_refusal":"CodeEnded"}}"#,
        ),
        (
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::UsedByOtherDevice {
                    device_name: "laptop".to_string(),
                },
            },
            r#"{"InviteRefused":{"invite_refusal":{"UsedByOtherDevice":{"device_name":"laptop"}}}}"#,
        ),
        (
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::GrantEnded,
            },
            r#"{"InviteRefused":{"invite_refusal":"GrantEnded"}}"#,
        ),
        (
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::EarlierGrantStands,
            },
            r#"{"InviteRefused":{"invite_refusal":"EarlierGrantStands"}}"#,
        ),
        (
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::JoinNotSaved,
            },
            r#"{"InviteRefused":{"invite_refusal":"JoinNotSaved"}}"#,
        ),
        (
            RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::NoInvite,
            },
            r#"{"CollectRefused":{"collect_refusal":"NoInvite"}}"#,
        ),
        (
            RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::InviteUsed,
            },
            r#"{"CollectRefused":{"collect_refusal":"InviteUsed"}}"#,
        ),
        (
            RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::TailscaleNotReadable,
            },
            r#"{"CollectRefused":{"collect_refusal":"TailscaleNotReadable"}}"#,
        ),
        (
            RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::NotOverTailscale,
            },
            r#"{"CollectRefused":{"collect_refusal":"NotOverTailscale"}}"#,
        ),
        (
            RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::CodeNotMade,
            },
            r#"{"CollectRefused":{"collect_refusal":"CodeNotMade"}}"#,
        ),
        (
            RemoteServerFrame::RequestAnswer {
                gap_notes: vec!["session s did not answer: timed out".to_string()],
                request_result: Ok(Box::new(RemoteRequestAnswer::Sessions {
                    session_overviews: Vec::new(),
                    unasked_session_count: 1,
                    unread_path_count: 0,
                })),
            },
            r#"{"RequestAnswer":{"gap_notes":["session s did not answer: timed out"],"request_result":{"Ok":{"Sessions":{"session_overviews":[],"unasked_session_count":1,"unread_path_count":0}}}}}"#,
        ),
        (
            RemoteServerFrame::RequestAnswer {
                gap_notes: Vec::new(),
                request_result: Ok(Box::new(RemoteRequestAnswer::PaneListeningPorts {
                    ports: vec![3000, 5173],
                })),
            },
            r#"{"RequestAnswer":{"gap_notes":[],"request_result":{"Ok":{"PaneListeningPorts":{"ports":[3000,5173]}}}}}"#,
        ),
        (
            RemoteServerFrame::RequestAnswer {
                gap_notes: Vec::new(),
                request_result: Ok(Box::new(RemoteRequestAnswer::SessionEnded(
                    SessionEndReport::Quit {
                        stopped_process_count: 2,
                    },
                ))),
            },
            r#"{"RequestAnswer":{"gap_notes":[],"request_result":{"Ok":{"SessionEnded":{"Quit":{"stopped_process_count":2}}}}}}"#,
        ),
        (
            RemoteServerFrame::RequestAnswer {
                gap_notes: Vec::new(),
                request_result: Ok(Box::new(RemoteRequestAnswer::ServerVersions(
                    ServerVersionReport {
                        server_version_rows: vec![ServerVersionRow {
                            server_kind: ServerKind::Router,
                            session_id: None,
                            build: ServerBuild::Running {
                                version: "0.8.0".to_string(),
                            },
                        }],
                        unlisted_session_count: 0,
                        unread_path_count: 0,
                        gap_notes: Vec::new(),
                    },
                ))),
            },
            r#"{"RequestAnswer":{"gap_notes":[],"request_result":{"Ok":{"ServerVersions":{"server_version_rows":[{"server_kind":"Router","session_id":null,"build":{"Running":{"version":"0.8.0"}}}],"unlisted_session_count":0,"unread_path_count":0,"gap_notes":[]}}}}}"#,
        ),
        (
            RemoteServerFrame::RequestAnswer {
                gap_notes: Vec::new(),
                request_result: Err(RemoteRequestFailure {
                    exit_code: CliExitCode::SessionNotFound,
                    message: "session ghost is not running".to_string(),
                }),
            },
            r#"{"RequestAnswer":{"gap_notes":[],"request_result":{"Err":{"exit_code":"SessionNotFound","message":"session ghost is not running"}}}}"#,
        ),
    ] {
        assert_eq!(
            serde_json::to_string(&frame).expect("a server frame encodes"),
            expected_frame_json
        );
        assert_eq!(
            serde_json::from_str::<RemoteServerFrame>(expected_frame_json)
                .expect("the bytes read back"),
            frame
        );
    }
}

#[test]
fn a_collected_invite_travels_as_the_text_of_its_code_and_prints_no_secret() {
    let frame = RemoteServerFrame::InviteCollected {
        invite_code: build_test_invite_code(),
    };
    let expected_frame_json = format!(
        r#"{{"InviteCollected":{{"invite_code":"{}"}}}}"#,
        build_test_invite_code()
            .format_invite_code()
            .expect("the code is written")
    );

    assert_eq!(
        serde_json::to_string(&frame).expect("a server frame encodes"),
        expected_frame_json
    );
    assert_eq!(
        serde_json::from_str::<RemoteServerFrame>(&expected_frame_json)
            .expect("the bytes read back"),
        frame
    );
    assert!(!format!("{frame:?}").contains(&"cd".repeat(32)));
}

#[test]
fn a_field_a_struct_variant_does_not_know_is_ignored() {
    let frame_payload_bytes =
        br#"{"Attach":{"session_selector":{"SessionName":"quiet-lake"},"extra":1}}"#;

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(build_length_prefixed_payload(frame_payload_bytes));

    assert_eq!(
        frame_read_result.expect("a field this build does not know is ignored"),
        RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionName("quiet-lake".to_string()),
            link_timeout_ms: None,
        }
    );
    assert_eq!(consumed_byte_count, frame_payload_bytes.len() as u64 + 4);
}

#[test]
fn an_attach_with_no_link_timeout_reads_as_naming_none() {
    let frame_payload_bytes = br#"{"Attach":{"session_selector":{"SessionName":"quiet-lake"}}}"#;

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(build_length_prefixed_payload(frame_payload_bytes));

    assert_eq!(
        frame_read_result.expect("an Attach with no link timeout reads"),
        RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionName("quiet-lake".to_string()),
            link_timeout_ms: None,
        }
    );
    assert_eq!(consumed_byte_count, frame_payload_bytes.len() as u64 + 4);
}

#[test]
fn a_link_timeout_that_is_not_a_u32_is_a_malformed_frame() {
    for (frame_payload_bytes, expected_malformed_detail) in [
        (
            &br#"{"Attach":{"session_selector":{"SessionName":"quiet-lake"},"link_timeout_ms":-1}}"#[..],
            "invalid value: integer `-1`, expected u32 at line 1 column 79",
        ),
        (
            &br#"{"Attach":{"session_selector":{"SessionName":"quiet-lake"},"link_timeout_ms":4294967296}}"#[..],
            "invalid value: integer `4294967296`, expected u32 at line 1 column 87",
        ),
        (
            &br#"{"Attach":{"session_selector":{"SessionName":"quiet-lake"},"link_timeout_ms":"30000"}}"#[..],
            "invalid type: string \"30000\", expected u32 at line 1 column 84",
        ),
    ] {
        let (frame_read_result, consumed_byte_count) =
            read_one_remote_client_frame(build_length_prefixed_payload(frame_payload_bytes));

        assert_eq!(
            get_malformed_detail(frame_read_result),
            expected_malformed_detail
        );
        assert_eq!(consumed_byte_count, frame_payload_bytes.len() as u64 + 4);
    }
}

#[test]
fn a_misspelled_field_name_is_the_missing_field_it_displaced() {
    let frame_payload_bytes = br#"{"Attach":{"sesion":{"SessionName":"quiet-lake"}}}"#;

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(build_length_prefixed_payload(frame_payload_bytes));

    assert_eq!(
        get_malformed_detail(frame_read_result),
        "missing field `session_selector` at line 1 column 49"
    );
    assert_eq!(consumed_byte_count, frame_payload_bytes.len() as u64 + 4);
}

#[test]
fn a_hello_missing_its_secret_is_a_malformed_frame() {
    let frame_payload_bytes = br#"{"Hello":{"minimum_remote_version":2,"maximum_remote_version":2,"minimum_protocol_version":4,"maximum_protocol_version":4}}"#;

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(build_length_prefixed_payload(frame_payload_bytes));

    assert_eq!(
        get_malformed_detail(frame_read_result),
        "missing field `connection_token` at line 1 column 122"
    );
    assert_eq!(consumed_byte_count, frame_payload_bytes.len() as u64 + 4);
}

#[test]
fn a_server_frame_or_row_carrying_an_unknown_field_still_decodes() {
    let welcome_frame = serde_json::from_str::<RemoteServerFrame>(
        r#"{"Welcome":{"remote_protocol_version":2,"access_term":null,"extra":1}}"#,
    )
    .expect("an unknown field on a server frame is ignored");
    assert_eq!(
        welcome_frame,
        RemoteServerFrame::Welcome {
            remote_protocol_version: 2,
            access_term: None,
        }
    );

    let remote_session_row = serde_json::from_str::<RemoteSessionRow>(
        r#"{"session_id":"00000000-0000-0000-0000-000000000001","session_name":"quiet-lake","extra":1}"#,
    )
    .expect("an unknown field on a session row is ignored");
    assert_eq!(
        remote_session_row,
        RemoteSessionRow {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            session_name: "quiet-lake".to_string(),
            started_by: None,
        }
    );

    let missing_field_error = serde_json::from_str::<RemoteSessionRow>(
        r#"{"session_id":"00000000-0000-0000-0000-000000000001","nme":"quiet-lake"}"#,
    )
    .expect_err("a misspelled name leaves the field it displaced missing");
    assert_eq!(
        missing_field_error.to_string(),
        "missing field `session_name` at line 1 column 72"
    );
}

/// The server frame of koshi 0.5.0: its `Refused` carries `message` alone.
#[derive(Debug, PartialEq, Eq, Deserialize)]
enum PreviousReleaseRemoteServerFrame {
    Refused { message: String },
}

#[test]
fn a_refusal_naming_the_settled_version_reads_as_its_sentence_in_the_koshi_0_5_0_frame() {
    let previous_release_frame = serde_json::from_str::<PreviousReleaseRemoteServerFrame>(
        r#"{"Refused":{"message":"this server did not admit the connection","remote_protocol_version":2}}"#,
    )
    .expect("koshi 0.5.0 ignores the settled version");

    assert_eq!(
        previous_release_frame,
        PreviousReleaseRemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
        }
    );
}

#[test]
fn a_length_prefix_one_byte_short_of_the_payload_is_a_malformed_frame_read_to_that_length() {
    let mut framed_remote_client_bytes = build_framed_remote_client_frame(&build_hello_frame());
    let claimed_frame_payload_byte_count = (framed_remote_client_bytes.len() - 4) as u32 - 1;
    framed_remote_client_bytes[..4]
        .copy_from_slice(&claimed_frame_payload_byte_count.to_be_bytes());

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(framed_remote_client_bytes);

    assert_eq!(
        get_malformed_detail(frame_read_result),
        format!("EOF while parsing an object at line 1 column {claimed_frame_payload_byte_count}")
    );
    assert_eq!(
        consumed_byte_count,
        u64::from(claimed_frame_payload_byte_count) + 4
    );
}

#[test]
fn a_length_prefix_one_byte_past_the_payload_is_a_disconnect() {
    let mut framed_remote_client_bytes = build_framed_remote_client_frame(&build_hello_frame());
    let claimed_frame_payload_byte_count = (framed_remote_client_bytes.len() - 4) as u32 + 1;
    framed_remote_client_bytes[..4]
        .copy_from_slice(&claimed_frame_payload_byte_count.to_be_bytes());

    let (frame_read_result, _) = read_one_remote_client_frame(framed_remote_client_bytes);

    let Err(IpcError::Disconnected) = frame_read_result else {
        panic!(
            "a frame payload that never arrives whole is a disconnect, got {frame_read_result:?}"
        );
    };
}

#[test]
fn a_zero_length_prefix_is_a_malformed_frame_that_consumed_only_the_prefix() {
    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(build_length_prefixed_payload(b""));

    assert_eq!(
        get_malformed_detail(frame_read_result),
        "EOF while parsing a value at line 1 column 0"
    );
    assert_eq!(consumed_byte_count, 4);
}

#[test]
fn a_length_prefix_exactly_at_the_cap_is_read_and_not_refused_as_too_large() {
    let frame_length_prefix_bytes = MAX_FRAME_BYTE_COUNT.to_be_bytes().to_vec();

    let (frame_read_result, _) = read_one_remote_client_frame(frame_length_prefix_bytes);

    let Err(IpcError::Disconnected) = frame_read_result else {
        panic!("a prefix at the cap reads its frame payload, got {frame_read_result:?}");
    };
}

#[test]
fn a_length_prefix_one_past_the_cap_is_refused_as_too_large() {
    let frame_length_prefix_bytes = (MAX_FRAME_BYTE_COUNT + 1).to_be_bytes().to_vec();

    let (frame_read_result, consumed_byte_count) =
        read_one_remote_client_frame(frame_length_prefix_bytes);

    let Err(IpcError::FrameTooLarge {
        frame_byte_count,
        maximum_frame_byte_count,
    }) = frame_read_result
    else {
        panic!("a prefix one past the cap is refused, got {frame_read_result:?}");
    };
    assert_eq!(frame_byte_count, u64::from(MAX_FRAME_BYTE_COUNT) + 1);
    assert_eq!(maximum_frame_byte_count, MAX_FRAME_BYTE_COUNT);
    assert_eq!(consumed_byte_count, 4);
}

#[test]
fn the_largest_hello_a_generated_secret_makes_fits_the_pre_admission_cap() {
    let largest_hello_frame = RemoteClientFrame::Hello {
        minimum_remote_version: u32::MAX,
        maximum_remote_version: u32::MAX,
        minimum_protocol_version: u32::MAX,
        maximum_protocol_version: u32::MAX,
        connection_token: ConnectionToken::from_secret("7f".repeat(32)),
    };

    let largest_hello_payload_byte_count =
        build_framed_remote_client_frame(&largest_hello_frame).len() as u32 - 4;

    assert_eq!(largest_hello_payload_byte_count, 245);
    assert!(
        largest_hello_payload_byte_count < REMOTE_HELLO_MAX_BYTE_COUNT,
        "the largest hello of {largest_hello_payload_byte_count} bytes fits the {REMOTE_HELLO_MAX_BYTE_COUNT}-byte cap"
    );
}

#[test]
fn a_forward_hello_with_256_stream_counts_fits_the_hello_cap() {
    let largest_forward_hello_frame = RemoteClientFrame::ForwardHello {
        minimum_remote_version: u32::MAX,
        maximum_remote_version: u32::MAX,
        forward_credential: ForwardCredential::GrantSecret(ConnectionToken::from_secret(
            "7f".repeat(32),
        )),
        forward_return: Some(ForwardReturn {
            forward_resume_token: ConnectionToken::from_secret("7f".repeat(32)),
            stream_resume: StreamResume {
                stream_resume_counts: (0..256)
                    .map(|stream_index| StreamResumeCount {
                        stream_id: u32::MAX - stream_index,
                        written_byte_count: u64::MAX - u64::from(stream_index),
                        received_byte_count: u64::MAX - u64::from(stream_index),
                        is_open: false,
                    })
                    .collect(),
                highest_seen_peer_stream_id: u32::MAX,
            },
        }),
    };

    let largest_forward_hello_payload_byte_count =
        build_framed_remote_client_frame(&largest_forward_hello_frame).len() as u32 - 4;

    assert_eq!(largest_forward_hello_payload_byte_count, 32643);
    assert!(
        largest_forward_hello_payload_byte_count < REMOTE_HELLO_MAX_BYTE_COUNT,
        "the largest forward hello of {largest_forward_hello_payload_byte_count} bytes fits the {REMOTE_HELLO_MAX_BYTE_COUNT}-byte cap"
    );
}
