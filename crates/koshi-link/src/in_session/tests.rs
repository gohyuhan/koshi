//! Unit tests for in-session environment detection.

use super::*;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

const SESSION_UUID: &str = "0192f0c1-0000-7000-8000-000000000001";
pub(crate) const CLIENT_UUID: &str = "0192f0c1-0000-7000-8000-000000000002";
const PANE_UUID: &str = "0192f0c1-0000-7000-8000-000000000003";

/// Build a lookup over a fixed variable map.
pub(crate) fn build_environment_lookup(
    environment_variables: &[(&str, &str)],
) -> impl Fn(&str) -> Option<String> {
    let environment_variable_by_name: BTreeMap<String, String> = environment_variables
        .iter()
        .map(|(environment_variable_name, environment_variable_text)| {
            (
                environment_variable_name.to_string(),
                environment_variable_text.to_string(),
            )
        })
        .collect();
    move |environment_variable_name| {
        environment_variable_by_name
            .get(environment_variable_name)
            .cloned()
    }
}

/// The full injected environment yields the full identity.
#[test]
fn full_environment_builds_the_full_identity() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[
            ("KOSHI", "1"),
            (
                "KOSHI_SESSION_ID",
                "session-0192f0c1-0000-7000-8000-000000000001",
            ),
            (
                "KOSHI_CLIENT_ID",
                "client-0192f0c1-0000-7000-8000-000000000002",
            ),
            ("KOSHI_PANE_ID", "pane-0192f0c1-0000-7000-8000-000000000003"),
        ]))
        .expect("full environment parses");
    assert_eq!(
        in_session_context,
        Some(InSessionContext {
            session_id: SessionId::from_uuid(SESSION_UUID.parse().expect("uuid")),
            client_id: Some(ClientId::from_uuid(CLIENT_UUID.parse().expect("uuid"))),
            pane_id: PaneId::from_uuid(PANE_UUID.parse().expect("uuid")),
        })
    );
}

/// No `KOSHI` marker is external mode, even when other `KOSHI_*` variables
/// linger in the environment.
#[test]
fn absent_marker_is_external_mode() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[(
            "KOSHI_SESSION_ID",
            "session-0192f0c1-0000-7000-8000-000000000001",
        )]))
        .expect("no marker parses");
    assert_eq!(in_session_context, None);
}

/// Presence of `KOSHI` is the marker: any value, including empty, claims
/// in-session identity and requires the rest of the variables.
#[test]
fn empty_marker_still_claims_in_session_identity() {
    let in_session_error =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[("KOSHI", "")]))
            .expect_err("marker without identity is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI` is set but `KOSHI_SESSION_ID` is missing"
    );
}

/// A missing required session id is rejected, not treated as external mode.
#[test]
fn missing_session_id_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_PANE_ID", "pane-0192f0c1-0000-7000-8000-000000000003"),
    ]))
    .expect_err("missing session id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI` is set but `KOSHI_SESSION_ID` is missing"
    );
}

/// A missing required pane id is rejected.
#[test]
fn missing_pane_id_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        (
            "KOSHI_SESSION_ID",
            "session-0192f0c1-0000-7000-8000-000000000001",
        ),
    ]))
    .expect_err("missing pane id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI` is set but `KOSHI_PANE_ID` is missing"
    );
}

/// A malformed session id names the variable and the offending value.
#[test]
fn malformed_session_id_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", "garbage"),
        ("KOSHI_PANE_ID", "pane-0192f0c1-0000-7000-8000-000000000003"),
    ]))
    .expect_err("malformed session id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_SESSION_ID` is `garbage`: \
         expected `session-<uuid>` or a bare UUID"
    );
}

/// An id carrying the wrong entity prefix does not strip, so it is rejected.
#[test]
fn wrong_prefix_on_pane_id_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        (
            "KOSHI_SESSION_ID",
            "session-0192f0c1-0000-7000-8000-000000000001",
        ),
        (
            "KOSHI_PANE_ID",
            "session-0192f0c1-0000-7000-8000-000000000003",
        ),
    ]))
    .expect_err("wrong-prefix pane id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_PANE_ID` is \
         `session-0192f0c1-0000-7000-8000-000000000003`: \
         expected `pane-<uuid>` or a bare UUID"
    );
}

