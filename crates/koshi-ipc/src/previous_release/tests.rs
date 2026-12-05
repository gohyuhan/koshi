//! The bytes this build sends a session of koshi 0.2.0 to 0.4.0, and the
//! answers such a session sends back, pinned word for word.

use super::*;

/// `answer_json` parsed as one answer of koshi 0.2.0 to 0.4.0.
fn parse_previous_release_answer(answer_json: &str) -> PreviousReleaseAnswer {
    serde_json::from_str(answer_json).expect("the answer parses")
}

#[test]
fn the_hello_travels_in_the_envelope_of_koshi_0_4_0_with_versions_2_to_3() {
    let hello_request = PreviousReleaseRequest {
        request_id: 1,
        request_kind: PreviousReleaseRequestKind::build_hello_request(
            ConnectionToken::from_secret("k7QxSecret"),
        ),
    };

    assert_eq!(
        serde_json::to_string(&hello_request).expect("the request serializes"),
        r#"{"request_id":1,"kind":{"Hello":{"min_protocol_version":2,"max_protocol_version":3,"token":"k7QxSecret"}}}"#
    );
}

#[test]
fn the_hello_of_koshi_0_6_0_travels_in_the_current_envelope_with_is_remote() {
    let hello_request = crate::wire::Envelope {
        request_id: 3,
        request_kind: PreviousReleaseHelloRequestKind::build_hello_request(
            ConnectionToken::from_secret("k7QxSecret"),
        ),
    };

    assert_eq!(
        serde_json::to_string(&hello_request).expect("the request serializes"),
        r#"{"request_id":3,"request_kind":{"Hello":{"minimum_protocol_version":6,"maximum_protocol_version":6,"connection_token":"k7QxSecret","is_remote":false}}}"#
    );
}

/// The request envelope of koshi 0.6.0, copied field for field from its
/// `crates/koshi-ipc/src/wire.rs`: `request_id` and `request_kind`, no other
/// field accepted.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KoshiZeroSixEnvelope {
    request_id: u64,
    request_kind: KoshiZeroSixRequestKind,
}

/// The request kinds of koshi 0.6.0, copied field for field from its
/// `crates/koshi-ipc/src/protocol.rs`: `Hello` carries four fields, none
/// defaulted, and an unknown field is ignored.
#[derive(Deserialize)]
enum KoshiZeroSixRequestKind {
    Hello {
        minimum_protocol_version: u32,
        maximum_protocol_version: u32,
        connection_token: ConnectionToken,
        is_remote: bool,
    },
}

#[test]
fn the_hello_of_koshi_0_6_0_reads_as_koshi_0_6_0_reads_it() {
    let hello_json = serde_json::to_string(&crate::wire::Envelope {
        request_id: 3,
        request_kind: PreviousReleaseHelloRequestKind::build_hello_request(
            ConnectionToken::from_secret("k7QxSecret"),
        ),
    })
    .expect("the request serializes");

    let decoded: KoshiZeroSixEnvelope =
        serde_json::from_str(&hello_json).expect("koshi 0.6.0 decodes the Hello");
    assert_eq!(decoded.request_id, 3);
    let KoshiZeroSixRequestKind::Hello {
        minimum_protocol_version,
        maximum_protocol_version,
        connection_token,
        is_remote,
    } = decoded.request_kind;
    assert_eq!(minimum_protocol_version, 6);
    assert_eq!(maximum_protocol_version, 6);
    assert_eq!(connection_token, ConnectionToken::from_secret("k7QxSecret"));
    assert!(!is_remote);
}

#[test]
fn the_hello_this_build_sends_does_not_read_as_koshi_0_6_0_reads_it() {
    let hello_json = serde_json::to_string(&crate::protocol::IpcRequest {
        request_id: 1,
        request_kind: crate::protocol::IpcRequestKind::build_hello_request(
            ConnectionToken::from_secret("k7QxSecret"),
        ),
    })
    .expect("the request serializes");

    assert!(serde_json::from_str::<KoshiZeroSixEnvelope>(&hello_json).is_err());
}

#[test]
fn the_restart_travels_as_its_bare_name() {
    let restart_request = PreviousReleaseRequest {
        request_id: 2,
        request_kind: PreviousReleaseRequestKind::Restart,
    };

    assert_eq!(
        serde_json::to_string(&restart_request).expect("the request serializes"),
        r#"{"request_id":2,"kind":"Restart"}"#
    );
}

#[test]
fn the_hello_answer_of_koshi_0_4_0_reads_with_its_build() {
    assert_eq!(
        parse_previous_release_answer(
            r#"{"request_id":1,"result":{"Hello":{"protocol_version":3,"version":"0.4.0"}}}"#
        ),
        PreviousReleaseAnswer {
            answer_result: PreviousReleaseResult::Hello {
                build_version: "0.4.0".to_string(),
            },
        }
    );
}

#[test]
fn the_hello_answer_of_koshi_0_2_0_reads_with_an_empty_build() {
    assert_eq!(
        parse_previous_release_answer(
            r#"{"request_id":1,"result":{"Hello":{"protocol_version":2}}}"#
        ),
        PreviousReleaseAnswer {
            answer_result: PreviousReleaseResult::Hello {
                build_version: String::new(),
            },
        }
    );
}

#[test]
fn the_restart_answer_reads_as_restarting() {
    assert_eq!(
        parse_previous_release_answer(r#"{"request_id":2,"result":"Restarting"}"#),
        PreviousReleaseAnswer {
            answer_result: PreviousReleaseResult::Restarting,
        }
    );
}

#[test]
fn a_refusal_of_a_request_that_did_not_parse_reads_with_no_request_id() {
    assert_eq!(
        parse_previous_release_answer(
            r#"{"request_id":null,"result":{"Error":{"code":"malformed_request","message":"unknown field `request_kind`"}}}"#
        ),
        PreviousReleaseAnswer {
            answer_result: PreviousReleaseResult::Error(PreviousReleaseErrorPayload {
                code: PreviousReleaseErrorCode::MalformedRequest,
                message: "unknown field `request_kind`".to_string(),
            }),
        }
    );
}

#[test]
fn every_refusal_code_of_koshi_0_2_0_to_0_4_0_reads_as_its_variant() {
    let refusal_codes = [
        ("bad_token", PreviousReleaseErrorCode::BadToken),
        (
            "unsupported_version",
            PreviousReleaseErrorCode::UnsupportedVersion,
        ),
        (
            "unsupported_kind",
            PreviousReleaseErrorCode::UnsupportedKind,
        ),
        (
            "malformed_request",
            PreviousReleaseErrorCode::MalformedRequest,
        ),
        ("not_found", PreviousReleaseErrorCode::NotFound),
        ("hello_required", PreviousReleaseErrorCode::HelloRequired),
        ("other_users_off", PreviousReleaseErrorCode::OtherUsersOff),
        ("unknown", PreviousReleaseErrorCode::Unknown),
    ];

    for (wire_code, expected_error_code) in refusal_codes {
        let refusal_answer = parse_previous_release_answer(&format!(
            r#"{{"request_id":2,"result":{{"Error":{{"code":"{wire_code}","message":"refused"}}}}}}"#
        ));

        assert_eq!(
            refusal_answer,
            PreviousReleaseAnswer {
                answer_result: PreviousReleaseResult::Error(PreviousReleaseErrorPayload {
                    code: expected_error_code,
                    message: "refused".to_string(),
                }),
            },
            "{wire_code}"
        );
    }
}
