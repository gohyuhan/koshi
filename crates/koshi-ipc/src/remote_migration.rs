//! Convert the remote files of older formats while their owning store is locked:
//! format 1 of every file, and format 2 of the token store and the saved-server
//! file.

use std::path::Path;
use std::time::SystemTime;

use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::error::{IpcError, RemoteFile};
use crate::protocol::ConnectionToken;
use crate::remote_servers::{
    refuse_newer_server_store, SavedServer, ServerAddresses, ServerStore, SERVER_STORE_FORMAT,
};
use crate::remote_state::{
    build_unreadable_remote_file_error, CertificateFile, RemoteAccessRecord,
    CERTIFICATE_FILE_FORMAT, REMOTE_ACCESS_RECORD_FILE_FORMAT,
};
use crate::remote_tokens::{TokenRecord, TokenScope, TokenStore, TOKEN_STORE_FORMAT};

/// The previous certificate record.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousCertificate {
    format: u32,
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
}

/// The previous remote access record.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousRemoteAccessRecord {
    format: u32,
    enabled_at: SystemTime,
}

/// One format 1 grant, with its original hash and timestamps.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Format1TokenRecord {
    identity: String,
    hash: String,
    scope: TokenScope,
    issued_at: SystemTime,
    expires_at: Option<SystemTime>,
    last_used_at: Option<SystemTime>,
    revoked_at: Option<SystemTime>,
}

/// The format 1 grant store.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Format1TokenStore {
    format: u32,
    records: Vec<Format1TokenRecord>,
}

/// One format 1 saved server, with its original secret and certificate
/// fingerprint.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Format1SavedServer {
    name: Option<String>,
    address: String,
    secret: ConnectionToken,
    #[serde(default)]
    fingerprint: Option<String>,
    added_at: SystemTime,
    last_used_at: Option<SystemTime>,
}

/// The format 1 saved-server store.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Format1ServerStore {
    format: u32,
    records: Vec<Format1SavedServer>,
}

/// One format 2 saved server, which holds one address.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Format2SavedServer {
    server_name: Option<String>,
    server_address: String,
    connection_token: ConnectionToken,
    #[serde(default)]
    certificate_fingerprint: Option<String>,
    added_at: SystemTime,
    last_used_at: Option<SystemTime>,
}

/// Read the format 1 file at `remote_file_path` that still needs converting.
///
/// Returns `Ok(None)` when no file is there, or when the file decodes as
/// `Current` at `expected_current_format`. Returns the decoded `Previous` when
/// the file decodes as `Previous` at format 1. Every other case is
/// [`IpcError::RemoteFileUnreadable`] on `remote_file`: an unreadable file, a
/// `Current` at another format, a `Previous` at a format other than 1, or bytes
/// that decode as neither.
fn load_previous_file<Current, Previous>(
    remote_file: RemoteFile,
    remote_file_path: &Path,
    read_current_file_format: impl FnOnce(&Current) -> u32,
    read_previous_file_format: impl FnOnce(&Previous) -> u32,
    expected_current_format: u32,
) -> Result<Option<Previous>, IpcError>
where
    Current: DeserializeOwned,
    Previous: DeserializeOwned,
{
    let file_bytes = match std::fs::read(remote_file_path) {
        Ok(file_bytes) => file_bytes,
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(read_error) => {
            return Err(build_unreadable_remote_file_error(
                remote_file,
                remote_file_path,
                read_error.to_string(),
            ));
        }
    };
    let build_refusal = |error_detail: String| {
        build_unreadable_remote_file_error(remote_file, remote_file_path, error_detail)
    };
    if let Ok(current_file) = serde_json::from_slice::<Current>(&file_bytes) {
        let found_format = read_current_file_format(&current_file);
        return if found_format == expected_current_format {
            Ok(None)
        } else {
            Err(build_refusal(format!(
                "format {found_format} is not the {expected_current_format} this build reads"
            )))
        };
    }
    let previous_file: Previous = serde_json::from_slice(&file_bytes)
        .map_err(|decode_error| build_refusal(decode_error.to_string()))?;
    let found_format = read_previous_file_format(&previous_file);
    if found_format != 1 {
        return Err(build_refusal(format!(
            "format {found_format} is not the 1 this migration reads"
        )));
    }
    Ok(Some(previous_file))
}

