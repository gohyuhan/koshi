//! Tests for the queue of the changes on the session machine: which changes
//! join, the most that wait, the changes after a dropped one, and the end.

use std::time::Duration;

use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes};

use super::super::id_table::ROOT_ENTRY_ID;
use super::*;

impl ChangeQueue {
    /// Take every change that waits, with none for a dropped one.
    pub(crate) fn take_waiting_changes(&self) -> Vec<SessionMachineChange> {
        let mut queued_changes = lock(&self.queued_changes);
        std::iter::from_fn(|| queued_changes.take_first_change()).collect()
    }
}

/// The names of `path_text`, which `/` separates.
fn split_path(path_text: &str) -> Vec<String> {
    path_text
        .split('/')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn make_attributes(entry_kind: FileEntryKind, file_version: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind,
        file_length_bytes: 5,
        file_version: file_version.to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 0,
        entry_identity_key: String::new(),
    }
}

fn make_created(entry_kind: FileEntryKind) -> SessionMachineChangeKind {
    SessionMachineChangeKind::Created { entry_kind }
}

fn make_removed(file_version: &str) -> SessionMachineChangeKind {
    SessionMachineChangeKind::Removed {
        last_attributes: make_attributes(FileEntryKind::RegularFile, file_version),
    }
}

fn make_change(path_text: &str, change_kind: SessionMachineChangeKind) -> SessionMachineChange {
    SessionMachineChange {
        path_names: split_path(path_text),
        change_kind,
    }
}

/// A table with an id for each entry of `path_texts`.
fn make_id_table(path_texts: &[&str]) -> Mutex<IdTable> {
    let table_folder = tempfile::tempdir().expect("the temp folder makes");
    let mut id_table = IdTable::open(&table_folder.path().join("ids")).expect("the id table opens");
    for path_text in path_texts {
        split_path(path_text)
            .iter()
            .fold(ROOT_ENTRY_ID, |parent_entry_id, entry_name| {
                id_table.assign_entry_id(parent_entry_id, entry_name)
            });
    }
    Mutex::new(id_table)
}

/// Check that `change_queue` gives `expected_changes` next, each one a path and
/// what changed there.
fn assert_next_changes(
    change_queue: &ChangeQueue,
    id_table: &Mutex<IdTable>,
    expected_changes: &[(&str, SessionMachineChangeKind)],
) {
    for (path_text, change_kind) in expected_changes {
        assert_eq!(
            change_queue.wait_for_next_change(id_table),
            Some(make_change(path_text, change_kind.clone()))
        );
    }
}

/// Check that `change_queue` has no change to give.
fn assert_no_change_left(change_queue: &ChangeQueue) {
    let mut queued_changes = lock(&change_queue.queued_changes);
    assert_eq!(queued_changes.take_first_change(), None);
    assert_eq!(queued_changes.take_rescanned_change(), None);
    assert!(queued_changes.dropped_change_folders.is_empty());
}

/// Fill `change_queue` with changes of files in the folder `full`.
fn fill_queue(change_queue: &ChangeQueue) {
    for file_index in 0..MAX_QUEUED_PATH_CHANGE_COUNT {
        change_queue.push_change(make_change(
            &format!("full/{file_index}"),
            SessionMachineChangeKind::ContentChanged,
        ));
    }
}

#[test]
fn the_changes_of_one_path_join_into_one_removal_and_one_other_change() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let new_file = make_created(FileEntryKind::RegularFile);
    let new_folder = make_created(FileEntryKind::Directory);
    let cases: [(Vec<SessionMachineChangeKind>, Vec<SessionMachineChangeKind>); 11] = [
        (vec![ContentChanged; 500], vec![ContentChanged]),
        (
            vec![ContentChanged, AttributesChanged],
            vec![ContentChanged],
        ),
        (
            vec![AttributesChanged, ContentChanged],
            vec![ContentChanged],
        ),
        (
            vec![new_file.clone(), ContentChanged],
            vec![new_file.clone()],
        ),
        (
            vec![ContentChanged, new_file.clone()],
            vec![new_file.clone()],
        ),
        (vec![new_file.clone(), new_folder.clone()], vec![new_folder]),
        (
            vec![new_file.clone(), make_removed("v1")],
            vec![make_removed("v1")],
        ),
        (
            vec![ContentChanged, make_removed("v1")],
            vec![make_removed("v1")],
        ),
        (
            vec![make_removed("v1"), new_file.clone()],
            vec![make_removed("v1"), new_file.clone()],
        ),
        (
            vec![make_removed("v1"), new_file.clone(), make_removed("v2")],
            vec![make_removed("v1")],
        ),
        (
            vec![
                make_removed("v1"),
                new_file.clone(),
                make_removed("v2"),
                new_file.clone(),
            ],
            vec![make_removed("v1"), new_file],
        ),
    ];
    for (pushed_kinds, expected_kinds) in cases {
        let change_queue = ChangeQueue::default();
        for change_kind in &pushed_kinds {
            change_queue.push_change(make_change("srv/notes.md", change_kind.clone()));
        }
        let expected_changes: Vec<SessionMachineChange> = expected_kinds
            .into_iter()
            .map(|change_kind| make_change("srv/notes.md", change_kind))
            .collect();
        assert_eq!(
            change_queue.take_waiting_changes(),
            expected_changes,
            "{pushed_kinds:?}"
        );
        assert_eq!(lock(&change_queue.queued_changes).number_by_slot.len(), 0);
    }
}

