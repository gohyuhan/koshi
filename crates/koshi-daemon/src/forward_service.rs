//! The router side of a forward connection: the away registry and the
//! forward records.
//!
//! A forward connection that drops goes away: this registry holds its
//! stream engine, keyed by the hash of its resume token, under its grant.
//! A return takes the away connection back. An away connection ends at
//! the away limit, when a ninth away connection of its grant arrives, or
//! when its grant ends.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use koshi_ipc::forward_listen::{
    bind_forward_listen_end, fill_bound_listen_port, AcceptSource, BoundForwardListener,
    ForwardListenerSignal, PendingAcceptedSocket,
};
use koshi_ipc::forward_stream::{
    CarriedSocket, ForwardConnectEnd, ForwardControlAnswer, ForwardControlAskRequest,
    ForwardControlFrame, ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRecordState,
    ForwardRegisterRefusal, ForwardStreamEngine,
};
use koshi_ipc::remote_tokens::is_token_hash_matching;

/// How many away forward connections one grant holds at once: 8. A ninth
/// going away ends the one away longest.
pub(crate) const MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT: usize = 8;

/// How long a forward connection may stay away before it ends: 24 hours.
pub(crate) const FORWARD_AWAY_LIMIT_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// One forward connection that is away: its engine, its grant, and the
/// current and previous resume token hashes.
pub(crate) struct AwayForwardConnection {
    /// The hash of the grant the connection was admitted under.
    pub(crate) grant_token_hash: String,
    /// The hash of the resume token the last admitted answer carried.
    pub(crate) current_resume_token_hash: String,
    /// The hash carried before that one, when it stands.
    pub(crate) previous_resume_token_hash: Option<String>,
    /// The stream engine with its sockets and kept bytes.
    pub(crate) engine: ForwardStreamEngine,
    /// When the connection went away.
    pub(crate) went_away_at: Instant,
}

/// One away connection as a restart carry reads it.
pub(crate) struct AwayForwardConnectionSnapshot {
    /// The hash of the grant the connection was admitted under.
    pub(crate) grant_token_hash: String,
    /// The hash of the resume token the last admitted answer carried.
    pub(crate) current_resume_token_hash: String,
    /// The hash carried before that one, when it stands.
    pub(crate) previous_resume_token_hash: Option<String>,
    /// The stream engine with its sockets and kept bytes.
    pub(crate) engine: ForwardStreamEngine,
    /// When the connection went away.
    pub(crate) went_away_at: Instant,
}

/// The away forward connections of this router, per grant.
pub(crate) struct ForwardConnectionRegistry {
    away_connections: Vec<AwayForwardConnection>,
    away_limit_duration: Duration,
}

impl Default for ForwardConnectionRegistry {
    fn default() -> ForwardConnectionRegistry {
        ForwardConnectionRegistry::new()
    }
}

impl ForwardConnectionRegistry {
    /// An empty registry with the production away limit.
    #[must_use]
    pub(crate) fn new() -> ForwardConnectionRegistry {
        ForwardConnectionRegistry {
            away_connections: Vec::new(),
            away_limit_duration: FORWARD_AWAY_LIMIT_DURATION,
        }
    }

