//! Tests for the kept listings and attributes: every freshness
//! rule with exact values.

use koshi_ipc::file_service::{
    EntryChangeKind, FileEntryKind, FileServiceAttributes, FileServiceEntry, FileServiceWatchRecord,
};
use koshi_link::file_service_client::ListedFolder;

use super::*;

fn make_attributes(file_version: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 11,
        file_version: file_version.to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 42,
        entry_identity_key: String::new(),
    }
}

fn make_entry(entry_name: &str, file_version: &str) -> FileServiceEntry {
    FileServiceEntry {
        entry_name: entry_name.to_string(),
        attributes: make_attributes(file_version),
    }
}

fn make_listing(
    folder_path_names: &[&str],
    entries: Vec<FileServiceEntry>,
    change_watch_number: Option<u64>,
) -> ListedFolder {
    ListedFolder {
        folder_path_names: folder_path_names
            .iter()
            .map(|name| name.to_string())
            .collect(),
        entries,
        unrepresentable_entry_names: Vec::new(),
        change_watch_number,
    }
}

fn path_names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn watched_store() -> KeptEntries {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("notes.txt", "v1"), make_entry("other.txt", "v1")],
            Some(12),
        )],
        1,
        kept_entries.read_stamp(),
    );
    kept_entries
}

#[test]
fn watched_folder_second_list_answers_from_kept_listing_with_no_ask() {
    let mut kept_entries = watched_store();
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::Answered(KnownFolderListing {
            entries: vec![make_entry("notes.txt", "v1"), make_entry("other.txt", "v1"),],
            unrepresentable_entry_names: Vec::new(),
        })
    );
}

#[test]
fn watched_folder_lookup_of_absent_name_answers_not_found_with_no_ask() {
    let mut kept_entries = watched_store();
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "absent.txt"),
        KeptEntryPlan::NotFound
    );
}

#[test]
fn watched_folder_lookup_of_present_name_with_attributes_answers_with_no_ask() {
    let mut kept_entries = watched_store();
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "notes.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
}

#[test]
fn checked_at_use_folder_list_plans_ask_desk() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("a.txt", "v1")],
            None,
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn checked_at_use_folder_lookup_plans_ask_desk_even_with_kept_attributes() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("a.txt", "v1")],
            None,
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "a.txt"),
        KeptEntryPlan::AskDesk
    );
    assert!(kept_entries
        .get_kept_attributes(&path_names(&["folder", "a.txt"]))
        .is_some());
}

#[test]
fn early_watch_changes_reject_both_listing_and_attribute_replies() {
    let path = path_names(&["folder"]);
    for record in [
        FileServiceWatchRecord::WatchesLost,
        FileServiceWatchRecord::WatchEnded {
            watch_number: 12,
            folder_path_names: path.clone(),
        },
        FileServiceWatchRecord::EntryChanged {
            watch_number: 12,
            folder_path_names: path.clone(),
            entry_name: "new".into(),
            change_kind: EntryChangeKind::Created,
            attributes: None,
        },
    ] {
        let mut kept = KeptEntries::new();
        kept.set_current_connection_generation(1);
        let started = kept.read_stamp();
        kept.apply_watch_record(&record);
        kept.store_listing_answer(&[make_listing(&["folder"], vec![], Some(12))], 1, started);
        assert_eq!(kept.plan_lookup_entry(&path, "new"), KeptEntryPlan::AskDesk);
        assert!(!kept.can_apply(&path_names(&["folder", "new"]), 1, started));
    }
}

