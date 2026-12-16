//! Viewer socket controls and binary stream frames on the session transport.

use super::*;
use crate::forward_stream::{
    build_forward_data_frame_head, decode_forward_data_frame, ForwardDataFrameDecodeError,
    MAX_FORWARD_DATA_BYTE_COUNT, STREAM_RECEIVE_WINDOW_BYTE_COUNT,
};
use crate::transport::{read_message_or_binary, write_binary_frame, write_message, ReceivedFrame};
use proptest::prelude::*;
use uuid::Uuid;

#[test]
fn viewer_socket_controls_round_trip_on_the_session_transport() {
    let control_frames = [
        ViewerSocketControlFrame::OpenStream {
            stream_id: 1,
            pane_id: PaneId::from_uuid(Uuid::from_u128(17)),
            variable_name: "SSH_AUTH_SOCK".to_string(),
        },
        ViewerSocketControlFrame::StreamOpened { stream_id: 1 },
        ViewerSocketControlFrame::StreamRefused {
            stream_id: 2,
            stream_refusal: StreamRefusal::PermissionDenied,
        },
        ViewerSocketControlFrame::GrantWindow {
            stream_id: 1,
            written_byte_count: STREAM_RECEIVE_WINDOW_BYTE_COUNT,
        },
        ViewerSocketControlFrame::EndStreamDirection {
            stream_id: 1,
            sent_byte_count: 9,
        },
        ViewerSocketControlFrame::ResetStream { stream_id: 1 },
    ];
    for control_frame in control_frames {
        let mut frame_bytes = Vec::new();
        write_message(&mut frame_bytes, &control_frame).unwrap();
        assert_eq!(
            read_message_or_binary(&mut frame_bytes.as_slice(), false).unwrap(),
            ReceivedFrame::Message(control_frame)
        );
    }
}

#[test]
fn viewer_socket_controls_reject_router_operations_and_malformed_fields() {
    for malformed_control in [
        r#""Goodbye""#,
        r#"{"OpenCallStream":{"stream_id":1}}"#,
        r#"{"OpenStream":{"stream_id":1}}"#,
        r#"{"ResetStream":{"stream_id":1,"stream_id":2}}"#,
        r#"{"ResetStream":{"stream_id":1},"StreamOpened":{"stream_id":2}}"#,
        r#"{"Unknown":{}}"#,
    ] {
        serde_json::from_str::<ViewerSocketControlFrame>(malformed_control)
            .expect_err("invalid viewer socket control");
    }
}

#[test]
fn a_binary_frame_cannot_open_a_viewer_socket_even_when_its_bytes_are_json() {
    let mut frame_bytes = Vec::new();
    write_binary_frame(
        &mut frame_bytes,
        &[],
        br#"{"StreamOpened":{"stream_id":1}}"#,
    )
    .unwrap();
    let ReceivedFrame::Binary(payload) =
        read_message_or_binary::<ViewerSocketControlFrame>(&mut frame_bytes.as_slice(), false)
            .unwrap()
    else {
        panic!("expected a binary frame");
    };
    assert_eq!(
        decode_forward_data_frame(payload),
        Err(ForwardDataFrameDecodeError::WrongKind { frame_kind: b'{' })
    );
}

proptest! {
    #[test]
    fn viewer_socket_binary_frames_keep_stream_ids_and_enforce_payload_limits(
        stream_id in any::<u32>(),
        payload_byte_count in prop_oneof![Just(0usize), 1..=MAX_FORWARD_DATA_BYTE_COUNT, Just(MAX_FORWARD_DATA_BYTE_COUNT + 1)],
        payload_byte in any::<u8>(),
    ) {
        let mut frame_bytes = Vec::new();
        let socket_bytes = vec![payload_byte; payload_byte_count];
        write_binary_frame(&mut frame_bytes, &build_forward_data_frame_head(stream_id), &socket_bytes).unwrap();
        let ReceivedFrame::Binary(payload) =
            read_message_or_binary::<ViewerSocketControlFrame>(&mut frame_bytes.as_slice(), false).unwrap()
        else {
            panic!("expected a binary frame");
        };
        let decoded = decode_forward_data_frame(payload);
        if payload_byte_count == 0 {
            prop_assert_eq!(decoded, Err(ForwardDataFrameDecodeError::EmptyPayload));
        } else if payload_byte_count > MAX_FORWARD_DATA_BYTE_COUNT {
            prop_assert_eq!(decoded, Err(ForwardDataFrameDecodeError::PayloadTooLarge { payload_byte_count }));
        } else {
            let frame = decoded.unwrap();
            prop_assert_eq!(frame.get_stream_id(), stream_id);
            prop_assert_eq!(frame.get_data_bytes(), socket_bytes.as_slice());
        }
    }
}
