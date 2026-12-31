//! The TLS stream a remote client and the machine serving it talk over.
//!
//! One [`rustls::Connection`] holds the encryption state of one stream. Both
//! halves of a split stream share it behind a mutex; one thread reads
//! plaintext while another writes plaintext.
//! [`split_tls_stream`](crate::tls::split_tls_stream) makes that pair, and
//! [`transport::build_frame_halves`](crate::transport::build_frame_halves) puts koshi's
//! frame shape on it.
//!
//! Both sides speak TLS 1.3 only. The dialling side does not use a
//! certificate authority. A dial names the fingerprint of the certificate
//! the server must present — its sha256, 64 lowercase hex characters — and a
//! server that presents another certificate ends the handshake. One dial can
//! name none: the one that asks a Tailscale device for an invite and sends no
//! secret ([`request_invite_collect`](crate::remote_wire::request_invite_collect)).
//! A user reads
//! and types a fingerprint as `sha256:` followed by those characters,
//! [`format_certificate_fingerprint`](crate::tls::format_certificate_fingerprint)'s
//! form.
//! [`FingerprintVerifier`](crate::tls::FingerprintVerifier) holds that rule
//! and still checks the server's handshake signature: the proof that the
//! server holds the private key of the certificate it presented.
//!
//! [`connect_first_tls_stream`](crate::tls::connect_first_tls_stream) dials a
//! server at one or more addresses, and hands back the stream to the first
//! address whose certificate passed the check. It takes one timeout and turns it
//! into one deadline. The connect and the whole
//! handshake finish inside it, whatever pace the server sends its bytes at. The
//! two halves come back carrying that same deadline; the opening exchange the
//! caller makes finishes inside it too. Numeric addresses skip the lookup. The
//! caller waits for a system name lookup only until that same deadline.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
#[cfg(windows)]
use windows_sys::Win32::Foundation::HANDLE;
#[cfg(windows)]
use windows_sys::Win32::System::IO::CancelIoEx;

use crate::error::{IpcError, ServerAddressFailure};
use crate::remote_servers::MAX_SERVER_ADDRESS_COUNT;
use crate::transfer::TransferStop;
use crate::transport::{
    compute_remaining_duration_until, compute_step_deadline, connect_first_reachable_address,
    is_io_timeout, is_peer_gone_error, run_staggered_attempts, CONNECTION_ATTEMPT_DELAY_DURATION,
};

/// How many raw bytes [`TlsReader`] takes off the socket in one read.
const TLS_READ_BUFFER_BYTE_COUNT: usize = 16 * 1024;

/// Set one of `socket`'s two timeouts, the one `set_socket_timeout` sets
/// ([`TcpStream::set_read_timeout`] or [`TcpStream::set_write_timeout`]), to
/// the time left until `deadline`. The other timeout stays as it is. `None`
/// returns at once and leaves both timeouts as they are.
///
/// The handshake sets the write timeout before each of its writes. On
/// Windows, each handshake read and each read and write of a split stream sets
/// one too. Each call reads the time left again.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time` when
/// less than 1 ms is left. [`io::ErrorKind::NotConnected`] with the text `the
/// socket can neither read nor write any more` when setting the timeout fails
/// with [`io::ErrorKind::InvalidInput`]: macOS refuses a timeout with `EINVAL`
/// on a socket shut both ways, as a reset from the peer leaves it. Otherwise
/// the failure of setting the timeout.
fn set_socket_timeout_until(
    socket: &TcpStream,
    deadline: Option<Instant>,
    set_socket_timeout: fn(&TcpStream, Option<Duration>) -> io::Result<()>,
) -> io::Result<()> {
    let Some(deadline) = deadline else {
        return Ok(());
    };
    set_socket_timeout(socket, Some(compute_remaining_duration_until(deadline)?)).map_err(
        |timeout_error| {
            if timeout_error.kind() == io::ErrorKind::InvalidInput {
                return io::Error::new(
                    io::ErrorKind::NotConnected,
                    "the socket can neither read nor write any more",
                );
            }
            timeout_error
        },
    )
}

/// Decrypt the bytes `tls_connection` has taken and queue whatever it answers with.
///
/// # Errors
/// [`io::ErrorKind::InvalidData`], carrying rustls's own words, when the
/// bytes do not decrypt.
fn decrypt_pending_tls_records(tls_connection: &mut rustls::Connection) -> io::Result<()> {
    tls_connection
        .process_new_packets()
        .map(|_| ())
        .map_err(|decryption_error| {
            io::Error::new(io::ErrorKind::InvalidData, decryption_error.to_string())
        })
}

/// Split a TLS stream into its reading and its writing half.
///
/// The writing half keeps `socket`, and the reading half gets its own handle
/// on the same socket from [`TcpStream::try_clone`]. Both halves share one
/// [`rustls::Connection`] behind a mutex, and neither half holds the mutex
/// during a socket call: one half blocking on the socket does not stop the
/// other.
///
/// Only the writing half puts bytes on the socket. The records the reading
/// half's decryption queues, such as the answer to a TLS 1.3 key update, go
/// out at the start of the writing half's next write, ahead of its own
/// plaintext.
///
/// Each socket call of a half with a deadline or an idle timeout gets the
/// time left until the instant [`compute_step_deadline`] gives when it
/// starts. The limits of one half never limit the other half's socket calls.
///
/// On Unix the split makes `socket` non-blocking, and both handles share that
/// mode with every other handle on the socket. Each socket call waits with
/// `poll` (`wait_for_socket_ready`) and takes or puts only the bytes
/// that are ready. A half with neither limit waits for as long as it takes.
/// The socket timeouts play no part.
///
/// On Windows the socket stays blocking. The reading half sets only the read
/// timeout of its own handle, and the writing half only the write timeout of
/// its own handle, before each socket call. A half with neither limit sets
/// nothing, and its socket calls run under the timeout its own handle
/// carries. Both handles start with the timeouts `socket` carries at the
/// split, such as the ones [`run_tls_handshake`] left on it, and a timeout
/// set through one handle does not reach the other.
///
/// Neither half starts with a deadline or an idle timeout.
///
/// # Errors
/// Returns the failure of making `socket` non-blocking on Unix, or of
/// duplicating the socket handle.
pub fn split_tls_stream(
    tls_connection: rustls::Connection,
    socket: TcpStream,
) -> io::Result<(TlsReader, TlsWriter)> {
    #[cfg(unix)]
    socket.set_nonblocking(true)?;
    let read_socket = socket.try_clone()?;
    let shared_connection = Arc::new(Mutex::new(tls_connection));
    Ok((
        TlsReader {
            tls_connection: Arc::clone(&shared_connection),
            socket: read_socket,
            deadline: None,
            idle_timeout: None,
            encrypted_read_buffer: Box::new([0u8; TLS_READ_BUFFER_BYTE_COUNT]),
            encrypted_bytes_consumed: 0,
            encrypted_byte_count: 0,
        },
        TlsWriter {
            tls_connection: shared_connection,
            socket,
            deadline: None,
            idle_timeout: None,
            unsent_encrypted_bytes: Vec::new(),
            written_byte_count: Arc::default(),
        },
    ))
}

