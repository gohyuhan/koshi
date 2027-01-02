//! The carrying client behind one attached terminal or one viewer
//! shell command: the forward connection it dials, the listeners it
//! holds, and the return or fresh dial that follows a dropped link.
//!
//! A watcher thread restores the link: it blocks on the forward link's
//! own drop event, then waits on a credential slot for a usable
//! credential: a fresh ticket from a restored attach, or the standing
//! credential once its pause passes. The pause of a grant secret is the
//! attach client's own restart poll interval. A ticket is presented again
//! only while its attach stands
//! ([`AttachedForwardCarrier::note_attach_link_lost`]). Its pause is
//! [`FIRST_LINK_RETRY_DELAY`] and doubles up to [`MAX_LINK_RETRY_DELAY`],
//! and a ticket that the server refused for good waits for the next
//! attach. A grant secret is read from the saved server again before each
//! restore.
//!
//! `note_link_restored` sets the slot and attempts the same restore
//! synchronously. Every dial, restore, start, list and close runs under
//! one operation lock, and a credential generation is consumed only by an
//! attempt that engaged the return. No call holds the listeners lock
//! across a round trip to the router.

use crate::error::CliError;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use koshi_ipc::forward_stream::{ForwardConnectEnd, ForwardDirection, ForwardListenEnd};
use koshi_ipc::remote_wire::{is_retryable_refusal, ForwardCredential};

use super::listener::{
    bind_viewer_listen_end, take_viewer_port_lock, ActiveForwardListeners, ForwardConnectionHolder,
    StartForwardError,
};
use super::{
    dial_forward_connection, ForwardConnection, ForwardControlError, ForwardDialError,
    ForwardRegisterError, ForwardReturnOutcome, RegisteredForward,
};

use crate::remote_client::{
    prepare_saved_server, SavedServerHandle, REMOTE_RESTART_POLL_INTERVAL_DURATION,
};

#[cfg(test)]
mod tests;

/// The pause before the first retry of a forward dial that failed for a
/// reason that can pass ([`CarrierForwardError::is_retryable`]).
pub const FIRST_LINK_RETRY_DELAY: Duration = Duration::from_secs(1);

/// The longest pause between two of those retries. Each failed retry
/// doubles the pause up to this one.
pub const MAX_LINK_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Why the carrier could not start or restore one forward.
#[derive(Debug)]
pub enum CarrierForwardError {
    /// The server admits no such connection with this secret, or runs another
    /// release. The error names the cause and the step.
    NotAdmitted(CliError),
    /// The dial was refused, with the server's refusal sentence.
    Refused(String),
    /// The dial itself failed.
    Dial(ForwardDialError),
    /// Starting the listener failed.
    Start(StartForwardError),
    /// The link dropped before the answer landed.
    LinkDropped,
}

impl CarrierForwardError {
    /// Whether the same dial can succeed after this error: a failed connect,
    /// TLS handshake or opening frame, a closed connection, a dropped link, or
    /// a refusal that says nothing against the credential
    /// ([`is_retryable_refusal`]). Every other refusal from the server, a frame
    /// no forward dial expects, and a refused bind or registration give
    /// `false`.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            CarrierForwardError::Dial(
                ForwardDialError::Transport(_) | ForwardDialError::ConnectionClosed,
            )
            | CarrierForwardError::LinkDropped
            | CarrierForwardError::Start(
                StartForwardError::LinkDropped | StartForwardError::Closed,
            ) => true,
            CarrierForwardError::Refused(message)
            | CarrierForwardError::Dial(ForwardDialError::Refused { message }) => {
                is_retryable_refusal(message)
            }
            CarrierForwardError::NotAdmitted(_)
            | CarrierForwardError::Dial(
                ForwardDialError::NotAdmitted(_)
                | ForwardDialError::UnexpectedFrame
                | ForwardDialError::LinkNotDropped,
            )
            | CarrierForwardError::Start(
                StartForwardError::BindRefused(_)
                | StartForwardError::RegisterRefused(_)
                | StartForwardError::EndedAtStart
                | StartForwardError::ListenPortLocked { .. }
                | StartForwardError::PortLockFailed { .. },
            ) => false,
        }
    }
}

