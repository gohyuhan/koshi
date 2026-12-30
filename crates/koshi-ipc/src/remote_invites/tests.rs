//! Tests for the invites in the token store: what a device gets for each state
//! an invite can be in, the name of the grant it gets, the grant it replaces, what
//! a Tailscale device collects, how long a record stays, and the stored shape.

use super::*;
use crate::remote_tokens::{AdmittedGrant, GrantPeriod};

/// When every invite in these tests is made, in seconds after the Unix epoch.
const CREATED_AT_SECONDS: u64 = 1_000;

/// The moment `elapsed_seconds` after the Unix epoch.
fn build_system_time_at_seconds(elapsed_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(elapsed_seconds)
}

/// Add one invite made at [`CREATED_AT_SECONDS`] that waits 10 minutes, and
/// give its secret.
fn add_test_invite(
    token_store: &mut TokenStore,
    invited_identity: Option<&str>,
    grant_lifetime_duration: Option<Duration>,
) -> ConnectionToken {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    token_store
        .add_invite(
            InviteRequest {
                invited_identity: invited_identity.map(str::to_string),
                scope: TokenScope::HostWide,
                grant_lifetime_duration,
                tailscale_node_id: None,
            },
            created_at,
            created_at + INVITE_LIFETIME_DURATION,
        )
        .expect("the store has room for the invite")
}

/// Add one invite for the Tailscale device `tailscale_node_id`, made at
/// `created_at`, that waits 10 minutes.
fn add_tailscale_invite(
    token_store: &mut TokenStore,
    tailscale_node_id: &str,
    created_at: SystemTime,
) -> ConnectionToken {
    token_store
        .add_invite(
            InviteRequest {
                invited_identity: Some("laptop".to_string()),
                scope: TokenScope::HostWide,
                grant_lifetime_duration: None,
                tailscale_node_id: Some(tailscale_node_id.to_string()),
            },
            created_at,
            created_at + INVITE_LIFETIME_DURATION,
        )
        .expect("the store has room for the invite")
}

/// The use of the invite `invite_secret` by `device_name`, which made the
/// lasting secret `granted_secret_text` and held none before.
fn build_redeem_request(
    invite_secret: &ConnectionToken,
    device_name: &str,
    granted_secret_text: &str,
) -> InviteRedeemRequest {
    InviteRedeemRequest {
        invite_secret: invite_secret.clone(),
        device_name: device_name.to_string(),
        granted_token_hash: hash_secret_text(granted_secret_text),
        previous_token_hash: None,
    }
}

/// The hash of the secret `secret_text`.
fn hash_secret_text(secret_text: &str) -> String {
    hash_connection_token(&ConnectionToken::from_secret(secret_text))
}

/// The outcome of a use that replaced no grant.
fn build_granted_outcome() -> InviteRedeemOutcome {
    InviteRedeemOutcome::Granted {
        replaced_token_hashes: Vec::new(),
    }
}

/// The identity of each grant of `token_store`, in store order.
fn list_identities(token_store: &TokenStore) -> Vec<&str> {
    token_store
        .token_records
        .iter()
        .map(|token_record| token_record.identity.as_str())
        .collect()
}

#[test]
fn a_waiting_invite_gives_the_device_a_grant_for_its_own_secret() {
    let mut token_store = TokenStore::new();
    let invite_secret = add_test_invite(&mut token_store, None, Some(Duration::from_secs(3_600)));
    let redeemed_at = build_system_time_at_seconds(CREATED_AT_SECONDS + 599);

    let redeem_outcome = token_store.redeem_invite(
        &build_redeem_request(&invite_secret, "laptop", "laptop-secret"),
        redeemed_at,
    );

    assert_eq!(redeem_outcome, Ok(build_granted_outcome()));
    assert_eq!(
        token_store.find_token_grant(&ConnectionToken::from_secret("laptop-secret"), redeemed_at),
        Some(AdmittedGrant {
            token_scope: TokenScope::HostWide,
            granted_identity: "laptop".to_string(),
            grant_period: GrantPeriod {
                issued_at: redeemed_at,
                expires_at: Some(redeemed_at + Duration::from_secs(3_600)),
            },
        })
    );
    assert_eq!(token_store.token_records[0].issued_at, redeemed_at);
    assert_eq!(
        token_store.find_token_grant(&invite_secret, redeemed_at),
        None,
        "the one-time secret opens no session"
    );
    assert_eq!(
        token_store.invite_records,
        vec![InviteRecord {
            secret_hash: hash_connection_token(&invite_secret),
            invited_identity: None,
            scope: TokenScope::HostWide,
            grant_lifetime_duration: Some(Duration::from_secs(3_600)),
            tailscale_node_id: None,
            expires_at: build_system_time_at_seconds(CREATED_AT_SECONDS + 600),
            redemption: Some(InviteRedemption {
                device_name: "laptop".to_string(),
                token_hash: hash_secret_text("laptop-secret"),
                redeemed_at,
            }),
        }]
    );
}

