//! Tests for the viewer listeners of one carrying client: which listeners
//! a stop or a local close takes, and that their sockets are closed when
//! the call returns.

use super::*;

/// A listener set with no connection.
fn build_test_listeners() -> ActiveForwardListeners {
    ActiveForwardListeners::new(Arc::new(ForwardConnectionHolder::new()))
}

/// Bind `listen_end` on this machine and hold it as the forward
/// `forward_id`. Returns the listen end with its bound port filled in.
fn hold_viewer_forward(
    listeners: &mut ActiveForwardListeners,
    forward_id: u64,
    listen_end: &ForwardListenEnd,
) -> ForwardListenEnd {
    let (bound_listen_end, bound_listener) =
        bind_viewer_listen_end(ForwardDirection::ViewerListen, listen_end)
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

#[test]
fn a_stopped_viewer_listener_frees_its_port_before_the_stop_returns() {
    let mut listeners = build_test_listeners();
    let bound_listen_end = hold_viewer_forward(
        &mut listeners,
        7,
        &ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        },
    );

    assert_eq!(listeners.stop_viewer_listeners(&bound_listen_end), vec![7]);

    let rebound_listener =
        std::net::TcpListener::bind(("127.0.0.1", read_tcp_port(&bound_listen_end)));
    assert_eq!(
        rebound_listener
            .map(|_| ())
            .map_err(|bind_error| bind_error.kind()),
        Ok(())
    );
    assert_eq!(
        listeners.list_viewer_listen_ends(),
        Vec::<ForwardListenEnd>::new()
    );
}

#[test]
fn a_stop_takes_only_the_listener_on_the_named_listen_end() {
    let mut listeners = build_test_listeners();
    let automatic_listen_end = hold_viewer_forward(
        &mut listeners,
        7,
        &ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        },
    );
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
    let bound_listen_end = hold_viewer_forward(
        &mut listeners,
        7,
        &ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        },
    );

    assert_eq!(listeners.close_forward_local(8), Vec::new());
    assert_eq!(
        listeners.close_forward_local(7),
        vec![(ForwardDirection::ViewerListen, bound_listen_end.clone())]
    );
    let rebound_listener =
        std::net::TcpListener::bind(("127.0.0.1", read_tcp_port(&bound_listen_end)));
    assert_eq!(
        rebound_listener
            .map(|_| ())
            .map_err(|bind_error| bind_error.kind()),
        Ok(())
    );
}

#[test]
fn closing_every_listener_frees_each_port_before_it_returns() {
    let mut listeners = build_test_listeners();
    let first_listen_end = hold_viewer_forward(
        &mut listeners,
        7,
        &ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        },
    );
    let second_listen_end = hold_viewer_forward(
        &mut listeners,
        8,
        &ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        },
    );

    listeners.close_all_listeners();

    for listen_end in [first_listen_end, second_listen_end] {
        let rebound_listener =
            std::net::TcpListener::bind(("127.0.0.1", read_tcp_port(&listen_end)));
        assert_eq!(
            rebound_listener
                .map(|_| ())
                .map_err(|bind_error| bind_error.kind()),
            Ok(())
        );
    }
}
