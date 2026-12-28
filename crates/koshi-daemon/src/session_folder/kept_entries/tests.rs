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
fn the_kept_positions_are_each_folder_under_the_path_and_each_present_entry() {
    let mut kept_entries = watched_store();
    kept_entries.store_listing_answer(
        &[
            make_listing(
                &["folder", "sub"],
                vec![make_entry("a.txt", "v1")],
                Some(13),
            ),
            make_listing(&["folder2"], vec![make_entry("b.txt", "v1")], Some(14)),
        ],
        1,
        kept_entries.read_stamp(),
    );
    kept_entries.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "notes.txt",
        EntryChangeKind::Removed,
        None,
    ));

    let mut found_positions = Vec::new();
    let mut last_position = None;
    while let Some((position, entry_kind)) =
        kept_entries.find_next_present_position(&path_names(&["folder"]), last_position.as_ref())
    {
        found_positions.push((position.build_path_names().join("/"), entry_kind));
        last_position = Some(position);
    }
    assert_eq!(
        found_positions,
        [
            ("folder".to_string(), FileEntryKind::Directory),
            ("folder/other.txt".to_string(), FileEntryKind::RegularFile),
            ("folder/sub".to_string(), FileEntryKind::Directory),
            ("folder/sub/a.txt".to_string(), FileEntryKind::RegularFile),
        ]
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
fn checked_at_use_folder_lookup_plans_ask_desk() {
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
        kept.set_current_connection_generation(1);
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
fn after_a_new_connection_every_folder_is_listed_again_and_old_answers_are_not_kept() {
    let mut kept_entries = watched_store();
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 77,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: None,
        folder_attributes: None,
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
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "sub".to_string(),
        change_kind: EntryChangeKind::Removed,
        attributes: None,
        folder_attributes: None,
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
    });
    kept_entries.apply_watch_record(&FileServiceWatchRecord::EntryChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        entry_name: "notes.txt".to_string(),
        change_kind: EntryChangeKind::ContentChanged,
        attributes: Some(make_attributes("v2")),
        folder_attributes: None,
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
        .store_entry_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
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
        .store_entry_attributes(&path_names(&["folder", "notes.txt"]), make_attributes("v9"));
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
        })?;
    assert_eq!(change.folder_path_names, path_names(&["folder"]));
    assert_eq!(change.entry_name, entry_name);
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
        // A name of the viewer's own system, and names that are no entry names.
        (
            ".DS_Store",
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            None,
        ),
        (
            "..",
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            None,
        ),
        (
            "a/b",
            EntryChangeKind::Created,
            Some(make_attributes("v2")),
            None,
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
    kept.set_current_connection_generation(1);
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
    assert_eq!(show_folder(&mut kept), with_time("f1", 42));
    // A change of a name in the folder brings the folder's new attributes.
    kept.apply_watch_record(&make_entry_record(
        12,
        &["folder"],
        "b.txt",
        EntryChangeKind::Created,
        Some(make_attributes("v1")),
    ));
    assert_eq!(show_folder(&mut kept), with_time("f2", 42));
    // A change that the folder above reports, and one of the folder itself.
    kept.apply_watch_record(&make_entry_record(
        11,
        &[],
        "folder",
        EntryChangeKind::AttributesChanged,
        Some(make_folder_attributes("f3")),
    ));
    assert_eq!(show_folder(&mut kept), with_time("f3", 42));
    kept.apply_watch_record(&FileServiceWatchRecord::FolderChanged {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
        folder_attributes: Some(make_folder_attributes("f4")),
    });
    assert_eq!(show_folder(&mut kept), with_time("f4", 42));
    // The watch ends: the time changes, and the next use lists the folder.
    kept.apply_watch_record(&FileServiceWatchRecord::WatchEnded {
        watch_number: 12,
        folder_path_names: path_names(&["folder"]),
    });
    assert_eq!(show_folder(&mut kept), with_time("f4", 43));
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
    kept.set_current_connection_generation(2);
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
    kept.store_entry_attributes(&path_names(&["folder", "a.txt"]), make_attributes("v1"));
    assert_eq!(kept.kept_entry_count, 0);
    assert_eq!(plan_in_folder(&mut kept, "a.txt"), KeptEntryPlan::AskDesk);
}

#[test]
fn a_folder_that_a_change_found_gone_is_still_reported_as_a_removed_folder() {
    let mut kept = watched_store();
    kept.store_entry_attributes(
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
