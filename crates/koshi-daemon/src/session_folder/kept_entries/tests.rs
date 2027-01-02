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
        folder: make_folder("f1", change_watch_number),
    }
}

fn make_folder_attributes(file_version: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::Directory,
        ..make_attributes(file_version)
    }
}

fn make_folder(file_version: &str, change_watch_number: Option<u64>) -> FolderWatchState {
    FolderWatchState {
        folder_attributes: make_folder_attributes(file_version),
        change_watch_number,
    }
}

/// A record of `watch_number` for one entry of `folder`. The folder's own
/// attributes in it are of version `f2`.
fn make_entry_record(
    watch_number: u64,
    folder_path_names: &[&str],
    entry_name: &str,
    change_kind: EntryChangeKind,
    attributes: Option<FileServiceAttributes>,
) -> FileServiceWatchRecord {
    FileServiceWatchRecord::EntryChanged {
        watch_number,
        folder_path_names: path_names(folder_path_names),
        entry_name: entry_name.to_string(),
        change_kind,
        attributes,
        folder_attributes: Some(make_folder_attributes("f2")),
        last_answer_number: 0,
    }
}

fn path_names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn watched_store() -> KeptEntries {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection(1, Arc::default());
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
fn a_folder_is_watched_only_while_a_watch_covers_it() {
    let folder_path_names = path_names(&["folder"]);
    let mut kept_entries = watched_store();
    assert!(kept_entries.is_folder_watched(&folder_path_names));
    assert!(!kept_entries.is_folder_watched(&path_names(&["unknown"])));

    kept_entries.end_watch_stream();
    assert!(!kept_entries.is_folder_watched(&folder_path_names));

    let mut unwatched_entries = KeptEntries::new();
    unwatched_entries.set_current_connection(1, Arc::default());
    unwatched_entries.store_listing_answer(
        &[make_listing(&["folder"], Vec::new(), None)],
        1,
        unwatched_entries.read_stamp(),
    );
    assert!(!unwatched_entries.is_folder_watched(&folder_path_names));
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
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "absent.txt"])),
        KeptEntryPlan::NotFound
    );
}

#[test]
fn watched_folder_lookup_of_present_name_with_attributes_answers_with_no_ask() {
    let mut kept_entries = watched_store();
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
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
    kept_entries.set_current_connection(1, Arc::default());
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
fn checked_at_use_folder_lookup_plans_ask_desk() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection(1, Arc::default());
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
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "a.txt"])),
        KeptEntryPlan::AskDesk
    );
}

#[test]
fn an_answer_whose_watch_ended_on_the_way_is_not_kept() {
    let folder_path = path_names(&["folder"]);
    let entry_path = path_names(&["folder", "a.txt"]);
    for record in [
        FileServiceWatchRecord::WatchesLost,
        FileServiceWatchRecord::WatchEnded {
            watch_number: 12,
            folder_path_names: folder_path.clone(),
        },
    ] {
        let mut kept = KeptEntries::new();
        kept.set_current_connection(1, Arc::default());
        let started = kept.read_stamp();
        kept.apply_watch_record(&record);
        kept.store_listing_answer(
            &[make_listing(
                &["folder"],
                vec![make_entry("a.txt", "v1")],
                Some(12),
            )],
            1,
            started,
        );
        assert_eq!(kept.plan_list_folder(&folder_path), KeptListPlan::AskDesk);
        assert_eq!(
            kept.plan_read_entry_attributes(&entry_path),
            KeptEntryPlan::AskDesk
        );
        assert_eq!(
            kept.settle_entry_answer(
                &entry_path,
                Some(make_attributes("v1")),
                &make_folder("f1", Some(12)),
                1,
                started,
            ),
            Some(make_attributes("v1"))
        );
        assert_eq!(
            kept.plan_read_entry_attributes(&entry_path),
            KeptEntryPlan::AskDesk
        );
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
fn a_folder_whose_watch_ended_is_listed_again_at_the_next_use() {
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
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::ListParentFolder
    );
}

#[test]
fn after_lost_watches_every_folder_is_listed_again() {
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
    kept.set_current_connection(1, Arc::default());
    let mut folders = vec![make_listing(&["folder"], Vec::new(), Some(1))];
    for entry_index in 0..=MAX_CHANGED_PATH_COUNT {
        let entry_name = entry_index.to_string();
        folders[0].entries.push(make_entry(&entry_name, "v1"));
        folders.push(make_listing(&["folder", &entry_name], Vec::new(), Some(2)));
    }
    let started = kept.read_stamp();
    kept.store_listing_answer(&folders, 1, started);
    assert_eq!(
        kept.plan_read_entry_attributes(&path_names(&["folder", "0"])),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    assert_eq!(
        kept.plan_list_folder(&path_names(&["folder", "0"])),
        KeptListPlan::Answered(KnownFolderListing {
            entries: Vec::new(),
            unrepresentable_entry_names: Vec::new(),
        })
    );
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
    kept_entries.set_current_connection(2, Arc::default());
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
fn after_a_new_connection_every_folder_is_listed_again_and_old_answers_are_not_kept() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 77,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: None,
        folder_attributes: None,
        last_answer_number: 0,
    });
    let started = kept_entries.read_stamp();
    kept_entries.set_current_connection(2, Arc::default());
    assert!(!kept_entries.can_apply(&[], 1, started));
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn removed_entry_of_kept_folder_drops_listing_and_subtree_units() {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection(1, Arc::default());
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
    kept_entries.store_changed_attributes(
        &path_names(&["folder", "sub", "deep.txt"]),
        make_attributes("v1"),
    );
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "sub".to_string(),
        change_kind: EntryChangeKind::Removed,
        attributes: None,
        folder_attributes: None,
        last_answer_number: 0,
    });
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "sub"])),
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
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 77,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: Some(make_attributes("v2")),
        folder_attributes: None,
        last_answer_number: 0,
    });
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
}

#[test]
fn entry_changed_with_attributes_stores_the_attributes() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::AttributesChanged,
        attributes: Some(make_attributes("v1")),
        folder_attributes: None,
        last_answer_number: 0,
    });
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: Some(make_attributes("v2")),
        folder_attributes: None,
        last_answer_number: 0,
    });
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v2"))
    );
}

#[test]
fn a_change_with_no_attributes_asks_for_the_entry_at_the_next_use() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::AttributesChanged,
        attributes: None,
        folder_attributes: None,
        last_answer_number: 0,
    });
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::AskDesk
    );
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "other.txt"])),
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
    kept_entries.set_current_connection(1, Arc::default());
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
    kept_entries.set_current_connection(1, Arc::default());
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            numbered_entries("e", MAX_KEPT_ENTRY_COUNT + 1),
            Some(12),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(kept_entries.kept_entry_count, 1);
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn stored_attributes_go_to_the_listing_of_the_folder() {
    let mut kept_entries = watched_store();
    kept_entries
        .store_changed_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v9"))
    );
    assert_eq!(kept_entries.kept_entry_count, 2);
}

#[test]
fn unknown_attributes_are_asked_for_at_the_next_use() {
    let mut kept_entries = watched_store();
    kept_entries
        .store_changed_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
    kept_entries.mark_attributes_unknown(&path_names(&["folder", "notes.txt"]));
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::AskDesk
    );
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
    assert_eq!(kept_entries.kept_entry_count, 1);
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::AskDesk
    );
}

/// The described change of `entry_name` in `folder` for a record of watch 12.
fn describe_record(
    kept_entries: &KeptEntries,
    entry_name: &str,
    change_kind: EntryChangeKind,
    attributes: Option<FileServiceAttributes>,
) -> Option<(SessionMachineChangeKind, Option<String>)> {
    let (change, file_version) =
        kept_entries.describe_change(&FileServiceWatchRecord::EntryChanged {
            watch_number: 12,
            folder_path_names: path_names(&["folder"]),
            entry_name: entry_name.to_string(),
            change_kind,
            attributes,
            folder_attributes: None,
            last_answer_number: 0,
        })?;
    assert_eq!(change.path_names, path_names(&["folder", entry_name]));
    Some((change.change_kind, file_version))
}

