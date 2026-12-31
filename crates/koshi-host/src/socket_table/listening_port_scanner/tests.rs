//! Tests of `ListeningPortScanner` over listeners this test process
//! itself holds, over invented pane roots, and of the connect-host
//! mapping over invented addresses.

use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Hold the listener-test lock until the guard drops.
fn lock_listening_port_tests() -> std::sync::MutexGuard<'static, ()> {
    crate::socket_table::LISTENING_PORT_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The pane roots holding only this test process.
fn build_this_process_roots() -> HashSet<u32> {
    HashSet::from([std::process::id()])
}

/// Count the callback loads in `counter` and return this process's
/// owner mapping under `owner_name`.
fn build_counting_owner_loader(
    counter: Arc<AtomicUsize>,
    owner_name: &str,
) -> impl FnMut() -> Option<HashMap<u32, String>> {
    let owner_name = owner_name.to_string();
    move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Some(HashMap::from([(std::process::id(), owner_name.clone())]))
    }
}

/// The entries of `listening_port_owners` on `port`.
fn owners_on(
    listening_port_owners: &[(ListeningTcpPort, String)],
    port: u16,
) -> Vec<(ListeningTcpPort, String)> {
    listening_port_owners
        .iter()
        .filter(|(listening_port, _)| listening_port.port == port)
        .cloned()
        .collect()
}

#[test]
fn a_ipv4_loopback_listener_is_found_with_its_address_and_owner() {
    let _lock = lock_listening_port_tests();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let bound_port = listener.local_addr().expect("the listener address").port();
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let mut scanner = ListeningPortScanner::<String>::new();
    let listening_port_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the scan reads")
        .pane_ports;
    assert_eq!(
        owners_on(&listening_port_owners, bound_port),
        vec![(
            ListeningTcpPort {
                port: bound_port,
                process_id: std::process::id(),
                listen_address: IpAddr::from([127, 0, 0, 1]),
            },
            "vite".to_string(),
        )]
    );
}

#[test]
fn a_ipv6_loopback_listener_alone_is_found_with_its_address() {
    let _lock = lock_listening_port_tests();
    let Ok(listener) = TcpListener::bind("[::1]:0") else {
        // The machine has no IPv6 loopback to bind.
        return;
    };
    let bound_port = listener.local_addr().expect("the listener address").port();
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let mut scanner = ListeningPortScanner::<String>::new();
    let listening_port_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the scan reads")
        .pane_ports;
    assert_eq!(
        owners_on(&listening_port_owners, bound_port),
        vec![(
            ListeningTcpPort {
                port: bound_port,
                process_id: std::process::id(),
                listen_address: IpAddr::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            "vite".to_string(),
        )]
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_second_scan_without_a_new_socket_loads_no_owner() {
    let _lock = lock_listening_port_tests();
    let _listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let mut scanner = ListeningPortScanner::<String>::new();
    let first_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the first scan reads")
        .pane_ports;
    assert_eq!(load_count.load(Ordering::SeqCst), 1);
    let second_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the second scan reads")
        .pane_ports;
    assert_eq!(load_count.load(Ordering::SeqCst), 1);
    assert_eq!(first_owners, second_owners);
}

#[test]
fn a_closed_listener_leaves_the_next_scan() {
    let _lock = lock_listening_port_tests();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let bound_port = listener.local_addr().expect("the listener address").port();
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let mut scanner = ListeningPortScanner::<String>::new();
    let first_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the first scan reads")
        .pane_ports;
    assert_eq!(owners_on(&first_owners, bound_port).len(), 1);
    drop(listener);
    let second_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the second scan reads")
        .pane_ports;
    assert_eq!(
        owners_on(&second_owners, bound_port),
        Vec::<(ListeningTcpPort, String)>::new()
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_socket_whose_pane_closed_leaves_the_result_when_the_roots_change() {
    let _lock = lock_listening_port_tests();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let bound_port = listener.local_addr().expect("the listener address").port();
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let mut scanner = ListeningPortScanner::<String>::new();
    let first_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the first scan reads")
        .pane_ports;
    assert_eq!(owners_on(&first_owners, bound_port).len(), 1);
    assert_eq!(load_count.load(Ordering::SeqCst), 1);
    // The pane closed: no root holds this process any more, so the
    // changed roots resolve every socket again and the callback maps
    // no owner for it.
    let empty_load_count = Arc::clone(&load_count);
    let mut empty_loader = move || {
        empty_load_count.fetch_add(1, Ordering::SeqCst);
        Some(HashMap::new())
    };
    let second_owners = scanner
        .scan_listening_ports(&HashSet::new(), &BTreeSet::new(), &mut empty_loader)
        .expect("the second scan reads")
        .pane_ports;
    assert_eq!(
        owners_on(&second_owners, bound_port),
        Vec::<(ListeningTcpPort, String)>::new()
    );
    assert_eq!(load_count.load(Ordering::SeqCst), 2);
    drop(listener);
}

#[test]
fn one_port_with_ipv4_and_ipv6_sockets_of_one_process_gives_the_ipv4_one() {
    let _lock = lock_listening_port_tests();
    let Ok(listener_v6) = TcpListener::bind("[::1]:0") else {
        // The machine has no IPv6 loopback to bind.
        return;
    };
    let bound_port = listener_v6
        .local_addr()
        .expect("the listener address")
        .port();
    let Ok(_listener_v4) = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), bound_port)) else {
        // This system binds the second family over the first one's port
        // only through a dual-stack socket; the pair cannot stand here.
        return;
    };
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let mut scanner = ListeningPortScanner::<String>::new();
    let listening_port_owners = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the scan reads")
        .pane_ports;
    assert_eq!(
        owners_on(&listening_port_owners, bound_port),
        vec![(
            ListeningTcpPort {
                port: bound_port,
                process_id: std::process::id(),
                listen_address: IpAddr::from([127, 0, 0, 1]),
            },
            "vite".to_string(),
        )]
    );
}

#[test]
fn the_connect_host_mapping_names_each_listen_address() {
    assert_eq!(
        super::super::compute_listening_port_connect_host(IpAddr::from([0, 0, 0, 0])),
        IpAddr::from([127, 0, 0, 1])
    );
    assert_eq!(
        super::super::compute_listening_port_connect_host(IpAddr::from([0; 16])),
        IpAddr::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
    );
    assert_eq!(
        super::super::compute_listening_port_connect_host(IpAddr::from([127, 0, 0, 1])),
        IpAddr::from([127, 0, 0, 1])
    );
    assert_eq!(
        super::super::compute_listening_port_connect_host(IpAddr::from([192, 0, 2, 7])),
        IpAddr::from([192, 0, 2, 7])
    );
}

#[test]
fn a_process_table_that_does_not_read_fails_the_scan_and_the_next_scan_loads_again() {
    let _lock = lock_listening_port_tests();
    let listener = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), 0)).expect("bind a port");
    let bound_port = listener.local_addr().expect("the listener address").port();
    let mut scanner = ListeningPortScanner::<String>::new();
    let load_count = Arc::new(AtomicUsize::new(0));
    let mut loader = build_counting_owner_loader(Arc::clone(&load_count), "vite");
    let first_scan = scanner
        .scan_listening_ports(&build_this_process_roots(), &BTreeSet::new(), &mut loader)
        .expect("the first scan reads")
        .pane_ports;
    assert_eq!(owners_on(&first_scan, bound_port).len(), 1);
    let changed_roots = HashSet::from([std::process::id(), 5000]);
    let mut failing_loader = || -> Option<HashMap<u32, String>> { None };
    assert_eq!(
        scanner.scan_listening_ports(&changed_roots, &BTreeSet::new(), &mut failing_loader),
        Err(ListeningPortScanError::ProcessTableReadFailed)
    );
    let loads_before_retry = load_count.load(Ordering::SeqCst);
    let retried_scan = scanner
        .scan_listening_ports(&changed_roots, &BTreeSet::new(), &mut loader)
        .expect("the scan after the failed one reads")
        .pane_ports;
    assert_eq!(load_count.load(Ordering::SeqCst), loads_before_retry + 1);
    assert_eq!(
        owners_on(&retried_scan, bound_port),
        vec![(
            ListeningTcpPort {
                port: bound_port,
                process_id: std::process::id(),
                listen_address: IpAddr::from([127, 0, 0, 1]),
            },
            "vite".to_string(),
        )]
    );
    drop(listener);
}

