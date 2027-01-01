//! Tests for the range cache: the byte cap, trailer checks, failed
//! writes, reopen, and eviction order.

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;

use super::*;

const ONE_MIB_BYTE_COUNT: u64 = 1024 * 1024;

struct TestRangeCache {
    _folder: tempfile::TempDir,
    cache_folder_path: PathBuf,
    cache: RangeCache,
}

fn open_test_cache(maximum_byte_count: u64) -> TestRangeCache {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let cache_folder_path = folder.path().join("cache");
    let cache = RangeCache::open(&cache_folder_path, maximum_byte_count).expect("the cache opens");
    TestRangeCache {
        _folder: folder,
        cache_folder_path,
        cache,
    }
}

fn block_bytes(block_seed: u8, byte_count: usize) -> Vec<u8> {
    vec![block_seed; byte_count]
}

fn index_byte_total(cache: &RangeCache) -> u64 {
    cache
        .index
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .byte_count_on_disk
}

fn file_names_in(cache_folder_path: &Path) -> Vec<String> {
    let mut file_names: Vec<String> = fs::read_dir(cache_folder_path)
        .expect("the cache folder reads")
        .map(|folder_entry| {
            folder_entry
                .expect("the folder entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    file_names.sort();
    file_names
}

#[test]
fn cache_bytes_on_disk_never_pass_limit_while_reading_3_mib_through_1_mib_cache() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    for block_index in 0..12u64 {
        test_cache
            .cache
            .put_block(
                &["file.bin".to_string()],
                "v1",
                block_index,
                &block_bytes(0x61, 256 * 1024),
                None,
                || 0,
                |_, _| false,
            )
            .expect("the block stores");
        assert!(index_byte_total(&test_cache.cache) <= ONE_MIB_BYTE_COUNT);
        let folder_byte_total: u64 = file_names_in(&test_cache.cache_folder_path)
            .iter()
            .map(|file_name| {
                fs::metadata(test_cache.cache_folder_path.join(file_name))
                    .expect("the metadata reads")
                    .len()
            })
            .sum();
        assert!(folder_byte_total <= ONE_MIB_BYTE_COUNT);
    }
    // The newest three blocks stand; the oldest read back as misses.
    assert_eq!(
        test_cache
            .cache
            .read_block(&["file.bin".to_string()], "v1", 0, 256 * 1024),
        None
    );
    assert_eq!(
        test_cache
            .cache
            .read_block(&["file.bin".to_string()], "v1", 11, 256 * 1024),
        Some(block_bytes(0x61, 256 * 1024))
    );
}

#[test]
fn block_with_wrong_trailer_is_a_miss_and_file_is_deleted() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    test_cache
        .cache
        .put_block(
            &["a.txt".to_string()],
            "v1",
            0,
            &block_bytes(0x62, 16),
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    let file_names = file_names_in(&test_cache.cache_folder_path);
    assert_eq!(file_names.len(), 1);
    fs::write(
        test_cache.cache_folder_path.join(&file_names[0]),
        b"garbage bytes",
    )
    .expect("the corrupt file writes");
    assert_eq!(
        test_cache
            .cache
            .read_block(&["a.txt".to_string()], "v1", 0, 16),
        None
    );
    assert_eq!(
        file_names_in(&test_cache.cache_folder_path),
        Vec::<String>::new()
    );
}

#[test]
fn block_with_cut_length_is_a_miss_and_file_is_deleted() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    test_cache
        .cache
        .put_block(
            &["a.txt".to_string()],
            "v1",
            0,
            &block_bytes(0x63, 256 * 1024),
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    let file_names = file_names_in(&test_cache.cache_folder_path);
    assert_eq!(file_names.len(), 1);
    let block_file_path = test_cache.cache_folder_path.join(&file_names[0]);
    let block_file = fs::OpenOptions::new()
        .write(true)
        .open(&block_file_path)
        .expect("the block file opens");
    block_file.set_len(100).expect("the file truncates");
    drop(block_file);
    assert_eq!(
        test_cache
            .cache
            .read_block(&["a.txt".to_string()], "v1", 0, 256 * 1024),
        None
    );
    assert_eq!(
        file_names_in(&test_cache.cache_folder_path),
        Vec::<String>::new()
    );
}

#[test]
fn block_stored_under_one_version_misses_under_another_version() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    test_cache
        .cache
        .put_block(
            &["a.txt".to_string()],
            "v1",
            0,
            &block_bytes(0x64, 8),
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    assert_eq!(
        test_cache
            .cache
            .read_block(&["a.txt".to_string()], "v2", 0, 8),
        None
    );
    assert_eq!(
        test_cache
            .cache
            .read_block(&["a.txt".to_string()], "v1", 0, 8),
        Some(block_bytes(0x64, 8))
    );
}

#[test]
fn block_read_with_wrong_expected_length_is_a_miss_and_file_is_deleted() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    test_cache
        .cache
        .put_block(
            &["a.txt".to_string()],
            "v1",
            0,
            &block_bytes(0x65, 100),
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    assert_eq!(
        test_cache
            .cache
            .read_block(&["a.txt".to_string()], "v1", 0, 200),
        None
    );
    assert_eq!(
        file_names_in(&test_cache.cache_folder_path),
        Vec::<String>::new()
    );
}

#[test]
fn least_recently_read_block_leaves_first() {
    let test_cache = open_test_cache(513 * 1024);
    let path_names = vec!["a.txt".to_string()];
    test_cache
        .cache
        .put_block(
            &path_names,
            "v1",
            0,
            &block_bytes(0x66, 256 * 1024),
            None,
            || 0,
            |_, _| false,
        )
        .expect("block zero stores");
    test_cache
        .cache
        .put_block(
            &path_names,
            "v1",
            1,
            &block_bytes(0x67, 256 * 1024),
            None,
            || 0,
            |_, _| false,
        )
        .expect("block one stores");
    // Read block zero: block one is now the longest-unused.
    assert_eq!(
        test_cache
            .cache
            .read_block(&path_names, "v1", 0, 256 * 1024),
        Some(block_bytes(0x66, 256 * 1024))
    );
    test_cache
        .cache
        .put_block(
            &path_names,
            "v1",
            2,
            &block_bytes(0x68, 256 * 1024),
            None,
            || 0,
            |_, _| false,
        )
        .expect("block two stores");
    assert_eq!(
        test_cache
            .cache
            .read_block(&path_names, "v1", 1, 256 * 1024),
        None
    );
    assert_eq!(
        test_cache
            .cache
            .read_block(&path_names, "v1", 0, 256 * 1024),
        Some(block_bytes(0x66, 256 * 1024))
    );
    assert_eq!(
        test_cache
            .cache
            .read_block(&path_names, "v1", 2, 256 * 1024),
        Some(block_bytes(0x68, 256 * 1024))
    );
}

#[test]
fn reopened_cache_finds_blocks_by_path_and_version() {
    let folder = tempfile::tempdir().expect("the temp folder makes");
    let cache_folder_path = folder.path().join("cache");
    {
        let cache =
            RangeCache::open(&cache_folder_path, ONE_MIB_BYTE_COUNT).expect("the cache opens");
        cache
            .put_block(
                &["dir/a.txt".to_string()],
                "v7",
                3,
                &block_bytes(0x69, 32),
                None,
                || 0,
                |_, _| false,
            )
            .expect("the block stores");
    }
    let reopened_cache =
        RangeCache::open(&cache_folder_path, ONE_MIB_BYTE_COUNT).expect("the cache reopens");
    assert_eq!(
        reopened_cache.read_block(&["dir/a.txt".to_string()], "v7", 3, 32),
        Some(block_bytes(0x69, 32))
    );
    assert_eq!(index_byte_total(&reopened_cache), MIN_BLOCK_COST_BYTES);
}

#[cfg(unix)]
#[test]
fn cache_write_fails_in_read_only_folder_and_leaves_no_block() {
    use std::os::unix::fs::PermissionsExt;

    let folder = tempfile::tempdir().expect("the temp folder makes");
    let cache_folder_path = folder.path().join("cache");
    let cache = RangeCache::open(&cache_folder_path, ONE_MIB_BYTE_COUNT).expect("the cache opens");
    fs::set_permissions(&cache_folder_path, fs::Permissions::from_mode(0o555))
        .expect("the folder turns read-only");
    let put_result = cache.put_block(
        &["a.txt".to_string()],
        "v1",
        0,
        &block_bytes(0x6c, 8),
        None,
        || 0,
        |_, _| false,
    );
    fs::set_permissions(&cache_folder_path, fs::Permissions::from_mode(0o755))
        .expect("the folder turns writable");
    assert!(put_result.is_err());
    assert_eq!(index_byte_total(&cache), 0);
    assert_eq!(file_names_in(&cache_folder_path), Vec::<String>::new());
    assert_eq!(cache.read_block(&["a.txt".to_string()], "v1", 0, 8), None);
}

#[test]
fn concurrent_puts_never_pass_the_byte_limit() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = std::sync::Arc::new(test_cache.cache);
    let mut put_threads = Vec::new();
    for thread_index in 0..8u64 {
        let cache = std::sync::Arc::clone(&cache);
        put_threads.push(std::thread::spawn(move || {
            for block_offset in 0..4u64 {
                let block_index = thread_index * 4 + block_offset;
                cache
                    .put_block(
                        &["shared.bin".to_string()],
                        "v1",
                        block_index,
                        &block_bytes(0x70, 256 * 1024),
                        None,
                        || 0,
                        |_, _| false,
                    )
                    .expect("the block stores");
            }
        }));
    }
    for put_thread in put_threads {
        put_thread.join().expect("the put thread ends");
    }
    let indexed_byte_count = index_byte_total(&cache);
    assert!(
        indexed_byte_count <= ONE_MIB_BYTE_COUNT,
        "indexed bytes are {indexed_byte_count}"
    );
    let file_names = file_names_in(&test_cache.cache_folder_path);
    assert_eq!(file_names.len(), 3);
    let on_disk_byte_count: u64 = file_names
        .iter()
        .map(|file_name| {
            fs::metadata(test_cache.cache_folder_path.join(file_name))
                .expect("the metadata reads")
                .len()
        })
        .sum();
    assert_eq!(on_disk_byte_count, indexed_byte_count);
}

#[test]
fn recovery_drops_partial_duplicate_and_oversized_trailers() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let path = &test_cache.cache_folder_path;
    test_cache
        .cache
        .put_block(&[], "v1", 0, b"abc", None, || 0, |_, _| false)
        .unwrap();
    let file = path.join(&file_names_in(path)[0]);
    fs::copy(&file, path.join("other.bin")).unwrap();
    let file_bytes = fs::read(&file).unwrap();
    fs::write(path.join("cut.bin"), &file_bytes[..file_bytes.len() - 1]).unwrap();
    fs::write(path.join("broken.bin"), u32::MAX.to_be_bytes()).unwrap();
    let recovered = RangeCache::open(path, ONE_MIB_BYTE_COUNT).unwrap();
    assert_eq!(recovered.read_block(&[], "v1", 0, 3), Some(b"abc".to_vec()));
    assert_eq!(index_byte_total(&recovered), MIN_BLOCK_COST_BYTES);
    assert_eq!(file_names_in(path).len(), 1);
}

