//! Tests for `NotificationHistory`: the viewer's own posts, the session's
//! queue and posts, stale and foreign input, the history bound, the unread
//! and dropped counts, clearing, the center's state, its selected card and
//! its slide, and the toast previews arrivals queue: none for a pane the
//! frame draws or a pane a queue lists as waiting no more, and a withdraw for
//! a pane that stops waiting or closes.

use std::time::{Duration, Instant, SystemTime};

use koshi_core::attention::AttentionReasonKind;
use koshi_core::ids::PaneId;
use koshi_core::notification::{
    NotificationSource, MAX_NOTIFICATION_TEXT_BYTE_COUNT, MAX_QUEUED_NOTIFICATION_COUNT,
    NOTIFICATION_CUT_MARK,
};

use super::*;

/// `seconds` after the Unix epoch.
fn compute_time_after_unix_epoch(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

/// A session id and an empty queue that session owns.
fn create_session_queue() -> (SessionId, NotificationQueue) {
    let session_id = SessionId::new();
    (
        session_id,
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id)),
    )
}

/// Post `text` as an `Error` that reports on no client to `session_queue`
/// and return what the session sends for it: the revision and the entry.
fn post_to_session(session_queue: &mut NotificationQueue, text: &str) -> (u64, NotificationEntry) {
    post_to_session_about_subject(session_queue, text, None)
}

/// Post `text` as an `Error` that reports on `subject` to `session_queue`
/// and return what the session sends for it: the revision and the entry.
fn post_to_session_about_subject(
    session_queue: &mut NotificationQueue,
    text: &str,
    subject: Option<NotificationSubject>,
) -> (u64, NotificationEntry) {
    let posted_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Error,
            text,
            subject,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
        )
        .clone();
    (session_queue.get_revision(), posted_entry)
}

/// What the shown toast of `notification_history` shows, and the thousandths
/// of its width past its side edge, or `None` while no toast shows.
fn find_shown_toast_content(
    notification_history: &NotificationHistory,
) -> Option<(NotificationToastContent<'_>, u16)> {
    notification_history
        .find_shown_toast()
        .map(|(shown_toast, hidden_per_mille)| (shown_toast.toast_content, hidden_per_mille))
}

/// The texts of `notification_history`, oldest arrival first, each with its
/// repeat count.
fn list_merged_texts_with_repeat_counts(
    notification_history: &NotificationHistory,
) -> Vec<(String, u32)> {
    notification_history
        .list_merged_entries()
        .map(|merged_entry| (merged_entry.text.clone(), merged_entry.repeat_count))
        .collect()
}

#[test]
fn an_own_post_is_held_and_a_repeat_merges_into_it() {
    let client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(client_id);

    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "core:resize-pane-left: below minimum size",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "core:resize-pane-left: below minimum size",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );

    let merged_entries: Vec<&NotificationEntry> =
        notification_history.list_merged_entries().collect();
    assert_eq!(merged_entries.len(), 1);
    assert_eq!(merged_entries[0].repeat_count, 2);
    assert_eq!(
        merged_entries[0].created_at,
        compute_time_after_unix_epoch(2)
    );
    assert_eq!(merged_entries[0].source, NotificationSource::Core);
    assert_eq!(
        merged_entries[0].notification_id.owner,
        NotificationQueueOwner::Client(client_id)
    );
    assert_eq!(merged_entries[0].notification_id.sequence, 0);
}

#[test]
fn an_own_post_of_several_repeats_merges_them_all_and_shows_one_toast() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "core:resize-pane-left: below minimum size",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );

    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "core:resize-pane-left: below minimum size",
        NonZeroU32::new(3).expect("3 is not zero"),
        compute_time_after_unix_epoch(2),
        true,
    );

    let newest_entry = get_newest_entry(&notification_history);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("core:resize-pane-left: below minimum size".to_string(), 4)]
    );
    assert_eq!(newest_entry.created_at, compute_time_after_unix_epoch(2));
    assert_eq!(notification_history.get_unread_entry_count(), 1);
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&newest_entry), 1000))
    );
}

#[test]
fn a_replacing_post_takes_the_place_the_toast_and_the_selection_of_the_replaced_entry() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "older",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        false,
    );
    let post_replacing = |notification_history: &mut NotificationHistory,
                          replaced_notification_id: Option<NotificationId>,
                          text: &str,
                          should_show_toasts: bool| {
        notification_history.post_replacing_core_entry(
            replaced_notification_id,
            NotificationSeverity::Info,
            text,
            compute_time_after_unix_epoch(2),
            should_show_toasts,
        )
    };
    let unread_entry_count = notification_history.get_unread_entry_count();
    let first_id = post_replacing(&mut notification_history, None, "first", true);
    let second_id = post_replacing(&mut notification_history, Some(first_id), "second", false);
    assert_eq!(
        list_merged_texts(&notification_history),
        vec!["older".to_string(), "second".to_string()]
    );
    assert_eq!(
        notification_history.get_unread_entry_count(),
        unread_entry_count + 1
    );
    let newest_entry = get_newest_entry(&notification_history);
    assert_eq!(newest_entry.notification_id, second_id);
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&newest_entry), 1000)),
        "the toast of the first entry shows the second one"
    );

    notification_history.open_notification_center(true);
    notification_history.select_entry(second_id);
    let third_id = post_replacing(&mut notification_history, Some(second_id), "third", false);
    assert_eq!(
        find_selected_text(&notification_history),
        Some("third".to_string())
    );

    notification_history.clear_merged_entries();
    let fourth_id = post_replacing(&mut notification_history, Some(third_id), "fourth", false);
    let repeated_id = post_replacing(&mut notification_history, Some(fourth_id), "fourth", false);
    assert_eq!(repeated_id, fourth_id);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("fourth".to_string(), 2)],
        "a cleared entry replaces nothing, and an equal text merges"
    );
}

#[test]
fn dropped_entries_add_to_the_dropped_count_and_none_changes_nothing() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let revision_before = notification_history.get_revision();

    notification_history.add_dropped_entries(0);
    assert_eq!(notification_history.get_revision(), revision_before);
    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        0
    );

    notification_history.add_dropped_entries(2);
    notification_history.add_dropped_entries(u64::MAX);
    assert_ne!(notification_history.get_revision(), revision_before);
    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        u64::MAX
    );
}

#[test]
fn an_own_repeat_moves_to_the_newest_place() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    post_to_session(&mut session_queue, "pane …a1b2 exited 101");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("pane …a1b2 exited 101".to_string(), 1),
            ("a".to_string(), 2)
        ]
    );
}

#[test]
fn a_session_queue_adds_its_entries_oldest_first() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "first");
    post_to_session(&mut session_queue, "second");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("first".to_string(), 1), ("second".to_string(), 1)]
    );
}

#[test]
fn a_resync_of_entries_already_held_adds_nothing() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "first");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue again");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("first".to_string(), 1)]
    );
}

#[test]
fn posts_at_the_last_sequence_saturate_the_dropped_count() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    let (revision, mut last_entry) = post_to_session(&mut session_queue, "last");
    last_entry.notification_id.sequence = u64::MAX;

    notification_history
        .take_session_post(revision, last_entry.clone(), &|_| false, true)
        .expect("take the post at the last sequence");
    notification_history
        .take_session_post(revision + 1, last_entry, &|_| false, true)
        .expect("take the post at the last sequence again");

    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        u64::MAX
    );
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("last".to_string(), 1)]
    );
}

#[test]
fn a_viewer_that_missed_posts_holds_every_entry_after_a_resync() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    let (revision, first_entry) = post_to_session(&mut session_queue, "first");
    notification_history
        .take_session_post(revision, first_entry, &|_| false, true)
        .expect("take the first post");
    post_to_session(&mut session_queue, "second");
    post_to_session(&mut session_queue, "third");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("first".to_string(), 1),
            ("second".to_string(), 1),
            ("third".to_string(), 1)
        ]
    );
}

#[test]
fn a_session_post_merged_into_a_held_entry_replaces_it_at_the_newest_place() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "a");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "own",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );

    let (revision, merged_entry) = post_to_session(&mut session_queue, "a");
    notification_history
        .take_session_post(revision, merged_entry, &|_| false, true)
        .expect("take the post");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("own".to_string(), 1), ("a".to_string(), 2)]
    );
}

#[test]
fn a_queue_older_than_the_one_taken_is_left_untaken() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "first");
    let older_queue = session_queue.clone();
    post_to_session(&mut session_queue, "first");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the newer queue");

    notification_history
        .take_session_queue(session_id, &older_queue, &[], &|_| false, true)
        .expect("leave the older queue");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("first".to_string(), 2)]
    );
}

#[test]
fn a_post_not_above_the_revision_taken_is_dropped() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    let (revision, stale_entry) = post_to_session(&mut session_queue, "stale");
    post_to_session(&mut session_queue, "kept");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    let mut changed_entry = stale_entry;
    changed_entry.repeat_count = 9;

    notification_history
        .take_session_post(revision, changed_entry, &|_| false, true)
        .expect("drop the stale post");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("stale".to_string(), 1), ("kept".to_string(), 1)]
    );
}

#[test]
fn a_post_above_the_revision_taken_that_carries_an_older_entry_changes_no_entry() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    let (_, older_entry) = post_to_session(&mut session_queue, "older");
    let (revision, _) = post_to_session(&mut session_queue, "newer");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    notification_history
        .take_session_post(revision + 1, older_entry, &|_| false, true)
        .expect("take the post");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("older".to_string(), 1), ("newer".to_string(), 1)]
    );
    assert_eq!(notification_history.get_unread_entry_count(), 0);
}