    /// An empty registry with the given away limit. Tests pass a short one.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_with_away_limit_duration(
        away_limit_duration: Duration,
    ) -> ForwardConnectionRegistry {
        ForwardConnectionRegistry {
            away_connections: Vec::new(),
            away_limit_duration,
        }
    }

    /// Take back the away connection of `grant_token_hash` whose current or
    /// previous resume token hash matches `presented_resume_token_hash`.
    /// Every away connection of the grant is compared through its last byte, whatever
    /// matched before it.
    pub(crate) fn take_away_for_return(
        &mut self,
        grant_token_hash: &str,
        presented_resume_token_hash: &str,
    ) -> Option<AwayForwardConnection> {
        let mut matched_index: Option<usize> = None;
        for (away_connection_index, away_connection) in self.away_connections.iter().enumerate() {
            if away_connection.grant_token_hash != grant_token_hash {
                continue;
            }
            let is_current_matching = is_token_hash_matching(
                &away_connection.current_resume_token_hash,
                presented_resume_token_hash,
            );
            let is_previous_matching: bool = away_connection
                .previous_resume_token_hash
                .as_deref()
                .is_some_and(|previous_resume_token_hash| {
                    is_token_hash_matching(previous_resume_token_hash, presented_resume_token_hash)
                });
            if is_current_matching || is_previous_matching {
                matched_index = Some(away_connection_index);
            }
        }
        matched_index.map(|matched_index| self.away_connections.remove(matched_index))
    }

    /// Hold one connection a restart carried, as away, with no per-grant
    /// cap: every connection that stood live or away before the restart
    /// stands away after it.
    pub(crate) fn insert_carried_away_connection(
        &mut self,
        away_connection: AwayForwardConnection,
    ) {
        self.away_connections.push(away_connection);
    }

    /// Hold one more away connection. At the per-grant cap, the away connection away
    /// longest ends first: its engine closes.
    pub(crate) fn insert_away_connection(&mut self, away_connection: AwayForwardConnection) {
        let grant_token_hash = away_connection.grant_token_hash.clone();
        let mut grant_away_connection_count = self
            .away_connections
            .iter()
            .filter(|away_connection| away_connection.grant_token_hash == grant_token_hash)
            .count();
        while grant_away_connection_count >= MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT {
            let mut oldest_index: Option<usize> = None;
            let indexed_away_connections = self.away_connections.iter().enumerate();
            for (away_connection_index, away_connection) in indexed_away_connections {
                if away_connection.grant_token_hash != grant_token_hash {
                    continue;
                }
                let is_oldest = oldest_index.is_none_or(|oldest_index| {
                    away_connection.went_away_at < self.away_connections[oldest_index].went_away_at
                });
                if is_oldest {
                    oldest_index = Some(away_connection_index);
                }
            }
            let Some(oldest_index) = oldest_index else {
                break;
            };
            let ended_away_connection = self.away_connections.remove(oldest_index);
            ended_away_connection.engine.close_all();
            grant_away_connection_count -= 1;
        }
        self.away_connections.push(away_connection);
    }

    /// End every away connection at or past the away limit at `now`.
    pub(crate) fn expire_away_connections(&mut self, now: Instant) {
        let away_limit_duration = self.away_limit_duration;
        self.away_connections.retain(|away_connection| {
            if now.saturating_duration_since(away_connection.went_away_at) >= away_limit_duration {
                away_connection.engine.close_all();
                false
            } else {
                true
            }
        });
    }

    /// End every away connection of the grants whose token hashes are in
    /// `token_hashes`.
    pub(crate) fn end_away_connections_for_token_hashes(&mut self, token_hashes: &[String]) {
        self.away_connections.retain(|away_connection| {
            if token_hashes.contains(&away_connection.grant_token_hash) {
                away_connection.engine.close_all();
                false
            } else {
                true
            }
        });
    }

    /// The earliest instant at which an away connection comes due, or `None`
    /// when no connection is away.
    #[must_use]
    pub(crate) fn find_next_away_deadline(&self) -> Option<Instant> {
        self.away_connections
            .iter()
            .map(|away_connection| away_connection.went_away_at + self.away_limit_duration)
            .min()
    }

    /// Every away connection's carry snapshot, in registry order.
    #[must_use]
    pub(crate) fn list_away_connections(&self) -> Vec<AwayForwardConnectionSnapshot> {
        self.away_connections
            .iter()
            .map(|away_connection| AwayForwardConnectionSnapshot {
                grant_token_hash: away_connection.grant_token_hash.clone(),
                current_resume_token_hash: away_connection.current_resume_token_hash.clone(),
                previous_resume_token_hash: away_connection.previous_resume_token_hash.clone(),
                engine: away_connection.engine.clone(),
                went_away_at: away_connection.went_away_at,
            })
            .collect()
    }

    /// Whether an away connection holds `engine`.
    #[must_use]
    pub(crate) fn is_engine_held_by_away_connection(&self, engine: &ForwardStreamEngine) -> bool {
        self.away_connections
            .iter()
            .any(|away_connection| away_connection.engine == *engine)
    }
}

pub(crate) use koshi_ipc::forward_stream::connect_forward_end;

#[cfg(test)]
mod tests;

