//! Tests for the table of running changes: which changes overlap, which
//! requests a change holds, the order of the changes, and the end of a wait.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};

use super::super::{ChangeTurn, SessionFolder, SessionFolderError, ROOT_ENTRY_ID};
use super::*;

/// The names of `path_text`, which `/` separates.
fn split_path(path_text: &str) -> Vec<String> {
    path_text
        .split('/')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn build_rename(from_path_text: &str, to_path_text: &str) -> FolderChange {
    FolderChange::Rename {
        from_path_names: split_path(from_path_text),
        to_path_names: split_path(to_path_text),
    }
}

fn build_delete(path_text: &str) -> FolderChange {
    FolderChange::Delete {
        path_names: split_path(path_text),
    }
}

fn build_create(path_text: &str) -> FolderChange {
    FolderChange::Create {
        path_names: split_path(path_text),
    }
}

fn build_set_mode(path_text: &str) -> FolderChange {
    FolderChange::SetAttributes {
        path_names: split_path(path_text),
    }
}

fn build_pending_rename(from_path_text: &str, to_path_text: &str) -> Box<PendingRename> {
    let to_path_names = split_path(to_path_text);
    Box::new(PendingRename {
        entry_id: 2,
        new_parent_entry_id: ROOT_ENTRY_ID,
        new_entry_name: to_path_names.last().cloned().unwrap_or_default(),
        from_path_names: split_path(from_path_text),
        to_path_names,
        replaced_entry_id: None,
        source_attributes: FileServiceAttributes {
            entry_kind: FileEntryKind::RegularFile,
            file_length_bytes: 4,
            file_version: "version-1".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 1,
            entry_identity_key: "identity".to_string(),
        },
        replaced_spool_file_numbers: Vec::new(),
        replaced_outbox_entry_numbers: Vec::new(),
    })
}

/// A folder of a server that does not answer, with no outbox sender.
fn open_test_folder(state_directory: &std::path::Path) -> SessionFolder {
    let saved_server = SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("127.0.0.1:4242".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: std::time::SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    let folder = SessionFolder::open(state_directory, &saved_server).expect("the folder opens");
    folder.shared.is_sender_closed.store(true, Ordering::SeqCst);
    folder.shared.wake_outbox_sender();
    if let Some(sender_handle) = lock(&folder.shared.sender_thread_handle).take() {
        sender_handle.join().expect("the sender thread ends");
    }
    folder
}

fn start_test_change(folder: &SessionFolder, change: FolderChange) -> ChangeTicket {
    folder
        .shared
        .start_change(change, ChangeTurn::from_wait_limit(None))
        .expect("the change starts")
}

/// Start `change` on a thread of its own. The receiver gives its name once it
/// runs.
fn start_on_thread(
    folder: &SessionFolder,
    change: FolderChange,
    change_name: &'static str,
    start_sender: &std::sync::mpsc::Sender<&'static str>,
) {
    let change_ticket = folder.shared.queue_change(change);
    let start_sender = start_sender.clone();
    std::thread::spawn(move || {
        let change_wait = change_ticket.wait_for_turn(Instant::now() + Duration::from_secs(20));
        if matches!(change_wait, ChangeWait::Free { .. }) {
            let _ = start_sender.send(change_name);
        }
        change_ticket
    });
}

/// Whether no change started for 100 milliseconds.
fn has_no_start(start_receiver: &Receiver<&'static str>) -> bool {
    start_receiver
        .recv_timeout(Duration::from_millis(100))
        .is_err()
}

#[test]
fn two_changes_overlap_when_a_path_of_one_is_at_or_under_a_path_of_the_other() {
    let running_change = build_rename("docs", "papers");
    for (other_change, is_overlap) in [
        (build_delete("docs"), true),
        (build_delete("docs/old.txt"), true),
        (build_create("papers/new.txt"), true),
        (build_set_mode("papers"), true),
        (build_rename("notes.txt", "docs/notes.txt"), true),
        (build_delete(""), true),
        (build_delete("docs2"), false),
        (build_rename("notes.txt", "renamed.txt"), false),
    ] {
        assert_eq!(
            running_change.is_overlapping(&other_change),
            is_overlap,
            "{other_change:?}"
        );
        assert_eq!(
            other_change.is_overlapping(&running_change),
            is_overlap,
            "{other_change:?}"
        );
    }
}

#[test]
fn each_change_holds_the_names_the_entries_and_the_edits_that_it_decides() {
    let rename = build_rename("docs/a", "docs/b");
    let delete = build_delete("docs/a");
    let create = build_create("docs/a");
    let set_mode = build_set_mode("docs/a");
    let paths = ["", "docs", "docs/a", "docs/a/x", "docs/b", "docs/b/x", "c"].map(split_path);
    let list_held = |is_held: &dyn Fn(&[String]) -> bool| {
        paths
            .iter()
            .filter(|path_names| is_held(path_names))
            .map(|path_names| path_names.join("/"))
            .collect::<Vec<_>>()
    };
    let no_path: [&str; 0] = [];

    assert_eq!(
        list_held(&|path| rename.is_moving_name(path)),
        ["docs/a", "docs/b", "docs/b/x"]
    );
    assert_eq!(list_held(&|path| delete.is_moving_name(path)), no_path);
    assert_eq!(
        list_held(&|path| rename.is_moving_name_in(path)),
        ["docs", "docs/b", "docs/b/x"]
    );
    assert_eq!(list_held(&|path| delete.is_moving_name_in(path)), no_path);

    assert_eq!(
        list_held(&|path| rename.is_moving_entry(path)),
        ["docs/a", "docs/a/x"]
    );
    assert_eq!(list_held(&|path| delete.is_moving_entry(path)), no_path);
    assert_eq!(
        list_held(&|path| rename.is_ending_entry(path)),
        ["docs/b", "docs/b/x"]
    );
    assert_eq!(
        list_held(&|path| delete.is_ending_entry(path)),
        ["docs/a", "docs/a/x"]
    );

    assert_eq!(
        list_held(&|path| rename.is_holding_edit(path)),
        ["docs/a", "docs/a/x", "docs/b", "docs/b/x"]
    );
    assert_eq!(
        list_held(&|path| delete.is_holding_edit(path)),
        ["docs/a", "docs/a/x"]
    );
    assert_eq!(
        list_held(&|path| set_mode.is_holding_edit(path)),
        ["docs/a", "docs/a/x"]
    );
    assert_eq!(list_held(&|path| create.is_holding_edit(path)), no_path);
}

#[test]
fn overlapping_changes_run_in_order_and_another_change_does_not_wait() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    let first_ticket = start_test_change(&folder, build_rename("docs", "papers"));
    let (start_sender, start_receiver) = channel();

    start_on_thread(
        &folder,
        build_delete("papers/a.txt"),
        "second",
        &start_sender,
    );
    start_on_thread(&folder, build_delete("papers"), "third", &start_sender);
    drop(start_test_change(&folder, build_delete("notes.txt")));
    assert!(has_no_start(&start_receiver));

    drop(first_ticket);
    assert_eq!(start_receiver.recv(), Ok("second"));
    assert_eq!(start_receiver.recv(), Ok("third"));
    folder.close();
}

#[test]
fn a_change_that_waits_too_long_ends_with_the_error_of_its_limit() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    let _first_ticket = start_test_change(&folder, build_delete("notes.txt"));
    let start_late_change = |is_limited_by_caller| {
        folder
            .shared
            .start_change(
                build_delete("notes.txt"),
                ChangeTurn {
                    wait_deadline: Instant::now(),
                    is_limited_by_caller,
                },
            )
            .map(|_| ())
    };

    assert!(matches!(
        start_late_change(true),
        Err(SessionFolderError::OutboxEntrySending)
    ));
    assert!(matches!(
        start_late_change(false),
        Err(SessionFolderError::Unreachable)
    ));
    assert_eq!(
        lock(&folder.shared.running_changes.change_table)
            .change_records
            .len(),
        1
    );
    folder.close();
}

