//! How many reads run at a time, what a late one gives, and what the drop of
//! the reads ends.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use koshi_core::ids::SessionId;

use super::*;

/// How long a test waits for something that must happen.
const WAIT_DURATION: Duration = Duration::from_secs(10);

/// How long a test watches for something that must not happen.
const QUIET_DURATION: Duration = Duration::from_millis(100);

/// Block until `transfer_stop` stops or `is_released` is set.
fn wait_for_end(transfer_stop: &TransferStop, is_released: &AtomicBool) {
    while !transfer_stop.get_stop_flag().load(Ordering::SeqCst)
        && !is_released.load(Ordering::SeqCst)
    {
        thread::sleep(Duration::from_millis(1));
    }
}

fn build_answer() -> MachineUpdate {
    MachineUpdate {
        read_state: MachineReadState::Answered,
        sessions: Vec::new(),
        can_start_session: true,
        unanswered_session_count: 0,
    }
}

#[test]
fn at_most_16_of_21_machines_are_read_at_a_time_and_every_one_is_answered() {
    let is_released = Arc::new(AtomicBool::new(false));
    let (started_sender, started_receiver) = mpsc::channel();
    let started_sender = Mutex::new(started_sender);
    let (report_sender, report_receiver) = mpsc::channel();
    let read_release = Arc::clone(&is_released);
    let session_list_reads = SessionListReads::start_with_read(
        move |machine_index, transfer_stop, _| {
            let _ = started_sender.lock().unwrap().send(machine_index);
            wait_for_end(transfer_stop, &read_release);
            build_answer()
        },
        WAIT_DURATION,
        thread::Builder::new,
        move |machine_index, machine_update| {
            let _ = report_sender.send((machine_index, machine_update.read_state));
        },
    )
    .unwrap();

    session_list_reads.read_machines((0..21).collect());

    let mut started_machine_indexes: Vec<usize> = (0..16)
        .map(|_| started_receiver.recv_timeout(WAIT_DURATION).unwrap())
        .collect();
    started_machine_indexes.sort_unstable();
    assert_eq!(started_machine_indexes, (0..16).collect::<Vec<usize>>());
    assert!(started_receiver.recv_timeout(QUIET_DURATION).is_err());

    is_released.store(true, Ordering::SeqCst);
    let mut answered_machine_indexes = Vec::new();
    while answered_machine_indexes.len() < 21 {
        let (machine_index, read_state) = report_receiver.recv_timeout(WAIT_DURATION).unwrap();
        if read_state == MachineReadState::Answered {
            answered_machine_indexes.push(machine_index);
        }
    }
    answered_machine_indexes.sort_unstable();
    assert_eq!(answered_machine_indexes, (0..21).collect::<Vec<usize>>());
}

#[test]
fn a_read_past_its_time_limit_says_no_answer_once_and_is_stopped() {
    let (ended_sender, ended_receiver) = mpsc::channel();
    let ended_sender = Mutex::new(ended_sender);
    let (report_sender, report_receiver) = mpsc::channel();
    let session_list_reads = SessionListReads::start_with_read(
        move |_, transfer_stop, report_session| {
            wait_for_end(transfer_stop, &AtomicBool::new(false));
            // What a stopped read still gives is not reported.
            report_session(ListedSession {
                session_id: SessionId::new(),
                session_name: "late".to_string(),
                tabs: Vec::new(),
                is_waiting: false,
                owner_user_id: None,
            });
            let _ = ended_sender.lock().unwrap().send(());
            build_answer()
        },
        Duration::from_millis(50),
        thread::Builder::new,
        move |_, machine_update| {
            let _ = report_sender.send(machine_update);
        },
    )
    .unwrap();

    session_list_reads.read_machines(vec![1]);

    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineUpdate::reading(Vec::new())
    );
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineUpdate::failed("no answer")
    );
    ended_receiver.recv_timeout(WAIT_DURATION).unwrap();
    assert!(report_receiver.recv_timeout(QUIET_DURATION).is_err());
}

