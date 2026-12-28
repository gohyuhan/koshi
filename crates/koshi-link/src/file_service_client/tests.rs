//! Tests for the viewer file service client: the running-call gate
//! and the answer-error mapping.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use koshi_ipc::file_service::{FileEntryKind, FileServiceAnswer};

use super::*;

/// The 17th slot waits until a held guard drops.
#[test]
fn call_record_accepts_the_exact_cap_and_rejects_one_extra_byte() {
    let mut call = FileServiceCall::WriteSessionFile {
        path_names: vec!["file".into()],
        base_version: String::new(),
        file_length_bytes: 1,
        written_ranges: vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 1,
        }],
    };
    let padding = MAX_CALL_RECORD_BYTE_COUNT as usize - serde_json::to_vec(&call).unwrap().len();
    if let FileServiceCall::WriteSessionFile { base_version, .. } = &mut call {
        *base_version = "v".repeat(padding);
    }
    let record = encode_call_record(&call).unwrap();
    assert_eq!(
        read_file_service_record::<FileServiceCall>(&mut record.as_slice()).unwrap(),
        call
    );
    if let FileServiceCall::WriteSessionFile { base_version, .. } = &mut call {
        base_version.push('v');
    }
    assert_eq!(
        encode_call_record(&call),
        Err(FileServiceCallError::Refused(
            FileServiceRefusal::InvalidWrittenRanges
        ))
    );
}