#[test]
fn a_session_invite_gives_a_grant_for_that_session_only() {
    let mut token_store = TokenStore::new();
    let session_scope = TokenScope::Session(koshi_core::ids::SessionId::new());
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let invite_secret = token_store
        .add_invite(
            InviteRequest {
                invited_identity: Some("bob".to_string()),
                scope: session_scope.clone(),
                grant_lifetime_duration: None,
                tailscale_node_id: None,
            },
            created_at,
            created_at + INVITE_LIFETIME_DURATION,
        )
        .expect("the store has room for the invite");

    token_store
        .redeem_invite(
            &build_redeem_request(&invite_secret, "laptop", "laptop-secret"),
            created_at,
        )
        .expect("the invite waits");

    assert_eq!(
        token_store.find_token_grant(&ConnectionToken::from_secret("laptop-secret"), created_at),
        Some(AdmittedGrant {
            token_scope: session_scope,
            granted_identity: "bob".to_string(),
            grant_period: GrantPeriod {
                issued_at: created_at,
                expires_at: None,
            },
        })
    );
}

#[test]
fn each_refusal_leaves_the_store_unchanged() {
    let mut token_store = TokenStore::new();
    let used_secret = add_test_invite(&mut token_store, None, None);
    let waiting_secret = add_test_invite(&mut token_store, None, None);
    let overflowing_secret = add_test_invite(&mut token_store, None, Some(Duration::MAX));
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    token_store
        .redeem_invite(
            &build_redeem_request(&used_secret, "laptop", "laptop-secret"),
            created_at,
        )
        .expect("the invite waits");
    let unchanged_token_store = token_store.clone();

    for (invite_secret, current_time, expected_refusal) in [
        (
            ConnectionToken::from_secret("no invite has this secret"),
            created_at,
            InviteRefusal::UnknownCode,
        ),
        (
            waiting_secret,
            created_at + INVITE_LIFETIME_DURATION,
            InviteRefusal::CodeEnded,
        ),
        (
            used_secret,
            created_at,
            InviteRefusal::UsedByOtherDevice {
                device_name: "laptop".to_string(),
            },
        ),
        (overflowing_secret, created_at, InviteRefusal::JoinNotSaved),
    ] {
        assert_eq!(
            token_store.redeem_invite(
                &build_redeem_request(&invite_secret, "phone", "phone-secret"),
                current_time,
            ),
            Err(expected_refusal)
        );
        assert_eq!(token_store, unchanged_token_store);
    }
}

#[test]
fn a_device_that_asks_again_keeps_its_one_grant_also_after_the_invite_ended() {
    let mut token_store = TokenStore::new();
    let invite_secret = add_test_invite(&mut token_store, None, None);
    let redeem_request = build_redeem_request(&invite_secret, "laptop", "laptop-secret");
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    token_store
        .redeem_invite(&redeem_request, created_at)
        .expect("the invite waits");
    let token_store_after_first_use = token_store.clone();

    for repeated_at in [created_at, created_at + INVITE_LIFETIME_DURATION * 2] {
        assert_eq!(
            token_store.redeem_invite(&redeem_request, repeated_at),
            Ok(InviteRedeemOutcome::AlreadyRedeemed)
        );
        assert_eq!(token_store, token_store_after_first_use);
    }
}

