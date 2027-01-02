//! The viewer listeners of one carrying client: the bound sockets, the
//! connection they currently open streams on, and the accept threads
//! that turn each accepted connection into one stream.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::{Arc, Mutex};

use koshi_ipc::forward_listen::{
    bind_forward_listen_end, fill_bound_listen_port, BoundForwardListener, ForwardAcceptSnapshot,
    ForwardAcceptSnapshotOutcome, ForwardListenerSignal,
};
use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRegisterRefusal,
    ForwardStreamEngine,
};

use super::port_lock::ForwardPortLock;
use super::{ForwardConnection, ForwardRegisterError, RegisteredForward};

#[cfg(test)]
mod tests;

/// The connection a set of listeners currently opens streams on. A
/// return after a drop keeps the same connection; a fresh dial after
/// `StreamsEnded` replaces it, and the accept threads follow.
pub struct ForwardConnectionHolder {
    current_connection: Mutex<Option<Arc<ForwardConnection>>>,
}

impl ForwardConnectionHolder {
    /// An empty holder.
    #[must_use]
    pub fn new() -> ForwardConnectionHolder {
        ForwardConnectionHolder {
            current_connection: Mutex::new(None),
        }
    }

    /// The connection streams currently open on.
    #[must_use]
    pub fn current_connection(&self) -> Option<Arc<ForwardConnection>> {
        self.lock_current_connection().clone()
    }

    /// The engine of the connection streams currently open on. The
    /// engine clone holds no reference to the connection.
    #[must_use]
    pub fn current_engine(&self) -> Option<ForwardStreamEngine> {
        self.lock_current_connection()
            .as_ref()
            .map(|connection| connection.get_engine().clone())
    }

    fn lock_current_connection(&self) -> std::sync::MutexGuard<'_, Option<Arc<ForwardConnection>>> {
        self.current_connection
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }
}

impl Default for ForwardConnectionHolder {
    fn default() -> ForwardConnectionHolder {
        ForwardConnectionHolder::new()
    }
}

/// Why starting one viewer listener failed.
#[derive(Debug)]
pub enum StartForwardError {
    /// The local bind refused.
    BindRefused(ForwardRegisterRefusal),
    /// The router refused the registration.
    RegisterRefused(ForwardRegisterRefusal),
    /// The link dropped before the answer landed.
    LinkDropped,
    /// No connection stands to carry the forward.
    Closed,
    /// The router ended the record before this side held it.
    EndedAtStart,
    /// Another koshi forward on this machine holds the lock of this
    /// loopback port.
    ListenPortLocked {
        /// The port another forward listens on.
        port: u16,
    },
    /// The lock of this loopback port could not be taken.
    PortLockFailed {
        /// The port whose lock failed.
        port: u16,
        /// The system's sentence for the failure.
        failure_text: String,
    },
}

impl std::fmt::Display for StartForwardError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartForwardError::BindRefused(refusal) => {
                write!(formatter, "the listen end refused: {refusal:?}")
            }
            StartForwardError::RegisterRefused(refusal) => {
                write!(formatter, "the router refused the forward: {refusal:?}")
            }
            StartForwardError::LinkDropped => write!(formatter, "the forward link dropped"),
            StartForwardError::Closed => write!(formatter, "no forward connection stands"),
            StartForwardError::EndedAtStart => {
                write!(formatter, "the router ended the forward as it started")
            }
            StartForwardError::ListenPortLocked { port } => write!(
                formatter,
                "another koshi forward listens on localhost:{port}"
            ),
            StartForwardError::PortLockFailed { port, failure_text } => write!(
                formatter,
                "the lock of localhost:{port} could not be taken: {failure_text}"
            ),
        }
    }
}

impl std::error::Error for StartForwardError {}

impl From<ForwardRegisterError> for StartForwardError {
    fn from(register_error: ForwardRegisterError) -> StartForwardError {
        match register_error {
            ForwardRegisterError::Refused(refusal) => StartForwardError::RegisterRefused(refusal),
            ForwardRegisterError::LinkDropped => StartForwardError::LinkDropped,
            ForwardRegisterError::Closed => StartForwardError::Closed,
        }
    }
}

