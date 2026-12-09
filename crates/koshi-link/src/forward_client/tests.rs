//! Tests for the viewer forward client: stream places, the identifier
//! allocator, and the close handshake.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;
use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardControlFrame, ForwardStreamEngine, ForwardStreamRole, StreamSocket,
    MAX_STREAM_COUNT_PER_CONNECTION,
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
    build_test_forward_connection_with_allocator(
        engine,
        Arc::new(Mutex::new(StreamIdAllocator::new())),
    )
}

fn build_test_forward_connection_with_allocator(
    engine: ForwardStreamEngine,
    stream_id_allocator: Arc<Mutex<StreamIdAllocator>>,
) -> ForwardConnection {
    ForwardConnection {
        engine,
        server_address: "127.0.0.1:1".to_string(),
        expected_certificate_fingerprint: "00".repeat(32),
        stream_id_allocator,
        forward_resume_token: Mutex::new(ConnectionToken::from_secret("resumeToken")),
        link_generation: Mutex::new(0),
    }
}

#[test]
fn the_allocator_hands_out_odd_identifiers_and_stops_at_the_top() {
    let mut stream_id_allocator = StreamIdAllocator {
        next_stream_id: u64::from(u32::MAX),
    };
    assert_eq!(stream_id_allocator.allocate(), Some(u32::MAX));
    assert_eq!(stream_id_allocator.allocate(), None);
}

#[test]
fn reserving_past_the_cap_blocks_until_a_place_is_dropped() {
    let forward_connection =
        build_test_forward_connection(ForwardStreamEngine::new(ForwardStreamRole::Viewer, None));
    let mut stream_places = Vec::new();
    for _place_index in 0..MAX_STREAM_COUNT_PER_CONNECTION {
        stream_places.push(forward_connection.reserve_stream_place());
    }
    assert_eq!(stream_places.len(), MAX_STREAM_COUNT_PER_CONNECTION);
    assert_eq!(stream_places[0].get_stream_id(), 1);
    assert_eq!(
        stream_places[MAX_STREAM_COUNT_PER_CONNECTION - 1].get_stream_id(),
        (MAX_STREAM_COUNT_PER_CONNECTION * 2 - 1) as u32
    );

    let (place_sender, place_receiver) = mpsc::channel();
    let reserving_connection = build_test_forward_connection_with_allocator(
        forward_connection.engine.clone(),
        Arc::clone(&forward_connection.stream_id_allocator),
    );
    std::thread::spawn(move || {
        let _ = place_sender.send(reserving_connection.reserve_stream_place().get_stream_id());
    });
    assert!(
        place_receiver
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "the 257th place waits"
    );

    drop(stream_places.remove(0));
    let freed_stream_id = place_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the freed place admits a reservation");
    assert_eq!(
        freed_stream_id,
        (MAX_STREAM_COUNT_PER_CONNECTION * 2 + 1) as u32
    );
    drop(stream_places);
}

#[test]
fn a_place_reserved_against_a_closed_connection_opens_nothing() {
    let forward_connection =
        build_test_forward_connection(ForwardStreamEngine::new(ForwardStreamRole::Viewer, None));
    forward_connection.engine.close_all();
    let stream_place = forward_connection.reserve_stream_place();
    assert_eq!(stream_place.get_stream_id(), 0);
    let (socket, _peer_socket) = build_tcp_pair();
    assert_eq!(
        forward_connection.open_stream(
            stream_place,
            ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5173,
            },
            StreamSocket::from_tcp_stream(socket),
        ),
        Err(OpenStreamError::Closed)
    );
}

#[test]
fn a_return_while_the_link_stands_is_refused_without_a_dial() {
    let engine = ForwardStreamEngine::new(ForwardStreamRole::Viewer, None);
    let (viewer_link_stream, _peer_link_stream) = build_tcp_pair();
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link_stream);
    assert_eq!(engine.attach_link(frame_reader, frame_writer), Some(1));
    let forward_connection = build_test_forward_connection(engine);

    let return_error = forward_connection
        .return_after_drop(ForwardCredential::GrantSecret(
            ConnectionToken::from_secret("secret"),
        ))
        .expect_err("the return is refused while the link stands");

    assert!(matches!(return_error, ForwardDialError::LinkNotDropped));
}

#[test]
fn closing_a_connection_sends_the_goodbye_frame() {
    let engine = ForwardStreamEngine::new(ForwardStreamRole::Viewer, None);
    let (viewer_link_stream, peer_link_stream) = build_tcp_pair();
    let (frame_reader, frame_writer) = build_link_halves(&viewer_link_stream);
    assert_eq!(engine.attach_link(frame_reader, frame_writer), Some(1));
    let forward_connection = build_test_forward_connection(engine.clone());
    let (mut peer_reader, _peer_writer) = build_link_halves(&peer_link_stream);

    forward_connection.close();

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
        &listener_address.to_string(),
        &"00".repeat(32),
        ForwardCredential::GrantSecret(ConnectionToken::from_secret("secret")),
    );
    match dial_result {
        Err(ForwardDialError::Transport(_)) => {}
        Err(other_error) => panic!("want a transport error, got {other_error:?}"),
        Ok(_) => panic!("the dial succeeds against a silent listener"),
    }
}
