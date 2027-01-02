//! Tests for the open requests a pane sends this terminal: the opener workers,
//! the question, the answers, the loopback forwards and a new connection.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use koshi_core::notification::{fit_notification_text, NotificationSeverity, NotificationSubject};
use koshi_ipc::protocol::IpcRequest;
use koshi_ipc::transfer::OsFamily;

use super::*;
use crate::attach::pane_link_click::ClickedTarget;
use crate::attach::tests::{build_remote_home, build_test_server_handle, build_test_uplink};
use crate::attach::{build_incoming_channel, INITIAL_CONNECTION_INDEX};
use crate::notification_center::tests::fill_with_questions;
use crate::tests::build_test_client;
#[cfg(unix)]
use crate::viewer_opener::ProgramTarget;
use crate::viewer_opener::{ClickedTargetFacts, ViewerOpenAttempt};

static VIEWER_OPEN_WORKERS_STARTED_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static VIEWER_OPEN_WORKERS_RELEASED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static REVOKED_VIEWER_OPEN_CALL_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static VIEWER_OPEN_LOCK_TEST_OPENER_ENTERED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static VIEWER_OPEN_LOCK_TEST_OPENER_RELEASED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn counting_viewer_open_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    REVOKED_VIEWER_OPEN_CALL_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

fn build_active_open_slot_for_test() -> ViewerOpenActiveSlot {
    let active_open_count = Arc::new(AtomicUsize::new(0));
    ViewerOpenActiveSlot::try_acquire(&active_open_count).expect("one free open request slot")
}

fn build_valid_access_ticket() -> ViewerOpenAccessTicket {
    let viewer_open_access_state = ViewerOpenAccessState {
        connection_index: INITIAL_CONNECTION_INDEX,
        can_server_act_on_viewer: true,
        revision: 1,
    };
    ViewerOpenAccessTicket {
        shared_access: Arc::new(Mutex::new(viewer_open_access_state)),
        connection_index: INITIAL_CONNECTION_INDEX,
        revision: 1,
        needs_permission: true,
    }
}

fn capture_access_ticket(viewer_open_requests: &ViewerOpenRequests) -> ViewerOpenAccessTicket {
    let access = match viewer_open_requests.shared_access.lock() {
        Ok(access) => access,
        Err(poisoned) => poisoned.into_inner(),
    };
    ViewerOpenAccessTicket {
        shared_access: Arc::clone(&viewer_open_requests.shared_access),
        connection_index: access.connection_index,
        revision: access.revision,
        needs_permission: true,
    }
}

fn blocking_viewer_open_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    VIEWER_OPEN_WORKERS_STARTED_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    while !VIEWER_OPEN_WORKERS_RELEASED.load(std::sync::atomic::Ordering::SeqCst) {
        thread::yield_now();
    }
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

fn blocking_lock_test_viewer_open_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    VIEWER_OPEN_LOCK_TEST_OPENER_ENTERED.store(true, std::sync::atomic::Ordering::SeqCst);
    while !VIEWER_OPEN_LOCK_TEST_OPENER_RELEASED.load(std::sync::atomic::Ordering::SeqCst) {
        thread::yield_now();
    }
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

struct ViewerOpenWorkersReleaseGuard;

