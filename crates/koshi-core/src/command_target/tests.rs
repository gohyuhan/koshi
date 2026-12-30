//! Tests for reading the target of `koshi detach` and for how a session is
//! named back to the person who typed it.

use uuid::uuid;

use super::*;

#[test]
fn a_detach_target_reads_as_the_client_or_the_session_its_text_names() {
    let target_uuid = uuid!("019bb2ba-0001-7000-8000-000000000001");
    let uuid_text = "019bb2ba-0001-7000-8000-000000000001";
    for (target_text, expected_target) in [
        (
            format!("client-{uuid_text}"),
            DetachTarget::Client(ClientId::from_uuid(target_uuid)),
        ),
        (
            format!("session-{uuid_text}"),
            DetachTarget::SoleClientOf(SessionReference::SessionId(SessionId::from_uuid(
                target_uuid,
            ))),
        ),
        (
            format!("1001/session-{uuid_text}"),
            DetachTarget::SoleClientOf(SessionReference::OwnedSessionId(OwnedSessionId {
                owner_user_id: 1001,
                session_id: SessionId::from_uuid(target_uuid),
            })),
        ),
        (uuid_text.to_string(), DetachTarget::BareUuid(target_uuid)),
        (
            "quiet-lake".to_string(),
            DetachTarget::SoleClientOf(SessionReference::SessionName("quiet-lake".to_string())),
        ),
        (
            "client-side".to_string(),
            DetachTarget::SoleClientOf(SessionReference::SessionName("client-side".to_string())),
        ),
    ] {
        assert_eq!(
            DetachTarget::from_target_text(&target_text),
            Ok(expected_target),
            "{target_text}"
        );
    }
}

#[test]
fn a_detach_target_with_any_other_slash_is_refused() {
    assert_eq!(
        DetachTarget::from_target_text("1001/work"),
        Err("expected `<user id>/session-<uuid>`, such as `1001/session-<uuid>`".to_string())
    );
}

#[test]
fn a_session_reference_prints_as_it_was_typed() {
    let session_id = SessionId::from_uuid(uuid!("019bb2ba-0001-7000-8000-000000000001"));
    for (session_reference, expected_text) in [
        (
            SessionReference::SessionId(session_id),
            "session-019bb2ba-0001-7000-8000-000000000001",
        ),
        (
            SessionReference::OwnedSessionId(OwnedSessionId {
                owner_user_id: 1001,
                session_id,
            }),
            "1001/session-019bb2ba-0001-7000-8000-000000000001",
        ),
        (SessionReference::SessionName("work".to_string()), "work"),
    ] {
        assert_eq!(session_reference.to_string(), expected_text);
    }
}
