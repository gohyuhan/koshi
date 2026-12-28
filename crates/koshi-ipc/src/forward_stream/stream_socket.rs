//! One stream's socket: a TCP stream, a Unix stream, or a Windows named
//! pipe stream, as the operating system gives.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Instant;

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(windows)]
use std::os::windows::io::{AsHandle, AsRawHandle, AsRawSocket, AsSocket, FromRawHandle};
#[cfg(windows)]
use std::sync::Arc;

#[cfg(windows)]
use crate::transport::{
    build_write_direction_closed_error, wrap_carried_pipe_handle, PausablePipeStepOutcome,
    PipeDirectionWatch, PipeHandle,
};

/// What one pausable socket step reports when it ends
/// ([`StreamSocket::read_pausable`], [`StreamSocket::write_pausable`]).
#[derive(Debug)]
pub(crate) enum PausableStepOutcome {
    /// The step finished: this many bytes moved. Zero on a read means the
    /// end of the stream.
    Completed(usize),
    /// A pause cancelled the step after it moved this many bytes. More
    /// than zero. Only a named pipe step constructs this.
    #[cfg(windows)]
    MovedBeforePause(usize),
    /// A pause cancelled the step while it waited, or the socket stood
    /// not ready: no byte moved.
    PausedWhileWaiting,
    /// The step failed with this error.
    Failed(io::Error),
}

