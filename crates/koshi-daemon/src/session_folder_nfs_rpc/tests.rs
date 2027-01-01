//! Tests for the macOS NFSv3 session folder server.

use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::session_folder::OutboxEntryState;
use koshi_ipc::file_service::NotWritableReason;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_INDEX: AtomicU64 = AtomicU64::new(1);

fn make_temp_directory() -> PathBuf {
    let index = NEXT_TEMP_INDEX.fetch_add(1, Ordering::SeqCst);
    let directory =
        std::env::temp_dir().join(format!("koshi-nfs-test-{}-{index}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).expect("temp directory");
    directory
}

fn make_shared(state_directory: &Path, write_verifier: u64) -> SharedServer {
    let saved_server = koshi_ipc::remote_servers::SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: koshi_ipc::remote_servers::ServerAddresses::from_single_address(
            "desk.server:7654".to_string(),
        ),
        last_reached_address: None,
        connection_token: koshi_ipc::protocol::ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: std::time::SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    let folder = SessionFolder::open(state_directory, &saved_server).expect("open folder");
    SharedServer::new(Arc::new(folder), write_verifier)
}

fn write_u32(bytes: &mut Vec<u8>, encoded_number: u32) {
    bytes.extend_from_slice(&encoded_number.to_be_bytes());
}

fn build_nfs_rpc_record(transaction_id: u32, procedure: u32, user_id: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_u32(&mut bytes, transaction_id);
    write_u32(&mut bytes, 0);
    write_u32(&mut bytes, RPC_VERSION);
    write_u32(&mut bytes, NFS_PROGRAM);
    write_u32(&mut bytes, NFS_VERSION);
    write_u32(&mut bytes, procedure);
    write_u32(&mut bytes, 1);
    let machine_name = "host";
    let body_length = 4 + 4 + padded_length(machine_name.len()) + 4 + 4 + 4;
    write_u32(&mut bytes, body_length as u32);
    write_u32(&mut bytes, user_id);
    write_u32(&mut bytes, machine_name.len() as u32);
    bytes.extend_from_slice(machine_name.as_bytes());
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    write_u32(&mut bytes, user_id);
    write_u32(&mut bytes, user_id);
    write_u32(&mut bytes, 0);
    write_u32(&mut bytes, 0);
    write_u32(&mut bytes, 0);
    bytes
}

#[test]
fn a_null_call_of_every_account_is_answered() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    for user_id in [current_user_id(), 0, current_user_id().wrapping_add(1)] {
        assert_eq!(
            handle_rpc_record(
                &build_nfs_rpc_record(7, NULL_PROCEDURE, user_id),
                &shared,
                None
            ),
            Some(encode_success_reply(7, &[])),
            "{user_id}"
        );
    }
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn every_other_call_of_another_account_is_denied() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    let other_user_id = current_user_id().wrapping_add(1);
    for procedure in 1..=21 {
        let reply = handle_rpc_record(
            &build_nfs_rpc_record(9, procedure, other_user_id),
            &shared,
            None,
        )
        .expect("a reply");
        let mut reader = XdrReader::new(&reply);
        let reply_words: Vec<u32> = std::iter::from_fn(|| reader.read_u32().ok()).collect();
        assert_eq!(reply_words, [9, 1, 1, 1, 1], "{procedure}");
    }
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn the_system_account_reads_attributes_and_nothing_else() {
    let list_allowed_procedures = |caller_user_id| -> Vec<u32> {
        (0..=21)
            .filter(|procedure| is_procedure_allowed(*procedure, caller_user_id, 501))
            .collect()
    };
    assert_eq!(
        list_allowed_procedures(SYSTEM_ACCOUNT_USER_ID),
        [0, 1, 3, 4, 18]
    );
    assert_eq!(list_allowed_procedures(501), (0..=21).collect::<Vec<u32>>());
    assert_eq!(list_allowed_procedures(502), [0]);
}

#[test]
fn the_mount_program_gives_the_root_handle_to_the_system_account() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    let mut record = build_nfs_rpc_record(3, 1, 0);
    record[12..16].copy_from_slice(&MOUNT_PROGRAM.to_be_bytes());
    write_u32(&mut record, 1);
    record.extend_from_slice(b"/\0\0\0");
    let mut expected_result = XdrWriter::new();
    expected_result.write_u32(NFS3_OK);
    expected_result.write_fh(ROOT_ENTRY_ID);
    expected_result.write_u32(1);
    expected_result.write_u32(1);
    assert_eq!(
        handle_rpc_record(&record, &shared, None),
        Some(encode_success_reply(3, &expected_result.into_bytes()))
    );
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn another_rpc_version_is_refused_with_the_version_the_server_takes() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    let mut record = build_nfs_rpc_record(4, 1, current_user_id());
    record[8..12].copy_from_slice(&3u32.to_be_bytes());
    let expected_reply: Vec<u8> = [4u32, 1, 1, 0, 2, 2]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    assert_eq!(
        handle_rpc_record(&record, &shared, None),
        Some(expected_reply)
    );
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn write_verifier_stays_the_same_across_loads_of_one_state_folder() {
    let directory = make_temp_directory();
    let first_verifier = load_or_create_write_verifier(&directory);
    let second_verifier = load_or_create_write_verifier(&directory);
    assert_eq!(first_verifier, second_verifier);
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn write_verifier_differs_between_state_folders() {
    let first_directory = make_temp_directory();
    let second_directory = make_temp_directory();
    let first_verifier = load_or_create_write_verifier(&first_directory);
    let second_verifier = load_or_create_write_verifier(&second_directory);
    assert_ne!(first_verifier, second_verifier);
    fs::remove_dir_all(first_directory).expect("remove first temp directory");
    fs::remove_dir_all(second_directory).expect("remove second temp directory");
}

fn size_mark(entry_id: u64) -> ReplayMark {
    ReplayMark::SetattrSize { entry_id, size: 12 }
}

fn delete_mark(entry_name: &str) -> ReplayMark {
    ReplayMark::Delete {
        parent_entry_id: ROOT_ENTRY_ID,
        entry_name: entry_name.to_string(),
        entry_id: 9,
        last_attributes: FileServiceAttributes {
            entry_kind: FileEntryKind::RegularFile,
            file_length_bytes: 5,
            file_version: "v1".to_string(),
            entry_identity_key: "9".to_string(),
            unix_mode: 0o644,
            modified_time_unix_ns: 0,
        },
    }
}

fn take_mark(shared: &SharedServer, expected_mark: &ReplayMark) -> Option<MarkedRequest> {
    take_replay_mark(shared, |mark| mark == expected_mark)
}

/// The first word of the result of the call `procedure` with `arguments`: its
/// NFS status.
fn read_call_status(shared: &SharedServer, procedure: u32, arguments: XdrWriter) -> u32 {
    let reply = call_procedure(shared, procedure, arguments);
    XdrReader::new(&reply).read_u32().expect("a status")
}

/// The result of the call `procedure` with `arguments`, without its reply
/// header.
fn call_procedure(shared: &SharedServer, procedure: u32, arguments: XdrWriter) -> Vec<u8> {
    let mut record = build_nfs_rpc_record(5, procedure, current_user_id());
    record.extend_from_slice(&arguments.into_bytes());
    let reply = handle_rpc_record(&record, shared, None).expect("a reply");
    let mut reader = XdrReader::new(&reply);
    let reply_header: Vec<u32> = (0..6).filter_map(|_| reader.read_u32().ok()).collect();
    assert_eq!(reply_header, [5, 1, 0, 0, 0, 0]);
    reply[24..].to_vec()
}

#[test]
fn a_read_of_a_file_that_became_shorter_gives_the_bytes_it_has_and_its_end() {
    let state_directory = make_temp_directory();
    let (_fake_desk, folder, file_entry_id) =
        SessionFolder::open_with_shrinking_test_file(&state_directory);
    let shared = SharedServer::new(Arc::new(folder), 1);
    let mut arguments = XdrWriter::new();
    arguments.write_fh(file_entry_id);
    arguments.write_u64(0);
    arguments.write_u32(3);

    let reply = call_procedure(&shared, 6, arguments);

    let mut expected_end = XdrWriter::new();
    expected_end.write_u32(2);
    expected_end.write_bool(true);
    expected_end.write_opaque(b"bb");
    assert_eq!(XdrReader::new(&reply).read_u32(), Ok(NFS3_OK));
    let expected_end = expected_end.into_bytes();
    assert_eq!(reply[reply.len() - expected_end.len()..], expected_end);
    fs::remove_dir_all(state_directory).expect("remove temp directory");
}

/// The arguments of a write of `Z` at the start of the file `file_entry_id`.
fn build_write_arguments(file_entry_id: u64, stable_how: u32) -> XdrWriter {
    let mut arguments = XdrWriter::new();
    arguments.write_fh(file_entry_id);
    arguments.write_u64(0);
    arguments.write_u32(1);
    arguments.write_u32(stable_how);
    arguments.write_opaque(b"Z");
    arguments
}

const WRITE_PROCEDURE: u32 = 7;
const COMMIT_PROCEDURE: u32 = 21;

fn build_commit_arguments(file_entry_id: u64) -> XdrWriter {
    let mut arguments = XdrWriter::new();
    arguments.write_fh(file_entry_id);
    arguments.write_u64(0);
    arguments.write_u32(0);
    arguments
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_refused_save_fails_only_the_first_write_after_it() {
    const REFUSED_STATE: OutboxEntryState = OutboxEntryState::Refused {
        refusal_reason: SaveRefusalReason::NoWriteAccess,
    };
    const UNSTABLE: u32 = 0;
    const FILE_SYNC: u32 = 2;
    // How the first write is made, and the edits after it.
    let cases = [
        (UNSTABLE, (Some(4), vec![REFUSED_STATE])),
        (FILE_SYNC, (None, vec![OutboxEntryState::WaitingToSend])),
    ];
    for (stable_how, edits_after_refusal) in cases {
        let state_directory = make_temp_directory();
        let (_fake_desk, folder, file_entry_id) = SessionFolder::open_with_refused_test_edit(
            &state_directory,
            SaveRefusalReason::NoWriteAccess,
        );
        let shared = SharedServer::new(Arc::clone(&folder), 42);
        let write = || {
            read_call_status(
                &shared,
                WRITE_PROCEDURE,
                build_write_arguments(file_entry_id, stable_how),
            )
        };
        let commit = || {
            read_call_status(
                &shared,
                COMMIT_PROCEDURE,
                build_commit_arguments(file_entry_id),
            )
        };
        let read_edits = || {
            let outbox_states: Vec<OutboxEntryState> = folder
                .list_outbox_entries()
                .into_iter()
                .map(|outbox_entry| outbox_entry.outbox_state)
                .collect();
            (folder.read_unfinished_test_edit_length(), outbox_states)
        };

        assert_eq!(write(), NFS3ERR_ACCES, "{stable_how}");
        assert_eq!(read_edits(), edits_after_refusal, "{stable_how}");

        assert_eq!(write(), NFS3_OK, "{stable_how}");
        assert_eq!(commit(), NFS3_OK, "{stable_how}");
        assert_eq!(
            read_edits(),
            (None, vec![OutboxEntryState::WaitingToSend]),
            "{stable_how}"
        );
        folder.close();
        fs::remove_dir_all(state_directory).expect("remove temp directory");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_write_and_a_commit_run_once_while_the_attributes_of_the_file_wait_for_a_rename() {
    type BuildArguments<'a> = &'a dyn Fn(u64) -> XdrWriter;
    let cases: [(u32, BuildArguments, Option<u64>); 4] = [
        (
            WRITE_PROCEDURE,
            &|file_entry_id| build_write_arguments(file_entry_id, 0),
            Some(4),
        ),
        (
            WRITE_PROCEDURE,
            &|file_entry_id| build_write_arguments(file_entry_id, 1),
            None,
        ),
        (
            WRITE_PROCEDURE,
            &|file_entry_id| build_write_arguments(file_entry_id, 2),
            None,
        ),
        (COMMIT_PROCEDURE, &build_commit_arguments, None),
    ];
    for (procedure, build_arguments, unfinished_edit_length) in cases {
        let state_directory = make_temp_directory();
        let (held_rename, folder, file_entry_id) =
            SessionFolder::open_with_edited_test_file_in_rename(&state_directory);
        let shared = SharedServer::new(Arc::clone(&folder), 42);

        let status = run_without_change_wait(|| {
            read_call_status(&shared, procedure, build_arguments(file_entry_id))
        });

        assert_eq!(status, Some(NFS3_OK), "{procedure}");
        assert_eq!(
            folder.read_unfinished_test_edit_length(),
            unfinished_edit_length,
            "{procedure}"
        );
        assert_eq!(
            folder.list_outbox_entries().len(),
            usize::from(unfinished_edit_length.is_none()),
            "{procedure}"
        );
        drop(held_rename);
        folder.close();
        fs::remove_dir_all(state_directory).expect("remove temp directory");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_length_change_that_has_to_wait_for_a_rename_leaves_the_file_as_it_is() {
    let state_directory = make_temp_directory();
    let (held_rename, folder, file_entry_id) =
        SessionFolder::open_with_edited_test_file_in_rename(&state_directory);
    let shared = SharedServer::new(Arc::clone(&folder), 42);
    let build_length_arguments = || build_size_arguments(file_entry_id, 0);

    let status = run_without_change_wait(|| read_call_status(&shared, 2, build_length_arguments()));
    assert_eq!(status, None);
    assert_eq!(folder.read_unfinished_test_edit_length(), Some(4));

    let mark = ReplayMark::SetattrSize {
        entry_id: file_entry_id,
        size: 0,
    };
    run_marked_call(&shared, mark, || {
        let marked_status =
            run_without_change_wait(|| read_call_status(&shared, 2, build_length_arguments()));
        assert_eq!(marked_status, Some(NFS3_OK));
        Ok(())
    })
    .expect("the call succeeds");
    assert_eq!(folder.read_unfinished_test_edit_length(), Some(4));

    drop(held_rename);
    folder.close();
    fs::remove_dir_all(state_directory).expect("remove temp directory");
}

#[test]
fn a_create_that_shortens_a_file_replies_with_the_new_length() {
    let state_directory = make_temp_directory();
    let (_fake_desk, folder, _) = SessionFolder::open_with_shrinking_test_file(&state_directory);
    let shared = SharedServer::new(Arc::new(folder), 1);
    let mut arguments = write_name_arguments("notes.txt");
    arguments.write_u32(0);
    for word in [0, 0, 0, 1, 0, 0, 0, 0] {
        arguments.write_u32(word);
    }

    let reply = call_procedure(&shared, 8, arguments);

    let mut reader = XdrReader::new(&reply);
    assert_eq!(reader.read_u32(), Ok(NFS3_OK));
    assert_eq!(reader.read_bool(), Ok(true));
    reader.read_fh().expect("the handle of the file");
    assert_eq!(reader.read_bool(), Ok(true));
    let words_before_length: Vec<u32> = (0..5).filter_map(|_| reader.read_u32().ok()).collect();
    assert_eq!(words_before_length[0], 1);
    assert_eq!(reader.read_u64(), Ok(0));
    shared.folder.close();
    fs::remove_dir_all(state_directory).expect("remove temp directory");
}

/// The arguments of a call that sets the length of `entry_id` alone.
fn build_size_arguments(entry_id: u64, size: u32) -> XdrWriter {
    let mut arguments = XdrWriter::new();
    arguments.write_fh(entry_id);
    for word in [0, 0, 0, 1, 0, size, 0, 0, 0] {
        arguments.write_u32(word);
    }
    arguments
}

fn write_name_arguments(entry_name: &str) -> XdrWriter {
    let mut arguments = XdrWriter::new();
    arguments.write_fh(ROOT_ENTRY_ID);
    arguments.write_string(entry_name);
    arguments
}

#[test]
fn a_mark_stands_while_its_call_runs_and_one_equal_request_takes_it() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 1);
    run_marked_call(&shared, size_mark(9), || {
        assert_eq!(take_mark(&shared, &size_mark(8)), None);
        assert_eq!(
            take_mark(&shared, &size_mark(9)),
            Some(MarkedRequest::Running)
        );
        assert_eq!(take_mark(&shared, &size_mark(9)), None);
        Ok(())
    })
    .expect("the call succeeds");
    run_marked_call(&shared, size_mark(9), || Ok(())).expect("the call succeeds");
    assert_eq!(take_mark(&shared, &size_mark(9)), None);
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn a_failed_call_leaves_a_mark_only_when_the_system_stopped_waiting() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 1);
    for (error_kind, expected_request) in [
        (io::ErrorKind::TimedOut, Some(MarkedRequest::Abandoned)),
        (io::ErrorKind::Interrupted, Some(MarkedRequest::Abandoned)),
        (io::ErrorKind::NotFound, None),
        (io::ErrorKind::PermissionDenied, None),
    ] {
        let call_error = run_marked_call(&shared, size_mark(9), || Err(error_kind.into()))
            .expect_err("the call fails");
        assert_eq!(call_error.kind(), error_kind);
        assert_eq!(take_mark(&shared, &size_mark(9)), expected_request);
        assert_eq!(take_mark(&shared, &size_mark(9)), None);
    }
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn a_request_of_an_abandoned_call_is_asked_again_and_changes_nothing() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 1);
    let abandon = |mark| {
        run_marked_call(&shared, mark, || Err(io::ErrorKind::TimedOut.into()))
            .expect_err("the call fails");
    };
    abandon(delete_mark("notes.md"));
    assert_eq!(
        read_call_status(&shared, 12, write_name_arguments("notes.md")),
        NFS3ERR_JUKEBOX
    );
    abandon(delete_mark("notes.md"));
    let mut rename_arguments = write_name_arguments("notes.md");
    rename_arguments.write_fh(ROOT_ENTRY_ID);
    rename_arguments.write_string(".nfs.00000001.0002");
    assert_eq!(
        read_call_status(&shared, 14, rename_arguments),
        NFS3ERR_JUKEBOX
    );
    abandon(size_mark(9));
    assert_eq!(
        read_call_status(&shared, 2, build_size_arguments(9, 12)),
        NFS3ERR_JUKEBOX
    );
    assert!(lock_replay_marks(&shared).is_empty());
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn a_replayed_delete_shows_the_entry_until_its_request_and_deletes_nothing() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 1);
    let is_shown = || {
        let by_name = find_entry_in_deletion(&shared, |parent_entry_id, entry_name, _| {
            parent_entry_id == ROOT_ENTRY_ID && entry_name == "notes.md"
        });
        by_name.is_some_and(|found| found.entry_id == 9)
            && read_shown_attributes(&shared, 9)
                .is_ok_and(|attributes| attributes.file_length_bytes == 5)
    };
    run_marked_call(&shared, delete_mark("notes.md"), || {
        assert!(is_shown());
        assert_eq!(
            read_call_status(&shared, 12, write_name_arguments("notes.md")),
            NFS3_OK
        );
        assert!(!is_shown());
        Ok(())
    })
    .expect("the call succeeds");
    run_marked_call(&shared, delete_mark("notes.md"), || {
        let mut rename_arguments = write_name_arguments("notes.md");
        rename_arguments.write_fh(ROOT_ENTRY_ID);
        rename_arguments.write_string(".nfs.00000001.0002");
        assert_eq!(
            read_call_status(&shared, 14, rename_arguments),
            NFS3ERR_NOENT
        );
        assert!(!is_shown());
        Ok(())
    })
    .expect("the call succeeds");
    run_marked_call(&shared, delete_mark("notes.md"), || Ok(())).expect("the call succeeds");
    assert!(!is_shown());
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn the_abandoned_marks_stay_bounded_and_the_oldest_goes_first() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 1);
    for entry_id in 0..=MAX_REPLAY_MARK_COUNT as u64 {
        run_marked_call(&shared, size_mark(entry_id), || {
            Err(io::ErrorKind::TimedOut.into())
        })
        .expect_err("the call fails");
    }
    assert_eq!(lock_replay_marks(&shared).len(), MAX_REPLAY_MARK_COUNT);
    assert_eq!(take_mark(&shared, &size_mark(0)), None);
    assert_eq!(
        take_mark(&shared, &size_mark(MAX_REPLAY_MARK_COUNT as u64)),
        Some(MarkedRequest::Abandoned)
    );
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn nfs_time_pair_splits_seconds_and_nanoseconds() {
    for (modified_time_unix_ns, time_pair) in [
        (1_500_000_002, (1, 500_000_002)),
        (0, (0, 0)),
        (-1, (0, 0)),
        (i64::MIN, (0, 0)),
        (4_294_967_295_000_000_007, (u32::MAX, 7)),
        (4_294_967_296_000_000_000, (u32::MAX, 0)),
    ] {
        assert_eq!(nfs_time_pair(modified_time_unix_ns), time_pair);
    }
}

#[test]
fn the_seconds_of_a_time_change_name_the_nearest_time_with_these_bits() {
    let year_2026 = 1_780_000_000;
    let year_2050 = 2_524_608_000;
    for (low_seconds, now_unix_seconds, requested_seconds) in [
        (1_600_000_000, year_2026, 1_600_000_000),
        (0, year_2026, 0),
        (u32::MAX, year_2026, -1),
        (0x8000_0000, year_2026, 0x8000_0000),
        (1_780_000_000, year_2026, year_2026),
        (4_000_000_000, year_2050, 4_000_000_000),
        (100, year_2050, 4_294_967_396),
    ] {
        assert_eq!(
            resolve_requested_seconds(low_seconds, now_unix_seconds),
            requested_seconds,
            "{low_seconds} in {now_unix_seconds}"
        );
    }
}

/// The arguments of a `SETATTR` call for `entry_id` with no guard. Each of
/// `owner_ids` is the owner and the group, and `modified_time` is the pair of
/// seconds and nanoseconds.
fn build_setattr_arguments(
    entry_id: u64,
    owner_ids: [Option<u32>; 2],
    modified_time: Option<(u32, u32)>,
) -> XdrWriter {
    let mut arguments = XdrWriter::new();
    arguments.write_fh(entry_id);
    arguments.write_bool(false);
    for owner_id in owner_ids {
        arguments.write_bool(owner_id.is_some());
        if let Some(owner_id) = owner_id {
            arguments.write_u32(owner_id);
        }
    }
    arguments.write_bool(false);
    arguments.write_u32(0);
    match modified_time {
        Some((seconds, nanoseconds)) => {
            arguments.write_u32(2);
            arguments.write_u32(seconds);
            arguments.write_u32(nanoseconds);
        }
        None => arguments.write_u32(0),
    }
    arguments.write_bool(false);
    arguments
}

#[test]
fn a_setattr_call_sets_the_time_and_takes_no_owner_but_the_shown_one() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    let entry_id = shared
        .folder
        .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o644)
        .expect("the file is made")
        .entry_id;
    let own_user_id = current_user_id();
    let own_group_id = current_user_group_id();
    let first_time = Some((1_600_000_000, 500));
    let second_time = Some((1_700_000_000, 600));
    for (owner_ids, modified_time, status, modified_time_unix_ns) in [
        ([None, None], first_time, NFS3_OK, 1_600_000_000_000_000_500),
        (
            [Some(own_user_id), Some(own_group_id)],
            second_time,
            NFS3_OK,
            1_700_000_000_000_000_600,
        ),
        (
            [Some(own_user_id + 1), None],
            first_time,
            NFS3ERR_PERM,
            1_700_000_000_000_000_600,
        ),
        (
            [None, Some(own_group_id + 1)],
            first_time,
            NFS3ERR_PERM,
            1_700_000_000_000_000_600,
        ),
    ] {
        let arguments = build_setattr_arguments(entry_id, owner_ids, modified_time);
        assert_eq!(read_call_status(&shared, 2, arguments), status);
        let attributes = shared
            .folder
            .read_entry_attributes(entry_id)
            .expect("the attributes read");
        assert_eq!(attributes.modified_time_unix_ns, modified_time_unix_ns);
    }
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn sattr3_accepts_server_time_and_keeps_dont_change() {
    let mut writer = XdrWriter::new();
    writer.write_bool(false);
    writer.write_bool(false);
    writer.write_bool(false);
    writer.write_bool(false);
    writer.write_u32(1);
    writer.write_u32(0);
    let encoded_sattr = writer.into_bytes();
    let mut reader = XdrReader::new(&encoded_sattr);
    let sattr = reader.read_sattr3().expect("sattr3");
    assert_eq!(sattr.atime, Some(EntryTime::Now));
    assert_eq!(sattr.mtime, None);
}

#[test]
fn sattr3_rejects_unknown_time_selector() {
    let mut writer = XdrWriter::new();
    writer.write_bool(false);
    writer.write_bool(false);
    writer.write_bool(false);
    writer.write_bool(false);
    writer.write_u32(3);
    writer.write_u32(0);
    let encoded_sattr = writer.into_bytes();
    let mut reader = XdrReader::new(&encoded_sattr);
    assert!(reader.read_sattr3().is_err());
}

#[test]
fn exclusive_verifier_round_trips_for_one_entry() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    shared
        .folder
        .store_exclusive_create_verifier(7, 99)
        .expect("verifier stores");
    assert!(shared
        .folder
        .state_folder_path()
        .join("nfs-create-verifiers")
        .join("7")
        .is_file());
    assert!(shared.folder.is_exclusive_create_verifier(7, 99));
    assert!(!shared.folder.is_exclusive_create_verifier(7, 98));
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn unmount_removes_exclusive_create_verifiers() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    shared
        .folder
        .store_exclusive_create_verifier(7, 99)
        .expect("verifier stores");
    shared.folder.unmount().expect("folder unmounts");
    assert!(!shared
        .folder
        .state_folder_path()
        .join("nfs-create-verifiers")
        .exists());
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn a_change_call_is_each_nfs_procedure_that_changes_an_entry() {
    let change_procedures: Vec<u32> = (0..=21)
        .filter(|procedure| is_change_call(&build_nfs_rpc_record(1, *procedure, 501)))
        .collect();
    assert_eq!(change_procedures, [2, 8, 9, 10, 12, 13, 14]);

    let mut mount_record = build_nfs_rpc_record(1, 2, 501);
    mount_record[12..16].copy_from_slice(&MOUNT_PROGRAM.to_be_bytes());
    assert!(!is_change_call(&mount_record));
    assert!(!is_change_call(&build_nfs_rpc_record(1, 14, 501)[..20]));
}

fn build_attributes_of(entry_kind: FileEntryKind, unix_mode: u32) -> FileServiceAttributes {
    FileServiceAttributes {
        entry_kind,
        file_length_bytes: 0,
        file_version: "version-1".to_string(),
        entry_identity_key: "file-1".to_string(),
        unix_mode,
        modified_time_unix_ns: 0,
    }
}

#[test]
fn an_access_answer_gives_what_the_owner_bits_give() {
    let cases = [
        (FileEntryKind::RegularFile, 0o644, 0x1d),
        (FileEntryKind::RegularFile, 0o444, 0x11),
        (FileEntryKind::RegularFile, 0o200, 0x1c),
        (FileEntryKind::RegularFile, 0o500, 0x31),
        (FileEntryKind::RegularFile, 0o077, 0x10),
        (FileEntryKind::Directory, 0o755, 0x1f),
        (FileEntryKind::Directory, 0o555, 0x03),
        (FileEntryKind::Directory, 0o444, 0x01),
        (FileEntryKind::Directory, 0o077, 0x00),
        (FileEntryKind::SymbolicLink, 0o777, 0x3d),
    ];
    for (entry_kind, unix_mode, allowed_bits) in cases {
        assert_eq!(
            allowed_access_bits(&build_attributes_of(entry_kind, unix_mode)),
            allowed_bits,
            "{entry_kind:?} {unix_mode:o}"
        );
    }
}

#[test]
fn a_write_and_a_length_change_of_a_file_with_no_write_bit_are_taken() {
    let state_directory = make_temp_directory();
    let shared = make_shared(&state_directory, 1);
    let file_entry_id = shared
        .folder
        .create_file(ROOT_ENTRY_ID, ".DS_Store", 0o444)
        .expect("the file is made")
        .entry_id;

    let write_status = read_call_status(&shared, 7, build_write_arguments(file_entry_id, 2));
    let length_status = read_call_status(&shared, 2, build_size_arguments(file_entry_id, 3));

    assert_eq!((write_status, length_status), (NFS3_OK, NFS3_OK));
    let mut read_bytes = Vec::new();
    shared
        .folder
        .read_file_range(file_entry_id, 0, 10, &mut read_bytes)
        .expect("the file reads");
    assert_eq!(read_bytes, b"Z\0\0");
    let attributes = shared
        .folder
        .read_entry_attributes(file_entry_id)
        .expect("the attributes read");
    assert_eq!(attributes.unix_mode, 0o444);
    shared.folder.close();
    fs::remove_dir_all(state_directory).expect("remove temp directory");
}

#[test]
fn a_refused_save_gives_the_status_of_its_reason() {
    for (refusal_reason, status) in [
        (SaveRefusalReason::NoWriteAccess, NFS3ERR_ACCES),
        (SaveRefusalReason::PermissionDenied, NFS3ERR_ACCES),
        (SaveRefusalReason::ReadOnlyFileSystem, NFS3ERR_ROFS),
        (SaveRefusalReason::NoSpace, NFS3ERR_NOSPC),
        (SaveRefusalReason::HeldOpenByAnotherProgram, NFS3ERR_PERM),
        (SaveRefusalReason::RestorePending, NFS3ERR_PERM),
        (SaveRefusalReason::TooLargeForOneRequest, NFS3ERR_FBIG),
        (SaveRefusalReason::OtherRefusal, NFS3ERR_IO),
    ] {
        assert_eq!(
            session_folder_error_status(&SessionFolderError::SaveRefused { refusal_reason }),
            status,
            "{refusal_reason:?}"
        );
    }
}

fn list_every_folder_error() -> Vec<SessionFolderError> {
    vec![
        SessionFolderError::NoCertificateFingerprint,
        SessionFolderError::UnknownStateFormat {
            found_text: "2\n".to_string(),
        },
        SessionFolderError::StateFolder(std::io::Error::other("disk")),
        SessionFolderError::StaleEntryId,
        SessionFolderError::Unreachable,
        SessionFolderError::GrantRefused {
            message: "no grant".to_string(),
        },
        SessionFolderError::MalformedAnswer {
            error_detail: "bytes".to_string(),
        },
        SessionFolderError::NoSpaceOnViewerDisk,
        SessionFolderError::OutboxEntryNotFound,
        SessionFolderError::OutboxEntrySending,
        SessionFolderError::AnswerNotOffered,
        SessionFolderError::EditChanged,
        SessionFolderError::EditInUse,
        SessionFolderError::EditIncomplete,
        SessionFolderError::LocalFileNotFound,
    ]
}

#[test]
fn each_folder_error_gives_one_status() {
    let statuses: Vec<u32> = list_every_folder_error()
        .iter()
        .map(session_folder_error_status)
        .collect();

    assert_eq!(
        statuses,
        [
            NFS3ERR_IO,
            NFS3ERR_IO,
            NFS3ERR_IO,
            NFS3ERR_STALE,
            MACOS_EHOSTDOWN,
            NFS3ERR_ACCES,
            NFS3ERR_IO,
            NFS3ERR_NOSPC,
            NFS3ERR_STALE,
            NFS3ERR_JUKEBOX,
            NFS3ERR_PERM,
            NFS3ERR_PERM,
            NFS3ERR_PERM,
            NFS3ERR_PERM,
            NFS3ERR_NOENT,
        ]
    );
}

#[test]
fn each_refusal_of_desk_gives_one_status() {
    let statuses: Vec<u32> = [
        FileServiceRefusal::InvalidName,
        FileServiceRefusal::NotFound,
        FileServiceRefusal::NotFolder,
        FileServiceRefusal::TooManyEntries,
        FileServiceRefusal::NotRegularFile,
        FileServiceRefusal::NotLink,
        FileServiceRefusal::Changed,
        FileServiceRefusal::Exists,
        FileServiceRefusal::NotEmpty,
        FileServiceRefusal::CrossDevice,
        FileServiceRefusal::RenameUnsupportedByFileSystem,
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoWriteAccess,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::ReadOnlyFileSystem,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::NoSpace,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::HeldOpenByAnotherProgram,
        },
        FileServiceRefusal::NotWritable {
            reason: NotWritableReason::RestorePending,
        },
        FileServiceRefusal::InvalidWrittenRanges,
        FileServiceRefusal::LinkTargetNotContained,
        FileServiceRefusal::PermissionDenied,
        FileServiceRefusal::IoError {
            error_detail: "disk".to_string(),
        },
    ]
    .iter()
    .map(refusal_status)
    .collect();

    assert_eq!(
        statuses,
        [
            NFS3ERR_INVAL,
            NFS3ERR_NOENT,
            NFS3ERR_NOTDIR,
            NFS3ERR_FBIG,
            NFS3ERR_INVAL,
            NFS3ERR_INVAL,
            NFS3ERR_STALE,
            NFS3ERR_EXIST,
            NFS3ERR_NOTEMPTY,
            NFS3ERR_XDEV,
            MACOS_ENOTSUP,
            NFS3ERR_ACCES,
            NFS3ERR_ROFS,
            NFS3ERR_NOSPC,
            NFS3ERR_PERM,
            NFS3ERR_PERM,
            NFS3ERR_INVAL,
            NFS3ERR_INVAL,
            NFS3ERR_PERM,
            NFS3ERR_IO,
        ]
    );
}
