//! Bind one forward listen end on this machine: a TCP port on one or
//! more addresses, a Unix socket at mode `0600` under `0700` parents,
//! or a named pipe that admits this account alone. One bind function
//! serves the viewer listener and the router listener.

use std::io;
use std::net::{TcpListener, ToSocketAddrs};

#[cfg(windows)]
use crate::transport::NamedPipeListener;

#[cfg(unix)]
use crate::forward_stream::connect::validate_unix_socket_path;
use crate::forward_stream::{
    split_stream_socket, CarriedSocket, ForwardListenEnd, ForwardRegisterRefusal,
    ForwardStreamEngine, SplitStreamSocket, StreamOpenRefusal, StreamSocket,
};

#[cfg(unix)]
use crate::forward_stream::stream_socket::{
    close_descriptor_if_socket, set_descriptor_close_on_exec, validate_unix_carried_descriptor,
};
#[cfg(unix)]
use crate::forward_stream::CarriedSocketKind;

#[cfg(windows)]
use crate::forward_stream::stream_socket::windows_tcp_socket_from_protocol_info_bytes;

use crate::forward_stream::engine::{
    create_wake_socket_pair, drain_wake_read_end, wait_for_raw_socket_or_wake, write_wake_byte,
    SocketWaitOutcome, WakeReadEnd, WakeWriteEnd, SOCKET_READ_EVENT,
};

#[cfg(test)]
mod tests;

/// A bound Unix listener and the socket file it created. Dropping
/// the guard removes the file, but only while the path still names
/// the socket created at bind: the device and inode taken then must
/// still match.
#[cfg(unix)]
#[derive(Debug)]
pub struct UnixListenGuard {
    /// The bound listener.
    pub listener: std::os::unix::net::UnixListener,
    /// The socket path the listener created.
    pub socket_path: std::path::PathBuf,
    /// The device of the socket file at bind.
    pub device: u64,
    /// The inode of the socket file at bind.
    pub inode: u64,
}

#[cfg(unix)]
impl Drop for UnixListenGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if let Ok(metadata) = self.socket_path.symlink_metadata() {
            if metadata.dev() == self.device && metadata.ino() == self.inode {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
    }
}

/// A bound named pipe listener. The pipe listener type itself stays
/// inside this crate: nothing outside `koshi-ipc` names it, so the
/// public enums carry this wrapper instead.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct ForwardPipeListener {
    /// The pipe listener this wrapper owns.
    inner: std::sync::Arc<NamedPipeListener>,
}

#[cfg(windows)]
impl ForwardPipeListener {
    /// Accept one caller connection.
    pub(crate) fn accept(&self) -> io::Result<interprocess::local_socket::Stream> {
        self.inner.accept()
    }

    /// Stop accepting: a waiting accept and every accept after the stop fail.
    pub(crate) fn stop_accepting(&self) {
        self.inner.stop_accepting();
    }

    /// Clear a stop: the next accept waits for a caller again. The caller
    /// holds that no accept runs on this listener.
    pub(crate) fn clear_accept_stop(&self) {
        self.inner.clear_accept_stop();
    }

    /// The pipe name this listener serves.
    #[must_use]
    pub(crate) fn get_pipe_name(&self) -> String {
        self.inner.get_pipe_name()
    }

    /// The handle value of the instance the next caller opens now.
    #[must_use]
    pub(crate) fn get_current_listening_instance_handle_value(&self) -> u64 {
        self.inner.get_current_listening_instance_handle_value()
    }
}

/// The wake pair the accept threads of one bound listener poll beside
/// their listen sockets. A stop or a pause writes one byte to its write
/// end. An accept thread that wakes on the byte with neither a stop nor a
/// pause asked for reads one byte.
#[derive(Debug)]
pub struct ListenerWakePair {
    read_end: WakeReadEnd,
    write_end: WakeWriteEnd,
}

impl ListenerWakePair {
    /// A new wake pair.
    ///
    /// # Errors
    /// The OS failure of creating the pair.
    fn create() -> io::Result<std::sync::Arc<ListenerWakePair>> {
        let (read_end, write_end) = create_wake_socket_pair()?;
        Ok(std::sync::Arc::new(ListenerWakePair {
            read_end,
            write_end,
        }))
    }
}

/// A TCP listener whose accept another thread can end.
#[derive(Debug)]
pub struct StoppableTcpListener {
    /// The listener, non-blocking.
    listener: TcpListener,
    /// The wake pair [`accept`](Self::accept) polls beside the listener.
    wake_pair: std::sync::Arc<ListenerWakePair>,
}

/// Ends the accepts of one [`StoppableTcpListener`].
#[derive(Debug)]
pub struct TcpAcceptStop {
    /// The wake pair of that listener.
    wake_pair: std::sync::Arc<ListenerWakePair>,
}

impl StoppableTcpListener {
    /// `listener`, set non-blocking, with the stop that ends its accepts.
    ///
    /// # Errors
    /// The OS failure of setting the listener non-blocking or of creating the
    /// wake pair. The listener closes.
    pub fn from_tcp_listener(
        listener: TcpListener,
    ) -> io::Result<(StoppableTcpListener, TcpAcceptStop)> {
        listener.set_nonblocking(true)?;
        let wake_pair = ListenerWakePair::create()?;
        let accept_stop = TcpAcceptStop {
            wake_pair: std::sync::Arc::clone(&wake_pair),
        };
        Ok((
            StoppableTcpListener {
                listener,
                wake_pair,
            },
            accept_stop,
        ))
    }

    /// Wait for the next connection and hand back its stream, set blocking,
    /// and the address it came from. `Ok(None)` once
    /// [`TcpAcceptStop::stop_accepting`] ran, also while a connection waits.
    ///
    /// # Errors
    /// The OS failure of the wait, of the accept, or of setting the stream
    /// blocking. The listener stays open.
    pub fn accept(&self) -> io::Result<Option<(std::net::TcpStream, std::net::SocketAddr)>> {
        #[cfg(unix)]
        let socket_value = std::os::fd::AsRawFd::as_raw_fd(&self.listener);
        #[cfg(windows)]
        let socket_value = std::os::windows::io::AsRawSocket::as_raw_socket(&self.listener);
        loop {
            match wait_for_raw_socket_or_wake(
                socket_value,
                SOCKET_READ_EVENT,
                &self.wake_pair.read_end,
            ) {
                SocketWaitOutcome::WakeReady => return Ok(None),
                SocketWaitOutcome::Failed => return Err(io::Error::last_os_error()),
                SocketWaitOutcome::SocketReady => {}
            }
            match self.listener.accept() {
                Ok((tcp_stream, peer_address)) => {
                    tcp_stream.set_nonblocking(false)?;
                    return Ok(Some((tcp_stream, peer_address)));
                }
                Err(accept_error) if accept_error.kind() == io::ErrorKind::WouldBlock => {}
                Err(accept_error) => return Err(accept_error),
            }
        }
    }
}

impl TcpAcceptStop {
    /// End the accept that waits, and every accept after it.
    pub fn stop_accepting(&self) {
        write_wake_byte(&self.wake_pair.write_end);
    }
}

/// A bound listen end, before its accept threads take it. Every TCP and
/// Unix listen socket is non-blocking.
#[derive(Debug)]
pub enum BoundForwardListener {
    /// TCP listeners, one per bound address, in bind order, and the wake
    /// pair their accept threads share.
    Tcp {
        /// The listeners.
        listeners: Vec<TcpListener>,
        /// The wake pair of their accept threads.
        wake_pair: std::sync::Arc<ListenerWakePair>,
    },
    /// A Unix listener and the wake pair of its accept thread. Unix only.
    #[cfg(unix)]
    Unix {
        /// The listener.
        guard: UnixListenGuard,
        /// The wake pair of its accept thread.
        wake_pair: std::sync::Arc<ListenerWakePair>,
    },
    /// A named pipe listener. Windows only.
    #[cfg(windows)]
    NamedPipe(ForwardPipeListener),
}

/// One socket an accept thread owns.
pub enum AcceptSource {
    /// A non-blocking TCP listener and the wake pair its accept thread
    /// polls beside it.
    Tcp {
        /// The listener.
        listener: TcpListener,
        /// The wake pair the listener's accept thread polls.
        wake_pair: std::sync::Arc<ListenerWakePair>,
    },
    /// A non-blocking Unix listener and the wake pair its accept thread
    /// polls beside it. Unix only.
    #[cfg(unix)]
    Unix {
        /// The listener.
        guard: UnixListenGuard,
        /// The wake pair the listener's accept thread polls.
        wake_pair: std::sync::Arc<ListenerWakePair>,
    },
    /// A named pipe listener. Windows only. Its accept blocks until a
    /// caller opens the pipe or the pipe stops accepting.
    #[cfg(windows)]
    NamedPipe(ForwardPipeListener),
}

impl std::fmt::Debug for AcceptSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcceptSource::Tcp { listener, .. } => {
                formatter.debug_tuple("Tcp").field(listener).finish()
            }
            #[cfg(unix)]
            AcceptSource::Unix { guard, .. } => formatter.debug_tuple("Unix").field(guard).finish(),
            #[cfg(windows)]
            AcceptSource::NamedPipe(listener) => {
                formatter.debug_tuple("NamedPipe").field(listener).finish()
            }
        }
    }
}