#[test]
fn ended_stream_cannot_restore_coverage_from_a_new_listing() {
    let mut kept = watched_store();
    kept.end_watch_stream();
    kept.store_listing_answer(
        &[make_listing(&["empty"], vec![], Some(18))],
        1,
        kept.read_stamp(),
    );
    assert_eq!(kept.kept_entry_count, 3);
    assert_eq!(
        kept.plan_list_folder(&path_names(&["empty"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn watch_ended_puts_one_folder_to_checked_at_use_and_next_list_asks() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::WatchEnded {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
    });
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "notes.txt"),
        KeptEntryPlan::AskDesk
    );
}

#[test]
fn watches_lost_puts_every_folder_to_checked_at_use() {
    let mut kept_entries = watched_store();
    kept_entries.store_listing_answer(
        &[make_listing(
            &["second"],
            vec![make_entry("b.txt", "v1")],
            Some(13),
        )],
        1,
        kept_entries.read_stamp(),
    );
    kept_entries.apply_watch_record(&FileServiceWatchRecord::WatchesLost);
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["second"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn one_subtree_larger_than_the_change_history_keeps_its_requested_folder() {
    let mut kept = KeptEntries::new();
    kept.set_current_connection_generation(1);
    let mut folders = vec![make_listing(&["folder"], Vec::new(), Some(1))];
    for entry_index in 0..=MAX_CHANGED_PATH_COUNT {
        let entry_name = entry_index.to_string();
        folders[0].entries.push(make_entry(&entry_name, "v1"));
        folders.push(make_listing(&["folder", &entry_name], Vec::new(), Some(2)));
    }
    let started = kept.read_stamp();
    kept.store_listing_answer(&folders, 1, started);
    assert_eq!(
        kept.plan_lookup_entry(&path_names(&["folder"]), "0"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    assert!(!kept.can_apply(&path_names(&["folder", "0"]), 1, started));
    assert!(kept.can_apply(&path_names(&["other"]), 1, started));
}

#[test]
fn changed_path_limit_discards_outstanding_replies() {
    let mut kept = watched_store();
    let started = kept.read_stamp();
    for change_index in 0..=MAX_CHANGED_PATH_COUNT {
        kept.record_change(&[change_index.to_string()]);
    }
    assert!(!kept.can_apply(&[], 1, started));
    assert!(kept.last_change_by_path.len() <= MAX_CHANGED_PATH_COUNT);
}

#[test]
fn listing_from_older_generation_is_discarded() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(2);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("a.txt", "v1")],
            Some(12),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn new_connection_generation_puts_every_folder_to_checked_at_use_and_rejects_old_replies() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 77,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: None,
    });
    let started = kept_entries.read_stamp();
    kept_entries.set_current_connection_generation(2);
    assert!(!kept_entries.can_apply(&[], 1, started));
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn removed_entry_of_kept_folder_drops_listing_and_subtree_units() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries.store_listing_answer(
        &[
            make_listing(&["folder"], vec![make_entry("sub", "v1")], Some(12)),
            make_listing(
                &["folder", "sub"],
                vec![make_entry("deep.txt", "v1")],
                Some(13),
            ),
        ],
        1,
        kept_entries.read_stamp(),
    );
    kept_entries.store_entry_attributes(
        &path_names(&["folder", "sub", "deep.txt"]),
        make_attributes("v1"),
    );
    let dropped_paths = kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "sub".to_string(),
        change_kind: EntryChangeKind::Removed,
        attributes: None,
    });
    assert_eq!(dropped_paths, vec![path_names(&["folder", "sub"])]);
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "sub"),
        KeptEntryPlan::NotFound
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder", "sub"])),
        KeptListPlan::AskDesk
    );
    assert!(!kept_entries
        .unit_by_path
        .contains_key(&path_names(&["folder", "sub"])));
    assert!(!kept_entries
        .unit_by_path
        .contains_key(&path_names(&["folder", "sub", "deep.txt"])));
}

#[test]
fn stale_watch_number_leaves_the_new_watch_listing_unchanged() {
    let mut kept_entries = watched_store();
    let dropped_paths = kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 77,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: Some(make_attributes("v2")),
    });
    assert_eq!(dropped_paths, Vec::<Vec<String>>::new());
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "notes.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
}

#[test]
fn entry_changed_with_attributes_stores_attributes_and_reports_block_drop_path() {
    let mut kept_entries = watched_store();
    let same_version_paths =
        kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
            watch_number: 12,
            folder_path_names: path_names(&["folder"]),
            entry_name: "notes.txt".to_string(),
            change_kind: EntryChangeKind::AttributesChanged,
            attributes: Some(make_attributes("v1")),
        });
    assert_eq!(same_version_paths, Vec::<Vec<String>>::new());
    let new_version_paths =
        kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
            watch_number: 12,
            folder_path_names: path_names(&["folder"]),
            entry_name: "notes.txt".to_string(),
            change_kind: EntryChangeKind::ContentChanged,
            attributes: Some(make_attributes("v2")),
        });
    assert_eq!(
        new_version_paths,
        vec![path_names(&["folder", "notes.txt"])]
    );
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v2"))
    );
}

