//! Tests for the viewer file service client: the running-call gate,
//! the answer-error mapping, and the urgency of a call.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use koshi_ipc::file_service::{FileEntryKind, FileServiceAnswer};

use super::*;

/// A viewer engine linked to a router engine, and one open call stream on it:
/// the viewer engine, the router engine, the call's client end, the router's
/// end that its call handler took, the stream id, and the call's delivery.
fn open_linked_call_stream() -> (
    ForwardStreamEngine,
    ForwardStreamEngine,
    StreamSocket,
    StreamSocket,
    u32,
    CallDelivery,
) {
    let (
        viewer_engine,
        router_engine,
        client_end_socket,
        router_end_socket,
        stream_id,
        call_delivery,
    ) = open_linked_call_stream_with_handler(true);
    (
        viewer_engine,
        router_engine,
        client_end_socket,
        router_end_socket.unwrap(),
        stream_id,
        call_delivery,
    )
}

/// [`open_linked_call_stream`] with a router call handler that takes the
/// call when `should_take_call` stands, and refuses it otherwise. The router's
/// end is `None` for a refused call.
fn open_linked_call_stream_with_handler(
    should_take_call: bool,
) -> (
    ForwardStreamEngine,
    ForwardStreamEngine,
    StreamSocket,
    Option<StreamSocket>,
    u32,
    CallDelivery,
) {
    let (handler_socket_sender, handler_socket_receiver) = std::sync::mpsc::channel();
    let handler_socket_sender = Mutex::new(handler_socket_sender);
    let call_handler: koshi_ipc::forward_stream::CallStreamHandler =
        Arc::new(move |stream_socket: StreamSocket, _stream_kind| {
            should_take_call
                && handler_socket_sender
                    .lock()
                    .unwrap()
                    .send(stream_socket)
                    .is_ok()
        });
    let viewer_engine =
        ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None).unwrap();
    let router_engine =
        ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Router, Some(call_handler))
            .unwrap();
    let viewer_link_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let router_link_stream =
        std::net::TcpStream::connect(viewer_link_listener.local_addr().unwrap()).unwrap();
    let (viewer_link_stream, _) = viewer_link_listener.accept().unwrap();
    for (engine, link_stream) in [
        (&viewer_engine, &viewer_link_stream),
        (&router_engine, &router_link_stream),
    ] {
        let claimed_link_generation = engine.claim_link_generation().unwrap();
        let (frame_reader, frame_writer) =
            koshi_test_support::tcp_link::build_tcp_link_halves(link_stream);
        engine
            .attach_link(claimed_link_generation, frame_reader, frame_writer)
            .unwrap();
    }
    let (engine_end_socket, client_end_socket) = create_client_socket_pair().unwrap();
    let (stream_id, call_delivery) = viewer_engine
        .open_call_stream(
            split_stream_socket(engine_end_socket).unwrap(),
            StreamUrgency::Foreground,
            FileServiceCall::ListRoots,
        )
        .unwrap();
    let router_end_socket = should_take_call.then(|| {
        handler_socket_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
    });
    (
        viewer_engine,
        router_engine,
        client_end_socket,
        router_end_socket,
        stream_id,
        call_delivery,
    )
}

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
        entry_times: EntryTimes::default(),
    };
    let padding = MAX_CALL_RECORD_BYTE_COUNT as usize - serde_json::to_vec(&call).unwrap().len();
    if let FileServiceCall::WriteSessionFile { base_version, .. } = &mut call {
        *base_version = "v".repeat(padding);
    }
    assert_eq!(check_call_record_length(&call), Ok(()));
    if let FileServiceCall::WriteSessionFile { base_version, .. } = &mut call {
        base_version.push('v');
    }
    assert_eq!(
        check_call_record_length(&call),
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
        Some(FileServiceCallError::NotSent(
            CallNotSentReason::ConnectionEnded
        ))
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
        attributes: listed_entry(String::new()).attributes,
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
    let (viewer_engine, _router_engine, socket, mut peer, stream_id, call_delivery) =
        open_linked_call_stream();
    #[cfg(unix)]
    socket.set_non_blocking(true).unwrap();
    let deadline = Instant::now() + CALL_TIMEOUT_DURATION;
    let mut stream = CallStreamSocket {
        socket,
        engine: viewer_engine,
        stream_id,
        call_delivery,
        deadline: Some(deadline),
        call_urgency: CallUrgency::FOREGROUND,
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
        Some(FileServiceCallError::NotSent(
            CallNotSentReason::SlotWaitTimedOut
        ))
    );
}

