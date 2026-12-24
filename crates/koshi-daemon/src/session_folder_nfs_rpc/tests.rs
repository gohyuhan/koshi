//! Tests for the macOS NFSv3 session folder server.

use super::*;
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
        pending_join: None,
    };
    let folder = SessionFolder::open(state_directory, &saved_server).expect("open folder");
    SharedServer::new(Arc::new(folder), 2049, write_verifier)
}

fn write_u32(bytes: &mut Vec<u8>, encoded_number: u32) {
    bytes.extend_from_slice(&encoded_number.to_be_bytes());
}

fn build_null_rpc_record(transaction_id: u32, user_id: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_u32(&mut bytes, transaction_id);
    write_u32(&mut bytes, 0);
    write_u32(&mut bytes, RPC_VERSION);
    write_u32(&mut bytes, NFS_PROGRAM);
    write_u32(&mut bytes, NFS_VERSION);
    write_u32(&mut bytes, 0);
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
fn rpc_null_with_matching_account_user_succeeds() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    let account_user_id = current_user_id();
    let reply =
        handle_rpc_record(&build_null_rpc_record(7, account_user_id), &shared).expect("a reply");
    let mut reader = XdrReader::new(&reply);
    assert_eq!(reader.read_u32().expect("xid"), 7);
    assert_eq!(reader.read_u32().expect("reply stat"), 1);
    assert_eq!(reader.read_u32().expect("accepted stat"), 0);
    assert_eq!(reader.read_u32().expect("verifier flavor"), 0);
    assert_eq!(reader.read_u32().expect("verifier length"), 0);
    assert_eq!(reader.read_u32().expect("accept stat"), 0);
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn rpc_null_with_other_account_user_is_denied() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    let account_user_id = current_user_id();
    let other_user_id = account_user_id.wrapping_add(1);
    let reply =
        handle_rpc_record(&build_null_rpc_record(9, other_user_id), &shared).expect("a reply");
    let mut reader = XdrReader::new(&reply);
    assert_eq!(reader.read_u32().expect("xid"), 9);
    assert_eq!(reader.read_u32().expect("reply stat"), 1);
    assert_eq!(reader.read_u32().expect("auth stat"), 1);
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

#[test]
fn replay_mark_is_consumed_once_and_only_by_matching_request() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    add_replay_mark(
        &shared,
        ReplayMark::SetattrSize {
            entry_id: 9,
            size: 12,
        },
    );
    assert!(!take_replay_mark(&shared, |mark| {
        *mark
            == ReplayMark::SetattrSize {
                entry_id: 9,
                size: 11,
            }
    }));
    assert!(take_replay_mark(&shared, |mark| {
        *mark
            == ReplayMark::SetattrSize {
                entry_id: 9,
                size: 12,
            }
    }));
    assert!(!take_replay_mark(&shared, |mark| {
        *mark
            == ReplayMark::SetattrSize {
                entry_id: 9,
                size: 12,
            }
    }));
    fs::remove_dir_all(directory).expect("remove temp directory");
}

#[test]
fn nfs_time_pair_splits_seconds_and_nanoseconds() {
    assert_eq!(nfs_time_pair(1_500_000_002), (1, 500_000_002));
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
    assert!(matches!(sattr.atime, TimeSetting::ServerTime));
    assert!(matches!(sattr.mtime, TimeSetting::DontChange));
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
    shared.folder.remove_exclusive_create_verifier(7);
    assert!(!shared.folder.is_exclusive_create_verifier(7, 99));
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
fn replay_mark_count_stays_bounded() {
    let directory = make_temp_directory();
    let shared = make_shared(&directory, 42);
    for entry_id in 0..(MAX_REPLAY_MARK_COUNT as u64 + 1) {
        add_replay_mark(&shared, ReplayMark::SetattrSize { entry_id, size: 12 });
    }
    assert!(!take_replay_mark(&shared, |mark| {
        *mark
            == ReplayMark::SetattrSize {
                entry_id: 0,
                size: 12,
            }
    }));
    assert!(take_replay_mark(&shared, |mark| {
        *mark
            == ReplayMark::SetattrSize {
                entry_id: MAX_REPLAY_MARK_COUNT as u64,
                size: 12,
            }
    }));
    fs::remove_dir_all(directory).expect("remove temp directory");
}
