//! Viewer socket stream frames: the head layout, the data and end shapes, and
//! each malformed frame the decoder refuses.

use super::*;

#[test]
fn build_viewer_socket_frame_head_writes_kind_id_and_flag() {
    let data_head = build_viewer_socket_frame_head(0x0102_0304_0506_0708, false);
    assert_eq!(data_head, [3, 1, 2, 3, 4, 5, 6, 7, 8, 0]);
    let end_head = build_viewer_socket_frame_head(7, true);
    assert_eq!(end_head, [3, 0, 0, 0, 0, 0, 0, 0, 7, 1]);
}

#[test]
fn decode_viewer_socket_frame_returns_data_and_end() {
    let mut data_frame_bytes = Vec::from(build_viewer_socket_frame_head(9, false));
    data_frame_bytes.extend_from_slice(b"agent");
    assert_eq!(
        decode_viewer_socket_frame(&data_frame_bytes),
        Ok(ViewerSocketFrame::Data {
            viewer_socket_request_id: 9,
            bytes: b"agent".to_vec(),
        })
    );

    let end_frame_bytes = build_viewer_socket_frame_head(9, true);
    assert_eq!(
        decode_viewer_socket_frame(&end_frame_bytes),
        Ok(ViewerSocketFrame::End {
            viewer_socket_request_id: 9,
        })
    );
}

#[test]
fn decode_viewer_socket_frame_accepts_the_maximum_chunk() {
    let mut data_frame_bytes = Vec::from(build_viewer_socket_frame_head(1, false));
    data_frame_bytes.resize(
        VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT + MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT,
        0xab,
    );
    match decode_viewer_socket_frame(&data_frame_bytes) {
        Ok(ViewerSocketFrame::Data { bytes, .. }) => {
            assert_eq!(bytes.len(), MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT);
        }
        unexpected_result => panic!("expected maximum Data frame, got {unexpected_result:?}"),
    }
}

#[test]
fn decode_viewer_socket_frame_refuses_each_malformed_frame() {
    assert_eq!(
        decode_viewer_socket_frame(&[3, 0, 0]),
        Err(ViewerSocketFrameError::TooShort)
    );
    let mut wrong_kind = build_viewer_socket_frame_head(1, true);
    wrong_kind[0] = 2;
    assert_eq!(
        decode_viewer_socket_frame(&wrong_kind),
        Err(ViewerSocketFrameError::WrongKind)
    );
    let mut end_with_bytes = Vec::from(build_viewer_socket_frame_head(1, true));
    end_with_bytes.push(0);
    assert_eq!(
        decode_viewer_socket_frame(&end_with_bytes),
        Err(ViewerSocketFrameError::EndWithBytes)
    );
    let mut invalid_flag = build_viewer_socket_frame_head(1, false);
    invalid_flag[9] = 2;
    assert_eq!(
        decode_viewer_socket_frame(&invalid_flag),
        Err(ViewerSocketFrameError::InvalidEndFlag(2))
    );
    let mut oversized = Vec::from(build_viewer_socket_frame_head(1, false));
    oversized.resize(
        VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT + MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT + 1,
        0,
    );
    assert_eq!(
        decode_viewer_socket_frame(&oversized),
        Err(ViewerSocketFrameError::ChunkTooLarge)
    );
}
