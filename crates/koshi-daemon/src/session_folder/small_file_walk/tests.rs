//! Tests for the small file walk: when it starts, what each window holds, when
//! it grows, when it stops, and which folders it asks for.

use std::sync::Arc;

use koshi_ipc::file_service::{
    FileEntryKind, FileServiceAttributes, FileServiceEntry, FolderWatchState,
};
use koshi_link::file_service_client::ListedFolder;

use super::*;

/// The length of a file that takes the least of the cache.
const LEAST_BYTE_COUNT: u64 = 4096;

fn path_names(path: &str) -> Vec<String> {
    path.split('/').map(str::to_string).collect()
}

fn make_attributes(entry_kind: FileEntryKind, file_length_bytes: u64) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind,
        file_length_bytes,
        file_version: "v1".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 1,
        entry_identity_key: String::new(),
    }
}

/// The listing of the folder `folder_path` with the entries `entries`: a name
/// that ends with `/` is a folder.
fn make_listing(folder_path: &str, entries: &[(&str, u64)]) -> ListedFolder {
    ListedFolder {
        folder_path_names: path_names(folder_path),
        entries: entries
            .iter()
            .map(|(entry_name, file_length_bytes)| {
                let (entry_name, entry_kind) = match entry_name.strip_suffix('/') {
                    Some(folder_name) => (folder_name, FileEntryKind::Directory),
                    None => (*entry_name, FileEntryKind::RegularFile),
                };
                FileServiceEntry {
                    entry_name: entry_name.to_string(),
                    attributes: make_attributes(entry_kind, *file_length_bytes),
                }
            })
            .collect(),
        unrepresentable_entry_names: Vec::new(),
        folder: FolderWatchState {
            folder_attributes: make_attributes(FileEntryKind::Directory, 0),
            change_watch_number: Some(1),
        },
    }
}

fn keep_listings(listed_folders: &[ListedFolder]) -> KeptEntries {
    let mut kept_entries = KeptEntries::new();
    kept_entries.set_current_connection(1, Arc::default());
    let started = kept_entries.read_stamp();
    kept_entries.store_listing_answer(listed_folders, 1, started);
    kept_entries
}

/// The names `000.txt` up to `file_count` files.
fn list_numbered_names(file_count: usize) -> Vec<String> {
    (0..file_count)
        .map(|file_number| format!("{file_number:05}.txt"))
        .collect()
}

/// The listing of a folder with `file_count` files of `byte_count` bytes.
fn make_numbered_listing(folder_path: &str, file_count: usize, byte_count: u64) -> ListedFolder {
    let file_names = list_numbered_names(file_count);
    let entries: Vec<(&str, u64)> = file_names
        .iter()
        .map(|file_name| (file_name.as_str(), byte_count))
        .collect();
    make_listing(folder_path, &entries)
}

/// The listings of `repo` and of its folders `d000` to `d099`, with 18 files of
/// 4 KiB each.
fn make_repository_listings() -> Vec<ListedFolder> {
    let folder_names: Vec<String> = (0..100).map(|number| format!("d{number:03}/")).collect();
    let folder_entries: Vec<(&str, u64)> = folder_names
        .iter()
        .map(|folder_name| (folder_name.as_str(), 0))
        .collect();
    let mut listed_folders = vec![make_listing("repo", &folder_entries)];
    for folder_name in &folder_names {
        listed_folders.push(make_numbered_listing(
            &format!("repo/{}", folder_name.trim_end_matches('/')),
            18,
            LEAST_BYTE_COUNT,
        ));
    }
    listed_folders
}

fn list_paths(small_files: &[SmallFile]) -> Vec<String> {
    small_files
        .iter()
        .map(|small_file| small_file.path_names.join("/"))
        .collect()
}

/// Read `path` over a fast link, and give the paths to fetch.
fn read_paths(walks: &mut SmallFileWalks, kept_entries: &KeptEntries, path: &str) -> Vec<String> {
    list_paths(&walks.note_read(kept_entries, &path_names(path), false))
}

const NO_PATHS: [&str; 0] = [];

#[test]
fn one_small_file_of_a_folder_starts_nothing_however_often_it_is_read() {
    let kept_entries = keep_listings(&[make_listing("src", &[("a", 1), ("b", 1)])]);
    let mut walks = SmallFileWalks::default();
    for _ in 0..3 {
        assert_eq!(read_paths(&mut walks, &kept_entries, "src/a"), NO_PATHS);
    }
}

