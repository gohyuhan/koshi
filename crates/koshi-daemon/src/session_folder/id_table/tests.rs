//! Tests for the id table: assignment, touch order, eviction, load,
//! the `ids` file, the served versions, and the `served-versions` file.

use std::path::PathBuf;

use super::*;

/// One table in one test folder.
struct TestIdTable {
    _folder: tempfile::TempDir,
    ids_file_path: PathBuf,
    table: IdTable,
}

/// Append pending lines to the `ids` file at `ids_file_path`.
fn append_pending_lines(ids_file_path: &Path, pending_lines: &[String]) {
    use std::io::Write as _;
    let mut append_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ids_file_path)
        .expect("the ids file opens for append");
    append_file
        .write_all(pending_lines.concat().as_bytes())
        .expect("the lines write");
}

fn open_test_table() -> TestIdTable {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let ids_file_path = folder.path().join("ids");
    let table = IdTable::open(&ids_file_path).expect("the table opens");
    TestIdTable {
        _folder: folder,
        ids_file_path,
        table,
    }
}

#[test]
fn replay_keeps_a_parent_newer_than_its_last_appended_child() {
    let mut saved = open_test_table();
    let parent = saved.table.assign_entry_id(ROOT_ENTRY_ID, "folder");
    let child = saved.table.assign_entry_id(parent, "child");
    append_pending_lines(
        &saved.ids_file_path,
        &saved.table.take_pending_append_lines(),
    );
    let replayed = IdTable::open(&saved.ids_file_path).unwrap();
    assert_eq!(replayed.least_recently_used_leaf_id(), Some(child));
    assert_eq!(
        replayed.get_path_names(child),
        Some(vec!["folder".into(), "child".into()])
    );
}

#[test]
fn a_folder_lists_the_ids_that_stand_directly_in_it() {
    let mut test_table = open_test_table();
    let folder_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "src");
    let nested_folder_id = test_table.table.assign_entry_id(folder_id, "net");
    let main_file_id = test_table.table.assign_entry_id(folder_id, "main.rs");
    let file_id = test_table.table.assign_entry_id(nested_folder_id, "tcp.rs");
    let split_path = |path_text: &str| -> Vec<String> {
        path_text
            .split_terminator('/')
            .map(str::to_string)
            .collect()
    };

    for (parent_entry_id, expected_ids) in [
        (ROOT_ENTRY_ID, vec![folder_id]),
        (folder_id, vec![nested_folder_id, main_file_id]),
        (nested_folder_id, vec![file_id]),
        (main_file_id, vec![]),
        (999_999, vec![]),
    ] {
        assert_eq!(
            test_table.table.list_child_entry_ids(parent_entry_id),
            expected_ids,
            "{parent_entry_id}"
        );
    }
    for (path_text, expected_id) in [
        ("", Some(ROOT_ENTRY_ID)),
        ("src/net/tcp.rs", Some(file_id)),
        ("src/net/udp.rs", None),
        ("home/net", None),
    ] {
        assert_eq!(
            test_table
                .table
                .find_entry_id_by_path(&split_path(path_text)),
            expected_id,
            "{path_text}"
        );
    }
}

#[test]
fn path_of_id_walks_parents_to_root() {
    let mut test_table = open_test_table();
    let folder_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "src");
    let file_id = test_table.table.assign_entry_id(folder_id, "main.rs");
    assert_eq!(
        test_table.table.get_path_names(file_id),
        Some(vec!["src".to_string(), "main.rs".to_string()])
    );
    assert_eq!(
        test_table.table.get_path_names(ROOT_ENTRY_ID),
        Some(Vec::<String>::new())
    );
    assert_eq!(test_table.table.get_path_names(999_999), None);
}

#[test]
fn touching_entry_touches_every_ancestor_so_parent_outlives_child() {
    let mut test_table = open_test_table();
    let first_child_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "a");
    let second_child_id = test_table.table.assign_entry_id(first_child_id, "b");
    let third_child_id = test_table.table.assign_entry_id(second_child_id, "c");
    test_table.table.touch_entry(third_child_id);
    let stamp_of = |entry_id: u64| test_table.table.use_stamp_by_entry_id[&entry_id];
    assert!(stamp_of(ROOT_ENTRY_ID) > stamp_of(first_child_id));
    assert!(stamp_of(first_child_id) > stamp_of(second_child_id));
    assert!(stamp_of(second_child_id) > stamp_of(third_child_id));
}