#[test]
fn a_record_describes_the_change_to_what_the_folder_shows() {
    let mut kept_entries = watched_store();
    kept_entries.mark_attributes_unknown(&path_names(&["folder", "other.txt"]));
    let folder_attributes = FileServiceAttributes {
        entry_kind: FileEntryKind::Directory,
        ..make_attributes("v2")
    };
    let new_file_version = Some("v2".to_string());
    let removed = |last_attributes| SessionMachineChangeKind::Removed { last_attributes };
    let created = |entry_kind| SessionMachineChangeKind::Created { entry_kind };
    let cases = [
        // A name that the folder shows with version v1.
        (
            "notes.txt",
            EntryChangeKind::ContentChanged,
            Some(make_attributes("v2")),
            Some((
                SessionMachineChangeKind::ContentChanged,
                new_file_version.clone(),
            )),
        ),
        (
            "notes.txt",
            EntryChangeKind::AttributesChanged,
            Some(make_attributes("v2")),
            Some((
                SessionMachineChangeKind::AttributesChanged,
                new_file_version.clone(),
            )),
        ),
        (
            "notes.txt",
            EntryChangeKind::Renamed,
            Some(make_attributes("v2")),
            Some((
                SessionMachineChangeKind::ContentChanged,
                new_file_version.clone(),
            )),
        ),
        (
            "notes.txt",
            EntryChangeKind::Created,
            Some(make_attributes("v1")),
            None,
        ),
        ("notes.txt", EntryChangeKind::ContentChanged, None, None),
        (
            "notes.txt",
            EntryChangeKind::Renamed,
            None,
            Some((removed(make_attributes("v1")), None)),
        ),
        (
            "notes.txt",
            EntryChangeKind::Removed,
            None,
            Some((removed(make_attributes("v1")), None)),
        ),
        // A name whose attributes are unknown.
        (
            "other.txt",
            EntryChangeKind::ContentChanged,
            Some(make_attributes("v2")),
            Some((
                SessionMachineChangeKind::ContentChanged,
                new_file_version.clone(),
            )),
        ),
        (
            "other.txt",
            EntryChangeKind::Removed,
            None,
            Some((removed(make_attributes("v1")), None)),
        ),
        // A name that the folder does not show.
        (
            "new.txt",
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            Some((
                created(FileEntryKind::RegularFile),
                new_file_version.clone(),
            )),
        ),
        (
            "made",
            EntryChangeKind::Renamed,
            Some(folder_attributes.clone()),
            Some((created(FileEntryKind::Directory), new_file_version.clone())),
        ),
        (
            "made",
            EntryChangeKind::ContentChanged,
            Some(folder_attributes),
            Some((
                SessionMachineChangeKind::AttributesChanged,
                new_file_version,
            )),
        ),
        ("new.txt", EntryChangeKind::Removed, None, None),
        ("new.txt", EntryChangeKind::Renamed, None, None),
        // A name of the viewer's own system that desk has.
        (
            ".DS_Store",
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            Some((created(FileEntryKind::RegularFile), Some("v2".to_string()))),
        ),
    ];
    for (entry_name, change_kind, attributes, expected_change) in cases {
        assert_eq!(
            describe_record(&kept_entries, entry_name, change_kind, attributes),
            expected_change,
            "{entry_name} {change_kind:?}"
        );
    }
}

#[test]
fn a_record_of_an_ended_watch_describes_no_change() {
    let kept_entries = watched_store();
    for record in [
        FileServiceWatchRecord::EntryChanged {
            watch_number: 77,
            folder_path_names: path_names(&["folder"]),
            entry_name: "notes.txt".to_string(),
            change_kind: EntryChangeKind::ContentChanged,
            attributes: Some(make_attributes("v2")),
            folder_attributes: None,
            last_answer_number: 0,
        },
        FileServiceWatchRecord::WatchEnded {
            watch_number: 12,
            folder_path_names: path_names(&["folder"]),
        },
        FileServiceWatchRecord::WatchesLost,
    ] {
        assert_eq!(kept_entries.describe_change(&record), None);
    }
}

/// Settle one answer about `folder/<name>` that a watch `watch_number`
/// covers, from a call that started at `started`.
fn settle_in_folder(
    kept: &mut KeptEntries,
    name: &str,
    answer: Option<FileServiceAttributes>,
    watch_number: Option<u64>,
    started: u64,
) -> Option<FileServiceAttributes> {
    kept.settle_entry_answer(
        &path_names(&["folder", name]),
        answer,
        &make_folder("f1", watch_number),
        1,
        started,
    )
}

fn connected_store() -> KeptEntries {
    let mut kept = KeptEntries::new();
    kept.set_current_connection(1, Arc::default());
    kept
}

fn plan_in_folder(kept: &mut KeptEntries, name: &str) -> KeptEntryPlan {
    kept.plan_read_entry_attributes(&path_names(&["folder", name]))
}

#[test]
fn one_answer_about_an_entry_answers_its_next_uses_and_a_second_name_lists_the_folder() {
    let mut kept = connected_store();
    assert_eq!(plan_in_folder(&mut kept, "a.txt"), KeptEntryPlan::AskDesk);
    let started = kept.read_stamp();
    settle_in_folder(
        &mut kept,
        "a.txt",
        Some(make_attributes("v1")),
        Some(12),
        started,
    );
    assert_eq!(
        plan_in_folder(&mut kept, "a.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    assert_eq!(
        plan_in_folder(&mut kept, "b.txt"),
        KeptEntryPlan::ListParentFolder
    );
    assert_eq!(
        kept.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
    kept.note_listing_on_miss_refused(&path_names(&["folder"]));
    assert_eq!(plan_in_folder(&mut kept, "b.txt"), KeptEntryPlan::AskDesk);
}

#[test]
fn a_missing_name_is_known_until_a_record_makes_it() {
    let mut kept = connected_store();
    let started = kept.read_stamp();
    assert_eq!(
        settle_in_folder(&mut kept, "a.txt", None, Some(12), started),
        None
    );
    assert_eq!(plan_in_folder(&mut kept, "a.txt"), KeptEntryPlan::NotFound);
    kept.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "a.txt",
        EntryChangeKind::Created,
        Some(make_attributes("v1")),
    ));
    assert_eq!(
        plan_in_folder(&mut kept, "a.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    kept.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "a.txt",
        EntryChangeKind::Removed,
        None,
    ));
    assert_eq!(plan_in_folder(&mut kept, "a.txt"), KeptEntryPlan::NotFound);
}

#[test]
fn an_answer_that_crosses_the_record_of_the_same_name_ends_in_the_state_of_the_record() {
    let cases = [
        (
            EntryChangeKind::ContentChanged,
            Some(make_attributes("v2")),
            Some(make_attributes("v1")),
            Some(make_attributes("v2")),
            KeptEntryPlan::Answered(make_attributes("v2")),
        ),
        (
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            None,
            Some(make_attributes("v2")),
            KeptEntryPlan::Answered(make_attributes("v2")),
        ),
        (
            EntryChangeKind::Removed,
            None,
            Some(make_attributes("v1")),
            None,
            KeptEntryPlan::NotFound,
        ),
        (
            EntryChangeKind::ContentChanged,
            None,
            Some(make_attributes("v1")),
            Some(make_attributes("v1")),
            KeptEntryPlan::AskDesk,
        ),
    ];
    for (change_kind, reported_attributes, answer, expected_entry, expected_plan) in cases {
        let mut kept = connected_store();
        let started = kept.read_stamp();
        kept.apply_watch_record(&make_entry_record(
            12,
            &["folder"],
            "a.txt",
            change_kind,
            reported_attributes.clone(),
        ));
        assert_eq!(
            settle_in_folder(&mut kept, "a.txt", answer.clone(), Some(12), started),
            expected_entry,
            "{change_kind:?}"
        );
        assert_eq!(plan_in_folder(&mut kept, "a.txt"), expected_plan);

        let mut kept = connected_store();
        let started = kept.read_stamp();
        kept.apply_watch_record(&make_entry_record(
            12,
            &["folder"],
            "a.txt",
            change_kind,
            reported_attributes,
        ));
        let entries = answer
            .iter()
            .map(|attributes| make_entry("a.txt", &attributes.file_version))
            .chain([make_entry("other.txt", "v1")])
            .collect();
        kept.store_listing_answer(&[make_listing(&["folder"], entries, Some(12))], 1, started);
        assert_eq!(plan_in_folder(&mut kept, "a.txt"), expected_plan);
        assert_eq!(
            plan_in_folder(&mut kept, "other.txt"),
            KeptEntryPlan::Answered(make_attributes("v1"))
        );
        assert_eq!(plan_in_folder(&mut kept, "c.txt"), KeptEntryPlan::NotFound);
    }
}