impl std::fmt::Display for CarrierForwardError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CarrierForwardError::NotAdmitted(lasting_refusal) => {
                write!(formatter, "{lasting_refusal}")
            }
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
            CarrierForwardError::NotAdmitted(lasting_refusal) => Some(lasting_refusal),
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
            ForwardDialError::NotAdmitted(lasting_refusal) => {
                CarrierForwardError::NotAdmitted(lasting_refusal)
            }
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

/// A reporter of one forward link that the drop watcher brought back.
pub type CarrierLinkRestoredReporter = Arc<dyn Fn() + Send + Sync>;

/// A reporter of one forward that a record-ended frame from the router
/// stopped on this side: its direction and its bound listen end. It runs
/// while the carrier's listener lock is held, so a
/// [`list_viewer_listen_ends`](AttachedForwardCarrier::list_viewer_listen_ends)
/// call that no longer lists the stopped forward returns after the
/// reporter returned. The reporter must not call the carrier.
pub type CarrierRecordEndedReporter = Arc<dyn Fn(ForwardDirection, ForwardListenEnd) + Send + Sync>;

/// A reporter of a carrier that holds no forward any more after a change its
/// owner did not ask for: a record-ended frame from the router, a registration
/// the router refused, a resume after which the router lists no held forward,
/// or a grant secret the server refused for good
/// ([`take_lasting_refusal`](AttachedForwardCarrier::take_lasting_refusal)).
/// It runs with no listener lock held. The reporter must not call the carrier.
pub type CarrierEmptyReporter = Arc<dyn Fn() + Send + Sync>;

/// The lock-held credential slot state.
#[derive(Debug)]
struct CredentialSlotState {
    /// The latest credential a restore presented.
    credential: Option<ForwardCredential>,
    /// Rises on every credential a caller sets.
    generation: u64,
    /// The latest generation an engaged restore consumed.
    consumed_generation: u64,
    /// Whether the attach whose ticket a restore presents stands.
    is_attach_link_up: bool,
    /// Whether the carrier ended.
    is_stopped: bool,
}

impl CredentialSlotState {
    /// How long a wait lasts before it gives the standing credential again:
    /// [`REMOTE_RESTART_POLL_INTERVAL_DURATION`] for a grant secret, and
    /// `ticket_retry_delay` for a ticket whose attach stands. `None` waits for
    /// a new credential.
    fn compute_retry_delay(&self, ticket_retry_delay: Option<Duration>) -> Option<Duration> {
        match &self.credential {
            Some(ForwardCredential::GrantSecret(_)) => Some(REMOTE_RESTART_POLL_INTERVAL_DURATION),
            Some(ForwardCredential::TransferTicket(_)) if self.is_attach_link_up => {
                ticket_retry_delay
            }
            _ => None,
        }
    }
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
                is_attach_link_up: true,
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