#[test]
fn assigning_1000001st_id_evicts_least_recently_used_leaf_and_root_stays() {
    let mut test_table = open_test_table();
    let mut first_entry_id = 0u64;
    let mut middle_entry_id = 0u64;
    for entry_index in 0..(MAX_ENTRY_ID_COUNT - 1) {
        let entry_id = test_table
            .table
            .assign_entry_id(ROOT_ENTRY_ID, &format!("entry-{entry_index}"));
        if entry_index == 0 {
            first_entry_id = entry_id;
        }
        if entry_index == 500_000 {
            middle_entry_id = entry_id;
        }
    }
    assert_eq!(
        test_table.table.record_by_entry_id.len(),
        MAX_ENTRY_ID_COUNT
    );
    // Touch the middle entry: the first entry is now the longest-unused leaf.
    test_table.table.touch_entry(middle_entry_id);
    let new_entry_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "entry-new");
    assert_eq!(test_table.table.get_path_names(first_entry_id), None);
    assert_eq!(
        test_table.table.get_path_names(middle_entry_id),
        Some(vec!["entry-500000".to_string()])
    );
    assert_eq!(
        test_table.table.get_path_names(new_entry_id),
        Some(vec!["entry-new".to_string()])
    );
    assert_eq!(
        test_table.table.get_path_names(ROOT_ENTRY_ID),
        Some(Vec::<String>::new())
    );
    assert_eq!(
        test_table.table.record_by_entry_id.len(),
        MAX_ENTRY_ID_COUNT
    );
}

#[test]
fn reloaded_table_assigns_same_ids_for_same_paths_and_continues_counter() {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let ids_file_path = folder.path().join("ids");
    let (folder_id, file_id, next_expected_id);
    {
        let mut table = IdTable::open(&ids_file_path).expect("the table opens");
        folder_id = table.assign_entry_id(ROOT_ENTRY_ID, "src");
        file_id = table.assign_entry_id(folder_id, "main.rs");
        let pending_lines = table.take_pending_append_lines();
        append_pending_lines(&ids_file_path, &pending_lines);
        table.note_lines_appended(pending_lines.len());
        next_expected_id = table.next_entry_id;
    }
    let mut reopened_table = IdTable::open(&ids_file_path).expect("the table reopens");
    assert_eq!(
        reopened_table.assign_entry_id(ROOT_ENTRY_ID, "src"),
        folder_id
    );
    assert_eq!(
        reopened_table.assign_entry_id(folder_id, "main.rs"),
        file_id
    );
    assert_eq!(
        reopened_table.get_path_names(file_id),
        Some(vec!["src".to_string(), "main.rs".to_string()])
    );
    assert_eq!(
        reopened_table.assign_entry_id(ROOT_ENTRY_ID, "other.rs"),
        next_expected_id
    );
}

#[test]
fn counter_line_and_assign_lines_replay_to_highest_assigned_plus_one() {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let ids_file_path = folder.path().join("ids");
    std::fs::write(
        &ids_file_path,
        "{\"next_entry_id\":10}\n\
         {\"entry_id\":25,\"parent_entry_id\":1,\"entry_name\":\"kept.rs\"}\n",
    )
    .expect("the ids file writes");
    let mut table = IdTable::open(&ids_file_path).expect("the table opens");
    assert_eq!(table.next_entry_id, 26);
    assert_eq!(table.get_path_names(25), Some(vec!["kept.rs".to_string()]));
    assert_eq!(table.assign_entry_id(ROOT_ENTRY_ID, "kept.rs"), 25);
}

