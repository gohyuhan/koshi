//! Tests for the choice of the changes that reach the apps of the viewer.

use std::sync::mpsc::{channel, Receiver};

use super::*;

fn make_change_events() -> (ChangeEvents, Receiver<SessionMachineChange>) {
    let (change_sender, change_receiver) = channel();
    let mut change_events = ChangeEvents::default();
    change_events.set_change_sender(change_sender);
    (change_events, change_receiver)
}

fn make_change(change_kind: SessionMachineChangeKind) -> SessionMachineChange {
    SessionMachineChange {
        folder_path_names: vec!["srv".to_string()],
        entry_name: "notes.md".to_string(),
        change_kind,
    }
}

fn note_content_change(change_events: &mut ChangeEvents, version: &str, has_unsent_edit: bool) {
    change_events.note_reported_change(
        make_change(SessionMachineChangeKind::ContentChanged),
        Some(version.to_string()),
        has_unsent_edit,
    );
}

fn list_changes(change_receiver: &Receiver<SessionMachineChange>) -> Vec<SessionMachineChange> {
    change_receiver.try_iter().collect()
}

fn notes_path_names() -> Vec<String> {
    vec!["srv".to_string(), "notes.md".to_string()]
}

#[test]
fn a_change_of_another_person_is_sent_and_the_viewer_s_own_save_is_not() {
    let (mut change_events, change_receiver) = make_change_events();
    change_events.note_saved_edit(&notes_path_names(), "v2", true);
    note_content_change(&mut change_events, "v2", false);
    note_content_change(&mut change_events, "v2", false);
    assert_eq!(list_changes(&change_receiver), []);
    note_content_change(&mut change_events, "v3", false);
    assert_eq!(
        list_changes(&change_receiver),
        [make_change(SessionMachineChangeKind::ContentChanged)]
    );
    note_content_change(&mut change_events, "v2", false);
    assert_eq!(list_changes(&change_receiver), []);
}

#[test]
fn a_change_during_an_unsent_edit_is_sent_when_the_save_gives_another_version() {
    let (mut change_events, change_receiver) = make_change_events();
    note_content_change(&mut change_events, "v3", true);
    assert_eq!(list_changes(&change_receiver), []);
    change_events.note_saved_edit(&notes_path_names(), "v2", false);
    assert_eq!(list_changes(&change_receiver), []);
    change_events.note_saved_edit(&notes_path_names(), "v4", true);
    assert_eq!(
        list_changes(&change_receiver),
        [make_change(SessionMachineChangeKind::ContentChanged)]
    );
}

#[test]
fn a_save_reported_before_its_answer_raises_no_change() {
    let (mut change_events, change_receiver) = make_change_events();
    note_content_change(&mut change_events, "v2", true);
    change_events.note_saved_edit(&notes_path_names(), "v2", true);
    assert_eq!(list_changes(&change_receiver), []);
}

#[test]
fn a_dropped_edit_sends_one_change() {
    let (mut change_events, change_receiver) = make_change_events();
    note_content_change(&mut change_events, "v3", true);
    change_events.note_dropped_edit(&notes_path_names());
    change_events.note_saved_edit(&notes_path_names(), "v4", true);
    assert_eq!(
        list_changes(&change_receiver),
        [make_change(SessionMachineChangeKind::ContentChanged)]
    );
}

#[test]
fn a_new_and_a_removed_entry_are_sent_during_an_unsent_edit() {
    let (mut change_events, change_receiver) = make_change_events();
    let changes = [
        make_change(SessionMachineChangeKind::Created {
            entry_kind: FileEntryKind::RegularFile,
        }),
        make_change(SessionMachineChangeKind::Removed {
            last_attributes: FileServiceAttributes {
                entry_kind: FileEntryKind::RegularFile,
                file_length_bytes: 5,
                file_version: "v1".to_string(),
                entry_identity_key: "1".to_string(),
                unix_mode: 0o644,
                modified_time_unix_ns: 0,
            },
        }),
    ];
    for change in &changes {
        change_events.note_reported_change(change.clone(), Some("v2".to_string()), true);
    }
    assert_eq!(list_changes(&change_receiver), changes);
}

#[test]
fn the_noted_versions_stay_bounded() {
    let (mut change_events, _change_receiver) = make_change_events();
    for file_index in 0..=MAX_NOTED_PATH_COUNT {
        change_events.note_saved_edit(&[format!("{file_index}")], "v1", true);
    }
    assert_eq!(change_events.saved_version_by_path.len(), 1);
}
