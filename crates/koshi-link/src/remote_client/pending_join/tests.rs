//! Tests for the texts a person reads when a join is refused, and for a join
//! that no server answers.

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{PendingInvite, ServerAddresses};

use super::*;

/// A server at `127.0.0.1:1`, which refuses every connection, that a join
/// saved as `desk`.
fn build_waiting_server(certificate_fingerprint: Option<String>) -> (SavedServer, PendingJoin) {
    let pending_join = PendingJoin {
        newest_invite: PendingInvite {
            invite_secret: ConnectionToken::from_secret("the one-time secret"),
            invite_addresses: Vec::new(),
        },
        earlier_invites: Vec::new(),
        granted_token: ConnectionToken::from_secret("the lasting secret"),
    };
    let saved_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:1".to_string()),
        last_reached_address: None,
        connection_token: pending_join.granted_token.clone(),
        certificate_fingerprint,
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: Some(pending_join.clone()),
    };
    (saved_server, pending_join)
}

#[test]
fn each_refusal_of_a_join_names_the_cause_and_the_next_step() {
    for (invite_refusal, expected_text) in [
        (
            InviteRefusal::UnknownCode,
            "desk does not know this code; run `koshi invite` on desk again",
        ),
        (
            InviteRefusal::CodeEnded,
            "this code ended; run `koshi invite` on desk again",
        ),
        (
            InviteRefusal::UsedByOtherDevice {
                device_name: "pho\u{1b}ne".to_string(),
            },
            "phone used this code; run `koshi invite` on desk again",
        ),
        (
            InviteRefusal::GrantEnded,
            "the access that this code gave has ended; run `koshi invite` on desk again",
        ),
        (
            InviteRefusal::EarlierGrantStands,
            "the access that this code gave has ended; run `koshi invite` on desk again",
        ),
        (
            InviteRefusal::JoinNotSaved,
            "desk could not save the access of this machine. The code still works for 10 \
             minutes after it was made: run `koshi join --invite` with it again",
        ),
    ] {
        let refusal = build_join_refusal(&invite_refusal, "desk");
        assert_eq!(refusal.to_string(), expected_text);
        assert_eq!(
            matches!(refusal, CliError::AccessRefused { .. }),
            invite_refusal != InviteRefusal::JoinNotSaved,
            "a new invite helps after every refusal but {invite_refusal:?}"
        );
    }
}

#[test]
fn a_join_no_address_answers_is_unanswered_and_can_be_sent_again() {
    let (saved_server, pending_join) = build_waiting_server(Some("ab".repeat(32)));

    let join_outcome = request_join(&saved_server, &pending_join, DIAL_TIMEOUT_DURATION);

    assert_eq!(join_outcome.invite_answers, Vec::new());
    let Some(JoinRequestError::Unanswered(DialError::Unreachable(CliError::IpcUnavailable {
        detail,
    }))) = join_outcome.join_error
    else {
        panic!("a closed port answers no join");
    };

    assert!(detail.contains("127.0.0.1:1"), "{detail}");
}

#[test]
fn a_waiting_join_of_a_server_with_no_fingerprint_is_not_dialled() {
    let (saved_server, pending_join) = build_waiting_server(None);

    let join_outcome = request_join(&saved_server, &pending_join, DIAL_TIMEOUT_DURATION);

    assert_eq!(join_outcome.invite_answers, Vec::new());
    let Some(JoinRequestError::Unanswered(DialError::Refused(CliError::InvalidArgs { detail }))) =
        join_outcome.join_error
    else {
        panic!("a server with no fingerprint is not dialled");
    };

    assert_eq!(
        detail,
        "desk holds no certificate fingerprint, so it is not dialled; run `koshi invite` on \
         that machine, then `koshi join --invite` on this one"
    );
}

#[test]
fn a_server_with_no_waiting_join_is_prepared_as_it_is_with_nothing_dialled() {
    let (waiting_server, _) = build_waiting_server(Some("ab".repeat(32)));
    let saved_server = SavedServer {
        pending_join: None,
        ..waiting_server
    };

    assert_eq!(
        prepare_saved_server(&saved_server, None).expect("nothing is asked"),
        saved_server
    );
}

#[test]
fn a_wait_ends_at_the_deadline_and_never_passes_its_longest_duration() {
    let longest_wait_duration = Duration::from_secs(10);
    let now = Instant::now();

    assert_eq!(
        compute_wait_until(None, longest_wait_duration),
        longest_wait_duration
    );
    assert_eq!(
        compute_wait_until(Some(now + Duration::from_secs(60)), longest_wait_duration),
        longest_wait_duration
    );
    assert_eq!(
        compute_wait_until(Some(now), longest_wait_duration),
        Duration::ZERO
    );
    let short_wait_duration =
        compute_wait_until(Some(now + Duration::from_secs(5)), longest_wait_duration);
    assert!(
        short_wait_duration <= Duration::from_secs(5),
        "{short_wait_duration:?}"
    );
}