#[test]
fn unterminated_final_line_is_ignored_and_earlier_lines_load() {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let ids_file_path = folder.path().join("ids");
    std::fs::write(
        &ids_file_path,
        "{\"next_entry_id\":4}\n\
         {\"entry_id\":2,\"parent_entry_id\":1,\"entry_name\":\"a.rs\"}\n\
         {\"entry_id\":3,\"parent_entry_id\":1,\"entry_name\":\"b.rs\"}",
    )
    .expect("the ids file writes");
    let mut table = IdTable::open(&ids_file_path).expect("the table opens");
    assert_eq!(table.get_path_names(2), Some(vec!["a.rs".to_string()]));
    assert_eq!(table.get_path_names(3), None);
    // The next assign lands on a clean line boundary and survives a reload.
    let new_entry_id = table.assign_entry_id(ROOT_ENTRY_ID, "c.rs");
    let pending_lines = table.take_pending_append_lines();
    append_pending_lines(&ids_file_path, &pending_lines);
    drop(table);
    let reopened_table = IdTable::open(&ids_file_path).expect("the table reopens");
    assert_eq!(
        reopened_table.get_path_names(new_entry_id),
        Some(vec!["c.rs".to_string()])
    );
    assert_eq!(
        reopened_table.get_path_names(2),
        Some(vec!["a.rs".to_string()])
    );
}

#[test]
fn malformed_middle_line_empties_table_counter_starts_at_or_above_2_to_the_62_and_file_is_rewritten(
) {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let ids_file_path = folder.path().join("ids");
    std::fs::write(
        &ids_file_path,
        "{\"next_entry_id\":4}\n\
         {\"entry_id\":2,\"parent_entry_id\":1,\"entry_name\":\"a.rs\"}\n\
         not json\n\
         {\"entry_id\":3,\"parent_entry_id\":1,\"entry_name\":\"b.rs\"}\n",
    )
    .expect("the ids file writes");
    let table = IdTable::open(&ids_file_path).expect("the table opens");
    assert_eq!(table.record_by_entry_id.len(), 1);
    assert!(table.record_by_entry_id.contains_key(&ROOT_ENTRY_ID));
    assert!(table.next_entry_id >= (1u64 << 62));
    assert!(table.next_entry_id < (1u64 << 63));
    let rewritten_text = std::fs::read_to_string(&ids_file_path).expect("the ids file reads");
    let rewritten_lines: Vec<&str> = rewritten_text.lines().collect();
    assert_eq!(rewritten_lines.len(), 1);
    let counter_line: serde_json::Value =
        serde_json::from_str(rewritten_lines[0]).expect("the counter line decodes");
    assert_eq!(
        counter_line["next_entry_id"].as_u64(),
        Some(table.next_entry_id)
    );
}

#[test]
fn rewrite_whole_file_holds_live_ids_in_use_order() {
    let mut test_table = open_test_table();
    let first_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "a.rs");
    let second_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "b.rs");
    let third_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "c.rs");
    test_table.table.touch_entry(first_id);
    let (rewrite_text, rewrite_line_count) = test_table.table.render_rewrite_text();
    write_rewritten_file(&test_table.ids_file_path, &rewrite_text).expect("the rewrite runs");
    test_table.table.note_rewritten(rewrite_line_count);
    let file_text = std::fs::read_to_string(&test_table.ids_file_path).expect("the ids file reads");
    let mut entry_ids_in_order: Vec<u64> = Vec::new();
    for line_text in file_text.lines() {
        let parsed_line: serde_json::Value =
            serde_json::from_str(line_text).expect("the line decodes");
        if let Some(entry_id) = parsed_line["entry_id"].as_u64() {
            entry_ids_in_order.push(entry_id);
        }
    }
    assert_eq!(
        entry_ids_in_order,
        [second_id, third_id, first_id, ROOT_ENTRY_ID]
    );
}

#[test]
fn id_that_left_answers_no_path() {
    let mut test_table = open_test_table();
    let gone_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "gone.rs");
    assert!(test_table.table.remove_record(gone_id).is_some());
    assert_eq!(test_table.table.get_path_names(gone_id), None);
    assert!(test_table.table.remove_record(gone_id).is_none());
}