#[test]
fn seventeenth_running_call_slot_waits_until_a_guard_drops() {
    let slots = Arc::new(RunningCallSlots::new());
    let mut guards = Vec::new();
    for _ in 0..MAX_RUNNING_CALL_COUNT {
        guards.push(
            slots
                .acquire(Instant::now() + CALL_TIMEOUT_DURATION)
                .expect("the slot is free"),
        );
    }
    let waiter_slots = Arc::clone(&slots);
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiter_handle = std::thread::spawn(move || {
        let guard = waiter_slots.acquire(Instant::now() + CALL_TIMEOUT_DURATION);
        sender.send(guard.is_ok()).expect("the result sends");
        // The guard drops at the end of the closure scope after the send.
        drop(guard);
    });
    // The waiter holds no slot while every slot stands taken.
    assert_eq!(
        receiver.recv_timeout(Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    drop(guards.pop());
    assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(true));
    waiter_handle.join().expect("the waiter ends");
    drop(guards);
}

/// Closing the slots wakes a waiter with a connection error.
#[test]
fn closing_running_call_slots_wakes_a_waiter_with_connection_ended() {
    let slots = Arc::new(RunningCallSlots::new());
    let mut guards = Vec::new();
    for _ in 0..MAX_RUNNING_CALL_COUNT {
        guards.push(
            slots
                .acquire(Instant::now() + CALL_TIMEOUT_DURATION)
                .expect("the slot is free"),
        );
    }
    let waiter_slots = Arc::clone(&slots);
    let waiter_handle = std::thread::spawn(move || {
        waiter_slots
            .acquire(Instant::now() + CALL_TIMEOUT_DURATION)
            .err()
    });
    slots.close();
    assert_eq!(
        waiter_handle.join().expect("the waiter ends"),
        Some(FileServiceCallError::ConnectionEnded)
    );
    drop(guards);
}

#[test]
fn eof_read_error_maps_to_connection_ended() {
    let read_error = io::Error::new(io::ErrorKind::UnexpectedEof, "cut short");
    assert_eq!(
        call_read_error(&read_error),
        FileServiceCallError::ConnectionEnded
    );
}

#[test]
fn timed_out_read_error_maps_to_call_timed_out() {
    let read_error = io::Error::new(io::ErrorKind::TimedOut, "too slow");
    assert_eq!(
        call_read_error(&read_error),
        FileServiceCallError::CallTimedOut
    );
}

#[test]
fn would_block_read_error_maps_to_call_timed_out() {
    let read_error = io::Error::new(io::ErrorKind::WouldBlock, "too slow");
    assert_eq!(
        call_read_error(&read_error),
        FileServiceCallError::CallTimedOut
    );
}

#[test]
fn invalid_data_read_error_maps_to_malformed_answer_with_exact_detail() {
    let read_error = io::Error::new(io::ErrorKind::InvalidData, "the record is past the cap");
    assert_eq!(
        call_read_error(&read_error),
        FileServiceCallError::MalformedAnswer {
            error_detail: "the record is past the cap".to_string(),
        }
    );
}

#[test]
fn other_read_error_maps_to_connection_ended() {
    let read_error = io::Error::new(io::ErrorKind::BrokenPipe, "gone");
    assert_eq!(
        call_read_error(&read_error),
        FileServiceCallError::ConnectionEnded
    );
}

#[test]
fn unexpected_roots_answer_names_roots_variant() {
    let answer = FileServiceAnswer::Roots {
        root_path_name_lists: vec![Vec::new()],
    };
    assert_eq!(
        unexpected_answer_error(&answer),
        FileServiceCallError::MalformedAnswer {
            error_detail: "unexpected answer variant Roots".to_string(),
        }
    );
}

#[test]
fn unexpected_saved_answer_names_saved_variant() {
    let answer = FileServiceAnswer::Saved {
        new_version: "v9".to_string(),
    };
    assert_eq!(
        unexpected_answer_error(&answer),
        FileServiceCallError::MalformedAnswer {
            error_detail: "unexpected answer variant Saved".to_string(),
        }
    );
}

#[test]
fn a_closed_peer_leaves_its_complete_answer_readable() {
    let (mut peer, socket) = create_client_socket_pair().unwrap();
    #[cfg(unix)]
    socket.set_non_blocking(true).unwrap();
    let deadline = Instant::now() + CALL_TIMEOUT_DURATION;
    let mut stream = CallStreamSocket {
        socket,
        deadline: Some(deadline),
        _slot_guard: Arc::new(RunningCallSlots::new()).acquire(deadline).unwrap(),
    };
    stream.socket.shutdown_write().unwrap();
    peer.write_all(b"abcdef").unwrap();
    drop(peer);
    let mut bytes = [0; 6];
    stream.read_exact(&mut bytes[..2]).unwrap();
    stream.read_exact(&mut bytes[2..]).unwrap();
    assert_eq!(&bytes, b"abcdef");
    assert_eq!(stream.read(&mut bytes).unwrap(), 0);
}

#[test]
fn expired_slot_deadline_rejects_the_call_even_with_free_slots() {
    let slots = Arc::new(RunningCallSlots::new());
    assert_eq!(
        slots.acquire(Instant::now()).err(),
        Some(FileServiceCallError::CallTimedOut)
    );
}

#[test]
fn oversized_range_head_is_rejected_before_writing_bytes() {
    let mut wire = Vec::new();
    write_file_service_record(
        &mut wire,
        &FileServiceAnswer::RangeHead {
            file_version: "v1".into(),
            byte_count: 9,
        },
    )
    .unwrap();
    let mut bytes = vec![7];
    assert_eq!(
        read_range_answer(&mut wire.as_slice(), 8, &mut bytes).err(),
        Some(malformed_answer("range exceeds the requested byte count"))
    );
    assert_eq!(bytes, [7]);
}

#[test]
fn listing_rejects_a_duplicate_folder() {
    let mut wire = Vec::new();
    for _ in 0..2 {
        write_file_service_record(
            &mut wire,
            &FileServiceAnswer::FolderListed {
                folder_path_names: vec![],
                folder: make_unwatched_folder(),
            },
        )
        .unwrap();
    }
    assert_eq!(
        read_listing(wire.as_slice(), &[]).err(),
        Some(malformed_answer("invalid or repeated listed folder"))
    );
}

#[test]
fn listing_rejects_a_name_past_its_byte_limit() {
    let read_folder = |entries: Vec<FileServiceEntry>, unrepresentable_entry_names: Vec<String>| {
        let mut wire = Vec::new();
        for answer in [
            FileServiceAnswer::FolderEntries {
                folder_path_names: Vec::new(),
                entries,
                unrepresentable_entry_names,
            },
            FileServiceAnswer::FolderListed {
                folder_path_names: Vec::new(),
                folder: make_unwatched_folder(),
            },
            FileServiceAnswer::ListingEnd,
        ] {
            write_file_service_record(&mut wire, &answer).expect("the answer writes");
        }
        read_listing(wire.as_slice(), &[]).map(|listed_folders| listed_folders.len())
    };
    let longest_name = "a".repeat(MAX_ENTRY_NAME_BYTE_COUNT);
    let longest_unrepresentable_name = "a".repeat(MAX_UNREPRESENTABLE_NAME_BYTE_COUNT);
    assert_eq!(
        read_folder(
            vec![listed_entry(longest_name.clone())],
            vec![longest_unrepresentable_name.clone()]
        ),
        Ok(1)
    );
    assert_eq!(
        read_folder(vec![listed_entry(format!("{longest_name}a"))], Vec::new()),
        Err(malformed_answer("invalid listed name"))
    );
    assert_eq!(
        read_folder(Vec::new(), vec![format!("{longest_unrepresentable_name}a")]),
        Err(malformed_answer("an unrepresentable name is too long"))
    );
}

#[test]
fn an_answered_entry_name_that_no_path_can_hold_is_rejected() {
    let read_answered_name = |path_names: &[String], entry_name: &str| {
        let answer = FileServiceAnswer::Attributes {
            entry_name: entry_name.to_string(),
            attributes: listed_entry(String::new()).attributes,
            parent_folder: Some(Box::new(make_unwatched_folder())),
        };
        build_entry_state_answer(path_names, answer).map(|entry_state| {
            entry_state
                .entry_attributes_answer
                .map(|entry_attributes| entry_attributes.entry_name)
        })
    };
    let file_path_names = ["docs".to_string(), "Notes.md".to_string()];
    assert_eq!(
        read_answered_name(&file_path_names, "notes.md"),
        Ok(Some("notes.md".to_string()))
    );
    assert_eq!(read_answered_name(&[], ""), Ok(Some(String::new())));
    let too_long_name = "a".repeat(MAX_ENTRY_NAME_BYTE_COUNT + 1);
    for invalid_name in ["", "..", "a/b", &too_long_name] {
        assert_eq!(
            read_answered_name(&file_path_names, invalid_name),
            Err(malformed_answer("invalid entry name"))
        );
    }
    assert_eq!(
        read_answered_name(&[], "docs"),
        Err(malformed_answer("invalid entry name"))
    );
}

fn make_unwatched_folder() -> FolderWatchState {
    FolderWatchState {
        folder_attributes: listed_entry(String::new()).attributes,
        change_watch_number: None,
    }
}

fn listed_entry(entry_name: String) -> FileServiceEntry {
    FileServiceEntry {
        entry_name,
        attributes: FileServiceAttributes {
            entry_kind: FileEntryKind::RegularFile,
            file_length_bytes: 0,
            file_version: "v1".to_string(),
            unix_mode: 0,
            modified_time_unix_ns: 0,
            entry_identity_key: "identity-1".to_string(),
        },
    }
}

fn write_entries_records(
    wire: &mut Vec<u8>,
    folder_path_names: &[String],
    entry_count: usize,
    first_entry_index: usize,
) {
    let mut written_count = 0;
    while written_count < entry_count {
        let record_count = (entry_count - written_count).min(MAX_LISTED_NAME_COUNT_PER_RECORD);
        let entries = (0..record_count)
            .map(|record_index| {
                listed_entry(format!(
                    "entry-{}",
                    first_entry_index + written_count + record_index
                ))
            })
            .collect();
        write_file_service_record(
            wire,
            &FileServiceAnswer::FolderEntries {
                folder_path_names: folder_path_names.to_vec(),
                entries,
                unrepresentable_entry_names: Vec::new(),
            },
        )
        .unwrap();
        written_count += record_count;
    }
}

#[test]
fn listing_accepts_a_requested_folder_larger_than_the_subtree_limit() {
    let mut wire = Vec::new();
    let entry_count = 200_001;
    write_entries_records(&mut wire, &[], entry_count, 0);
    write_file_service_record(
        &mut wire,
        &FileServiceAnswer::FolderListed {
            folder_path_names: Vec::new(),
            folder: make_unwatched_folder(),
        },
    )
    .unwrap();
    write_file_service_record(&mut wire, &FileServiceAnswer::ListingEnd).unwrap();
    let listed_folders = read_listing(wire.as_slice(), &[]).expect("the listing reads");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].entries.len(), entry_count);
}

