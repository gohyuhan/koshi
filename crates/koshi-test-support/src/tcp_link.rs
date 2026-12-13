//! Framed link halves over one end of a TCP stream.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use koshi_ipc::transport::{build_frame_halves, Deadlined, FrameReader, FrameWriter};

/// One TCP half. A deadline or an idle timeout sets the stream's read and
/// write timeouts.
struct TcpLinkHalf {
    stream: TcpStream,
}

impl Read for TcpLinkHalf {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }
}

impl Write for TcpLinkHalf {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Deadlined for TcpLinkHalf {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        let timeout_duration = deadline.map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        let _ = self.stream.set_read_timeout(timeout_duration);
        let _ = self.stream.set_write_timeout(timeout_duration);
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        let _ = self.stream.set_read_timeout(idle_timeout);
        let _ = self.stream.set_write_timeout(idle_timeout);
    }
}

/// Framed halves over two clones of `stream`.
///
/// # Panics
/// When `stream` cannot be cloned.
pub fn build_tcp_link_halves(stream: &TcpStream) -> (FrameReader, FrameWriter) {
    build_frame_halves(
        Box::new(TcpLinkHalf {
            stream: stream.try_clone().expect("clone the reader half"),
        }),
        Box::new(TcpLinkHalf {
            stream: stream.try_clone().expect("clone the writer half"),
        }),
    )
}
