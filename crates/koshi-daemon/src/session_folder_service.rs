//! The router's session folder mounts.

#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::mpsc::Sender;

#[cfg(target_os = "linux")]
use koshi_ipc::router::RouterResult;

/// The router's session folder service.
#[derive(Default)]
pub struct SessionFolderService {
    #[cfg(target_os = "linux")]
    mounted_folder_by_server_name:
        std::collections::HashMap<String, crate::session_folder_fuse::MountedSessionFolder>,
    /// Requests waiting for a folder open in progress, by mount name.
    #[cfg(target_os = "linux")]
    open_waiters_by_server_name: std::collections::HashMap<String, Vec<Sender<RouterResult>>>,
    /// Close requests waiting for a folder open in progress, by mount name.
    #[cfg(target_os = "linux")]
    close_waiters_by_server_name: std::collections::HashMap<String, Vec<Sender<RouterResult>>>,
}

/// What opening a saved server's session folder does next.
#[cfg(target_os = "linux")]
pub enum FolderOpenPlan {
    /// The folder is already mounted at this path.
    AlreadyMounted(PathBuf),
    /// The folder opens on a worker thread.
    Start(PreparedFolderMount),
}

/// The inputs one worker thread needs to mount a saved server's folder.
#[cfg(target_os = "linux")]
pub struct PreparedFolderMount {
    /// The folder name under `~/koshi`.
    pub mount_key: String,
    /// The saved server whose folder opens.
    pub saved_server: koshi_ipc::remote_servers::SavedServer,
    /// How many minutes the folder waits with no attached client before it
    /// unmounts.
    pub idle_minutes: u32,
}

impl SessionFolderService {
    /// Decide how opening `server_reference`'s folder proceeds.
    #[cfg(target_os = "linux")]
    pub fn plan_open_folder(
        &self,
        data_directory: &Path,
        config_directory: Option<&Path>,
        server_reference: &str,
    ) -> Result<FolderOpenPlan, String> {
        {
            let server_store_path =
                koshi_ipc::remote_servers::resolve_server_store_path(data_directory);
            let server_store = koshi_ipc::remote_servers::ServerStore::load_server_store_from_path(
                &server_store_path,
            )
            .map_err(|load_error| format!("the saved servers could not be read: {load_error}"))?;
            let saved_server = saved_server_for_reference(&server_store, server_reference)?;
            let mount_key = mount_key_of_saved_server(&saved_server);
            validate_mount_key(&mount_key)?;
            if let Some(mounted_folder) = self.mounted_folder_by_server_name.get(&mount_key) {
                return Ok(FolderOpenPlan::AlreadyMounted(
                    mounted_folder.mount_path.clone(),
                ));
            }
            if !crate::session_folder_fuse::has_fusermount3() {
                return Err(missing_fusermount3_message(&mount_key));
            }
            let idle_minutes =
                saved_server_idle_minutes(config_directory, server_reference, &saved_server);
            Ok(FolderOpenPlan::Start(PreparedFolderMount {
                mount_key,
                saved_server,
                idle_minutes,
            }))
        }
    }

    /// Register a folder the worker thread mounted.
    #[cfg(target_os = "linux")]
    pub fn register_mounted_folder(
        &mut self,
        mount_key: String,
        mounted_folder: crate::session_folder_fuse::MountedSessionFolder,
    ) {
        self.mounted_folder_by_server_name
            .insert(mount_key, mounted_folder);
    }

    /// Add `response_sender` to the open requests waiting under `mount_key`.
    #[cfg(target_os = "linux")]
    pub fn add_open_waiter(&mut self, mount_key: &str, response_sender: Sender<RouterResult>) {
        self.open_waiters_by_server_name
            .entry(mount_key.to_string())
            .or_default()
            .push(response_sender);
    }

    /// Whether a folder open is in progress under `mount_key`.
    #[cfg(target_os = "linux")]
    pub fn has_open_in_progress(&self, mount_key: &str) -> bool {
        self.open_waiters_by_server_name.contains_key(mount_key)
    }

    /// Queue a close request behind an open request that is still running.
    #[cfg(target_os = "linux")]
    pub fn add_close_waiter(&mut self, mount_key: &str, response_sender: Sender<RouterResult>) {
        self.close_waiters_by_server_name
            .entry(mount_key.to_string())
            .or_default()
            .push(response_sender);
    }

    /// Remove every waiter for `mount_key` when its open request finishes.
    #[cfg(target_os = "linux")]
    pub fn take_folder_waiters(
        &mut self,
        mount_key: &str,
    ) -> (Vec<Sender<RouterResult>>, Vec<Sender<RouterResult>>) {
        (
            self.open_waiters_by_server_name
                .remove(mount_key)
                .unwrap_or_default(),
            self.close_waiters_by_server_name
                .remove(mount_key)
                .unwrap_or_default(),
        )
    }

