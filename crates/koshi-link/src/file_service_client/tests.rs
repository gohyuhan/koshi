//! Tests for the viewer file service client: the running-call gate
//! and the answer-error mapping.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use koshi_ipc::file_service::FileServiceAnswer;

use super::*;

/// The 17th slot waits until a held guard drops.
#[test]
fn seventeenth_running_call_slot_waits_until_a_guard_drops() {
    let slots = Arc::new(RunningCallSlots::new());
    let mut guards = Vec::new();
    for _ in 0..MAX_RUNNING_CALL_COUNT {
        guards.push(slots.acquire().expect("the slot is free"));
    }
    let waiter_slots = Arc::clone(&slots);
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiter_handle = std::thread::spawn(move || {
        let guard = waiter_slots.acquire();
        sender.send(guard.is_some()).expect("the result sends");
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
    // Sixteen slots stand held again (fifteen plus the waiter's, now dropped, is fifteen).
    drop(guards);
}

/// Closing the slots wakes a waiter with no slot.
#[test]
fn closing_running_call_slots_wakes_a_waiter_with_none() {
    let slots = Arc::new(RunningCallSlots::new());
    let mut guards = Vec::new();
    for _ in 0..MAX_RUNNING_CALL_COUNT {
        guards.push(slots.acquire().expect("the slot is free"));
    }
    let waiter_slots = Arc::clone(&slots);
    let waiter_handle = std::thread::spawn(move || waiter_slots.acquire().is_some());
    std::thread::sleep(Duration::from_millis(100));
    slots.close();
    assert!(!waiter_handle.join().expect("the waiter ends"));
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
fn listed_folder_for_path_reuses_the_standing_folder_and_appends_a_new_one() {
    let mut listed_folders: Vec<ListedFolder> = Vec::new();
    listed_folder_for_path(&mut listed_folders, vec!["a".to_string()])
        .entries
        .push(koshi_ipc::file_service::FileServiceEntry {
            entry_name: "one".to_string(),
            attributes: placeholder_attributes(),
        });
    listed_folder_for_path(&mut listed_folders, vec!["a".to_string()])
        .entries
        .push(koshi_ipc::file_service::FileServiceEntry {
            entry_name: "two".to_string(),
            attributes: placeholder_attributes(),
        });
    listed_folder_for_path(&mut listed_folders, vec!["a".to_string(), "b".to_string()])
        .change_watch_number = Some(12);
    assert_eq!(listed_folders.len(), 2);
    assert_eq!(listed_folders[0].entries.len(), 2);
    assert_eq!(listed_folders[0].entries[0].entry_name, "one");
    assert_eq!(listed_folders[0].entries[1].entry_name, "two");
    assert_eq!(listed_folders[0].change_watch_number, None);
    assert_eq!(listed_folders[1].change_watch_number, Some(12));
}

fn placeholder_attributes() -> koshi_ipc::file_service::FileServiceAttributes {
    koshi_ipc::file_service::FileServiceAttributes {
        entry_kind: koshi_ipc::file_service::FileEntryKind::RegularFile,
        file_length_bytes: 3,
        file_version: "v1".to_string(),
        unix_mode: 0o644,
        modified_time_unix_ns: 7,
    }
}