/// Which records a caller may see and end.
pub(crate) enum ForwardRecordVisibility {
    /// Every record: the local control plane caller.
    All,
    /// One grant's records: a forward connection caller.
    Grant(String),
}

impl ForwardRecordVisibility {
    /// Whether `record` stands in this visibility.
    fn is_record_visible(&self, record: &ForwardRecord) -> bool {
        match self {
            ForwardRecordVisibility::All => true,
            ForwardRecordVisibility::Grant(grant_token_hash) => {
                record.grant_token_hash == *grant_token_hash
            }
        }
    }
}

/// The state an accept thread reads per connection of one router
/// listener. A take-over replaces the engine under this lock and raises
/// the signal's change count; the listener socket and its threads stand.
pub(crate) struct RouterListenerShared {
    /// The record the listener belongs to.
    pub(crate) forward_id: u64,
    /// The engine streams open on.
    pub(crate) engine: ForwardStreamEngine,
    /// Stops the accept threads, and tells them the engine changed.
    pub(crate) signal: ForwardListenerSignal,
    /// The listener sockets the accept threads handed back at a pause,
    /// while the pause stands.
    pub(crate) paused_listener_sources: Vec<AcceptSource>,
    /// The connections the accept threads handed back unopened at a
    /// pause, ready to offer first when accepting resumes or after a
    /// restart carry.
    pub(crate) paused_pending_sockets: Vec<PendingAcceptedSocket>,
}

/// One forward record of the router.
pub(crate) struct ForwardRecord {
    /// The record's id.
    pub(crate) forward_id: u64,
    /// Which machine listens.
    pub(crate) direction: ForwardDirection,
    /// The listen end with its bound port filled in.
    pub(crate) bound_listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    pub(crate) connect_end: ForwardConnectEnd,
    /// The hash of the grant the carrying client was admitted under.
    pub(crate) grant_token_hash: String,
    /// The carrying connection's engine.
    pub(crate) carrier_engine: ForwardStreamEngine,
    /// When the record went away, or `None` while active.
    pub(crate) away_since: Option<Instant>,
    /// The listener state of a `RouterListen` record.
    pub(crate) router_listener: Option<Arc<Mutex<RouterListenerShared>>>,
}

/// One forward record as a restart carry reads it.
pub(crate) struct CarriedForwardRecordSnapshot {
    /// The record's id.
    pub(crate) forward_id: u64,
    /// Which machine listens.
    pub(crate) direction: ForwardDirection,
    /// The listen end with its bound port filled in.
    pub(crate) bound_listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    pub(crate) connect_end: ForwardConnectEnd,
    /// The hash of the grant the carrying client was admitted under.
    pub(crate) grant_token_hash: String,
    /// The carrying connection's engine.
    pub(crate) carrier_engine: ForwardStreamEngine,
    /// How long the record has stood away, milliseconds (0 while active).
    pub(crate) away_elapsed_ms: u64,
}

/// One paused router listener as a restart carry reads it: its bound
/// listener sockets and its pending connections, each already in
/// carried form.
pub(crate) struct CarriedRouterListenerInput {
    /// The record the listener belongs to.
    pub(crate) forward_id: u64,
    /// Its bound listener sockets.
    pub(crate) listener_sockets: Vec<CarriedSocket>,
    /// Its pending connections, offered first by the next image.
    pub(crate) pending_sockets: Vec<CarriedSocket>,
}

/// Every paused router listener a restart carry takes, and the sockets
/// it carried for a listener it then left out.
#[derive(Default)]
pub(crate) struct CarriedRouterListeners {
    /// The listeners the record carries.
    pub(crate) listeners: Vec<CarriedRouterListenerInput>,
    /// Sockets already in carried form, of a listener that could not be
    /// carried whole. The record lists them under no listener, and the
    /// reading process closes them.
    pub(crate) abandoned_sockets: Vec<CarriedSocket>,
}

