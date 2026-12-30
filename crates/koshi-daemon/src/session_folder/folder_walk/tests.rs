//! Tests for the folder walk: when a parent folder is given out, and when it is not.

use super::*;

fn path_names(path: &str) -> Vec<String> {
    path.split('/').map(str::to_string).collect()
}

/// Look into each folder of `steps`, each at its millisecond, and give the parent
/// folders given out.
fn walk(
    folder_walks: &mut FolderWalks,
    start: Instant,
    steps: &[(&str, u64)],
) -> Vec<Option<String>> {
    steps
        .iter()
        .map(|(path, step_ms)| {
            folder_walks
                .note_unlisted_folder(&path_names(path), start + Duration::from_millis(*step_ms))
                .map(|parent_path_names| parent_path_names.join("/"))
        })
        .collect()
}

#[test]
fn the_third_folder_of_one_parent_gives_the_parent_out_once() {
    let mut folder_walks = FolderWalks::default();
    assert_eq!(
        walk(
            &mut folder_walks,
            Instant::now(),
            &[
                ("repo/a", 0),
                ("repo/a", 1),
                ("other/a", 2),
                ("repo/b", 2001),
                ("repo/c", 4001),
                ("repo/d", 4002),
                ("repo/e", 4003),
                ("repo/f", 4004),
            ]
        ),
        [
            None,
            None,
            None,
            None,
            Some("repo".to_string()),
            None,
            None,
            None
        ]
    );
}

#[test]
fn a_folder_more_than_two_seconds_after_the_one_before_it_starts_again() {
    let mut folder_walks = FolderWalks::default();
    assert_eq!(
        walk(
            &mut folder_walks,
            Instant::now(),
            &[
                ("repo/a", 0),
                ("repo/b", 0),
                ("repo/c", 2001),
                ("repo/d", 2001),
                ("repo/e", 2001)
            ]
        ),
        [None, None, None, None, Some("repo".to_string())]
    );
}

#[test]
fn a_new_connection_gives_the_parent_out_again() {
    let mut folder_walks = FolderWalks::default();
    let steps = [("repo/a", 0), ("repo/b", 0), ("repo/c", 0)];
    let expected_parents = [None, None, Some("repo".to_string())];
    let start = Instant::now();
    assert_eq!(walk(&mut folder_walks, start, &steps), expected_parents);
    assert_eq!(walk(&mut folder_walks, start, &steps), [None, None, None]);
    folder_walks.clear();
    assert_eq!(walk(&mut folder_walks, start, &steps), expected_parents);
}

#[test]
fn a_full_table_drops_the_parent_with_the_oldest_step() {
    let mut folder_walks = FolderWalks::default();
    let start = Instant::now();
    for parent_number in 0..=MAX_FOLLOWED_PARENT_COUNT {
        for folder_name in ["a", "b"] {
            assert_eq!(
                folder_walks.note_unlisted_folder(
                    &path_names(&format!("p{parent_number}/{folder_name}")),
                    start + Duration::from_millis(parent_number as u64),
                ),
                None
            );
        }
    }
    assert_eq!(
        folder_walks.walked_parent_by_path.len(),
        MAX_FOLLOWED_PARENT_COUNT
    );
    let looked_at = start + Duration::from_millis(100);
    assert_eq!(
        folder_walks.note_unlisted_folder(&path_names("p1/c"), looked_at),
        Some(path_names("p1"))
    );
    assert_eq!(
        folder_walks.note_unlisted_folder(&path_names("p0/c"), looked_at),
        None
    );
}