impl Drop for ViewerOpenWorkersReleaseGuard {
    fn drop(&mut self) {
        VIEWER_OPEN_WORKERS_RELEASED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

struct ViewerOpenLockTestReleaseGuard;

impl Drop for ViewerOpenLockTestReleaseGuard {
    fn drop(&mut self) {
        VIEWER_OPEN_LOCK_TEST_OPENER_RELEASED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn a_full_viewer_open_queue_refuses_the_next_request_as_open_failed() {
    VIEWER_OPEN_WORKERS_STARTED_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
    VIEWER_OPEN_WORKERS_RELEASED.store(false, std::sync::atomic::Ordering::SeqCst);
    let release_guard = ViewerOpenWorkersReleaseGuard;
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let request_sender =
        start_viewer_open_workers(blocking_viewer_open_targets, &incoming_sender, &None);
    let build_job = |open_on_viewer_request_id| ViewerOpenJob {
        open_on_viewer_request_id,
        connection_index: INITIAL_CONNECTION_INDEX,
        pane_id: PaneId::new(),
        targets: Vec::new(),
        options: ViewerOpenOptions::default(),
        saved_server_handle: None,
        url_scheme_to_trust: None,
        approved_program_paths: Vec::new(),
        access_ticket: build_valid_access_ticket(),
        active_open_slot: Some(build_active_open_slot_for_test()),
        clicked_target: None,
    };
    for open_on_viewer_request_id in 0..4 {
        request_sender
            .try_send(build_job(open_on_viewer_request_id))
            .expect("each blocking worker accepts one job");
    }
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while VIEWER_OPEN_WORKERS_STARTED_COUNT.load(std::sync::atomic::Ordering::SeqCst) < 4 {
        assert!(
            Instant::now() < start_deadline,
            "all workers enter the opener"
        );
        thread::yield_now();
    }
    for open_on_viewer_request_id in 4..20 {
        request_sender
            .try_send(build_job(open_on_viewer_request_id))
            .expect("the queue accepts a job before it is full");
    }
    match request_sender.try_send(build_job(20)) {
        Err(mpsc::TrySendError::Full(refused_job)) => {
            assert_eq!(refused_job.open_on_viewer_request_id, 20);
        }
        _ => panic!("a full viewer open queue refuses the job"),
    }

    drop(release_guard);
    drop(request_sender);
    let mut completed_request_ids = Vec::new();
    for _ in 0..20 {
        let incoming = incoming_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("each accepted job finishes");
        match incoming {
            Incoming::ViewerOpenFinished {
                open_on_viewer_request_id,
                outcome,
                ..
            } => {
                assert_eq!(outcome, ViewerOpenOutcome::Opened);
                completed_request_ids.push(open_on_viewer_request_id);
            }
            _ => panic!("a viewer opener worker sends only its answer"),
        }
    }
    completed_request_ids.sort_unstable();
    assert_eq!(completed_request_ids, (0..20).collect::<Vec<_>>());
}

/// Opens nothing and answers `Opened`.
fn opened_viewer_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
}

/// The pane whose label reads `pane …a1b2`.
fn build_asking_pane_id() -> PaneId {
    PaneId::from_uuid(uuid::Uuid::from_u128(0xa1b2))
}

/// The open requests of one attachment to the session `work`, with the
/// requests its uplink sent and the outcomes its workers sent.
struct TestViewerOpen {
    viewer_open_requests: ViewerOpenRequests,
    uplink: Uplink,
    client: Client,
    request_receiver: mpsc::Receiver<IpcRequest>,
    incoming_receiver: mpsc::Receiver<Incoming>,
}

impl TestViewerOpen {
    /// An attachment whose server may act on this terminal, and whose
    /// `Always` answers write the `koshi.kdl` of `config_directory`.
    fn new(config_directory: Option<PathBuf>) -> Self {
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        uplink.session_name = "work".to_string();
        uplink.sent_viewer_consent.can_server_act_on_viewer = true;
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        TestViewerOpen {
            viewer_open_requests: ViewerOpenRequests::new(
                opened_viewer_targets,
                incoming_sender,
                config_directory,
            ),
            uplink,
            client: build_test_client(),
            request_receiver,
            incoming_receiver,
        }
    }

    /// Take the request `open_on_viewer_request_id` of `targets` from the
    /// attachment to `home`.
    fn take_open_request(
        &mut self,
        home: &Home,
        open_on_viewer_request_id: u64,
        targets: Vec<ViewerOpenTarget>,
    ) {
        self.viewer_open_requests.take_open_request(
            &mut self.uplink,
            &mut self.client,
            home,
            INITIAL_CONNECTION_INDEX,
            open_on_viewer_request_id,
            build_asking_pane_id(),
            targets,
            ViewerOpenOptions::default(),
        );
    }

    /// Queue `viewer_open_answer` for the request `open_on_viewer_request_id`
    /// and apply it.
    fn answer(&mut self, open_on_viewer_request_id: u64, viewer_open_answer: ViewerOpenAnswer) {
        self.client
            .queued_viewer_open_answers
            .push((open_on_viewer_request_id, viewer_open_answer));
        self.viewer_open_requests
            .apply_viewer_open_answers(&mut self.uplink, &mut self.client);
    }

    /// Every request kind the uplink sent since the last call, oldest first.
    fn take_sent_request_kinds(&self) -> Vec<IpcRequestKind> {
        self.request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect()
    }

    /// The severity, text and subject of every history entry, oldest first.
    fn list_entries(&self) -> Vec<(NotificationSeverity, String, Option<NotificationSubject>)> {
        self.client
            .notification_history
            .list_merged_entries()
            .map(|merged_entry| {
                (
                    merged_entry.severity,
                    merged_entry.text.clone(),
                    merged_entry.subject.clone(),
                )
            })
            .collect()
    }

    /// The next outcome a worker sent: request number, outcome and trust
    /// failure text.
    fn receive_finished_open(&self) -> (u64, ViewerOpenOutcome, Option<String>) {
        match self
            .incoming_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("a worker finishes the request")
        {
            Incoming::ViewerOpenFinished {
                connection_index,
                open_on_viewer_request_id,
                outcome,
                trust_failure_detail,
            } => {
                assert_eq!(connection_index, INITIAL_CONNECTION_INDEX);
                (open_on_viewer_request_id, outcome, trust_failure_detail)
            }
            _ => panic!("a viewer opener worker sends only its answer"),
        }
    }

    /// Whether no worker outcome waits.
    fn has_no_finished_open(&self) -> bool {
        self.incoming_receiver.try_recv().is_err()
    }
}

/// The attachment to a session on this machine.
fn build_local_home() -> Home {
    Home::Local {
        runtime_directory: PathBuf::from("/home/user/run"),
        owner_user_id: None,
    }
}

fn build_url_target(url: &str) -> ViewerOpenTarget {
    ViewerOpenTarget::Url {
        url: url.to_string(),
    }
}

/// The refusal answer of the request `open_on_viewer_request_id` at
/// `failed_target`.
fn build_refusal_kind(
    open_on_viewer_request_id: u64,
    failed_target: ViewerOpenTarget,
    refusal: ViewerOpenRefusal,
) -> IpcRequestKind {
    IpcRequestKind::OpenOnViewerAnswer {
        open_on_viewer_request_id,
        outcome: ViewerOpenOutcome::Refused {
            failed_target,
            refusal,
        },
    }
}

/// The question entry of the request `open_on_viewer_request_id`.
fn build_question_entry(
    question_text: &str,
    open_on_viewer_request_id: u64,
    can_trust_url_scheme: bool,
) -> (NotificationSeverity, String, Option<NotificationSubject>) {
    (
        NotificationSeverity::Info,
        question_text.to_string(),
        Some(NotificationSubject::OpenRequest {
            open_on_viewer_request_id,
            can_trust_url_scheme,
        }),
    )
}

#[test]
fn twenty_links_in_one_second_open_five_and_ask_about_the_rest() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    for open_on_viewer_request_id in 0..20 {
        test_viewer_open.take_open_request(
            &build_local_home(),
            open_on_viewer_request_id,
            vec![build_url_target("https://example.com")],
        );
    }

    let mut opened_request_ids: Vec<u64> = (0..5)
        .map(|_| test_viewer_open.receive_finished_open().0)
        .collect();
    opened_request_ids.sort_unstable();
    assert_eq!(opened_request_ids, [0, 1, 2, 3, 4]);
    assert!(test_viewer_open.has_no_finished_open());
    let question_entries: Vec<_> = (5..20)
        .map(|open_on_viewer_request_id| {
            build_question_entry(
                "pane …a1b2 asks to open https://example.com. That makes more than 5 in 10 \
                 seconds",
                open_on_viewer_request_id,
                false,
            )
        })
        .collect();
    assert_eq!(test_viewer_open.list_entries(), question_entries);
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

#[test]
fn an_opened_target_counts_for_ten_seconds() {
    let mut viewer_open_requests = TestViewerOpen::new(None).viewer_open_requests;
    let opened_at = Instant::now();
    viewer_open_requests.note_recent_opens(2, opened_at);
    viewer_open_requests.note_recent_opens(8, opened_at + Duration::from_secs(4));

    assert_eq!(
        viewer_open_requests.count_recent_opens(opened_at + Duration::from_millis(13_999)),
        5
    );
    assert_eq!(
        viewer_open_requests.count_recent_opens(opened_at + Duration::from_secs(14)),
        0
    );
    viewer_open_requests.note_recent_opens(1, opened_at + Duration::from_secs(14));
    assert_eq!(viewer_open_requests.recent_open_times.len(), 5);
    assert_eq!(
        viewer_open_requests.count_recent_opens(opened_at + Duration::from_secs(15)),
        1
    );
}

#[test]
fn a_question_names_the_saved_server_of_the_terminal() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.take_open_request(
        &build_remote_home(),
        7,
        vec![build_url_target("http://localhost:5173/")],
    );
    assert_eq!(
        test_viewer_open.list_entries(),
        vec![build_question_entry(
            "pane …a1b2 on laptop.local:7654 asks to open http://localhost:5173/ and forward \
             localhost port 5173 on this machine",
            7,
            false
        )]
    );
}

#[test]
fn a_server_with_no_consent_is_denied_before_the_plan_runs() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open
        .uplink
        .sent_viewer_consent
        .can_server_act_on_viewer = false;
    let target = build_url_target("calc.exe");

    test_viewer_open.take_open_request(&build_local_home(), 7, vec![target.clone()]);

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(7, target, ViewerOpenRefusal::Denied)]
    );
    assert_eq!(test_viewer_open.list_entries(), Vec::new());
    assert!(test_viewer_open.has_no_finished_open());
}

