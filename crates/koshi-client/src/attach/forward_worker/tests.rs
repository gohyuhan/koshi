//! Tests for the forward worker over a carrier whose server never answers
//! or closes each connection: the reports each job sends, how starts that
//! fail on the link settle, how ended forwards are noted, the transport
//! retry, and the end of the thread.

use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use koshi_ipc::remote_wire::{
    CONNECTION_LIMIT_MESSAGE, CONNECTION_NOT_SERVED_MESSAGE, REMOTE_REFUSED,
};
use koshi_link::forward_client::port_lock::ForwardPortLock;

use super::*;
use crate::attach::tests::build_test_server_handle;

/// An address where no server listens.
const UNREACHABLE_SERVER_ADDRESS: &str = "127.0.0.1:1";

/// The longest a test waits for one worker job: 30 seconds.
const MAX_JOB_WAIT_DURATION: Duration = Duration::from_secs(30);

/// A carrier whose server never answers, with its port locks in
/// `port_lock_directory`.
fn build_unreachable_carrier(port_lock_directory: &Path) -> AttachedForwardCarrier {
    AttachedForwardCarrier::new(
        build_test_server_handle(UNREACHABLE_SERVER_ADDRESS),
        "test-fingerprint".to_string(),
        port_lock_directory.to_path_buf(),
    )
}

/// A worker over an unreachable carrier for the server `desk`, with its
/// port locks in `port_lock_directory`, whose starts present
/// `transfer_ticket`, and the queue its reports land on.
fn spawn_test_worker(
    port_lock_directory: &Path,
    transfer_ticket: Option<ConnectionToken>,
) -> (Sender<ForwardWorkerJob>, Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = std::sync::mpsc::sync_channel(64);
    let job_sender = spawn_forward_worker(
        build_unreachable_carrier(port_lock_directory),
        "desk".to_string(),
        Arc::new(Mutex::new(transfer_ticket)),
        incoming_sender,
    );
    (job_sender, incoming_receiver)
}

/// The TCP connect end of `port` on `127.0.0.1`.
fn build_test_connect_end(port: u16) -> ForwardConnectEnd {
    ForwardConnectEnd::Tcp {
        host: "127.0.0.1".to_string(),
        port,
    }
}

/// The sentence a start on an unreachable carrier fails with.
fn read_unreachable_start_failure_text() -> String {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let start_outcome = build_unreachable_carrier(port_lock_directory.path()).start_forward(
        ForwardCredential::TransferTicket(ConnectionToken::generate()),
        ForwardDirection::ViewerListen,
        &build_automatic_listen_end(5173),
        &build_test_connect_end(5173),
    );
    match start_outcome {
        Ok(_) => panic!("no server listens at {UNREACHABLE_SERVER_ADDRESS}"),
        Err(carrier_error) => carrier_error.to_string(),
    }
}

/// One desired port of a `vite` program, dialed on `127.0.0.1`.
fn build_desired_port(port: u16) -> PaneListeningPort {
    PaneListeningPort {
        pane_id: koshi_core::ids::PaneId::from_uuid(uuid::Uuid::from_u128(0xa1b2)),
        port,
        connect_host: "127.0.0.1".to_string(),
        program_name: "vite".to_string(),
    }
}

/// A worker on this thread over `carrier` for the server `desk`, whose
/// starts present `transfer_ticket`, and the queue its reports land on.
fn build_test_forward_worker(
    carrier: AttachedForwardCarrier,
    transfer_ticket: Option<ConnectionToken>,
) -> (ForwardWorker, Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = std::sync::mpsc::sync_channel(64);
    let forward_worker = ForwardWorker {
        worker_id: NEXT_FORWARD_WORKER_ID.fetch_add(1, Ordering::Relaxed),
        carrier,
        transfer_ticket_slot: Arc::new(Mutex::new(transfer_ticket)),
        automatic_forward_book: AutomaticForwardBook::new("desk".to_string()),
        ended_listen_end_inbox: Arc::new(Mutex::new(Vec::new())),
        pending_close_forward_ids: VecDeque::new(),
        incoming_sender,
        is_attach_link_up: true,
        link_retry: None,
        port_release_waiting_ports: BTreeSet::new(),
        job_sender: std::sync::mpsc::channel().0,
    };
    (forward_worker, incoming_receiver)
}

/// Run `forward_worker_jobs` on `forward_worker`, in order, and return
/// once the worker took the last one.
fn run_test_jobs(forward_worker: &mut ForwardWorker, forward_worker_jobs: Vec<ForwardWorkerJob>) {
    let (job_sender, job_receiver) = std::sync::mpsc::channel();
    for forward_worker_job in forward_worker_jobs {
        job_sender
            .send(forward_worker_job)
            .expect("the queue takes jobs");
    }
    drop(job_sender);
    forward_worker.run_jobs(&job_receiver);
}

