//! One stream's socket: a TCP stream, a Unix stream, or a Windows named
//! pipe stream, as the operating system gives.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

/// One stream's socket: a TCP stream, a Unix stream, or a Windows named
/// pipe stream, as the operating system gives.
#[derive(Debug)]
pub enum StreamSocket {
    /// A TCP stream.
    Tcp(TcpStream),
    /// A Unix stream. Unix only.
    #[cfg(unix)]
    Unix(UnixStream),
    /// A named pipe stream. Windows only.
    #[cfg(windows)]
    NamedPipe(interprocess::local_socket::Stream),
}

impl StreamSocket {
    /// Wrap a TCP stream as a stream socket.
    #[must_use]
    pub fn from_tcp_stream(stream: TcpStream) -> StreamSocket {
        StreamSocket::Tcp(stream)
    }

    /// Wrap a Unix stream as a stream socket. Unix only.
    #[cfg(unix)]
    #[must_use]
    pub fn from_unix_stream(stream: UnixStream) -> StreamSocket {
        StreamSocket::Unix(stream)
    }

    /// Wrap a named pipe stream as a stream socket. Windows only.
    #[cfg(windows)]
    #[must_use]
    pub fn from_named_pipe_stream(stream: interprocess::local_socket::Stream) -> StreamSocket {
        StreamSocket::NamedPipe(stream)
    }

    /// Duplicate the socket, for a second engine thread.
    ///
    /// # Errors
    /// The duplication failure the operating system reports.
    pub fn try_clone(&self) -> io::Result<StreamSocket> {
        match self {
            StreamSocket::Tcp(stream) => stream.try_clone().map(StreamSocket::Tcp),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.try_clone().map(StreamSocket::Unix),
            #[cfg(windows)]
            StreamSocket::NamedPipe(stream) => {
                use interprocess::TryClone;
                stream.try_clone().map(StreamSocket::NamedPipe)
            }
        }
    }

    /// Shut down the socket's write side.
    ///
    /// A named pipe answers success and shuts down nothing: a pipe end
    /// closes when the engine forgets the stream.
    ///
    /// # Errors
    /// The shutdown failure the operating system reports.
    pub fn shutdown_write(&self) -> io::Result<()> {
        match self {
            StreamSocket::Tcp(stream) => stream.shutdown(Shutdown::Write),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.shutdown(Shutdown::Write),
            #[cfg(windows)]
            StreamSocket::NamedPipe(_) => Ok(()),
        }
    }

    /// Shut down the socket in both directions.
    ///
    /// # Errors
    /// The shutdown failure the operating system reports.
    pub fn shutdown_both(&self) -> io::Result<()> {
        match self {
            StreamSocket::Tcp(stream) => stream.shutdown(Shutdown::Both),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.shutdown(Shutdown::Both),
            #[cfg(windows)]
            StreamSocket::NamedPipe(_) => Ok(()),
        }
    }
}

impl Read for StreamSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            StreamSocket::Tcp(stream) => stream.read(buffer),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.read(buffer),
            #[cfg(windows)]
            StreamSocket::NamedPipe(stream) => stream.read(buffer),
        }
    }
}

impl Write for StreamSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            StreamSocket::Tcp(stream) => stream.write(buffer),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.write(buffer),
            #[cfg(windows)]
            StreamSocket::NamedPipe(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            StreamSocket::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.flush(),
            #[cfg(windows)]
            StreamSocket::NamedPipe(stream) => stream.flush(),
        }
    }
}
