//! Connect one stream's end on this machine: a TCP address, a Unix
//! socket path as names from the root, or a named pipe. The same
//! function serves the router side and the viewer side of a forward
//! connection.

use std::io;
use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::path::PathBuf;

use super::frame::{classify_connect_error, ForwardConnectEnd, StreamRefusal};
use super::stream_socket::StreamSocket;
use crate::transport::{connect_tcp_stream, CONNECT_WAIT_DURATION};

/// Connect one stream's end on this machine.
///
/// A TCP name that resolves to no address reads as
/// [`StreamRefusal::HostNotFound`]. The connect limit,
/// [`CONNECT_WAIT_DURATION`], bounds each connect attempt after resolution.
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
    let mut socket_addresses = match (host, port).to_socket_addrs() {
        Ok(socket_addresses) => socket_addresses,
        Err(_) => return Err(StreamRefusal::HostNotFound),
    };
    let Some(first_socket_address) = socket_addresses.next() else {
        return Err(StreamRefusal::HostNotFound);
    };
    let mut last_connect_error: Option<io::Error> = None;
    for socket_address in std::iter::once(first_socket_address).chain(socket_addresses) {
        match connect_tcp_stream(&socket_address, CONNECT_WAIT_DURATION) {
            Ok(stream) => return Ok(StreamSocket::from_tcp_stream(stream)),
            Err(connect_error) => last_connect_error = Some(connect_error),
        }
    }
    Err(match last_connect_error {
        Some(connect_error) => classify_connect_error(&connect_error),
        None => StreamRefusal::ConnectFailed,
    })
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
