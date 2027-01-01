//! Tests for the TLS stream: the certificate fingerprint, what the
//! fingerprint verifier accepts and refuses, the refusal of a server that
//! presents the expected certificate without its private key, the protocol
//! version a dial offers, the key exchange groups the provider offers and the
//! one a handshake settles on, the frames that cross a real loopback
//! stream, the cause a failed dial carries and the words it prints, the
//! deadline a handshake, an opening exchange, a read and a write finish
//! inside, against a peer that answers nothing and against one that sends a
//! byte at a time, which address of a server a dial reaches and that no other
//! one reads a frame, how a read ends when the peer closes the stream, cuts it
//! or sends bytes that do not decrypt, how much of one write is taken, both
//! ends writing at once over a slow link, the socket timeouts a deadline and
//! an idle timeout set and take away, and the reads and writes an idle timeout
//! ends and lets finish.
//!
//! The loopback tests bind `127.0.0.1:0`, so the operating system picks a free
//! port and two runs of the suite never meet on one address. A test that dials
//! an address nothing listens on takes it from
//! [`find_unassigned_loopback_address`].

use std::io;
use std::net::TcpListener;
use std::sync::mpsc;

use koshi_core::ids::SessionId;
use koshi_test_support::tcp_port::find_unassigned_loopback_address;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{NamedGroup, ServerConfig, ServerConnection};

use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::forward_stream::{ForwardStreamEngine, ForwardStreamRole};
use crate::protocol::ConnectionToken;
use crate::remote_invites::CollectRefusal;
use crate::remote_wire::{
    generate_session_start_id, open_remote_connection, open_remote_connection_with_request,
    request_invite_collect, InviteCollectAnswer, InviteCollectError, OpenedRemoteConnection,
    RemoteClientFrame, RemoteRequest, RemoteServerFrame, RemoteSessionListing, RemoteSessionRow,
    MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION,
};
use crate::transfer::TransferStop;
use crate::transport::{
    build_frame_halves, connect_first_reachable_address, order_addresses_by_family, Deadlined,
    CONNECTION_ATTEMPT_DELAY_DURATION,
};

/// How long a loopback handshake and the frames after it have to finish: 10
/// seconds.
const LOOPBACK_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// The timeout the deadline tests give a dial: 300 ms.
const SHORT_TIMEOUT_DURATION: Duration = Duration::from_millis(300);

/// How far past its timeout a dial in the deadline tests may still return: 3
/// seconds. A dial that returns after that fails its test.
const DEADLINE_SLACK_DURATION: Duration = Duration::from_secs(3);

/// The timeout the opening-exchange tests give a dial: 1 second, longer than
/// a loopback handshake takes and shorter than the byte-by-byte send and the
/// pause that follow it.
const OPENING_TIMEOUT_DURATION: Duration = Duration::from_secs(1);

/// How long a server waits before the frame it sends after the answer: 1.5
/// seconds, past [`OPENING_TIMEOUT_DURATION`].
const PAUSE_AFTER_OPENING_RESPONSE_DURATION: Duration = Duration::from_millis(1500);

/// How long [`send_test_drip_bytes`] waits between the bytes it sends.
const DRIP_INTERVAL_DURATION: Duration = Duration::from_millis(50);

/// How many bytes [`send_test_drip_bytes`] sends after the header: 200. At one
/// byte every [`DRIP_INTERVAL_DURATION`] the send lasts 10 seconds, longer than
/// [`SHORT_TIMEOUT_DURATION`] or [`OPENING_TIMEOUT_DURATION`] plus
/// [`DEADLINE_SLACK_DURATION`].
const DRIP_BYTE_COUNT: usize = 200;

/// A fingerprint no test certificate has: 64 `0` characters. The dials that
/// end before a certificate arrives expect it.
const UNMATCHED_CERTIFICATE_FINGERPRINT: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// The header of a TLS record of `tls_record_type`, the version, and a payload of 256
/// bytes. The drip helper that follows never reaches that many, so the TLS record is
/// never whole and the reader keeps wanting more.
fn build_test_tls_record_header(tls_record_type: u8) -> [u8; 5] {
    [tls_record_type, 0x03, 0x03, 0x01, 0x00]
}

/// Send `record_header` and then one byte every [`DRIP_INTERVAL_DURATION`], stopping early when the
/// peer has closed the socket.
fn send_test_drip_bytes(socket: &mut TcpStream, record_header: [u8; 5]) {
    if socket.write_all(&record_header).is_err() {
        return;
    }
    for _ in 0..DRIP_BYTE_COUNT {
        std::thread::sleep(DRIP_INTERVAL_DURATION);
        if socket.write_all(&[0]).is_err() {
            return;
        }
    }
}

/// The name a verifier is handed. Never checked: the fingerprint is what a
/// server is recognised by.
fn build_test_server_name() -> ServerName<'static> {
    ServerName::try_from("127.0.0.1".to_string()).expect("a loopback address is a server name")
}

/// Ask `fingerprint_verifier` about `certificate_der_bytes`.
fn verify_test_certificate(
    fingerprint_verifier: &FingerprintVerifier,
    certificate_der_bytes: &[u8],
) -> Result<ServerCertVerified, rustls::Error> {
    fingerprint_verifier.verify_server_cert(
        &CertificateDer::from(certificate_der_bytes.to_vec()),
        &[],
        &build_test_server_name(),
        &[],
        UnixTime::since_unix_epoch(Duration::from_secs(1_700_000_000)),
    )
}

#[test]
fn the_fingerprint_is_the_sha256_as_sixty_four_lowercase_hex_characters() {
    assert_eq!(
        compute_certificate_fingerprint(&[]),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn the_expected_fingerprint_is_taken_and_every_other_one_is_refused() {
    let expected_certificate_fingerprint =
        compute_certificate_fingerprint(b"the first certificate");
    let fingerprint_verifier = FingerprintVerifier::from_optional_certificate_fingerprint(Some(
        &expected_certificate_fingerprint,
    ));
    assert_eq!(
        fingerprint_verifier.get_presented_certificate_fingerprint(),
        None
    );
    verify_test_certificate(&fingerprint_verifier, b"the first certificate")
        .expect("the expected certificate is taken");
    assert_eq!(
        fingerprint_verifier.get_presented_certificate_fingerprint(),
        Some(expected_certificate_fingerprint.clone())
    );

    let fingerprint_verifier = FingerprintVerifier::from_optional_certificate_fingerprint(Some(
        &expected_certificate_fingerprint,
    ));
    let verification_error = verify_test_certificate(&fingerprint_verifier, b"another certificate")
        .expect_err("another certificate is refused");
    assert_eq!(
        verification_error,
        rustls::Error::General(format!(
            "the expected certificate is sha256:{expected_certificate_fingerprint}, the server \
             presented sha256:{}",
            compute_certificate_fingerprint(b"another certificate")
        ))
    );
    assert_eq!(
        fingerprint_verifier.get_presented_certificate_fingerprint(),
        Some(compute_certificate_fingerprint(b"another certificate"))
    );
}

#[test]
fn a_port_nothing_listens_on_refuses_the_dial_and_names_the_way_to_open_it() {
    let server_address = find_unassigned_loopback_address();

    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a port nothing listens on refuses the connection");

    let rendered_error = ipc_error.to_string();
    let IpcError::ConnectRefused {
        server_address: named_server_address,
    } = ipc_error
    else {
        panic!("a refused connection is its own failure, not a transport failure");
    };
    assert_eq!(named_server_address, server_address.to_string());
    assert_eq!(
        rendered_error,
        format!(
            "{server_address} refused the connection: nothing is listening on that port. \
             if remote access is not enabled on that machine, run `koshi invite` \
             there to open the port"
        )
    );
}

#[test]
fn a_dial_whose_first_address_refuses_connects_to_the_next_one() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let listening_address = listener.local_addr().expect("read the bound address");
    let refusing_address = find_unassigned_loopback_address();

    let (_socket, reached_address) = connect_first_reachable_address(
        "laptop.example:7654",
        vec![refusing_address, listening_address],
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the second address connects");

    assert_eq!(reached_address, listening_address);
}

/// Start a write on `writing_socket` that waits on the socket, on a thread of
/// its own, and hand back the thread. The thread writes 64 MiB at a time
/// until a write fails, and returns that failure. `peer_socket` reads the
/// first byte: the thread's first write has started, and it still holds
/// about 64 MiB, more than the socket's buffers take.
fn start_waiting_socket_write(
    mut writing_socket: TcpStream,
    peer_socket: &mut TcpStream,
) -> std::thread::JoinHandle<io::Error> {
    writing_socket
        .set_write_timeout(Some(LOOPBACK_TIMEOUT_DURATION))
        .expect("bound the writes");
    let writing_thread = std::thread::spawn(move || {
        let chunk_bytes = vec![7u8; 64 * 1024 * 1024];
        loop {
            if let Err(write_error) = writing_socket.write(&chunk_bytes) {
                return write_error;
            }
        }
    });
    let mut first_byte = [0u8; 1];
    peer_socket
        .read_exact(&mut first_byte)
        .expect("the thread's first write starts");
    writing_thread
}

#[test]
fn shutting_down_a_socket_whose_peer_closed_its_end_ends_a_waiting_write_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let writing_socket = TcpStream::connect(listener.local_addr().expect("read the bound address"))
        .expect("connect");
    let (mut peer_socket, _) = listener.accept().expect("accept");
    peer_socket
        .shutdown(Shutdown::Write)
        .expect("close the peer's end");
    let control_socket = writing_socket.try_clone().expect("clone the socket");
    let writing_thread = start_waiting_socket_write(writing_socket, &mut peer_socket);

    let shutdown_started_at = Instant::now();
    shut_down_tcp_stream(&control_socket);
    let write_error = writing_thread.join().expect("the writing thread ends");
    let write_end_duration = shutdown_started_at.elapsed();

    // On macOS a write still copying its bytes when the shutdown comes fails
    // with `ECONNRESET` (`shut_down_tcp_stream`).
    #[cfg(target_os = "macos")]
    assert!(
        [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset].contains(&write_error.kind()),
        "the write failed with {write_error}"
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    assert_eq!(write_error.kind(), io::ErrorKind::BrokenPipe);
    // WSAEINTR (10004) or WSAESHUTDOWN (10058): the waiting send was
    // cancelled, and the next send fails with one of the two.
    // WSAECONNABORTED (10053): the cancel cut a send that had copied part of
    // its bytes, and Winsock reset the connection (`shut_down_tcp_stream`).
    #[cfg(windows)]
    assert!(
        [Some(10004), Some(10053), Some(10058)].contains(&write_error.raw_os_error()),
        "the write failed with {write_error}"
    );
    assert!(
        write_end_duration < DEADLINE_SLACK_DURATION,
        "the write ended {write_end_duration:?} after the shutdown"
    );
    drop(peer_socket);
}

#[test]
fn shutting_down_a_socket_ends_a_waiting_write_while_the_peer_stays_open() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let writing_socket = TcpStream::connect(listener.local_addr().expect("read the bound address"))
        .expect("connect");
    let (mut peer_socket, _) = listener.accept().expect("accept");
    let control_socket = writing_socket.try_clone().expect("clone the socket");
    let writing_thread = start_waiting_socket_write(writing_socket, &mut peer_socket);

    let shutdown_started_at = Instant::now();
    shut_down_tcp_stream(&control_socket);
    let write_error = writing_thread.join().expect("the writing thread ends");
    let write_end_duration = shutdown_started_at.elapsed();

    // On macOS a write still copying its bytes when the shutdown comes fails
    // with `ECONNRESET` (`shut_down_tcp_stream`).
    #[cfg(target_os = "macos")]
    assert!(
        [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset].contains(&write_error.kind()),
        "the write failed with {write_error}"
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    assert_eq!(write_error.kind(), io::ErrorKind::BrokenPipe);
    // WSAEINTR (10004) or WSAESHUTDOWN (10058): the waiting send was
    // cancelled, and the next send fails with one of the two.
    // WSAECONNABORTED (10053): the cancel cut a send that had copied part of
    // its bytes, and Winsock reset the connection (`shut_down_tcp_stream`).
    #[cfg(windows)]
    assert!(
        [Some(10004), Some(10053), Some(10058)].contains(&write_error.raw_os_error()),
        "the write failed with {write_error}"
    );
    assert!(
        write_end_duration < DEADLINE_SLACK_DURATION,
        "the write ended {write_end_duration:?} after the shutdown"
    );
    drop(peer_socket);
}

#[test]
fn shutting_down_a_socket_ends_a_read_waiting_on_it_with_the_end_of_the_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let mut reading_socket =
        TcpStream::connect(listener.local_addr().expect("read the bound address"))
            .expect("connect");
    let (peer_socket, _) = listener.accept().expect("accept");
    reading_socket
        .set_read_timeout(Some(LOOPBACK_TIMEOUT_DURATION))
        .expect("bound the reads");
    let control_socket = reading_socket.try_clone().expect("clone the socket");
    let (read_started_sender, read_started_receiver) = mpsc::channel();
    let reading_thread = std::thread::spawn(move || {
        let mut read_bytes = [0u8; 16];
        let mut read_error_codes = Vec::new();
        read_started_sender.send(()).expect("the test waits");
        loop {
            match reading_socket.read(&mut read_bytes) {
                Ok(0) => return read_error_codes,
                Ok(read_byte_count) => panic!("the silent peer sent {read_byte_count} bytes"),
                Err(read_error) => read_error_codes.push(read_error.raw_os_error()),
            }
        }
    });
    read_started_receiver
        .recv()
        .expect("the reading thread starts");

    let shutdown_started_at = Instant::now();
    shut_down_tcp_stream(&control_socket);
    let read_error_codes = reading_thread.join().expect("the reading thread ends");
    let read_end_duration = shutdown_started_at.elapsed();

    #[cfg(unix)]
    assert_eq!(read_error_codes, Vec::new());
    // WSAEINTR (10004): a recv already waiting is cancelled. A recv that
    // starts after the shutdown returns the end of the stream.
    #[cfg(windows)]
    assert!(
        read_error_codes == vec![Some(10004)] || read_error_codes.is_empty(),
        "the reads failed with {read_error_codes:?}"
    );
    assert!(
        read_end_duration < DEADLINE_SLACK_DURATION,
        "the read ended {read_end_duration:?} after the shutdown"
    );
    drop(peer_socket);
}

#[test]
fn a_dial_hands_back_its_socket_with_tcp_nodelay_set() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let listening_address = listener.local_addr().expect("read the bound address");

    let (socket, _) = connect_first_reachable_address(
        "laptop.example:7654",
        vec![listening_address],
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the address connects");

    assert!(socket.nodelay().expect("read TCP_NODELAY"));
}

#[test]
fn a_dial_whose_first_address_fails_starts_the_next_one_before_the_attempt_delay() {
    // A TCP connect to the broadcast address fails before any packet is sent.
    // The deadline falls at the attempt delay, so only a dial started by that
    // failure connects before it.
    let broadcast_address: SocketAddr = "255.255.255.255:9".parse().expect("an IPv4 address");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let listening_address = listener.local_addr().expect("read the bound address");

    let (_socket, reached_address) = connect_first_reachable_address(
        "laptop.example:7654",
        vec![broadcast_address, listening_address],
        Instant::now() + CONNECTION_ATTEMPT_DELAY_DURATION,
    )
    .expect("the second address connects");

    assert_eq!(reached_address, listening_address);
}

#[test]
fn a_dial_tries_the_other_address_family_second() {
    // The lookup order is the refusing IPv4 address, the IPv4 listener, then
    // the IPv6 listener. The second dial goes to the IPv6 listener, which
    // connects before the IPv4 listener's dial is due.
    let refusing_address = find_unassigned_loopback_address();
    let ipv4_listener = TcpListener::bind("127.0.0.1:0").expect("bind IPv4 loopback");
    let ipv4_listening_address = ipv4_listener.local_addr().expect("read the bound address");
    let ipv6_listener = match TcpListener::bind("[::1]:0") {
        Ok(ipv6_listener) => ipv6_listener,
        Err(bind_error) => {
            eprintln!(
                "skipped `a_dial_tries_the_other_address_family_second`: \
                 this machine binds no IPv6 loopback address: {bind_error}"
            );
            return;
        }
    };
    let ipv6_listening_address = ipv6_listener.local_addr().expect("read the bound address");

    let (_socket, reached_address) = connect_first_reachable_address(
        "laptop.example:7654",
        vec![
            refusing_address,
            ipv4_listening_address,
            ipv6_listening_address,
        ],
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("an address connects");

    assert_eq!(reached_address, ipv6_listening_address);
}

#[test]
fn a_dial_whose_every_address_refuses_reports_the_refusal() {
    let first_refusing_address = find_unassigned_loopback_address();
    let second_refusing_address = find_unassigned_loopback_address();

    let dial_result = connect_first_reachable_address(
        "laptop.example:7654",
        vec![first_refusing_address, second_refusing_address],
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    );

    let Err(IpcError::ConnectRefused { server_address }) = dial_result else {
        panic!("a dial every address refuses is refused");
    };
    assert_eq!(server_address, "laptop.example:7654");
}

#[test]
fn a_dial_whose_every_address_fails_reports_the_failure_of_the_first_address_dialled() {
    // A TCP connect to the broadcast address fails before any packet is sent,
    // with an error that is neither a refusal nor a timeout.
    let broadcast_address: SocketAddr = "255.255.255.255:9".parse().expect("an IPv4 address");
    let refusing_address = find_unassigned_loopback_address();

    let refused_first_result = connect_first_reachable_address(
        "laptop.example:7654",
        vec![refusing_address, broadcast_address],
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    );
    let broadcast_first_result = connect_first_reachable_address(
        "laptop.example:7654",
        vec![broadcast_address, refusing_address],
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    );

    let Err(IpcError::ConnectRefused { server_address }) = refused_first_result else {
        panic!("a dial whose first address refuses reports the refusal");
    };
    assert_eq!(server_address, "laptop.example:7654");
    let broadcast_connect_error =
        TcpStream::connect_timeout(&broadcast_address, LOOPBACK_TIMEOUT_DURATION)
            .expect_err("the broadcast address cannot be dialled");
    let Err(IpcError::Transport { error_detail }) = broadcast_first_result else {
        panic!("a dial whose first address cannot be reached reports that failure");
    };
    assert_eq!(
        error_detail,
        format!("laptop.example:7654 could not be reached: {broadcast_connect_error}")
    );
}

#[test]
fn a_dial_whose_first_address_stays_silent_connects_to_the_next_one_after_the_attempt_delay() {
    // A connect to 127.0.0.2 port 9 is refused at once, or, where 127.0.0.2
    // is routed to the loopback interface and not held by it, gets no answer.
    let silent_address: SocketAddr = "127.0.0.2:9".parse().expect("a loopback address");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let listening_address = listener.local_addr().expect("read the bound address");

    let dial_started_at = Instant::now();
    let (_socket, reached_address) = connect_first_reachable_address(
        "laptop.example:7654",
        vec![silent_address, listening_address],
        dial_started_at + LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the second address connects");
    let dial_duration = dial_started_at.elapsed();

    assert_eq!(reached_address, listening_address);
    assert!(
        dial_duration < CONNECTION_ATTEMPT_DELAY_DURATION + DEADLINE_SLACK_DURATION,
        "the dial took {dial_duration:?}"
    );
}

#[test]
fn addresses_are_dialled_with_the_two_families_taking_turns() {
    let parse_address =
        |address_text: &str| -> SocketAddr { address_text.parse().expect("a socket address") };
    let first_ipv6_address = parse_address("[2001:db8::1]:7654");
    let second_ipv6_address = parse_address("[2001:db8::2]:7654");
    let first_ipv4_address = parse_address("192.0.2.1:7654");
    let second_ipv4_address = parse_address("192.0.2.2:7654");
    let third_ipv4_address = parse_address("192.0.2.3:7654");

    assert_eq!(
        order_addresses_by_family(vec![
            first_ipv6_address,
            second_ipv6_address,
            first_ipv4_address,
            second_ipv4_address,
            third_ipv4_address,
        ]),
        vec![
            first_ipv6_address,
            first_ipv4_address,
            second_ipv6_address,
            second_ipv4_address,
            third_ipv4_address,
        ]
    );
    assert_eq!(
        order_addresses_by_family(vec![
            first_ipv4_address,
            first_ipv6_address,
            second_ipv4_address
        ]),
        vec![first_ipv4_address, first_ipv6_address, second_ipv4_address]
    );
    assert_eq!(
        order_addresses_by_family(Vec::new()),
        Vec::<SocketAddr>::new()
    );
}

#[test]
fn expired_hostname_dial_stops_before_the_system_lookup() {
    let server_address = "host.invalid:1";
    let failure = dial_tls_stream(
        server_address,
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        Duration::ZERO,
    )
    .expect_err("the deadline has passed");
    let IpcError::ConnectTimedOut {
        server_address: target,
    } = failure
    else {
        panic!("the expired dial attempted a lookup: {failure:?}");
    };
    assert_eq!(target, server_address);
}

#[test]
fn a_dial_with_no_time_left_times_out_before_it_connects() {
    // A zero timeout ends the dial before it opens a socket.
    let server_address = "127.0.0.1:1";

    let ipc_error = dial_tls_stream(
        server_address,
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        Duration::ZERO,
    )
    .expect_err("a dial with no time left never connects");

    let rendered_error = ipc_error.to_string();
    let IpcError::ConnectTimedOut {
        server_address: named_server_address,
    } = ipc_error
    else {
        panic!("a connect with no time left is a timeout, not a transport failure");
    };
    assert_eq!(named_server_address, server_address);
    assert_eq!(
        rendered_error,
        "connecting to 127.0.0.1:1 timed out: nothing answered. check that the machine is up, \
         the address and port are right, and the network path allows it. if that machine \
         runs a firewall, allow koshi in it"
    );
}

#[test]
fn a_failed_handshake_names_the_address_and_the_reason() {
    assert_eq!(
        IpcError::TlsHandshakeFailed {
            server_address: "laptop.local:7654".to_string(),
            error_detail: "the TLS handshake did not finish in time".to_string(),
        }
        .to_string(),
        "the TLS handshake with laptop.local:7654 failed: \
         the TLS handshake did not finish in time"
    );
}

#[test]
fn a_server_that_answers_nothing_ends_the_dial_at_the_deadline() {
    // Bound and never accepted: the operating system's backlog completes the
    // TCP connection, so the dial reaches the handshake and waits there.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let handshake_started_at = Instant::now();
    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        SHORT_TIMEOUT_DURATION,
    )
    .expect_err("a server that sends nothing never finishes the handshake");
    let handshake_elapsed_duration = handshake_started_at.elapsed();

    let IpcError::TlsHandshakeFailed {
        server_address: named_server_address,
        error_detail,
    } = ipc_error
    else {
        panic!("a handshake that ran out of time is a handshake failure");
    };
    assert_eq!(named_server_address, server_address.to_string());
    assert_eq!(error_detail, "the TLS handshake did not finish in time");
    assert!(
        handshake_elapsed_duration < SHORT_TIMEOUT_DURATION + DEADLINE_SLACK_DURATION,
        "the dial returned {handshake_elapsed_duration:?} after it started, inside its {SHORT_TIMEOUT_DURATION:?} timeout"
    );
}

#[test]
fn a_server_that_sends_one_byte_at_a_time_ends_the_dial_at_the_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        send_test_drip_bytes(&mut socket, build_test_tls_record_header(0x16));
    });

    let handshake_started_at = Instant::now();
    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        SHORT_TIMEOUT_DURATION,
    )
    .expect_err("a server that drips its bytes never finishes the handshake");
    let handshake_elapsed_duration = handshake_started_at.elapsed();

    let IpcError::TlsHandshakeFailed {
        server_address: named_server_address,
        error_detail,
    } = ipc_error
    else {
        panic!("a handshake that ran out of time is a handshake failure");
    };
    assert_eq!(named_server_address, server_address.to_string());
    assert_eq!(error_detail, "the TLS handshake did not finish in time");
    assert!(
        handshake_elapsed_duration < SHORT_TIMEOUT_DURATION + DEADLINE_SLACK_DURATION,
        "the dial returned {handshake_elapsed_duration:?} after it started, inside its {SHORT_TIMEOUT_DURATION:?} timeout, \
         though the server kept it fed with a byte every {DRIP_INTERVAL_DURATION:?}"
    );
    let _ = server_thread.join();
}