#[test]
fn oversized_range_head_is_rejected_before_writing_bytes() {
    let mut wire = Vec::new();
    write_answer_record(
        &mut wire,
        FileServiceAnswer::RangeHead {
            file_version: "v1".into(),
            byte_count: 9,
        },
    );
    let mut bytes = vec![7];
    assert_eq!(
        read_range_answer(&mut wire.as_slice(), &AtomicU64::new(0), 8, &mut bytes).err(),
        Some(malformed_answer("range exceeds the requested byte count"))
    );
    assert_eq!(bytes, [7]);
}

/// Write the answer of one whole file to `wire`.
fn write_file_answer(wire: &mut Vec<u8>, file_version: &str, file_bytes: &[u8]) {
    write_answer_record(
        wire,
        FileServiceAnswer::RangeHead {
            file_version: file_version.into(),
            byte_count: file_bytes.len() as u64,
        },
    );
    wire.extend_from_slice(file_bytes);
    write_answer_record(
        wire,
        FileServiceAnswer::RangeTrailer {
            file_version: file_version.into(),
            file_byte_count: file_bytes.len() as u64,
        },
    );
}

/// Read the answers of the files `src/a`, `src/b` and `docs/a` from `wire`: each
/// path with its version and bytes or its refusal, and how the call ended.
#[allow(clippy::type_complexity)]
fn read_three_file_answers(
    wire: &[u8],
) -> (
    Vec<(String, Result<(String, Vec<u8>), FileServiceRefusal>)>,
    Result<(), FileServiceCallError>,
) {
    let make_folder = |folder_name: &str, file_names: &[&str]| SmallFilesOfFolder {
        folder_path_names: vec![folder_name.to_string()],
        file_names: file_names.iter().map(|name| name.to_string()).collect(),
    };
    let mut file_answers = Vec::new();
    let call_result = read_small_file_answers(
        &mut &wire[..],
        &AtomicU64::new(0),
        &[make_folder("src", &["a", "b"]), make_folder("docs", &["a"])],
        &mut |path_names, file_answer| {
            file_answers.push((
                path_names.join("/"),
                file_answer.map(|(range_answer, file_bytes)| {
                    (range_answer.head_file_version, file_bytes.to_vec())
                }),
            ));
        },
    );
    (file_answers, call_result)
}

#[test]
fn small_file_answers_go_on_after_a_refusal_before_and_after_the_bytes_of_a_file() {
    let mut wire = Vec::new();
    write_answer_record(
        &mut wire,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::NotFound,
        },
    );
    write_answer_record(
        &mut wire,
        FileServiceAnswer::RangeHead {
            file_version: "v1".into(),
            byte_count: 3,
        },
    );
    wire.extend_from_slice(&[0; 3]);
    write_answer_record(
        &mut wire,
        FileServiceAnswer::Refused {
            refusal: FileServiceRefusal::PermissionDenied,
        },
    );
    write_file_answer(&mut wire, "v2", b"docs");
    assert_eq!(
        read_three_file_answers(&wire),
        (
            vec![
                ("src/a".to_string(), Err(FileServiceRefusal::NotFound)),
                (
                    "src/b".to_string(),
                    Err(FileServiceRefusal::PermissionDenied)
                ),
                (
                    "docs/a".to_string(),
                    Ok(("v2".to_string(), b"docs".to_vec()))
                ),
            ],
            Ok(())
        )
    );
}

#[test]
fn a_cut_small_files_answer_gives_each_file_before_the_cut() {
    let mut wire = Vec::new();
    write_file_answer(&mut wire, "v1", b"whole");
    let first_file_byte_count = wire.len();
    write_file_answer(&mut wire, "v1", b"cut");
    for cut_byte_count in [first_file_byte_count, wire.len() - 1] {
        assert_eq!(
            read_three_file_answers(&wire[..cut_byte_count]),
            (
                vec![(
                    "src/a".to_string(),
                    Ok(("v1".to_string(), b"whole".to_vec()))
                )],
                Err(FileServiceCallError::ConnectionEnded)
            )
        );
    }
}

