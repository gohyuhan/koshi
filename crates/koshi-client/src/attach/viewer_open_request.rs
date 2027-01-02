//! The open requests a pane sends this terminal
//! (`SessionEvent::OpenOnViewerRequested`): the check of each request
//! ([`build_viewer_open_plan`]), the question the person answers, the
//! loopback forwards, and the opener workers.
//!
//! 1. A request is refused with [`ViewerOpenRefusal::Denied`] while this
//!    terminal's `allow-remote-actions` is off for the server.
//! 2. The plan refuses a target that cannot open, asks a question, or lets the
//!    request go on.
//! 3. A request that asks waits for `Open`, `Always` or `Deny`. `Deny`
//!    answers [`ViewerOpenRefusal::DeclinedByViewer`].
//! 4. A request whose URLs name loopback ports that this terminal does not
//!    forward yet waits for the forward worker to forward each one at the same
//!    number. A port that cannot be forwarded
//!    answers [`ViewerOpenRefusal::ForwardUnavailable`].
//! 5. One of [`VIEWER_OPEN_WORKER_THREAD_COUNT`] workers opens the targets.
//!
//! A link, a file or a folder that the person clicked takes the same steps 2
//! to 5 ([`ViewerOpenRequests::open_clicked_target`]). It needs no permission,
//! and the session hears nothing about it: why it did not open posts on this
//! terminal. One question about a clicked target waits at a time, and a new
//! click takes its place.
//!
//! A request whose program ends while it waits goes with its question, and
//! nothing opens.
//!
//! A request that waits belongs to the connection it arrived on. A new
//! connection drops every waiting request and its question: the session
//! refused them when the old connection's client record went.
//!
//! Example: `xdg-open zoommtg://join?id=1` in a pane of `desk` shows
//! `pane …a1b2 on desk asks to open zoommtg://join?id=1` with ` Open`, ` Always` and
//! ` Deny`. `Always` adds `zoommtg` to `open-url-schemes` and opens the link.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime};

use koshi_core::ids::PaneId;
use koshi_core::notification::{is_whole_notification_text, NotificationSeverity};
use koshi_ipc::event::ViewerRequest;
use koshi_ipc::forward_stream::{find_loopback_url_port, replace_loopback_url_port};
use koshi_ipc::protocol::{
    IpcRequestKind, ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};

use koshi_link::remote_client::SavedServerHandle;

use super::forward_worker::ForwardWorkerJob;
use super::pane_link_click::{format_clicked_failure_text, post_clicked_failure, ClickedTarget};
use super::{Home, Incoming, Uplink};
use crate::viewer_opener::{
    build_viewer_open_plan, format_program_question_text, ProgramTarget, ViewerOpenAskReason,
    ViewerOpenAttempt, ViewerOpenPlan, ViewerOpenQuestion, ViewerOpenSituation, UNASKED_OPEN_LIMIT,
    UNASKED_OPEN_WINDOW_DURATION,
};
use crate::{Client, ViewerOpenAnswer};

/// Opens the targets of one request on this terminal and returns what that
/// ended with: `targets`, `options`, the saved server the terminal is attached
/// to, and the approved program paths
/// ([`crate::viewer_opener::open_on_viewer`]).
pub(super) type ViewerOpenTargetOpener = fn(
    &[ViewerOpenTarget],
    &ViewerOpenOptions,
    Option<&SavedServerHandle>,
    &[PathBuf],
) -> ViewerOpenAttempt;

/// The opener worker threads of one attachment.
const VIEWER_OPEN_WORKER_THREAD_COUNT: usize = 4;

/// The requests that wait for an opener worker before a new one is refused
/// with [`ViewerOpenRefusal::OpenFailed`].
const VIEWER_OPEN_QUEUED_REQUEST_LIMIT: usize = 16;

/// The open requests one attachment accepts at once: those that ask, wait
/// for forwards, queue, or open. A request above this count is refused with
/// [`ViewerOpenRefusal::OpenFailed`].
const VIEWER_OPEN_REQUEST_LIMIT: usize = 20;

/// The first request number of a clicked target. A session numbers its open
/// requests below it.
const CLICKED_OPEN_REQUEST_ID_START: u64 = 1 << 63;

/// One request an opener worker opens.
#[derive(Debug)]
pub(super) struct ViewerOpenJob {
    /// The number the session gave the request, or for a clicked target one
    /// from [`CLICKED_OPEN_REQUEST_ID_START`] up.
    open_on_viewer_request_id: u64,
    /// The connection the request arrived on, as [`Incoming::Frame`] numbers
    /// it.
    connection_index: u64,
    /// The pane whose program asks, or the clicked pane.
    pane_id: PaneId,
    /// The targets, in order.
    targets: Vec<ViewerOpenTarget>,
    /// How the targets open.
    options: ViewerOpenOptions,
    /// The saved server this terminal is attached to, or `None` for a session
    /// on this machine.
    saved_server_handle: Option<SavedServerHandle>,
    /// The URL scheme the worker adds to `open-url-schemes` before it opens,
    /// after an `Always` answer.
    url_scheme_to_trust: Option<String>,
    /// The real paths the person approved to open although they can run a
    /// program.
    approved_program_paths: Vec<PathBuf>,
    /// The access state and connection the request was accepted under.
    access_ticket: ViewerOpenAccessTicket,
    /// The shared open request slot a request of a pane's program holds.
    active_open_slot: Option<ViewerOpenActiveSlot>,
    /// What the person clicked, or `None` for a request of a pane's program.
    clicked_target: Option<ClickedTarget>,
}