/// A server configuration serving a fresh self-signed certificate with
/// `crypto_provider`, and the fingerprint of that certificate.
fn build_server_config_with_provider(
    crypto_provider: Arc<CryptoProvider>,
) -> (ServerConfig, String) {
    let generated_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("generate a self-signed certificate");
    let certificate_der_bytes = generated_certificate.cert.der().to_vec();
    let certificate_fingerprint = compute_certificate_fingerprint(&certificate_der_bytes);
    let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        generated_certificate.signing_key.serialize_der(),
    ));
    let server_config = ServerConfig::builder_with_provider(crypto_provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate_der_bytes)],
            private_key,
        )
        .expect("a certificate and its key make a server configuration");
    (server_config, certificate_fingerprint)
}

/// A TLS configuration serving a fresh self-signed certificate, the way this
/// machine's own certificate is served, and the fingerprint of that
/// certificate.
fn build_fresh_server_config() -> (ServerConfig, String) {
    build_server_config_with_provider(build_remote_crypto_provider())
}

/// A server configuration whose key exchange list holds `X25519` alone, and
/// the fingerprint of the fresh self-signed certificate it serves.
fn build_classical_only_server_config() -> (ServerConfig, String) {
    let mut crypto_provider = rustls::crypto::aws_lc_rs::default_provider();
    crypto_provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
    build_server_config_with_provider(Arc::new(crypto_provider))
}

/// The one session a loopback server reports.
fn build_remote_session_row() -> RemoteSessionRow {
    RemoteSessionRow {
        session_id: SessionId::new(),
        session_name: "quiet-lake".to_string(),
        started_by: None,
    }
}

/// Serve `server_config` on a loopback port, dial it expecting
/// `certificate_fingerprint`, and report the key exchange group the handshake
/// settled on.
fn negotiate_key_exchange_group(
    server_config: ServerConfig,
    certificate_fingerprint: &str,
) -> Option<NamedGroup> {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        tls_connection
            .negotiated_key_exchange_group()
            .map(|key_exchange_group| key_exchange_group.name())
    });

    let (_reader, _writer) = dial_tls_stream(
        &server_address.to_string(),
        certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    server_thread.join().expect("the server thread finishes")
}

/// Two koshi peers settle on `X25519MLKEM768`: the X25519 elliptic curve
/// combined with ML-KEM-768, the post-quantum key encapsulation mechanism.
#[test]
fn a_loopback_handshake_settles_on_the_hybrid_post_quantum_key_exchange() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();

    assert_eq!(
        negotiate_key_exchange_group(server_config, &certificate_fingerprint),
        Some(NamedGroup::X25519MLKEM768)
    );
}

/// A dial to a server whose key exchange list holds `X25519` alone fails:
/// the server finds no group in common and answers `HandshakeFailure`.
#[test]
fn a_dial_to_a_server_that_offers_only_classical_key_exchange_fails_the_handshake() {
    let (server_config, certificate_fingerprint) = build_classical_only_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .map_err(|handshake_error| handshake_error.to_string())
    });

    let dial_result = dial_tls_stream(
        &server_address.to_string(),
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    );

    let Err(IpcError::TlsKeyExchangeRefused {
        server_address: reported_server_address,
    }) = dial_result
    else {
        panic!("the dial refuses the key exchange");
    };
    assert_eq!(reported_server_address, server_address.to_string());
    assert_eq!(
        server_thread.join().expect("the server thread finishes"),
        Err("peer is incompatible: NoKxGroupsInCommon".to_string())
    );
}

/// A client whose key exchange list holds `X25519` alone fails its handshake
/// with a server built on [`build_remote_crypto_provider`].
#[test]
fn a_server_built_on_the_remote_provider_refuses_a_client_that_offers_only_classical_key_exchange()
{
    let (server_config, certificate_fingerprint) =
        build_server_config_with_provider(build_remote_crypto_provider());
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .map_err(|handshake_error| handshake_error.to_string())
    });
    let mut classical_crypto_provider = rustls::crypto::aws_lc_rs::default_provider();
    classical_crypto_provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
    let client_config = ClientConfig::builder_with_provider(Arc::new(classical_crypto_provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(
            FingerprintVerifier::from_optional_certificate_fingerprint(Some(
                &certificate_fingerprint,
            )),
        ))
        .with_no_client_auth();
    let client_connection =
        ClientConnection::new(Arc::new(client_config), build_test_server_name())
            .expect("a client connection");
    let mut tls_connection = rustls::Connection::Client(client_connection);
    let mut socket = TcpStream::connect(server_address).expect("connect to the server");

    let client_handshake_result = run_tls_handshake(
        &mut tls_connection,
        &mut socket,
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    );

    assert_eq!(
        client_handshake_result
            .expect_err("the client handshake fails")
            .to_string(),
        "received fatal alert: HandshakeFailure"
    );
    assert_eq!(
        server_thread.join().expect("the server thread finishes"),
        Err("peer is incompatible: NoKxGroupsInCommon".to_string())
    );
}

#[test]
fn frames_cross_a_loopback_stream_both_ways_once_the_expected_certificate_is_shown() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let session_row = build_remote_session_row();
    let served_session_row = session_row.clone();

    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));

        let opening_frame: RemoteClientFrame =
            frame_reader.recv().expect("the client's opening frame");
        frame_writer
            .send(&RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            })
            .expect("answer the opening frame");
        let requested_frame: RemoteClientFrame =
            frame_reader.recv().expect("the client's next frame");
        frame_writer
            .send(&RemoteServerFrame::Sessions(RemoteSessionListing {
                session_rows: vec![served_session_row],
                has_whole_machine_grant: true,
                unanswered_session_count: 0,
            }))
            .expect("answer the list");
        (opening_frame, requested_frame)
    });

    let (reader, writer) = dial_tls_stream(
        &server_address.to_string(),
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    let (mut frame_reader, mut frame_writer) =
        build_frame_halves(Box::new(reader), Box::new(writer));

    let hello_frame = RemoteClientFrame::Hello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        minimum_protocol_version: 1,
        maximum_protocol_version: 1,
        connection_token: ConnectionToken::from_secret("the secret the operator handed out"),
    };
    frame_writer
        .send(&hello_frame)
        .expect("send the opening frame");
    assert_eq!(
        frame_reader
            .recv::<RemoteServerFrame>()
            .expect("read the answer"),
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        }
    );
    frame_writer
        .send(&RemoteClientFrame::List)
        .expect("ask for the sessions");
    assert_eq!(
        frame_reader
            .recv::<RemoteServerFrame>()
            .expect("read the sessions"),
        RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: vec![session_row],
            has_whole_machine_grant: true,
            unanswered_session_count: 0
        })
    );

    let (opening_frame, requested_frame) =
        server_thread.join().expect("the server thread finished");
    assert_eq!(opening_frame, hello_frame);
    assert_eq!(requested_frame, RemoteClientFrame::List);
}