    /// Set whether the attach whose ticket a restore presents stands. Every
    /// running wait computes its pause again.
    fn set_attach_link_up(&self, is_attach_link_up: bool) {
        self.state
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .is_attach_link_up = is_attach_link_up;
        self.changed.notify_all();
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

    /// Wait for a credential newer than `after_generation`, or for the pause
    /// of the standing one to pass
    /// ([`CredentialSlotState::compute_retry_delay`] with
    /// `ticket_retry_delay`). Returns the credential and its generation, or
    /// `None` when stopped.
    fn wait_for_credential(
        &self,
        after_generation: u64,
        ticket_retry_delay: Option<Duration>,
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
            match state.compute_retry_delay(ticket_retry_delay) {
                Some(retry_delay) => {
                    let (wait_guard, wait_outcome) = self
                        .changed
                        .wait_timeout(state, retry_delay)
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
    /// The connection streams open on, shared with the listeners.
    holder: Arc<ForwardConnectionHolder>,
    /// The forwards it holds.
    listeners: Arc<Mutex<ActiveForwardListeners>>,
    /// The credential restores present.
    slot: Arc<CredentialSlot>,
    /// Serializes every dial, restore, start, list and close.
    operation_lock: Mutex<()>,
    /// Whether the watcher thread started.
    is_watcher_started: Mutex<bool>,
    /// The failure reporter, for a viewer shell command: one line per
    /// change of state.
    report_line: Mutex<Option<CarrierReportLine>>,
    /// The reporter of each forward that a record-ended frame stopped.
    record_ended_reporter: Arc<Mutex<Option<CarrierRecordEndedReporter>>>,
    /// The reporter of a carrier left with no forward.
    empty_reporter: Arc<Mutex<Option<CarrierEmptyReporter>>>,
    /// The refusal of a grant secret that ended the carrier, until its owner
    /// takes it.
    lasting_refusal: Mutex<Option<CarrierForwardError>>,
    /// The reporter of each forward link the drop watcher brought back.
    link_restored_reporter: Mutex<Option<CarrierLinkRestoredReporter>>,
    /// The saved server every dial reaches.
    saved_server_handle: SavedServerHandle,
    /// The fingerprint every dial expects.
    expected_certificate_fingerprint: String,
    /// The folder that holds the loopback port locks of this user's
    /// forwards on this machine.
    port_lock_directory: PathBuf,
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

    /// Report through the empty reporter, if any, when the carrier holds no
    /// forward.
    fn report_empty_if_no_forward_left(&self) {
        if self.lock_listeners().is_empty() {
            report_carrier_empty(&self.empty_reporter);
        }
    }

    /// Stop the watcher, drop the connection, and stop every forward.
    fn end_all(&self) {
        self.slot.stop();
        let mut listeners = self.lock_listeners();
        listeners.clear_connection();
        listeners.close_all_listeners();
    }

    fn lock_operation(&self) -> std::sync::MutexGuard<'_, ()> {
        self.operation_lock
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    fn lock_listeners(&self) -> std::sync::MutexGuard<'_, ActiveForwardListeners> {
        self.listeners
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
    }

    /// The standing connection, or a fresh dial when none stands. The
    /// caller holds the operation lock.
    fn find_or_connect(
        self: &Arc<Self>,
        credential: ForwardCredential,
    ) -> Result<Arc<ForwardConnection>, CarrierForwardError> {
        match self.holder.current_connection() {
            Some(connection) => Ok(connection),
            None => self.connect_fresh(credential),
        }
    }

    /// Dial a fresh connection with `credential`, save the address it
    /// opened on, point the listeners at it, and register every held
    /// forward on it again. The caller holds the operation lock.
    fn connect_fresh(
        self: &Arc<Self>,
        credential: ForwardCredential,
    ) -> Result<Arc<ForwardConnection>, CarrierForwardError> {
        let dial_addresses = self.saved_server_handle.refresh_dial_addresses();
        let connection = Arc::new(dial_forward_connection(
            &dial_addresses,
            &self.expected_certificate_fingerprint,
            credential.clone(),
        )?);
        self.saved_server_handle
            .save_reached_address(&dial_addresses, &connection.get_reached_address());
        let listeners_for_handler: Weak<Mutex<ActiveForwardListeners>> =
            Arc::downgrade(&self.listeners);
        let record_ended_reporter = Arc::clone(&self.record_ended_reporter);
        let empty_reporter = Arc::clone(&self.empty_reporter);
        connection.set_forward_record_ended_handler(Arc::new(move |forward_id| {
            let Some(listeners) = listeners_for_handler.upgrade() else {
                return;
            };
            let mut listeners_guard = listeners
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            let closed_listener_specs = listeners_guard.close_forward_local(forward_id);
            let reporter = record_ended_reporter
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner())
                .clone();
            let is_carrier_empty = !closed_listener_specs.is_empty() && listeners_guard.is_empty();
            if let Some(reporter) = reporter {
                for (direction, bound_listen_end) in closed_listener_specs {
                    reporter(direction, bound_listen_end);
                }
            }
            drop(listeners_guard);
            if is_carrier_empty {
                report_carrier_empty(&empty_reporter);
            }
        }));
        {
            let mut listeners = self.lock_listeners();
            if self.slot.is_stopped() {
                return Err(CarrierForwardError::Start(StartForwardError::Closed));
            }
            listeners.set_fresh_connection(Arc::clone(&connection));
        }
        self.slot.set_credential(credential);
        self.spawn_watcher_once();
        self.register_unregistered_listeners(&connection);
        Ok(connection)
    }

    /// Register every forward not registered on `connection`. A forward
    /// the router refuses stops and is reported; a dropped link leaves
    /// the rest unregistered for the next restore.
    fn register_unregistered_listeners(&self, connection: &ForwardConnection) {
        let unregistered_listeners = self.lock_listeners().list_unregistered_listeners();
        for listener in unregistered_listeners {
            let (direction, bound_listen_end, connect_end) = listener.read_spec();
            match connection.register_forward(direction, &bound_listen_end, &connect_end) {
                Ok(registered) => {
                    let mut listeners = self.lock_listeners();
                    listener.set_registered(&registered);
                    if listeners.close_forward_local_if_unheld(
                        registered.forward_id,
                        connection.get_engine(),
                    ) {
                        drop(listeners);
                        self.report(format!(
                            "koshi forward: forward {} ended as it registered again",
                            registered.forward_id
                        ));
                        self.report_empty_if_no_forward_left();
                    }
                }
                Err(ForwardRegisterError::Refused(refusal)) => {
                    self.lock_listeners().remove_listener(&listener);
                    self.report(format!(
                        "koshi forward: a forward stopped: {}",
                        StartForwardError::RegisterRefused(refusal)
                    ));
                    self.report_empty_if_no_forward_left();
                }
                Err(ForwardRegisterError::LinkDropped | ForwardRegisterError::Closed) => return,
            }
        }
    }

    /// Point the listeners at no connection. The caller holds the
    /// operation lock.
    fn clear_connection(&self) {
        self.lock_listeners().clear_connection();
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

    /// `credential` with the secret the saved server holds now, when it is a
    /// grant secret. A join that is pending in the saved server is finished
    /// first ([`prepare_saved_server`]). A transfer ticket stays as it is, and
    /// so does the secret of a server that is not found or whose pending join
    /// got no answer.
    ///
    /// Example: `koshi forward` runs under a grant that ended, and `koshi join --invite`
    /// gives the saved server a new secret. The next restore presents that one.
    fn refresh_grant_secret(&self, credential: ForwardCredential) -> ForwardCredential {
        if !matches!(credential, ForwardCredential::GrantSecret(_)) {
            return credential;
        }
        let Ok(saved_server) = self.saved_server_handle.refresh_saved_server() else {
            return credential;
        };
        match prepare_saved_server(&saved_server, None) {
            Ok(prepared_server) => ForwardCredential::GrantSecret(prepared_server.connection_token),
            Err(_) => credential,
        }
    }

    /// Restore with `credential` at `generation`: resume the standing
    /// connection in place and save the address it opened on, or dial
    /// fresh and register every held forward again when the router holds
    /// nothing for the old token.
    fn restore_with_credential(
        self: &Arc<Self>,
        credential: ForwardCredential,
        generation: u64,
    ) -> Result<RestoreOutcome, CarrierForwardError> {
        let _operation_guard = self.lock_operation();
        let Some(connection) = self.holder.current_connection() else {
            self.slot.mark_consumed(generation);
            self.connect_fresh(credential)?;
            return Ok(RestoreOutcome::Restored);
        };
        if connection.get_engine().is_link_live() {
            return Ok(RestoreOutcome::AlreadyLive);
        }
        self.slot.mark_consumed(generation);
        let dial_addresses = self.saved_server_handle.refresh_dial_addresses();
        match connection.return_after_drop(&dial_addresses, credential.clone()) {
            Ok(ForwardReturnOutcome::Resumed) => {
                self.saved_server_handle
                    .save_reached_address(&dial_addresses, &connection.get_reached_address());
                self.reconcile_after_resume(&connection);
                self.register_unregistered_listeners(&connection);
                Ok(RestoreOutcome::Restored)
            }
            Ok(ForwardReturnOutcome::StreamsEnded) => {
                self.clear_connection();
                drop(connection);
                self.connect_fresh(credential)?;
                Ok(RestoreOutcome::Restored)
            }
            Err(ForwardDialError::LinkNotDropped) => Ok(RestoreOutcome::AlreadyLive),
            Err(ForwardDialError::ConnectionClosed) => {
                self.clear_connection();
                Err(CarrierForwardError::Dial(
                    ForwardDialError::ConnectionClosed,
                ))
            }
            Err(dial_error) => Err(CarrierForwardError::from(dial_error)),
        }
    }

    /// Match the held forwards to the router's list after a resume:
    /// close each local forward the router no longer lists, and end
    /// each record this connection carries that no local forward holds.
    /// A list or close that fails leaves the rest for the next resume. A
    /// carrier that held forwards and holds none after the match reports
    /// through the empty reporter.
    fn reconcile_after_resume(&self, connection: &ForwardConnection) {
        let Ok(router_rows) = connection.list_forwards() else {
            return;
        };
        let standing_forward_ids: HashSet<u64> =
            router_rows.iter().map(|row| row.forward_id).collect();
        let (unheld_carried_forward_ids, is_carrier_empty): (Vec<u64>, bool) = {
            let mut listeners = self.lock_listeners();
            let had_forwards = !listeners.is_empty();
            listeners.reconcile_with_router_rows(&standing_forward_ids);
            let is_carrier_empty = had_forwards && listeners.is_empty();
            let held_forward_ids: HashSet<u64> = listeners
                .list_registered_forward_ids()
                .into_iter()
                .collect();
            let unheld_carried_forward_ids = router_rows
                .iter()
                .filter(|row| row.is_carried_by_this_connection)
                .map(|row| row.forward_id)
                .filter(|forward_id| !held_forward_ids.contains(forward_id))
                .collect();
            (unheld_carried_forward_ids, is_carrier_empty)
        };
        if is_carrier_empty {
            report_carrier_empty(&self.empty_reporter);
        }
        for unheld_forward_id in unheld_carried_forward_ids {
            if connection.close_forward(Some(unheld_forward_id)).is_err() {
                return;
            }
        }
    }
}

/// The watcher body: block on the forward link's drop event, wait for
/// a usable credential, restore, and report each change of state once.
///
/// A ticket is presented again after a pause: [`FIRST_LINK_RETRY_DELAY`] after
/// a restore that landed and after the first failure of a new ticket, then
/// twice the last pause, at most [`MAX_LINK_RETRY_DELAY`]. A failure that is not
/// retryable ([`CarrierForwardError::is_retryable`]) waits for a new ticket.
///
/// A grant secret is presented again after
/// [`REMOTE_RESTART_POLL_INTERVAL_DURATION`]. A failure of a grant secret that
/// is not retryable ends the carrier: the watcher keeps the failure for
/// [`take_lasting_refusal`](AttachedForwardCarrier::take_lasting_refusal), stops
/// every forward, reports through the empty reporter, and dials no more.
fn run_link_watcher(inner: Arc<CarrierInner>) {
    let mut last_engaged_generation: u64 = 0;
    let mut ticket_retry_delay = Some(FIRST_LINK_RETRY_DELAY);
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
        if let Some((engine, link_generation)) = link_snapshot {
            engine.wait_for_link_drop(link_generation);
        }
        if inner.slot.is_stopped() {
            return;
        }
        let Some((credential, generation)) = inner
            .slot
            .wait_for_credential(last_engaged_generation, ticket_retry_delay)
        else {
            return;
        };
        let credential = inner.refresh_grant_secret(credential);
        let is_grant_secret = matches!(credential, ForwardCredential::GrantSecret(_));
        match inner.restore_with_credential(credential, generation) {
            Ok(RestoreOutcome::Restored) => {
                last_engaged_generation = generation;
                ticket_retry_delay = Some(FIRST_LINK_RETRY_DELAY);
                if has_reported_failure {
                    inner.report("koshi forward: the forward link is back".to_string());
                    has_reported_failure = false;
                }
                let link_restored_reporter = inner
                    .link_restored_reporter
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner())
                    .clone();
                if let Some(link_restored_reporter) = link_restored_reporter {
                    link_restored_reporter();
                }
            }
            Ok(RestoreOutcome::AlreadyLive) => {}
            Err(carrier_error) if is_grant_secret && !carrier_error.is_retryable() => {
                *inner
                    .lasting_refusal
                    .lock()
                    .unwrap_or_else(|poison_error| poison_error.into_inner()) = Some(carrier_error);
                inner.end_all();
                report_carrier_empty(&inner.empty_reporter);
                return;
            }
            Err(carrier_error) => {
                ticket_retry_delay = if !carrier_error.is_retryable() {
                    None
                } else if generation == last_engaged_generation {
                    ticket_retry_delay
                        .map(|retry_delay| (retry_delay * 2).min(MAX_LINK_RETRY_DELAY))
                } else {
                    Some(FIRST_LINK_RETRY_DELAY)
                };
                last_engaged_generation = generation;
                if !has_reported_failure {
                    inner.report(format!("koshi forward: {carrier_error}"));
                    has_reported_failure = true;
                }
            }
        }
    }
}

/// Call the reporter `empty_reporter` holds, if any.
fn report_carrier_empty(empty_reporter: &Mutex<Option<CarrierEmptyReporter>>) {
    let reporter = empty_reporter
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
        .clone();
    if let Some(reporter) = reporter {
        reporter();
    }
}

/// Map a list or close failure to the carrier's error.
fn map_control_error(control_error: ForwardControlError) -> CarrierForwardError {
    match control_error {
        ForwardControlError::LinkDropped => CarrierForwardError::LinkDropped,
        ForwardControlError::Closed => {
            CarrierForwardError::Dial(ForwardDialError::ConnectionClosed)
        }
    }
}

/// Tells which loopback ports of this machine a carrier forwards, from any
/// thread. It keeps no forward alive: once the carrier is gone, no port is
/// forwarded.
#[derive(Debug, Clone)]
pub struct ForwardedPortReader {
    /// The forwards of the carrier.
    listeners: Weak<Mutex<ActiveForwardListeners>>,
}

impl ForwardedPortReader {
    /// The `localhost` port of this machine that reaches `port` of the
    /// session machine through a viewer-side forward of the carrier.
    #[must_use]
    pub fn find_localhost_port(&self, port: u16) -> Option<u16> {
        self.listeners.upgrade().and_then(|listeners| {
            listeners
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner())
                .find_localhost_port(port)
        })
    }
}