#[test]
fn a_queue_of_a_new_epoch_keeps_every_entry_held() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "before the restart");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the first epoch");
    let mut restarted_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    post_to_session(&mut restarted_queue, "after the restart");

    notification_history
        .take_session_queue(session_id, &restarted_queue, &[], &|_| false, true)
        .expect("take the new epoch");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("before the restart".to_string(), 1),
            ("after the restart".to_string(), 1)
        ]
    );
    let (revision, posted_entry) = post_to_session(&mut restarted_queue, "posted in the new epoch");
    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take a post of the new epoch");
    assert_eq!(notification_history.list_merged_entries().count(), 3);
}

#[test]
fn an_entry_of_the_own_queue_and_one_of_the_session_queue_never_collide() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history.post_core_entry(
        NotificationSeverity::Error,
        "same",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    post_to_session(&mut session_queue, "same");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    let sequences: Vec<u64> = notification_history
        .list_merged_entries()
        .map(|merged_entry| merged_entry.notification_id.sequence)
        .collect();
    assert_eq!(sequences, vec![0, 0]);
}

#[test]
fn a_queue_of_another_session_is_refused() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (_, mut other_queue) = create_session_queue();
    post_to_session(&mut other_queue, "elsewhere");

    let take_result = notification_history.take_session_queue(
        SessionId::new(),
        &other_queue,
        &[],
        &|_| false,
        true,
    );

    assert_eq!(
        take_result,
        Err(NotificationTakeError::ForeignQueue {
            owner: other_queue.get_owner()
        })
    );
    assert_eq!(notification_history.list_merged_entries().count(), 0);
}

#[test]
fn a_queue_that_fails_its_own_check_is_refused() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    let (_, posted_entry) = post_to_session(&mut session_queue, "a");
    let mut forged_queue_json = serde_json::to_value(&session_queue).expect("encode");
    let mut forged_entry = posted_entry;
    forged_entry.notification_id.owner = NotificationQueueOwner::Client(ClientId::new());
    forged_queue_json["queued_entries"][0] = serde_json::to_value(&forged_entry).expect("encode");
    let forged_queue: NotificationQueue =
        serde_json::from_value(forged_queue_json).expect("decode");

    let take_result =
        notification_history.take_session_queue(session_id, &forged_queue, &[], &|_| false, true);

    assert_eq!(
        take_result,
        Err(NotificationTakeError::InvalidQueue(
            NotificationQueueError::ForeignEntry {
                notification_id: forged_entry.notification_id
            }
        ))
    );
    assert_eq!(notification_history.list_merged_entries().count(), 0);
}

#[test]
fn a_post_before_any_queue_is_refused() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (_, mut session_queue) = create_session_queue();
    let (revision, posted_entry) = post_to_session(&mut session_queue, "a");
    let posted_id = posted_entry.notification_id;

    let take_result =
        notification_history.take_session_post(revision, posted_entry, &|_| false, true);

    assert_eq!(
        take_result,
        Err(NotificationTakeError::PostWithoutQueue {
            notification_id: posted_id
        })
    );
}

#[test]
fn a_post_of_another_epoch_is_refused() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    let mut other_epoch_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    let (revision, posted_entry) = post_to_session(&mut other_epoch_queue, "a");
    let posted_id = posted_entry.notification_id;

    let take_result =
        notification_history.take_session_post(revision, posted_entry, &|_| false, true);

    assert_eq!(
        take_result,
        Err(NotificationTakeError::ForeignPost {
            notification_id: posted_id
        })
    );
    assert_eq!(notification_history.list_merged_entries().count(), 0);
}

#[test]
fn a_full_history_evicts_its_oldest_entry_and_counts_it() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());

    for posted_entry_index in 0..=MAX_MERGED_NOTIFICATION_COUNT {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            &format!("entry {posted_entry_index}"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }

    let texts = list_merged_texts_with_repeat_counts(&notification_history);
    assert_eq!(texts.len(), 256);
    assert_eq!(texts[0].0, "entry 1");
    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        1
    );
}

#[test]
fn a_session_entry_the_history_evicted_does_not_come_back_with_a_resync() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "session entry");
    post_to_session(&mut session_queue, "newest session entry");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    for posted_entry_index in 0..(MAX_MERGED_NOTIFICATION_COUNT - 1) {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            &format!("own {posted_entry_index}"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    let texts = list_merged_texts_with_repeat_counts(&notification_history);
    assert_eq!(texts.len(), 256);
    assert_eq!(texts[0].0, "newest session entry");
    assert!(!texts.iter().any(|(text, _)| text == "session entry"));
    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        1
    );
}

#[test]
fn a_repeat_of_an_evicted_entry_that_a_resync_carries_comes_back() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "repeated");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    for posted_entry_index in 0..MAX_MERGED_NOTIFICATION_COUNT {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            &format!("own {posted_entry_index}"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }
    post_to_session(&mut session_queue, "repeated");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history).last(),
        Some(&("repeated".to_string(), 2))
    );
}

#[test]
fn a_repeat_of_a_held_entry_that_a_resync_carries_moves_to_the_newest_place_as_unread() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "repeated");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "own",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.open_notification_center(true);
    notification_history.close_notification_center(true);
    post_to_session(&mut session_queue, "repeated");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    let newest_entry = get_newest_entry(&notification_history);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("own".to_string(), 1), ("repeated".to_string(), 2)]
    );
    assert_eq!(notification_history.get_unread_entry_count(), 1);
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&newest_entry), 1000))
    );
}

#[test]
fn a_post_that_takes_the_place_of_a_held_entry_replaces_its_text_in_one_card() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "pane …a1b2 killed by signal 9.");
    let disconnected_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Info,
            "bob (2) disconnected",
            Some(NotificationSubject::Client(ClientId::new())),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(2),
        )
        .clone();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    let returning_client_id = ClientId::new();
    let reconnected_entry = session_queue
        .post_core_entry_replacing(
            NotificationSeverity::Info,
            "bob (2) reconnected",
            Some(NotificationSubject::Client(returning_client_id)),
            "bob (2) disconnected",
            compute_time_after_unix_epoch(3),
        )
        .clone();

    notification_history
        .take_session_post(
            session_queue.get_revision(),
            reconnected_entry.clone(),
            &|_| false,
            true,
        )
        .expect("take the post");

    assert_eq!(
        reconnected_entry.notification_id,
        disconnected_entry.notification_id
    );
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("pane …a1b2 killed by signal 9.".to_string(), 1),
            ("bob (2) reconnected".to_string(), 2),
        ]
    );
    assert_eq!(get_newest_entry(&notification_history), reconnected_entry);
}

#[test]
fn a_repeat_of_a_held_entry_in_a_full_history_evicts_nothing() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "repeated");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    for own_entry_index in 0..(MAX_MERGED_NOTIFICATION_COUNT - 1) {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            &format!("own {own_entry_index}"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }
    post_to_session(&mut session_queue, "repeated");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    let texts = list_merged_texts_with_repeat_counts(&notification_history);
    assert_eq!(texts.len(), MAX_MERGED_NOTIFICATION_COUNT);
    assert_eq!(texts[0], ("own 0".to_string(), 1));
    assert_eq!(texts.last(), Some(&("repeated".to_string(), 2)));
    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        0
    );
}

#[test]
fn a_repeat_of_a_held_entry_that_a_resync_carries_while_the_center_is_open_moves_to_the_top_as_read(
) {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "repeated");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "own",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.open_notification_center(true);
    post_to_session(&mut session_queue, "repeated");

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("own".to_string(), 1), ("repeated".to_string(), 2)]
    );
    assert_eq!(notification_history.get_unread_entry_count(), 0);
    assert_eq!(find_shown_toast_content(&notification_history), None);
    assert_eq!(
        notification_history.get_notification_center(),
        Some(NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: Some(get_entry_id_by_text(&notification_history, "own")),
            has_clearable_entries: true,
            has_cleared_entries: false,
            hidden_per_mille: 0,
        })
    );
}

#[test]
fn a_received_text_loses_refused_characters_and_is_cut_to_its_bound() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    let (revision, mut posted_entry) = post_to_session(&mut session_queue, "a");
    posted_entry.text = format!("\u{1b}]52;c;{}", "a".repeat(5000));

    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take the post");

    let held_text = &notification_history
        .list_merged_entries()
        .next()
        .expect("one entry")
        .text;
    assert_eq!(
        held_text,
        &format!(
            "]52;c;{}{NOTIFICATION_CUT_MARK}",
            "a".repeat(MAX_NOTIFICATION_TEXT_BYTE_COUNT - 6 - NOTIFICATION_CUT_MARK.len())
        )
    );
}

#[test]
fn a_session_entry_that_asks_a_question_is_held_with_no_subject() {
    let client_subject = NotificationSubject::Client(ClientId::new());
    let received_subjects = [
        Some(NotificationSubject::DownloadOffer {
            download_id_bytes: [1; 32],
        }),
        Some(NotificationSubject::OpenRequest {
            open_on_viewer_request_id: 1,
            can_trust_url_scheme: true,
        }),
        Some(NotificationSubject::ViewerSocketRequest {
            viewer_socket_request_id: 1,
            server_reference: "desk".to_string(),
        }),
        Some(NotificationSubject::ClipboardReadRequest {
            clipboard_read_request_id: 1,
        }),
        Some(NotificationSubject::RemoteActionRequest),
        Some(client_subject.clone()),
    ];
    let expected_subjects = vec![None, None, None, None, None, Some(client_subject)];
    let list_held_subjects = |notification_history: &NotificationHistory| {
        notification_history
            .list_merged_entries()
            .map(|merged_entry| merged_entry.subject.clone())
            .collect::<Vec<_>>()
    };

    // The entries arrive in the session's queue.
    let mut queue_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    for (subject_index, subject) in received_subjects.iter().enumerate() {
        post_to_session_about_subject(
            &mut session_queue,
            &format!("entry {subject_index}"),
            subject.clone(),
        );
    }
    queue_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    assert_eq!(list_held_subjects(&queue_history), expected_subjects);

    // The entries arrive one post at a time.
    let mut post_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    for (subject_index, subject) in received_subjects.into_iter().enumerate() {
        let (revision, posted_entry) = post_to_session_about_subject(
            &mut session_queue,
            &format!("entry {subject_index}"),
            subject,
        );
        post_history
            .take_session_post(revision, posted_entry, &|_| false, true)
            .expect("take the post");
    }
    assert_eq!(list_held_subjects(&post_history), expected_subjects);
}

