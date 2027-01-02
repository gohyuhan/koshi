//! Tests for `NotificationQueue`: ids, repeats, eviction, text bounds and the
//! check of a queue another process sent.

use std::time::{Duration, SystemTime};

use super::*;

/// A session queue for a new session id.
fn create_session_queue() -> NotificationQueue {
    NotificationQueue::from_owner(NotificationQueueOwner::Session(SessionId::new()))
}

/// `seconds` after the Unix epoch.
fn compute_time_after_unix_epoch(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

#[test]
fn a_new_queue_is_empty_at_revision_zero_in_its_own_epoch() {
    let owner = NotificationQueueOwner::Client(ClientId::new());
    let first_queue = NotificationQueue::from_owner(owner);
    let second_queue = NotificationQueue::from_owner(owner);

    assert_eq!(first_queue.get_owner(), owner);
    assert_eq!(first_queue.get_revision(), 0);
    assert_eq!(first_queue.list_queued_entries().count(), 0);
    assert_ne!(first_queue.get_epoch(), second_queue.get_epoch());
}

#[test]
fn a_post_takes_the_next_sequence_under_the_queue_owner_and_epoch() {
    let mut notification_queue = create_session_queue();

    let first_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Error,
            "pane …a1b2 killed by signal 9.",
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(10),
        )
        .clone();
    let second_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Info,
            "pane …c3d4 exited 101",
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(11),
        )
        .clone();

    assert_eq!(
        first_entry,
        NotificationEntry {
            notification_id: NotificationId {
                owner: notification_queue.get_owner(),
                epoch: notification_queue.get_epoch(),
                sequence: 0,
            },
            source: NotificationSource::Core,
            severity: NotificationSeverity::Error,
            text: "pane …a1b2 killed by signal 9.".to_string(),
            created_at: compute_time_after_unix_epoch(10),
            repeat_count: 1,
            subject: None,
        }
    );
    assert_eq!(second_entry.notification_id.sequence, 1);
    assert_eq!(notification_queue.get_revision(), 2);
    assert_eq!(
        notification_queue
            .list_queued_entries()
            .cloned()
            .collect::<Vec<_>>(),
        vec![first_entry, second_entry]
    );
}

#[test]
fn a_post_equal_to_the_newest_entry_merges_into_it() {
    let mut notification_queue = create_session_queue();
    notification_queue.post_core_entry(
        NotificationSeverity::Warning,
        "below minimum size",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );

    let merged_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "below minimum size",
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(2),
        )
        .clone();

    assert_eq!(merged_entry.notification_id.sequence, 0);
    assert_eq!(merged_entry.repeat_count, 2);
    assert_eq!(merged_entry.created_at, compute_time_after_unix_epoch(2));
    assert_eq!(notification_queue.get_revision(), 2);
    assert_eq!(notification_queue.list_queued_entries().count(), 1);
}

#[test]
fn a_post_merges_into_the_newest_entry_only_when_it_reports_on_the_same_subject() {
    let mut notification_queue = create_session_queue();
    let first_bob_client_id = ClientId::new();
    let second_bob_client_id = ClientId::new();

    for (subject, created_at_seconds) in [
        (Some(NotificationSubject::Client(first_bob_client_id)), 1),
        (Some(NotificationSubject::Client(second_bob_client_id)), 2),
        (Some(NotificationSubject::Client(second_bob_client_id)), 3),
        (None, 4),
    ] {
        notification_queue.post_core_entry(
            NotificationSeverity::Info,
            "bob (2) left",
            subject,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(created_at_seconds),
        );
    }

    let listed_entries: Vec<(u64, Option<NotificationSubject>, u32)> = notification_queue
        .list_queued_entries()
        .map(|queued_entry| {
            (
                queued_entry.notification_id.sequence,
                queued_entry.subject.clone(),
                queued_entry.repeat_count,
            )
        })
        .collect();
    assert_eq!(
        listed_entries,
        vec![
            (0, Some(NotificationSubject::Client(first_bob_client_id)), 1),
            (
                1,
                Some(NotificationSubject::Client(second_bob_client_id)),
                2
            ),
            (2, None, 1),
        ]
    );
    assert_eq!(notification_queue.get_revision(), 4);
}