/// Set or clear the close-on-exec flag on `descriptor`. Only on Unix.
///
/// `should_close_on_exec = false` keeps the descriptor open across this
/// process replacing its own image; `true` closes it in every child
/// spawned afterwards. Every other descriptor flag stays as it was.
///
/// # Errors
/// The OS error when the descriptor's flags cannot be read or written.
#[cfg(unix)]
pub fn set_descriptor_close_on_exec(
    descriptor: std::os::fd::RawFd,
    should_close_on_exec: bool,
) -> io::Result<()> {
    // SAFETY: `F_GETFD` reads no memory, and a descriptor that is not open
    // gives `-1`.
    let descriptor_flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if descriptor_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let desired_descriptor_flags = if should_close_on_exec {
        descriptor_flags | libc::FD_CLOEXEC
    } else {
        descriptor_flags & !libc::FD_CLOEXEC
    };
    // SAFETY: `F_SETFD` takes the flags by value and reads no memory.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, desired_descriptor_flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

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

/// The closer of the two halves [`StreamSocket::split_into_halves`]
/// makes: closing it ends a read and a write blocked on either half.
#[derive(Debug)]
pub struct StreamHalvesCloser(StreamSocketCloser);

impl StreamHalvesCloser {
    /// End a read and a write that run on either half.
    pub fn close(&self) {
        self.0.close();
    }
}

impl StreamSocketCloser {
    /// End every socket step that runs on the reader and writer sockets.
    /// A socket shuts its write direction, then its read direction, with
    /// one call each: a write blocked on a full socket ends even after
    /// the peer shut its own write direction. On Windows a TCP socket then
    /// cancels every send and receive that waits on it.
    pub(crate) fn close(&self) {
        match self {
            StreamSocketCloser::Socket(socket) => match socket {
                StreamSocket::Tcp(stream) => {
                    let _ = stream.shutdown(Shutdown::Write);
                    let _ = stream.shutdown(Shutdown::Read);
                    #[cfg(windows)]
                    {
                        use std::os::windows::io::AsRawSocket;
                        // SAFETY: the socket handle stays open while `stream`
                        // lives. A null overlapped pointer names every send
                        // and receive that waits on the socket, from any
                        // thread. Each one ends with error 10004.
                        unsafe {
                            windows_sys::Win32::System::IO::CancelIoEx(
                                stream.as_raw_socket() as windows_sys::Win32::Foundation::HANDLE,
                                std::ptr::null(),
                            );
                        }
                    }
                }
                #[cfg(unix)]
                StreamSocket::Unix(stream) => {
                    let _ = stream.shutdown(Shutdown::Write);
                    let _ = stream.shutdown(Shutdown::Read);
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

    /// Split the socket into a reader half, a writer half, and the
    /// closer that ends a read or a write blocked on either half.
    ///
    /// # Errors
    /// The duplication failure the operating system reports.
    pub fn split_into_halves(self) -> io::Result<(StreamSocket, StreamSocket, StreamHalvesCloser)> {
        let (reader_socket, writer_socket, socket_closer) = self.split_for_workers()?;
        Ok((
            reader_socket,
            writer_socket,
            StreamHalvesCloser(socket_closer),
        ))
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

    /// Set non-blocking mode on a TCP or Unix socket. A named pipe has no
    /// such mode here; the call does nothing there.
    ///
    /// # Errors
    /// The OS failure of setting the mode.
    pub fn set_non_blocking(&self, is_non_blocking: bool) -> io::Result<()> {
        match self {
            StreamSocket::Tcp(stream) => stream.set_nonblocking(is_non_blocking),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => stream.set_nonblocking(is_non_blocking),
            #[cfg(windows)]
            StreamSocket::NamedPipe(_) => Ok(()),
        }
    }

    /// Read queued bytes or wait for them until `deadline`. On Windows the read timeout of a TCP
    /// socket stays at the time that was left when the read started, until the next call of this
    /// method or of [`clear_read_timeout`](Self::clear_read_timeout).
    ///
    /// # Errors
    /// Returns a timeout on expiry, the socket error on failure, or `Unsupported` for a named pipe.
    pub fn read_before(&self, bytes: &mut [u8], deadline: Instant) -> io::Result<usize> {
        match self {
            Self::Tcp(socket) => {
                crate::tls::read_socket_bytes_before(socket, bytes, Some(deadline))
            }
            #[cfg(unix)]
            Self::Unix(socket) => {
                crate::tls::read_socket_bytes_before(socket, bytes, Some(deadline))
            }
            #[cfg(windows)]
            Self::NamedPipe(_) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Write up to `bytes.len()` bytes by `deadline`. On Unix the socket must be nonblocking.
    ///
    /// # Errors
    /// Returns a timeout on expiry, the socket error on failure, or `Unsupported` for a named pipe.
    /// On Windows a send timeout shuts down the TCP connection.
    pub fn write_before(&self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
        match self {
            Self::Tcp(socket) => {
                crate::tls::send_socket_bytes_before(socket, bytes, Some(deadline))
            }
            #[cfg(unix)]
            Self::Unix(socket) => {
                crate::tls::send_socket_bytes_before(socket, bytes, Some(deadline))
            }
            #[cfg(windows)]
            Self::NamedPipe(_) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Take away the read timeout that [`read_before`](Self::read_before)
    /// leaves on a TCP socket on Windows. The call does nothing for a named
    /// pipe, and nothing on Unix.
    ///
    /// # Errors
    /// The OS failure of clearing the timeout.
    pub fn clear_read_timeout(&self) -> io::Result<()> {
        #[cfg(windows)]
        if let StreamSocket::Tcp(stream) = self {
            return stream.set_read_timeout(None);
        }
        Ok(())
    }

    /// One more handle to this socket, as [`split_for_workers`](Self::split_for_workers)
    /// makes three.
    ///
    /// # Errors
    /// The duplication failure the operating system reports.
    pub(crate) fn try_clone_socket(&self) -> io::Result<StreamSocket> {
        match self {
            StreamSocket::Tcp(stream) => Ok(StreamSocket::Tcp(stream.try_clone()?)),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => Ok(StreamSocket::Unix(stream.try_clone()?)),
            #[cfg(windows)]
            StreamSocket::NamedPipe(pipe_socket) => {
                use interprocess::TryClone;
                Ok(StreamSocket::from_named_pipe_stream(
                    pipe_socket.stream.try_clone()?,
                ))
            }
        }
    }

    /// The descriptor a poll waits on. Unix only.
    #[cfg(unix)]
    #[must_use]
    pub(crate) fn get_descriptor(&self) -> i32 {
        match self {
            StreamSocket::Tcp(stream) => std::os::fd::AsFd::as_fd(stream).as_raw_fd(),
            StreamSocket::Unix(stream) => std::os::fd::AsFd::as_fd(stream).as_raw_fd(),
            #[cfg(windows)]
            StreamSocket::NamedPipe(_) => -1,
        }
    }

    /// The socket value a poll waits on. Windows only; a named pipe gives
    /// `0` and is never polled.
    #[cfg(windows)]
    #[must_use]
    pub(crate) fn get_socket_value(&self) -> u64 {
        match self {
            StreamSocket::Tcp(stream) => stream.as_socket().as_raw_socket(),
            StreamSocket::NamedPipe(_) => 0,
        }
    }

    /// Read once for a pausable step: a TCP or Unix socket reads one
    /// non-blocking read; a named pipe runs one overlapped read through
    /// its direction watch so a pause can cancel it and report the bytes
    /// it moved.
    pub(crate) fn read_pausable(&mut self, buffer: &mut [u8]) -> PausableStepOutcome {
        match self {
            StreamSocket::Tcp(stream) => pausable_from_read_result(stream.read(buffer)),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => pausable_from_read_result(stream.read(buffer)),
            #[cfg(windows)]
            StreamSocket::NamedPipe(pipe_socket) => pipe_socket.read_pausable(buffer),
        }
    }

    /// Write once for a pausable step, as [`read_pausable`](Self::read_pausable).
    pub(crate) fn write_pausable(&mut self, buffer: &[u8]) -> PausableStepOutcome {
        match self {
            StreamSocket::Tcp(stream) => pausable_from_write_result(stream.write(buffer)),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => pausable_from_write_result(stream.write(buffer)),
            #[cfg(windows)]
            StreamSocket::NamedPipe(pipe_socket) => pipe_socket.write_pausable(buffer),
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
    /// Read queued bytes or wait for them for as long as it takes. A shutdown
    /// of either end of the socket ends the wait. On Windows a read timeout
    /// that [`read_before`](StreamSocket::read_before) left on a TCP socket
    /// limits the wait.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            StreamSocket::Tcp(stream) => crate::tls::read_socket_bytes_before(stream, buffer, None),
            #[cfg(unix)]
            StreamSocket::Unix(stream) => {
                crate::tls::read_socket_bytes_before(stream, buffer, None)
            }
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

/// Map one non-blocking socket read onto a pausable outcome. A read that
/// finds nothing ready waits again in the caller, never here.
fn pausable_from_read_result(read_result: io::Result<usize>) -> PausableStepOutcome {
    match read_result {
        Ok(read_byte_count) => PausableStepOutcome::Completed(read_byte_count),
        Err(read_error)
            if matches!(
                read_error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            PausableStepOutcome::PausedWhileWaiting
        }
        Err(read_error) => PausableStepOutcome::Failed(read_error),
    }
}

/// Map one non-blocking socket write onto a pausable outcome, as
/// [`pausable_from_read_result`] maps a read.
fn pausable_from_write_result(write_result: io::Result<usize>) -> PausableStepOutcome {
    pausable_from_read_result(write_result)
}

/// Which socket a carried descriptor names. Unix only.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CarriedSocketKind {
    /// A TCP socket.
    Tcp,
    /// A Unix socket.
    Unix,
}

/// One socket carried across a process image replacement, in the form the
/// next image wraps it back. On Unix the descriptor number itself: the
/// next image keeps this process id and inherits every descriptor not
/// marked close-on-exec. On Windows a TCP socket is its
/// `WSAPROTOCOL_INFO` bytes (base64), usable once by the process it was
/// duplicated toward, and a named pipe is a handle value duplicated into
/// that process.
///
/// A carried socket built from a live socket holds no ownership: dropping
/// it closes nothing. The reader of a resume record owns the sockets it
/// lists and closes them on failure through [`close_carried_socket`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CarriedSocket {
    /// A connected Unix descriptor. Unix only.
    #[cfg(unix)]
    UnixStream {
        /// The descriptor number.
        descriptor: i32,
        /// Which socket the descriptor names.
        socket_kind: CarriedSocketKind,
    },
    /// A Linux FUSE device descriptor. Unix only.
    #[cfg(unix)]
    UnixFuseDescriptor {
        /// The descriptor number.
        descriptor: i32,
    },
    /// A listening Unix socket descriptor for a session folder's NFS
    /// server. Unix only.
    #[cfg(unix)]
    UnixNfsListener {
        /// The descriptor number.
        descriptor: i32,
    },
    /// A listening Unix descriptor with the socket file it created.
    /// Unix only.
    #[cfg(unix)]
    UnixListener {
        /// The descriptor number.
        descriptor: i32,
        /// The socket path as names from the root.
        socket_path_names: Vec<String>,
        /// The device of the socket file at bind.
        device: u64,
        /// The inode of the socket file at bind.
        inode: u64,
    },
    /// A TCP socket as `WSAPROTOCOL_INFO` bytes in base64 text. Windows
    /// only. `is_listener` separates a listening socket from a connected
    /// one.
    #[cfg(windows)]
    WindowsTcp {
        /// The protocol information bytes, base64.
        protocol_info_bytes_base64: String,
        /// Whether the socket listens.
        is_listener: bool,
    },
    /// A named pipe handle duplicated into the reading process. Windows
    /// only. A listener also carries its pipe name (the part after
    /// `\\.\pipe\`).
    #[cfg(windows)]
    WindowsPipe {
        /// The handle value in the reading process.
        handle_value: u64,
        /// Whether the pipe is a listener's waiting instance.
        is_listener: bool,
        /// The pipe name, on a listener.
        pipe_name: Option<String>,
    },
}

impl CarriedSocket {
    /// The Unix descriptor numbers this socket holds: one on Unix, none
    /// elsewhere. The restart clears close-on-exec on exactly these.
    #[must_use]
    pub fn list_unix_descriptors(&self) -> Vec<i32> {
        #[cfg(unix)]
        {
            match self {
                CarriedSocket::UnixStream { descriptor, .. }
                | CarriedSocket::UnixFuseDescriptor { descriptor }
                | CarriedSocket::UnixNfsListener { descriptor }
                | CarriedSocket::UnixListener { descriptor, .. } => vec![*descriptor],
            }
        }
        #[cfg(not(unix))]
        {
            Vec::new()
        }
    }

    /// Wrap this socket as a connected stream socket, validating a Unix
    /// descriptor before taking it. A Unix descriptor that fails
    /// validation, or that names a listener, is closed when `fstat` reads
    /// it as a socket; a descriptor that is not open, or that names another
    /// kind of file, stays as it is. A Windows listener socket is closed.
    /// A wrapped Unix descriptor takes close-on-exec back. On Windows the
    /// protocol information is consumed once, here, into a socket that
    /// child processes do not inherit.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] when this socket names a listener,
    /// or a Unix descriptor fails validation. Otherwise the OS failure of
    /// wrapping the socket or of setting close-on-exec; the wrapped
    /// descriptor then closes.
    pub fn wrap_stream_socket(self) -> io::Result<StreamSocket> {
        #[cfg(unix)]
        {
            let (descriptor, socket_kind) = match &self {
                CarriedSocket::UnixStream {
                    descriptor,
                    socket_kind,
                } => (*descriptor, *socket_kind),
                CarriedSocket::UnixListener { descriptor, .. } => {
                    close_descriptor_if_socket(*descriptor);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a listener descriptor cannot wrap as a stream",
                    ));
                }
                CarriedSocket::UnixFuseDescriptor { .. }
                | CarriedSocket::UnixNfsListener { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "this descriptor cannot wrap as a stream",
                    ));
                }
                #[cfg(windows)]
                _ => unreachable!(),
            };
            if let Err(validation_error) =
                validate_unix_carried_descriptor(descriptor, socket_kind, false)
            {
                close_descriptor_if_socket(descriptor);
                return Err(validation_error);
            }
            let stream_socket = match socket_kind {
                CarriedSocketKind::Tcp => StreamSocket::Tcp(
                    // SAFETY: validation proved `descriptor` is an open
                    // stream socket of this kind, and this takes its sole
                    // ownership.
                    unsafe { std::os::unix::io::FromRawFd::from_raw_fd(descriptor) },
                ),
                CarriedSocketKind::Unix => StreamSocket::Unix(
                    // SAFETY: validation proved `descriptor` is an open
                    // stream socket of this kind, and this takes its sole
                    // ownership.
                    unsafe { std::os::unix::io::FromRawFd::from_raw_fd(descriptor) },
                ),
            };
            set_descriptor_close_on_exec(descriptor, true)?;
            Ok(stream_socket)
        }
        #[cfg(windows)]
        {
            let is_listener = matches!(
                &self,
                CarriedSocket::WindowsTcp {
                    is_listener: true,
                    ..
                } | CarriedSocket::WindowsPipe {
                    is_listener: true,
                    ..
                }
            );
            if is_listener {
                close_carried_socket(&self);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a listener socket cannot wrap as a stream",
                ));
            }
            match self {
                CarriedSocket::WindowsTcp {
                    protocol_info_bytes_base64,
                    ..
                } => {
                    let protocol_info_bytes = decode_carried_bytes(&protocol_info_bytes_base64)?;
                    let socket_value =
                        windows_tcp_socket_from_protocol_info_bytes(&protocol_info_bytes)?;
                    // SAFETY: `WSASocketW` returned `socket_value` as a live
                    // socket and nothing else owns it.
                    Ok(StreamSocket::Tcp(unsafe {
                        std::os::windows::io::FromRawSocket::from_raw_socket(socket_value)
                    }))
                }
                CarriedSocket::WindowsPipe { handle_value, .. } => {
                    // SAFETY: `handle_value` is a pipe handle duplicated
                    // into this process for this record; wrapping takes
                    // its ownership.
                    let pipe_handle =
                        unsafe { OwnedHandle::from_raw_handle(handle_value as HANDLE) };
                    let pipe_stream = wrap_carried_pipe_handle(pipe_handle)?;
                    Ok(StreamSocket::from_named_pipe_stream(pipe_stream))
                }
                #[cfg(unix)]
                _ => unreachable!(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no carried socket kind on this platform",
            ))
        }
    }
}

/// Close the descriptor `carried_socket` names in this process, when it
/// names one a handle can close here: a Unix descriptor, or a Windows pipe
/// handle duplicated into this process. Windows TCP protocol information
/// holds no reference to close.
///
/// The caller owns the socket: a Unix descriptor number is closed only
/// when this process inherited it (the process id check in the record
/// reader decides that before this is ever called).
pub fn close_carried_socket(carried_socket: &CarriedSocket) {
    #[cfg(unix)]
    for descriptor in carried_socket.list_unix_descriptors() {
        close_descriptor(descriptor);
    }
    #[cfg(windows)]
    {
        match carried_socket {
            CarriedSocket::WindowsPipe { handle_value, .. } => {
                // SAFETY: `handle_value` is a pipe handle duplicated into
                // this process for this record, and the caller owns it.
                unsafe {
                    CloseHandle(*handle_value as HANDLE);
                }
            }
            CarriedSocket::WindowsTcp {
                protocol_info_bytes_base64,
                ..
            } => {
                if let Ok(protocol_info_bytes) = decode_carried_bytes(protocol_info_bytes_base64) {
                    if let Ok(socket_value) =
                        windows_tcp_socket_from_protocol_info_bytes(&protocol_info_bytes)
                    {
                        // SAFETY: `socket_value` is a live socket this call
                        // created from the carried protocol information.
                        unsafe {
                            windows_sys::Win32::Networking::WinSock::closesocket(
                                socket_value as windows_sys::Win32::Networking::WinSock::SOCKET,
                            );
                        }
                    }
                }
            }
            #[cfg(unix)]
            _ => {}
        }
    }
}

/// Close `descriptor` when `fstat` reads it as a socket. A descriptor that
/// is not open, or that names another kind of file, stays as it is.
#[cfg(unix)]
pub(crate) fn close_descriptor_if_socket(descriptor: i32) {
    // SAFETY: an all-zero `stat` is valid; `fstat` fills it for an open
    // descriptor and writes nothing on failure.
    let mut descriptor_stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `descriptor_stat` is a writable `stat` that lives for the call.
    if unsafe { libc::fstat(descriptor, &mut descriptor_stat) } != 0 {
        return;
    }
    if is_socket_file_mode(descriptor_stat.st_mode) {
        close_descriptor(descriptor);
    }
}

/// Close one Unix descriptor. A failure is ignored: the descriptor is
/// gone or was never open, and no caller can act on the difference.
#[cfg(unix)]
fn close_descriptor(descriptor: i32) {
    // SAFETY: `close` takes the descriptor by value and reads no memory.
    unsafe {
        libc::close(descriptor);
    }
}

/// Validate one carried Unix descriptor before this process wraps it:
/// `fstat` says socket, `SO_TYPE` is `SOCK_STREAM`, the `getsockname`
/// domain matches `socket_kind`, and a `getpeername` probe matches
/// `is_listener` (a listener has no peer).
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] naming the failed check, or the OS
/// failure of the check itself. The descriptor stays open on return; the
/// caller closes it with [`close_descriptor_if_socket`].
#[cfg(unix)]
pub(crate) fn validate_unix_carried_descriptor(
    descriptor: i32,
    socket_kind: CarriedSocketKind,
    is_listener: bool,
) -> io::Result<()> {
    // SAFETY: an all-zero `stat` is valid; `fstat` fills it for an open
    // descriptor and writes nothing on failure.
    let mut descriptor_stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `descriptor_stat` is a writable `stat` that lives for the call.
    if unsafe { libc::fstat(descriptor, &mut descriptor_stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if !is_socket_file_mode(descriptor_stat.st_mode) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the descriptor is not a socket",
        ));
    }
    let mut socket_type: libc::c_int = 0;
    let mut socket_type_length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `socket_type` is a writable `c_int` that lives for the call,
    // and the descriptor is an open socket.
    if unsafe {
        libc::getsockopt(
            descriptor,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut socket_type as *mut libc::c_int).cast::<libc::c_void>(),
            &mut socket_type_length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if socket_type != libc::SOCK_STREAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the socket is not a stream socket",
        ));
    }
    // SAFETY: an all-zero `sockaddr_storage` is valid; `getsockname` fills
    // the used prefix for an open socket.
    let mut socket_name: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut socket_name_length = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `socket_name` is a writable buffer that lives for the call,
    // and the descriptor is an open socket.
    if unsafe {
        libc::getsockname(
            descriptor,
            (&mut socket_name as *mut libc::sockaddr_storage).cast::<libc::sockaddr>(),
            &mut socket_name_length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let socket_family = i32::from(socket_name.ss_family);
    let socket_domain_matches_kind = match socket_kind {
        CarriedSocketKind::Tcp => socket_family == libc::AF_INET || socket_family == libc::AF_INET6,
        CarriedSocketKind::Unix => socket_family == libc::AF_UNIX,
    };
    if !socket_domain_matches_kind {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the socket domain does not match the carried kind",
        ));
    }
    // A listener has no peer and a connected stream does. `getpeername`
    // reads that directly on macOS and Linux alike; `SO_ACCEPTCONN` via
    // `getsockopt` answers `EPROTONOSUPPORT` on macOS for every socket.
    // SAFETY: an all-zero `sockaddr_storage` is valid; `getpeername` fills
    // the used prefix for a connected socket and writes nothing on failure.
    let mut peer_name: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut peer_name_length = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `peer_name` is a writable buffer that lives for the call, and
    // the descriptor is an open socket.
    let get_peer_result = unsafe {
        libc::getpeername(
            descriptor,
            (&mut peer_name as *mut libc::sockaddr_storage).cast::<libc::sockaddr>(),
            &mut peer_name_length,
        )
    };
    let has_peer = get_peer_result == 0;
    if has_peer == is_listener {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the socket listening state does not match the carried kind",
        ));
    }
    Ok(())
}