/// The reading half of a TLS stream: plaintext out of the encrypted bytes the
/// peer sends.
pub struct TlsReader {
    /// The encryption state, shared with the writing half.
    tls_connection: Arc<Mutex<rustls::Connection>>,
    /// This half's own handle on the socket.
    socket: TcpStream,
    /// When every read this half has left must be finished by, or `None` to
    /// block for as long as it takes.
    deadline: Option<Instant>,
    /// The longest one socket read waits for a byte, or `None` for no limit.
    idle_timeout: Option<Duration>,
    /// The buffer each socket read lands in before decryption, allocated once
    /// for the half's lifetime.
    encrypted_read_buffer: Box<[u8; TLS_READ_BUFFER_BYTE_COUNT]>,
    /// How many of `encrypted_read_buffer`'s first `encrypted_byte_count` bytes the decryption
    /// state has taken so far. The bytes between `encrypted_bytes_consumed` and
    /// `encrypted_byte_count` are handed to it before the socket is read again.
    encrypted_bytes_consumed: usize,
    /// How many bytes of `encrypted_read_buffer` the last socket read filled.
    encrypted_byte_count: usize,
}

impl fmt::Debug for TlsReader {
    /// Writes the socket, the deadline and the idle timeout, and none of the
    /// read buffer's bytes.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TlsReader")
            .field("socket", &self.socket)
            .field("deadline", &self.deadline)
            .field("idle_timeout", &self.idle_timeout)
            .finish_non_exhaustive()
    }
}

impl TlsReader {
    /// A new handle on this half's socket.
    ///
    /// # Errors
    /// The failure of duplicating the socket handle.
    pub fn try_clone_socket(&self) -> io::Result<TcpStream> {
        self.socket.try_clone()
    }

    /// The address of this machine that the connection leaves from.
    ///
    /// # Errors
    /// The system's failure, such as a socket the peer already reset.
    pub fn get_local_address(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Give this half a deadline, or `None` to take its deadline away.
    ///
    /// Every socket read this half makes ends by `deadline`, however many
    /// reads it takes to produce one helping of plaintext. `None` clears the
    /// read timeout on this half's handle, and a failure to clear it is
    /// ignored; a read after it with no idle timeout blocks for as long as it
    /// takes.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        #[cfg(windows)]
        if deadline.is_none() {
            let _ = self.socket.set_read_timeout(None);
        }
        self.deadline = deadline;
    }

    /// Give each socket read this half makes at most `idle_timeout` to get a
    /// byte, or `None` to take the idle timeout away. One read that takes many
    /// socket reads to produce plaintext gives each socket read its own
    /// `idle_timeout`, and the deadline still applies to each one. `None`
    /// clears the read timeout on this half's handle, and a failure to clear
    /// it is ignored; a read after it with no deadline blocks for as long as
    /// it takes. A zero `idle_timeout` ends every socket read before it
    /// starts.
    ///
    /// Example: with a 1-second idle timeout, a TLS record whose bytes arrive
    /// 200 ms apart over 2 seconds is read whole, and a peer that sends
    /// nothing for 1 second ends the read.
    pub fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        #[cfg(windows)]
        if idle_timeout.is_none() {
            let _ = self.socket.set_read_timeout(None);
        }
        self.idle_timeout = idle_timeout;
    }
}

impl Read for TlsReader {
    /// Fill `plaintext_buffer` with plaintext, reading and decrypting as much of the
    /// socket as it takes to produce some. An empty `plaintext_buffer` is `Ok(0)` at
    /// once.
    ///
    /// The peer closing the stream cleanly reads as end of stream, `Ok(0)`,
    /// on this read and every read after it. A peer that drops the socket
    /// without closing the stream is [`io::ErrorKind::UnexpectedEof`], again
    /// on every read after it, and bytes that do not decrypt are
    /// [`io::ErrorKind::InvalidData`]. A socket that can neither read nor write
    /// any more, as macOS leaves one after a reset, is
    /// [`io::ErrorKind::NotConnected`].
    ///
    /// With a deadline or an idle timeout set, each socket read is given the
    /// time left until the instant [`compute_step_deadline`] gives when that
    /// socket read starts (`read_socket_bytes_before`). No time left before a
    /// socket read ends the read with [`io::ErrorKind::TimedOut`]; that instant
    /// passing during a socket read ends it with a timeout error that
    /// [`is_io_timeout`] recognises on every platform.
    ///
    /// The read writes nothing to the socket. The mutex is held while bytes are
    /// handed to the decryption state, never during the socket read.
    fn read(&mut self, plaintext_buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            {
                let mut tls_connection = self.tls_connection.lock().expect("tls connection");
                match tls_connection.reader().read(plaintext_buffer) {
                    Ok(plaintext_byte_count) => return Ok(plaintext_byte_count),
                    Err(read_error) if read_error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(read_error) => return Err(read_error),
                }
            }
            // Bytes already off the socket are decrypted before it is read
            // again. `read_tls` takes as many of them as its own buffer has
            // room for and reports how many; the rest wait for the next pass.
            if self.encrypted_bytes_consumed < self.encrypted_byte_count {
                let mut tls_connection = self.tls_connection.lock().expect("tls connection");
                let mut unprocessed_encrypted_bytes = &self.encrypted_read_buffer
                    [self.encrypted_bytes_consumed..self.encrypted_byte_count];
                self.encrypted_bytes_consumed +=
                    tls_connection.read_tls(&mut unprocessed_encrypted_bytes)?;
                decrypt_pending_tls_records(&mut tls_connection)?;
                continue;
            }
            // No lock is held during the socket read; the writing half keeps
            // working while this half waits.
            self.encrypted_byte_count = read_socket_bytes_before(
                &self.socket,
                &mut self.encrypted_read_buffer[..],
                compute_step_deadline(self.deadline, self.idle_timeout),
            )?;
            self.encrypted_bytes_consumed = 0;
            if self.encrypted_byte_count == 0 {
                // End of stream: the empty read is handed to the decryption
                // state. The plaintext read above then reports a clean close
                // as `Ok(0)` and a cut stream as `UnexpectedEof`.
                let mut tls_connection = self.tls_connection.lock().expect("tls connection");
                tls_connection.read_tls(&mut io::empty())?;
                decrypt_pending_tls_records(&mut tls_connection)?;
            }
        }
    }
}