#[test]
fn find_entry_id_answers_the_standing_id_and_queues_no_line() {
    let mut test_table = open_test_table();
    let folder_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "src");
    let _ = test_table.table.take_pending_append_lines();
    assert_eq!(
        test_table.table.find_entry_id(ROOT_ENTRY_ID, "src"),
        Some(folder_id)
    );
    assert_eq!(test_table.table.find_entry_id(ROOT_ENTRY_ID, "docs"), None);
    assert_eq!(test_table.table.find_entry_id(folder_id, "src"), None);
    assert_eq!(
        test_table.table.take_pending_append_lines(),
        Vec::<String>::new()
    );
}

#[test]
fn remove_entry_subtree_removes_descendants_and_reload_keeps_other_ids() {
    let mut saved = open_test_table();
    let folder_id = saved.table.assign_entry_id(ROOT_ENTRY_ID, "folder");
    let child_id = saved.table.assign_entry_id(folder_id, "child.txt");
    let other_id = saved.table.assign_entry_id(ROOT_ENTRY_ID, "other.txt");
    assert_eq!(
        saved.table.remove_entry_subtree(folder_id),
        vec![child_id, folder_id]
    );
    assert_eq!(saved.table.get_path_names(child_id), None);
    assert_eq!(saved.table.get_path_names(folder_id), None);
    append_pending_lines(
        &saved.ids_file_path,
        &saved.table.take_pending_append_lines(),
    );
    let reloaded = IdTable::open(&saved.ids_file_path).expect("the table reopens");
    assert_eq!(
        reloaded.get_path_names(other_id),
        Some(vec!["other.txt".to_string()])
    );
    assert_eq!(reloaded.get_path_names(child_id), None);
}

#[test]
fn remove_entry_subtree_of_root_or_unknown_id_removes_nothing() {
    let mut test_table = open_test_table();
    let file_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "file.txt");
    let _ = test_table.table.take_pending_append_lines();
    assert_eq!(
        test_table.table.remove_entry_subtree(ROOT_ENTRY_ID),
        Vec::<u64>::new()
    );
    assert_eq!(
        test_table.table.remove_entry_subtree(file_id + 1),
        Vec::<u64>::new()
    );
    assert_eq!(
        test_table.table.take_pending_append_lines(),
        Vec::<String>::new()
    );
    assert_eq!(
        test_table.table.get_path_names(file_id),
        Some(vec!["file.txt".to_string()])
    );
}

#[test]
fn moved_folder_keeps_its_children_before_and_after_reload() {
    let mut saved = open_test_table();
    let folder_id = saved.table.assign_entry_id(ROOT_ENTRY_ID, "folder");
    let child_id = saved.table.assign_entry_id(folder_id, "child.txt");
    assert_eq!(
        saved
            .table
            .move_entry_id(folder_id, ROOT_ENTRY_ID, "renamed"),
        Some(Vec::new())
    );
    assert_eq!(saved.table.descendant_entry_ids(folder_id), vec![child_id]);
    append_pending_lines(
        &saved.ids_file_path,
        &saved.table.take_pending_append_lines(),
    );
    let reloaded = IdTable::open(&saved.ids_file_path).expect("the table reopens");
    assert_eq!(reloaded.descendant_entry_ids(folder_id), vec![child_id]);
    assert_eq!(
        reloaded.get_path_names(child_id),
        Some(vec!["renamed".to_string(), "child.txt".to_string()])
    );
}

#[test]
fn move_over_a_folder_removes_the_replaced_subtree_and_reload_keeps_the_moved_id() {
    let mut saved = open_test_table();
    let source_id = saved.table.assign_entry_id(ROOT_ENTRY_ID, "source");
    let replaced_id = saved.table.assign_entry_id(ROOT_ENTRY_ID, "destination");
    let replaced_child_id = saved.table.assign_entry_id(replaced_id, "stale.txt");
    assert_eq!(
        saved
            .table
            .move_entry_id(source_id, ROOT_ENTRY_ID, "destination"),
        Some(vec![replaced_child_id, replaced_id])
    );
    append_pending_lines(
        &saved.ids_file_path,
        &saved.table.take_pending_append_lines(),
    );
    let reloaded = IdTable::open(&saved.ids_file_path).expect("the table reopens");
    assert_eq!(
        reloaded.get_path_names(source_id),
        Some(vec!["destination".to_string()])
    );
    assert_eq!(reloaded.get_path_names(replaced_child_id), None);
}

