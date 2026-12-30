//! Tests for automatic conversion of the remote files of older formats.

use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::remote_tokens::{AdmittedGrant, GrantPeriod};

/// Write one previous-format JSON record to its private directory.
fn write_previous_file(file_path: &Path, file_contents: serde_json::Value) {
    std::fs::create_dir_all(file_path.parent().expect("remote file parent"))
        .expect("create remote directory");
    std::fs::write(
        file_path,
        serde_json::to_vec(&file_contents).expect("encode previous file"),
    )
    .expect("write previous file");
}

#[test]
fn listener_migration_preserves_certificate_access_mark_and_grant() {
    let test_directory = TempDir::new().expect("create data directory");
    let data_directory = test_directory.path();
    let certificate_path = CertificateFile::resolve_certificate_file_path(data_directory);
    let enabled_path = RemoteAccessRecord::resolve_remote_access_record_path(data_directory);
    let token_store_path = crate::remote_tokens::resolve_token_store_path(data_directory);
    let enabled_at = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
    let issued_at = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
    let last_used_at = SystemTime::UNIX_EPOCH + Duration::from_secs(300);
    let connection_token = ConnectionToken::from_secret("released-token");
    let token_hash = crate::remote_tokens::hash_connection_token(&connection_token);

    write_previous_file(
        &certificate_path,
        json!({"format": 1, "cert_der": [1, 2, 3], "key_der": [4, 5, 6]}),
    );
    write_previous_file(
        &enabled_path,
        json!({"format": 1, "enabled_at": enabled_at}),
    );
    write_previous_file(
        &token_store_path,
        json!({"format": 1, "records": [{
            "identity": "ada", "hash": token_hash, "scope": "HostWide",
            "issued_at": issued_at, "expires_at": null,
            "last_used_at": last_used_at, "revoked_at": null
        }]}),
    );

    assert!(migrate_remote_listener_files(data_directory).is_empty());
    assert_eq!(
        CertificateFile::load_from_path(&certificate_path).expect("read certificate"),
        CertificateFile {
            file_format: CERTIFICATE_FILE_FORMAT,
            cert_der: vec![1, 2, 3],
            key_der: vec![4, 5, 6],
        }
    );
    assert_eq!(
        RemoteAccessRecord::load_from_path(&enabled_path).expect("read remote access record"),
        RemoteAccessRecord {
            file_format: REMOTE_ACCESS_RECORD_FILE_FORMAT,
            enabled_at,
        }
    );
    assert_eq!(
        TokenStore::load_token_store_from_path(&token_store_path).expect("read grants"),
        TokenStore {
            store_format: TOKEN_STORE_FORMAT,
            token_records: vec![TokenRecord {
                identity: "ada".to_string(),
                token_hash,
                scope: TokenScope::HostWide,
                issued_at,
                expires_at: None,
                last_used_at: Some(last_used_at),
                revoked_at: None,
            }],
            invite_records: Vec::new(),
        }
    );

    let migrated_grants =
        TokenStore::load_token_store_from_path(&token_store_path).expect("read migrated grants");
    let admitted_at = SystemTime::UNIX_EPOCH + Duration::from_secs(400);
    assert_eq!(
        migrated_grants.find_token_grant(&connection_token, admitted_at),
        Some(AdmittedGrant {
            token_scope: TokenScope::HostWide,
            granted_identity: "ada".to_string(),
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH + Duration::from_secs(200),
                expires_at: None,
            },
        })
    );

    let certificate_bytes = std::fs::read(&certificate_path).expect("read migrated certificate");
    assert!(migrate_remote_listener_files(data_directory).is_empty());
    assert_eq!(
        std::fs::read(&certificate_path).expect("read certificate again"),
        certificate_bytes
    );
}

