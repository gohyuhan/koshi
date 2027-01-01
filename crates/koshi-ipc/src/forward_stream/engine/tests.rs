//! Tests for how a file service engine counts running calls when the
//! viewer opens one more call stream, refuses a call stream its handler does
//! not take, and copies queued bytes. Also which call stream sends next by
//! its urgency, and how a raise changes that urgency.

use super::*;

/// A router with `stream_count` open calls in generation 1.
fn build_router_engine_with_calls(
    stream_count: u32,
    has_answer_ended: bool,
) -> ForwardStreamEngine {
    let call_handler: CallStreamHandler = Arc::new(|_stream_socket, _stream_kind| true);
    let router_engine =
        ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Router, Some(call_handler))
            .expect("the router engine is created");
    let mut table = lock_stream_table(&router_engine.shared_table);
    table.link_state = LinkState::Live(1);
    for stream_index in 0..stream_count {
        let stream_id = stream_index * 2 + 1;
        let mut stream = StreamEntry::new(stream_id, StreamOpenState::Open);
        stream.outgoing.has_seen_end_of_input = has_answer_ended;
        table.stream_by_id.insert(stream_id, stream);
        table.highest_viewer_open_stream_id = stream_id;
    }
    drop(table);
    router_engine
}

/// The `StreamRefused` frames queued for `stream_id`.
fn list_refusals_of(engine: &ForwardStreamEngine, stream_id: u32) -> Vec<StreamRefusal> {
    lock_stream_table(&engine.shared_table)
        .pending_control_frames
        .iter()
        .filter_map(|control_frame| match control_frame {
            ForwardControlFrame::StreamRefused {
                stream_id: refused_stream_id,
                stream_refusal,
            } if *refused_stream_id == stream_id => Some(*stream_refusal),
            _ => None,
        })
        .collect()
}

#[test]
fn a_call_stream_whose_answer_ended_leaves_its_running_call_place() {
    let router_engine =
        build_router_engine_with_calls(crate::file_service::MAX_RUNNING_CALL_COUNT, true);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::OpenCallStream {
                stream_id: 33,
                stream_urgency: StreamUrgency::Foreground,
                call: FileServiceCall::ListRoots,
            },
        ),
        ControlApplyOutcome::Applied
    ));
    assert_eq!(list_refusals_of(&router_engine, 33), Vec::new());
    assert!(lock_stream_table(&router_engine.shared_table)
        .stream_by_id
        .contains_key(&33));
    router_engine.close_all();
}

#[test]
fn answered_calls_awaiting_the_peer_still_count_toward_the_stream_limit() {
    let router_engine = build_router_engine_with_calls(256, true);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::OpenCallStream {
                stream_id: 513,
                stream_urgency: StreamUrgency::Foreground,
                call: FileServiceCall::ListRoots,
            },
        ),
        ControlApplyOutcome::Applied
    ));
    assert_eq!(
        list_refusals_of(&router_engine, 513),
        vec![StreamRefusal::StreamLimitReached]
    );
    assert_eq!(
        lock_stream_table(&router_engine.shared_table)
            .stream_by_id
            .keys()
            .next_back(),
        Some(&511)
    );
    router_engine.close_all();
}

#[test]
fn a_call_stream_still_answering_holds_its_running_call_place() {
    let router_engine =
        build_router_engine_with_calls(crate::file_service::MAX_RUNNING_CALL_COUNT, false);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::OpenCallStream {
                stream_id: 33,
                stream_urgency: StreamUrgency::Foreground,
                call: FileServiceCall::ListRoots,
            },
        ),
        ControlApplyOutcome::Applied
    ));
    assert_eq!(
        list_refusals_of(&router_engine, 33),
        vec![StreamRefusal::TooManyRunningCalls]
    );
    assert!(!lock_stream_table(&router_engine.shared_table)
        .stream_by_id
        .contains_key(&33));
    router_engine.close_all();
}

