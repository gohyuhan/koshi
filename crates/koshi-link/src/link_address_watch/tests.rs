//! Tests for the end of a link whose address this machine does not hold.

use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};

use koshi_ipc::forward_stream::{connect_forward_end, ForwardLinkEndReason, ForwardStreamRole};
use koshi_test_support::tcp_link::build_tcp_link_halves;

use super::*;

/// A viewer engine with a live link over loopback, the generation of that
/// link, and both of its ends.
fn build_linked_engine() -> (ForwardStreamEngine, u64, TcpStream, TcpStream) {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_forward_end)
        .expect("the engine wake sockets create");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let viewer_stream = TcpStream::connect(listener_address).expect("connect the pair");
    let (peer_stream, _) = listener.accept().expect("accept the pair");
    let (frame_reader, frame_writer) = build_tcp_link_halves(&viewer_stream);
    let claimed_link_generation = engine.claim_link_generation().expect("claim");
    let link_generation = engine
        .attach_link(claimed_link_generation, frame_reader, frame_writer)
        .expect("the link attaches");
    (engine, link_generation, viewer_stream, peer_stream)
}

#[test]
fn a_link_from_an_address_this_machine_does_not_hold_drops_and_its_peer_did_nothing() {
    let (engine, link_generation, _viewer_stream, _peer_stream) = build_linked_engine();
    // TEST-NET-1 of RFC 5737, which no machine holds.
    let absent_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 40000);

    let _link_address_watch = start_link_address_watch(absent_address, &engine, link_generation);

    assert!(!engine.is_link_live());
    assert_eq!(
        engine.get_link_end_reason(),
        Some(ForwardLinkEndReason::Dropped)
    );
}

#[test]
fn a_link_from_an_address_this_machine_holds_stands() {
    let (engine, link_generation, _viewer_stream, _peer_stream) = build_linked_engine();
    let held_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000);

    let link_address_watch = start_link_address_watch(held_address, &engine, link_generation);

    assert!(link_address_watch.is_some());
    assert!(engine.is_link_live());
}

#[test]
fn a_drop_of_an_older_link_leaves_the_standing_one() {
    let (engine, link_generation, _viewer_stream, _peer_stream) = build_linked_engine();

    engine.drop_link(link_generation - 1);
    assert!(engine.is_link_live());

    engine.drop_link(link_generation);
    assert!(!engine.is_link_live());
}
