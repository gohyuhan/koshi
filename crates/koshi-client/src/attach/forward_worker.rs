//! The forward worker thread of one attachment. Every call into the
//! [`AttachedForwardCarrier`] runs here, one job at a time in queue order,
//! and the thread owns the attachment's [`AutomaticForwardBook`]. Pane
//! forward answers and notices go back into the attach loop as
//! [`Incoming::ForwardWorkerReport`](super::Incoming::ForwardWorkerReport).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use koshi_core::forward::{
    ForwardDirection, ForwardListenEnd, ForwardRegisterRefusal, PaneListeningPort,
};
use koshi_core::notification::NotificationSeverity;
use koshi_ipc::forward_stream::ForwardConnectEnd;
use koshi_ipc::protocol::{ConnectionToken, ForwardStartOutcome};
use koshi_ipc::remote_wire::ForwardCredential;
use koshi_link::forward_client::carrier::{
    AttachedForwardCarrier, CarrierForwardError, FIRST_LINK_RETRY_DELAY, MAX_LINK_RETRY_DELAY,
};
use koshi_link::forward_client::format_forward_register_refusal;
use koshi_link::forward_client::listener::StartForwardError;
use koshi_link::forward_client::port_lock::wait_for_forward_port_release;

use super::automatic_forward::{
    build_automatic_listen_end, AutomaticForwardBook, AutomaticForwardTrigger, AutomaticStartStep,
    ForwardNotice,
};
use super::viewer_open_request::ViewerOpenAccessTicket;
use super::Incoming;

#[cfg(test)]
mod tests;

/// The failure sentence of a start or a close that has no ticket to
/// present.
pub(super) const NO_TICKET_TEXT: &str = "the terminal holds no ticket to carry a forward";

/// One job the attach loop queues on the forward worker.
#[derive(Debug)]
pub(super) enum ForwardWorkerJob {
    /// Replace the desired pane listening ports with the set the session
    /// sent, then reconcile the automatic forwards with them.
    SetDesiredPorts {
        /// The ports this terminal forwards when it can.
        desired_ports: Vec<PaneListeningPort>,
    },
    /// Clear the desired pane listening ports, then stop every automatic
    /// forward.
    StopAutomaticForwards,
    /// End every forward of this terminal, each one started for the session: the
    /// forwards of panes, of opened loopback URLs and of detected ports. Clear
    /// the desired pane listening ports. Send one notice when a forward ended.
    EndForwardsWithoutPermission,
    /// Start one forward a pane asked this terminal to carry.
    StartPaneForward {
        /// The number the session's answer carries.
        forward_start_request_id: u64,
        /// Which machine listens.
        direction: ForwardDirection,
        /// The listen end to start.
        listen_end: ForwardListenEnd,
        /// The end a connection through the forward connects to.
        connect_end: ForwardConnectEnd,
    },
    /// Forward each loopback port of an open request at the same number,
    /// then report [`ForwardWorkerReport::OpenForwardsSettled`]. A port this
    /// terminal already forwards stays as it is.
    StartOpenForwards {
        /// The number the session gave the open request.
        open_on_viewer_request_id: u64,
        /// The connection the open request arrived on.
        connection_index: u64,
        /// The loopback ports, ascending.
        ports: Vec<u16>,
        /// The access state and connection the request was accepted under.
        access_ticket: ViewerOpenAccessTicket,
    },
    /// Restore the carrier on a returned attach link, close the router
    /// records whose close failed, then reconcile the automatic forwards.
    RestoreLink {
        /// The credential the restore presents.
        credential: ForwardCredential,
    },
    /// Reconcile the automatic forwards after the router ended a forward.
    /// The carrier's record-ended reporter files the ended listen end in
    /// the worker's inbox, then queues this job.
    NoteForwardEnded,
    /// A wait for the release of `port` ended; a port release waiter
    /// thread queues this job.
    NotePortReleaseWaitEnded {
        /// The loopback port whose lock the thread waited on.
        port: u16,
        /// Whether the holder let go of the port: `false` when the wait
        /// failed.
        has_port_released: bool,
    },
    /// Note that the attach link dropped: no link retry runs until a
    /// `RestoreLink` job.
    NoteAttachLinkLost,
    /// End the forward link at once: the attach link beside it gave no answer
    /// after a change of the network.
    DropForwardLink,
    /// Reconcile the automatic forwards after the carrier's drop watcher
    /// brought the forward link back. The carrier's link-restored reporter
    /// queues this job.
    NoteForwardLinkRestored,
    /// End every forward. The worker thread ends after it sends one unit
    /// on `finished_sender`.
    EndAll {
        /// Receives one unit once every forward's sockets closed.
        finished_sender: Sender<()>,
    },
}