#[test]
fn a_code_that_gives_no_grant_keeps_the_grant_the_device_already_holds() {
    let mut token_store = TokenStore::new();
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let ended_at = created_at + INVITE_LIFETIME_DURATION;
    let ended_secret = add_test_invite(&mut token_store, None, None);
    let used_secret = add_test_invite(&mut token_store, None, None);
    let laptop_secret = add_test_invite(&mut token_store, None, None);
    for (invite_secret, device_name, granted_secret_text) in [
        (&used_secret, "phone", "phone-secret"),
        (&laptop_secret, "laptop", "laptop-secret"),
    ] {
        token_store
            .redeem_invite(
                &build_redeem_request(invite_secret, device_name, granted_secret_text),
                created_at,
            )
            .expect("the invite waits");
    }
    let refused_codes = [
        (
            ConnectionToken::from_secret("no invite has this secret"),
            InviteRefusal::UnknownCode,
        ),
        (ended_secret, InviteRefusal::CodeEnded),
        (
            used_secret,
            InviteRefusal::UsedByOtherDevice {
                device_name: "phone".to_string(),
            },
        ),
    ];

    let unchanged_token_store = token_store.clone();
    for (invite_secret, _) in &refused_codes {
        assert_eq!(
            token_store.redeem_invite(
                &InviteRedeemRequest {
                    previous_token_hash: Some(hash_secret_text("a replaced secret")),
                    ..build_redeem_request(invite_secret, "laptop", "laptop-secret")
                },
                ended_at,
            ),
            Ok(InviteRedeemOutcome::AlreadyRedeemed)
        );
        assert_eq!(token_store, unchanged_token_store);
    }

    token_store.revoke_token_grants("laptop", None, created_at);
    for (invite_secret, expected_refusal) in refused_codes {
        assert_eq!(
            token_store.redeem_invite(
                &build_redeem_request(&invite_secret, "laptop", "laptop-secret"),
                ended_at,
            ),
            Err(expected_refusal),
            "a revoked grant admits nobody"
        );
    }
}

#[test]
fn a_device_whose_grant_was_revoked_or_ran_out_gets_no_new_grant_from_the_used_invite() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);

    let mut revoked_token_store = TokenStore::new();
    let revoked_secret = add_test_invite(&mut revoked_token_store, None, None);
    let revoked_request = build_redeem_request(&revoked_secret, "laptop", "laptop-secret");
    revoked_token_store
        .redeem_invite(&revoked_request, created_at)
        .expect("the invite waits");
    revoked_token_store.revoke_token_grants("laptop", None, created_at);
    assert_eq!(
        revoked_token_store.redeem_invite(&revoked_request, created_at),
        Err(InviteRefusal::GrantEnded)
    );

    let mut expired_token_store = TokenStore::new();
    let expired_secret = add_test_invite(
        &mut expired_token_store,
        None,
        Some(Duration::from_secs(60)),
    );
    let expired_request = build_redeem_request(&expired_secret, "laptop", "laptop-secret");
    expired_token_store
        .redeem_invite(&expired_request, created_at)
        .expect("the invite waits");
    assert_eq!(
        expired_token_store.redeem_invite(&expired_request, created_at + Duration::from_secs(60)),
        Err(InviteRefusal::GrantEnded)
    );
}

#[test]
fn a_device_that_joins_again_with_a_new_invite_replaces_its_own_grant() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let first_invite_secret = add_test_invite(&mut token_store, None, None);
    let second_invite_secret = add_test_invite(&mut token_store, None, None);
    token_store
        .redeem_invite(
            &build_redeem_request(&first_invite_secret, "laptop", "first-secret"),
            created_at,
        )
        .expect("the first invite waits");

    let redeem_outcome = token_store.redeem_invite(
        &InviteRedeemRequest {
            previous_token_hash: Some(hash_secret_text("first-secret")),
            ..build_redeem_request(&second_invite_secret, "laptop", "second-secret")
        },
        created_at,
    );

    assert_eq!(
        redeem_outcome,
        Ok(InviteRedeemOutcome::Granted {
            replaced_token_hashes: vec![hash_secret_text("first-secret")],
        })
    );
    assert_eq!(list_identities(&token_store), ["laptop"]);
    assert_eq!(
        token_store.token_records[0].token_hash,
        hash_secret_text("second-secret")
    );
}

