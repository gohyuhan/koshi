//! TCP ports that a test names before anything listens on them, and ports that a
//! listener gave back.

use std::io::ErrorKind;
#[cfg(all(unix, not(target_os = "linux")))]
use std::net::TcpStream;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

/// The first port [`find_unassigned_port`] can give.
const FIRST_UNASSIGNED_PORT: u16 = 20_000;

/// How many ports [`find_unassigned_port`] can give: 20000 to 29999.
const UNASSIGNED_PORT_COUNT: u16 = 10_000;

/// A port from 20000 to 29999 that is free on each of `listen_addresses`. No
/// two calls in this process give the same port. On Unix this function never
/// listens on the port.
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
        if listen_addresses
            .iter()
            .all(|listen_address| is_port_free(*listen_address, port))
        {
            return port;
        }
    }
}

/// Whether a socket with `SO_REUSEADDR` binds to `port` at `listen_address`. It
/// does not listen, and closes at once. `0.0.0.0` and `::` stand for every
/// address of this machine: with a listener on `127.0.0.2:20000`, port 20000 is
/// free at `127.0.0.1` and not free at `0.0.0.0`.
#[cfg(target_os = "linux")]
fn is_port_free(listen_address: IpAddr, port: u16) -> bool {
    use rustix::net::{bind, socket_with, sockopt, AddressFamily, SocketFlags, SocketType};

    let address_family = match listen_address {
        IpAddr::V4(_) => AddressFamily::INET,
        IpAddr::V6(_) => AddressFamily::INET6,
    };
    socket_with(
        address_family,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .and_then(|probe_socket| {
        sockopt::set_socket_reuseaddr(&probe_socket, true)?;
        bind(&probe_socket, &SocketAddr::new(listen_address, port))
    })
    .is_ok()
}

/// How long [`is_port_free`] waits for an answer to its connection.
#[cfg(all(unix, not(target_os = "linux")))]
const CONNECT_WAIT_DURATION: Duration = Duration::from_millis(250);

/// Whether nothing answers a connection to `port` at `listen_address`, an address
/// of this machine: the connection is refused, or a firewall drops it and
/// [`CONNECT_WAIT_DURATION`] ends. `0.0.0.0` and `::` stand for the loopback
/// address. A listener on one other address does not stop a bind to `0.0.0.0`
/// or `::` on these systems.
#[cfg(all(unix, not(target_os = "linux")))]
fn is_port_free(listen_address: IpAddr, port: u16) -> bool {
    let connect_result = TcpStream::connect_timeout(
        &SocketAddr::new(listen_address, port),
        CONNECT_WAIT_DURATION,
    );
    match connect_result {
        Ok(_) => false,
        Err(connect_error) => matches!(
            connect_error.kind(),
            ErrorKind::ConnectionRefused | ErrorKind::TimedOut
        ),
    }
}

/// Whether a listener opens on `port` at `listen_address`. It closes at once.
#[cfg(windows)]
fn is_port_free(listen_address: IpAddr, port: u16) -> bool {
    TcpListener::bind((listen_address, port)).is_ok()
}

/// `127.0.0.1` with a port of [`find_unassigned_port`]. Nothing listens on it.
///
/// # Panics
/// As [`find_unassigned_port`] states.
pub fn find_unassigned_loopback_address() -> SocketAddr {
    let loopback_address = IpAddr::from(Ipv4Addr::LOCALHOST);
    SocketAddr::new(loopback_address, find_unassigned_port(&[loopback_address]))
}

/// How long [`bind_released_address`] waits for the last copy of a closed
/// listener to go.
const RELEASE_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// Listen on `released_address`, which a listener of this process gave back.
///
/// A child process that another test starts holds a copy of every open socket
/// from its creation until its program runs. A listener that closes in that time
/// keeps its port until then, and this function binds again.
///
/// # Panics
/// When the address is still in use after 5 seconds, and at once for every other
/// failure of the bind.
pub fn bind_released_address(released_address: SocketAddr) -> TcpListener {
    let deadline = Instant::now() + RELEASE_TIMEOUT_DURATION;
    loop {
        match TcpListener::bind(released_address) {
            Ok(tcp_listener) => return tcp_listener,
            Err(bind_error)
                if bind_error.kind() == ErrorKind::AddrInUse && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(bind_error) => panic!("{released_address} was not given back: {bind_error}"),
        }
    }
}

#[cfg(test)]
mod tests;