#[test]
fn tiny_files_consume_space() {
    let test_cache = open_test_cache(2 * MIN_BLOCK_COST_BYTES);
    let cache = &test_cache.cache;
    for name in ["old", "a", "ab"] {
        cache
            .put_block(
                &[name.into(), "file".into()],
                "v1",
                0,
                b"x",
                None,
                || 0,
                |_, _| false,
            )
            .unwrap();
    }
    assert_eq!(index_byte_total(cache), 2 * MIN_BLOCK_COST_BYTES);
    assert_eq!(
        cache.read_block(&["old".into(), "file".into()], "v1", 0, 1),
        None
    );
    assert_eq!(
        cache.read_block(&["a".into(), "file".into()], "v1", 0, 1),
        Some(b"x".to_vec())
    );
    assert_eq!(
        cache.read_block(&["ab".into(), "file".into()], "v1", 0, 1),
        Some(b"x".to_vec())
    );
}

#[test]
fn block_indexes_list_one_version_of_one_file_and_a_removed_block_leaves_its_folder() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let path_names = ["file.bin".to_string()];
    for (file_name, file_version, block_index) in [
        ("file.bin", "v1", 0),
        ("file.bin", "v1", 7),
        ("file.bin", "v2", 1),
        ("other.bin", "v1", 2),
    ] {
        cache
            .put_block(
                &[file_name.to_string()],
                file_version,
                block_index,
                &block_bytes(0x61, 4),
                None,
                || 0,
                |_, _| false,
            )
            .expect("the block stores");
    }
    let list_sorted_block_indexes = || {
        let mut block_indexes = cache.list_block_indexes(&path_names, "v1");
        block_indexes.sort_unstable();
        block_indexes
    };
    assert_eq!(list_sorted_block_indexes(), [0, 7]);

    cache.remove_block(&path_names, "v1", 7);
    cache.remove_block(&path_names, "v1", 7);

    assert_eq!(list_sorted_block_indexes(), [0]);
    assert_eq!(cache.read_block(&path_names, "v1", 7, 4), None);
    assert_eq!(cache.list_block_indexes(&path_names, "v2"), [1]);
    assert_eq!(file_names_in(&test_cache.cache_folder_path).len(), 3);
}