/// One socket's carried form from `carried_socket_outcome`, with its Unix
/// descriptor's close-on-exec cleared after the form is built. `None` when
/// the form failed or the flag did not clear.
fn carry_socket(
    carried_socket_outcome: std::io::Result<CarriedSocket>,
    unix_descriptor: Option<i32>,
) -> Option<CarriedSocket> {
    let carried_socket = carried_socket_outcome.ok()?;
    #[cfg(unix)]
    if let Some(descriptor) = unix_descriptor {
        koshi_ipc::forward_stream::set_descriptor_close_on_exec(descriptor, false).ok()?;
    }
    #[cfg(not(unix))]
    let _ = unix_descriptor;
    Some(carried_socket)
}

/// The forward records of this router.
pub(crate) struct ForwardRecordRegistry {
    records: Vec<ForwardRecord>,
    next_forward_id: u64,
    away_limit_duration: Duration,
}

impl Default for ForwardRecordRegistry {
    fn default() -> ForwardRecordRegistry {
        ForwardRecordRegistry::new()
    }
}

impl ForwardRecordRegistry {
    /// An empty registry with the production away limit.
    #[must_use]
    pub(crate) fn new() -> ForwardRecordRegistry {
        ForwardRecordRegistry {
            records: Vec::new(),
            next_forward_id: 1,
            away_limit_duration: FORWARD_AWAY_LIMIT_DURATION,
        }
    }

