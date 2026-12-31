//! Tests for the write spool.

use koshi_ipc::file_service::WrittenRange;

use super::*;

fn stored_path() -> Vec<String> {
    vec![
        "home".to_string(),
        "user".to_string(),
        "report.pdf".to_string(),
    ]
}

fn stored_path_at(entry_name: &str) -> Vec<String> {
    vec![
        "home".to_string(),
        "user".to_string(),
        entry_name.to_string(),
    ]
}

#[test]
fn spool_rename_replaces_destination_and_reopens() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let source_path = stored_path_at("report.pdf");
    let destination_path = stored_path_at("notes.txt");
    spool
        .write(&source_path, "v1", 10, Some(0o644), 0, b"abc")
        .unwrap();
    spool
        .truncate(&source_path, "v1", 10, Some(0o644), 3)
        .unwrap();
    spool
        .write(&destination_path, "v2", 20, Some(0o644), 0, b"XY")
        .unwrap();
    spool
        .truncate(&destination_path, "v2", 20, Some(0o644), 2)
        .unwrap();
    let replaced_file_numbers = spool.destination_file_numbers(&source_path, &destination_path);
    spool
        .rename_subtree(
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "v1",
                new_version: "v9",
                new_unix_mode: 0o600,
            },
            &replaced_file_numbers,
        )
        .unwrap();
    assert_eq!(spool.describe(&source_path), None);
    let description = spool
        .describe(&destination_path)
        .expect("the destination spool stands");
    assert_eq!(description.base_version, "v9");
    assert_eq!(description.logical_length_bytes, 3);
    spool
        .rename_subtree(
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "v1",
                new_version: "v9",
                new_unix_mode: 0o600,
            },
            &replaced_file_numbers,
        )
        .unwrap();
    assert_eq!(
        spool
            .describe(&destination_path)
            .expect("the moved destination spool stands")
            .base_version,
        "v9"
    );
    assert_eq!(
        spool
            .describe(&destination_path)
            .expect("the moved destination spool stands")
            .logical_length_bytes,
        3
    );
    drop(spool);

    let (reopened, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let description = reopened
        .describe(&destination_path)
        .expect("the destination spool reopens");
    assert_eq!(description.logical_length_bytes, 3);
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
}

#[test]
fn spool_rename_keeps_child_base_versions() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let source_folder = stored_path_at("d");
    let destination_folder = stored_path_at("e");
    let mut child_path = source_folder.clone();
    child_path.push("note.txt".to_string());
    let mut moved_child_path = destination_folder.clone();
    moved_child_path.push("note.txt".to_string());
    spool
        .write(
            &source_folder,
            "folder-version",
            10,
            Some(0o644),
            0,
            b"root",
        )
        .unwrap();
    spool
        .write(&child_path, "child-version", 10, Some(0o644), 0, b"child")
        .unwrap();
    spool
        .rename_subtree(
            &source_folder,
            &destination_folder,
            &BaseReplacement {
                replaced_version: "folder-version",
                new_version: "renamed-version",
                new_unix_mode: 0o600,
            },
            &[],
        )
        .unwrap();
    assert_eq!(
        spool
            .describe(&destination_folder)
            .expect("the renamed folder spool stands")
            .base_version,
        "renamed-version"
    );
    assert_eq!(
        spool
            .describe(&moved_child_path)
            .expect("the child spool stands")
            .base_version,
        "child-version"
    );
    assert_eq!(spool.describe(&child_path), None);
}

#[test]
fn spool_rename_keeps_the_base_of_an_edit_that_started_from_another_version() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(folder.path()).unwrap();
    let source_path = stored_path_at("report.pdf");
    let destination_path = stored_path_at("notes.txt");
    spool
        .write(&source_path, "v0", 10, Some(0o644), 0, b"abc")
        .unwrap();
    spool
        .rename_subtree(
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "v1",
                new_version: "v2",
                new_unix_mode: 0o600,
            },
            &[],
        )
        .unwrap();
    assert_eq!(
        spool
            .describe(&destination_path)
            .expect("the moved spool stands")
            .base_version,
        "v0"
    );
}

#[test]
fn two_path_guards_lock_the_shard_of_each_path_once() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(folder.path()).unwrap();
    let first_path = stored_path_at("a");
    let second_path = stored_path_at("b");
    let free_path = stored_path_at("c");
    let is_free = |path_names: &[String]| {
        spool.path_guards[find_path_guard_index(path_names)]
            .try_lock()
            .is_ok()
    };

    let two_guards = spool.lock_two_path_guards(&second_path, &first_path);
    assert_eq!(two_guards.len(), 2);
    assert_eq!(
        [&first_path, &second_path, &free_path].map(|path_names| is_free(path_names)),
        [false, false, true]
    );
    drop(two_guards);

    let one_guard = spool.lock_two_path_guards(&first_path, &first_path);
    assert_eq!(one_guard.len(), 1);
    assert_eq!(
        [&first_path, &second_path].map(|path_names| is_free(path_names)),
        [false, true]
    );
}