#[test]
fn saved_server_migration_preserves_secret_pin_and_timestamps() {
    let test_directory = TempDir::new().expect("create data directory");
    let server_store_path = crate::remote_servers::resolve_server_store_path(test_directory.path());
    let added_at = SystemTime::UNIX_EPOCH + Duration::from_secs(400);
    let last_used_at = SystemTime::UNIX_EPOCH + Duration::from_secs(500);
    write_previous_file(
        &server_store_path,
        json!({"format": 1, "records": [{
            "name": "work", "address": "host.example:7777", "secret": "old-secret",
            "fingerprint": "cd".repeat(32), "added_at": added_at,
            "last_used_at": last_used_at
        }]}),
    );

    migrate_saved_server_file(&server_store_path).expect("migrate saved servers");
    assert_eq!(
        ServerStore::load_server_store_from_path(&server_store_path).expect("read saved servers"),
        ServerStore {
            store_format: SERVER_STORE_FORMAT,
            saved_servers: vec![SavedServer {
                server_name: Some("work".to_string()),
                server_addresses: ServerAddresses::from_single_address(
                    "host.example:7777".to_string()
                ),
                last_reached_address: None,
                connection_token: ConnectionToken::from_secret("old-secret"),
                certificate_fingerprint: Some("cd".repeat(32)),
                added_at,
                last_used_at: Some(last_used_at),
                access_end: None,
                pending_join: None,
            }],
        }
    );
}

#[test]
fn a_format_2_store_becomes_format_3_with_one_address_per_server() {
    let test_directory = TempDir::new().expect("create data directory");
    let server_store_path = crate::remote_servers::resolve_server_store_path(test_directory.path());
    let added_at = SystemTime::UNIX_EPOCH + Duration::from_secs(400);
    let last_used_at = SystemTime::UNIX_EPOCH + Duration::from_secs(500);
    write_previous_file(
        &server_store_path,
        json!({"store_format": 2, "saved_servers": [
            {
                "server_name": "work", "server_address": "host.example:7777",
                "connection_token": "work-secret", "certificate_fingerprint": "cd".repeat(32),
                "added_at": added_at, "last_used_at": last_used_at
            },
            {
                "server_name": null, "server_address": "192.0.2.20:7654",
                "connection_token": "home-secret", "added_at": added_at, "last_used_at": null
            }
        ]}),
    );

    migrate_saved_server_file(&server_store_path).expect("migrate saved servers");
    let migrated_store =
        ServerStore::load_server_store_from_path(&server_store_path).expect("read saved servers");
    assert_eq!(
        migrated_store,
        ServerStore {
            store_format: 3,
            saved_servers: vec![
                SavedServer {
                    server_name: Some("work".to_string()),
                    server_addresses: ServerAddresses::from_single_address(
                        "host.example:7777".to_string()
                    ),
                    last_reached_address: None,
                    connection_token: ConnectionToken::from_secret("work-secret"),
                    certificate_fingerprint: Some("cd".repeat(32)),
                    added_at,
                    last_used_at: Some(last_used_at),
                    access_end: None,
                    pending_join: None,
                },
                SavedServer {
                    server_name: None,
                    server_addresses: ServerAddresses::from_single_address(
                        "192.0.2.20:7654".to_string()
                    ),
                    last_reached_address: None,
                    connection_token: ConnectionToken::from_secret("home-secret"),
                    certificate_fingerprint: None,
                    added_at,
                    last_used_at: None,
                    access_end: None,
                    pending_join: None,
                },
            ],
        }
    );

    let migrated_bytes = std::fs::read(&server_store_path).expect("read migrated bytes");
    migrate_saved_server_file(&server_store_path).expect("a format 3 store stays");
    assert_eq!(
        std::fs::read(&server_store_path).expect("read the bytes again"),
        migrated_bytes
    );
}

#[test]
fn a_store_from_a_newer_koshi_is_not_converted_and_stays() {
    let test_directory = TempDir::new().expect("create data directory");
    let server_store_path = crate::remote_servers::resolve_server_store_path(test_directory.path());
    let newer_store = json!({"store_format": SERVER_STORE_FORMAT + 1, "servers": ["work"]});
    write_previous_file(&server_store_path, newer_store.clone());

    let migration_error =
        migrate_saved_server_file(&server_store_path).expect_err("a newer store is refused");
    let IpcError::RemoteFileFromNewerKoshi {
        remote_file,
        remote_file_path,
        found_format,
        readable_format,
    } = migration_error
    else {
        panic!("expected a store from a newer koshi, got {migration_error:?}");
    };
    assert_eq!(remote_file, crate::error::RemoteFile::SavedServers);
    assert_eq!(remote_file_path, server_store_path.display().to_string());
    assert_eq!(
        (found_format, readable_format),
        (SERVER_STORE_FORMAT + 1, SERVER_STORE_FORMAT)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(&server_store_path).expect("read the unchanged store")
        )
        .expect("decode the unchanged store"),
        newer_store
    );
}