    /// An empty registry with the given away limit. Tests pass a short one.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_with_away_limit_duration(
        away_limit_duration: Duration,
    ) -> ForwardRecordRegistry {
        ForwardRecordRegistry {
            records: Vec::new(),
            next_forward_id: 1,
            away_limit_duration,
        }
    }

    /// Register one forward, or take a standing record over. The
    /// take-over rules are the direction and listen-end match of the
    /// plan: the same engine first, then the newest away record of the
    /// same grant.
    pub(crate) fn register_forward(
        &mut self,
        grant_token_hash: &str,
        carrier_engine: &ForwardStreamEngine,
        has_whole_machine_grant: bool,
        ask: ForwardControlAskRequest,
    ) -> ForwardControlAnswer {
        let ForwardControlAskRequest::Register {
            direction,
            listen_end,
            connect_end,
        } = ask
        else {
            return ForwardControlAnswer::RegisterRefused(ForwardRegisterRefusal::InvalidListenEnd);
        };
        if koshi_ipc::forward_listen::is_explicit_bind(&listen_end) && !has_whole_machine_grant {
            return ForwardControlAnswer::RegisterRefused(
                ForwardRegisterRefusal::BindAddressNotAllowed,
            );
        }
        if let Some(record_index) = self.records.iter().position(|record| {
            record.direction == direction
                && record.carrier_engine == *carrier_engine
                && is_same_listen_end(&record.bound_listen_end, &listen_end)
        }) {
            let record = &mut self.records[record_index];
            record.connect_end = connect_end;
            record.away_since = None;
            let forward_id = record.forward_id;
            let bound_listen_end = record.bound_listen_end.clone();
            carrier_engine.reset_streams_of_forward(forward_id);
            return ForwardControlAnswer::Registered {
                forward_id,
                bound_listen_end,
            };
        }
        let away_record_index = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                record.direction == direction
                    && record.grant_token_hash == grant_token_hash
                    && record.away_since.is_some()
                    && is_same_listen_end(&record.bound_listen_end, &listen_end)
            })
            .max_by_key(|(_, record)| record.away_since)
            .map(|(record_index, _)| record_index);
        if let Some(record_index) = away_record_index {
            let record = &mut self.records[record_index];
            let previous_engine = record.carrier_engine.clone();
            record.carrier_engine = carrier_engine.clone();
            record.connect_end = connect_end;
            record.away_since = None;
            if let Some(shared_listener) = &record.router_listener {
                let signal = {
                    let mut shared = lock_router_listener(shared_listener);
                    shared.engine = carrier_engine.clone();
                    shared.signal.clone()
                };
                signal.notify_change();
            }
            let forward_id = record.forward_id;
            let bound_listen_end = record.bound_listen_end.clone();
            previous_engine.close_all();
            return ForwardControlAnswer::Registered {
                forward_id,
                bound_listen_end,
            };
        }
        let forward_id = self.next_forward_id;
        self.next_forward_id += 1;
        let (bound_listen_end, router_listener) = match direction {
            ForwardDirection::RouterListen => {
                let bound_listener = match bind_forward_listen_end(&listen_end) {
                    Ok(bound_listener) => bound_listener,
                    Err(refusal) => {
                        return ForwardControlAnswer::RegisterRefused(refusal);
                    }
                };
                let filled_listen_end = fill_bound_listen_port(&listen_end, &bound_listener);
                let shared_listener = Arc::new(Mutex::new(RouterListenerShared {
                    forward_id,
                    engine: carrier_engine.clone(),
                    signal: ForwardListenerSignal::new(),
                    paused_listener_sources: Vec::new(),
                    paused_pending_sockets: Vec::new(),
                }));
                spawn_router_accept_threads(&shared_listener, bound_listener);
                (filled_listen_end, Some(shared_listener))
            }
            ForwardDirection::ViewerListen => (listen_end, None),
        };
        self.records.push(ForwardRecord {
            forward_id,
            direction,
            bound_listen_end: bound_listen_end.clone(),
            connect_end,
            grant_token_hash: grant_token_hash.to_string(),
            carrier_engine: carrier_engine.clone(),
            away_since: None,
            router_listener,
        });
        ForwardControlAnswer::Registered {
            forward_id,
            bound_listen_end,
        }
    }

    /// The rows a caller with `visibility` may see. A row's
    /// `is_carried_by_this_connection` is `true` when `asking_engine`,
    /// the engine of the forward connection that asked, carries the
    /// record; `None` for a control plane caller.
    #[must_use]
    pub(crate) fn list_forward_rows(
        &self,
        visibility: &ForwardRecordVisibility,
        asking_engine: Option<&ForwardStreamEngine>,
    ) -> Vec<ForwardRecordRow> {
        self.records
            .iter()
            .filter(|record| visibility.is_record_visible(record))
            .map(|record| ForwardRecordRow {
                forward_id: record.forward_id,
                direction: record.direction,
                bound_listen_end: record.bound_listen_end.clone(),
                connect_end: record.connect_end.clone(),
                state: if record.away_since.is_some() {
                    ForwardRecordState::Away
                } else {
                    ForwardRecordState::Active
                },
                is_open_to_other_machines:
                    koshi_ipc::forward_listen::is_reachable_from_other_machines(
                        &record.bound_listen_end,
                    ),
                is_carried_by_this_connection: asking_engine
                    .is_some_and(|asking_engine| record.carrier_engine == *asking_engine),
            })
            .collect()
    }

    /// End the forwards `visibility` names: one by id, or every visible
    /// forward with `None`. Returns the ids that ended.
    pub(crate) fn close_forwards(
        &mut self,
        visibility: &ForwardRecordVisibility,
        forward_id: Option<u64>,
    ) -> Vec<u64> {
        let record_indices: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                visibility.is_record_visible(record)
                    && forward_id.is_none_or(|forward_id| record.forward_id == forward_id)
            })
            .map(|(record_index, _)| record_index)
            .collect();
        let mut closed_forward_ids = Vec::with_capacity(record_indices.len());
        for record_index in record_indices.into_iter().rev() {
            closed_forward_ids.push(self.end_record_at(record_index, true));
        }
        closed_forward_ids.reverse();
        closed_forward_ids
    }

    /// Mark every record of `engine` away at `at`.
    pub(crate) fn mark_engine_away(&mut self, engine: &ForwardStreamEngine, at: Instant) {
        for record in &mut self.records {
            if record.carrier_engine == *engine {
                record.away_since = Some(at);
            }
        }
    }

    /// Mark every record of `engine` active.
    pub(crate) fn mark_engine_active(&mut self, engine: &ForwardStreamEngine) {
        for record in &mut self.records {
            if record.carrier_engine == *engine {
                record.away_since = None;
            }
        }
    }

    /// End every record away at or past the away limit at `now`.
    /// Returns the ids that ended.
    pub(crate) fn expire_away_records(&mut self, now: Instant) -> Vec<u64> {
        let away_limit_duration = self.away_limit_duration;
        let record_indices: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                record.away_since.is_some_and(|away_since| {
                    now.saturating_duration_since(away_since) >= away_limit_duration
                })
            })
            .map(|(record_index, _)| record_index)
            .collect();
        let mut ended_forward_ids = Vec::with_capacity(record_indices.len());
        for record_index in record_indices.into_iter().rev() {
            ended_forward_ids.push(self.end_record_at(record_index, true));
        }
        ended_forward_ids.reverse();
        ended_forward_ids
    }

    /// End every record `engine` carries, without a notice to its
    /// carrier: the connection is ending.
    pub(crate) fn end_records_of_engine(&mut self, engine: &ForwardStreamEngine) {
        let record_indices: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| record.carrier_engine == *engine)
            .map(|(record_index, _)| record_index)
            .collect();
        for record_index in record_indices.into_iter().rev() {
            self.end_record_at(record_index, false);
        }
    }

    /// End every record of the grants whose token hashes are in
    /// `grant_token_hashes`, without a notice to their carriers.
    pub(crate) fn end_records_of_grants(&mut self, grant_token_hashes: &[String]) {
        let record_indices: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| grant_token_hashes.contains(&record.grant_token_hash))
            .map(|(record_index, _)| record_index)
            .collect();
        for record_index in record_indices.into_iter().rev() {
            self.end_record_at(record_index, false);
        }
    }

    /// The earliest instant at which an away record comes due.
    #[must_use]
    pub(crate) fn next_record_deadline(&self) -> Option<Instant> {
        self.records
            .iter()
            .filter_map(|record| record.away_since)
            .map(|away_since| away_since + self.away_limit_duration)
            .min()
    }

    /// Every record's carry snapshot at `now`: its fields, its carrier,
    /// and how long it has stood away in milliseconds (0 while active).
    #[must_use]
    pub(crate) fn list_records_for_carrying(
        &self,
        now: Instant,
    ) -> Vec<CarriedForwardRecordSnapshot> {
        self.records
            .iter()
            .map(|record| CarriedForwardRecordSnapshot {
                forward_id: record.forward_id,
                direction: record.direction,
                bound_listen_end: record.bound_listen_end.clone(),
                connect_end: record.connect_end.clone(),
                grant_token_hash: record.grant_token_hash.clone(),
                carrier_engine: record.carrier_engine.clone(),
                away_elapsed_ms: record
                    .away_since
                    .map(|away_since| now.saturating_duration_since(away_since).as_millis() as u64)
                    .unwrap_or(0),
            })
            .collect()
    }

    /// Pause every router listener's accept threads: each thread leaves
    /// with its listener source and any connection it holds unopened.
    pub(crate) fn pause_all_router_accepting(&self) {
        for record in &self.records {
            if let Some(shared_listener) = &record.router_listener {
                let signal = lock_router_listener(shared_listener).signal.clone();
                signal.request_pause();
            }
        }
    }

    /// Block until every paused router listener's accept threads left.
    pub(crate) fn wait_until_router_accepting_paused(&self) {
        for record in &self.records {
            if let Some(shared_listener) = &record.router_listener {
                let signal = lock_router_listener(shared_listener).signal.clone();
                signal.wait_until_accept_threads_left();
            }
        }
    }

    /// Resume every paused router listener: clear its pause and spawn
    /// accept threads from the sources and pending connections it handed
    /// back, offering each pending connection first.
    pub(crate) fn resume_all_router_accepting(&self) {
        for record in &self.records {
            if let Some(shared_listener) = &record.router_listener {
                let (paused_sources, paused_pending_sockets) = {
                    let mut shared = lock_router_listener(shared_listener);
                    (
                        std::mem::take(&mut shared.paused_listener_sources),
                        std::mem::take(&mut shared.paused_pending_sockets),
                    )
                };
                if paused_sources.is_empty() {
                    continue;
                }
                let signal = lock_router_listener(shared_listener).signal.clone();
                signal.resume_accepting();
                spawn_router_accept_threads_from_sources(
                    shared_listener,
                    paused_sources,
                    paused_pending_sockets,
                );
            }
        }
    }

    /// The carried sockets of the paused router listener of every record
    /// whose id `kept_record_ids` holds: its listener sockets and its
    /// pending connections. Each socket's carried form is built first; on
    /// Unix its close-on-exec then clears. A socket whose carried form
    /// cannot be built, or whose flag does not clear, leaves its listener
    /// out whole, and every socket of that listener carried before it
    /// joins `abandoned_sockets`: the record lists those for the reading
    /// process to close. The listeners of every other record keep
    /// close-on-exec.
    #[must_use]
    pub(crate) fn list_carried_router_listeners(
        &self,
        target_process_id: u32,
        kept_record_ids: &std::collections::HashSet<u64>,
    ) -> CarriedRouterListeners {
        let mut carried_router_listeners = CarriedRouterListeners::default();
        for record in &self.records {
            if !kept_record_ids.contains(&record.forward_id) {
                continue;
            }
            let Some(shared_listener) = &record.router_listener else {
                continue;
            };
            let shared = lock_router_listener(shared_listener);
            let mut listener_sockets: Vec<CarriedSocket> = Vec::new();
            let mut pending_sockets: Vec<CarriedSocket> = Vec::new();
            let mut has_carry_failed = false;
            for source in &shared.paused_listener_sources {
                #[cfg(unix)]
                let unix_descriptor = source.get_unix_descriptor();
                #[cfg(not(unix))]
                let unix_descriptor: Option<i32> = None;
                match carry_socket(
                    source.get_carried_socket(target_process_id),
                    unix_descriptor,
                ) {
                    Some(carried_socket) => listener_sockets.push(carried_socket),
                    None => {
                        has_carry_failed = true;
                        break;
                    }
                }
            }
            if !has_carry_failed {
                for pending_socket in &shared.paused_pending_sockets {
                    #[cfg(unix)]
                    let unix_descriptor = pending_socket.get_unix_descriptor();
                    #[cfg(not(unix))]
                    let unix_descriptor: Option<i32> = None;
                    match carry_socket(
                        pending_socket.get_carried_socket(target_process_id),
                        unix_descriptor,
                    ) {
                        Some(carried_socket) => pending_sockets.push(carried_socket),
                        None => {
                            has_carry_failed = true;
                            break;
                        }
                    }
                }
            }
            if has_carry_failed {
                tracing::warn!(
                    "a router listener socket of forward {} could not be carried; \
                     the listener and its record are left out",
                    record.forward_id
                );
                carried_router_listeners
                    .abandoned_sockets
                    .extend(listener_sockets);
                carried_router_listeners
                    .abandoned_sockets
                    .extend(pending_sockets);
                continue;
            }
            if !listener_sockets.is_empty() {
                carried_router_listeners
                    .listeners
                    .push(CarriedRouterListenerInput {
                        forward_id: record.forward_id,
                        listener_sockets,
                        pending_sockets,
                    });
            }
        }
        carried_router_listeners
    }

    /// Hold one carried record, as a restart import rebuilds it.
    pub(crate) fn insert_carried_record(&mut self, record: ForwardRecord) {
        self.records.push(record);
    }

    /// The id the next registered forward takes.
    #[must_use]
    pub(crate) fn get_next_forward_id(&self) -> u64 {
        self.next_forward_id
    }

    /// Raise the next forward id to `next_forward_id` when it stands
    /// higher, as a restart import restores it. Ids are never reused.
    pub(crate) fn set_next_forward_id(&mut self, next_forward_id: u64) {
        if next_forward_id > self.next_forward_id {
            self.next_forward_id = next_forward_id;
        }
    }

    /// End the record at `record_index` and return its id. With
    /// `should_notify_carrier` the carrier engine gets the record-ended frame.
    fn end_record_at(&mut self, record_index: usize, should_notify_carrier: bool) -> u64 {
        let record = self.records.remove(record_index);
        if let Some(shared_listener) = &record.router_listener {
            let signal = lock_router_listener(shared_listener).signal.clone();
            signal.request_stop();
        }
        record.carrier_engine.end_held_forward(record.forward_id);
        if should_notify_carrier {
            record
                .carrier_engine
                .enqueue_control_frame(ForwardControlFrame::ForwardRecordEnded {
                    forward_id: record.forward_id,
                });
        }
        record.forward_id
    }
}

