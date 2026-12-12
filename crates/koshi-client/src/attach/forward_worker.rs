//! The one forward worker thread of an attachment: every call into
//! the [`AttachedForwardCarrier`] runs here, in the order the attach
//! loop asked for them, so a dial or a router answer never waits on
//! the loop thread. Results come back into the loop as
//! [`Incoming::ForwardWorkerResult`](super::Incoming::ForwardWorkerResult).

use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};

use koshi_core::forward::{ForwardDirection, ForwardListenEnd, ForwardRegisterRefusal};
use koshi_ipc::forward_stream::ForwardConnectEnd;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::ForwardCredential;
use koshi_link::forward_client::carrier::{AttachedForwardCarrier, CarrierForwardError};
use koshi_link::forward_client::listener::StartForwardError;
use koshi_link::forward_client::RegisteredForward;

use super::Incoming;

/// Why a worker job runs: a pane-started forward the session asked
/// this terminal to carry, or one automatic forward of one port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardJobPurpose {
    /// A pane-started start numbered `forward_start_request_id`.
    PaneStart {
        /// The number the session's answer carries.
        forward_start_request_id: u64,
    },
    /// An automatic forward of `port`.
    Automatic {
        /// The viewer port the forward listens on.
        port: u16,
    },
}

/// One call the attach loop asks the worker to run on the carrier.
#[derive(Debug)]
pub(super) enum ForwardWorkerJob {
    /// Start one forward.
    StartForward {
        /// Why the start runs.
        purpose: ForwardJobPurpose,
        /// Which machine listens.
        direction: ForwardDirection,
        /// The listen end to start.
        listen_end: ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: ForwardConnectEnd,
    },
    /// End one forward, or every visible forward with `None`.
    CloseForward {
        /// Why the close runs.
        purpose: ForwardJobPurpose,
        /// The record to end, or `None` for every visible record.
        forward_id: Option<u64>,
    },
    /// Restore the carrier on a returned attach link.
    RestoreLink {
        /// The credential the restore presents.
        credential: ForwardCredential,
    },
    /// Note that the router ended the record `forward_id`. The
    /// carrier's record-ended reporter queues this job; it runs no
    /// carrier call.
    NoteRecordEnded {
        /// The record that ended.
        forward_id: u64,
    },
    /// End the carrier: every forward stops and the worker thread
    /// ends after acknowledging.
    EndAll,
}

/// What one worker job settled, or a record the router ended while no
/// job waited on it.
#[derive(Debug)]
pub(super) enum ForwardWorkerOutcome {
    /// A start registered its forward.
    Started {
        /// Why the start ran.
        purpose: ForwardJobPurpose,
        /// Which machine listens.
        direction: ForwardDirection,
        /// The record as the router registered it.
        registered_forward: RegisteredForward,
    },
    /// A start's bind or registration was refused, with the refusal
    /// kind kept.
    StartRefused {
        /// Why the start ran.
        purpose: ForwardJobPurpose,
        /// Which machine listens, for the refusal sentence.
        direction: ForwardDirection,
        /// The connect port, for the refusal sentence's suggestion.
        connect_port: u16,
        /// Why the start was refused.
        refusal: ForwardRegisterRefusal,
    },
    /// A start failed before any refusal kind: a dial, a dropped link,
    /// or no ticket to present. `message` is the carrier error's text.
    StartFailed {
        /// Why the start ran.
        purpose: ForwardJobPurpose,
        /// The failure sentence.
        message: String,
    },
    /// A close ended the records it names.
    Closed {
        /// Why the close ran.
        purpose: ForwardJobPurpose,
        /// The record ids that ended.
        closed_forward_ids: Vec<u64>,
    },
    /// A close failed. `message` is the carrier error's text.
    CloseFailed {
        /// Why the close ran.
        purpose: ForwardJobPurpose,
        /// The failure sentence.
        message: String,
    },
    /// A restore finished. `message` is `None` on success and the
    /// carrier error's text on failure.
    Restored {
        /// The failure sentence, or `None` when the restore finished.
        message: Option<String>,
    },
    /// The router ended the record `forward_id` while no job waited on
    /// it: another connection closed it, its grant ended, or it stood
    /// away past its limit.
    RecordEnded {
        /// The record that ended.
        forward_id: u64,
    },
    /// The carrier ended every forward. The worker thread ends after
    /// this outcome.
    EndAllFinished,
}

/// One worker result, returned to the attach loop.
#[derive(Debug)]
pub(super) struct ForwardWorkerResult {
    /// What settled.
    pub(super) outcome: ForwardWorkerOutcome,
}

/// The worker thread's queue ends and its finished-job reports.
pub(super) struct ForwardWorkerHandle {
    /// The queue every job goes onto.
    pub(super) job_sender: Sender<ForwardWorkerJob>,
    /// One unit per finished job, in job order.
    pub(super) completion_receiver: Receiver<()>,
}