/// The access state and connection a viewer open request was accepted under.
#[derive(Debug, Clone)]
pub(super) struct ViewerOpenAccessTicket {
    /// The state shared by the attach loop, forward worker and opener workers.
    shared_access: Arc<Mutex<ViewerOpenAccessState>>,
    /// The connection the request arrived on.
    connection_index: u64,
    /// The access state revision at acceptance.
    revision: u64,
    /// Whether the request needs the session's permission to act on this
    /// terminal. A clicked target needs none.
    needs_permission: bool,
}

impl ViewerOpenAccessTicket {
    /// Whether the access state still matches this ticket.
    pub(super) fn is_valid(&self) -> bool {
        let access = match self.shared_access.lock() {
            Ok(access) => access,
            Err(poisoned) => poisoned.into_inner(),
        };
        access.connection_index == self.connection_index
            && (!self.needs_permission
                || (access.can_server_act_on_viewer && access.revision == self.revision))
    }
}

/// The access state shared by every pending viewer open request.
#[derive(Debug)]
struct ViewerOpenAccessState {
    /// The connection that owns pending requests.
    connection_index: u64,
    /// Whether the session may act on this terminal.
    can_server_act_on_viewer: bool,
    /// Bumped when the connection, permission, or attachment changes.
    revision: u64,
}

/// One accepted viewer open request. Dropping it frees its shared slot.
#[derive(Debug)]
struct ViewerOpenActiveSlot {
    /// The count of accepted open requests.
    active_open_count: Arc<AtomicUsize>,
}

impl ViewerOpenActiveSlot {
    /// Take one shared slot while fewer than
    /// [`VIEWER_OPEN_REQUEST_LIMIT`] requests are accepted.
    fn try_acquire(active_open_count: &Arc<AtomicUsize>) -> Option<Self> {
        active_open_count
            .fetch_update(
                Ordering::AcqRel,
                Ordering::Acquire,
                |active_open_request_count| {
                    (active_open_request_count < VIEWER_OPEN_REQUEST_LIMIT)
                        .then_some(active_open_request_count + 1)
                },
            )
            .ok()
            .map(|_| ViewerOpenActiveSlot {
                active_open_count: Arc::clone(active_open_count),
            })
    }
}

impl Drop for ViewerOpenActiveSlot {
    fn drop(&mut self) {
        self.active_open_count.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One request that waits before an opener worker takes it.
#[derive(Debug)]
struct WaitingViewerOpen {
    /// The request, as a worker takes it.
    viewer_open_job: ViewerOpenJob,
    /// The loopback ports forwarded before the request opens.
    unforwarded_ports: Vec<u16>,
    /// What the request waits for.
    waiting_step: ViewerOpenWaitingStep,
}

/// What a waiting request waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ViewerOpenWaitingStep {
    /// The person's answer to its question, which asks for `ask_reason`.
    /// Only [`ViewerOpenAskReason::UntrustedUrlScheme`] offers `Always`.
    Asking { ask_reason: ViewerOpenAskReason },
    /// The person's answer to the question that says the targets at
    /// `program_paths` can run a program. A worker saw them; no forward and
    /// no count of recent opens follows `Open`.
    AskingProgram { program_paths: Vec<PathBuf> },
    /// The forward worker's word on its loopback forwards.
    Forwarding,
}

/// The open requests of one attachment: the ones that wait for an answer or
/// for their forwards, and the opener workers, started at the first request
/// that opens.
pub(super) struct ViewerOpenRequests {
    /// Opens the targets of one request.
    open_viewer_targets: ViewerOpenTargetOpener,
    /// The attach loop's incoming queue, where workers send their outcome.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// The folder of this user's `koshi.kdl`, where an `Always` answer adds
    /// its scheme, or `None` when this machine has none.
    config_directory: Option<PathBuf>,
    /// The queue of the opener workers, or `None` before the first job.
    opener_worker_job_sender: Option<mpsc::SyncSender<ViewerOpenJob>>,
    /// The requests that wait, by request number.
    waiting_open_by_request_id: BTreeMap<u64, WaitingViewerOpen>,
    /// The number the next clicked target takes.
    next_clicked_request_id: u64,
    /// The access state shared by pending requests and workers.
    shared_access: Arc<Mutex<ViewerOpenAccessState>>,
    /// The number of accepted open requests, including those that ask, wait
    /// for forwards, queue, or open.
    active_open_count: Arc<AtomicUsize>,
    /// When each of the newest [`UNASKED_OPEN_LIMIT`] targets went on to
    /// open, oldest first.
    recent_open_times: VecDeque<Instant>,
}

impl ViewerOpenRequests {
    /// No waiting request and no worker: `open_viewer_targets` opens each
    /// request, the workers send outcomes to `incoming_sender`, and an
    /// `Always` answer adds its scheme to the `koshi.kdl` in
    /// `config_directory`.
    pub(super) fn new(
        open_viewer_targets: ViewerOpenTargetOpener,
        incoming_sender: mpsc::SyncSender<Incoming>,
        config_directory: Option<PathBuf>,
    ) -> Self {
        ViewerOpenRequests {
            open_viewer_targets,
            incoming_sender,
            config_directory,
            opener_worker_job_sender: None,
            waiting_open_by_request_id: BTreeMap::new(),
            next_clicked_request_id: CLICKED_OPEN_REQUEST_ID_START,
            shared_access: Arc::new(Mutex::new(ViewerOpenAccessState {
                connection_index: u64::MAX,
                can_server_act_on_viewer: false,
                revision: 0,
            })),
            active_open_count: Arc::new(AtomicUsize::new(0)),
            recent_open_times: VecDeque::new(),
        }
    }

