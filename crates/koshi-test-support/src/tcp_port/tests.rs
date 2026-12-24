//! Tests of the ports a test names before anything listens on them.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::TcpStream;

use super::*;

#[test]
fn each_call_gives_another_port_of_the_range_that_binds() {
    let ports: Vec<u16> = (0..50)
        .map(|_| find_unassigned_port(&[Ipv4Addr::LOCALHOST.into(), Ipv4Addr::UNSPECIFIED.into()]))
        .collect();

    assert_eq!(ports.iter().collect::<HashSet<_>>().len(), 50);
    for port in ports {
        assert!((20_000..30_000).contains(&port), "{port}");
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("the port is free");
    }
}

#[test]
fn a_loopback_address_has_no_listener() {
    let loopback_address = find_unassigned_loopback_address();

    assert_eq!(loopback_address.ip(), Ipv4Addr::LOCALHOST);
    assert_eq!(
        TcpStream::connect(loopback_address)
            .expect_err("nothing listens there")
            .kind(),
        ErrorKind::ConnectionRefused
    );
}