#[test]
fn a_change_of_another_name_in_the_folder_keeps_the_answer() {
    let mut kept = connected_store();
    let started = kept.read_stamp();
    kept.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "busy.log",
        EntryChangeKind::ContentChanged,
        Some(make_attributes("v2")),
    ));
    assert!(kept.can_apply(&path_names(&["folder", "a.txt"]), 1, started));
    settle_in_folder(
        &mut kept,
        "a.txt",
        Some(make_attributes("v1")),
        Some(12),
        started,
    );
    assert_eq!(
        plan_in_folder(&mut kept, "a.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
}

#[test]
fn an_answer_of_an_older_watch_does_not_replace_a_newer_one() {
    let mut kept = connected_store();
    let started = kept.read_stamp();
    settle_in_folder(
        &mut kept,
        "a.txt",
        Some(make_attributes("v2")),
        Some(13),
        started,
    );
    for older_watch_number in [Some(12), None] {
        assert_eq!(
            settle_in_folder(
                &mut kept,
                "a.txt",
                Some(make_attributes("v1")),
                older_watch_number,
                started
            ),
            Some(make_attributes("v1"))
        );
        assert_eq!(
            plan_in_folder(&mut kept, "a.txt"),
            KeptEntryPlan::Answered(make_attributes("v2"))
        );
    }
    settle_in_folder(
        &mut kept,
        "b.txt",
        Some(make_attributes("v3")),
        Some(14),
        started,
    );
    assert_eq!(
        plan_in_folder(&mut kept, "b.txt"),
        KeptEntryPlan::Answered(make_attributes("v3"))
    );
    assert_eq!(
        plan_in_folder(&mut kept, "a.txt"),
        KeptEntryPlan::ListParentFolder
    );
}

/// The planned attributes of `folder`, with the time mark that the session
/// folder shows.
fn show_folder(kept: &mut KeptEntries) -> Option<FileServiceAttributes> {
    let folder_path = path_names(&["folder"]);
    let KeptEntryPlan::Answered(mut attributes) = kept.plan_read_entry_attributes(&folder_path)
    else {
        return None;
    };
    kept.mark_folder_time(&folder_path, &mut attributes);
    Some(attributes)
}

#[test]
fn a_folder_shows_its_own_attributes_while_watched_and_another_time_when_no_watch_stands() {
    let mut kept = connected_store();
    let mut folder_entry = make_entry("folder", "f1");
    folder_entry.attributes = make_folder_attributes("f1");
    let root_listing = make_listing(&[], vec![folder_entry], Some(11));
    kept.store_listing_answer(&[root_listing], 1, kept.read_stamp());
    let with_time = |file_version: &str, modified_time_unix_ns| {
        Some(FileServiceAttributes {
            modified_time_unix_ns,
            ..make_folder_attributes(file_version)
        })
    };
    // Never used: the time has the lowest bit set.
    assert_eq!(show_folder(&mut kept), with_time("f1", 43));
    let started = kept.read_stamp();
    settle_in_folder(
        &mut kept,
        "a.txt",
        Some(make_attributes("v1")),
        Some(12),
        started,
    );
    assert_eq!(show_folder(&mut kept), with_time("f1", 44));
    // A change of a name in the folder brings the folder's new attributes.
    kept.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "b.txt",
        EntryChangeKind::Created,
        Some(make_attributes("v1")),
    ));
    assert_eq!(show_folder(&mut kept), with_time("f2", 46));
    // A change that the folder above reports, and one of the folder itself.
    kept.apply_watch_record(&make_entry_record(
        11,
        &[],
        "folder",
        EntryChangeKind::AttributesChanged,
        Some(make_folder_attributes("f3")),
    ));
    assert_eq!(show_folder(&mut kept), with_time("f3", 46));
    kept.apply_watch_record(&FileServiceWatchRecord::FolderChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        folder_attributes: Some(make_folder_attributes("f4")),
        last_answer_number: 0,
    });
    assert_eq!(show_folder(&mut kept), with_time("f4", 46));
    // The watch ends: the time changes, and the next use lists the folder.
    kept.apply_watch_record(&FileServiceWatchRecord::WatchEnded {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
    });
    assert_eq!(show_folder(&mut kept), with_time("f4", 47));
    assert_eq!(
        plan_in_folder(&mut kept, "a.txt"),
        KeptEntryPlan::ListParentFolder
    );
    // A folder that desk does not watch is asked for at each use.
    let started = kept.read_stamp();
    settle_in_folder(
        &mut kept,
        "a.txt",
        Some(make_attributes("v1")),
        None,
        started,
    );
    assert_eq!(show_folder(&mut kept), None);
}

#[test]
fn a_root_answers_its_own_attributes_while_its_watch_stands() {
    for root_path in [path_names(&[]), path_names(&["C"])] {
        let mut kept = connected_store();
        assert_eq!(
            kept.plan_read_root_attributes(&root_path),
            KeptEntryPlan::AskDesk
        );
        let started = kept.read_stamp();
        assert_eq!(
            kept.settle_root_answer(&root_path, &make_folder("f1", Some(5)), 1, started),
            make_folder_attributes("f1")
        );
        assert_eq!(
            kept.plan_read_root_attributes(&root_path),
            KeptEntryPlan::Answered(make_folder_attributes("f1"))
        );
        kept.apply_watch_record(&FileServiceWatchRecord::FolderChanged {
            watch_number: 5,
            folder_path_names: root_path.clone(),
            folder_attributes: Some(make_folder_attributes("f2")),
            last_answer_number: 0,
        });
        assert_eq!(
            kept.plan_read_root_attributes(&root_path),
            KeptEntryPlan::Answered(make_folder_attributes("f2"))
        );
        kept.apply_watch_record(&FileServiceWatchRecord::WatchEnded {
            watch_number: 5,
            folder_path_names: root_path.clone(),
        });
        assert_eq!(
            kept.plan_read_root_attributes(&root_path),
            KeptEntryPlan::AskDesk
        );
    }
}

#[test]
fn a_root_that_desk_does_not_watch_is_asked_for_at_each_use() {
    let mut kept = connected_store();
    let started = kept.read_stamp();
    assert_eq!(
        kept.settle_root_answer(&[], &make_folder("f1", None), 1, started),
        make_folder_attributes("f1")
    );
    assert_eq!(kept.plan_read_root_attributes(&[]), KeptEntryPlan::AskDesk);
}

#[test]
fn a_root_answer_of_an_older_connection_is_used_once_and_not_kept() {
    let mut kept = connected_store();
    let started = kept.read_stamp();
    kept.settle_root_answer(&[], &make_folder("f1", Some(5)), 1, started);
    kept.set_current_connection(2, Arc::default());
    let started = kept.read_stamp();
    assert_eq!(
        kept.settle_root_answer(&[], &make_folder("f2", Some(6)), 1, started),
        make_folder_attributes("f2")
    );
    assert_eq!(kept.plan_read_root_attributes(&[]), KeptEntryPlan::AskDesk);
}

#[test]
fn a_change_that_crossed_the_answer_leaves_the_attributes_of_the_folder_unknown() {
    let folder_path = path_names(&["folder"]);
    for (has_crossed_change, expected_plan) in [
        (false, KeptEntryPlan::Answered(make_folder_attributes("f1"))),
        (true, KeptEntryPlan::AskDesk),
    ] {
        let mut kept = connected_store();
        let started = kept.read_stamp();
        if has_crossed_change {
            kept.apply_watch_record(&make_entry_record(
                12,
                &["folder"],
                "b.txt",
                EntryChangeKind::Created,
                Some(make_attributes("v1")),
            ));
        }
        settle_in_folder(
            &mut kept,
            "a.txt",
            Some(make_attributes("v1")),
            Some(12),
            started,
        );
        assert_eq!(kept.plan_read_root_attributes(&folder_path), expected_plan);
    }
}