#[test]
fn listing_rejects_a_duplicate_folder() {
    let mut wire = Vec::new();
    for _ in 0..2 {
        write_answer_record(
            &mut wire,
            FileServiceAnswer::FolderListed {
                folder_path_names: vec![],
                folder: make_unwatched_folder(),
            },
        );
    }
    assert_eq!(
        read_listing(wire.as_slice(), &AtomicU64::new(0), &[]).err(),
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
            write_answer_record(&mut wire, answer);
        }
        read_listing(wire.as_slice(), &AtomicU64::new(0), &[])
            .map(|listed_folders| listed_folders.len())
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

/// Write one answer record with the answer number 0.
fn write_answer_record(wire: &mut Vec<u8>, answer: FileServiceAnswer) {
    let numbered_answer = NumberedAnswer {
        answer_number: 0,
        answer,
    };
    write_file_service_record(wire, &numbered_answer).expect("the answer writes");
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
        write_answer_record(
            wire,
            FileServiceAnswer::FolderEntries {
                folder_path_names: folder_path_names.to_vec(),
                entries,
                unrepresentable_entry_names: Vec::new(),
            },
        );
        written_count += record_count;
    }
}

#[test]
fn listing_accepts_a_requested_folder_larger_than_the_subtree_limit() {
    let mut wire = Vec::new();
    let entry_count = 200_001;
    write_entries_records(&mut wire, &[], entry_count, 0);
    write_answer_record(
        &mut wire,
        FileServiceAnswer::FolderListed {
            folder_path_names: Vec::new(),
            folder: make_unwatched_folder(),
        },
    );
    write_answer_record(&mut wire, FileServiceAnswer::ListingEnd);
    let listed_folders =
        read_listing(wire.as_slice(), &AtomicU64::new(0), &[]).expect("the listing reads");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].entries.len(), entry_count);
}

#[test]
fn listing_rejects_subfolder_entries_past_the_subtree_budget() {
    let mut wire = Vec::new();
    write_entries_records(&mut wire, &[], 1, 0);
    write_answer_record(
        &mut wire,
        FileServiceAnswer::FolderListed {
            folder_path_names: Vec::new(),
            folder: make_unwatched_folder(),
        },
    );
    let subfolder_names = vec!["sub".to_string()];
    write_entries_records(
        &mut wire,
        &subfolder_names,
        MAX_SUBFOLDER_ENTRY_COUNT + 1,
        0,
    );
    write_answer_record(
        &mut wire,
        FileServiceAnswer::FolderListed {
            folder_path_names: subfolder_names,
            folder: make_unwatched_folder(),
        },
    );
    assert_eq!(
        read_listing(wire.as_slice(), &AtomicU64::new(0), &[]).err(),
        Some(malformed_answer("subtree exceeds the entry count"))
    );
}

#[test]
fn listing_accepts_an_empty_subfolder_after_the_subtree_budget_is_used_up() {
    let mut wire = Vec::new();
    write_entries_records(&mut wire, &[], 2, 0);
    write_answer_record(
        &mut wire,
        FileServiceAnswer::FolderListed {
            folder_path_names: Vec::new(),
            folder: make_unwatched_folder(),
        },
    );
    let full_subfolder_names = vec!["full".to_string()];
    write_entries_records(
        &mut wire,
        &full_subfolder_names,
        MAX_SUBFOLDER_ENTRY_COUNT - 2,
        0,
    );
    let empty_subfolder_names = vec!["empty".to_string()];
    for subfolder_names in [&full_subfolder_names, &empty_subfolder_names] {
        write_answer_record(
            &mut wire,
            FileServiceAnswer::FolderListed {
                folder_path_names: subfolder_names.clone(),
                folder: make_unwatched_folder(),
            },
        );
    }
    write_answer_record(&mut wire, FileServiceAnswer::ListingEnd);
    let listed_entry_counts: Vec<(Vec<String>, usize)> =
        read_listing(wire.as_slice(), &AtomicU64::new(0), &[])
            .expect("the listing reads")
            .into_iter()
            .map(|listed_folder| (listed_folder.folder_path_names, listed_folder.entries.len()))
            .collect();
    assert_eq!(
        listed_entry_counts,
        vec![
            (Vec::new(), 2),
            (full_subfolder_names, MAX_SUBFOLDER_ENTRY_COUNT - 2),
            (empty_subfolder_names, 0),
        ]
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
    write_answer_record(
        &mut wire,
        FileServiceAnswer::FolderListed {
            folder_path_names: drive_path_names.clone(),
            folder: make_unwatched_folder(),
        },
    );
    write_answer_record(&mut wire, FileServiceAnswer::ListingEnd);
    let listed_folders = read_listing(wire.as_slice(), &AtomicU64::new(0), &drive_path_names)
        .expect("the listing reads");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].folder_path_names, drive_path_names);
}

