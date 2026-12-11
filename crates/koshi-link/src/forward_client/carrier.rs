//! The carrying client behind one attached terminal or one viewer
//! shell command: the forward connection it dials, the listeners it
//! holds, and the return or fresh dial that follows a dropped link.
//!
//! Restores are driven by events, never by polling: a watcher thread
//! blocks on the forward link's own drop event, then waits on a
//! credential slot for a usable credential — a fresh ticket from a
//! restored attach, or, for a grant secret that never changes, the
//! attach client's own restart poll interval. `note_link_restored`
//! sets the slot and attempts the same restore synchronously; the
//! watcher and the synchronous path serialize on one restore lock,
//! and a credential generation is consumed only by an attempt that
//! engaged the return.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use koshi_ipc::forward_stream::{ForwardConnectEnd, ForwardDirection, ForwardListenEnd};
use koshi_ipc::remote_wire::ForwardCredential;

use super::listener::{ActiveForwardListeners, ForwardConnectionHolder, StartForwardError};
use super::{
    dial_forward_connection, ForwardConnection, ForwardDialError, ForwardReturnOutcome,
    RegisteredForward,
};

use crate::remote_client::REMOTE_RESTART_POLL_INTERVAL_DURATION;

/// Why the carrier could not start or restore one forward.
#[derive(Debug)]
pub enum CarrierForwardError {
    /// The dial was refused, with the server's refusal sentence.
    Refused(String),
    /// The dial itself failed.
    Dial(ForwardDialError),
    /// Starting the listener failed.
    Start(StartForwardError),
    /// The link dropped before the answer landed.
    LinkDropped,
}

impl std::fmt::Display for CarrierForwardError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CarrierForwardError::Refused(message) => write!(formatter, "{message}"),
            CarrierForwardError::Dial(dial_error) => write!(formatter, "{dial_error}"),
            CarrierForwardError::Start(start_error) => write!(formatter, "{start_error}"),
            CarrierForwardError::LinkDropped => write!(formatter, "the forward link dropped"),
        }
    }
}

impl std::error::Error for CarrierForwardError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CarrierForwardError::Refused(_) => None,
            CarrierForwardError::Dial(dial_error) => Some(dial_error),
            CarrierForwardError::Start(start_error) => Some(start_error),
            CarrierForwardError::LinkDropped => None,
        }
    }
}

impl From<ForwardDialError> for CarrierForwardError {
    fn from(dial_error: ForwardDialError) -> CarrierForwardError {
        match dial_error {
            ForwardDialError::Refused { message } => CarrierForwardError::Refused(message),
            other_dial_error => CarrierForwardError::Dial(other_dial_error),
        }
    }
}

impl From<StartForwardError> for CarrierForwardError {
    fn from(start_error: StartForwardError) -> CarrierForwardError {
        CarrierForwardError::Start(start_error)
    }
}

/// A state-change reporter a viewer shell command installs.
pub(crate) type CarrierReportLine = Arc<dyn Fn(String) + Send + Sync>;

/// The lock-held credential slot state.
#[derive(Debug)]
struct CredentialSlotState {
    /// The latest credential a restore presented.
    credential: Option<ForwardCredential>,
    /// Rises on every credential a caller sets.
    generation: u64,
    /// The latest generation an engaged restore consumed.
    consumed_generation: u64,
    /// Whether the carrier ended.
    is_stopped: bool,
}

/// The credential a watcher thread waits on, set by every dial and
/// every restored attach.
struct CredentialSlot {
    state: Mutex<CredentialSlotState>,
    changed: Condvar,
}

