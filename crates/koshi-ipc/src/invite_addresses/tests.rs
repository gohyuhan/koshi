//! Tests for the addresses that a code holds: what each listen address gives, how
//! many fit, and the ports that no other machine reaches.

use super::*;

/// The address and port `address_text` names.
fn parse_listen_address(address_text: &str) -> SocketAddr {
    address_text.parse().expect("an address literal")
}

/// The addresses `address_texts` of a machine, all on `en0`.
fn build_host_addresses(address_texts: &[&str]) -> Vec<HostAddress> {
    address_texts
        .iter()
        .map(|address_text| build_host_address(address_text, "en0"))
        .collect()
}

/// The address `address_text` in a code.
fn build_ip_address(address_text: &str) -> InviteAddress {
    InviteAddress::IpAddress(address_text.parse().expect("an address literal"))
}

#[test]
fn a_port_on_every_address_gives_each_address_once_and_the_local_name() {
    for listen_address in ["0.0.0.0:7654", "[::]:7654", "[::ffff:0.0.0.0]:7654"] {
        assert_eq!(
            list_invite_addresses(
                parse_listen_address(listen_address),
                &build_host_addresses(&["192.0.2.20", "100.101.102.103", "192.0.2.20"]),
                Some("desk.lan"),
            )
            .expect("the port is reachable"),
            ListedInviteAddresses {
                invite_addresses: vec![
                    build_ip_address("192.0.2.20"),
                    build_ip_address("100.101.102.103"),
                    InviteAddress::HostName("desk.local".to_string()),
                ],
                left_out_address_count: 0,
            },
            "for {listen_address}"
        );
    }
}

#[test]
fn a_machine_with_no_name_or_too_long_a_label_gives_its_addresses_alone() {
    let host_addresses = build_host_addresses(&["192.0.2.20"]);
    let too_long_label = "a".repeat(250);

    for host_name in [None, Some(too_long_label.as_str())] {
        assert_eq!(
            list_invite_addresses(
                parse_listen_address("0.0.0.0:7654"),
                &host_addresses,
                host_name
            )
            .expect("the port is reachable")
            .invite_addresses,
            vec![build_ip_address("192.0.2.20")]
        );
    }
}

#[test]
fn a_port_on_one_address_gives_that_address_alone() {
    for (listen_address, expected_address) in [
        ("192.0.2.20:7654", "192.0.2.20"),
        ("[2001:db8::20]:7654", "2001:db8::20"),
        ("[::ffff:192.0.2.20]:7654", "192.0.2.20"),
    ] {
        assert_eq!(
            list_invite_addresses(parse_listen_address(listen_address), &[], Some("desk"))
                .expect("the port is reachable"),
            ListedInviteAddresses {
                invite_addresses: vec![build_ip_address(expected_address)],
                left_out_address_count: 0,
            }
        );
    }
}

#[test]
fn more_addresses_than_a_code_holds_keep_the_first_ones_and_the_local_name() {
    let host_address_texts: Vec<String> = (1..=20)
        .map(|last_octet| format!("192.0.2.{last_octet}"))
        .collect();
    let host_address_texts: Vec<&str> = host_address_texts.iter().map(String::as_str).collect();
    let remote_listen_address = parse_listen_address("0.0.0.0:7654");
    let host_addresses = build_host_addresses(&host_address_texts);

    let named_addresses =
        list_invite_addresses(remote_listen_address, &host_addresses, Some("desk"))
            .expect("the port is reachable");
    assert_eq!(named_addresses.invite_addresses.len(), 16);
    assert_eq!(
        named_addresses.invite_addresses[14],
        build_ip_address("192.0.2.15")
    );
    assert_eq!(
        named_addresses.invite_addresses[15],
        InviteAddress::HostName("desk.local".to_string())
    );
    assert_eq!(named_addresses.left_out_address_count, 5);

    let unnamed_addresses = list_invite_addresses(remote_listen_address, &host_addresses, None)
        .expect("the port is reachable");
    assert_eq!(
        unnamed_addresses.invite_addresses.last(),
        Some(&build_ip_address("192.0.2.16"))
    );
    assert_eq!(unnamed_addresses.left_out_address_count, 4);
}

#[test]
fn a_port_no_other_machine_reaches_gives_no_address() {
    for (listen_address, address_kind) in [
        ("127.0.0.1:7654", "a loopback address"),
        ("[::1]:7654", "a loopback address"),
        ("[::ffff:127.0.0.1]:7654", "a loopback address"),
        ("[fe80::1]:7654", "an IPv6 link-local address"),
    ] {
        let remote_listen_address = parse_listen_address(listen_address);
        assert_eq!(
            list_invite_addresses(remote_listen_address, &[], Some("desk")),
            Err(InviteAddressError::NotReachable {
                remote_listen_address,
                address_kind,
            })
        );
    }
    assert_eq!(
        list_invite_addresses(parse_listen_address("0.0.0.0:7654"), &[], Some("desk")),
        Err(InviteAddressError::NoNetworkAddress)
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