    /// The mount name a saved server's folder uses.
    #[cfg(target_os = "linux")]
    pub fn resolve_mount_key(
        &self,
        data_directory: &Path,
        server_reference: &str,
    ) -> Result<String, String> {
        {
            let server_store_path =
                koshi_ipc::remote_servers::resolve_server_store_path(data_directory);
            let server_store = koshi_ipc::remote_servers::ServerStore::load_server_store_from_path(
                &server_store_path,
            )
            .map_err(|load_error| format!("the saved servers could not be read: {load_error}"))?;
            let saved_server = saved_server_for_reference(&server_store, server_reference)?;
            let mount_key = mount_key_of_saved_server(&saved_server);
            validate_mount_key(&mount_key)?;
            Ok(mount_key)
        }
    }

    /// Unmount the folder registered under `mount_key`.
    #[cfg(target_os = "linux")]
    pub fn close_folder_with_mount_key(&mut self, mount_key: &str) -> Result<(), String> {
        {
            let Some(mut mounted_folder) = self.mounted_folder_by_server_name.remove(mount_key)
            else {
                return Ok(());
            };
            if let Err(unmount_error) = mounted_folder.unmount_with_system_command(false) {
                mounted_folder
                    .session_folder
                    .note_idle_unmount_refused(std::time::Instant::now());
                self.mounted_folder_by_server_name
                    .insert(mount_key.to_string(), mounted_folder);
                return Err(format!("the system refused the unmount: {unmount_error}"));
            }
            mounted_folder
                .session_folder
                .unmount()
                .map_err(|unmount_error| {
                    format!("the folder state could not be removed: {unmount_error:?}")
                })
        }
    }
}

#[cfg(target_os = "linux")]
fn saved_server_for_reference(
    server_store: &koshi_ipc::remote_servers::ServerStore,
    server_reference: &str,
) -> Result<koshi_ipc::remote_servers::SavedServer, String> {
    match server_store.find_saved_server(server_reference) {
        koshi_ipc::remote_servers::SavedServerLookup::Saved(saved_server) => {
            Ok(saved_server.clone())
        }
        koshi_ipc::remote_servers::SavedServerLookup::NotSaved => {
            Err(format!("no saved server is named {server_reference}"))
        }
        koshi_ipc::remote_servers::SavedServerLookup::Ambiguous => Err(format!(
            "more than one saved server matches {server_reference}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn mount_key_of_saved_server(saved_server: &koshi_ipc::remote_servers::SavedServer) -> String {
    saved_server
        .server_name
        .clone()
        .unwrap_or_else(|| saved_server.server_address.clone())
}

/// Mount one prepared session folder on a worker thread.
#[cfg(target_os = "linux")]
pub fn open_prepared_folder(
    data_directory: &Path,
    prepared_folder_mount: PreparedFolderMount,
) -> Result<crate::session_folder_fuse::MountedSessionFolder, String> {
    let session_folder = std::sync::Arc::new(
        crate::session_folder::SessionFolder::open_with_idle_minutes(
            data_directory,
            &prepared_folder_mount.saved_server,
            prepared_folder_mount.idle_minutes,
        )
        .map_err(|open_error| format!("the session folder could not open: {open_error:?}"))?,
    );
    let mount_path = session_folder_mount_path(&prepared_folder_mount.mount_key)?;
    ensure_mount_path_is_directory(&mount_path)?;
    let (watch_record_sender, watch_record_receiver) = std::sync::mpsc::channel();
    session_folder.set_watch_record_sender(watch_record_sender);
    crate::session_folder_fuse::mount_session_folder(
        session_folder,
        mount_path,
        watch_record_receiver,
    )
    .map_err(|mount_error| mount_error.to_string())
}

#[cfg(target_os = "linux")]
fn validate_mount_key(mount_key: &str) -> Result<(), String> {
    koshi_ipc::file_service::validate_path_names(&[mount_key.to_string()], false)
        .map_err(|_| format!("the saved server name {mount_key:?} is not a valid folder name"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn ensure_mount_path_is_directory(mount_path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(mount_path) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            Ok(())
        }
        Ok(_) => Err(format!(
            "the folder path {} is not a real directory",
            mount_path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "the folder path {} could not be checked: {error}",
            mount_path.display()
        )),
    }
}

#[cfg(target_os = "linux")]
fn session_folder_mount_path(mount_key: &str) -> Result<PathBuf, String> {
    let home_directory = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())?;
    Ok(home_directory.join("koshi").join(mount_key))
}

#[cfg(target_os = "linux")]
fn missing_fusermount3_message(server_name: &str) -> String {
    format!("this machine has no fusermount3, so {server_name}'s folder does not show here")
}

#[cfg(target_os = "linux")]
fn saved_server_idle_minutes(
    config_directory: Option<&Path>,
    server_reference: &str,
    saved_server: &koshi_ipc::remote_servers::SavedServer,
) -> u32 {
    let loaded_app_config = koshi_link::config::load_app_config_file(config_directory);
    let Some(layer) = loaded_app_config.find_app_config_layer() else {
        return koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES;
    };
    let Some(remote_servers) = &layer.remote_servers else {
        return koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES;
    };
    remote_servers
        .iter()
        .find(|remote_server| {
            remote_server.server_reference == server_reference
                || remote_server.server_reference == saved_server.server_address
                || saved_server
                    .server_name
                    .as_deref()
                    .is_some_and(|name| remote_server.server_reference == name)
        })
        .map(|remote_server| remote_server.session_folder_idle_minutes)
        .unwrap_or(koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES)
}

#[cfg(test)]
mod tests;
