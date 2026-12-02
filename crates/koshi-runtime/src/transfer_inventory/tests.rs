//! Tests for the inventory of named paths: folder order, name collisions,
//! missing and nameless paths, skipped links, FIFOs and sockets, the execute
//! bit, the modification time, the component limit, and the stop flag.

use koshi_ipc::transfer::RelativePathError;

use super::*;

fn list_entry_rows(
    transfer_inventory: &TransferInventory,
) -> Vec<(String, TransferEntryKind, u64)> {
    transfer_inventory
        .list_transfer_entries()
        .iter()
        .map(|transfer_entry| {
            (
                transfer_entry.relative_path.clone(),
                transfer_entry.entry_kind,
                transfer_entry.byte_count,
            )
        })
        .collect()
}

#[test]
fn a_dropped_folder_lists_itself_before_its_contents_in_name_order() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("My Docs");
    std::fs::create_dir_all(docs_folder.join("notes")).expect("make the folders");
    std::fs::write(docs_folder.join("b.txt"), b"bb").expect("write b.txt");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");
    std::fs::write(docs_folder.join("notes").join("c.txt"), b"ccc").expect("write c.txt");
    let dropped_file = drop_root.path().join("shot.png");
    std::fs::write(&dropped_file, b"png!").expect("write shot.png");

    let transfer_inventory = build_transfer_inventory(
        &[docs_folder, dropped_file],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed");

    assert_eq!(
        list_entry_rows(&transfer_inventory),
        vec![
            ("My Docs".to_string(), TransferEntryKind::Folder, 0),
            ("My Docs/a.txt".to_string(), TransferEntryKind::File, 1),
            ("My Docs/b.txt".to_string(), TransferEntryKind::File, 2),
            ("My Docs/notes".to_string(), TransferEntryKind::Folder, 0),
            (
                "My Docs/notes/c.txt".to_string(),
                TransferEntryKind::File,
                3
            ),
            ("shot.png".to_string(), TransferEntryKind::File, 4),
        ]
    );
    assert_eq!(transfer_inventory.get_total_byte_count(), 10);
    assert_eq!(transfer_inventory.get_skipped_entry_count(), 0);
}

#[test]
fn the_walk_records_a_step_for_each_named_path_and_each_folder_entry_read_and_walked() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir(&docs_folder).expect("make docs");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");
    std::fs::write(docs_folder.join("b.txt"), b"b").expect("write b.txt");
    let work_progress = WorkProgress::default();

    build_transfer_inventory(&[docs_folder], &AtomicBool::new(false), &work_progress)
        .expect("the inventory");

    assert_eq!(work_progress.get_finished_step_count(), 5);
}

#[test]
fn two_dropped_files_with_one_name_take_the_next_free_name() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    std::fs::create_dir_all(drop_root.path().join("a")).expect("make a");
    std::fs::create_dir_all(drop_root.path().join("b")).expect("make b");
    let first_path = drop_root.path().join("a").join("x.png");
    let second_path = drop_root.path().join("b").join("X.png");
    std::fs::write(&first_path, b"1").expect("write the first");
    std::fs::write(&second_path, b"2").expect("write the second");

    let transfer_inventory = build_transfer_inventory(
        &[first_path, second_path],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed");

    assert_eq!(
        list_entry_rows(&transfer_inventory),
        vec![
            ("x.png".to_string(), TransferEntryKind::File, 1),
            ("X (2).png".to_string(), TransferEntryKind::File, 1),
        ]
    );
}

#[test]
fn a_dropped_path_that_is_missing_or_names_no_file_is_refused() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let missing_path = drop_root.path().join("missing.png");

    let missing_refusal = build_transfer_inventory(
        std::slice::from_ref(&missing_path),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect_err("a missing path is refused");
    let TransferInventoryError::Unreadable { local_path, .. } = missing_refusal else {
        panic!("expected an unreadable path, got {missing_refusal:?}");
    };
    assert_eq!(local_path, missing_path.display().to_string());

    let root_path = drop_root
        .path()
        .ancestors()
        .last()
        .expect("a path has a root")
        .to_path_buf();
    assert_eq!(
        build_transfer_inventory(
            std::slice::from_ref(&root_path),
            &AtomicBool::new(false),
            &WorkProgress::default()
        )
        .expect_err("a root has no name"),
        TransferInventoryError::NoName {
            local_path: root_path.display().to_string(),
        }
    );
}