#[test]
fn two_addresses_of_one_process_on_one_port_give_the_lower_address_in_either_order() {
    let socket_on = |address: [u8; 4]| {
        (
            ListeningTcpPort {
                port: 5173,
                process_id: 5000,
                listen_address: IpAddr::from(address),
            },
            "node".to_string(),
        )
    };
    let expected = vec![socket_on([127, 0, 0, 1])];
    assert_eq!(
        dedupe_listening_port_owners(vec![socket_on([127, 0, 0, 2]), socket_on([127, 0, 0, 1])]),
        expected
    );
    assert_eq!(
        dedupe_listening_port_owners(vec![socket_on([127, 0, 0, 1]), socket_on([127, 0, 0, 2])]),
        expected
    );
}

#[test]
fn a_hinted_port_of_this_user_is_found_outside_the_indexed_processes() {
    let _lock = lock_listening_port_tests();
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port binds");
    let bound_port = listener
        .local_addr()
        .expect("the bound address reads")
        .port();
    let free_listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port binds");
    let closed_port = free_listener
        .local_addr()
        .expect("the bound address reads")
        .port();
    drop(free_listener);
    let hinted_ports = BTreeSet::from([bound_port, closed_port]);
    let mut scanner = ListeningPortScanner::<String>::new();

    for _ in 0..2 {
        let listening_port_scan = scanner
            .scan_listening_ports(&HashSet::new(), &hinted_ports, &mut || Some(HashMap::new()))
            .expect("the scan reads");
        assert_eq!(listening_port_scan.pane_ports, Vec::new());
        assert_eq!(
            listening_port_scan.hinted_address_by_port,
            BTreeMap::from([(bound_port, IpAddr::from([127, 0, 0, 1]))])
        );
    }

    drop(listener);
    let listening_port_scan = scanner
        .scan_listening_ports(&HashSet::new(), &hinted_ports, &mut || Some(HashMap::new()))
        .expect("the scan reads");
    assert_eq!(listening_port_scan.hinted_address_by_port, BTreeMap::new());
}

#[test]
fn a_hinted_port_counts_only_on_a_loopback_or_unspecified_address() {
    let listening_sockets = [
        (3000, "192.0.2.7"),
        (3001, "0.0.0.0"),
        (3002, "::1"),
        (3002, "127.0.0.1"),
        (3003, "::ffff:127.0.0.1"),
        (3004, "127.0.0.1"),
    ]
    .map(|(port, address)| (port, address.parse::<IpAddr>().expect("the address reads")));

    let address_by_port = collect_hinted_addresses(
        &BTreeSet::from([3000, 3001, 3002, 3003]),
        listening_sockets.into_iter(),
    );

    let expected = [
        (3001, "0.0.0.0"),
        (3002, "127.0.0.1"),
        (3003, "::ffff:127.0.0.1"),
    ]
    .map(|(port, address)| (port, address.parse::<IpAddr>().expect("the address reads")));
    assert_eq!(address_by_port, BTreeMap::from(expected));
}