/// The writing half of a TLS stream: plaintext in, encrypted bytes onto the
/// socket.
#[derive(Debug)]
pub struct TlsWriter {
    /// The encryption state, shared with the reading half.
    tls_connection: Arc<Mutex<rustls::Connection>>,
    /// This half's own handle on the socket.
    socket: TcpStream,
    /// When every write this half has left must be finished by, or `None` to
    /// block for as long as it takes.
    deadline: Option<Instant>,
    /// The longest one socket write waits for the socket to take a byte, or
    /// `None` for no limit.
    idle_timeout: Option<Duration>,
    /// Encrypted bytes taken out of `tls_connection` and not yet on the socket.
    /// Empty except after a socket write that failed or ran out of time.
    unsent_encrypted_bytes: Vec<u8>,
    /// The bytes that the socket took from this half.
    written_byte_count: Arc<AtomicU64>,
}

/// How many of the bytes written to a socket the peer acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentByteCounts {
    /// The bytes that the socket took.
    pub written_byte_count: u64,
    /// The bytes of them that the peer's TCP acknowledged.
    pub acknowledged_byte_count: u64,
}

/// A second handle on the socket of a [`TlsWriter`], which reads how much the
/// peer acknowledged and shuts the socket down.
#[derive(Debug)]
pub struct SendQueueWatch {
    socket: TcpStream,
    written_byte_count: Arc<AtomicU64>,
}

impl SendQueueWatch {
    /// The written and acknowledged byte counts. `None` when the system does
    /// not give the unacknowledged byte count of the socket.
    #[must_use]
    pub fn read_sent_byte_counts(&self) -> Option<SentByteCounts> {
        let written_byte_count = self.written_byte_count.load(Ordering::SeqCst);
        let unacknowledged_byte_count = read_unacknowledged_byte_count(&self.socket)?;
        Some(SentByteCounts {
            written_byte_count,
            acknowledged_byte_count: written_byte_count.saturating_sub(unacknowledged_byte_count),
        })
    }

    /// Shut the socket down in both directions. A read or a write that waits
    /// on it ends.
    pub fn shut_down(&self) {
        shut_down_tcp_stream(&self.socket);
    }
}

/// The bytes of `socket`'s send queue that the peer has not acknowledged, the
/// bytes not sent yet included: `SIOCOUTQ` on Linux, `SO_NWRITE` on macOS.
/// `None` on every other system and when the call fails.
fn read_unacknowledged_byte_count(socket: &TcpStream) -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut queued_byte_count: libc::c_int = 0;
        // SAFETY: `SIOCOUTQ`, the number of `TIOCOUTQ`, writes one `c_int` into
        // `queued_byte_count`, and `socket` is borrowed, so its descriptor is
        // open.
        #[cfg(target_os = "linux")]
        let call_result = unsafe {
            libc::ioctl(
                socket.as_raw_fd(),
                libc::TIOCOUTQ,
                std::ptr::addr_of_mut!(queued_byte_count),
            )
        };
        // SAFETY: the option value and its length name `queued_byte_count` and
        // `value_length`, which live for the call, and `socket` is borrowed.
        #[cfg(target_os = "macos")]
        let call_result = unsafe {
            let mut value_length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NWRITE,
                std::ptr::addr_of_mut!(queued_byte_count).cast(),
                &mut value_length,
            )
        };
        if call_result != 0 {
            return None;
        }
        u64::try_from(queued_byte_count).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = socket;
        None
    }
}

impl TlsWriter {
    /// Give this half a deadline, or `None` to take its deadline away.
    ///
    /// Every socket write this half makes ends by `deadline`, however many
    /// writes it takes to put one helping of plaintext on the socket. A write
    /// after `None` with no idle timeout blocks for as long as it takes. On
    /// Windows, `None` also clears the write timeout on this half's handle, and
    /// a failure to clear it is ignored.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        #[cfg(windows)]
        if deadline.is_none() {
            let _ = self.socket.set_write_timeout(None);
        }
        self.deadline = deadline;
    }

    /// Give each socket write this half makes at most `idle_timeout` for the
    /// socket to take a byte, or `None` to take the idle timeout away. One
    /// write that takes many socket writes to put its records on the socket
    /// gives each socket write its own `idle_timeout`, and the deadline still
    /// applies to each one. A write after `None` with no deadline blocks for
    /// as long as it takes. On Windows, `None` also clears the write timeout
    /// on this half's handle, and a failure to clear it is ignored. A zero
    /// `idle_timeout` ends every socket write before it starts.
    ///
    /// Example: with a 1-second idle timeout, 64 KiB that the peer takes 4 KiB
    /// every 200 ms goes out whole, and a peer that takes no byte for 1 second
    /// ends the write 1 second after the last byte it took.
    pub fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        #[cfg(windows)]
        if idle_timeout.is_none() {
            let _ = self.socket.set_write_timeout(None);
        }
        self.idle_timeout = idle_timeout;
    }
}

impl Write for TlsWriter {
    /// Encrypt the first part of `plaintext_bytes` and put it on the socket. Returns
    /// how many bytes it took: at most 64 KiB per call, the send buffer limit
    /// rustls applies to one plaintext write. `write_all` delivers the rest.
    ///
    /// Steps, in order:
    ///
    /// 1. Put on the socket the encrypted bytes an earlier write left unsent.
    /// 2. Under the mutex, hand the plaintext to rustls and take every record
    ///    it has queued: records the reading half queued first, then this
    ///    plaintext's.
    /// 3. Put those records on the socket, outside the mutex.
    ///
    /// Encrypted bytes a socket write did not take stay in this half for step 1
    /// of the next write. The plaintext a failed write handed to rustls stays
    /// taken: its records go out on the next write.
    ///
    /// With a deadline or an idle timeout set, each socket write is given the
    /// time left until the instant [`compute_step_deadline`] gives when that
    /// socket write starts (`send_socket_bytes_before`). No time left before
    /// a socket write ends the call with [`io::ErrorKind::TimedOut`]; that
    /// instant passing during one ends it with a timeout error that
    /// [`is_io_timeout`] recognises on every platform.
    fn write(&mut self, plaintext_bytes: &[u8]) -> io::Result<usize> {
        self.send_unsent_encrypted_bytes()?;
        let written_plaintext_byte_count = {
            let mut tls_connection = self.tls_connection.lock().expect("tls connection");
            let written_plaintext_byte_count = tls_connection.writer().write(plaintext_bytes)?;
            while tls_connection.wants_write() {
                tls_connection.write_tls(&mut self.unsent_encrypted_bytes)?;
            }
            written_plaintext_byte_count
        };
        self.send_unsent_encrypted_bytes()?;
        Ok(written_plaintext_byte_count)
    }

