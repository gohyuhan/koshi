//! Tests for the viewer forward client: the return dial and the close at
//! drop.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use koshi_ipc::forward_stream::{
    connect_forward_end, ForwardControlFrame, ForwardStreamEngine, ForwardStreamRole,
};
use koshi_ipc::transport::{build_frame_halves, Deadlined, FrameReader, ReceivedFrame};

/// One TCP half with deadlines, for framed link halves.
struct TcpHalf {
    stream: TcpStream,
}

impl Read for TcpHalf {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }
}

impl Write for TcpHalf {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Deadlined for TcpHalf {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        let timeout_duration = deadline.map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        let _ = self.stream.set_read_timeout(timeout_duration);
        let _ = self.stream.set_write_timeout(timeout_duration);
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        let _ = self.stream.set_read_timeout(idle_timeout);
        let _ = self.stream.set_write_timeout(idle_timeout);
    }
}

/// A connected TCP pair on the loopback interface.
fn build_tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let client_stream = TcpStream::connect(listener_address).expect("connect the pair");
    let (server_stream, _) = listener.accept().expect("accept the pair");
    (client_stream, server_stream)
}

/// Framed halves over one end of a TCP pair.
fn build_link_halves(stream: &TcpStream) -> (FrameReader, koshi_ipc::transport::FrameWriter) {
    let reader_stream = stream.try_clone().expect("clone the reader end");
    let writer_stream = stream.try_clone().expect("clone the writer end");
    build_frame_halves(
        Box::new(TcpHalf {
            stream: reader_stream,
        }),
        Box::new(TcpHalf {
            stream: writer_stream,
        }),
    )
}

/// A forward connection built by hand around `engine`, with no dial.
fn build_test_forward_connection(engine: ForwardStreamEngine) -> ForwardConnection {
    ForwardConnection {
        engine,
        expected_certificate_fingerprint: "00".repeat(32),
        forward_resume_token: Mutex::new(ConnectionToken::from_secret("resumeToken")),
        reached_address: Mutex::new("127.0.0.1:1".to_string()),
        link_generation: Mutex::new(0),
        return_lock: Mutex::new(()),
    }
}

#[test]
fn a_return_while_the_link_stands_is_refused_without_a_dial() {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_forward_end)
        .expect("the engine wake sockets create");
    let (viewer_link_stream, _peer_link_stream) = build_tcp_pair();
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link_stream);
    let claimed_link_generation = engine.claim_link_generation().expect("claim");
    assert_eq!(
        engine.attach_link(claimed_link_generation, frame_reader, frame_writer),
        Some(1)
    );
    let forward_connection = build_test_forward_connection(engine);

    let return_error = forward_connection
        .return_after_drop(
            &["127.0.0.1:1".to_string()],
            ForwardCredential::GrantSecret(ConnectionToken::from_secret("secret")),
        )
        .expect_err("the return is refused while the link stands");

    assert!(matches!(return_error, ForwardDialError::LinkNotDropped));
}

#[test]
fn closing_a_connection_sends_the_goodbye_frame() {
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_forward_end)
        .expect("the engine wake sockets create");
    let (viewer_link_stream, peer_link_stream) = build_tcp_pair();
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link_stream);
    let claimed_link_generation = engine.claim_link_generation().expect("claim");
    assert_eq!(
        engine.attach_link(claimed_link_generation, frame_reader, frame_writer),
        Some(1)
    );
    let forward_connection = build_test_forward_connection(engine.clone());
    let (mut peer_reader, _peer_writer) = build_link_halves(&peer_link_stream);

    drop(forward_connection);

    let goodbye_frame: ForwardControlFrame = match peer_reader
        .recv_message_or_binary()
        .expect("the goodbye arrives")
    {
        ReceivedFrame::Message(frame) => frame,
        ReceivedFrame::Binary(_) => panic!("the goodbye is a control frame"),
    };
    assert_eq!(goodbye_frame, ForwardControlFrame::Goodbye);
    assert!(engine.is_closed());
}

#[test]
fn a_dial_to_a_silent_listener_fails_as_a_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the listener");
    let listener_address = listener.local_addr().expect("the listener address");
    let dial_result = dial_forward_connection(
        &[listener_address.to_string()],
        &"00".repeat(32),
        ForwardCredential::GrantSecret(ConnectionToken::from_secret("secret")),
    );
    match dial_result {
        Err(ForwardDialError::Transport(_)) => {}
        Err(other_error) => panic!("want a transport error, got {other_error:?}"),
        Ok(_) => panic!("the dial succeeds against a silent listener"),
    }
}

#[test]
fn starting_a_forward_under_a_held_record_id_replaces_its_spec() {
    let holder = Arc::new(listener::ForwardConnectionHolder::new());
    let mut listeners = listener::ActiveForwardListeners::new(Arc::clone(&holder));
    let router_listen_end = ForwardListenEnd::Tcp {
        bind_address: None,
        port: 3000,
    };
    for connect_port in [4000, 5000] {
        listeners.insert_started_forward(
            &RegisteredForward {
                forward_id: 7,
                bound_listen_end: router_listen_end.clone(),
            },
            ForwardDirection::RouterListen,
            ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: connect_port,
            },
            None,
            None,
        );
    }
    assert_eq!(listeners.list_registered_forward_ids(), vec![7]);
    listeners.set_fresh_connection(Arc::new(build_test_forward_connection(
        ForwardStreamEngine::try_new(ForwardStreamRole::Viewer, connect_forward_end)
            .expect("the engine wake sockets create"),
    )));
    let unregistered_specs: Vec<(ForwardDirection, ForwardListenEnd, ForwardConnectEnd)> =
        listeners
            .list_unregistered_listeners()
            .iter()
            .map(|listener| listener.read_spec())
            .collect();
    assert_eq!(
        unregistered_specs,
        vec![(
            ForwardDirection::RouterListen,
            router_listen_end,
            ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5000,
            },
        )]
    );
}