/// The optional client id may be absent; the identity still builds.
#[test]
fn absent_client_id_is_allowed() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[
            ("KOSHI", "1"),
            (
                "KOSHI_SESSION_ID",
                "session-0192f0c1-0000-7000-8000-000000000001",
            ),
            ("KOSHI_PANE_ID", "pane-0192f0c1-0000-7000-8000-000000000003"),
        ]))
        .expect("absent client id parses")
        .expect("in-session");
    assert_eq!(in_session_context.client_id, None);
}

/// A client id that is present but malformed is rejected, never dropped.
#[test]
fn malformed_client_id_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        (
            "KOSHI_SESSION_ID",
            "session-0192f0c1-0000-7000-8000-000000000001",
        ),
        ("KOSHI_CLIENT_ID", "client-not-a-uuid"),
        ("KOSHI_PANE_ID", "pane-0192f0c1-0000-7000-8000-000000000003"),
    ]))
    .expect_err("malformed client id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_CLIENT_ID` is `client-not-a-uuid`: \
         expected `client-<uuid>` or a bare UUID"
    );
}

/// Bare UUID values without the entity prefix are accepted.
#[test]
fn bare_uuid_identifiers_are_accepted() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[
            ("KOSHI", "1"),
            ("KOSHI_SESSION_ID", SESSION_UUID),
            ("KOSHI_PANE_ID", PANE_UUID),
        ]))
        .expect("bare uuids parse")
        .expect("in-session");
    assert_eq!(
        in_session_context.session_id,
        SessionId::from_uuid(SESSION_UUID.parse().expect("uuid"))
    );
    assert_eq!(
        in_session_context.pane_id,
        PaneId::from_uuid(PANE_UUID.parse().expect("uuid"))
    );
}

/// A bare UUID in the optional client id is accepted, same as a prefixed one.
#[test]
fn a_bare_uuid_client_id_is_accepted() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[
            ("KOSHI", "1"),
            ("KOSHI_SESSION_ID", SESSION_UUID),
            ("KOSHI_CLIENT_ID", CLIENT_UUID),
            ("KOSHI_PANE_ID", PANE_UUID),
        ]))
        .expect("bare uuids parse")
        .expect("in-session");
    assert_eq!(
        in_session_context.client_id,
        Some(ClientId::from_uuid(CLIENT_UUID.parse().expect("uuid")))
    );
}

/// A required variable that is present but empty is malformed, not missing:
/// the message names the value, not the absence.
#[test]
fn an_empty_session_id_is_rejected_as_malformed() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", ""),
        ("KOSHI_PANE_ID", PANE_UUID),
    ]))
    .expect_err("an empty session id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_SESSION_ID` is ``: \
         expected `session-<uuid>` or a bare UUID"
    );
}

/// An empty client id is present-but-malformed, never read as absent.
#[test]
fn an_empty_client_id_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", SESSION_UUID),
        ("KOSHI_CLIENT_ID", ""),
        ("KOSHI_PANE_ID", PANE_UUID),
    ]))
    .expect_err("an empty client id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_CLIENT_ID` is ``: \
         expected `client-<uuid>` or a bare UUID"
    );
}

/// With both the session id malformed and the pane id missing, the session id
/// is the one reported.
#[test]
fn the_session_id_is_reported_before_the_missing_pane_id() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", "garbage"),
    ]))
    .expect_err("the session id is rejected first");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_SESSION_ID` is `garbage`: \
         expected `session-<uuid>` or a bare UUID"
    );
}

/// With both the client id malformed and the pane id missing, the client id is
/// the one reported.
#[test]
fn the_client_id_is_reported_before_the_missing_pane_id() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", SESSION_UUID),
        ("KOSHI_CLIENT_ID", "garbage"),
    ]))
    .expect_err("the client id is rejected first");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_CLIENT_ID` is `garbage`: \
         expected `client-<uuid>` or a bare UUID"
    );
}