/// The attributes of a regular file of 11 bytes, mode 0644, at
/// `file_version`.
fn build_file_attributes(file_version: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 11,
        file_version: file_version.to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 42,
        entry_identity_key: String::new(),
    }
}

/// The served version of `build_file_attributes(file_version)`.
fn build_served_file(file_version: &str) -> ServedFile {
    ServedFile {
        file_version: file_version.to_string(),
        file_length_bytes: 11,
        unix_mode: 0o644,
    }
}

/// The path names of `names`.
fn build_path_names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

/// Append the pending `ids` lines and the pending served lines of
/// `test_table` to their files.
fn append_every_pending_line(test_table: &mut TestIdTable) {
    append_pending_lines(
        &test_table.ids_file_path,
        &test_table.table.take_pending_append_lines(),
    );
    append_pending_lines(
        &resolve_served_versions_file_path(&test_table.ids_file_path),
        &test_table.table.take_pending_served_lines(),
    );
}

#[test]
fn a_served_version_follows_the_last_record_a_forget_and_a_folder() {
    let mut test_table = open_test_table();
    let notes_path = build_path_names(&["notes.txt"]);
    assert_eq!(test_table.table.find_served_file(&notes_path), None);
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v1"));
    assert_eq!(test_table.table.find_served_file(&notes_path), None);
    assert!(test_table.table.take_pending_served_lines().is_empty());

    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v1"));
    assert_eq!(
        test_table.table.find_served_file(&notes_path),
        Some(&build_served_file("v1"))
    );
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v1"));
    assert_eq!(test_table.table.take_pending_served_lines().len(), 1);

    test_table.table.forget_served_file(&notes_path);
    assert_eq!(test_table.table.find_served_file(&notes_path), None);
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v2"));
    test_table.table.record_served_file(
        &notes_path,
        &FileServiceAttributes {
            entry_kind: FileEntryKind::Directory,
            ..build_file_attributes("v3")
        },
    );
    assert_eq!(test_table.table.find_served_file(&notes_path), None);
    assert_eq!(test_table.table.take_pending_served_lines().len(), 3);
}

#[test]
fn a_served_version_moves_on_a_change_only_from_the_version_it_started_at() {
    let mut test_table = open_test_table();
    let read_path = build_path_names(&["notes.txt"]);
    let unread_path = build_path_names(&["other.txt"]);
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "other.txt");
    test_table
        .table
        .record_served_file(&read_path, &build_file_attributes("version-1"));

    test_table.table.record_served_file_if_served_at(
        &read_path,
        &build_file_attributes("version-2-mode"),
        "version-2",
    );
    assert_eq!(
        test_table.table.find_served_file(&read_path),
        Some(&build_served_file("version-1"))
    );
    test_table.table.record_served_file_if_served_at(
        &unread_path,
        &build_file_attributes("version-1-mode"),
        "version-1",
    );
    assert_eq!(test_table.table.find_served_file(&unread_path), None);

    test_table.table.record_served_file_if_served_at(
        &read_path,
        &build_file_attributes("version-1-mode"),
        "version-1",
    );
    assert_eq!(
        test_table.table.find_served_file(&read_path),
        Some(&build_served_file("version-1-mode"))
    );
}

#[test]
fn a_served_version_stays_with_its_id_through_a_move_and_leaves_with_its_id() {
    let mut test_table = open_test_table();
    let notes_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    let other_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "other.txt");
    test_table.table.record_served_file(
        &build_path_names(&["notes.txt"]),
        &build_file_attributes("v1"),
    );
    test_table.table.record_served_file(
        &build_path_names(&["other.txt"]),
        &build_file_attributes("v9"),
    );

    test_table
        .table
        .move_entry_id(notes_id, ROOT_ENTRY_ID, "other.txt")
        .expect("the id moves");

    assert_eq!(
        test_table
            .table
            .find_served_file(&build_path_names(&["other.txt"])),
        Some(&build_served_file("v1"))
    );
    assert!(!test_table
        .table
        .served_file_by_entry_id
        .contains_key(&other_id));
    test_table.table.remove_entry_subtree(notes_id);
    assert!(test_table.table.served_file_by_entry_id.is_empty());
}

