//! Tests of the socket table: the `/proc/net/tcp` parser over invented
//! rows, and the peer check and listening-port list against real
//! loopback sockets the test itself holds.

use super::*;

use std::collections::HashSet;
use std::net::{TcpListener, TcpStream};

/// Bind a loopback listener, connect one client to it, and accept the
/// connection. The client stream stays open beside the accepted one.
fn build_connected_pair() -> (TcpListener, TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let client_stream = TcpStream::connect(listener_address).expect("connect the client");
    let (accepted_stream, _) = listener.accept().expect("accept the client");
    (listener, client_stream, accepted_stream)
}

/// Hold the listener-test lock until the guard drops.
fn lock_listening_port_tests() -> std::sync::MutexGuard<'static, ()> {
    LISTENING_PORT_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn the_peer_of_a_connected_pair_is_owned_by_the_current_user() {
    let _lock = lock_listening_port_tests();
    let (_listener, _client_stream, accepted_stream) = build_connected_pair();
    assert!(is_tcp_peer_owned_by_current_user(&accepted_stream));
    assert!(is_tcp_peer_owned_by_current_user(&_client_stream));
}

#[test]
fn the_listening_ports_of_this_process_hold_the_bound_port() {
    let _lock = lock_listening_port_tests();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let bound_port = listener.local_addr().expect("the listener address").port();
    let process_ids: HashSet<u32> = HashSet::from([std::process::id()]);
    let listening_ports = list_listening_tcp_ports_of_processes(&process_ids);
    assert!(
        listening_ports
            .iter()
            .any(|listening_port| listening_port.port == bound_port
                && listening_port.process_id == std::process::id()
                && listening_port.listen_address == std::net::IpAddr::from([127, 0, 0, 1])),
        "expected port {bound_port} in {listening_ports:?}"
    );
}

#[test]
fn the_listening_ports_of_no_process_are_empty() {
    let process_ids: HashSet<u32> = HashSet::from([u32::MAX]);
    assert!(list_listening_tcp_ports_of_processes(&process_ids).is_empty());
}

#[cfg(unix)]
#[test]
fn the_peer_of_a_unix_pair_is_owned_by_the_current_user() {
    let socket_directory = tempfile::tempdir().expect("the socket directory");
    let socket_path = socket_directory.path().join("peer.sock");
    let listener =
        std::os::unix::net::UnixListener::bind(&socket_path).expect("bind the unix listener");
    let client_stream =
        std::os::unix::net::UnixStream::connect(&socket_path).expect("connect the client");
    let (accepted_stream, _) = listener.accept().expect("accept the client");
    assert!(is_unix_peer_owned_by_current_user(&accepted_stream));
    assert!(is_unix_peer_owned_by_current_user(&client_stream));
}

#[cfg(target_os = "linux")]
#[test]
fn parse_proc_net_tcp_reads_fields_by_kernel_position() {
    let table_text = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000   501        0 12345 1 00000000 100 0 0 10 0\n\
   1: 0100007F:9C40 0100007F:1F90 01 00000000:00000000 00:00000000 00000000   502        0 67890 1 00000000 100 0 0 10 0\n";
    let rows = parse_proc_net_tcp(table_text);
    assert_eq!(
        rows,
        vec![
            ProcNetTcpRow {
                local_address: "0100007F:1F90".to_string(),
                remote_address: "00000000:0000".to_string(),
                state: "0A".to_string(),
                user_id: 501,
                inode: 12345,
            },
            ProcNetTcpRow {
                local_address: "0100007F:9C40".to_string(),
                remote_address: "0100007F:1F90".to_string(),
                state: "01".to_string(),
                user_id: 502,
                inode: 67890,
            },
        ]
    );
    assert_eq!(parse_proc_net_tcp_local_port("0100007F:1F90"), Some(0x1F90));
}

#[cfg(target_os = "linux")]
#[test]
fn parse_proc_net_tcp_skips_rows_with_too_few_fields() {
    let table_text = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 12345\n\
   1: 0100007F:9C40 0100007F:1F90 01 00000000:00000000 00:00000000 00000000   502        0 67890 1 00000000 100 0 0 10 0\n";
    let rows = parse_proc_net_tcp(table_text);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_id, 502);
    assert_eq!(rows[0].inode, 67890);
}

#[cfg(target_os = "linux")]
#[test]
fn parse_socket_inode_link_reads_the_inode_number() {
    assert_eq!(parse_socket_inode_link("socket:[12345]"), Some(12345));
    assert_eq!(parse_socket_inode_link("pipe:[7]"), Option::<u64>::None);
}

#[test]
fn the_peer_owner_row_is_the_reciprocal_row_not_our_own_socket() {
    let mut own_address = [0u8; 16];
    own_address[..4].copy_from_slice(&[127, 0, 0, 1]);
    let mut peer_address = [0u8; 16];
    peer_address[..4].copy_from_slice(&[127, 0, 0, 1]);
    let local_end = TcpSocketTuple {
        is_ipv6: false,
        address: own_address,
        port: 5173,
    };
    let peer_end = TcpSocketTuple {
        is_ipv6: false,
        address: peer_address,
        port: 50_000,
    };
    // Our own accepted socket (pid 5000) and the peer's client socket
    // (pid 5001): the peer owner is 5001, the process of the reciprocal
    // row.
    let table_rows = vec![
        TcpTableRow {
            local_end,
            remote_end: peer_end,
            process_id: 5000,
        },
        TcpTableRow {
            local_end: peer_end,
            remote_end: local_end,
            process_id: 5001,
        },
    ];
    assert_eq!(
        find_tcp_peer_process_id(&table_rows, local_end, peer_end),
        Some(5001)
    );
    assert_eq!(
        find_tcp_peer_process_id(&table_rows[..1], local_end, peer_end),
        None
    );
    assert_eq!(find_tcp_peer_process_id(&[], local_end, peer_end), None);
}