/// Whether `mode` names a socket in `fstat` file-type bits. Unix only.
#[cfg(unix)]
fn is_socket_file_mode(mode: libc::mode_t) -> bool {
    mode & libc::S_IFMT == libc::S_IFSOCK
}

/// The carried form of one connected stream socket, duplicated toward
/// `target_process_id` on Windows.
///
/// # Errors
/// The OS failure of duplicating the socket toward the target process.
pub fn carried_socket_from_stream_socket(
    socket: &StreamSocket,
    _target_process_id: u32,
) -> io::Result<CarriedSocket> {
    match socket {
        StreamSocket::Tcp(stream) => carried_socket_from_tcp_stream(stream, _target_process_id),
        #[cfg(unix)]
        StreamSocket::Unix(stream) => Ok(carried_socket_from_unix_stream(stream)),
        #[cfg(windows)]
        StreamSocket::NamedPipe(pipe_socket) => Ok(CarriedSocket::WindowsPipe {
            handle_value: duplicate_handle_to_process(
                get_pipe_handle(&pipe_socket.stream).0 as u64,
                _target_process_id,
            )?,
            is_listener: false,
            pipe_name: None,
        }),
    }
}

/// The carried form of one connected TCP stream, duplicated toward
/// `target_process_id` on Windows. The stream itself stays with the
/// holder.
///
/// # Errors
/// The OS failure of duplicating the socket toward the target process.
pub fn carried_socket_from_tcp_stream(
    stream: &TcpStream,
    _target_process_id: u32,
) -> io::Result<CarriedSocket> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        Ok(CarriedSocket::UnixStream {
            descriptor: stream.as_raw_fd(),
            socket_kind: CarriedSocketKind::Tcp,
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsSocket;
        Ok(CarriedSocket::WindowsTcp {
            protocol_info_bytes_base64: encode_carried_bytes(&duplicate_tcp_socket_to_process(
                stream.as_socket().as_raw_socket(),
                _target_process_id,
            )?),
            is_listener: false,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (stream, _target_process_id);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no carried socket kind on this platform",
        ))
    }
}