impl CredentialSlot {
    fn new() -> CredentialSlot {
        CredentialSlot {
            state: Mutex::new(CredentialSlotState {
                credential: None,
                generation: 0,
                consumed_generation: 0,
                is_stopped: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Set the usable credential and return its generation.
    fn set_credential(&self, credential: ForwardCredential) -> u64 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        state.credential = Some(credential);
        state.generation += 1;
        let generation = state.generation;
        drop(state);
        self.changed.notify_all();
        generation
    }

    /// Mark `generation` consumed by an engaged restore attempt.
    fn mark_consumed(&self, generation: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if generation > state.consumed_generation {
            state.consumed_generation = generation;
        }
    }

    /// Stop the slot: every wait returns `None`.
    fn stop(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        state.is_stopped = true;
        drop(state);
        self.changed.notify_all();
    }

    /// Whether the carrier ended.
    fn is_stopped(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .is_stopped
    }

    /// Wait for a credential newer than `after_generation`, or — when
    /// `retry_after` stands — for that pause to pass with the standing
    /// credential, the attach client's restart schedule. Returns the
    /// credential and its generation, or `None` when stopped.
    fn wait_for_credential(
        &self,
        after_generation: u64,
        retry_after: Option<Duration>,
    ) -> Option<(ForwardCredential, u64)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        loop {
            if state.is_stopped {
                return None;
            }
            if state.generation > after_generation {
                if let Some(credential) = &state.credential {
                    return Some((credential.clone(), state.generation));
                }
            }
            match retry_after {
                Some(retry_after) => {
                    let (wait_guard, wait_outcome) = self
                        .changed
                        .wait_timeout(state, retry_after)
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    state = wait_guard;
                    if state.is_stopped {
                        return None;
                    }
                    if state.generation > after_generation {
                        if let Some(credential) = &state.credential {
                            return Some((credential.clone(), state.generation));
                        }
                    }
                    if wait_outcome.timed_out() {
                        if let Some(credential) = &state.credential {
                            return Some((credential.clone(), state.generation));
                        }
                    }
                }
                None => {
                    state = self
                        .changed
                        .wait(state)
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                }
            }
        }
    }

    /// How long a watcher waits before retrying a standing credential:
    /// the restart poll interval for a grant secret, which never
    /// changes; a ticket waits for the next attach to set a new one.
    fn retry_after_for_watch(&self) -> Option<Duration> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        match &state.credential {
            Some(ForwardCredential::GrantSecret(_)) => Some(REMOTE_RESTART_POLL_INTERVAL_DURATION),
            _ => None,
        }
    }
}

/// How a restore attempt ended, for the watcher's next wait.
enum RestoreOutcome {
    /// The return engaged and landed (or a fresh dial landed).
    Restored,
    /// The link stands; no return engaged, and the generation stays
    /// unconsumed for the watcher.
    AlreadyLive,
}

/// The shareable carrier state: the watcher thread and every method
/// hold this, never the carrier value itself.
struct CarrierInner {
    /// The holder its listeners open streams through.
    holder: Arc<ForwardConnectionHolder>,
    /// The listeners it holds.
    listeners: Arc<Mutex<ActiveForwardListeners>>,
    /// The connection as dialled, while one stands.
    connection: Mutex<Option<Arc<ForwardConnection>>>,
    /// The credential restores present.
    slot: Arc<CredentialSlot>,
    /// Serializes restore attempts from the watcher and callers.
    restore_lock: Mutex<()>,
    /// Whether the watcher thread started.
    is_watcher_started: Mutex<bool>,
    /// The failure reporter, for a viewer shell command: one line per
    /// change of state.
    report_line: Mutex<Option<CarrierReportLine>>,
    /// The server address every dial names.
    server_address: String,
    /// The fingerprint every dial expects.
    expected_certificate_fingerprint: String,
}

impl CarrierInner {
    /// Report one line through the installed reporter, if any.
    fn report(&self, line: String) {
        let report_line = self
            .report_line
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone();
        if let Some(report_line) = report_line {
            report_line(line);
        }
    }

    /// Dial a fresh forward connection with `credential`, point the
    /// holder at it, and wire the record-ended notice to the
    /// listeners it ends. Starts the watcher on the first dial.
    fn dial_fresh_connection(
        self: &Arc<Self>,
        credential: ForwardCredential,
    ) -> Result<Arc<ForwardConnection>, CarrierForwardError> {
        let connection = Arc::new(dial_forward_connection(
            &self.server_address,
            &self.expected_certificate_fingerprint,
            credential.clone(),
        )?);
        let listeners_for_handler = Arc::clone(&self.listeners);
        connection.set_forward_record_ended_handler(Arc::new(move |forward_id| {
            let mut listeners = listeners_for_handler
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            listeners.close_forward_local(forward_id);
        }));
        self.slot.set_credential(credential);
        self.holder.set_current_connection(Arc::clone(&connection));
        *self
            .connection
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) =
            Some(Arc::clone(&connection));
        self.spawn_watcher_once();
        Ok(connection)
    }

    /// Start the drop watcher thread, once.
    fn spawn_watcher_once(self: &Arc<Self>) {
        let mut is_watcher_started = self
            .is_watcher_started
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        if *is_watcher_started {
            return;
        }
        *is_watcher_started = true;
        drop(is_watcher_started);
        let inner_for_watcher = Arc::clone(self);
        let thread_builder_result = std::thread::Builder::new()
            .name("koshi-forward-link-watch".to_string())
            .spawn(move || run_link_watcher(inner_for_watcher));
        let _ = thread_builder_result;
    }

    /// The standing connection, cloned out of its lock.
    fn current_connection(&self) -> Option<Arc<ForwardConnection>> {
        self.connection
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone()
    }