#[test]
fn a_new_client_id_starts_a_new_own_queue_and_keeps_every_entry_held() {
    let first_client_id = ClientId::new();
    let second_client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(first_client_id);
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );

    notification_history.set_client_id(second_client_id);
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );

    let held_ids: Vec<(NotificationQueueOwner, u64)> = notification_history
        .list_merged_entries()
        .map(|merged_entry| {
            (
                merged_entry.notification_id.owner,
                merged_entry.notification_id.sequence,
            )
        })
        .collect();
    assert_eq!(
        held_ids,
        vec![
            (NotificationQueueOwner::Client(first_client_id), 0),
            (NotificationQueueOwner::Client(second_client_id), 0),
        ]
    );
}

#[test]
fn the_same_client_id_keeps_the_own_queue() {
    let client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(client_id);
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );

    notification_history.set_client_id(client_id);
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![(String::from("a"), 2)]
    );
}

/// The config warning both a viewer and its session post when they read the
/// same `koshi.kdl`.
const SHARED_CONFIG_WARNING: &str = "/home/user/.config/koshi/koshi.kdl: unknown key frobnicate";

/// The owner, severity and text of each entry `notification_history` holds,
/// oldest arrival first.
fn list_merged_owners_severities_and_texts(
    notification_history: &NotificationHistory,
) -> Vec<(NotificationQueueOwner, NotificationSeverity, String)> {
    notification_history
        .list_merged_entries()
        .map(|merged_entry| {
            (
                merged_entry.notification_id.owner,
                merged_entry.severity,
                merged_entry.text.clone(),
            )
        })
        .collect()
}

#[test]
fn a_local_session_queue_holding_the_viewers_warning_replaces_the_viewers_entry() {
    let client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(client_id);
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        "/home/user/.config/koshi/keybinding.kdl: unknown action core:frobnicate",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    let (session_id, mut session_queue) = create_session_queue();
    session_queue.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
    );

    notification_history.set_session_local(true);
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("the queue is taken");

    assert_eq!(
        list_merged_owners_severities_and_texts(&notification_history),
        vec![
            (
                NotificationQueueOwner::Session(session_id),
                NotificationSeverity::Warning,
                SHARED_CONFIG_WARNING.to_owned()
            ),
            (
                NotificationQueueOwner::Client(client_id),
                NotificationSeverity::Warning,
                "/home/user/.config/koshi/keybinding.kdl: unknown action core:frobnicate"
                    .to_owned()
            ),
        ]
    );
}

#[test]
fn a_local_viewer_posts_nothing_the_session_already_posted() {
    let client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(client_id);
    notification_history.set_session_local(true);
    let (session_id, mut session_queue) = create_session_queue();
    session_queue.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("the queue is taken");

    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Error,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );

    assert_eq!(
        list_merged_owners_severities_and_texts(&notification_history),
        vec![
            (
                NotificationQueueOwner::Session(session_id),
                NotificationSeverity::Warning,
                SHARED_CONFIG_WARNING.to_owned()
            ),
            (
                NotificationQueueOwner::Client(client_id),
                NotificationSeverity::Error,
                SHARED_CONFIG_WARNING.to_owned()
            ),
        ]
    );
}

#[test]
fn a_local_session_post_of_the_viewers_warning_replaces_the_viewers_entry() {
    let client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(client_id);
    notification_history.set_session_local(true);
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("the empty queue is taken");
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    let posted_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            SHARED_CONFIG_WARNING,
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(2),
        )
        .clone();

    notification_history
        .take_session_post(session_queue.get_revision(), posted_entry, &|_| false, true)
        .expect("the post is taken");

    assert_eq!(
        list_merged_owners_severities_and_texts(&notification_history),
        vec![(
            NotificationQueueOwner::Session(session_id),
            NotificationSeverity::Warning,
            SHARED_CONFIG_WARNING.to_owned()
        )]
    );
}

#[test]
fn a_remote_session_and_its_viewer_each_keep_their_own_warning() {
    let client_id = ClientId::new();
    let mut notification_history = NotificationHistory::from_client_id(client_id);
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    let (session_id, mut session_queue) = create_session_queue();
    session_queue.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
    );

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("the queue is taken");
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(3),
        true,
    );

    assert_eq!(
        list_merged_owners_severities_and_texts(&notification_history),
        vec![
            (
                NotificationQueueOwner::Session(session_id),
                NotificationSeverity::Warning,
                SHARED_CONFIG_WARNING.to_owned()
            ),
            (
                NotificationQueueOwner::Client(client_id),
                NotificationSeverity::Warning,
                SHARED_CONFIG_WARNING.to_owned()
            ),
        ]
    );
}

/// The phase lengths of the default settings: a 3 s stay, with motion.
const DEFAULT_TOAST_TIMING: ToastTiming = ToastTiming {
    stay_duration: Duration::from_secs(3),
    should_reduce_motion: false,
};

/// The newest entry `notification_history` holds.
fn get_newest_entry(notification_history: &NotificationHistory) -> NotificationEntry {
    notification_history
        .list_merged_entries()
        .last()
        .expect("the history holds an entry")
        .clone()
}

/// The id of the entry of `notification_history` whose text is `text`.
fn get_entry_id_by_text(notification_history: &NotificationHistory, text: &str) -> NotificationId {
    notification_history
        .list_merged_entries()
        .find(|merged_entry| merged_entry.text == text)
        .expect("the history holds the entry")
        .notification_id
}

/// The texts of `notification_history`'s entries, oldest arrival first.
fn list_merged_texts(notification_history: &NotificationHistory) -> Vec<String> {
    notification_history
        .list_merged_entries()
        .map(|merged_entry| merged_entry.text.clone())
        .collect()
}

/// The text of the entry the center of `notification_history` selects, or
/// `None` while it selects none or is closed.
fn find_selected_text(notification_history: &NotificationHistory) -> Option<String> {
    let selected_notification_id = notification_history
        .get_notification_center()?
        .selected_notification_id?;
    notification_history
        .list_merged_entries()
        .find(|merged_entry| merged_entry.notification_id == selected_notification_id)
        .map(|merged_entry| merged_entry.text.clone())
}

/// A history that holds the `Info` entries of `texts`, posted oldest first.
fn build_history_with_texts(texts: &[&str]) -> NotificationHistory {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    for text in texts {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            text,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }
    notification_history
}

#[test]
fn entries_that_arrive_while_the_center_is_closed_count_as_unread() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "b",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    let unread_before_the_center = notification_history.get_unread_entry_count();

    notification_history.open_notification_center(true);
    let opened_center = notification_history.get_notification_center();
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "c",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );
    let unread_while_open = notification_history.get_unread_entry_count();
    notification_history.close_notification_center(true);
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "d",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(3),
        true,
    );

    assert_eq!(unread_before_the_center, 2);
    assert_eq!(
        opened_center,
        Some(NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: Some(get_entry_id_by_text(&notification_history, "b")),
            has_clearable_entries: true,
            has_cleared_entries: false,
            hidden_per_mille: 0,
        })
    );
    assert_eq!(unread_while_open, 0);
    assert_eq!(notification_history.get_unread_entry_count(), 1);
    assert_eq!(notification_history.get_notification_center(), None);
}

#[test]
fn a_repeat_of_a_read_entry_counts_as_unread_again() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "b",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.open_notification_center(true);
    notification_history.close_notification_center(true);

    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "b",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );

    assert_eq!(notification_history.get_unread_entry_count(), 1);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("a".to_string(), 1), ("b".to_string(), 2)]
    );
}

#[test]
fn an_unread_entry_the_history_evicts_leaves_the_unread_count() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());

    for posted_entry_index in 0..=MAX_MERGED_NOTIFICATION_COUNT {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            &format!("entry {posted_entry_index}"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }

    assert_eq!(
        notification_history.get_unread_entry_count(),
        MAX_MERGED_NOTIFICATION_COUNT
    );
    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        1
    );
}

#[test]
fn a_first_queue_that_starts_past_sequence_zero_counts_the_entries_before_it_as_dropped() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    for posted_entry_index in 0..(MAX_QUEUED_NOTIFICATION_COUNT + 40) {
        post_to_session(&mut session_queue, &format!("entry {posted_entry_index}"));
    }

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        40
    );
    assert_eq!(
        notification_history
            .list_merged_entries()
            .next()
            .map(|merged_entry| merged_entry.notification_id.sequence),
        Some(40)
    );
}

#[test]
fn a_post_that_skips_sequences_counts_them_as_dropped() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the empty queue");
    post_to_session(&mut session_queue, "missed 0");
    post_to_session(&mut session_queue, "missed 1");
    let (revision, posted_entry) = post_to_session(&mut session_queue, "received");

    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take the post");

    assert_eq!(
        notification_history
            .build_notification_view()
            .dropped_entry_count,
        2
    );
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("received".to_string(), 1)]
    );
}