    /// The targets that went on to open less than
    /// [`UNASKED_OPEN_WINDOW_DURATION`] before `now`, at most
    /// [`UNASKED_OPEN_LIMIT`].
    fn count_recent_opens(&self, now: Instant) -> usize {
        self.recent_open_times
            .iter()
            .filter(|opened_at| {
                now.saturating_duration_since(**opened_at) < UNASKED_OPEN_WINDOW_DURATION
            })
            .count()
    }

    /// Note that `target_count` targets went on to open at `now`.
    fn note_recent_opens(&mut self, target_count: usize, now: Instant) {
        for _ in 0..target_count.min(UNASKED_OPEN_LIMIT) {
            if self.recent_open_times.len() == UNASKED_OPEN_LIMIT {
                self.recent_open_times.pop_front();
            }
            self.recent_open_times.push_back(now);
        }
    }

    /// Record the session's permission to act on this terminal for
    /// `connection_index`. A revoked permission sends `Denied` to every
    /// waiting request and removes its question. A changed connection drops
    /// every waiting request. Every change invalidates prior tickets.
    pub(super) fn update_viewer_access(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        connection_index: u64,
        can_server_act_on_viewer: bool,
    ) {
        let (has_connection_changed, is_permission_revoked) = {
            let mut access = match self.shared_access.lock() {
                Ok(access) => access,
                Err(poisoned) => poisoned.into_inner(),
            };
            let has_connection_changed = access.connection_index != connection_index;
            let is_permission_revoked =
                access.can_server_act_on_viewer && !can_server_act_on_viewer;
            let has_permission_changed =
                access.can_server_act_on_viewer != can_server_act_on_viewer;
            if has_connection_changed || has_permission_changed {
                access.revision = access.revision.wrapping_add(1);
            }
            access.connection_index = connection_index;
            access.can_server_act_on_viewer = can_server_act_on_viewer;
            (has_connection_changed, is_permission_revoked)
        };
        if has_connection_changed {
            self.drop_waiting_opens(client);
        } else if is_permission_revoked {
            self.deny_waiting_opens(uplink, client);
        }
    }

    /// Send `Denied` for every waiting request and remove its question.
    fn deny_waiting_opens(&mut self, uplink: &mut Uplink, client: &mut Client) {
        let clicked_opens = self
            .waiting_open_by_request_id
            .split_off(&CLICKED_OPEN_REQUEST_ID_START);
        for (open_on_viewer_request_id, waiting_open) in
            std::mem::replace(&mut self.waiting_open_by_request_id, clicked_opens)
        {
            if waiting_open.waiting_step != ViewerOpenWaitingStep::Forwarding {
                client.remove_open_request_notification(open_on_viewer_request_id);
            }
            send_viewer_open_refusal(
                uplink,
                open_on_viewer_request_id,
                get_first_viewer_open_target(&waiting_open.viewer_open_job),
                ViewerOpenRefusal::Denied,
            );
        }
    }

    /// Take the open request `open_on_viewer_request_id` of `targets` with
    /// `options` from a program in `pane_id`, which arrived on the connection
    /// `connection_index` of the attachment to `home`, as the module's steps 1 to 5 state. The request
    /// takes one of [`VIEWER_OPEN_REQUEST_LIMIT`] shared slots and, when it
    /// asks, a question entry ([`Client::post_open_request_notification`]). A refused
    /// request answers [`ViewerOpenRefusal::OpenFailed`].
    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_open_request(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        home: &Home,
        connection_index: u64,
        open_on_viewer_request_id: u64,
        pane_id: PaneId,
        targets: Vec<ViewerOpenTarget>,
        options: ViewerOpenOptions,
    ) {
        let Some(first_target) = targets.first().cloned() else {
            return;
        };
        let can_server_act_on_viewer = uplink.sent_viewer_consent.can_server_act_on_viewer;
        self.update_viewer_access(uplink, client, connection_index, can_server_act_on_viewer);
        if open_on_viewer_request_id >= CLICKED_OPEN_REQUEST_ID_START {
            send_viewer_open_refusal(
                uplink,
                open_on_viewer_request_id,
                first_target,
                ViewerOpenRefusal::OpenFailed,
            );
            return;
        }
        if !can_server_act_on_viewer {
            send_viewer_open_refusal(
                uplink,
                open_on_viewer_request_id,
                first_target,
                ViewerOpenRefusal::Denied,
            );
            return;
        }
        let saved_server_handle = match home {
            Home::Local { .. } => None,
            Home::Remote {
                saved_server_handle,
            } => Some(saved_server_handle.clone()),
        };
        let server_reference = saved_server_handle
            .as_ref()
            .map(SavedServerHandle::refresh_server_reference);
        let open_situation = ViewerOpenSituation {
            pane_id,
            server_reference: server_reference.as_deref(),
            open_url_schemes: &client.get_client_config().open_url_schemes,
            is_port_forwarded: &|port| uplink.find_localhost_port(port).is_some(),
            recent_open_count: self.count_recent_opens(Instant::now()),
            clicked_target: None,
        };
        let viewer_open_plan = match build_viewer_open_plan(&open_situation, &targets, &options) {
            Ok(viewer_open_plan) => viewer_open_plan,
            Err(outcome) => {
                uplink.send_request(IpcRequestKind::OpenOnViewerAnswer {
                    open_on_viewer_request_id,
                    outcome,
                });
                return;
            }
        };
        let ViewerOpenPlan {
            open_question,
            unforwarded_ports,
        } = viewer_open_plan;
        let Some(active_open_slot) = ViewerOpenActiveSlot::try_acquire(&self.active_open_count)
        else {
            send_viewer_open_refusal(
                uplink,
                open_on_viewer_request_id,
                first_target,
                ViewerOpenRefusal::OpenFailed,
            );
            return;
        };
        let access_ticket = self.build_access_ticket(true);
        let viewer_open_job = ViewerOpenJob {
            open_on_viewer_request_id,
            connection_index,
            pane_id,
            targets,
            options,
            saved_server_handle,
            url_scheme_to_trust: None,
            approved_program_paths: Vec::new(),
            access_ticket,
            active_open_slot: Some(active_open_slot),
            clicked_target: None,
        };
        self.ask_or_continue(
            uplink,
            client,
            viewer_open_job,
            open_question,
            unforwarded_ports,
        );
    }