#[test]
fn a_lookup_in_the_root_keeps_the_attributes_of_the_root() {
    let mut kept = connected_store();
    let started = kept.read_stamp();
    kept.settle_entry_answer(
        &path_names(&["home"]),
        Some(make_folder_attributes("h1")),
        &make_folder("f1", Some(5)),
        1,
        started,
    );
    assert_eq!(
        kept.plan_read_root_attributes(&[]),
        KeptEntryPlan::Answered(make_folder_attributes("f1"))
    );
}

#[test]
fn a_new_listing_keeps_what_is_known_below_its_folders_and_drops_the_rest() {
    let mut kept = connected_store();
    let mut kept_folder = make_entry("kept", "f1");
    kept_folder.attributes = make_folder_attributes("f1");
    let mut gone_folder = make_entry("gone", "f1");
    gone_folder.attributes = make_folder_attributes("f1");
    kept.store_listing_answer(
        &[
            make_listing(&["folder"], vec![kept_folder.clone(), gone_folder], Some(1)),
            make_listing(&["folder", "kept"], vec![make_entry("a", "v1")], Some(2)),
            make_listing(&["folder", "gone"], vec![make_entry("a", "v1")], Some(3)),
        ],
        1,
        kept.read_stamp(),
    );
    kept.store_listing_answer(
        &[make_listing(&["folder"], vec![kept_folder], Some(1))],
        1,
        kept.read_stamp(),
    );
    assert_eq!(
        kept.plan_read_entry_attributes(&path_names(&["folder", "kept", "a"])),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    assert!(!kept
        .unit_by_path
        .contains_key(&path_names(&["folder", "gone"])));
    assert_eq!(kept.kept_entry_count, 2);
}

#[test]
fn attributes_of_an_entry_in_a_folder_with_no_kept_listing_are_not_kept() {
    let mut kept = connected_store();
    kept.store_changed_attributes(&path_names(&["folder", "a.txt"]), make_attributes("v1"));
    assert_eq!(kept.kept_entry_count, 0);
    assert_eq!(plan_in_folder(&mut kept, "a.txt"), KeptEntryPlan::AskDesk);
}

#[test]
fn a_folder_that_a_change_found_gone_is_still_reported_as_a_removed_folder() {
    let mut kept = watched_store();
    kept.store_changed_attributes(
        &path_names(&["folder", "made"]),
        make_folder_attributes("f1"),
    );
    kept.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "made",
        EntryChangeKind::AttributesChanged,
        None,
    ));
    assert_eq!(plan_in_folder(&mut kept, "made"), KeptEntryPlan::AskDesk);
    assert_eq!(
        describe_record(&kept, "made", EntryChangeKind::Removed, None),
        Some((
            SessionMachineChangeKind::Removed {
                last_attributes: make_folder_attributes("f1"),
            },
            None
        ))
    );
}

/// The record of [`make_entry_record`] for `folder/notes.txt` under watch 12,
/// that desk made after the answer `last_answer_number`.
fn make_numbered_record(
    change_kind: EntryChangeKind,
    attributes: Option<FileServiceAttributes>,
    last_answer_number: u64,
) -> FileServiceWatchRecord {
    FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind,
        attributes,
        folder_attributes: Some(make_folder_attributes("f2")),
        last_answer_number,
    }
}

/// [`watched_store`] on a connection that read `last_answer_number` answers.
fn watched_store_after_answers(last_answer_number: u64) -> KeptEntries {
    let mut kept = watched_store();
    kept.last_answer_number = Arc::new(AtomicU64::new(last_answer_number));
    kept
}

#[test]
fn a_record_from_before_an_own_change_never_replaces_the_change() {
    let notes_path = path_names(&["folder", "notes.txt"]);
    let present = |file_version: &str| Some(make_attributes(file_version));
    let answered = |file_version: &str| KeptEntryPlan::Answered(make_attributes(file_version));
    // What the own change ended in, the record's kind and attributes, the plan
    // after a record of answer 4, and the plan after one of answer 5.
    let rows = [
        (
            present("v2"),
            EntryChangeKind::Removed,
            None,
            KeptEntryPlan::AskDesk,
            KeptEntryPlan::NotFound,
        ),
        (
            present("v2"),
            EntryChangeKind::ContentChanged,
            present("v1"),
            KeptEntryPlan::AskDesk,
            answered("v1"),
        ),
        (
            present("v2"),
            EntryChangeKind::Created,
            present("v2"),
            answered("v2"),
            answered("v2"),
        ),
        (
            None,
            EntryChangeKind::Created,
            present("v1"),
            KeptEntryPlan::AskDesk,
            answered("v1"),
        ),
        (
            None,
            EntryChangeKind::Removed,
            None,
            KeptEntryPlan::NotFound,
            KeptEntryPlan::NotFound,
        ),
    ];
    for (own_state, change_kind, attributes, early_plan, late_plan) in rows {
        let row_name = format!("{own_state:?} {change_kind:?} {attributes:?}");
        let mut kept = watched_store_after_answers(5);
        let started = kept.read_stamp();
        kept.settle_own_change(&notes_path, own_state.as_ref(), 1, started);

        let early_record = make_numbered_record(change_kind, attributes.clone(), 4);
        assert_eq!(kept.describe_change(&early_record), None, "{row_name}");
        kept.apply_watch_record(&early_record);
        assert_eq!(
            kept.plan_read_entry_attributes(&notes_path),
            early_plan,
            "{row_name}"
        );
        kept.apply_watch_record(&make_numbered_record(change_kind, attributes, 5));
        assert_eq!(
            kept.plan_read_entry_attributes(&notes_path),
            late_plan,
            "{row_name}"
        );
    }
}

#[test]
fn a_record_that_crosses_the_call_of_an_own_change_makes_the_entry_ask_desk() {
    let notes_path = path_names(&["folder", "notes.txt"]);
    let rows = [
        // A create, and the end of the file that stood there before.
        (
            Some(make_attributes("v2")),
            EntryChangeKind::Removed,
            None,
            KeptEntryPlan::AskDesk,
        ),
        // A delete, and an earlier save of the file.
        (
            None,
            EntryChangeKind::ContentChanged,
            Some(make_attributes("v2")),
            KeptEntryPlan::AskDesk,
        ),
        // Records of the change itself.
        (
            Some(make_attributes("v2")),
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            KeptEntryPlan::Answered(make_attributes("v2")),
        ),
        (
            None,
            EntryChangeKind::Removed,
            None,
            KeptEntryPlan::NotFound,
        ),
    ];
    for (own_state, change_kind, attributes, expected_plan) in rows {
        let row_name = format!("{own_state:?} {change_kind:?} {attributes:?}");
        let mut kept = watched_store_after_answers(5);
        let started = kept.read_stamp();
        kept.apply_watch_record(&make_numbered_record(change_kind, attributes, 4));
        kept.settle_own_change(&notes_path, own_state.as_ref(), 1, started);
        assert_eq!(
            kept.plan_read_entry_attributes(&notes_path),
            expected_plan,
            "{row_name}"
        );
    }
}

