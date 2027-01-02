//! Tests for the queue of the changes on the session machine: which changes
//! join, which are left out, the most that wait, the rescan after a dropped one,
//! and the end.

use std::time::Duration;

use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes};

use super::super::id_table::ROOT_ENTRY_ID;
use super::*;

impl ChangeQueue {
    /// Take every change that waits, with those of each rescan.
    pub(crate) fn take_waiting_changes(&self) -> Vec<SessionMachineChange> {
        let mut queued_changes = lock(&self.queued_changes);
        std::iter::from_fn(|| self.take_next_change(&mut queued_changes)).collect()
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

/// Give an id to each entry of `path_text`, and return the last one.
fn assign_path(id_table: &Mutex<IdTable>, path_text: &str) -> u64 {
    split_path(path_text)
        .iter()
        .fold(ROOT_ENTRY_ID, |parent_entry_id, entry_name| {
            lock(id_table).assign_entry_id(parent_entry_id, entry_name)
        })
}

/// A queue of a folder with an id for each entry of `path_texts`, and the ids.
fn make_change_queue(path_texts: &[&str]) -> (ChangeQueue, Arc<Mutex<IdTable>>) {
    let table_folder = tempfile::tempdir().expect("the temp folder makes");
    let id_table = IdTable::open(&table_folder.path().join("ids")).expect("the id table opens");
    let id_table = Arc::new(Mutex::new(id_table));
    for path_text in path_texts {
        assign_path(&id_table, path_text);
    }
    (ChangeQueue::from_id_table(Arc::clone(&id_table)), id_table)
}

/// Each change with the names of its path joined by `/`.
fn describe_changes(changes: &[SessionMachineChange]) -> Vec<(String, SessionMachineChangeKind)> {
    changes
        .iter()
        .map(|change| (change.path_names.join("/"), change.change_kind.clone()))
        .collect()
}

/// Check the changes that `change_queue` gives now, each one a path and what
/// changed there.
fn assert_waiting_changes(
    change_queue: &ChangeQueue,
    expected_changes: &[(&str, SessionMachineChangeKind)],
) {
    let expected_changes: Vec<(String, SessionMachineChangeKind)> = expected_changes
        .iter()
        .map(|(path_text, change_kind)| (path_text.to_string(), change_kind.clone()))
        .collect();
    assert_eq!(
        describe_changes(&change_queue.take_waiting_changes()),
        expected_changes
    );
}

/// Fill `change_queue` with changes of files in the folder `full`.
fn fill_queue(change_queue: &ChangeQueue) {
    for file_index in 0..MAX_QUEUED_CHANGE_COUNT {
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
        let (change_queue, _id_table) = make_change_queue(&["srv"]);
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
        assert!(lock(&change_queue.queued_changes).number_by_slot.is_empty());
    }
}

#[test]
fn the_changes_of_other_paths_keep_the_order_of_their_first_change() {
    let (change_queue, _id_table) = make_change_queue(&["srv", "home"]);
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
fn a_change_in_a_folder_that_the_viewer_s_system_does_not_know_never_waits() {
    use SessionMachineChangeKind::ContentChanged;
    let (change_queue, _id_table) = make_change_queue(&["srv", "full"]);
    fill_queue(&change_queue);
    for folder_index in 0..100 {
        change_queue.push_change(make_change(
            &format!("srv/unknown {folder_index}/a.md"),
            ContentChanged,
        ));
    }
    change_queue.push_change(make_change("", ContentChanged));

    let queued_changes = lock(&change_queue.queued_changes);
    assert_eq!(
        queued_changes.notice_by_number.len(),
        MAX_QUEUED_CHANGE_COUNT
    );
    assert!(queued_changes.rescan_folder_entry_ids.is_empty());
}

#[test]
fn a_change_that_waits_follows_the_rename_of_its_folder_and_goes_with_its_removal() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let (change_queue, id_table) = make_change_queue(&["srv/old", "srv/gone/b.md"]);
    let renamed_folder_id = assign_path(&id_table, "srv/old");
    let parent_folder_id = assign_path(&id_table, "srv");
    let known_file_id = assign_path(&id_table, "srv/old/known.md");
    let removed_folder_id = assign_path(&id_table, "srv/gone");
    change_queue.push_change(make_change("srv/old/a.md", ContentChanged));
    change_queue.push_change(make_change("srv/gone/b.md", ContentChanged));
    lock(&change_queue.queued_changes).queue_folder_rescan(renamed_folder_id);
    lock(&change_queue.queued_changes).queue_folder_rescan(removed_folder_id);

    lock(&id_table).move_entry_id(renamed_folder_id, parent_folder_id, "new");
    lock(&id_table).move_entry_id(known_file_id, renamed_folder_id, "moved.md");
    lock(&id_table).remove_entry_subtree(removed_folder_id);

    assert_waiting_changes(
        &change_queue,
        &[
            ("srv/new/a.md", ContentChanged),
            ("srv/new", AttributesChanged),
            ("srv/new/moved.md", ContentChanged),
        ],
    );
}

#[test]
fn a_full_queue_rescans_the_folder_of_each_dropped_change_once() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let (change_queue, _id_table) = make_change_queue(&[
        "full",
        "srv/docs/notes.md",
        "srv/docs/drafts/a.md",
        "srv/docs/.DS_Store",
        "srv/other/b.md",
    ]);
    fill_queue(&change_queue);

    change_queue.push_change(make_change("full/0", make_removed("v1")));
    change_queue.push_change(make_change("full/1", AttributesChanged));
    assert!(lock(&change_queue.queued_changes)
        .rescan_folder_entry_ids
        .is_empty());
    for path_text in ["srv/docs/notes.md", "srv/docs/new.md", "top.txt"] {
        change_queue.push_change(make_change(path_text, ContentChanged));
    }

    let changes = change_queue.take_waiting_changes();
    let (waiting_changes, rescan_changes) = changes.split_at(MAX_QUEUED_CHANGE_COUNT);
    assert!(waiting_changes
        .iter()
        .all(|change| change.path_names[0] == "full"));
    assert_eq!(
        describe_changes(rescan_changes),
        [
            ("srv/docs", AttributesChanged),
            ("srv/docs/notes.md", ContentChanged),
            ("srv/docs/drafts", ContentChanged),
            ("srv/docs/.DS_Store", ContentChanged),
            ("", AttributesChanged),
            ("full", ContentChanged),
            ("srv", ContentChanged),
        ]
        .map(|(path_text, change_kind)| (path_text.to_string(), change_kind))
    );
}

#[test]
fn a_rescan_keeps_its_place_in_the_line_and_alternates_with_the_changes_behind_it() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let (change_queue, id_table) =
        make_change_queue(&["srv/a.md", "srv/b.md", "srv/c.md", "home/known.md"]);
    let rescan_folder = |path_text| {
        lock(&change_queue.queued_changes).queue_folder_rescan(assign_path(&id_table, path_text));
    };
    change_queue.push_change(make_change("home/1.md", ContentChanged));
    rescan_folder("srv");
    change_queue.push_change(make_change("home/2.md", ContentChanged));
    rescan_folder("home");
    change_queue.push_change(make_change("home/3.md", ContentChanged));