#[test]
fn a_call_stream_its_handler_refuses_is_refused_and_never_opened() {
    let (handler_call_sender, handler_call_receiver) = std::sync::mpsc::channel();
    let handler_call_sender = std::sync::Mutex::new(handler_call_sender);
    let call_handler: CallStreamHandler = Arc::new(move |_stream_socket, stream_kind| {
        let _ = handler_call_sender
            .lock()
            .expect("the handler sender lock")
            .send(stream_kind);
        false
    });
    let router_engine =
        ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Router, Some(call_handler))
            .expect("the router engine is created");
    lock_stream_table(&router_engine.shared_table).link_state = LinkState::Live(1);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::OpenCallStream {
                stream_id: 1,
                stream_urgency: StreamUrgency::Foreground,
                call: FileServiceCall::ReadAttributes {
                    path_names: vec!["notes.txt".to_string()],
                },
            },
        ),
        ControlApplyOutcome::Applied
    ));
    assert_eq!(
        handler_call_receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the connect worker calls the handler"),
        FileServiceStreamKind::Call {
            call: FileServiceCall::ReadAttributes {
                path_names: vec!["notes.txt".to_string()],
            },
        }
    );
    let refusal_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while list_refusals_of(&router_engine, 1).is_empty()
        && std::time::Instant::now() < refusal_deadline
    {
        std::thread::yield_now();
    }
    assert_eq!(
        list_refusals_of(&router_engine, 1),
        vec![StreamRefusal::ConnectFailed]
    );
    let opened_frame_count = lock_stream_table(&router_engine.shared_table)
        .pending_control_frames
        .iter()
        .filter(|control_frame| {
            matches!(
                control_frame,
                ForwardControlFrame::StreamOpened { stream_id: 1 }
            )
        })
        .count();
    assert_eq!(opened_frame_count, 0);
    router_engine.close_all();
}

#[test]
fn a_byte_range_is_copied_from_both_halves_of_a_wrapped_queue() {
    let mut queued_bytes: VecDeque<u8> = VecDeque::with_capacity(8);
    queued_bytes.extend(b"xxxxxabc");
    queued_bytes.drain(..5);
    queued_bytes.extend(b"def");
    let (front_bytes, back_bytes) = queued_bytes.as_slices();
    assert_eq!((front_bytes, back_bytes), (&b"abc"[..], &b"def"[..]));
    for (byte_range, copied_bytes) in [
        (0..6, &b"abcdef"[..]),
        (1..4, b"bcd"),
        (0..3, b"abc"),
        (3..6, b"def"),
        (4..5, b"e"),
        (6..6, b""),
    ] {
        assert_eq!(copy_byte_range(&queued_bytes, byte_range), copied_bytes);
    }
}

/// A router in generation 1 with the open call streams 1 and 3, each with 4
/// bytes to send: stream 1 at `stream_urgencies[0]`, stream 3 at
/// `stream_urgencies[1]`.
fn build_router_engine_with_sendable_calls(
    stream_urgencies: [StreamUrgency; 2],
) -> ForwardStreamEngine {
    let router_engine = build_router_engine_with_calls(0, false);
    let mut table = lock_stream_table(&router_engine.shared_table);
    for (stream_id, stream_urgency) in [1, 3].into_iter().zip(stream_urgencies) {
        let mut stream = StreamEntry::new(stream_id, StreamOpenState::Open);
        stream.stream_urgency = stream_urgency;
        stream.outgoing.kept_bytes.extend(b"abcd");
        stream.outgoing.read_byte_count = 4;
        table.stream_by_id.insert(stream_id, stream);
        table.highest_viewer_open_stream_id = stream_id;
    }
    drop(table);
    router_engine
}

/// The stream of the data chunk the link writer sends next, or `None`.
fn find_next_data_stream_id(engine: &ForwardStreamEngine) -> Option<u32> {
    match take_next_data_chunk_locked(&mut lock_stream_table(&engine.shared_table)) {
        Some(LinkWriterStep::Data { stream_id, .. }) => Some(stream_id),
        _ => None,
    }
}