/// Convert the remote listener's certificate, remote access record, and token store.
///
/// Call this while the router holds its lock, before opening the listener.
/// Each file is replaced atomically; a retry accepts a file already converted.
/// A fault in one file leaves the other two eligible for conversion.
#[must_use]
pub fn migrate_remote_listener_files(data_directory: &Path) -> Vec<IpcError> {
    let mut migration_errors = Vec::new();
    for migrate_file in [
        migrate_certificate_file as fn(&Path) -> Result<(), IpcError>,
        migrate_remote_access_record_file,
        migrate_token_store_file,
    ] {
        if let Err(migration_error) = migrate_file(data_directory) {
            migration_errors.push(migration_error);
        }
    }
    migration_errors
}

/// Convert the certificate without changing its DER bytes.
fn migrate_certificate_file(data_directory: &Path) -> Result<(), IpcError> {
    let certificate_path = CertificateFile::resolve_certificate_file_path(data_directory);
    if let Some(previous_certificate) = load_previous_file::<CertificateFile, PreviousCertificate>(
        RemoteFile::Certificate,
        &certificate_path,
        |certificate| certificate.file_format,
        |certificate| certificate.format,
        CERTIFICATE_FILE_FORMAT,
    )? {
        CertificateFile {
            file_format: CERTIFICATE_FILE_FORMAT,
            cert_der: previous_certificate.cert_der,
            key_der: previous_certificate.key_der,
        }
        .write_to_path(&certificate_path)?;
    }
    Ok(())
}

/// Convert the remote access record, keeping its `enabled_at` time.
fn migrate_remote_access_record_file(data_directory: &Path) -> Result<(), IpcError> {
    let remote_access_record_path =
        RemoteAccessRecord::resolve_remote_access_record_path(data_directory);
    if let Some(previous_remote_access_record) =
        load_previous_file::<RemoteAccessRecord, PreviousRemoteAccessRecord>(
            RemoteFile::RemoteAccessRecord,
            &remote_access_record_path,
            |remote_access_record| remote_access_record.file_format,
            |previous_remote_access_record| previous_remote_access_record.format,
            REMOTE_ACCESS_RECORD_FILE_FORMAT,
        )?
    {
        RemoteAccessRecord {
            file_format: REMOTE_ACCESS_RECORD_FILE_FORMAT,
            enabled_at: previous_remote_access_record.enabled_at,
        }
        .write_to_path(&remote_access_record_path)?;
    }
    Ok(())
}

/// Convert the token store, keeping every grant hash and timestamp.
fn migrate_token_store_file(data_directory: &Path) -> Result<(), IpcError> {
    let token_store_path = crate::remote_tokens::resolve_token_store_path(data_directory);
    if let Some(converted_token_store) = load_older_token_store(&token_store_path)? {
        converted_token_store.write_token_store_to_path(&token_store_path)?;
    }
    Ok(())
}

/// The format 1 or 2 token store at `token_store_path` as a store of
/// [`TOKEN_STORE_FORMAT`] with no invite, or `None` when the file is missing or
/// is at that format. The file is not changed.
///
/// A format 2 grant has the shape of a [`TokenRecord`].
fn load_older_token_store(token_store_path: &Path) -> Result<Option<TokenStore>, IpcError> {
    let format_2_token_records = load_format_2_records::<TokenRecord>(
        RemoteFile::TokenStore,
        token_store_path,
        "token_records",
        |_| Ok(()),
    )?;
    let token_records = match format_2_token_records {
        Some(token_records) => token_records,
        None => {
            let format_1_token_store = load_previous_file::<TokenStore, Format1TokenStore>(
                RemoteFile::TokenStore,
                token_store_path,
                |token_store| token_store.store_format,
                |format_1_token_store| format_1_token_store.format,
                TOKEN_STORE_FORMAT,
            )?;
            let Some(format_1_token_store) = format_1_token_store else {
                return Ok(None);
            };
            format_1_token_store
                .records
                .into_iter()
                .map(|format_1_token_record| TokenRecord {
                    identity: format_1_token_record.identity,
                    token_hash: format_1_token_record.hash,
                    scope: format_1_token_record.scope,
                    issued_at: format_1_token_record.issued_at,
                    expires_at: format_1_token_record.expires_at,
                    last_used_at: format_1_token_record.last_used_at,
                    revoked_at: format_1_token_record.revoked_at,
                })
                .collect()
        }
    };
    Ok(Some(TokenStore {
        store_format: TOKEN_STORE_FORMAT,
        token_records,
        invite_records: Vec::new(),
    }))
}