#[cfg(unix)]
#[test]
fn a_link_a_fifo_and_a_socket_inside_a_dropped_folder_are_skipped_and_counted() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir(&docs_folder).expect("make docs");
    std::fs::write(docs_folder.join("kept.txt"), b"k").expect("write kept.txt");
    std::os::unix::fs::symlink("/etc/hosts", docs_folder.join("link")).expect("make the link");
    let fifo_path = std::ffi::CString::new(
        docs_folder
            .join("fifo")
            .to_str()
            .expect("the path is UTF-8"),
    )
    .expect("the path holds no NUL");
    // SAFETY: `fifo_path` is a NUL-terminated path that lives across the call.
    assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
    let _socket_listener =
        std::os::unix::net::UnixListener::bind(docs_folder.join("sock")).expect("make the socket");

    let transfer_inventory = build_transfer_inventory(
        &[docs_folder],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed");

    assert_eq!(
        list_entry_rows(&transfer_inventory),
        vec![
            ("docs".to_string(), TransferEntryKind::Folder, 0),
            ("docs/kept.txt".to_string(), TransferEntryKind::File, 1),
        ]
    );
    assert_eq!(transfer_inventory.get_skipped_entry_count(), 3);
}

#[cfg(unix)]
#[test]
fn a_dropped_fifo_is_refused_as_neither_a_file_nor_a_folder() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let fifo_path = drop_root.path().join("fifo");
    let fifo_text = std::ffi::CString::new(fifo_path.to_str().expect("the path is UTF-8"))
        .expect("the path holds no NUL");
    // SAFETY: `fifo_text` is a NUL-terminated path that lives across the call.
    assert_eq!(unsafe { libc::mkfifo(fifo_text.as_ptr(), 0o600) }, 0);

    assert_eq!(
        build_transfer_inventory(
            std::slice::from_ref(&fifo_path),
            &AtomicBool::new(false),
            &WorkProgress::default()
        )
        .expect_err("a FIFO is refused"),
        TransferInventoryError::NotFileOrFolder {
            local_path: fifo_path.display().to_string(),
        }
    );
}

#[cfg(unix)]
#[test]
fn a_dropped_file_keeps_its_owner_execute_bit_and_its_modification_time() {
    use std::os::unix::fs::PermissionsExt;

    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let script_path = drop_root.path().join("run.sh");
    std::fs::write(&script_path, b"#!/bin/sh\n").expect("write run.sh");
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))
        .expect("make it executable");
    let modified_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_123);
    File::options()
        .write(true)
        .open(&script_path)
        .expect("open run.sh")
        .set_modified(modified_at)
        .expect("set its modification time");

    let transfer_inventory = build_transfer_inventory(
        &[script_path],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the drop is listed");

    let transfer_entry = &transfer_inventory.list_transfer_entries()[0];
    assert!(transfer_entry.is_owner_executable);
    assert_eq!(transfer_entry.modified_unix_ms, Some(1_700_000_000_123));
}

#[test]
fn a_folder_nested_past_the_component_limit_is_refused_naming_its_path() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let mut deepest_folder = drop_root.path().join("d");
    for _ in 0..MAX_RELATIVE_PATH_COMPONENT_COUNT {
        deepest_folder.push("d");
    }
    std::fs::create_dir_all(&deepest_folder).expect("make the nested folders");

    let refusal = build_transfer_inventory(
        &[drop_root.path().join("d")],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect_err("a path of 65 components is refused");

    assert_eq!(
        refusal,
        TransferInventoryError::PathRefused {
            relative_path: vec!["d"; MAX_RELATIVE_PATH_COMPONENT_COUNT + 1].join("/"),
            path_error: RelativePathError::TooManyComponents,
        }
    );
}

#[test]
fn a_set_stop_flag_stops_the_walk_before_a_named_path_and_before_an_entry_inside_a_folder() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir_all(&docs_folder).expect("make the folder");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");
    let should_stop = AtomicBool::new(true);
    let mut folder_inventory = TransferInventory {
        transfer_entries: Vec::new(),
        entry_sources: Vec::new(),
        total_byte_count: 0,
        skipped_entry_count: 0,
        list_byte_count: 1,
    };

    let named_path_refusal = build_transfer_inventory(
        &[docs_folder.join("a.txt")],
        &should_stop,
        &WorkProgress::default(),
    )
    .expect_err("the stop flag is set");
    let folder_result = add_folder_contents(
        &mut folder_inventory,
        &docs_folder,
        "docs",
        1,
        &should_stop,
        &WorkProgress::default(),
    );

    assert_eq!(named_path_refusal, TransferInventoryError::Stopped);
    assert_eq!(folder_result, Err(TransferInventoryError::Stopped));
    assert_eq!(list_entry_rows(&folder_inventory), Vec::new());
}