#[test]
fn a_peer_that_drips_after_the_handshake_ends_a_read_at_the_readers_deadline() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let Ok(server_connection) = ServerConnection::new(Arc::new(server_config)) else {
            return;
        };
        let mut tls_connection = rustls::Connection::Server(server_connection);
        if run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .is_err()
        {
            return;
        }
        send_test_drip_bytes(&mut socket, build_test_tls_record_header(0x17));
    });

    let (mut reader, writer) = dial_tls_stream(
        &server_address.to_string(),
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    reader.set_deadline(Some(Instant::now() + SHORT_TIMEOUT_DURATION));

    let read_started_at = Instant::now();
    let mut frame_length_bytes = [0u8; 4];
    let read_error = reader
        .read_exact(&mut frame_length_bytes)
        .expect_err("bytes sent one at a time never fill a frame");
    let read_elapsed_duration = read_started_at.elapsed();

    assert!(
        is_io_timeout(&read_error),
        "the read ended on the deadline, not on the bytes: {read_error:?}"
    );
    assert!(
        read_elapsed_duration < SHORT_TIMEOUT_DURATION + DEADLINE_SLACK_DURATION,
        "the read returned {read_elapsed_duration:?} after it started, inside its {SHORT_TIMEOUT_DURATION:?} deadline, \
         though the peer kept it fed with a byte every {DRIP_INTERVAL_DURATION:?}"
    );
    // Both halves hold the socket, so both go before the byte-by-byte sender sees it close.
    drop(reader);
    drop(writer);
    let _ = server_thread.join();
}

#[test]
fn a_server_presenting_another_certificate_than_the_expected_one_is_refused() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let Ok(server_connection) = ServerConnection::new(Arc::new(server_config)) else {
            return;
        };
        let mut tls_connection = rustls::Connection::Server(server_connection);
        let _ = run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        );
    });

    // The fingerprint of a certificate this server does not hold.
    let expected_certificate_fingerprint =
        compute_certificate_fingerprint(b"a certificate from another machine");
    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        &expected_certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("another certificate is refused");

    let IpcError::CertificateMismatch {
        server_address: named_server_address,
        expected_certificate_fingerprint: named_expected_certificate_fingerprint,
        presented_certificate_fingerprint,
        saved_server_label,
    } = ipc_error
    else {
        panic!("another certificate is its own refusal, not a transport failure");
    };
    assert_eq!(named_server_address, server_address.to_string());
    assert_eq!(
        named_expected_certificate_fingerprint,
        expected_certificate_fingerprint
    );
    assert_eq!(presented_certificate_fingerprint, certificate_fingerprint);
    assert_eq!(saved_server_label, None);
    let _ = server_thread.join();
}

#[test]
fn a_server_presenting_the_expected_certificate_without_its_private_key_is_refused() {
    // The server presents one certificate and signs the handshake with the
    // private key of another. The certificate check takes the presented
    // certificate, and the handshake signature check refuses the signature.
    let presented_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("generate the presented certificate");
    let signing_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("generate the certificate whose private key signs");
    let presented_certificate_der_bytes = presented_certificate.cert.der().to_vec();
    let presented_certificate_fingerprint =
        compute_certificate_fingerprint(&presented_certificate_der_bytes);
    let crypto_provider = build_crypto_provider();
    let unrelated_signing_key = crypto_provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            signing_certificate.signing_key.serialize_der(),
        )))
        .expect("the provider loads the private key");
    let server_config = ServerConfig::builder_with_provider(crypto_provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(CertifiedKey::new(
            vec![CertificateDer::from(presented_certificate_der_bytes)],
            unrelated_signing_key,
        ))));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let Ok(server_connection) = ServerConnection::new(Arc::new(server_config)) else {
            return;
        };
        let mut tls_connection = rustls::Connection::Server(server_connection);
        let _ = run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        );
    });

    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        &presented_certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a handshake signature the certificate's key did not make is refused");

    let IpcError::TlsHandshakeFailed {
        server_address: named_server_address,
        error_detail,
    } = ipc_error
    else {
        panic!("the presented certificate is the expected one, so the handshake refuses it");
    };
    assert_eq!(named_server_address, server_address.to_string());
    assert_eq!(error_detail, "invalid peer certificate: BadSignature");
    let _ = server_thread.join();
}

/// The type number of the `supported_versions` extension, RFC 8446 section
/// 4.2: `43`.
const SUPPORTED_VERSIONS_EXTENSION_TYPE: u16 = 43;

/// The protocol versions the `supported_versions` extension of one
/// ClientHello names, in the order it names them, or none when the hello
/// carries no such extension.
///
/// `client_hello_bytes` is the ClientHello after its 4-byte handshake header:
/// the 2-byte legacy version, the 32-byte random, the session id, the cipher
/// suites, the compression methods, and the extensions. Example — the
/// extension bytes `00 2b 00 05 04 03 04 03 03` give `[0x0304, 0x0303]`.
fn list_offered_protocol_versions(client_hello_bytes: &[u8]) -> Vec<u16> {
    let read_big_endian_u16 = |byte_index: usize| {
        u16::from_be_bytes([
            client_hello_bytes[byte_index],
            client_hello_bytes[byte_index + 1],
        ])
    };
    let session_id_index = 2 + 32;
    let cipher_suites_index =
        session_id_index + 1 + usize::from(client_hello_bytes[session_id_index]);
    let compression_methods_index =
        cipher_suites_index + 2 + usize::from(read_big_endian_u16(cipher_suites_index));
    let mut extension_index = compression_methods_index
        + 1
        + usize::from(client_hello_bytes[compression_methods_index])
        + 2;
    while extension_index + 4 <= client_hello_bytes.len() {
        let extension_type = read_big_endian_u16(extension_index);
        let extension_byte_count = usize::from(read_big_endian_u16(extension_index + 2));
        let extension_body_index = extension_index + 4;
        if extension_type == SUPPORTED_VERSIONS_EXTENSION_TYPE {
            let version_list_byte_count = usize::from(client_hello_bytes[extension_body_index]);
            return (0..version_list_byte_count / 2)
                .map(|version_index| {
                    read_big_endian_u16(extension_body_index + 1 + version_index * 2)
                })
                .collect();
        }
        extension_index = extension_body_index + extension_byte_count;
    }
    Vec::new()
}

#[test]
fn a_dial_offers_tls_1_3_alone() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    // Reads the first TLS record the client sends, then hangs up.
    let capture_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let mut record_header = [0u8; 5];
        socket
            .read_exact(&mut record_header)
            .expect("the record header arrives");
        let record_byte_count =
            usize::from(u16::from_be_bytes([record_header[3], record_header[4]]));
        let mut record_body = vec![0u8; record_byte_count];
        socket
            .read_exact(&mut record_body)
            .expect("the record arrives whole");
        (record_header[0], record_body)
    });

    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a server that hangs up after the first record never finishes the handshake");
    let (record_type, record_body) = capture_thread.join().expect("the capture thread finished");

    let IpcError::TlsHandshakeClosed {
        server_address: named_server_address,
    } = ipc_error
    else {
        panic!("a peer gone mid-handshake is a connection closed during it: {ipc_error}");
    };
    assert_eq!(named_server_address, server_address.to_string());
    // Record type 22 is a handshake record, and handshake type 1 a ClientHello.
    assert_eq!(record_type, 22);
    assert_eq!(record_body[0], 1);
    assert_eq!(
        list_offered_protocol_versions(&record_body[4..]),
        vec![u16::from(rustls::ProtocolVersion::TLSv1_3)]
    );
}

/// Serve `server_config` on a loopback port. The thread takes one connection,
/// waits `handshake_delay`, runs the handshake, and gives what the first frame
/// on the stream is: `None` when the handshake fails or the stream ends with no
/// frame. A frame is answered with a `Welcome`.
fn serve_opening_exchange(
    server_config: ServerConfig,
    handshake_delay: Duration,
) -> (String, std::thread::JoinHandle<Option<RemoteClientFrame>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        std::thread::sleep(handshake_delay);
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .ok()?;
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));
        let opening_frame: RemoteClientFrame = frame_reader.recv().ok()?;
        frame_writer
            .send(&RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            })
            .expect("answer the opening frame");
        Some(opening_frame)
    });
    (server_address.to_string(), server_thread)
}

/// Serve `server_config` on a loopback port. The thread takes one connection,
/// runs the handshake, reads the Hello and the frame behind it, sends that
/// frame on `request_sender`, and waits for `answer_gate`. Then it answers
/// each of the two frames with a `Welcome`, and reads until the stream ends.
fn serve_gated_request_answer(
    server_config: ServerConfig,
    request_sender: mpsc::Sender<RemoteClientFrame>,
    answer_gate: mpsc::Receiver<()>,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        socket
            .set_read_timeout(Some(LOOPBACK_TIMEOUT_DURATION))
            .expect("bound the reads");
        let mut tls_connection = rustls::Connection::Server(
            ServerConnection::new(Arc::new(server_config)).expect("a server connection"),
        );
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the handshake finishes");
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));
        let _hello_frame: RemoteClientFrame = frame_reader.recv().expect("read the Hello");
        let request_frame: RemoteClientFrame = frame_reader.recv().expect("read the request");
        request_sender
            .send(request_frame)
            .expect("the test waits for the request");
        answer_gate.recv().expect("the test opens the gate");
        let welcome_frame = RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        };
        for _ in 0..2 {
            frame_writer.send(&welcome_frame).expect("answer a frame");
        }
        while frame_reader.recv::<RemoteClientFrame>().is_ok() {}
    });
    (server_address.to_string(), server_thread)
}

#[test]
fn a_stop_after_a_request_left_leaves_its_answer_readable_until_the_keep_is_cleared() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (request_sender, request_receiver) = mpsc::channel();
    let (answer_gate_sender, answer_gate) = mpsc::channel();
    let (server_address, server_thread) =
        serve_gated_request_answer(server_config, request_sender, answer_gate);
    let request_frame = RemoteClientFrame::Request(Box::new(RemoteRequest::StartSession {
        session_start_id: generate_session_start_id(),
        profile: None,
        is_sent_again: false,
    }));
    let transfer_stop = Arc::new(TransferStop::default());
    let client_transfer_stop = Arc::clone(&transfer_stop);
    let client_request_frame = request_frame.clone();
    let client_thread = std::thread::spawn(move || {
        let mut opened_connection = open_remote_connection_with_request(
            &[server_address],
            &certificate_fingerprint,
            &build_opening_frame(),
            Some(&client_request_frame),
            LOOPBACK_TIMEOUT_DURATION,
            Some(LOOPBACK_TIMEOUT_DURATION),
            Some(&client_transfer_stop),
            || {},
        )
        .expect("the connection opens");
        let answer_frame = opened_connection.frame_reader.recv::<RemoteServerFrame>();
        (opened_connection, answer_frame)
    });

    assert_eq!(
        request_receiver
            .recv_timeout(LOOPBACK_TIMEOUT_DURATION)
            .expect("the request arrives"),
        request_frame
    );
    transfer_stop.stop();
    answer_gate_sender.send(()).expect("the server waits");
    let (mut opened_connection, answer_frame) =
        client_thread.join().expect("the client thread ends");

    let welcome_frame = RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    };
    assert_eq!(opened_connection.opening_answer, welcome_frame);
    assert_eq!(
        answer_frame.expect("the answer is read after the stop"),
        welcome_frame
    );

    let keep_cleared_at = Instant::now();
    transfer_stop.clear_attempt_connection_keep();
    let read_after_clear = opened_connection.frame_reader.recv::<RemoteServerFrame>();
    assert!(read_after_clear.is_err(), "{read_after_clear:?}");
    assert!(
        keep_cleared_at.elapsed() < DEADLINE_SLACK_DURATION,
        "the read ended {:?} after the keep was cleared",
        keep_cleared_at.elapsed()
    );
    drop(opened_connection);
    server_thread.join().expect("the server thread ends");
}

/// Open a connection to the first of `server_addresses` that presents the
/// certificate `certificate_fingerprint` names, with [`build_opening_frame`].
fn open_test_connection(
    server_addresses: &[String],
    certificate_fingerprint: &str,
) -> Result<OpenedRemoteConnection, IpcError> {
    open_remote_connection(
        server_addresses,
        certificate_fingerprint,
        &build_opening_frame(),
        LOOPBACK_TIMEOUT_DURATION,
        None,
        None,
        || {},
    )
}

#[test]
fn a_server_whose_first_or_second_address_refuses_is_reached_at_the_other() {
    for serving_address_index in [0, 1] {
        let (server_config, certificate_fingerprint) = build_fresh_server_config();
        let (serving_address, server_thread) =
            serve_opening_exchange(server_config, Duration::ZERO);
        let mut server_addresses = vec![find_unassigned_loopback_address().to_string()];
        server_addresses.insert(serving_address_index, serving_address.clone());

        let opened_connection = open_test_connection(&server_addresses, &certificate_fingerprint)
            .expect("one address answers");

        assert_eq!(opened_connection.reached_address, serving_address);
        assert_eq!(
            opened_connection.opening_answer,
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );
        assert_eq!(
            server_thread.join().expect("the server thread finished"),
            Some(build_opening_frame())
        );
    }
}

#[test]
fn a_server_whose_first_address_never_answers_is_reached_at_the_second_after_the_delay() {
    // Bound and never accepted: the handshake there waits for the whole timeout.
    let silent_listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let silent_address = silent_listener
        .local_addr()
        .expect("read the bound address");
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (serving_address, server_thread) = serve_opening_exchange(server_config, Duration::ZERO);

    let dial_started_at = Instant::now();
    let opened_connection = open_test_connection(
        &[silent_address.to_string(), serving_address.clone()],
        &certificate_fingerprint,
    )
    .expect("the second address answers");
    let dial_duration = dial_started_at.elapsed();

    assert_eq!(opened_connection.reached_address, serving_address);
    assert!(
        dial_duration >= CONNECTION_ATTEMPT_DELAY_DURATION
            && dial_duration < CONNECTION_ATTEMPT_DELAY_DURATION + DEADLINE_SLACK_DURATION,
        "the dial took {dial_duration:?}"
    );
    assert_eq!(
        server_thread.join().expect("the server thread finished"),
        Some(build_opening_frame())
    );
}

