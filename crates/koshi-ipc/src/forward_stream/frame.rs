//! The stream frames of a forward connection and their codec.
//!
//! A data frame payload is the kind byte, the stream id as 4 bytes
//! big-endian, then 1 to `MAX_FORWARD_DATA_BYTE_COUNT` payload bytes. A data
//! frame carries no byte offset: both sides count the same bytes.

use std::io;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::file_service::FileServiceCall;

/// The kind byte of a binary frame that holds forward stream data: 4.
/// Kind 1 is a painted update, kind 2 is an image chunk, and kind 3 is a
/// file transfer chunk.
pub const FORWARD_DATA_FRAME_KIND: u8 = 4;

/// The bytes a forward data frame holds before its data bytes: the kind
/// byte and the stream id as 4 bytes big-endian.
pub const FORWARD_DATA_FRAME_HEAD_BYTE_COUNT: usize = 5;

/// How many bytes of one stream direction one side holds beyond the peer's
/// last grant: 2 MiB. One stream moves at most this many bytes per round trip
/// of the link.
pub const STREAM_RECEIVE_WINDOW_BYTE_COUNT: u64 = 2 * 1024 * 1024;

/// The most data bytes one forward data frame carries: 64 KiB.
pub const MAX_FORWARD_DATA_BYTE_COUNT: usize = 64 * 1024;

/// How many streams one forward connection holds at once: 256.
pub const MAX_STREAM_COUNT_PER_CONNECTION: usize = 256;

/// How long a forward link may send nothing before it writes a keepalive
/// frame: 5 s.
pub const FORWARD_KEEPALIVE_INTERVAL_DURATION: Duration = Duration::from_secs(5);

/// How long a forward link may receive no frame, keepalives included, before
/// the link counts as dropped: 20 s. A link that a call waits on ends sooner,
/// as `ForwardStreamEngine::check_waiting_link` states.
pub const FORWARD_LINK_SILENCE_LIMIT_DURATION: Duration = Duration::from_secs(20);

/// One JSON control frame of a forward connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardControlFrame {
    /// Opens one stream of a forward record. Sent by the side that
    /// listens for the record and accepted the connection: the viewer
    /// opens odd identifiers, the router opens even ones. The receiving
    /// side connects the end the record holds; a record it does not hold
    /// as the connecting side is refused with
    /// [`StreamRefusal::UnknownForward`].
    OpenStream {
        /// The stream identifier the opening side chose. Never reused
        /// on one connection.
        stream_id: u32,
        /// The forward record the stream belongs to.
        forward_id: u64,
    },
    /// Opens one call stream of a file service connection. Sent by the
    /// viewer side. The receiving side hands the stream to its call
    /// handler, and sends `StreamOpened` when the handler stands.
    OpenCallStream {
        /// The stream identifier the opening side chose. Never reused
        /// on one connection.
        stream_id: u32,
        /// When the receiving side sends the bytes of the stream, beside
        /// those of the other streams.
        stream_urgency: StreamUrgency,
        /// The call the stream serves. The stream's bytes from the viewer
        /// are the range bytes of a `WriteSessionFile` call, and no bytes
        /// for every other call.
        call: FileServiceCall,
    },
    /// Makes one call stream that the viewer opened as
    /// [`StreamUrgency::Background`] a [`StreamUrgency::Foreground`] stream.
    /// A stream that already ended is left as it is. Viewer to router only.
    RaiseStreamUrgency {
        /// The call stream to raise.
        stream_id: u32,
    },
    /// Opens the watch stream of a file service connection. Sent by
    /// the viewer side. The frame is not counted toward the running
    /// calls. A second open while one stands is refused with
    /// [`StreamRefusal::WatchStreamStands`].
    OpenWatchStream {
        /// The stream identifier the opening side chose. Never reused
        /// on one connection.
        stream_id: u32,
    },
    /// The side that connects the end connected it. Sent by the side
    /// that received the open.
    StreamOpened {
        /// The stream whose end connected.
        stream_id: u32,
    },
    /// The side that connects the end could not connect it. Sent by
    /// the side that received the open.
    StreamRefused {
        /// The stream whose end did not connect.
        stream_id: u32,
        /// Why the connecting side refused the stream.
        stream_refusal: StreamRefusal,
    },
    /// The sender wrote that many bytes of the stream, in total, to its own
    /// socket. Both directions.
    GrantWindow {
        /// The stream the grant belongs to.
        stream_id: u32,
        /// How many bytes of the stream, in total, the sender wrote to its
        /// own socket.
        written_byte_count: u64,
    },
    /// The sender's socket reached end of input. The stream carries exactly
    /// `sent_byte_count` bytes in that direction. Both directions.
    EndStreamDirection {
        /// The stream that ended in the sender's direction.
        stream_id: u32,
        /// The total bytes the stream carries in the sender's direction.
        sent_byte_count: u64,
    },
    /// The sender's socket failed. Both sides close the stream's socket and
    /// forget the stream. Both directions.
    ResetStream {
        /// The stream to reset.
        stream_id: u32,
    },
    /// Ask the peer for a [`ForwardControlFrame::LinkProbeAnswer`]. The peer's
    /// link reader queues the answer ahead of every queued frame. Both
    /// directions.
    LinkProbe {
        /// The number the answer carries.
        probe_id: u64,
    },
    /// The answer to a [`ForwardControlFrame::LinkProbe`]. Both directions.
    LinkProbeAnswer {
        /// The number the probe carried.
        probe_id: u64,
    },
    /// The viewer ends the connection on purpose. The router ends every
    /// stream and forgets the resume token. Viewer to router only.
    Goodbye,
    /// Ask the router to register one forward record. Viewer to router
    /// only.
    RegisterForward {
        /// The number the answer carries.
        registration_id: u64,
        /// Which machine listens.
        direction: ForwardDirection,
        /// The listen end the record holds.
        listen_end: ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: ForwardConnectEnd,
    },
    /// The router registered the forward. Router to viewer only.
    ForwardRegistered {
        /// The number the ask carried.
        registration_id: u64,
        /// The record's id.
        forward_id: u64,
        /// The listen end with its bound port filled in.
        bound_listen_end: ForwardListenEnd,
    },
    /// The router refused the registration. Router to viewer only.
    ForwardRegisterRefused {
        /// The number the ask carried.
        registration_id: u64,
        /// Why the router refused.
        refusal: ForwardRegisterRefusal,
    },
    /// Ask the router for the forward records the caller may see.
    /// Viewer to router only.
    ListForwards {
        /// The number the answer carries.
        request_id: u64,
    },
    /// The records the caller may see. Router to viewer only.
    ForwardList {
        /// The number the ask carried.
        request_id: u64,
        /// One row per record.
        forward_rows: Vec<ForwardRecordRow>,
    },
    /// Ask the router to end one forward, or every forward the caller
    /// may end when `forward_id` is `None`. Viewer to router only.
    CloseForward {
        /// The number the answer carries.
        request_id: u64,
        /// The forward to end, or `None` for every visible forward.
        forward_id: Option<u64>,
    },
    /// The forwards that ended. Router to viewer only.
    ForwardClosed {
        /// The number the ask carried.
        request_id: u64,
        /// The ids that ended.
        closed_forward_ids: Vec<u64>,
    },
    /// One forward record ended while its carrying connection stands.
    /// Router to viewer only.
    ForwardRecordEnded {
        /// The record that ended.
        forward_id: u64,
    },
}