#[test]
fn a_format_2_store_that_does_not_decode_is_refused_and_stays() {
    let test_directory = TempDir::new().expect("create data directory");
    let server_store_path = crate::remote_servers::resolve_server_store_path(test_directory.path());
    let damaged_store = json!({"store_format": 2, "saved_servers": [{"server_name": "work"}]});
    write_previous_file(&server_store_path, damaged_store.clone());

    let migration_error =
        migrate_saved_server_file(&server_store_path).expect_err("a field is missing");
    assert_eq!(
        migration_error.to_string(),
        format!(
            "the saved servers file at {} is unreadable: missing field `server_address`",
            server_store_path.display()
        )
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(&server_store_path).expect("read the unchanged store")
        )
        .expect("decode the unchanged store"),
        damaged_store
    );
}

#[test]
fn a_format_2_token_store_becomes_format_3_with_its_grants_and_no_invite() {
    let test_directory = TempDir::new().expect("create data directory");
    let token_store_path = crate::remote_tokens::resolve_token_store_path(test_directory.path());
    let issued_at = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
    let connection_token = ConnectionToken::from_secret("released-token");
    let token_hash = crate::remote_tokens::hash_connection_token(&connection_token);
    write_previous_file(
        &token_store_path,
        json!({"store_format": 2, "token_records": [
            {
                "identity": "ada", "token_hash": token_hash, "scope": "HostWide",
                "issued_at": issued_at, "expires_at": null,
                "last_used_at": issued_at, "revoked_at": null
            },
            {
                "identity": "bob", "token_hash": "ab".repeat(32), "scope": "HostWide",
                "issued_at": issued_at, "expires_at": issued_at,
                "last_used_at": null, "revoked_at": issued_at
            }
        ]}),
    );
    let previous_bytes = std::fs::read(&token_store_path).expect("read the format 2 store");
    let expected_token_store = TokenStore {
        store_format: 3,
        token_records: vec![
            TokenRecord {
                identity: "ada".to_string(),
                token_hash,
                scope: TokenScope::HostWide,
                issued_at,
                expires_at: None,
                last_used_at: Some(issued_at),
                revoked_at: None,
            },
            TokenRecord {
                identity: "bob".to_string(),
                token_hash: "ab".repeat(32),
                scope: TokenScope::HostWide,
                issued_at,
                expires_at: Some(issued_at),
                last_used_at: None,
                revoked_at: Some(issued_at),
            },
        ],
        invite_records: Vec::new(),
    };

    assert_eq!(
        load_token_store_for_diagnostics(test_directory.path()).expect("inspect the store"),
        expected_token_store
    );
    assert_eq!(
        std::fs::read(&token_store_path).expect("read the store after inspection"),
        previous_bytes
    );

    assert!(migrate_remote_listener_files(test_directory.path()).is_empty());
    let migrated_token_store =
        TokenStore::load_token_store_from_path(&token_store_path).expect("read the migrated store");
    assert_eq!(migrated_token_store, expected_token_store);
    assert_eq!(
        migrated_token_store.find_token_grant(&connection_token, issued_at),
        Some(AdmittedGrant {
            token_scope: TokenScope::HostWide,
            granted_identity: "ada".to_string(),
            grant_period: GrantPeriod {
                issued_at,
                expires_at: None,
            },
        })
    );
}

#[test]
fn a_migration_run_again_keeps_the_invites_of_a_format_3_token_store() {
    let test_directory = TempDir::new().expect("create data directory");
    let token_store_path = crate::remote_tokens::resolve_token_store_path(test_directory.path());
    let created_at = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
    let mut token_store = TokenStore::new();
    token_store
        .add_invite(
            crate::remote_invites::InviteRequest {
                invited_identity: None,
                scope: TokenScope::HostWide,
                grant_lifetime_duration: None,
                tailscale_node_id: Some("nLaptop".to_string()),
            },
            created_at,
            created_at + Duration::from_secs(600),
        )
        .expect("the store has room for the invite");
    token_store
        .write_token_store_to_path(&token_store_path)
        .expect("write the format 3 store");

    assert!(migrate_remote_listener_files(test_directory.path()).is_empty());

    assert_eq!(
        TokenStore::load_token_store_from_path(&token_store_path).expect("read the store"),
        token_store
    );
}