#[test]
fn an_answer_with_a_lower_number_does_not_lower_the_last_answer_number() {
    let last_answer_number = AtomicU64::new(0);
    for (answer_number, expected_last_number) in [(4, 4), (3, 4), (5, 5)] {
        let mut wire = Vec::new();
        let numbered_answer = NumberedAnswer {
            answer_number,
            answer: FileServiceAnswer::Deleted,
        };
        write_file_service_record(&mut wire, &numbered_answer).expect("the answer writes");
        assert_eq!(
            read_answer(&mut wire.as_slice(), &last_answer_number),
            Ok(FileServiceAnswer::Deleted)
        );
        assert_eq!(
            last_answer_number.load(Ordering::SeqCst),
            expected_last_number
        );
    }
}

#[test]
fn a_raise_makes_a_background_call_and_each_of_its_clones_foreground() {
    let call_urgency = CallUrgency::background();
    let call_urgency_clone = call_urgency.clone();
    let other_call_urgency = CallUrgency::background();
    assert_eq!(call_urgency.get_stream_urgency(), StreamUrgency::Background);

    call_urgency_clone.raise();

    assert_eq!(
        [&call_urgency, &call_urgency_clone, &other_call_urgency]
            .map(CallUrgency::get_stream_urgency),
        [
            StreamUrgency::Foreground,
            StreamUrgency::Foreground,
            StreamUrgency::Background
        ]
    );
    CallUrgency::FOREGROUND.raise();
    assert_eq!(
        CallUrgency::FOREGROUND.get_stream_urgency(),
        StreamUrgency::Foreground
    );
}

#[test]
fn the_end_of_a_call_stream_forgets_the_stream_of_its_background_call() {
    let (engine, _router_engine, socket, _peer, stream_id, call_delivery) =
        open_linked_call_stream();
    let call_urgency = CallUrgency::background();
    let background_call = call_urgency.background_call.clone().unwrap();
    lock_background_call(&background_call).open_stream = Some((engine.clone(), stream_id));
    let deadline = Instant::now() + CALL_TIMEOUT_DURATION;
    let stream = CallStreamSocket {
        socket,
        engine,
        stream_id,
        call_delivery,
        deadline: Some(deadline),
        call_urgency,
        _slot_guard: Arc::new(RunningCallSlots::new()).acquire(deadline).unwrap(),
    };

    drop(stream);

    assert!(lock_background_call(&background_call).open_stream.is_none());
}

#[test]
fn a_call_desk_refuses_before_it_runs_ends_as_a_call_desk_never_got() {
    let (viewer_engine, _router_engine, socket, _router_end, stream_id, call_delivery) =
        open_linked_call_stream_with_handler(false);
    #[cfg(unix)]
    socket.set_non_blocking(true).unwrap();
    let deadline = Instant::now() + CALL_TIMEOUT_DURATION;
    let mut stream = CallStreamSocket {
        socket,
        engine: viewer_engine,
        stream_id,
        call_delivery,
        deadline: Some(deadline),
        call_urgency: CallUrgency::FOREGROUND,
        _slot_guard: Arc::new(RunningCallSlots::new()).acquire(deadline).unwrap(),
    };

    let call_error = read_answer(&mut stream, &AtomicU64::new(0)).unwrap_err();

    assert_eq!(
        call_error,
        FileServiceCallError::NotSent(CallNotSentReason::StreamRefused(
            StreamRefusal::ConnectFailed
        ))
    );
    assert!(call_error.is_unsent());
}

#[test]
fn a_step_error_that_carries_a_not_sent_reason_reads_as_not_sent() {
    let read_error = io::Error::other(CallNotSentError {
        not_sent_reason: CallNotSentReason::SendWaitTimedOut,
    });

    assert_eq!(
        call_read_error(&read_error),
        FileServiceCallError::NotSent(CallNotSentReason::SendWaitTimedOut)
    );
}
