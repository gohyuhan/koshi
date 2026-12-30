//! Tests for the device that a word or a saved server leads to, with each refusal,
//! and for what each answer of that device gives. Every name and address is
//! invented.

use std::time::SystemTime;

use koshi_host::tailscale_status::parse_tailscale_status;
use koshi_ipc::invite_code::InviteAddress;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::ServerAddresses;
use serde_json::{json, Value};

use super::*;

/// The `UserID` of `bob@example.com`, who owns `laptop` and `desk`.
const BOB_USER_ID: i64 = 11;

/// The `UserID` of `eve@example.com`, who owns `tower`.
const EVE_USER_ID: i64 = 22;

/// How a refusal ends that a code gets around.
const CODE_STEP: &str = ". To join with a code instead, run `koshi invite` on that machine, then \
                         `koshi join --invite` on this one";

/// The fingerprint of the certificate that `desk` presents.
const DESK_FINGERPRINT: &str = "abababababababababababababababababababababababababababababababab";

/// One device as Tailscale writes it.
fn build_device_json(
    node_id: &str,
    dns_name: &str,
    ip_addresses: &[&str],
    owner_user_id: i64,
) -> Value {
    json!({
        "ID": node_id,
        "DNSName": dns_name,
        "TailscaleIPs": ip_addresses,
        "UserID": owner_user_id,
    })
}

/// The status of `laptop`, a device of bob, with `desk` of bob and `tower` of eve.
fn build_status_json() -> Value {
    json!({
        "Version": "1.90.1",
        "TUN": true,
        "BackendState": "Running",
        "Self": build_device_json(
            "nLaptop", "laptop.example-tailnet.ts.net.", &["100.101.102.104"], BOB_USER_ID
        ),
        "Peer": {
            "nodekey:01": build_device_json(
                "nDesk",
                "desk.example-tailnet.ts.net.",
                &["100.101.102.103", "fd7a:115c:a1e0::3"],
                BOB_USER_ID,
            ),
            "nodekey:02": build_device_json(
                "nTower", "tower.other-tailnet.ts.net.", &["100.101.102.105"], EVE_USER_ID
            ),
        },
        "User": {
            "11": { "ID": BOB_USER_ID, "LoginName": "bob@example.com" },
            "22": { "ID": EVE_USER_ID, "LoginName": "eve@example.com" },
        },
    })
}

/// The status read from `status_json`.
fn parse_status_json(status_json: &Value) -> Result<TailscaleStatus, TailscaleStatusError> {
    parse_tailscale_status(status_json.to_string().as_bytes())
}

/// A server saved as `server_name` at `server_addresses`, with the fingerprint
/// `DESK_FINGERPRINT` and the secret `the old secret`.
fn build_saved_server(server_name: &str, server_addresses: &[&str]) -> SavedServer {
    SavedServer {
        server_name: Some(server_name.to_string()),
        server_addresses: ServerAddresses::try_from(
            server_addresses
                .iter()
                .map(|server_address| (*server_address).to_string())
                .collect::<Vec<_>>(),
        )
        .expect("a list of addresses"),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("the old secret"),
        certificate_fingerprint: Some(DESK_FINGERPRINT.to_string()),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    }
}

/// What `server_reference` leads to on `laptop` with `saved_servers` saved, or the
/// text of the refusal.
fn find_server_on_laptop(
    status_json: &Value,
    server_reference: &str,
    saved_servers: Vec<SavedServer>,
) -> Result<TailscaleServerMatch, String> {
    let saved_server_store = ServerStore {
        saved_servers,
        ..ServerStore::new()
    };
    find_server_in_status(
        parse_status_json(status_json),
        server_reference,
        None,
        &saved_server_store,
    )
    .map_err(|lookup_error| lookup_error.to_string())
}

