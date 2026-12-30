//! Tests for file service change watches.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::super::watch::{self, ConnectionChangeQueue, QueuedChange};
use super::super::write::create_write_context;
use super::super::{create_call_server, serve_one_call, FileServiceCallServer};
use super::*;
use crate::file_service::tests::{connected_pair, path_names_of, read_answer_record};
use koshi_ipc::file_service::{
    read_file_service_record, write_file_service_record, EntryChangeKind, FileEntryKind,
    FileServiceAnswer, FileServiceCall, FileServiceRefusal, FileServiceWatchRecord,
    FolderWatchState,
};
use koshi_test_support::timed_stream_socket::TimedStreamSocket;

fn create_watch_test_server(watch_limit: usize) -> Arc<FileServiceCallServer> {
    let watch_registry = watch::create_watch_registry_with_limit(watch_limit);
    let (commits_ended_sender, _receiver) = mpsc::channel();
    let write_context = super::super::write::create_write_context(None, commits_ended_sender);
    let mut server = create_call_server(&watch_registry, &write_context);
    Arc::get_mut(&mut server)
        .expect("the fresh server is unique")
        .subtree_listing_window_duration = Duration::from_secs(3600);
    server
}

fn start_watch_stream(
    server: &Arc<FileServiceCallServer>,
) -> (TimedStreamSocket, std::thread::JoinHandle<()>) {
    let (client_end, server_end) = connected_pair();
    let client_end = TimedStreamSocket::from_stream_socket(client_end, Duration::from_secs(15));
    let server_thread =
        watch::spawn_watch_stream_serving(server, server_end).expect("the serving thread spawns");
    // Give the serve thread a moment to place the connection in the slot.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let has_connection = server
            .connection_watch_slot
            .lock()
            .expect("the slot lock")
            .is_some();
        if has_connection {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the watch connection never registered"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    (client_end, server_thread)
}

fn list_folder_watch_number(
    server: &Arc<FileServiceCallServer>,
    path_names: &[String],
) -> Option<u64> {
    let (mut client_end, server_end) = connected_pair();
    let served_server = Arc::clone(server);
    let served_names = path_names.to_vec();
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, server_end);
    });
    write_file_service_record(
        &mut client_end,
        &FileServiceCall::ListFolder {
            path_names: served_names,
            maximum_entry_count: None,
            should_include_subfolders: false,
        },
    )
    .expect("the listing call writes");
    let _ = client_end.shutdown_write();
    let mut found_number: Option<u64> = None;
    loop {
        let answer = read_answer_record(&mut client_end).expect("the listing record reads");
        match answer {
            FileServiceAnswer::FolderListed { folder, .. } => {
                found_number = folder.change_watch_number;
            }
            FileServiceAnswer::ListingEnd | FileServiceAnswer::Refused { .. } => break,
            _ => {}
        }
    }
    server_thread.join().expect("the listing thread ends");
    found_number
}

fn read_watch_record_until(
    client_end: &mut TimedStreamSocket,
    description: &str,
    mut matches_record: impl FnMut(&FileServiceWatchRecord) -> bool,
) -> FileServiceWatchRecord {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let record: FileServiceWatchRecord =
            read_file_service_record(client_end).expect("the watch record reads");
        if matches_record(&record) {
            return record;
        }
        assert!(
            Instant::now() < deadline,
            "no watch record matched {description}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_linux_file_system_classifier_trusts_local_types_only() {
    assert!(is_trusted_linux_file_system_type(0xEF53));
    assert!(is_trusted_linux_file_system_type(0x5846_5342));
    assert!(is_trusted_linux_file_system_type(0x9123_683E));
    assert!(is_trusted_linux_file_system_type(0xF2F5_2010));
    assert!(is_trusted_linux_file_system_type(0x0102_1994));
    assert!(is_trusted_linux_file_system_type(0x2FC1_2FC1));
    // NFS_SUPER_MAGIC and PROC_SUPER_MAGIC.
    assert!(!is_trusted_linux_file_system_type(0x6969));
    assert!(!is_trusted_linux_file_system_type(0x9FA0));
}

#[cfg(target_os = "macos")]
#[test]
fn the_macos_file_system_classifier_trusts_local_flags_only() {
    assert!(is_trusted_macos_file_system_flags(libc::MNT_LOCAL as u32));
    assert!(is_trusted_macos_file_system_flags(
        libc::MNT_LOCAL as u32 | 0x8
    ));
    assert!(!is_trusted_macos_file_system_flags(0));
    assert!(!is_trusted_macos_file_system_flags(0x8));
}

#[cfg(windows)]
#[test]
fn the_windows_drive_classifier_trusts_fixed_removable_and_ramdisk() {
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
    };
    assert!(is_trusted_windows_drive_type(DRIVE_FIXED));
    assert!(is_trusted_windows_drive_type(DRIVE_REMOVABLE));
    assert!(is_trusted_windows_drive_type(DRIVE_RAMDISK));
    assert!(!is_trusted_windows_drive_type(DRIVE_REMOTE));
    assert!(!is_trusted_windows_drive_type(DRIVE_NO_ROOT_DIR));
}

