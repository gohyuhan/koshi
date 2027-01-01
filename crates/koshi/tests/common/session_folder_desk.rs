//! A desk router with remote access on, and `SessionFolder`s that a viewer
//! opens on it.

use std::cell::Cell;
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
///
/// Dropping it gives desk back the write access that
/// [`Self::set_desk_refusing_saves`] took. On Unix, each folder that a test
/// made in the folder of [`make_subject_folder`] takes and gives files again,
/// so that the test directory can be deleted.
pub struct SessionFolderTestSession {
    session_processes: Option<RunningSessions>,
    pub router: Option<RunningRouter>,
    pub router_connection: Connection,
    pub listener_address: SocketAddr,
    pub certificate_fingerprint: String,
    pub runtime_directory: PathBuf,
    pub viewer_state_directory: tempfile::TempDir,
    pub granted_token: ConnectionToken,
    pub server_home_directory: tempfile::TempDir,
    is_desk_refusing_saves: Cell<bool>,
}

impl Drop for SessionFolderTestSession {
    fn drop(&mut self) {
        if self.is_desk_refusing_saves.get() {
            self.set_desk_refusing_saves(false);
        }
        #[cfg(unix)]
        {
            let subject_folder = self.server_home_directory.path().join("subject");
            for folder_path in std::fs::read_dir(subject_folder)
                .into_iter()
                .flatten()
                .filter_map(|folder_entry| Some(folder_entry.ok()?.path()))
                .filter(|entry_path| entry_path.is_dir() && !entry_path.is_symlink())
            {
                set_folder_taking_files(&folder_path, true);
            }
        }
    }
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
        session_processes: Some(RunningSessions {
            runtime_directory: runtime_directory.clone(),
            session_addresses: vec![created_session],
        }),
        listener_address,
        certificate_fingerprint,
        runtime_directory,
        viewer_state_directory: tempfile::tempdir().expect("the viewer temp folder makes"),
        granted_token,
        is_desk_refusing_saves: Cell::new(false),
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

    /// Open the state folder of this test's saved server to keep copies of its
    /// waiting files.
    pub fn open_to_keep_copies(&self) -> SessionFolder {
        SessionFolder::open_to_keep_copies(
            self.viewer_state_directory.path(),
            &self.build_saved_desk(),
        )
        .expect("the session folder opens")
    }

    /// Give or take the write access that desk needs for a save: to its folder
    /// of running saves.
    pub fn set_desk_refusing_saves(&self, is_refusing: bool) {
        let running_saves_path =
            find_folder_named(self.server_home_directory.path(), "file-service-writes")
                .expect("desk has a folder of running saves");
        for folder_entry in std::fs::read_dir(running_saves_path).expect("the folder lists") {
            let folder_path = folder_entry.expect("the entry lists").path();
            set_folder_taking_files(&folder_path, !is_refusing);
        }
        self.is_desk_refusing_saves.set(is_refusing);
    }

    /// End every koshi process of desk: the session, which starts a router when
    /// none runs, then the router.
    pub fn end_router(&mut self) {
        drop(self.session_processes.take());
        drop(self.router.take());
    }
}

/// Set whether this account can make a file in `folder_path`.
#[cfg(unix)]
fn set_folder_taking_files(folder_path: &Path, is_taking_files: bool) {
    use std::os::unix::fs::PermissionsExt;
    let unix_mode = if is_taking_files { 0o700 } else { 0o500 };
    std::fs::set_permissions(folder_path, std::fs::Permissions::from_mode(unix_mode))
        .expect("the mode is set");
}

/// Set whether this account can make a file in `folder_path`.
#[cfg(windows)]
fn set_folder_taking_files(folder_path: &Path, is_taking_files: bool) {
    let access_arguments = if is_taking_files {
        ["/remove:d", "*S-1-1-0"]
    } else {
        ["/deny", "*S-1-1-0:(WD)"]
    };
    let command_output = std::process::Command::new("icacls")
        .arg(folder_path)
        .args(access_arguments)
        .output()
        .expect("icacls starts");
    assert!(command_output.status.success(), "{command_output:?}");
}

/// The folder with the name `folder_name` at any depth under `parent_path`.
fn find_folder_named(parent_path: &Path, folder_name: &str) -> Option<PathBuf> {
    let folder_paths: Vec<PathBuf> = std::fs::read_dir(parent_path)
        .ok()?
        .filter_map(|folder_entry| folder_entry.ok())
        .filter(|folder_entry| {
            folder_entry
                .file_type()
                .is_ok_and(|file_type| file_type.is_dir())
        })
        .map(|folder_entry| folder_entry.path())
        .collect();
    folder_paths
        .iter()
        .find(|folder_path| folder_path.ends_with(folder_name))
        .cloned()
        .or_else(|| {
            folder_paths
                .iter()
                .find_map(|folder_path| find_folder_named(folder_path, folder_name))
        })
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