#[test]
fn clearing_removes_every_entry_and_count_and_keeps_the_open_center_at_its_top_with_no_selection() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    for posted_entry_index in 0..(MAX_QUEUED_NOTIFICATION_COUNT + 1) {
        post_to_session(&mut session_queue, &format!("entry {posted_entry_index}"));
    }
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "own",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.open_notification_center(true);
    notification_history.set_notification_center_scroll_row_offset(4);

    notification_history.clear_merged_entries();

    let notification_view = notification_history.build_notification_view();
    assert_eq!(notification_history.list_merged_entries().next(), None);
    assert_eq!(notification_view.dropped_entry_count, 0);
    assert!(notification_view.shown_toast.is_none());
    assert_eq!(notification_history.get_unread_entry_count(), 0);
    assert!(notification_history.is_notification_center_open());
    assert_eq!(
        notification_history.get_notification_center(),
        Some(NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: None,
            has_clearable_entries: false,
            has_cleared_entries: true,
            hidden_per_mille: 0,
        })
    );
}

#[test]
fn a_resync_after_a_clear_brings_back_no_cleared_entry() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "pane …a1b2 killed by signal 9.");
    let older_queue = session_queue.clone();
    post_to_session(&mut session_queue, "pane …c3d4 exited 101");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the queue");

    notification_history.clear_merged_entries();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");
    notification_history
        .take_session_queue(session_id, &older_queue, &[], &|_| false, true)
        .expect("leave the older queue");
    let (revision, posted_entry) = post_to_session(&mut session_queue, "pane …e5f6 exited 2");
    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take the post");

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("pane …e5f6 exited 2".to_string(), 1)]
    );
}

#[test]
fn an_entry_accepted_after_a_clear_stays_whatever_its_time() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "before",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(5),
        true,
    );

    notification_history.clear_merged_entries();
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "after",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(5),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "after",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(5),
        true,
    );

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![("after".to_string(), 2)]
    );
}

#[test]
fn a_queue_of_a_new_epoch_after_a_clear_adds_every_entry_of_that_epoch() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "first epoch");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the first epoch");
    notification_history.clear_merged_entries();
    let mut restarted_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    post_to_session(&mut restarted_queue, "second epoch 0");
    post_to_session(&mut restarted_queue, "second epoch 1");

    notification_history
        .take_session_queue(session_id, &restarted_queue, &[], &|_| false, true)
        .expect("take the new epoch");
    let (revision, old_epoch_entry) = post_to_session(&mut session_queue, "first epoch late");
    let old_epoch_entry_id = old_epoch_entry.notification_id;
    let old_epoch_post_result =
        notification_history.take_session_post(revision, old_epoch_entry, &|_| false, true);

    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("second epoch 0".to_string(), 1),
            ("second epoch 1".to_string(), 1)
        ]
    );
    assert_eq!(
        old_epoch_post_result,
        Err(NotificationTakeError::ForeignPost {
            notification_id: old_epoch_entry_id
        })
    );
}

#[test]
fn the_first_queue_of_a_session_previews_nothing_and_a_later_queue_previews_its_new_entries() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "before the attach");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    assert_eq!(find_shown_toast_content(&notification_history), None);

    post_to_session(&mut session_queue, "after the attach");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    let newest_entry = get_newest_entry(&notification_history);
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&newest_entry), 1000))
    );
    assert_eq!(newest_entry.text, "after the attach");
}

#[test]
fn a_session_entry_about_this_viewer_or_its_previous_client_shows_no_toast_and_counts_as_unread() {
    let previous_client_id = ClientId::new();
    let client_id = ClientId::new();
    let pane_id = PaneId::new();
    for (subject, should_preview) in [
        (Some(NotificationSubject::Client(previous_client_id)), false),
        (Some(NotificationSubject::Client(client_id)), false),
        (Some(NotificationSubject::Client(ClientId::new())), true),
        (
            Some(NotificationSubject::Pane {
                pane_id,
                attention_reason_kind: Some(AttentionReasonKind::ProgramBlocked),
            }),
            true,
        ),
        (None, true),
    ] {
        for is_taken_as_post in [false, true] {
            let mut notification_history = NotificationHistory::from_client_id(previous_client_id);
            let (session_id, mut session_queue) = create_session_queue();
            notification_history
                .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
                .expect("take the attach queue");
            notification_history.set_client_id(client_id);

            let (revision, posted_entry) = post_to_session_about_subject(
                &mut session_queue,
                "bob (2) reconnected",
                subject.clone(),
            );
            if is_taken_as_post {
                notification_history
                    .take_session_post(revision, posted_entry, &|_| false, true)
                    .expect("take the post");
            } else {
                notification_history
                    .take_session_queue(
                        session_id,
                        &session_queue,
                        &[HeldPane {
                            pane_id,
                            is_waiting: true,
                        }],
                        &|_| false,
                        true,
                    )
                    .expect("take the redial queue");
            }

            let newest_entry = get_newest_entry(&notification_history);
            assert_eq!(
                find_shown_toast_content(&notification_history),
                should_preview.then_some((NotificationToastContent::Entry(&newest_entry), 1000)),
                "subject {subject:?}, taken as a post: {is_taken_as_post}"
            );
            assert_eq!(notification_history.get_unread_entry_count(), 1);
        }
    }
}

#[test]
fn an_arrival_previews_nothing_while_toasts_are_off() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());

    notification_history.post_core_entry(
        NotificationSeverity::Error,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        false,
    );

    assert_eq!(find_shown_toast_content(&notification_history), None);
    assert_eq!(notification_history.get_unread_entry_count(), 1);
}

#[test]
fn opening_the_center_drops_every_preview_and_arrivals_while_it_is_open_preview_nothing() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "a",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "b",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );

    notification_history.open_notification_center(true);
    assert_eq!(find_shown_toast_content(&notification_history), None);
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "c",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
        true,
    );
    notification_history.close_notification_center(true);
    assert_eq!(find_shown_toast_content(&notification_history), None);
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "d",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(3),
        true,
    );

    let newest_entry = get_newest_entry(&notification_history);
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&newest_entry), 1000))
    );
    assert_eq!(notification_history.list_merged_entries().count(), 4);
}

#[test]
fn forty_posts_end_in_a_summary_of_thirty_six_at_the_loudest_severity() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    for posted_entry_index in 0..40 {
        let severity = if posted_entry_index == 20 {
            NotificationSeverity::Error
        } else {
            NotificationSeverity::Warning
        };
        notification_history.post_core_entry(
            severity,
            &format!("pane {posted_entry_index} exited 1"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }
    let start = Instant::now();

    for millisecond_count in [0, 1500, 3000, 4500, 6000] {
        notification_history.advance_notification_clocks(
            start + Duration::from_millis(millisecond_count),
            DEFAULT_TOAST_TIMING,
            false,
            &|_| false,
            false,
        );
    }

    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((
            NotificationToastContent::Summary {
                notification_count: 36,
                severity: NotificationSeverity::Error,
            },
            1000
        ))
    );
    assert_eq!(notification_history.list_merged_entries().count(), 40);
}

#[test]
fn an_evicted_entry_loses_its_preview() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    for posted_entry_index in 0..=MAX_MERGED_NOTIFICATION_COUNT {
        notification_history.post_core_entry(
            NotificationSeverity::Info,
            &format!("entry {posted_entry_index}"),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
            true,
        );
    }

    notification_history.advance_notification_clocks(
        Instant::now(),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );

    let second_entry = notification_history
        .list_merged_entries()
        .next()
        .expect("the history holds an entry")
        .clone();
    assert_eq!(second_entry.text, "entry 1");
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&second_entry), 1000))
    );
}

#[test]
fn a_local_session_entry_takes_over_the_preview_of_the_viewers_own_entry() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    notification_history.set_session_local(true);
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the empty queue");
    notification_history.post_core_entry(
        NotificationSeverity::Warning,
        SHARED_CONFIG_WARNING,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    let session_entry = session_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            SHARED_CONFIG_WARNING,
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(2),
        )
        .clone();

    notification_history
        .take_session_post(
            session_queue.get_revision(),
            session_entry.clone(),
            &|_| false,
            true,
        )
        .expect("take the post");

    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&session_entry), 1000))
    );
}

#[test]
fn each_change_to_the_center_counts_one_revision_and_no_change_counts_none() {
    let mut notification_history = build_history_with_texts(&["a", "b"]);
    let start_revision = notification_history.get_revision();
    let mut revision_steps = vec![0];
    let mut record_revision_step = |notification_history: &NotificationHistory| {
        revision_steps.push(notification_history.get_revision() - start_revision);
    };

    notification_history.open_notification_center(true);
    record_revision_step(&notification_history);
    notification_history.open_notification_center(true);
    record_revision_step(&notification_history);
    notification_history.select_adjacent_entry(false);
    record_revision_step(&notification_history);
    notification_history.select_adjacent_entry(false);
    record_revision_step(&notification_history);
    notification_history.set_notification_center_scroll_row_offset(3);
    record_revision_step(&notification_history);
    notification_history.set_notification_center_scroll_row_offset(3);
    record_revision_step(&notification_history);
    notification_history.close_notification_center(true);
    record_revision_step(&notification_history);
    notification_history.close_notification_center(true);
    record_revision_step(&notification_history);

    assert_eq!(revision_steps, vec![0, 1, 1, 2, 2, 3, 3, 4, 4]);
}

#[test]
fn opening_the_center_selects_the_newest_entry_and_an_empty_center_selects_none() {
    let mut notification_history = build_history_with_texts(&["a", "b", "c"]);
    let mut empty_history = build_history_with_texts(&[]);

    notification_history.open_notification_center(true);
    empty_history.open_notification_center(true);

    assert_eq!(
        find_selected_text(&notification_history),
        Some("c".to_string())
    );
    assert_eq!(
        empty_history.get_notification_center(),
        Some(NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: None,
            has_clearable_entries: false,
            has_cleared_entries: false,
            hidden_per_mille: 0,
        })
    );
}

