//! One stream's socket: a TCP stream, a Unix stream, or a Windows named
//! pipe stream, as the operating system gives.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(windows)]
use std::os::windows::io::{AsHandle, AsRawHandle};
#[cfg(windows)]
use std::sync::Arc;

#[cfg(windows)]
use crate::transport::{build_write_direction_closed_error, PipeDirectionWatch, PipeHandle};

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
    NamedPipe(NamedPipeSocket),
}

/// A named pipe stream and the watch every read and write on it runs
/// through, built on this stream's own handle. Windows only.
#[cfg(windows)]
#[derive(Debug)]
pub struct NamedPipeSocket {
    /// The pipe stream.
    stream: interprocess::local_socket::Stream,
    /// The watch of the direction this socket serves.
    pipe_watch: Arc<PipeDirectionWatch>,
}

#[cfg(windows)]
impl NamedPipeSocket {
    /// Wrap `stream` with a watch built on its own handle.
    fn from_pipe_stream(stream: interprocess::local_socket::Stream) -> NamedPipeSocket {
        let pipe_watch = Arc::new(PipeDirectionWatch::from_pipe_handle(get_pipe_handle(
            &stream,
        )));
        NamedPipeSocket { stream, pipe_watch }
    }
}

/// The handle that ends one stream's socket workers: closing it ends a
/// read blocked on the socket and a write blocked on the socket.
#[derive(Debug)]
pub(crate) enum StreamSocketCloser {
    /// A duplicated TCP or Unix socket. `close` shuts it down in both
    /// directions.
    Socket(StreamSocket),
    /// The read and write watches of a named pipe, each built on its own
    /// worker socket's handle. `close` closes both directions. Windows
    /// only.
    #[cfg(windows)]
    NamedPipe {
        /// The read watch, built on the reader socket's handle.
        read_pipe_watch: Arc<PipeDirectionWatch>,
        /// The write watch, built on the writer socket's handle.
        write_pipe_watch: Arc<PipeDirectionWatch>,
    },
}

impl StreamSocketCloser {
    /// End every socket step that runs on the reader and writer sockets.
    pub(crate) fn close(&self) {
        match self {
            StreamSocketCloser::Socket(socket) => match socket {
                StreamSocket::Tcp(stream) => {
                    let _ = stream.shutdown(Shutdown::Both);
                }
                #[cfg(unix)]
                StreamSocket::Unix(stream) => {
                    let _ = stream.shutdown(Shutdown::Both);
                }
                #[cfg(windows)]
                StreamSocket::NamedPipe(_) => {}
            },
            #[cfg(windows)]
            StreamSocketCloser::NamedPipe {
                read_pipe_watch,
                write_pipe_watch,
            } => {
                read_pipe_watch.close_direction();
                write_pipe_watch.close_direction();
            }
        }
    }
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
        StreamSocket::NamedPipe(NamedPipeSocket::from_pipe_stream(stream))
    }

    /// Split the socket for its reader and writer workers: a reader
    /// socket, a writer socket, and the closer that ends both workers.
    ///
    /// # Errors
    /// The duplication failure the operating system reports.
    pub(crate) fn split_for_workers(
        self,
    ) -> io::Result<(StreamSocket, StreamSocket, StreamSocketCloser)> {
        match self {
            StreamSocket::Tcp(stream) => {
                let reader_stream = stream.try_clone()?;
                let writer_stream = stream.try_clone()?;
                let closer_stream = stream.try_clone()?;
                Ok((
                    StreamSocket::Tcp(reader_stream),
                    StreamSocket::Tcp(writer_stream),
                    StreamSocketCloser::Socket(StreamSocket::Tcp(closer_stream)),
                ))
            }
            #[cfg(unix)]
            StreamSocket::Unix(stream) => {
                let reader_stream = stream.try_clone()?;
                let writer_stream = stream.try_clone()?;
                let closer_stream = stream.try_clone()?;
                Ok((
                    StreamSocket::Unix(reader_stream),
                    StreamSocket::Unix(writer_stream),
                    StreamSocketCloser::Socket(StreamSocket::Unix(closer_stream)),
                ))
            }
            #[cfg(windows)]
            StreamSocket::NamedPipe(pipe_socket) => {
                use interprocess::TryClone;
                let reader_socket =
                    NamedPipeSocket::from_pipe_stream(pipe_socket.stream.try_clone()?);
                let writer_socket =
                    NamedPipeSocket::from_pipe_stream(pipe_socket.stream.try_clone()?);
                let socket_closer = StreamSocketCloser::NamedPipe {
                    read_pipe_watch: Arc::clone(&reader_socket.pipe_watch),
                    write_pipe_watch: Arc::clone(&writer_socket.pipe_watch),
                };
                Ok((
                    StreamSocket::NamedPipe(reader_socket),
                    StreamSocket::NamedPipe(writer_socket),
                    socket_closer,
                ))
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
}

/// The handle of the named pipe `stream` holds. Windows only.
#[cfg(windows)]
fn get_pipe_handle(stream: &interprocess::local_socket::Stream) -> PipeHandle {
    let interprocess::local_socket::Stream::NamedPipe(pipe_stream) = stream;
    PipeHandle(pipe_stream.inner().as_handle().as_raw_handle())
}

impl Read for StreamSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            StreamSocket::Tcp(stream) => stream.read(buffer),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.read(buffer),
            #[cfg(windows)]
            StreamSocket::NamedPipe(NamedPipeSocket { stream, pipe_watch }) => {
                pipe_watch.run_pipe_step(|| stream.read(buffer), || Ok(0))
            }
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
            StreamSocket::NamedPipe(NamedPipeSocket { stream, pipe_watch }) => pipe_watch
                .run_pipe_step(|| stream.write(buffer), build_write_direction_closed_error),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            StreamSocket::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.flush(),
            #[cfg(windows)]
            StreamSocket::NamedPipe(pipe_socket) => pipe_socket.stream.flush(),
        }
    }
}
