//! In-memory fake PTY (pseudo-terminal) backend.
//!
//! [`fake_pty::FakePtyBackend`] implements
//! [`koshi_pty::backend::state::PtyBackend`] in memory without starting a shell.
//! It records every pane spawn, input write, resize, kill, and output grant.
//!
//! Tests read records with `list_spawned_pane_ids`, `get_spawn_spec`, `list_pane_write_bytes`,
//! `list_pane_sizes`, `list_pane_kill_policies`, and `list_pane_output_grant_byte_counts`. They
//! drive child output with `push_output` and child exit with `trigger_child_exit`, which deliver
//! to the
//! [`PtySink`](koshi_pty::backend::state::PtySink) the backend was built with.
//! `hold_kills_at` makes every subsequent kill wait at a barrier first.
//! [`fake_pty::PaneDeliveryRecorder`] is a sink that keeps those deliveries for
//! a test to take.
//!
//! A pane is live from `spawn_pane` until its first `kill_pane`. `kill_pane` returns
//! [`koshi_pty::error::PtyError::UnknownPane`] after that. `resize_pane` and
//! `write_pane_input`
//! return their configured failure when one names the pane, otherwise they
//! return [`koshi_pty::error::PtyError::UnknownPane`]. `spawn_pane` returns
//! [`koshi_pty::error::PtyError::Spawn`] for a live id and accepts an id that is
//! not live. Killed records remain readable.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

use koshi_core::ids::PaneId;
use koshi_core::process::{KillPolicy, PtySize, SpawnSpec};
use koshi_pty::backend::state::PtySink;
use koshi_pty::error::PtyError;

pub use koshi_core::process::ExitStatus;
pub use koshi_pty::backend::state::PtyBackend;

/// Recorded calls for one spawned pane.
struct PaneRecord {
    spawn_spec: SpawnSpec,
    resize_history: Vec<PtySize>,
    write_history: Vec<Vec<u8>>,
    /// When each entry of `write_history` arrived.
    write_instants: Vec<Instant>,
    kill_policies: Vec<KillPolicy>,
    /// Every byte count [`grant_pane_output`](FakePtyBackend::grant_pane_output)
    /// reported for this pane, oldest first.
    output_grant_byte_counts: Vec<usize>,
    /// `true` between [`spawn_pane`](FakePtyBackend::spawn_pane) and the pane's first
    /// [`kill_pane`](FakePtyBackend::kill_pane). A `false` record remains available to
    /// [`get_spawn_spec`](FakePtyBackend::get_spawn_spec),
    /// [`list_pane_write_bytes`](FakePtyBackend::list_pane_write_bytes),
    /// [`list_pane_sizes`](FakePtyBackend::list_pane_sizes),
    /// [`list_pane_kill_policies`](FakePtyBackend::list_pane_kill_policies), and
    /// [`list_pane_output_grant_byte_counts`](FakePtyBackend::list_pane_output_grant_byte_counts).
    /// It also accepts [`push_output`](FakePtyBackend::push_output) and
    /// [`trigger_child_exit`](FakePtyBackend::trigger_child_exit). `kill_pane` returns
    /// [`PtyError::UnknownPane`], while `resize_pane` and `write_pane_input` return a configured
    /// failure first and otherwise return [`PtyError::UnknownPane`].
    is_live: bool,
}

/// Recorded backend calls protected by [`Mutex`]. Each backend method holds the
/// lock for the call.
#[derive(Default)]
struct FakePtyBackendState {
    pane_record_by_id: HashMap<PaneId, PaneRecord>,
    spawned_pane_ids: Vec<PaneId>,
    /// When set, every [`spawn_pane`](FakePtyBackend::spawn_pane) returns this error
    /// without registering a pane.
    spawn_error: Option<PtyError>,
    /// When set, [`resize_pane`](FakePtyBackend::resize_pane) returns this error for the
    /// named pane instead of recording.
    resize_error: Option<(PaneId, PtyError)>,
    /// When set, [`write_pane_input`](FakePtyBackend::write_pane_input) returns this error for the
    /// named pane instead of recording.
    write_error: Option<(PaneId, PtyError)>,
    /// Per-pane answers for
    /// [`find_live_working_directory`](FakePtyBackend::find_live_working_directory). An
    /// absent entry returns `None`.
    live_working_directories: HashMap<PaneId, PathBuf>,
    /// When set, every [`kill_pane`](FakePtyBackend::kill_pane) waits at this
    /// barrier, outside the lock, before it records the kill.
    kill_barrier: Option<Arc<Barrier>>,
}

