//! Tests for how a file service engine counts running calls when the
//! viewer opens one more call stream, refuses a call stream its handler does
//! not take, and copies queued bytes.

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
            ForwardControlFrame::OpenCallStream { stream_id: 33 },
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
            ForwardControlFrame::OpenCallStream { stream_id: 513 },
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
            ForwardControlFrame::OpenCallStream { stream_id: 33 },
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
            ForwardControlFrame::OpenCallStream { stream_id: 1 },
        ),
        ControlApplyOutcome::Applied
    ));
    assert_eq!(
        handler_call_receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the connect worker calls the handler"),
        FileServiceStreamKind::Call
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