#[test]
fn the_second_small_file_starts_a_window_with_the_other_small_files_of_the_folder() {
    let block_byte_count = RANGE_CACHE_BLOCK_BYTE_COUNT;
    let kept_entries = keep_listings(&[
        make_listing(
            "src",
            &[
                ("a", 1),
                ("b", 1),
                ("c", 1),
                ("d", block_byte_count),
                ("._d", 1),
                ("empty", 0),
                ("large", block_byte_count + 1),
                ("sub/", 0),
                ("z", 1),
            ],
        ),
        make_listing("src/sub", &[("in_sub", 1)]),
    ]);
    let mut walks = SmallFileWalks::default();
    assert_eq!(read_paths(&mut walks, &kept_entries, "src/a"), NO_PATHS);
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "src/c"),
        ["src/d", "src/z", "src/._d", "src/b"]
    );
}

#[test]
fn the_first_window_holds_one_call_of_files_and_the_next_one_goes_on_after_it() {
    let kept_entries = keep_listings(&[make_numbered_listing("big", 20_000, 10)]);
    let file_names = list_numbered_names(20_000);
    let mut walks = SmallFileWalks::default();
    let read_file = |walks: &mut SmallFileWalks, file_index: usize| {
        read_paths(
            walks,
            &kept_entries,
            &format!("big/{}", file_names[file_index]),
        )
    };
    let expected_paths = |file_range: std::ops::Range<usize>| -> Vec<String> {
        file_names[file_range]
            .iter()
            .map(|file_name| format!("big/{file_name}"))
            .collect()
    };
    assert_eq!(read_file(&mut walks, 0), NO_PATHS);
    assert_eq!(read_file(&mut walks, 1), expected_paths(2..514));
    let mut fetched_ranges = Vec::new();
    for file_index in 2..14_000 {
        let fetched_paths = read_file(&mut walks, file_index);
        if let (Some(first_path), Some(last_path)) = (fetched_paths.first(), fetched_paths.last()) {
            let first_index = expected_paths(0..20_000)
                .binary_search(first_path)
                .expect("the path is of the folder");
            assert_eq!(
                last_path,
                &expected_paths(0..20_000)[first_index + fetched_paths.len() - 1]
            );
            fetched_ranges.push((file_index, first_index, fetched_paths.len()));
        }
    }
    // Each window doubles up to 16 MiB, 4096 files of 4 KiB, and is asked for
    // at the read that makes half of the one before it read.
    assert_eq!(
        fetched_ranges,
        [
            (257, 514, 1024),
            (1025, 1538, 2048),
            (2561, 3586, 4096),
            (5633, 7682, 4096),
            (9729, 11778, 4096),
            (13825, 15874, 4096),
        ]
    );
}

#[test]
fn a_walk_goes_on_with_the_subfolders_and_stays_inside_the_folder_of_its_files() {
    let kept_entries = keep_listings(&[
        make_listing("work", &[("next/", 0), ("proj/", 0), ("zoo/", 0)]),
        make_listing(
            "work/proj",
            &[("a", 1), ("b", 1), ("c", 1), ("lib/", 0), ("src/", 0)],
        ),
        make_listing("work/proj/lib", &[("l", 1)]),
        make_listing("work/proj/src", &[("deep/", 0), ("s", 1)]),
        make_listing("work/proj/src/deep", &[("d", 1)]),
        make_listing("work/zoo", &[("z", 1)]),
        make_listing("work/next", &[("n", 1)]),
    ]);
    let mut walks = SmallFileWalks::default();
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "work/proj/a"),
        NO_PATHS
    );
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "work/proj/b"),
        ["work/proj/c"]
    );
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "work/proj/c"),
        ["work/proj/lib/l", "work/proj/src/s", "work/proj/src/deep/d"]
    );
    for path in ["work/proj/lib/l", "work/proj/src/s", "work/proj/src/deep/d"] {
        assert_eq!(read_paths(&mut walks, &kept_entries, path), NO_PATHS);
    }
}

#[test]
fn the_first_file_after_the_folder_takes_the_walk_along_and_another_file_does_not() {
    let kept_entries = keep_listings(&[
        make_listing("repo", &[("d1/", 0), ("d2/", 0), ("d3/", 0)]),
        make_listing("repo/d1", &[("a", 1), ("b", 1), ("c", 1)]),
        make_listing("repo/d2", &[("a", 1), ("b", 1)]),
        make_listing("repo/d3", &[("a", 1)]),
    ]);
    let start_and_read_window = || {
        let mut walks = SmallFileWalks::default();
        read_paths(&mut walks, &kept_entries, "repo/d1/a");
        read_paths(&mut walks, &kept_entries, "repo/d1/b");
        walks
    };

    let mut unread_walks = start_and_read_window();
    assert_eq!(
        read_paths(&mut unread_walks, &kept_entries, "repo/d2/a"),
        NO_PATHS
    );

    let mut walks = start_and_read_window();
    assert_eq!(read_paths(&mut walks, &kept_entries, "repo/d1/c"), NO_PATHS);
    assert_eq!(read_paths(&mut walks, &kept_entries, "repo/d3/a"), NO_PATHS);
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "repo/d2/a"),
        ["repo/d2/b", "repo/d3/a"]
    );
}