/// An in-memory [`PtyBackend`] that records calls and lets tests drive output
/// and child exit.
pub struct FakePtyBackend {
    backend_state: Mutex<FakePtyBackendState>,
    /// Where [`push_output`](Self::push_output) and
    /// [`trigger_child_exit`](Self::trigger_child_exit) deliver.
    pty_sink: Arc<dyn PtySink>,
}

impl FakePtyBackend {
    /// Create a backend with no spawned panes that delivers every pane's
    /// output and exit to `pty_sink`.
    #[must_use]
    pub fn with_pty_sink(pty_sink: Arc<dyn PtySink>) -> Self {
        FakePtyBackend {
            backend_state: Mutex::default(),
            pty_sink,
        }
    }

    /// Make every subsequent [`kill_pane`](Self::kill_pane) wait at `kill_barrier`
    /// before it records the kill. A second call replaces the stored barrier.
    pub fn hold_kills_at(&self, kill_barrier: Arc<Barrier>) {
        self.backend_state.lock().unwrap().kill_barrier = Some(kill_barrier);
    }

    /// Set `spawn_error` as the result of every subsequent [`spawn_pane`](Self::spawn_pane).
    /// No pane is registered. Existing panes keep working, and a second call
    /// replaces the stored error.
    pub fn fail_spawns_with(&self, spawn_error: PtyError) {
        self.backend_state.lock().unwrap().spawn_error = Some(spawn_error);
    }

    /// Set [`resize_pane`](Self::resize_pane) to return `resize_error` for `pane_id` instead of
    /// recording. Other panes still record resizes. A second call replaces the
    /// stored pane and error.
    pub fn fail_resizes_on(&self, pane_id: PaneId, resize_error: PtyError) {
        self.backend_state.lock().unwrap().resize_error = Some((pane_id, resize_error));
    }

    /// Set [`write_pane_input`](Self::write_pane_input) to return `write_error` for `pane_id`
    /// instead of recording. Other panes still record writes. A second call replaces the stored
    /// pane and error.
    pub fn fail_writes_on(&self, pane_id: PaneId, write_error: PtyError) {
        self.backend_state.lock().unwrap().write_error = Some((pane_id, write_error));
    }

    /// Set [`find_live_working_directory`](Self::find_live_working_directory) to return
    /// `working_directory` for `pane_id`. The pane need not be spawned. A
    /// second call for the same pane replaces the directory.
    pub fn set_live_working_directory(
        &self,
        pane_id: PaneId,
        working_directory: impl Into<PathBuf>,
    ) {
        self.backend_state
            .lock()
            .unwrap()
            .live_working_directories
            .insert(pane_id, working_directory.into());
    }

    /// Deliver `output_bytes` to the sink as one child-output chunk of
    /// `pane_id`, a killed pane included.
    ///
    /// Returns [`PtyError::UnknownPane`] if the pane was never spawned; the
    /// sink is not called then.
    pub fn push_output(
        &self,
        pane_id: PaneId,
        output_bytes: impl Into<Vec<u8>>,
    ) -> Result<(), PtyError> {
        self.with_pane_record(pane_id, |_pane_record| ())?;
        let _ = self
            .pty_sink
            .accept_output_bytes(pane_id, output_bytes.into());
        Ok(())
    }

    /// Deliver `exit_status` to the sink as `pane_id`'s child exit, a killed
    /// pane included. Each call delivers one status.
    ///
    /// Returns [`PtyError::UnknownPane`] if the pane was never spawned; the
    /// sink is not called then.
    pub fn trigger_child_exit(
        &self,
        pane_id: PaneId,
        exit_status: ExitStatus,
    ) -> Result<(), PtyError> {
        self.with_pane_record(pane_id, |_pane_record| ())?;
        self.pty_sink.accept_exit_status(pane_id, exit_status);
        Ok(())
    }