/// One connection an accept source accepted.
#[derive(Debug)]
pub enum AcceptedForwardSocket {
    /// A TCP stream.
    Tcp(std::net::TcpStream),
    /// A Unix stream. Unix only.
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    /// A named pipe stream. Windows only.
    #[cfg(windows)]
    NamedPipe(interprocess::local_socket::Stream),
}

impl From<AcceptedForwardSocket> for StreamSocket {
    fn from(accepted_socket: AcceptedForwardSocket) -> StreamSocket {
        match accepted_socket {
            AcceptedForwardSocket::Tcp(stream) => StreamSocket::from_tcp_stream(stream),
            #[cfg(unix)]
            AcceptedForwardSocket::Unix(stream) => StreamSocket::from_unix_stream(stream),
            #[cfg(windows)]
            AcceptedForwardSocket::NamedPipe(stream) => {
                StreamSocket::from_named_pipe_stream(stream)
            }
        }
    }
}

impl AcceptSource {
    /// Accept one connection. A TCP or Unix source answers `WouldBlock`
    /// when no connection waits; a pipe source blocks until a caller
    /// opens it or the pipe stops accepting.
    pub fn accept_one(&self) -> io::Result<AcceptedForwardSocket> {
        match self {
            AcceptSource::Tcp { listener, .. } => {
                let (stream, _) = listener.accept()?;
                Ok(AcceptedForwardSocket::Tcp(stream))
            }
            #[cfg(unix)]
            AcceptSource::Unix { guard, .. } => {
                let (stream, _) = guard.listener.accept()?;
                Ok(AcceptedForwardSocket::Unix(stream))
            }
            #[cfg(windows)]
            AcceptSource::NamedPipe(listener) => {
                Ok(AcceptedForwardSocket::NamedPipe(listener.accept()?))
            }
        }
    }

    /// Wait until a connection waits on this TCP or Unix source, or its
    /// wake pair holds a byte. A pipe source answers `SocketReady` at
    /// once: its accept itself waits.
    fn wait_for_connection_or_wake(&self) -> SocketWaitOutcome {
        match self {
            AcceptSource::Tcp {
                listener,
                wake_pair,
            } => {
                #[cfg(unix)]
                let socket_value = std::os::fd::AsRawFd::as_raw_fd(listener);
                #[cfg(windows)]
                let socket_value = std::os::windows::io::AsRawSocket::as_raw_socket(listener);
                wait_for_raw_socket_or_wake(socket_value, SOCKET_READ_EVENT, &wake_pair.read_end)
            }
            #[cfg(unix)]
            AcceptSource::Unix { guard, wake_pair } => wait_for_raw_socket_or_wake(
                std::os::fd::AsRawFd::as_raw_fd(&guard.listener),
                SOCKET_READ_EVENT,
                &wake_pair.read_end,
            ),
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => SocketWaitOutcome::SocketReady,
        }
    }

    /// Read one byte from this source's wake pair, when one waits. A pipe
    /// source has no wake pair.
    fn read_wake_byte(&self) {
        match self {
            AcceptSource::Tcp { wake_pair, .. } => drain_wake_read_end(&wake_pair.read_end),
            #[cfg(unix)]
            AcceptSource::Unix { wake_pair, .. } => drain_wake_read_end(&wake_pair.read_end),
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => {}
        }
    }

    /// Make a pipe source accept again after a pause ended its accept loop:
    /// the pause waker stopped the pipe's accepts, and this clears that
    /// stop. A TCP or Unix source keeps no stop and is left as it is. The
    /// caller holds that no accept runs on this source.
    fn clear_pause_stop(&self) {
        match self {
            AcceptSource::Tcp { .. } => {}
            #[cfg(unix)]
            AcceptSource::Unix { .. } => {}
            #[cfg(windows)]
            AcceptSource::NamedPipe(listener) => listener.clear_accept_stop(),
        }
    }

    /// The waker a stop or a pause runs to end this source's wait: one
    /// byte written to the wake pair of a TCP or Unix source, or a stop of
    /// a pipe source's accept.
    fn create_accept_waker(&self) -> ListenerWaker {
        match self {
            AcceptSource::Tcp { wake_pair, .. } => create_wake_pair_waker(wake_pair),
            #[cfg(unix)]
            AcceptSource::Unix { wake_pair, .. } => create_wake_pair_waker(wake_pair),
            #[cfg(windows)]
            AcceptSource::NamedPipe(listener) => {
                let pipe_listener_for_waker = listener.clone();
                std::sync::Arc::new(move || {
                    pipe_listener_for_waker.stop_accepting();
                })
            }
        }
    }
}

/// The waker that writes one byte to `wake_pair`.
fn create_wake_pair_waker(wake_pair: &std::sync::Arc<ListenerWakePair>) -> ListenerWaker {
    let wake_pair_for_waker = std::sync::Arc::clone(wake_pair);
    std::sync::Arc::new(move || {
        write_wake_byte(&wake_pair_for_waker.write_end);
    })
}

/// A wake callback a listener signal runs, under the signal's waker lock.
/// A waker never registers or removes a waker on its own signal.
pub(crate) type ListenerWaker = std::sync::Arc<dyn Fn() + Send + Sync>;

/// When a registered waker runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenerWakerKind {
    /// On [`ForwardListenerSignal::request_stop`] only: the wake byte
    /// or the pipe stop that ends an accept wait.
    StopOnly,
    /// On a stop and on [`ForwardListenerSignal::notify_change`]: the
    /// wake of an engine wait.
    StopAndChange,
    /// On [`ForwardListenerSignal::request_pause`] only: the wake byte
    /// or the pipe stop that ends an accept wait. The accept thread then
    /// leaves with its listener.
    PauseOnly,
}

/// The signal a listener's owner shares with the listener's accept
/// threads: a stop flag, a pause flag, a change count the owner raises
/// when the engine or the record the listener opens streams for changes,
/// and the wakers a stop, a pause or a change runs.
#[derive(Debug, Clone)]
pub struct ForwardListenerSignal {
    state: std::sync::Arc<ForwardListenerSignalState>,
}

/// The stop flag, the pause flag, the change count and the live accept
/// thread count, under one lock.
#[derive(Debug, Default)]
struct ListenerSignalFlags {
    is_stopped: bool,
    is_paused: bool,
    change_count: u64,
    live_accept_thread_count: usize,
}

/// The registered wakers and the id the next one takes.
#[derive(Default)]
struct ListenerWakers {
    waker_entries: Vec<(usize, ListenerWakerKind, ListenerWaker)>,
    next_waker_id: usize,
}

struct ForwardListenerSignalState {
    flags: std::sync::Mutex<ListenerSignalFlags>,
    flags_condvar: std::sync::Condvar,
    wakers: std::sync::Mutex<ListenerWakers>,
}

impl ForwardListenerSignal {
    /// A signal no thread has stopped or changed.
    #[must_use]
    pub fn new() -> ForwardListenerSignal {
        ForwardListenerSignal {
            state: std::sync::Arc::new(ForwardListenerSignalState {
                flags: std::sync::Mutex::new(ListenerSignalFlags::default()),
                flags_condvar: std::sync::Condvar::new(),
                wakers: std::sync::Mutex::new(ListenerWakers::default()),
            }),
        }
    }

    /// Ask every accept thread holding this signal to stop. Every waker
    /// registered for a stop or a change runs after the flag stands,
    /// outside the flag lock and under the waker lock.
    pub fn request_stop(&self) {
        self.lock_flags().is_stopped = true;
        self.state.flags_condvar.notify_all();
        self.run_wakers(&[
            ListenerWakerKind::StopOnly,
            ListenerWakerKind::StopAndChange,
        ]);
    }

    /// Ask every accept thread holding this signal to pause: each thread
    /// leaves its loop with its listener source in hand, and a connection
    /// it holds unopened comes back with it. The change count rises, and
    /// every waker registered for a pause or a change runs after the flag
    /// stands, outside the flag lock and under the waker lock.
    pub fn request_pause(&self) {
        {
            let mut flags = self.lock_flags();
            flags.is_paused = true;
            flags.change_count += 1;
        }
        self.state.flags_condvar.notify_all();
        self.run_wakers(&[
            ListenerWakerKind::PauseOnly,
            ListenerWakerKind::StopAndChange,
        ]);
    }

    /// Clear a pause asked for with [`request_pause`](Self::request_pause).
    /// The change count rises.
    pub fn resume_accepting(&self) {
        {
            let mut flags = self.lock_flags();
            flags.is_paused = false;
            flags.change_count += 1;
        }
        self.state.flags_condvar.notify_all();
    }

