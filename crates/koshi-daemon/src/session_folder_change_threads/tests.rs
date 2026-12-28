//! Tests for the threads that run the changes of a mounted session folder.

use std::sync::mpsc;
use std::thread::ThreadId;

use super::*;

/// Run one change with a wait limit of 5 seconds. Gives the thread it ran on
/// and the wait limit it got.
fn run_one_change(change_threads: &ChangeThreads) -> (ThreadId, Option<Duration>) {
    let (change_sender, change_receiver) = mpsc::channel();
    change_threads.run(Some(Duration::from_secs(5)), move |send_wait_limit| {
        let _ = change_sender.send((std::thread::current().id(), send_wait_limit));
    });
    change_receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the change runs")
}

#[test]
fn a_change_without_a_free_thread_runs_on_its_request_thread_and_does_not_wait() {
    let request_thread_id = std::thread::current().id();
    let change_threads = ChangeThreads::default();
    let mut thread_places: Vec<ChangeThreadPlace> = (1..MAX_CHANGE_THREAD_COUNT)
        .map(|_| change_threads.take_place().expect("a place is free"))
        .collect();

    let (thread_id, send_wait_limit) = run_one_change(&change_threads);
    assert_ne!(thread_id, request_thread_id);
    assert_eq!(send_wait_limit, Some(Duration::from_secs(5)));

    while change_threads.running_thread_count.load(Ordering::SeqCst) == MAX_CHANGE_THREAD_COUNT {
        std::thread::yield_now();
    }
    thread_places.push(
        change_threads
            .take_place()
            .expect("the place is free again"),
    );
    assert_eq!(
        run_one_change(&change_threads),
        (request_thread_id, Some(Duration::ZERO))
    );
    assert_eq!(
        change_threads.running_thread_count.load(Ordering::SeqCst),
        MAX_CHANGE_THREAD_COUNT
    );

    thread_places.pop();
    assert_ne!(run_one_change(&change_threads).0, request_thread_id);
}
