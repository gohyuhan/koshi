//! TCP ports that a test names before anything listens on them.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU16, Ordering};

/// The first port [`find_unassigned_port`] can give.
const FIRST_UNASSIGNED_PORT: u16 = 20_000;

/// How many ports [`find_unassigned_port`] can give: 20000 to 29999.
const UNASSIGNED_PORT_COUNT: u16 = 10_000;

/// A port from 20000 to 29999 that is free on each of `listen_addresses`. No
/// two calls in this process give the same port.
///
/// The default range an operating system takes a port from for a bind to port
/// `0` and for an outgoing connection starts at 32768 on Linux and at 49152 on
/// macOS and Windows. No such bind or connection takes a port this function
/// gives.
///
/// The process id picks the port the search starts at. Two processes whose ids
/// follow each other start 100 ports apart.
///
/// # Panics
/// When every port of the range was given or is taken.
pub fn find_unassigned_port(listen_addresses: &[IpAddr]) -> u16 {
    static TRIED_PORT_COUNT: AtomicU16 = AtomicU16::new(0);
    let start_offset = (std::process::id() % 100) as u16 * 100;
    loop {
        let tried_port_count = TRIED_PORT_COUNT.fetch_add(1, Ordering::Relaxed);
        assert!(
            tried_port_count < UNASSIGNED_PORT_COUNT,
            "no port from 20000 to 29999 is free"
        );
        let port =
            FIRST_UNASSIGNED_PORT + (start_offset + tried_port_count) % UNASSIGNED_PORT_COUNT;
        let is_port_free = listen_addresses
            .iter()
            .all(|listen_address| TcpListener::bind((*listen_address, port)).is_ok());
        if is_port_free {
            return port;
        }
    }
}

/// `127.0.0.1` with a port of [`find_unassigned_port`]. Nothing listens on it.
///
/// # Panics
/// As [`find_unassigned_port`] states.
pub fn find_unassigned_loopback_address() -> SocketAddr {
    let loopback_address = IpAddr::from(Ipv4Addr::LOCALHOST);
    SocketAddr::new(loopback_address, find_unassigned_port(&[loopback_address]))
}

#[cfg(test)]
mod tests;