#[test]
fn a_post_about_a_pane_merges_only_into_an_entry_about_the_same_pane_and_kind() {
    let mut notification_queue = create_session_queue();
    let pane_id = PaneId::new();
    let pane_subject = |attention_reason_kind: AttentionReasonKind| {
        Some(NotificationSubject::Pane {
            pane_id,
            attention_reason_kind: Some(attention_reason_kind),
        })
    };

    for (subject, created_at_seconds) in [
        (pane_subject(AttentionReasonKind::ProgramBlocked), 1),
        (pane_subject(AttentionReasonKind::ProgramBlocked), 2),
        (pane_subject(AttentionReasonKind::ProgramDone), 3),
        (
            Some(NotificationSubject::Pane {
                pane_id: PaneId::new(),
                attention_reason_kind: Some(AttentionReasonKind::ProgramDone),
            }),
            4,
        ),
    ] {
        notification_queue.post_core_entry(
            NotificationSeverity::Warning,
            "code › pane …a1b2 · blocked",
            subject,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(created_at_seconds),
        );
    }

    let listed_entries: Vec<(u64, u32)> = notification_queue
        .list_queued_entries()
        .map(|queued_entry| {
            (
                queued_entry.notification_id.sequence,
                queued_entry.repeat_count,
            )
        })
        .collect();
    assert_eq!(listed_entries, vec![(0, 2), (1, 1), (2, 1)]);
}

#[test]
fn a_program_post_carries_its_sanitized_pane_label_and_merges_only_under_the_same_label() {
    let mut notification_queue = create_session_queue();
    let long_label = "t".repeat(MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT + 10);
    for pane_label in [
        "cargo\u{1b}[31m test",
        "cargo\u{1b}[31m test",
        "htop",
        &long_label,
    ] {
        notification_queue.post_program_entry(
            pane_label,
            NotificationSeverity::Info,
            "code · Done",
            None,
            compute_time_after_unix_epoch(10),
        );
    }
    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "code · Done",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(11),
    );

    let sources_and_repeat_counts: Vec<(NotificationSource, u32)> = notification_queue
        .list_queued_entries()
        .map(|queued_entry| (queued_entry.source.clone(), queued_entry.repeat_count))
        .collect();
    assert_eq!(
        sources_and_repeat_counts,
        [
            (
                NotificationSource::Program {
                    pane_label: sanitize_text_to_byte_count(
                        "cargo\u{1b}[31m test",
                        MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT
                    ),
                },
                2
            ),
            (
                NotificationSource::Program {
                    pane_label: "htop".to_string(),
                },
                1
            ),
            (
                NotificationSource::Program {
                    pane_label: "t".repeat(MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT),
                },
                1
            ),
            (NotificationSource::Core, 1),
        ]
    );
    let NotificationSource::Program { pane_label } = &sources_and_repeat_counts[0].0 else {
        panic!("the first entry is a program's");
    };
    assert!(!pane_label.contains('\u{1b}'), "{pane_label:?}");
}

#[test]
fn an_entry_between_two_equal_posts_keeps_all_three() {
    let mut notification_queue = create_session_queue();

    for text in ["a", "b", "a"] {
        notification_queue.post_core_entry(
            NotificationSeverity::Info,
            text,
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
        );
    }

    let listed_entries: Vec<(u64, &str, u32)> = notification_queue
        .list_queued_entries()
        .map(|queued_entry| {
            (
                queued_entry.notification_id.sequence,
                queued_entry.text.as_str(),
                queued_entry.repeat_count,
            )
        })
        .collect();
    assert_eq!(listed_entries, vec![(0, "a", 1), (1, "b", 1), (2, "a", 1)]);
}

#[test]
fn the_same_text_at_another_severity_is_a_new_entry() {
    let mut notification_queue = create_session_queue();

    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );
    notification_queue.post_core_entry(
        NotificationSeverity::Error,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );

    assert_eq!(notification_queue.list_queued_entries().count(), 2);
}

#[test]
fn a_full_queue_evicts_its_oldest_entry_and_keeps_its_sequences_without_a_gap() {
    let mut notification_queue = create_session_queue();

    for posted_entry_index in 0..=MAX_QUEUED_NOTIFICATION_COUNT {
        notification_queue.post_core_entry(
            NotificationSeverity::Info,
            &format!("entry {posted_entry_index}"),
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
        );
    }

    let sequences: Vec<u64> = notification_queue
        .list_queued_entries()
        .map(|queued_entry| queued_entry.notification_id.sequence)
        .collect();
    assert_eq!(sequences, (1..=256).collect::<Vec<u64>>());
    assert_eq!(notification_queue.get_revision(), 257);
}