/// Every report waiting on `incoming_receiver`, in order.
fn take_waiting_reports(incoming_receiver: &Receiver<Incoming>) -> Vec<ForwardWorkerReport> {
    incoming_receiver
        .try_iter()
        .map(|incoming_event| match incoming_event {
            Incoming::ForwardWorkerReport(forward_worker_report) => *forward_worker_report,
            _ => panic!("the worker sends only its reports"),
        })
        .collect()
}

#[test]
fn starts_that_fail_on_the_link_post_one_notice_while_they_stay_failed() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(port_lock_directory.path()),
        Some(ConnectionToken::generate()),
    );
    let both_ports = vec![build_desired_port(5173), build_desired_port(8000)];
    let failed_notice = ForwardWorkerReport::Notice(ForwardNotice {
        severity: koshi_core::notification::NotificationSeverity::Warning,
        text: format!(
            "desk's ports 5173, 8000 are not forwarded: {}",
            read_unreachable_start_failure_text()
        ),
    });

    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::SetDesiredPorts {
            desired_ports: both_ports.clone(),
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![failed_notice]
    );

    forward_worker.reconcile_automatic_forwards(AutomaticForwardTrigger::ConsentChanged);
    assert_eq!(take_waiting_reports(&incoming_receiver), vec![]);

    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::SetDesiredPorts {
            desired_ports: both_ports,
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![],
        "ports still marked link-failed post no second notice"
    );
}

#[test]
fn a_terminal_with_no_ticket_marks_each_start_link_failed() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) =
        build_test_forward_worker(build_unreachable_carrier(port_lock_directory.path()), None);
    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: "desk's port 5173 is not forwarded: this terminal holds no ticket to carry a \
                   forward"
                .to_string(),
        })]
    );
}

#[test]
fn a_stop_clears_the_desired_ports_and_reports_nothing() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) =
        build_test_forward_worker(build_unreachable_carrier(port_lock_directory.path()), None);
    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
        }],
    );
    take_waiting_reports(&incoming_receiver);
    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::StopAutomaticForwards],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        Vec::<ForwardWorkerReport>::new()
    );
    assert_eq!(
        forward_worker
            .automatic_forward_book
            .plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts),
        Vec::<u16>::new()
    );
    assert_eq!(
        forward_worker.automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished { cap_notice: None },
        "the stop left no desired port"
    );
}

#[test]
fn an_end_waiting_in_the_inbox_is_noted_before_the_reconcile_plans() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(port_lock_directory.path()),
        Some(ConnectionToken::generate()),
    );
    forward_worker
        .automatic_forward_book
        .set_desired_ports(vec![build_desired_port(5173)]);
    forward_worker
        .automatic_forward_book
        .note_forward_started(build_desired_port(5173));
    forward_worker
        .ended_listen_end_inbox
        .lock()
        .expect("the inbox lock")
        .push((
            ForwardDirection::ViewerListen,
            build_automatic_listen_end(5173),
        ));

    forward_worker.reconcile_automatic_forwards(AutomaticForwardTrigger::ReceivedPorts);

    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![],
        "the ended port is not started again, so no start fails"
    );
    assert!(forward_worker
        .ended_listen_end_inbox
        .lock()
        .expect("the inbox lock")
        .is_empty());
    assert_eq!(
        forward_worker
            .automatic_forward_book
            .plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts),
        Vec::<u16>::new()
    );
    assert_eq!(
        forward_worker.automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished { cap_notice: None },
        "the port stays marked ended while it stays desired"
    );
}

#[test]
fn a_pane_forward_start_answers_the_session_with_its_failure() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(port_lock_directory.path()),
        Some(ConnectionToken::generate()),
    );
    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::StartPaneForward {
            forward_start_request_id: 41,
            direction: ForwardDirection::ViewerListen,
            listen_end: build_automatic_listen_end(5173),
            connect_end: build_test_connect_end(5173),
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![ForwardWorkerReport::PaneForwardStartAnswer {
            forward_start_request_id: 41,
            outcome: ForwardStartOutcome::Refused {
                message: read_unreachable_start_failure_text(),
            },
        }]
    );
}