#[test]
fn an_address_with_another_certificate_gets_no_frame_and_the_next_address_is_used() {
    let (other_server_config, _) = build_fresh_server_config();
    let (other_address, other_server_thread) =
        serve_opening_exchange(other_server_config, Duration::ZERO);
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (serving_address, server_thread) = serve_opening_exchange(server_config, Duration::ZERO);

    let opened_connection = open_test_connection(
        &[other_address, serving_address.clone()],
        &certificate_fingerprint,
    )
    .expect("the second address holds the certificate");

    assert_eq!(opened_connection.reached_address, serving_address);
    assert_eq!(
        other_server_thread.join().expect("the other thread ended"),
        None,
        "the other machine read no frame"
    );
    assert_eq!(
        server_thread.join().expect("the server thread finished"),
        Some(build_opening_frame())
    );
}

#[test]
fn a_stream_that_opens_after_the_first_one_closes_with_no_frame_on_it() {
    let (slow_server_config, certificate_fingerprint) = build_fresh_server_config();
    let fast_server_config = slow_server_config.clone();
    let (slow_address, slow_server_thread) =
        serve_opening_exchange(slow_server_config, CONNECTION_ATTEMPT_DELAY_DURATION * 4);
    let (fast_address, fast_server_thread) =
        serve_opening_exchange(fast_server_config, Duration::ZERO);

    let opened_connection = open_test_connection(
        &[slow_address, fast_address.clone()],
        &certificate_fingerprint,
    )
    .expect("both addresses hold the certificate");

    assert_eq!(opened_connection.reached_address, fast_address);
    assert_eq!(
        fast_server_thread.join().expect("the fast thread finished"),
        Some(build_opening_frame())
    );
    assert_eq!(
        slow_server_thread.join().expect("the slow thread finished"),
        None,
        "the slower address read no frame"
    );
}

#[test]
fn a_dial_that_waits_inside_its_handshake_closes_once_another_address_answers() {
    let stalled_listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let stalled_address = stalled_listener
        .local_addr()
        .expect("read the bound address")
        .to_string();
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (serving_address, server_thread) = serve_opening_exchange(server_config, Duration::ZERO);

    let opened_connection = open_test_connection(
        &[stalled_address, serving_address.clone()],
        &certificate_fingerprint,
    )
    .expect("the second address answers");

    let (mut stalled_socket, _) = stalled_listener.accept().expect("accept the first dial");
    stalled_socket
        .set_read_timeout(Some(DEADLINE_SLACK_DURATION))
        .expect("bound the read");
    let mut client_hello_bytes = Vec::new();
    stalled_socket
        .read_to_end(&mut client_hello_bytes)
        .expect("the first dial closes its connection inside the read timeout");
    // Record type 22 is a handshake record.
    assert_eq!(client_hello_bytes[0], 22);
    assert_eq!(opened_connection.reached_address, serving_address);
    assert_eq!(
        server_thread.join().expect("the server thread finished"),
        Some(build_opening_frame())
    );
}

#[test]
fn a_server_with_sixteen_addresses_is_reached_at_the_last_one() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (serving_address, server_thread) = serve_opening_exchange(server_config, Duration::ZERO);
    let silent_listeners: Vec<TcpListener> = (0..MAX_SERVER_ADDRESS_COUNT - 1)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind loopback"))
        .collect();
    let mut server_addresses: Vec<String> = silent_listeners
        .iter()
        .map(|listener| {
            listener
                .local_addr()
                .expect("read the bound address")
                .to_string()
        })
        .collect();
    server_addresses.push(serving_address.clone());

    let dial_started_at = Instant::now();
    let opened_connection = open_test_connection(&server_addresses, &certificate_fingerprint)
        .expect("the sixteenth address answers");
    let dial_duration = dial_started_at.elapsed();

    assert_eq!(server_addresses.len(), 16);
    assert_eq!(opened_connection.reached_address, serving_address);
    assert!(
        dial_duration < ADDRESS_DIALS_START_WITHIN_DURATION + DEADLINE_SLACK_DURATION,
        "the dial took {dial_duration:?}"
    );
    assert_eq!(
        server_thread.join().expect("the server thread finished"),
        Some(build_opening_frame())
    );
}

#[test]
fn a_server_no_address_of_which_answers_reports_the_failure_of_each_one() {
    let (other_server_config, other_certificate_fingerprint) = build_fresh_server_config();
    let (other_address, other_server_thread) =
        serve_opening_exchange(other_server_config, Duration::ZERO);
    let silent_listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let silent_address = silent_listener
        .local_addr()
        .expect("read the bound address")
        .to_string();

    let ipc_error = connect_first_tls_stream(
        &[other_address.clone(), silent_address.clone()],
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        OPENING_TIMEOUT_DURATION,
    )
    .expect_err("no address gives a stream");

    assert_eq!(
        ipc_error.to_string(),
        format!(
            "the server could not be reached: {other_address} presented another certificate, \
             sha256:{other_certificate_fingerprint}; {silent_address} timed out. check that the \
             machine is up and that both machines share a network, a VPN or Tailscale, or that \
             one address is public. if that machine runs a firewall, allow koshi in it. an address \
             with another certificate got no secret. if that \
             machine was installed again, run `koshi invite` there, then `koshi join --invite` \
             here"
        )
    );
    assert_eq!(
        other_server_thread.join().expect("the other thread ended"),
        None
    );
}

#[test]
fn a_dial_of_two_addresses_with_no_time_left_times_out_at_both() {
    let server_addresses = [
        "192.0.2.20:7654".to_string(),
        "100.101.102.103:7654".to_string(),
    ];
    let ipc_error = connect_first_tls_stream(
        &server_addresses,
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        Duration::ZERO,
    )
    .expect_err("no time is left");

    let IpcError::NoServerAddressAnswered {
        server_label: None,
        address_failures,
    } = ipc_error
    else {
        panic!("a dial of two addresses reports both: {ipc_error}");
    };
    let address_messages: Vec<String> = address_failures
        .iter()
        .map(|address_failure| address_failure.address_error.to_string())
        .collect();
    assert_eq!(
        address_messages,
        server_addresses
            .map(|server_address| { IpcError::ConnectTimedOut { server_address }.to_string() })
    );
}

#[test]
fn a_server_with_one_address_reports_the_failure_of_a_dial_of_that_address() {
    let server_address = find_unassigned_loopback_address().to_string();

    let ipc_error = open_test_connection(
        std::slice::from_ref(&server_address),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
    )
    .expect_err("nothing listens there");

    assert_eq!(
        ipc_error.to_string(),
        IpcError::ConnectRefused { server_address }.to_string()
    );
}

#[test]
fn the_last_address_is_dialled_within_one_second_of_the_first() {
    for (server_address_count, expected_dial_delay) in [
        (1, Duration::from_millis(250)),
        (2, Duration::from_millis(250)),
        (5, Duration::from_millis(250)),
        (6, Duration::from_millis(200)),
        (16, Duration::from_nanos(66_666_666)),
    ] {
        assert_eq!(
            compute_address_dial_delay(server_address_count),
            expected_dial_delay,
            "{server_address_count} addresses"
        );
    }
}

/// The opening frame a dialling client sends.
fn build_opening_frame() -> RemoteClientFrame {
    RemoteClientFrame::Hello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION,
        minimum_protocol_version: 1,
        maximum_protocol_version: 1,
        connection_token: ConnectionToken::from_secret("the secret the operator handed out"),
    }
}

/// Serve one TLS connection with `server_config` on a loopback port, read one
/// frame on it and answer `CollectRefused`. Gives the address, and the frame once
/// the connection ended, or `None` when none arrived.
fn serve_one_collect(
    server_config: ServerConfig,
) -> (String, std::thread::JoinHandle<Option<RemoteClientFrame>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the device");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .ok()?;
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));
        let opening_frame = frame_reader.recv().ok()?;
        frame_writer
            .send(&RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::NoInvite,
            })
            .expect("answer the device");
        Some(opening_frame)
    });
    (server_address.to_string(), server_thread)
}

#[test]
fn an_invite_request_takes_any_certificate_names_it_and_sends_the_collect_frame() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (server_address, server_thread) = serve_one_collect(server_config);

    let invite_collect_answer = request_invite_collect(
        std::slice::from_ref(&server_address),
        None,
        &["127.0.0.1".parse().expect("an address literal")],
        Some("ab".repeat(32)),
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the server answers");

    assert_eq!(
        invite_collect_answer,
        InviteCollectAnswer {
            collect_answer: RemoteServerFrame::CollectRefused {
                collect_refusal: CollectRefusal::NoInvite,
            },
            reached_address: server_address,
            certificate_fingerprint,
        }
    );
    assert_eq!(
        server_thread.join().expect("the server ends"),
        Some(RemoteClientFrame::CollectInvite {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            previous_token_hash: Some("ab".repeat(32)),
        })
    );
}

#[test]
fn an_invite_request_that_leaves_from_another_address_sends_no_frame() {
    let (server_config, _) = build_fresh_server_config();
    let (server_address, server_thread) = serve_one_collect(server_config);

    let collect_error = request_invite_collect(
        std::slice::from_ref(&server_address),
        None,
        &["100.101.102.104".parse().expect("an address literal")],
        None,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("loopback is not the Tailscale address");

    assert_eq!(
        collect_error.to_string(),
        format!("the connection to {server_address} did not go through Tailscale")
    );
    assert_eq!(server_thread.join().expect("the server ends"), None);
}

#[test]
fn an_invite_request_with_a_saved_fingerprint_refuses_another_certificate_and_sends_no_frame() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (server_address, server_thread) = serve_one_collect(server_config);

    let collect_error = request_invite_collect(
        &[server_address],
        Some(UNMATCHED_CERTIFICATE_FINGERPRINT),
        &["127.0.0.1".parse().expect("an address literal")],
        None,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("the certificate is another one");

    let InviteCollectError::Dial(IpcError::CertificateMismatch {
        presented_certificate_fingerprint,
        ..
    }) = collect_error
    else {
        panic!("another certificate ends the dial: {collect_error:?}");
    };
    assert_eq!(presented_certificate_fingerprint, certificate_fingerprint);
    assert_eq!(server_thread.join().expect("the server ends"), None);
}

#[test]
fn a_server_that_drips_its_answer_ends_the_opening_exchange_at_the_deadline() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let Ok(server_connection) = ServerConnection::new(Arc::new(server_config)) else {
            return;
        };
        let mut tls_connection = rustls::Connection::Server(server_connection);
        if run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .is_err()
        {
            return;
        }
        // The Hello is never read, and the answer never arrives whole.
        send_test_drip_bytes(&mut socket, build_test_tls_record_header(0x17));
    });

    let exchange_started_at = Instant::now();
    let ipc_error = open_remote_connection(
        &[server_address.to_string()],
        &certificate_fingerprint,
        &build_opening_frame(),
        OPENING_TIMEOUT_DURATION,
        None,
        None,
        || {},
    )
    .expect_err("bytes sent one at a time never fill the answer");
    let exchange_elapsed_duration = exchange_started_at.elapsed();

    let IpcError::Transport { error_detail } = ipc_error else {
        panic!("an exchange that ran out of time is a transport failure");
    };
    assert!(
        exchange_elapsed_duration < OPENING_TIMEOUT_DURATION + DEADLINE_SLACK_DURATION,
        "the exchange returned {exchange_elapsed_duration:?} after it started, inside its {OPENING_TIMEOUT_DURATION:?} \
         timeout, though the server kept it fed with a byte every {DRIP_INTERVAL_DURATION:?}: {error_detail}"
    );
    let _ = server_thread.join();
}

#[test]
fn a_caller_that_asked_to_wait_reads_however_long_the_server_takes() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let session_row = build_remote_session_row();
    let served_session_row = session_row.clone();

    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));
        let opening_frame: RemoteClientFrame =
            frame_reader.recv().expect("the client's opening frame");
        frame_writer
            .send(&RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            })
            .expect("answer the opening frame");
        std::thread::sleep(PAUSE_AFTER_OPENING_RESPONSE_DURATION);
        frame_writer
            .send(&RemoteServerFrame::Sessions(RemoteSessionListing {
                session_rows: vec![served_session_row],
                has_whole_machine_grant: true,
                unanswered_session_count: 0,
            }))
            .expect("send the frame after the pause");
        opening_frame
    });

    let mut tls_handshake_report_count = 0;
    let OpenedRemoteConnection {
        mut frame_reader,
        frame_writer: _frame_writer,
        opening_answer,
        ..
    } = open_remote_connection(
        &[server_address.to_string()],
        &certificate_fingerprint,
        &build_opening_frame(),
        OPENING_TIMEOUT_DURATION,
        None,
        None,
        || tls_handshake_report_count += 1,
    )
    .expect("the opening exchange finishes");
    assert_eq!(tls_handshake_report_count, 1);
    assert_eq!(
        opening_answer,
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        }
    );
    assert_eq!(
        frame_reader
            .recv::<RemoteServerFrame>()
            .expect("read the frame the server sent after the pause"),
        RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: vec![session_row],
            has_whole_machine_grant: true,
            unanswered_session_count: 0
        })
    );

    let opening_frame = server_thread.join().expect("the server thread finished");
    assert_eq!(opening_frame, build_opening_frame());
}

#[test]
fn a_caller_that_asked_for_a_bounded_wait_stops_reading_at_it() {
    // What a one-shot command needs. The server admits the connection and then
    // says nothing more; without the bound the read never returns and the
    // command has nothing to print and no reason to stop.
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));
        let _: RemoteClientFrame = frame_reader.recv().expect("the client's opening frame");
        frame_writer
            .send(&RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            })
            .expect("answer the opening frame");
        // Admitted, and then nothing. Held open so the client is reading a
        // live connection rather than a closed one.
        std::thread::sleep(PAUSE_AFTER_OPENING_RESPONSE_DURATION * 4);
    });

    let bounded_wait_duration = PAUSE_AFTER_OPENING_RESPONSE_DURATION / 2;
    let OpenedRemoteConnection {
        mut frame_reader,
        frame_writer: _frame_writer,
        opening_answer,
        ..
    } = open_remote_connection(
        &[server_address.to_string()],
        &certificate_fingerprint,
        &build_opening_frame(),
        OPENING_TIMEOUT_DURATION,
        Some(bounded_wait_duration),
        None,
        || {},
    )
    .expect("the opening exchange finishes");
    assert_eq!(
        opening_answer,
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        }
    );

    let read_started_at = Instant::now();
    let read_error = frame_reader
        .recv::<RemoteServerFrame>()
        .expect_err("a server that says nothing more is not waited for");
    let read_elapsed_duration = read_started_at.elapsed();

    assert!(
        read_elapsed_duration < PAUSE_AFTER_OPENING_RESPONSE_DURATION * 3,
        "the read ended on the bound it was given, taking {read_elapsed_duration:?}"
    );
    let IpcError::Transport { .. } = read_error else {
        panic!(
            "the read ran out of time, and did not misread a frame or lose the peer: {read_error}"
        );
    };

    let _ = server_thread.join();
}