#[test]
fn a_full_cache_evicts_no_block_of_an_edit_and_stores_nothing_once_only_such_blocks_stand() {
    const BLOCK_BYTE_COUNT: usize = 256 * 1024;
    let test_cache = open_test_cache(513 * 1024);
    let cache = &test_cache.cache;
    let edited_file = ["edited.bin".to_string()];
    let other_file = ["other.bin".to_string()];
    let is_edit_base = |path_names: &[String], file_version: &str| {
        path_names == edited_file && file_version == "v1"
    };
    let put_test_block = |path_names: &[String], file_version: &str, block_index: u64| {
        cache
            .put_block(
                path_names,
                file_version,
                block_index,
                &block_bytes(0x61, BLOCK_BYTE_COUNT),
                None,
                || 0,
                is_edit_base,
            )
            .expect("the block stores");
    };
    let has_test_block = |path_names: &[String], file_version: &str, block_index: u64| {
        cache
            .read_block(
                path_names,
                file_version,
                block_index,
                BLOCK_BYTE_COUNT as u64,
            )
            .is_some()
    };

    put_test_block(&edited_file, "v1", 0);
    put_test_block(&other_file, "v1", 0);
    put_test_block(&edited_file, "v2", 0);
    assert!(has_test_block(&edited_file, "v1", 0));
    assert!(!has_test_block(&other_file, "v1", 0));
    assert!(has_test_block(&edited_file, "v2", 0));

    put_test_block(&edited_file, "v1", 1);
    put_test_block(&other_file, "v1", 1);
    assert!(has_test_block(&edited_file, "v1", 0));
    assert!(has_test_block(&edited_file, "v1", 1));
    assert!(!has_test_block(&edited_file, "v2", 0));
    assert!(!has_test_block(&other_file, "v1", 1));
    assert_eq!(file_names_in(&test_cache.cache_folder_path).len(), 2);
}