/// `desk` at `port`, not saved, found with `server_reference`.
fn build_desk(server_reference: &str, port: u16) -> TailscaleServer {
    TailscaleServer {
        server_label: "desk".to_string(),
        join_arguments: server_reference.to_string(),
        machine_name: Some("desk".to_string()),
        server_addresses: vec![
            format!("100.101.102.103:{port}"),
            format!("[fd7a:115c:a1e0::3]:{port}"),
        ],
        local_ip_addresses: vec!["100.101.102.104".parse().expect("an address literal")],
        this_device_name: "laptop".to_string(),
        saved_access: None,
    }
}

#[test]
fn a_word_with_and_without_a_port_leads_to_the_device() {
    for (server_reference, port) in [
        ("desk", 7654),
        ("DESK", 7654),
        ("desk.example-tailnet.ts.net", 7654),
        ("100.101.102.103", 7654),
        ("fd7a:115c:a1e0::3", 7654),
        ("desk:41234", 41234),
        ("100.101.102.103:41234", 41234),
        ("[fd7a:115c:a1e0::3]:41234", 41234),
    ] {
        assert_eq!(
            find_server_on_laptop(&build_status_json(), server_reference, Vec::new()),
            Ok(TailscaleServerMatch::NotSaved(build_desk(
                server_reference,
                port
            ))),
            "{server_reference}"
        );
    }
}

#[test]
fn a_device_of_another_owner_needs_its_whole_name_and_knows_this_machine_by_its_whole_name() {
    for (server_reference, whole_name) in [
        ("tower", "tower.other-tailnet.ts.net"),
        ("tower:41234", "tower.other-tailnet.ts.net:41234"),
    ] {
        assert_eq!(
            find_server_on_laptop(&build_status_json(), server_reference, Vec::new()),
            Err(format!(
                "invalid arguments: tower (eve@example.com) and this machine do not have the same \
                 owner in Tailscale. To join it, give its whole name: `koshi join --remote \
                 {whole_name}`"
            ))
        );
    }

    let Ok(TailscaleServerMatch::NotSaved(tower)) = find_server_on_laptop(
        &build_status_json(),
        "tower.other-tailnet.ts.net",
        Vec::new(),
    ) else {
        panic!("the whole name leads to the device");
    };
    assert_eq!(tower.server_label, "tower");
    assert_eq!(tower.this_device_name, "laptop.example-tailnet.ts.net");
}

#[test]
fn a_saved_server_at_the_address_and_port_of_the_device_is_the_answer_under_any_name() {
    for saved_address in [
        "100.101.102.103:7654",
        "[fd7a:115c:a1e0::3]:7654",
        "desk.example-tailnet.ts.net:7654",
    ] {
        let office = build_saved_server("office", &["192.0.2.20:7654", saved_address]);
        assert_eq!(
            find_server_on_laptop(&build_status_json(), "desk", vec![office.clone()]),
            Ok(TailscaleServerMatch::Saved(Box::new(office))),
            "{saved_address}"
        );
    }

    let other_port_server = build_saved_server("office", &["100.101.102.103:41234"]);
    assert_eq!(
        find_server_on_laptop(&build_status_json(), "desk", vec![other_port_server]),
        Ok(TailscaleServerMatch::NotSaved(build_desk("desk", 7654))),
        "another port is the koshi of another account"
    );
}

#[test]
fn a_saved_server_with_the_address_of_the_device_in_a_pending_join_is_the_answer() {
    let mut saved_server_store = ServerStore {
        saved_servers: vec![build_saved_server("office", &["192.0.2.20:7654"])],
        ..ServerStore::new()
    };
    let office = saved_server_store.save_pending_join(
        &InviteCode {
            invite_addresses: vec![InviteAddress::IpAddress(
                "100.101.102.103".parse().expect("an address literal"),
            )],
            ..build_collected_code()
        },
        None,
        SystemTime::UNIX_EPOCH,
    );
    assert_eq!(
        office.server_addresses.list_addresses(),
        ["192.0.2.20:7654"],
        "the address of the code waits in the pending join"
    );

    assert_eq!(
        find_server_on_laptop(
            &build_status_json(),
            "desk",
            saved_server_store.saved_servers
        ),
        Ok(TailscaleServerMatch::Saved(Box::new(office)))
    );
}

