//! When a check ends a link.

use super::*;

/// The counts of a link whose socket took `written` bytes, of which the peer
/// acknowledged `acknowledged`.
fn counts(written: u64, acknowledged: u64) -> SentByteCounts {
    SentByteCounts {
        written_byte_count: written,
        acknowledged_byte_count: acknowledged,
    }
}

fn after(start: Instant, milliseconds: u64) -> Instant {
    start + Duration::from_millis(milliseconds)
}

#[test]
fn an_idle_link_with_no_answer_is_silent_after_one_window() {
    let start = Instant::now();
    let mut link_check = LinkCheck::start(start, 7, counts(100, 100));
    assert_eq!(
        link_check.judge(after(start, 1499), 7, counts(120, 100), Duration::ZERO),
        LinkCheckVerdict::Wait(Duration::from_millis(1))
    );
    // The acknowledged probe alone is no answer.
    assert_eq!(
        link_check.judge(after(start, 1500), 7, counts(120, 120), Duration::ZERO),
        LinkCheckVerdict::Silent
    );
}

#[test]
fn a_byte_from_the_peer_ends_the_check() {
    let start = Instant::now();
    let mut link_check = LinkCheck::start(start, 7, counts(100, 100));
    assert_eq!(
        link_check.judge(after(start, 9000), 8, counts(120, 100), Duration::ZERO),
        LinkCheckVerdict::Answered
    );
}

#[test]
fn an_upload_that_still_moves_is_not_silent() {
    let start = Instant::now();
    let mut link_check = LinkCheck::start(start, 7, counts(1_000_000, 100_000));
    for (milliseconds, acknowledged) in [(1500, 148_000), (3000, 196_000), (4500, 244_000)] {
        assert_eq!(
            link_check.judge(
                after(start, milliseconds),
                7,
                counts(1_100_000, acknowledged),
                Duration::ZERO
            ),
            LinkCheckVerdict::Wait(Duration::from_millis(1500))
        );
    }
    assert_eq!(
        link_check.judge(
            after(start, 6000),
            7,
            counts(1_100_000, 244_000),
            Duration::ZERO
        ),
        LinkCheckVerdict::Silent
    );
}

#[test]
fn a_long_round_trip_gets_a_window_of_two_round_trips() {
    let start = Instant::now();
    let round_trip = Duration::from_secs(4);
    let mut link_check = LinkCheck::start(start, 7, counts(100, 100));
    assert_eq!(
        link_check.judge(after(start, 7999), 7, counts(120, 120), round_trip),
        LinkCheckVerdict::Wait(Duration::from_millis(1))
    );
    assert_eq!(
        link_check.judge(after(start, 8000), 7, counts(120, 120), round_trip),
        LinkCheckVerdict::Silent
    );
}