#[test]
fn an_open_forward_job_with_an_invalid_access_ticket_reports_access_denied() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(port_lock_directory.path()),
        Some(ConnectionToken::generate()),
    );
    let connection_index = crate::attach::INITIAL_CONNECTION_INDEX;
    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::StartOpenForwards {
            open_on_viewer_request_id: 7,
            connection_index,
            ports: vec![5173],
            access_ticket: ViewerOpenAccessTicket::build_denied_for_test(connection_index),
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![ForwardWorkerReport::OpenForwardsSettled {
            open_on_viewer_request_id: 7,
            connection_index,
            forward_refusal_message: None,
            is_access_denied: true,
        }]
    );
}

#[test]
fn a_pane_forward_start_with_no_ticket_answers_that_no_ticket_stands() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (mut forward_worker, incoming_receiver) =
        build_test_forward_worker(build_unreachable_carrier(port_lock_directory.path()), None);
    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::StartPaneForward {
            forward_start_request_id: 41,
            direction: ForwardDirection::ViewerListen,
            listen_end: build_automatic_listen_end(5173),
            connect_end: build_test_connect_end(5173),
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![ForwardWorkerReport::PaneForwardStartAnswer {
            forward_start_request_id: 41,
            outcome: ForwardStartOutcome::Refused {
                message: NO_TICKET_TEXT.to_string(),
            },
        }]
    );
}

#[test]
fn end_all_answers_after_every_earlier_job_and_ends_the_thread() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (job_sender, incoming_receiver) = spawn_test_worker(port_lock_directory.path(), None);
    job_sender
        .send(ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
        })
        .expect("the worker takes jobs");
    let (finished_sender, finished_receiver) = std::sync::mpsc::channel();
    job_sender
        .send(ForwardWorkerJob::EndAll { finished_sender })
        .expect("the worker takes jobs");
    finished_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the end-all job answers");
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: "desk's port 5173 is not forwarded: this terminal holds no ticket to carry a \
                   forward"
                .to_string(),
        })],
        "the earlier job's notice went out before the end-all answer"
    );

    let (late_finished_sender, late_finished_receiver) = std::sync::mpsc::channel();
    let _ = job_sender.send(ForwardWorkerJob::EndAll {
        finished_sender: late_finished_sender,
    });
    assert_eq!(
        late_finished_receiver.recv_timeout(MAX_JOB_WAIT_DURATION),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
        "the thread ended, so a later job is dropped unrun"
    );
}

/// A TCP listener on `127.0.0.1` that closes every connection it takes
/// at once, and the count of connections it took.
fn start_closing_listener() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind a loopback listener");
    let listener_address = listener
        .local_addr()
        .expect("the listener address")
        .to_string();
    let accepted_count = Arc::new(AtomicUsize::new(0));
    let accepted_count_for_thread = Arc::clone(&accepted_count);
    std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            accepted_count_for_thread.fetch_add(1, Ordering::SeqCst);
            drop(accepted_stream);
        }
    });
    (listener_address, accepted_count)
}

/// Wait until `accepted_count` reaches `expected_count`, at most
/// `MAX_JOB_WAIT_DURATION`. Returns whether it did.
fn wait_for_accepted_count(accepted_count: &AtomicUsize, expected_count: usize) -> bool {
    let deadline = Instant::now() + MAX_JOB_WAIT_DURATION;
    while accepted_count.load(Ordering::SeqCst) < expected_count {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// The sentence a start through the listener at `listener_address`
/// fails with. The start takes one connection.
fn read_closing_listener_start_failure_text(listener_address: &str) -> String {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let start_outcome = AttachedForwardCarrier::new(
        build_test_server_handle(listener_address),
        "test-fingerprint".to_string(),
        port_lock_directory.path().to_path_buf(),
    )
    .start_forward(
        ForwardCredential::TransferTicket(ConnectionToken::generate()),
        ForwardDirection::ViewerListen,
        &build_automatic_listen_end(5173),
        &build_test_connect_end(5173),
    );
    match start_outcome {
        Ok(_) => panic!("a listener that closes every connection carries no forward"),
        Err(carrier_error) => carrier_error.to_string(),
    }
}

#[test]
fn a_transport_failure_dials_again_by_itself_while_the_attach_link_stands() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (listener_address, accepted_count) = start_closing_listener();
    let closing_listener_failure_text = read_closing_listener_start_failure_text(&listener_address);
    assert!(wait_for_accepted_count(&accepted_count, 1));
    let (incoming_sender, incoming_receiver) = std::sync::mpsc::sync_channel(64);
    let job_sender = spawn_forward_worker(
        AttachedForwardCarrier::new(
            build_test_server_handle(&listener_address),
            "test-fingerprint".to_string(),
            port_lock_directory.path().to_path_buf(),
        ),
        "desk".to_string(),
        Arc::new(Mutex::new(Some(ConnectionToken::generate()))),
        incoming_sender,
    );

    job_sender
        .send(ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
        })
        .expect("the worker takes jobs");
    let incoming_event = incoming_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the failed start's notice arrives");
    let Incoming::ForwardWorkerReport(forward_worker_report) = incoming_event else {
        panic!("the worker sends only its reports");
    };
    assert_eq!(
        *forward_worker_report,
        ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: format!("desk's port 5173 is not forwarded: {closing_listener_failure_text}"),
        })
    );
    assert_eq!(accepted_count.load(Ordering::SeqCst), 2);
    assert!(
        wait_for_accepted_count(&accepted_count, 4),
        "the worker dials again each time a retry wait runs out"
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![],
        "a retry that fails again posts no second notice"
    );
}

