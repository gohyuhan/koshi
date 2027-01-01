//! The reads of the machines of the list, on their own threads.
//!
//! One scheduling thread lives as long as the [`SessionListReads`]. It runs at
//! most [`MAX_CONCURRENT_READ_COUNT`] reads at a time, each on its own thread,
//! and reports `no answer` for a read that runs past
//! [`READ_TIME_LIMIT_DURATION`]. Dropping the [`SessionListReads`] stops every
//! read: the connection to a saved server is shut down, and its thread ends.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::transfer::TransferStop;
use koshi_link::discovery;
use koshi_link::error::CliError;
use koshi_link::ipc_client;
use koshi_link::remote_client;

use super::{ListedSession, MachineReadState, MachineUpdate};

#[cfg(test)]
mod tests;

/// The most machines read at the same time. With 20 saved servers, this machine
/// and 15 servers are read first, and each further server starts as a read
/// ends.
pub const MAX_CONCURRENT_READ_COUNT: usize = 16;

/// How long one read has before its row says `no answer`.
pub const READ_TIME_LIMIT_DURATION: Duration = remote_client::DIAL_TIMEOUT_DURATION;

/// What the row of a machine that gave no answer in time says.
const NO_ANSWER_ROW_TEXT: &str = "no answer";

/// The read of one machine. It is given the machine's index, the stop that ends
/// it, and a report for sessions that answer before the read ends.
type ReadMachine =
    dyn Fn(usize, &TransferStop, &(dyn Fn(ListedSession) + Sync)) -> MachineUpdate + Send + Sync;

/// What the scheduling thread is told.
enum ReadEvent {
    /// Read these machines.
    Read(Vec<usize>),
    /// A session of a machine answered.
    Answered(usize, ListedSession),
    /// The read of a machine ended.
    Ended(usize, MachineUpdate),
    /// Stop every read and end.
    Close,
}

/// The reads of one open list.
pub struct SessionListReads {
    event_sender: mpsc::Sender<ReadEvent>,
}

impl SessionListReads {
    /// Start the scheduling thread, which reads nothing until
    /// [`read_machines`](Self::read_machines). It gives `report` each update of
    /// a machine. A read whose thread does not start fails its machine.
    ///
    /// Index `0` reads this machine: the sessions `runtime_directory` holds and
    /// the ones `shared_sessions_base_directory` advertises. Index `n` reads
    /// `saved_servers[n - 1]`.
    /// # Errors
    /// When the scheduling thread does not start.
    pub fn start(
        runtime_directory: PathBuf,
        shared_sessions_base_directory: Option<PathBuf>,
        saved_servers: Vec<SavedServer>,
        report: impl Fn(usize, MachineUpdate) + Send + 'static,
    ) -> io::Result<Self> {
        let read_machine =
            move |machine_index: usize,
                  transfer_stop: &TransferStop,
                  report_session: &(dyn Fn(ListedSession) + Sync)| {
                let Some(server_index) = machine_index.checked_sub(1) else {
                    return read_this_machine(
                        &runtime_directory,
                        shared_sessions_base_directory.as_deref(),
                        report_session,
                    );
                };
                match saved_servers.get(server_index) {
                    Some(saved_server) => read_saved_server(saved_server, transfer_stop),
                    None => MachineUpdate::failed("not saved"),
                }
            };
        Self::start_with_read(
            read_machine,
            READ_TIME_LIMIT_DURATION,
            thread::Builder::new,
            report,
        )
    }

    fn start_with_read(
        read_machine: impl Fn(usize, &TransferStop, &(dyn Fn(ListedSession) + Sync)) -> MachineUpdate
            + Send
            + Sync
            + 'static,
        time_limit: Duration,
        build_read_thread: fn() -> thread::Builder,
        report: impl Fn(usize, MachineUpdate) + Send + 'static,
    ) -> io::Result<Self> {
        let (event_sender, event_receiver) = mpsc::channel();
        let read_sender = event_sender.clone();
        let read_machine: Arc<ReadMachine> = Arc::new(read_machine);
        thread::Builder::new()
            .name("koshi-session-list".to_string())
            .spawn(move || {
                schedule_reads(
                    &event_receiver,
                    &read_sender,
                    &read_machine,
                    time_limit,
                    build_read_thread,
                    &report,
                );
            })?;
        Ok(SessionListReads { event_sender })
    }