#[test]
fn a_command_that_a_refusal_prints_keeps_the_session_the_person_named() {
    let Ok(TailscaleServerMatch::NotSaved(desk)) = find_server_in_status(
        parse_status_json(&build_status_json()),
        "desk",
        Some("web"),
        &ServerStore::new(),
    ) else {
        panic!("the word leads to the device");
    };
    assert_eq!(
        format_collect_refusal(CollectRefusal::NoInvite, &desk),
        "desk has no invite for laptop; run `koshi invite --tailscale laptop` on desk, then \
         `koshi join --remote desk web` here"
    );
    assert_eq!(
        format_collect_refusal(CollectRefusal::CodeNotMade, &desk),
        "desk could not make the code: its koshi restarts, or could not save it. The invite still \
         waits; run `koshi join --remote desk web` again"
    );

    assert_eq!(
        find_server_in_status(
            parse_status_json(&build_status_json()),
            "tower",
            Some("web"),
            &ServerStore::new(),
        )
        .expect_err("a device of another owner needs its whole name")
        .to_string(),
        "invalid arguments: tower (eve@example.com) and this machine do not have the same owner \
         in Tailscale. To join it, give its whole name: `koshi join --remote \
         tower.other-tailnet.ts.net web`"
    );

    let status = parse_status_json(&build_status_json()).expect("the status is readable");
    assert_eq!(
        find_saved_server_in_status(
            &status,
            &build_saved_server("office", &["100.101.102.103:7654"]),
            Some("web"),
        )
        .expect("the saved server leads to the device")
        .join_arguments,
        "office web"
    );
}

#[test]
fn two_saved_servers_at_the_address_of_the_device_are_both_refused() {
    let first_server = build_saved_server("office", &["100.101.102.103:7654"]);
    let second_server = SavedServer {
        certificate_fingerprint: Some("cd".repeat(32)),
        ..build_saved_server("old-office", &["100.101.102.103:7654"])
    };

    assert_eq!(
        find_server_on_laptop(
            &build_status_json(),
            "desk",
            vec![first_server, second_server]
        ),
        Err(
            "invalid arguments: more than one saved server answers to desk; run `koshi remote \
             list` and name the one you mean"
                .to_string()
        )
    );
}

#[test]
fn a_word_that_leads_to_no_other_device_says_what_is_wrong() {
    for (server_reference, expected_text) in [
        (
            "tablet",
            "no saved server and no Tailscale device is named tablet; run `koshi remote list` or \
             `tailscale status`",
        ),
        (
            "tab\u{1b}let",
            "no saved server and no Tailscale device is named tablet; run `koshi remote list` or \
             `tailscale status`",
        ),
        (
            "192.0.2.20:7654",
            "192.0.2.20:7654 is not saved; run `koshi invite` on that machine, then `koshi join \
             --invite` on this one",
        ),
        (
            "laptop",
            "laptop is this machine; run `koshi join` to open its sessions",
        ),
        (
            "100.101.102.104:7654",
            "100.101.102.104:7654 is this machine; run `koshi join` to open its sessions",
        ),
    ] {
        assert_eq!(
            find_server_on_laptop(&build_status_json(), server_reference, Vec::new()),
            Err(format!("invalid arguments: {expected_text}"))
        );
    }
}