#[test]
fn a_device_that_asks_again_with_a_new_secret_keeps_the_grant_of_its_first_use_while_it_stands() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let invite_secret = add_test_invite(&mut token_store, None, None);
    token_store
        .redeem_invite(
            &build_redeem_request(&invite_secret, "laptop", "first-secret"),
            created_at,
        )
        .expect("the invite waits");
    let repeated_request = InviteRedeemRequest {
        previous_token_hash: Some(hash_secret_text("first-secret")),
        ..build_redeem_request(&invite_secret, "laptop", "second-secret")
    };
    let token_store_after_first_use = token_store.clone();

    assert_eq!(
        token_store.redeem_invite(&repeated_request, created_at),
        Err(InviteRefusal::EarlierGrantStands)
    );
    assert_eq!(token_store, token_store_after_first_use);

    token_store.revoke_token_grants("laptop", None, created_at);
    let token_store_after_revoke = token_store.clone();
    assert_eq!(
        token_store.redeem_invite(&repeated_request, created_at),
        Err(InviteRefusal::GrantEnded)
    );
    assert_eq!(token_store, token_store_after_revoke);
}

#[test]
fn a_previous_grant_that_ended_is_dropped_and_not_reported_as_replaced() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let previous_token = token_store.add_test_grant(
        "old-name".to_string(),
        TokenScope::HostWide,
        created_at,
        None,
    );
    token_store.revoke_token_grants("old-name", None, created_at);
    let invite_secret = add_test_invite(&mut token_store, None, None);

    let redeem_outcome = token_store.redeem_invite(
        &InviteRedeemRequest {
            previous_token_hash: Some(hash_connection_token(&previous_token)),
            ..build_redeem_request(&invite_secret, "laptop", "laptop-secret")
        },
        created_at,
    );

    assert_eq!(redeem_outcome, Ok(build_granted_outcome()));
    assert_eq!(list_identities(&token_store), ["laptop"]);
}

#[test]
fn a_previous_hash_no_grant_holds_replaces_nothing() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    token_store.add_test_grant("laptop".to_string(), TokenScope::HostWide, created_at, None);
    let invite_secret = add_test_invite(&mut token_store, None, None);

    let redeem_outcome = token_store.redeem_invite(
        &InviteRedeemRequest {
            previous_token_hash: Some(hash_secret_text("a secret of another server")),
            ..build_redeem_request(&invite_secret, "laptop", "laptop-secret")
        },
        created_at,
    );

    assert_eq!(redeem_outcome, Ok(build_granted_outcome()));
    assert_eq!(list_identities(&token_store), ["laptop", "laptop-2"]);
}

#[test]
fn a_name_that_a_standing_grant_has_gets_the_first_free_number() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let session_scope = TokenScope::Session(koshi_core::ids::SessionId::new());
    token_store.add_test_grant("laptop".to_string(), session_scope, created_at, None);
    token_store.add_test_grant(
        "laptop-2".to_string(),
        TokenScope::HostWide,
        created_at,
        None,
    );
    token_store.add_test_grant(
        "laptop-3".to_string(),
        TokenScope::HostWide,
        created_at,
        None,
    );
    token_store.revoke_token_grants("laptop-3", None, created_at);
    let device_name_secret = add_test_invite(&mut token_store, None, None);
    let given_name_secret = add_test_invite(&mut token_store, Some("laptop"), None);

    token_store
        .redeem_invite(
            &build_redeem_request(&device_name_secret, "laptop", "third-secret"),
            created_at,
        )
        .expect("the invite waits");
    token_store
        .redeem_invite(
            &build_redeem_request(&given_name_secret, "phone", "fourth-secret"),
            created_at,
        )
        .expect("the invite waits");

    assert_eq!(
        list_identities(&token_store),
        ["laptop", "laptop-2", "laptop-3", "laptop-4"],
        "a revoked grant leaves its name free"
    );
    assert_eq!(
        token_store.token_records[2].token_hash,
        hash_secret_text("third-secret")
    );
}