#[test]
fn an_own_change_of_a_folder_replaces_the_attributes_that_its_watch_kept() {
    let folder_path = path_names(&["folder"]);
    let folder_record =
        |file_version: &str, last_answer_number: u64| FileServiceWatchRecord::FolderChanged {
            watch_number: 12,
            folder_path_names: path_names(&["folder"]),
            folder_attributes: Some(make_folder_attributes(file_version)),
            last_answer_number,
        };
    // The record after the own change, and what the folder shows then.
    let rows = [
        (folder_record("f1", 4), KeptEntryPlan::AskDesk),
        (
            folder_record("f9", 4),
            KeptEntryPlan::Answered(make_folder_attributes("f9")),
        ),
        (
            folder_record("f1", 5),
            KeptEntryPlan::Answered(make_folder_attributes("f1")),
        ),
        (
            make_numbered_record(EntryChangeKind::ContentChanged, None, 4),
            KeptEntryPlan::AskDesk,
        ),
    ];
    for (record, expected_plan) in rows {
        let mut kept = watched_store_after_answers(5);
        let started = kept.read_stamp();
        let own_attributes = make_folder_attributes("f9");
        kept.settle_own_change(&folder_path, Some(&own_attributes), 1, started);
        assert_eq!(
            kept.plan_read_root_attributes(&folder_path),
            KeptEntryPlan::Answered(own_attributes)
        );
        kept.apply_watch_record(&record);
        assert_eq!(
            kept.plan_read_root_attributes(&folder_path),
            expected_plan,
            "{record:?}"
        );
    }
}

#[test]
fn a_removed_record_of_an_entry_that_stands_keeps_the_entry() {
    let mut kept = watched_store();
    kept.apply_watch_record(&make_numbered_record(
        EntryChangeKind::Removed,
        Some(make_attributes("v2")),
        0,
    ));
    assert_eq!(
        kept.plan_read_entry_attributes(&path_names(&["folder", "notes.txt"])),
        KeptEntryPlan::Answered(make_attributes("v2"))
    );
}

#[test]
fn a_new_connection_forgets_the_order_of_the_old_one() {
    let notes_path = path_names(&["folder", "notes.txt"]);
    let mut kept = watched_store_after_answers(5);
    let started = kept.read_stamp();
    kept.settle_own_change(&notes_path, None, 1, started);
    kept.set_current_connection(2, Arc::default());
    kept.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("other.txt", "v1")],
            Some(12),
        )],
        2,
        kept.read_stamp(),
    );
    kept.apply_watch_record(&make_numbered_record(
        EntryChangeKind::Created,
        Some(make_attributes("v3")),
        0,
    ));
    assert_eq!(
        kept.plan_read_entry_attributes(&notes_path),
        KeptEntryPlan::Answered(make_attributes("v3"))
    );
}

#[test]
fn a_record_from_before_an_own_change_is_known_after_the_folder_was_listed_again() {
    let notes_path = path_names(&["folder", "notes.txt"]);
    let mut kept = watched_store_after_answers(5);
    let started = kept.read_stamp();
    kept.settle_own_change(&notes_path, Some(&make_attributes("v2")), 1, started);
    // A record of the folder's own creation drops what is kept of it.
    kept.apply_watch_record(&make_entry_record(
        11,
        &[],
        "folder",
        EntryChangeKind::Created,
        Some(make_folder_attributes("f2")),
    ));
    assert!(!kept.is_folder_kept(&path_names(&["folder"])));
    kept.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("notes.txt", "v2")],
            Some(12),
        )],
        1,
        kept.read_stamp(),
    );
    kept.apply_watch_record(&make_numbered_record(EntryChangeKind::Removed, None, 4));
    assert_eq!(
        kept.plan_read_entry_attributes(&notes_path),
        KeptEntryPlan::AskDesk
    );
}

#[test]
fn an_own_change_past_the_limit_of_kept_numbers_still_outranks_an_earlier_record() {
    let notes_path = path_names(&["folder", "notes.txt"]);
    let mut kept = watched_store_after_answers(5);
    let started = kept.read_stamp();
    kept.settle_own_change(&notes_path, None, 1, started);
    for file_number in 0..MAX_CHANGED_PATH_COUNT {
        let made_path = path_names(&["elsewhere", &format!("made-{file_number}")]);
        let started = kept.read_stamp();
        kept.settle_own_change(&made_path, Some(&make_attributes("v1")), 1, started);
    }
    assert!(!kept.own_change_number_by_path.contains_key(&notes_path));
    assert!(kept.own_change_number_by_path.len() <= MAX_CHANGED_PATH_COUNT);

    kept.apply_watch_record(&make_numbered_record(
        EntryChangeKind::Created,
        Some(make_attributes("v1")),
        4,
    ));
    assert_eq!(
        kept.plan_read_entry_attributes(&notes_path),
        KeptEntryPlan::AskDesk
    );
    kept.apply_watch_record(&make_numbered_record(
        EntryChangeKind::Created,
        Some(make_attributes("v3")),
        5,
    ));
    assert_eq!(
        kept.plan_read_entry_attributes(&notes_path),
        KeptEntryPlan::Answered(make_attributes("v3"))
    );
}

/// `watched_store` after its connection ended.
fn unconnected_store() -> KeptEntries {
    let mut kept_entries = watched_store();
    kept_entries.set_current_connection(0, Arc::default());
    kept_entries
}

#[test]
fn a_listed_folder_answers_from_its_last_known_state_while_no_connection_stands() {
    let mut kept_entries = unconnected_store();

    assert_eq!(
        plan_in_folder(&mut kept_entries, "notes.txt"),
        KeptEntryPlan::Answered(make_attributes("v1"))
    );
    assert_eq!(
        plan_in_folder(&mut kept_entries, "absent.txt"),
        KeptEntryPlan::NotFound
    );
    assert_eq!(
        kept_entries.plan_read_entry_attributes(&path_names(&["unlisted", "a.txt"])),
        KeptEntryPlan::AskDesk
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::Answered(KnownFolderListing {
            entries: vec![make_entry("notes.txt", "v1"), make_entry("other.txt", "v1")],
            unrepresentable_entry_names: Vec::new(),
        })
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["unlisted"])),
        KeptListPlan::AskDesk
    );

    kept_entries.set_current_connection(2, Arc::default());
    assert_eq!(
        plan_in_folder(&mut kept_entries, "notes.txt"),
        KeptEntryPlan::ListParentFolder
    );
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn a_folder_read_in_part_after_a_reconnect_keeps_its_other_names_for_the_next_cut() {
    let mut kept_entries = unconnected_store();
    kept_entries.set_current_connection(2, Arc::default());
    let started = kept_entries.read_stamp();
    kept_entries.settle_entry_answer(
        &path_names(&["folder", "notes.txt"]),
        Some(make_attributes("v2")),
        &make_folder("f1", Some(20)),
        2,
        started,
    );
    kept_entries.set_current_connection(0, Arc::default());

    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::Answered(KnownFolderListing {
            entries: vec![make_entry("notes.txt", "v2"), make_entry("other.txt", "v1")],
            unrepresentable_entry_names: Vec::new(),
        })
    );
    assert_eq!(
        plan_in_folder(&mut kept_entries, "absent.txt"),
        KeptEntryPlan::NotFound
    );
}

#[test]
fn an_own_change_that_another_change_crossed_is_asked_for_and_is_the_last_known_state() {
    let mut kept_entries = watched_store();
    let notes_path = path_names(&["folder", "notes.txt"]);
    let started = kept_entries.read_stamp();
    kept_entries.mark_attributes_unknown(&notes_path);
    kept_entries.settle_own_change(&notes_path, Some(&make_attributes("v2")), 1, started);
    assert_eq!(
        plan_in_folder(&mut kept_entries, "notes.txt"),
        KeptEntryPlan::AskDesk
    );

    kept_entries.set_current_connection(0, Arc::default());
    assert_eq!(
        plan_in_folder(&mut kept_entries, "notes.txt"),
        KeptEntryPlan::Answered(make_attributes("v2"))
    );
    assert_eq!(
        kept_entries.plan_change_entry(&notes_path),
        KeptEntryPlan::AskDesk
    );
}

/// A store with a watched listing of `folder`, whose `link` is at `v1` and leads
/// to `folder/notes.txt`.
fn store_with_link_target() -> KeptEntries {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection(1, Arc::default());
    let started = kept_entries.read_stamp();
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("link", "v1"), make_entry("notes.txt", "v1")],
            Some(12),
        )],
        1,
        started,
    );
    let started = kept_entries.read_stamp();
    kept_entries.store_link_target(
        &path_names(&["folder", "link"]),
        path_names(&["folder", "notes.txt"]),
        1,
        started,
    );
    kept_entries
}