    /// Return pane IDs in spawn order, including killed panes. An ID reused
    /// after a kill appears once for each spawn.
    #[must_use]
    pub fn list_spawned_pane_ids(&self) -> Vec<PaneId> {
        self.backend_state.lock().unwrap().spawned_pane_ids.clone()
    }

    /// Run `record_reader` on a pane record while holding the backend-state lock.
    ///
    /// Returns [`PtyError::UnknownPane`] if the pane was never spawned;
    /// `record_reader` does not run in that case.
    fn with_pane_record<RecordValue>(
        &self,
        pane_id: PaneId,
        record_reader: impl FnOnce(&PaneRecord) -> RecordValue,
    ) -> Result<RecordValue, PtyError> {
        let backend_state = self.backend_state.lock().unwrap();
        backend_state
            .pane_record_by_id
            .get(&pane_id)
            .map(record_reader)
            .ok_or(PtyError::UnknownPane { pane_id })
    }

    /// Return the [`SpawnSpec`] used for a pane ID, or
    /// [`PtyError::UnknownPane`] if the pane was never spawned.
    pub fn get_spawn_spec(&self, pane_id: PaneId) -> Result<SpawnSpec, PtyError> {
        self.with_pane_record(pane_id, |pane_record| pane_record.spawn_spec.clone())
    }

    /// Return every byte write made to a pane in order, or
    /// [`PtyError::UnknownPane`] if the pane was never spawned.
    pub fn list_pane_write_bytes(&self, pane_id: PaneId) -> Result<Vec<Vec<u8>>, PtyError> {
        self.with_pane_record(pane_id, |pane_record| pane_record.write_history.clone())
    }

    /// Return the instant of every byte write made to a pane in order, or
    /// [`PtyError::UnknownPane`] if the pane was never spawned.
    pub fn list_pane_write_instants(&self, pane_id: PaneId) -> Result<Vec<Instant>, PtyError> {
        self.with_pane_record(pane_id, |pane_record| pane_record.write_instants.clone())
    }

    /// Return every PTY size applied to a pane in order, with the spawn size
    /// first, or [`PtyError::UnknownPane`] if the pane was never spawned.
    pub fn list_pane_sizes(&self, pane_id: PaneId) -> Result<Vec<PtySize>, PtyError> {
        self.with_pane_record(pane_id, |pane_record| pane_record.resize_history.clone())
    }

    /// Return every kill policy requested for a pane in order, or
    /// [`PtyError::UnknownPane`] if the pane was never spawned.
    pub fn list_pane_kill_policies(&self, pane_id: PaneId) -> Result<Vec<KillPolicy>, PtyError> {
        self.with_pane_record(pane_id, |pane_record| pane_record.kill_policies.clone())
    }

    /// Return every parsed byte count reported for a pane in order, or
    /// [`PtyError::UnknownPane`] if the pane was never spawned.
    pub fn list_pane_output_grant_byte_counts(
        &self,
        pane_id: PaneId,
    ) -> Result<Vec<usize>, PtyError> {
        self.with_pane_record(pane_id, |pane_record| {
            pane_record.output_grant_byte_counts.clone()
        })
    }
}