#[test]
fn a_lost_attach_link_clears_the_retry_and_schedules_none_after_a_failure() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let (listener_address, accepted_count) = start_closing_listener();
    let (mut forward_worker, _incoming_receiver) = build_test_forward_worker(
        AttachedForwardCarrier::new(
            build_test_server_handle(&listener_address),
            "test-fingerprint".to_string(),
            port_lock_directory.path().to_path_buf(),
        ),
        Some(ConnectionToken::generate()),
    );
    forward_worker.link_retry = Some(LinkRetry {
        delay: FIRST_LINK_RETRY_DELAY,
        due_at: Instant::now() + MAX_JOB_WAIT_DURATION,
    });

    run_test_jobs(
        &mut forward_worker,
        vec![
            ForwardWorkerJob::NoteAttachLinkLost,
            ForwardWorkerJob::SetDesiredPorts {
                desired_ports: vec![build_desired_port(5173)],
            },
        ],
    );

    assert!(
        wait_for_accepted_count(&accepted_count, 1),
        "the received set dialed once"
    );
    assert!(!forward_worker.is_attach_link_up);
    assert!(
        forward_worker.link_retry.is_none(),
        "no retry dials while the attach link is down"
    );
}

#[test]
fn only_a_failure_that_the_same_dial_can_pass_is_retryable() {
    let transport_failure = CarrierForwardError::Dial(ForwardDialError::Transport(
        koshi_ipc::error::IpcError::Disconnected,
    ));
    assert!(is_retryable_failure(&transport_failure));
    assert!(is_retryable_failure(&CarrierForwardError::LinkDropped));
    assert!(is_retryable_failure(&CarrierForwardError::Dial(
        ForwardDialError::ConnectionClosed
    )));
    assert!(is_retryable_failure(&CarrierForwardError::Start(
        StartForwardError::LinkDropped
    )));
    for (refusal_message, is_retryable) in [
        (CONNECTION_LIMIT_MESSAGE, true),
        (CONNECTION_NOT_SERVED_MESSAGE, true),
        (REMOTE_REFUSED, false),
    ] {
        assert_eq!(
            is_retryable_failure(&CarrierForwardError::Refused(refusal_message.to_string())),
            is_retryable,
            "{refusal_message}"
        );
    }
    assert!(!is_retryable_failure(&CarrierForwardError::Dial(
        ForwardDialError::UnexpectedFrame
    )));
    assert!(!is_retryable_failure(&CarrierForwardError::Start(
        StartForwardError::EndedAtStart
    )));
}

/// The next report `incoming_receiver` takes within
/// `MAX_JOB_WAIT_DURATION`.
fn receive_report(incoming_receiver: &Receiver<Incoming>) -> ForwardWorkerReport {
    match incoming_receiver.recv_timeout(MAX_JOB_WAIT_DURATION) {
        Ok(Incoming::ForwardWorkerReport(forward_worker_report)) => *forward_worker_report,
        Ok(_) => panic!("the worker sends only its reports"),
        Err(receive_error) => panic!("no report arrived: {receive_error}"),
    }
}

#[test]
fn a_port_another_forward_holds_starts_once_that_forward_lets_go() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let other_forward_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the port lock")
        .expect("the port lock is free");
    let (job_sender, incoming_receiver) = spawn_test_worker(
        port_lock_directory.path(),
        Some(ConnectionToken::generate()),
    );
    job_sender
        .send(ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
        })
        .expect("the worker takes jobs");
    assert_eq!(
        receive_report(&incoming_receiver),
        ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: "localhost:5173 is in use on this machine, so desk's 5173 (pane …a1b2, vite) \
                   is not forwarded; koshi forward -L 5174:5173"
                .to_string(),
        })
    );

    drop(other_forward_lock);
    assert_eq!(
        receive_report(&incoming_receiver),
        ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: format!(
                "desk's port 5173 is not forwarded: {}",
                read_unreachable_start_failure_text()
            ),
        }),
        "the release starts the port again, and the start reaches the link"
    );

    let (finished_sender, finished_receiver) = std::sync::mpsc::channel();
    job_sender
        .send(ForwardWorkerJob::EndAll { finished_sender })
        .expect("the worker takes jobs");
    finished_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the end-all job answers");
}