#[test]
fn a_post_removes_refused_characters_and_cuts_the_text_to_its_bound() {
    let mut notification_queue = create_session_queue();

    let escaped_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "file\u{1b}[2J.kdl",
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
        )
        .clone();
    let long_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            &"a".repeat(5000),
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
        )
        .clone();

    assert_eq!(escaped_entry.text, "file[2J.kdl");
    assert_eq!(
        long_entry.text,
        format!(
            "{}{NOTIFICATION_CUT_MARK}",
            "a".repeat(MAX_NOTIFICATION_TEXT_BYTE_COUNT - NOTIFICATION_CUT_MARK.len())
        )
    );
}

#[test]
fn a_text_that_fits_after_its_refused_characters_go_is_whole_and_keeps_no_mark() {
    let fitting_text = format!("\u{1b}{}", "a".repeat(MAX_NOTIFICATION_TEXT_BYTE_COUNT));
    let longer_text = "a".repeat(MAX_NOTIFICATION_TEXT_BYTE_COUNT + 1);

    assert!(is_whole_notification_text(&fitting_text));
    assert_eq!(
        fit_notification_text(&fitting_text),
        "a".repeat(MAX_NOTIFICATION_TEXT_BYTE_COUNT)
    );
    assert!(!is_whole_notification_text(&longer_text));
    assert_eq!(
        fit_notification_text(&longer_text),
        format!(
            "{}{NOTIFICATION_CUT_MARK}",
            "a".repeat(MAX_NOTIFICATION_TEXT_BYTE_COUNT - NOTIFICATION_CUT_MARK.len())
        )
    );
}

#[test]
fn a_cut_text_keeps_whole_characters_in_front_of_the_mark() {
    let long_text = "日".repeat(2000);

    let fitted_text = fit_notification_text(&long_text);

    assert_eq!(
        fitted_text,
        format!("{}{NOTIFICATION_CUT_MARK}", "日".repeat(1364))
    );
    assert_eq!(fitted_text.len(), 4095);
}

#[test]
fn a_repeat_is_compared_after_the_text_is_sanitized() {
    let mut notification_queue = create_session_queue();

    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a\u{7f}",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );
    let merged_entry = notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
    );

    assert_eq!(merged_entry.repeat_count, 2);
}

#[test]
fn a_repeat_count_saturates() {
    let mut notification_queue = create_session_queue();
    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );
    notification_queue.queued_entries[0].repeat_count = u32::MAX;

    let merged_entry = notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(2),
    );

    assert_eq!(merged_entry.repeat_count, u32::MAX);
}

#[test]
fn a_post_of_several_repeats_counts_each_one() {
    let mut notification_queue = create_session_queue();
    let three_posts = NonZeroU32::new(3).expect("3 is not zero");

    let new_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "a",
            None,
            three_posts,
            compute_time_after_unix_epoch(1),
        )
        .clone();
    let merged_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Warning,
            "a",
            None,
            three_posts,
            compute_time_after_unix_epoch(2),
        )
        .clone();

    assert_eq!(new_entry.repeat_count, 3);
    assert_eq!(new_entry.notification_id.sequence, 0);
    assert_eq!(merged_entry.repeat_count, 6);
    assert_eq!(merged_entry.notification_id.sequence, 0);
    assert_eq!(merged_entry.created_at, compute_time_after_unix_epoch(2));
    assert_eq!(notification_queue.list_queued_entries().count(), 1);
    assert_eq!(notification_queue.get_revision(), 6);
}

#[test]
fn a_post_of_several_repeats_saturates_the_repeat_count() {
    let mut notification_queue = create_session_queue();
    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MAX,
        compute_time_after_unix_epoch(1),
    );

    let merged_entry = notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MAX,
        compute_time_after_unix_epoch(2),
    );

    assert_eq!(merged_entry.repeat_count, u32::MAX);
    assert_eq!(notification_queue.get_revision(), 2 * u64::from(u32::MAX));
}

#[test]
fn a_queue_survives_a_serde_round_trip() {
    let mut notification_queue = create_session_queue();
    notification_queue.post_core_entry(
        NotificationSeverity::Error,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );

    let encoded_queue = serde_json::to_string(&notification_queue).expect("encode");
    let decoded_queue: NotificationQueue = serde_json::from_str(&encoded_queue).expect("decode");

    assert_eq!(decoded_queue, notification_queue);
}