/// Use one new invite named `invited_identity` from the device `device_name`,
/// which made the lasting secret `granted_secret_text`.
fn redeem_new_invite(
    token_store: &mut TokenStore,
    invited_identity: Option<&str>,
    device_name: &str,
    granted_secret_text: &str,
) {
    let invite_secret = add_test_invite(token_store, invited_identity, None);
    token_store
        .redeem_invite(
            &build_redeem_request(&invite_secret, device_name, granted_secret_text),
            build_system_time_at_seconds(CREATED_AT_SECONDS),
        )
        .expect("the invite waits");
}

#[test]
fn devices_with_one_32_character_name_get_names_that_show_apart() {
    let device_name = "abcdefghijklmnopqrstuvwxyzabcdef";
    let mut token_store = TokenStore::new();
    for device_index in 0..10 {
        redeem_new_invite(
            &mut token_store,
            None,
            device_name,
            &format!("secret-{device_index}"),
        );
    }

    let identities = list_identities(&token_store);
    assert_eq!(
        identities,
        [
            "abcdefghijklmnopqrstuvwxyzabcdef",
            "abcdefghijklmnopqrstuvwxyzabcd-2",
            "abcdefghijklmnopqrstuvwxyzabcd-3",
            "abcdefghijklmnopqrstuvwxyzabcd-4",
            "abcdefghijklmnopqrstuvwxyzabcd-5",
            "abcdefghijklmnopqrstuvwxyzabcd-6",
            "abcdefghijklmnopqrstuvwxyzabcd-7",
            "abcdefghijklmnopqrstuvwxyzabcd-8",
            "abcdefghijklmnopqrstuvwxyzabcd-9",
            "abcdefghijklmnopqrstuvwxyzabc-10",
        ]
    );
    for identity in identities {
        assert_eq!(sanitize_client_label(identity), identity);
    }
}

#[test]
fn a_name_that_a_standing_grant_shows_in_other_words_gets_a_number() {
    let long_identity = "abcdefghijklmnopqrstuvwxyzabcdefgh";
    for (standing_identity, invited_identity, device_name, expected_identity) in [
        (
            long_identity,
            None,
            "abcdefghijklmnopqrstuvwxyzabcdef",
            "abcdefghijklmnopqrstuvwxyzabcd-2",
        ),
        (
            long_identity,
            Some(long_identity),
            "phone",
            "abcdefghijklmnopqrstuvwxyzabcd-2",
        ),
        ("Bob Smith", Some("Bob\tSmith"), "phone", "Bob Smith-2"),
        ("bob\u{200B}", Some("bob"), "phone", "bob-2"),
        ("bob", Some(long_identity), "phone", long_identity),
    ] {
        let mut token_store = TokenStore::new();
        token_store.add_test_grant(
            standing_identity.to_string(),
            TokenScope::HostWide,
            build_system_time_at_seconds(CREATED_AT_SECONDS),
            None,
        );

        redeem_new_invite(
            &mut token_store,
            invited_identity,
            device_name,
            "device-secret",
        );

        assert_eq!(
            list_identities(&token_store),
            [standing_identity, expected_identity]
        );
    }
}

#[test]
fn a_given_name_is_kept_in_the_operators_own_words() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let invite_secret = add_test_invite(&mut token_store, Some("Bob's laptop"), None);

    token_store
        .redeem_invite(
            &build_redeem_request(&invite_secret, "phone", "phone-secret"),
            created_at,
        )
        .expect("the invite waits");

    assert_eq!(list_identities(&token_store), ["Bob's laptop"]);
}

#[test]
fn a_seventeenth_waiting_invite_is_not_added_and_an_ended_one_frees_its_place() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    for _ in 0..16 {
        add_test_invite(&mut token_store, None, None);
    }

    let add_invite_at = |token_store: &mut TokenStore, current_time: SystemTime| {
        token_store.add_invite(
            InviteRequest {
                invited_identity: None,
                scope: TokenScope::HostWide,
                grant_lifetime_duration: None,
                tailscale_node_id: None,
            },
            current_time,
            current_time + INVITE_LIFETIME_DURATION,
        )
    };

    assert_eq!(add_invite_at(&mut token_store, created_at), None);
    assert_eq!(token_store.invite_records.len(), 16);
    assert!(add_invite_at(&mut token_store, created_at + INVITE_LIFETIME_DURATION).is_some());
    assert_eq!(token_store.invite_records.len(), 17);
}