#[test]
fn a_target_the_plan_refuses_is_answered_and_nothing_opens() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    let refused_target = build_url_target("file:///bin/sh");

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![
            build_url_target("https://example.com"),
            refused_target.clone(),
        ],
    );

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            7,
            refused_target,
            ViewerOpenRefusal::InvalidUrl
        )]
    );
    assert_eq!(test_viewer_open.list_entries(), Vec::new());
    assert!(test_viewer_open.has_no_finished_open());
}

#[test]
fn an_https_url_and_a_trusted_scheme_open_with_no_question() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.client.client_config.open_url_schemes = vec!["zoommtg".to_string()];

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![
            build_url_target("https://example.com"),
            build_url_target("zoommtg://join?id=1"),
        ],
    );

    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (7, ViewerOpenOutcome::Opened, None)
    );
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
    assert_eq!(test_viewer_open.list_entries(), Vec::new());
}

#[test]
fn an_untrusted_scheme_asks_and_deny_answers_declined_by_viewer() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    let target = build_url_target("zoommtg://join?id=1");

    test_viewer_open.take_open_request(&build_local_home(), 7, vec![target.clone()]);

    assert_eq!(
        test_viewer_open.list_entries(),
        vec![build_question_entry(
            "pane …a1b2 asks to open zoommtg://join?id=1",
            7,
            true
        )]
    );
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
    assert!(test_viewer_open.has_no_finished_open());

    test_viewer_open.answer(7, ViewerOpenAnswer::Deny);

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            7,
            target,
            ViewerOpenRefusal::DeclinedByViewer
        )]
    );
    assert!(test_viewer_open.has_no_finished_open());
    test_viewer_open.answer(7, ViewerOpenAnswer::Open);
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
    assert!(test_viewer_open.has_no_finished_open());
}

#[test]
fn open_opens_and_trusts_nothing() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut test_viewer_open = TestViewerOpen::new(Some(config_directory.path().to_path_buf()));

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![build_url_target("zoommtg://join?id=1")],
    );
    test_viewer_open.answer(7, ViewerOpenAnswer::Open);

    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (7, ViewerOpenOutcome::Opened, None)
    );
    assert!(!config_directory
        .path()
        .join(koshi_link::config::APP_CONFIG_FILE_NAME)
        .exists());
}

#[test]
fn always_adds_the_scheme_to_the_config_file_before_it_opens() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut test_viewer_open = TestViewerOpen::new(Some(config_directory.path().to_path_buf()));

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![build_url_target("zoommtg://join?id=1")],
    );
    test_viewer_open.answer(7, ViewerOpenAnswer::AlwaysOpen);

    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (7, ViewerOpenOutcome::Opened, None)
    );
    assert_eq!(
        std::fs::read_to_string(
            config_directory
                .path()
                .join(koshi_link::config::APP_CONFIG_FILE_NAME)
        )
        .expect("the config file is written"),
        format!(
            "version {}\n\nopen-url-schemes \"zoommtg\"\n",
            koshi_config::types::SCHEMA_VERSION
        )
    );
}

#[test]
fn always_with_no_config_folder_opens_and_reports_the_trust_failure() {
    let mut test_viewer_open = TestViewerOpen::new(None);

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![build_url_target("zoommtg://join?id=1")],
    );
    test_viewer_open.answer(7, ViewerOpenAnswer::AlwaysOpen);

    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (
            7,
            ViewerOpenOutcome::Opened,
            Some("this machine has no config folder".to_string())
        )
    );
    post_trust_failure(
        &mut test_viewer_open.client,
        Some("this machine has no config folder"),
    );
    assert_eq!(
        test_viewer_open.list_entries(),
        vec![
            build_question_entry("pane …a1b2 asks to open zoommtg://join?id=1", 7, true),
            (
                NotificationSeverity::Warning,
                "open-url-schemes was not saved: this machine has no config folder.".to_string(),
                None
            )
        ]
    );
}

#[test]
fn always_on_a_question_that_offers_no_always_trusts_nothing() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut test_viewer_open = TestViewerOpen::new(Some(config_directory.path().to_path_buf()));

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![
            build_url_target("zoommtg://join?id=1"),
            build_url_target("vscode://file/x"),
        ],
    );
    assert_eq!(
        test_viewer_open.list_entries(),
        vec![build_question_entry(
            "pane …a1b2 asks to open zoommtg://join?id=1, vscode://file/x",
            7,
            false
        )]
    );
    test_viewer_open.answer(7, ViewerOpenAnswer::AlwaysOpen);

    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (7, ViewerOpenOutcome::Opened, None)
    );
    assert!(!config_directory
        .path()
        .join(koshi_link::config::APP_CONFIG_FILE_NAME)
        .exists());
}

#[test]
fn a_loopback_url_with_no_saved_server_is_refused_as_forward_unavailable() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    let first_target = build_url_target("http://localhost:5173/app");

    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![
            first_target.clone(),
            build_url_target("zoommtg://join?id=1"),
        ],
    );
    test_viewer_open.answer(7, ViewerOpenAnswer::Open);

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            7,
            first_target,
            ViewerOpenRefusal::ForwardUnavailable
        )]
    );
    assert!(test_viewer_open.has_no_finished_open());
}