#[test]
fn a_link_target_is_known_only_while_no_connection_stands_and_goes_with_its_link() {
    let link_path = path_names(&["folder", "link"]);
    let mut kept_entries = store_with_link_target();
    assert_eq!(kept_entries.find_last_known_link_target(&link_path), None);

    kept_entries.set_current_connection(0, Arc::default());
    assert_eq!(
        kept_entries.find_last_known_link_target(&link_path),
        Some(path_names(&["folder", "notes.txt"]))
    );

    kept_entries.remove_entry(&link_path);
    assert_eq!(kept_entries.find_last_known_link_target(&link_path), None);
}

#[test]
fn a_link_that_changed_on_desk_has_no_known_target_until_desk_answers_it_again() {
    let link_path = path_names(&["folder", "link"]);
    let apply_changes: [fn(&mut KeptEntries); 2] = [
        |kept_entries| {
            kept_entries.apply_watch_record(&make_entry_record(
                12,
                &["folder"],
                "link",
                EntryChangeKind::AttributesChanged,
                Some(make_attributes("v2")),
            ));
        },
        |kept_entries| {
            let started = kept_entries.read_stamp();
            kept_entries.store_listing_answer(
                &[make_listing(
                    &["folder"],
                    vec![make_entry("link", "v2"), make_entry("notes.txt", "v1")],
                    Some(12),
                )],
                1,
                started,
            );
        },
    ];
    for apply_change in apply_changes {
        let mut kept_entries = store_with_link_target();
        apply_change(&mut kept_entries);
        kept_entries.set_current_connection(0, Arc::default());
        assert_eq!(kept_entries.find_last_known_link_target(&link_path), None);
    }
}

#[test]
fn a_link_target_whose_link_changed_during_the_call_is_not_kept() {
    let link_path = path_names(&["folder", "link"]);
    let mut kept_entries = watched_store();
    let started = kept_entries.read_stamp();
    kept_entries.mark_attributes_unknown(&link_path);
    kept_entries.settle_own_change(&link_path, Some(&make_attributes("v2")), 1, started);
    kept_entries.store_link_target(&link_path, path_names(&["folder", "notes.txt"]), 1, started);

    kept_entries.set_current_connection(0, Arc::default());
    assert_eq!(kept_entries.find_last_known_link_target(&link_path), None);
}

#[test]
fn a_record_waits_while_an_own_change_holds_its_name_and_at_most_1024_wait() {
    let make_record =
        |entry_name| make_entry_record(12, &["folder"], entry_name, EntryChangeKind::Removed, None);
    let notes_paths = [path_names(&["folder", "notes.txt"])];
    let other_paths = [path_names(&["folder", "other.txt"])];
    let mut kept_entries = watched_store();
    kept_entries.begin_own_name_change(&notes_paths);
    kept_entries.begin_own_name_change(&notes_paths);

    assert_eq!(
        kept_entries.hold_watch_record(make_record("other.txt")),
        [make_record("other.txt")]
    );
    assert_eq!(kept_entries.hold_watch_record(make_record("notes.txt")), []);
    assert_eq!(kept_entries.end_own_name_change(&notes_paths), []);
    assert_eq!(
        kept_entries.end_own_name_change(&notes_paths),
        [make_record("notes.txt")]
    );
    assert_eq!(
        kept_entries.hold_watch_record(make_record("notes.txt")),
        [make_record("notes.txt")]
    );

    kept_entries.begin_own_name_change(&notes_paths);
    kept_entries.begin_own_name_change(&other_paths);
    assert_eq!(kept_entries.hold_watch_record(make_record("other.txt")), []);
    for _ in 1..MAX_HELD_RECORD_COUNT {
        assert_eq!(kept_entries.hold_watch_record(make_record("notes.txt")), []);
    }
    // The held records about the same name come first. The one about the other name
    // still waits.
    assert_eq!(
        kept_entries.hold_watch_record(make_record("notes.txt")),
        vec![make_record("notes.txt"); MAX_HELD_RECORD_COUNT]
    );
    assert_eq!(
        kept_entries.end_own_name_change(&other_paths),
        [make_record("other.txt")]
    );
    assert_eq!(kept_entries.hold_watch_record(make_record("notes.txt")), []);
    kept_entries.set_current_connection(2, Arc::default());
    assert_eq!(kept_entries.end_own_name_change(&notes_paths), []);
}

#[test]
fn a_held_record_puts_no_older_attributes_of_a_folder_back() {
    let folder_path = path_names(&["folder"]);
    let make_record = |entry_name: &str, folder_version: &str| {
        let mut record = make_entry_record(
            12,
            &["folder"],
            entry_name,
            EntryChangeKind::Created,
            Some(make_attributes("v1")),
        );
        if let FileServiceWatchRecord::EntryChanged {
            folder_attributes, ..
        } = &mut record
        {
            *folder_attributes = Some(make_folder_attributes(folder_version));
        }
        record
    };
    let make_parent_record = || {
        make_entry_record(
            11,
            &[],
            "folder",
            EntryChangeKind::AttributesChanged,
            Some(make_folder_attributes("older")),
        )
    };
    let make_folder_record = || FileServiceWatchRecord::FolderChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        folder_attributes: Some(make_folder_attributes("newer")),
        last_answer_number: 0,
    };
    // The name of the own change, the record that waits for its end, and the one
    // that arrives after it.
    let rows = [
        (
            path_names(&["folder", "own.txt"]),
            make_record("own.txt", "older"),
            make_record("theirs.txt", "newer"),
        ),
        (
            path_names(&["folder", "own.txt"]),
            make_record("own.txt", "older"),
            make_folder_record(),
        ),
        (
            folder_path.clone(),
            make_parent_record(),
            make_record("theirs.txt", "newer"),
        ),
        (
            folder_path.clone(),
            make_parent_record(),
            make_folder_record(),
        ),
    ];
    for (own_path, held_record, later_record) in rows {
        let row_name = format!("{own_path:?} {later_record:?}");
        let mut kept_entries = watched_store();
        let mut folder_entry = make_entry("folder", "f1");
        folder_entry.attributes = make_folder_attributes("f1");
        let started = kept_entries.read_stamp();
        kept_entries.store_listing_answer(
            &[make_listing(&[], vec![folder_entry], Some(11))],
            1,
            started,
        );
        let own_paths = [own_path];
        kept_entries.begin_own_name_change(&own_paths);
        assert_eq!(
            kept_entries.hold_watch_record(held_record),
            [],
            "{row_name}"
        );
        for due_record in kept_entries.hold_watch_record(later_record) {
            kept_entries.apply_watch_record(&due_record);
        }
        for ended_record in kept_entries.end_own_name_change(&own_paths) {
            kept_entries.apply_watch_record(&ended_record);
        }

        let newer_attributes = KeptEntryPlan::Answered(make_folder_attributes("newer"));
        assert_eq!(
            kept_entries.plan_read_root_attributes(&folder_path),
            newer_attributes,
            "{row_name}"
        );
        assert_eq!(
            kept_entries.plan_read_entry_attributes(&folder_path),
            newer_attributes,
            "{row_name}"
        );
    }
}

#[test]
fn the_answer_to_an_own_change_of_a_folder_replaces_no_newer_attributes_of_it() {
    let folder_path = path_names(&["folder"]);
    let own_paths = [folder_path.clone()];
    let make_theirs_record = |folder_version: &str| {
        let mut record = make_entry_record(
            12,
            &["folder"],
            "theirs.txt",
            EntryChangeKind::Created,
            Some(make_attributes("v1")),
        );
        if let FileServiceWatchRecord::EntryChanged {
            folder_attributes, ..
        } = &mut record
        {
            *folder_attributes = Some(make_folder_attributes(folder_version));
        }
        record
    };
    // The folder attributes of the record that crosses the answer, and what the
    // folder shows after it.
    let rows = [
        (
            None,
            KeptEntryPlan::Answered(make_folder_attributes("answer")),
        ),
        (
            Some("answer"),
            KeptEntryPlan::Answered(make_folder_attributes("answer")),
        ),
        (Some("newer"), KeptEntryPlan::AskDesk),
    ];
    for (record_version, expected_plan) in rows {
        let mut kept_entries = watched_store();
        let mut folder_entry = make_entry("folder", "f1");
        folder_entry.attributes = make_folder_attributes("f1");
        let started = kept_entries.read_stamp();
        kept_entries.store_listing_answer(
            &[
                make_listing(&[], vec![folder_entry], Some(11)),
                make_listing(&["folder"], Vec::new(), Some(12)),
            ],
            1,
            started,
        );

        kept_entries.begin_own_name_change(&own_paths);
        let started = kept_entries.read_stamp();
        for due_record in record_version
            .map(make_theirs_record)
            .into_iter()
            .flat_map(|record| kept_entries.hold_watch_record(record))
            .collect::<Vec<_>>()
        {
            kept_entries.apply_watch_record(&due_record);
        }
        kept_entries.settle_own_change(
            &folder_path,
            Some(&make_folder_attributes("answer")),
            1,
            started,
        );
        assert_eq!(kept_entries.end_own_name_change(&own_paths), []);

        assert_eq!(
            kept_entries.plan_read_entry_attributes(&folder_path),
            expected_plan,
            "{record_version:?}"
        );
    }
}