    /// An access ticket of the connection and the access state as they stand.
    fn build_access_ticket(&self, needs_permission: bool) -> ViewerOpenAccessTicket {
        let access = match self.shared_access.lock() {
            Ok(access) => access,
            Err(poisoned) => poisoned.into_inner(),
        };
        ViewerOpenAccessTicket {
            shared_access: Arc::clone(&self.shared_access),
            connection_index: access.connection_index,
            revision: access.revision,
            needs_permission,
        }
    }

    /// Open `clicked_target`, which the person clicked on the connection
    /// `connection_index` of the attachment to the saved server
    /// `saved_server_handle` follows, as the module's steps 2 to 5 state. It
    /// takes the place of the clicked target that waits.
    pub(super) fn open_clicked_target(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        saved_server_handle: &SavedServerHandle,
        connection_index: u64,
        clicked_target: ClickedTarget,
    ) {
        let can_server_act_on_viewer = uplink.sent_viewer_consent.can_server_act_on_viewer;
        self.update_viewer_access(uplink, client, connection_index, can_server_act_on_viewer);
        for (waiting_request_id, _) in self
            .waiting_open_by_request_id
            .split_off(&CLICKED_OPEN_REQUEST_ID_START)
        {
            client.remove_open_request_notification(waiting_request_id);
        }
        let open_situation = ViewerOpenSituation {
            pane_id: clicked_target.pane_id,
            server_reference: Some(&clicked_target.facts.server_reference),
            open_url_schemes: &client.get_client_config().open_url_schemes,
            is_port_forwarded: &|port| uplink.find_localhost_port(port).is_some(),
            recent_open_count: self.count_recent_opens(Instant::now()),
            clicked_target: Some(&clicked_target.facts),
        };
        let targets = vec![clicked_target.open_target.clone()];
        let options = ViewerOpenOptions::default();
        let ViewerOpenPlan {
            open_question,
            unforwarded_ports,
        } = match build_viewer_open_plan(&open_situation, &targets, &options) {
            Ok(viewer_open_plan) => viewer_open_plan,
            Err(ViewerOpenOutcome::Refused { refusal, .. }) => {
                post_clicked_failure(
                    client,
                    &format_clicked_failure_text(&clicked_target, &refusal),
                );
                return;
            }
            Err(ViewerOpenOutcome::Opened) => return,
        };
        let open_on_viewer_request_id = self.next_clicked_request_id;
        self.next_clicked_request_id += 1;
        let viewer_open_job = ViewerOpenJob {
            open_on_viewer_request_id,
            connection_index,
            pane_id: clicked_target.pane_id,
            targets,
            options,
            saved_server_handle: Some(saved_server_handle.clone()),
            url_scheme_to_trust: None,
            approved_program_paths: Vec::new(),
            access_ticket: self.build_access_ticket(false),
            active_open_slot: None,
            clicked_target: Some(clicked_target),
        };
        self.ask_or_continue(
            uplink,
            client,
            viewer_open_job,
            open_question,
            unforwarded_ports,
        );
    }

    /// Post `open_question` for `viewer_open_job` and hold it for the answer, or
    /// with no question let it go on.
    fn ask_or_continue(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        viewer_open_job: ViewerOpenJob,
        open_question: Option<ViewerOpenQuestion>,
        unforwarded_ports: Vec<u16>,
    ) {
        let Some(open_question) = open_question else {
            self.continue_open(uplink, client, viewer_open_job, unforwarded_ports);
            return;
        };
        self.post_open_question(
            uplink,
            client,
            viewer_open_job,
            &open_question.question_text,
            unforwarded_ports,
            ViewerOpenWaitingStep::Asking {
                ask_reason: open_question.ask_reason,
            },
        );
    }

    /// Post `question_text` and hold `viewer_open_job` in `waiting_step`. Only
    /// an `Asking` step for an untrusted scheme offers `Always`. A request of a
    /// pane's program that finds no room for the question is refused with
    /// [`ViewerOpenRefusal::QuestionLimitReached`], and one whose question one
    /// notification does not hold whole with
    /// [`ViewerOpenRefusal::QuestionTooLong`].
    fn post_open_question(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        viewer_open_job: ViewerOpenJob,
        question_text: &str,
        unforwarded_ports: Vec<u16>,
        waiting_step: ViewerOpenWaitingStep,
    ) {
        let open_on_viewer_request_id = viewer_open_job.open_on_viewer_request_id;
        let has_always = matches!(
            waiting_step,
            ViewerOpenWaitingStep::Asking {
                ask_reason: ViewerOpenAskReason::UntrustedUrlScheme(_)
            }
        );
        let is_question_posted = client.post_open_request_notification(
            question_text,
            open_on_viewer_request_id,
            has_always,
            SystemTime::now(),
        );
        if !is_question_posted {
            // A click's notice that koshi could not ask already stands.
            if viewer_open_job.clicked_target.is_none() {
                let refusal = if is_whole_notification_text(question_text) {
                    ViewerOpenRefusal::QuestionLimitReached
                } else {
                    ViewerOpenRefusal::QuestionTooLong
                };
                refuse_viewer_open_job(uplink, client, &viewer_open_job, refusal);
            }
            return;
        }
        self.waiting_open_by_request_id.insert(
            open_on_viewer_request_id,
            WaitingViewerOpen {
                viewer_open_job,
                unforwarded_ports,
                waiting_step,
            },
        );
    }