/// When a side sends the bytes of one call stream, beside those of the other
/// streams of its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamUrgency {
    /// Sent before the bytes of every background stream, in turn with the
    /// other foreground streams, 64 KiB at a time.
    Foreground,
    /// Sent only while no foreground stream has bytes to send, in turn with
    /// the other background streams.
    Background,
}

pub use koshi_core::forward::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRecordState,
    ForwardRegisterRefusal, PaneListeningPort,
};

/// Why the side that connects an end refused one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamRefusal {
    /// The end refused the connection.
    ConnectionRefused,
    /// The end does not exist.
    NotFound,
    /// The end refused the caller.
    PermissionDenied,
    /// The connect took too long.
    TimedOut,
    /// The host name resolved to no address.
    HostNotFound,
    /// The connecting side's operating system has no such kind of end: a
    /// named pipe on Unix, or a Unix socket on Windows.
    EndKindNotSupported,
    /// A Unix socket name list that breaks the name rule, or a pipe name
    /// that is empty or holds a backslash or a NUL character.
    InvalidEndName,
    /// The stream names a forward record the connection does not hold
    /// with this side as the connecting side.
    UnknownForward,
    /// The connection already holds
    /// [`MAX_STREAM_COUNT_PER_CONNECTION`] streams.
    StreamLimitReached,
    /// The connection already holds the running-call count of open
    /// call streams.
    TooManyRunningCalls,
    /// The connection already holds a watch stream.
    WatchStreamStands,
    /// Any other connect error.
    ConnectFailed,
}

/// Map one connect error to the refusal the connecting side answers with.
///
/// A host name that resolves to no address never reaches this function: the
/// connect helper answers that case itself. On Windows, raw error codes
/// 11001 and 11004 also read as [`StreamRefusal::HostNotFound`].
///
/// Example — a refused connection reads as [`StreamRefusal::ConnectionRefused`].
#[must_use]
pub fn classify_connect_error(connect_error: &io::Error) -> StreamRefusal {
    #[cfg(windows)]
    if matches!(connect_error.raw_os_error(), Some(11001 | 11004)) {
        return StreamRefusal::HostNotFound;
    }
    match connect_error.kind() {
        io::ErrorKind::ConnectionRefused => StreamRefusal::ConnectionRefused,
        io::ErrorKind::NotFound => StreamRefusal::NotFound,
        io::ErrorKind::PermissionDenied => StreamRefusal::PermissionDenied,
        io::ErrorKind::TimedOut => StreamRefusal::TimedOut,
        _ => StreamRefusal::ConnectFailed,
    }
}