/// One forward connection and the forwards it carries, for one
/// terminal or one viewer shell command.
pub struct AttachedForwardCarrier {
    /// The shareable state its watcher thread also holds.
    inner: Arc<CarrierInner>,
}

impl AttachedForwardCarrier {
    /// A carrier with no connection yet. It dials on the first call
    /// that needs one. Its viewer listeners on loopback ports take their
    /// port locks in `port_lock_directory`.
    #[must_use]
    pub fn new(
        saved_server_handle: SavedServerHandle,
        expected_certificate_fingerprint: String,
        port_lock_directory: PathBuf,
    ) -> AttachedForwardCarrier {
        let holder = Arc::new(ForwardConnectionHolder::new());
        AttachedForwardCarrier {
            inner: Arc::new(CarrierInner {
                listeners: Arc::new(Mutex::new(ActiveForwardListeners::new(Arc::clone(&holder)))),
                holder,
                slot: Arc::new(CredentialSlot::new()),
                operation_lock: Mutex::new(()),
                is_watcher_started: Mutex::new(false),
                report_line: Mutex::new(None),
                record_ended_reporter: Arc::new(Mutex::new(None)),
                empty_reporter: Arc::new(Mutex::new(None)),
                lasting_refusal: Mutex::new(None),
                link_restored_reporter: Mutex::new(None),
                saved_server_handle,
                expected_certificate_fingerprint,
                port_lock_directory,
            }),
        }
    }

