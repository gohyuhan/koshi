//! Tests for the local store of the viewer's own files.

use super::*;

#[cfg(target_os = "macos")]
#[test]
fn viewer_own_names_are_the_macos_metadata_names() {
    assert!(is_viewer_own_name(".DS_Store"));
    assert!(is_viewer_own_name(".ds_store"));
    assert!(is_viewer_own_name("._report.pdf"));
    assert!(is_viewer_own_name(".metadata_never_index"));
    assert!(!is_viewer_own_name("desktop.ini"));
    assert!(!is_viewer_own_name("Thumbs.db"));
    assert!(!is_viewer_own_name("report.pdf"));
}

#[cfg(not(target_os = "macos"))]
#[test]
fn viewer_own_names_are_empty_outside_macos() {
    for entry_name in [
        ".DS_Store",
        "._report.pdf",
        ".metadata_never_index",
        "desktop.ini",
        "Thumbs.db",
        "report.pdf",
    ] {
        assert!(!is_viewer_own_name(entry_name), "{entry_name}");
    }
}

#[test]
fn local_store_lists_every_file_path_in_path_order() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let local_store = LocalStore::open(temp_directory.path()).expect("the store opens");
    let later_path_names = vec!["b".to_string(), ".DS_Store".to_string()];
    let earlier_path_names = vec!["a".to_string(), "._notes".to_string()];
    local_store
        .create(&later_path_names, 0o644)
        .expect("the local file makes");
    local_store
        .create(&earlier_path_names, 0o644)
        .expect("the local file makes");

    assert_eq!(
        local_store.list_file_paths(),
        vec![earlier_path_names, later_path_names]
    );
}

#[test]
fn local_store_answers_no_space_past_100_mib() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let local_store = LocalStore::open(temp_directory.path()).expect("the store opens");
    let path_names = vec![".DS_Store".to_string()];
    local_store
        .create(&path_names, 0o644)
        .expect("the local file makes");
    local_store
        .write(&path_names, 0, b"seed")
        .expect("the seed writes");
    let outcome = local_store.truncate(&path_names, MAX_LOCAL_STORE_BYTE_COUNT + 1);
    assert!(matches!(outcome, Err(LocalStoreError::NoSpace)));
    let attributes = local_store
        .lookup(&path_names)
        .expect("the local file stands");
    assert_eq!(attributes.file_length_bytes, 4);
}

#[test]
fn local_store_read_write_reopen_and_clear() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = vec![".DS_Store".to_string()];
    {
        let local_store = LocalStore::open(temp_directory.path()).expect("the store opens");
        local_store
            .create(&path_names, 0o755)
            .expect("the local file makes");
        local_store
            .write(&path_names, 2, b"bc")
            .expect("the write lands");
        let mut read_bytes = Vec::new();
        local_store
            .read(&path_names, 0, 4, &mut read_bytes)
            .expect("the read lands");
        assert_eq!(read_bytes, [0, 0, b'b', b'c']);
        let attributes = local_store.lookup(&path_names).expect("the file stands");
        assert_eq!(attributes.unix_mode, 0o755);
        assert!(local_store
            .list_children(&[])
            .iter()
            .any(|local_entry| local_entry.entry_name == ".DS_Store"));
    }
    let local_store = LocalStore::open(temp_directory.path()).expect("the store reopens");
    assert_eq!(
        local_store
            .lookup(&path_names)
            .expect("the local file stands")
            .file_length_bytes,
        4
    );
    local_store.clear();
    assert!(local_store.lookup(&path_names).is_none());
}