#[test]
fn a_tailscale_that_cannot_help_names_the_reason_and_the_code() {
    let mut userspace_status_json = build_status_json();
    userspace_status_json["TUN"] = json!(false);
    let mut stopped_status_json = build_status_json();
    stopped_status_json["BackendState"] = json!("Stopped");
    let mut addressless_status_json = build_status_json();
    addressless_status_json["Peer"]["nodekey:01"]["TailscaleIPs"] = Value::Null;

    for (status_json, expected_fact) in [
        (
            userspace_status_json,
            "Tailscale on this machine runs in userspace mode, so koshi cannot connect through it",
        ),
        (stopped_status_json, "Tailscale is not running"),
        (
            addressless_status_json,
            "Tailscale gives desk or this machine no address",
        ),
    ] {
        assert_eq!(
            find_server_on_laptop(&status_json, "desk", Vec::new()),
            Err(format!(
                "invalid arguments: desk is not saved, and {expected_fact}{CODE_STEP}"
            ))
        );
    }
}

#[test]
fn a_machine_with_no_tailscale_gives_the_refusal_of_an_unknown_server() {
    for (server_reference, expected_text) in [
        (
            "desk",
            "invalid arguments: no saved server is named desk; run `koshi remote list`",
        ),
        (
            "desk:7654",
            "invalid arguments: desk:7654 is not saved; run `koshi invite` on that machine, then \
             `koshi join --invite` on this one",
        ),
    ] {
        assert_eq!(
            find_server_in_status(
                Err(TailscaleStatusError::NotInstalled),
                server_reference,
                None,
                &ServerStore::new()
            )
            .expect_err("nothing answers to the word")
            .to_string(),
            expected_text
        );
    }
}

#[test]
fn a_saved_server_leads_to_its_device_by_any_address_with_the_saved_fingerprint() {
    let status = parse_status_json(&build_status_json()).expect("the status is readable");
    let mut saved_server =
        build_saved_server("office", &["192.0.2.20:7654", "100.101.102.103:41234"]);
    saved_server.last_reached_address = Some("192.0.2.20:7654".to_string());

    assert_eq!(
        find_saved_server_in_status(&status, &saved_server, None),
        Some(TailscaleServer {
            server_label: "office".to_string(),
            join_arguments: "office".to_string(),
            saved_access: Some(SavedAccess {
                certificate_fingerprint: DESK_FINGERPRINT.to_string(),
                token_hash: hash_connection_token(&saved_server.connection_token),
            }),
            ..build_desk("office", 41234)
        })
    );
    assert_eq!(
        find_saved_server_in_status(
            &status,
            &build_saved_server("office", &["192.0.2.20:7654"]),
            None
        ),
        None,
        "no address of it is in the tailnet"
    );
    saved_server.certificate_fingerprint = None;
    assert_eq!(
        find_saved_server_in_status(&status, &saved_server, None),
        None,
        "a server with no fingerprint is not asked"
    );
}

/// The code of a machine named `desk-host` with the certificate
/// `DESK_FINGERPRINT`.
fn build_collected_code() -> InviteCode {
    InviteCode {
        certificate_fingerprint: DESK_FINGERPRINT.to_string(),
        invite_secret: ConnectionToken::generate(),
        port: 7654,
        host_name: Some("desk-host".to_string()),
        invite_addresses: vec![InviteAddress::HostName("desk-host.local".to_string())],
    }
}

/// What `collect_answer` of `desk`, which presented `DESK_FINGERPRINT`, gives.
fn read_answer_of_desk(
    collect_answer: RemoteServerFrame,
) -> Result<(InviteCode, String), CliError> {
    read_collected_invite(
        &build_desk("desk", 7654),
        InviteCollectAnswer {
            collect_answer,
            reached_address: "100.101.102.103:7654".to_string(),
            certificate_fingerprint: DESK_FINGERPRINT.to_string(),
        },
    )
}

#[test]
fn a_collected_code_is_named_after_the_device_and_comes_with_the_address_that_answered() {
    let invite_code = build_collected_code();

    let (named_code, reached_address) = read_answer_of_desk(RemoteServerFrame::InviteCollected {
        invite_code: invite_code.clone(),
    })
    .expect("the code is for the certificate of desk");

    assert_eq!(
        named_code,
        InviteCode {
            host_name: Some("desk".to_string()),
            ..invite_code
        }
    );
    assert_eq!(reached_address, "100.101.102.103:7654");
}