/// The record and the spec of one started forward.
struct ListenerState {
    /// The record's id on the holder's current connection, or `None`
    /// while the forward is not registered on it.
    forward_id: Option<u64>,
    /// Which machine listens.
    direction: ForwardDirection,
    /// The listen end with its bound port filled in.
    bound_listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    connect_end: ForwardConnectEnd,
}

/// One started forward, as the carrier holds it: its record and spec,
/// and the signal its accept threads share. A `RouterListen` forward has
/// no accept threads: the router listens.
pub struct ActiveForwardListener {
    state: Mutex<ListenerState>,
    signal: ForwardListenerSignal,
    /// The lock of the loopback port this forward listens on, or `None`
    /// for a forward that holds no port lock. Let go once the accept
    /// threads closed their sockets.
    port_lock: Mutex<Option<ForwardPortLock>>,
}

impl ActiveForwardListener {
    /// The direction, the bound listen end and the connect end a
    /// registration presents.
    #[must_use]
    pub fn read_spec(&self) -> (ForwardDirection, ForwardListenEnd, ForwardConnectEnd) {
        let state = self.lock_state();
        (
            state.direction,
            state.bound_listen_end.clone(),
            state.connect_end.clone(),
        )
    }

    /// Record `registered`, the answer of a registration on the holder's
    /// current connection, and wake the accept threads.
    pub fn set_registered(&self, registered: &RegisteredForward) {
        {
            let mut state = self.lock_state();
            state.forward_id = Some(registered.forward_id);
            state.bound_listen_end = registered.bound_listen_end.clone();
        }
        self.signal.notify_change();
    }

    fn get_forward_id(&self) -> Option<u64> {
        self.lock_state().forward_id
    }

    /// Let go of the port lock this forward holds, if any.
    fn release_port_lock(&self) {
        drop(
            self.port_lock
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner())
                .take(),
        );
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ListenerState> {
        self.state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }
}

/// The forwards one carrying client holds, and the holder of the
/// connection their streams open on.
pub struct ActiveForwardListeners {
    holder: Arc<ForwardConnectionHolder>,
    listeners: Vec<Arc<ActiveForwardListener>>,
}

impl ActiveForwardListeners {
    /// An empty set opening streams on `holder`'s connection.
    #[must_use]
    pub fn new(holder: Arc<ForwardConnectionHolder>) -> ActiveForwardListeners {
        ActiveForwardListeners {
            holder,
            listeners: Vec::new(),
        }
    }

    /// Point the holder at `connection`, a fresh dial: every forward
    /// counts as unregistered on it, and every accept thread wakes.
    pub fn set_fresh_connection(&mut self, connection: Arc<ForwardConnection>) {
        for listener in &self.listeners {
            listener.lock_state().forward_id = None;
        }
        *self.holder.lock_current_connection() = Some(connection);
        for listener in &self.listeners {
            listener.signal.notify_change();
        }
    }

    /// Point the holder at no connection, and wake every accept thread.
    pub fn clear_connection(&mut self) {
        *self.holder.lock_current_connection() = None;
        for listener in &self.listeners {
            listener.signal.notify_change();
        }
    }

    /// Hold one started forward: `registered` is its record on the
    /// holder's current connection. A forward already held under the same
    /// record id stops first: each record id holds one spec. `bound_listener` is the viewer listener of a
    /// `ViewerListen` forward: one accept thread starts per bound socket.
    /// `port_lock` is the lock of its loopback port, held until the forward
    /// stops.
    pub fn insert_started_forward(
        &mut self,
        registered: &RegisteredForward,
        direction: ForwardDirection,
        connect_end: ForwardConnectEnd,
        bound_listener: Option<BoundForwardListener>,
        port_lock: Option<ForwardPortLock>,
    ) {
        self.close_forward_local(registered.forward_id);
        let listener = Arc::new(ActiveForwardListener {
            state: Mutex::new(ListenerState {
                forward_id: Some(registered.forward_id),
                direction,
                bound_listen_end: registered.bound_listen_end.clone(),
                connect_end,
            }),
            signal: ForwardListenerSignal::new(),
            port_lock: Mutex::new(port_lock),
        });
        if let Some(bound_listener) = bound_listener {
            spawn_viewer_accept_threads(&self.holder, &listener, bound_listener);
        }
        self.listeners.push(listener);
    }