#[test]
fn an_arrival_while_an_open_center_selects_nothing_is_selected_and_otherwise_keeps_the_selection() {
    let mut empty_history = build_history_with_texts(&[]);
    empty_history.open_notification_center(true);
    let mut notification_history = build_history_with_texts(&["a", "b"]);
    notification_history.open_notification_center(true);
    notification_history.select_adjacent_entry(false);

    for history in [&mut empty_history, &mut notification_history] {
        history.post_core_entry(
            NotificationSeverity::Info,
            "new",
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(2),
            true,
        );
    }

    assert_eq!(find_selected_text(&empty_history), Some("new".to_string()));
    assert_eq!(
        find_selected_text(&notification_history),
        Some("a".to_string())
    );
}

#[test]
fn adjacent_selection_steps_one_entry_and_stops_at_the_newest_and_the_oldest() {
    let mut notification_history = build_history_with_texts(&["a", "b", "c"]);
    let closed_step = notification_history.select_adjacent_entry(false);
    notification_history.open_notification_center(true);

    let newer_than_newest = notification_history.select_adjacent_entry(true);
    let first_older = notification_history.select_adjacent_entry(false);
    let second_older = notification_history.select_adjacent_entry(false);
    let older_than_oldest = notification_history.select_adjacent_entry(false);
    let newer = notification_history.select_adjacent_entry(true);

    assert_eq!(closed_step, None);
    assert_eq!(newer_than_newest, None);
    assert_eq!(
        first_older,
        Some(get_entry_id_by_text(&notification_history, "b"))
    );
    assert_eq!(
        second_older,
        Some(get_entry_id_by_text(&notification_history, "a"))
    );
    assert_eq!(older_than_oldest, None);
    assert_eq!(
        newer,
        Some(get_entry_id_by_text(&notification_history, "b"))
    );
    assert_eq!(
        find_selected_text(&notification_history),
        Some("b".to_string())
    );
}

#[test]
fn dismissing_the_selected_entry_selects_the_next_older_else_the_next_newer_else_none() {
    let mut notification_history = build_history_with_texts(&["a", "b", "c"]);
    notification_history.open_notification_center(true);
    notification_history.select_adjacent_entry(false);

    notification_history.dismiss_merged_entry(get_entry_id_by_text(&notification_history, "b"));
    let after_dismissing_b = (
        list_merged_texts(&notification_history),
        find_selected_text(&notification_history),
    );
    notification_history.dismiss_merged_entry(get_entry_id_by_text(&notification_history, "a"));
    let after_dismissing_a = (
        list_merged_texts(&notification_history),
        find_selected_text(&notification_history),
    );
    notification_history.dismiss_merged_entry(get_entry_id_by_text(&notification_history, "c"));

    assert_eq!(
        after_dismissing_b,
        (
            vec!["a".to_string(), "c".to_string()],
            Some("a".to_string())
        )
    );
    assert_eq!(
        after_dismissing_a,
        (vec!["c".to_string()], Some("c".to_string()))
    );
    assert_eq!(
        list_merged_texts(&notification_history),
        Vec::<String>::new()
    );
    assert_eq!(
        notification_history
            .get_notification_center()
            .map(|notification_center| notification_center.selected_notification_id),
        Some(None)
    );
}

/// Post the question `question_text` about the download offer
/// `[download_id_byte; 32]` to `notification_history`.
fn post_test_question(
    notification_history: &mut NotificationHistory,
    question_text: &str,
    download_id_byte: u8,
) {
    assert!(notification_history.post_download_offer_entry(
        question_text,
        TransferId::from_bytes([download_id_byte; 32]),
        compute_time_after_unix_epoch(1),
        true,
    ));
}

/// Post the `Info` entry `text` to `notification_history`.
fn post_test_notice(notification_history: &mut NotificationHistory, text: &str) {
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        text,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
}

#[test]
fn a_dismissed_entry_selects_an_older_question_and_a_withdrawn_question_selects_no_question() {
    let mut notification_history = build_history_with_texts(&["notice"]);
    post_test_question(&mut notification_history, "question 1", 1);
    post_test_question(&mut notification_history, "question 2", 2);
    post_test_notice(&mut notification_history, "newest");
    notification_history.open_notification_center(true);
    notification_history.select_entry(get_entry_id_by_text(&notification_history, "newest"));

    notification_history
        .dismiss_merged_entry(get_entry_id_by_text(&notification_history, "newest"));
    let after_dismissing = find_selected_text(&notification_history);
    notification_history.remove_download_offer_entry(TransferId::from_bytes([2; 32]));
    let after_withdrawing_question_2 = find_selected_text(&notification_history);
    notification_history.select_adjacent_entry(true);
    let after_a_step = find_selected_text(&notification_history);
    notification_history.remove_download_offer_entry(TransferId::from_bytes([1; 32]));

    assert_eq!(after_dismissing, Some("question 2".to_string()));
    assert_eq!(after_withdrawing_question_2, None);
    assert_eq!(after_a_step, Some("question 1".to_string()));
    assert_eq!(
        find_selected_text(&notification_history),
        Some("notice".to_string())
    );
}

#[test]
fn a_question_that_arrives_in_an_open_center_is_selected_by_a_step_alone() {
    for is_selecting_newer in [true, false] {
        let mut notification_history = build_history_with_texts(&[]);
        notification_history.open_notification_center(true);
        let empty_step = notification_history.select_adjacent_entry(is_selecting_newer);

        post_test_question(&mut notification_history, "question", 1);
        let after_the_arrival = find_selected_text(&notification_history);
        notification_history.select_adjacent_entry(is_selecting_newer);

        assert_eq!(empty_step, None);
        assert_eq!(after_the_arrival, None);
        assert_eq!(
            find_selected_text(&notification_history),
            Some("question".to_string())
        );
    }
}

#[test]
fn an_evicted_selected_entry_never_selects_a_question() {
    for (arrival_asks_question, expected_selected_text) in
        [(false, Some("arrival".to_string())), (true, None)]
    {
        let mut notification_history = build_history_with_texts(&[]);
        post_test_question(&mut notification_history, "question", 1);
        for notice_number in 1..MAX_MERGED_NOTIFICATION_COUNT {
            post_test_notice(
                &mut notification_history,
                &format!("notice {notice_number}"),
            );
        }
        notification_history.open_notification_center(true);
        notification_history.select_entry(get_entry_id_by_text(&notification_history, "notice 1"));

        if arrival_asks_question {
            post_test_question(&mut notification_history, "arrival", 2);
        } else {
            post_test_notice(&mut notification_history, "arrival");
        }

        assert_eq!(
            list_merged_texts(&notification_history)[..2],
            ["question".to_string(), "notice 2".to_string()]
        );
        assert_eq!(
            find_selected_text(&notification_history),
            expected_selected_text
        );
    }
}