#[test]
fn a_close_ends_each_wait() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    let _first_ticket = start_test_change(&folder, build_delete("notes.txt"));
    let shared = Arc::clone(&folder.shared);
    let waiting_thread = std::thread::spawn(move || {
        let change_wait =
            shared.wait_for_blocking_change(|_| true, Instant::now() + Duration::from_secs(20));
        matches!(change_wait, ChangeWait::Closed)
    });

    folder.close();

    assert!(waiting_thread.join().expect("the wait ends"));
}

#[test]
fn an_unsettled_rename_goes_to_one_taker_and_keeps_its_place() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    let shared = &folder.shared;
    for (from_path_text, to_path_text) in [("a", "b"), ("c", "d")] {
        shared
            .queue_change(build_rename(from_path_text, to_path_text))
            .leave_unsettled(build_pending_rename(from_path_text, to_path_text));
    }

    let (first_ticket, first_rename) = shared.take_unsettled_rename(0).expect("the first one");
    assert_eq!(first_ticket.get_change_number(), 1);
    assert_eq!(first_rename.from_path_names, ["a"]);
    first_ticket.leave_unsettled(first_rename);
    let (second_ticket, second_rename) = shared.take_unsettled_rename(1).expect("the second one");
    assert_eq!(second_ticket.get_change_number(), 2);
    assert_eq!(second_rename.from_path_names, ["c"]);
    assert!(shared.take_unsettled_rename(1).is_none());

    let change_wait = shared.wait_for_blocking_change(
        |change| change.is_moving_name(&split_path("b")),
        Instant::now(),
    );
    let ChangeWait::Unsettled(taken_ticket, taken_rename) = change_wait else {
        panic!("the rename is not handed over");
    };
    assert_eq!(taken_ticket.get_change_number(), 1);
    assert_eq!(taken_rename.to_path_names, ["b"]);
    drop(taken_ticket);
    drop(second_ticket);
    assert!(!shared.running_changes.has_change(|_| true));
    folder.close();
}