/// Upper-case hex digits and a UUID written without hyphens both read as the
/// same id.
#[test]
fn upper_case_and_unhyphenated_uuids_are_accepted() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[
            ("KOSHI", "1"),
            (
                "KOSHI_SESSION_ID",
                "session-0192F0C1-0000-7000-8000-000000000001",
            ),
            ("KOSHI_PANE_ID", "pane-0192f0c1000070008000000000000003"),
        ]))
        .expect("upper-case and unhyphenated uuids parse")
        .expect("in-session");
    assert_eq!(
        in_session_context.session_id,
        SessionId::from_uuid(SESSION_UUID.parse().expect("uuid"))
    );
    assert_eq!(
        in_session_context.pane_id,
        PaneId::from_uuid(PANE_UUID.parse().expect("uuid"))
    );
}

/// A pane id with a leading space is not trimmed, so it is rejected and echoed
/// with the space.
#[test]
fn a_pane_id_with_a_leading_space_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", SESSION_UUID),
        (
            "KOSHI_PANE_ID",
            " pane-0192f0c1-0000-7000-8000-000000000003",
        ),
    ]))
    .expect_err("a padded pane id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_PANE_ID` is \
         ` pane-0192f0c1-0000-7000-8000-000000000003`: \
         expected `pane-<uuid>` or a bare UUID"
    );
}

/// The entity prefix only strips with its `-` separator, so an id that runs
/// the prefix into the UUID is rejected.
#[test]
fn a_prefix_without_its_separator_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        (
            "KOSHI_SESSION_ID",
            "session0192f0c1-0000-7000-8000-000000000001",
        ),
        ("KOSHI_PANE_ID", PANE_UUID),
    ]))
    .expect_err("a prefix with no separator is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_SESSION_ID` is \
         `session0192f0c1-0000-7000-8000-000000000001`: \
         expected `session-<uuid>` or a bare UUID"
    );
}

/// The entity prefix strips once, so a value carrying it twice is rejected.
#[test]
fn a_doubled_entity_prefix_is_rejected() {
    let in_session_error = InSessionContext::from_environment_lookup(build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", SESSION_UUID),
        (
            "KOSHI_PANE_ID",
            "pane-pane-0192f0c1-0000-7000-8000-000000000003",
        ),
    ]))
    .expect_err("a doubled prefix is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_PANE_ID` is \
         `pane-pane-0192f0c1-0000-7000-8000-000000000003`: \
         expected `pane-<uuid>` or a bare UUID"
    );
}

/// Each variable is read once, in this order: the marker, the session, the
/// client, then the pane.
#[test]
fn each_variable_is_read_once_and_in_order() {
    let environment_variables = build_environment_lookup(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", SESSION_UUID),
        ("KOSHI_CLIENT_ID", CLIENT_UUID),
        ("KOSHI_PANE_ID", PANE_UUID),
    ]);
    let environment_variable_reads = RefCell::new(Vec::new());
    InSessionContext::from_environment_lookup(|environment_variable_name| {
        environment_variable_reads
            .borrow_mut()
            .push(environment_variable_name.to_string());
        environment_variables(environment_variable_name)
    })
    .expect("full environment parses")
    .expect("in-session");
    assert_eq!(
        environment_variable_reads.into_inner(),
        [
            "KOSHI",
            "KOSHI_SESSION_ID",
            "KOSHI_CLIENT_ID",
            "KOSHI_PANE_ID"
        ]
    );
}

/// A malformed session id ends the read: the client and pane variables are
/// never looked up.
#[test]
fn a_malformed_session_id_stops_before_the_client_and_pane_are_read() {
    let environment_variables =
        build_environment_lookup(&[("KOSHI", "1"), ("KOSHI_SESSION_ID", "garbage")]);
    let environment_variable_reads = RefCell::new(Vec::new());
    let in_session_error = InSessionContext::from_environment_lookup(|environment_variable_name| {
        environment_variable_reads
            .borrow_mut()
            .push(environment_variable_name.to_string());
        environment_variables(environment_variable_name)
    })
    .expect_err("the session id is rejected");
    assert_eq!(
        in_session_error.to_string(),
        "broken in-session environment: `KOSHI_SESSION_ID` is `garbage`: \
         expected `session-<uuid>` or a bare UUID"
    );
    assert_eq!(
        environment_variable_reads.into_inner(),
        ["KOSHI", "KOSHI_SESSION_ID"]
    );
}