#[test]
fn a_session_entry_that_replaces_the_selected_own_entry_is_selected_before_an_older_question() {
    let mut notification_history = build_history_with_texts(&[]);
    notification_history.set_session_local(true);
    let (session_id, mut session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the empty queue");
    post_test_question(&mut notification_history, "question", 1);
    let (revision, posted_entry) = post_to_session(&mut session_queue, "same text");
    notification_history.post_core_entry(
        posted_entry.severity,
        "same text",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    notification_history.open_notification_center(true);
    notification_history.select_entry(get_entry_id_by_text(&notification_history, "same text"));

    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take the post");

    assert_eq!(
        list_merged_texts(&notification_history),
        vec!["question".to_string(), "same text".to_string()]
    );
    assert_eq!(
        find_selected_text(&notification_history),
        Some("same text".to_string())
    );
}

#[test]
fn dismissing_an_entry_that_is_not_selected_keeps_the_selection() {
    let mut notification_history = build_history_with_texts(&["a", "b"]);
    notification_history.open_notification_center(true);

    notification_history.dismiss_merged_entry(get_entry_id_by_text(&notification_history, "a"));

    assert_eq!(
        list_merged_texts(&notification_history),
        vec!["b".to_string()]
    );
    assert_eq!(
        find_selected_text(&notification_history),
        Some("b".to_string())
    );
}

#[test]
fn selecting_an_entry_needs_an_open_center_and_a_held_entry() {
    let mut notification_history = build_history_with_texts(&["a", "b"]);
    let a_notification_id = get_entry_id_by_text(&notification_history, "a");
    notification_history.select_entry(a_notification_id);
    let while_closed = notification_history.get_notification_center();
    notification_history.open_notification_center(false);
    notification_history.close_notification_center(false);
    notification_history.select_entry(a_notification_id);
    let while_sliding_out = find_selected_text(&notification_history);
    notification_history.open_notification_center(true);

    notification_history.select_entry(a_notification_id);
    let while_open = find_selected_text(&notification_history);
    notification_history.select_entry(
        build_history_with_texts(&["x"])
            .list_merged_entries()
            .next()
            .expect("the history holds an entry")
            .notification_id,
    );

    assert_eq!(while_closed, None);
    assert_eq!(while_sliding_out, Some("b".to_string()));
    assert_eq!(while_open, Some("a".to_string()));
    assert_eq!(
        find_selected_text(&notification_history),
        Some("a".to_string())
    );
}

/// The thousandths of the center of `notification_history` past the pane
/// area's edge, or `None` while it is closed.
fn find_center_hidden_per_mille(notification_history: &NotificationHistory) -> Option<u16> {
    notification_history
        .get_notification_center()
        .map(|notification_center| notification_center.hidden_per_mille)
}

#[test]
fn an_opened_center_slides_in_over_160_ms_from_its_first_advance() {
    let mut notification_history = build_history_with_texts(&["a"]);
    let start = Instant::now();

    notification_history.open_notification_center(false);
    let before_the_first_advance = find_center_hidden_per_mille(&notification_history);
    let mut hidden_per_mille_steps = Vec::new();
    for millisecond_count in [0, 80, 160, 400] {
        notification_history.advance_notification_clocks(
            start + Duration::from_millis(millisecond_count),
            DEFAULT_TOAST_TIMING,
            false,
            &|_| false,
            false,
        );
        hidden_per_mille_steps.push(find_center_hidden_per_mille(&notification_history));
    }

    assert!(notification_history.is_notification_center_open());
    assert_eq!(before_the_first_advance, Some(1000));
    assert_eq!(
        hidden_per_mille_steps,
        [Some(1000), Some(125), Some(0), Some(0)]
    );
}

#[test]
fn a_closed_center_slides_out_takes_no_input_and_goes_when_the_slide_ends() {
    let mut notification_history = build_history_with_texts(&["a"]);
    notification_history.open_notification_center(true);
    let start = Instant::now();

    notification_history.close_notification_center(false);
    let is_open_while_sliding_out = notification_history.is_notification_center_open();
    notification_history.set_notification_center_scroll_row_offset(2);
    let select_step = notification_history.select_adjacent_entry(false);
    let mut hidden_per_mille_steps = Vec::new();
    for millisecond_count in [0, 80, 160] {
        notification_history.advance_notification_clocks(
            start + Duration::from_millis(millisecond_count),
            DEFAULT_TOAST_TIMING,
            false,
            &|_| false,
            false,
        );
        hidden_per_mille_steps.push(find_center_hidden_per_mille(&notification_history));
    }

    assert!(!is_open_while_sliding_out);
    assert_eq!(select_step, None);
    assert_eq!(hidden_per_mille_steps, [Some(0), Some(875), None]);
    assert_eq!(notification_history.get_notification_center(), None);
}

#[test]
fn a_center_reopened_while_it_slides_out_slides_in_from_where_it_stands() {
    let mut notification_history = build_history_with_texts(&["a"]);
    notification_history.open_notification_center(true);
    let start = Instant::now();
    notification_history.close_notification_center(false);
    notification_history.advance_notification_clocks(
        start,
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(80),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );

    notification_history.open_notification_center(false);
    let is_open_after_reopening = notification_history.is_notification_center_open();
    let reopen_start = start + Duration::from_millis(100);
    let mut hidden_per_mille_steps = Vec::new();
    for millisecond_count in [0, 80, 160] {
        notification_history.advance_notification_clocks(
            reopen_start + Duration::from_millis(millisecond_count),
            DEFAULT_TOAST_TIMING,
            false,
            &|_| false,
            false,
        );
        hidden_per_mille_steps.push(find_center_hidden_per_mille(&notification_history));
    }

    assert!(is_open_after_reopening);
    // 875 + (0 - 875) x 0.875 is 109.375.
    assert_eq!(hidden_per_mille_steps, [Some(875), Some(109), Some(0)]);
}

#[test]
fn with_reduced_motion_the_center_opens_in_place_and_closes_at_once() {
    let mut notification_history = build_history_with_texts(&["a"]);

    notification_history.open_notification_center(true);
    let opened_center = notification_history.get_notification_center();
    notification_history.close_notification_center(true);

    assert_eq!(
        opened_center.map(|notification_center| notification_center.hidden_per_mille),
        Some(0)
    );
    assert_eq!(notification_history.get_notification_center(), None);
}

#[test]
fn a_sliding_center_advanced_with_reduced_motion_ends_its_slide_at_once() {
    let mut opening_history = build_history_with_texts(&["a"]);
    opening_history.open_notification_center(false);
    let mut closing_history = build_history_with_texts(&["a"]);
    closing_history.open_notification_center(true);
    closing_history.close_notification_center(false);
    let reduced_motion_timing = ToastTiming {
        should_reduce_motion: true,
        ..DEFAULT_TOAST_TIMING
    };

    opening_history.advance_notification_clocks(
        Instant::now(),
        reduced_motion_timing,
        false,
        &|_| false,
        false,
    );
    closing_history.advance_notification_clocks(
        Instant::now(),
        reduced_motion_timing,
        false,
        &|_| false,
        false,
    );

    assert_eq!(find_center_hidden_per_mille(&opening_history), Some(0));
    assert_eq!(closing_history.get_notification_center(), None);
}

#[test]
fn removing_the_center_takes_it_away_at_once_open_or_sliding_out() {
    let mut open_history = build_history_with_texts(&["a"]);
    open_history.open_notification_center(true);
    let mut sliding_out_history = build_history_with_texts(&["a"]);
    sliding_out_history.open_notification_center(true);
    sliding_out_history.close_notification_center(false);

    open_history.remove_notification_center();
    sliding_out_history.remove_notification_center();

    assert_eq!(open_history.get_notification_center(), None);
    assert_eq!(sliding_out_history.get_notification_center(), None);
    assert_eq!(list_merged_texts(&open_history), vec!["a".to_string()]);
}

#[test]
fn a_sliding_center_wakes_at_once_before_its_first_advance_then_once_per_frame_until_its_end() {
    let mut notification_history = build_history_with_texts(&[]);
    let frame_interval = Duration::from_millis(16);
    let start = Instant::now();
    let find_wakeup = |notification_history: &NotificationHistory, millisecond_count: u64| {
        notification_history.find_next_notification_wakeup(
            start + Duration::from_millis(millisecond_count),
            DEFAULT_TOAST_TIMING,
            frame_interval,
        )
    };
    let closed_wakeup = find_wakeup(&notification_history, 0);

    notification_history.open_notification_center(false);
    let unstarted_wakeup = find_wakeup(&notification_history, 0);
    notification_history.advance_notification_clocks(
        start,
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    let early_wakeup = find_wakeup(&notification_history, 10);
    let late_wakeup = find_wakeup(&notification_history, 150);
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(160),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    let in_place_wakeup = find_wakeup(&notification_history, 160);

    assert_eq!(closed_wakeup, None);
    assert_eq!(unstarted_wakeup, Some(Duration::ZERO));
    assert_eq!(early_wakeup, Some(frame_interval));
    assert_eq!(late_wakeup, Some(Duration::from_millis(10)));
    assert_eq!(in_place_wakeup, None);
}

#[test]
fn a_restored_center_state_puts_back_the_slide_the_scroll_and_the_selection() {
    let mut notification_history = build_history_with_texts(&["a", "b"]);
    notification_history.open_notification_center(false);
    notification_history.select_adjacent_entry(false);
    notification_history.set_notification_center_scroll_row_offset(2);
    let saved_center_state = notification_history.get_notification_center_state();
    let saved_center = notification_history.get_notification_center();
    let saved_revision = notification_history.get_revision();
    notification_history.close_notification_center(true);

    notification_history.set_notification_center_state(saved_center_state);
    let restored_revision = notification_history.get_revision();
    notification_history.set_notification_center_state(saved_center_state);

    assert_eq!(notification_history.get_notification_center(), saved_center);
    assert_eq!(
        notification_history.get_notification_center_state(),
        saved_center_state
    );
    assert_eq!(restored_revision, saved_revision + 2);
    assert_eq!(notification_history.get_revision(), restored_revision);
}

/// The subject of an entry that a `ProgramBlocked` raise of `pane_id` posted.
fn build_blocked_pane_subject(pane_id: PaneId) -> Option<NotificationSubject> {
    Some(NotificationSubject::Pane {
        pane_id,
        attention_reason_kind: Some(AttentionReasonKind::ProgramBlocked),
    })
}

/// A history of a new client that took the first queue of a new session,
/// with the session's id and queue.
fn build_history_with_session_queue() -> (NotificationHistory, SessionId, NotificationQueue) {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, session_queue) = create_session_queue();
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the attach queue");
    (notification_history, session_id, session_queue)
}

#[test]
fn a_post_about_a_pane_the_frame_draws_shows_no_toast_and_one_it_does_not_draw_shows_one() {
    let pane_id = PaneId::new();
    for is_pane_drawn in [false, true] {
        let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
        let (revision, posted_entry) = post_to_session_about_subject(
            &mut session_queue,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(pane_id),
        );

        notification_history
            .take_session_post(
                revision,
                posted_entry,
                &|drawn_pane_id| is_pane_drawn && drawn_pane_id == pane_id,
                true,
            )
            .expect("take the post");

        let newest_entry = get_newest_entry(&notification_history);
        assert_eq!(
            find_shown_toast_content(&notification_history),
            (!is_pane_drawn).then_some((NotificationToastContent::Entry(&newest_entry), 1000)),
            "the frame draws the pane: {is_pane_drawn}"
        );
        assert_eq!(notification_history.get_unread_entry_count(), 1);
    }
}

#[test]
fn a_waiting_preview_goes_at_its_turn_when_the_viewer_switched_to_its_pane() {
    let pane_id = PaneId::new();
    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    for (text, subject) in [
        ("pane …77c0 killed by signal 9.", None),
        (
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(pane_id),
        ),
    ] {
        let (revision, posted_entry) =
            post_to_session_about_subject(&mut session_queue, text, subject);
        notification_history
            .take_session_post(revision, posted_entry, &|_| false, true)
            .expect("take the post");
    }
    let start = Instant::now();
    notification_history.advance_notification_clocks(
        start,
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );

    notification_history.advance_notification_clocks(
        start + Duration::from_millis(1500),
        DEFAULT_TOAST_TIMING,
        false,
        &|drawn_pane_id| drawn_pane_id == pane_id,
        false,
    );

    assert_eq!(find_shown_toast_content(&notification_history), None);
    assert_eq!(
        list_merged_texts(&notification_history),
        vec![
            "pane …77c0 killed by signal 9.".to_owned(),
            "agents › pane …a1b2 · codex: blocked".to_owned(),
        ]
    );
}

#[test]
fn a_pane_that_stops_waiting_or_closes_withdraws_its_toast_and_keeps_its_entry() {
    let pane_id = PaneId::new();
    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    let (revision, posted_entry) = post_to_session_about_subject(
        &mut session_queue,
        "agents › pane …a1b2 · codex: blocked",
        build_blocked_pane_subject(pane_id),
    );
    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take the post");
    let start = Instant::now();
    notification_history.advance_notification_clocks(
        start,
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(2000),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );

    notification_history.withdraw_pane_previews(pane_id);
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(2000),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(2250),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    let newest_entry = get_newest_entry(&notification_history);
    assert_eq!(
        find_shown_toast_content(&notification_history),
        Some((NotificationToastContent::Entry(&newest_entry), 875))
    );
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(2500),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );

    assert_eq!(find_shown_toast_content(&notification_history), None);
    assert_eq!(
        list_merged_texts(&notification_history),
        vec!["agents › pane …a1b2 · codex: blocked".to_owned()]
    );
    assert_eq!(notification_history.get_unread_entry_count(), 1);
}

#[test]
fn a_pane_that_waits_again_while_its_toast_withdraws_turns_the_toast_back_unless_the_frame_draws_it(
) {
    let pane_id = PaneId::new();
    for is_pane_drawn in [false, true] {
        let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
        let (revision, posted_entry) = post_to_session_about_subject(
            &mut session_queue,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(pane_id),
        );
        notification_history
            .take_session_post(revision, posted_entry, &|_| false, true)
            .expect("take the post");
        let start = Instant::now();
        for elapsed_millisecond_count in [0, 2000] {
            notification_history.advance_notification_clocks(
                start + Duration::from_millis(elapsed_millisecond_count),
                DEFAULT_TOAST_TIMING,
                false,
                &|_| false,
                false,
            );
        }
        notification_history.withdraw_pane_previews(pane_id);
        for elapsed_millisecond_count in [2000, 2250] {
            notification_history.advance_notification_clocks(
                start + Duration::from_millis(elapsed_millisecond_count),
                DEFAULT_TOAST_TIMING,
                false,
                &|_| false,
                false,
            );
        }
        let (repeat_revision, repeated_entry) = post_to_session_about_subject(
            &mut session_queue,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(pane_id),
        );

        notification_history
            .take_session_post(
                repeat_revision,
                repeated_entry,
                &|drawn_pane_id| is_pane_drawn && drawn_pane_id == pane_id,
                true,
            )
            .expect("take the repeat");
        notification_history.advance_notification_clocks(
            start + Duration::from_millis(2500),
            DEFAULT_TOAST_TIMING,
            false,
            &|_| false,
            false,
        );

        let newest_entry = get_newest_entry(&notification_history);
        assert_eq!(newest_entry.repeat_count, 2);
        assert_eq!(
            find_shown_toast_content(&notification_history),
            (!is_pane_drawn).then_some((NotificationToastContent::Entry(&newest_entry), 875)),
            "the frame draws the pane: {is_pane_drawn}"
        );
        assert_eq!(
            notification_history.find_shown_toast_number(),
            (!is_pane_drawn).then_some(1),
            "the frame draws the pane: {is_pane_drawn}"
        );
    }
}

#[test]
fn a_queue_withdraws_toasts_of_panes_that_wait_no_more_and_previews_only_hidden_waiting_panes() {
    let (attended_pane_id, waiting_pane_id, drawn_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let (mut notification_history, session_id, mut session_queue) =
        build_history_with_session_queue();
    let (revision, attended_entry) = post_to_session_about_subject(
        &mut session_queue,
        "agents › pane …a1b2 · codex: blocked",
        build_blocked_pane_subject(attended_pane_id),
    );
    notification_history
        .take_session_post(revision, attended_entry, &|_| false, true)
        .expect("take the post");
    let start = Instant::now();
    notification_history.advance_notification_clocks(
        start,
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    for (text, pane_id) in [
        (
            "build › cargo test · failed — exit 101 after 2m 14s",
            waiting_pane_id,
        ),
        (
            "docs › pane …09f3 · Claude Code: Waiting for input",
            drawn_pane_id,
        ),
    ] {
        let _ = post_to_session_about_subject(
            &mut session_queue,
            text,
            build_blocked_pane_subject(pane_id),
        );
    }

    notification_history
        .take_session_queue(
            session_id,
            &session_queue,
            &[
                HeldPane {
                    pane_id: attended_pane_id,
                    is_waiting: false,
                },
                HeldPane {
                    pane_id: waiting_pane_id,
                    is_waiting: true,
                },
                HeldPane {
                    pane_id: drawn_pane_id,
                    is_waiting: true,
                },
            ],
            &|pane_id| pane_id == drawn_pane_id,
            true,
        )
        .expect("take the resync queue");
    notification_history.advance_notification_clocks(
        start,
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );
    let waiting_entry_id = get_entry_id_by_text(
        &notification_history,
        "build › cargo test · failed — exit 101 after 2m 14s",
    );
    let shown_entry_id =
        notification_history
            .find_shown_toast()
            .and_then(
                |(shown_toast, hidden_per_mille)| match shown_toast.toast_content {
                    NotificationToastContent::Entry(shown_entry) => {
                        Some((shown_entry.notification_id, hidden_per_mille))
                    }
                    NotificationToastContent::Summary { .. } => None,
                },
            );
    notification_history.advance_notification_clocks(
        start + Duration::from_millis(5000),
        DEFAULT_TOAST_TIMING,
        false,
        &|_| false,
        false,
    );

    assert_eq!(shown_entry_id, Some((waiting_entry_id, 1000)));
    assert_eq!(find_shown_toast_content(&notification_history), None);
    assert_eq!(list_merged_texts(&notification_history).len(), 3);
}

#[test]
fn a_queue_previews_no_entry_about_a_pane_it_does_not_list() {
    let (mut notification_history, session_id, mut session_queue) =
        build_history_with_session_queue();
    let _ = post_to_session_about_subject(
        &mut session_queue,
        "agents › pane …a1b2 · codex: blocked",
        build_blocked_pane_subject(PaneId::new()),
    );

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the resync queue");

    assert_eq!(find_shown_toast_content(&notification_history), None);
    assert_eq!(notification_history.get_unread_entry_count(), 1);
}

/// The phase lengths of a viewer that reduces motion: a 3 s stay, and an
/// appear and a withdraw of no length.
const REDUCED_MOTION_TOAST_TIMING: ToastTiming = ToastTiming {
    stay_duration: Duration::from_secs(3),
    should_reduce_motion: true,
};

/// Post `text` about `subject` to `session_queue`, and take the post into
/// `notification_history` with toasts on, while the frame draws no pane.
fn post_and_take_about_subject(
    notification_history: &mut NotificationHistory,
    session_queue: &mut NotificationQueue,
    text: &str,
    subject: Option<NotificationSubject>,
) {
    let (revision, posted_entry) = post_to_session_about_subject(session_queue, text, subject);
    notification_history
        .take_session_post(revision, posted_entry, &|_| false, true)
        .expect("take the post");
}

/// Advance the clocks of `notification_history` to `current_time`, with
/// reduced motion, unpaused, while the frame draws no pane and the bell is
/// on, and return whether a BEL is due.
fn advance_with_attention_bell(
    notification_history: &mut NotificationHistory,
    current_time: Instant,
) -> bool {
    notification_history.advance_notification_clocks(
        current_time,
        REDUCED_MOTION_TOAST_TIMING,
        false,
        &|_| false,
        true,
    )
}

#[test]
fn a_blocked_program_toast_rings_once_as_it_starts_and_not_again_inside_one_second() {
    let (first_pane_id, second_pane_id, third_pane_id) =
        (PaneId::new(), PaneId::new(), PaneId::new());
    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    post_and_take_about_subject(
        &mut notification_history,
        &mut session_queue,
        "agents › pane …a1b2 · codex: blocked",
        build_blocked_pane_subject(first_pane_id),
    );
    let start = Instant::now();

    assert!(advance_with_attention_bell(
        &mut notification_history,
        start
    ));
    assert!(
        !advance_with_attention_bell(&mut notification_history, start + Duration::from_millis(50)),
        "the same toast rings once"
    );

    post_and_take_about_subject(
        &mut notification_history,
        &mut session_queue,
        "build › pane …09f3 · claude: blocked",
        build_blocked_pane_subject(second_pane_id),
    );
    notification_history.withdraw_pane_previews(first_pane_id);
    assert!(
        !advance_with_attention_bell(
            &mut notification_history,
            start + Duration::from_millis(300)
        ),
        "a toast that starts 300 ms after the last BEL rings none"
    );
    assert_eq!(
        notification_history.find_toast_focus_pane_id(),
        Some(second_pane_id)
    );

    post_and_take_about_subject(
        &mut notification_history,
        &mut session_queue,
        "docs › pane …77c0 · aider: blocked",
        build_blocked_pane_subject(third_pane_id),
    );
    notification_history.withdraw_pane_previews(second_pane_id);
    assert!(
        advance_with_attention_bell(&mut notification_history, start + Duration::from_secs(1)),
        "a toast that starts 1 s after the last BEL rings"
    );
    assert_eq!(
        notification_history.find_toast_focus_pane_id(),
        Some(third_pane_id)
    );
}

#[test]
fn a_toast_about_no_blocked_program_or_with_the_bell_off_rings_none() {
    let pane_id = PaneId::new();
    let subjects = [
        None,
        Some(NotificationSubject::Pane {
            pane_id,
            attention_reason_kind: Some(AttentionReasonKind::ProgramDone),
        }),
        Some(NotificationSubject::Pane {
            pane_id,
            attention_reason_kind: None,
        }),
    ];
    for subject in subjects {
        let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
        post_and_take_about_subject(
            &mut notification_history,
            &mut session_queue,
            "agents › pane …a1b2 · codex: done",
            subject.clone(),
        );

        assert!(
            !advance_with_attention_bell(&mut notification_history, Instant::now()),
            "{subject:?}"
        );
    }

    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    post_and_take_about_subject(
        &mut notification_history,
        &mut session_queue,
        "agents › pane …a1b2 · codex: blocked",
        build_blocked_pane_subject(pane_id),
    );
    let start = Instant::now();
    assert!(!notification_history.advance_notification_clocks(
        start,
        REDUCED_MOTION_TOAST_TIMING,
        false,
        &|_| false,
        false,
    ));
    assert!(
        !advance_with_attention_bell(&mut notification_history, start + Duration::from_secs(2)),
        "a toast checked while the bell was off rings none once the bell is on"
    );
}

#[test]
fn a_paused_toast_rings_when_its_appear_starts() {
    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    post_and_take_about_subject(
        &mut notification_history,
        &mut session_queue,
        "agents › pane …a1b2 · codex: blocked",
        build_blocked_pane_subject(PaneId::new()),
    );
    let start = Instant::now();

    assert!(!notification_history.advance_notification_clocks(
        start,
        REDUCED_MOTION_TOAST_TIMING,
        true,
        &|_| false,
        true,
    ));
    assert!(advance_with_attention_bell(
        &mut notification_history,
        start + Duration::from_millis(500)
    ));
}

#[test]
fn a_turned_back_blocked_program_toast_rings_again_once_one_second_passed() {
    for (turn_back_after, is_bell_due) in [
        (Duration::from_millis(300), false),
        (Duration::from_secs(1), true),
    ] {
        let pane_id = PaneId::new();
        let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
        post_and_take_about_subject(
            &mut notification_history,
            &mut session_queue,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(pane_id),
        );
        let start = Instant::now();
        assert!(advance_with_attention_bell(
            &mut notification_history,
            start
        ));
        notification_history.withdraw_pane_previews(pane_id);

        post_and_take_about_subject(
            &mut notification_history,
            &mut session_queue,
            "agents › pane …a1b2 · codex: blocked",
            build_blocked_pane_subject(pane_id),
        );

        assert_eq!(
            advance_with_attention_bell(&mut notification_history, start + turn_back_after),
            is_bell_due,
            "turned back after {turn_back_after:?}"
        );
        assert_eq!(
            find_shown_toast_content(&notification_history).map(|(toast_content, _)| {
                match toast_content {
                    NotificationToastContent::Entry(shown_entry) => shown_entry.repeat_count,
                    NotificationToastContent::Summary { .. } => 0,
                }
            }),
            Some(2),
            "the turned-back toast shows the repeat"
        );
    }
}

#[test]
fn a_queue_marks_closed_every_entry_of_its_session_about_a_pane_it_does_not_hold() {
    let (held_pane_id, gone_pane_id) = (PaneId::new(), PaneId::new());
    let (mut notification_history, session_id, mut session_queue) =
        build_history_with_session_queue();
    for (text, pane_id) in [
        ("agents › pane …a1b2 · codex: blocked", held_pane_id),
        ("build › pane …09f3 · claude: blocked", gone_pane_id),
    ] {
        post_and_take_about_subject(
            &mut notification_history,
            &mut session_queue,
            text,
            build_blocked_pane_subject(pane_id),
        );
    }
    let held_entry_id = get_entry_id_by_text(
        &notification_history,
        "agents › pane …a1b2 · codex: blocked",
    );
    let gone_entry_id = get_entry_id_by_text(
        &notification_history,
        "build › pane …09f3 · claude: blocked",
    );
    let held_panes = [HeldPane {
        pane_id: held_pane_id,
        is_waiting: false,
    }];
    let revision_before = notification_history.get_revision();

    notification_history
        .take_session_queue(session_id, &session_queue, &held_panes, &|_| false, true)
        .expect("take the resync queue");

    assert_eq!(
        notification_history.find_entry_focus_pane_id(held_entry_id),
        Some(held_pane_id)
    );
    assert_eq!(
        notification_history.find_entry_focus_pane_id(gone_entry_id),
        None
    );
    let revision_after_mark = notification_history.get_revision();
    assert!(revision_after_mark > revision_before);

    notification_history
        .take_session_queue(session_id, &session_queue, &held_panes, &|_| false, true)
        .expect("take the same queue again");
    assert_eq!(
        notification_history.get_revision(),
        revision_after_mark,
        "a queue that marks nothing new counts no revision"
    );

    let (other_session_id, other_session_queue) = create_session_queue();
    notification_history
        .take_session_queue(
            other_session_id,
            &other_session_queue,
            &[],
            &|_| false,
            true,
        )
        .expect("take the first queue of another session");
    assert_eq!(
        notification_history.find_entry_focus_pane_id(held_entry_id),
        Some(held_pane_id),
        "a queue of another session marks no entry of this session"
    );
}

#[test]
fn a_removed_pane_marks_its_entries_closed_and_its_toast_loses_the_focus_control() {
    let (removed_pane_id, other_pane_id) = (PaneId::new(), PaneId::new());
    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    for (text, pane_id) in [
        ("agents › pane …a1b2 · codex: blocked", removed_pane_id),
        ("build › pane …09f3 · claude: blocked", other_pane_id),
    ] {
        post_and_take_about_subject(
            &mut notification_history,
            &mut session_queue,
            text,
            build_blocked_pane_subject(pane_id),
        );
    }
    let removed_entry_id = get_entry_id_by_text(
        &notification_history,
        "agents › pane …a1b2 · codex: blocked",
    );
    let other_entry_id = get_entry_id_by_text(
        &notification_history,
        "build › pane …09f3 · claude: blocked",
    );
    assert_eq!(
        notification_history.find_toast_focus_pane_id(),
        Some(removed_pane_id)
    );
    let revision_before = notification_history.get_revision();

    notification_history.apply_pane_removal(removed_pane_id);

    assert_eq!(notification_history.get_revision(), revision_before + 1);
    assert_eq!(notification_history.find_toast_focus_pane_id(), None);
    assert_eq!(
        notification_history.find_entry_focus_pane_id(removed_entry_id),
        None
    );
    assert_eq!(
        notification_history.find_entry_focus_pane_id(other_entry_id),
        Some(other_pane_id)
    );

    notification_history.apply_pane_removal(removed_pane_id);
    assert_eq!(
        notification_history.get_revision(),
        revision_before + 1,
        "a second removal of the same pane counts no revision"
    );
}

#[test]
fn a_toast_about_no_pane_and_an_entry_the_history_does_not_hold_name_no_focus_pane() {
    let (mut notification_history, _, mut session_queue) = build_history_with_session_queue();
    assert_eq!(notification_history.find_toast_focus_pane_id(), None);

    post_and_take_about_subject(
        &mut notification_history,
        &mut session_queue,
        "pane …77c0 killed by signal 9.",
        None,
    );
    assert_eq!(notification_history.find_toast_focus_pane_id(), None);

    let missing_entry_id = NotificationId {
        sequence: 99,
        ..get_newest_entry(&notification_history).notification_id
    };
    assert_eq!(
        notification_history.find_entry_focus_pane_id(missing_entry_id),
        None
    );
}

#[test]
fn the_first_queue_of_a_session_enters_as_read_history() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    let expected_notification_ids: Vec<NotificationId> = (0..12)
        .map(|entry_index| {
            let (_, posted_entry) =
                post_to_session(&mut session_queue, &format!("entry {entry_index}"));
            posted_entry.notification_id
        })
        .collect();

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the first queue");

    assert_eq!(notification_history.get_unread_entry_count(), 0);
    assert_eq!(
        notification_history
            .list_merged_entries()
            .map(|merged_entry| merged_entry.notification_id)
            .collect::<Vec<NotificationId>>(),
        expected_notification_ids
    );
}

#[test]
fn an_own_entry_posted_before_the_first_queue_stays_unread_and_newest() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    notification_history.post_core_entry(
        NotificationSeverity::Info,
        "own",
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
        true,
    );
    for entry_index in 0..3 {
        post_to_session(&mut session_queue, &format!("entry {entry_index}"));
    }

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the first queue");

    assert_eq!(notification_history.get_unread_entry_count(), 1);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("entry 0".to_string(), 1),
            ("entry 1".to_string(), 1),
            ("entry 2".to_string(), 1),
            ("own".to_string(), 1),
        ]
    );
}