/// What starting the loopback forwards of one open request ended with.
enum OpenForwardsStart {
    /// The access ticket was invalid before a port forward started.
    AccessDenied,
    /// Every port was forwarded or the first port that could not start
    /// refused; `refusal_message` is that port's sentence.
    Settled { refusal_message: Option<String> },
}

/// One report the worker sends the attach loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ForwardWorkerReport {
    /// The answer to one pane forward start, for the session.
    PaneForwardStartAnswer {
        /// The number the session's answer carries.
        forward_start_request_id: u64,
        /// The start's outcome.
        outcome: ForwardStartOutcome,
    },
    /// One notice for the person at this terminal.
    Notice(ForwardNotice),
    /// The loopback forwards of an open request settled.
    OpenForwardsSettled {
        /// The number the session gave the open request.
        open_on_viewer_request_id: u64,
        /// The connection the open request arrived on.
        connection_index: u64,
        /// The refusal of the first port that could not be forwarded, such
        /// as `localhost:3000 is in use on this machine; …`, or `None` once
        /// every port is forwarded.
        forward_refusal_message: Option<String>,
        /// Whether the worker stopped because the request's access ticket
        /// was invalid.
        is_access_denied: bool,
    },
}

/// The next link retry: its wait and when it is due.
#[derive(Debug, Clone, Copy)]
struct LinkRetry {
    /// The wait this retry was scheduled with.
    delay: Duration,
    /// When the retry runs.
    due_at: Instant,
}

/// One worker that waits on a port release: its id and its job queue.
struct PortReleaseWaiter {
    /// The id of the waiting worker.
    worker_id: u64,
    /// The waiting worker's job queue.
    job_sender: Sender<ForwardWorkerJob>,
}

/// The port release waits of this process, by lock folder and port. One
/// thread waits per entry. When the wait ends, the thread removes the entry
/// and sends each listed worker a `NotePortReleaseWaitEnded` job. An entry
/// that lists no worker keeps its thread waiting until the wait ends.
static PORT_RELEASE_WAITERS_BY_PORT: Mutex<BTreeMap<(PathBuf, u16), Vec<PortReleaseWaiter>>> =
    Mutex::new(BTreeMap::new());

/// The id the next forward worker takes.
static NEXT_FORWARD_WORKER_ID: AtomicU64 = AtomicU64::new(0);

/// Lock [`PORT_RELEASE_WAITERS_BY_PORT`].
fn lock_port_release_waiters(
) -> std::sync::MutexGuard<'static, BTreeMap<(PathBuf, u16), Vec<PortReleaseWaiter>>> {
    PORT_RELEASE_WAITERS_BY_PORT
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}

/// The worker thread's carrier, its automatic forward book, the router
/// records it still has to close, and its link retry.
struct ForwardWorker {
    /// The id of this worker in [`PORT_RELEASE_WAITERS_BY_PORT`].
    worker_id: u64,
    /// The carrier every forward of this terminal runs on.
    carrier: AttachedForwardCarrier,
    /// The transfer ticket that starts and closes present, shared with the
    /// attach loop.
    transfer_ticket_slot: Arc<Mutex<Option<ConnectionToken>>>,
    /// The automatic forwards of this terminal.
    automatic_forward_book: AutomaticForwardBook,
    /// The loopback ports this worker waits on a release of. Each one lists
    /// this worker in [`PORT_RELEASE_WAITERS_BY_PORT`].
    port_release_waiting_ports: BTreeSet<u16>,
    /// The worker's own job queue, which the port release waits send their
    /// outcome onto.
    job_sender: Sender<ForwardWorkerJob>,
    /// The direction and the bound listen end of each forward the router
    /// ended that no reconcile noted yet, in end order. The carrier's
    /// record-ended reporter files each one while the carrier's listener
    /// lock is held.
    ended_listen_end_inbox: Arc<Mutex<Vec<(ForwardDirection, ForwardListenEnd)>>>,
    /// The record ids of stopped automatic forwards that the router did
    /// not close yet, in stop order.
    pending_close_forward_ids: VecDeque<u64>,
    /// The attach loop's incoming queue.
    incoming_sender: SyncSender<Incoming>,
    /// Whether the attach link stands, as the attach loop last said.
    is_attach_link_up: bool,
    /// The next link retry, or `None` while no retryable failure
    /// waits.
    link_retry: Option<LinkRetry>,
}