/// Lock one router listener state, recovering a poisoned lock.
fn lock_router_listener(
    shared_listener: &Arc<Mutex<RouterListenerShared>>,
) -> std::sync::MutexGuard<'_, RouterListenerShared> {
    shared_listener
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// Whether two listen ends name the same place. A port-0 end names no
/// place yet and matches nothing.
fn is_same_listen_end(
    first_listen_end: &ForwardListenEnd,
    second_listen_end: &ForwardListenEnd,
) -> bool {
    match (first_listen_end, second_listen_end) {
        (
            ForwardListenEnd::Tcp {
                bind_address: first_bind_address,
                port: first_port,
            },
            ForwardListenEnd::Tcp {
                bind_address: second_bind_address,
                port: second_port,
            },
        ) => {
            first_port == second_port
                && *first_port != 0
                && first_bind_address == second_bind_address
        }
        (
            ForwardListenEnd::UnixSocket {
                socket_path_names: first_names,
            },
            ForwardListenEnd::UnixSocket {
                socket_path_names: second_names,
            },
        ) => first_names == second_names,
        (
            ForwardListenEnd::NamedPipe {
                pipe_name: first_name,
            },
            ForwardListenEnd::NamedPipe {
                pipe_name: second_name,
            },
        ) => first_name == second_name,
        _ => false,
    }
}