    /// Apply the answers `client` queued since the last call, oldest first
    /// ([`Client::take_viewer_open_answers`]): `Open` lets the request go on,
    /// `AlwaysOpen` also has the worker add the trusted scheme to
    /// `open-url-schemes`, and `Deny` answers
    /// [`ViewerOpenRefusal::DeclinedByViewer`]. An answer to a request that
    /// does not ask changes nothing.
    pub(super) fn apply_viewer_open_answers(&mut self, uplink: &mut Uplink, client: &mut Client) {
        for (open_on_viewer_request_id, viewer_open_answer) in client.take_viewer_open_answers() {
            let is_asking = self
                .waiting_open_by_request_id
                .get(&open_on_viewer_request_id)
                .is_some_and(|waiting_open| {
                    waiting_open.waiting_step != ViewerOpenWaitingStep::Forwarding
                });
            if !is_asking {
                continue;
            }
            let Some(mut waiting_open) = self
                .waiting_open_by_request_id
                .remove(&open_on_viewer_request_id)
            else {
                continue;
            };
            if viewer_open_answer == ViewerOpenAnswer::Deny {
                refuse_viewer_open_job(
                    uplink,
                    client,
                    &waiting_open.viewer_open_job,
                    ViewerOpenRefusal::DeclinedByViewer,
                );
                continue;
            }
            match waiting_open.waiting_step {
                ViewerOpenWaitingStep::AskingProgram { program_paths } => {
                    waiting_open.viewer_open_job.approved_program_paths = program_paths;
                    self.send_to_opener_worker(uplink, client, waiting_open.viewer_open_job);
                }
                ViewerOpenWaitingStep::Asking { ask_reason } => {
                    if let (
                        ViewerOpenAnswer::AlwaysOpen,
                        ViewerOpenAskReason::UntrustedUrlScheme(url_scheme),
                    ) = (viewer_open_answer, ask_reason)
                    {
                        waiting_open.viewer_open_job.url_scheme_to_trust = Some(url_scheme);
                    }
                    self.continue_open(
                        uplink,
                        client,
                        waiting_open.viewer_open_job,
                        waiting_open.unforwarded_ports,
                    );
                }
                ViewerOpenWaitingStep::Forwarding => {}
            }
        }
    }

    /// Open each request whose question asks only to forward loopback ports
    /// ([`ViewerOpenAskReason::UnforwardedPorts`]) once `is_port_forwarded`
    /// gives `true` for each of those ports: its question goes, and the
    /// request goes on as after `Open`.
    ///
    /// Example: `koshi open http://localhost:5173` waits on its question, and
    /// the automatic forward of port `5173` starts: the question goes, and the
    /// link opens.
    pub(super) fn open_requests_of_forwarded_ports(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        is_port_forwarded: impl Fn(u16) -> bool,
    ) {
        let forwarded_request_ids: Vec<u64> = self
            .waiting_open_by_request_id
            .iter()
            .filter(|(_, waiting_open)| {
                waiting_open.waiting_step
                    == ViewerOpenWaitingStep::Asking {
                        ask_reason: ViewerOpenAskReason::UnforwardedPorts,
                    }
                    && waiting_open
                        .unforwarded_ports
                        .iter()
                        .all(|port| is_port_forwarded(*port))
            })
            .map(|(open_on_viewer_request_id, _)| *open_on_viewer_request_id)
            .collect();
        for open_on_viewer_request_id in forwarded_request_ids {
            let Some(waiting_open) = self
                .waiting_open_by_request_id
                .remove(&open_on_viewer_request_id)
            else {
                continue;
            };
            client.remove_open_request_notification(open_on_viewer_request_id);
            self.continue_open(uplink, client, waiting_open.viewer_open_job, Vec::new());
        }
    }

    /// Ask the person about `programs`, which an opener worker found in
    /// `viewer_open_job` and did not open. A request of another connection, and
    /// a clicked target that a newer click replaced, are dropped. A request
    /// whose access ticket is no longer valid is refused with
    /// [`ViewerOpenRefusal::Denied`].
    pub(super) fn ask_about_programs(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        current_connection_index: u64,
        mut viewer_open_job: ViewerOpenJob,
        programs: Vec<ProgramTarget>,
    ) {
        let open_on_viewer_request_id = viewer_open_job.open_on_viewer_request_id;
        let is_replaced_click = viewer_open_job.clicked_target.is_some()
            && open_on_viewer_request_id + 1 != self.next_clicked_request_id;
        if viewer_open_job.connection_index != current_connection_index || is_replaced_click {
            return;
        }
        if !viewer_open_job.access_ticket.is_valid() {
            refuse_viewer_open_job(uplink, client, &viewer_open_job, ViewerOpenRefusal::Denied);
            return;
        }
        let server_reference = viewer_open_job
            .saved_server_handle
            .as_ref()
            .map(SavedServerHandle::refresh_server_reference);
        let question_text = format_program_question_text(
            viewer_open_job.pane_id,
            server_reference.as_deref(),
            viewer_open_job
                .clicked_target
                .as_ref()
                .map(|clicked_target| &clicked_target.facts),
            &programs,
        );
        // The worker that ran added the scheme.
        viewer_open_job.url_scheme_to_trust = None;
        let program_paths = programs
            .into_iter()
            .map(|program| program.real_path)
            .collect();
        self.post_open_question(
            uplink,
            client,
            viewer_open_job,
            &question_text,
            Vec::new(),
            ViewerOpenWaitingStep::AskingProgram { program_paths },
        );
    }

