//! The viewer listeners of one carrying client: the bound sockets, the
//! connection they currently open streams on, and the accept threads
//! that turn each accepted connection into one stream.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use koshi_ipc::forward_listen::{
    bind_forward_listen_end, fill_bound_listen_port, BoundForwardListener, ForwardListenerStop,
};
use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRegisterRefusal,
};

use super::{ForwardConnection, ForwardRegisterError, RegisteredForward};

/// The connection a set of listeners currently opens streams on. A
/// return after a drop keeps the same connection; a fresh dial after
/// `StreamsEnded` replaces it, and the accept threads follow.
pub struct ForwardConnectionHolder {
    state: Arc<Mutex<ForwardConnectionHolderState>>,
    changed_condvar: Arc<std::sync::Condvar>,
}

/// The holder's lock-held state: the connection and a generation that
/// rises on every change and every stop wake, so no wake is lost
/// between a predicate check and its wait.
struct ForwardConnectionHolderState {
    current_connection: Option<Arc<ForwardConnection>>,
    generation: u64,
}

impl ForwardConnectionHolder {
    /// An empty holder.
    #[must_use]
    pub fn new() -> ForwardConnectionHolder {
        ForwardConnectionHolder {
            state: Arc::new(Mutex::new(ForwardConnectionHolderState {
                current_connection: None,
                generation: 0,
            })),
            changed_condvar: Arc::new(std::sync::Condvar::new()),
        }
    }

    /// The connection streams currently open on.
    #[must_use]
    pub fn current_connection(&self) -> Option<Arc<ForwardConnection>> {
        self.state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .current_connection
            .clone()
    }