#[test]
fn spool_rename_removes_destination_when_source_has_no_spool() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let source_path = stored_path_at("report.pdf");
    let destination_path = stored_path_at("notes.txt");
    spool
        .write(&destination_path, "v1", 10, Some(0o644), 0, b"XY")
        .unwrap();
    let replaced_file_numbers = spool.destination_file_numbers(&source_path, &destination_path);
    spool
        .rename_subtree(
            &source_path,
            &destination_path,
            &BaseReplacement {
                replaced_version: "v1",
                new_version: "v2",
                new_unix_mode: 0o600,
            },
            &replaced_file_numbers,
        )
        .unwrap();
    assert_eq!(spool.describe(&destination_path), None);
    drop(spool);

    let (reopened, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    assert_eq!(reopened.describe(&destination_path), None);
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
}

#[test]
fn spool_write_truncate_overlay_and_snapshot() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let (spool, unreadable_spool_files) =
        Spool::open(temp_directory.path()).expect("the spool opens");
    assert!(unreadable_spool_files.is_empty());
    let path_names = stored_path();
    spool
        .write(&path_names, "version-1", 10, Some(0o644), 2, b"abc")
        .expect("the write lands");
    spool
        .write(&path_names, "version-1", 10, Some(0o644), 4, b"XY")
        .expect("the second write lands");
    spool
        .truncate(&path_names, "version-1", 10, Some(0o644), 8)
        .expect("the truncate lands");

    let description = spool.describe(&path_names).expect("the spool stands");
    assert_eq!(description.base_version, "version-1");
    assert_eq!(description.base_file_length_bytes, 10);
    assert_eq!(description.logical_length_bytes, 8);

    let mut read_bytes = [b'.'; 8];
    spool
        .overlay_into(&path_names, 0, 8, &mut read_bytes)
        .expect("the overlay reads");
    assert_eq!(&read_bytes, b"..abXY..");

    let finished_write = spool
        .snapshot(&path_names)
        .expect("the spool stands")
        .expect("the snapshot reads");
    assert_eq!(
        finished_write.snapshot.written_ranges(),
        vec![WrittenRange {
            start_offset_byte_count: 2,
            byte_count: 4
        }]
    );
    assert_eq!(
        finished_write.range_bytes().expect("the source bytes read"),
        b"abXY"
    );
    assert_eq!(finished_write.file_length_bytes, 8);
}

#[test]
fn open_deletes_a_data_file_with_no_meta() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let path = stored_path();
    spool
        .write(&path, "v1", 100, Some(0o644), 0, b"xyz")
        .unwrap();
    let meta_file_path = spool.find_file(&path).unwrap().meta_file_path.clone();
    let data_file_path = spool.find_file(&path).unwrap().data_file_path.clone();
    drop(spool);
    std::fs::remove_file(&meta_file_path).unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert_eq!(unreadable_spool_files.len(), 0);
    assert!(!data_file_path.exists());
    assert!(!meta_file_path.exists());
    assert_eq!(spool.describe(&path), None);
    assert_eq!(
        std::fs::read_dir(folder.path())
            .expect("the spool folder reads")
            .count(),
        0
    );
}

#[test]
fn open_deletes_a_meta_file_with_no_data() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let path = stored_path();
    spool
        .write(&path, "v1", 100, Some(0o644), 0, b"xyz")
        .unwrap();
    let meta_file_path = spool.find_file(&path).unwrap().meta_file_path.clone();
    let data_file_path = spool.find_file(&path).unwrap().data_file_path.clone();
    drop(spool);
    std::fs::remove_file(&data_file_path).unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert_eq!(unreadable_spool_files.len(), 0);
    assert!(!meta_file_path.exists());
    assert!(!data_file_path.exists());
    assert_eq!(spool.describe(&path), None);
    assert_eq!(
        std::fs::read_dir(folder.path())
            .expect("the spool folder reads")
            .count(),
        0
    );
}

#[test]
fn open_lists_a_spool_file_with_a_damaged_log_and_keeps_it() {
    let folder = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let path = stored_path();
    spool
        .write(&path, "v1", 100, Some(0o644), 0, b"xyz")
        .unwrap();
    spool
        .write(&path, "v1", 100, Some(0o644), 3, b"uv")
        .unwrap();
    let meta_file_path = spool.find_file(&path).unwrap().meta_file_path.clone();
    let data_file_path = spool.find_file(&path).unwrap().data_file_path.clone();
    drop(spool);
    let mut log_bytes = std::fs::read(&data_file_path).unwrap();
    log_bytes[0] = b'X';
    std::fs::write(&data_file_path, log_bytes).unwrap();
    let (spool, unreadable_spool_files) = Spool::open(folder.path()).unwrap();
    assert_eq!(unreadable_spool_files.len(), 1);
    assert_eq!(unreadable_spool_files[0].meta_file_path, meta_file_path);
    assert_eq!(unreadable_spool_files[0].data_file_path, data_file_path);
    assert_eq!(
        unreadable_spool_files[0].spool_meta,
        Some(SpoolMeta {
            path_names: stored_path(),
            base_version: "v1".to_string(),
            base_file_length_bytes: 100,
            base_unix_mode: Some(0o644),
        })
    );
    assert_eq!(
        unreadable_spool_files[0].reason_text,
        "the spool data could not be read: the write log is damaged before its last commit"
    );
    assert!(meta_file_path.exists());
    assert!(data_file_path.exists());
    assert_eq!(spool.describe(&path), None);
}

