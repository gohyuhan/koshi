//! The stream frames of a forward connection and their codec.
//!
//! A data frame payload is the kind byte, the stream id as 4 bytes
//! big-endian, then 1 to `MAX_FORWARD_DATA_BYTE_COUNT` payload bytes. A data
//! frame carries no byte offset: both sides count the same bytes.

use std::io;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The kind byte of a binary frame that holds forward stream data: 4.
/// Kind 1 is a painted update, kind 2 is an image chunk, and kind 3 is a
/// file transfer chunk.
pub const FORWARD_DATA_FRAME_KIND: u8 = 4;

/// The bytes a forward data frame holds before its data bytes: the kind
/// byte and the stream id as 4 bytes big-endian.
pub const FORWARD_DATA_FRAME_HEAD_BYTE_COUNT: usize = 5;

/// How many bytes of one stream direction one side holds beyond the peer's
/// last grant: 256 KiB.
pub const STREAM_RECEIVE_WINDOW_BYTE_COUNT: u64 = 256 * 1024;

/// The most data bytes one forward data frame carries: 64 KiB.
pub const MAX_FORWARD_DATA_BYTE_COUNT: usize = 64 * 1024;

/// How many streams one forward connection holds at once: 256.
pub const MAX_STREAM_COUNT_PER_CONNECTION: usize = 256;

/// How long a forward link may send nothing before it writes a keepalive
/// frame: 5 s.
pub const FORWARD_KEEPALIVE_INTERVAL_DURATION: Duration = Duration::from_secs(5);

/// How long a forward link may receive no frame, keepalives included, before
/// the link counts as dropped: 20 s.
pub const FORWARD_LINK_SILENCE_LIMIT_DURATION: Duration = Duration::from_secs(20);

/// One JSON control frame of a forward connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardControlFrame {
    /// Opens one stream to the named end. Viewer to router only.
    OpenStream {
        /// The stream identifier the viewer opened. Odd, increasing, never
        /// reused on one connection.
        stream_id: u32,
        /// The end on the router's machine the stream connects to.
        connect_end: ForwardConnectEnd,
    },
    /// The router connected the stream's end. Router to viewer only.
    StreamOpened {
        /// The stream the router opened.
        stream_id: u32,
    },
    /// The router could not connect the stream's end. Router to viewer only.
    StreamRefused {
        /// The stream the router refused.
        stream_id: u32,
        /// Why the router refused the stream.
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
    /// The viewer ends the connection on purpose. The router ends every
    /// stream and forgets the resume token. Viewer to router only.
    Goodbye,
}

/// One end a stream connects to, on the router's machine. The wire names
/// the end in no machine's own form: a path is a list of names from a root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardConnectEnd {
    /// A TCP address on the router's machine: a host name or IP literal,
    /// and a port.
    Tcp {
        /// The host name or IP literal to connect to.
        host: String,
        /// The port to connect to.
        port: u16,
    },
    /// A Unix socket on the router's machine, as a list of names from the
    /// root: `/run/app.sock` is `["run", "app.sock"]`. A name is never
    /// empty, `.`, or `..`, and never holds `/` or a NUL character.
    UnixSocket {
        /// The socket path names, first name nearest the root.
        socket_path_names: Vec<String>,
    },
    /// A named pipe on the router's machine: the part after `\\.\pipe\`.
    NamedPipe {
        /// The pipe name after `\\.\pipe\`.
        pipe_name: String,
    },
}

/// Why the router refused to connect one stream's end.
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
    /// The router's operating system has no such kind of end: a named pipe
    /// on Unix, or a Unix socket on Windows.
    EndKindNotSupported,
    /// A Unix socket name list that breaks the name rule, or a pipe name
    /// that is empty or holds a backslash or a NUL character.
    InvalidEndName,
    /// Any other connect error.
    ConnectFailed,
}

/// Map one connect error to the refusal the router answers with.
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