impl PtyBackend for FakePtyBackend {
    /// Record a spawn under `pane_id` and return a handle.
    ///
    /// Stores `spawn_spec` and the initial `pty_size`, then appends `pane_id` to the spawn
    /// order. The handle carries the same `pane_id`.
    ///
    /// A killed `pane_id` can be spawned again. The new spawn replaces the old record, replaces its
    /// spawn specification, clears its writes, resizes, kills, and output grants, and adds the
    /// pane ID to the spawn order again.
    ///
    /// # Errors
    ///
    /// Returns the error set by [`fail_spawns_with`](Self::fail_spawns_with)
    /// when one is set. Otherwise returns [`PtyError::Spawn`] with
    /// `pane <id> is already open` when `pane_id` is live. A refused spawn does
    /// not change the live record.
    fn spawn_pane(
        &self,
        pane_id: PaneId,
        spawn_spec: SpawnSpec,
        pty_size: PtySize,
    ) -> Result<(), PtyError> {
        let mut backend_state = self.backend_state.lock().unwrap();
        if let Some(spawn_error) = &backend_state.spawn_error {
            return Err(spawn_error.clone());
        }

        if backend_state
            .pane_record_by_id
            .get(&pane_id)
            .is_some_and(|pane_record| pane_record.is_live)
        {
            return Err(PtyError::Spawn {
                detail: format!("pane {pane_id} is already open"),
            });
        }

        backend_state.pane_record_by_id.insert(
            pane_id,
            PaneRecord {
                spawn_spec,
                resize_history: vec![pty_size],
                write_history: Vec::new(),
                write_instants: Vec::new(),
                kill_policies: Vec::new(),
                output_grant_byte_counts: Vec::new(),
                is_live: true,
            },
        );
        backend_state.spawned_pane_ids.push(pane_id);

        Ok(())
    }

    /// Record a resize operation on a pane.
    ///
    /// Appends `pty_size` to the pane's resize history. The spawn size is already
    /// the first entry.
    ///
    /// Returns the error set by [`fail_resizes_on`](Self::fail_resizes_on) when
    /// it names `pane_id`, even if the pane was not spawned. Otherwise returns
    /// [`PtyError::UnknownPane`] when the pane was never spawned or was killed.
    fn resize_pane(&self, pane_id: PaneId, pty_size: PtySize) -> Result<(), PtyError> {
        let mut backend_state = self.backend_state.lock().unwrap();
        if let Some((failing_pane_id, resize_error)) = &backend_state.resize_error {
            if *failing_pane_id == pane_id {
                return Err(resize_error.clone());
            }
        }
        let pane_record = backend_state
            .pane_record_by_id
            .get_mut(&pane_id)
            .filter(|pane_record| pane_record.is_live)
            .ok_or(PtyError::UnknownPane { pane_id })?;
        pane_record.resize_history.push(pty_size);
        Ok(())
    }

    /// Record bytes written to a pane.
    ///
    /// Appends `write_bytes` to the pane's write history in call order; tests
    /// read it with [`list_pane_write_bytes`](Self::list_pane_write_bytes).
    ///
    /// Returns the error set by [`fail_writes_on`](Self::fail_writes_on) when it
    /// names `pane_id`, even if the pane was not spawned. Otherwise returns
    /// [`PtyError::UnknownPane`] when the pane was never spawned or was killed.
    fn write_pane_input(&self, pane_id: PaneId, write_bytes: &[u8]) -> Result<(), PtyError> {
        let mut backend_state = self.backend_state.lock().unwrap();
        if let Some((failing_pane_id, write_error)) = &backend_state.write_error {
            if *failing_pane_id == pane_id {
                return Err(write_error.clone());
            }
        }
        let pane_record = backend_state
            .pane_record_by_id
            .get_mut(&pane_id)
            .filter(|pane_record| pane_record.is_live)
            .ok_or(PtyError::UnknownPane { pane_id })?;
        pane_record.write_history.push(write_bytes.to_vec());
        pane_record.write_instants.push(Instant::now());
        Ok(())
    }