#[test]
fn the_first_of_4097_read_files_keeps_its_served_version() {
    let mut test_table = open_test_table();
    for file_index in 0..=4096 {
        let file_name = format!("file-{file_index}");
        test_table.table.assign_entry_id(ROOT_ENTRY_ID, &file_name);
        test_table.table.record_served_file(
            &build_path_names(&[&file_name]),
            &build_file_attributes(&format!("v{file_index}")),
        );
    }

    assert_eq!(
        test_table
            .table
            .find_served_file(&build_path_names(&["file-0"])),
        Some(&build_served_file("v0"))
    );
    assert_eq!(test_table.table.served_file_by_entry_id.len(), 4097);
}

#[test]
fn the_served_versions_come_back_after_a_reopen_and_a_line_of_a_gone_id_is_skipped() {
    let mut test_table = open_test_table();
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "kept.txt");
    let forgotten_id = test_table
        .table
        .assign_entry_id(ROOT_ENTRY_ID, "forgotten.txt");
    let gone_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "gone.txt");
    for (file_name, file_version) in [
        ("kept.txt", "v1"),
        ("forgotten.txt", "v2"),
        ("gone.txt", "v3"),
        ("kept.txt", "v4"),
    ] {
        test_table.table.record_served_file(
            &build_path_names(&[file_name]),
            &build_file_attributes(file_version),
        );
    }
    test_table
        .table
        .forget_served_file(&build_path_names(&["forgotten.txt"]));
    test_table.table.remove_entry_subtree(gone_id);
    append_every_pending_line(&mut test_table);

    let reopened_table = IdTable::open(&test_table.ids_file_path).expect("the table opens");

    assert_eq!(
        reopened_table.find_served_file(&build_path_names(&["kept.txt"])),
        Some(&build_served_file("v4"))
    );
    assert_eq!(
        reopened_table.find_served_file(&build_path_names(&["forgotten.txt"])),
        None
    );
    assert!(!reopened_table
        .served_file_by_entry_id
        .contains_key(&forgotten_id));
    assert!(!reopened_table
        .served_file_by_entry_id
        .contains_key(&gone_id));
    assert_eq!(reopened_table.served_file_by_entry_id.len(), 1);
    assert_eq!(reopened_table.served_line_count_in_file, 5);
}

#[test]
fn a_cut_last_served_line_is_dropped_and_the_file_ends_on_its_last_whole_line() {
    let mut test_table = open_test_table();
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table.table.record_served_file(
        &build_path_names(&["notes.txt"]),
        &build_file_attributes("v1"),
    );
    append_every_pending_line(&mut test_table);
    let served_versions_file_path = resolve_served_versions_file_path(&test_table.ids_file_path);
    let whole_text = std::fs::read_to_string(&served_versions_file_path).expect("the file reads");
    append_pending_lines(
        &served_versions_file_path,
        &["{\"served_entry_id\":2,\"file_vers".to_string()],
    );

    let reopened_table = IdTable::open(&test_table.ids_file_path).expect("the table opens");

    assert_eq!(
        reopened_table.find_served_file(&build_path_names(&["notes.txt"])),
        Some(&build_served_file("v1"))
    );
    assert_eq!(
        std::fs::read_to_string(&served_versions_file_path).expect("the file reads"),
        whole_text
    );
}

