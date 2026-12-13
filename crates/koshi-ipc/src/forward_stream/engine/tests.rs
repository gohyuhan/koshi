//! Tests for how a file service engine counts running calls when the
//! viewer opens one more call stream.

use super::*;

/// A router with `stream_count` open calls in generation 1.
fn build_router_engine_with_calls(
    stream_count: u32,
    has_answer_ended: bool,
) -> ForwardStreamEngine {
    let call_handler: CallStreamHandler = Arc::new(|_stream_socket, _stream_kind| {});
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