#[test]
fn spool_survives_reopen_and_clear_removes_files() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = stored_path();
    {
        let (spool, unreadable_spool_files) =
            Spool::open(temp_directory.path()).expect("the spool opens");
        assert!(unreadable_spool_files.is_empty());
        spool
            .write(&path_names, "version-1", 10, Some(0o644), 0, b"hello")
            .expect("the write lands");
    }
    let (spool, unreadable_spool_files) =
        Spool::open(temp_directory.path()).expect("the spool reopens");
    assert!(unreadable_spool_files.is_empty());
    let mut read_bytes = [0u8; 5];
    spool
        .overlay_into(&path_names, 0, 5, &mut read_bytes)
        .expect("the overlay reads");
    assert_eq!(&read_bytes, b"hello");
    let mut finished_writes = Vec::new();
    spool
        .drain(
            |_| true,
            |finished_write| {
                finished_writes.push(finished_write);
                Ok::<(), ()>(())
            },
        )
        .expect("the drain finishes");
    assert_eq!(finished_writes.len(), 1);
    assert_eq!(
        finished_writes[0]
            .range_bytes()
            .expect("the source bytes read"),
        b"hello"
    );
    assert!(spool.describe(&path_names).is_none());
    assert_eq!(
        std::fs::read_dir(temp_directory.path())
            .expect("the spool folder reads")
            .count(),
        0
    );
}

#[test]
fn spool_rebase_keeps_the_length_of_the_newest_queued_truncate() {
    let temp_directory = tempfile::tempdir().unwrap();
    let (spool, unreadable_spool_files) = Spool::open(temp_directory.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    let path_names = stored_path();
    spool
        .write(&path_names, "version-1", 9, Some(0o644), 6, b"new")
        .unwrap();
    spool.rebase_after_save(&path_names, "version-2").unwrap();
    drop(spool);
    let (spool, unreadable_spool_files) = Spool::open(temp_directory.path()).unwrap();
    assert!(unreadable_spool_files.is_empty());
    assert_eq!(
        spool.describe(&path_names),
        Some(SpoolDescription {
            base_version: "version-2".into(),
            base_file_length_bytes: 9,
            base_unix_mode: Some(0o644),
            logical_length_bytes: 9
        })
    );
    let finished_write = spool
        .snapshot(&path_names)
        .expect("the spool stands")
        .expect("the snapshot reads");
    assert_eq!(
        finished_write.snapshot.written_ranges(),
        vec![WrittenRange {
            start_offset_byte_count: 6,
            byte_count: 3,
        }]
    );
    assert_eq!(
        finished_write.range_bytes().expect("the source bytes read"),
        b"new"
    );
    assert_eq!(finished_write.base_version, "version-2");
}

#[test]
fn each_call_that_ends_or_moves_a_spool_or_changes_its_base_counts_a_base_change() {
    type BaseChange = fn(&Spool);
    let base_changes: [(&str, BaseChange); 5] = [
        ("replace", |spool| {
            spool
                .replace_base_version(
                    &stored_path(),
                    &BaseReplacement {
                        replaced_version: "v1",
                        new_version: "v2",
                        new_unix_mode: 0o600,
                    },
                )
                .unwrap();
        }),
        ("rebase", |spool| {
            spool.rebase_after_save(&stored_path(), "v3").unwrap();
        }),
        ("rename", |spool| {
            spool
                .rename_subtree(
                    &stored_path(),
                    &stored_path_at("notes.txt"),
                    &BaseReplacement {
                        replaced_version: "v3",
                        new_version: "v4",
                        new_unix_mode: 0o600,
                    },
                    &[],
                )
                .unwrap();
        }),
        ("finish", |spool| {
            let has_finished = spool
                .finish_path(&stored_path_at("notes.txt"), |_| Ok::<(), ()>(()))
                .is_ok_and(|has_finished| has_finished);
            assert!(has_finished);
        }),
        ("remove", |spool| {
            spool.remove_subtree(&stored_path_at("other.txt")).unwrap();
        }),
    ];
    let folder = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(folder.path()).unwrap();
    for entry_name in ["report.pdf", "other.txt"] {
        spool
            .write(
                &stored_path_at(entry_name),
                "v1",
                10,
                Some(0o644),
                0,
                b"abc",
            )
            .unwrap();
    }
    assert_eq!(spool.read_base_change_count(), 0);

    for (change_name, base_change) in base_changes {
        let count_before = spool.read_base_change_count();
        base_change(&spool);
        assert_eq!(
            spool.read_base_change_count(),
            count_before + 1,
            "{change_name}"
        );
    }
    assert_eq!(spool.describe(&stored_path_at("notes.txt")), None);
    assert_eq!(spool.describe(&stored_path_at("other.txt")), None);
}