    /// Install the reporter of the forwards that the router's record-ended
    /// frames stop on this side. The reporter runs once per stopped
    /// forward, on the thread that applies the frame, after the forward's
    /// sockets closed.
    pub fn set_record_ended_reporter(&self, reporter: CarrierRecordEndedReporter) {
        *self
            .inner
            .record_ended_reporter
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = Some(reporter);
    }

    /// Install the reporter of a carrier left with no forward
    /// ([`CarrierEmptyReporter`]). When the carrier holds no forward at the
    /// install, the reporter runs once before this returns.
    pub fn set_empty_reporter(&self, reporter: CarrierEmptyReporter) {
        let listeners = self.inner.lock_listeners();
        *self
            .inner
            .empty_reporter
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = Some(Arc::clone(&reporter));
        let is_carrier_empty = listeners.is_empty();
        drop(listeners);
        if is_carrier_empty {
            reporter();
        }
    }

    /// Take the refusal of the grant secret that ended this carrier, or `None`
    /// while no such refusal ended it. A second call gives `None`.
    pub fn take_lasting_refusal(&self) -> Option<CarrierForwardError> {
        self.inner
            .lasting_refusal
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .take()
    }

    /// Install the reporter of the forward links that the drop watcher
    /// brings back. The reporter runs on the watcher thread after each
    /// restore that landed, once the held forwards registered again.
    pub fn set_link_restored_reporter(&self, reporter: CarrierLinkRestoredReporter) {
        *self
            .inner
            .link_restored_reporter
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = Some(reporter);
    }