/// Start the forward worker thread over `carrier`, and return its job
/// queue. Notices name the session's machine `server_label`. Starts and
/// closes present the ticket `transfer_ticket_slot` holds when they run.
/// The thread ends after an `EndAll` job, or when the job queue closes.
pub(super) fn spawn_forward_worker(
    carrier: AttachedForwardCarrier,
    server_label: String,
    transfer_ticket_slot: Arc<Mutex<Option<ConnectionToken>>>,
    incoming_sender: SyncSender<Incoming>,
) -> Sender<ForwardWorkerJob> {
    let (job_sender, job_receiver) = std::sync::mpsc::channel::<ForwardWorkerJob>();
    let ended_listen_end_inbox: Arc<Mutex<Vec<(ForwardDirection, ForwardListenEnd)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let reporter_ended_listen_end_inbox = Arc::clone(&ended_listen_end_inbox);
    let forward_ended_job_sender = job_sender.clone();
    carrier.set_record_ended_reporter(Arc::new(move |direction, listen_end| {
        reporter_ended_listen_end_inbox
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .push((direction, listen_end));
        let _ = forward_ended_job_sender.send(ForwardWorkerJob::NoteForwardEnded);
    }));
    let link_restored_job_sender = job_sender.clone();
    carrier.set_link_restored_reporter(Arc::new(move || {
        let _ = link_restored_job_sender.send(ForwardWorkerJob::NoteForwardLinkRestored);
    }));
    let forward_worker = ForwardWorker {
        worker_id: NEXT_FORWARD_WORKER_ID.fetch_add(1, Ordering::Relaxed),
        carrier,
        transfer_ticket_slot,
        automatic_forward_book: AutomaticForwardBook::new(server_label),
        port_release_waiting_ports: BTreeSet::new(),
        job_sender: job_sender.clone(),
        ended_listen_end_inbox,
        pending_close_forward_ids: VecDeque::new(),
        incoming_sender,
        is_attach_link_up: true,
        link_retry: None,
    };
    std::thread::spawn(move || {
        let mut forward_worker = forward_worker;
        forward_worker.run_jobs(&job_receiver);
    });
    job_sender
}