    /// Whether a pause was asked for and not yet resumed.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.lock_flags().is_paused
    }

    /// Block until every accept thread noted with
    /// [`note_accept_thread_started`](Self::note_accept_thread_started) was
    /// noted with [`note_accept_thread_left`](Self::note_accept_thread_left).
    pub fn wait_until_accept_threads_left(&self) {
        let mut flags = self.lock_flags();
        while flags.live_accept_thread_count > 0 {
            flags = self
                .state
                .flags_condvar
                .wait(flags)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Note one accept thread of this signal as live. The owner notes it
    /// before the thread starts.
    pub fn note_accept_thread_started(&self) {
        self.lock_flags().live_accept_thread_count += 1;
    }

    /// Note one accept thread of this signal as gone. The owner notes it
    /// after the thread handed back its source and pending connections, or
    /// when the thread did not start. Wakes every
    /// [`wait_until_accept_threads_left`](Self::wait_until_accept_threads_left)
    /// caller.
    pub fn note_accept_thread_left(&self) {
        self.lock_flags().live_accept_thread_count -= 1;
        self.state.flags_condvar.notify_all();
    }

    /// Raise the change count: the listener's engine or record changed.
    /// Every waiter of [`Self::wait_for_change`] wakes, and every waker
    /// registered with [`Self::register_change_waker`] runs, outside
    /// the flag lock and under the waker lock.
    pub fn notify_change(&self) {
        self.lock_flags().change_count += 1;
        self.state.flags_condvar.notify_all();
        self.run_wakers(&[ListenerWakerKind::StopAndChange]);
    }

    /// Whether a stop was asked for.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.lock_flags().is_stopped
    }

    /// The change count [`Self::notify_change`] raises.
    #[must_use]
    pub fn get_change_count(&self) -> u64 {
        self.lock_flags().change_count
    }

    /// Block until the change count differs from `seen_change_count` or
    /// a stop is asked for.
    pub fn wait_for_change(&self, seen_change_count: u64) {
        let mut flags = self.lock_flags();
        while flags.change_count == seen_change_count && !flags.is_stopped {
            flags = self
                .state
                .flags_condvar
                .wait(flags)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }

    /// Register `waker` to run when a stop is asked for, and hand back
    /// its id for [`Self::remove_waker`].
    pub fn register_stop_waker(&self, waker: ListenerWaker) -> usize {
        self.register_waker(ListenerWakerKind::StopOnly, waker)
    }

    /// Register `waker` to run on a stop and on every change, and hand
    /// back its id for [`Self::remove_waker`].
    pub fn register_change_waker(&self, waker: ListenerWaker) -> usize {
        self.register_waker(ListenerWakerKind::StopAndChange, waker)
    }

    /// Register `waker` to run when a pause is asked for, and hand back
    /// its id for [`Self::remove_waker`].
    pub fn register_pause_waker(&self, waker: ListenerWaker) -> usize {
        self.register_waker(ListenerWakerKind::PauseOnly, waker)
    }

    /// Remove the waker `waker_id`. A run of it that began before the
    /// call has ended when the call returns, and it never runs again.
    pub fn remove_waker(&self, waker_id: usize) {
        self.lock_wakers()
            .waker_entries
            .retain(|(registered_waker_id, _, _)| *registered_waker_id != waker_id);
    }

    fn register_waker(&self, waker_kind: ListenerWakerKind, waker: ListenerWaker) -> usize {
        let mut wakers = self.lock_wakers();
        let waker_id = wakers.next_waker_id;
        wakers.next_waker_id += 1;
        wakers.waker_entries.push((waker_id, waker_kind, waker));
        waker_id
    }

    fn run_wakers(&self, waker_kinds: &[ListenerWakerKind]) {
        let wakers = self.lock_wakers();
        for (_, waker_kind, waker) in &wakers.waker_entries {
            if waker_kinds.contains(waker_kind) {
                waker();
            }
        }
    }

    fn lock_flags(&self) -> std::sync::MutexGuard<'_, ListenerSignalFlags> {
        self.state
            .flags
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    fn lock_wakers(&self) -> std::sync::MutexGuard<'_, ListenerWakers> {
        self.state
            .wakers
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }
}

impl std::fmt::Debug for ForwardListenerSignalState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ForwardListenerSignalState")
            .field("flags", &self.flags)
            .field(
                "waker_count",
                &self.wakers.lock().map(|wakers| wakers.waker_entries.len()),
            )
            .finish()
    }
}

impl std::fmt::Debug for ForwardAcceptSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ForwardAcceptSnapshot")
            .field("forward_id", &self.forward_id)
            .finish_non_exhaustive()
    }
}

impl Default for ForwardListenerSignal {
    fn default() -> ForwardListenerSignal {
        ForwardListenerSignal::new()
    }
}

/// Bind `listen_end` on this machine.
///
/// With no bind address a TCP end binds `127.0.0.1` and `::1`, and a port
/// other than 0 that another socket holds on `0.0.0.0` or `::` refuses as
/// taken. With
/// `\"*\"` it binds `0.0.0.0` and `::`. With another address it binds
/// each address the name resolves to. Port 0 binds the first address
/// to a free port and the rest to that port, reallocating when the
/// allocated port is taken on a later family; a family the system
/// does not have is skipped. A Unix socket is created at mode `0600`
/// and its missing parent folders at `0700`; an existing path refuses,
/// and the file the listener created is removed when it ends. A named pipe admits
/// this account alone.
///
/// # Errors
/// [`ForwardRegisterRefusal`] naming the refusal the caller shows the
/// person.
pub fn bind_forward_listen_end(
    listen_end: &ForwardListenEnd,
) -> Result<BoundForwardListener, ForwardRegisterRefusal> {
    match listen_end {
        ForwardListenEnd::Tcp { bind_address, port } => {
            bind_tcp_listen_end(bind_address.as_deref(), *port)
        }
        ForwardListenEnd::UnixSocket { socket_path_names } => {
            bind_unix_listen_end(socket_path_names)
        }
        ForwardListenEnd::NamedPipe { pipe_name } => bind_named_pipe_listen_end(pipe_name),
    }
}

/// The listen end with its bound port filled in.
#[must_use]
pub fn fill_bound_listen_port(
    listen_end: &ForwardListenEnd,
    bound_listener: &BoundForwardListener,
) -> ForwardListenEnd {
    match (listen_end, bound_listener) {
        (
            ForwardListenEnd::Tcp {
                bind_address,
                port: _,
            },
            BoundForwardListener::Tcp { listeners, .. },
        ) => {
            let bound_port = listeners
                .first()
                .and_then(|listener| listener.local_addr().ok())
                .map(|socket_address| socket_address.port())
                .unwrap_or(0);
            ForwardListenEnd::Tcp {
                bind_address: bind_address.clone(),
                port: bound_port,
            }
        }
        _ => listen_end.clone(),
    }
}

/// The path names of a Unix listener socket path: its components after
/// the root, as text.
#[cfg(unix)]
fn socket_path_to_names(socket_path: &std::path::Path) -> Vec<String> {
    socket_path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(component_name) => {
                Some(component_name.to_string_lossy().into_owned())
            }
            _ => None,
        })
        .collect()
}

/// The socket path named by path names from the root.
#[cfg(unix)]
fn socket_names_to_path(socket_path_names: &[String]) -> std::path::PathBuf {
    let mut socket_path = std::path::PathBuf::from("/");
    for socket_path_name in socket_path_names {
        socket_path.push(socket_path_name);
    }
    socket_path
}