    /// Record a kill request and mark the pane as not live.
    ///
    /// Waits first at the barrier that [`hold_kills_at`](Self::hold_kills_at)
    /// set, when one is set.
    ///
    /// Appends `kill_policy` to the kill history. Subsequent `kill_pane` calls return
    /// [`PtyError::UnknownPane`]. `resize_pane` and `write_pane_input` return a configured failure
    /// first and otherwise return [`PtyError::UnknownPane`]. [`spawn_pane`](Self::spawn_pane) can
    /// reuse the id. The record remains available through [`get_spawn_spec`](Self::get_spawn_spec),
    /// [`list_pane_write_bytes`](Self::list_pane_write_bytes),
    /// [`list_pane_sizes`](Self::list_pane_sizes),
    /// [`list_pane_kill_policies`](Self::list_pane_kill_policies), and
    /// [`list_pane_output_grant_byte_counts`](Self::list_pane_output_grant_byte_counts).
    /// [`push_output`](Self::push_output) and [`trigger_child_exit`](Self::trigger_child_exit)
    /// still deliver for the pane.
    ///
    /// Returns [`PtyError::UnknownPane`] if the pane was never spawned or was
    /// already killed.
    fn kill_pane(&self, pane_id: PaneId, kill_policy: KillPolicy) -> Result<(), PtyError> {
        let kill_barrier = self.backend_state.lock().unwrap().kill_barrier.clone();
        if let Some(kill_barrier) = kill_barrier {
            kill_barrier.wait();
        }
        let mut backend_state = self.backend_state.lock().unwrap();
        let pane_record = backend_state
            .pane_record_by_id
            .get_mut(&pane_id)
            .filter(|pane_record| pane_record.is_live)
            .ok_or(PtyError::UnknownPane { pane_id })?;
        pane_record.kill_policies.push(kill_policy);
        pane_record.is_live = false;
        Ok(())
    }

    /// Return the directory set by
    /// [`set_live_working_directory`](Self::set_live_working_directory), or
    /// `None` when no directory was set for the pane.
    fn find_live_working_directory(&self, pane_id: PaneId) -> Option<PathBuf> {
        self.backend_state
            .lock()
            .unwrap()
            .live_working_directories
            .get(&pane_id)
            .cloned()
    }

    /// Record `parsed_byte_count` in the pane's grant history. A pane that was
    /// never spawned records nothing.
    fn grant_pane_output(&self, pane_id: PaneId, parsed_byte_count: usize) {
        if let Some(pane_record) = self
            .backend_state
            .lock()
            .unwrap()
            .pane_record_by_id
            .get_mut(&pane_id)
        {
            pane_record.output_grant_byte_counts.push(parsed_byte_count);
        }
    }
}

/// The output chunks and the exit statuses one pane has delivered and no call
/// has taken yet, each oldest first.
#[derive(Default)]
struct PaneDeliveries {
    output_chunks: VecDeque<Vec<u8>>,
    exit_statuses: VecDeque<ExitStatus>,
}

/// A [`PtySink`] that keeps what each pane delivered, in arrival order, for a
/// test to take.
#[derive(Default)]
pub struct PaneDeliveryRecorder {
    deliveries_by_pane_id: Mutex<HashMap<PaneId, PaneDeliveries>>,
}

impl PaneDeliveryRecorder {
    /// The oldest output chunk `pane_id` delivered that no call took yet, or
    /// `None` when there is none.
    pub fn take_output_chunk(&self, pane_id: PaneId) -> Option<Vec<u8>> {
        self.deliveries_by_pane_id
            .lock()
            .unwrap()
            .get_mut(&pane_id)?
            .output_chunks
            .pop_front()
    }

    /// The oldest exit status `pane_id` delivered that no call took yet, or
    /// `None` when there is none.
    pub fn take_exit_status(&self, pane_id: PaneId) -> Option<ExitStatus> {
        self.deliveries_by_pane_id
            .lock()
            .unwrap()
            .get_mut(&pane_id)?
            .exit_statuses
            .pop_front()
    }
}

impl PtySink for PaneDeliveryRecorder {
    /// Keep `output_bytes` as `pane_id`'s newest output chunk. Returns `true`.
    fn accept_output_bytes(&self, pane_id: PaneId, output_bytes: Vec<u8>) -> bool {
        self.deliveries_by_pane_id
            .lock()
            .unwrap()
            .entry(pane_id)
            .or_default()
            .output_chunks
            .push_back(output_bytes);
        true
    }

    /// Keep `exit_status` as `pane_id`'s newest exit status.
    fn accept_exit_status(&self, pane_id: PaneId, exit_status: ExitStatus) {
        self.deliveries_by_pane_id
            .lock()
            .unwrap()
            .entry(pane_id)
            .or_default()
            .exit_statuses
            .push_back(exit_status);
    }
}

#[cfg(test)]
mod tests;