    /// Restore with `credential` at `generation`: resume the standing
    /// connection in place, or dial fresh and re-register every held
    /// spec when the router holds nothing for the old token. A resumed
    /// connection is reconciled against the router's list, so a record
    /// that ended while the carrier was away closes its local listener.
    fn restore_with_credential(
        self: &Arc<Self>,
        credential: ForwardCredential,
        generation: u64,
    ) -> Result<RestoreOutcome, CarrierForwardError> {
        let _restore_guard = self
            .restore_lock
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        let Some(connection) = self.current_connection() else {
            self.dial_fresh_connection(credential)?;
            self.slot.mark_consumed(generation);
            return Ok(RestoreOutcome::Restored);
        };
        if connection.get_engine().is_link_live() {
            return Ok(RestoreOutcome::AlreadyLive);
        }
        self.slot.mark_consumed(generation);
        match connection.return_after_drop(credential.clone()) {
            Ok(ForwardReturnOutcome::Resumed) => {
                if let Ok(standing_rows) = connection.list_forwards() {
                    let standing_forward_ids: std::collections::HashSet<u64> = standing_rows
                        .into_iter()
                        .map(|row| row.forward_id)
                        .collect();
                    let mut listeners = self
                        .listeners
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    listeners.reconcile_with_router_rows(&standing_forward_ids);
                }
                Ok(RestoreOutcome::Restored)
            }
            Ok(ForwardReturnOutcome::StreamsEnded) => {
                self.holder.clear_current_connection();
                *self
                    .connection
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner()) = None;
                drop(connection);
                self.dial_fresh_connection(credential)?;
                let held_forward_ids = {
                    let listeners = self
                        .listeners
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    listeners.list_forward_ids()
                };
                let mut first_error: Option<CarrierForwardError> = None;
                for held_forward_id in held_forward_ids {
                    let mut listeners = self
                        .listeners
                        .lock()
                        .unwrap_or_else(|poison_error| poison_error.into_inner());
                    if let Err(start_error) = listeners.reregister_forward(held_forward_id) {
                        if first_error.is_none() {
                            first_error = Some(CarrierForwardError::Start(start_error));
                        }
                    }
                }
                match first_error {
                    Some(carrier_error) => Err(carrier_error),
                    None => Ok(RestoreOutcome::Restored),
                }
            }
            Err(ForwardDialError::Refused { message }) => {
                Err(CarrierForwardError::Refused(message))
            }
            Err(ForwardDialError::LinkNotDropped) => Ok(RestoreOutcome::AlreadyLive),
            Err(dial_error) => Err(CarrierForwardError::Dial(dial_error)),
        }
    }
}

/// The watcher body: block on the forward link's drop event, wait for
/// a usable credential, restore, and report each change of state once.
fn run_link_watcher(inner: Arc<CarrierInner>) {
    let mut last_engaged_generation: u64 = 0;
    let mut has_reported_failure = false;
    loop {
        if inner.slot.is_stopped() {
            return;
        }
        let link_snapshot = inner.holder.current_connection().map(|connection| {
            (
                connection.get_engine().clone(),
                connection.get_link_generation(),
            )
        });
        match link_snapshot {
            Some((engine, link_generation)) => {
                engine.wait_for_link_drop(link_generation);
            }
            None => {
                // No connection stands: the credential wait below is
                // the only event that can change that.
            }
        }
        if inner.slot.is_stopped() {
            return;
        }
        let retry_after = inner.slot.retry_after_for_watch();
        let Some((credential, generation)) = inner
            .slot
            .wait_for_credential(last_engaged_generation, retry_after)
        else {
            return;
        };
        match inner.restore_with_credential(credential, generation) {
            Ok(RestoreOutcome::Restored) => {
                last_engaged_generation = generation;
                if has_reported_failure {
                    inner.report("koshi forward: the forward link is back".to_string());
                    has_reported_failure = false;
                }
            }
            Ok(RestoreOutcome::AlreadyLive) => {}
            Err(carrier_error) => {
                last_engaged_generation = generation;
                if !has_reported_failure {
                    inner.report(format!("koshi forward: {carrier_error}"));
                    has_reported_failure = true;
                }
            }
        }
    }
}

/// One forward connection and the listeners it carries, for one
/// terminal or one viewer shell command.
pub struct AttachedForwardCarrier {
    /// The shareable state its watcher thread also holds.
    inner: Arc<CarrierInner>,
}

impl AttachedForwardCarrier {
    /// A carrier with no connection yet. It dials on the first
    /// `start_forward` that needs one.
    #[must_use]
    pub fn new(
        server_address: String,
        expected_certificate_fingerprint: String,
    ) -> AttachedForwardCarrier {
        let holder = Arc::new(ForwardConnectionHolder::new());
        AttachedForwardCarrier {
            inner: Arc::new(CarrierInner {
                listeners: Arc::new(Mutex::new(ActiveForwardListeners::new(Arc::clone(&holder)))),
                holder,
                connection: Mutex::new(None),
                slot: Arc::new(CredentialSlot::new()),
                restore_lock: Mutex::new(()),
                is_watcher_started: Mutex::new(false),
                report_line: Mutex::new(None),
                server_address,
                expected_certificate_fingerprint,
            }),
        }
    }