#[test]
fn a_code_for_another_certificate_is_not_used() {
    let collect_error = read_answer_of_desk(RemoteServerFrame::InviteCollected {
        invite_code: InviteCode {
            certificate_fingerprint: "cd".repeat(32),
            ..build_collected_code()
        },
    })
    .expect_err("the code names another machine");

    assert_eq!(
        collect_error.to_string(),
        "desk gave an invite for another certificate than its own, so koshi did not use it"
    );
}

#[test]
fn each_refusal_of_an_invite_names_the_next_step() {
    for (collect_refusal, expected_text) in [
        (
            CollectRefusal::NoInvite,
            "desk has no invite for laptop; run `koshi invite --tailscale laptop` on desk, then \
             `koshi join --remote desk` here"
                .to_string(),
        ),
        (
            CollectRefusal::InviteUsed,
            "laptop used its invite already. To join again, run `koshi invite --tailscale laptop` \
             on desk. If that use was not yours, `koshi invite --list` on desk names the device, \
             and `koshi invite --revoke` stops its access"
                .to_string(),
        ),
        (
            CollectRefusal::TailscaleNotReadable,
            format!(
                "desk cannot ask its Tailscale which device this is. Check Tailscale on \
                 desk{CODE_STEP}"
            ),
        ),
        (
            CollectRefusal::NotOverTailscale,
            format!("the connection did not reach desk through Tailscale{CODE_STEP}"),
        ),
        (
            CollectRefusal::CodeNotMade,
            "desk could not make the code: its koshi restarts, or could not save it. The invite \
             still waits; run `koshi join --remote desk` again"
                .to_string(),
        ),
    ] {
        assert_eq!(
            read_answer_of_desk(RemoteServerFrame::CollectRefused { collect_refusal })
                .expect_err("no code came")
                .to_string(),
            expected_text
        );
    }
}

#[test]
fn a_koshi_that_does_not_know_the_request_is_named_as_older() {
    let build_refused_frame = |remote_protocol_version| RemoteServerFrame::Refused {
        message: REMOTE_REFUSED.to_string(),
        remote_protocol_version,
        server_remote_protocol_versions: None,
    };

    let outdated_error = read_answer_of_desk(build_refused_frame(None)).expect_err("no code came");
    assert!(matches!(outdated_error, CliError::OutdatedServer { .. }));
    assert_eq!(
        outdated_error.to_string(),
        format!(
            "the koshi on desk cannot read the request for an invite: it runs an older release \
             than this koshi {}. update koshi on desk",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert_eq!(
        read_answer_of_desk(build_refused_frame(Some(4)))
            .expect_err("no code came")
            .to_string(),
        "desk could not make the code: its koshi restarts, or could not save it. The invite still \
         waits; run `koshi join --remote desk` again"
    );
    assert_eq!(
        read_answer_of_desk(RemoteServerFrame::Welcome {
            remote_protocol_version: 4,
            access_term: None,
        })
        .expect_err("no code came")
        .to_string(),
        "100.101.102.103:7654 answered with an unexpected Welcome reply"
    );
}

#[test]
fn a_device_that_does_not_answer_names_the_port_and_the_access_rules() {
    let tailscale_server = TailscaleServer {
        server_addresses: vec!["127.0.0.1:1".to_string()],
        ..build_desk("desk", 7654)
    };

    let collect_error =
        collect_tailscale_invite(&tailscale_server).expect_err("nothing listens on port 1");

    let CliError::IpcUnavailable { detail } = collect_error else {
        panic!("a dial with no answer can succeed again: {collect_error:?}");
    };
    assert_eq!(
        detail.lines().last(),
        Some(
            "  desk opens its port with `koshi invite --tailscale laptop`, and the access rules of \
             your tailnet must let this machine reach that port"
        )
    );
}
