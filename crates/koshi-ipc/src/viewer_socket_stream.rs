//! Binary frames carrying one viewer socket stream over a session connection.

/// The first byte of every viewer socket stream binary frame.
pub const VIEWER_SOCKET_FRAME_KIND: u8 = 3;

/// The frame head bytes before the stream data: frame kind, request id, end flag.
pub const VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT: usize = 10;

/// The largest stream data block in one frame.
pub const MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT: usize = 64 * 1024;

/// One viewer socket stream binary frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerSocketFrame {
    /// Bytes for one stream.
    Data {
        /// The stream's request id.
        viewer_socket_request_id: u64,
        /// Bytes to write to the stream's other socket.
        bytes: Vec<u8>,
    },
    /// The stream's writing side has no more bytes.
    End {
        /// The stream's request id.
        viewer_socket_request_id: u64,
    },
}

/// Why a binary frame is not a viewer socket frame.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewerSocketFrameError {
    /// The first byte is not a viewer socket frame kind.
    #[error("the frame kind is not {VIEWER_SOCKET_FRAME_KIND}")]
    WrongKind,
    /// The frame is shorter than the head.
    #[error("the frame is shorter than its head")]
    TooShort,
    /// The data bytes are past the per-frame limit.
    #[error("the data bytes are past the per-frame limit")]
    ChunkTooLarge,
    /// The end flag is neither 0 nor 1.
    #[error("the end flag is {0}")]
    InvalidEndFlag(u8),
    /// An end frame carries bytes.
    #[error("an end frame carries bytes")]
    EndWithBytes,
}

/// Builds the frame payload: kind byte, request id (big endian), end flag.
#[must_use]
pub fn build_viewer_socket_frame_head(viewer_socket_request_id: u64, is_end: bool) -> [u8; 10] {
    let mut head = [0u8; VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT];
    head[0] = VIEWER_SOCKET_FRAME_KIND;
    head[1..9].copy_from_slice(&viewer_socket_request_id.to_be_bytes());
    head[9] = u8::from(is_end);
    head
}

/// Decodes a binary frame that starts with a viewer socket frame head.
///
/// # Errors
/// Returns [`ViewerSocketFrameError`] when the frame bytes have the wrong
/// shape.
pub fn decode_viewer_socket_frame(
    frame_bytes: &[u8],
) -> Result<ViewerSocketFrame, ViewerSocketFrameError> {
    if frame_bytes.len() < VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT {
        return Err(ViewerSocketFrameError::TooShort);
    }
    if frame_bytes[0] != VIEWER_SOCKET_FRAME_KIND {
        return Err(ViewerSocketFrameError::WrongKind);
    }
    let request_bytes: [u8; 8] = frame_bytes[1..9].try_into().expect("eight bytes");
    let viewer_socket_request_id = u64::from_be_bytes(request_bytes);
    let bytes = &frame_bytes[VIEWER_SOCKET_FRAME_HEAD_BYTE_COUNT..];
    match frame_bytes[9] {
        0 => {
            if bytes.len() > MAX_VIEWER_SOCKET_CHUNK_BYTE_COUNT {
                return Err(ViewerSocketFrameError::ChunkTooLarge);
            }
            Ok(ViewerSocketFrame::Data {
                viewer_socket_request_id,
                bytes: bytes.to_vec(),
            })
        }
        1 if bytes.is_empty() => Ok(ViewerSocketFrame::End {
            viewer_socket_request_id,
        }),
        1 => Err(ViewerSocketFrameError::EndWithBytes),
        invalid => Err(ViewerSocketFrameError::InvalidEndFlag(invalid)),
    }
}

#[cfg(test)]
mod tests;