#[test]
fn removing_the_blocks_without_an_edit_leaves_the_file_of_each_other_block() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let edited_file = ["edited.txt".to_string()];
    let other_file = ["other.txt".to_string()];
    for (path_names, file_version) in [
        (&edited_file, "v1"),
        (&edited_file, "v2"),
        (&other_file, "v1"),
    ] {
        cache
            .put_block(
                path_names,
                file_version,
                0,
                b"abc",
                None,
                || 0,
                |_, _| false,
            )
            .expect("the block stores");
    }

    let has_block = cache.remove_blocks_without_edit(|path_names, file_version| {
        path_names == edited_file && file_version == "v1"
    });

    assert!(has_block);
    assert_eq!(file_names_in(&test_cache.cache_folder_path).len(), 1);
    assert_eq!(
        cache.read_block(&edited_file, "v1", 0, 3),
        Some(b"abc".to_vec())
    );
    assert_eq!(cache.read_block(&edited_file, "v2", 0, 3), None);
    assert_eq!(cache.read_block(&other_file, "v1", 0, 3), None);

    assert!(!cache.remove_blocks_without_edit(|_, _| false));
    assert_eq!(
        file_names_in(&test_cache.cache_folder_path),
        Vec::<String>::new()
    );
}

#[test]
fn a_cache_full_of_edit_blocks_checks_them_again_only_after_an_edit_base_changed() {
    const BLOCK_BYTE_COUNT: usize = 256 * 1024;
    let test_cache = open_test_cache(513 * 1024);
    let cache = &test_cache.cache;
    let edited_file = ["edited.bin".to_string()];
    let other_file = ["other.bin".to_string()];
    let base_change_count = Cell::new(0);
    let base_version = Cell::new(Some("v1"));
    let checked_block_count = Cell::new(0);
    let put_test_block = |path_names: &[String], block_index: u64| {
        cache
            .put_block(
                path_names,
                "v1",
                block_index,
                &block_bytes(0x61, BLOCK_BYTE_COUNT),
                None,
                || base_change_count.get(),
                |path_names, file_version| {
                    checked_block_count.set(checked_block_count.get() + 1);
                    path_names == edited_file && base_version.get() == Some(file_version)
                },
            )
            .expect("the block stores");
    };
    put_test_block(&edited_file, 0);
    put_test_block(&edited_file, 1);
    assert_eq!(checked_block_count.get(), 0);

    for block_index in 0..5 {
        put_test_block(&other_file, block_index);
    }
    assert_eq!(checked_block_count.get(), 2);
    assert!(!cache.has_block(&other_file, "v1", 4));
    assert!(cache
        .read_block(&edited_file, "v1", 0, BLOCK_BYTE_COUNT as u64)
        .is_some());

    base_version.set(None);
    base_change_count.set(1);
    put_test_block(&other_file, 0);

    assert_eq!(checked_block_count.get(), 3);
    assert!(cache.has_block(&other_file, "v1", 0));
    assert!(cache.has_block(&edited_file, "v1", 0));
    assert!(!cache.has_block(&edited_file, "v1", 1));
    assert_eq!(file_names_in(&test_cache.cache_folder_path).len(), 2);
}