#[test]
fn a_folder_read_past_the_entry_limit_stops_before_it_adds_an_entry() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir_all(&docs_folder).expect("make the folder");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");
    let build_nearly_full_inventory = || TransferInventory {
        transfer_entries: (0..MAX_TRANSFER_ENTRY_COUNT - 1)
            .map(|entry_index| TransferEntry {
                relative_path: format!("f{entry_index}"),
                entry_kind: TransferEntryKind::Folder,
                byte_count: 0,
                is_owner_executable: false,
                modified_unix_ms: None,
            })
            .collect(),
        entry_sources: (0..MAX_TRANSFER_ENTRY_COUNT - 1)
            .map(|_| EntrySource::Folder)
            .collect(),
        total_byte_count: 0,
        skipped_entry_count: 0,
        list_byte_count: 1,
    };
    let mut one_free_inventory = build_nearly_full_inventory();

    let one_file_result = add_folder_contents(
        &mut one_free_inventory,
        &docs_folder,
        "docs",
        1,
        &AtomicBool::new(false),
        &WorkProgress::default(),
    );
    std::fs::write(docs_folder.join("b.txt"), b"b").expect("write b.txt");
    let mut refused_inventory = build_nearly_full_inventory();
    let two_file_result = add_folder_contents(
        &mut refused_inventory,
        &docs_folder,
        "docs",
        1,
        &AtomicBool::new(false),
        &WorkProgress::default(),
    );

    assert_eq!(one_file_result, Ok(()));
    assert_eq!(
        one_free_inventory.transfer_entries.len(),
        MAX_TRANSFER_ENTRY_COUNT
    );
    assert_eq!(two_file_result, Err(TransferInventoryError::TooManyEntries));
    assert_eq!(
        refused_inventory.transfer_entries.len(),
        MAX_TRANSFER_ENTRY_COUNT - 1
    );
}

#[test]
fn an_entry_that_takes_the_list_past_its_byte_budget_is_refused_and_not_added() {
    let added_entry = TransferEntry {
        relative_path: "a.txt".to_string(),
        entry_kind: TransferEntryKind::File,
        byte_count: 1,
        is_owner_executable: false,
        modified_unix_ms: None,
    };
    let added_byte_count = compute_transfer_entry_byte_count(&added_entry) + 1;
    let mut full_inventory = TransferInventory {
        transfer_entries: Vec::new(),
        entry_sources: Vec::new(),
        total_byte_count: 0,
        skipped_entry_count: 0,
        list_byte_count: MAX_TRANSFER_LIST_BYTE_COUNT - added_byte_count + 1,
    };
    let mut fitting_inventory = TransferInventory {
        transfer_entries: Vec::new(),
        entry_sources: Vec::new(),
        total_byte_count: 0,
        skipped_entry_count: 0,
        list_byte_count: MAX_TRANSFER_LIST_BYTE_COUNT - added_byte_count,
    };

    let refused_result = push_entry(
        &mut full_inventory,
        added_entry.clone(),
        EntrySource::Folder,
    );
    let fitting_result = push_entry(&mut fitting_inventory, added_entry, EntrySource::Folder);

    assert_eq!(refused_result, Err(TransferInventoryError::ListTooLarge));
    assert_eq!(full_inventory.transfer_entries.len(), 0);
    assert_eq!(fitting_result, Ok(()));
    assert_eq!(
        fitting_inventory.list_byte_count,
        MAX_TRANSFER_LIST_BYTE_COUNT
    );
}

#[test]
fn a_walked_inventory_counts_the_bytes_of_its_encoded_list() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let docs_folder = drop_root.path().join("docs");
    std::fs::create_dir_all(&docs_folder).expect("make the folder");
    std::fs::write(docs_folder.join("a.txt"), b"a").expect("write a.txt");

    let transfer_inventory = build_transfer_inventory(
        std::slice::from_ref(&docs_folder),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the inventory");

    assert_eq!(
        transfer_inventory.list_byte_count,
        serde_json::to_vec(&transfer_inventory.transfer_entries)
            .expect("the list encodes")
            .len()
    );
}