/// Hold the request `open_on_viewer_request_id` as one that waits for its
/// forward of port `5173`.
fn hold_forwarding_open(test_viewer_open: &mut TestViewerOpen, open_on_viewer_request_id: u64) {
    test_viewer_open.viewer_open_requests.update_viewer_access(
        &mut test_viewer_open.uplink,
        &mut test_viewer_open.client,
        INITIAL_CONNECTION_INDEX,
        true,
    );
    let access_ticket = capture_access_ticket(&test_viewer_open.viewer_open_requests);
    test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .insert(
            open_on_viewer_request_id,
            WaitingViewerOpen {
                viewer_open_job: ViewerOpenJob {
                    open_on_viewer_request_id,
                    connection_index: INITIAL_CONNECTION_INDEX,
                    pane_id: PaneId::new(),
                    targets: vec![build_url_target("http://localhost:5173/app")],
                    options: ViewerOpenOptions::default(),
                    saved_server_handle: Some(build_test_server_handle("host:7654")),
                    url_scheme_to_trust: None,
                    approved_program_paths: Vec::new(),
                    access_ticket,
                    active_open_slot: Some(build_active_open_slot_for_test()),
                    clicked_target: None,
                },
                unforwarded_ports: vec![5173],
                waiting_step: ViewerOpenWaitingStep::Forwarding,
            },
        );
}

#[test]
fn settled_forwards_open_the_request() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    hold_forwarding_open(&mut test_viewer_open, 7);

    test_viewer_open
        .viewer_open_requests
        .note_open_forwards_settled(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            7,
            None,
            false,
        );

    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (7, ViewerOpenOutcome::Opened, None)
    );
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_refused_forward_warns_and_refuses_the_request() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    hold_forwarding_open(&mut test_viewer_open, 7);

    test_viewer_open
        .viewer_open_requests
        .note_open_forwards_settled(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            7,
            Some("port 5173 is in use on this machine".to_string()),
            false,
        );

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            7,
            build_url_target("http://localhost:5173/app"),
            ViewerOpenRefusal::ForwardUnavailable
        )]
    );
    assert_eq!(
        test_viewer_open.list_entries(),
        vec![(
            NotificationSeverity::Warning,
            "port 5173 is in use on this machine".to_string(),
            None
        )]
    );
    assert!(test_viewer_open.has_no_finished_open());
}

#[test]
fn a_forward_word_about_a_request_that_asks_changes_nothing() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![build_url_target("zoommtg://join?id=1")],
    );

    test_viewer_open
        .viewer_open_requests
        .note_open_forwards_settled(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            7,
            None,
            false,
        );

    assert!(test_viewer_open.has_no_finished_open());
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        test_viewer_open
            .viewer_open_requests
            .waiting_open_by_request_id
            .len(),
        1
    );
}

#[test]
fn a_new_connection_drops_every_waiting_request_and_its_question() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![build_url_target("zoommtg://join?id=1")],
    );
    hold_forwarding_open(&mut test_viewer_open, 8);

    test_viewer_open
        .viewer_open_requests
        .drop_waiting_opens(&mut test_viewer_open.client);

    assert_eq!(test_viewer_open.list_entries(), Vec::new());
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    test_viewer_open.answer(7, ViewerOpenAnswer::Open);
    assert!(test_viewer_open.has_no_finished_open());
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_program_that_ends_takes_its_request_away_and_nothing_opens() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.take_open_request(
        &build_local_home(),
        7,
        vec![build_url_target("zoommtg://join?id=1")],
    );
    hold_forwarding_open(&mut test_viewer_open, 8);

    // A resync names the requests that still wait in the session.
    let withdraw_unlisted =
        |test_viewer_open: &mut TestViewerOpen, waiting_request_ids: &[u64]| -> Vec<u64> {
            let waiting_viewer_requests: Vec<ViewerRequest> = waiting_request_ids
                .iter()
                .map(|request_id| ViewerRequest::OpenOnViewer {
                    open_on_viewer_request_id: *request_id,
                })
                .collect();
            test_viewer_open
                .viewer_open_requests
                .withdraw_unlisted_open_requests(
                    &mut test_viewer_open.client,
                    &waiting_viewer_requests,
                );
            test_viewer_open
                .viewer_open_requests
                .waiting_open_by_request_id
                .keys()
                .copied()
                .collect()
        };
    assert_eq!(withdraw_unlisted(&mut test_viewer_open, &[7, 8]), [7, 8]);
    assert_eq!(withdraw_unlisted(&mut test_viewer_open, &[7]), [7]);
    test_viewer_open
        .viewer_open_requests
        .withdraw_open_request(&mut test_viewer_open.client, 7);

    assert_eq!(test_viewer_open.list_entries(), Vec::new());
    test_viewer_open.answer(7, ViewerOpenAnswer::Open);
    test_viewer_open
        .viewer_open_requests
        .note_open_forwards_settled(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            8,
            None,
            false,
        );
    assert!(test_viewer_open.has_no_finished_open());
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_question_while_255_questions_wait_is_refused_at_once() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    fill_with_questions(&mut test_viewer_open.client);
    let target = build_url_target("zoommtg://join?id=1");

    test_viewer_open.take_open_request(&build_local_home(), 7, vec![target.clone()]);

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            7,
            target,
            ViewerOpenRefusal::QuestionLimitReached
        )]
    );
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
}

#[test]
fn a_request_whose_question_is_longer_than_one_notice_is_refused_and_named_in_a_warning() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    let targets: Vec<ViewerOpenTarget> = (0..300)
        .map(|page_number| build_url_target(&format!("https://a.test/page-{page_number}")))
        .collect();
    let first_target = targets[0].clone();

    test_viewer_open.take_open_request(&build_local_home(), 7, targets);

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            7,
            first_target,
            ViewerOpenRefusal::QuestionTooLong
        )]
    );
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    let target_texts: Vec<String> = (0..300)
        .map(|page_number| format!("https://a.test/page-{page_number}"))
        .collect();
    let question_text = format!(
        "pane …a1b2 asks to open {}. That makes more than 5 in 10 seconds",
        target_texts.join(", ")
    );
    assert_eq!(
        test_viewer_open.list_entries(),
        vec![(
            NotificationSeverity::Warning,
            fit_notification_text(&format!(
                "koshi could not ask you a question longer than one notice holds: {question_text}"
            )),
            None
        )]
    );
}

