//! Tests for the wait for an answer of the session, the end of a link after a
//! change of the network, and the detection of a sleep.

use super::*;
use std::net::{IpAddr, Ipv4Addr};

/// The round trip of every test link: 100 ms.
const TEST_ROUND_TRIP_DURATION: Duration = Duration::from_millis(100);

/// An address that no machine holds: TEST-NET-1 of RFC 5737.
const ABSENT_ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 40000);

/// The check of a link that leaves from `local_address`, and its read count.
fn build_link_check(local_address: SocketAddr) -> (LinkCheck, Arc<AtomicU64>) {
    let received_read_count = Arc::new(AtomicU64::new(7));
    (
        LinkCheck {
            local_address,
            received_read_count: Arc::clone(&received_read_count),
            answer_wait: None,
        },
        received_read_count,
    )
}

/// The check of a link that leaves from the loopback address, and its read
/// count.
fn build_loopback_link_check() -> (LinkCheck, Arc<AtomicU64>) {
    build_link_check(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000))
}

/// What is due at `current_time` on a link that took request
/// `last_written_request_id`.
fn take_step(
    link_check: &mut LinkCheck,
    last_written_request_id: u64,
    current_time: Instant,
) -> LinkCheckStep {
    link_check.take_due_step(
        TEST_ROUND_TRIP_DURATION,
        last_written_request_id,
        current_time,
    )
}

#[test]
fn a_link_with_nothing_asked_waits_for_nothing() {
    let (mut link_check, _received_read_count) = build_loopback_link_check();
    let current_time = Instant::now() + Duration::from_secs(600);

    assert_eq!(
        take_step(&mut link_check, 0, current_time),
        LinkCheckStep::Wait
    );
    assert_eq!(link_check.find_no_answer_seconds(current_time), None);
    assert_eq!(link_check.compute_next_wakeup(current_time), None);
}

#[test]
fn typed_input_with_no_answer_asks_after_3_seconds_and_shows_after_5() {
    let (mut link_check, _received_read_count) = build_loopback_link_check();
    let typed_at = Instant::now();
    link_check.note_request_sent(None, typed_at);
    // A key typed after the first one does not start the wait again.
    link_check.note_request_sent(None, typed_at + Duration::from_secs(2));

    let before_check = typed_at + Duration::from_millis(2999);
    assert_eq!(
        take_step(&mut link_check, 3, before_check),
        LinkCheckStep::Wait
    );
    assert_eq!(
        link_check.compute_next_wakeup(before_check),
        Some(Duration::from_millis(1))
    );
    let check_at = typed_at + Duration::from_secs(3);
    assert_eq!(
        take_step(&mut link_check, 3, check_at),
        LinkCheckStep::SendCheck
    );
    link_check.note_request_sent(Some(4), check_at);
    assert_eq!(
        take_step(&mut link_check, 4, check_at),
        LinkCheckStep::Wait,
        "one check goes out"
    );
    assert_eq!(
        link_check.compute_next_wakeup(check_at),
        Some(Duration::from_secs(2))
    );

    assert_eq!(
        link_check.find_no_answer_seconds(typed_at + Duration::from_millis(4999)),
        None
    );
    assert_eq!(
        link_check.find_no_answer_seconds(typed_at + Duration::from_secs(5)),
        Some(5)
    );
    assert_eq!(
        link_check.compute_next_wakeup(typed_at + Duration::from_millis(5400)),
        Some(Duration::from_millis(600)),
        "the number counts up at the next whole second"
    );
    let much_later = typed_at + Duration::from_secs(29);
    assert_eq!(link_check.find_no_answer_seconds(much_later), Some(29));
    assert_eq!(
        take_step(&mut link_check, 4, much_later),
        LinkCheckStep::Wait,
        "with no change of the network the link timeout ends the link"
    );
}

#[test]
fn a_byte_or_the_answer_of_the_session_ends_the_wait() {
    let (mut link_check, received_read_count) = build_loopback_link_check();
    let typed_at = Instant::now();
    link_check.note_request_sent(None, typed_at);
    received_read_count.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        take_step(&mut link_check, 3, typed_at + Duration::from_secs(4)),
        LinkCheckStep::Wait
    );
    assert_eq!(link_check.answer_wait, None);

    link_check.note_request_sent(Some(9), typed_at);
    link_check.note_round_trip_answer(8);
    assert!(
        link_check.answer_wait.is_some(),
        "the answer to another request"
    );
    link_check.note_round_trip_answer(9);
    assert_eq!(link_check.answer_wait, None);
}