#[test]
fn a_question_with_no_number_is_about_no_pane_and_survives_a_serde_round_trip() {
    let mut own_queue =
        NotificationQueue::from_owner(NotificationQueueOwner::Client(ClientId::new()));
    let question_entry = own_queue
        .post_core_entry(
            NotificationSeverity::Info,
            "a",
            Some(NotificationSubject::RemoteActionRequest),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(1),
        )
        .clone();

    assert_eq!(question_entry.find_subject_pane_id(), None);
    let question_json = serde_json::to_value(&question_entry).expect("the entry encodes");
    assert_eq!(question_json["subject"], "RemoteActionRequest");
    assert_eq!(
        serde_json::from_value::<NotificationEntry>(question_json).expect("the entry decodes"),
        question_entry
    );
}

#[test]
fn every_waiting_edit_question_is_about_no_pane_and_survives_a_serde_round_trip() {
    for waiting_edit_question in [
        WaitingEditQuestion::SendEdit,
        WaitingEditQuestion::SendDeletion,
        WaitingEditQuestion::ReplaceChangedFile {
            server_reference: "desk".to_string(),
            copy_file_name: "report (laptop).pdf".to_string(),
        },
        WaitingEditQuestion::RestoreDeletedFile,
        WaitingEditQuestion::KeepRefusedEdit,
        WaitingEditQuestion::KeepUnreadableEdit,
    ] {
        let mut own_queue =
            NotificationQueue::from_owner(NotificationQueueOwner::Client(ClientId::new()));
        let question_entry = own_queue
            .post_core_entry(
                NotificationSeverity::Info,
                "a",
                Some(NotificationSubject::WaitingEdit {
                    entry_number: 7,
                    waiting_edit_question,
                }),
                NonZeroU32::MIN,
                compute_time_after_unix_epoch(1),
            )
            .clone();

        assert_eq!(question_entry.find_subject_pane_id(), None);
        let question_json = serde_json::to_string(&question_entry).expect("the entry encodes");
        assert_eq!(
            serde_json::from_str::<NotificationEntry>(&question_json).expect("the entry decodes"),
            question_entry
        );
    }
}

#[test]
fn validating_a_queue_accepts_its_own_entries() {
    let mut notification_queue = create_session_queue();
    notification_queue.post_core_entry(
        NotificationSeverity::Error,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );

    assert_eq!(notification_queue.validate_queued_entries(), Ok(()));
}

#[test]
fn validating_a_queue_refuses_an_entry_of_another_queue() {
    let mut notification_queue = create_session_queue();
    let client_owner = NotificationQueueOwner::Client(ClientId::new());
    notification_queue.post_core_entry(
        NotificationSeverity::Error,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );
    notification_queue.queued_entries[0].notification_id.owner = client_owner;
    let foreign_id = notification_queue.queued_entries[0].notification_id;

    assert_eq!(
        notification_queue.validate_queued_entries(),
        Err(NotificationQueueError::ForeignEntry {
            notification_id: foreign_id
        })
    );

    notification_queue.queued_entries[0].notification_id.owner = notification_queue.get_owner();
    notification_queue.queued_entries[0].notification_id.epoch = NotificationEpoch::new();
    let other_epoch_id = notification_queue.queued_entries[0].notification_id;
    assert_eq!(
        notification_queue.validate_queued_entries(),
        Err(NotificationQueueError::ForeignEntry {
            notification_id: other_epoch_id
        })
    );
}

#[test]
fn validating_a_queue_refuses_more_entries_than_the_bound() {
    let mut notification_queue = create_session_queue();
    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "a",
        None,
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(1),
    );
    let template_entry = notification_queue.queued_entries[0].clone();
    notification_queue.queued_entries = std::iter::repeat_n(template_entry, 257).collect();

    assert_eq!(
        notification_queue.validate_queued_entries(),
        Err(NotificationQueueError::TooManyEntries {
            queued_entry_count: 257
        })
    );
}

#[test]
fn severities_order_from_the_quietest_to_the_loudest() {
    let mut severities = [
        NotificationSeverity::Error,
        NotificationSeverity::Info,
        NotificationSeverity::Warning,
    ];
    severities.sort();

    assert_eq!(
        severities,
        [
            NotificationSeverity::Info,
            NotificationSeverity::Warning,
            NotificationSeverity::Error,
        ]
    );
}