    /// Take the forward worker's word on the loopback forwards of the request
    /// `open_on_viewer_request_id`:
    /// with no `forward_refusal_message` and `is_access_denied` false the
    /// request goes to an opener worker, with `is_access_denied` true or an
    /// invalid access ticket it is refused with [`ViewerOpenRefusal::Denied`],
    /// and with a `forward_refusal_message` it is refused with
    /// [`ViewerOpenRefusal::ForwardUnavailable`] and the message posts as a
    /// `Warning` on `client`. A word about a request that does not wait for
    /// its forwards changes nothing.
    pub(super) fn note_open_forwards_settled(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        open_on_viewer_request_id: u64,
        forward_refusal_message: Option<String>,
        is_access_denied: bool,
    ) {
        let is_forwarding = self
            .waiting_open_by_request_id
            .get(&open_on_viewer_request_id)
            .is_some_and(|waiting_open| {
                waiting_open.waiting_step == ViewerOpenWaitingStep::Forwarding
            });
        if !is_forwarding {
            return;
        }
        let Some(waiting_open) = self
            .waiting_open_by_request_id
            .remove(&open_on_viewer_request_id)
        else {
            return;
        };
        if is_access_denied || !waiting_open.viewer_open_job.access_ticket.is_valid() {
            refuse_viewer_open_job(
                uplink,
                client,
                &waiting_open.viewer_open_job,
                ViewerOpenRefusal::Denied,
            );
            return;
        }
        if let Some(forward_refusal_message) = forward_refusal_message {
            client.post_core_notification(
                NotificationSeverity::Warning,
                &forward_refusal_message,
                NonZeroU32::MIN,
                SystemTime::now(),
            );
            // A click's line that says why is the one just posted.
            if waiting_open.viewer_open_job.clicked_target.is_none() {
                refuse_viewer_open_job(
                    uplink,
                    client,
                    &waiting_open.viewer_open_job,
                    ViewerOpenRefusal::ForwardUnavailable,
                );
            }
            return;
        }
        self.queue_viewer_open_job(uplink, client, waiting_open.viewer_open_job);
    }

    /// Drop the waiting request `open_on_viewer_request_id` and its question,
    /// and send nothing: the program that made it ended. Nothing opens. A
    /// request that does not wait changes nothing.
    pub(super) fn withdraw_open_request(
        &mut self,
        client: &mut Client,
        open_on_viewer_request_id: u64,
    ) {
        if self
            .waiting_open_by_request_id
            .remove(&open_on_viewer_request_id)
            .is_some()
        {
            client.remove_open_request_notification(open_on_viewer_request_id);
        }
    }

    /// Withdraw every request that `waiting_viewer_requests`, the requests
    /// that wait in the session, does not name.
    pub(super) fn withdraw_unlisted_open_requests(
        &mut self,
        client: &mut Client,
        waiting_viewer_requests: &[ViewerRequest],
    ) {
        let held_request_ids: Vec<u64> = self
            .waiting_open_by_request_id
            .range(..CLICKED_OPEN_REQUEST_ID_START)
            .map(|(request_id, _)| *request_id)
            .collect();
        for open_on_viewer_request_id in held_request_ids {
            let viewer_request = ViewerRequest::OpenOnViewer {
                open_on_viewer_request_id,
            };
            if !waiting_viewer_requests.contains(&viewer_request) {
                self.withdraw_open_request(client, open_on_viewer_request_id);
            }
        }
    }

    /// Drop every waiting request, the question entry of each one that asks,
    /// and every pending access ticket:
    /// their connection ended.
    pub(super) fn drop_waiting_opens(&mut self, client: &mut Client) {
        {
            let mut access = match self.shared_access.lock() {
                Ok(access) => access,
                Err(poisoned) => poisoned.into_inner(),
            };
            access.revision = access.revision.wrapping_add(1);
        }
        for (open_on_viewer_request_id, waiting_open) in
            std::mem::take(&mut self.waiting_open_by_request_id)
        {
            if waiting_open.waiting_step != ViewerOpenWaitingStep::Forwarding {
                client.remove_open_request_notification(open_on_viewer_request_id);
            }
        }
    }

    /// Count the targets of `viewer_open_job` as opened now, forward
    /// `unforwarded_ports` first when there are any, then hand the job to an
    /// opener worker. A terminal with no server
    /// address, or whose forward worker cannot start, refuses the request
    /// with [`ViewerOpenRefusal::ForwardUnavailable`]. A request whose access
    /// ticket is no longer valid is refused with [`ViewerOpenRefusal::Denied`].
    fn continue_open(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        viewer_open_job: ViewerOpenJob,
        unforwarded_ports: Vec<u16>,
    ) {
        if !viewer_open_job.access_ticket.is_valid() {
            refuse_viewer_open_job(uplink, client, &viewer_open_job, ViewerOpenRefusal::Denied);
            return;
        }
        self.note_recent_opens(viewer_open_job.targets.len(), Instant::now());
        if unforwarded_ports.is_empty() {
            self.queue_viewer_open_job(uplink, client, viewer_open_job);
            return;
        }
        let open_on_viewer_request_id = viewer_open_job.open_on_viewer_request_id;
        let can_forward =
            viewer_open_job
                .saved_server_handle
                .as_ref()
                .is_some_and(|saved_server_handle| {
                    uplink.ensure_forward_worker(saved_server_handle).is_ok()
                });
        if !can_forward {
            refuse_viewer_open_job(
                uplink,
                client,
                &viewer_open_job,
                ViewerOpenRefusal::ForwardUnavailable,
            );
            return;
        }
        uplink.queue_forward_job(ForwardWorkerJob::StartOpenForwards {
            open_on_viewer_request_id,
            connection_index: viewer_open_job.connection_index,
            ports: unforwarded_ports.clone(),
            access_ticket: viewer_open_job.access_ticket.clone(),
        });
        self.waiting_open_by_request_id.insert(
            open_on_viewer_request_id,
            WaitingViewerOpen {
                viewer_open_job,
                unforwarded_ports,
                waiting_step: ViewerOpenWaitingStep::Forwarding,
            },
        );
    }

