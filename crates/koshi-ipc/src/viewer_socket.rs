//! A viewer socket carries bytes between a pane program and the receiving terminal's socket.
//! [`FrameReader::recv_message_or_binary`](crate::transport::FrameReader::recv_message_or_binary)
//! reads JSON controls as [`ViewerSocketControlFrame`](crate::viewer_socket::ViewerSocketControlFrame).
//! Binary frames use
//! [`build_forward_data_frame_head`](crate::forward_stream::build_forward_data_frame_head)
//! and [`decode_forward_data_frame`](crate::forward_stream::decode_forward_data_frame).
//! Each direction uses the [forward stream window](crate::forward_stream::STREAM_RECEIVE_WINDOW_BYTE_COUNT).

use koshi_core::ids::PaneId;
use serde::{Deserialize, Serialize};

use crate::forward_stream::StreamRefusal;

/// One control frame of a viewer-socket connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewerSocketControlFrame {
    /// Open one socket stream for `pane_id`'s variable.
    OpenStream {
        /// The stream identifier the opening side chose.
        stream_id: u32,
        /// The pane whose socket is routed to the viewer.
        pane_id: PaneId,
        /// The environment variable naming the socket.
        variable_name: String,
    },
    /// Accept the stream and connect the terminal's socket.
    StreamOpened {
        /// The accepted stream.
        stream_id: u32,
    },
    /// Refuse the stream.
    StreamRefused {
        /// The refused stream.
        stream_id: u32,
        /// Why it was refused.
        stream_refusal: StreamRefusal,
    },
    /// The sender wrote that many stream bytes in total.
    GrantWindow {
        /// The stream the grant belongs to.
        stream_id: u32,
        /// Total bytes written by the sender.
        written_byte_count: u64,
    },
    /// Half-close one stream direction.
    EndStreamDirection {
        /// The stream that ended in the sender's direction.
        stream_id: u32,
        /// Total bytes the sender wrote in its direction.
        sent_byte_count: u64,
    },
    /// Reset one stream.
    ResetStream {
        /// The stream to reset.
        stream_id: u32,
    },
}

#[cfg(test)]
mod tests;