#[test]
fn a_held_record_of_a_removed_folder_stays_a_removal() {
    let folder_paths = [path_names(&["folder"])];
    let removed_record = make_entry_record(11, &[], "folder", EntryChangeKind::Removed, None);
    let mut kept_entries = watched_store();
    kept_entries.begin_own_name_change(&folder_paths);
    assert_eq!(kept_entries.hold_watch_record(removed_record.clone()), []);
    kept_entries.hold_watch_record(make_entry_record(
        12,
        &["folder"],
        "late.txt",
        EntryChangeKind::Removed,
        None,
    ));
    assert_eq!(
        kept_entries.end_own_name_change(&folder_paths),
        [removed_record]
    );
}

#[test]
fn a_record_that_repeats_an_own_change_keeps_the_listing_below_it() {
    let folder_attributes = make_folder_attributes("v2");
    let make_created_record = |folder_attributes: FileServiceAttributes| {
        make_entry_record(
            12,
            &["folder"],
            "inner",
            EntryChangeKind::Created,
            Some(folder_attributes),
        )
    };
    let store_with_listed_inner = || {
        let mut kept_entries = watched_store();
        let started = kept_entries.read_stamp();
        kept_entries.settle_own_change(
            &path_names(&["folder", "inner"]),
            Some(&folder_attributes),
            1,
            started,
        );
        let started = kept_entries.read_stamp();
        kept_entries.store_listing_answer(
            &[make_listing(
                &["folder", "inner"],
                vec![make_entry("a.txt", "v1")],
                Some(13),
            )],
            1,
            started,
        );
        kept_entries
    };

    let mut kept_entries = store_with_listed_inner();
    kept_entries.apply_watch_record(&make_created_record(folder_attributes.clone()));
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder", "inner"])),
        KeptListPlan::Answered(KnownFolderListing {
            entries: vec![make_entry("a.txt", "v1")],
            unrepresentable_entry_names: Vec::new(),
        })
    );

    // Another folder took the name.
    kept_entries.apply_watch_record(&make_created_record(make_folder_attributes("v3")));
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder", "inner"])),
        KeptListPlan::AskDesk
    );

    // The name went and came back with the state of the own change.
    let mut kept_entries = store_with_listed_inner();
    let removed_record =
        make_entry_record(12, &["folder"], "inner", EntryChangeKind::Removed, None);
    kept_entries.apply_watch_record(&removed_record);
    kept_entries.apply_watch_record(&make_created_record(folder_attributes.clone()));
    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder", "inner"])),
        KeptListPlan::AskDesk
    );
}

#[test]
fn a_listing_that_a_change_of_its_folder_crossed_is_kept_while_the_same_folder_stands() {
    let inner_path = path_names(&["folder", "inner"]);
    let make_identified_attributes = |entry_identity_key: &str| FileServiceAttributes {
        entry_identity_key: entry_identity_key.to_string(),
        ..make_folder_attributes("v2")
    };
    let inner_record = |change_kind: EntryChangeKind, entry_identity_key: Option<&str>| {
        make_entry_record(
            12,
            &["folder"],
            "inner",
            change_kind,
            entry_identity_key.map(make_identified_attributes),
        )
    };
    let known_listing = || {
        KeptListPlan::Answered(KnownFolderListing {
            entries: vec![make_entry("a.txt", "v1")],
            unrepresentable_entry_names: Vec::new(),
        })
    };
    // The record that crosses the listing of the folder `inner-1`, what the folder
    // answers then, and what it answers after the link ends.
    let rows = [
        (
            inner_record(EntryChangeKind::AttributesChanged, Some("inner-1")),
            known_listing(),
            known_listing(),
        ),
        (
            inner_record(EntryChangeKind::Created, Some("inner-1")),
            known_listing(),
            known_listing(),
        ),
        (
            inner_record(EntryChangeKind::Created, Some("inner-2")),
            KeptListPlan::AskDesk,
            known_listing(),
        ),
        (
            inner_record(EntryChangeKind::Created, Some("")),
            KeptListPlan::AskDesk,
            known_listing(),
        ),
        (
            inner_record(EntryChangeKind::Removed, None),
            KeptListPlan::AskDesk,
            KeptListPlan::AskDesk,
        ),
    ];
    for (crossing_record, crossed_plan, plan_after_the_link) in rows {
        let mut kept_entries = watched_store();
        let started = kept_entries.read_stamp();
        kept_entries.apply_watch_record(&crossing_record);
        let mut inner_listing = make_listing(
            &["folder", "inner"],
            vec![make_entry("a.txt", "v1")],
            Some(13),
        );
        inner_listing.folder.folder_attributes.entry_identity_key = "inner-1".to_string();
        kept_entries.store_listing_answer(&[inner_listing], 1, started);

        assert_eq!(
            kept_entries.plan_list_folder(&inner_path),
            crossed_plan,
            "{crossing_record:?}"
        );
        kept_entries.set_current_connection(0, Arc::default());
        assert_eq!(
            kept_entries.plan_list_folder(&inner_path),
            plan_after_the_link,
            "{crossing_record:?}"
        );
    }
}

#[test]
fn an_answer_below_a_folder_is_kept_while_the_same_folder_stands() {
    let notes_path = path_names(&["folder", "notes.txt"]);
    let make_root_record = |change_kind: EntryChangeKind, entry_identity_key: &str| {
        make_entry_record(
            7,
            &[],
            "folder",
            change_kind,
            Some(FileServiceAttributes {
                entry_identity_key: entry_identity_key.to_string(),
                ..make_folder_attributes("f3")
            }),
        )
    };
    let make_known_store = || {
        let mut kept_entries = watched_store();
        kept_entries.store_listing_answer(
            &[make_listing(&[], Vec::new(), Some(7))],
            1,
            kept_entries.read_stamp(),
        );
        kept_entries.apply_watch_record(&make_root_record(EntryChangeKind::Created, "folder-1"));
        kept_entries.store_listing_answer(
            &[make_listing(
                &["folder"],
                vec![make_entry("notes.txt", "v1")],
                Some(12),
            )],
            1,
            kept_entries.read_stamp(),
        );
        kept_entries
    };
    // The record about the folder, and whether the listing of the folder and an
    // answer about a file in it, whose call started before the record, stand.
    let rows = [
        (EntryChangeKind::AttributesChanged, "folder-1", true),
        (EntryChangeKind::Created, "folder-1", true),
        (EntryChangeKind::Created, "folder-2", false),
        (EntryChangeKind::Renamed, "folder-2", false),
        (EntryChangeKind::Created, "", false),
    ];
    for (change_kind, entry_identity_key, is_same_folder) in rows {
        let mut kept_entries = make_known_store();
        let started = kept_entries.read_stamp();
        kept_entries.apply_watch_record(&make_root_record(change_kind, entry_identity_key));

        assert_eq!(
            (
                kept_entries.can_apply(&notes_path, 1, started),
                kept_entries.is_folder_watched(&path_names(&["folder"])),
            ),
            (is_same_folder, is_same_folder),
            "{change_kind:?} {entry_identity_key:?}"
        );
    }

    // The viewer's own change, which leaves the entry of the key at the path of
    // the folder.
    for (entry_identity_key, is_same_folder) in [("folder-1", true), ("folder-2", false)] {
        let mut kept_entries = make_known_store();
        let started = kept_entries.read_stamp();
        let build_attributes = |entry_identity_key: &str| FileServiceAttributes {
            entry_identity_key: entry_identity_key.to_string(),
            ..make_folder_attributes("f4")
        };
        kept_entries.settle_own_change(
            &path_names(&["folder"]),
            Some(&build_attributes(entry_identity_key)),
            1,
            started,
        );
        let mut crossed_listing =
            make_listing(&["folder"], vec![make_entry("new.txt", "v1")], Some(13));
        crossed_listing.folder.folder_attributes = build_attributes("folder-1");
        let can_keep_file_answer = kept_entries.can_apply(&notes_path, 1, started);
        kept_entries.store_listing_answer(&[crossed_listing], 1, started);

        assert_eq!(
            (
                can_keep_file_answer,
                kept_entries.plan_list_folder(&path_names(&["folder"]))
                    == KeptListPlan::Answered(KnownFolderListing {
                        entries: vec![make_entry("new.txt", "v1")],
                        unrepresentable_entry_names: Vec::new(),
                    }),
            ),
            (is_same_folder, is_same_folder),
            "own change to {entry_identity_key:?}"
        );
    }
}