    /// Install the reporter a viewer shell command reads its state
    /// lines through: one line when a restore first fails, one when
    /// the link comes back, and one per forward that stops. A grant secret
    /// that the server refuses for good gives no line:
    /// [`take_lasting_refusal`](Self::take_lasting_refusal) gives the refusal.
    pub fn set_report_line(&self, report_line: CarrierReportLine) {
        *self
            .inner
            .report_line
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = Some(report_line);
    }

    /// List the forwards this carrier's grant may see, dialling first
    /// when no connection stands.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal, the dial failure, or
    /// the dropped link.
    pub fn list_forwards(
        &self,
        credential: ForwardCredential,
    ) -> Result<Vec<koshi_ipc::forward_stream::ForwardRecordRow>, CarrierForwardError> {
        let _operation_guard = self.inner.lock_operation();
        let connection = self.inner.find_or_connect(credential)?;
        connection.list_forwards().map_err(map_control_error)
    }

    /// End one forward, or every visible forward with `None`, on the
    /// carrier's connection. Returns the ids that ended.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal, the dial failure, or
    /// the dropped link.
    pub fn close_forward(
        &self,
        credential: ForwardCredential,
        forward_id: Option<u64>,
    ) -> Result<Vec<u64>, CarrierForwardError> {
        let _operation_guard = self.inner.lock_operation();
        let connection = self.inner.find_or_connect(credential)?;
        let closed_forward_ids = connection
            .close_forward(forward_id)
            .map_err(map_control_error)?;
        let mut listeners = self.inner.lock_listeners();
        for closed_forward_id in &closed_forward_ids {
            listeners.close_forward_local(*closed_forward_id);
        }
        Ok(closed_forward_ids)
    }