impl BoundForwardListener {
    /// Rebuild a bound listener from its carried sockets, validating a
    /// Unix descriptor before taking it. A descriptor that fails
    /// validation is closed. TCP sockets group into the TCP variant;
    /// every other kind stands alone.
    ///
    /// Each adopted Unix descriptor takes close-on-exec back. A Windows TCP
    /// listener is created non-inheritable. When the rebuild fails, every
    /// carried socket closes.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] when the sockets name more than one
    /// listener kind, name no socket, or a Unix descriptor fails
    /// validation. Otherwise the OS failure of wrapping a socket or of
    /// setting close-on-exec.
    pub fn from_carried_sockets(
        carried_sockets: Vec<CarriedSocket>,
    ) -> io::Result<BoundForwardListener> {
        if carried_sockets.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a listener carries no socket",
            ));
        }
        let mut carried_socket_iter = carried_sockets.into_iter();
        let rebuild_result = BoundForwardListener::adopt_carried_sockets(&mut carried_socket_iter);
        if rebuild_result.is_err() {
            for unadopted_socket in carried_socket_iter {
                crate::forward_stream::close_carried_socket(&unadopted_socket);
            }
        }
        rebuild_result
    }

    /// Adopt each socket `carried_socket_iter` yields into one bound
    /// listener, stopping at the first failure. The sockets adopted before
    /// a failure close, and so does the socket that failed: a Unix
    /// descriptor only when `fstat` reads it as a socket. The sockets the
    /// iterator still holds stay with the caller.
    fn adopt_carried_sockets(
        carried_socket_iter: &mut std::vec::IntoIter<CarriedSocket>,
    ) -> io::Result<BoundForwardListener> {
        #[cfg(unix)]
        use std::os::unix::io::FromRawFd;
        let mut tcp_listeners: Vec<TcpListener> = Vec::new();
        #[cfg(unix)]
        let mut unix_guard: Option<UnixListenGuard> = None;
        #[cfg(windows)]
        let mut pipe_listener: Option<ForwardPipeListener> = None;
        for carried_socket in carried_socket_iter {
            #[cfg(unix)]
            match &carried_socket {
                CarriedSocket::UnixStream {
                    descriptor,
                    socket_kind: CarriedSocketKind::Tcp,
                } => {
                    let descriptor = *descriptor;
                    if let Err(validation_error) =
                        validate_unix_carried_descriptor(descriptor, CarriedSocketKind::Tcp, true)
                    {
                        close_descriptor_if_socket(descriptor);
                        return Err(validation_error);
                    }
                    // SAFETY: validation proved `descriptor` is an open
                    // listening TCP socket, and this takes its ownership.
                    tcp_listeners
                        .push(unsafe { std::os::unix::io::FromRawFd::from_raw_fd(descriptor) });
                    set_descriptor_close_on_exec(descriptor, true)?;
                }
                CarriedSocket::UnixStream { descriptor, .. } => {
                    close_descriptor_if_socket(*descriptor);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a stream socket cannot rebuild a listener",
                    ));
                }
                CarriedSocket::UnixFuseDescriptor { .. }
                | CarriedSocket::UnixNfsListener { .. } => {
                    crate::forward_stream::close_carried_socket(&carried_socket);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a session folder descriptor cannot rebuild a listener",
                    ));
                }
                CarriedSocket::UnixListener {
                    descriptor,
                    socket_path_names,
                    device,
                    inode,
                } => {
                    let descriptor = *descriptor;
                    if unix_guard.is_some() {
                        close_descriptor_if_socket(descriptor);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "a listener carries two unix sockets",
                        ));
                    }
                    if let Err(validation_error) =
                        validate_unix_carried_descriptor(descriptor, CarriedSocketKind::Unix, true)
                    {
                        close_descriptor_if_socket(descriptor);
                        return Err(validation_error);
                    }
                    unix_guard = Some(UnixListenGuard {
                        // SAFETY: validation proved `descriptor` is an open
                        // listening Unix socket, and this takes its ownership.
                        listener: unsafe {
                            std::os::unix::net::UnixListener::from_raw_fd(descriptor)
                        },
                        socket_path: socket_names_to_path(socket_path_names),
                        device: *device,
                        inode: *inode,
                    });
                    set_descriptor_close_on_exec(descriptor, true)?;
                }
                #[cfg(windows)]
                _ => unreachable!(),
            }
            #[cfg(windows)]
            match &carried_socket {
                CarriedSocket::WindowsTcp {
                    protocol_info_bytes_base64,
                    is_listener: true,
                } => {
                    let protocol_info_bytes =
                        crate::forward_stream::stream_socket::decode_carried_bytes(
                            protocol_info_bytes_base64,
                        )?;
                    let socket_value =
                        windows_tcp_socket_from_protocol_info_bytes(&protocol_info_bytes)?;
                    // SAFETY: `WSASocketW` returned `socket_value` as a live
                    // listening socket and nothing else owns it.
                    tcp_listeners.push(unsafe {
                        std::os::windows::io::FromRawSocket::from_raw_socket(socket_value)
                    });
                }
                CarriedSocket::WindowsPipe {
                    handle_value,
                    is_listener: true,
                    pipe_name: Some(pipe_name),
                } => {
                    if pipe_listener.is_some() {
                        crate::forward_stream::close_carried_socket(&carried_socket);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "a listener carries two pipes",
                        ));
                    }
                    use std::os::windows::io::{FromRawHandle, OwnedHandle};
                    // SAFETY: `handle_value` is a pipe instance handle
                    // duplicated into this process for this record, and
                    // this takes its ownership.
                    let pipe_handle = unsafe { OwnedHandle::from_raw_handle(*handle_value as _) };
                    let listener = crate::transport::NamedPipeListener::from_carried_instance(
                        pipe_handle,
                        pipe_name,
                    )?;
                    pipe_listener = Some(ForwardPipeListener {
                        inner: std::sync::Arc::new(listener),
                    });
                }
                _ => {
                    crate::forward_stream::close_carried_socket(&carried_socket);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "this socket cannot rebuild a listener",
                    ));
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = &carried_socket;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no listener rebuild on this platform",
                ));
            }
        }
        #[cfg(unix)]
        if let Some(guard) = unix_guard {
            if !tcp_listeners.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a listener carries two kinds of socket",
                ));
            }
            return BoundForwardListener::from_unix_guard(guard);
        }
        #[cfg(windows)]
        if let Some(listener) = pipe_listener {
            if !tcp_listeners.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a listener carries two kinds of socket",
                ));
            }
            return Ok(BoundForwardListener::NamedPipe(listener));
        }
        if tcp_listeners.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a listener carries no socket",
            ));
        }
        BoundForwardListener::from_tcp_listeners(tcp_listeners)
    }

    /// A bound TCP listener from `listeners`: each one set non-blocking,
    /// with one new wake pair.
    ///
    /// # Errors
    /// The OS failure of setting a listener non-blocking or of creating
    /// the wake pair. The listeners close.
    fn from_tcp_listeners(listeners: Vec<TcpListener>) -> io::Result<BoundForwardListener> {
        for listener in &listeners {
            listener.set_nonblocking(true)?;
        }
        Ok(BoundForwardListener::Tcp {
            listeners,
            wake_pair: ListenerWakePair::create()?,
        })
    }

    /// A bound Unix listener from `guard`: its listener set non-blocking,
    /// with one new wake pair.
    ///
    /// # Errors
    /// The OS failure of setting the listener non-blocking or of creating
    /// the wake pair. The guard drops: the listener closes and its socket
    /// file is removed.
    #[cfg(unix)]
    fn from_unix_guard(guard: UnixListenGuard) -> io::Result<BoundForwardListener> {
        guard.listener.set_nonblocking(true)?;
        Ok(BoundForwardListener::Unix {
            guard,
            wake_pair: ListenerWakePair::create()?,
        })
    }

    /// Take the bound sockets as accept sources: one per TCP address,
    /// one for the other kinds. The TCP sources share one wake pair.
    #[must_use]
    pub fn into_accept_sources(self) -> Vec<AcceptSource> {
        match self {
            BoundForwardListener::Tcp {
                listeners,
                wake_pair,
            } => listeners
                .into_iter()
                .map(|listener| AcceptSource::Tcp {
                    listener,
                    wake_pair: std::sync::Arc::clone(&wake_pair),
                })
                .collect(),
            #[cfg(unix)]
            BoundForwardListener::Unix { guard, wake_pair } => {
                vec![AcceptSource::Unix { guard, wake_pair }]
            }
            #[cfg(windows)]
            BoundForwardListener::NamedPipe(listener) => {
                vec![AcceptSource::NamedPipe(listener)]
            }
        }
    }
}

/// The addresses a TCP listen end binds, before any port is taken.
fn resolve_tcp_bind_addresses(
    bind_address: Option<&str>,
    port: u16,
) -> Result<Vec<std::net::SocketAddr>, ForwardRegisterRefusal> {
    match bind_address {
        None => Ok(vec![
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        ]),
        Some("*") => Ok(vec![
            std::net::SocketAddr::from(([0, 0, 0, 0], port)),
            std::net::SocketAddr::from(([0; 8], port)),
        ]),
        Some(address_text) => {
            if address_text.starts_with('[') && address_text.ends_with(']') {
                let inner_address_text = &address_text[1..address_text.len() - 1];
                return resolve_tcp_bind_addresses(Some(inner_address_text), port);
            }
            let mut socket_addresses: Vec<std::net::SocketAddr> = Vec::new();
            let resolved_addresses = (address_text, port)
                .to_socket_addrs()
                .map_err(|_| ForwardRegisterRefusal::InvalidListenEnd)?;
            for socket_address in resolved_addresses {
                if !socket_addresses.contains(&socket_address) {
                    socket_addresses.push(socket_address);
                }
            }
            if socket_addresses.is_empty() {
                return Err(ForwardRegisterRefusal::InvalidListenEnd);
            }
            Ok(socket_addresses)
        }
    }
}

/// Refuse a TCP bind failure with the refusal its error kind names.
fn refuse_tcp_bind_error(bind_error: &io::Error, requested_port: u16) -> ForwardRegisterRefusal {
    match bind_error.kind() {
        io::ErrorKind::AddrInUse => ForwardRegisterRefusal::ListenPortTaken {
            port: requested_port,
        },
        io::ErrorKind::PermissionDenied => ForwardRegisterRefusal::ListenPermissionDenied {
            port: requested_port,
        },
        _ => ForwardRegisterRefusal::InvalidListenEnd,
    }
}

/// How many times a port-0 bind allocates a fresh port before it
/// refuses. Every attempt binds the first address to port 0 again,
/// so the kernel hands out a new ephemeral port: the port freed by
/// the failed attempt may be handed back, but the attempt is a new
/// allocation, never a retry of the same bind against the same
/// collided number. The bound keeps a taken second family from
/// looping forever.
const MAX_TCP_PORT_ALLOCATION_ATTEMPT_COUNT: usize = 4;