impl ForwardWorker {
    /// Run jobs from `job_receiver` in order until an `EndAll` job or
    /// until the queue closes. A link retry that falls due while no
    /// job waits runs a `LinkRetryDue` reconcile.
    fn run_jobs(&mut self, job_receiver: &Receiver<ForwardWorkerJob>) {
        loop {
            let forward_worker_job = match self.link_retry {
                Some(link_retry) => {
                    let wait_duration = link_retry.due_at.saturating_duration_since(Instant::now());
                    match job_receiver.recv_timeout(wait_duration) {
                        Ok(forward_worker_job) => forward_worker_job,
                        Err(RecvTimeoutError::Timeout) => {
                            self.reconcile_automatic_forwards(
                                AutomaticForwardTrigger::LinkRetryDue,
                            );
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                None => match job_receiver.recv() {
                    Ok(forward_worker_job) => forward_worker_job,
                    Err(_) => return,
                },
            };
            match forward_worker_job {
                ForwardWorkerJob::SetDesiredPorts { desired_ports } => {
                    self.automatic_forward_book.set_desired_ports(desired_ports);
                    self.reconcile_automatic_forwards(AutomaticForwardTrigger::ReceivedPorts);
                }
                ForwardWorkerJob::StopAutomaticForwards => {
                    self.automatic_forward_book.set_desired_ports(Vec::new());
                    self.reconcile_automatic_forwards(AutomaticForwardTrigger::ConsentChanged);
                }
                ForwardWorkerJob::EndForwardsWithoutPermission => {
                    self.end_forwards_without_permission();
                }
                ForwardWorkerJob::StartPaneForward {
                    forward_start_request_id,
                    direction,
                    listen_end,
                    connect_end,
                } => {
                    let outcome = self.start_pane_forward(
                        direction,
                        &listen_end,
                        &connect_end,
                        "that machine",
                    );
                    self.send_report(ForwardWorkerReport::PaneForwardStartAnswer {
                        forward_start_request_id,
                        outcome,
                    });
                }
                ForwardWorkerJob::StartOpenForwards {
                    open_on_viewer_request_id,
                    connection_index,
                    ports,
                    access_ticket,
                } => {
                    let (forward_refusal_message, is_access_denied) = match self
                        .start_open_forwards(&ports, &access_ticket)
                    {
                        OpenForwardsStart::Settled { refusal_message } => (refusal_message, false),
                        OpenForwardsStart::AccessDenied => (None, true),
                    };
                    self.send_report(ForwardWorkerReport::OpenForwardsSettled {
                        open_on_viewer_request_id,
                        connection_index,
                        forward_refusal_message,
                        is_access_denied,
                    });
                }
                ForwardWorkerJob::RestoreLink { credential } => {
                    self.is_attach_link_up = true;
                    if let Err(carrier_error) = self.carrier.note_link_restored(credential) {
                        tracing::warn!("the forward link did not come back: {carrier_error}");
                    }
                    self.reconcile_automatic_forwards(AutomaticForwardTrigger::LinkRestored);
                }
                ForwardWorkerJob::NoteForwardEnded => {
                    self.reconcile_automatic_forwards(AutomaticForwardTrigger::ForwardEnded);
                }
                ForwardWorkerJob::NotePortReleaseWaitEnded {
                    port,
                    has_port_released,
                } => {
                    self.port_release_waiting_ports.remove(&port);
                    if has_port_released {
                        self.automatic_forward_book.note_forward_port_released(port);
                        self.reconcile_automatic_forwards(AutomaticForwardTrigger::PortReleased);
                    }
                }
                ForwardWorkerJob::NoteAttachLinkLost => {
                    self.is_attach_link_up = false;
                    self.carrier.note_attach_link_lost();
                    self.link_retry = None;
                }
                ForwardWorkerJob::DropForwardLink => self.carrier.drop_link(),
                ForwardWorkerJob::NoteForwardLinkRestored => {
                    self.reconcile_automatic_forwards(AutomaticForwardTrigger::LinkRestored);
                }
                ForwardWorkerJob::EndAll { finished_sender } => {
                    self.carrier.end_all();
                    self.remove_port_release_waits();
                    let _ = finished_sender.send(());
                    return;
                }
            }
        }
    }

    /// Clear the desired pane listening ports, end every forward on this
    /// machine, then end their records on the router. A record that does not
    /// close waits for the next reconcile. Sends one notice when a forward
    /// ended.
    fn end_forwards_without_permission(&mut self) {
        self.automatic_forward_book.set_desired_ports(Vec::new());
        let ended_forward_ids = self.carrier.end_every_forward();
        if !ended_forward_ids.is_empty() {
            self.send_report(ForwardWorkerReport::Notice(ForwardNotice {
                severity: NotificationSeverity::Info,
                text: format!(
                    "the forwards of {} ended: allow-remote-actions is off",
                    self.automatic_forward_book.get_server_label()
                ),
            }));
        }
        self.pending_close_forward_ids
            .extend(ended_forward_ids.into_iter().flatten());
        self.reconcile_automatic_forwards(AutomaticForwardTrigger::ConsentChanged);
    }

    /// Start one pane forward and return the answer for the session. A
    /// refusal answers with its sentence, which calls this machine
    /// `viewer_machine_label`, and every other failure with the carrier
    /// error's sentence.
    fn start_pane_forward(
        &self,
        direction: ForwardDirection,
        listen_end: &ForwardListenEnd,
        connect_end: &ForwardConnectEnd,
        viewer_machine_label: &str,
    ) -> ForwardStartOutcome {
        let Some(credential) = self.read_transfer_ticket_credential() else {
            return ForwardStartOutcome::Refused {
                message: NO_TICKET_TEXT.to_string(),
            };
        };
        match self
            .carrier
            .start_forward(credential, direction, listen_end, connect_end)
        {
            Ok(registered_forward) => ForwardStartOutcome::Started {
                forward_id: registered_forward.forward_id,
                bound_listen_end: registered_forward.bound_listen_end,
            },
            Err(CarrierForwardError::Start(
                StartForwardError::BindRefused(refusal)
                | StartForwardError::RegisterRefused(refusal),
            )) => {
                let connect_port = match connect_end {
                    ForwardConnectEnd::Tcp { port, .. } => *port,
                    _ => 0,
                };
                let listen_machine_label = match direction {
                    ForwardDirection::ViewerListen => viewer_machine_label,
                    ForwardDirection::RouterListen => {
                        self.automatic_forward_book.get_server_label()
                    }
                };
                ForwardStartOutcome::Refused {
                    message: format_forward_register_refusal(
                        &refusal,
                        direction,
                        connect_port,
                        listen_machine_label,
                    ),
                }
            }
            Err(carrier_error) => ForwardStartOutcome::Refused {
                message: carrier_error.to_string(),
            },
        }
    }

    /// Forward each of `ports` at the same number from this machine's
    /// `localhost` to the session machine's `localhost`, in order, as a pane
    /// forward does ([`start_pane_forward`](Self::start_pane_forward)). A
    /// port this terminal already listens on is skipped. Returns
    /// [`OpenForwardsStart::AccessDenied`] before a port when `access_ticket`
    /// no longer matches the access state. Every other outcome is
    /// [`OpenForwardsStart::Settled`] with the refusal message of the first
    /// port that does not start, or `None` once every port is forwarded.
    fn start_open_forwards(
        &self,
        ports: &[u16],
        access_ticket: &ViewerOpenAccessTicket,
    ) -> OpenForwardsStart {
        if !access_ticket.is_valid() {
            return OpenForwardsStart::AccessDenied;
        }
        let forwarded_port_reader = self.carrier.build_forwarded_port_reader();
        for port in ports.iter().copied() {
            if forwarded_port_reader.is_port_forwarded(port) {
                continue;
            }
            if !access_ticket.is_valid() {
                return OpenForwardsStart::AccessDenied;
            }
            let outcome = self.start_pane_forward(
                ForwardDirection::ViewerListen,
                &ForwardListenEnd::Tcp {
                    bind_address: None,
                    port,
                },
                &ForwardConnectEnd::Tcp {
                    host: "localhost".to_string(),
                    port,
                },
                "this machine",
            );
            if let ForwardStartOutcome::Refused { message } = outcome {
                return OpenForwardsStart::Settled {
                    refusal_message: Some(message),
                };
            }
        }
        OpenForwardsStart::Settled {
            refusal_message: None,
        }
    }

    /// Reconcile the automatic forwards for `trigger`, then schedule the
    /// next link retry:
    /// 1. Read the viewer listen ends the carrier holds, then note each
    ///    ended forward the inbox holds. An end that the read no longer
    ///    lists is in the inbox by then.
    /// 2. Stop each closing forward on this machine, and queue its record
    ///    ids for a close on the router.
    /// 3. Close the queued records on the router.
    /// 4. Run the start walk, and send each start's notice.
    fn reconcile_automatic_forwards(&mut self, trigger: AutomaticForwardTrigger) {
        let held_listen_ends = self.carrier.list_viewer_listen_ends();
        let ended_listen_ends = std::mem::take(
            &mut *self
                .ended_listen_end_inbox
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner()),
        );
        for (direction, ended_listen_end) in &ended_listen_ends {
            self.automatic_forward_book
                .note_forward_ended(*direction, ended_listen_end);
        }
        let closing_ports = self
            .automatic_forward_book
            .plan_reconcile(&held_listen_ends, trigger);
        for closing_port in closing_ports {
            let stopped_forward_ids = self
                .carrier
                .stop_viewer_forward(&build_automatic_listen_end(closing_port));
            self.pending_close_forward_ids.extend(stopped_forward_ids);
        }
        let credential = self.read_transfer_ticket_credential();
        let has_retryable_close_failure = self.close_pending_router_records(credential.as_ref());
        let has_retryable_start_failure = self.start_automatic_forwards(credential.as_ref());
        self.update_link_retry(
            trigger,
            has_retryable_close_failure || has_retryable_start_failure,
        );
    }

    /// Schedule the next link retry after a reconcile for `trigger`.
    /// - With the attach link down, no retry is scheduled.
    /// - After a retryable failure, the retry waits
    ///   [`FIRST_LINK_RETRY_DELAY`], or twice the last wait when a retry was
    ///   already scheduled, at most [`MAX_LINK_RETRY_DELAY`].
    /// - A reconcile that started the link-failed ports again with no
    ///   retryable failure clears the schedule.
    /// - Any other reconcile keeps the schedule.
    fn update_link_retry(&mut self, trigger: AutomaticForwardTrigger, has_retryable_failure: bool) {
        if !self.is_attach_link_up {
            self.link_retry = None;
            return;
        }
        if has_retryable_failure {
            let delay = match self.link_retry {
                Some(link_retry) => (link_retry.delay * 2).min(MAX_LINK_RETRY_DELAY),
                None => FIRST_LINK_RETRY_DELAY,
            };
            self.link_retry = Some(LinkRetry {
                delay,
                due_at: Instant::now() + delay,
            });
            return;
        }
        if trigger.should_retry_link_failed() {
            self.link_retry = None;
        }
    }

    /// End on the router each record in `pending_close_forward_ids`, in
    /// order. The first close that fails stops the walk, and its record id
    /// and every one after it stay queued for the next reconcile. Returns
    /// whether that failure is retryable ([`CarrierForwardError::is_retryable`]).
    fn close_pending_router_records(&mut self, credential: Option<&ForwardCredential>) -> bool {
        let Some(credential) = credential else {
            return false;
        };
        while let Some(&forward_id) = self.pending_close_forward_ids.front() {
            if let Err(carrier_error) = self
                .carrier
                .close_forward(credential.clone(), Some(forward_id))
            {
                tracing::warn!(
                    "forward {forward_id} did not close on the router ({carrier_error}); \
                     the next reconcile closes it"
                );
                return carrier_error.is_retryable();
            }
            self.pending_close_forward_ids.pop_front();
        }
        false
    }

    /// Run the start walk of the last plan: start the automatic forward of
    /// each port the book hands out, in order, and send each notice. The
    /// cap notice goes out when the walk finishes with it. A port whose lock
    /// another koshi forward on this machine holds is marked refused, and a
    /// thread waits for its release. The first
    /// failure on the link marks that port and every queued port
    /// link-failed, sends the notice that names them when one of them was
    /// not marked yet, and stops the walk. Returns whether that failure was
    /// retryable ([`CarrierForwardError::is_retryable`]).
    fn start_automatic_forwards(&mut self, credential: Option<&ForwardCredential>) -> bool {
        loop {
            let starting_port = match self.automatic_forward_book.take_next_start() {
                AutomaticStartStep::Start(starting_port) => starting_port,
                AutomaticStartStep::Finished { cap_notice } => {
                    if let Some(cap_notice) = cap_notice {
                        self.send_report(ForwardWorkerReport::Notice(cap_notice));
                    }
                    return false;
                }
            };
            let Some(credential) = credential else {
                if let Some(notice) = self
                    .automatic_forward_book
                    .note_starts_failed_on_link(starting_port, NO_TICKET_TEXT)
                {
                    self.send_report(ForwardWorkerReport::Notice(notice));
                }
                return false;
            };
            let connect_end = ForwardConnectEnd::Tcp {
                host: starting_port.connect_host.clone(),
                port: starting_port.port,
            };
            match self.carrier.start_forward(
                credential.clone(),
                ForwardDirection::ViewerListen,
                &build_automatic_listen_end(starting_port.port),
                &connect_end,
            ) {
                Ok(_) => {
                    let notice = self
                        .automatic_forward_book
                        .note_forward_started(starting_port);
                    self.send_report(ForwardWorkerReport::Notice(notice));
                }
                Err(CarrierForwardError::Start(
                    StartForwardError::BindRefused(refusal)
                    | StartForwardError::RegisterRefused(refusal),
                )) => {
                    if let Some(notice) = self
                        .automatic_forward_book
                        .note_forward_refused(&starting_port, &refusal)
                    {
                        self.send_report(ForwardWorkerReport::Notice(notice));
                    }
                }
                Err(CarrierForwardError::Start(StartForwardError::ListenPortLocked { port })) => {
                    self.start_port_release_wait(port);
                    if let Some(notice) = self.automatic_forward_book.note_forward_refused(
                        &starting_port,
                        &ForwardRegisterRefusal::ListenPortTaken { port },
                    ) {
                        self.send_report(ForwardWorkerReport::Notice(notice));
                    }
                }
                Err(CarrierForwardError::Start(
                    lock_error @ StartForwardError::PortLockFailed { .. },
                )) => {
                    if let Some(notice) = self
                        .automatic_forward_book
                        .note_forward_lock_failed(&starting_port, &lock_error.to_string())
                    {
                        self.send_report(ForwardWorkerReport::Notice(notice));
                    }
                }
                Err(CarrierForwardError::Start(StartForwardError::EndedAtStart)) => {
                    self.automatic_forward_book
                        .note_forward_ended_at_start(starting_port.port);
                }
                Err(carrier_error) => {
                    tracing::warn!(
                        "the automatic forward of port {} did not start: {carrier_error}",
                        starting_port.port
                    );
                    if let Some(notice) = self
                        .automatic_forward_book
                        .note_starts_failed_on_link(starting_port, &carrier_error.to_string())
                    {
                        self.send_report(ForwardWorkerReport::Notice(notice));
                    }
                    return carrier_error.is_retryable();
                }
            }
        }
    }

    /// List this worker as a waiter on the release of `port`'s lock,
    /// unless it waits on it already. When no thread of this process waits
    /// on that lock, start one. The thread sends every listed worker a
    /// `NotePortReleaseWaitEnded` job when the wait ends. A thread that the
    /// system does not start is logged, and no wait runs for the port.
    fn start_port_release_wait(&mut self, port: u16) {
        if !self.port_release_waiting_ports.insert(port) {
            return;
        }
        let wait_key = (self.carrier.get_port_lock_directory().to_path_buf(), port);
        let mut waiters_by_port = lock_port_release_waiters();
        let has_waiting_thread = waiters_by_port.contains_key(&wait_key);
        waiters_by_port
            .entry(wait_key.clone())
            .or_default()
            .push(PortReleaseWaiter {
                worker_id: self.worker_id,
                job_sender: self.job_sender.clone(),
            });
        if has_waiting_thread {
            return;
        }
        let thread_wait_key = wait_key.clone();
        let spawn_outcome = std::thread::Builder::new()
            .name("koshi-port-release-wait".to_string())
            .spawn(move || {
                let (port_lock_directory, port) = &thread_wait_key;
                let has_port_released =
                    match wait_for_forward_port_release(port_lock_directory, *port) {
                        Ok(()) => true,
                        Err(wait_error) => {
                            tracing::warn!(
                                "the wait for the release of localhost:{port} failed: {wait_error}"
                            );
                            false
                        }
                    };
                let waiters = lock_port_release_waiters()
                    .remove(&thread_wait_key)
                    .unwrap_or_default();
                for waiter in waiters {
                    let _ = waiter
                        .job_sender
                        .send(ForwardWorkerJob::NotePortReleaseWaitEnded {
                            port: *port,
                            has_port_released,
                        });
                }
            });
        if let Err(spawn_error) = spawn_outcome {
            tracing::warn!(
                "the wait for the release of localhost:{port} did not start: {spawn_error}"
            );
            waiters_by_port.remove(&wait_key);
            self.port_release_waiting_ports.remove(&port);
        }
    }

    /// Take this worker off every port release wait it is listed on. A
    /// wait's thread keeps waiting until the wait ends.
    fn remove_port_release_waits(&mut self) {
        let port_lock_directory = self.carrier.get_port_lock_directory().to_path_buf();
        let mut waiters_by_port = lock_port_release_waiters();
        for port in std::mem::take(&mut self.port_release_waiting_ports) {
            if let Some(waiters) = waiters_by_port.get_mut(&(port_lock_directory.clone(), port)) {
                waiters.retain(|waiter| waiter.worker_id != self.worker_id);
            }
        }
    }

    /// The credential a start or a close presents: the ticket the slot
    /// holds now, or `None` when it holds none.
    fn read_transfer_ticket_credential(&self) -> Option<ForwardCredential> {
        let transfer_ticket = self
            .transfer_ticket_slot
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner())
            .clone()?;
        Some(ForwardCredential::TransferTicket(transfer_ticket))
    }

    /// Send `forward_worker_report` to the attach loop. A loop that ended
    /// drops it.
    fn send_report(&self, forward_worker_report: ForwardWorkerReport) {
        let _ = self
            .incoming_sender
            .send(Incoming::ForwardWorkerReport(Box::new(
                forward_worker_report,
            )));
    }
}

impl Drop for ForwardWorker {
    /// Take the worker off every port release wait it is listed on.
    fn drop(&mut self) {
        self.remove_port_release_waits();
    }
}
