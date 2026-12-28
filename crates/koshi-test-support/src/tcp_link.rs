//! Framed link halves over one end of a TCP stream.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use koshi_ipc::forward_stream::StreamSocket;
use koshi_ipc::transport::{
    build_frame_halves, compute_step_deadline, Deadlined, FrameReader, FrameWriter,
};

/// One TCP half. A deadline or an idle timeout limits each read and write.
struct TcpLinkHalf {
    socket: StreamSocket,
    deadline: Option<Instant>,
    idle_timeout: Option<Duration>,
}

impl TcpLinkHalf {
    /// A half over a clone of `stream`, with no deadline and no idle timeout.
    fn from_tcp_stream(stream: &TcpStream) -> TcpLinkHalf {
        let cloned_stream = stream.try_clone().expect("clone the stream");
        TcpLinkHalf {
            socket: StreamSocket::from_tcp_stream(cloned_stream),
            deadline: None,
            idle_timeout: None,
        }
    }

    /// Give the stream's writes the time left until the half's limit.
    fn update_write_timeout(&self) {
        let write_timeout =
            compute_step_deadline(self.deadline, self.idle_timeout).map(|step_deadline| {
                step_deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1))
            });
        if let StreamSocket::Tcp(stream) = &self.socket {
            let _ = stream.set_write_timeout(write_timeout);
        }
    }
}

impl Read for TcpLinkHalf {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match compute_step_deadline(self.deadline, self.idle_timeout) {
            Some(step_deadline) => self.socket.read_before(buffer, step_deadline),
            None => {
                self.socket.clear_read_timeout()?;
                self.socket.read(buffer)
            }
        }
    }
}

impl Write for TcpLinkHalf {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

impl Deadlined for TcpLinkHalf {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
        self.update_write_timeout();
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        self.idle_timeout = idle_timeout;
        self.update_write_timeout();
    }
}

/// Framed halves over two clones of `stream`.
///
/// # Panics
/// When `stream` cannot be cloned.
pub fn build_tcp_link_halves(stream: &TcpStream) -> (FrameReader, FrameWriter) {
    build_frame_halves(
        Box::new(TcpLinkHalf::from_tcp_stream(stream)),
        Box::new(TcpLinkHalf::from_tcp_stream(stream)),
    )
}