    /// The forwards not registered on the holder's current connection.
    #[must_use]
    pub fn list_unregistered_listeners(&self) -> Vec<Arc<ActiveForwardListener>> {
        self.listeners
            .iter()
            .filter(|listener| listener.get_forward_id().is_none())
            .cloned()
            .collect()
    }

    /// Whether this set holds no forward.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.listeners.is_empty()
    }

    /// The record ids of the forwards registered on the holder's current
    /// connection.
    #[must_use]
    pub fn list_registered_forward_ids(&self) -> Vec<u64> {
        self.listeners
            .iter()
            .filter_map(|listener| listener.get_forward_id())
            .collect()
    }

    /// The bound listen ends of every `ViewerListen` forward this set
    /// holds, registered or not.
    #[must_use]
    pub fn list_viewer_listen_ends(&self) -> Vec<ForwardListenEnd> {
        self.listeners
            .iter()
            .filter_map(|listener| {
                let listener_state = listener.lock_state();
                match listener_state.direction {
                    ForwardDirection::ViewerListen => Some(listener_state.bound_listen_end.clone()),
                    ForwardDirection::RouterListen => None,
                }
            })
            .collect()
    }

    /// The `localhost` port and the session machine's port of each TCP
    /// `ViewerListen` forward of this set that `localhost` reaches,
    /// registered or not. A forward counts when its connect end is a
    /// loopback or unspecified host, or names its own listen port. Example:
    /// `localhost:5174` to the session machine's `localhost:5173` gives
    /// `(5174, 5173)`, and `localhost:3000` to `db:5432` gives nothing.
    #[must_use]
    pub fn list_localhost_routes(&self) -> Vec<(u16, u16)> {
        self.listeners
            .iter()
            .filter_map(|listener| {
                let listener_state = listener.lock_state();
                let (
                    ForwardDirection::ViewerListen,
                    ForwardListenEnd::Tcp {
                        bind_address,
                        port: localhost_port,
                    },
                    ForwardConnectEnd::Tcp { host, port },
                ) = (
                    listener_state.direction,
                    &listener_state.bound_listen_end,
                    &listener_state.connect_end,
                )
                else {
                    return None;
                };
                let is_route = is_localhost_bind(bind_address.as_deref())
                    && (localhost_port == port || is_localhost_bind(Some(host)));
                is_route.then_some((*localhost_port, *port))
            })
            .collect()
    }

    /// The `localhost` port of this machine to open for `port` of the session
    /// machine. A forward that reaches `port`
    /// ([`list_localhost_routes`](Self::list_localhost_routes)) gives its
    /// localhost port: `port` itself when one listens on it, else the lowest.
    /// With no such forward, `port` itself when a `ViewerListen` forward
    /// listens on `localhost:<port>`, whatever it connects to. `None` when
    /// neither stands.
    #[must_use]
    pub fn find_localhost_port(&self, port: u16) -> Option<u16> {
        let routed_port = self
            .list_localhost_routes()
            .into_iter()
            .filter(|&(_, routed_port)| routed_port == port)
            .map(|(localhost_port, _)| localhost_port)
            .min_by_key(|&localhost_port| (localhost_port != port, localhost_port));
        let is_listened_on = || {
            self.list_viewer_listen_ends()
                .iter()
                .any(|held_listen_end| match held_listen_end {
                    ForwardListenEnd::Tcp {
                        bind_address,
                        port: held_port,
                    } => *held_port == port && is_localhost_bind(bind_address.as_deref()),
                    ForwardListenEnd::UnixSocket { .. } | ForwardListenEnd::NamedPipe { .. } => {
                        false
                    }
                })
        };
        routed_port.or_else(|| is_listened_on().then_some(port))
    }

    /// Stop holding every `ViewerListen` forward whose bound listen end
    /// equals `listen_end`, and return once their accept threads closed
    /// their sockets. Returns the record ids those forwards held on the
    /// holder's current connection.
    pub fn stop_viewer_listeners(&mut self, listen_end: &ForwardListenEnd) -> Vec<u64> {
        let stopped_listeners: Vec<Arc<ActiveForwardListener>> = self
            .listeners
            .iter()
            .filter(|listener| {
                let listener_state = listener.lock_state();
                listener_state.direction == ForwardDirection::ViewerListen
                    && listener_state.bound_listen_end == *listen_end
            })
            .cloned()
            .collect();
        let mut stopped_forward_ids = Vec::new();
        for stopped_listener in &stopped_listeners {
            if let Some(forward_id) = stopped_listener.get_forward_id() {
                stopped_forward_ids.push(forward_id);
            }
            self.remove_listener(stopped_listener);
        }
        stopped_forward_ids
    }

    /// Stop holding `listener`, and return once its accept threads closed
    /// their sockets and its port lock is let go.
    pub fn remove_listener(&mut self, listener: &Arc<ActiveForwardListener>) {
        listener.signal.request_stop();
        self.listeners
            .retain(|held_listener| !Arc::ptr_eq(held_listener, listener));
        listener.signal.wait_until_accept_threads_left();
        listener.release_port_lock();
    }

    /// Stop holding the forward whose record is `forward_id`, and return
    /// once its accept threads closed their sockets. Returns the direction
    /// and the bound listen end of each forward it stopped: empty when no
    /// held forward has that record.
    pub fn close_forward_local(
        &mut self,
        forward_id: u64,
    ) -> Vec<(ForwardDirection, ForwardListenEnd)> {
        let closed_listeners: Vec<Arc<ActiveForwardListener>> = self
            .listeners
            .iter()
            .filter(|listener| listener.get_forward_id() == Some(forward_id))
            .cloned()
            .collect();
        let mut closed_listener_specs = Vec::new();
        for closed_listener in &closed_listeners {
            let (direction, bound_listen_end, _) = closed_listener.read_spec();
            closed_listener_specs.push((direction, bound_listen_end));
            self.remove_listener(closed_listener);
        }
        closed_listener_specs
    }

    /// Stop holding the forward `forward_id` when `engine` no longer
    /// holds its record. Returns whether it closed.
    pub fn close_forward_local_if_unheld(
        &mut self,
        forward_id: u64,
        engine: &ForwardStreamEngine,
    ) -> bool {
        if engine.is_holding_forward(forward_id) {
            return false;
        }
        self.close_forward_local(forward_id);
        true
    }

    /// Close every held forward whose record id is not in
    /// `standing_forward_ids`, the ids the router lists.
    pub fn reconcile_with_router_rows(
        &mut self,
        standing_forward_ids: &std::collections::HashSet<u64>,
    ) {
        let stale_forward_ids: Vec<u64> = self
            .list_registered_forward_ids()
            .into_iter()
            .filter(|forward_id| !standing_forward_ids.contains(forward_id))
            .collect();
        for stale_forward_id in stale_forward_ids {
            self.close_forward_local(stale_forward_id);
        }
    }

    /// End every forward this set holds on this machine, with no round trip to
    /// the router: every stream of the holder's current connection that belongs
    /// to one resets, the router opens no new stream for one, and every accept
    /// thread closed its socket when this returns. Returns one item per
    /// forward: its record id on that connection, or `None` for a forward not
    /// registered on it.
    pub fn end_every_forward(&mut self) -> Vec<Option<u64>> {
        let ended_forward_ids: Vec<Option<u64>> = self
            .listeners
            .iter()
            .map(|listener| listener.get_forward_id())
            .collect();
        if let Some(engine) = self.holder.current_engine() {
            for ended_forward_id in ended_forward_ids.iter().flatten() {
                engine.end_held_forward(*ended_forward_id);
            }
        }
        self.close_all_listeners();
        ended_forward_ids
    }

    /// Stop holding every forward, and return once every accept thread
    /// closed its socket and every port lock is let go.
    pub fn close_all_listeners(&mut self) {
        let closed_listeners = std::mem::take(&mut self.listeners);
        for listener in &closed_listeners {
            listener.signal.request_stop();
        }
        for listener in &closed_listeners {
            listener.signal.wait_until_accept_threads_left();
            listener.release_port_lock();
        }
    }
}