#[test]
fn a_second_invite_for_a_tailscale_device_replaces_its_waiting_one_only() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let code_secret = add_test_invite(&mut token_store, None, None);
    let phone_secret = add_tailscale_invite(&mut token_store, "nPhone", created_at);
    let first_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);
    let second_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);

    assert_eq!(
        token_store
            .invite_records
            .iter()
            .map(|invite_record| invite_record.secret_hash.clone())
            .collect::<Vec<_>>(),
        [&code_secret, &phone_secret, &second_secret].map(hash_connection_token)
    );
    assert_eq!(
        token_store.redeem_invite(
            &build_redeem_request(&first_secret, "laptop", "laptop-secret"),
            created_at,
        ),
        Err(InviteRefusal::UnknownCode)
    );
}

#[test]
fn a_new_invite_for_a_tailscale_device_keeps_its_used_one() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let used_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);
    token_store
        .redeem_invite(
            &build_redeem_request(&used_secret, "laptop", "laptop-secret"),
            created_at,
        )
        .expect("the invite waits");

    let waiting_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);

    assert_eq!(
        token_store
            .invite_records
            .iter()
            .map(|invite_record| invite_record.secret_hash.clone())
            .collect::<Vec<_>>(),
        [&used_secret, &waiting_secret].map(hash_connection_token)
    );
}

#[test]
fn an_invite_that_replaces_one_of_sixteen_is_added_and_another_one_is_not() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    for device_index in 0..16 {
        add_tailscale_invite(&mut token_store, &format!("n{device_index}"), created_at);
    }

    add_tailscale_invite(&mut token_store, "n0", created_at);
    assert_eq!(token_store.invite_records.len(), 16);

    let full_token_store = token_store.clone();
    let invite_secret = token_store.add_invite(
        InviteRequest {
            invited_identity: None,
            scope: TokenScope::HostWide,
            grant_lifetime_duration: None,
            tailscale_node_id: Some("n16".to_string()),
        },
        created_at,
        created_at + INVITE_LIFETIME_DURATION,
    );
    assert_eq!(invite_secret, None);
    assert_eq!(token_store, full_token_store);
}

#[test]
fn each_collect_gives_a_new_secret_and_ends_the_one_before_it() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let created_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);
    let expected_expires_at = created_at + INVITE_LIFETIME_DURATION;

    let first_collect = token_store
        .renew_tailscale_invite("nLaptop", None, created_at)
        .expect("the invite waits");
    let second_collect = token_store
        .renew_tailscale_invite("nLaptop", None, created_at + Duration::from_secs(300))
        .expect("the invite waits");

    assert_eq!(
        first_collect.replaced_secret_hash,
        hash_connection_token(&created_secret)
    );
    assert_eq!(
        second_collect.replaced_secret_hash,
        hash_connection_token(&first_collect.invite_secret)
    );
    assert_eq!(token_store.invite_records.len(), 1);
    assert_eq!(
        token_store.invite_records[0].expires_at,
        expected_expires_at
    );
    for ended_secret in [&created_secret, &first_collect.invite_secret] {
        assert_eq!(
            token_store.redeem_invite(
                &build_redeem_request(ended_secret, "laptop", "laptop-secret"),
                created_at,
            ),
            Err(InviteRefusal::UnknownCode)
        );
    }
    assert_eq!(
        token_store.redeem_invite(
            &build_redeem_request(&second_collect.invite_secret, "laptop", "laptop-secret"),
            created_at,
        ),
        Ok(build_granted_outcome())
    );
}

#[test]
fn a_device_with_no_waiting_invite_collects_none() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    add_test_invite(&mut token_store, None, None);
    add_tailscale_invite(&mut token_store, "nLaptop", created_at);
    let unchanged_token_store = token_store.clone();

    for (tailscale_node_id, current_time) in [
        ("nPhone", created_at),
        ("", created_at),
        ("nLaptop", created_at + INVITE_LIFETIME_DURATION),
    ] {
        assert_eq!(
            token_store.renew_tailscale_invite(tailscale_node_id, None, current_time),
            Err(CollectRefusal::NoInvite),
            "{tailscale_node_id:?} at {current_time:?}"
        );
    }
    assert_eq!(token_store, unchanged_token_store);
}