/// The carried form of one connected Unix stream. Unix only.
#[cfg(unix)]
#[must_use]
pub fn carried_socket_from_unix_stream(stream: &std::os::unix::net::UnixStream) -> CarriedSocket {
    use std::os::fd::AsRawFd;
    CarriedSocket::UnixStream {
        descriptor: stream.as_raw_fd(),
        socket_kind: CarriedSocketKind::Unix,
    }
}

/// The carried form of one connected named pipe stream, its handle
/// duplicated toward `target_process_id`. Windows only.
///
/// # Errors
/// The OS failure of duplicating the handle toward the target process.
#[cfg(windows)]
pub fn carried_socket_from_named_pipe_stream(
    stream: &interprocess::local_socket::Stream,
    target_process_id: u32,
) -> io::Result<CarriedSocket> {
    Ok(CarriedSocket::WindowsPipe {
        handle_value: duplicate_handle_to_process(
            get_pipe_handle(stream).0 as u64,
            target_process_id,
        )?,
        is_listener: false,
        pipe_name: None,
    })
}

/// Base64-encode carried bytes for the record. Windows only: Unix
/// descriptors carry no bytes.
#[cfg(windows)]
pub(crate) fn encode_carried_bytes(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decode base64 carried bytes from the record. Windows only.
///
/// # Errors
/// [`io::ErrorKind::InvalidData`] when the text is not base64.
#[cfg(windows)]
pub(crate) fn decode_carried_bytes(text: &str) -> io::Result<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|decode_error| io::Error::new(io::ErrorKind::InvalidData, decode_error))
}

