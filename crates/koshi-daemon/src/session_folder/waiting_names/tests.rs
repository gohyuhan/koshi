//! The parts of the waiting name changes that need no desk. The flows with a desk
//! are in `crates/koshi/tests/session_folder_offline.rs`.

use super::*;

fn make_file_attributes(entry_identity_key: &str) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: 4,
        file_version: "version-1".to_string(),
        entry_identity_key: entry_identity_key.to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 42,
    }
}

#[test]
fn a_moved_file_is_found_by_its_identity_key_and_never_by_an_empty_one() {
    for (moved_key, found_key, is_moved) in [
        ("1:20", "1:20", true),
        ("1:20", "1:21", false),
        ("1:20", "", false),
        ("", "", false),
    ] {
        let moved_file = MovedFile {
            path_names: vec!["notes.md".to_string()],
            attributes: make_file_attributes(moved_key),
            desk_move: DeskMove::Rename,
        };
        assert_eq!(
            is_moved_entry(&moved_file, &make_file_attributes(found_key)),
            is_moved,
            "{moved_key} {found_key}"
        );
    }
}

#[test]
fn a_time_of_now_is_stored_as_the_time_of_the_call() {
    let time_before = read_unix_time();
    let EntryTime::UnixNanoseconds(stored_time) = fix_entry_time(EntryTime::Now) else {
        panic!("the time is a number");
    };
    assert!((time_before..=read_unix_time()).contains(&stored_time));
    assert_eq!(
        fix_entry_time(EntryTime::UnixNanoseconds(7)),
        EntryTime::UnixNanoseconds(7)
    );
}
