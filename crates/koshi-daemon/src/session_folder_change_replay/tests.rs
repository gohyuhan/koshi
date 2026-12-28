//! Tests for the calls that repeat a change: the folder and the name they use.

use super::*;

#[test]
fn a_change_is_repeated_in_the_folder_of_its_entry_and_the_root_in_itself() {
    let path_names = ["srv", "docs", "notes.md"].map(str::to_string);
    assert_eq!(
        split_replay_path(&path_names),
        (&path_names[..2], "notes.md")
    );
    assert_eq!(split_replay_path(&path_names[..1]), (&[][..], "srv"));
    assert_eq!(split_replay_path(&[]), (&[][..], "."));
}