/// Mark every byte of `stream_id` as sent.
fn mark_stream_sent(engine: &ForwardStreamEngine, stream_id: u32) {
    let mut table = lock_stream_table(&engine.shared_table);
    let stream = table
        .stream_by_id
        .get_mut(&stream_id)
        .expect("the stream stands");
    stream.outgoing.sent_byte_count = stream.outgoing.read_byte_count;
}

#[test]
fn a_background_call_stream_sends_only_while_no_foreground_stream_has_bytes() {
    let router_engine = build_router_engine_with_sendable_calls([
        StreamUrgency::Background,
        StreamUrgency::Foreground,
    ]);
    assert_eq!(find_next_data_stream_id(&router_engine), Some(3));
    mark_stream_sent(&router_engine, 3);
    assert_eq!(find_next_data_stream_id(&router_engine), Some(1));
    mark_stream_sent(&router_engine, 1);
    assert_eq!(find_next_data_stream_id(&router_engine), None);
    router_engine.close_all();
}

#[test]
fn streams_of_one_urgency_send_in_turn() {
    for stream_urgency in [StreamUrgency::Foreground, StreamUrgency::Background] {
        let router_engine = build_router_engine_with_sendable_calls([stream_urgency; 2]);
        assert_eq!(find_next_data_stream_id(&router_engine), Some(1));
        lock_stream_table(&router_engine.shared_table).last_data_stream_id = 1;
        assert_eq!(find_next_data_stream_id(&router_engine), Some(3));
        lock_stream_table(&router_engine.shared_table).last_data_stream_id = 3;
        assert_eq!(find_next_data_stream_id(&router_engine), Some(1));
        router_engine.close_all();
    }
}

#[test]
fn a_call_stream_opened_as_background_is_background_on_the_router() {
    let router_engine = build_router_engine_with_calls(0, false);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::OpenCallStream {
                stream_id: 1,
                stream_urgency: StreamUrgency::Background,
                call: FileServiceCall::ListRoots,
            },
        ),
        ControlApplyOutcome::Applied
    ));
    assert_eq!(
        lock_stream_table(&router_engine.shared_table).stream_by_id[&1].stream_urgency,
        StreamUrgency::Background
    );
    router_engine.close_all();
}

#[test]
fn a_raise_makes_a_background_call_stream_foreground_on_the_router() {
    let router_engine = build_router_engine_with_sendable_calls([
        StreamUrgency::Background,
        StreamUrgency::Background,
    ]);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::RaiseStreamUrgency { stream_id: 3 },
        ),
        ControlApplyOutcome::Applied
    ));
    let table = lock_stream_table(&router_engine.shared_table);
    assert_eq!(
        [1, 3].map(|stream_id| table.stream_by_id[&stream_id].stream_urgency),
        [StreamUrgency::Background, StreamUrgency::Foreground]
    );
    drop(table);
    assert_eq!(find_next_data_stream_id(&router_engine), Some(3));
    router_engine.close_all();
}

#[test]
fn a_raise_of_a_stream_that_ended_changes_nothing() {
    let router_engine = build_router_engine_with_sendable_calls([
        StreamUrgency::Background,
        StreamUrgency::Background,
    ]);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::RaiseStreamUrgency { stream_id: 5 },
        ),
        ControlApplyOutcome::Applied
    ));
    let table = lock_stream_table(&router_engine.shared_table);
    assert_eq!(
        [1, 3].map(|stream_id| table.stream_by_id[&stream_id].stream_urgency),
        [StreamUrgency::Background; 2]
    );
    drop(table);
    router_engine.close_all();
}

#[test]
fn a_raise_that_a_viewer_gets_or_that_names_a_router_stream_breaks_the_protocol() {
    let router_engine = build_router_engine_with_calls(0, false);
    assert!(matches!(
        apply_control_frame(
            &router_engine.shared_table,
            1,
            ForwardControlFrame::RaiseStreamUrgency { stream_id: 2 },
        ),
        ControlApplyOutcome::ProtocolViolation
    ));
    router_engine.close_all();
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    lock_stream_table(&viewer_engine.shared_table).link_state = LinkState::Live(1);
    assert!(matches!(
        apply_control_frame(
            &viewer_engine.shared_table,
            1,
            ForwardControlFrame::RaiseStreamUrgency { stream_id: 2 },
        ),
        ControlApplyOutcome::ProtocolViolation
    ));
    viewer_engine.close_all();
}