#[test]
fn a_machine_that_is_being_read_gets_no_second_read_and_is_read_again_after_it() {
    let is_released = Arc::new(AtomicBool::new(false));
    let read_count = Arc::new(AtomicUsize::new(0));
    let (report_sender, report_receiver) = mpsc::channel();
    let (read_release, counted_reads) = (Arc::clone(&is_released), Arc::clone(&read_count));
    let session_list_reads = SessionListReads::start_with_read(
        move |_, transfer_stop, _| {
            counted_reads.fetch_add(1, Ordering::SeqCst);
            wait_for_end(transfer_stop, &read_release);
            build_answer()
        },
        WAIT_DURATION,
        thread::Builder::new,
        move |_, machine_update| {
            let _ = report_sender.send(machine_update.read_state);
        },
    )
    .unwrap();

    session_list_reads.read_machines(vec![1]);
    session_list_reads.read_machines(vec![1, 1]);
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineReadState::Reading
    );
    assert!(report_receiver.recv_timeout(QUIET_DURATION).is_err());
    assert_eq!(read_count.load(Ordering::SeqCst), 1);

    is_released.store(true, Ordering::SeqCst);
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineReadState::Answered
    );
    session_list_reads.read_machines(vec![1]);
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineReadState::Reading
    );
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineReadState::Answered
    );
    assert_eq!(read_count.load(Ordering::SeqCst), 2);
}

#[test]
fn the_drop_of_the_reads_stops_every_read_and_nothing_is_reported_after_it() {
    let (ended_sender, ended_receiver) = mpsc::channel();
    let ended_sender = Mutex::new(ended_sender);
    let (started_sender, started_receiver) = mpsc::channel();
    let started_sender = Mutex::new(started_sender);
    let (report_sender, report_receiver) = mpsc::channel();
    let session_list_reads = SessionListReads::start_with_read(
        move |_, transfer_stop, _| {
            let _ = started_sender.lock().unwrap().send(());
            wait_for_end(transfer_stop, &AtomicBool::new(false));
            let _ = ended_sender.lock().unwrap().send(());
            build_answer()
        },
        WAIT_DURATION,
        thread::Builder::new,
        move |machine_index, _| {
            let _ = report_sender.send(machine_index);
        },
    )
    .unwrap();
    session_list_reads.read_machines(vec![0, 1]);
    for _ in 0..2 {
        report_receiver.recv_timeout(WAIT_DURATION).unwrap();
        started_receiver.recv_timeout(WAIT_DURATION).unwrap();
    }

    drop(session_list_reads);

    for _ in 0..2 {
        ended_receiver.recv_timeout(WAIT_DURATION).unwrap();
    }
    // The scheduling thread ended, so its report is gone with it.
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_read_that_panics_fails_its_machine_and_frees_its_place() {
    let (report_sender, report_receiver) = mpsc::channel();
    let session_list_reads = SessionListReads::start_with_read(
        |machine_index, _, _| {
            assert!(machine_index != 1, "the read of machine 1 panics");
            build_answer()
        },
        WAIT_DURATION,
        thread::Builder::new,
        move |_, machine_update| {
            let _ = report_sender.send(machine_update);
        },
    )
    .unwrap();

    session_list_reads.read_machines(vec![1]);

    report_receiver.recv_timeout(WAIT_DURATION).unwrap();
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineUpdate::failed("the read stopped on an internal error")
    );
    session_list_reads.read_machines(vec![1]);
    assert_eq!(
        report_receiver.recv_timeout(WAIT_DURATION).unwrap(),
        MachineUpdate::reading(Vec::new())
    );
}

#[test]
fn a_read_whose_thread_does_not_start_fails_its_machine_and_frees_its_place() {
    let (report_sender, report_receiver) = mpsc::channel();
    let session_list_reads = SessionListReads::start_with_read(
        |_, _, _| build_answer(),
        WAIT_DURATION,
        // No machine can give a thread this much stack.
        || thread::Builder::new().stack_size(1 << 60),
        move |machine_index, machine_update| {
            let _ = report_sender.send((machine_index, machine_update));
        },
    )
    .unwrap();

    session_list_reads.read_machines((0..20).collect());

    let mut failed_machine_count = 0;
    while failed_machine_count < 20 {
        let (_, machine_update) = report_receiver.recv_timeout(WAIT_DURATION).unwrap();
        if machine_update != MachineUpdate::reading(Vec::new()) {
            assert_eq!(
                machine_update,
                MachineUpdate::failed("the read could not start")
            );
            failed_machine_count += 1;
        }
    }
}