    /// Read the machines `machine_indexes` names. Each one reports
    /// [`MachineReadState::Reading`] as it is queued. A machine that waits or
    /// is being read gets no second read.
    pub fn read_machines(&self, machine_indexes: Vec<usize>) {
        // The scheduling thread ends only at the drop of `self`.
        let _ = self.event_sender.send(ReadEvent::Read(machine_indexes));
    }
}

impl Drop for SessionListReads {
    fn drop(&mut self) {
        let _ = self.event_sender.send(ReadEvent::Close);
    }
}

/// A read that has its thread.
struct RunningRead {
    transfer_stop: Arc<TransferStop>,
    /// When the row says `no answer`, or `None` once it said so.
    answer_deadline: Option<Instant>,
}

/// Start the waiting reads, pass their answers to `report` and end the late
/// ones, until [`ReadEvent::Close`].
fn schedule_reads(
    event_receiver: &mpsc::Receiver<ReadEvent>,
    read_sender: &mpsc::Sender<ReadEvent>,
    read_machine: &Arc<ReadMachine>,
    time_limit: Duration,
    build_read_thread: fn() -> thread::Builder,
    report: &dyn Fn(usize, MachineUpdate),
) {
    let mut waiting_machine_indexes: VecDeque<usize> = VecDeque::new();
    let mut running_reads: HashMap<usize, RunningRead> = HashMap::new();
    loop {
        while running_reads.len() < MAX_CONCURRENT_READ_COUNT {
            let Some(machine_index) = waiting_machine_indexes.pop_front() else {
                break;
            };
            let transfer_stop = Arc::new(TransferStop::default());
            let read_spawn = spawn_read(
                build_read_thread(),
                machine_index,
                Arc::clone(read_machine),
                Arc::clone(&transfer_stop),
                read_sender.clone(),
            );
            if let Err(spawn_error) = read_spawn {
                tracing::warn!(%spawn_error, "a session list read did not start");
                report(
                    machine_index,
                    MachineUpdate::failed("the read could not start"),
                );
                continue;
            }
            running_reads.insert(
                machine_index,
                RunningRead {
                    transfer_stop,
                    answer_deadline: Some(Instant::now() + time_limit),
                },
            );
        }

        let next_deadline = running_reads
            .values()
            .filter_map(|running_read| running_read.answer_deadline)
            .min();
        let read_event = match next_deadline {
            Some(next_deadline) => {
                event_receiver.recv_timeout(next_deadline.saturating_duration_since(Instant::now()))
            }
            None => event_receiver
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match read_event {
            Ok(ReadEvent::Read(machine_indexes)) => {
                for machine_index in machine_indexes {
                    if running_reads.contains_key(&machine_index)
                        || waiting_machine_indexes.contains(&machine_index)
                    {
                        continue;
                    }
                    waiting_machine_indexes.push_back(machine_index);
                    report(machine_index, MachineUpdate::reading(Vec::new()));
                }
            }
            Ok(ReadEvent::Answered(machine_index, session)) => {
                let is_in_time = running_reads
                    .get(&machine_index)
                    .is_some_and(|running_read| running_read.answer_deadline.is_some());
                if is_in_time {
                    report(machine_index, MachineUpdate::reading(vec![session]));
                }
            }
            Ok(ReadEvent::Ended(machine_index, machine_update)) => {
                let is_in_time = running_reads
                    .remove(&machine_index)
                    .is_some_and(|running_read| running_read.answer_deadline.is_some());
                if is_in_time {
                    report(machine_index, machine_update);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                for (machine_index, running_read) in &mut running_reads {
                    if running_read
                        .answer_deadline
                        .is_some_and(|answer_deadline| answer_deadline <= now)
                    {
                        running_read.answer_deadline = None;
                        running_read.transfer_stop.stop();
                        report(*machine_index, MachineUpdate::failed(NO_ANSWER_ROW_TEXT));
                    }
                }
            }
            Ok(ReadEvent::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    for running_read in running_reads.values() {
        running_read.transfer_stop.stop();
    }
}

/// Run the read of `machine_index` on its own thread. A read that stops on an
/// internal error ends as a failed one, so its place is free again.
fn spawn_read(
    read_thread: thread::Builder,
    machine_index: usize,
    read_machine: Arc<ReadMachine>,
    transfer_stop: Arc<TransferStop>,
    read_sender: mpsc::Sender<ReadEvent>,
) -> io::Result<()> {
    read_thread
        .name("koshi-session-list-read".to_string())
        .spawn(move || {
            let report_session = |session: ListedSession| {
                let _ = read_sender.send(ReadEvent::Answered(machine_index, session));
            };
            let machine_update = catch_unwind(AssertUnwindSafe(|| {
                read_machine(machine_index, &transfer_stop, &report_session)
            }))
            .unwrap_or_else(|_| MachineUpdate::failed("the read stopped on an internal error"));
            let _ = read_sender.send(ReadEvent::Ended(machine_index, machine_update));
        })?;
    Ok(())
}

/// Ask every session of this machine to describe itself, and report each as it
/// answers. Ends inside [`ipc_client::SERVER_ANSWER_TIMEOUT_DURATION`].
fn read_this_machine(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    report_session: &(dyn Fn(ListedSession) + Sync),
) -> MachineUpdate {
    let answer_deadline = Instant::now() + ipc_client::SERVER_ANSWER_TIMEOUT_DURATION;
    let census_plan =
        discovery::plan_session_census(runtime_directory, shared_sessions_base_directory);
    let discovered_sessions = discovery::fetch_planned_session_overviews_reporting(
        runtime_directory,
        census_plan,
        answer_deadline,
        |session_overview, owner_user_id| {
            report_session(ListedSession::from_overview(
                session_overview,
                owner_user_id,
            ));
        },
    );
    MachineUpdate {
        read_state: MachineReadState::Answered,
        sessions: discovered_sessions
            .sessions
            .iter()
            .map(|session_overview| {
                ListedSession::from_overview(
                    session_overview,
                    discovered_sessions.find_owner_user_id(session_overview.session.session_id),
                )
            })
            .collect(),
        can_start_session: true,
        unanswered_session_count: discovered_sessions.unasked_session_count,
    }
}

/// Read one saved server on a new connection.
fn read_saved_server(saved_server: &SavedServer, transfer_stop: &TransferStop) -> MachineUpdate {
    match remote_client::read_saved_server_overview(
        saved_server,
        READ_TIME_LIMIT_DURATION,
        transfer_stop,
    ) {
        Ok(saved_server_overview) => MachineUpdate {
            read_state: MachineReadState::Answered,
            sessions: saved_server_overview
                .session_overviews
                .iter()
                .map(|session_overview| ListedSession::from_overview(session_overview, None))
                .collect(),
            can_start_session: saved_server_overview.has_whole_machine_grant,
            unanswered_session_count: saved_server_overview.unanswered_session_count,
        },
        Err(read_error) => MachineUpdate::failed(format_read_failure_row_text(&read_error)),
    }
}

/// What the row of a server whose read ended with `read_error` says.
fn format_read_failure_row_text(read_error: &CliError) -> String {
    match read_error {
        CliError::IpcUnavailable { .. } | CliError::RemoteRequestUnanswered { .. } => {
            NO_ANSWER_ROW_TEXT.to_string()
        }
        // `InvalidArgs` is the record that holds no certificate fingerprint.
        CliError::InvalidArgs { .. }
        | CliError::AccessRefused { .. }
        | CliError::ConnectionTokenRefused { .. } => "needs a new invite".to_string(),
        CliError::ServerCertificateMismatch { .. } => "certificate changed".to_string(),
        other_error => sanitize_reported_text(&other_error.to_string()),
    }
}