#[test]
fn a_used_invite_is_named_to_its_device_unless_the_device_holds_the_secret_of_that_use() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    for secret_text in ["first-secret", "second-secret"] {
        let invite_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);
        token_store
            .redeem_invite(
                &build_redeem_request(&invite_secret, "laptop", secret_text),
                created_at,
            )
            .expect("the invite waits");
    }
    let first_secret_hash = hash_secret_text("first-secret");
    let second_secret_hash = hash_secret_text("second-secret");

    for (previous_token_hash, expected_refusal) in [
        (None, CollectRefusal::InviteUsed),
        (Some(first_secret_hash.as_str()), CollectRefusal::InviteUsed),
        (Some(second_secret_hash.as_str()), CollectRefusal::NoInvite),
    ] {
        assert_eq!(
            token_store.renew_tailscale_invite("nLaptop", previous_token_hash, created_at),
            Err(expected_refusal),
            "{previous_token_hash:?}"
        );
    }
    assert_eq!(
        token_store.renew_tailscale_invite("nPhone", None, created_at),
        Err(CollectRefusal::NoInvite)
    );

    add_tailscale_invite(&mut token_store, "nLaptop", created_at);
    token_store
        .renew_tailscale_invite("nLaptop", None, created_at)
        .expect("a waiting invite comes before a used one");
}

#[test]
fn a_store_has_a_tailscale_invite_while_one_waits_or_a_used_one_stays() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let ended_at = created_at + INVITE_LIFETIME_DURATION;
    let mut token_store = TokenStore::new();
    assert!(!token_store.has_tailscale_invite(created_at));
    add_test_invite(&mut token_store, None, None);
    assert!(!token_store.has_tailscale_invite(created_at));

    let invite_secret = add_tailscale_invite(&mut token_store, "nLaptop", created_at);
    assert!(token_store.has_tailscale_invite(created_at));
    assert!(!token_store.has_tailscale_invite(ended_at));

    token_store
        .redeem_invite(
            &build_redeem_request(&invite_secret, "laptop", "laptop-secret"),
            created_at,
        )
        .expect("the invite waits");
    assert!(token_store.has_tailscale_invite(ended_at));
}

#[test]
fn a_cancel_removes_the_waiting_and_the_ended_invites_and_keeps_the_used() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let used_secret = add_test_invite(&mut token_store, None, None);
    let ended_secret = add_test_invite(&mut token_store, None, None);
    token_store
        .redeem_invite(
            &build_redeem_request(&used_secret, "laptop", "laptop-secret"),
            created_at,
        )
        .expect("the invite waits");
    let cancelled_at = created_at + INVITE_LIFETIME_DURATION;
    let waiting_secret = token_store
        .add_invite(
            InviteRequest {
                invited_identity: None,
                scope: TokenScope::HostWide,
                grant_lifetime_duration: None,
                tailscale_node_id: None,
            },
            cancelled_at,
            cancelled_at + INVITE_LIFETIME_DURATION,
        )
        .expect("the store has room for the invite");

    assert_eq!(token_store.remove_unused_invites(), 2);
    assert_eq!(token_store.remove_unused_invites(), 0);

    assert_eq!(
        token_store.redeem_invite(
            &build_redeem_request(&waiting_secret, "phone", "phone-secret"),
            cancelled_at,
        ),
        Err(InviteRefusal::UnknownCode)
    );
    assert_eq!(
        token_store.redeem_invite(
            &build_redeem_request(&ended_secret, "phone", "phone-secret"),
            created_at + Duration::from_secs(120),
        ),
        Err(InviteRefusal::UnknownCode),
        "a clock that is back before the end does not bring the code back"
    );
    assert_eq!(
        token_store.redeem_invite(
            &build_redeem_request(&used_secret, "laptop", "laptop-secret"),
            cancelled_at,
        ),
        Ok(InviteRedeemOutcome::AlreadyRedeemed)
    );
    assert_eq!(list_identities(&token_store), ["laptop"]);
}