#[test]
fn a_malformed_served_versions_file_drops_every_served_version_and_keeps_every_id() {
    let mut test_table = open_test_table();
    let notes_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table.table.record_served_file(
        &build_path_names(&["notes.txt"]),
        &build_file_attributes("v1"),
    );
    append_every_pending_line(&mut test_table);
    let served_versions_file_path = resolve_served_versions_file_path(&test_table.ids_file_path);
    append_pending_lines(
        &served_versions_file_path,
        &["{\"served_entry_id\":\"two\"}\n".to_string()],
    );

    let reopened_table = IdTable::open(&test_table.ids_file_path).expect("the table opens");

    assert_eq!(
        reopened_table.find_entry_id_by_path(&build_path_names(&["notes.txt"])),
        Some(notes_id)
    );
    assert!(reopened_table.served_file_by_entry_id.is_empty());
    assert_eq!(
        std::fs::read_to_string(&served_versions_file_path).expect("the file reads"),
        ""
    );
}

#[test]
fn an_id_table_that_starts_empty_after_a_malformed_line_keeps_no_served_version() {
    let mut test_table = open_test_table();
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table.table.record_served_file(
        &build_path_names(&["notes.txt"]),
        &build_file_attributes("v1"),
    );
    append_every_pending_line(&mut test_table);
    append_pending_lines(&test_table.ids_file_path, &["not json\n".to_string()]);

    let reopened_table = IdTable::open(&test_table.ids_file_path).expect("the table opens");

    assert!(reopened_table.served_file_by_entry_id.is_empty());
    assert_eq!(
        std::fs::read_to_string(resolve_served_versions_file_path(&test_table.ids_file_path))
            .expect("the file reads"),
        ""
    );
}

#[test]
fn a_served_versions_file_rewrites_whole_past_twice_its_served_count_and_the_slack() {
    let mut test_table = open_test_table();
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    let notes_path = build_path_names(&["notes.txt"]);
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v1"));
    assert!(!test_table
        .table
        .note_served_lines_appended(2 + REWRITE_LINE_SLACK_COUNT));
    assert!(test_table.table.note_served_lines_appended(1));

    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v2"));
    let (rewrite_text, rewrite_line_count) = test_table.table.render_served_rewrite_text();
    test_table.table.note_served_rewritten(rewrite_line_count);

    assert_eq!(
        rewrite_text,
        format!(
            "{{\"served_entry_id\":{},\"file_version\":\"v2\",\"file_length_bytes\":11,\"unix_mode\":420}}\n",
            test_table
                .table
                .find_entry_id_by_path(&notes_path)
                .expect("notes.txt has an id")
        )
    );
    assert_eq!(rewrite_line_count, 1);
    assert!(test_table.table.take_pending_served_lines().is_empty());
    assert_eq!(test_table.table.served_line_count_in_file, 1);
}

#[test]
fn replacing_with_a_durable_table_keeps_served_versions_of_ids_it_restores() {
    let mut test_table = open_test_table();
    let notes_path = build_path_names(&["notes.txt"]);
    let notes_entry_id = test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v1"));
    append_every_pending_line(&mut test_table);
    let durable_table = IdTable::open(&test_table.ids_file_path).expect("the durable table opens");

    test_table.table.remove_entry_subtree(notes_entry_id);
    assert_eq!(test_table.table.find_served_file(&notes_path), None);
    test_table
        .table
        .replace_with_durable_table_keeping_served_files(durable_table);

    assert_eq!(
        test_table.table.find_entry_id_by_path(&notes_path),
        Some(notes_entry_id)
    );
    assert_eq!(
        test_table.table.find_served_file(&notes_path),
        Some(&build_served_file("v1"))
    );
}

#[test]
fn replacing_with_a_durable_table_drops_a_served_version_this_table_forgot() {
    let mut test_table = open_test_table();
    let notes_path = build_path_names(&["notes.txt"]);
    test_table.table.assign_entry_id(ROOT_ENTRY_ID, "notes.txt");
    test_table
        .table
        .record_served_file(&notes_path, &build_file_attributes("v1"));
    append_every_pending_line(&mut test_table);
    let durable_table = IdTable::open(&test_table.ids_file_path).expect("the durable table opens");

    test_table.table.forget_served_file(&notes_path);
    test_table
        .table
        .replace_with_durable_table_keeping_served_files(durable_table);

    assert_eq!(test_table.table.find_served_file(&notes_path), None);
}