/// Spawn one accept thread per bound socket of a router listener. The
/// threads are detached: a stop reaches them through the shared signal,
/// and joining could wait on a connection in progress.
pub(crate) fn spawn_router_accept_threads(
    shared_listener: &Arc<Mutex<RouterListenerShared>>,
    bound_listener: BoundForwardListener,
) {
    spawn_router_accept_threads_from_sources(
        shared_listener,
        bound_listener.into_accept_sources(),
        Vec::new(),
    );
}

/// Spawn one accept thread per listener source, giving every pending
/// socket to the first source's thread to offer first. A thread that
/// leaves on a pause hands its source and its still-pending sockets back
/// into the shared listener state; a thread that leaves on a stop drops
/// both. Each thread is noted live on the listener signal before it
/// starts, and gone after its hand-back. A thread that does not start is
/// noted gone at once and logged; its source and pending sockets close.
pub(crate) fn spawn_router_accept_threads_from_sources(
    shared_listener: &Arc<Mutex<RouterListenerShared>>,
    accept_sources: Vec<AcceptSource>,
    pending_sockets: Vec<PendingAcceptedSocket>,
) {
    let mut pending_sockets = pending_sockets;
    for accept_source in accept_sources {
        let shared_listener_for_snapshot = Arc::clone(shared_listener);
        let snapshot = move || {
            let shared = lock_router_listener(&shared_listener_for_snapshot);
            if shared.signal.is_stopped() {
                koshi_ipc::forward_listen::ForwardAcceptSnapshotOutcome::Ended
            } else {
                koshi_ipc::forward_listen::ForwardAcceptSnapshotOutcome::Open(
                    koshi_ipc::forward_listen::ForwardAcceptSnapshot {
                        engine: shared.engine.clone(),
                        forward_id: Some(shared.forward_id),
                    },
                )
            }
        };
        let signal = lock_router_listener(shared_listener).signal.clone();
        let shared_listener_for_return = Arc::clone(shared_listener);
        let first_pending_sockets: Vec<PendingAcceptedSocket> =
            std::mem::take(&mut pending_sockets);
        signal.note_accept_thread_started();
        let signal_for_spawn_failure = signal.clone();
        let thread_builder_result = std::thread::Builder::new()
            .name("koshi-forward-accept".to_string())
            .spawn(move || {
                let (returned_source, returned_pending_sockets) =
                    koshi_ipc::forward_listen::run_forward_accept_loop_with_pending(
                        snapshot,
                        accept_source,
                        signal.clone(),
                        first_pending_sockets,
                    );
                if signal.is_paused() {
                    let mut shared = lock_router_listener(&shared_listener_for_return);
                    shared.paused_listener_sources.push(returned_source);
                    shared
                        .paused_pending_sockets
                        .extend(returned_pending_sockets);
                }
                signal.note_accept_thread_left();
            });
        if let Err(spawn_error) = thread_builder_result {
            tracing::warn!(
                "an accept thread of forward {} could not start ({spawn_error}); \
                 that listen socket closes",
                lock_router_listener(shared_listener).forward_id
            );
            signal_for_spawn_failure.note_accept_thread_left();
        }
    }
}