    /// Does nothing: [`write`](Self::write) already put every encrypted byte
    /// on the socket.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TlsWriter {
    /// Put `unsent_encrypted_bytes` on the socket, front first, and remove each
    /// byte the socket takes. Each socket write is given the time left until
    /// the instant [`compute_step_deadline`] gives when it starts, right after
    /// the socket took the bytes before it (`send_socket_bytes_before`); with
    /// no deadline and no idle timeout it blocks for as long as it takes.
    ///
    /// # Errors
    /// [`io::ErrorKind::TimedOut`] when no time is left before a write or the
    /// socket takes no byte in time, [`io::ErrorKind::NotConnected`] when the
    /// socket can neither read nor write any more,
    /// [`io::ErrorKind::WriteZero`] when the socket takes no byte, and
    /// otherwise the socket write's own failure. The bytes not taken stay.
    fn send_unsent_encrypted_bytes(&mut self) -> io::Result<()> {
        while !self.unsent_encrypted_bytes.is_empty() {
            let sent_byte_count = send_socket_bytes_before(
                &self.socket,
                &self.unsent_encrypted_bytes,
                compute_step_deadline(self.deadline, self.idle_timeout),
            )?;
            if sent_byte_count == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            self.unsent_encrypted_bytes.drain(..sent_byte_count);
            self.written_byte_count
                .fetch_add(sent_byte_count as u64, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// Wait until `socket` is ready for `poll_events`, `POLLIN` or `POLLOUT`, or
/// until `wait_deadline`; `None` waits for as long as it takes. A peer that
/// closed or reset the connection makes the socket ready: the read or write
/// after the wait reports it. A wait that a signal interrupts starts again
/// under the same `wait_deadline`.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time`
/// when the socket is not ready until less than 1 ms is left before
/// `wait_deadline`, and otherwise the failure of `poll`.
#[cfg(unix)]
fn wait_for_socket_ready(
    socket: &impl AsFd,
    poll_events: libc::c_short,
    wait_deadline: Option<Instant>,
) -> io::Result<()> {
    loop {
        let poll_timeout_ms = match wait_deadline {
            None => -1,
            Some(wait_deadline) => {
                let remaining_duration = compute_remaining_duration_until(wait_deadline)?;
                libc::c_int::try_from(remaining_duration.as_micros().div_ceil(1_000))
                    .unwrap_or(libc::c_int::MAX)
            }
        };
        let mut socket_poll = libc::pollfd {
            fd: socket.as_fd().as_raw_fd(),
            events: poll_events,
            revents: 0,
        };
        // SAFETY: `socket_poll` is one valid `pollfd` that lives through the
        // call, and `socket` is borrowed, so its descriptor is open.
        let ready_socket_count = unsafe { libc::poll(&mut socket_poll, 1, poll_timeout_ms) };
        if ready_socket_count > 0 {
            return Ok(());
        }
        if ready_socket_count < 0 {
            let poll_error = io::Error::last_os_error();
            if poll_error.kind() != io::ErrorKind::Interrupted {
                return Err(poll_error);
            }
        }
    }
}

/// Read what `socket` holds into `socket_read_bytes`, giving the socket until
/// `read_deadline` to hold a byte, or as long as it takes with `None`.
/// Returns how many bytes it read: `0` at the end of the stream.
///
/// On Unix each read takes only the bytes that are there (`MSG_DONTWAIT`),
/// on a blocking and on a non-blocking socket. A read that finds none waits
/// in `poll` (`wait_for_socket_ready`), then reads again under the same
/// `read_deadline`. The socket's own read timeout plays no part. On Windows
/// the read timeout of `socket` is set to the time left until
/// `read_deadline` first ([`set_socket_timeout_until`]); `None` leaves it as
/// it is.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] with the text `this step ran out of time`
/// when less than 1 ms is left before `read_deadline`, also with bytes
/// waiting on the socket; on Windows, the socket's own timeout error when
/// `read_deadline` passes during the read. Otherwise the read's own failure.
pub(crate) fn read_socket_bytes_before(
    #[cfg(unix)] socket: &impl AsFd,
    #[cfg(windows)] mut socket: &TcpStream,
    socket_read_bytes: &mut [u8],
    read_deadline: Option<Instant>,
) -> io::Result<usize> {
    #[cfg(unix)]
    loop {
        if let Some(read_deadline) = read_deadline {
            compute_remaining_duration_until(read_deadline)?;
        }
        // SAFETY: the pointer and the length name `socket_read_bytes`, which
        // is borrowed for the call, and `socket` is borrowed, so its
        // descriptor is open.
        let read_byte_count = unsafe {
            libc::recv(
                socket.as_fd().as_raw_fd(),
                socket_read_bytes.as_mut_ptr().cast(),
                socket_read_bytes.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if let Ok(read_byte_count) = usize::try_from(read_byte_count) {
            return Ok(read_byte_count);
        }
        let read_error = io::Error::last_os_error();
        match read_error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                wait_for_socket_ready(socket, libc::POLLIN, read_deadline)?;
            }
            _ => return Err(read_error),
        }
    }
    #[cfg(windows)]
    {
        set_socket_timeout_until(socket, read_deadline, TcpStream::set_read_timeout)?;
        socket.read(socket_read_bytes)
    }
}

/// Reads a borrowed socket. Each read waits for a byte or the end of the
/// stream for as long as it takes, as `read_socket_bytes_before` states for
/// no deadline. A shutdown of either end of the socket ends the wait. Unix
/// only.
#[cfg(unix)]
#[derive(Debug)]
pub struct PolledSocketReader<'socket, Socket>(pub &'socket Socket);

#[cfg(unix)]
impl<Socket: AsFd> Read for PolledSocketReader<'_, Socket> {
    fn read(&mut self, socket_read_bytes: &mut [u8]) -> io::Result<usize> {
        read_socket_bytes_before(self.0, socket_read_bytes, None)
    }
}

/// Put the front of `socket_write_bytes` on `socket` and return how many
/// bytes it took, giving the socket until `send_deadline` to take a byte, or
/// as long as it takes with `None`.
///
/// On Unix the socket is non-blocking ([`split_tls_stream`]): `poll` waits
/// for room (`wait_for_socket_ready`), and the write puts as many bytes on
/// the socket as it has room for and returns at once. A write that finds no
/// room after all waits again under the same `send_deadline`.
///
/// On Windows the write timeout of `socket` is set to the time left until
/// `send_deadline` first ([`set_socket_timeout_until`]); `None` leaves it as
/// it is. A write that runs out of time shuts the connection down both ways
/// ([`shut_down_tcp_stream`]) before it returns: Windows leaves a socket
/// whose send timed out in a state no later call may rely on. The reading
/// half's next read then returns the end of the stream or an error.
///
/// Example: a peer that stops reading takes the bytes its socket buffers have
/// room for at once. On Unix the write after that ends when `send_deadline`
/// passes, one idle timeout after those bytes.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] when less than 1 ms is left before
/// `send_deadline` or the socket has no room before it; on Windows, the
/// socket's own timeout error when `send_deadline` passes during the write.
/// Otherwise the write's own failure, such as
/// [`io::ErrorKind::BrokenPipe`] for a socket whose write direction is shut.
pub(crate) fn send_socket_bytes_before(
    #[cfg(unix)] mut socket_writer: impl Write + AsFd,
    #[cfg(windows)] socket: &TcpStream,
    socket_write_bytes: &[u8],
    send_deadline: Option<Instant>,
) -> io::Result<usize> {
    #[cfg(windows)]
    let mut socket_writer = socket;
    #[cfg(unix)]
    loop {
        wait_for_socket_ready(&socket_writer, libc::POLLOUT, send_deadline)?;
        match socket_writer.write(socket_write_bytes) {
            Err(write_error)
                if matches!(
                    write_error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            write_result => return write_result,
        }
    }
    #[cfg(windows)]
    {
        set_socket_timeout_until(socket, send_deadline, TcpStream::set_write_timeout)?;
        socket_writer
            .write(socket_write_bytes)
            .inspect_err(|write_error| {
                if is_io_timeout(write_error) {
                    shut_down_tcp_stream(socket);
                }
            })
    }
}

/// Wait until `tcp_stream` holds a byte to read, reaches the end of its
/// stream, or fails, for as long as it takes. No byte is taken off the
/// socket. On Unix `poll` waits (`wait_for_socket_ready`); on Windows a
/// `peek` with no read timeout does.
///
/// # Errors
/// The failure of `poll`, or of clearing the read timeout or the `peek` on
/// Windows.
pub fn wait_for_socket_byte(tcp_stream: &TcpStream) -> io::Result<()> {
    #[cfg(unix)]
    {
        wait_for_socket_ready(tcp_stream, libc::POLLIN, None)
    }
    #[cfg(windows)]
    {
        tcp_stream.set_read_timeout(None)?;
        tcp_stream.peek(&mut [0u8; 1]).map(|_| ())
    }
}

impl crate::transport::Deadlined for TlsReader {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        TlsReader::set_deadline(self, deadline);
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        TlsReader::set_idle_timeout(self, idle_timeout);
    }
}

impl crate::transport::Deadlined for TlsWriter {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        TlsWriter::set_deadline(self, deadline);
    }

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        TlsWriter::set_idle_timeout(self, idle_timeout);
    }