    /// Start one forward: take the port lock of a viewer listener on a
    /// loopback port, dial when no connection stands, bind the listen end
    /// on this machine when the viewer listens, register it with the
    /// router, then hold it. A start that fails closes its socket first,
    /// then lets go of its port lock.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal, the dial failure,
    /// or the start failure. [`StartForwardError::ListenPortLocked`] when
    /// another koshi forward on this machine holds the port lock, and
    /// [`StartForwardError::EndedAtStart`] when the router ended the record
    /// before the carrier held it.
    pub fn start_forward(
        &self,
        credential: ForwardCredential,
        direction: ForwardDirection,
        listen_end: &ForwardListenEnd,
        connect_end: &ForwardConnectEnd,
    ) -> Result<RegisteredForward, CarrierForwardError> {
        let _operation_guard = self.inner.lock_operation();
        let port_lock =
            take_viewer_port_lock(&self.inner.port_lock_directory, direction, listen_end)?;
        let connection = self.inner.find_or_connect(credential)?;
        let (bound_listen_end, bound_listener) = bind_viewer_listen_end(direction, listen_end)?;
        let registered = connection
            .register_forward(direction, &bound_listen_end, connect_end)
            .map_err(StartForwardError::from)?;
        let mut listeners = self.inner.lock_listeners();
        if self.inner.slot.is_stopped() {
            return Err(CarrierForwardError::Start(StartForwardError::Closed));
        }
        listeners.insert_started_forward(
            &registered,
            direction,
            connect_end.clone(),
            bound_listener,
            port_lock,
        );
        if listeners.close_forward_local_if_unheld(registered.forward_id, connection.get_engine()) {
            return Err(CarrierForwardError::Start(StartForwardError::EndedAtStart));
        }
        Ok(registered)
    }