#[test]
fn entry_changed_without_attributes_sets_entry_to_none() {
    let mut kept_entries = watched_store();
    let dropped_paths = kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::AttributesChanged,
        attributes: None,
    });
    assert_eq!(dropped_paths, vec![path_names(&["folder", "notes.txt"])]);
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "notes.txt"),
        KeptEntryPlan::AskDesk
    );
    assert!(kept_entries
        .get_kept_attributes(&path_names(&["folder", "notes.txt"]))
        .is_none());
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "other.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
}

fn numbered_entries(folder_tag: &str, entry_count: usize) -> Vec<FileServiceEntry> {
    (0..entry_count)
        .map(|entry_index| make_entry(&format!("{folder_tag}-{entry_index}"), "v1"))
        .collect()
}

#[test]
fn kept_entry_200001_evicts_unit_read_longest_ago() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder-a"],
            numbered_entries("a", 100_000),
            Some(21),
        )],
        1,
        kept_entries.read_stamp(),
    );
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder-b"],
            numbered_entries("b", 100_000),
            Some(22),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(kept_entries.kept_entry_count, MAX_KEPT_ENTRY_COUNT);
    // Read folder-a last, then store one entry in folder-c: folder-b leaves whole.
    assert!(matches!(
        kept_entries.plan_list_folder(&path_names(&["folder-a"])),
        KeptListPlan::Answered(_)
    ));
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder-c"],
            vec![make_entry("c-0", "v1")],
            Some(23),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(kept_entries.kept_entry_count, 100_001);
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder-b"])),
        KeptListPlan::AskDesk
    );
    assert!(matches!(
        kept_entries.plan_list_folder(&path_names(&["folder-a"])),
        KeptListPlan::Answered(_)
    ));
}

#[test]
fn listing_larger_than_kept_limit_is_not_stored() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            numbered_entries("e", MAX_KEPT_ENTRY_COUNT + 1),
            Some(12),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(kept_entries.kept_entry_count, 0);
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn stored_attributes_live_in_parent_listing_only_when_a_listing_stands() {
    let mut kept_entries = watched_store();
    kept_entries
        .store_entry_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v9"))
    );
    // No standalone record stands at the entry path: the listing
    // entry is the one home.
    assert!(kept_entries
        .unit_by_path
        .get(&path_names(&["folder", "notes.txt"]))
        .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
        .is_none());
    assert_eq!(kept_entries.kept_entry_count, 2);
}

#[test]
fn standalone_record_stands_alone_until_parent_listing_is_stored() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection_generation(1);
    kept_entries
        .store_entry_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
    assert_eq!(
        kept_entries
            .unit_by_path
            .get(&path_names(&["folder", "notes.txt"]))
            .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
            .cloned(),
        Some(make_attributes("v9"))
    );
    assert_eq!(kept_entries.kept_entry_count, 1);
    // Storing the parent listing removes the standalone record.
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("notes.txt", "v3")],
            Some(12),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert!(kept_entries
        .unit_by_path
        .get(&path_names(&["folder", "notes.txt"]))
        .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
        .is_none());
    assert_eq!(kept_entries.kept_entry_count, 1);
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v3"))
    );
}

#[test]
fn mark_attributes_unknown_sets_the_one_home_to_none() {
    let mut kept_entries = watched_store();
    kept_entries
        .store_entry_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
    kept_entries.mark_attributes_unknown(&path_names(&["folder", "notes.txt"]));
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::AskDesk
    );
    assert!(kept_entries
        .get_kept_attributes(&path_names(&["folder", "notes.txt"]))
        .is_none());
}

#[test]
fn over_limit_listing_removes_the_kept_listing_of_the_same_folder() {
    let mut kept_entries = watched_store();
    assert_eq!(kept_entries.kept_entry_count, 2);
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            numbered_entries("e", MAX_KEPT_ENTRY_COUNT + 1),
            Some(12),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(kept_entries.kept_entry_count, 0);
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
    assert_eq!(
        kept_entries.plan_lookup_entry(&path_names(&["folder"]), "notes.txt"),
        KeptEntryPlan::AskDesk
    );
}

#[test]
fn standalone_attributes_require_a_check_at_each_use() {
    let mut kept = KeptEntries::new();
    let path = path_names(&["solo"]);
    kept.store_entry_attributes(&path, make_attributes("v7"));
    assert_eq!(
        kept.plan_read_entry_attributes(&path),
        KeptEntryPlan::AskDesk
    );
    assert_eq!(kept.get_kept_attributes(&path), Some(make_attributes("v7")));
}