    fn watch_send_queue(&self) -> Option<SendQueueWatch> {
        Some(SendQueueWatch {
            socket: self.socket.try_clone().ok()?,
            written_byte_count: Arc::clone(&self.written_byte_count),
        })
    }
}

/// A socket that gives every read and write the time left until one deadline.
///
/// The handshake hands this to rustls in place of the socket. rustls reads
/// and writes it many times inside one call; each of those reads and writes
/// is given the time left when it starts.
struct BoundedSocket<'a> {
    /// The socket the reads and writes go to.
    socket: &'a mut TcpStream,
    /// When every read and write must be finished by.
    deadline: Instant,
}

impl Read for BoundedSocket<'_> {
    fn read(&mut self, encrypted_buffer: &mut [u8]) -> io::Result<usize> {
        read_socket_bytes_before(&*self.socket, encrypted_buffer, Some(self.deadline))
    }
}

impl Write for BoundedSocket<'_> {
    fn write(&mut self, socket_write_bytes: &[u8]) -> io::Result<usize> {
        set_socket_timeout_until(
            self.socket,
            Some(self.deadline),
            TcpStream::set_write_timeout,
        )?;
        self.socket.write(socket_write_bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// Run the TLS handshake on `socket` until it is done or `deadline` passes.
///
/// Every read and write inside the handshake is given the time left until
/// `deadline` when it starts. A deadline already reached returns before the
/// socket is touched. The write timeout the last write set stays on `socket`
/// after the handshake, and on Windows so does the read timeout the last read
/// set.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] with the text `the TLS handshake did not
/// finish in time` when the deadline passes; otherwise the handshake's own
/// failure, which is [`io::ErrorKind::UnexpectedEof`] when the peer closes the
/// stream mid-handshake, [`io::ErrorKind::ConnectionReset`] or, once macOS has
/// shut the socket both ways, [`io::ErrorKind::NotConnected`] when the peer
/// resets it, and [`io::ErrorKind::InvalidData`] when its bytes are not a
/// handshake this side accepts.
pub fn run_tls_handshake(
    tls_connection: &mut rustls::Connection,
    socket: &mut TcpStream,
    deadline: Instant,
) -> io::Result<()> {
    let mut bounded_socket = BoundedSocket { socket, deadline };
    while tls_connection.is_handshaking() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the TLS handshake did not finish in time",
            ));
        }
        match tls_connection.complete_io(&mut bounded_socket) {
            Ok(_) => {}
            // A socket timeout: the loop goes back to the deadline check.
            Err(handshake_error) if is_io_timeout(&handshake_error) => {}
            Err(handshake_error) => return Err(handshake_error),
        }
    }
    Ok(())
}

/// End both directions of the connection on `tcp_stream`, from any thread:
/// shut the write direction, then the read direction. On Windows,
/// `CancelIoEx` then cancels every read and write waiting on the socket. A
/// shutdown that fails is skipped.
///
/// On Unix a write that waits on the socket fails with `EPIPE` at once, and
/// a read that waits on it returns the end of the stream. On macOS a write
/// that is copying its bytes into the socket when the shutdown comes fails
/// with `ECONNRESET` instead: macOS queues those bytes after the FIN, and the
/// peer answers them with a reset. On Windows the
/// waiting write returns at once, and the next write fails with `WSAEINTR`
/// (10004) or `WSAESHUTDOWN` (10058). When the cancel cuts a write that had
/// copied part of its bytes, Winsock resets the connection, and the next write
/// fails with `WSAECONNABORTED` (10053) instead. The waiting read fails with
/// `WSAEINTR` at once, and the next read returns the end of the stream. A
/// write or read that starts after the shutdown ends at once on every
/// platform.
///
/// Example: the peer closed its end, and macOS refuses a read-direction
/// shutdown of that socket with `ENOTCONN`. The write direction is still
/// shut, and a write waiting on the full socket fails with `EPIPE` at once.
pub fn shut_down_tcp_stream(tcp_stream: &TcpStream) {
    let _ = tcp_stream.shutdown(Shutdown::Write);
    let _ = tcp_stream.shutdown(Shutdown::Read);
    #[cfg(windows)]
    // SAFETY: `tcp_stream` is borrowed, so its socket is open. A socket
    // handle is a file handle that `CancelIoEx` takes.
    unsafe {
        CancelIoEx(tcp_stream.as_raw_socket() as HANDLE, std::ptr::null())
    };
}