#[test]
fn a_viewer_raises_a_background_call_stream_once_and_no_other_stream() {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    {
        let mut table = lock_stream_table(&viewer_engine.shared_table);
        table.link_state = LinkState::Live(1);
        for (stream_id, stream_urgency) in [
            (1, StreamUrgency::Background),
            (3, StreamUrgency::Foreground),
        ] {
            let mut stream = StreamEntry::new(stream_id, StreamOpenState::Open);
            stream.stream_urgency = stream_urgency;
            table.stream_by_id.insert(stream_id, stream);
        }
    }
    for stream_id in [1, 1, 3, 5] {
        viewer_engine.raise_stream_urgency(stream_id);
    }
    let table = lock_stream_table(&viewer_engine.shared_table);
    assert_eq!(
        table
            .pending_control_frames
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        [ForwardControlFrame::RaiseStreamUrgency { stream_id: 1 }]
    );
    assert_eq!(
        table.stream_by_id[&1].stream_urgency,
        StreamUrgency::Foreground
    );
    drop(table);
    viewer_engine.close_all();
}

/// A viewer engine whose link stands in generation 1 with no link writer, and
/// one call stream that it opened for `call`: the engine, the stream id, the
/// call's delivery, and the call's client end.
fn open_call_stream_with_no_link_writer(
    call: FileServiceCall,
) -> (ForwardStreamEngine, u32, CallDelivery, std::net::TcpStream) {
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    lock_stream_table(&viewer_engine.shared_table).link_state = LinkState::Live(1);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the listener binds");
    let client_end =
        std::net::TcpStream::connect(listener.local_addr().expect("the address reads"))
            .expect("the client end connects");
    let (engine_end, _) = listener.accept().expect("the engine end accepts");
    let split_socket =
        split_stream_socket(StreamSocket::from_tcp_stream(engine_end)).expect("the socket splits");
    let (stream_id, call_delivery) = viewer_engine
        .open_call_stream(split_socket, StreamUrgency::Foreground, call)
        .expect("the call stream opens");
    (viewer_engine, stream_id, call_delivery, client_end)
}

#[test]
fn a_call_open_frame_that_never_left_settles_unsent_and_leaves_the_queue() {
    let call = FileServiceCall::ReadAttributes {
        path_names: vec!["notes.txt".to_string()],
    };
    let (viewer_engine, stream_id, call_delivery, _client_end) =
        open_call_stream_with_no_link_writer(call.clone());
    assert_eq!(call_delivery.get_state(), CallDeliveryState::Unsent);
    assert_eq!(
        lock_stream_table(&viewer_engine.shared_table)
            .pending_control_frames
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec![ForwardControlFrame::OpenCallStream {
            stream_id,
            stream_urgency: StreamUrgency::Foreground,
            call,
        }]
    );

    let delivery_state = viewer_engine.settle_unanswered_call_stream(stream_id, &call_delivery);

    assert_eq!(delivery_state, CallDeliveryState::Unsent);
    let table = lock_stream_table(&viewer_engine.shared_table);
    assert_eq!(
        table
            .pending_control_frames
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        Vec::new()
    );
    assert_eq!(
        table.stream_by_id.keys().copied().collect::<Vec<u32>>(),
        Vec::<u32>::new()
    );
    drop(table);
    viewer_engine.close_all();
}

#[test]
fn a_call_stream_the_peer_refuses_settles_refused_with_that_refusal() {
    let (viewer_engine, stream_id, call_delivery, _client_end) =
        open_call_stream_with_no_link_writer(FileServiceCall::ListRoots);

    assert!(matches!(
        apply_control_frame(
            &viewer_engine.shared_table,
            1,
            ForwardControlFrame::StreamRefused {
                stream_id,
                stream_refusal: StreamRefusal::TooManyRunningCalls,
            },
        ),
        ControlApplyOutcome::Applied
    ));

    assert_eq!(
        call_delivery.get_state(),
        CallDeliveryState::Refused(StreamRefusal::TooManyRunningCalls)
    );
    assert_eq!(
        viewer_engine.settle_unanswered_call_stream(stream_id, &call_delivery),
        CallDeliveryState::Refused(StreamRefusal::TooManyRunningCalls)
    );
    viewer_engine.close_all();
}