#[test]
fn active_open_requests_are_limited_to_twenty_including_questions() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    let target = build_url_target("zoommtg://join?id=1");
    for open_on_viewer_request_id in 0..VIEWER_OPEN_REQUEST_LIMIT as u64 {
        test_viewer_open.take_open_request(
            &build_local_home(),
            open_on_viewer_request_id,
            vec![target.clone()],
        );
    }
    assert_eq!(
        test_viewer_open
            .viewer_open_requests
            .waiting_open_by_request_id
            .len(),
        VIEWER_OPEN_REQUEST_LIMIT
    );

    test_viewer_open.take_open_request(
        &build_local_home(),
        VIEWER_OPEN_REQUEST_LIMIT as u64,
        vec![target.clone()],
    );

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            VIEWER_OPEN_REQUEST_LIMIT as u64,
            target.clone(),
            ViewerOpenRefusal::OpenFailed
        )]
    );
    test_viewer_open.answer(0, ViewerOpenAnswer::Deny);
    test_viewer_open.take_sent_request_kinds();
    test_viewer_open.take_open_request(
        &build_local_home(),
        VIEWER_OPEN_REQUEST_LIMIT as u64 + 1,
        vec![target],
    );
    assert_eq!(
        test_viewer_open
            .viewer_open_requests
            .waiting_open_by_request_id
            .len(),
        VIEWER_OPEN_REQUEST_LIMIT
    );
    assert!(test_viewer_open.take_sent_request_kinds().is_empty());
}

#[test]
fn permission_revocation_denies_and_removes_waiting_questions() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    let target = build_url_target("zoommtg://join?id=1");
    test_viewer_open.take_open_request(&build_local_home(), 7, vec![target.clone()]);
    assert_eq!(test_viewer_open.list_entries().len(), 1);

    test_viewer_open.viewer_open_requests.update_viewer_access(
        &mut test_viewer_open.uplink,
        &mut test_viewer_open.client,
        INITIAL_CONNECTION_INDEX,
        false,
    );

    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    assert!(test_viewer_open.list_entries().is_empty());
    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(7, target, ViewerOpenRefusal::Denied)]
    );
}

#[test]
fn a_worker_refuses_a_queued_request_after_permission_revocation() {
    REVOKED_VIEWER_OPEN_CALL_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
    let shared_access = Arc::new(Mutex::new(ViewerOpenAccessState {
        connection_index: INITIAL_CONNECTION_INDEX,
        can_server_act_on_viewer: true,
        revision: 1,
    }));
    let access_ticket = ViewerOpenAccessTicket {
        shared_access: Arc::clone(&shared_access),
        connection_index: INITIAL_CONNECTION_INDEX,
        revision: 1,
        needs_permission: true,
    };
    let target = build_url_target("https://example.com/page");
    let viewer_open_job = ViewerOpenJob {
        open_on_viewer_request_id: 7,
        connection_index: INITIAL_CONNECTION_INDEX,
        pane_id: PaneId::new(),
        targets: vec![target.clone()],
        options: ViewerOpenOptions::default(),
        saved_server_handle: None,
        url_scheme_to_trust: None,
        approved_program_paths: Vec::new(),
        access_ticket,
        active_open_slot: Some(build_active_open_slot_for_test()),
        clicked_target: None,
    };
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let request_sender =
        start_viewer_open_workers(counting_viewer_open_targets, &incoming_sender, &None);
    {
        let mut access = shared_access.lock().expect("access state lock");
        access.can_server_act_on_viewer = false;
        access.revision = 2;
    }
    request_sender
        .try_send(viewer_open_job)
        .expect("the worker queue accepts one job");
    let incoming = incoming_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the worker answers the invalid request");
    match incoming {
        Incoming::ViewerOpenFinished {
            open_on_viewer_request_id,
            outcome,
            ..
        } => {
            assert_eq!(open_on_viewer_request_id, 7);
            assert_eq!(
                outcome,
                ViewerOpenOutcome::Refused {
                    failed_target: target,
                    refusal: ViewerOpenRefusal::Denied,
                }
            );
        }
        _ => panic!("a viewer opener worker sends only its answer"),
    }
    assert_eq!(
        REVOKED_VIEWER_OPEN_CALL_COUNT.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn an_opener_worker_releases_the_access_lock_while_it_opens() {
    VIEWER_OPEN_LOCK_TEST_OPENER_ENTERED.store(false, std::sync::atomic::Ordering::SeqCst);
    VIEWER_OPEN_LOCK_TEST_OPENER_RELEASED.store(false, std::sync::atomic::Ordering::SeqCst);
    let _release_guard = ViewerOpenLockTestReleaseGuard;
    let shared_access = Arc::new(Mutex::new(ViewerOpenAccessState {
        connection_index: INITIAL_CONNECTION_INDEX,
        can_server_act_on_viewer: true,
        revision: 1,
    }));
    let access_ticket = ViewerOpenAccessTicket {
        shared_access: Arc::clone(&shared_access),
        connection_index: INITIAL_CONNECTION_INDEX,
        revision: 1,
        needs_permission: true,
    };
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let opener_worker_job_sender = start_viewer_open_workers(
        blocking_lock_test_viewer_open_targets,
        &incoming_sender,
        &None,
    );
    opener_worker_job_sender
        .try_send(ViewerOpenJob {
            open_on_viewer_request_id: 7,
            connection_index: INITIAL_CONNECTION_INDEX,
            pane_id: PaneId::new(),
            targets: vec![build_url_target("https://example.com")],
            options: ViewerOpenOptions::default(),
            saved_server_handle: None,
            url_scheme_to_trust: None,
            approved_program_paths: Vec::new(),
            access_ticket,
            active_open_slot: Some(build_active_open_slot_for_test()),
            clicked_target: None,
        })
        .expect("the worker queue accepts one job");
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !VIEWER_OPEN_LOCK_TEST_OPENER_ENTERED.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            Instant::now() < start_deadline,
            "the worker enters the opener"
        );
        thread::yield_now();
    }
    let access = shared_access
        .try_lock()
        .expect("the opener holds no access lock");
    drop(access);
}

