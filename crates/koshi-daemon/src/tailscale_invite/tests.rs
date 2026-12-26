//! Tests for the devices of a Tailscale invite: the device a word finds with each
//! refusal, the device a connection comes from, and the code it collects. Every
//! name and address is invented.

use koshi_host::tailscale_status::parse_tailscale_status;
use koshi_ipc::invite_code::InviteAddress;
use serde_json::{json, Value};

use super::*;

/// The `UserID` of `bob@example.com`, who owns `desk` and `laptop`.
const BOB_USER_ID: i64 = 11;

/// The `UserID` of `eve@example.com`, who owns `tablet`.
const EVE_USER_ID: i64 = 22;

/// How every refusal ends that a code gets around.
const CODE_STEP: &str = ". To let the device in with a code instead, run `koshi invite`";

/// One device as Tailscale writes it.
fn build_device_json(node_id: &str, dns_name: &str, ip_address: &str, owner_user_id: i64) -> Value {
    json!({
        "ID": node_id,
        "DNSName": dns_name,
        "TailscaleIPs": [ip_address],
        "UserID": owner_user_id,
    })
}

/// The status of `desk`, a device of bob, with `laptop` of bob, `tablet` of
/// eve, and two devices named `phone` of eve.
fn build_status_json() -> Value {
    json!({
        "Version": "1.90.1",
        "TUN": true,
        "BackendState": "Running",
        "Self": build_device_json(
            "nDesk", "desk.example-tailnet.ts.net.", "100.101.102.103", BOB_USER_ID
        ),
        "Peer": {
            "nodekey:01": build_device_json(
                "nLaptop", "laptop.example-tailnet.ts.net.", "100.101.102.104", BOB_USER_ID
            ),
            "nodekey:02": build_device_json(
                "nTablet", "tablet.other-tailnet.ts.net.", "100.101.102.105", EVE_USER_ID
            ),
            "nodekey:03": build_device_json(
                "nPhone", "phone.other-tailnet.ts.net.", "100.101.102.106", EVE_USER_ID
            ),
            "nodekey:04": build_device_json(
                "nSecondPhone", "phone.third-tailnet.ts.net.", "100.101.102.107", EVE_USER_ID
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

/// The device `device_word` finds on `desk`.
fn find_device_on_desk(
    status_json: &Value,
    device_word: &str,
) -> Result<InvitedTailscaleDevice, String> {
    find_invited_device(parse_status_json(status_json), device_word, Some("desk"))
}

/// The address `address_text` names.
fn parse_ip_address(address_text: &str) -> IpAddr {
    address_text.parse().expect("an address literal")
}

#[test]
fn a_device_of_the_same_owner_is_found_by_its_machine_name_and_reaches_the_short_name() {
    for device_word in ["laptop", "laptop.example-tailnet.ts.net", "100.101.102.104"] {
        assert_eq!(
            find_device_on_desk(&build_status_json(), device_word),
            Ok(InvitedTailscaleDevice {
                tailscale_node_id: "nLaptop".to_string(),
                device_name: "laptop".to_string(),
                owner_login_name: Some("bob@example.com".to_string()),
                server_name: "desk".to_string(),
                server_ip_addresses: vec![parse_ip_address("100.101.102.103")],
            }),
            "{device_word}"
        );
    }
}

#[test]
fn a_device_of_another_owner_needs_its_whole_name_and_reaches_the_whole_name() {
    assert_eq!(
        find_device_on_desk(&build_status_json(), "tablet"),
        Err(
            "tablet (eve@example.com) and desk do not have the same owner in Tailscale. To let it \
             in, give its whole name: `--tailscale tablet.other-tailnet.ts.net`"
                .to_string()
        )
    );
    assert_eq!(
        find_device_on_desk(&build_status_json(), "tablet.other-tailnet.ts.net"),
        Ok(InvitedTailscaleDevice {
            tailscale_node_id: "nTablet".to_string(),
            device_name: "tablet".to_string(),
            owner_login_name: Some("eve@example.com".to_string()),
            server_name: "desk.example-tailnet.ts.net".to_string(),
            server_ip_addresses: vec![parse_ip_address("100.101.102.103")],
        })
    );
}

#[test]
fn a_name_that_several_devices_have_lists_each_whole_name() {
    assert_eq!(
        find_device_on_desk(&build_status_json(), "phone"),
        Err(
            "several Tailscale devices are named phone. To let it in, give its whole name: \
             `--tailscale phone.other-tailnet.ts.net` or `--tailscale phone.third-tailnet.ts.net`"
                .to_string()
        )
    );
}

#[test]
fn a_device_of_an_unnamed_owner_is_refused_with_no_owner() {
    let mut status_json = build_status_json();
    status_json["User"] = Value::Null;

    assert_eq!(
        find_device_on_desk(&status_json, "tablet"),
        Err(
            "tablet and desk do not have the same owner in Tailscale. To let it in, give its \
             whole name: `--tailscale tablet.other-tailnet.ts.net`"
                .to_string()
        )
    );
}

#[test]
fn an_unknown_word_and_this_machine_are_refused() {
    assert_eq!(
        find_device_on_desk(&build_status_json(), "lap\u{1b}[2Jtop"),
        Err(format!(
            "no Tailscale device is named lap[2Jtop; `tailscale status` lists the devices\
             {CODE_STEP}"
        ))
    );
    for device_word in ["desk", "100.101.102.103"] {
        assert_eq!(
            find_device_on_desk(&build_status_json(), device_word),
            Err(format!("{device_word} is this machine"))
        );
    }
}

#[test]
fn a_tailscale_that_cannot_carry_the_invite_names_the_reason_and_the_code() {
    assert_eq!(
        find_invited_device(
            Err(TailscaleStatusError::NotInstalled),
            "laptop",
            Some("desk")
        ),
        Err(format!("{}{CODE_STEP}", TailscaleStatusError::NotInstalled))
    );

    let mut userspace_status_json = build_status_json();
    userspace_status_json["TUN"] = json!(false);
    assert_eq!(
        find_device_on_desk(&userspace_status_json, "laptop"),
        Err(format!(
            "Tailscale on desk runs in userspace mode, so koshi cannot see which device connects\
             {CODE_STEP}"
        ))
    );

    let mut unnamed_status_json = build_status_json();
    unnamed_status_json["Self"]["DNSName"] = json!("");
    let mut unaddressed_status_json = build_status_json();
    unaddressed_status_json["Self"]["TailscaleIPs"] = Value::Null;
    for status_json in [unnamed_status_json, unaddressed_status_json] {
        assert_eq!(
            find_invited_device(parse_status_json(&status_json), "laptop", None),
            Err(format!(
                "Tailscale gives this machine no name or no address{CODE_STEP}"
            ))
        );
    }
}

#[test]
fn a_connection_between_two_tailscale_addresses_names_its_device() {
    for (local_address, remote_address) in [
        ("100.101.102.103", "100.101.102.104"),
        ("::ffff:100.101.102.103", "::ffff:100.101.102.104"),
    ] {
        assert_eq!(
            find_calling_node_id(
                parse_status_json(&build_status_json()),
                parse_ip_address(local_address),
                parse_ip_address(remote_address),
            ),
            Ok("nLaptop".to_string()),
            "{remote_address}"
        );
    }
}

#[test]
fn a_connection_from_anywhere_else_names_no_device() {
    for (local_address, remote_address, connection_kind) in [
        (
            "192.0.2.20",
            "100.101.102.104",
            "a LAN address of this machine",
        ),
        ("100.101.102.103", "192.0.2.30", "a LAN caller"),
        ("127.0.0.1", "127.0.0.1", "a proxy on this machine"),
        ("100.101.102.103", "100.101.102.103", "this machine itself"),
        ("100.101.102.103", "100.64.0.9", "an address no device has"),
    ] {
        assert_eq!(
            find_calling_node_id(
                parse_status_json(&build_status_json()),
                parse_ip_address(local_address),
                parse_ip_address(remote_address),
            ),
            Err(CollectRefusal::NotOverTailscale),
            "{connection_kind}"
        );
    }
    assert_eq!(
        find_calling_node_id(
            Err(TailscaleStatusError::TimedOut),
            parse_ip_address("100.101.102.103"),
            parse_ip_address("100.101.102.104"),
        ),
        Err(CollectRefusal::TailscaleNotReadable)
    );
}

/// A port that is open on `listen_address`.
fn build_remote_port(listen_address: &str) -> RemotePort {
    RemotePort {
        remote_listen_address: listen_address.parse().expect("an address literal"),
        certificate_fingerprint: "ab".repeat(32),
    }
}

#[test]
fn a_collected_code_for_a_port_on_every_address_starts_with_the_address_the_device_reached() {
    // No machine that runs this test has the reached address.
    for (listen_address, reached_address, first_address) in [
        ("0.0.0.0:7655", "100.101.102.103", "100.101.102.103"),
        (
            "[::ffff:0.0.0.0]:7655",
            "::ffff:100.101.102.103",
            "100.101.102.103",
        ),
        ("[::]:7655", "fd7a:115c:a1e0::103", "fd7a:115c:a1e0::103"),
    ] {
        let invite_code = build_collected_invite_code(
            ConnectionToken::from_secret("cd".repeat(32)),
            build_remote_port(listen_address),
            parse_ip_address(reached_address),
        )
        .expect("the port is reachable");

        assert_eq!(
            invite_code.invite_addresses[0],
            InviteAddress::IpAddress(parse_ip_address(first_address)),
            "{listen_address}"
        );
    }
}

#[test]
fn a_collected_code_holds_the_secret_the_certificate_and_the_open_port() {
    let invite_secret = ConnectionToken::from_secret("cd".repeat(32));

    let invite_code = build_collected_invite_code(
        invite_secret.clone(),
        build_remote_port("100.101.102.103:7655"),
        parse_ip_address("100.101.102.103"),
    )
    .expect("the port is reachable");

    assert_eq!(
        invite_code,
        InviteCode {
            certificate_fingerprint: "ab".repeat(32),
            invite_secret: invite_secret.clone(),
            port: 7655,
            // The name of the machine that runs this test.
            host_name: invite_code.host_name.clone(),
            invite_addresses: vec![InviteAddress::IpAddress(parse_ip_address(
                "100.101.102.103"
            ))],
        }
    );
    assert_eq!(
        build_collected_invite_code(
            invite_secret,
            build_remote_port("127.0.0.1:7655"),
            parse_ip_address("127.0.0.1"),
        ),
        Err(InviteAddressError::NotReachable {
            remote_listen_address: "127.0.0.1:7655".parse().expect("an address literal"),
            address_kind: "a loopback address",
        })
    );
}