#[test]
fn a_format_2_token_store_that_does_not_decode_is_refused_and_stays() {
    let test_directory = TempDir::new().expect("create data directory");
    let token_store_path = crate::remote_tokens::resolve_token_store_path(test_directory.path());
    write_previous_file(
        &token_store_path,
        json!({"store_format": 2, "token_records": [{"identity": "ada"}]}),
    );
    let damaged_bytes = std::fs::read(&token_store_path).expect("read the damaged store");

    let migration_errors = migrate_remote_listener_files(test_directory.path());

    assert_eq!(
        migration_errors
            .into_iter()
            .map(|migration_error| migration_error.to_string())
            .collect::<Vec<_>>(),
        vec![format!(
            "the remote access token store at {} is unreadable: missing field `token_hash`",
            token_store_path.display()
        )]
    );
    assert_eq!(
        std::fs::read(&token_store_path).expect("read the store again"),
        damaged_bytes
    );
}

#[test]
fn unsupported_previous_format_is_refused_without_replacing_file() {
    let test_directory = TempDir::new().expect("create data directory");
    let certificate_path = CertificateFile::resolve_certificate_file_path(test_directory.path());
    let previous_file = json!({"format": 7, "cert_der": [1], "key_der": [2]});
    write_previous_file(&certificate_path, previous_file.clone());

    let migration_errors = migrate_remote_listener_files(test_directory.path());
    assert_eq!(
        migration_errors
            .into_iter()
            .map(|migration_error| migration_error.to_string())
            .collect::<Vec<_>>(),
        vec![format!(
            "the remote access certificate at {} is unreadable: format 7 is not the 1 this migration reads",
            certificate_path.display()
        )]
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(&certificate_path).expect("read unchanged certificate")
        )
        .expect("decode unchanged certificate"),
        previous_file
    );
}

#[test]
fn unreadable_certificate_does_not_block_grant_migration() {
    let test_directory = TempDir::new().expect("create data directory");
    let certificate_path = CertificateFile::resolve_certificate_file_path(test_directory.path());
    let token_store_path = crate::remote_tokens::resolve_token_store_path(test_directory.path());
    write_previous_file(
        &certificate_path,
        json!({"format": 7, "cert_der": [1], "key_der": [2]}),
    );
    write_previous_file(&token_store_path, json!({"format": 1, "records": []}));

    let migration_errors = migrate_remote_listener_files(test_directory.path());
    assert_eq!(
        migration_errors
            .into_iter()
            .map(|migration_error| migration_error.to_string())
            .collect::<Vec<_>>(),
        vec![format!(
            "the remote access certificate at {} is unreadable: format 7 is not the 1 this migration reads",
            certificate_path.display()
        )]
    );
    assert_eq!(
        TokenStore::load_token_store_from_path(&token_store_path).expect("read converted grants"),
        TokenStore {
            store_format: TOKEN_STORE_FORMAT,
            token_records: Vec::new(),
            invite_records: Vec::new(),
        }
    );
}

#[test]
fn diagnostics_reads_previous_grants_without_changing_the_file() {
    let test_directory = TempDir::new().expect("create data directory");
    let token_store_path = crate::remote_tokens::resolve_token_store_path(test_directory.path());
    let issued_at = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
    let previous_store = json!({"format": 1, "records": [{
        "identity": "ada", "hash": "ab".repeat(32), "scope": "HostWide",
        "issued_at": issued_at, "expires_at": null,
        "last_used_at": null, "revoked_at": null
    }]});
    write_previous_file(&token_store_path, previous_store);
    let previous_bytes = std::fs::read(&token_store_path).expect("read previous grants");

    assert_eq!(
        load_token_store_for_diagnostics(test_directory.path()).expect("inspect previous grants"),
        TokenStore {
            store_format: TOKEN_STORE_FORMAT,
            token_records: vec![TokenRecord {
                identity: "ada".to_string(),
                token_hash: "ab".repeat(32),
                scope: TokenScope::HostWide,
                issued_at,
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            }],
            invite_records: Vec::new(),
        }
    );
    assert_eq!(
        std::fs::read(&token_store_path).expect("read grants after inspection"),
        previous_bytes
    );

    migrate_token_store_file(test_directory.path()).expect("migrate previous grants");
    assert_eq!(
        load_token_store_for_diagnostics(test_directory.path()).expect("inspect current grants"),
        TokenStore::load_token_store_from_path(&token_store_path).expect("read current grants")
    );
}