#[test]
fn a_block_file_that_does_not_read_now_is_a_miss_and_its_block_stays() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let path_names = ["file.bin".to_string()];
    cache
        .put_block(&path_names, "v1", 0, b"abc", None, || 0, |_, _| false)
        .expect("the block stores");
    let block_file_name = file_names_in(&test_cache.cache_folder_path).remove(0);
    let block_file_path = test_cache.cache_folder_path.join(block_file_name);
    let moved_file_path = test_cache.cache_folder_path.join("moved");
    fs::rename(&block_file_path, &moved_file_path).expect("the block file moves");
    fs::create_dir(&block_file_path).expect("a folder takes its place");

    assert_eq!(cache.read_block(&path_names, "v1", 0, 3), None);
    assert!(cache.has_block(&path_names, "v1", 0));

    fs::remove_dir(&block_file_path).expect("the folder goes");
    fs::rename(&moved_file_path, &block_file_path).expect("the block file is back");
    assert_eq!(
        cache.read_block(&path_names, "v1", 0, 3),
        Some(b"abc".to_vec())
    );
}

/// The version `file_version` of the file `path_names`, with
/// `file_length_bytes` bytes.
fn build_file_version<'a>(
    path_names: &'a [String],
    file_version: &'a str,
    file_length_bytes: u64,
) -> DeskFileVersion<'a> {
    DeskFileVersion {
        path_names,
        file_version,
        file_length_bytes,
    }
}

