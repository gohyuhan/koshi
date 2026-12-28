//! Tests for the queue of the changes on the session machine: which changes
//! join, the most that wait, the rescan after a dropped change, and the end.

use std::time::Duration;

use koshi_ipc::file_service::{FileServiceAttributes, FileServiceEntry, FolderWatchState};
use koshi_link::file_service_client::ListedFolder;

use super::*;

impl ChangeQueue {
    /// Take every change that waits, with no rescan.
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
    SessionMachineChange::from_path_names(&split_path(path_text), change_kind)
        .expect("the path is no root")
}

/// Entries kept for each folder of `folders`: its path, and the name and the
/// kind of each entry.
fn make_kept_entries(folders: &[(&str, &[(&str, FileEntryKind)])]) -> Mutex<KeptEntries> {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    let listed_folders: Vec<ListedFolder> = folders
        .iter()
        .zip(1..)
        .map(|((path_text, entries), watch_number)| ListedFolder {
            folder_path_names: split_path(path_text),
            entries: entries
                .iter()
                .map(|(entry_name, entry_kind)| FileServiceEntry {
                    entry_name: (*entry_name).to_string(),
                    attributes: make_attributes(*entry_kind, "v1"),
                })
                .collect(),
            unrepresentable_entry_names: Vec::new(),
            folder: FolderWatchState {
                folder_attributes: make_attributes(FileEntryKind::Directory, "v1"),
                change_watch_number: Some(watch_number),
            },
        })
        .collect();
    let started = kept_entries.read_stamp();
    kept_entries.store_listing_answer(&listed_folders, 1, started);
    Mutex::new(kept_entries)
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
fn a_full_queue_drops_a_change_of_a_new_path_and_rescans_the_folder_of_every_dropped_one() {
    let change_queue = ChangeQueue::default();
    let kept_entries = make_kept_entries(&[
        ("srv", &[("docs", FileEntryKind::Directory)]),
        ("srv/docs", &[("notes.md", FileEntryKind::RegularFile)]),
        ("srv2", &[("other.md", FileEntryKind::RegularFile)]),
    ]);
    fill_queue(&change_queue);
    assert!(lock(&change_queue.queued_changes).rescan.is_none());

    change_queue.push_change(make_change("full/0", make_removed("v1")));
    change_queue.push_change(make_change(
        "full/1",
        SessionMachineChangeKind::AttributesChanged,
    ));
    assert!(lock(&change_queue.queued_changes).rescan.is_none());
    for path_text in ["srv/docs/notes.md", "srv/logs/today.log"] {
        change_queue.push_change(make_change(
            path_text,
            SessionMachineChangeKind::ContentChanged,
        ));
    }
    assert_eq!(
        lock(&change_queue.queued_changes).change_by_number.len(),
        MAX_QUEUED_PATH_CHANGE_COUNT
    );

    for _ in 0..MAX_QUEUED_PATH_CHANGE_COUNT {
        let change = change_queue
            .wait_for_next_change(&kept_entries)
            .expect("a change waits");
        assert_eq!(change.folder_path_names, ["full"]);
    }
    for (path_text, change_kind) in [
        ("srv", SessionMachineChangeKind::AttributesChanged),
        ("srv/docs", SessionMachineChangeKind::AttributesChanged),
        ("srv/docs", SessionMachineChangeKind::AttributesChanged),
        (
            "srv/docs/notes.md",
            SessionMachineChangeKind::ContentChanged,
        ),
    ] {
        assert_eq!(
            change_queue.wait_for_next_change(&kept_entries),
            Some(make_change(path_text, change_kind))
        );
    }
    let ended_rescan = lock(&change_queue.queued_changes)
        .rescan
        .take()
        .expect("the rescan waits for its next step");
    assert!(take_rescan_step(ended_rescan, &lock(&kept_entries)).is_none());
}

#[test]
fn a_change_that_waits_comes_before_the_rest_of_a_rescan() {
    let change_queue = ChangeQueue::default();
    let kept_entries = make_kept_entries(&[(
        "",
        &[
            ("home", FileEntryKind::Directory),
            ("srv", FileEntryKind::Directory),
        ],
    )]);
    lock(&change_queue.queued_changes).widen_rescan(split_path("srv"));
    lock(&change_queue.queued_changes).widen_rescan(split_path("home"));
    let home_change = make_change("home", SessionMachineChangeKind::AttributesChanged);
    let srv_change = make_change("srv", SessionMachineChangeKind::AttributesChanged);
    let new_change = make_change("srv/a", make_created(FileEntryKind::RegularFile));

    assert_eq!(
        change_queue.wait_for_next_change(&kept_entries),
        Some(home_change)
    );
    change_queue.push_change(new_change.clone());
    assert_eq!(
        change_queue.wait_for_next_change(&kept_entries),
        Some(new_change)
    );
    assert_eq!(
        change_queue.wait_for_next_change(&kept_entries),
        Some(srv_change)
    );
}

#[test]
fn a_change_that_is_dropped_during_a_rescan_step_starts_the_rescan_again_over_both_folders() {
    let mut queued_changes = QueuedChanges::default();
    let stepped_rescan = Rescan {
        folder_path_names: split_path("srv/docs"),
        last_position: Some(KeptPosition {
            folder_path_names: split_path("srv/docs"),
            entry_name: Some("notes.md".to_string()),
        }),
    };
    queued_changes.widen_rescan(split_path("srv/logs"));
    queued_changes.resume_rescan(stepped_rescan);

    let rescan = queued_changes.rescan.expect("a rescan waits");
    assert_eq!(rescan.folder_path_names, split_path("srv"));
    assert_eq!(rescan.last_position, None);
}

#[test]
fn a_wait_ends_with_the_next_change_and_with_the_close() {
    let change_queue = ChangeQueue::default();
    let kept_entries = make_kept_entries(&[]);
    let (change_sender, change_receiver) = std::sync::mpsc::channel();
    let change = make_change("srv/notes.md", SessionMachineChangeKind::ContentChanged);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..2 {
                let _ = change_sender.send(change_queue.wait_for_next_change(&kept_entries));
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
    let kept_entries = make_kept_entries(&[("srv", &[])]);
    let change = make_change("srv/notes.md", SessionMachineChangeKind::ContentChanged);
    change_queue.push_change(change.clone());
    lock(&change_queue.queued_changes).widen_rescan(split_path("srv"));

    change_queue.close();
    change_queue.push_change(change);

    assert_eq!(change_queue.wait_for_next_change(&kept_entries), None);
    assert_eq!(change_queue.take_waiting_changes(), []);
}