#[test]
fn a_request_that_takes_no_wait_answers_only_with_no_change_in_its_way() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    let held_rename = start_test_change(&folder, build_rename("notes.txt", "papers.txt"));
    let is_free = |entry_name: &str, wait_duration: Duration| {
        let change_wait = folder.shared.wait_for_blocking_change(
            |change| change.is_moving_name(&split_path(entry_name)),
            Instant::now() + wait_duration,
        );
        matches!(change_wait, ChangeWait::Free { has_waited: false })
    };
    let long_wait = Duration::from_secs(3600);

    assert_eq!(
        run_without_change_wait(|| is_free("papers.txt", long_wait)),
        None
    );
    assert_eq!(
        run_without_change_wait(|| {
            let outer_answer = is_free("notes.txt", long_wait);
            assert_eq!(run_without_change_wait(|| 7), Some(7));
            outer_answer
        }),
        None
    );
    assert_eq!(
        run_without_change_wait(|| is_free("other.txt", long_wait)),
        Some(true)
    );
    assert!(!is_free("papers.txt", Duration::ZERO));

    drop(held_rename);
    assert_eq!(
        run_without_change_wait(|| is_free("papers.txt", long_wait)),
        Some(true)
    );
    folder.close();
}

#[test]
fn a_request_that_takes_no_wait_leaves_an_unsettled_rename_to_the_next_one() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    folder
        .shared
        .queue_change(build_rename("a", "b"))
        .leave_unsettled(build_pending_rename("a", "b"));

    assert_eq!(
        run_without_change_wait(|| folder.lookup_entry(ROOT_ENTRY_ID, "b").is_ok()),
        None
    );

    let (unsettled_ticket, unsettled_rename) = folder
        .shared
        .take_unsettled_rename(0)
        .expect("the rename is still unsettled");
    assert_eq!(unsettled_ticket.get_change_number(), 1);
    assert_eq!(unsettled_rename.to_path_names, ["b"]);
    drop(unsettled_ticket);
    folder.close();
}

#[test]
fn a_rename_that_starts_during_a_read_refuses_the_wait_of_the_read() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let folder = open_test_folder(state_directory.path());
    let mut held_renames = Vec::new();

    let read_answer = run_without_change_wait(|| {
        folder
            .read_between_changes(
                |change| change.is_moving_name(&split_path("b")),
                Instant::now(),
                || {
                    held_renames.push(start_test_change(&folder, build_rename("a", "b")));
                    Ok(())
                },
            )
            .is_ok()
    });

    assert_eq!(read_answer, None);
    assert_eq!(held_renames.len(), 1);
    drop(held_renames);
    folder.close();
}

#[test]
fn a_table_of_pending_renames_counts_on_from_the_highest_number() {
    let running_changes = RunningChanges::from_pending_renames(vec![
        (7, *build_pending_rename("c", "d")),
        (3, *build_pending_rename("a", "b")),
    ]);

    let change_table = lock(&running_changes.change_table);
    assert_eq!(change_table.next_change_number, 8);
    let change_numbers: Vec<u64> = change_table
        .change_records
        .iter()
        .map(|change_record| change_record.change_number)
        .collect();
    assert_eq!(change_numbers, [3, 7]);
}