/// Close the connection on `tcp_stream` once its last frame is written.
///
/// 1. Shuts the socket's write direction. The peer reads every byte written
///    before it, then the end of the stream.
/// 2. Reads and drops the bytes the peer sends until the peer closes its own
///    direction, a read fails, or `drain_duration` passes
///    (`read_socket_bytes_before`). This works on a blocking socket and on
///    the non-blocking socket a split stream leaves on Unix.
/// 3. Shuts both directions ([`shut_down_tcp_stream`]).
///
/// Example — a client sends an `Attach` and a `Prepare` together, and the
/// server answers the `Attach` with a `Refused` and closes the connection
/// this way: the client reads the `Refused`, then the end of the stream.
pub fn close_tcp_stream_after_last_frame(tcp_stream: &TcpStream, drain_duration: Duration) {
    let _ = tcp_stream.shutdown(Shutdown::Write);
    let drain_deadline = Instant::now() + drain_duration;
    let mut dropped_bytes = [0u8; 1024];
    loop {
        match read_socket_bytes_before(tcp_stream, &mut dropped_bytes, Some(drain_deadline)) {
            Ok(0) => break,
            Ok(_) => {}
            Err(read_error) if read_error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    shut_down_tcp_stream(tcp_stream);
}

/// The sha256 of one certificate's DER bytes, as 64 lowercase hex characters.
///
/// Example — the three bytes `abc` give
/// `ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad`.
#[must_use]
pub fn compute_certificate_fingerprint(certificate_der_bytes: &[u8]) -> String {
    crate::bytes::format_hex(&Sha256::digest(certificate_der_bytes))
}

/// The text in front of a certificate fingerprint wherever a user reads or
/// types one.
pub const CERTIFICATE_FINGERPRINT_PREFIX: &str = "sha256:";

/// `certificate_fingerprint`, 64 lowercase hex characters, as a user reads and
/// types it: [`CERTIFICATE_FINGERPRINT_PREFIX`] followed by those characters.
///
/// Example — `ba7816bf…f20015ad` gives `sha256:ba7816bf…f20015ad`.
#[must_use]
pub fn format_certificate_fingerprint(certificate_fingerprint: &str) -> String {
    format!("{CERTIFICATE_FINGERPRINT_PREFIX}{certificate_fingerprint}")
}

/// The aws-lc-rs cryptography provider, built fresh on each call.
///
/// With rustls's `prefer-post-quantum` feature on, the key exchange groups it
/// offers are `X25519MLKEM768`, `X25519`, `SECP256R1` and `SECP384R1`, in that
/// order. With the feature off, `X25519MLKEM768` moves last.
///
/// A caller that hands a provider to an HTTP client passes this value in.
#[must_use]
pub fn build_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// The aws-lc-rs cryptography provider of a remote connection between two
/// koshi builds, built fresh on each call: [`build_crypto_provider`] with
/// `X25519MLKEM768` as its only key exchange group. A peer that offers no
/// `X25519MLKEM768` fails the handshake with the alert `HandshakeFailure`.
///
/// [`connect_first_tls_stream`] builds its client configuration from this value,
/// and the remote listener its server configuration.
#[must_use]
pub fn build_remote_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768],
        ..rustls::crypto::aws_lc_rs::default_provider()
    })
}

/// The signature algorithms [`build_crypto_provider`] verifies handshake signatures
/// with.
fn get_supported_signature_algorithms() -> WebPkiSupportedAlgorithms {
    build_crypto_provider().signature_verification_algorithms
}

/// Checks a server's certificate against the fingerprint the dial expects, when
/// it expects one.
///
/// The certificate is never checked against a certificate authority. The
/// handshake signature is checked in full: the proof that the server holds
/// the private key of the certificate it presented.
#[derive(Debug)]
pub struct FingerprintVerifier {
    /// The fingerprint the server's certificate must have, as 64 lowercase
    /// hex characters. `None` accepts every certificate.
    expected_certificate_fingerprint: Option<String>,
    /// The fingerprint the server presented, filled in during the handshake.
    presented_certificate_fingerprint: Mutex<Option<String>>,
}

impl FingerprintVerifier {
    /// A verifier that accepts only a certificate whose fingerprint is
    /// `expected_certificate_fingerprint`, or every certificate for `None`.
    fn from_optional_certificate_fingerprint(
        expected_certificate_fingerprint: Option<&str>,
    ) -> FingerprintVerifier {
        FingerprintVerifier {
            expected_certificate_fingerprint: expected_certificate_fingerprint.map(str::to_string),
            presented_certificate_fingerprint: Mutex::new(None),
        }
    }

    /// The fingerprint the server presented, or `None` while the handshake
    /// has not reached the server's certificate.
    #[must_use]
    pub fn get_presented_certificate_fingerprint(&self) -> Option<String> {
        self.presented_certificate_fingerprint
            .lock()
            .expect("presented certificate fingerprint")
            .clone()
    }
}