/// Whether a bind error names an address family this system does not
/// have: the address is not available, or the family/protocol is not
/// supported. Those are the errors a machine without IPv6 gives for
/// `::1`.
fn is_address_family_unavailable(bind_error: &io::Error) -> bool {
    if bind_error.kind() == io::ErrorKind::AddrNotAvailable {
        return true;
    }
    match bind_error.raw_os_error() {
        #[cfg(target_os = "linux")]
        Some(99 | 97 | 93) => true,
        #[cfg(target_os = "macos")]
        Some(49 | 47 | 46) => true,
        #[cfg(windows)]
        Some(10049 | 10047 | 10041) => true,
        _ => false,
    }
}

/// Bind one TCP listener on `socket_address`. An IPv6 address goes
/// through a socket this function creates itself so `IPV6_V6ONLY`
/// stands before the bind: Linux and macOS default a dual-stack
/// socket, so a wildcard IPv6 bind after the IPv4 bind would collide
/// on the same port (Windows defaults to off, and setting it there
/// changes nothing). IPv4 binds through std.
fn bind_tcp_listener(socket_address: std::net::SocketAddr) -> io::Result<TcpListener> {
    match socket_address {
        std::net::SocketAddr::V6(_) => bind_tcp_socket(socket_address, true),
        std::net::SocketAddr::V4(_) => TcpListener::bind(socket_address),
    }
}