/// Whether a TCP listener on `bind_address` takes the connections to
/// `localhost`: no address, `*`, `localhost`, `127.0.0.1`, `::1`, `0.0.0.0` and
/// `::` do.
fn is_localhost_bind(bind_address: Option<&str>) -> bool {
    match bind_address {
        None | Some("*" | "localhost") => true,
        Some(address_text) => address_text.parse::<IpAddr>().is_ok_and(|ip_address| {
            ip_address.is_unspecified()
                || ip_address == IpAddr::V4(Ipv4Addr::LOCALHOST)
                || ip_address == IpAddr::V6(Ipv6Addr::LOCALHOST)
        }),
    }
}

/// Bind `listen_end` on this machine when `direction` is
/// `ViewerListen`. Returns the listen end with its bound port filled in,
/// and the bound listener; a `RouterListen` end returns unchanged with no
/// listener.
///
/// # Errors
/// [`StartForwardError::BindRefused`] when the local bind refuses.
pub fn bind_viewer_listen_end(
    direction: ForwardDirection,
    listen_end: &ForwardListenEnd,
) -> Result<(ForwardListenEnd, Option<BoundForwardListener>), StartForwardError> {
    match direction {
        ForwardDirection::ViewerListen => {
            let bound_listener =
                bind_forward_listen_end(listen_end).map_err(StartForwardError::BindRefused)?;
            let filled_listen_end = fill_bound_listen_port(listen_end, &bound_listener);
            Ok((filled_listen_end, Some(bound_listener)))
        }
        ForwardDirection::RouterListen => Ok((listen_end.clone(), None)),
    }
}

