//! Tests for the open requests a pane sends this terminal: the opener workers,
//! the question, the answers, the loopback forwards and a new connection.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use koshi_core::notification::{NotificationSeverity, NotificationSubject};
use koshi_ipc::protocol::IpcRequest;

use super::*;
use crate::attach::tests::{build_test_server_handle, build_test_uplink};
use crate::attach::{build_incoming_channel, INITIAL_CONNECTION_INDEX};
use crate::tests::build_test_client;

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
) -> ViewerOpenOutcome {
    REVOKED_VIEWER_OPEN_CALL_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    ViewerOpenOutcome::Opened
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
    }
}

fn blocking_viewer_open_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
) -> ViewerOpenOutcome {
    VIEWER_OPEN_WORKERS_STARTED_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    while !VIEWER_OPEN_WORKERS_RELEASED.load(std::sync::atomic::Ordering::SeqCst) {
        thread::yield_now();
    }
    ViewerOpenOutcome::Opened
}

fn blocking_lock_test_viewer_open_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
) -> ViewerOpenOutcome {
    VIEWER_OPEN_LOCK_TEST_OPENER_ENTERED.store(true, std::sync::atomic::Ordering::SeqCst);
    while !VIEWER_OPEN_LOCK_TEST_OPENER_RELEASED.load(std::sync::atomic::Ordering::SeqCst) {
        thread::yield_now();
    }
    ViewerOpenOutcome::Opened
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
        targets: Vec::new(),
        options: ViewerOpenOptions::default(),
        saved_server_handle: None,
        url_scheme_to_trust: None,
        access_ticket: build_valid_access_ticket(),
        active_open_slot: build_active_open_slot_for_test(),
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

/// The most question entries one viewer's history holds.
const MAX_QUESTION_ENTRY_COUNT: u64 = 256;

/// Opens nothing and answers `Opened`.
fn opened_viewer_targets(
    _targets: &[ViewerOpenTarget],
    _options: &ViewerOpenOptions,
    _saved_server_handle: Option<&SavedServerHandle>,
) -> ViewerOpenOutcome {
    ViewerOpenOutcome::Opened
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
            "work asks to open zoommtg://join?id=1",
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
            build_question_entry("work asks to open zoommtg://join?id=1", 7, true),
            (
                NotificationSeverity::Warning,
                "open-url-schemes was not saved: this machine has no config folder".to_string(),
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
            "work asks to open zoommtg://join?id=1, vscode://file/x",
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
                    targets: vec![build_url_target("http://localhost:5173/app")],
                    options: ViewerOpenOptions::default(),
                    saved_server_handle: Some(build_test_server_handle("host:7654")),
                    url_scheme_to_trust: None,
                    access_ticket,
                    active_open_slot: build_active_open_slot_for_test(),
                },
                loopback_ports: vec![5173],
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
fn a_question_while_256_questions_wait_is_refused_as_open_failed() {
    let mut test_viewer_open = TestViewerOpen::new(None);
    for open_on_viewer_request_id in 0..MAX_QUESTION_ENTRY_COUNT {
        test_viewer_open.client.post_open_request_notification(
            "work asks to open zoommtg://join",
            open_on_viewer_request_id,
            true,
            SystemTime::UNIX_EPOCH,
        );
    }
    let target = build_url_target("zoommtg://join?id=1");

    test_viewer_open.take_open_request(
        &build_local_home(),
        MAX_QUESTION_ENTRY_COUNT,
        vec![target.clone()],
    );

    assert_eq!(
        test_viewer_open.take_sent_request_kinds(),
        vec![build_refusal_kind(
            MAX_QUESTION_ENTRY_COUNT,
            target,
            ViewerOpenRefusal::OpenFailed
        )]
    );
    assert!(test_viewer_open
        .viewer_open_requests
        .waiting_open_by_request_id
        .is_empty());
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
    };
    let target = build_url_target("https://example.com/page");
    let viewer_open_job = ViewerOpenJob {
        open_on_viewer_request_id: 7,
        connection_index: INITIAL_CONNECTION_INDEX,
        targets: vec![target.clone()],
        options: ViewerOpenOptions::default(),
        saved_server_handle: None,
        url_scheme_to_trust: None,
        access_ticket,
        active_open_slot: build_active_open_slot_for_test(),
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
    };
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let viewer_open_job_sender = start_viewer_open_workers(
        blocking_lock_test_viewer_open_targets,
        &incoming_sender,
        &None,
    );
    viewer_open_job_sender
        .try_send(ViewerOpenJob {
            open_on_viewer_request_id: 7,
            connection_index: INITIAL_CONNECTION_INDEX,
            targets: vec![build_url_target("https://example.com")],
            options: ViewerOpenOptions::default(),
            saved_server_handle: None,
            url_scheme_to_trust: None,
            access_ticket,
            active_open_slot: build_active_open_slot_for_test(),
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
