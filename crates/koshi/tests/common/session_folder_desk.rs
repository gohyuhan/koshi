//! A desk router with remote access on, and `SessionFolder`s that a viewer
//! opens on it.

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use koshi_daemon::session_folder::{FolderListing, SessionFolder, ROOT_ENTRY_ID};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::transport::Connection;

use super::{
    build_saved_server, build_short_test_directory, create_session, grant_device_access,
    resolve_runtime_directory_under_home, start_router_with_remote_access, RunningRouter,
    RunningSessions,
};

/// One router with remote access on, one running session, and one
/// viewer state directory.
pub struct SessionFolderTestSession {
    pub server_home_directory: tempfile::TempDir,
    pub router: Option<RunningRouter>,
    pub router_connection: Connection,
    _session_processes: RunningSessions,
    pub listener_address: SocketAddr,
    pub certificate_fingerprint: String,
    pub runtime_directory: PathBuf,
    pub viewer_state_directory: tempfile::TempDir,
    pub granted_token: ConnectionToken,
}

pub fn start_session_folder_test_session() -> SessionFolderTestSession {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(server_home_directory.path(), &runtime_directory, "");
    let created_session = create_session(&mut router_connection);
    let granted_token = grant_token(&mut router_connection, TokenScope::HostWide);
    SessionFolderTestSession {
        server_home_directory,
        router: Some(router),
        router_connection,
        _session_processes: RunningSessions {
            runtime_directory: runtime_directory.clone(),
            session_addresses: vec![created_session],
        },
        listener_address,
        certificate_fingerprint,
        runtime_directory,
        viewer_state_directory: tempfile::tempdir().expect("the viewer temp folder makes"),
        granted_token,
    }
}

impl SessionFolderTestSession {
    /// This router as a viewer saved it: `desk`, with the granted secret.
    pub fn build_saved_desk(&self) -> SavedServer {
        SavedServer {
            connection_token: self.granted_token.clone(),
            ..build_saved_server(
                "desk",
                self.listener_address.to_string(),
                Some(self.certificate_fingerprint.clone()),
            )
        }
    }

    /// Open a `SessionFolder` for this test's saved server.
    pub fn open_session_folder(&self) -> SessionFolder {
        SessionFolder::open(self.viewer_state_directory.path(), &self.build_saved_desk())
            .expect("the session folder opens")
    }

    /// End the router process. Dropping `RunningRouter` ends it.
    pub fn end_router(&mut self) {
        drop(self.router.take());
    }
}

pub fn grant_token(router_connection: &mut Connection, scope: TokenScope) -> ConnectionToken {
    grant_device_access(router_connection, "viewer", scope, None)
}

/// The path names of `path` from its root.
pub fn path_names_of(path: &Path) -> Vec<String> {
    let (parent_path, final_name) = match (path.parent(), path.file_name()) {
        (Some(parent_path), Some(final_name)) => (
            parent_path.to_path_buf(),
            Some(final_name.to_string_lossy().into_owned()),
        ),
        _ => (path.to_path_buf(), None),
    };
    let canonical_parent_path = std::fs::canonicalize(&parent_path).unwrap_or(parent_path);
    let mut path_names = component_names_of(&canonical_parent_path);
    if let Some(final_name) = final_name {
        path_names.push(final_name);
    }
    path_names
}

/// The stored names of `path`'s components, from a canonical path.
pub fn component_names_of(path: &Path) -> Vec<String> {
    let mut path_names: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_chars = drive_text.chars();
                if let (Some(drive_letter), Some(':')) =
                    (drive_text_chars.next(), drive_text_chars.next())
                {
                    if drive_text_chars.next().is_none() {
                        path_names.push(drive_letter.to_ascii_uppercase().to_string());
                    }
                }
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => path_names.push("..".to_string()),
            Component::Normal(name) => {
                path_names.push(name.to_string_lossy().into_owned());
            }
        }
    }
    path_names
}

pub fn write_file(path: &Path, content_bytes: &[u8]) {
    std::fs::write(path, content_bytes).expect("the test file writes");
}

/// Sorted entry names of one listing, for exact comparisons.
pub fn sorted_entry_names(listing: &FolderListing) -> Vec<String> {
    let mut entry_names: Vec<String> = listing
        .entries
        .iter()
        .map(|folder_entry| folder_entry.entry_name.clone())
        .collect();
    entry_names.sort();
    entry_names
}

/// The one subject folder this test session makes under the server
/// home; returns its path and its entry name in the root listing.
pub fn make_subject_folder(test_session: &SessionFolderTestSession) -> (PathBuf, String) {
    let subject_folder = test_session.server_home_directory.path().join("subject");
    std::fs::create_dir(&subject_folder).expect("the subject folder makes");
    (subject_folder, "subject".to_string())
}

/// Look the subject folder up from the root, one stored name at
/// a time, and return its id.
pub fn lookup_subject_entry_in(folder: &SessionFolder, subject_folder: &Path) -> u64 {
    let mut parent_entry_id = ROOT_ENTRY_ID;
    for path_name in path_names_of(subject_folder) {
        parent_entry_id = folder
            .lookup_entry(parent_entry_id, &path_name)
            .expect("each path name looks up")
            .entry_id;
    }
    parent_entry_id
}

/// Look the subject folder up from the root and return its id.
pub fn lookup_subject_entry(folder: &SessionFolder, subject_folder: &Path) -> u64 {
    lookup_subject_entry_in(folder, subject_folder)
}
