//! Tests of connecting one stream's TCP end: a silent first address
//! does not stall the connect when a later address answers.

use std::net::TcpListener;
use std::time::{Duration, Instant};

use super::*;

/// How long a silent first address may stall the connect before the
/// second address starts and wins: the attempt delay plus slack.
const STAGGER_SLACK_DURATION: Duration = Duration::from_secs(2);

#[test]
fn a_connect_end_whose_first_address_stays_silent_connects_to_the_next_one_promptly() {
    // `localhost` resolves to ::1 first on this machine class; the
    // listener below binds IPv4 only, so the IPv6 attempt has no
    // answerer while the IPv4 one succeeds. On a fast-refusing stack
    // the sequential dial also succeeds quickly, so this test pins
    // the total against the full per-address wait: a sequential dial
    // that waits the whole connect wait on the silent family takes
    // longer than this bound on stacks that refuse slowly.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listening_port = listener.local_addr().expect("the listener address").port();
    let started_at = Instant::now();
    let stream_socket = connect_forward_end(&ForwardConnectEnd::Tcp {
        host: "localhost".to_string(),
        port: listening_port,
    })
    .expect("the IPv4 address connects");
    let _ = stream_socket;
    assert!(
        started_at.elapsed() < STAGGER_SLACK_DURATION,
        "the connect took {:?}",
        started_at.elapsed()
    );
}

#[test]
fn a_connect_end_no_address_answers_is_refused_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let refused_port = listener.local_addr().expect("the free port").port();
    drop(listener);
    let connect_result = connect_forward_end(&ForwardConnectEnd::Tcp {
        host: "127.0.0.1".to_string(),
        port: refused_port,
    });
    // Windows answers a refused loopback connect after about 2.1 s, past
    // `CONNECT_WAIT_DURATION` (2 s), so the attempt ends at the deadline.
    #[cfg(windows)]
    let expected_refusal = StreamRefusal::TimedOut;
    #[cfg(not(windows))]
    let expected_refusal = StreamRefusal::ConnectionRefused;
    assert_eq!(connect_result.unwrap_err(), expected_refusal);
}