/// Read the token store of any format for diagnostics without changing the file.
///
/// # Errors
/// Reports an unreadable grant file, including an unsupported format.
pub fn load_token_store_for_diagnostics(data_directory: &Path) -> Result<TokenStore, IpcError> {
    let token_store_path = crate::remote_tokens::resolve_token_store_path(data_directory);
    match load_older_token_store(&token_store_path)? {
        Some(converted_token_store) => Ok(converted_token_store),
        None => TokenStore::load_token_store_from_path(&token_store_path),
    }
}

/// Convert the saved-server file while its store lock is held. A missing file
/// and a file at the current format stay as they are.
///
/// A format 1 file and a format 2 file hold one address for each server, which
/// becomes the server's only address. The name, the secret, the fingerprint and
/// both times stay.
///
/// # Errors
/// [`IpcError::RemoteFileFromNewerKoshi`] for a store of a format higher than
/// [`SERVER_STORE_FORMAT`]. Reports an unreadable source, another format this
/// build does not convert, or a failed atomic replacement. The file stays as it
/// was.
pub fn migrate_saved_server_file(server_store_path: &Path) -> Result<(), IpcError> {
    let format_2_saved_servers = load_format_2_records::<Format2SavedServer>(
        RemoteFile::SavedServers,
        server_store_path,
        "saved_servers",
        |store_bytes| refuse_newer_server_store(server_store_path, store_bytes),
    )?;
    let saved_servers = match format_2_saved_servers {
        Some(format_2_saved_servers) => format_2_saved_servers
            .into_iter()
            .map(|saved_server| SavedServer {
                server_name: saved_server.server_name,
                server_addresses: ServerAddresses::from_single_address(saved_server.server_address),
                last_reached_address: None,
                connection_token: saved_server.connection_token,
                certificate_fingerprint: saved_server.certificate_fingerprint,
                added_at: saved_server.added_at,
                last_used_at: saved_server.last_used_at,
                access_end: None,
                pending_join: None,
            })
            .collect(),
        None => {
            let format_1_server_store = load_previous_file::<ServerStore, Format1ServerStore>(
                RemoteFile::SavedServers,
                server_store_path,
                |server_store| server_store.store_format,
                |format_1_server_store| format_1_server_store.format,
                SERVER_STORE_FORMAT,
            )?;
            let Some(format_1_server_store) = format_1_server_store else {
                return Ok(());
            };
            format_1_server_store
                .records
                .into_iter()
                .map(|saved_server| SavedServer {
                    server_name: saved_server.name,
                    server_addresses: ServerAddresses::from_single_address(saved_server.address),
                    last_reached_address: None,
                    connection_token: saved_server.secret,
                    certificate_fingerprint: saved_server.fingerprint,
                    added_at: saved_server.added_at,
                    last_used_at: saved_server.last_used_at,
                    access_end: None,
                    pending_join: None,
                })
                .collect()
        }
    };
    ServerStore {
        store_format: SERVER_STORE_FORMAT,
        saved_servers,
    }
    .write_server_store_to_path(server_store_path)
}

/// The records of the format 2 store at `remote_file_path`, read from its field
/// `records_field_name`, or `None` when the file is missing or does not say that
/// it is format 2. `check_store_bytes` runs on the bytes of the file first.
///
/// # Errors
/// What `check_store_bytes` gives. [`IpcError::RemoteFileUnreadable`] on
/// `remote_file` for a file that cannot be read, and for one that says it is
/// format 2 and whose records do not decode as `Format2Record`.
fn load_format_2_records<Format2Record: DeserializeOwned>(
    remote_file: RemoteFile,
    remote_file_path: &Path,
    records_field_name: &str,
    check_store_bytes: impl FnOnce(&[u8]) -> Result<(), IpcError>,
) -> Result<Option<Vec<Format2Record>>, IpcError> {
    let build_refusal = |error_detail: String| {
        build_unreadable_remote_file_error(remote_file, remote_file_path, error_detail)
    };
    let store_bytes = match std::fs::read(remote_file_path) {
        Ok(store_bytes) => store_bytes,
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(read_error) => return Err(build_refusal(read_error.to_string())),
    };
    check_store_bytes(&store_bytes)?;
    let mut store_document = match serde_json::from_slice::<serde_json::Value>(&store_bytes) {
        Ok(store_document) if store_document["store_format"] == 2 => store_document,
        _ => return Ok(None),
    };
    serde_json::from_value(store_document[records_field_name].take())
        .map(Some)
        .map_err(|decode_error| build_refusal(decode_error.to_string()))
}

#[cfg(test)]
mod tests;