#[test]
fn a_file_two_folders_above_the_walk_does_not_take_it_along() {
    let kept_entries = keep_listings(&[
        make_listing("all", &[("work/", 0), ("zoo/", 0)]),
        make_listing("all/work", &[("proj/", 0)]),
        make_listing("all/work/proj", &[("a", 1), ("b", 1)]),
        make_listing("all/zoo", &[("a", 1), ("b", 1)]),
    ]);
    let mut walks = SmallFileWalks::default();
    for path in ["all/work/proj/a", "all/work/proj/b", "all/zoo/a"] {
        assert_eq!(read_paths(&mut walks, &kept_entries, path), NO_PATHS);
    }
}

#[test]
fn a_walk_with_no_file_left_is_searched_once() {
    let kept_entries = keep_listings(&[make_listing(
        "src",
        &[("a", 1), ("b", 1), ("c", 1), ("d", 1)],
    )]);
    let mut walks = SmallFileWalks::default();
    for path in ["src/a", "src/b", "src/c"] {
        read_paths(&mut walks, &kept_entries, path);
    }
    assert!(walks.walks[0].is_search_empty);
}

#[test]
fn an_app_that_stops_after_three_files_gets_no_second_window() {
    let kept_entries = keep_listings(&[make_numbered_listing("src", 1000, LEAST_BYTE_COUNT)]);
    let mut walks = SmallFileWalks::default();
    let fetched_counts: Vec<usize> = ["src/00000.txt", "src/00001.txt", "src/00002.txt"]
        .into_iter()
        .map(|path| read_paths(&mut walks, &kept_entries, path).len())
        .collect();
    assert_eq!(fetched_counts, [0, 512, 0]);
}

#[test]
fn a_slow_link_halves_the_window_down_to_one_block() {
    let kept_entries = keep_listings(&[make_numbered_listing("big", 3000, LEAST_BYTE_COUNT)]);
    let mut walks = SmallFileWalks::default();
    let mut window_file_counts = Vec::new();
    for file_name in list_numbered_names(1000) {
        let fetched_paths = list_paths(&walks.note_read(
            &kept_entries,
            &path_names(&format!("big/{file_name}")),
            true,
        ));
        if !fetched_paths.is_empty() {
            window_file_counts.push(fetched_paths.len());
        }
    }
    assert_eq!(window_file_counts[..5], [512, 256, 128, 64, 64]);
}

#[test]
fn a_folder_with_no_listing_counts_as_empty_and_the_walk_goes_on_once_it_is_listed() {
    let mut listed_folders = vec![
        make_listing("repo", &[("d1/", 0), ("d2/", 0), ("d3/", 0), ("d4/", 0)]),
        make_listing("repo/d1", &[("a", 1), ("b", 1)]),
        make_listing("repo/d2", &[("a", 1), ("b", 1)]),
        make_listing("repo/d4", &[("a", 1)]),
    ];
    let kept_entries = keep_listings(&listed_folders);
    let mut walks = SmallFileWalks::default();
    read_paths(&mut walks, &kept_entries, "repo/d1/a");
    read_paths(&mut walks, &kept_entries, "repo/d1/b");
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "repo/d2/a"),
        ["repo/d2/b", "repo/d4/a"]
    );

    let mut walks = SmallFileWalks::default();
    let kept_entries = keep_listings(&listed_folders[..3]);
    read_paths(&mut walks, &kept_entries, "repo/d1/a");
    read_paths(&mut walks, &kept_entries, "repo/d1/b");
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "repo/d2/a"),
        ["repo/d2/b"]
    );
    assert_eq!(read_paths(&mut walks, &kept_entries, "repo/d2/b"), NO_PATHS);
    listed_folders.push(make_listing("repo/d3", &[("a", 1), ("b", 1)]));
    let kept_entries = keep_listings(&listed_folders);
    assert_eq!(
        read_paths(&mut walks, &kept_entries, "repo/d3/a"),
        ["repo/d3/b", "repo/d4/a"]
    );
}

#[test]
fn two_apps_that_read_one_folder_side_by_side_share_one_walk() {
    let kept_entries = keep_listings(&[make_numbered_listing("src", 4000, LEAST_BYTE_COUNT)]);
    let mut walks = SmallFileWalks::default();
    let mut fetched_paths = Vec::new();
    for file_name in list_numbered_names(1500) {
        for _ in 0..2 {
            fetched_paths.extend(read_paths(
                &mut walks,
                &kept_entries,
                &format!("src/{file_name}"),
            ));
        }
    }
    let expected_paths: Vec<String> = list_numbered_names(3586)[2..]
        .iter()
        .map(|file_name| format!("src/{file_name}"))
        .collect();
    assert_eq!(fetched_paths, expected_paths);
}

