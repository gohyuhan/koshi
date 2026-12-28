//! A stream socket whose every read ends within a set time.

use std::io::{self, Read, Write};
use std::ops::Deref;
use std::time::{Duration, Instant};

use koshi_ipc::forward_stream::StreamSocket;

/// A TCP or Unix [`StreamSocket`] whose every read ends within
/// `read_timeout`: a read that gets no byte in that time fails with a timeout
/// ([`koshi_ipc::transport::is_io_timeout`]). A write has no limit.
#[derive(Debug)]
pub struct TimedStreamSocket {
    socket: StreamSocket,
    read_timeout: Duration,
}

impl TimedStreamSocket {
    /// Give every read of `socket` at most `read_timeout`.
    #[must_use]
    pub fn from_stream_socket(socket: StreamSocket, read_timeout: Duration) -> TimedStreamSocket {
        TimedStreamSocket {
            socket,
            read_timeout,
        }
    }
}

impl Deref for TimedStreamSocket {
    type Target = StreamSocket;

    fn deref(&self) -> &StreamSocket {
        &self.socket
    }
}

impl Read for TimedStreamSocket {
    fn read(&mut self, read_bytes: &mut [u8]) -> io::Result<usize> {
        self.socket
            .read_before(read_bytes, Instant::now() + self.read_timeout)
    }
}

impl Write for TimedStreamSocket {
    fn write(&mut self, write_bytes: &[u8]) -> io::Result<usize> {
        self.socket.write(write_bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