#[test]
fn a_rejoin_queue_counts_only_its_new_entries_as_unread() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    for entry_index in 0..3 {
        post_to_session(&mut session_queue, &format!("entry {entry_index}"));
    }
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the first queue");
    for entry_index in 3..5 {
        post_to_session(&mut session_queue, &format!("entry {entry_index}"));
    }

    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the rejoin queue");

    assert_eq!(notification_history.get_unread_entry_count(), 2);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("entry 0".to_string(), 1),
            ("entry 1".to_string(), 1),
            ("entry 2".to_string(), 1),
            ("entry 3".to_string(), 1),
            ("entry 4".to_string(), 1),
        ]
    );
}

#[test]
fn a_new_epoch_of_the_same_session_counts_its_entries_as_unread() {
    let mut notification_history = NotificationHistory::from_client_id(ClientId::new());
    let (session_id, mut session_queue) = create_session_queue();
    post_to_session(&mut session_queue, "before the restart");
    notification_history
        .take_session_queue(session_id, &session_queue, &[], &|_| false, true)
        .expect("take the first queue");
    let mut restarted_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
    post_to_session(&mut restarted_queue, "after the restart 0");
    post_to_session(&mut restarted_queue, "after the restart 1");

    notification_history
        .take_session_queue(session_id, &restarted_queue, &[], &|_| false, true)
        .expect("take the new epoch");

    assert_eq!(notification_history.get_unread_entry_count(), 2);
    assert_eq!(
        list_merged_texts_with_repeat_counts(&notification_history),
        vec![
            ("before the restart".to_string(), 1),
            ("after the restart 0".to_string(), 1),
            ("after the restart 1".to_string(), 1),
        ]
    );
}