#[test]
fn a_framed_half_keeps_the_deadline_it_was_dialled_with_and_can_be_told_to_drop_it() {
    // The seam this pins: `open` hands back boxed halves, and the deadline has
    // to survive that box and still be removable through it. A caller that
    // could not remove it would hold a clock over frames that arrive when a
    // person types; a caller whose deadline the box swallowed would wait for
    // good on a server that admits a connection and then says nothing.
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let session_row = build_remote_session_row();
    let served_session_row = session_row.clone();

    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        let (reader, writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        let (mut frame_reader, mut frame_writer) =
            build_frame_halves(Box::new(reader), Box::new(writer));
        let _: RemoteClientFrame = frame_reader.recv().expect("the client's opening frame");
        frame_writer
            .send(&RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            })
            .expect("answer the opening frame");
        std::thread::sleep(PAUSE_AFTER_OPENING_RESPONSE_DURATION);
        frame_writer
            .send(&RemoteServerFrame::Sessions(RemoteSessionListing {
                session_rows: vec![served_session_row],
                has_whole_machine_grant: true,
                unanswered_session_count: 0,
            }))
            .expect("send the frame after the pause");
    });

    let bounded_wait_duration = PAUSE_AFTER_OPENING_RESPONSE_DURATION / 2;
    let OpenedRemoteConnection {
        mut frame_reader,
        mut frame_writer,
        opening_answer,
        ..
    } = open_remote_connection(
        &[server_address.to_string()],
        &certificate_fingerprint,
        &build_opening_frame(),
        OPENING_TIMEOUT_DURATION,
        Some(bounded_wait_duration),
        None,
        || {},
    )
    .expect("the opening exchange finishes");
    assert_eq!(
        opening_answer,
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        }
    );

    // The deadline came through the box: the server is still pausing, so this
    // read gives up rather than waiting it out.
    let read_error = frame_reader
        .recv::<RemoteServerFrame>()
        .expect_err("the dialled deadline holds through the boxed half");
    let IpcError::Transport { .. } = read_error else {
        panic!("a read that ran out of time is a transport failure, not a lost peer: {read_error}");
    };

    // And it can be taken off through the box: the same server, the same
    // pause, and now the frame is waited for.
    frame_reader.set_deadline(None);
    frame_writer.set_deadline(None);
    assert_eq!(
        frame_reader
            .recv::<RemoteServerFrame>()
            .expect("with no deadline the frame after the pause arrives"),
        RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: vec![session_row],
            has_whole_machine_grant: true,
            unanswered_session_count: 0
        })
    );

    let _ = server_thread.join();
}

/// How many bytes the burst test sends in one go. Far past what one socket
/// read can hand the decryption state at once, so a reader that drops the
/// rest of a socket read loses bytes here.
const BURST_BYTE_COUNT: usize = 400 * 1024;

#[test]
fn a_burst_larger_than_one_socket_read_arrives_whole() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let sent_bytes = build_counting_bytes(BURST_BYTE_COUNT);
    let expected_bytes = sent_bytes.clone();
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        let (_reader, mut writer) =
            split_tls_stream(tls_connection, socket).expect("split the loopback stream");
        writer
            .write_all(&expected_bytes)
            .expect("the burst is written");
    });

    let (mut reader, _writer) = dial_tls_stream(
        &server_address.to_string(),
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    reader.set_deadline(Some(Instant::now() + LOOPBACK_TIMEOUT_DURATION));
    let mut received_bytes = vec![0u8; BURST_BYTE_COUNT];
    reader
        .read_exact(&mut received_bytes)
        .expect("every byte of the burst arrives");
    assert_eq!(received_bytes, sent_bytes, "the burst arrived changed");

    server_thread.join().expect("the server thread finished");
}

#[test]
fn the_fingerprint_of_three_bytes_is_their_sha256() {
    assert_eq!(
        compute_certificate_fingerprint(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn a_fingerprint_a_user_reads_starts_with_sha256() {
    assert_eq!(
        format_certificate_fingerprint(&compute_certificate_fingerprint(b"abc")),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn the_remote_provider_offers_the_hybrid_post_quantum_group_alone() {
    let offered_key_exchange_groups: Vec<NamedGroup> = build_remote_crypto_provider()
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect();

    assert_eq!(offered_key_exchange_groups, [NamedGroup::X25519MLKEM768]);
}

#[test]
fn the_provider_offers_the_hybrid_group_first_and_the_classical_ones_after() {
    let offered_key_exchange_groups: Vec<NamedGroup> = build_crypto_provider()
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect();

    assert_eq!(
        offered_key_exchange_groups,
        [
            NamedGroup::X25519MLKEM768,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ]
    );
}

#[test]
fn an_address_with_no_port_is_a_lookup_failure_and_no_connection_is_made() {
    let ipc_error = dial_tls_stream(
        "127.0.0.1",
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("an address with no port names nothing to dial");

    let rendered_error = ipc_error.to_string();
    let IpcError::Transport { error_detail } = ipc_error else {
        panic!("a failed lookup is a transport failure: {ipc_error}");
    };
    assert_eq!(
        error_detail,
        "127.0.0.1 could not be looked up: invalid socket address"
    );
    assert_eq!(
        rendered_error,
        "ipc transport error: 127.0.0.1 could not be looked up: invalid socket address"
    );
}

#[test]
fn an_address_whose_port_is_not_a_number_is_a_lookup_failure() {
    let ipc_error = dial_tls_stream(
        "127.0.0.1:seven",
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a port that is not a number names nothing to dial");

    let IpcError::Transport { error_detail } = ipc_error else {
        panic!("a failed lookup is a transport failure: {ipc_error}");
    };
    assert_eq!(
        error_detail,
        "127.0.0.1:seven could not be looked up: invalid port value"
    );
}

#[test]
fn a_server_that_hangs_up_during_the_handshake_is_a_connection_closed_during_it() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        // Accepted, and dropped before a byte is answered: the client reads
        // end of file or a reset connection, whichever arrives first.
        let _ = listener.accept();
    });

    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a server that hangs up never finishes the handshake");

    let IpcError::TlsHandshakeClosed {
        server_address: named_server_address,
    } = ipc_error
    else {
        panic!("a peer gone mid-handshake is a connection closed during it: {ipc_error}");
    };
    assert_eq!(named_server_address, server_address.to_string());
    let _ = server_thread.join();
}

/// A connected loopback socket pair: the dialling end and the accepted end.
fn build_loopback_socket_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let loopback_address = listener.local_addr().expect("read the bound address");
    let dialled_socket = TcpStream::connect(loopback_address).expect("connect to loopback");
    let (accepted_socket, _) = listener.accept().expect("accept the dial");
    (dialled_socket, accepted_socket)
}

#[test]
fn a_stream_closed_after_its_last_frame_reads_as_that_frame_then_the_end_with_peer_bytes_unread() {
    // The peer's bytes sit unread on the serving socket when the close starts.
    let (mut peer_socket, mut serving_socket) = build_loopback_socket_pair();
    peer_socket
        .write_all(b"prepare")
        .expect("the peer's bytes are written");
    serving_socket
        .set_read_timeout(Some(LOOPBACK_TIMEOUT_DURATION))
        .expect("the serving socket takes a read timeout");
    let mut peeked_bytes = [0u8; 7];
    while serving_socket
        .peek(&mut peeked_bytes)
        .expect("the peer's bytes arrive")
        < peeked_bytes.len()
    {}
    serving_socket
        .write_all(b"refused")
        .expect("the last frame is written");
    let closing_thread = std::thread::spawn(move || {
        close_tcp_stream_after_last_frame(&serving_socket, LOOPBACK_TIMEOUT_DURATION);
    });

    peer_socket
        .set_read_timeout(Some(LOOPBACK_TIMEOUT_DURATION))
        .expect("the peer socket takes a read timeout");
    let mut received_bytes = Vec::new();
    peer_socket
        .read_to_end(&mut received_bytes)
        .expect("the stream ends with no reset");
    drop(peer_socket);

    assert_eq!(received_bytes, b"refused".to_vec());
    closing_thread
        .join()
        .expect("the close ends once the peer closes");
}

#[test]
fn no_deadline_leaves_the_socket_timeouts_as_they_are() {
    let (socket, _peer) = build_loopback_socket_pair();
    socket
        .set_read_timeout(Some(Duration::from_secs(7)))
        .expect("set a read timeout");
    socket
        .set_write_timeout(Some(Duration::from_secs(9)))
        .expect("set a write timeout");

    set_socket_timeout_until(&socket, None, TcpStream::set_read_timeout)
        .expect("no deadline is not a failure");
    set_socket_timeout_until(&socket, None, TcpStream::set_write_timeout)
        .expect("no deadline is not a failure");

    assert_eq!(
        socket.read_timeout().expect("read the timeout"),
        Some(Duration::from_secs(7))
    );
    assert_eq!(
        socket.write_timeout().expect("read the timeout"),
        Some(Duration::from_secs(9))
    );
}

#[test]
fn a_deadline_already_reached_is_timed_out_and_the_socket_timeouts_stay_unset() {
    let (socket, _peer) = build_loopback_socket_pair();

    let timeout_error =
        set_socket_timeout_until(&socket, Some(Instant::now()), TcpStream::set_read_timeout)
            .expect_err("no time left is a failure");

    assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(timeout_error.to_string(), "this step ran out of time");
    assert_eq!(socket.read_timeout().expect("read the timeout"), None);
    assert_eq!(socket.write_timeout().expect("read the timeout"), None);
}

#[test]
fn a_timeout_refused_as_an_invalid_argument_reads_as_a_socket_no_longer_connected() {
    let (socket, _peer) = build_loopback_socket_pair();

    let timeout_error = set_socket_timeout_until(
        &socket,
        Some(Instant::now() + LOOPBACK_TIMEOUT_DURATION),
        |_, _| Err(io::Error::from(io::ErrorKind::InvalidInput)),
    )
    .expect_err("a refused timeout is a failure");

    assert_eq!(timeout_error.kind(), io::ErrorKind::NotConnected);
    assert_eq!(
        timeout_error.to_string(),
        "the socket can neither read nor write any more"
    );
}

#[test]
fn a_timeout_refused_for_another_reason_keeps_its_own_kind() {
    let (socket, _peer) = build_loopback_socket_pair();

    let timeout_error = set_socket_timeout_until(
        &socket,
        Some(Instant::now() + LOOPBACK_TIMEOUT_DURATION),
        |_, _| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    )
    .expect_err("a refused timeout is a failure");

    assert_eq!(timeout_error.kind(), io::ErrorKind::PermissionDenied);
}

/// macOS refuses a socket timeout with `EINVAL` once the socket is shut both
/// ways, as a local shutdown or a reset from the peer leaves it.
#[cfg(target_os = "macos")]
#[test]
fn a_timeout_on_a_socket_macos_shut_both_ways_reads_as_a_socket_no_longer_connected() {
    let (socket, _peer) = build_loopback_socket_pair();
    socket
        .shutdown(std::net::Shutdown::Both)
        .expect("shut the socket both ways");

    let timeout_error = set_socket_timeout_until(
        &socket,
        Some(Instant::now() + LOOPBACK_TIMEOUT_DURATION),
        TcpStream::set_read_timeout,
    )
    .expect_err("macOS refuses a timeout on a socket shut both ways");

    assert_eq!(timeout_error.kind(), io::ErrorKind::NotConnected);
}

#[test]
fn a_deadline_ahead_sets_only_the_named_socket_timeout_to_the_time_left() {
    let (socket, _peer) = build_loopback_socket_pair();

    set_socket_timeout_until(
        &socket,
        Some(Instant::now() + Duration::from_secs(60)),
        TcpStream::set_read_timeout,
    )
    .expect("time left is not a failure");

    let read_timeout = socket
        .read_timeout()
        .expect("read the timeout")
        .expect("a read timeout is set");
    // The time left shrinks between the call and this look at it.
    assert!(
        read_timeout > Duration::from_secs(59) && read_timeout <= Duration::from_secs(60),
        "the read timeout is the time left: {read_timeout:?}"
    );
    assert_eq!(socket.write_timeout().expect("read the timeout"), None);

    set_socket_timeout_until(
        &socket,
        Some(Instant::now() + Duration::from_secs(30)),
        TcpStream::set_write_timeout,
    )
    .expect("time left is not a failure");

    let write_timeout = socket
        .write_timeout()
        .expect("read the timeout")
        .expect("a write timeout is set");
    assert!(
        write_timeout > Duration::from_secs(29) && write_timeout <= Duration::from_secs(30),
        "the write timeout is the time left: {write_timeout:?}"
    );
    assert_eq!(
        socket.read_timeout().expect("read the timeout"),
        Some(read_timeout)
    );
}

/// The two halves of the stream that [`connect_first_tls_stream`] opens to the one
/// address `server_address`.
fn dial_tls_stream(
    server_address: &str,
    expected_certificate_fingerprint: &str,
    connection_timeout: Duration,
) -> Result<(TlsReader, TlsWriter), IpcError> {
    connect_first_tls_stream(
        &[server_address.to_string()],
        expected_certificate_fingerprint,
        connection_timeout,
    )
    .map(|reached_stream| (reached_stream.tls_reader, reached_stream.tls_writer))
}

/// The client configuration [`connect_first_tls_stream`] builds, with a verifier that expects
/// [`UNMATCHED_CERTIFICATE_FINGERPRINT`].
fn build_test_client_config() -> ClientConfig {
    ClientConfig::builder_with_provider(build_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(
            FingerprintVerifier::from_optional_certificate_fingerprint(Some(
                UNMATCHED_CERTIFICATE_FINGERPRINT,
            )),
        ))
        .with_no_client_auth()
}

/// A TLS stream over a loopback socket pair with no handshake run: the
/// dialling end split into its halves, and the accepted end.
fn build_split_tls_without_handshake() -> (TlsReader, TlsWriter, TcpStream) {
    let (dialled, accepted) = build_loopback_socket_pair();
    let client_connection = ClientConnection::new(
        Arc::new(build_test_client_config()),
        build_test_server_name(),
    )
    .expect("a client connection");
    let (reader, writer) = split_tls_stream(rustls::Connection::Client(client_connection), dialled)
        .expect("split the stream");
    (reader, writer, accepted)
}

#[test]
fn giving_a_half_a_deadline_stores_it_and_leaves_the_socket_timeouts_alone() {
    let (mut reader, _writer, _peer) = build_split_tls_without_handshake();
    reader
        .socket
        .set_read_timeout(Some(Duration::from_secs(7)))
        .expect("set a read timeout");
    let deadline = Instant::now() + Duration::from_secs(60);

    reader.set_deadline(Some(deadline));

    assert_eq!(reader.deadline, Some(deadline));
    assert_eq!(
        reader.socket.read_timeout().expect("read the timeout"),
        Some(Duration::from_secs(7))
    );
}

#[test]
fn taking_a_halfs_deadline_away_clears_its_own_socket_timeout_only_on_windows() {
    let (mut reader, mut writer, _peer) = build_split_tls_without_handshake();
    for half_socket in [&reader.socket, &writer.socket] {
        half_socket
            .set_read_timeout(Some(Duration::from_secs(7)))
            .expect("set a read timeout");
        half_socket
            .set_write_timeout(Some(Duration::from_secs(9)))
            .expect("set a write timeout");
    }
    reader.set_deadline(Some(Instant::now() + Duration::from_secs(60)));

    reader.set_deadline(None);

    assert_eq!(reader.deadline, None);
    assert_eq!(
        reader.socket.read_timeout().expect("read the timeout"),
        if cfg!(windows) {
            None
        } else {
            Some(Duration::from_secs(7))
        }
    );
    assert_eq!(
        reader.socket.write_timeout().expect("read the timeout"),
        Some(Duration::from_secs(9))
    );

    writer
        .socket
        .set_read_timeout(Some(Duration::from_secs(7)))
        .expect("set a read timeout");
    writer.set_deadline(Some(Instant::now() + Duration::from_secs(60)));

    writer.set_deadline(None);

    assert_eq!(writer.deadline, None);
    assert_eq!(
        writer.socket.write_timeout().expect("read the timeout"),
        if cfg!(windows) {
            None
        } else {
            Some(Duration::from_secs(9))
        }
    );
    assert_eq!(
        writer.socket.read_timeout().expect("read the timeout"),
        Some(Duration::from_secs(7))
    );
}

#[test]
fn giving_a_half_an_idle_timeout_stores_it_and_leaves_the_socket_timeouts_alone() {
    let (mut reader, mut writer, _peer) = build_split_tls_without_handshake();
    reader
        .socket
        .set_read_timeout(Some(Duration::from_secs(7)))
        .expect("set a read timeout");
    writer
        .socket
        .set_write_timeout(Some(Duration::from_secs(9)))
        .expect("set a write timeout");

    reader.set_idle_timeout(Some(Duration::from_secs(30)));
    writer.set_idle_timeout(Some(Duration::from_secs(20)));

    assert_eq!(reader.idle_timeout, Some(Duration::from_secs(30)));
    assert_eq!(writer.idle_timeout, Some(Duration::from_secs(20)));
    assert_eq!(
        reader.socket.read_timeout().expect("read the timeout"),
        Some(Duration::from_secs(7))
    );
    assert_eq!(
        writer.socket.write_timeout().expect("read the timeout"),
        Some(Duration::from_secs(9))
    );
}

#[test]
fn taking_a_halfs_idle_timeout_away_clears_its_own_socket_timeout_only_on_windows() {
    let (mut reader, mut writer, _peer) = build_split_tls_without_handshake();
    for half_socket in [&reader.socket, &writer.socket] {
        half_socket
            .set_read_timeout(Some(Duration::from_secs(7)))
            .expect("set a read timeout");
        half_socket
            .set_write_timeout(Some(Duration::from_secs(9)))
            .expect("set a write timeout");
    }
    reader.set_idle_timeout(Some(Duration::from_secs(30)));

    reader.set_idle_timeout(None);

    assert_eq!(reader.idle_timeout, None);
    assert_eq!(
        reader.socket.read_timeout().expect("read the timeout"),
        if cfg!(windows) {
            None
        } else {
            Some(Duration::from_secs(7))
        }
    );
    assert_eq!(
        reader.socket.write_timeout().expect("read the timeout"),
        Some(Duration::from_secs(9))
    );

    writer
        .socket
        .set_read_timeout(Some(Duration::from_secs(7)))
        .expect("set a read timeout");
    writer.set_idle_timeout(Some(Duration::from_secs(30)));

    writer.set_idle_timeout(None);

    assert_eq!(writer.idle_timeout, None);
    assert_eq!(
        writer.socket.write_timeout().expect("read the timeout"),
        if cfg!(windows) {
            None
        } else {
            Some(Duration::from_secs(9))
        }
    );
    assert_eq!(
        writer.socket.read_timeout().expect("read the timeout"),
        Some(Duration::from_secs(7))
    );
}

#[test]
fn a_zero_idle_timeout_ends_a_read_and_a_write_before_the_socket_is_touched() {
    let (mut reader, mut writer, peer) = build_split_tls_without_handshake();
    reader.set_idle_timeout(Some(Duration::ZERO));
    writer.set_idle_timeout(Some(Duration::ZERO));
    let mut probe_byte = [0u8; 1];

    let read_error = reader
        .read(&mut probe_byte)
        .expect_err("a zero idle timeout leaves no time to read");
    let write_error = writer
        .write(b"never sent")
        .expect_err("a zero idle timeout leaves no time to write");

    assert_eq!(read_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(read_error.to_string(), "this step ran out of time");
    assert_eq!(write_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(write_error.to_string(), "this step ran out of time");
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set a read timeout");
    let peer_read_error = (&peer)
        .read(&mut probe_byte)
        .expect_err("no byte reached the peer");
    assert!(
        is_io_timeout(&peer_read_error),
        "the peer's read ended on its timeout, not on bytes: {peer_read_error:?}"
    );
}

#[test]
fn a_read_under_the_readers_deadline_leaves_the_write_timeout_unset() {
    let (mut reader, writer, _peer) = build_split_tls_without_handshake();
    reader.set_deadline(Some(Instant::now() + Duration::from_millis(100)));
    let mut probe_byte = [0u8; 1];

    let read_error = reader
        .read(&mut probe_byte)
        .expect_err("the peer sends nothing");

    assert!(
        is_io_timeout(&read_error),
        "the read ended at the reader's deadline: {read_error:?}"
    );
    assert_eq!(
        writer.socket.write_timeout().expect("read the timeout"),
        None
    );
}

#[test]
fn a_reader_prints_its_socket_deadline_and_idle_timeout_and_none_of_its_buffer() {
    let (reader, _writer, _peer) = build_split_tls_without_handshake();

    let rendered_debug = format!("{reader:?}");

    assert!(
        rendered_debug.starts_with("TlsReader { socket: TcpStream {"),
        "{rendered_debug}"
    );
    assert!(
        rendered_debug.ends_with(", deadline: None, idle_timeout: None, .. }"),
        "{rendered_debug}"
    );
}

#[test]
fn a_handshake_whose_deadline_has_passed_is_timed_out_before_the_socket_is_touched() {
    let (mut dialled, peer) = build_loopback_socket_pair();
    let client_connection = ClientConnection::new(
        Arc::new(build_test_client_config()),
        build_test_server_name(),
    )
    .expect("a client connection");
    let mut tls_connection = rustls::Connection::Client(client_connection);

    let timeout_error = run_tls_handshake(&mut tls_connection, &mut dialled, Instant::now())
        .expect_err("a deadline already reached ends the handshake");

    assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(
        timeout_error.to_string(),
        "the TLS handshake did not finish in time"
    );
    // Nothing was written: the peer's read finds no byte and ends on its own
    // timeout.
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set a read timeout");
    let mut probe_byte = [0u8; 1];
    let peer_read_error = (&peer)
        .read(&mut probe_byte)
        .expect_err("no byte reached the peer");
    assert!(
        is_io_timeout(&peer_read_error),
        "the peer's read ended on its timeout, not on bytes: {peer_read_error:?}"
    );
}

/// Serve `server_config` on a loopback port and run the handshake on the connection
/// that arrives, then hand the finished stream to `after_tls_handshake`. Returns the
/// address to dial and the thread.
fn serve_after_tls_handshake<T: Send + 'static>(
    server_config: ServerConfig,
    after_tls_handshake: impl FnOnce(rustls::Connection, TcpStream) -> T + Send + 'static,
) -> (String, std::thread::JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept the client");
        let server_connection =
            ServerConnection::new(Arc::new(server_config)).expect("a server connection");
        let mut tls_connection = rustls::Connection::Server(server_connection);
        run_tls_handshake(
            &mut tls_connection,
            &mut socket,
            Instant::now() + LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the loopback handshake finishes");
        after_tls_handshake(tls_connection, socket)
    });
    (server_address.to_string(), server_thread)
}

#[test]
fn a_peer_that_closes_the_stream_cleanly_reads_as_end_of_stream_every_time() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, |mut tls_connection, mut socket| {
            tls_connection.send_close_notify();
            while tls_connection.wants_write() {
                tls_connection
                    .write_tls(&mut socket)
                    .expect("the close is written");
            }
        });

    let (mut reader, _writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    let mut probe_byte = [0u8; 1];

    assert_eq!(
        reader
            .read(&mut probe_byte)
            .expect("a clean close is end of stream"),
        0
    );
    assert_eq!(
        reader
            .read(&mut probe_byte)
            .expect("and stays end of stream"),
        0
    );
    server_thread.join().expect("the server thread finished");
}

#[test]
fn a_peer_that_drops_the_socket_without_closing_the_stream_is_an_unexpected_eof_every_time() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, |_tls_connection, socket| drop(socket));

    let (mut reader, _writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    let mut probe_byte = [0u8; 1];

    let unexpected_eof_error = reader
        .read(&mut probe_byte)
        .expect_err("a cut stream is not end of stream");
    assert_eq!(unexpected_eof_error.kind(), io::ErrorKind::UnexpectedEof);
    let repeated_unexpected_eof_error = reader.read(&mut probe_byte).expect_err("and stays cut");
    assert_eq!(
        repeated_unexpected_eof_error.kind(),
        io::ErrorKind::UnexpectedEof
    );
    server_thread.join().expect("the server thread finished");
}

#[test]
fn bytes_that_do_not_decrypt_end_the_read_with_invalid_data() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, |_tls_connection, mut socket| {
            // A TLS record of application data whose 32 bytes were never encrypted.
            let mut tls_record_bytes = vec![0x17, 0x03, 0x03, 0x00, 0x20];
            tls_record_bytes.extend_from_slice(&[0u8; 32]);
            socket
                .write_all(&tls_record_bytes)
                .expect("the TLS record bytes are written");
        });

    let (mut reader, _writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    let mut probe_byte = [0u8; 1];

    let io_error = reader
        .read(&mut probe_byte)
        .expect_err("bytes that do not decrypt are not plaintext");
    assert_eq!(io_error.kind(), io::ErrorKind::InvalidData);
    server_thread.join().expect("the server thread finished");
}

