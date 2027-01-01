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
mod link_check;
pub mod stream_socket;

pub use connect::connect_forward_end;
pub use engine::{
    split_stream_socket, CallDelivery, CallDeliveryState, CallStreamHandler,
    CarriedForwardConnection, CarriedForwardStream, CarriedHeldForward, CarriedStreamOpenState,
    ConnectStreamEndFunction, ExportCarriedConnectionError, ForwardControlAnswer,
    ForwardControlAskRequest, ForwardLinkEndReason, ForwardStreamEngine, ForwardStreamRole,
    ImportedCarriedConnection, PrepareResumeError, SplitStreamSocket, StreamOpenRefusal,
    StreamService,
};
pub use frame::{
    build_forward_data_frame_head, classify_connect_error, decode_forward_data_frame,
    ForwardConnectEnd, ForwardControlFrame, ForwardDataFrame, ForwardDataFrameDecodeError,
    ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRecordState,
    ForwardRegisterRefusal, PaneListeningPort, StreamRefusal, StreamUrgency,
    FORWARD_DATA_FRAME_HEAD_BYTE_COUNT, FORWARD_DATA_FRAME_KIND,
    FORWARD_KEEPALIVE_INTERVAL_DURATION, FORWARD_LINK_SILENCE_LIMIT_DURATION,
    MAX_FORWARD_DATA_BYTE_COUNT, MAX_STREAM_COUNT_PER_CONNECTION, STREAM_RECEIVE_WINDOW_BYTE_COUNT,
};
pub use stream_socket::{
    carried_socket_from_stream_socket, close_carried_socket, CarriedSocket, StreamHalvesCloser,
    StreamSocket,
};
#[cfg(unix)]
pub use stream_socket::{set_descriptor_close_on_exec, CarriedSocketKind};

#[cfg(test)]
use engine::lock_stream_table;

/// The port a loopback URL names: its explicit port, else 80 for
/// `http` and 443 for `https`. `None` when the scheme is not http or
/// https, the port is `0`, or the host is not `localhost`, `127.0.0.1`
/// or `[::1]`: the hosts the default forward listener binds.
///
/// Example — `http://127.0.0.1:8080/callback` gives `8080`, and
/// `http://127.5.0.9:8080/` gives `None`.
#[must_use]
pub fn find_loopback_url_port(url_text: &str) -> Option<u16> {
    let (scheme_text, authority_and_rest) = url_text.split_once("://")?;
    let default_port = match scheme_text.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority_end = authority_and_rest
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_rest.len());
    let authority = &authority_and_rest[..authority_end];
    let host_and_port = authority.rsplit('@').next()?;
    let (host_text, explicit_port) = if let Some(bracketed) = host_and_port.strip_prefix('[') {
        let (inside_brackets, after_brackets) = bracketed.split_once(']')?;
        if !after_brackets.is_empty() && !after_brackets.starts_with(':') {
            return None;
        }
        let port = if after_brackets.len() > 1 {
            after_brackets[1..].parse::<u16>().ok()?
        } else {
            default_port
        };
        (inside_brackets.to_string(), port)
    } else if let Some((host_text, port_text)) = host_and_port.rsplit_once(':') {
        (host_text.to_string(), port_text.parse::<u16>().ok()?)
    } else {
        (host_and_port.to_string(), default_port)
    };
    let is_default_listener_host = host_text.eq_ignore_ascii_case("localhost")
        || host_text
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip_address| {
                ip_address == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                    || ip_address == std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            });
    if is_default_listener_host && explicit_port != 0 {
        Some(explicit_port)
    } else {
        None
    }
}

/// The loopback URL `url_text` with the explicit port `port`. `None` when
/// [`find_loopback_url_port`] reads no port from it. Example:
/// `http://localhost:5173/app` with `5174` gives
/// `http://localhost:5174/app`.
#[must_use]
pub fn replace_loopback_url_port(url_text: &str, port: u16) -> Option<String> {
    find_loopback_url_port(url_text)?;
    let authority_start = url_text.find("://")? + "://".len();
    let authority_end = url_text[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url_text.len(), |offset| authority_start + offset);
    let authority = &url_text[authority_start..authority_end];
    // The port stands after the last colon that follows the host's bracket.
    let host_start = authority.rfind(['@', ']']).map_or(0, |index| index + 1);
    let host_end = authority[host_start..]
        .rfind(':')
        .map_or(authority.len(), |offset| host_start + offset);
    Some(format!(
        "{}:{port}{}",
        &url_text[..authority_start + host_end],
        &url_text[authority_end..]
    ))
}

#[cfg(test)]
pub(crate) mod tests;
