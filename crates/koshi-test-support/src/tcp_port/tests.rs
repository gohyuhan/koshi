//! Tests of the ports a test names before anything listens on them.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};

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
fn a_port_with_a_listener_is_not_free() {
    let held_listener =
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("the operating system gives a port");
    let held_port = held_listener
        .local_addr()
        .expect("the listener has an address")
        .port();

    assert!(!is_port_free(Ipv4Addr::UNSPECIFIED.into(), held_port));
    #[cfg(unix)]
    assert!(!is_port_free(Ipv4Addr::LOCALHOST.into(), held_port));
}

#[cfg(unix)]
#[test]
fn a_port_with_a_listener_on_one_address_is_not_free_at_every_address() {
    // Linux gives the machine every address of 127.0.0.0/8. Other systems give
    // it 127.0.0.1 only.
    let held_address = if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    };
    let held_listener =
        TcpListener::bind((held_address, 0)).expect("the operating system gives a port");
    let held_port = held_listener
        .local_addr()
        .expect("the listener has an address")
        .port();

    assert!(!is_port_free(Ipv4Addr::UNSPECIFIED.into(), held_port));
    assert_eq!(
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, held_port)).is_ok(),
        !cfg!(target_os = "linux")
    );
}

/// A program that starts gets a copy of every open socket of this process until its
/// own code runs.
#[cfg(unix)]
#[test]
fn a_port_is_closed_and_binds_while_other_programs_start() {
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    let should_stop = AtomicBool::new(false);
    let mut unusable_ports = Vec::new();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !should_stop.load(Ordering::Relaxed) {
                    Command::new("true").status().expect("the program runs");
                }
            });
        }
        for _ in 0..500 {
            let loopback_address = find_unassigned_loopback_address();
            let is_closed = TcpStream::connect(loopback_address)
                .is_err_and(|connect_error| connect_error.kind() == ErrorKind::ConnectionRefused);
            if !is_closed || TcpListener::bind(loopback_address).is_err() {
                unusable_ports.push(loopback_address.port());
            }
        }
        should_stop.store(true, Ordering::Relaxed);
    });

    assert_eq!(unusable_ports, Vec::<u16>::new());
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