/// How many bytes one plaintext write hands to rustls at most: its send
/// buffer limit, 64 KiB.
const MAX_PLAINTEXT_WRITE_BYTE_COUNT: usize = 64 * 1024;

#[test]
fn one_write_takes_at_most_sixty_four_kib_and_write_all_delivers_the_rest() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let sent_bytes = build_counting_bytes(MAX_PLAINTEXT_WRITE_BYTE_COUNT + 1000);
    let sent_byte_count = sent_bytes.len();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, move |tls_connection, socket| {
            let (mut reader, _writer) =
                split_tls_stream(tls_connection, socket).expect("split the loopback stream");
            let mut received_bytes = vec![0u8; sent_byte_count];
            reader
                .read_exact(&mut received_bytes)
                .expect("every byte arrives");
            received_bytes
        });

    let (_reader, mut writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    let written_byte_count = writer
        .write(&sent_bytes)
        .expect("the first write is taken in part");
    assert_eq!(written_byte_count, MAX_PLAINTEXT_WRITE_BYTE_COUNT);
    writer
        .write_all(&sent_bytes[written_byte_count..])
        .expect("the rest is written");

    assert_eq!(
        server_thread.join().expect("the server thread finished"),
        sent_bytes
    );
}

#[test]
fn a_write_after_a_write_that_ran_out_of_time_still_takes_bytes() {
    // The timed-out write leaves 64 KiB of encrypted bytes queued. The next
    // write drains them first, so it has room for its own plaintext.
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    // The server reads the exact byte count the client writes, so it finishes
    // without waiting for end of stream and the client holds the connection
    // open until it has.
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, |tls_connection, socket| {
            let (mut reader, _writer) =
                split_tls_stream(tls_connection, socket).expect("split the loopback stream");
            let mut received = vec![0u8; MAX_PLAINTEXT_WRITE_BYTE_COUNT + 5];
            reader
                .read_exact(&mut received)
                .expect("every byte the client wrote arrives");
            received.len()
        });

    let (reader, mut writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    writer.set_deadline(Some(Instant::now()));
    let timeout_error = writer
        .write(&[0u8; MAX_PLAINTEXT_WRITE_BYTE_COUNT])
        .expect_err("no time left ends the write");
    assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);

    writer.set_deadline(None);
    assert_eq!(
        writer.write(b"after").expect("with time again it is taken"),
        5
    );

    assert_eq!(
        server_thread.join().expect("the server thread finished"),
        MAX_PLAINTEXT_WRITE_BYTE_COUNT + 5
    );
    drop(writer);
    drop(reader);
}

/// How many bytes the blocked-write test sends: far past what the loopback
/// socket buffers of any platform hold, so the write blocks on a peer that
/// does not read.
const UNREAD_BYTE_COUNT: usize = 32 * 1024 * 1024;

#[test]
fn a_write_to_a_peer_that_does_not_read_ends_at_the_writers_deadline() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (given_up_sender, given_up_receiver) = std::sync::mpsc::channel::<()>();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, move |_tls_connection, socket| {
            // Reads nothing, and holds the socket open until the write gave up.
            let _ = given_up_receiver.recv_timeout(LOOPBACK_TIMEOUT_DURATION * 3);
            drop(socket);
        });

    let (_reader, mut writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    writer.set_deadline(Some(Instant::now() + SHORT_TIMEOUT_DURATION));

    let write_started_at = Instant::now();
    let timeout_error = writer
        .write_all(&vec![0u8; UNREAD_BYTE_COUNT])
        .expect_err("a peer that does not read never takes the bytes");
    let write_elapsed_duration = write_started_at.elapsed();
    let _ = given_up_sender.send(());

    assert!(
        is_io_timeout(&timeout_error),
        "the write ended on the deadline, not on the bytes: {timeout_error:?}"
    );
    assert!(
        write_elapsed_duration < SHORT_TIMEOUT_DURATION + DEADLINE_SLACK_DURATION,
        "the write returned {write_elapsed_duration:?} after it started, inside its {SHORT_TIMEOUT_DURATION:?} deadline"
    );
    server_thread.join().expect("the server thread finished");
}

/// The 1-second idle timeout counts from the last byte the socket took. A
/// write whose wait counts from its own start returns about 2 seconds after
/// the peer stopped reading: the socket took bytes and then waited a full
/// timeout inside one write, and the next write waited another one.
#[cfg(unix)]
#[test]
fn a_write_to_a_peer_that_stopped_reading_ends_one_idle_timeout_after_the_last_byte_it_took() {
    let idle_timeout = Duration::from_secs(1);
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (given_up_sender, given_up_receiver) = std::sync::mpsc::channel::<()>();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, move |_tls_connection, socket| {
            // Reads nothing, and holds the socket open until the write gave up.
            let _ = given_up_receiver.recv_timeout(LOOPBACK_TIMEOUT_DURATION * 3);
            drop(socket);
        });
    let (_reader, mut writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    writer.set_deadline(None);
    writer.set_idle_timeout(Some(idle_timeout));

    let write_started_at = Instant::now();
    let timeout_error = writer
        .write_all(&vec![0u8; UNREAD_BYTE_COUNT])
        .expect_err("a peer that does not read never takes every byte");
    let write_elapsed_duration = write_started_at.elapsed();
    let _ = given_up_sender.send(());

    assert!(
        is_io_timeout(&timeout_error),
        "the write ended on the idle timeout: {timeout_error:?}"
    );
    assert!(
        write_elapsed_duration >= idle_timeout
            && write_elapsed_duration < idle_timeout + idle_timeout * 3 / 5,
        "the write returned {write_elapsed_duration:?} after it started, one idle timeout after the last byte"
    );
    server_thread.join().expect("the server thread finished");
}

/// The bytes the peer of
/// `one_drain_of_unsent_bytes_gives_each_socket_write_its_own_idle_timeout`
/// takes per read.
#[cfg(unix)]
const PACED_READ_BYTE_COUNT: usize = 16 * 1024;