#[test]
fn a_crossed_listing_drops_the_names_that_desk_no_longer_has() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::WatchEnded {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
    });
    let started = kept_entries.read_stamp();
    kept_entries.mark_attributes_unknown(&path_names(&["folder"]));
    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("notes.txt", "v2")],
            Some(13),
        )],
        1,
        started,
    );
    kept_entries.set_current_connection(0, Arc::default());

    assert_eq!(
        kept_entries.plan_list_folder(&path_names(&["folder"])),
        KeptListPlan::Answered(KnownFolderListing {
            entries: vec![make_entry("notes.txt", "v2")],
            unrepresentable_entry_names: Vec::new(),
        })
    );
    assert_eq!(
        plan_in_folder(&mut kept_entries, "other.txt"),
        KeptEntryPlan::NotFound
    );
}

#[test]
fn each_change_of_the_names_of_a_folder_changes_its_shown_modified_time() {
    let folder_path_names = path_names(&["folder"]);
    let mut kept_entries = watched_store();
    let read_shown_time = |kept_entries: &KeptEntries| {
        let mut folder_attributes = make_folder_attributes("f2");
        kept_entries.mark_folder_time(&folder_path_names, &mut folder_attributes);
        folder_attributes.modified_time_unix_ns
    };
    let apply_record = |kept_entries: &mut KeptEntries, entry_name, change_kind, attributes| {
        kept_entries.apply_watch_record(&make_entry_record(
            12,
            &["folder"],
            entry_name,
            change_kind,
            attributes,
        ));
    };
    assert_eq!(read_shown_time(&kept_entries), 42);

    let attributes = Some(make_attributes("v1"));
    apply_record(
        &mut kept_entries,
        "a",
        EntryChangeKind::Created,
        attributes.clone(),
    );
    assert_eq!(read_shown_time(&kept_entries), 44);
    apply_record(
        &mut kept_entries,
        "b",
        EntryChangeKind::Created,
        attributes.clone(),
    );
    assert_eq!(read_shown_time(&kept_entries), 46);
    apply_record(
        &mut kept_entries,
        "b",
        EntryChangeKind::ContentChanged,
        attributes,
    );
    assert_eq!(read_shown_time(&kept_entries), 46);
    apply_record(&mut kept_entries, "a", EntryChangeKind::Removed, None);
    assert_eq!(read_shown_time(&kept_entries), 48);

    kept_entries.store_listing_answer(
        &[make_listing(
            &["folder"],
            vec![make_entry("notes.txt", "v1")],
            Some(13),
        )],
        1,
        kept_entries.read_stamp(),
    );
    assert_eq!(read_shown_time(&kept_entries), 50);
}

#[test]
fn a_served_file_follows_the_last_read_and_the_own_changes_of_its_path() {
    let mut kept = watched_store();
    let notes_path = path_names(&["notes.txt"]);
    let served_file = |file_version: &str| ServedFile {
        file_version: file_version.to_string(),
        file_length_bytes: 11,
        unix_mode: 0o644,
    };
    assert_eq!(kept.find_served_file(&notes_path), None);

    kept.record_served_file(&notes_path, &make_attributes("v1"));
    assert_eq!(kept.find_served_file(&notes_path), Some(&served_file("v1")));

    let started = kept.read_stamp();
    kept.settle_own_change(&notes_path, Some(&make_attributes("v2")), 1, started);
    assert_eq!(kept.find_served_file(&notes_path), Some(&served_file("v2")));

    kept.settle_own_change(&notes_path, None, 1, kept.read_stamp());
    assert_eq!(kept.find_served_file(&notes_path), None);

    kept.record_served_file(&notes_path, &make_attributes("v3"));
    kept.record_served_file(&notes_path, &make_folder_attributes("v4"));
    assert_eq!(kept.find_served_file(&notes_path), None);
}

#[test]
fn served_file_4097_evicts_the_file_kept_longest() {
    let mut kept = watched_store();
    for file_index in 0..=MAX_SERVED_FILE_COUNT {
        kept.record_served_file(
            &path_names(&[&format!("file-{file_index}")]),
            &make_attributes("v1"),
        );
    }
    assert_eq!(kept.served_file_by_path.len(), MAX_SERVED_FILE_COUNT);
    assert_eq!(kept.served_path_by_stamp.len(), MAX_SERVED_FILE_COUNT);
    assert_eq!(kept.find_served_file(&path_names(&["file-0"])), None);
    assert_eq!(
        kept.find_served_file(&path_names(&["file-1"]))
            .map(|served_file| served_file.file_version.as_str()),
        Some("v1")
    );
}

#[test]
fn a_mode_change_of_a_file_that_desk_changed_keeps_the_read_version() {
    let mut kept_entries = watched_store();
    let notes_path = path_names(&["folder", "notes.txt"]);
    kept_entries.record_served_file(&notes_path, &make_attributes("version-1"));
    let started = kept_entries.read_stamp();

    kept_entries.settle_own_attributes_change(
        &notes_path,
        &make_attributes("version-2-mode"),
        Some("version-2"),
        1,
        started,
    );

    assert_eq!(
        kept_entries
            .find_served_file(&notes_path)
            .map(|served_file| served_file.file_version.as_str()),
        Some("version-1")
    );
}

#[test]
fn a_mode_change_of_the_read_version_moves_the_read_version() {
    let mut kept_entries = watched_store();
    let notes_path = path_names(&["folder", "notes.txt"]);
    kept_entries.record_served_file(&notes_path, &make_attributes("version-1"));
    let started = kept_entries.read_stamp();

    kept_entries.settle_own_attributes_change(
        &notes_path,
        &make_attributes("version-1-mode"),
        Some("version-1"),
        1,
        started,
    );

    assert_eq!(
        kept_entries
            .find_served_file(&notes_path)
            .map(|served_file| served_file.file_version.as_str()),
        Some("version-1-mode")
    );
}

#[test]
fn a_mode_change_with_no_replaced_version_or_no_read_version_records_none() {
    let mut kept_entries = watched_store();
    let read_path = path_names(&["folder", "notes.txt"]);
    let unread_path = path_names(&["folder", "other.txt"]);
    kept_entries.record_served_file(&read_path, &make_attributes("version-1"));
    let started = kept_entries.read_stamp();

    kept_entries.settle_own_attributes_change(
        &read_path,
        &make_attributes("version-3"),
        None,
        1,
        started,
    );
    kept_entries.settle_own_attributes_change(
        &unread_path,
        &make_attributes("version-1-mode"),
        Some("version-1"),
        1,
        started,
    );

    assert_eq!(
        kept_entries
            .find_served_file(&read_path)
            .map(|served_file| served_file.file_version.as_str()),
        Some("version-1")
    );
    assert_eq!(kept_entries.find_served_file(&unread_path), None);
}