#[test]
fn the_changes_of_other_paths_keep_the_order_of_their_first_change() {
    let change_queue = ChangeQueue::default();
    for path_text in ["srv/b", "srv/a", "srv/b", "home/a"] {
        change_queue.push_change(make_change(
            path_text,
            SessionMachineChangeKind::ContentChanged,
        ));
    }
    let expected_changes = ["srv/b", "srv/a", "home/a"]
        .map(|path_text| make_change(path_text, SessionMachineChangeKind::ContentChanged));
    assert_eq!(change_queue.take_waiting_changes(), expected_changes);

    change_queue.push_change(make_change(
        "srv/b",
        SessionMachineChangeKind::AttributesChanged,
    ));
    assert_eq!(
        change_queue.take_waiting_changes(),
        [make_change(
            "srv/b",
            SessionMachineChangeKind::AttributesChanged
        )]
    );
}

#[test]
fn a_full_queue_tells_the_apps_of_the_folder_of_each_dropped_change_and_of_its_known_entries() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let change_queue = ChangeQueue::default();
    let id_table = make_id_table(&[
        "srv/docs/notes.md",
        "srv/docs/drafts/a.md",
        "srv/docs/.DS_Store",
        "srv/other/b.md",
    ]);
    fill_queue(&change_queue);

    change_queue.push_change(make_change("full/0", make_removed("v1")));
    change_queue.push_change(make_change("full/1", AttributesChanged));
    assert!(lock(&change_queue.queued_changes)
        .dropped_change_folders
        .is_empty());
    for path_text in [
        "srv/docs/notes.md",
        "srv/docs/new.md",
        "home/unknown/c.md",
        "top.txt",
    ] {
        change_queue.push_change(make_change(path_text, ContentChanged));
    }

    for _ in 0..MAX_QUEUED_PATH_CHANGE_COUNT {
        let change = change_queue
            .wait_for_next_change(&id_table)
            .expect("a change waits");
        assert_eq!(change.path_names[0], "full");
    }
    assert_next_changes(
        &change_queue,
        &id_table,
        &[
            ("", AttributesChanged),
            ("srv", ContentChanged),
            ("home/unknown", AttributesChanged),
            ("srv/docs", AttributesChanged),
            ("srv/docs/drafts", ContentChanged),
            ("srv/docs/notes.md", ContentChanged),
        ],
    );
    assert_no_change_left(&change_queue);
}

#[test]
fn a_change_that_waits_comes_before_the_changes_for_a_dropped_one() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let change_queue = ChangeQueue::default();
    let id_table = make_id_table(&["srv/a.md"]);
    lock(&change_queue.queued_changes).keep_folder_of_dropped_change(split_path("srv/a.md"));

    assert_next_changes(&change_queue, &id_table, &[("srv", AttributesChanged)]);
    change_queue.push_change(make_change("home/b.md", ContentChanged));
    assert_next_changes(
        &change_queue,
        &id_table,
        &[("home/b.md", ContentChanged), ("srv/a.md", ContentChanged)],
    );
    assert_no_change_left(&change_queue);
}

#[test]
fn a_change_that_is_dropped_while_its_folder_is_given_gives_the_folder_again() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let change_queue = ChangeQueue::default();
    let id_table = make_id_table(&["srv/a.md"]);
    let drop_change = || {
        lock(&change_queue.queued_changes).keep_folder_of_dropped_change(split_path("srv/a.md"));
    };
    drop_change();
    assert_next_changes(&change_queue, &id_table, &[("srv", AttributesChanged)]);
    drop_change();
    assert_next_changes(
        &change_queue,
        &id_table,
        &[
            ("srv/a.md", ContentChanged),
            ("srv", AttributesChanged),
            ("srv/a.md", ContentChanged),
        ],
    );
    assert_no_change_left(&change_queue);
}

#[test]
fn the_folders_of_dropped_changes_stay_bounded() {
    let mut queued_changes = QueuedChanges {
        dropped_change_folders: (0..MAX_DROPPED_CHANGE_FOLDER_COUNT)
            .map(|folder_index| vec![format!("{folder_index:07}")])
            .collect(),
        ..QueuedChanges::default()
    };
    queued_changes.keep_folder_of_dropped_change(split_path("srv/a.md"));
    queued_changes.keep_folder_of_dropped_change(split_path("0000000/a.md"));
    assert_eq!(
        queued_changes.dropped_change_folders.len(),
        MAX_DROPPED_CHANGE_FOLDER_COUNT
    );
}

#[test]
fn a_wait_ends_with_the_next_change_and_with_the_close() {
    let change_queue = ChangeQueue::default();
    let id_table = make_id_table(&[]);
    let (change_sender, change_receiver) = std::sync::mpsc::channel();
    let change = make_change("srv/notes.md", SessionMachineChangeKind::ContentChanged);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..2 {
                let _ = change_sender.send(change_queue.wait_for_next_change(&id_table));
            }
        });
        let receive_next = || change_receiver.recv_timeout(Duration::from_secs(20));
        change_queue.push_change(change.clone());
        assert_eq!(receive_next(), Ok(Some(change.clone())));
        change_queue.close();
        assert_eq!(receive_next(), Ok(None));
    });
}

#[test]
fn a_closed_queue_holds_no_change() {
    let change_queue = ChangeQueue::default();
    let id_table = make_id_table(&["srv/notes.md"]);
    let change = make_change("srv/notes.md", SessionMachineChangeKind::ContentChanged);
    change_queue.push_change(change.clone());
    lock(&change_queue.queued_changes).keep_folder_of_dropped_change(split_path("srv/a.md"));

    change_queue.close();
    change_queue.push_change(change);

    assert_eq!(change_queue.wait_for_next_change(&id_table), None);
    assert_no_change_left(&change_queue);
}