/// Start Winsock once for this process's raw socket calls. A failed
/// startup leaves the call that needs it to report the failure.
#[cfg(windows)]
fn ensure_winsock_started() {
    static WINSOCK_STARTUP: std::sync::Once = std::sync::Once::new();
    WINSOCK_STARTUP.call_once(|| {
        let mut winsock_data = windows_sys::Win32::Networking::WinSock::WSADATA::default();
        // SAFETY: `winsock_data` outlives the call and holds the structure
        // `WSAStartup` fills.
        unsafe {
            windows_sys::Win32::Networking::WinSock::WSAStartup(0x0202, &mut winsock_data);
        }
    });
}

/// Duplicate the TCP socket `socket_value` toward `target_process_id` and
/// hand back its `WSAPROTOCOL_INFO` bytes. Windows only.
///
/// # Errors
/// The Winsock failure of the duplication, such as the target process not
/// existing.
#[cfg(windows)]
pub(crate) fn duplicate_tcp_socket_to_process(
    socket_value: u64,
    target_process_id: u32,
) -> io::Result<Vec<u8>> {
    ensure_winsock_started();
    type ProtocolInfo = windows_sys::Win32::Networking::WinSock::WSAPROTOCOL_INFOW;
    // SAFETY: an all-zero `WSAPROTOCOL_INFO` is valid; the service provider
    // fills it on success.
    let mut protocol_info: ProtocolInfo = unsafe { std::mem::zeroed() };
    // SAFETY: `socket_value` is a live socket of this process, the target
    // is a process id, and `protocol_info` is a writable structure that
    // lives for the call.
    let duplicate_result = unsafe {
        windows_sys::Win32::Networking::WinSock::WSADuplicateSocketW(
            socket_value as windows_sys::Win32::Networking::WinSock::SOCKET,
            target_process_id,
            &mut protocol_info,
        )
    };
    if duplicate_result != 0 {
        // SAFETY: `WSAGetLastError` takes no argument and reads the calling
        // thread's last Winsock error.
        return Err(io::Error::from_raw_os_error(unsafe {
            windows_sys::Win32::Networking::WinSock::WSAGetLastError()
        }));
    }
    // SAFETY: `protocol_info` was filled by the duplication and lives for
    // the copy; its size is the byte count read.
    let protocol_info_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            (&protocol_info as *const ProtocolInfo).cast::<u8>(),
            std::mem::size_of::<ProtocolInfo>(),
        )
    };
    Ok(protocol_info_bytes.to_vec())
}

