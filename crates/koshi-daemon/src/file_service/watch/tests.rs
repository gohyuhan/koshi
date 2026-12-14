//! Tests for file service change watches.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::super::watch::{self, ConnectionChangeQueue, QueuedChange};
use super::super::write::create_write_context;
use super::super::{create_call_server, serve_one_call, FileServiceCallServer};
use super::*;
use crate::file_service::tests::{connected_pair, path_names_of};
use koshi_ipc::file_service::{
    read_file_service_record, write_file_service_record, EntryChangeKind, FileEntryKind,
    FileServiceAnswer, FileServiceCall, FileServiceWatchRecord,
};
use koshi_ipc::forward_stream::StreamSocket;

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
    assert!(watch_number.is_some());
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
fn a_rescan_event_and_an_error_mark_every_connection_lost() {
    let registry = watch::create_watch_registry_with_limit(4);
    let first_connection = registry.register_connection();
    let second_connection = registry.register_connection();
    let rescan_event =
        notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
    registry.handle_notify_event(Ok(rescan_event));
    assert!(first_connection.change_queue.lock_queue().has_lost_changes);
    assert!(second_connection.change_queue.lock_queue().has_lost_changes);
    let error_connection = registry.register_connection();
    registry.handle_notify_event(Err(notify::Error::generic("the watch failed")));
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
    let registry_state = server
        .watch_registry
        .registry_state
        .lock()
        .expect("the registry lock");
    assert_eq!(registry_state.folder_watch_by_folder_names.len(), 0);
    assert_eq!(registry_state.folder_names_by_watch_path.len(), 0);
    assert_eq!(registry_state.change_queue_by_connection_number.len(), 0);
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
    let _ = watch_thread.join();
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
            .registry_state
            .lock()
            .expect("the registry lock")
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
            .registry_state
            .lock()
            .expect("the registry lock")
            .folder_watch_by_folder_names
            .len(),
        1
    );
    let _ = second_client.shutdown_write();
    drop(second_client);
    second_thread.join().expect("the second stream ends");
    assert_eq!(
        watch_registry
            .registry_state
            .lock()
            .expect("the registry lock")
            .folder_watch_by_folder_names
            .len(),
        0
    );
}