/// Bind one TCP socket on `socket_address`, and listen on it when
/// `should_listen` is `true`. An IPv6 socket gets `IPV6_V6ONLY` before the
/// bind. The socket closes on exec: Linux creates it with `SOCK_CLOEXEC`, and
/// every other Unix system sets `FD_CLOEXEC` on it right after `socket`
/// returns. Unix only.
#[cfg(unix)]
fn bind_tcp_socket(
    socket_address: std::net::SocketAddr,
    should_listen: bool,
) -> io::Result<TcpListener> {
    use std::os::unix::io::FromRawFd;

    #[cfg(target_os = "linux")]
    let socket_type_flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let socket_type_flags = libc::SOCK_STREAM;
    let address_family = if socket_address.is_ipv6() {
        libc::AF_INET6
    } else {
        libc::AF_INET
    };
    // SAFETY: `socket` creates a stream socket or returns -1; no
    // pointers are involved.
    let socket_fd = unsafe { libc::socket(address_family, socket_type_flags, libc::IPPROTO_TCP) };
    if socket_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let close_on_error = |socket_fd: libc::c_int| {
        // SAFETY: `socket_fd` is the fd `socket` returned above and
        // nothing else owns it yet.
        unsafe {
            libc::close(socket_fd);
        }
    };
    #[cfg(not(target_os = "linux"))]
    if let Err(close_on_exec_error) =
        crate::forward_stream::set_descriptor_close_on_exec(socket_fd, true)
    {
        close_on_error(socket_fd);
        return Err(close_on_exec_error);
    }
    let only_ipv6: libc::c_int = 1;
    let v6only_result = if socket_address.is_ipv6() {
        // SAFETY: `only_ipv6` outlives the call and the length names its size.
        unsafe {
            libc::setsockopt(
                socket_fd,
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                (&only_ipv6 as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        }
    } else {
        0
    };
    if v6only_result != 0 {
        let set_error = io::Error::last_os_error();
        close_on_error(socket_fd);
        return Err(set_error);
    }
    // SO_REUSEADDR stands before the bind, as std's own bind sets it:
    // a restart rebinds a port a closed listener still holds briefly.
    let reuse_address: libc::c_int = 1;
    // SAFETY: same layout and lifetime as the `IPV6_V6ONLY` call above.
    let _ = unsafe {
        libc::setsockopt(
            socket_fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&reuse_address as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    let bind_result = match socket_address {
        std::net::SocketAddr::V4(address_v4) => {
            // SAFETY: an all-zero `sockaddr_in` is valid; every field this
            // bind reads is written below before the call.
            let mut socket_address_in: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            socket_address_in.sin_family =
                libc::sa_family_t::try_from(libc::AF_INET).expect("AF_INET fits a sa_family_t");
            socket_address_in.sin_port = address_v4.port().to_be();
            socket_address_in.sin_addr.s_addr = u32::from_ne_bytes(address_v4.ip().octets());
            // SAFETY: `socket_address_in` is fully written above and outlives
            // the call; its size is the bind length.
            unsafe {
                libc::bind(
                    socket_fd,
                    (&socket_address_in as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        std::net::SocketAddr::V6(address_v6) => {
            // SAFETY: an all-zero `sockaddr_in6` is valid; every field this
            // bind reads is written below before the call.
            let mut socket_address_in6: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            socket_address_in6.sin6_family =
                libc::sa_family_t::try_from(libc::AF_INET6).expect("AF_INET6 fits a sa_family_t");
            socket_address_in6.sin6_port = address_v6.port().to_be();
            socket_address_in6.sin6_flowinfo = address_v6.flowinfo();
            socket_address_in6.sin6_addr = libc::in6_addr {
                s6_addr: address_v6.ip().octets(),
            };
            socket_address_in6.sin6_scope_id = address_v6.scope_id();
            // SAFETY: `socket_address_in6` is fully written above and outlives
            // the call; its size is the bind length.
            unsafe {
                libc::bind(
                    socket_fd,
                    (&socket_address_in6 as *const libc::sockaddr_in6).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if bind_result != 0 {
        let bind_error = io::Error::last_os_error();
        close_on_error(socket_fd);
        return Err(bind_error);
    }
    let listen_result = if should_listen {
        // SAFETY: `listen` takes only the socket and a backlog.
        unsafe { libc::listen(socket_fd, 128) }
    } else {
        0
    };
    if listen_result != 0 {
        let listen_error = io::Error::last_os_error();
        close_on_error(socket_fd);
        return Err(listen_error);
    }
    // SAFETY: `socket_fd` is a live listening socket and nothing else
    // owns it; the listener takes ownership.
    Ok(unsafe { TcpListener::from_raw_fd(socket_fd) })
}

/// Bind one TCP socket on `socket_address`, and listen on it when
/// `should_listen` is `true`. An IPv6 socket gets `IPV6_V6ONLY` before the
/// bind. The socket is overlapped, and child processes do not inherit its
/// handle.
#[cfg(windows)]
fn bind_tcp_socket(
    socket_address: std::net::SocketAddr,
    should_listen: bool,
) -> io::Result<TcpListener> {
    use std::os::windows::io::FromRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        bind, closesocket, listen, setsockopt, WSASocketW, WSAStartup, AF_INET, AF_INET6, IN6_ADDR,
        IN6_ADDR_0, INVALID_SOCKET, IPPROTO_IPV6, IPPROTO_TCP, IPV6_V6ONLY, SOCKADDR, SOCKADDR_IN,
        SOCKADDR_IN6, SOCKADDR_IN6_0, SOCK_STREAM, WSADATA, WSA_FLAG_NO_HANDLE_INHERIT,
        WSA_FLAG_OVERLAPPED,
    };
    let address_family = if socket_address.is_ipv6() {
        AF_INET6
    } else {
        AF_INET
    };

    // Winsock stands initialized before the first raw `socket` call:
    // std initializes it inside its own net calls, and this bind may
    // be the process's first socket operation, so it runs here once.
    // A failed startup leaves the socket call below to report it.
    static WINSOCK_STARTUP: std::sync::Once = std::sync::Once::new();
    WINSOCK_STARTUP.call_once(|| {
        let mut winsock_data = WSADATA::default();
        // SAFETY: `winsock_data` outlives the call and holds the
        // structure WSAStartup fills.
        unsafe {
            WSAStartup(0x0202, &mut winsock_data);
        }
    });

    // SAFETY: `WSASocketW` creates a stream socket or returns
    // `INVALID_SOCKET`; the protocol info pointer is null, which it
    // accepts.
    let socket_handle = unsafe {
        WSASocketW(
            i32::from(address_family),
            SOCK_STREAM,
            IPPROTO_TCP,
            std::ptr::null(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if socket_handle == INVALID_SOCKET {
        return Err(io::Error::last_os_error());
    }
    let only_ipv6: i32 = 1;
    let v6only_result = if socket_address.is_ipv6() {
        // SAFETY: `only_ipv6` outlives the call and the length names its size.
        unsafe {
            setsockopt(
                socket_handle,
                IPPROTO_IPV6,
                IPV6_V6ONLY,
                (&only_ipv6 as *const i32).cast::<u8>(),
                std::mem::size_of::<i32>() as i32,
            )
        }
    } else {
        0
    };
    if v6only_result != 0 {
        let set_error = io::Error::last_os_error();
        // SAFETY: `socket_handle` is the socket `WSASocketW` returned above.
        unsafe {
            closesocket(socket_handle);
        }
        return Err(set_error);
    }
    let bind_result = match socket_address {
        std::net::SocketAddr::V4(address_v4) => {
            // SAFETY: an all-zero `SOCKADDR_IN` is valid; every field this
            // bind reads is written below before the call.
            let mut socket_address_in: SOCKADDR_IN = unsafe { std::mem::zeroed() };
            socket_address_in.sin_family = AF_INET;
            socket_address_in.sin_port = address_v4.port().to_be();
            socket_address_in.sin_addr.S_un.S_addr = u32::from_ne_bytes(address_v4.ip().octets());
            // SAFETY: `socket_address_in` is fully written above and outlives
            // the call; its size is the bind length.
            unsafe {
                bind(
                    socket_handle,
                    (&socket_address_in as *const SOCKADDR_IN).cast::<SOCKADDR>(),
                    std::mem::size_of::<SOCKADDR_IN>() as i32,
                )
            }
        }
        std::net::SocketAddr::V6(address_v6) => {
            let socket_address_in6 = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: address_v6.port().to_be(),
                sin6_flowinfo: address_v6.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: address_v6.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: address_v6.scope_id(),
                },
            };
            // SAFETY: `socket_address_in6` is fully written above and outlives
            // the call; its size is the bind length.
            unsafe {
                bind(
                    socket_handle,
                    (&socket_address_in6 as *const SOCKADDR_IN6).cast::<SOCKADDR>(),
                    std::mem::size_of::<SOCKADDR_IN6>() as i32,
                )
            }
        }
    };
    if bind_result != 0 {
        let bind_error = io::Error::last_os_error();
        // SAFETY: `socket_handle` is the socket `WSASocketW` returned above.
        unsafe {
            closesocket(socket_handle);
        }
        return Err(bind_error);
    }
    let listen_result = if should_listen {
        // SAFETY: `listen` takes only the socket and a backlog.
        unsafe { listen(socket_handle, 128) }
    } else {
        0
    };
    if listen_result != 0 {
        let listen_error = io::Error::last_os_error();
        // SAFETY: `socket_handle` is the socket `WSASocketW` returned above.
        unsafe {
            closesocket(socket_handle);
        }
        return Err(listen_error);
    }
    // SAFETY: `socket_handle` is a live listening socket and nothing
    // else owns it; the listener takes ownership. The cast to
    // `RawSocket` (u64) from windows-sys `SOCKET` (usize) is lossless
    // on every Windows target: equal width on 64-bit, zero-extending
    // on 32-bit.
    Ok(unsafe { TcpListener::from_raw_socket(socket_handle as std::os::windows::io::RawSocket) })
}

/// Bind one TCP socket where no socket API sets a flag before the bind:
/// std's bind, which also listens.
#[cfg(not(any(unix, windows)))]
fn bind_tcp_socket(
    socket_address: std::net::SocketAddr,
    _should_listen: bool,
) -> io::Result<TcpListener> {
    TcpListener::bind(socket_address)
}

/// Whether another socket holds `0.0.0.0` or `::` on `port`. macOS and
/// Windows let a loopback bind succeed beside such a socket, and the loopback
/// socket then takes its `localhost` connections. Linux refuses that
/// loopback bind itself.
#[cfg(not(target_os = "linux"))]
fn is_wildcard_port_held(port: u16) -> bool {
    [
        std::net::SocketAddr::from(([0, 0, 0, 0], port)),
        std::net::SocketAddr::from(([0; 8], port)),
    ]
    .into_iter()
    .any(|wildcard_address| {
        bind_tcp_socket(wildcard_address, false)
            .is_err_and(|bind_error| bind_error.kind() == io::ErrorKind::AddrInUse)
    })
}

/// Bind a TCP listen end. With port 0 the first address allocated a
/// free port and the rest take that port; when the allocated port is
/// taken on a later family, every listener of the attempt closes and
/// allocation starts again, at most
/// [`MAX_TCP_PORT_ALLOCATION_ATTEMPT_COUNT`] times. A family the
/// system does not have is skipped; the bind refuses only when no
/// family binds.
fn bind_tcp_listen_end(
    bind_address: Option<&str>,
    requested_port: u16,
) -> Result<BoundForwardListener, ForwardRegisterRefusal> {
    let socket_addresses = resolve_tcp_bind_addresses(bind_address, requested_port)?;
    let mut last_allocated_port: u16 = 0;
    for _attempt_index in 0..MAX_TCP_PORT_ALLOCATION_ATTEMPT_COUNT {
        let mut listeners: Vec<TcpListener> = Vec::with_capacity(socket_addresses.len());
        let mut bound_port = requested_port;
        let mut has_allocation_collided = false;
        let mut bind_refusal: Option<ForwardRegisterRefusal> = None;
        for socket_address in &socket_addresses {
            let target_address = std::net::SocketAddr::new(socket_address.ip(), bound_port);
            match bind_tcp_listener(target_address) {
                Ok(listener) => {
                    if bound_port == 0 {
                        bound_port = listener
                            .local_addr()
                            .map(|bound_address| bound_address.port())
                            .unwrap_or(0);
                        last_allocated_port = bound_port;
                    }
                    listeners.push(listener);
                }
                Err(bind_error) if is_address_family_unavailable(&bind_error) => {
                    continue;
                }
                Err(bind_error) => {
                    if requested_port == 0 && bind_error.kind() == io::ErrorKind::AddrInUse {
                        has_allocation_collided = true;
                    } else {
                        let refusal_port = if bound_port != 0 {
                            bound_port
                        } else {
                            requested_port
                        };
                        bind_refusal = Some(refuse_tcp_bind_error(&bind_error, refusal_port));
                    }
                    break;
                }
            }
        }
        if let Some(bind_refusal) = bind_refusal {
            return Err(bind_refusal);
        }
        #[cfg(not(target_os = "linux"))]
        if bind_address.is_none() && requested_port != 0 && is_wildcard_port_held(requested_port) {
            return Err(ForwardRegisterRefusal::ListenPortTaken {
                port: requested_port,
            });
        }
        if has_allocation_collided {
            continue;
        }
        if listeners.is_empty() {
            return Err(ForwardRegisterRefusal::InvalidListenEnd);
        }
        return BoundForwardListener::from_tcp_listeners(listeners)
            .map_err(|setup_error| refuse_tcp_bind_error(&setup_error, bound_port));
    }
    if last_allocated_port != 0 {
        Err(ForwardRegisterRefusal::ListenPortTaken {
            port: last_allocated_port,
        })
    } else {
        Err(ForwardRegisterRefusal::InvalidListenEnd)
    }
}

/// Bind a Unix listen end: parents at `0700`, the socket at `0600`.
#[cfg(unix)]
fn bind_unix_listen_end(
    socket_path_names: &[String],
) -> Result<BoundForwardListener, ForwardRegisterRefusal> {
    let socket_path = validate_unix_socket_path(socket_path_names)
        .map_err(|_| ForwardRegisterRefusal::InvalidListenEnd)?;
    if socket_path.symlink_metadata().is_ok() {
        return Err(ForwardRegisterRefusal::ListenPathTaken {
            socket_path_names: socket_path_names.to_vec(),
        });
    }
    if let Some(parent_path) = socket_path.parent() {
        create_parent_directories_0700(parent_path)
            .map_err(|_| ForwardRegisterRefusal::InvalidListenEnd)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).map_err(|bind_error| {
        if bind_error.kind() == io::ErrorKind::AddrInUse {
            ForwardRegisterRefusal::ListenPathTaken {
                socket_path_names: socket_path_names.to_vec(),
            }
        } else {
            ForwardRegisterRefusal::InvalidListenEnd
        }
    })?;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).is_err() {
        drop(listener);
        let _ = std::fs::remove_file(&socket_path);
        return Err(ForwardRegisterRefusal::InvalidListenEnd);
    }
    let socket_metadata = socket_path
        .symlink_metadata()
        .map_err(|_| ForwardRegisterRefusal::InvalidListenEnd)?;
    BoundForwardListener::from_unix_guard(UnixListenGuard {
        listener,
        socket_path,
        device: socket_metadata.dev(),
        inode: socket_metadata.ino(),
    })
    .map_err(|_| ForwardRegisterRefusal::InvalidListenEnd)
}

/// Create each missing parent folder of `parent_path` at mode `0700`.
/// Existing folders keep their mode.
#[cfg(unix)]
fn create_parent_directories_0700(parent_path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut current_path = std::path::PathBuf::from("/");
    for component in parent_path.components() {
        if let std::path::Component::Normal(component_name) = component {
            current_path.push(component_name);
            if current_path.symlink_metadata().is_err() {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&current_path)?;
            }
        }
    }
    Ok(())
}

/// Bind a Unix listen end where Unix sockets do not exist.
#[cfg(not(unix))]
fn bind_unix_listen_end(
    _socket_path_names: &[String],
) -> Result<BoundForwardListener, ForwardRegisterRefusal> {
    Err(ForwardRegisterRefusal::EndKindNotSupported)
}

/// Bind a named pipe listen end that admits this account alone.
#[cfg(windows)]
fn bind_named_pipe_listen_end(
    pipe_name: &str,
) -> Result<BoundForwardListener, ForwardRegisterRefusal> {
    if pipe_name.is_empty() || pipe_name.contains('\\') || pipe_name.contains('\0') {
        return Err(ForwardRegisterRefusal::InvalidListenEnd);
    }
    let listener = crate::transport::bind_forward_pipe_listener(pipe_name).map_err(|_| {
        ForwardRegisterRefusal::PipeTaken {
            pipe_name: pipe_name.to_string(),
        }
    })?;
    Ok(BoundForwardListener::NamedPipe(ForwardPipeListener {
        inner: std::sync::Arc::new(listener),
    }))
}

/// Bind a named pipe listen end where named pipes do not exist.
#[cfg(not(windows))]
fn bind_named_pipe_listen_end(
    _pipe_name: &str,
) -> Result<BoundForwardListener, ForwardRegisterRefusal> {
    Err(ForwardRegisterRefusal::EndKindNotSupported)
}

impl AcceptSource {
    /// Whether a connection this source accepts must come from this
    /// machine's current user: a TCP source bound to a loopback address,
    /// or one whose address cannot be read, and a Unix source. A TCP
    /// source bound to another address admits every connection that
    /// reaches it. A named pipe admits this account alone by its
    /// descriptor, at creation.
    #[must_use]
    pub fn needs_peer_owner_check(&self) -> bool {
        match self {
            AcceptSource::Tcp { listener, .. } => listener
                .local_addr()
                .map_or(true, |socket_address| socket_address.ip().is_loopback()),
            #[cfg(unix)]
            AcceptSource::Unix { .. } => true,
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => false,
        }
    }
}

/// Whether a listen end names an explicit bind address.
#[must_use]
pub fn is_explicit_bind(listen_end: &ForwardListenEnd) -> bool {
    matches!(
        listen_end,
        ForwardListenEnd::Tcp {
            bind_address: Some(_),
            ..
        }
    )
}

/// Whether a listen end names a bind address that other machines reach:
/// any bind address other than `localhost` and a loopback IP literal,
/// bracketed or not.
///
/// Example — `*` and `192.168.1.20` give `true`; `127.0.0.1`,
/// `[::1]` and no bind address give `false`.
#[must_use]
pub fn is_reachable_from_other_machines(listen_end: &ForwardListenEnd) -> bool {
    let ForwardListenEnd::Tcp {
        bind_address: Some(bind_address_text),
        ..
    } = listen_end
    else {
        return false;
    };
    let unbracketed_address_text = bind_address_text
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .unwrap_or(bind_address_text);
    let is_loopback_address = unbracketed_address_text.eq_ignore_ascii_case("localhost")
        || unbracketed_address_text
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip_address| ip_address.is_loopback());
    !is_loopback_address
}

/// Whether the peer of one accepted socket runs as the current user.
/// A named pipe admits this account alone by its descriptor, at
/// creation.
#[must_use]
pub fn is_accepted_peer_owned_by_current_user(accepted_socket: &AcceptedForwardSocket) -> bool {
    match accepted_socket {
        AcceptedForwardSocket::Tcp(stream) => {
            koshi_host::socket_table::is_tcp_peer_owned_by_current_user(stream)
        }
        #[cfg(unix)]
        AcceptedForwardSocket::Unix(stream) => {
            koshi_host::socket_table::is_unix_peer_owned_by_current_user(stream)
        }
        #[cfg(windows)]
        AcceptedForwardSocket::NamedPipe(_) => true,
    }
}

/// What one accepted connection opens its stream on.
#[derive(Clone)]
pub struct ForwardAcceptSnapshot {
    /// The engine the stream opens on.
    pub engine: ForwardStreamEngine,
    /// The forward record the stream belongs to, or `None` while the
    /// record is not registered on the engine's connection.
    pub forward_id: Option<u64>,
}

/// What an accept snapshot tells the loop.
pub enum ForwardAcceptSnapshotOutcome {
    /// Open the stream on this snapshot.
    Open(ForwardAcceptSnapshot),
    /// No engine stands: wait for the listener's next change.
    NoEngine,
    /// The listener ended; the loop returns.
    Ended,
}

/// A connection an accept loop holds unopened when it leaves on a pause:
/// accepted whole, or already split for its stream threads.
#[derive(Debug)]
pub enum PendingAcceptedSocket {
    /// Accepted and peer-checked, not yet split.
    Accepted(AcceptedForwardSocket),
    /// Split, peer-checked, waiting for its stream to open.
    Split(SplitStreamSocket),
}

impl PendingAcceptedSocket {
    /// The carried form of this pending connection's socket, for a restart
    /// carry. The socket itself stays with the holder.
    ///
    /// # Errors
    /// The OS failure of duplicating the socket toward the target process.
    pub fn get_carried_socket(&self, target_process_id: u32) -> io::Result<CarriedSocket> {
        match self {
            PendingAcceptedSocket::Accepted(accepted_socket) => {
                accepted_socket.get_carried_socket(target_process_id)
            }
            PendingAcceptedSocket::Split(split_socket) => {
                split_socket.get_carried_socket(target_process_id)
            }
        }
    }

    /// The Unix descriptor of this pending connection's socket, when it
    /// has one.
    #[cfg(unix)]
    #[must_use]
    pub fn get_unix_descriptor(&self) -> Option<i32> {
        match self {
            PendingAcceptedSocket::Accepted(accepted_socket) => {
                accepted_socket.get_unix_descriptor()
            }
            PendingAcceptedSocket::Split(split_socket) => split_socket.get_unix_descriptor(),
        }
    }
}

impl AcceptedForwardSocket {
    /// The carried form of this socket, for a restart carry. The socket
    /// itself stays with the holder.
    ///
    /// # Errors
    /// The OS failure of duplicating the socket toward the target process.
    pub fn get_carried_socket(&self, target_process_id: u32) -> io::Result<CarriedSocket> {
        match self {
            AcceptedForwardSocket::Tcp(stream) => {
                crate::forward_stream::stream_socket::carried_socket_from_tcp_stream(
                    stream,
                    target_process_id,
                )
            }
            #[cfg(unix)]
            AcceptedForwardSocket::Unix(stream) => {
                Ok(crate::forward_stream::stream_socket::carried_socket_from_unix_stream(stream))
            }
            #[cfg(windows)]
            AcceptedForwardSocket::NamedPipe(stream) => {
                crate::forward_stream::stream_socket::carried_socket_from_named_pipe_stream(
                    stream,
                    target_process_id,
                )
            }
        }
    }

    /// The Unix descriptor of this socket, when it has one.
    #[cfg(unix)]
    #[must_use]
    pub fn get_unix_descriptor(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        match self {
            AcceptedForwardSocket::Tcp(stream) => Some(stream.as_raw_fd()),
            AcceptedForwardSocket::Unix(stream) => Some(stream.as_raw_fd()),
            #[cfg(windows)]
            AcceptedForwardSocket::NamedPipe(_) => None,
        }
    }
}

impl AcceptSource {
    /// The carried form of this listener socket, for a restart carry. The
    /// listener itself stays with the holder.
    ///
    /// # Errors
    /// The OS failure of duplicating the socket toward the target process.
    pub fn get_carried_socket(&self, _target_process_id: u32) -> io::Result<CarriedSocket> {
        match self {
            AcceptSource::Tcp { listener, .. } => {
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    Ok(CarriedSocket::UnixStream {
                        descriptor: listener.as_raw_fd(),
                        socket_kind: CarriedSocketKind::Tcp,
                    })
                }
                #[cfg(windows)]
                {
                    use std::os::windows::io::{AsRawSocket, AsSocket};
                    crate::forward_stream::stream_socket::duplicate_tcp_socket_to_process(
                        listener.as_socket().as_raw_socket(),
                        _target_process_id,
                    )
                    .map(|protocol_info_bytes| CarriedSocket::WindowsTcp {
                        protocol_info_bytes_base64:
                            crate::forward_stream::stream_socket::encode_carried_bytes(
                                &protocol_info_bytes,
                            ),
                        is_listener: true,
                    })
                }
            }
            #[cfg(unix)]
            AcceptSource::Unix { guard, .. } => {
                use std::os::fd::AsRawFd;
                Ok(CarriedSocket::UnixListener {
                    descriptor: guard.listener.as_raw_fd(),
                    socket_path_names: socket_path_to_names(&guard.socket_path),
                    device: guard.device,
                    inode: guard.inode,
                })
            }
            #[cfg(windows)]
            AcceptSource::NamedPipe(listener) => Ok(CarriedSocket::WindowsPipe {
                handle_value: crate::forward_stream::stream_socket::duplicate_handle_to_process(
                    listener.get_current_listening_instance_handle_value(),
                    _target_process_id,
                )?,
                is_listener: true,
                pipe_name: Some(listener.get_pipe_name()),
            }),
            #[cfg(not(any(unix, windows)))]
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no listener socket kind on this platform",
            )),
        }
    }

    /// The Unix descriptor of this listener socket, when it has one.
    #[cfg(unix)]
    #[must_use]
    pub fn get_unix_descriptor(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        match self {
            AcceptSource::Tcp { listener, .. } => Some(listener.as_raw_fd()),
            AcceptSource::Unix { guard, .. } => Some(guard.listener.as_raw_fd()),
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => None,
        }
    }
}

/// Run one forward accept loop until `signal` stops or pauses: wait on
/// `accept_source`, then open one stream per accepted connection. A TCP
/// or Unix source waits for a connection or a byte on its wake pair; a
/// stop and a pause each write one byte there. A pipe source blocks in
/// its accept, and a stop or a pause stops that accept. A connection the
/// peer owner check refuses is dropped
/// ([`AcceptSource::needs_peer_owner_check`]).
///
/// The loop returns its `accept_source` and the pending connections
/// still unopened when it leaves. On a stop the source comes back with
/// no pending socket. On a pause the source comes back with every
/// connection it accepted and held unopened, and its listen backlog
/// holds only connections that peers made. A pipe source comes back from
/// a pause with its accept stop cleared: a new accept loop on it waits for
/// a caller again.
///
/// For each accepted connection, `snapshot` is read after the accept, and
/// again after every wait: the stream opens on the engine and the record
/// the listener holds at that moment. While no engine stands, while the
/// engine is closed, while no link stands, or while the engine does not
/// hold the record, the loop keeps the connection and waits for the
/// engine's or the listener's next change. A connection the engine
/// refuses at its stream limit is dropped. The loop opens one connection
/// at a time and never waits for the peer's answer to an open.
pub fn run_forward_accept_loop<F>(
    snapshot: F,
    accept_source: AcceptSource,
    signal: ForwardListenerSignal,
) -> (AcceptSource, Vec<PendingAcceptedSocket>)
where
    F: Fn() -> ForwardAcceptSnapshotOutcome,
{
    run_forward_accept_loop_with_pending(snapshot, accept_source, signal, Vec::new())
}

/// Run one forward accept loop, offering each socket of `pending` first,
/// in order, exactly as if the loop had just accepted it. The returned
/// pending sockets are the ones still unopened when the loop leaves.
pub fn run_forward_accept_loop_with_pending<F>(
    snapshot: F,
    accept_source: AcceptSource,
    signal: ForwardListenerSignal,
    pending_sockets: Vec<PendingAcceptedSocket>,
) -> (AcceptSource, Vec<PendingAcceptedSocket>)
where
    F: Fn() -> ForwardAcceptSnapshotOutcome,
{
    let accept_waker = accept_source.create_accept_waker();
    let wake_waker_ids: [usize; 2] = [
        signal.register_stop_waker(std::sync::Arc::clone(&accept_waker)),
        signal.register_pause_waker(accept_waker),
    ];
    let needs_peer_owner_check = accept_source.needs_peer_owner_check();
    let mut pending_sockets: std::collections::VecDeque<PendingAcceptedSocket> =
        pending_sockets.into();
    let loop_return = loop {
        if signal.is_stopped() {
            break (accept_source, Vec::new());
        }
        if signal.is_paused() {
            break (
                accept_source,
                pending_sockets.into_iter().collect::<Vec<_>>(),
            );
        }
        if let Some(pending_socket) = pending_sockets.pop_front() {
            match offer_pending_socket(&snapshot, &signal, pending_socket) {
                OfferPendingOutcome::Continue => continue,
                OfferPendingOutcome::Paused(split_socket) => {
                    pending_sockets.push_front(PendingAcceptedSocket::Split(split_socket));
                    break (
                        accept_source,
                        pending_sockets.into_iter().collect::<Vec<_>>(),
                    );
                }
            }
        }
        match accept_source.wait_for_connection_or_wake() {
            SocketWaitOutcome::WakeReady => {
                if !signal.is_stopped() && !signal.is_paused() {
                    accept_source.read_wake_byte();
                }
                continue;
            }
            SocketWaitOutcome::SocketReady => {}
            SocketWaitOutcome::Failed => continue,
        }
        let Ok(accepted_socket) = accept_source.accept_one() else {
            continue;
        };
        if signal.is_stopped() {
            break (accept_source, Vec::new());
        }
        if needs_peer_owner_check && !is_accepted_peer_owned_by_current_user(&accepted_socket) {
            continue;
        }
        if signal.is_paused() {
            break (
                accept_source,
                vec![PendingAcceptedSocket::Accepted(accepted_socket)],
            );
        }
        let Ok(split_socket) = split_stream_socket(StreamSocket::from(accepted_socket)) else {
            continue;
        };
        if let OpenAcceptedOutcome::Paused(split_socket) =
            open_accepted_stream(&snapshot, &signal, split_socket)
        {
            break (
                accept_source,
                vec![PendingAcceptedSocket::Split(split_socket)],
            );
        }
    };
    for wake_waker_id in wake_waker_ids {
        signal.remove_waker(wake_waker_id);
    }
    if !signal.is_stopped() {
        loop_return.0.clear_pause_stop();
    }
    loop_return
}

/// What offering one pending connection ended with.
enum OfferPendingOutcome {
    /// The connection opened, was dropped, or the listener ended.
    Continue,
    /// A pause arrived while it waited; its split socket comes back.
    Paused(SplitStreamSocket),
}

/// Offer one pending connection, which passed the peer owner check when
/// it was accepted: split it when it is whole, then open its stream.
fn offer_pending_socket<F>(
    snapshot: &F,
    signal: &ForwardListenerSignal,
    pending_socket: PendingAcceptedSocket,
) -> OfferPendingOutcome
where
    F: Fn() -> ForwardAcceptSnapshotOutcome,
{
    let split_socket = match pending_socket {
        PendingAcceptedSocket::Split(split_socket) => split_socket,
        PendingAcceptedSocket::Accepted(accepted_socket) => {
            match split_stream_socket(StreamSocket::from(accepted_socket)) {
                Ok(split_socket) => split_socket,
                Err(_) => return OfferPendingOutcome::Continue,
            }
        }
    };
    match open_accepted_stream(snapshot, signal, split_socket) {
        OpenAcceptedOutcome::Finished => OfferPendingOutcome::Continue,
        OpenAcceptedOutcome::Paused(split_socket) => OfferPendingOutcome::Paused(split_socket),
    }
}

/// What opening one accepted connection ended with.
enum OpenAcceptedOutcome {
    /// The stream opened, was refused at the limit, or the listener ended.
    Finished,
    /// A pause arrived while it waited for its stream; the split socket
    /// comes back unopened.
    Paused(SplitStreamSocket),
}

/// Open one stream for an accepted connection, waiting while it cannot
/// open yet. Returns once the stream opened, the engine refused it at its
/// stream limit, the listener ended, the signal stopped, or a pause
/// arrived with the socket unopened.
fn open_accepted_stream<F>(
    snapshot: &F,
    signal: &ForwardListenerSignal,
    mut split_socket: SplitStreamSocket,
) -> OpenAcceptedOutcome
where
    F: Fn() -> ForwardAcceptSnapshotOutcome,
{
    loop {
        let seen_signal_change_count = signal.get_change_count();
        if signal.is_stopped() {
            return OpenAcceptedOutcome::Finished;
        }
        if signal.is_paused() {
            return OpenAcceptedOutcome::Paused(split_socket);
        }
        let forward_snapshot = match snapshot() {
            ForwardAcceptSnapshotOutcome::Ended => return OpenAcceptedOutcome::Finished,
            ForwardAcceptSnapshotOutcome::NoEngine => {
                signal.wait_for_change(seen_signal_change_count);
                continue;
            }
            ForwardAcceptSnapshotOutcome::Open(forward_snapshot) => forward_snapshot,
        };
        let Some(forward_id) = forward_snapshot.forward_id else {
            wait_for_engine_or_listener_change(
                &forward_snapshot.engine,
                forward_snapshot.engine.get_change_count(),
                signal,
                seen_signal_change_count,
            );
            continue;
        };
        match forward_snapshot
            .engine
            .open_stream(split_socket, forward_id)
        {
            Ok(_) | Err(StreamOpenRefusal::StreamLimitReached) => {
                return OpenAcceptedOutcome::Finished;
            }
            Err(StreamOpenRefusal::NotReady {
                split_socket: returned_split_socket,
                change_count,
            }) => {
                split_socket = returned_split_socket;
                wait_for_engine_or_listener_change(
                    &forward_snapshot.engine,
                    change_count,
                    signal,
                    seen_signal_change_count,
                );
            }
            Err(StreamOpenRefusal::EngineClosed {
                split_socket: returned_split_socket,
            }) => {
                split_socket = returned_split_socket;
                signal.wait_for_change(seen_signal_change_count);
            }
        }
    }
}

/// Block until `engine`'s change count differs from
/// `seen_engine_change_count`, the engine closes, or `signal` stops or its
/// change count differs from `seen_signal_change_count`. A change waker on
/// `signal` wakes the engine wait for the time of the call.
fn wait_for_engine_or_listener_change(
    engine: &ForwardStreamEngine,
    seen_engine_change_count: u64,
    signal: &ForwardListenerSignal,
    seen_signal_change_count: u64,
) {
    let engine_for_waker = engine.clone();
    let waker_id = signal.register_change_waker(std::sync::Arc::new(move || {
        engine_for_waker.wake_waiters();
    }));
    engine.wait_for_change(seen_engine_change_count, &|| {
        signal.is_stopped() || signal.get_change_count() != seen_signal_change_count
    });
    signal.remove_waker(waker_id);
}