    /// A reader of the loopback ports this carrier forwards.
    #[must_use]
    pub fn build_forwarded_port_reader(&self) -> ForwardedPortReader {
        ForwardedPortReader {
            listeners: Arc::downgrade(&self.inner.listeners),
        }
    }

    /// The bound listen ends of every viewer-side forward this carrier
    /// holds, registered or not.
    #[must_use]
    pub fn list_viewer_listen_ends(&self) -> Vec<ForwardListenEnd> {
        self.inner.lock_listeners().list_viewer_listen_ends()
    }

    /// The `localhost` port and the session machine's port of each
    /// viewer-side forward `localhost` reaches
    /// ([`ActiveForwardListeners::list_localhost_routes`]).
    #[must_use]
    pub fn list_localhost_routes(&self) -> Vec<(u16, u16)> {
        self.inner.lock_listeners().list_localhost_routes()
    }

    /// Stop every viewer-side forward whose bound listen end equals
    /// `listen_end`, with no round trip to the router. The sockets are
    /// closed when this returns. Returns the record ids those forwards held
    /// on the current connection; [`close_forward`](Self::close_forward)
    /// ends them on the router.
    pub fn stop_viewer_forward(&self, listen_end: &ForwardListenEnd) -> Vec<u64> {
        let _operation_guard = self.inner.lock_operation();
        self.inner
            .lock_listeners()
            .stop_viewer_listeners(listen_end)
    }

    /// End every forward this carrier holds, in both directions, with no round
    /// trip to the router. The sockets of the forwards and of their open
    /// connections are closed when this returns, and the carrier can start new
    /// forwards. Returns one item per forward: its record id on the current
    /// connection, or `None` for a forward not registered on it.
    /// [`close_forward`](Self::close_forward) ends the records on the router.
    pub fn end_every_forward(&self) -> Vec<Option<u64>> {
        let _operation_guard = self.inner.lock_operation();
        self.inner.lock_listeners().end_every_forward()
    }

    /// Note that the attach whose ticket this carrier presents lost its link.
    /// The watcher presents that ticket no second time until
    /// [`note_link_restored`](Self::note_link_restored).
    pub fn note_attach_link_lost(&self) {
        self.inner.slot.set_attach_link_up(false);
    }

    /// End the forward link at once, with no wait for its socket. The forwards
    /// and their open connections stay for the next restore. Changes nothing
    /// with no link.
    pub fn drop_link(&self) {
        if let Some(connection) = self.inner.holder.current_connection() {
            connection
                .get_engine()
                .drop_link(connection.get_link_generation());
        }
    }

    /// Restore the carrier after its attach link returned, presenting
    /// `credential` again. Sets the credential slot for the watcher
    /// and attempts the same restore synchronously.
    ///
    /// # Errors
    /// [`CarrierForwardError`] naming the refusal or the dial failure
    /// of the synchronous attempt. The watcher tries again after a
    /// failure that is retryable ([`CarrierForwardError::is_retryable`]).
    pub fn note_link_restored(
        &self,
        credential: ForwardCredential,
    ) -> Result<(), CarrierForwardError> {
        self.inner.slot.set_attach_link_up(true);
        let generation = self.inner.slot.set_credential(credential.clone());
        if self.inner.holder.current_connection().is_none() {
            return Ok(());
        }
        match self.inner.restore_with_credential(credential, generation) {
            Ok(_) => Ok(()),
            Err(carrier_error) => Err(carrier_error),
        }
    }

    /// End the carrier on purpose: the watcher stops, the goodbye
    /// goes out when the connection drops, and every forward stops.
    pub fn end_all(&self) {
        self.inner.end_all();
    }
}

impl Drop for AttachedForwardCarrier {
    fn drop(&mut self) {
        self.end_all();
    }
}
