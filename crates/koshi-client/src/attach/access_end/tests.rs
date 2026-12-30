//! Tests for the warning before the access to a server ends: when it is due,
//! when it is not repeated, and its exact text.

use super::*;
use crate::tests::build_test_client;

/// A grant of `lifetime_ms` milliseconds with `time_left_ms` left.
fn build_access_term(time_left_ms: u64, lifetime_ms: u64) -> Option<AccessTerm> {
    Some(AccessTerm {
        time_left_ms,
        lifetime_ms,
    })
}

/// The uptime of `uptime_ms` milliseconds.
fn build_uptime(uptime_ms: u64) -> MachineUptime {
    MachineUptime::from_millis(uptime_ms)
}

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

#[test]
fn a_grant_of_24_hours_warns_2_hours_and_24_minutes_before_its_end() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(DAY_MS, DAY_MS), build_uptime(5_000));
    let due_at_ms = 5_000 + DAY_MS - 8_640_000;

    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(due_at_ms - 1)),
        None
    );
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(due_at_ms)),
        Some(Duration::from_secs(2 * 60 * 60 + 24 * 60))
    );
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(due_at_ms + 1)),
        None
    );
}

#[test]
fn a_grant_of_30_seconds_warns_3_seconds_before_its_end() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(29_000, 30_000), build_uptime(0));

    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(25_999)),
        None
    );
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(26_000)),
        Some(Duration::from_secs(3))
    );
}

#[test]
fn a_grant_with_no_end_waits_for_no_warning() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(None, build_uptime(0));

    assert_eq!(access_end_watch.compute_next_wakeup(), None);
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(u64::MAX)),
        None
    );
}

#[test]
fn a_connection_in_the_last_tenth_warns_at_once_and_the_next_one_does_not_repeat_it() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(60_000, DAY_MS), build_uptime(1_000));
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(1_000)),
        Some(Duration::from_secs(60))
    );

    access_end_watch.take_access_term(build_access_term(50_000, DAY_MS), build_uptime(11_000));

    assert_eq!(access_end_watch.compute_next_wakeup(), None);
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(12_000)),
        None
    );
}

#[test]
fn a_new_grant_after_the_warning_warns_again_before_its_own_end() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(1_000, 30_000), build_uptime(0));
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(0)),
        Some(Duration::from_secs(1))
    );

    access_end_watch.take_access_term(build_access_term(30_000, 30_000), build_uptime(500));

    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(27_499)),
        None
    );
    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(27_500)),
        Some(Duration::from_secs(3))
    );
}

#[test]
fn a_new_grant_with_no_end_takes_a_waiting_warning_away() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(30_000, 30_000), build_uptime(0));

    access_end_watch.take_access_term(None, build_uptime(1_000));

    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(30_000)),
        None
    );
}

#[test]
fn a_warning_taken_after_the_end_has_no_time_left() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(30_000, 30_000), build_uptime(0));

    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(90_000)),
        Some(Duration::ZERO)
    );
}

#[test]
fn the_longest_numbers_a_server_can_send_stay_in_range() {
    let mut access_end_watch = AccessEndWatch::default();
    access_end_watch.take_access_term(build_access_term(u64::MAX, 0), build_uptime(u64::MAX - 1));

    assert_eq!(
        access_end_watch.take_due_warning(build_uptime(u64::MAX - 1)),
        None
    );
}

#[test]
fn the_card_names_the_server_the_time_left_and_the_steps() {
    assert_eq!(
        format_access_end_warning("desk", None, Duration::from_millis(8_639_001)),
        "access to desk ends in 2h 24m. after that, a lost link does not come back. to keep \
         access, run `koshi invite` on desk, then `koshi join --invite` here. `koshi invite \
         --expires never` gives access with no end"
    );
}

#[test]
fn the_card_of_a_grant_for_one_session_names_that_session() {
    assert_eq!(
        format_access_end_warning("desk", Some("quiet-lake"), Duration::from_secs(3)),
        "access to desk ends in 3s. after that, a lost link does not come back. to keep access, \
         run `koshi invite --session quiet-lake` on desk, then `koshi join --invite` here"
    );
}

#[test]
fn the_card_after_the_end_says_that_the_access_ended() {
    assert_eq!(
        format_access_end_warning("desk", Some("quiet-lake"), Duration::ZERO),
        "access to desk ended. a lost link does not come back. to keep access, run `koshi invite \
         --session quiet-lake` on desk, then `koshi join --invite` here"
    );
}

#[test]
fn a_due_warning_posts_one_card() {
    let mut client = build_test_client();
    let mut access_end_watch = AccessEndWatch::default();
    let current_uptime = MachineUptime::read().expect("this machine gives its uptime");
    access_end_watch.take_access_term(build_access_term(3_600_000, DAY_MS), current_uptime);

    access_end_watch.post_due_warning(&mut client, "desk", None);
    access_end_watch.post_due_warning(&mut client, "desk", None);

    let posted_cards: Vec<(NotificationSeverity, u32, bool)> = client
        .notification_history
        .list_merged_entries()
        .map(|notification_entry| {
            (
                notification_entry.severity,
                notification_entry.repeat_count,
                notification_entry
                    .text
                    .starts_with("access to desk ends in "),
            )
        })
        .collect();
    assert_eq!(posted_cards, vec![(NotificationSeverity::Warning, 1, true)]);
}