impl ServerCertVerifier for FingerprintVerifier {
    /// Records the fingerprint of `end_entity_certificate` as
    /// [`get_presented_certificate_fingerprint`](Self::get_presented_certificate_fingerprint), then
    /// accepts it when no fingerprint is expected or when it equals the expected one
    /// byte for byte, and refuses it otherwise with `the expected certificate is sha256:<expected>,
    /// the server presented sha256:<presented>`.
    fn verify_server_cert(
        &self,
        end_entity_certificate: &CertificateDer<'_>,
        _intermediate_certificates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented_certificate_fingerprint =
            compute_certificate_fingerprint(end_entity_certificate.as_ref());
        *self
            .presented_certificate_fingerprint
            .lock()
            .expect("presented certificate fingerprint") =
            Some(presented_certificate_fingerprint.clone());
        match &self.expected_certificate_fingerprint {
            Some(expected_certificate_fingerprint)
                if *expected_certificate_fingerprint != presented_certificate_fingerprint =>
            {
                Err(rustls::Error::General(format!(
                    "the expected certificate is {}, the server presented {}",
                    format_certificate_fingerprint(expected_certificate_fingerprint),
                    format_certificate_fingerprint(&presented_certificate_fingerprint)
                )))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        handshake_message: &[u8],
        certificate: &CertificateDer<'_>,
        signed_message: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            handshake_message,
            certificate,
            signed_message,
            &get_supported_signature_algorithms(),
        )
    }

    fn verify_tls13_signature(
        &self,
        handshake_message: &[u8],
        certificate: &CertificateDer<'_>,
        signed_message: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            handshake_message,
            certificate,
            signed_message,
            &get_supported_signature_algorithms(),
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        get_supported_signature_algorithms().supported_schemes()
    }
}

/// How many system name lookups run at once in this process, the ones that
/// outlived their callers included: 16 servers with
/// [`MAX_SERVER_ADDRESS_COUNT`] addresses each.
const MAX_ACTIVE_LOOKUP_COUNT: usize = 16 * MAX_SERVER_ADDRESS_COUNT;

/// How long after the first dial of a server the dial to its last address has
/// started at the latest: 1 s.
const ADDRESS_DIALS_START_WITHIN_DURATION: Duration = Duration::from_secs(1);

/// A TLS stream to one of a server's addresses.
#[derive(Debug)]
pub struct ReachedTlsStream {
    /// The reading half.
    pub tls_reader: TlsReader,
    /// The writing half.
    pub tls_writer: TlsWriter,
    /// The address the stream reached, as the caller gave it.
    pub reached_address: String,
    /// The fingerprint of the certificate that the server presented, as 64
    /// lowercase hex characters.
    pub certificate_fingerprint: String,
}

/// Open a TLS 1.3 stream to the first of `server_addresses` that presents the
/// certificate `expected_certificate_fingerprint` names.
///
/// `server_addresses` holds at least one `host:port`. The dial of one address is
/// the lookup, the connect and the whole handshake. The lookup is the operating
/// system's own. The addresses it returns are dialled with the two address
/// families taking turns, starting with the family of the first address, each
/// dial on its own thread. The next of them starts when the one before it fails,
/// or 250 ms after it started, whichever comes first. The one that connects first
/// is used, with `TCP_NODELAY` set on its socket, and every socket that connects
/// after it is closed.
///
/// The dials of several addresses start in the order of the list. The next one
/// starts when a dial fails, or 250 ms after the one before it started,
/// whichever comes first. With more than 5 addresses that wait is 1 s divided
/// by the number of addresses after the first. No dial starts after one stream
/// opened. Once one stream opened, the connection of every other dial is shut
/// down in both directions, inside its handshake or after it, and no frame is
/// written on it.
///
/// Every dial shares `connection_timeout`, and both halves carry its deadline
/// through the opening exchange. [`TlsReader::set_deadline`] and
/// [`TlsWriter::set_deadline`] with `None` end it once the caller is past that
/// exchange.
///
/// Example: `192.0.2.20:7654` never answers and `100.101.102.103:7654` does.
/// The second dial starts 250 ms in, and its stream comes back with
/// `100.101.102.103:7654` as the reached address.
///
/// # Errors
/// With one address, the failure of its dial. With more,
/// [`IpcError::NoServerAddressAnswered`], naming no server and holding the
/// failure of each address: [`IpcError::ConnectTimedOut`] for an address whose
/// dial had not ended at the deadline.
///
/// The dial of one address fails with [`IpcError::ConnectRefused`] when nothing
/// accepts the connection at the first address the lookup returns and no other
/// address connects,
/// [`IpcError::ConnectTimedOut`] when `connection_timeout` names an instant the
/// clock cannot reach, when no time is left after the lookup, or when no
/// address connects by the deadline, [`IpcError::TlsHandshakeClosed`] when
/// the open connection closes before its handshake finishes,
/// [`IpcError::TlsKeyExchangeRefused`] when the server answers the handshake with
/// the alert `handshake_failure`, and
/// [`IpcError::TlsHandshakeFailed`] when the handshake on an open connection
/// does not finish for another reason, carrying [`run_tls_handshake`]'s own
/// words. A certificate whose fingerprint is not
/// `expected_certificate_fingerprint` is [`IpcError::CertificateMismatch`],
/// naming no saved server.
/// [`IpcError::Transport`] names the rest: a connect that failed for another
/// reason, a socket that refuses `TCP_NODELAY`, a stream that did not split,
/// and the lookup, which reads
/// `<address> could not be looked up: invalid socket address` for an address
/// with no port.
pub fn connect_first_tls_stream(
    server_addresses: &[String],
    expected_certificate_fingerprint: &str,
    connection_timeout: Duration,
) -> Result<ReachedTlsStream, IpcError> {
    connect_first_checked_tls_stream(
        server_addresses,
        Some(expected_certificate_fingerprint),
        connection_timeout,
        None,
    )
}

/// [`connect_first_tls_stream`], with the first of `server_addresses` that
/// presents any certificate when `expected_certificate_fingerprint` is `None`.
/// The caller of such a dial sends no secret on the stream.
/// [`TransferStop::stop`] of `dial_stop`, when given, ends the handshake of
/// every dial that runs, as [`connect_stoppable_tls_stream`] states. A name
/// lookup and a TCP connect end at `connection_timeout`.
///
/// # Errors
/// What [`connect_first_tls_stream`] gives. With `None`, no address fails with
/// [`IpcError::CertificateMismatch`].
pub(crate) fn connect_first_checked_tls_stream(
    server_addresses: &[String],
    expected_certificate_fingerprint: Option<&str>,
    connection_timeout: Duration,
    dial_stop: Option<&TransferStop>,
) -> Result<ReachedTlsStream, IpcError> {
    if let [server_address] = server_addresses {
        let (tls_reader, tls_writer, certificate_fingerprint) = connect_stoppable_tls_stream(
            server_address,
            expected_certificate_fingerprint,
            connection_timeout,
            dial_stop,
        )?;
        return Ok(ReachedTlsStream {
            tls_reader,
            tls_writer,
            reached_address: server_address.clone(),
            certificate_fingerprint,
        });
    }
    let build_address_failures = |attempt_failures: Vec<Option<IpcError>>| {
        let address_failures = server_addresses
            .iter()
            .zip(attempt_failures)
            .map(|(server_address, attempt_failure)| ServerAddressFailure {
                server_address: server_address.clone(),
                address_error: attempt_failure.unwrap_or_else(|| IpcError::ConnectTimedOut {
                    server_address: server_address.clone(),
                }),
            })
            .collect();
        IpcError::NoServerAddressAnswered {
            server_label: None,
            address_failures,
        }
    };
    let Some(deadline) = Instant::now().checked_add(connection_timeout) else {
        return Err(build_address_failures(
            server_addresses.iter().map(|_| None).collect(),
        ));
    };
    let expected_certificate_fingerprint = expected_certificate_fingerprint.map(str::to_string);
    let dial_stops: Vec<Arc<TransferStop>> = server_addresses
        .iter()
        .map(|_| Arc::new(TransferStop::default()))
        .collect();
    if let Some(dial_stop) = dial_stop {
        dial_stop.register_attempt_address_dials(dial_stops.clone());
    }
    let (address_index, (tls_reader, tls_writer, certificate_fingerprint)) =
        run_staggered_attempts(
            server_addresses
                .iter()
                .cloned()
                .zip(dial_stops.iter().cloned())
                .collect(),
            compute_address_dial_delay(server_addresses.len()),
            deadline,
            |thread_start_error| build_transport_error(thread_start_error.to_string()),
            move |(server_address, dial_stop), remaining_duration| {
                connect_stoppable_tls_stream(
                    server_address,
                    expected_certificate_fingerprint.as_deref(),
                    remaining_duration,
                    Some(dial_stop),
                )
            },
        )
        .map_err(|dial_failure| build_address_failures(dial_failure.attempt_failures))?;
    for (dial_index, dial_stop) in dial_stops.iter().enumerate() {
        if dial_index != address_index {
            dial_stop.stop();
        }
    }
    Ok(ReachedTlsStream {
        tls_reader,
        tls_writer,
        reached_address: server_addresses[address_index].clone(),
        certificate_fingerprint,
    })
}

/// How long a dial of `server_address_count` addresses waits on one address
/// before it also dials the next one: [`CONNECTION_ATTEMPT_DELAY_DURATION`], or
/// [`ADDRESS_DIALS_START_WITHIN_DURATION`] divided by the number of addresses
/// after the first when that is shorter.
///
/// Example: 2 to 5 addresses give 250 ms, and 16 addresses give 66.7 ms.
fn compute_address_dial_delay(server_address_count: usize) -> Duration {
    let later_dial_count = u32::try_from(server_address_count.saturating_sub(1))
        .unwrap_or(u32::MAX)
        .max(1);
    CONNECTION_ATTEMPT_DELAY_DURATION.min(ADDRESS_DIALS_START_WITHIN_DURATION / later_dial_count)
}

/// The dial of the one address `server_address`, as [`connect_first_tls_stream`]
/// states it. `dial_stop`, when given, keeps a handle on the
/// socket from the moment it connects, before the TLS handshake starts
/// ([`TransferStop::register_attempt_socket`]). [`TransferStop::stop`] ends the
/// handshake that waits on the socket at once, and a socket that connects after
/// the stop is shut down before its handshake.
///
/// `None` for `expected_certificate_fingerprint` accepts every certificate. The
/// fingerprint of the presented one comes back beside the two halves.
///
/// # Errors
/// What [`connect_first_tls_stream`] gives for one address, and
/// [`IpcError::Transport`] when the handle on the socket cannot be made.
fn connect_stoppable_tls_stream(
    server_address: &str,
    expected_certificate_fingerprint: Option<&str>,
    connection_timeout: Duration,
    dial_stop: Option<&TransferStop>,
) -> Result<(TlsReader, TlsWriter, String), IpcError> {
    let deadline = Instant::now()
        .checked_add(connection_timeout)
        .ok_or_else(|| IpcError::ConnectTimedOut {
            server_address: server_address.to_string(),
        })?;
    let resolved_server_addresses = if let Ok(address) = server_address.parse::<SocketAddr>() {
        vec![address]
    } else {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        static ACTIVE_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

        if Instant::now() >= deadline {
            return Err(IpcError::ConnectTimedOut {
                server_address: server_address.to_owned(),
            });
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let address = server_address.to_owned();
        ACTIVE_LOOKUPS
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_ACTIVE_LOOKUP_COUNT).then_some(count + 1)
            })
            .map_err(|_| build_transport_error("too many concurrent name lookups".to_owned()))?;
        std::thread::Builder::new()
            .name("koshi-name-lookup".to_owned())
            .spawn(move || {
                let addresses = address
                    .to_socket_addrs()
                    .map(|addresses| addresses.collect::<Vec<_>>());
                ACTIVE_LOOKUPS.fetch_sub(1, Ordering::Relaxed);
                let _ = sender.send(addresses);
            })
            .map_err(|spawn_error| {
                ACTIVE_LOOKUPS.fetch_sub(1, Ordering::Relaxed);
                build_transport_error(spawn_error.to_string())
            })?;
        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(addresses)) => addresses,
            Ok(Err(lookup_error)) => {
                return Err(build_transport_error(format!(
                    "{server_address} could not be looked up: {lookup_error}"
                )))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(IpcError::ConnectTimedOut {
                    server_address: server_address.to_owned(),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(build_transport_error(
                    "the name lookup thread stopped".to_owned(),
                ))
            }
        }
    };
    if resolved_server_addresses.is_empty() {
        return Err(build_transport_error(format!(
            "{server_address} names no address"
        )));
    }
    let (mut socket, resolved_server_address) =
        connect_first_reachable_address(server_address, resolved_server_addresses, deadline)?;
    if let Some(dial_stop) = dial_stop {
        let dial_socket = socket.try_clone().map_err(|clone_error| {
            build_transport_error(format!(
                "the socket to {server_address} could not be duplicated: {clone_error}"
            ))
        })?;
        dial_stop.register_attempt_socket(dial_socket);
    }

    let certificate_verifier =
        Arc::new(FingerprintVerifier::from_optional_certificate_fingerprint(
            expected_certificate_fingerprint,
        ));
    let client_config = ClientConfig::builder_with_provider(build_remote_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(
            Arc::clone(&certificate_verifier) as Arc<dyn ServerCertVerifier>
        )
        .with_no_client_auth();
    // The stream is named by the IP address it reached. An IP address sends
    // no server name.
    let server_name = ServerName::try_from(resolved_server_address.ip().to_string()).map_err(
        |server_name_error| {
            build_transport_error(format!(
                "{server_address} is not a usable server name: {server_name_error}"
            ))
        },
    )?;
    let tls_client =
        ClientConnection::new(Arc::new(client_config), server_name).map_err(|tls_start_error| {
            build_transport_error(format!(
                "the TLS stream to {server_address} could not start: {tls_start_error}"
            ))
        })?;
    let mut tls_connection = rustls::Connection::Client(tls_client);

    if let Err(handshake_error) = run_tls_handshake(&mut tls_connection, &mut socket, deadline) {
        return Err(
            match (
                expected_certificate_fingerprint,
                certificate_verifier.get_presented_certificate_fingerprint(),
            ) {
                (
                    Some(expected_certificate_fingerprint),
                    Some(presented_certificate_fingerprint),
                ) if presented_certificate_fingerprint != expected_certificate_fingerprint => {
                    IpcError::CertificateMismatch {
                        server_address: server_address.to_string(),
                        expected_certificate_fingerprint: expected_certificate_fingerprint
                            .to_string(),
                        presented_certificate_fingerprint,
                        saved_server_label: None,
                    }
                }
                _ if is_peer_gone_error(&handshake_error) => IpcError::TlsHandshakeClosed {
                    server_address: server_address.to_string(),
                },
                _ if is_handshake_failure_alert(&handshake_error) => {
                    IpcError::TlsKeyExchangeRefused {
                        server_address: server_address.to_string(),
                    }
                }
                _ => IpcError::TlsHandshakeFailed {
                    server_address: server_address.to_string(),
                    error_detail: handshake_error.to_string(),
                },
            },
        );
    }
    let (mut reader, mut writer) =
        split_tls_stream(tls_connection, socket).map_err(|io_error| {
            build_transport_error(format!(
                "the stream to {server_address} could not split: {io_error}"
            ))
        })?;
    reader.set_deadline(Some(deadline));
    writer.set_deadline(Some(deadline));
    let certificate_fingerprint = certificate_verifier
        .get_presented_certificate_fingerprint()
        .expect("a finished handshake presented a certificate");
    Ok((reader, writer, certificate_fingerprint))
}

/// Whether `handshake_error` carries the TLS alert `handshake_failure` that
/// the server sent.
fn is_handshake_failure_alert(handshake_error: &io::Error) -> bool {
    let received_tls_error = handshake_error
        .get_ref()
        .and_then(|error_source| error_source.downcast_ref::<rustls::Error>());
    received_tls_error
        == Some(&rustls::Error::AlertReceived(
            rustls::AlertDescription::HandshakeFailure,
        ))
}

/// Build a transport error for a connection step that did not open.
fn build_transport_error(error_detail: String) -> IpcError {
    IpcError::Transport { error_detail }
}

#[cfg(test)]
mod tests;