/// The clicked file `/home/user/<file_name>` of the server, behind text that
/// names it when `is_named_on_screen` is `true`.
fn build_clicked_file(file_name: &str, is_named_on_screen: bool) -> ClickedTarget {
    ClickedTarget {
        pane_id: PaneId::new(),
        open_target: ViewerOpenTarget::File {
            path_names: vec![
                "home".to_string(),
                "user".to_string(),
                file_name.to_string(),
            ],
        },
        facts: ClickedTargetFacts {
            server_reference: "laptop.local:7654".to_string(),
            is_named_on_screen,
            session_path: Some(format!("/home/user/{file_name}")),
            session_os_family: OsFamily::Posix,
        },
    }
}

#[cfg(unix)]
fn refuse_with_no_opener(
    targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    _approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    ViewerOpenAttempt::Finished(ViewerOpenOutcome::Refused {
        failed_target: targets[0].clone(),
        refusal: ViewerOpenRefusal::MissingOpener,
    })
}

impl TestViewerOpen {
    /// Click `clicked_target` of `home`, the attachment to a saved server.
    fn click(&mut self, home: &Home, clicked_target: ClickedTarget) {
        let Home::Remote {
            saved_server_handle,
        } = home
        else {
            panic!("only a terminal of another machine looks a click up");
        };
        self.viewer_open_requests.open_clicked_target(
            &mut self.uplink,
            &mut self.client,
            saved_server_handle,
            INITIAL_CONNECTION_INDEX,
            clicked_target,
        );
    }

    /// The failure line that a worker reports for a clicked target.
    #[cfg(unix)]
    fn receive_clicked_failure(&self) -> Option<String> {
        match self.incoming_receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Incoming::ClickedOpenFinished { failure_text, .. }) => failure_text,
            _ => panic!("the worker reports the clicked target"),
        }
    }

    /// Answer the one question that waits with `viewer_open_answer`.
    #[cfg(unix)]
    fn answer_clicked(&mut self, viewer_open_answer: ViewerOpenAnswer) {
        let request_id = *self
            .viewer_open_requests
            .waiting_open_by_request_id
            .keys()
            .next()
            .expect("a question waits");
        self.client
            .queued_viewer_open_answers
            .push((request_id, viewer_open_answer));
        self.viewer_open_requests
            .apply_viewer_open_answers(&mut self.uplink, &mut self.client);
    }
}

#[cfg(unix)]
#[test]
fn a_clicked_file_needs_no_permission_and_its_failure_comes_back_as_text() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open
        .uplink
        .sent_viewer_consent
        .can_server_act_on_viewer = false;
    test_viewer_open.viewer_open_requests.open_viewer_targets = refuse_with_no_opener;

    test_viewer_open.click(&build_remote_home(), build_clicked_file("main.rs", true));

    assert_eq!(
        test_viewer_open.receive_clicked_failure(),
        Some("Could not open main.rs: this machine has no xdg-open.".to_string())
    );
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
    assert_eq!(test_viewer_open.list_entries(), Vec::new());
}

#[test]
fn a_clicked_file_that_no_worker_takes_posts_why_at_once() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    // A queue with no room and no worker.
    let (full_queue_sender, _full_queue_receiver) = mpsc::sync_channel(0);
    test_viewer_open
        .viewer_open_requests
        .opener_worker_job_sender = Some(full_queue_sender);

    test_viewer_open.click(&build_remote_home(), build_clicked_file("main.rs", true));

    let expected_text = if cfg!(windows) {
        "This Windows machine shows no folder of laptop.local:7654. For a copy, run `koshi download /home/user/main.rs` in the pane."
    } else {
        "Could not open main.rs: no app on this machine opened it."
    };
    assert_eq!(
        test_viewer_open.list_entries(),
        vec![(
            NotificationSeverity::Warning,
            expected_text.to_string(),
            None
        )]
    );
}

#[cfg(unix)]
#[test]
fn a_clicked_file_with_a_hidden_name_asks_and_only_open_opens_it() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.viewer_open_requests.open_viewer_targets = refuse_with_no_opener;

    test_viewer_open.click(&build_remote_home(), build_clicked_file("run.sh", false));
    let entries = test_viewer_open.list_entries();
    assert_eq!(entries.len(), 1);
    let (severity, question_text, _) = &entries[0];
    assert_eq!(*severity, NotificationSeverity::Info);
    assert!(
        question_text.starts_with("Open run.sh of "),
        "{question_text}"
    );
    assert!(
        question_text.ends_with(
            "? The text you clicked may name another file. The file is /home/user/run.sh"
        ),
        "{question_text}"
    );
    assert!(test_viewer_open
        .viewer_open_requests
        .opener_worker_job_sender
        .is_none());

    test_viewer_open.answer_clicked(ViewerOpenAnswer::Deny);
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
    assert!(test_viewer_open
        .viewer_open_requests
        .opener_worker_job_sender
        .is_none());

    test_viewer_open.click(&build_remote_home(), build_clicked_file("run.sh", false));
    test_viewer_open.answer_clicked(ViewerOpenAnswer::Open);
    assert_eq!(
        test_viewer_open.receive_clicked_failure(),
        Some("Could not open run.sh: this machine has no xdg-open.".to_string())
    );
}

#[cfg(unix)]
#[test]
fn a_second_click_takes_the_question_and_a_new_connection_drops_it() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.click(&build_remote_home(), build_clicked_file("first.sh", false));
    test_viewer_open.click(&build_remote_home(), build_clicked_file("second.sh", false));

    let entries = test_viewer_open.list_entries();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].1.starts_with("Open second.sh of "));
    assert_eq!(
        test_viewer_open
            .viewer_open_requests
            .waiting_open_by_request_id
            .len(),
        1
    );

    test_viewer_open
        .viewer_open_requests
        .drop_waiting_opens(&mut test_viewer_open.client);
    assert_eq!(test_viewer_open.list_entries(), Vec::new());
}

/// A session's list of waiting requests and a permission that ends take no
/// question about a clicked target.
#[cfg(unix)]
#[test]
fn a_clicked_question_outlives_the_sessions_list_and_the_end_of_permission() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.click(&build_remote_home(), build_clicked_file("run.sh", false));

    test_viewer_open
        .viewer_open_requests
        .withdraw_unlisted_open_requests(&mut test_viewer_open.client, &[]);
    for can_server_act_on_viewer in [true, false] {
        test_viewer_open.viewer_open_requests.update_viewer_access(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            INITIAL_CONNECTION_INDEX,
            can_server_act_on_viewer,
        );
    }

    assert_eq!(test_viewer_open.list_entries().len(), 1);
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

