//! Tests for the viewer listeners of one carrying client: which listeners
//! a stop or a local close takes, and that their sockets are closed when
//! the call returns.

use std::net::SocketAddr;

use koshi_test_support::tcp_port::{bind_released_address, find_unassigned_loopback_address};

use super::*;

/// A listener set with no connection.
fn build_test_listeners() -> ActiveForwardListeners {
    ActiveForwardListeners::new(Arc::new(ForwardConnectionHolder::new()))
}

/// Listen on a loopback port no other test takes, and hold the listener as the
/// forward `forward_id`. Returns its listen end.
fn hold_viewer_forward(
    listeners: &mut ActiveForwardListeners,
    forward_id: u64,
) -> ForwardListenEnd {
    let (bound_listen_end, bound_listener) = bind_viewer_listen_end(
        ForwardDirection::ViewerListen,
        &ForwardListenEnd::Tcp {
            bind_address: None,
            port: find_unassigned_loopback_address().port(),
        },
    )
    .expect("the loopback listen end binds");
    listeners.insert_started_forward(
        &RegisteredForward {
            forward_id,
            bound_listen_end: bound_listen_end.clone(),
        },
        ForwardDirection::ViewerListen,
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
        bound_listener,
        None,
    );
    bound_listen_end
}

/// The port of a TCP listen end.
fn read_tcp_port(listen_end: &ForwardListenEnd) -> u16 {
    match listen_end {
        ForwardListenEnd::Tcp { port, .. } => *port,
        _ => panic!("a TCP listen end"),
    }
}

/// `127.0.0.1` with the port of a TCP listen end.
fn read_loopback_address(listen_end: &ForwardListenEnd) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, read_tcp_port(listen_end)))
}

#[test]
fn a_stopped_viewer_listener_frees_its_port_before_the_stop_returns() {
    let mut listeners = build_test_listeners();
    let bound_listen_end = hold_viewer_forward(&mut listeners, 7);

    assert_eq!(listeners.stop_viewer_listeners(&bound_listen_end), vec![7]);

    bind_released_address(read_loopback_address(&bound_listen_end));
    assert_eq!(
        listeners.list_viewer_listen_ends(),
        Vec::<ForwardListenEnd>::new()
    );
}

#[test]
fn a_stop_takes_only_the_listener_on_the_named_listen_end() {
    let mut listeners = build_test_listeners();
    let automatic_listen_end = hold_viewer_forward(&mut listeners, 7);
    let same_port_listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.2".to_string()),
        port: read_tcp_port(&automatic_listen_end),
    };
    listeners.insert_started_forward(
        &RegisteredForward {
            forward_id: 8,
            bound_listen_end: same_port_listen_end.clone(),
        },
        ForwardDirection::ViewerListen,
        ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5173,
        },
        None,
        None,
    );

    assert_eq!(
        listeners.list_viewer_listen_ends(),
        vec![automatic_listen_end.clone(), same_port_listen_end.clone()]
    );
    assert_eq!(
        listeners.stop_viewer_listeners(&automatic_listen_end),
        vec![7]
    );
    assert_eq!(
        listeners.list_viewer_listen_ends(),
        vec![same_port_listen_end]
    );
}

#[test]
fn a_local_close_returns_the_spec_of_each_listener_it_stopped() {
    let mut listeners = build_test_listeners();
    let bound_listen_end = hold_viewer_forward(&mut listeners, 7);

    assert_eq!(listeners.close_forward_local(8), Vec::new());
    assert_eq!(
        listeners.close_forward_local(7),
        vec![(ForwardDirection::ViewerListen, bound_listen_end.clone())]
    );
    bind_released_address(read_loopback_address(&bound_listen_end));
}

#[test]
fn closing_every_listener_frees_each_port_before_it_returns() {
    let mut listeners = build_test_listeners();
    let first_listen_end = hold_viewer_forward(&mut listeners, 7);
    let second_listen_end = hold_viewer_forward(&mut listeners, 8);

    listeners.close_all_listeners();

    for listen_end in [first_listen_end, second_listen_end] {
        bind_released_address(read_loopback_address(&listen_end));
    }
}

#[test]
fn a_held_port_counts_only_on_an_address_that_localhost_reaches() {
    for (bind_address, is_held) in [
        (None, true),
        (Some("*"), true),
        (Some("localhost"), true),
        (Some("127.0.0.1"), true),
        (Some("::1"), true),
        (Some("0.0.0.0"), true),
        (Some("::"), true),
        (Some("127.0.0.2"), false),
        (Some("192.168.1.10"), false),
        (Some("desk"), false),
    ] {
        let mut listeners = build_test_listeners();
        for (forward_id, direction, port) in [
            (7, ForwardDirection::ViewerListen, 5173),
            (8, ForwardDirection::RouterListen, 8000),
        ] {
            listeners.insert_started_forward(
                &RegisteredForward {
                    forward_id,
                    bound_listen_end: ForwardListenEnd::Tcp {
                        bind_address: bind_address.map(str::to_string),
                        port,
                    },
                },
                direction,
                ForwardConnectEnd::Tcp {
                    host: "127.0.0.1".to_string(),
                    port,
                },
                None,
                None,
            );
        }

        assert_eq!(
            listeners.find_localhost_port(5173),
            is_held.then_some(5173),
            "{bind_address:?}"
        );
        assert_eq!(
            listeners.find_localhost_port(8000),
            None,
            "{bind_address:?}"
        );
        assert_eq!(
            listeners.find_localhost_port(5174),
            None,
            "{bind_address:?}"
        );
    }
}

#[test]
fn a_localhost_route_names_the_session_port_a_localhost_port_reaches() {
    let mut listeners = ActiveForwardListeners::new(Arc::new(ForwardConnectionHolder::new()));
    for (forward_id, port, connect_host, connect_port) in [
        (1, 5174, "localhost", 5173),
        (2, 3000, "db", 5432),
        (3, 6000, "192.0.2.7", 6000),
        (4, 5173, "127.0.0.1", 8000),
    ] {
        listeners.insert_started_forward(
            &RegisteredForward {
                forward_id,
                bound_listen_end: ForwardListenEnd::Tcp {
                    bind_address: None,
                    port,
                },
            },
            ForwardDirection::ViewerListen,
            ForwardConnectEnd::Tcp {
                host: connect_host.to_string(),
                port: connect_port,
            },
            None,
            None,
        );
    }

    assert_eq!(
        listeners.list_localhost_routes(),
        vec![(5174, 5173), (6000, 6000), (5173, 8000)]
    );
    assert_eq!(listeners.find_localhost_port(5173), Some(5174));
    assert_eq!(listeners.find_localhost_port(8000), Some(5173));
    assert_eq!(listeners.find_localhost_port(5432), None);
    assert_eq!(listeners.find_localhost_port(3000), Some(3000));
}
