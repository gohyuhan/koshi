//! Tests for the forward worker over a carrier whose server never answers
//! or closes each connection: the reports each job sends, how starts that
//! fail on the link settle, how ended forwards are noted, the transport
//! retry, and the end of the thread.

use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::*;

/// An address where no server listens.
const UNREACHABLE_SERVER_ADDRESS: &str = "127.0.0.1:1";

/// The longest a test waits for one worker job: 30 seconds.
const MAX_JOB_WAIT_DURATION: Duration = Duration::from_secs(30);

/// A carrier whose server never answers.
fn build_unreachable_carrier() -> AttachedForwardCarrier {
    AttachedForwardCarrier::new(
        UNREACHABLE_SERVER_ADDRESS.to_string(),
        "test-fingerprint".to_string(),
    )
}

/// A worker over an unreachable carrier for the server `desk`, whose
/// starts present `transfer_ticket`, and the queue its reports land on.
fn spawn_test_worker(
    transfer_ticket: Option<ConnectionToken>,
) -> (Sender<ForwardWorkerJob>, Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = std::sync::mpsc::sync_channel(64);
    let job_sender = spawn_forward_worker(
        build_unreachable_carrier(),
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
    let start_outcome = build_unreachable_carrier().start_forward(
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
        carrier,
        transfer_ticket_slot: Arc::new(Mutex::new(transfer_ticket)),
        automatic_forward_book: AutomaticForwardBook::new("desk".to_string()),
        ended_listen_end_inbox: Arc::new(Mutex::new(Vec::new())),
        pending_close_forward_ids: VecDeque::new(),
        incoming_sender,
        is_attach_link_up: true,
        link_retry: None,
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
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(),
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
    let (mut forward_worker, incoming_receiver) =
        build_test_forward_worker(build_unreachable_carrier(), None);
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
fn a_stop_clears_the_desired_ports_then_reports_that_the_forwards_stopped() {
    let (mut forward_worker, incoming_receiver) =
        build_test_forward_worker(build_unreachable_carrier(), None);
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
        vec![ForwardWorkerReport::AutomaticForwardsStopped]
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
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(),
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
    let (mut forward_worker, incoming_receiver) = build_test_forward_worker(
        build_unreachable_carrier(),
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
fn a_pane_forward_start_with_no_ticket_answers_that_no_ticket_stands() {
    let (mut forward_worker, incoming_receiver) =
        build_test_forward_worker(build_unreachable_carrier(), None);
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
    let (job_sender, incoming_receiver) = spawn_test_worker(None);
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
    let start_outcome =
        AttachedForwardCarrier::new(listener_address.to_string(), "test-fingerprint".to_string())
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
    let (listener_address, accepted_count) = start_closing_listener();
    let closing_listener_failure_text = read_closing_listener_start_failure_text(&listener_address);
    assert!(wait_for_accepted_count(&accepted_count, 1));
    let (incoming_sender, incoming_receiver) = std::sync::mpsc::sync_channel(64);
    let job_sender = spawn_forward_worker(
        AttachedForwardCarrier::new(listener_address, "test-fingerprint".to_string()),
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
    let (listener_address, accepted_count) = start_closing_listener();
    let (mut forward_worker, _incoming_receiver) = build_test_forward_worker(
        AttachedForwardCarrier::new(listener_address, "test-fingerprint".to_string()),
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
fn only_transport_failures_count_as_transport_failures() {
    let transport_failure = CarrierForwardError::Dial(ForwardDialError::Transport(
        koshi_ipc::error::IpcError::Disconnected,
    ));
    assert!(is_transport_failure(&transport_failure));
    assert!(is_transport_failure(&CarrierForwardError::LinkDropped));
    assert!(is_transport_failure(&CarrierForwardError::Dial(
        ForwardDialError::ConnectionClosed
    )));
    assert!(is_transport_failure(&CarrierForwardError::Start(
        StartForwardError::LinkDropped
    )));
    assert!(!is_transport_failure(&CarrierForwardError::Refused(
        "the ticket expired".to_string()
    )));
    assert!(!is_transport_failure(&CarrierForwardError::Dial(
        ForwardDialError::UnexpectedFrame
    )));
    assert!(!is_transport_failure(&CarrierForwardError::Start(
        StartForwardError::EndedAtStart
    )));
}