#[test]
fn reads_in_no_order_start_one_walk_and_reads_in_order_start_another_one() {
    let kept_entries = keep_listings(&[make_numbered_listing("big", 9000, LEAST_BYTE_COUNT)]);
    let mut walks = SmallFileWalks::default();
    let mut fetched_counts = Vec::new();
    for file_number in [8000, 5000, 100, 3000, 1000, 1001] {
        fetched_counts.push(
            read_paths(
                &mut walks,
                &kept_entries,
                &format!("big/{file_number:05}.txt"),
            )
            .len(),
        );
    }
    assert_eq!(fetched_counts, [0, 512, 0, 0, 0, 512]);
}

#[test]
fn the_tables_drop_the_folder_and_the_walk_read_longest_ago() {
    let folder_count = MAX_NOTED_FOLDER_COUNT + 1;
    let listed_folders: Vec<ListedFolder> = (0..folder_count)
        .map(|folder_number| {
            make_listing(
                &format!("f{folder_number}"),
                &[("a", 1), ("b", 1), ("c", 1)],
            )
        })
        .collect();
    let kept_entries = keep_listings(&listed_folders);
    let mut walks = SmallFileWalks::default();
    for folder_number in 0..folder_count {
        read_paths(&mut walks, &kept_entries, &format!("f{folder_number}/a"));
    }
    assert_eq!(walks.last_read_file_by_folder.len(), MAX_NOTED_FOLDER_COUNT);
    // The note of `f0` is gone, so its second file counts as a first one.
    assert_eq!(read_paths(&mut walks, &kept_entries, "f0/b"), NO_PATHS);
    for folder_number in 2..2 + MAX_FOLLOWED_WALK_COUNT + 1 {
        assert_eq!(
            read_paths(&mut walks, &kept_entries, &format!("f{folder_number}/b")),
            [format!("f{folder_number}/c")]
        );
    }
    let mut first_folders: Vec<String> = walks
        .walks
        .iter()
        .map(|walk| walk.first_folder.join("/"))
        .collect();
    first_folders.sort();
    assert_eq!(
        first_folders,
        ["f10", "f3", "f4", "f5", "f6", "f7", "f8", "f9"]
    );
}

/// How many calls for content an app makes that reads each file of the
/// repository once, by folder and by name. `list_folder` runs before the app
/// reads the files of a folder.
fn count_content_calls(
    kept_entries: &mut KeptEntries,
    mut list_folder: impl FnMut(&mut KeptEntries, usize),
) -> usize {
    let mut walks = SmallFileWalks::default();
    let mut held_paths = HashSet::new();
    let mut call_count = 0;
    for folder_number in 0..100 {
        list_folder(kept_entries, folder_number);
        for file_name in list_numbered_names(18) {
            let path = path_names(&format!("repo/d{folder_number:03}/{file_name}"));
            let window_files = walks.note_read(kept_entries, &path, false);
            if held_paths.insert(path) {
                call_count += 1;
            }
            // One call carries at most 512 files of 4 KiB.
            call_count += window_files.len().div_ceil(512);
            for small_file in window_files {
                assert!(held_paths.insert(small_file.path_names));
            }
        }
    }
    assert_eq!(held_paths.len(), 1800);
    call_count
}

// Three files that the app reads alone: the first two, and the first of the
// second folder. Then the windows: 16 files, 128, 256, 512, and 885 in 2 calls.
#[test]
fn eighteen_hundred_files_in_a_hundred_listed_folders_need_nine_content_calls() {
    let mut kept_entries = keep_listings(&make_repository_listings());
    assert_eq!(count_content_calls(&mut kept_entries, |_, _| {}), 9);
}

// The app reads the first file of the second, third and fourth folder alone. The
// windows after them hold 17, 17, 512, and 1 218 files in 3 calls.
#[test]
fn an_app_that_lists_folders_as_it_goes_needs_twelve_content_calls() {
    let listed_folders = make_repository_listings();
    let mut kept_entries = keep_listings(&listed_folders[..1]);
    let call_count = count_content_calls(&mut kept_entries, |kept_entries, folder_number| {
        // The third folder brings the listing of every folder.
        let new_listings = match folder_number {
            0..=2 => &listed_folders[folder_number + 1..folder_number + 2],
            3 => &listed_folders[..],
            _ => return,
        };
        let started = kept_entries.read_stamp();
        kept_entries.store_listing_answer(new_listings, 1, started);
    });
    assert_eq!(call_count, 12);
}
