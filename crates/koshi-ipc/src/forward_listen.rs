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
    split_stream_socket, ForwardListenEnd, ForwardRegisterRefusal, ForwardStreamEngine,
    SplitStreamSocket, StreamOpenRefusal, StreamSocket,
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
}

/// A bound listen end, before its accept threads take it.
#[derive(Debug)]
pub enum BoundForwardListener {
    /// TCP listeners, one per bound address, in bind order.
    Tcp(Vec<TcpListener>),
    /// A Unix listener. Unix only.
    #[cfg(unix)]
    Unix(UnixListenGuard),
    /// A named pipe listener. Windows only.
    #[cfg(windows)]
    NamedPipe(ForwardPipeListener),
}

/// One socket an accept thread owns.
pub enum AcceptSource {
    /// A TCP listener.
    Tcp(TcpListener),
    /// A Unix listener. Unix only.
    #[cfg(unix)]
    Unix(UnixListenGuard),
    /// A named pipe listener. Windows only. Its accept blocks until a
    /// caller opens the pipe.
    #[cfg(windows)]
    NamedPipe(ForwardPipeListener),
}

impl std::fmt::Debug for AcceptSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcceptSource::Tcp(listener) => formatter.debug_tuple("Tcp").field(listener).finish(),
            #[cfg(unix)]
            AcceptSource::Unix(listener) => formatter.debug_tuple("Unix").field(listener).finish(),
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
    /// Accept one connection. A TCP or Unix source in non-blocking
    /// mode answers `WouldBlock` when no connection waits; a pipe
    /// source blocks until a caller opens it.
    pub fn accept_one(&self) -> io::Result<AcceptedForwardSocket> {
        match self {
            AcceptSource::Tcp(listener) => {
                let (stream, _) = listener.accept()?;
                Ok(AcceptedForwardSocket::Tcp(stream))
            }
            #[cfg(unix)]
            AcceptSource::Unix(guard) => {
                let (stream, _) = guard.listener.accept()?;
                Ok(AcceptedForwardSocket::Unix(stream))
            }
            #[cfg(windows)]
            AcceptSource::NamedPipe(listener) => {
                Ok(AcceptedForwardSocket::NamedPipe(listener.accept()?))
            }
        }
    }

    /// Set non-blocking mode on a TCP or Unix source. A pipe source
    /// has no non-blocking accept; the call does nothing there.
    pub fn set_non_blocking(&self, is_non_blocking: bool) -> io::Result<()> {
        match self {
            AcceptSource::Tcp(listener) => listener.set_nonblocking(is_non_blocking),
            #[cfg(unix)]
            AcceptSource::Unix(guard) => guard.listener.set_nonblocking(is_non_blocking),
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => Ok(()),
        }
    }
}

/// A wake callback a listener signal runs.
pub(crate) type ListenerWaker = std::sync::Arc<dyn Fn() + Send + Sync>;

/// When a registered waker runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenerWakerKind {
    /// On [`ForwardListenerSignal::request_stop`] only: the dummy
    /// connection or the pipe stop that ends a blocked accept.
    StopOnly,
    /// On a stop and on [`ForwardListenerSignal::notify_change`]: the
    /// wake of an engine wait.
    StopAndChange,
}

/// The signal a listener's owner shares with the listener's accept
/// threads: a stop flag, a change count the owner raises when the
/// engine or the record the listener opens streams for changes, and the
/// wakers a stop or a change runs.
#[derive(Debug, Clone)]
pub struct ForwardListenerSignal {
    state: std::sync::Arc<ForwardListenerSignalState>,
}

/// The stop flag and the change count, under one lock.
#[derive(Debug, Default)]
struct ListenerSignalFlags {
    is_stopped: bool,
    change_count: u64,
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

    /// Ask every accept thread holding this signal to stop. Every
    /// registered waker runs after the flag stands, outside every lock.
    pub fn request_stop(&self) {
        self.lock_flags().is_stopped = true;
        self.state.flags_condvar.notify_all();
        self.run_wakers(&[
            ListenerWakerKind::StopOnly,
            ListenerWakerKind::StopAndChange,
        ]);
    }

    /// Raise the change count: the listener's engine or record changed.
    /// Every waiter of [`Self::wait_for_change`] wakes, and every waker
    /// registered with [`Self::register_change_waker`] runs, outside
    /// every lock.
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

