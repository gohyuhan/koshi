//! Tests for the choice of the changes that reach the apps of the viewer.

use super::super::id_table::ROOT_ENTRY_ID;
use super::*;

/// The changes of a folder that knows `srv/notes.md`, and their queue.
fn make_change_events() -> (ChangeEvents, Arc<ChangeQueue>) {
    let table_folder = tempfile::tempdir().expect("the temp folder makes");
    let mut id_table = IdTable::open(&table_folder.path().join("ids")).expect("the id table opens");
    let folder_entry_id = id_table.assign_entry_id(ROOT_ENTRY_ID, "srv");
    id_table.assign_entry_id(folder_entry_id, "notes.md");
    let id_table = Arc::new(Mutex::new(id_table));
    let change_queue = Arc::new(ChangeQueue::from_id_table(Arc::clone(&id_table)));
    let change_events = ChangeEvents::from_change_queue(Arc::clone(&change_queue), id_table);
    (change_events, change_queue)
}

fn make_change(change_kind: SessionMachineChangeKind) -> SessionMachineChange {
    SessionMachineChange {
        path_names: notes_path_names(),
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

fn notes_path_names() -> Vec<String> {
    vec!["srv".to_string(), "notes.md".to_string()]
}

#[test]
fn a_change_of_another_person_is_sent_and_the_viewer_s_own_save_is_not() {
    let (mut change_events, change_queue) = make_change_events();
    change_events.note_saved_edit(&notes_path_names(), "v2", true);
    note_content_change(&mut change_events, "v2", false);
    note_content_change(&mut change_events, "v2", false);
    assert_eq!(change_queue.take_waiting_changes(), []);
    note_content_change(&mut change_events, "v3", false);
    assert_eq!(
        change_queue.take_waiting_changes(),
        [make_change(SessionMachineChangeKind::ContentChanged)]
    );
    note_content_change(&mut change_events, "v2", false);
    assert_eq!(change_queue.take_waiting_changes(), []);
}

#[test]
fn a_change_during_an_unsent_edit_is_sent_when_the_save_gives_another_version() {
    let (mut change_events, change_queue) = make_change_events();
    note_content_change(&mut change_events, "v3", true);
    assert_eq!(change_queue.take_waiting_changes(), []);
    change_events.note_saved_edit(&notes_path_names(), "v2", false);
    assert_eq!(change_queue.take_waiting_changes(), []);
    change_events.note_saved_edit(&notes_path_names(), "v4", true);
    assert_eq!(
        change_queue.take_waiting_changes(),
        [make_change(SessionMachineChangeKind::ContentChanged)]
    );
}

#[test]
fn a_save_reported_before_its_answer_raises_no_change() {
    let (mut change_events, change_queue) = make_change_events();
    note_content_change(&mut change_events, "v2", true);
    change_events.note_saved_edit(&notes_path_names(), "v2", true);
    assert_eq!(change_queue.take_waiting_changes(), []);
}

#[test]
fn a_dropped_edit_sends_one_change() {
    let (mut change_events, change_queue) = make_change_events();
    note_content_change(&mut change_events, "v3", true);
    change_events.note_dropped_edit(&notes_path_names());
    change_events.note_saved_edit(&notes_path_names(), "v4", true);
    assert_eq!(
        change_queue.take_waiting_changes(),
        [make_change(SessionMachineChangeKind::ContentChanged)]
    );
}

#[test]
fn a_removed_and_a_new_entry_are_sent_during_an_unsent_edit() {
    let (mut change_events, change_queue) = make_change_events();
    let changes = [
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
        make_change(SessionMachineChangeKind::Created {
            entry_kind: FileEntryKind::RegularFile,
        }),
    ];
    for change in &changes {
        change_events.note_reported_change(change.clone(), Some("v2".to_string()), true);
    }
    assert_eq!(change_queue.take_waiting_changes(), changes);
}

#[test]
fn a_change_held_for_an_edit_is_sent_at_the_new_name_of_a_renamed_file() {
    let (mut change_events, change_queue) = make_change_events();
    note_content_change(&mut change_events, "v3", true);
    let file_entry_id = change_events
        .find_entry_id(&notes_path_names())
        .expect("the file has an id");
    lock(&change_events.id_table).move_entry_id(file_entry_id, ROOT_ENTRY_ID, "papers.md");

    let new_path_names = ["papers.md".to_string()];
    change_events.note_saved_edit(&new_path_names, "v4", true);
    assert_eq!(
        change_queue.take_waiting_changes(),
        [SessionMachineChange {
            path_names: new_path_names.to_vec(),
            change_kind: SessionMachineChangeKind::ContentChanged,
        }]
    );
}

#[test]
fn a_file_with_no_id_is_neither_held_nor_noted() {
    let (mut change_events, change_queue) = make_change_events();
    let new_path_names = ["srv".to_string(), "new.md".to_string()];
    let change = SessionMachineChange {
        path_names: new_path_names.to_vec(),
        change_kind: SessionMachineChangeKind::ContentChanged,
    };
    change_events.note_saved_edit(&new_path_names, "v2", true);
    change_events.note_reported_change(change.clone(), Some("v2".to_string()), true);
    assert_eq!(change_queue.take_waiting_changes(), [change]);
    assert!(change_events.saved_version_by_entry_id.is_empty());
    assert!(change_events.held_version_by_entry_id.is_empty());
}

#[test]
fn the_noted_versions_stay_bounded() {
    let mut version_by_entry_id = HashMap::new();
    for entry_id in 0..=MAX_NOTED_FILE_COUNT as u64 {
        insert_bounded(&mut version_by_entry_id, entry_id, "v1".to_string());
    }
    assert_eq!(version_by_entry_id.len(), 1);
}