/// The pause the same peer takes before each read.
#[cfg(unix)]
const PACED_READ_PAUSE_DURATION: Duration = Duration::from_millis(50);

/// The send buffer of the writer's socket in the same test: 8 KiB, which
/// one read of [`PACED_READ_BYTE_COUNT`] bytes empties. A Linux Unix socket
/// reports room once at most a quarter of its send buffer is queued.
#[cfg(unix)]
const PACED_WRITER_SEND_BUFFER_BYTE_COUNT: libc::c_int = 8 * 1024;

#[cfg(unix)]
#[test]
fn one_drain_of_unsent_bytes_gives_each_socket_write_its_own_idle_timeout() {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    let idle_timeout = Duration::from_millis(300);
    let unsent_byte_count = 384 * 1024;
    let (writer_socket, peer_socket) = UnixStream::pair().expect("a socket pair");
    let option_byte_count = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>())
        .expect("the size of an int fits a socklen_t");
    // SAFETY: `PACED_WRITER_SEND_BUFFER_BYTE_COUNT` is one `c_int` that
    // lives through the call, and `option_byte_count` is its size.
    let setsockopt_status = unsafe {
        libc::setsockopt(
            writer_socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            std::ptr::from_ref(&PACED_WRITER_SEND_BUFFER_BYTE_COUNT).cast(),
            option_byte_count,
        )
    };
    assert_eq!(setsockopt_status, 0, "the send buffer size is set");
    let client_connection = ClientConnection::new(
        Arc::new(build_test_client_config()),
        build_test_server_name(),
    )
    .expect("a client connection");
    let (_reader, mut writer) = split_tls_stream(
        rustls::Connection::Client(client_connection),
        TcpStream::from(OwnedFd::from(writer_socket)),
    )
    .expect("split the stream");
    let peer_thread = std::thread::spawn(move || {
        let mut socket_read_bytes = [0u8; PACED_READ_BYTE_COUNT];
        let mut read_byte_count = 0usize;
        while read_byte_count < unsent_byte_count {
            std::thread::sleep(PACED_READ_PAUSE_DURATION);
            match (&peer_socket).read(&mut socket_read_bytes) {
                Ok(0) | Err(_) => break,
                Ok(socket_read_byte_count) => read_byte_count += socket_read_byte_count,
            }
        }
        read_byte_count
    });
    writer.set_deadline(None);
    writer.set_idle_timeout(Some(idle_timeout));
    writer.unsent_encrypted_bytes = vec![7u8; unsent_byte_count];

    let drain_started_at = Instant::now();
    let drain_result = writer.send_unsent_encrypted_bytes();
    let drain_elapsed_duration = drain_started_at.elapsed();

    assert!(
        drain_result.is_ok(),
        "each socket write took a byte within its idle timeout: {drain_result:?}"
    );
    assert_eq!(writer.unsent_encrypted_bytes, Vec::<u8>::new());
    assert!(
        drain_elapsed_duration > idle_timeout * 2,
        "the peer's pace held the drain past two idle timeouts: {drain_elapsed_duration:?}"
    );
    assert_eq!(
        peer_thread.join().expect("the peer thread finished"),
        unsent_byte_count
    );
}

#[cfg(windows)]
#[test]
fn a_write_that_runs_out_of_time_on_windows_closes_the_connection() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (given_up_sender, given_up_receiver) = std::sync::mpsc::channel::<()>();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, move |_tls_connection, socket| {
            // Reads nothing, and holds the socket open until the reader saw the
            // connection end.
            let _ = given_up_receiver.recv_timeout(LOOPBACK_TIMEOUT_DURATION * 3);
            drop(socket);
        });
    let (mut reader, mut writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    writer.set_deadline(None);
    writer.set_idle_timeout(Some(SHORT_TIMEOUT_DURATION));
    reader.set_deadline(Some(Instant::now() + LOOPBACK_TIMEOUT_DURATION));

    let timeout_error = writer
        .write_all(&vec![0u8; UNREAD_BYTE_COUNT])
        .expect_err("a peer that does not read never takes every byte");
    assert!(
        is_io_timeout(&timeout_error),
        "the write ended on the idle timeout: {timeout_error:?}"
    );

    let read_started_at = Instant::now();
    let mut plaintext_buffer = [0u8; 16];
    let read_result = reader.read(&mut plaintext_buffer);
    let read_elapsed_duration = read_started_at.elapsed();
    let _ = given_up_sender.send(());

    assert!(
        !matches!(&read_result, Err(read_error) if is_io_timeout(read_error)),
        "the read ends on the closed connection, not on its deadline: {read_result:?}"
    );
    assert!(
        read_elapsed_duration < DEADLINE_SLACK_DURATION,
        "the read returned {read_elapsed_duration:?} after it started"
    );
    server_thread.join().expect("the server thread finished");
}

#[test]
fn a_read_whose_bytes_arrive_within_the_idle_timeout_of_each_other_is_read_whole() {
    // The server sends the 16 KiB record in twenty pieces 100 ms apart once
    // the read starts. The last piece leaves 1.9 seconds after the read
    // starts, later than the 1-second idle timeout, and no piece leaves more
    // than 100 ms after the one before it.
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let sent_plaintext = build_counting_bytes(16 * 1024);
    let server_plaintext = sent_plaintext.clone();
    let (read_started_sender, read_started_receiver) = std::sync::mpsc::channel::<()>();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, move |mut tls_connection, mut socket| {
            tls_connection
                .writer()
                .write_all(&server_plaintext)
                .expect("the plaintext is taken");
            let mut encrypted_bytes = Vec::new();
            while tls_connection.wants_write() {
                tls_connection
                    .write_tls(&mut encrypted_bytes)
                    .expect("the records are taken");
            }
            read_started_receiver
                .recv_timeout(LOOPBACK_TIMEOUT_DURATION)
                .expect("the read starts");
            let piece_byte_count = encrypted_bytes.len().div_ceil(20);
            for (piece_index, encrypted_piece) in
                encrypted_bytes.chunks(piece_byte_count).enumerate()
            {
                if piece_index > 0 {
                    std::thread::sleep(Duration::from_millis(100));
                }
                socket
                    .write_all(encrypted_piece)
                    .expect("the piece is written");
            }
            socket
        });

    let (mut reader, _writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    reader.set_deadline(None);
    reader.set_idle_timeout(Some(Duration::from_secs(1)));
    let read_started_at = Instant::now();
    read_started_sender
        .send(())
        .expect("the server waits for the read");
    let mut received_plaintext = vec![0u8; sent_plaintext.len()];

    reader
        .read_exact(&mut received_plaintext)
        .expect("every byte arrives");

    assert_eq!(received_plaintext, sent_plaintext);
    assert!(
        read_started_at.elapsed() > Duration::from_secs(1),
        "the plaintext took longer than one idle timeout to arrive"
    );
    drop(server_thread.join().expect("the server thread finished"));
}

#[cfg(windows)]
#[test]
fn each_socket_write_waits_at_most_the_earlier_of_the_deadline_and_the_idle_timeout() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (written_sender, written_receiver) = std::sync::mpsc::channel::<()>();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, move |_tls_connection, socket| {
            // Reads nothing, and holds the socket open until both writes are
            // taken.
            let _ = written_receiver.recv_timeout(LOOPBACK_TIMEOUT_DURATION);
            drop(socket);
        });
    let (_reader, mut writer) = dial_tls_stream(
        &server_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    writer.set_deadline(None);
    writer.set_idle_timeout(Some(Duration::from_secs(30)));

    writer
        .write_all(b"first")
        .expect("the first write is taken");

    let idle_write_timeout = writer
        .socket
        .write_timeout()
        .expect("read the timeout")
        .expect("a write timeout is set");
    assert!(
        idle_write_timeout > Duration::from_secs(29)
            && idle_write_timeout <= Duration::from_secs(30),
        "the socket write waits at most the idle timeout: {idle_write_timeout:?}"
    );

    writer.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    writer
        .write_all(b"second")
        .expect("the second write is taken");

    let deadline_write_timeout = writer
        .socket
        .write_timeout()
        .expect("read the timeout")
        .expect("a write timeout is set");
    assert!(
        deadline_write_timeout > Duration::from_secs(9)
            && deadline_write_timeout <= Duration::from_secs(10),
        "the socket write waits at most the time left until the deadline: {deadline_write_timeout:?}"
    );
    let _ = written_sender.send(());
    server_thread.join().expect("the server thread finished");
}

/// How many bytes each end writes in the two-way test: far past what the
/// socket buffers between the two ends hold, so each writer blocks on a full
/// socket while the other end writes too.
const TWO_WAY_BYTE_COUNT: usize = 8 * 1024 * 1024;

/// The most bytes the slow link carries in one step.
const SLOW_LINK_CHUNK_BYTE_COUNT: usize = 4096;

/// How long the slow link waits after each step.
const SLOW_LINK_PAUSE_DURATION: Duration = Duration::from_millis(1);

/// `byte_count` bytes that count from `0` to `250` and then start again at
/// `0`: the byte at index `n` is `n % 251`.
fn build_counting_bytes(byte_count: usize) -> Vec<u8> {
    (0..byte_count)
        .map(|byte_index| u8::try_from(byte_index % 251).expect("a value below 251 fits in u8"))
        .collect()
}

/// Copy the bytes `source_socket` receives onto `destination_socket`, at most
/// [`SLOW_LINK_CHUNK_BYTE_COUNT`] bytes per step with a
/// [`SLOW_LINK_PAUSE_DURATION`] pause after each step. Stops at the end of
/// `source_socket`'s stream or at the first failure, then shuts the writing
/// direction of `destination_socket`.
fn carry_bytes_slowly(mut source_socket: TcpStream, mut destination_socket: TcpStream) {
    let mut carried_chunk = [0u8; SLOW_LINK_CHUNK_BYTE_COUNT];
    loop {
        let carried_byte_count = match source_socket.read(&mut carried_chunk) {
            Ok(0) | Err(_) => break,
            Ok(carried_byte_count) => carried_byte_count,
        };
        if destination_socket
            .write_all(&carried_chunk[..carried_byte_count])
            .is_err()
        {
            break;
        }
        std::thread::sleep(SLOW_LINK_PAUSE_DURATION);
    }
    let _ = destination_socket.shutdown(std::net::Shutdown::Write);
}

/// Listen on a loopback port and join the one connection that arrives to
/// `server_address` through [`carry_bytes_slowly`], one thread per direction.
/// Returns the address to dial.
fn start_slow_link_to(server_address: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let slow_link_address = listener.local_addr().expect("read the bound address");
    let server_address = server_address.to_string();
    std::thread::spawn(move || {
        let (dialled_socket, _) = listener.accept().expect("accept the client");
        let server_socket = TcpStream::connect(&server_address).expect("connect to the server");
        let dialled_socket_copy = dialled_socket.try_clone().expect("clone the client socket");
        let server_socket_copy = server_socket.try_clone().expect("clone the server socket");
        std::thread::spawn(move || carry_bytes_slowly(dialled_socket_copy, server_socket_copy));
        carry_bytes_slowly(server_socket, dialled_socket);
    });
    slow_link_address.to_string()
}