    /// Point the holder at `connection`.
    pub fn set_current_connection(&self, connection: Arc<ForwardConnection>) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            state.current_connection = Some(connection);
            state.generation += 1;
        }
        self.changed_condvar.notify_all();
    }

    /// Point the holder at no connection.
    pub fn clear_current_connection(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            state.current_connection = None;
            state.generation += 1;
        }
        self.changed_condvar.notify_all();
    }

    /// Block until a connection stands or `stop` is asked for. The
    /// stop flag wakes this wait through a registered waker that
    /// rises the holder generation under the holder lock.
    pub fn wait_for_connection_or_stop(&self, stop: &ForwardListenerStop) {
        let waker_state = Arc::clone(&self.state);
        let waker_condvar = Arc::clone(&self.changed_condvar);
        let waker_id = stop.register_waker(Arc::new(move || {
            let mut state = waker_state
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            state.generation += 1;
            drop(state);
            waker_condvar.notify_all();
        }));
        let mut state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        loop {
            if state_guard.current_connection.is_some() || stop.is_stopped() {
                break;
            }
            state_guard = self
                .changed_condvar
                .wait(state_guard)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
        drop(state_guard);
        stop.remove_waker(waker_id);
    }

    /// The engine of the connection streams currently open on. An
    /// accept thread holds this clone across its waits, never the
    /// connection itself: the connection's own drop must run when its
    /// last owner lets go.
    #[must_use]
    pub fn current_engine(&self) -> Option<koshi_ipc::forward_stream::ForwardStreamEngine> {
        self.current_connection()
            .map(|connection| connection.get_engine().clone())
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

/// The shared state of one started listener. Accept threads read it per
/// connection; a re-registration updates the forward id in place.
struct ListenerState {
    /// The record's id, replaced by a re-registration.
    forward_id: u64,
    /// Which machine listens.
    direction: ForwardDirection,
    /// The listen end as asked, with its bound port filled in.
    bound_listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    connect_end: ForwardConnectEnd,
    /// Whether the person named an explicit bind address.
    is_explicit_bind: bool,
    /// Asks the accept threads to stop.
    stop: ForwardListenerStop,
}

/// One started viewer listener, as the carrier holds it.
struct ActiveForwardListener {
    /// The state its accept threads share.
    state: Arc<Mutex<ListenerState>>,
}

/// The viewer listeners one carrying client holds, keyed by forward id.
pub struct ActiveForwardListeners {
    holder: Arc<ForwardConnectionHolder>,
    listeners_by_forward_id: HashMap<u64, ActiveForwardListener>,
}

impl ActiveForwardListeners {
    /// An empty set opening streams on `holder`'s connection.
    #[must_use]
    pub fn new(holder: Arc<ForwardConnectionHolder>) -> ActiveForwardListeners {
        ActiveForwardListeners {
            holder,
            listeners_by_forward_id: HashMap::new(),
        }
    }

    /// Start one forward: bind the listen end locally when the viewer
    /// listens, register it with the router, and start its accept
    /// threads. Returns the record as the router registered it.
    ///
    /// # Errors
    /// [`StartForwardError::BindRefused`] when the local bind refuses,
    /// [`StartForwardError::RegisterRefused`] when the router refuses,
    /// and the link errors of [`ForwardConnection::register_forward`].
    pub fn start_forward(
        &mut self,
        direction: ForwardDirection,
        listen_end: &ForwardListenEnd,
        connect_end: &ForwardConnectEnd,
    ) -> Result<RegisteredForward, StartForwardError> {
        let Some(connection) = self.holder.current_connection() else {
            return Err(StartForwardError::Closed);
        };
        let (bound_listen_end, bound_listener) = match direction {
            ForwardDirection::ViewerListen => {
                let bound_listener =
                    bind_forward_listen_end(listen_end).map_err(StartForwardError::BindRefused)?;
                let filled_listen_end = fill_bound_listen_port(listen_end, &bound_listener);
                (filled_listen_end, Some(bound_listener))
            }
            ForwardDirection::RouterListen => (listen_end.clone(), None),
        };
        let registered = connection.register_forward(direction, &bound_listen_end, connect_end)?;
        let state = Arc::new(Mutex::new(ListenerState {
            forward_id: registered.forward_id,
            direction,
            bound_listen_end: bound_listen_end.clone(),
            connect_end: connect_end.clone(),
            is_explicit_bind: koshi_ipc::forward_listen::is_explicit_bind(&bound_listen_end),
            stop: ForwardListenerStop::new(),
        }));
        if let Some(bound_listener) = bound_listener {
            spawn_viewer_accept_threads(
                Arc::clone(&self.holder),
                Arc::clone(&state),
                bound_listener,
            );
        }
        self.listeners_by_forward_id
            .insert(registered.forward_id, ActiveForwardListener { state });
        Ok(registered)
    }

    /// Re-register the forward `previous_forward_id` on the holder's
    /// current connection after the router forgot it. The listener
    /// stays bound and its threads follow the holder. Returns the
    /// record as re-registered.
    ///
    /// # Errors
    /// The register errors of [`ForwardConnection::register_forward`]
    /// and [`StartForwardError::Closed`] when the forward is not held
    /// or no connection stands.
    pub fn reregister_forward(
        &mut self,
        previous_forward_id: u64,
    ) -> Result<RegisteredForward, StartForwardError> {
        let Some(previous_listener) = self.listeners_by_forward_id.remove(&previous_forward_id)
        else {
            return Err(StartForwardError::Closed);
        };
        let (direction, bound_listen_end, connect_end) = {
            let state = lock_listener_state(&previous_listener.state);
            (
                state.direction,
                state.bound_listen_end.clone(),
                state.connect_end.clone(),
            )
        };
        let Some(connection) = self.holder.current_connection() else {
            self.listeners_by_forward_id
                .insert(previous_forward_id, previous_listener);
            return Err(StartForwardError::Closed);
        };
        match connection.register_forward(direction, &bound_listen_end, &connect_end) {
            Ok(registered) => {
                {
                    let mut state = lock_listener_state(&previous_listener.state);
                    state.forward_id = registered.forward_id;
                    state.bound_listen_end = registered.bound_listen_end.clone();
                }
                self.listeners_by_forward_id
                    .insert(registered.forward_id, previous_listener);
                Ok(registered)
            }
            Err(register_error) => {
                self.listeners_by_forward_id
                    .insert(previous_forward_id, previous_listener);
                Err(StartForwardError::from(register_error))
            }
        }
    }

    /// Close one listener locally: its accept threads stop and its
    /// spec leaves the set, so a later re-registration never revives
    /// it.
    pub fn close_forward_local(&mut self, forward_id: u64) {
        if let Some(listener) = self.listeners_by_forward_id.remove(&forward_id) {
            lock_listener_state(&listener.state).stop.request_stop();
        }
    }

    /// Close every held listener whose forward id the router no
    /// longer lists. Returns the ids closed.
    pub fn reconcile_with_router_rows(
        &mut self,
        standing_forward_ids: &std::collections::HashSet<u64>,
    ) -> Vec<u64> {
        let stale_forward_ids: Vec<u64> = self
            .listeners_by_forward_id
            .keys()
            .filter(|forward_id| !standing_forward_ids.contains(forward_id))
            .copied()
            .collect();
        for stale_forward_id in &stale_forward_ids {
            self.close_forward_local(*stale_forward_id);
        }
        stale_forward_ids
    }

    /// The forward ids and specs a re-registration replays, in no
    /// order.
    #[must_use]
    pub fn list_forward_ids(&self) -> Vec<u64> {
        self.listeners_by_forward_id.keys().copied().collect()
    }

    /// Whether no listener stands.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.listeners_by_forward_id.is_empty()
    }

    /// Close every held listener.
    pub fn close_all_listeners(&mut self) {
        let forward_ids = self.list_forward_ids();
        for forward_id in forward_ids {
            self.close_forward_local(forward_id);
        }
    }
}

/// Lock one listener state, recovering a poisoned lock.
fn lock_listener_state(
    state: &Arc<Mutex<ListenerState>>,
) -> std::sync::MutexGuard<'_, ListenerState> {
    state
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// Spawn one accept thread per bound socket of a viewer listener.
fn spawn_viewer_accept_threads(
    holder: Arc<ForwardConnectionHolder>,
    state: Arc<Mutex<ListenerState>>,
    bound_listener: BoundForwardListener,
) {
    for accept_source in bound_listener.into_accept_sources() {
        let holder_for_snapshot = Arc::clone(&holder);
        let state_for_snapshot = Arc::clone(&state);
        let snapshot = move || {
            let locked_state = lock_listener_state(&state_for_snapshot);
            if locked_state.stop.is_stopped() {
                return koshi_ipc::forward_listen::ForwardAcceptSnapshotOutcome::Ended;
            }
            match holder_for_snapshot.current_engine() {
                None => koshi_ipc::forward_listen::ForwardAcceptSnapshotOutcome::WaitForEngine,
                Some(engine) => koshi_ipc::forward_listen::ForwardAcceptSnapshotOutcome::Open(
                    koshi_ipc::forward_listen::ForwardAcceptSnapshot {
                        engine,
                        connect_end: locked_state.connect_end.clone(),
                        forward_id: locked_state.forward_id,
                        is_explicit_bind: locked_state.is_explicit_bind,
                    },
                ),
            }
        };
        let holder_for_wait = Arc::clone(&holder);
        let wait_for_engine: Arc<dyn Fn(&ForwardListenerStop) + Send + Sync> =
            Arc::new(move |stop| holder_for_wait.wait_for_connection_or_stop(stop));
        let stop = lock_listener_state(&state).stop.clone();
        let thread_builder_result = std::thread::Builder::new()
            .name("koshi-forward-viewer-accept".to_string())
            .spawn(move || {
                koshi_ipc::forward_listen::run_forward_accept_loop(
                    snapshot,
                    wait_for_engine,
                    accept_source,
                    stop,
                );
            });
        let _ = thread_builder_result;
    }
}