/// The marker's value is never inspected: `KOSHI=0` claims in-session identity
/// exactly as `KOSHI=1` does.
#[test]
fn a_marker_holding_zero_still_claims_in_session_identity() {
    let in_session_context =
        InSessionContext::from_environment_lookup(build_environment_lookup(&[
            ("KOSHI", "0"),
            ("KOSHI_SESSION_ID", SESSION_UUID),
            ("KOSHI_PANE_ID", PANE_UUID),
        ]))
        .expect("the marker's value is not inspected");
    assert_eq!(
        in_session_context,
        Some(InSessionContext {
            session_id: SessionId::from_uuid(SESSION_UUID.parse().expect("uuid")),
            client_id: None,
            pane_id: PaneId::from_uuid(PANE_UUID.parse().expect("uuid")),
        })
    );
}

/// A pane's environment loses what koshi added for that pane, and keeps every
/// other variable.
#[test]
fn remove_pane_variables_drops_what_the_pane_added_and_keeps_the_rest() {
    let runtime_directory = Path::new("/tmp/koshi-1000");
    let session_id = SessionId::from_uuid(Uuid::from_u128(1));
    let viewer_socket_path =
        compute_viewer_socket_environment_value(runtime_directory, session_id, "SSH_AUTH_SOCK")
            .expect("the socket path fits");
    #[cfg(unix)]
    let viewer_tool_directory =
        koshi_ipc::endpoint::resolve_viewer_tool_directory_path(runtime_directory, session_id)
            .display()
            .to_string();
    #[cfg(unix)]
    let pane_path = format!("{viewer_tool_directory}:/usr/bin:/bin");
    #[cfg(not(unix))]
    let pane_path = "C:\\Windows".to_string();
    let variables = |pairs: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    };
    let session_text = session_id.to_string();
    let mut pane_variables = variables(&[
        ("KOSHI", "1"),
        ("KOSHI_SESSION_ID", &session_text),
        ("KOSHI_PANE_ID", "pane-00000000-0000-0000-0000-000000000002"),
        (
            "KOSHI_CLIENT_ID",
            "client-00000000-0000-0000-0000-000000000003",
        ),
        ("KOSHI_SOCKET", "/tmp/koshi-1000/session.sock"),
        ("KOSHI_REJOIN_TOKEN", "secret"),
        ("KOSHI_RUNTIME_DIR", "/tmp/koshi-1000"),
        ("SSH_AUTH_SOCK", &viewer_socket_path),
        ("PATH", &pane_path),
        ("EDITOR", "vim"),
    ]);
    #[cfg(unix)]
    pane_variables.push((
        "BROWSER".into(),
        format!("{viewer_tool_directory}/xdg-open").into(),
    ));

    let kept_variables = remove_pane_variables(pane_variables.drain(..), runtime_directory);

    #[cfg(unix)]
    let kept_path = "/usr/bin:/bin";
    #[cfg(not(unix))]
    let kept_path = "C:\\Windows";
    assert_eq!(
        kept_variables,
        variables(&[
            ("KOSHI_RUNTIME_DIR", "/tmp/koshi-1000"),
            ("PATH", kept_path),
            ("EDITOR", "vim"),
        ])
    );
}

#[test]
fn remove_pane_variables_keeps_an_environment_from_outside_a_pane() {
    let outside_variables = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("BROWSER"), OsString::from("firefox")),
        (
            OsString::from("SSH_AUTH_SOCK"),
            OsString::from("/tmp/agent"),
        ),
    ];

    assert_eq!(
        remove_pane_variables(outside_variables.clone(), Path::new("/tmp/koshi-1000")),
        outside_variables
    );
}