#[test]
fn a_replacing_post_takes_the_place_of_the_newest_entry_that_holds_the_replaced_text() {
    let mut notification_queue = create_session_queue();
    let dropped_client_id = ClientId::new();
    let returning_client_id = ClientId::new();
    let disconnected_entry = notification_queue
        .post_core_entry(
            NotificationSeverity::Info,
            "bob (2) disconnected",
            Some(NotificationSubject::Client(dropped_client_id)),
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(10),
        )
        .clone();

    let reconnected_entry = notification_queue
        .post_core_entry_replacing(
            NotificationSeverity::Info,
            "bob (2) reconnected",
            Some(NotificationSubject::Client(returning_client_id)),
            "bob (2) disconnected",
            compute_time_after_unix_epoch(12),
        )
        .clone();

    assert_eq!(
        reconnected_entry,
        NotificationEntry {
            notification_id: disconnected_entry.notification_id,
            source: NotificationSource::Core,
            severity: NotificationSeverity::Info,
            text: "bob (2) reconnected".to_string(),
            created_at: compute_time_after_unix_epoch(12),
            repeat_count: 2,
            subject: Some(NotificationSubject::Client(returning_client_id)),
        }
    );
    assert_eq!(
        notification_queue
            .list_queued_entries()
            .cloned()
            .collect::<Vec<_>>(),
        vec![reconnected_entry]
    );
    assert_eq!(notification_queue.get_revision(), 2);
}

#[test]
fn a_replacing_post_adds_an_entry_when_the_newest_entry_is_another_text_severity_or_source() {
    let client_id = ClientId::new();
    let post_reconnected = |notification_queue: &mut NotificationQueue| {
        notification_queue
            .post_core_entry_replacing(
                NotificationSeverity::Info,
                "bob (2) reconnected",
                Some(NotificationSubject::Client(client_id)),
                "bob (2) disconnected",
                compute_time_after_unix_epoch(12),
            )
            .clone()
    };

    let mut empty_queue = create_session_queue();
    let first_entry = post_reconnected(&mut empty_queue);
    assert_eq!(
        (
            first_entry.notification_id.sequence,
            first_entry.repeat_count
        ),
        (0, 1)
    );

    for (severity, newest_text) in [
        (NotificationSeverity::Info, "carol (3) joined remotely"),
        (NotificationSeverity::Warning, "bob (2) disconnected"),
    ] {
        let mut notification_queue = create_session_queue();
        notification_queue.post_core_entry(
            severity,
            newest_text,
            None,
            NonZeroU32::MIN,
            compute_time_after_unix_epoch(10),
        );

        let posted_entry = post_reconnected(&mut notification_queue);

        assert_eq!(
            (
                posted_entry.notification_id.sequence,
                posted_entry.text.as_str(),
                posted_entry.repeat_count
            ),
            (1, "bob (2) reconnected", 1),
            "newest entry {severity:?} {newest_text:?}"
        );
        assert_eq!(notification_queue.list_queued_entries().count(), 2);
        assert_eq!(notification_queue.get_revision(), 2);
    }
}

#[test]
fn a_replacing_post_of_the_newest_entrys_own_text_and_subject_merges_as_a_repeat() {
    let mut notification_queue = create_session_queue();
    let client_id = ClientId::new();
    notification_queue.post_core_entry(
        NotificationSeverity::Info,
        "bob (2) reconnected",
        Some(NotificationSubject::Client(client_id)),
        NonZeroU32::MIN,
        compute_time_after_unix_epoch(10),
    );

    let posted_entry = notification_queue
        .post_core_entry_replacing(
            NotificationSeverity::Info,
            "bob (2) reconnected",
            Some(NotificationSubject::Client(client_id)),
            "bob (2) disconnected",
            compute_time_after_unix_epoch(12),
        )
        .clone();

    assert_eq!(
        (
            posted_entry.notification_id.sequence,
            posted_entry.repeat_count
        ),
        (0, 2)
    );
    assert_eq!(notification_queue.list_queued_entries().count(), 1);
}

#[test]
fn end_sentence_adds_a_period_only_to_a_text_with_no_sentence_end() {
    for (message_text, ended_text) in [
        ("no tab here", "no tab here."),
        ("run `koshi join 1`", "run `koshi join 1`."),
        ("No tab here.", "No tab here."),
        ("Open a.png?", "Open a.png?"),
        ("Moving…", "Moving…"),
        ("a line\n", "a line\n"),
        ("", ""),
    ] {
        assert_eq!(end_sentence(message_text), ended_text);
    }
}