/// Take the port lock of `listen_end` in `port_lock_directory` when
/// `direction` is `ViewerListen` and `listen_end` is TCP on the loopback
/// addresses (no bind address) with a port other than `0`. Every other end
/// takes no lock and gives `Ok(None)`.
///
/// # Errors
/// [`StartForwardError::ListenPortLocked`] when another open file holds the
/// lock, and [`StartForwardError::PortLockFailed`] when the lock could not
/// be taken.
pub fn take_viewer_port_lock(
    port_lock_directory: &Path,
    direction: ForwardDirection,
    listen_end: &ForwardListenEnd,
) -> Result<Option<ForwardPortLock>, StartForwardError> {
    let (
        ForwardDirection::ViewerListen,
        ForwardListenEnd::Tcp {
            bind_address: None,
            port,
        },
    ) = (direction, listen_end)
    else {
        return Ok(None);
    };
    if *port == 0 {
        return Ok(None);
    }
    match ForwardPortLock::try_take(port_lock_directory, *port) {
        Ok(Some(port_lock)) => Ok(Some(port_lock)),
        Ok(None) => Err(StartForwardError::ListenPortLocked { port: *port }),
        Err(lock_error) => Err(StartForwardError::PortLockFailed {
            port: *port,
            failure_text: lock_error.to_string(),
        }),
    }
}

/// Spawn one accept thread per bound socket of a viewer listener. Each
/// accepted connection opens its stream on the holder's current engine,
/// under the record the listener holds on it.
fn spawn_viewer_accept_threads(
    holder: &Arc<ForwardConnectionHolder>,
    listener: &Arc<ActiveForwardListener>,
    bound_listener: BoundForwardListener,
) {
    for accept_source in bound_listener.into_accept_sources() {
        let holder_for_snapshot = Arc::clone(holder);
        let listener_for_snapshot = Arc::clone(listener);
        let snapshot = move || {
            if listener_for_snapshot.signal.is_stopped() {
                return ForwardAcceptSnapshotOutcome::Ended;
            }
            match holder_for_snapshot.current_engine() {
                None => ForwardAcceptSnapshotOutcome::NoEngine,
                Some(engine) => ForwardAcceptSnapshotOutcome::Open(ForwardAcceptSnapshot {
                    engine,
                    forward_id: listener_for_snapshot.get_forward_id(),
                }),
            }
        };
        let signal = listener.signal.clone();
        signal.note_accept_thread_started();
        let signal_for_spawn_failure = signal.clone();
        let thread_builder_result = std::thread::Builder::new()
            .name("koshi-forward-viewer-accept".to_string())
            .spawn(move || {
                let accept_loop_return = koshi_ipc::forward_listen::run_forward_accept_loop(
                    snapshot,
                    accept_source,
                    signal.clone(),
                );
                drop(accept_loop_return);
                signal.note_accept_thread_left();
            });
        if let Err(spawn_error) = thread_builder_result {
            tracing::warn!(
                "a viewer accept thread could not start ({spawn_error}); that listen socket closes"
            );
            signal_for_spawn_failure.note_accept_thread_left();
        }
    }
}