/// Create the shared socket `protocol_info_bytes` names, once, in this
/// process, and hand back its socket value. Windows only.
///
/// # Errors
/// [`io::ErrorKind::InvalidData`] when the bytes hold no
/// `WSAPROTOCOL_INFO`. Otherwise the Winsock failure, such as the
/// information having been used already.
#[cfg(windows)]
pub(crate) fn windows_tcp_socket_from_protocol_info_bytes(
    protocol_info_bytes: &[u8],
) -> io::Result<u64> {
    use windows_sys::Win32::Networking::WinSock::{
        WSASocketW, INVALID_SOCKET, SOCKET, WSAPROTOCOL_INFOW, WSA_FLAG_NO_HANDLE_INHERIT,
        WSA_FLAG_OVERLAPPED,
    };
    ensure_winsock_started();
    if protocol_info_bytes.len() < std::mem::size_of::<WSAPROTOCOL_INFOW>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the bytes hold no protocol information",
        ));
    }
    // SAFETY: the length check above says the bytes hold one whole
    // `WSAPROTOCOL_INFOW`; `read_unaligned` copies it into an aligned value
    // whatever the alignment of the byte buffer.
    let protocol_info: WSAPROTOCOL_INFOW = unsafe {
        std::ptr::read_unaligned(protocol_info_bytes.as_ptr().cast::<WSAPROTOCOL_INFOW>())
    };
    // SAFETY: every field `WSASocketW` reads in `FROM_PROTOCOL_INFO` mode
    // comes from the filled structure, whose bytes live for the call.
    let socket_handle = unsafe {
        WSASocketW(
            protocol_info.iAddressFamily,
            protocol_info.iSocketType,
            protocol_info.iProtocol,
            &protocol_info,
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if socket_handle == INVALID_SOCKET {
        // SAFETY: `WSAGetLastError` takes no argument and reads the calling
        // thread's last Winsock error.
        return Err(io::Error::from_raw_os_error(unsafe {
            windows_sys::Win32::Networking::WinSock::WSAGetLastError()
        }));
    }
    Ok(socket_handle as SOCKET as u64)
}

/// Duplicate the handle `handle_value` into `target_process_id` and hand
/// back its value there. Windows only.
///
/// # Errors
/// The OS failure of opening the target process or duplicating the handle.
#[cfg(windows)]
pub(crate) fn duplicate_handle_to_process(
    handle_value: u64,
    target_process_id: u32,
) -> io::Result<u64> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_DUP_HANDLE};
    // SAFETY: `OpenProcess` takes its arguments by value and reads no memory.
    let target_process_handle = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, target_process_id) };
    if target_process_handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `OpenProcess` succeeded, so the handle is open and owned by
    // nothing else; it closes when the guard drops.
    let target_process_handle = unsafe { OwnedHandle::from_raw_handle(target_process_handle) };
    let mut duplicated_handle: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess` gives a pseudo handle that needs no
    // closing; `handle_value` is a live handle of this process; and
    // `duplicated_handle` is a writable place for the new handle.
    let is_duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle_value as HANDLE,
            target_process_handle.as_raw_handle(),
            &mut duplicated_handle,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if is_duplicated == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(duplicated_handle as u64)
}

#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[cfg(windows)]
impl NamedPipeSocket {
    /// Read once through the direction watch as a pausable step.
    fn read_pausable(&mut self, buffer: &mut [u8]) -> PausableStepOutcome {
        let pipe_handle = get_pipe_handle(&self.stream);
        let watch = std::sync::Arc::clone(&self.pipe_watch);
        let buffer_pointer = buffer.as_mut_ptr();
        let outcome = watch.run_pausable_pipe_step(
            || {
                run_pausable_overlapped_step(
                    pipe_handle,
                    true,
                    buffer_pointer,
                    buffer.len(),
                    &watch,
                )
            },
            || PausablePipeStepOutcome::Completed(0),
        );
        match outcome {
            Ok(PausablePipeStepOutcome::Completed(byte_count)) => {
                PausableStepOutcome::Completed(byte_count)
            }
            Ok(PausablePipeStepOutcome::MovedBeforePause(byte_count)) => {
                PausableStepOutcome::MovedBeforePause(byte_count)
            }
            Ok(PausablePipeStepOutcome::PausedWhileWaiting) => {
                PausableStepOutcome::PausedWhileWaiting
            }
            Ok(PausablePipeStepOutcome::Failed(step_error)) => {
                PausableStepOutcome::Failed(step_error)
            }
            Err(record_error) => PausableStepOutcome::Failed(record_error),
        }
    }

    /// Write once through the direction watch as a pausable step.
    fn write_pausable(&mut self, buffer: &[u8]) -> PausableStepOutcome {
        let pipe_handle = get_pipe_handle(&self.stream);
        let watch = std::sync::Arc::clone(&self.pipe_watch);
        let buffer_pointer = buffer.as_ptr() as *mut u8;
        let outcome = watch.run_pausable_pipe_step(
            || {
                run_pausable_overlapped_step(
                    pipe_handle,
                    false,
                    buffer_pointer,
                    buffer.len(),
                    &watch,
                )
            },
            || {
                PausablePipeStepOutcome::Failed(
                    build_write_direction_closed_error()
                        .expect_err("the closed write outcome is an error"),
                )
            },
        );
        match outcome {
            Ok(PausablePipeStepOutcome::Completed(byte_count)) => {
                PausableStepOutcome::Completed(byte_count)
            }
            Ok(PausablePipeStepOutcome::MovedBeforePause(byte_count)) => {
                PausableStepOutcome::MovedBeforePause(byte_count)
            }
            Ok(PausablePipeStepOutcome::PausedWhileWaiting) => {
                PausableStepOutcome::PausedWhileWaiting
            }
            Ok(PausablePipeStepOutcome::Failed(step_error)) => {
                PausableStepOutcome::Failed(step_error)
            }
            Err(record_error) => PausableStepOutcome::Failed(record_error),
        }
    }
}

/// Run one overlapped read or write on `pipe_handle` to completion or to a
/// pause cancel, and report the bytes its overlapped result carries. The
/// step returns only after the operation itself finished: a wait that a
/// cancel request wakes while the operation still runs waits again. A
/// read of a pipe whose other end closed reports the bytes it moved as
/// `Completed`, `0` at the end of input. Windows only. `buffer_pointer` must stay valid for the call, which the
/// caller's buffer does.
#[cfg(windows)]
fn run_pausable_overlapped_step(
    pipe_handle: PipeHandle,
    is_read: bool,
    buffer_pointer: *mut u8,
    buffer_byte_count: usize,
    watch: &PipeDirectionWatch,
) -> PausablePipeStepOutcome {
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, WAIT_FAILED,
    };
    use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObjectEx};
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    // SAFETY: `CreateEventW` accepts NULL security attributes and a NULL name.
    let completion_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if completion_event.is_null() {
        return PausablePipeStepOutcome::Failed(io::Error::last_os_error());
    }
    // SAFETY: `CreateEventW` succeeded, so the handle is open and owned by
    // nothing else; it closes when the guard drops, after the operation.
    let completion_event = unsafe { OwnedHandle::from_raw_handle(completion_event) };
    // SAFETY: an all-zero `OVERLAPPED` is valid.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = completion_event.as_raw_handle();
    let requested_byte_count = u32::try_from(buffer_byte_count).unwrap_or(u32::MAX);
    // SAFETY: the pipe handle is open, the buffer pointer and length name
    // the caller's live buffer, and `overlapped` lives for the call.
    let start_result = unsafe {
        if is_read {
            ReadFile(
                pipe_handle.0,
                buffer_pointer,
                requested_byte_count,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        } else {
            WriteFile(
                pipe_handle.0,
                buffer_pointer,
                requested_byte_count,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        }
    };
    if start_result == 0 {
        let start_error = io::Error::last_os_error();
        if is_read && start_error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
            return PausablePipeStepOutcome::Completed(0);
        }
        if start_error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return PausablePipeStepOutcome::Failed(start_error);
        }
    }
    loop {
        // SAFETY: the completion event is open, and the alertable wait is
        // what lets a queued pause cancel run on this thread.
        let wait_outcome =
            unsafe { WaitForSingleObjectEx(completion_event.as_raw_handle(), u32::MAX, 1) };
        if wait_outcome == WAIT_FAILED {
            return PausablePipeStepOutcome::Failed(io::Error::last_os_error());
        }
        let mut transferred_byte_count: u32 = 0;
        // SAFETY: the pipe handle is open, `overlapped` was the operation's
        // own structure and lives for the call, and the count place is
        // writable. A completed-nowait call reads the result the
        // completion (or its cancel) left in it.
        let is_finished = unsafe {
            GetOverlappedResult(pipe_handle.0, &overlapped, &mut transferred_byte_count, 0)
        };
        if is_finished != 0 {
            return PausablePipeStepOutcome::Completed(transferred_byte_count as usize);
        }
        let step_error = io::Error::last_os_error();
        let step_error_code = step_error.raw_os_error();
        if step_error_code == Some(ERROR_IO_INCOMPLETE as i32)
            || step_error_code == Some(ERROR_IO_PENDING as i32)
        {
            continue;
        }
        if is_read && step_error_code == Some(ERROR_BROKEN_PIPE as i32) {
            return PausablePipeStepOutcome::Completed(transferred_byte_count as usize);
        }
        if watch.is_direction_paused() {
            if transferred_byte_count > 0 {
                return PausablePipeStepOutcome::MovedBeforePause(transferred_byte_count as usize);
            }
            return PausablePipeStepOutcome::PausedWhileWaiting;
        }
        return PausablePipeStepOutcome::Failed(step_error);
    }
}