#[test]
fn a_used_or_ended_invite_leaves_the_store_24_hours_after_its_use_or_end() {
    let created_at = build_system_time_at_seconds(CREATED_AT_SECONDS);
    let mut token_store = TokenStore::new();
    let used_secret = add_test_invite(&mut token_store, None, None);
    add_test_invite(&mut token_store, None, None);
    token_store
        .redeem_invite(
            &build_redeem_request(&used_secret, "laptop", "laptop-secret"),
            created_at,
        )
        .expect("the invite waits");
    let one_second = Duration::from_secs(1);
    let used_dropped_at = created_at + INVITE_RECORD_RETENTION_DURATION;
    let ended_dropped_at = used_dropped_at + INVITE_LIFETIME_DURATION;

    for (current_time, kept_invite_count) in [
        (SystemTime::UNIX_EPOCH, 2),
        (used_dropped_at - one_second, 2),
        (used_dropped_at, 1),
        (ended_dropped_at - one_second, 1),
        (ended_dropped_at, 0),
    ] {
        token_store.remove_ended_invite_records(current_time);
        assert_eq!(
            token_store.invite_records.len(),
            kept_invite_count,
            "at {current_time:?}"
        );
    }
}

#[test]
fn a_device_name_becomes_a_name_a_person_can_type() {
    for (device_name, cleaned_name) in [
        ("laptop", "laptop"),
        ("desk.lan", "desk.lan"),
        ("my_box-1", "my_box-1"),
        ("Bob's laptop", "Bob-s-laptop"),
        ("--session", "session"),
        ("...", "device"),
        ("", "device"),
        ("机", "device"),
        ("a机机b", "a-b"),
        ("laptop\u{1b}[31m", "laptop-31m"),
        ("laptop; rm", "laptop-rm"),
        ("trailing.-_", "trailing"),
    ] {
        assert_eq!(
            clean_device_name(device_name),
            cleaned_name,
            "{device_name:?}"
        );
    }
    assert_eq!(MAX_CLIENT_LABEL_CELL_COUNT, 32);
    assert_eq!(clean_device_name(&"a".repeat(40)), "a".repeat(32));
    assert_eq!(
        clean_device_name(&format!("{}-b", "a".repeat(31))),
        "a".repeat(31),
        "a cut at a dash drops the dash"
    );
}

#[test]
fn an_invite_is_stored_as_these_exact_bytes() {
    let mut invite_record = InviteRecord {
        secret_hash: "ab".repeat(32),
        invited_identity: Some("bob".to_string()),
        scope: TokenScope::HostWide,
        grant_lifetime_duration: Some(Duration::from_secs(3_600)),
        tailscale_node_id: Some("nLaptop".to_string()),
        expires_at: build_system_time_at_seconds(1_600),
        redemption: None,
    };
    let waiting_record_json = format!(
        r#"{{"secret_hash":"{}","invited_identity":"bob","scope":"HostWide","grant_lifetime_duration":{{"secs":3600,"nanos":0}},"tailscale_node_id":"nLaptop","expires_at":{{"secs_since_epoch":1600,"nanos_since_epoch":0}},"redemption":null}}"#,
        "ab".repeat(32)
    );
    assert_eq!(
        serde_json::to_string(&invite_record).expect("the record encodes"),
        waiting_record_json
    );

    invite_record.redemption = Some(InviteRedemption {
        device_name: "laptop".to_string(),
        token_hash: "cd".repeat(32),
        redeemed_at: build_system_time_at_seconds(1_100),
    });
    let used_record_json = waiting_record_json.replace(
        "\"redemption\":null",
        &format!(
            r#""redemption":{{"device_name":"laptop","token_hash":"{}","redeemed_at":{{"secs_since_epoch":1100,"nanos_since_epoch":0}}}}"#,
            "cd".repeat(32)
        ),
    );
    assert_eq!(
        serde_json::to_string(&invite_record).expect("the record encodes"),
        used_record_json
    );
    assert_eq!(
        serde_json::from_str::<InviteRecord>(&used_record_json).expect("the record reads back"),
        invite_record
    );
    serde_json::from_str::<InviteRecord>(
        &used_record_json.replace("\"scope\"", "\"extra\":1,\"scope\""),
    )
    .expect_err("an unknown field is refused");
}