#[test]
fn both_ends_writing_more_than_a_slow_link_holds_at_once_deliver_every_byte_both_ways() {
    let (server_config, certificate_fingerprint) = build_fresh_server_config();
    let (server_address, server_thread) =
        serve_after_tls_handshake(server_config, |tls_connection, socket| {
            split_tls_stream(tls_connection, socket).expect("split the loopback stream")
        });
    let slow_link_address = start_slow_link_to(&server_address);
    let (mut client_reader, mut client_writer) = dial_tls_stream(
        &slow_link_address,
        &certificate_fingerprint,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect("the dial opens");
    let (mut server_reader, mut server_writer) =
        server_thread.join().expect("the server thread finished");
    client_reader.set_deadline(None);
    client_writer.set_deadline(None);
    server_reader.set_deadline(None);
    server_writer.set_deadline(None);
    let (finished_half_sender, finished_half_receiver) =
        std::sync::mpsc::channel::<(&'static str, bool)>();

    for (half_name, mut writer) in [
        ("client writer", client_writer),
        ("server writer", server_writer),
    ] {
        let finished_half_sender = finished_half_sender.clone();
        std::thread::spawn(move || {
            let is_written = writer
                .write_all(&build_counting_bytes(TWO_WAY_BYTE_COUNT))
                .is_ok();
            let _ = finished_half_sender.send((half_name, is_written));
            writer
        });
    }
    for (half_name, mut reader) in [
        ("client reader", client_reader),
        ("server reader", server_reader),
    ] {
        let finished_half_sender = finished_half_sender.clone();
        std::thread::spawn(move || {
            let mut received_bytes = vec![0u8; TWO_WAY_BYTE_COUNT];
            let is_read = reader.read_exact(&mut received_bytes).is_ok()
                && received_bytes == build_counting_bytes(TWO_WAY_BYTE_COUNT);
            let _ = finished_half_sender.send((half_name, is_read));
            reader
        });
    }

    let mut finished_halves: Vec<(&'static str, bool)> = (0..4)
        .map(|_| {
            finished_half_receiver
                .recv_timeout(LOOPBACK_TIMEOUT_DURATION * 3)
                .expect("every half finishes: no end waits on the other forever")
        })
        .collect();
    finished_halves.sort_unstable();
    assert_eq!(
        finished_halves,
        vec![
            ("client reader", true),
            ("client writer", true),
            ("server reader", true),
            ("server writer", true),
        ]
    );
}

#[test]
fn less_than_a_millisecond_left_counts_as_no_time_left() {
    let (socket, _peer) = build_loopback_socket_pair();

    let timeout_error = set_socket_timeout_until(
        &socket,
        Some(Instant::now() + Duration::from_micros(500)),
        TcpStream::set_write_timeout,
    )
    .expect_err("less than a millisecond is no time left");

    assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(timeout_error.to_string(), "this step ran out of time");
    assert_eq!(socket.read_timeout().expect("read the timeout"), None);
    assert_eq!(socket.write_timeout().expect("read the timeout"), None);
}

#[test]
fn an_empty_buffer_reads_as_zero_bytes_before_the_socket_is_touched() {
    let (mut reader, _writer, _peer) = build_split_tls_without_handshake();
    // A read that reached the socket would wait for bytes that never come
    // and end on this deadline instead of returning `0`.
    reader.set_deadline(Some(Instant::now() + Duration::from_millis(100)));

    assert_eq!(
        reader
            .read(&mut [])
            .expect("an empty buffer is not a failure"),
        0
    );
}

#[test]
fn a_read_with_no_time_left_is_timed_out_before_the_socket_is_touched() {
    let (mut reader, _writer, peer) = build_split_tls_without_handshake();
    reader.set_deadline(Some(Instant::now()));
    let mut probe_byte = [0u8; 1];

    let io_error = reader
        .read(&mut probe_byte)
        .expect_err("no time left ends the read");

    assert_eq!(io_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(io_error.to_string(), "this step ran out of time");
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set a read timeout");
    let peer_read_error = (&peer)
        .read(&mut probe_byte)
        .expect_err("no byte reached the peer");
    assert!(
        is_io_timeout(&peer_read_error),
        "the peer's read ended on its timeout, not on bytes: {peer_read_error:?}"
    );
}

#[test]
fn a_write_with_no_time_left_is_timed_out_before_the_socket_is_touched() {
    let (_reader, mut writer, peer) = build_split_tls_without_handshake();
    writer.set_deadline(Some(Instant::now()));

    let io_error = writer
        .write(b"never sent")
        .expect_err("no time left ends the write");

    assert_eq!(io_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(io_error.to_string(), "this step ran out of time");
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set a read timeout");
    let mut probe_byte = [0u8; 1];
    let peer_read_error = (&peer)
        .read(&mut probe_byte)
        .expect_err("no byte reached the peer");
    assert!(
        is_io_timeout(&peer_read_error),
        "the peer's read ended on its timeout, not on bytes: {peer_read_error:?}"
    );
}

#[test]
fn an_empty_write_takes_zero_bytes() {
    let (_reader, mut writer, _peer) = build_split_tls_without_handshake();

    assert_eq!(
        writer.write(b"").expect("an empty write is not a failure"),
        0
    );
}

#[test]
fn the_deadline_trait_reaches_the_halves_own_deadline_and_idle_timeout() {
    let (mut reader, mut writer, _peer) = build_split_tls_without_handshake();
    let deadline = Instant::now() + Duration::from_secs(60);
    let idle_timeout = Duration::from_secs(30);
    writer
        .socket
        .set_write_timeout(Some(Duration::from_secs(9)))
        .expect("set a write timeout");
    reader
        .socket
        .set_read_timeout(Some(Duration::from_secs(9)))
        .expect("set a read timeout");

    Deadlined::set_deadline(&mut reader, Some(deadline));
    Deadlined::set_deadline(&mut writer, None);
    Deadlined::set_idle_timeout(&mut reader, None);
    Deadlined::set_idle_timeout(&mut writer, Some(idle_timeout));

    assert_eq!(reader.deadline, Some(deadline));
    assert_eq!(writer.deadline, None);
    assert_eq!(reader.idle_timeout, None);
    assert_eq!(writer.idle_timeout, Some(idle_timeout));
    // Windows clears a half's own socket timeout with its limit; Unix waits
    // with `poll` and leaves the socket timeouts as they are.
    let expected_cleared_timeout = if cfg!(windows) {
        None
    } else {
        Some(Duration::from_secs(9))
    };
    assert_eq!(
        reader.socket.read_timeout().expect("read the timeout"),
        expected_cleared_timeout
    );
    assert_eq!(
        writer.socket.write_timeout().expect("read the timeout"),
        expected_cleared_timeout
    );
}

#[test]
fn a_peer_whose_bytes_are_not_a_handshake_ends_it_with_invalid_data() {
    let (mut dialled, mut peer) = build_loopback_socket_pair();
    let client = ClientConnection::new(
        Arc::new(build_test_client_config()),
        build_test_server_name(),
    )
    .expect("a client connection");
    let mut tls_connection = rustls::Connection::Client(client);
    peer.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
        .expect("the peer's bytes are written");

    let io_error = run_tls_handshake(
        &mut tls_connection,
        &mut dialled,
        Instant::now() + LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("bytes that are not a handshake end it");

    assert_eq!(io_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        io_error.to_string(),
        "received corrupt message of type InvalidContentType"
    );
}

#[test]
fn a_server_whose_bytes_are_not_a_handshake_is_a_handshake_failure_carrying_its_words() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        // Held open until the client has read the answer and hung up.
        let mut remaining_bytes = Vec::new();
        let _ = socket.read_to_end(&mut remaining_bytes);
    });

    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a server that does not speak TLS never finishes the handshake");

    let IpcError::TlsHandshakeFailed {
        server_address: named_server_address,
        error_detail,
    } = ipc_error
    else {
        panic!("bytes that are not a handshake are a handshake failure: {ipc_error}");
    };
    assert_eq!(named_server_address, server_address.to_string());
    assert_eq!(
        error_detail,
        "received corrupt message of type InvalidContentType"
    );
    let _ = server_thread.join();
}

#[test]
fn a_server_that_answers_the_client_hello_with_handshake_failure_refused_the_key_exchange() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server_address = listener.local_addr().expect("read the bound address");

    let server_thread = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let mut client_hello_bytes = [0u8; 5];
        if socket.read_exact(&mut client_hello_bytes).is_err() {
            return;
        }
        // An alert record: type 21, version 3.3, length 2, level fatal (2),
        // description handshake_failure (40).
        let _ = socket.write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28]);
        let mut remaining_bytes = Vec::new();
        let _ = socket.read_to_end(&mut remaining_bytes);
    });

    let ipc_error = dial_tls_stream(
        &server_address.to_string(),
        UNMATCHED_CERTIFICATE_FINGERPRINT,
        LOOPBACK_TIMEOUT_DURATION,
    )
    .expect_err("a server that sends handshake_failure never finishes the handshake");

    let IpcError::TlsKeyExchangeRefused {
        server_address: named_server_address,
    } = ipc_error
    else {
        panic!("a handshake_failure alert is a refused key exchange: {ipc_error}");
    };
    assert_eq!(named_server_address, server_address.to_string());
    let _ = server_thread.join();
}

#[test]
fn the_expected_fingerprint_is_compared_byte_for_byte() {
    let lowercase_certificate_fingerprint =
        compute_certificate_fingerprint(b"the first certificate");
    let uppercase_certificate_fingerprint = lowercase_certificate_fingerprint.to_uppercase();
    let fingerprint_verifier = FingerprintVerifier::from_optional_certificate_fingerprint(Some(
        &uppercase_certificate_fingerprint,
    ));

    let verification_error =
        verify_test_certificate(&fingerprint_verifier, b"the first certificate")
            .expect_err("an uppercase fingerprint does not match the lowercase one");

    assert_eq!(
        verification_error,
        rustls::Error::General(format!(
            "the expected certificate is sha256:{uppercase_certificate_fingerprint}, the server \
             presented sha256:{lowercase_certificate_fingerprint}"
        ))
    );
    assert_eq!(
        fingerprint_verifier.get_presented_certificate_fingerprint(),
        Some(lowercase_certificate_fingerprint)
    );
}

#[test]
fn a_verifier_remembers_the_last_certificate_it_was_shown() {
    let fingerprint_verifier = FingerprintVerifier::from_optional_certificate_fingerprint(Some(
        &compute_certificate_fingerprint(b"the second certificate"),
    ));
    verify_test_certificate(&fingerprint_verifier, b"the first certificate")
        .expect_err("a certificate other than the expected one is refused");
    verify_test_certificate(&fingerprint_verifier, b"the second certificate")
        .expect("the expected certificate is taken");

    assert_eq!(
        fingerprint_verifier.get_presented_certificate_fingerprint(),
        Some(compute_certificate_fingerprint(b"the second certificate"))
    );
}

/// The read timeout the late-byte tests set on a socket: 20 ms, shorter than
/// [`LATE_BYTE_DELAY_DURATION`].
#[cfg(unix)]
const SHORT_SOCKET_READ_TIMEOUT_DURATION: Duration = Duration::from_millis(20);

/// How long the late-byte tests wait before they send: 200 ms.
#[cfg(unix)]
const LATE_BYTE_DELAY_DURATION: Duration = Duration::from_millis(200);

#[cfg(unix)]
#[test]
fn a_read_of_a_blocking_socket_waits_past_the_read_timeout_of_the_socket() {
    let (socket, mut peer) = build_loopback_socket_pair();
    socket
        .set_read_timeout(Some(SHORT_SOCKET_READ_TIMEOUT_DURATION))
        .expect("set a read timeout");
    let sending_thread = std::thread::spawn(move || {
        std::thread::sleep(LATE_BYTE_DELAY_DURATION);
        peer.write_all(b"late").expect("the late bytes are written");
        peer
    });

    let mut read_bytes = [0u8; 8];
    let read_byte_count =
        read_socket_bytes_before(&socket, &mut read_bytes, None).expect("the late bytes are read");

    assert_eq!(&read_bytes[..read_byte_count], b"late");
    drop(sending_thread.join().expect("the sending thread ends"));
}

#[cfg(unix)]
#[test]
fn a_read_of_a_blocking_socket_ends_at_its_deadline() {
    let (socket, _peer) = build_loopback_socket_pair();
    let read_started_at = Instant::now();

    let timeout_error = read_socket_bytes_before(
        &socket,
        &mut [0u8; 1],
        Some(read_started_at + SHORT_TIMEOUT_DURATION),
    )
    .expect_err("no byte comes before the deadline");

    let read_duration = read_started_at.elapsed();
    assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(timeout_error.to_string(), "this step ran out of time");
    assert!(
        read_duration >= SHORT_TIMEOUT_DURATION - Duration::from_millis(1)
            && read_duration < SHORT_TIMEOUT_DURATION + DEADLINE_SLACK_DURATION,
        "the read took {read_duration:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_read_whose_deadline_passed_leaves_the_waiting_bytes_on_the_socket() {
    let (socket, mut peer) = build_loopback_socket_pair();
    peer.write_all(b"kept").expect("the bytes are written");
    wait_for_socket_byte(&socket).expect("the bytes arrive");
    let mut read_bytes = [0u8; 8];

    let timeout_error = read_socket_bytes_before(&socket, &mut read_bytes, Some(Instant::now()))
        .expect_err("no time left ends the read");

    assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);
    let read_byte_count = read_socket_bytes_before(&socket, &mut read_bytes, None)
        .expect("the waiting bytes are read");
    assert_eq!(&read_bytes[..read_byte_count], b"kept");
}

#[cfg(unix)]
#[test]
fn a_shutdown_of_either_end_ends_a_polled_read_of_a_blocking_socket() {
    for is_peer_shut_down in [true, false] {
        let (socket, peer) = build_loopback_socket_pair();
        let closing_handle = if is_peer_shut_down { &peer } else { &socket };
        let closing_handle = closing_handle.try_clone().expect("clone the closing end");
        let closing_thread = std::thread::spawn(move || {
            std::thread::sleep(LATE_BYTE_DELAY_DURATION);
            shut_down_tcp_stream(&closing_handle);
        });

        let mut read_bytes = Vec::new();
        let read_byte_count = PolledSocketReader(&socket)
            .read_to_end(&mut read_bytes)
            .expect("the stream ends");

        assert_eq!(read_byte_count, 0, "peer shut down: {is_peer_shut_down}");
        closing_thread.join().expect("the closing thread ends");
        drop(peer);
    }
}

#[cfg(unix)]
#[test]
fn a_handshake_with_a_silent_peer_ends_at_its_deadline_with_no_read_timeout_on_the_socket() {
    let (mut dialled, _peer) = build_loopback_socket_pair();
    let client_connection = ClientConnection::new(
        Arc::new(build_test_client_config()),
        build_test_server_name(),
    )
    .expect("a client connection");
    let mut tls_connection = rustls::Connection::Client(client_connection);

    let timeout_error = run_tls_handshake(
        &mut tls_connection,
        &mut dialled,
        Instant::now() + SHORT_TIMEOUT_DURATION,
    )
    .expect_err("a silent peer ends the handshake");

    assert_eq!(
        timeout_error.to_string(),
        "the TLS handshake did not finish in time"
    );
    assert_eq!(dialled.read_timeout().expect("read the timeout"), None);
}

/// Poll the check of `viewer_engine`, as a waiting call does, for
/// `wait_duration` or until the link has no check.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_on_link(viewer_engine: &ForwardStreamEngine, wait_duration: Duration) {
    let deadline = Instant::now() + wait_duration;
    let mut seen_read_count = None;
    while let Some(check_wait) = viewer_engine.check_waiting_link(&mut seen_read_count) {
        if Instant::now() >= deadline {
            return;
        }
        // Another call starts to wait.
        viewer_engine.check_waiting_link(&mut None);
        std::thread::sleep(check_wait.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// A peer whose engine answers each probe keeps its link. A peer that takes the
/// bytes and answers nothing loses it within 4 seconds.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_waiting_call_keeps_a_link_that_answers_and_ends_a_silent_one() {
    for is_peer_answering in [true, false] {
        let (server_config, certificate_fingerprint) = build_fresh_server_config();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let server_address = listener.local_addr().expect("read the bound address");
        let (test_ended_sender, test_ended_receiver) = std::sync::mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept the client");
            let mut tls_connection = rustls::Connection::Server(
                ServerConnection::new(Arc::new(server_config)).expect("a server connection"),
            );
            run_tls_handshake(
                &mut tls_connection,
                &mut socket,
                Instant::now() + LOOPBACK_TIMEOUT_DURATION,
            )
            .expect("the loopback handshake finishes");
            let (reader, writer) =
                split_tls_stream(tls_connection, socket).expect("split the loopback stream");
            let (frame_reader, frame_writer) =
                build_frame_halves(Box::new(reader), Box::new(writer));
            let router_engine =
                ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Router, None)
                    .expect("an engine");
            let silent_halves = if is_peer_answering {
                let generation = router_engine.claim_link_generation().expect("a generation");
                router_engine
                    .attach_link(generation, frame_reader, frame_writer)
                    .expect("the link attaches");
                None
            } else {
                Some((frame_reader, frame_writer))
            };
            let _ = test_ended_receiver.recv();
            drop(silent_halves);
            router_engine.close_all();
        });
        let (reader, writer) = dial_tls_stream(
            &server_address.to_string(),
            &certificate_fingerprint,
            LOOPBACK_TIMEOUT_DURATION,
        )
        .expect("the dial opens");
        let (frame_reader, frame_writer) = build_frame_halves(Box::new(reader), Box::new(writer));
        let viewer_engine =
            ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
                .expect("an engine");
        let generation = viewer_engine.claim_link_generation().expect("a generation");
        viewer_engine
            .attach_link(generation, frame_reader, frame_writer)
            .expect("the link attaches");
        viewer_engine.measure_round_trip(Duration::from_millis(1));

        wait_on_link(&viewer_engine, Duration::from_secs(4));

        assert_eq!(viewer_engine.is_link_silent(), !is_peer_answering);
        viewer_engine.close_all();
        drop(test_ended_sender);
        server_thread.join().expect("the server thread ends");
    }
}

#[test]
fn a_stop_ends_every_handshake_of_a_server_with_several_addresses() {
    // Bound and never accepted: each TCP connect ends, and each handshake
    // waits.
    let silent_listeners: Vec<TcpListener> = (0..2)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind loopback"))
        .collect();
    let server_addresses: Vec<String> = silent_listeners
        .iter()
        .map(|listener| {
            listener
                .local_addr()
                .expect("read the bound address")
                .to_string()
        })
        .collect();
    let dial_stop = Arc::new(TransferStop::default());
    let stopping_dial_stop = Arc::clone(&dial_stop);
    let stopping_thread = std::thread::spawn(move || {
        // Both dials run by then.
        std::thread::sleep(CONNECTION_ATTEMPT_DELAY_DURATION * 2);
        stopping_dial_stop.stop();
    });

    let dial_started_at = Instant::now();
    let dial_result = connect_first_checked_tls_stream(
        &server_addresses,
        None,
        Duration::from_secs(60),
        Some(&dial_stop),
    );
    let dial_duration = dial_started_at.elapsed();

    stopping_thread
        .join()
        .expect("the stopping thread finished");
    assert!(dial_result.is_err());
    assert!(
        dial_duration < Duration::from_secs(30),
        "the dial took {dial_duration:?}"
    );
}
