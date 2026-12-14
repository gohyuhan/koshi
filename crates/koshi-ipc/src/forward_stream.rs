//! The stream frames of a forward connection, and the shape of one stream.
//!
//! A forward connection opens with `ForwardHello` and answers with
//! `ForwardAdmitted` (see `crate::remote_wire`). From that answer on, the
//! connection carries only the frames of this module, over the framed
//! transport: JSON control frames (`ForwardControlFrame`) and binary data
//! frames. A data frame payload is the kind byte
//! `FORWARD_DATA_FRAME_KIND`, the stream id as 4 bytes big-endian, then 1
//! to `MAX_FORWARD_DATA_BYTE_COUNT` payload bytes. A data frame carries no
//! byte offset: both sides count the same bytes. An empty binary frame is
//! the transport keepalive frame.
//!
//! Each direction of a stream holds at most
//! `STREAM_RECEIVE_WINDOW_BYTE_COUNT` bytes that the peer has not granted
//! back. The sender keeps every byte it read from its socket until the
//! peer's written count covers it, through a `GrantWindow` frame or the
//! resume counts. After a dropped link, it sends again from the peer's
//! received count. A stream open the peer has not answered stays across a
//! dropped link: the return opens it, waits on, or sends the open again.

pub mod connect;
pub mod engine;
pub mod frame;
pub mod stream_socket;

pub use connect::connect_forward_end;
pub use engine::{
    split_stream_socket, CallStreamHandler, CarriedForwardConnection, CarriedForwardStream,
    CarriedHeldForward, CarriedStreamOpenState, ConnectStreamEndFunction,
    ExportCarriedConnectionError, ForwardControlAnswer, ForwardControlAskRequest,
    ForwardLinkEndReason, ForwardStreamEngine, ForwardStreamRole, ImportedCarriedConnection,
    PrepareResumeError, SplitStreamSocket, StreamOpenRefusal, StreamService,
};
pub use frame::{
    build_forward_data_frame_head, classify_connect_error, decode_forward_data_frame,
    ForwardConnectEnd, ForwardControlFrame, ForwardDataFrame, ForwardDataFrameDecodeError,
    ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRecordState,
    ForwardRegisterRefusal, PaneListeningPort, StreamRefusal, FORWARD_DATA_FRAME_HEAD_BYTE_COUNT,
    FORWARD_DATA_FRAME_KIND, FORWARD_KEEPALIVE_INTERVAL_DURATION,
    FORWARD_LINK_SILENCE_LIMIT_DURATION, MAX_FORWARD_DATA_BYTE_COUNT,
    MAX_STREAM_COUNT_PER_CONNECTION, STREAM_RECEIVE_WINDOW_BYTE_COUNT,
};
pub use stream_socket::{
    carried_socket_from_stream_socket, close_carried_socket, CarriedSocket, StreamHalvesCloser,
    StreamSocket,
};
#[cfg(unix)]
pub use stream_socket::{set_descriptor_close_on_exec, CarriedSocketKind};

#[cfg(test)]
use engine::lock_stream_table;

#[cfg(test)]
pub(crate) mod tests;