#[test]
fn a_listed_folder_gets_a_watch_number_only_with_a_watch_stream_and_a_trusted_file_system() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server_without_watch = create_watch_test_server(128);
    assert_eq!(
        list_folder_watch_number(&server_without_watch, &folder_names),
        None
    );
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let watch_number = list_folder_watch_number(&server, &folder_names);
    assert_eq!(watch_number, Some(1));
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[cfg(target_os = "linux")]
#[test]
fn a_proc_listing_gets_no_watch_number() {
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    assert_eq!(
        list_folder_watch_number(&server, &["proc".to_string(), "self".to_string()]),
        None
    );
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_created_file_arrives_as_entry_changed_with_attributes() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let watch_number = list_folder_watch_number(&server, &folder_names).expect("the watch number");
    // The create and the write of the two bytes are two changes. The record of
    // the first can carry the length 0 or 2, and a record after the write
    // carries 2.
    std::fs::write(directory.path().join("made.txt"), b"hi").expect("the file writes");
    let mut change_kinds = Vec::new();
    let whole_file_record = read_watch_record_until(
        &mut watch_client,
        "the created entry with its two bytes",
        |record| match record {
            FileServiceWatchRecord::EntryChanged {
                entry_name,
                change_kind,
                attributes,
                ..
            } if entry_name == "made.txt" => {
                change_kinds.push(*change_kind);
                attributes
                    .as_ref()
                    .is_some_and(|attributes| attributes.file_length_bytes == 2)
            }
            _ => false,
        },
    );
    assert_eq!(change_kinds.first(), Some(&EntryChangeKind::Created));
    match whole_file_record {
        FileServiceWatchRecord::EntryChanged {
            watch_number: seen_number,
            folder_path_names: seen_folder,
            attributes,
            ..
        } => {
            assert_eq!(seen_number, watch_number);
            assert_eq!(seen_folder, folder_names);
            let attributes = attributes.expect("the attributes stand");
            assert_eq!(attributes.entry_kind, FileEntryKind::RegularFile);
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_removed_file_arrives_as_removed_with_no_attributes() {
    let directory = TempDir::new().expect("the directory makes");
    std::fs::write(directory.path().join("gone.txt"), b"hi").expect("the file writes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let _watch_number = list_folder_watch_number(&server, &folder_names).expect("the watch number");
    std::fs::remove_file(directory.path().join("gone.txt")).expect("the file removes");
    let record = read_watch_record_until(
        &mut watch_client,
        "the removed entry",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, change_kind: EntryChangeKind::Removed, attributes: None, .. } if entry_name == "gone.txt"),
    );
    match record {
        FileServiceWatchRecord::EntryChanged {
            change_kind,
            attributes,
            ..
        } => {
            assert_eq!(change_kind, EntryChangeKind::Removed);
            assert_eq!(attributes, None);
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_rename_inside_the_folder_arrives_as_renamed_for_both_names() {
    let directory = TempDir::new().expect("the directory makes");
    std::fs::write(directory.path().join("before.txt"), b"hi").expect("the file writes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let _watch_number = list_folder_watch_number(&server, &folder_names).expect("the watch number");
    std::fs::rename(
        directory.path().join("before.txt"),
        directory.path().join("after.txt"),
    )
    .expect("the file renames");
    let _from_record = read_watch_record_until(
        &mut watch_client,
        "the renamed-from entry",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, change_kind: EntryChangeKind::Renamed, attributes: None, .. } if entry_name == "before.txt"),
    );
    let to_record = read_watch_record_until(
        &mut watch_client,
        "the renamed-to entry",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, change_kind: EntryChangeKind::Renamed, attributes: Some(_), .. } if entry_name == "after.txt"),
    );
    match to_record {
        FileServiceWatchRecord::EntryChanged { entry_name, .. } => {
            assert_eq!(entry_name, "after.txt")
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn at_the_limit_the_folder_listed_longest_ago_loses_its_watch() {
    let first_directory = TempDir::new().expect("the first makes");
    let second_directory = TempDir::new().expect("the second makes");
    let third_directory = TempDir::new().expect("the third makes");
    let server = create_watch_test_server(2);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let first_number =
        list_folder_watch_number(&server, &path_names_of(first_directory.path(), &[]))
            .expect("the first number");
    let _second_number =
        list_folder_watch_number(&server, &path_names_of(second_directory.path(), &[]))
            .expect("the second number");
    let _third_number =
        list_folder_watch_number(&server, &path_names_of(third_directory.path(), &[]))
            .expect("the third number");
    let record = read_watch_record_until(
        &mut watch_client,
        "the eviction",
        |record| matches!(record, FileServiceWatchRecord::WatchEnded { watch_number, .. } if *watch_number == first_number),
    );
    match record {
        FileServiceWatchRecord::WatchEnded {
            watch_number,
            folder_path_names,
        } => {
            assert_eq!(watch_number, first_number);
            assert_eq!(
                folder_path_names,
                path_names_of(first_directory.path(), &[])
            );
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_folder_added_by_the_same_listing_is_not_evicted() {
    let root_directory = TempDir::new().expect("the root makes");
    let parent_path = root_directory.path().join("parent");
    let child_path = parent_path.join("child");
    std::fs::create_dir(&parent_path).expect("the parent makes");
    std::fs::create_dir(&child_path).expect("the child makes");
    let server = create_watch_test_server(1);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    // Listing the root records it. The parent listing then carries the
    // parent and its child folder in one answer.
    let _root_number =
        list_folder_watch_number(&server, &path_names_of(root_directory.path(), &[]))
            .expect("the root number");
    let parent_numbers = list_folder_watch_numbers(&server, &path_names_of(&parent_path, &[]));
    assert_eq!(parent_numbers.len(), 2);
    assert!(parent_numbers[0].is_some());
    assert_eq!(parent_numbers[1], None);
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

fn list_folder_watch_numbers(
    server: &Arc<FileServiceCallServer>,
    path_names: &[String],
) -> Vec<Option<u64>> {
    let (mut client_end, server_end) = connected_pair();
    let served_server = Arc::clone(server);
    let served_names = path_names.to_vec();
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, server_end);
    });
    write_file_service_record(
        &mut client_end,
        &FileServiceCall::ListFolder {
            path_names: served_names,
            maximum_entry_count: None,
            should_include_subfolders: false,
        },
    )
    .expect("the listing writes");
    let _ = client_end.shutdown_write();
    let mut watch_numbers: Vec<Option<u64>> = Vec::new();
    loop {
        let answer = read_answer_record(&mut client_end).expect("the listing record reads");
        match answer {
            FileServiceAnswer::FolderListed { folder, .. } => {
                watch_numbers.push(folder.change_watch_number)
            }
            FileServiceAnswer::ListingEnd => break,
            FileServiceAnswer::Refused { refusal } => panic!("the listing is refused: {refusal:?}"),
            _ => {}
        }
    }
    server_thread.join().expect("the listing thread ends");
    watch_numbers
}

#[test]
fn a_full_change_queue_reads_lost() {
    let change_queue = ConnectionChangeQueue::new();
    for _entry_index in 0..(MAX_QUEUED_CHANGE_COUNT + 1) {
        change_queue.push_change(QueuedChange::Entry {
            watch_number: 1,
            folder_path_names: vec!["home".to_string()],
            entry_name: "a.txt".to_string(),
            change_kind: EntryChangeKind::Created,
        });
    }
    let queue_state = change_queue.lock_queue();
    assert!(queue_state.has_lost_changes);
    assert_eq!(queue_state.queued_changes.len(), 0);
}

/// Put one registered connection's queue into the registry state,
/// as its first subscription does.
fn insert_connection_queue(
    registry: &FileServiceWatchRegistry,
    connection_watches: &ConnectionWatches,
) {
    let mut locked_registry = registry.lock_registry();
    assert!(FileServiceWatchRegistry::ensure_connection_queue_locked(
        &mut locked_registry.registry_state,
        connection_watches.connection_number,
        &connection_watches.change_queue,
    ));
}

#[test]
fn a_rescan_event_and_an_error_mark_every_connection_lost() {
    let registry = watch::create_watch_registry_with_limit(4);
    let first_connection = registry.register_connection();
    let second_connection = registry.register_connection();
    insert_connection_queue(&registry, &first_connection);
    insert_connection_queue(&registry, &second_connection);
    let rescan_event =
        notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
    registry.handle_raw_events(vec![Ok(rescan_event)]);
    assert!(first_connection.change_queue.lock_queue().has_lost_changes);
    assert!(second_connection.change_queue.lock_queue().has_lost_changes);
    let error_connection = registry.register_connection();
    insert_connection_queue(&registry, &error_connection);
    registry.handle_raw_events(vec![Err(notify::Error::generic("the watch failed"))]);
    assert!(error_connection.change_queue.lock_queue().has_lost_changes);
}

#[test]
fn when_the_watch_stream_ends_every_watch_leaves_the_registry() {
    let directory = TempDir::new().expect("the directory makes");
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let _watch_number = list_folder_watch_number(&server, &path_names_of(directory.path(), &[]))
        .expect("the watch number");
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch stream ends");
    let locked_registry = server
        .watch_registry
        .locked_registry
        .lock()
        .expect("the registry lock");
    assert_eq!(
        locked_registry
            .registry_state
            .folder_watch_by_folder_names
            .len(),
        0
    );
    assert_eq!(
        locked_registry
            .registry_state
            .folder_names_by_watch_path
            .len(),
        0
    );
    assert_eq!(
        locked_registry
            .registry_state
            .change_queue_by_connection_number
            .len(),
        0
    );
}

#[test]
fn a_new_folder_is_watched_only_while_no_name_stands_in_it() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_path = directory.path().join("made");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let folder_names = path_names_of(&folder_path, &[]);
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let read_attributes = || {
        super::super::read_entry_attributes(&folder_names)
            .expect("the attributes read")
            .1
    };
    let count_watches = || {
        server
            .watch_registry
            .lock_registry()
            .registry_state
            .folder_watch_by_folder_names
            .len()
    };

    let mut other_attributes = read_attributes();
    other_attributes.entry_identity_key = "other-identity".to_string();
    assert_eq!(
        super::super::watch_created_folder(&server, &folder_names, other_attributes.clone()),
        FolderWatchState {
            folder_attributes: other_attributes,
            change_watch_number: None,
        }
    );
    assert_eq!(count_watches(), 0);

    let watched_folder =
        super::super::watch_created_folder(&server, &folder_names, read_attributes());
    assert_eq!(watched_folder.folder_attributes, read_attributes());
    assert!(watched_folder.change_watch_number.is_some());
    assert_eq!(count_watches(), 1);
    server.watch_registry.end_folder_watch(
        &server,
        &folder_names,
        watched_folder.change_watch_number,
    );

    std::fs::write(folder_path.join("notes.txt"), b"x").expect("the file writes");
    let filled_attributes = read_attributes();
    assert_eq!(
        super::super::watch_created_folder(&server, &folder_names, filled_attributes.clone()),
        FolderWatchState {
            folder_attributes: filled_attributes,
            change_watch_number: None,
        }
    );
    assert_eq!(count_watches(), 0);

    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch stream ends");
}

#[test]
fn a_listing_of_a_folder_with_300_subfolders_installs_its_watches_in_batches_of_64() {
    let root_directory = TempDir::new().expect("the root makes");
    let project_path = root_directory.path().join("project");
    std::fs::create_dir(&project_path).expect("the project makes");
    for subfolder_index in 0..300 {
        std::fs::create_dir(project_path.join(format!("sub{subfolder_index}")))
            .expect("the subfolder makes");
    }
    let server = create_watch_test_server(4096);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let _ = list_folder_watch_number(&server, &path_names_of(root_directory.path(), &[]));
    let batches_before = server
        .watch_registry
        .update_paths_call_count
        .load(std::sync::atomic::Ordering::SeqCst);
    let listed_numbers = list_folder_watch_numbers(&server, &path_names_of(&project_path, &[]));
    let batches_after = server
        .watch_registry
        .update_paths_call_count
        .load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(listed_numbers.len(), 301);
    assert_eq!(
        listed_numbers
            .iter()
            .filter(|watch_number| watch_number.is_some())
            .count(),
        301
    );
    // One batch for the requested folder, then 300 subfolders in batches of 64.
    assert_eq!(batches_after, batches_before + 1 + 300_usize.div_ceil(64));
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch thread ends");
    // The end of the connection drops all 302 system watches with one update.
    let locked_registry = server.watch_registry.lock_registry();
    assert_eq!(locked_registry.unwatch_update_count, 1);
    assert!(locked_registry
        .registry_state
        .folder_watch_by_folder_names
        .is_empty());
}

#[test]
fn a_folder_with_no_system_watch_does_not_keep_the_watch_of_the_folder_after_it() {
    let root_directory = TempDir::new().expect("the root makes");
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    list_folder_watch_number(&server, &path_names_of(root_directory.path(), &[]))
        .expect("the watch number");
    let watched_path = build_watch_path(&path_names_of(root_directory.path(), &[]));
    let make_removed_watch = |watch_path: PathBuf| RemovedFolderWatch {
        folder_path_names: Vec::new(),
        watch_path,
        ended_watch_numbers: Vec::new(),
    };
    {
        let mut locked_registry = server.watch_registry.lock_registry();
        unwatch_removed_folders(
            &mut locked_registry,
            &[
                make_removed_watch(watched_path.join("never-watched")),
                make_removed_watch(watched_path.clone()),
            ],
        );
        assert_eq!(locked_registry.unwatch_update_count, 2);
        let system_watcher = locked_registry
            .system_watcher
            .as_mut()
            .expect("the system watcher stands");
        assert!(system_watcher.unwatch(&watched_path).is_err());
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch thread ends");
}

#[test]
fn deleted_folders_end_their_watches_with_one_update_for_the_events_that_wait() {
    let root_directory = TempDir::new().expect("the root makes");
    let folder_paths: Vec<PathBuf> = (0..50)
        .map(|folder_number| root_directory.path().join(format!("f{folder_number}")))
        .collect();
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    for folder_path in &folder_paths {
        std::fs::create_dir(folder_path).expect("the folder makes");
    }
    let _ = list_folder_watch_numbers(&server, &path_names_of(root_directory.path(), &[]));
    for folder_path in &folder_paths {
        list_folder_watch_number(&server, &path_names_of(folder_path, &[]))
            .expect("the watch number");
    }
    let remove_events = folder_paths
        .iter()
        .map(|folder_path| {
            Ok(
                Event::new(EventKind::Remove(notify::event::RemoveKind::Folder))
                    .add_path(build_watch_path(&path_names_of(folder_path, &[]))),
            )
        })
        .collect();
    server.watch_registry.handle_raw_events(remove_events);
    {
        let locked_registry = server.watch_registry.lock_registry();
        assert_eq!(locked_registry.unwatch_update_count, 1);
        let watched_folders: Vec<&Vec<String>> = locked_registry
            .registry_state
            .folder_watch_by_folder_names
            .keys()
            .collect();
        assert_eq!(
            watched_folders,
            [&path_names_of(root_directory.path(), &[])]
        );
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch thread ends");
}

#[test]
fn a_flood_of_changes_on_a_real_watch_stream_answers_watches_lost_and_then_only_relisted_numbers() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let _watch_number = list_folder_watch_number(&server, &folder_names).expect("the watch number");
    // Nobody reads the watch stream while the folder floods.
    for file_index in 0..(MAX_QUEUED_CHANGE_COUNT + 600) {
        std::fs::write(
            directory.path().join(format!("flood{file_index}.txt")),
            b"x",
        )
        .expect("the flood file writes");
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let record: FileServiceWatchRecord =
            read_file_service_record(&mut watch_client).expect("the watch record reads");
        if matches!(record, FileServiceWatchRecord::WatchesLost) {
            break;
        }
        assert!(Instant::now() < deadline, "WatchesLost never arrived");
    }
    // Each WatchesLost ends every watch number. The test lists the folder
    // again and writes a new marker file. Every change after that carries
    // the relisted number, up to the marker's `Created` change.
    std::fs::write(directory.path().join("after-lost.txt"), b"x").expect("the later file writes");
    let mut relist_count = 0;
    let mut relisted_number =
        list_folder_watch_number(&server, &folder_names).expect("the relist number");
    let mut marker_name = format!("marker{relist_count}.txt");
    std::fs::write(directory.path().join(&marker_name), b"x").expect("the marker writes");
    let marker_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let record: FileServiceWatchRecord =
            read_file_service_record(&mut watch_client).expect("the watch record reads");
        match &record {
            FileServiceWatchRecord::WatchesLost => {
                relist_count += 1;
                relisted_number =
                    list_folder_watch_number(&server, &folder_names).expect("the relist number");
                marker_name = format!("marker{relist_count}.txt");
                std::fs::write(directory.path().join(&marker_name), b"x")
                    .expect("the marker writes");
            }
            FileServiceWatchRecord::EntryChanged {
                watch_number,
                entry_name,
                change_kind,
                ..
            } => {
                assert_eq!(
                    *watch_number, relisted_number,
                    "a change carried an ended watch number: {record:?}"
                );
                if *entry_name == marker_name && *change_kind == EntryChangeKind::Created {
                    break;
                }
            }
            FileServiceWatchRecord::FolderChanged { .. } => {}
            FileServiceWatchRecord::WatchEnded { .. } => {
                panic!("a watch ended with no WatchesLost: {record:?}");
            }
        }
        assert!(
            Instant::now() < marker_deadline,
            "the marker entry never arrived"
        );
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_viewer_that_stops_reading_then_ends_its_side_ends_the_watch_stream() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let _watch_number = list_folder_watch_number(&server, &folder_names).expect("the watch number");
    // Nobody reads the watch stream, so its writer blocks on a full socket.
    for file_index in 0..2000 {
        std::fs::write(directory.path().join(format!("fill{file_index}.txt")), b"x")
            .expect("the fill file writes");
    }
    let _ = watch_client.shutdown_write();
    let (ended_sender, ended_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = watch_thread.join();
        let _ = ended_sender.send(());
    });
    assert_eq!(
        ended_receiver.recv_timeout(Duration::from_secs(30)),
        Ok(()),
        "the watch stream did not end after the viewer ended its side"
    );
    drop(watch_client);
}

#[test]
fn two_connections_that_watch_one_folder_share_one_system_watch_with_two_numbers() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let watch_registry = watch::create_watch_registry_with_limit(128);
    let (commits_ended_sender, _commits_ended_receiver) = mpsc::channel();
    let write_context = create_write_context(None, commits_ended_sender);
    let first_server = create_call_server(&watch_registry, &write_context);
    let second_server = create_call_server(&watch_registry, &write_context);
    let (mut first_client, first_thread) = start_watch_stream(&first_server);
    let (mut second_client, second_thread) = start_watch_stream(&second_server);
    let first_number =
        list_folder_watch_number(&first_server, &folder_names).expect("the first number");
    let second_number =
        list_folder_watch_number(&second_server, &folder_names).expect("the second number");
    assert_ne!(first_number, second_number);
    assert_eq!(
        watch_registry
            .locked_registry
            .lock()
            .expect("the registry lock")
            .registry_state
            .folder_watch_by_folder_names
            .len(),
        1
    );
    std::fs::write(directory.path().join("shared.txt"), b"x").expect("the file writes");
    for (watch_client, expected_number) in [
        (&mut first_client, first_number),
        (&mut second_client, second_number),
    ] {
        let record = read_watch_record_until(
            watch_client,
            "the shared entry",
            |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, .. } if entry_name == "shared.txt"),
        );
        let FileServiceWatchRecord::EntryChanged { watch_number, .. } = record else {
            panic!("the record is {record:?}");
        };
        assert_eq!(watch_number, expected_number);
    }
    let _ = first_client.shutdown_write();
    drop(first_client);
    first_thread.join().expect("the first stream ends");
    assert_eq!(
        watch_registry
            .locked_registry
            .lock()
            .expect("the registry lock")
            .registry_state
            .folder_watch_by_folder_names
            .len(),
        1
    );
    let _ = second_client.shutdown_write();
    drop(second_client);
    second_thread.join().expect("the second stream ends");
    assert_eq!(
        watch_registry
            .locked_registry
            .lock()
            .expect("the registry lock")
            .registry_state
            .folder_watch_by_folder_names
            .len(),
        0
    );
}

#[test]
fn a_parent_watch_sees_a_watched_child_folder_change() {
    let directory = TempDir::new().expect("the directory makes");
    let parent_path = directory.path().join("parent");
    let child_path = parent_path.join("child");
    std::fs::create_dir(&parent_path).expect("the parent makes");
    std::fs::create_dir(&child_path).expect("the child makes");
    let parent_names = path_names_of(&parent_path, &[]);
    let child_names = path_names_of(&child_path, &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let parent_number =
        list_folder_watch_number(&server, &parent_names).expect("the parent number");
    let _child_number = list_folder_watch_number(&server, &child_names).expect("the child number");
    std::fs::rename(&child_path, parent_path.join("moved")).expect("the child renames");
    #[cfg(target_os = "macos")]
    let expected_change_kind = EntryChangeKind::Removed;
    #[cfg(not(target_os = "macos"))]
    let expected_change_kind = EntryChangeKind::Renamed;
    let record = read_watch_record_until(
        &mut watch_client,
        "the child folder change on the parent watch",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { watch_number, entry_name, change_kind, .. } if *watch_number == parent_number && entry_name == "child" && *change_kind == expected_change_kind),
    );
    match record {
        FileServiceWatchRecord::EntryChanged {
            watch_number: seen_number,
            folder_path_names,
            entry_name,
            change_kind,
            ..
        } => {
            assert_eq!(seen_number, parent_number);
            assert_eq!(folder_path_names, parent_names);
            assert_eq!(entry_name, "child");
            assert_eq!(change_kind, expected_change_kind);
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_removed_watched_folder_ends_its_watch_and_tells_the_parent() {
    let directory = TempDir::new().expect("the directory makes");
    let parent_path = directory.path().join("parent");
    let child_path = parent_path.join("child");
    std::fs::create_dir(&parent_path).expect("the parent makes");
    std::fs::create_dir(&child_path).expect("the child makes");
    let parent_names = path_names_of(&parent_path, &[]);
    let child_names = path_names_of(&child_path, &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let parent_number =
        list_folder_watch_number(&server, &parent_names).expect("the parent number");
    let child_number = list_folder_watch_number(&server, &child_names).expect("the child number");
    std::fs::remove_dir(&child_path).expect("the child folder removes");
    let parent_record = read_watch_record_until(
        &mut watch_client,
        "the removed child on the parent watch",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { watch_number, entry_name, change_kind: EntryChangeKind::Removed, .. } if *watch_number == parent_number && entry_name == "child"),
    );
    match parent_record {
        FileServiceWatchRecord::EntryChanged {
            watch_number,
            folder_path_names,
            entry_name,
            change_kind,
            ..
        } => {
            assert_eq!(watch_number, parent_number);
            assert_eq!(folder_path_names, parent_names);
            assert_eq!(entry_name, "child");
            assert_eq!(change_kind, EntryChangeKind::Removed);
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let ended_record = read_watch_record_until(
        &mut watch_client,
        "the ended child watch",
        |record| matches!(record, FileServiceWatchRecord::WatchEnded { watch_number, .. } if *watch_number == child_number),
    );
    match ended_record {
        FileServiceWatchRecord::WatchEnded {
            watch_number,
            folder_path_names,
        } => {
            assert_eq!(watch_number, child_number);
            assert_eq!(folder_path_names, child_names);
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn an_ended_connection_gets_no_new_subscription() {
    let watched_directory = TempDir::new().expect("the watched directory makes");
    let watched_folder_names = path_names_of(watched_directory.path(), &[]);
    let unwatched_directory = TempDir::new().expect("the unwatched directory makes");
    let unwatched_folder_names = path_names_of(unwatched_directory.path(), &[]);
    let server = create_watch_test_server(128);
    let connection_watches = watch::register_watch_connection(&server);
    assert_eq!(
        list_folder_watch_number(&server, &watched_folder_names),
        Some(1),
        "a live connection gets a watch number"
    );
    server.watch_registry.end_connection(&connection_watches);
    assert_eq!(
        list_folder_watch_number(&server, &watched_folder_names),
        None,
        "an ended connection gets no number on a folder another listing watched"
    );
    assert_eq!(
        list_folder_watch_number(&server, &unwatched_folder_names),
        None,
        "an ended connection installs no new folder watch"
    );
}

#[test]
fn a_watch_stream_registers_while_a_listing_holds_the_registry_lock() {
    let server = create_watch_test_server(128);
    let registry_lock_guard = server.watch_registry.lock_registry();
    let (registration_sender, registration_receiver) = mpsc::channel();
    let registering_server = Arc::clone(&server);
    let registration_thread = std::thread::spawn(move || {
        let connection_watches = watch::register_watch_connection(&registering_server);
        registration_sender
            .send(connection_watches.connection_number)
            .expect("the registration number sends");
    });
    let connection_number = registration_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("registration returns while the registry lock is held");
    assert_eq!(connection_number, 1);
    drop(registry_lock_guard);
    registration_thread
        .join()
        .expect("the registration thread ends");
}

#[test]
fn unwatching_an_old_watch_keeps_a_newer_watch_of_the_same_folder() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let watch_registry = watch::create_watch_registry_with_limit(128);
    let (commits_ended_sender, _commits_ended_receiver) = mpsc::channel();
    let write_context = create_write_context(None, commits_ended_sender);
    let first_server = create_call_server(&watch_registry, &write_context);
    let second_server = create_call_server(&watch_registry, &write_context);
    let (mut first_client, first_thread) = start_watch_stream(&first_server);
    let (mut second_client, second_thread) = start_watch_stream(&second_server);
    let first_number =
        list_folder_watch_number(&first_server, &folder_names).expect("the first number");
    let second_number =
        list_folder_watch_number(&second_server, &folder_names).expect("the second number");
    watch_registry.end_folder_watch(&first_server, &folder_names, Some(first_number));
    let ended_record: FileServiceWatchRecord =
        read_file_service_record(&mut first_client).expect("the end of the first watch reads");
    assert_eq!(
        ended_record,
        FileServiceWatchRecord::WatchEnded {
            watch_number: first_number,
            folder_path_names: folder_names.clone(),
        }
    );
    assert_eq!(
        watch_registry
            .locked_registry
            .lock()
            .expect("the registry lock")
            .registry_state
            .folder_watch_by_folder_names
            .len(),
        1
    );
    std::fs::write(directory.path().join("kept.txt"), b"x").expect("the file writes");
    let record = read_watch_record_until(
        &mut second_client,
        "the change on the newer watch",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, .. } if entry_name == "kept.txt"),
    );
    match record {
        FileServiceWatchRecord::EntryChanged {
            watch_number,
            folder_path_names,
            entry_name,
            change_kind,
            ..
        } => {
            assert_eq!(watch_number, second_number);
            assert_eq!(folder_path_names, folder_names);
            assert_eq!(entry_name, "kept.txt");
            assert_eq!(change_kind, EntryChangeKind::Created);
        }
        other_record => panic!("the record is {other_record:?}"),
    }
    let _ = first_client.shutdown_write();
    drop(first_client);
    first_thread.join().expect("the first stream ends");
    let _ = second_client.shutdown_write();
    drop(second_client);
    second_thread.join().expect("the second stream ends");
}

#[test]
fn a_full_raw_event_queue_marks_every_connection_lost() {
    let registry = watch::create_watch_registry_with_limit(4);
    let connection = registry.register_connection();
    let (raw_sender, _raw_receiver) =
        std::sync::mpsc::sync_channel::<notify::Result<notify::Event>>(2);
    let overflow_flag = std::sync::atomic::AtomicBool::new(false);
    for _event_index in 0..3 {
        enqueue_raw_event(
            &raw_sender,
            &overflow_flag,
            Ok(notify::Event::new(notify::EventKind::Other)),
        );
    }
    assert!(overflow_flag.load(std::sync::atomic::Ordering::SeqCst));
    insert_connection_queue(&registry, &connection);
    assert!(!connection.change_queue.lock_queue().has_lost_changes);
    assert!(registry.handle_raw_event_queue_overflow(&overflow_flag));
    assert!(connection.change_queue.lock_queue().has_lost_changes);
}

#[test]
fn a_listing_right_after_the_watch_stream_opens_gets_a_watch_number() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    use std::io::Read;
    let (watch_client, server_end) = connected_pair();
    let mut watch_client =
        TimedStreamSocket::from_stream_socket(watch_client, Duration::from_secs(10));
    let handler = super::super::call_stream_handler_for(&server);
    let is_stream_served = handler(
        server_end,
        koshi_ipc::file_service::FileServiceStreamKind::Watch,
    );
    assert!(is_stream_served);
    let watch_number = list_folder_watch_number(&server, &folder_names);
    assert_eq!(watch_number, Some(1));
    let _ = watch_client.shutdown_write();
    let mut discard_buffer = [0u8; 64];
    loop {
        match watch_client.read(&mut discard_buffer) {
            Ok(0) => break,
            Ok(_read_byte_count) => {}
            Err(read_error) => panic!("the watch stream reads to its end: {read_error}"),
        }
    }
    assert_eq!(
        server
            .connection_watch_slot
            .lock()
            .expect("the slot lock")
            .as_ref()
            .map(|connection_watches| connection_watches.connection_number),
        None
    );
}

/// Read the entry at `path_names` through one call.
fn read_attributes_answer(
    server: &Arc<FileServiceCallServer>,
    path_names: &[String],
) -> FileServiceAnswer {
    let (mut client_end, server_end) = connected_pair();
    let served_server = Arc::clone(server);
    let server_thread = std::thread::spawn(move || {
        serve_one_call(&served_server, server_end);
    });
    write_file_service_record(
        &mut client_end,
        &FileServiceCall::ReadAttributes {
            path_names: path_names.to_vec(),
        },
    )
    .expect("the attributes call writes");
    let _ = client_end.shutdown_write();
    let answer = read_answer_record(&mut client_end).expect("the answer reads");
    server_thread.join().expect("the call thread ends");
    answer
}

#[test]
fn an_attribute_answer_watches_the_folder_of_the_entry_and_carries_its_attributes() {
    let directory = TempDir::new().expect("the directory makes");
    std::fs::write(directory.path().join("kept.txt"), b"hi").expect("the file writes");
    let folder_names = path_names_of(directory.path(), &[]);
    let (_, folder_attributes) =
        super::super::read_entry_attributes(&folder_names).expect("the folder attributes read");
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);

    let kept_names = path_names_of(directory.path(), &["kept.txt"]);
    let (_, kept_attributes) =
        super::super::read_entry_attributes(&kept_names).expect("the file attributes read");
    let parent_folder = FolderWatchState {
        folder_attributes,
        change_watch_number: Some(1),
    };
    assert_eq!(
        read_attributes_answer(&server, &kept_names),
        FileServiceAnswer::Attributes {
            entry_name: "kept.txt".to_string(),
            attributes: kept_attributes,
            parent_folder: Some(Box::new(parent_folder.clone())),
        }
    );
    assert_eq!(
        read_attributes_answer(&server, &path_names_of(directory.path(), &["made.txt"])),
        FileServiceAnswer::EntryAbsent { parent_folder }
    );
    assert_eq!(
        read_attributes_answer(
            &server,
            &path_names_of(directory.path(), &["missing", "made.txt"])
        ),
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFound
        }
    );

    std::fs::write(directory.path().join("made.txt"), b"hi").expect("the file writes");
    let record = read_watch_record_until(
        &mut watch_client,
        "the created entry",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, .. } if entry_name == "made.txt"),
    );
    let FileServiceWatchRecord::EntryChanged {
        watch_number,
        folder_path_names,
        folder_attributes: Some(changed_folder_attributes),
        last_answer_number,
        ..
    } = record
    else {
        panic!("the record is {record:?}");
    };
    assert_eq!(watch_number, 1);
    assert_eq!(folder_path_names, folder_names);
    // Each of the three calls answered one record.
    assert_eq!(last_answer_number, 3);
    let (_, present_folder_attributes) =
        super::super::read_entry_attributes(&folder_names).expect("the folder attributes read");
    assert_eq!(changed_folder_attributes, present_folder_attributes);
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch stream ends");
}

#[test]
fn a_root_answers_itself_as_its_watched_folder() {
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let root_names = if cfg!(windows) {
        vec!["C".to_string()]
    } else {
        Vec::new()
    };
    let FileServiceAnswer::Attributes {
        attributes,
        parent_folder,
        ..
    } = read_attributes_answer(&server, &root_names)
    else {
        panic!("the root has no attributes");
    };
    assert_eq!(attributes.entry_kind, FileEntryKind::Directory);
    assert_eq!(
        parent_folder,
        Some(Box::new(FolderWatchState {
            folder_attributes: attributes,
            change_watch_number: Some(1),
        }))
    );
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch stream ends");
}

#[test]
fn a_folder_with_more_entries_than_the_limit_is_refused_with_no_watch() {
    let directory = TempDir::new().expect("the directory makes");
    for entry_index in 0..3 {
        std::fs::write(directory.path().join(entry_index.to_string()), b"x")
            .expect("the file writes");
    }
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (watch_client, watch_thread) = start_watch_stream(&server);
    let list_with_limit = |maximum_entry_count| {
        let (mut client_end, server_end) = connected_pair();
        let served_server = Arc::clone(&server);
        let server_thread = std::thread::spawn(move || {
            serve_one_call(&served_server, server_end);
        });
        write_file_service_record(
            &mut client_end,
            &FileServiceCall::ListFolder {
                path_names: folder_names.clone(),
                maximum_entry_count: Some(maximum_entry_count),
                should_include_subfolders: false,
            },
        )
        .expect("the listing call writes");
        let _ = client_end.shutdown_write();
        let first_answer = read_answer_record(&mut client_end).expect("the first record reads");
        while read_answer_record(&mut client_end).is_ok() {}
        server_thread.join().expect("the call thread ends");
        first_answer
    };
    assert_eq!(
        list_with_limit(2),
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::TooManyEntries
        }
    );
    assert!(server
        .watch_registry
        .locked_registry
        .lock()
        .expect("the registry lock")
        .registry_state
        .folder_watch_by_folder_names
        .is_empty());
    let FileServiceAnswer::FolderEntries { entries, .. } = list_with_limit(3) else {
        panic!("a folder at the limit is refused");
    };
    assert_eq!(entries.len(), 3);
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    watch_thread.join().expect("the watch stream ends");
}

#[test]
fn a_repeated_content_change_waits_in_the_queue_once() {
    let change_of = |entry_name: &str, change_kind| QueuedChange::Entry {
        watch_number: 1,
        folder_path_names: vec!["folder".to_string()],
        entry_name: entry_name.to_string(),
        change_kind,
    };
    let change_queue = ConnectionChangeQueue::new();
    for (entry_name, change_kind) in [
        ("busy.log", EntryChangeKind::ContentChanged),
        ("busy.log", EntryChangeKind::ContentChanged),
        ("busy.log", EntryChangeKind::AttributesChanged),
        ("other", EntryChangeKind::ContentChanged),
        ("busy.log", EntryChangeKind::ContentChanged),
        ("made", EntryChangeKind::Created),
        ("made", EntryChangeKind::Created),
    ] {
        change_queue.push_change(change_of(entry_name, change_kind));
    }
    let queued_changes: Vec<QueuedChange> =
        change_queue.lock_queue().queued_changes.drain(..).collect();
    assert_eq!(
        queued_changes,
        [
            change_of("busy.log", EntryChangeKind::ContentChanged),
            change_of("busy.log", EntryChangeKind::AttributesChanged),
            change_of("other", EntryChangeKind::ContentChanged),
            change_of("busy.log", EntryChangeKind::ContentChanged),
            change_of("made", EntryChangeKind::Created),
            change_of("made", EntryChangeKind::Created),
        ]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_write_to_a_file_that_a_program_holds_open_is_reported_before_the_close() {
    use std::io::Write;
    // Whether the file stands before the folder is watched. A viewer reads
    // that one, and the watch hears of the other one when it is made.
    for is_made_before_watch in [true, false] {
        let directory = TempDir::new().expect("the directory makes");
        let folder_names = path_names_of(directory.path(), &[]);
        let make_file =
            || std::fs::File::create(directory.path().join("log.txt")).expect("the file is made");
        let early_file = is_made_before_watch.then(make_file);
        let server = create_watch_test_server(128);
        let (mut watch_client, watch_thread) = start_watch_stream(&server);
        assert!(list_folder_watch_number(&server, &folder_names).is_some());
        let mut open_file = match early_file {
            Some(early_file) => {
                let file_names = path_names_of(directory.path(), &["log.txt"]);
                server.watch_registry.follow_read_file(&file_names);
                early_file
            }
            None => {
                let new_file = make_file();
                read_watch_record_until(&mut watch_client, "the new file", |record| {
                    matches!(record, FileServiceWatchRecord::EntryChanged { .. })
                });
                new_file
            }
        };

        for expected_length in [5, 10] {
            open_file.write_all(b"line\n").expect("the file is written");
            read_watch_record_until(&mut watch_client, "the new bytes", |record| {
                matches!(
                    record,
                    FileServiceWatchRecord::EntryChanged {
                        entry_name,
                        attributes: Some(attributes),
                        ..
                    } if entry_name == "log.txt"
                        && attributes.file_length_bytes == expected_length
                )
            });
        }
        drop(open_file);
        let _ = watch_client.shutdown_write();
        drop(watch_client);
        watch_thread.join().expect("the watch stream ends");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_file_in_a_folder_with_no_watch_is_not_followed() {
    let directory = TempDir::new().expect("the directory makes");
    std::fs::write(directory.path().join("log.txt"), b"line").expect("the file writes");
    let server = create_watch_test_server(128);
    server
        .watch_registry
        .follow_read_file(&path_names_of(directory.path(), &["log.txt"]));
    server.watch_registry.follow_read_file(&[]);
    assert!(server.watch_registry.followed_files.get().is_none());
}