#[test]
fn a_link_that_answers_after_a_network_change_stays() {
    let (mut link_check, _received_read_count) = build_loopback_link_check();
    let changed_at = Instant::now();

    assert!(link_check.note_network_change(TEST_ROUND_TRIP_DURATION, changed_at));
    assert_eq!(
        take_step(&mut link_check, 3, changed_at),
        LinkCheckStep::SendCheck,
        "the check goes out at once"
    );
    link_check.note_request_sent(Some(4), changed_at);
    link_check.note_round_trip_answer(4);

    assert_eq!(
        take_step(&mut link_check, 4, changed_at + Duration::from_secs(60)),
        LinkCheckStep::Wait
    );
    assert_eq!(link_check.answer_wait, None);
}

#[test]
fn a_link_with_no_answer_after_a_network_change_ends_after_2_seconds_and_a_round_trip() {
    let (mut link_check, _received_read_count) = build_loopback_link_check();
    let changed_at = Instant::now();
    assert!(link_check.note_network_change(TEST_ROUND_TRIP_DURATION, changed_at));
    link_check.note_request_sent(Some(4), changed_at);
    // An address that flaps does not give the link more time.
    assert!(link_check.note_network_change(
        TEST_ROUND_TRIP_DURATION,
        changed_at + Duration::from_secs(1)
    ));

    let before_end = changed_at + Duration::from_millis(2099);
    assert_eq!(
        take_step(&mut link_check, 4, before_end),
        LinkCheckStep::Wait
    );
    assert_eq!(
        link_check.compute_next_wakeup(before_end),
        Some(Duration::from_millis(1))
    );
    assert_eq!(
        take_step(&mut link_check, 4, changed_at + Duration::from_millis(2100)),
        LinkCheckStep::LeaveLink
    );
}

#[test]
fn bytes_after_a_network_change_give_a_busy_link_its_time_again() {
    let (mut link_check, received_read_count) = build_loopback_link_check();
    let changed_at = Instant::now();
    assert!(link_check.note_network_change(TEST_ROUND_TRIP_DURATION, changed_at));
    link_check.note_request_sent(Some(4), changed_at);

    received_read_count.fetch_add(1, Ordering::SeqCst);
    let read_at = changed_at + Duration::from_secs(2);
    assert_eq!(take_step(&mut link_check, 4, read_at), LinkCheckStep::Wait);

    assert_eq!(
        take_step(&mut link_check, 4, read_at + Duration::from_millis(2099)),
        LinkCheckStep::Wait
    );
    assert_eq!(
        take_step(&mut link_check, 4, read_at + Duration::from_millis(2100)),
        LinkCheckStep::LeaveLink,
        "bytes from before the change do not keep a dead link"
    );
}

#[test]
fn a_check_behind_a_long_paste_does_not_end_the_link() {
    let (mut link_check, _received_read_count) = build_loopback_link_check();
    let changed_at = Instant::now();
    assert!(link_check.note_network_change(TEST_ROUND_TRIP_DURATION, changed_at));
    link_check.note_request_sent(Some(4), changed_at);

    let due_at = changed_at + Duration::from_millis(2100);
    assert_eq!(
        take_step(&mut link_check, 3, due_at),
        LinkCheckStep::Wait,
        "the link still writes request 3"
    );
    assert_eq!(
        take_step(&mut link_check, 4, due_at + Duration::from_millis(2100)),
        LinkCheckStep::LeaveLink
    );
}

#[test]
fn a_link_from_an_address_this_machine_lost_ends_at_once() {
    let (mut link_check, _received_read_count) = build_link_check(ABSENT_ADDRESS);

    assert!(!link_check.note_network_change(TEST_ROUND_TRIP_DURATION, Instant::now()));
}

#[test]
fn a_wait_that_took_longer_than_the_machine_was_awake_holds_a_sleep() {
    let ten_seconds = Some(Duration::from_secs(10));
    for (uptime_ms, clock_ms, wait_duration, expected_sleep_ms) in [
        // Awake: the uptime and the clock agree.
        (10_000, 10_000, ten_seconds, None),
        (10_000, 10_000, None, None),
        // Linux and macOS: the clock stands still in the sleep.
        (610_000, 4_000, ten_seconds, Some(606_000)),
        (610_000, 4_000, None, Some(606_000)),
        // Windows: the clock counts the sleep, and the wait was shorter.
        (610_000, 610_000, ten_seconds, Some(600_000)),
        // A wait that ends 5 seconds late is a busy machine.
        (15_000, 15_000, ten_seconds, None),
        (15_001, 15_001, ten_seconds, Some(5_001)),
        // The uptime is read a moment before the clock.
        (9_999, 10_000, None, None),
    ] {
        assert_eq!(
            find_sleep_in_wait(
                Duration::from_millis(uptime_ms),
                Duration::from_millis(clock_ms),
                wait_duration
            ),
            expected_sleep_ms.map(Duration::from_millis),
            "{uptime_ms} ms of uptime, {clock_ms} ms on the clock, a wait of {wait_duration:?}"
        );
    }
}
