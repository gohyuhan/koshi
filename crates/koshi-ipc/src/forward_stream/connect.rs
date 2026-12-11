//! Connect one stream's end on this machine: a TCP address, a Unix
//! socket path as names from the root, or a named pipe. The same
//! function serves the router side and the viewer side of a forward
//! connection.

use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::path::PathBuf;

use super::frame::{classify_connect_error, ForwardConnectEnd, StreamRefusal};
use super::stream_socket::StreamSocket;
use crate::transport::CONNECT_WAIT_DURATION;

/// Connect one stream's end on this machine.
///
/// A TCP name that resolves to no address reads as
/// [`StreamRefusal::HostNotFound`]. The resolved addresses are dialled
/// staggered, as the TLS dial dials them: the next address starts
/// after the attempt delay while the earlier attempt still waits, the
/// first that connects wins, and the whole connect finishes inside
/// [`CONNECT_WAIT_DURATION`].
///
/// Example — a Unix socket end with names `["run", "app.sock"]` connects to
/// `/run/app.sock`.
pub fn connect_forward_end(connect_end: &ForwardConnectEnd) -> Result<StreamSocket, StreamRefusal> {
    match connect_end {
        ForwardConnectEnd::Tcp { host, port } => connect_tcp_end(host, *port),
        ForwardConnectEnd::UnixSocket { socket_path_names } => {
            connect_unix_socket_end(socket_path_names)
        }
        ForwardConnectEnd::NamedPipe { pipe_name } => connect_named_pipe_end(pipe_name),
    }
}

fn connect_tcp_end(host: &str, port: u16) -> Result<StreamSocket, StreamRefusal> {
    if host.is_empty() || host.contains('\0') {
        return Err(StreamRefusal::InvalidEndName);
    }
    let socket_addresses: Vec<std::net::SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(socket_addresses) => socket_addresses.collect(),
        Err(_) => return Err(StreamRefusal::HostNotFound),
    };
    if socket_addresses.is_empty() {
        return Err(StreamRefusal::HostNotFound);
    }
    let server_address = format!("{host}:{port}");
    let deadline = std::time::Instant::now() + CONNECT_WAIT_DURATION;
    match crate::transport::connect_first_reachable_address(
        &server_address,
        socket_addresses,
        deadline,
    ) {
        Ok((stream, _)) => Ok(StreamSocket::from_tcp_stream(stream)),
        Err(crate::error::IpcError::ConnectRefused { .. }) => Err(StreamRefusal::ConnectionRefused),
        Err(crate::error::IpcError::ConnectTimedOut { .. }) => Err(StreamRefusal::TimedOut),
        Err(_) => Err(StreamRefusal::ConnectFailed),
    }
}

#[cfg(unix)]
fn connect_unix_socket_end(socket_path_names: &[String]) -> Result<StreamSocket, StreamRefusal> {
    let socket_path = validate_unix_socket_path(socket_path_names)?;
    std::os::unix::net::UnixStream::connect(&socket_path)
        .map(StreamSocket::from_unix_stream)
        .map_err(|connect_error| classify_connect_error(&connect_error))
}

#[cfg(not(unix))]
fn connect_unix_socket_end(_socket_path_names: &[String]) -> Result<StreamSocket, StreamRefusal> {
    Err(StreamRefusal::EndKindNotSupported)
}

/// The socket path a name list names: the root joined with each name.
///
/// # Errors
/// [`StreamRefusal::InvalidEndName`] for an empty list, or a name that is
/// empty, `.`, `..`, or holds `/` or a NUL character.
///
/// Example — `["run", "app.sock"]` gives `/run/app.sock`.
#[cfg(unix)]
pub(crate) fn validate_unix_socket_path(
    socket_path_names: &[String],
) -> Result<PathBuf, StreamRefusal> {
    if socket_path_names.is_empty() {
        return Err(StreamRefusal::InvalidEndName);
    }
    let mut socket_path = PathBuf::from("/");
    for socket_path_name in socket_path_names {
        if socket_path_name.is_empty()
            || socket_path_name == "."
            || socket_path_name == ".."
            || socket_path_name.contains('/')
            || socket_path_name.contains('\0')
        {
            return Err(StreamRefusal::InvalidEndName);
        }
        socket_path.push(socket_path_name);
    }
    Ok(socket_path)
}

#[cfg(windows)]
fn connect_named_pipe_end(pipe_name: &str) -> Result<StreamSocket, StreamRefusal> {
    if pipe_name.is_empty() || pipe_name.contains('\\') || pipe_name.contains('\0') {
        return Err(StreamRefusal::InvalidEndName);
    }
    crate::transport::connect_forward_pipe_stream(pipe_name, CONNECT_WAIT_DURATION)
        .map_err(|connect_error| classify_connect_error(&connect_error))
}

#[cfg(not(windows))]
fn connect_named_pipe_end(_pipe_name: &str) -> Result<StreamSocket, StreamRefusal> {
    Err(StreamRefusal::EndKindNotSupported)
}

#[cfg(test)]
mod tests;