#[test]
fn listing_rejects_subfolder_entries_past_the_subtree_budget() {
    let mut wire = Vec::new();
    write_entries_records(&mut wire, &[], 1, 0);
    write_file_service_record(
        &mut wire,
        &FileServiceAnswer::FolderListed {
            folder_path_names: Vec::new(),
            folder: make_unwatched_folder(),
        },
    )
    .unwrap();
    let subfolder_names = vec!["sub".to_string()];
    write_entries_records(
        &mut wire,
        &subfolder_names,
        MAX_SUBFOLDER_ENTRY_COUNT + 1,
        0,
    );
    write_file_service_record(
        &mut wire,
        &FileServiceAnswer::FolderListed {
            folder_path_names: subfolder_names,
            folder: make_unwatched_folder(),
        },
    )
    .unwrap();
    assert_eq!(
        read_listing(wire.as_slice(), &[]).err(),
        Some(malformed_answer("subtree exceeds the entry count"))
    );
}

#[test]
fn canonical_requested_path_uppercases_a_drive_letter_only_with_drive_roots() {
    let lowercase_drive_path = vec!["c".to_string(), "Users".to_string()];
    assert_eq!(
        canonical_requested_path(&lowercase_drive_path, true).unwrap(),
        vec!["C".to_string(), "Users".to_string()]
    );
    assert_eq!(
        canonical_requested_path(&lowercase_drive_path, false).unwrap(),
        lowercase_drive_path
    );
}

#[test]
fn listing_accepts_a_drive_root_answer_with_a_canonical_drive_letter() {
    let mut wire = Vec::new();
    let drive_path_names = vec!["C".to_string()];
    write_entries_records(&mut wire, &drive_path_names, 1, 0);
    write_file_service_record(
        &mut wire,
        &FileServiceAnswer::FolderListed {
            folder_path_names: drive_path_names.clone(),
            folder: make_unwatched_folder(),
        },
    )
    .unwrap();
    write_file_service_record(&mut wire, &FileServiceAnswer::ListingEnd).unwrap();
    let listed_folders =
        read_listing(wire.as_slice(), &drive_path_names).expect("the listing reads");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].folder_path_names, drive_path_names);
}