#[cfg(unix)]
#[test]
fn a_hidden_file_that_finds_no_place_for_its_question_says_so() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    fill_with_questions(&mut test_viewer_open.client);

    test_viewer_open.click(&build_remote_home(), build_clicked_file("run.sh", false));

    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    assert_eq!(test_viewer_open.list_entries().len(), 256);
    assert!(test_viewer_open
        .viewer_open_requests
        .opener_worker_job_sender
        .is_none());
}

#[cfg(windows)]
#[test]
fn a_windows_viewer_asks_nothing_about_a_hidden_name() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.click(&build_remote_home(), build_clicked_file("run.sh", false));

    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    let entries = test_viewer_open.list_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, NotificationSeverity::Warning);
    assert!(entries[0]
        .1
        .ends_with("run `koshi download /home/user/run.sh` in the pane."));
}

/// A session cannot number a request as a clicked target is numbered.
#[test]
fn a_session_request_numbered_as_a_click_is_refused() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open
        .uplink
        .sent_viewer_consent
        .can_server_act_on_viewer = true;

    test_viewer_open.viewer_open_requests.take_open_request(
        &mut test_viewer_open.uplink,
        &mut test_viewer_open.client,
        &build_remote_home(),
        INITIAL_CONNECTION_INDEX,
        CLICKED_OPEN_REQUEST_ID_START,
        PaneId::new(),
        vec![build_url_target("https://example.com")],
        ViewerOpenOptions::default(),
    );

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![IpcRequestKind::OpenOnViewerAnswer {
            open_on_viewer_request_id: CLICKED_OPEN_REQUEST_ID_START,
            outcome: ViewerOpenOutcome::Refused {
                failed_target: build_url_target("https://example.com"),
                refusal: ViewerOpenRefusal::OpenFailed,
            },
        }]
    );
    assert!(test_viewer_open
        .viewer_open_requests
        .opener_worker_job_sender
        .is_none());
}

#[test]
fn a_loopback_url_takes_the_localhost_port_its_port_is_forwarded_to() {
    let find_localhost_port = |port| match port {
        3000 => Some(3001),
        5173 => Some(5173),
        _ => None,
    };
    for (url_text, opened_url) in [
        (
            "http://localhost:3000/a?redirect_uri=http%3A%2F%2Flocalhost%3A3000",
            "http://localhost:3001/a?redirect_uri=http%3A%2F%2Flocalhost%3A3000",
        ),
        ("http://localhost:5173/", "http://localhost:5173/"),
        ("http://localhost:9999/", "http://localhost:9999/"),
        ("https://example.com:3000/", "https://example.com:3000/"),
    ] {
        let mut target = ViewerOpenTarget::Url {
            url: url_text.to_string(),
        };
        move_loopback_url_port(&mut target, find_localhost_port);
        assert_eq!(
            target,
            ViewerOpenTarget::Url {
                url: opened_url.to_string()
            }
        );
    }
}

/// Finds a program at `/home/user/real` in the first target until it is
/// approved, then answers `Opened`.
#[cfg(unix)]
fn find_program_until_approved(
    targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
    approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    if approved_program_paths == [PathBuf::from("/home/user/real")] {
        return ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened);
    }
    ViewerOpenAttempt::NeedsProgramConsent(vec![ProgramTarget {
        target: targets[0].clone(),
        real_path: PathBuf::from("/home/user/real"),
    }])
}

#[cfg(unix)]
impl TestViewerOpen {
    /// Hand what a worker found to the open requests, as the attach loop does
    /// on the connection `current_connection_index`.
    fn ask_about_found_program(&mut self, current_connection_index: u64) {
        let Ok(Incoming::ViewerOpenNeedsProgramConsent {
            viewer_open_job,
            programs,
            ..
        }) = self.incoming_receiver.recv_timeout(Duration::from_secs(5))
        else {
            panic!("the worker hands the request back");
        };
        self.viewer_open_requests.ask_about_programs(
            &mut self.uplink,
            &mut self.client,
            current_connection_index,
            *viewer_open_job,
            programs,
        );
    }
}

/// The attachment that opens with [`find_program_until_approved`].
#[cfg(unix)]
fn build_program_test() -> TestViewerOpen {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.viewer_open_requests.open_viewer_targets = find_program_until_approved;
    test_viewer_open
}

/// The question about the clicked `/home/user/run` of the server once a
/// worker found that it leads to a program.
#[cfg(unix)]
const CLICKED_PROGRAM_QUESTION: &str = "Open run of laptop.local:7654? Opening it can run a \
     program. It leads to /home/user/real The file is /home/user/run";