#[test]
fn a_moved_block_keeps_its_file_and_its_bytes_and_stands_under_its_new_key_after_a_reopen() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let old_path_names = ["draft.txt".to_string()];
    let new_path_names = [
        "a folder with a longer name".to_string(),
        "é.txt".to_string(),
    ];
    let last_block_bytes = block_bytes(0x71, 10);
    cache
        .put_block(
            &old_path_names,
            "v1",
            1,
            &last_block_bytes,
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    let file_names = file_names_in(&test_cache.cache_folder_path);
    let file_length_bytes = RANGE_CACHE_BLOCK_BYTE_COUNT + 10;
    let move_block = |from: (&[String], &str), to: (&[String], &str)| {
        cache
            .move_block(
                &build_file_version(from.0, from.1, file_length_bytes),
                &build_file_version(to.0, to.1, file_length_bytes),
                1,
                None,
                || 0,
                |_, _| false,
            )
            .expect("the block moves");
    };

    move_block((&old_path_names, "v1"), (&new_path_names, "version 2"));
    assert_eq!(cache.read_block(&old_path_names, "v1", 1, 10), None);
    assert_eq!(
        cache.read_block(&new_path_names, "version 2", 1, 10),
        Some(last_block_bytes.clone())
    );
    move_block((&new_path_names, "version 2"), (&old_path_names, "v3"));

    assert_eq!(file_names_in(&test_cache.cache_folder_path), file_names);
    assert_eq!(index_byte_total(cache), MIN_BLOCK_COST_BYTES);
    assert_eq!(lock(&cache.index).reserved_byte_count, 0);
    let reopened_cache = RangeCache::open(&test_cache.cache_folder_path, ONE_MIB_BYTE_COUNT)
        .expect("the cache opens again");
    assert_eq!(
        reopened_cache.read_block(&old_path_names, "v3", 1, 10),
        Some(last_block_bytes)
    );
}

#[test]
fn a_moved_block_replaces_the_block_under_its_new_key() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let saved_file = ["notes.txt.tmp".to_string()];
    let replaced_file = ["notes.txt".to_string()];
    for (path_names, block_seed) in [(&saved_file, 1), (&replaced_file, 2)] {
        cache
            .put_block(
                path_names,
                "v1",
                0,
                &block_bytes(block_seed, 8),
                None,
                || 0,
                |_, _| false,
            )
            .expect("the block stores");
    }
    cache
        .move_block(
            &build_file_version(&saved_file, "v1", 8),
            &build_file_version(&replaced_file, "v1", 8),
            0,
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block moves");

    assert_eq!(
        cache.read_block(&replaced_file, "v1", 0, 8),
        Some(block_bytes(1, 8))
    );
    assert_eq!(file_names_in(&test_cache.cache_folder_path).len(), 1);
    assert_eq!(index_byte_total(cache), MIN_BLOCK_COST_BYTES);
}

#[test]
fn a_block_whose_file_does_not_match_does_not_move_and_leaves_the_cache() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let path_names = ["file.bin".to_string()];
    cache
        .put_block(
            &path_names,
            "v1",
            0,
            &block_bytes(3, 8),
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    let move_error = cache
        .move_block(
            &build_file_version(&path_names, "v1", 9),
            &build_file_version(&path_names, "v2", 9),
            0,
            None,
            || 0,
            |_, _| false,
        )
        .expect_err("the file holds 8 bytes, not 9");

    assert_eq!(
        move_error.to_string(),
        "the block file does not match its key"
    );
    assert_eq!(
        file_names_in(&test_cache.cache_folder_path),
        Vec::<String>::new()
    );
    assert_eq!(index_byte_total(cache), 0);
    assert_eq!(lock(&cache.index).reserved_byte_count, 0);
}

#[test]
fn a_read_of_a_block_that_moved_meanwhile_leaves_the_moved_block() {
    let test_cache = open_test_cache(ONE_MIB_BYTE_COUNT);
    let cache = &test_cache.cache;
    let path_names = ["file.bin".to_string()];
    cache
        .put_block(
            &path_names,
            "v1",
            0,
            &block_bytes(3, 8),
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block stores");
    let block_file_name = file_names_in(&test_cache.cache_folder_path).remove(0);
    cache
        .move_block(
            &build_file_version(&path_names, "v1", 8),
            &build_file_version(&path_names, "v2", 8),
            0,
            None,
            || 0,
            |_, _| false,
        )
        .expect("the block moves");

    let old_block_key = CacheBlockKey {
        path_names: path_names.to_vec(),
        file_version: "v1".to_string(),
        block_index: 0,
    };
    cache.delete_unreadable_block(&old_block_key, &block_file_name);

    assert_eq!(
        cache.read_block(&path_names, "v2", 0, 8),
        Some(block_bytes(3, 8))
    );
}
