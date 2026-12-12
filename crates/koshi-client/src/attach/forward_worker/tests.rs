//! Tests for the forward worker thread over a carrier whose server never
//! answers: the reports each job sends, how starts that fail on the link
//! settle, and the end of the thread.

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

/// Queue a `SetDesiredPorts` job and wait until its reconcile finished.
fn set_desired_ports_and_wait(
    job_sender: &Sender<ForwardWorkerJob>,
    desired_ports: Vec<PaneListeningPort>,
    trigger: AutomaticForwardTrigger,
) {
    let (finished_sender, finished_receiver) = std::sync::mpsc::channel();
    job_sender
        .send(ForwardWorkerJob::SetDesiredPorts {
            desired_ports,
            trigger,
            finished_sender: Some(finished_sender),
        })
        .expect("the worker takes jobs");
    finished_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the reconcile finishes");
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
fn starts_that_fail_on_the_link_post_one_notice_and_wait_for_the_next_received_set() {
    let (job_sender, incoming_receiver) = spawn_test_worker(Some(ConnectionToken::generate()));
    let both_ports = vec![build_desired_port(5173), build_desired_port(8000)];
    let failed_notice = ForwardWorkerReport::Notice(ForwardNotice {
        severity: koshi_core::notification::NotificationSeverity::Warning,
        text: format!(
            "desk's ports 5173, 8000 are not forwarded: {}",
            read_unreachable_start_failure_text()
        ),
    });

    set_desired_ports_and_wait(
        &job_sender,
        both_ports.clone(),
        AutomaticForwardTrigger::ReceivedPorts,
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![failed_notice.clone()]
    );

    set_desired_ports_and_wait(
        &job_sender,
        both_ports.clone(),
        AutomaticForwardTrigger::ConsentChanged,
    );
    assert_eq!(take_waiting_reports(&incoming_receiver), vec![]);

    set_desired_ports_and_wait(
        &job_sender,
        both_ports,
        AutomaticForwardTrigger::ReceivedPorts,
    );
    assert_eq!(
        take_waiting_reports(&incoming_receiver),
        vec![failed_notice]
    );
}

#[test]
fn a_terminal_with_no_ticket_marks_each_start_link_failed() {
    let (job_sender, incoming_receiver) = spawn_test_worker(None);
    set_desired_ports_and_wait(
        &job_sender,
        vec![build_desired_port(5173)],
        AutomaticForwardTrigger::ReceivedPorts,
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
fn a_pane_forward_start_answers_the_session_with_its_failure() {
    let (job_sender, incoming_receiver) = spawn_test_worker(Some(ConnectionToken::generate()));
    job_sender
        .send(ForwardWorkerJob::StartPaneForward {
            forward_start_request_id: 41,
            direction: ForwardDirection::ViewerListen,
            listen_end: build_automatic_listen_end(5173),
            connect_end: build_test_connect_end(5173),
        })
        .expect("the worker takes jobs");
    let incoming_event = incoming_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the answer arrives");
    let Incoming::ForwardWorkerReport(forward_worker_report) = incoming_event else {
        panic!("the worker sends only its reports");
    };
    assert_eq!(
        *forward_worker_report,
        ForwardWorkerReport::PaneForwardStartAnswer {
            forward_start_request_id: 41,
            outcome: ForwardStartOutcome::Refused {
                message: read_unreachable_start_failure_text(),
            },
        }
    );
}

#[test]
fn a_pane_forward_start_with_no_ticket_answers_that_no_ticket_stands() {
    let (job_sender, incoming_receiver) = spawn_test_worker(None);
    job_sender
        .send(ForwardWorkerJob::StartPaneForward {
            forward_start_request_id: 41,
            direction: ForwardDirection::ViewerListen,
            listen_end: build_automatic_listen_end(5173),
            connect_end: build_test_connect_end(5173),
        })
        .expect("the worker takes jobs");
    let incoming_event = incoming_receiver
        .recv_timeout(MAX_JOB_WAIT_DURATION)
        .expect("the answer arrives");
    let Incoming::ForwardWorkerReport(forward_worker_report) = incoming_event else {
        panic!("the worker sends only its reports");
    };
    assert_eq!(
        *forward_worker_report,
        ForwardWorkerReport::PaneForwardStartAnswer {
            forward_start_request_id: 41,
            outcome: ForwardStartOutcome::Refused {
                message: NO_TICKET_TEXT.to_string(),
            },
        }
    );
}

#[test]
fn end_all_answers_after_every_earlier_job_and_ends_the_thread() {
    let (job_sender, incoming_receiver) = spawn_test_worker(None);
    job_sender
        .send(ForwardWorkerJob::SetDesiredPorts {
            desired_ports: vec![build_desired_port(5173)],
            trigger: AutomaticForwardTrigger::ReceivedPorts,
            finished_sender: None,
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
    let _ = job_sender.send(ForwardWorkerJob::SetDesiredPorts {
        desired_ports: Vec::new(),
        trigger: AutomaticForwardTrigger::ConsentChanged,
        finished_sender: Some(late_finished_sender),
    });
    assert_eq!(
        late_finished_receiver.recv_timeout(MAX_JOB_WAIT_DURATION),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
        "the thread ended, so a later job is dropped unrun"
    );
}