    /// Install the reporter a viewer shell command reads its state
    /// lines through: one line when a restore first fails, one when
    /// the link comes back.
    pub fn set_report_line(&self, report_line: CarrierReportLine) {
        *self
            .inner
            .report_line
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = Some(report_line);
    }

    /// Whether a forward connection stands dialled.
    #[must_use]
    pub fn has_connection(&self) -> bool {
        self.inner.current_connection().is_some()
    }

    /// Dial the connection when none stands, and hand it back.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal or the dial failure.
    pub fn connect(
        &self,
        credential: ForwardCredential,
    ) -> Result<Arc<ForwardConnection>, CarrierForwardError> {
        match self.inner.current_connection() {
            Some(connection) => Ok(connection),
            None => self.inner.dial_fresh_connection(credential),
        }
    }

    /// List the forwards this carrier's grant may see, dialling first
    /// when no connection stands.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal or the dial failure.
    pub fn list_forwards(
        &self,
        credential: ForwardCredential,
    ) -> Result<Vec<koshi_ipc::forward_stream::ForwardRecordRow>, CarrierForwardError> {
        let connection = self.connect(credential)?;
        connection
            .list_forwards()
            .map_err(|control_error| match control_error {
                super::ForwardControlError::LinkDropped => CarrierForwardError::LinkDropped,
                super::ForwardControlError::Closed => {
                    CarrierForwardError::Dial(ForwardDialError::ConnectionClosed)
                }
            })
    }

    /// End one forward, or every visible forward with `None`, on the
    /// carrier's connection. Returns the ids that ended.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal or the dial failure.
    pub fn close_forward(
        &self,
        credential: ForwardCredential,
        forward_id: Option<u64>,
    ) -> Result<Vec<u64>, CarrierForwardError> {
        let connection = self.connect(credential)?;
        match connection.close_forward(forward_id) {
            Ok(closed_forward_ids) => {
                let mut listeners = self
                    .inner
                    .listeners
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
                for closed_forward_id in &closed_forward_ids {
                    listeners.close_forward_local(*closed_forward_id);
                }
                Ok(closed_forward_ids)
            }
            Err(super::ForwardControlError::LinkDropped) => Err(CarrierForwardError::LinkDropped),
            Err(super::ForwardControlError::Closed) => Err(CarrierForwardError::Dial(
                ForwardDialError::ConnectionClosed,
            )),
        }
    }

    /// Start one forward, dialling first when no connection stands.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal, the dial failure,
    /// or the start failure.
    pub fn start_forward(
        &self,
        credential: ForwardCredential,
        direction: ForwardDirection,
        listen_end: &ForwardListenEnd,
        connect_end: &ForwardConnectEnd,
    ) -> Result<RegisteredForward, CarrierForwardError> {
        if self.inner.current_connection().is_none() {
            self.inner.dial_fresh_connection(credential)?;
        }
        let mut listeners = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        Ok(listeners.start_forward(direction, listen_end, connect_end)?)
    }

    /// Restore the carrier after its attach link returned, presenting
    /// `credential` again. Sets the credential slot for the watcher
    /// and attempts the same restore synchronously.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal or the dial failure
    /// of the synchronous attempt. A failure the watcher retries is a
    /// failure here too, and the watcher keeps the generation for its
    /// next event only when this attempt engaged it.
    pub fn note_link_restored(
        &self,
        credential: ForwardCredential,
    ) -> Result<(), CarrierForwardError> {
        let generation = self.inner.slot.set_credential(credential.clone());
        if self.inner.current_connection().is_none() {
            return Ok(());
        }
        match self.inner.restore_with_credential(credential, generation) {
            Ok(_) => Ok(()),
            Err(carrier_error) => Err(carrier_error),
        }
    }

    /// End the carrier on purpose: the watcher stops, the goodbye
    /// goes out when the connection drops, and every listener stops.
    pub fn end_all(&self) {
        self.inner.slot.stop();
        self.inner.holder.clear_current_connection();
        *self
            .inner
            .connection
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = None;
        let mut listeners = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        listeners.close_all_listeners();
    }

    /// The listeners this carrier holds, for a caller that starts or
    /// ends forwards outside the carrier's own calls.
    #[must_use]
    pub fn get_listeners(&self) -> Arc<Mutex<ActiveForwardListeners>> {
        Arc::clone(&self.inner.listeners)
    }

    /// The holder its listeners open streams through.
    #[must_use]
    pub fn get_holder(&self) -> Arc<ForwardConnectionHolder> {
        Arc::clone(&self.inner.holder)
    }
}

impl Drop for AttachedForwardCarrier {
    fn drop(&mut self) {
        self.end_all();
    }
}