/// A link writer half whose first write reports on `write_start`, waits
/// until `write_release` gets a value, then takes every byte. Every later
/// write takes every byte at once.
struct HeldLinkWriter {
    write_start: std::sync::mpsc::Sender<()>,
    write_release: std::sync::mpsc::Receiver<()>,
    is_released: bool,
}

impl Write for HeldLinkWriter {
    fn write(&mut self, written_bytes: &[u8]) -> io::Result<usize> {
        if !self.is_released {
            let _ = self.write_start.send(());
            let _ = self.write_release.recv();
            self.is_released = true;
        }
        Ok(written_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl crate::transport::Deadlined for HeldLinkWriter {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

/// A link reader half that reads the end of the stream at once.
struct EndedLinkReader;

impl Read for EndedLinkReader {
    fn read(&mut self, _read_buffer: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
}

impl crate::transport::Deadlined for EndedLinkReader {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

#[test]
fn a_call_open_frame_whose_link_write_fails_settles_unsent() {
    let (viewer_engine, stream_id, call_delivery, _client_end) =
        open_call_stream_with_no_link_writer(FileServiceCall::ListRoots);
    lock_stream_table(&viewer_engine.shared_table).link_generation = 1;
    let (link_end, _peer_end) = crate::forward_stream::tests::build_tcp_pair();
    link_end
        .shutdown(std::net::Shutdown::Write)
        .expect("the link end stops writing");
    let (_frame_reader, frame_writer) = crate::forward_stream::tests::build_link_halves(&link_end);

    run_link_writer(Arc::clone(&viewer_engine.shared_table), 1, frame_writer);

    assert_eq!(call_delivery.get_state(), CallDeliveryState::Unsent);
    assert_eq!(
        viewer_engine.settle_unanswered_call_stream(stream_id, &call_delivery),
        CallDeliveryState::Unsent
    );
    assert!(lock_stream_table(&viewer_engine.shared_table).is_closed);
}

#[test]
fn a_settle_during_the_open_frame_write_waits_for_that_write_to_finish() {
    let (viewer_engine, stream_id, call_delivery, _client_end) =
        open_call_stream_with_no_link_writer(FileServiceCall::ListRoots);
    lock_stream_table(&viewer_engine.shared_table).link_generation = 1;
    let (write_start_sender, write_start_receiver) = std::sync::mpsc::channel();
    let (write_release_sender, write_release_receiver) = std::sync::mpsc::channel();
    let (_, frame_writer) = crate::transport::build_frame_halves(
        Box::new(EndedLinkReader),
        Box::new(HeldLinkWriter {
            write_start: write_start_sender,
            write_release: write_release_receiver,
            is_released: false,
        }),
    );
    let writer_shared_table = Arc::clone(&viewer_engine.shared_table);
    let writer_thread =
        std::thread::spawn(move || run_link_writer(writer_shared_table, 1, frame_writer));
    write_start_receiver
        .recv()
        .expect("the open frame write starts");
    let settle_engine = viewer_engine.clone();
    let settle_call_delivery = call_delivery.clone();
    let settle_thread = std::thread::spawn(move || {
        settle_engine.settle_unanswered_call_stream(stream_id, &settle_call_delivery)
    });
    std::thread::sleep(Duration::from_millis(100));

    assert!(!settle_thread.is_finished());
    assert_eq!(call_delivery.get_state(), CallDeliveryState::Unsent);
    write_release_sender
        .send(())
        .expect("the open frame write is released");
    assert_eq!(
        settle_thread.join().expect("the settle returns"),
        CallDeliveryState::Sent
    );
    viewer_engine.close_all();
    writer_thread.join().expect("the link writer ends");
}
