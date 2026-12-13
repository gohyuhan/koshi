//! Tests for file service change watches.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::super::watch::{self, ConnectionChangeQueue, QueuedChange};
use super::super::{create_call_server, serve_one_call, FileServiceCallServer};
use super::*;
use crate::file_service::tests::{connected_pair, path_names_of};
use koshi_ipc::file_service::{
    read_file_service_record, write_file_service_record, EntryChangeKind, FileEntryKind,
    FileServiceAnswer, FileServiceCall, FileServiceWatchRecord,
};
use koshi_ipc::forward_stream::StreamSocket;

fn create_watch_test_server(watch_limit: usize) -> Arc<FileServiceCallServer> {
    let watch_registry = watch::with_watch_limit(watch_limit);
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
) -> (StreamSocket, std::thread::JoinHandle<()>) {
    let (client_end, server_end) = connected_pair();
    client_end
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("the read timeout sets");
    let served_server = Arc::clone(server);
    let server_thread = std::thread::spawn(move || {
        watch::serve_watch_stream(&served_server, server_end);
    });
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
        },
    )
    .expect("the listing call writes");
    let _ = client_end.shutdown_write();
    let mut found_number: Option<u64> = None;
    loop {
        let answer: FileServiceAnswer =
            read_file_service_record(&mut client_end).expect("the listing record reads");
        match answer {
            FileServiceAnswer::FolderListed {
                change_watch_number,
                ..
            } => {
                found_number = change_watch_number;
            }
            FileServiceAnswer::ListingEnd | FileServiceAnswer::Refused { .. } => break,
            _ => {}
        }
    }
    server_thread.join().expect("the listing thread ends");
    found_number
}

fn read_watch_record_until(
    client_end: &mut StreamSocket,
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
    assert!(is_trusted_linux_file_system_type(0x1021_994));
    assert!(is_trusted_linux_file_system_type(ZFS_SUPER_MAGIC_NUMBER));
    assert!(!is_trusted_linux_file_system_type(0x6969_6973));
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
    assert!(watch_number.is_some());
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[cfg(target_os = "linux")]
#[test]
fn a_proc_listing_gets_no_watch_number() {
    let server = create_watch_test_server(128);
    let (_watch_client, watch_thread) = start_watch_stream(&server);
    assert_eq!(
        list_folder_watch_number(&server, &["proc".to_string(), "self".to_string()]),
        None
    );
    let _ = watch_thread.join();
}

#[test]
fn a_created_file_arrives_as_entry_changed_with_attributes() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_names = path_names_of(directory.path(), &[]);
    let server = create_watch_test_server(128);
    let (mut watch_client, watch_thread) = start_watch_stream(&server);
    let watch_number = list_folder_watch_number(&server, &folder_names).expect("the watch number");
    std::fs::write(directory.path().join("made.txt"), b"hi").expect("the file writes");
    let record = read_watch_record_until(
        &mut watch_client,
        "the created entry",
        |record| matches!(record, FileServiceWatchRecord::EntryChanged { entry_name, change_kind: EntryChangeKind::Created, .. } if entry_name == "made.txt"),
    );
    match record {
        FileServiceWatchRecord::EntryChanged {
            watch_number: seen_number,
            folder_path_names: seen_folder,
            entry_name,
            change_kind,
            attributes,
        } => {
            assert_eq!(seen_number, watch_number);
            assert_eq!(seen_folder, folder_names);
            assert_eq!(entry_name, "made.txt");
            assert_eq!(change_kind, EntryChangeKind::Created);
            let attributes = attributes.expect("the attributes stand");
            assert_eq!(attributes.entry_kind, FileEntryKind::RegularFile);
            assert_eq!(attributes.file_length_bytes, 2);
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
        },
    )
    .expect("the listing writes");
    let _ = client_end.shutdown_write();
    let mut watch_numbers: Vec<Option<u64>> = Vec::new();
    loop {
        let answer: FileServiceAnswer =
            read_file_service_record(&mut client_end).expect("the listing record reads");
        match answer {
            FileServiceAnswer::FolderListed {
                change_watch_number,
                ..
            } => watch_numbers.push(change_watch_number),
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

#[test]
fn a_rescan_event_and_an_error_read_lost() {
    let registry = watch::with_watch_limit(4);
    let change_queue = ConnectionChangeQueue::new();
    let rescan_event =
        notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
    registry.handle_notify_event(&change_queue, &Ok(rescan_event));
    {
        let queue_state = change_queue.lock_queue();
        assert!(queue_state.has_lost_changes);
    }
    let error_queue = ConnectionChangeQueue::new();
    let watch_error = notify::Error::generic("the watch failed");
    registry.handle_notify_event(&error_queue, &Err(watch_error));
    let queue_state = error_queue.lock_queue();
    assert!(queue_state.has_lost_changes);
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
    let _ = watch_thread.join();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (watch_count, connection_count) = {
            let registry_state = server
                .watch_registry
                .registry_state
                .lock()
                .expect("the registry lock");
            (
                registry_state.watch_by_number.len(),
                registry_state.connection_by_number.len(),
            )
        };
        if watch_count == 0 && connection_count == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the registry still holds the ended connection"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_listing_of_a_folder_with_300_subfolders_takes_one_update_paths_batch() {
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
    assert_eq!(batches_after, batches_before + 1);
    let _ = watch_client.shutdown_write();
    drop(watch_client);
    let _ = watch_thread.join();
}

#[test]
fn a_flood_of_changes_on_a_real_watch_stream_answers_watches_lost_and_then_nothing() {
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
    // Creates "after-lost.txt" while no watch stands, lists the folder
    // again, then creates a marker file. The marker change arrives with no
    // change for "after-lost.txt" before it.
    std::fs::write(directory.path().join("after-lost.txt"), b"x").expect("the later file writes");
    let _relisted_number =
        list_folder_watch_number(&server, &folder_names).expect("the relist number");
    std::fs::write(directory.path().join("marker.txt"), b"x").expect("the marker writes");
    let marker_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let record: FileServiceWatchRecord =
            read_file_service_record(&mut watch_client).expect("the watch record reads");
        match &record {
            FileServiceWatchRecord::EntryChanged { entry_name, .. }
                if entry_name == "after-lost.txt" =>
            {
                panic!("a change after WatchesLost arrived: {record:?}");
            }
            FileServiceWatchRecord::EntryChanged {
                entry_name,
                change_kind: EntryChangeKind::Created,
                ..
            } if entry_name == "marker.txt" => {
                break;
            }
            _ => {}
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