/// Why a binary frame payload is not one forward data frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardDataFrameDecodeError {
    /// The first byte is not [`FORWARD_DATA_FRAME_KIND`].
    WrongKind {
        /// The kind byte the frame carried.
        frame_kind: u8,
    },
    /// The payload holds fewer bytes than
    /// [`FORWARD_DATA_FRAME_HEAD_BYTE_COUNT`].
    TruncatedHead,
    /// The payload holds a head and no data byte.
    EmptyPayload,
    /// The payload holds more data bytes than
    /// [`MAX_FORWARD_DATA_BYTE_COUNT`].
    PayloadTooLarge {
        /// The data byte count the frame carried.
        payload_byte_count: usize,
    },
}

/// One forward data frame, read off one binary frame payload by
/// [`decode_forward_data_frame`]. The frame keeps the payload and copies no
/// byte of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardDataFrame {
    stream_id: u32,
    frame_payload: Vec<u8>,
}

impl ForwardDataFrame {
    /// The stream the data bytes belong to.
    #[must_use]
    pub fn get_stream_id(&self) -> u32 {
        self.stream_id
    }

    /// The frame's data bytes: the payload after its
    /// [`FORWARD_DATA_FRAME_HEAD_BYTE_COUNT`] bytes of head.
    #[must_use]
    pub fn get_data_bytes(&self) -> &[u8] {
        &self.frame_payload[FORWARD_DATA_FRAME_HEAD_BYTE_COUNT..]
    }
}

/// The head of the forward data frame that carries data for `stream_id`:
/// the kind byte [`FORWARD_DATA_FRAME_KIND`] and the stream id as 4 bytes
/// big-endian. The data bytes follow the head in the same frame.
#[must_use]
pub fn build_forward_data_frame_head(stream_id: u32) -> [u8; FORWARD_DATA_FRAME_HEAD_BYTE_COUNT] {
    let mut frame_head = [0u8; FORWARD_DATA_FRAME_HEAD_BYTE_COUNT];
    frame_head[0] = FORWARD_DATA_FRAME_KIND;
    frame_head[1..5].copy_from_slice(&stream_id.to_be_bytes());
    frame_head
}

/// Read one forward data frame from its payload, whose first byte is the
/// kind byte.
///
/// # Errors
/// [`ForwardDataFrameDecodeError::WrongKind`] when the first byte is not
/// [`FORWARD_DATA_FRAME_KIND`],
/// [`ForwardDataFrameDecodeError::TruncatedHead`] when the payload holds
/// fewer than [`FORWARD_DATA_FRAME_HEAD_BYTE_COUNT`] bytes,
/// [`ForwardDataFrameDecodeError::EmptyPayload`] when the payload holds a
/// head and no data byte, and
/// [`ForwardDataFrameDecodeError::PayloadTooLarge`] when the payload holds
/// more than [`MAX_FORWARD_DATA_BYTE_COUNT`] data bytes.
///
/// Example — `[4, 0, 0, 0, 7, 104, 105]` reads as stream 7 with data bytes
/// `hi`.
pub fn decode_forward_data_frame(
    frame_payload: Vec<u8>,
) -> Result<ForwardDataFrame, ForwardDataFrameDecodeError> {
    let Some(&frame_kind) = frame_payload.first() else {
        return Err(ForwardDataFrameDecodeError::TruncatedHead);
    };
    if frame_kind != FORWARD_DATA_FRAME_KIND {
        return Err(ForwardDataFrameDecodeError::WrongKind { frame_kind });
    }
    if frame_payload.len() < FORWARD_DATA_FRAME_HEAD_BYTE_COUNT {
        return Err(ForwardDataFrameDecodeError::TruncatedHead);
    }
    let payload_byte_count = frame_payload.len() - FORWARD_DATA_FRAME_HEAD_BYTE_COUNT;
    if payload_byte_count == 0 {
        return Err(ForwardDataFrameDecodeError::EmptyPayload);
    }
    if payload_byte_count > MAX_FORWARD_DATA_BYTE_COUNT {
        return Err(ForwardDataFrameDecodeError::PayloadTooLarge { payload_byte_count });
    }
    let stream_id_bytes: [u8; 4] = frame_payload[1..5]
        .try_into()
        .expect("the head check leaves 4 stream id bytes");
    Ok(ForwardDataFrame {
        stream_id: u32::from_be_bytes(stream_id_bytes),
        frame_payload,
    })
}