    assert_waiting_changes(
        &change_queue,
        &[
            ("home/1.md", ContentChanged),
            ("srv", AttributesChanged),
            ("srv/a.md", ContentChanged),
            ("home/2.md", ContentChanged),
            ("srv/b.md", ContentChanged),
            ("srv/c.md", ContentChanged),
            ("home", AttributesChanged),
            ("home/3.md", ContentChanged),
            ("home/known.md", ContentChanged),
        ],
    );
}

#[test]
fn a_change_that_is_dropped_during_the_rescan_of_its_folder_rescans_the_folder_again() {
    use SessionMachineChangeKind::{AttributesChanged, ContentChanged};
    let (change_queue, id_table) = make_change_queue(&["srv/a.md"]);
    let folder_entry_id = assign_path(&id_table, "srv");
    let rescan_folder = || {
        lock(&change_queue.queued_changes).queue_folder_rescan(folder_entry_id);
    };
    rescan_folder();
    rescan_folder();
    assert_eq!(
        change_queue.wait_for_next_change(),
        Some(make_change("srv", AttributesChanged))
    );
    rescan_folder();
    assert_waiting_changes(
        &change_queue,
        &[
            ("srv/a.md", ContentChanged),
            ("srv", AttributesChanged),
            ("srv/a.md", ContentChanged),
        ],
    );
}

#[test]
fn a_wait_ends_with_the_next_change_and_with_the_close() {
    let (change_queue, _id_table) = make_change_queue(&["srv"]);
    let (change_sender, change_receiver) = std::sync::mpsc::channel();
    let change = make_change("srv/notes.md", SessionMachineChangeKind::ContentChanged);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..2 {
                let _ = change_sender.send(change_queue.wait_for_next_change());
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
    let (change_queue, id_table) = make_change_queue(&["srv/notes.md"]);
    let change = make_change("srv/notes.md", SessionMachineChangeKind::ContentChanged);
    change_queue.push_change(change.clone());
    lock(&change_queue.queued_changes).queue_folder_rescan(assign_path(&id_table, "srv"));

    change_queue.close();
    change_queue.push_change(change);

    assert_eq!(change_queue.wait_for_next_change(), None);
    assert!(lock(&change_queue.queued_changes)
        .notice_by_number
        .is_empty());
}