#[cfg(unix)]
#[test]
fn a_clicked_program_asks_once_and_open_opens_it_once() {
    let mut test_viewer_open = build_program_test();

    test_viewer_open.click(&build_remote_home(), build_clicked_file("run", true));
    test_viewer_open.ask_about_found_program(INITIAL_CONNECTION_INDEX);

    assert_eq!(
        test_viewer_open.list_entries(),
        vec![build_question_entry(
            CLICKED_PROGRAM_QUESTION,
            CLICKED_OPEN_REQUEST_ID_START,
            false
        )]
    );
    assert!(test_viewer_open.has_no_finished_open());

    test_viewer_open.answer_clicked(ViewerOpenAnswer::Open);
    assert_eq!(test_viewer_open.receive_clicked_failure(), None);
    assert!(test_viewer_open.has_no_finished_open());
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    assert_eq!(
        test_viewer_open
            .viewer_open_requests
            .recent_open_times
            .len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn a_denied_program_opens_nothing_and_posts_no_failure() {
    let mut test_viewer_open = build_program_test();

    test_viewer_open.click(&build_remote_home(), build_clicked_file("run", true));
    test_viewer_open.ask_about_found_program(INITIAL_CONNECTION_INDEX);
    test_viewer_open.answer_clicked(ViewerOpenAnswer::Deny);

    assert!(test_viewer_open.has_no_finished_open());
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

/// A program found for a request of another connection, or for a click that a
/// newer click replaced, asks nothing. A new connection drops a question that
/// waits.
#[cfg(unix)]
#[test]
fn a_new_connection_or_a_newer_click_drops_a_found_program() {
    let mut test_viewer_open = build_program_test();
    test_viewer_open.click(&build_remote_home(), build_clicked_file("run", true));
    test_viewer_open.ask_about_found_program(INITIAL_CONNECTION_INDEX + 1);
    assert_eq!(test_viewer_open.list_entries(), Vec::new());

    test_viewer_open.click(&build_remote_home(), build_clicked_file("run", true));
    // The second click asks first, so no worker has it yet.
    let found_program = test_viewer_open
        .incoming_receiver
        .recv_timeout(Duration::from_secs(5));
    test_viewer_open.click(&build_remote_home(), build_clicked_file("run.sh", false));
    let Ok(Incoming::ViewerOpenNeedsProgramConsent {
        viewer_open_job,
        programs,
        ..
    }) = found_program
    else {
        panic!("the worker hands the request back");
    };
    test_viewer_open.viewer_open_requests.ask_about_programs(
        &mut test_viewer_open.uplink,
        &mut test_viewer_open.client,
        INITIAL_CONNECTION_INDEX,
        *viewer_open_job,
        programs,
    );
    let entries = test_viewer_open.list_entries();
    assert_eq!(entries.len(), 1);
    assert!(
        entries[0]
            .1
            .starts_with("Open run.sh of laptop.local:7654?"),
        "{}",
        entries[0].1
    );

    test_viewer_open
        .viewer_open_requests
        .drop_waiting_opens(&mut test_viewer_open.client);
    assert_eq!(test_viewer_open.list_entries(), Vec::new());
}

/// A request of a pane's program asks to open, then asks about the program the
/// worker found, then opens once.
#[cfg(unix)]
#[test]
fn a_panes_program_asks_a_second_time_before_it_opens_a_program() {
    let target = ViewerOpenTarget::File {
        path_names: vec!["home".to_string(), "user".to_string(), "run".to_string()],
    };
    for (second_answer, expected_outcome) in [
        (ViewerOpenAnswer::Open, Some(ViewerOpenOutcome::Opened)),
        (ViewerOpenAnswer::Deny, None),
    ] {
        let mut test_viewer_open = build_program_test();
        test_viewer_open.take_open_request(&build_remote_home(), 7, vec![target.clone()]);
        assert_eq!(
            test_viewer_open.list_entries(),
            vec![build_question_entry(
                "pane …a1b2 on laptop.local:7654 asks to open laptop.local:7654's file \
                 /home/user/run",
                7,
                false
            )]
        );
        test_viewer_open.answer(7, ViewerOpenAnswer::Open);
        test_viewer_open.ask_about_found_program(INITIAL_CONNECTION_INDEX);
        assert_eq!(
            test_viewer_open.list_entries().last(),
            Some(&build_question_entry(
                "pane …a1b2 on laptop.local:7654 asks to open laptop.local:7654's file \
                 /home/user/run. Opening it can run a program. It leads to /home/user/real",
                7,
                false
            ))
        );
        assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());

        test_viewer_open.answer(7, second_answer);

        match expected_outcome {
            Some(outcome) => {
                assert_eq!(test_viewer_open.receive_finished_open(), (7, outcome, None));
                assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
            }
            None => assert_eq!(
                test_viewer_open.take_sent_request_kinds(),
                vec![build_refusal_kind(
                    7,
                    target.clone(),
                    ViewerOpenRefusal::DeclinedByViewer
                )]
            ),
        }
        assert!(test_viewer_open.has_no_finished_open());
    }
}

#[cfg(unix)]
#[test]
fn a_program_found_after_permission_ended_is_denied() {
    let target = ViewerOpenTarget::File {
        path_names: vec!["home".to_string(), "user".to_string(), "run".to_string()],
    };
    let mut test_viewer_open = build_program_test();
    test_viewer_open.take_open_request(&build_remote_home(), 7, vec![target.clone()]);
    test_viewer_open.answer(7, ViewerOpenAnswer::Open);
    let found_program = test_viewer_open
        .incoming_receiver
        .recv_timeout(Duration::from_secs(5));
    test_viewer_open.viewer_open_requests.update_viewer_access(
        &mut test_viewer_open.uplink,
        &mut test_viewer_open.client,
        INITIAL_CONNECTION_INDEX,
        false,
    );
    let Ok(Incoming::ViewerOpenNeedsProgramConsent {
        viewer_open_job,
        programs,
        ..
    }) = found_program
    else {
        panic!("the worker hands the request back");
    };

    test_viewer_open.viewer_open_requests.ask_about_programs(
        &mut test_viewer_open.uplink,
        &mut test_viewer_open.client,
        INITIAL_CONNECTION_INDEX,
        *viewer_open_job,
        programs,
    );

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(7, target, ViewerOpenRefusal::Denied)]
    );
}

#[test]
fn a_question_that_asks_only_to_forward_a_port_goes_and_opens_once_the_port_is_forwarded() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.take_open_request(
        &build_remote_home(),
        7,
        vec![build_url_target("http://localhost:5173/")],
    );
    assert_eq!(test_viewer_open.list_entries().len(), 1);

    test_viewer_open
        .viewer_open_requests
        .open_requests_of_forwarded_ports(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            |port| port == 5173,
        );

    assert_eq!(test_viewer_open.list_entries(), Vec::new());
    assert_eq!(
        test_viewer_open.receive_finished_open(),
        (7, ViewerOpenOutcome::Opened, None)
    );
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_question_with_another_reason_or_a_port_still_unforwarded_stays() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    test_viewer_open.take_open_request(
        &build_remote_home(),
        7,
        vec![
            build_url_target("http://localhost:5173/"),
            build_url_target("zoommtg://join?id=1"),
        ],
    );
    test_viewer_open.take_open_request(
        &build_remote_home(),
        8,
        vec![
            build_url_target("http://localhost:5173/"),
            build_url_target("http://localhost:8080/"),
        ],
    );
    let asked_entries = test_viewer_open.list_entries();
    assert_eq!(asked_entries.len(), 2);

    test_viewer_open
        .viewer_open_requests
        .open_requests_of_forwarded_ports(
            &mut test_viewer_open.uplink,
            &mut test_viewer_open.client,
            |port| port == 5173,
        );

    assert_eq!(test_viewer_open.list_entries(), asked_entries);
    assert!(test_viewer_open.has_no_finished_open());
    assert_eq!(test_viewer_open.take_sent_request_kinds(), Vec::new());
}