    /// Give each loopback URL of `viewer_open_job` the port this terminal
    /// forwards it on, and hand the job to an opener worker
    /// ([`Self::send_to_opener_worker`]).
    fn queue_viewer_open_job(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        mut viewer_open_job: ViewerOpenJob,
    ) {
        if viewer_open_job.saved_server_handle.is_some() {
            for target in &mut viewer_open_job.targets {
                move_loopback_url_port(target, |port| uplink.find_localhost_port(port));
            }
        }
        self.send_to_opener_worker(uplink, client, viewer_open_job);
    }

    /// Hand `viewer_open_job` to an opener worker, starting the workers at the
    /// first job. A full queue refuses the request with
    /// [`ViewerOpenRefusal::OpenFailed`]. A request whose access ticket is no
    /// longer valid is refused with [`ViewerOpenRefusal::Denied`].
    fn send_to_opener_worker(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        viewer_open_job: ViewerOpenJob,
    ) {
        if !viewer_open_job.access_ticket.is_valid() {
            refuse_viewer_open_job(uplink, client, &viewer_open_job, ViewerOpenRefusal::Denied);
            return;
        }
        let open_viewer_targets = self.open_viewer_targets;
        let incoming_sender = &self.incoming_sender;
        let config_directory = &self.config_directory;
        let opener_worker_job_sender = self.opener_worker_job_sender.get_or_insert_with(|| {
            start_viewer_open_workers(open_viewer_targets, incoming_sender, config_directory)
        });
        if let Err(
            mpsc::TrySendError::Full(viewer_open_job)
            | mpsc::TrySendError::Disconnected(viewer_open_job),
        ) = opener_worker_job_sender.try_send(viewer_open_job)
        {
            tracing::warn!("the viewer opener queue refused a job");
            refuse_viewer_open_job(
                uplink,
                client,
                &viewer_open_job,
                ViewerOpenRefusal::OpenFailed,
            );
        }
    }
}

/// Give a loopback URL `target` the `localhost` port that
/// `find_localhost_port` names for its port, when that is another number.
/// Every other target, and a URL whose port is not forwarded, stays.
fn move_loopback_url_port(
    target: &mut ViewerOpenTarget,
    find_localhost_port: impl Fn(u16) -> Option<u16>,
) {
    let ViewerOpenTarget::Url { url } = target else {
        return;
    };
    let Some(port) = find_loopback_url_port(url) else {
        return;
    };
    let moved_url = find_localhost_port(port)
        .filter(|&localhost_port| localhost_port != port)
        .and_then(|localhost_port| replace_loopback_url_port(url, localhost_port));
    if let Some(moved_url) = moved_url {
        *url = moved_url;
    }
}

/// Post `trust_failure_detail` on `client` as a `Warning` `open-url-schemes was
/// not saved: <detail>`, when the worker could not add a trusted scheme.
pub(super) fn post_trust_failure(client: &mut Client, trust_failure_detail: Option<&str>) {
    if let Some(trust_failure_detail) = trust_failure_detail {
        client.post_core_notification(
            NotificationSeverity::Warning,
            &format!("open-url-schemes was not saved: {trust_failure_detail}."),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }
}

/// Start [`VIEWER_OPEN_WORKER_THREAD_COUNT`] opener workers over one queue
/// of [`VIEWER_OPEN_QUEUED_REQUEST_LIMIT`] jobs, and return the queue. For each
/// job, a worker adds its trusted scheme to `open-url-schemes` in the
/// `koshi.kdl` of `config_directory` first
/// ([`koshi_link::config::add_open_url_scheme_to_config`]), then opens the
/// targets with `open_viewer_targets`. A trusted scheme that cannot be added
/// does not stop the open. Targets that need the person's approval as programs
/// go back in [`Incoming::ViewerOpenNeedsProgramConsent`] with the job.
/// Otherwise it sends [`Incoming::ViewerOpenFinished`] on
/// `incoming_sender` for a request of a pane's program, and
/// [`Incoming::ClickedOpenFinished`] for a clicked target.
fn start_viewer_open_workers(
    open_viewer_targets: ViewerOpenTargetOpener,
    incoming_sender: &mpsc::SyncSender<Incoming>,
    config_directory: &Option<PathBuf>,
) -> mpsc::SyncSender<ViewerOpenJob> {
    let (opener_worker_job_sender, opener_worker_job_receiver) =
        mpsc::sync_channel::<ViewerOpenJob>(VIEWER_OPEN_QUEUED_REQUEST_LIMIT);
    let shared_job_receiver = Arc::new(Mutex::new(opener_worker_job_receiver));
    for worker_index in 0..VIEWER_OPEN_WORKER_THREAD_COUNT {
        let job_receiver = Arc::clone(&shared_job_receiver);
        let incoming_sender = incoming_sender.clone();
        let config_directory = config_directory.clone();
        let spawn_result = thread::Builder::new()
            .name(format!("koshi-viewer-opener-{worker_index}"))
            .spawn(move || loop {
                let received_job = {
                    let job_receiver = match job_receiver.lock() {
                        Ok(job_receiver) => job_receiver,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    job_receiver.recv()
                };
                let Ok(viewer_open_job) = received_job else {
                    break;
                };
                let mut trust_failure_detail = None;
                let attempt = if !viewer_open_job.access_ticket.is_valid() {
                    ViewerOpenAttempt::Finished(denied_viewer_open_outcome(&viewer_open_job))
                } else {
                    trust_failure_detail =
                        viewer_open_job
                            .url_scheme_to_trust
                            .as_deref()
                            .and_then(|url_scheme| {
                                add_url_scheme_to_trust(config_directory.as_deref(), url_scheme)
                            });
                    if viewer_open_job.access_ticket.is_valid() {
                        open_viewer_targets(
                            &viewer_open_job.targets,
                            &viewer_open_job.options,
                            viewer_open_job.saved_server_handle.as_ref(),
                            &viewer_open_job.approved_program_paths,
                        )
                    } else {
                        ViewerOpenAttempt::Finished(denied_viewer_open_outcome(&viewer_open_job))
                    }
                };
                let outcome = match attempt {
                    ViewerOpenAttempt::Finished(outcome) => outcome,
                    ViewerOpenAttempt::NeedsProgramConsent(programs) => {
                        let _ = incoming_sender.send(Incoming::ViewerOpenNeedsProgramConsent {
                            viewer_open_job: Box::new(viewer_open_job),
                            programs,
                            trust_failure_detail,
                        });
                        continue;
                    }
                };
                let _ = incoming_sender.send(match &viewer_open_job.clicked_target {
                    None => Incoming::ViewerOpenFinished {
                        connection_index: viewer_open_job.connection_index,
                        open_on_viewer_request_id: viewer_open_job.open_on_viewer_request_id,
                        outcome,
                        trust_failure_detail,
                    },
                    Some(clicked_target) => Incoming::ClickedOpenFinished {
                        failure_text: match outcome {
                            ViewerOpenOutcome::Opened => None,
                            ViewerOpenOutcome::Refused { refusal, .. } => {
                                Some(format_clicked_failure_text(clicked_target, &refusal))
                            }
                        },
                        trust_failure_detail,
                    },
                });
                drop(viewer_open_job.active_open_slot);
            });
        if let Err(spawn_error) = spawn_result {
            tracing::warn!(%spawn_error, "could not start a viewer opener worker thread");
        }
    }
    opener_worker_job_sender
}

/// Add `url_scheme` to `open-url-schemes` in the `koshi.kdl` of
/// `config_directory`, and return the failure text, or `None` once it is
/// there. No `config_directory` gives `this machine has no config folder`.
fn add_url_scheme_to_trust(config_directory: Option<&Path>, url_scheme: &str) -> Option<String> {
    let Some(config_directory) = config_directory else {
        return Some("this machine has no config folder".to_string());
    };
    koshi_link::config::add_open_url_scheme_to_config(config_directory, url_scheme)
        .err()
        .map(|config_error| config_error.to_string())
}

/// The first target of `viewer_open_job`, which an open request always has.
fn get_first_viewer_open_target(viewer_open_job: &ViewerOpenJob) -> ViewerOpenTarget {
    viewer_open_job.targets[0].clone()
}

/// The refusal of `viewer_open_job` for an invalid access ticket.
fn denied_viewer_open_outcome(viewer_open_job: &ViewerOpenJob) -> ViewerOpenOutcome {
    ViewerOpenOutcome::Refused {
        failed_target: get_first_viewer_open_target(viewer_open_job),
        refusal: ViewerOpenRefusal::Denied,
    }
}

/// Refuse `viewer_open_job` with `refusal`: the session hears it for a request
/// of a pane's program. For a clicked target, why it did not open posts on
/// `client`, and nothing posts for [`ViewerOpenRefusal::DeclinedByViewer`].
fn refuse_viewer_open_job(
    uplink: &mut Uplink,
    client: &mut Client,
    viewer_open_job: &ViewerOpenJob,
    refusal: ViewerOpenRefusal,
) {
    let Some(clicked_target) = &viewer_open_job.clicked_target else {
        send_viewer_open_refusal(
            uplink,
            viewer_open_job.open_on_viewer_request_id,
            get_first_viewer_open_target(viewer_open_job),
            refusal,
        );
        return;
    };
    if refusal == ViewerOpenRefusal::DeclinedByViewer {
        return;
    }
    post_clicked_failure(
        client,
        &format_clicked_failure_text(clicked_target, &refusal),
    );
}

/// Answer the request `open_on_viewer_request_id` with `refusal` for
/// `failed_target`.
fn send_viewer_open_refusal(
    uplink: &mut Uplink,
    open_on_viewer_request_id: u64,
    failed_target: ViewerOpenTarget,
    refusal: ViewerOpenRefusal,
) {
    uplink.send_request(IpcRequestKind::OpenOnViewerAnswer {
        open_on_viewer_request_id,
        outcome: ViewerOpenOutcome::Refused {
            failed_target,
            refusal,
        },
    });
}

#[cfg(test)]
impl ViewerOpenAccessTicket {
    /// An access ticket over an access state with permission off.
    pub(super) fn build_denied_for_test(connection_index: u64) -> Self {
        let revision = 1;
        ViewerOpenAccessTicket {
            shared_access: Arc::new(Mutex::new(ViewerOpenAccessState {
                connection_index,
                can_server_act_on_viewer: false,
                revision,
            })),
            connection_index,
            revision,
            needs_permission: true,
        }
    }
}

#[cfg(test)]
mod tests;