    /// Remove the waker `waker_id`, which then never runs.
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
        let wakers_to_run: Vec<ListenerWaker> = self
            .lock_wakers()
            .waker_entries
            .iter()
            .filter(|(_, waker_kind, _)| waker_kinds.contains(waker_kind))
            .map(|(_, _, waker)| std::sync::Arc::clone(waker))
            .collect();
        for waker in wakers_to_run {
            waker();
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
/// With no bind address a TCP end binds `127.0.0.1` and `::1`. With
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
            BoundForwardListener::Tcp(listeners),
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

impl BoundForwardListener {
    /// Take the bound sockets as accept sources: one per TCP address,
    /// one for the other kinds.
    #[must_use]
    pub fn into_accept_sources(self) -> Vec<AcceptSource> {
        match self {
            BoundForwardListener::Tcp(listeners) => {
                listeners.into_iter().map(AcceptSource::Tcp).collect()
            }
            #[cfg(unix)]
            BoundForwardListener::Unix(listener) => vec![AcceptSource::Unix(listener)],
            #[cfg(windows)]
            BoundForwardListener::NamedPipe(listener) => {
                vec![AcceptSource::NamedPipe(listener)]
            }
        }
    }

    /// The port a bound TCP listener set listens on.
    #[must_use]
    pub fn bound_tcp_port(&self) -> Option<u16> {
        match self {
            BoundForwardListener::Tcp(listeners) => listeners
                .first()
                .and_then(|listener| listener.local_addr().ok())
                .map(|socket_address| socket_address.port()),
            _ => None,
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
        std::net::SocketAddr::V6(address_v6) => bind_ipv6_tcp_listener(address_v6),
        std::net::SocketAddr::V4(_) => TcpListener::bind(socket_address),
    }
}

/// Bind one IPv6 TCP listener with `IPV6_V6ONLY` set before the bind.
/// Unix only.
#[cfg(unix)]
fn bind_ipv6_tcp_listener(address_v6: std::net::SocketAddrV6) -> io::Result<TcpListener> {
    use std::os::unix::io::FromRawFd;

    // SAFETY: `socket` creates a stream socket or returns -1; no
    // pointers are involved.
    #[cfg(target_os = "linux")]
    let socket_type_flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let socket_type_flags = libc::SOCK_STREAM;
    // SAFETY: `socket` creates a stream socket or returns -1; no
    // pointers are involved.
    let socket_fd = unsafe { libc::socket(libc::AF_INET6, socket_type_flags, libc::IPPROTO_TCP) };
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
    let only_ipv6: libc::c_int = 1;
    // SAFETY: `only_ipv6` outlives the call and the length names its
    // size; the level and option name the IPv6-only flag.
    let v6only_result = unsafe {
        libc::setsockopt(
            socket_fd,
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            (&only_ipv6 as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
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
    let bind_result = unsafe {
        libc::bind(
            socket_fd,
            (&socket_address_in6 as *const libc::sockaddr_in6).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        )
    };
    if bind_result != 0 {
        let bind_error = io::Error::last_os_error();
        close_on_error(socket_fd);
        return Err(bind_error);
    }
    // SAFETY: `socket` returned `socket_fd` and the bind above left it
    // listening-ready; `listen` takes only the fd and a backlog.
    let listen_result = unsafe { libc::listen(socket_fd, 128) };
    if listen_result != 0 {
        let listen_error = io::Error::last_os_error();
        close_on_error(socket_fd);
        return Err(listen_error);
    }
    // SAFETY: `socket_fd` is a live listening socket and nothing else
    // owns it; the listener takes ownership.
    Ok(unsafe { TcpListener::from_raw_fd(socket_fd) })
}

/// Bind one IPv6 TCP listener with `IPV6_V6ONLY` set before the bind.
/// Windows defaults the flag on; setting it changes nothing there and
/// keeps one rule for every OS.
#[cfg(windows)]
fn bind_ipv6_tcp_listener(address_v6: std::net::SocketAddrV6) -> io::Result<TcpListener> {
    use std::os::windows::io::FromRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        bind, closesocket, listen, setsockopt, socket, WSAStartup, AF_INET6, IN6_ADDR, IN6_ADDR_0,
        INVALID_SOCKET, IPPROTO_IPV6, IPPROTO_TCP, IPV6_V6ONLY, SOCKADDR_IN6, SOCKADDR_IN6_0,
        SOCK_STREAM, WSADATA,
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

    // SAFETY: `socket` creates a stream socket or returns
    // `INVALID_SOCKET`; no pointers are involved.
    let socket_handle = unsafe { socket(AF_INET6 as i32, SOCK_STREAM, IPPROTO_TCP) };
    if socket_handle == INVALID_SOCKET {
        return Err(io::Error::last_os_error());
    }
    let only_ipv6: i32 = 1;
    // SAFETY: `only_ipv6` outlives the call and the length names its
    // size; the level and option name the IPv6-only flag.
    let v6only_result = unsafe {
        setsockopt(
            socket_handle,
            IPPROTO_IPV6,
            IPV6_V6ONLY,
            (&only_ipv6 as *const i32).cast::<u8>(),
            std::mem::size_of::<i32>() as i32,
        )
    };
    if v6only_result != 0 {
        let set_error = io::Error::last_os_error();
        // SAFETY: `socket_handle` is the socket `socket` returned above.
        unsafe {
            closesocket(socket_handle);
        }
        return Err(set_error);
    }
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
    let bind_result = unsafe {
        bind(
            socket_handle,
            (&socket_address_in6 as *const SOCKADDR_IN6)
                .cast::<windows_sys::Win32::Networking::WinSock::SOCKADDR>(),
            std::mem::size_of::<SOCKADDR_IN6>() as i32,
        )
    };
    if bind_result != 0 {
        let bind_error = io::Error::last_os_error();
        // SAFETY: `socket_handle` is the socket `socket` returned above.
        unsafe {
            closesocket(socket_handle);
        }
        return Err(bind_error);
    }
    // SAFETY: `socket` returned `socket_handle`; `listen` takes only
    // the handle and a backlog.
    let listen_result = unsafe { listen(socket_handle, 128) };
    if listen_result != 0 {
        let listen_error = io::Error::last_os_error();
        // SAFETY: `socket_handle` is the socket `socket` returned above.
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

/// Bind one IPv6 TCP listener where no socket API sets the flag
/// before bind; std's bind stands.
#[cfg(not(any(unix, windows)))]
fn bind_ipv6_tcp_listener(address_v6: std::net::SocketAddrV6) -> io::Result<TcpListener> {
    TcpListener::bind(std::net::SocketAddr::V6(address_v6))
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
        let mut allocation_collided = false;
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
                        allocation_collided = true;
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
        if allocation_collided {
            continue;
        }
        if listeners.is_empty() {
            return Err(ForwardRegisterRefusal::InvalidListenEnd);
        }
        return Ok(BoundForwardListener::Tcp(listeners));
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
    Ok(BoundForwardListener::Unix(UnixListenGuard {
        listener,
        socket_path,
        device: socket_metadata.dev(),
        inode: socket_metadata.ino(),
    }))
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

/// The address a stop waker connects to in order to wake one blocked
/// accept. The connection it makes is dropped unopened by the waking
/// accept thread, which sees the stop flag first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenWakeAddress {
    /// A TCP listener address.
    Tcp(std::net::SocketAddr),
    /// A Unix socket path. Unix only.
    #[cfg(unix)]
    Unix(std::path::PathBuf),
}

impl AcceptSource {
    /// The address a stop waker connects to wake this source's accept.
    #[must_use]
    pub fn wake_address(&self) -> Option<ListenWakeAddress> {
        match self {
            AcceptSource::Tcp(listener) => listener.local_addr().ok().map(ListenWakeAddress::Tcp),
            #[cfg(unix)]
            AcceptSource::Unix(guard) => Some(ListenWakeAddress::Unix(guard.socket_path.clone())),
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => None,
        }
    }

    /// Whether a connection this source accepts must come from this
    /// machine's current user: a TCP source bound to a loopback address,
    /// or one whose address cannot be read, and a Unix source. A TCP
    /// source bound to another address admits every connection that
    /// reaches it. A named pipe admits this account alone by its
    /// descriptor, at creation.
    #[must_use]
    pub fn needs_peer_owner_check(&self) -> bool {
        match self {
            AcceptSource::Tcp(listener) => listener
                .local_addr()
                .map_or(true, |socket_address| socket_address.ip().is_loopback()),
            #[cfg(unix)]
            AcceptSource::Unix(_) => true,
            #[cfg(windows)]
            AcceptSource::NamedPipe(_) => false,
        }
    }
}

/// Wake the accept blocked on `wake_address` with one dummy connection,
/// made on a thread of its own: the caller never waits on a full listen
/// backlog. A bound wildcard address connects to the loopback address of
/// the same family: Windows refuses a connect to an all-zero address with
/// `WSAEADDRNOTAVAIL`. The TCP connect gives up after
/// [`CONNECT_WAIT_DURATION`](crate::transport::CONNECT_WAIT_DURATION). A
/// failed connect changes nothing: a listen backlog that admits no
/// connection belongs to an accept thread that is not blocked in its
/// accept, and that thread reads the stop in its own wait. The waking
/// accept thread checks the stop flag before it opens anything for the
/// dummy connection. When the thread does not start, the connect runs on
/// the caller's thread.
pub fn wake_listen_address(wake_address: &ListenWakeAddress) {
    let thread_wake_address = wake_address.clone();
    let spawn_result = std::thread::Builder::new()
        .name("koshi-forward-wake".to_string())
        .spawn(move || connect_wake_address(&thread_wake_address));
    if spawn_result.is_err() {
        connect_wake_address(wake_address);
    }
}

/// Connect one dummy connection to `wake_address` and drop it.
fn connect_wake_address(wake_address: &ListenWakeAddress) {
    match wake_address {
        ListenWakeAddress::Tcp(socket_address) => {
            let target_address = match socket_address.ip() {
                std::net::IpAddr::V4(ipv4_address) if ipv4_address.is_unspecified() => {
                    std::net::SocketAddr::new(
                        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                        socket_address.port(),
                    )
                }
                std::net::IpAddr::V6(ipv6_address) if ipv6_address.is_unspecified() => {
                    std::net::SocketAddr::new(
                        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                        socket_address.port(),
                    )
                }
                _ => *socket_address,
            };
            let _ = std::net::TcpStream::connect_timeout(
                &target_address,
                crate::transport::CONNECT_WAIT_DURATION,
            );
        }
        #[cfg(unix)]
        ListenWakeAddress::Unix(socket_path) => {
            let _ = std::os::unix::net::UnixStream::connect(socket_path);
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

/// Run one forward accept loop until `signal` stops: block in
/// `accept_source`, then open one stream per accepted connection. A stop
/// wakes the blocked accept with a dummy connection, or stops a pipe's
/// accept. A connection the peer owner check refuses is dropped
/// ([`AcceptSource::needs_peer_owner_check`]).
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
) where
    F: Fn() -> ForwardAcceptSnapshotOutcome,
{
    let _ = accept_source.set_non_blocking(false);
    let accept_waker_id = match &accept_source {
        #[cfg(windows)]
        AcceptSource::NamedPipe(listener) => {
            let pipe_listener_for_waker = listener.clone();
            Some(signal.register_stop_waker(std::sync::Arc::new(move || {
                pipe_listener_for_waker.stop_accepting();
            })))
        }
        _ => accept_source.wake_address().map(|wake_address| {
            signal.register_stop_waker(std::sync::Arc::new(move || {
                wake_listen_address(&wake_address);
            }))
        }),
    };
    let needs_peer_owner_check = accept_source.needs_peer_owner_check();
    while !signal.is_stopped() {
        let Ok(accepted_socket) = accept_source.accept_one() else {
            continue;
        };
        if signal.is_stopped() {
            break;
        }
        if needs_peer_owner_check && !is_accepted_peer_owned_by_current_user(&accepted_socket) {
            continue;
        }
        let Ok(split_socket) = split_stream_socket(StreamSocket::from(accepted_socket)) else {
            continue;
        };
        open_accepted_stream(&snapshot, &signal, split_socket);
    }
    if let Some(accept_waker_id) = accept_waker_id {
        signal.remove_waker(accept_waker_id);
    }
}

/// Open one stream for an accepted connection, waiting while it cannot
/// open yet. Returns once the stream opened, the engine refused it at its
/// stream limit, the listener ended, or the signal stopped.
fn open_accepted_stream<F>(
    snapshot: &F,
    signal: &ForwardListenerSignal,
    mut split_socket: SplitStreamSocket,
) where
    F: Fn() -> ForwardAcceptSnapshotOutcome,
{
    loop {
        let seen_signal_change_count = signal.get_change_count();
        if signal.is_stopped() {
            return;
        }
        let forward_snapshot = match snapshot() {
            ForwardAcceptSnapshotOutcome::Ended => return,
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
            Ok(_) | Err(StreamOpenRefusal::StreamLimitReached) => return,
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