#[test]
fn a_port_lock_that_cannot_be_taken_posts_one_notice_with_the_system_sentence() {
    let test_directory = tempfile::tempdir().expect("create the test folder");
    let blocking_file_path = test_directory.path().join("blocking-file");
    std::fs::write(&blocking_file_path, b"").expect("write the blocking file");
    let port_lock_directory = blocking_file_path.join("forward-ports");
    let lock_error = ForwardPortLock::try_take(&port_lock_directory, 5173)
        .expect_err("a folder under a file cannot be created");
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(&port_lock_directory),
        Some(ConnectionToken::generate()),
    );

    run_test_jobs(
        &mut forward_worker,
        vec![ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
        }],
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: format!(
                "desk's port 5173 is not forwarded: the lock of localhost:5173 could not be \
                 taken: {lock_error}"
            ),
        })]
    );
    assert_eq!(
        forward_worker.port_release_waiting_ports,
        BTreeSet::new(),
        "a failed lock starts no wait"
    );

    forward_worker.reconcile_automatic_forwards(AutomaticForwardTrigger::ConsentChanged);
    assert_eq!(take_waiting_reports(&incoming_receiver), vec![]);
}

/// The ids of the workers listed on the release wait of `port` in
/// `port_lock_directory`, or `None` when no wait runs.
fn list_port_release_waiter_ids(port_lock_directory: &Path, port: u16) -> Option<Vec<u64>> {
    lock_port_release_waiters()
        .get(&(port_lock_directory.to_path_buf(), port))
        .map(|waiters| waiters.iter().map(|waiter| waiter.worker_id).collect())
}

/// Send `EndAll` on `job_sender` and wait for its answer.
fn end_test_worker(job_sender: &Sender<ForwardWorkerJob>) {
    let (finished_sender, finished_receiver) = std::sync::mpsc::channel();
    job_sender
        .send(ForwardWorkerJob::EndAll { finished_sender })
        .expect("the worker takes jobs");
    finished_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the end-all job answers");
}

#[test]
fn workers_share_one_release_wait_per_port_and_an_ended_worker_leaves_it() {
    let port_lock_directory = tempfile::tempdir().expect("create the port lock folder");
    let other_forward_lock = ForwardPortLock::try_take(port_lock_directory.path(), 5173)
        .expect("take the port lock")
        .expect("the port lock is free");
    let (first_job_sender, first_incoming_receiver) = spawn_test_worker(
        port_lock_directory.path(),
        Some(ConnectionToken::generate()),
    );
    let (second_job_sender, second_incoming_receiver) = spawn_test_worker(
        port_lock_directory.path(),
        Some(ConnectionToken::generate()),
    );
    for (job_sender, incoming_receiver) in [
        (&first_job_sender, &first_incoming_receiver),
        (&second_job_sender, &second_incoming_receiver),
    ] {
        job_sender
            .send(ForwardWorkerJob::SetDesiredPorts {
                desired_ports: vec![build_desired_port(5173)],
            })
            .expect("the worker takes jobs");
        receive_report(incoming_receiver);
    }
    let waiter_ids = list_port_release_waiter_ids(port_lock_directory.path(), 5173)
        .expect("one wait runs for the port");
    assert_eq!(waiter_ids.len(), 2, "both workers are listed on one wait");

    end_test_worker(&first_job_sender);
    assert_eq!(
        list_port_release_waiter_ids(port_lock_directory.path(), 5173),
        Some(vec![waiter_ids[1]]),
        "the ended worker is no longer listed"
    );

    drop(other_forward_lock);
    assert_eq!(
        receive_report(&second_incoming_receiver),
        ForwardWorkerReport::Notice(ForwardNotice {
            severity: koshi_core::notification::NotificationSeverity::Warning,
            text: format!(
                "desk's port 5173 is not forwarded: {}",
                read_unreachable_start_failure_text()
            ),
        }),
        "the listed worker starts the port again"
    );
    assert_eq!(
        list_port_release_waiter_ids(port_lock_directory.path(), 5173),
        None,
        "the ended wait is removed"
    );
    end_test_worker(&second_job_sender);
}