/// Start the forward worker thread over `carrier`. Start and close
/// jobs present the ticket `transfer_ticket_slot` holds when they run.
/// The thread ends after an `EndAll` job, or when its result cannot
/// go out on `incoming_sender`.
pub(super) fn spawn_forward_worker(
    carrier: AttachedForwardCarrier,
    transfer_ticket_slot: Arc<Mutex<Option<ConnectionToken>>>,
    incoming_sender: SyncSender<Incoming>,
) -> ForwardWorkerHandle {
    let (job_sender, job_receiver) = std::sync::mpsc::channel::<ForwardWorkerJob>();
    let (completion_sender, completion_receiver) = std::sync::mpsc::channel::<()>();
    let record_ended_job_sender = job_sender.clone();
    carrier.set_record_ended_reporter(Arc::new(move |forward_id| {
        let _ = record_ended_job_sender.send(ForwardWorkerJob::NoteRecordEnded { forward_id });
    }));
    std::thread::spawn(move || {
        run_forward_worker(
            carrier,
            transfer_ticket_slot,
            job_receiver,
            completion_sender,
            incoming_sender,
        );
    });
    ForwardWorkerHandle {
        job_sender,
        completion_receiver,
    }
}

/// Run jobs from `job_receiver` in order until the queue closes. One
/// completion report goes out per finished job, before its result.
fn run_forward_worker(
    carrier: AttachedForwardCarrier,
    transfer_ticket_slot: Arc<Mutex<Option<ConnectionToken>>>,
    job_receiver: Receiver<ForwardWorkerJob>,
    completion_sender: Sender<()>,
    incoming_sender: SyncSender<Incoming>,
) {
    while let Ok(job) = job_receiver.recv() {
        let should_end_after_job = matches!(job, ForwardWorkerJob::EndAll);
        let outcome = run_forward_job(&carrier, &transfer_ticket_slot, job);
        let _ = completion_sender.send(());
        let result = ForwardWorkerResult { outcome };
        if incoming_sender
            .send(Incoming::ForwardWorkerResult(Box::new(result)))
            .is_err()
            || should_end_after_job
        {
            break;
        }
    }
}

/// Run one job on `carrier` and name what it settled.
fn run_forward_job(
    carrier: &AttachedForwardCarrier,
    transfer_ticket_slot: &Arc<Mutex<Option<ConnectionToken>>>,
    job: ForwardWorkerJob,
) -> ForwardWorkerOutcome {
    match job {
        ForwardWorkerJob::StartForward {
            purpose,
            direction,
            listen_end,
            connect_end,
        } => {
            let connect_port = match &connect_end {
                ForwardConnectEnd::Tcp { port, .. } => *port,
                _ => 0,
            };
            let Some(credential) = read_transfer_ticket_credential(transfer_ticket_slot) else {
                return ForwardWorkerOutcome::StartFailed {
                    purpose,
                    message: "this terminal holds no ticket to carry a forward".to_string(),
                };
            };
            match carrier.start_forward(credential, direction, &listen_end, &connect_end) {
                Ok(registered_forward) => ForwardWorkerOutcome::Started {
                    purpose,
                    direction,
                    registered_forward,
                },
                Err(CarrierForwardError::Start(
                    StartForwardError::BindRefused(refusal)
                    | StartForwardError::RegisterRefused(refusal),
                )) => ForwardWorkerOutcome::StartRefused {
                    purpose,
                    direction,
                    connect_port,
                    refusal: refusal.clone(),
                },
                Err(carrier_error) => ForwardWorkerOutcome::StartFailed {
                    purpose,
                    message: carrier_error.to_string(),
                },
            }
        }
        ForwardWorkerJob::CloseForward {
            purpose,
            forward_id,
        } => {
            let Some(credential) = read_transfer_ticket_credential(transfer_ticket_slot) else {
                return ForwardWorkerOutcome::CloseFailed {
                    purpose,
                    message: "this terminal holds no ticket to carry a forward".to_string(),
                };
            };
            match carrier.close_forward(credential, forward_id) {
                Ok(closed_forward_ids) => ForwardWorkerOutcome::Closed {
                    purpose,
                    closed_forward_ids,
                },
                Err(carrier_error) => ForwardWorkerOutcome::CloseFailed {
                    purpose,
                    message: carrier_error.to_string(),
                },
            }
        }
        ForwardWorkerJob::RestoreLink { credential } => {
            match carrier.note_link_restored(credential) {
                Ok(()) => ForwardWorkerOutcome::Restored { message: None },
                Err(carrier_error) => ForwardWorkerOutcome::Restored {
                    message: Some(carrier_error.to_string()),
                },
            }
        }
        ForwardWorkerJob::NoteRecordEnded { forward_id } => {
            ForwardWorkerOutcome::RecordEnded { forward_id }
        }
        ForwardWorkerJob::EndAll => {
            carrier.end_all();
            ForwardWorkerOutcome::EndAllFinished
        }
    }
}

/// The credential a start or close presents: the ticket the slot holds
/// now, as a restored attach's ticket.
fn read_transfer_ticket_credential(
    transfer_ticket_slot: &Arc<Mutex<Option<ConnectionToken>>>,
) -> Option<ForwardCredential> {
    let transfer_ticket = transfer_ticket_slot
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
        .clone()?;
    Some(ForwardCredential::TransferTicket(transfer_ticket))
}
