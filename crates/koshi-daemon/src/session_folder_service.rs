//! The router's session folder mounts.

use std::path::{Path, PathBuf};

/// The router's session folder service.
#[derive(Default)]
pub struct SessionFolderService {
    #[cfg(target_os = "linux")]
    mounts: std::collections::HashMap<String, crate::session_folder_fuse::MountedSessionFolder>,
}

impl SessionFolderService {
    /// Mount the session folder of the saved server `server_reference`.
    pub fn open_folder(
        &mut self,
        data_directory: &Path,
        config_directory: Option<&Path>,
        server_reference: &str,
    ) -> Result<PathBuf, String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (data_directory, config_directory, server_reference);
            Err("session folders are available on Linux only".to_string())
        }
        #[cfg(target_os = "linux")]
        {
            let server_store_path =
                koshi_ipc::remote_servers::resolve_server_store_path(data_directory);
            let server_store = koshi_ipc::remote_servers::ServerStore::load_server_store_from_path(
                &server_store_path,
            )
            .map_err(|load_error| format!("the saved servers could not be read: {load_error}"))?;
            let saved_server = match server_store.find_saved_server(server_reference) {
                koshi_ipc::remote_servers::SavedServerLookup::Saved(saved_server) => {
                    saved_server.clone()
                }
                koshi_ipc::remote_servers::SavedServerLookup::NotSaved => {
                    return Err(format!("no saved server is named {server_reference}"));
                }
                koshi_ipc::remote_servers::SavedServerLookup::Ambiguous => {
                    return Err(format!(
                        "more than one saved server matches {server_reference}"
                    ));
                }
            };
            let mount_key = saved_server
                .server_name
                .clone()
                .unwrap_or_else(|| saved_server.server_address.clone());
            if let Some(mounted_folder) = self.mounts.get(&mount_key) {
                return Ok(mounted_folder.mount_path.clone());
            }
            if !crate::session_folder_fuse::has_fusermount3() {
                return Err(missing_fusermount3_message(&mount_key));
            }
            let idle_minutes =
                saved_server_idle_minutes(config_directory, server_reference, &saved_server);
            let session_folder = std::sync::Arc::new(
                crate::session_folder::SessionFolder::open_with_idle_minutes(
                    data_directory,
                    &saved_server,
                    idle_minutes,
                )
                .map_err(|open_error| {
                    format!("the session folder could not open: {open_error:?}")
                })?,
            );
            let mount_path = session_folder_mount_path(&mount_key)?;
            let (watch_record_sender, watch_record_receiver) = std::sync::mpsc::channel();
            session_folder.set_watch_record_sender(watch_record_sender);
            let mounted_folder = crate::session_folder_fuse::mount_session_folder(
                session_folder,
                mount_path.clone(),
                watch_record_receiver,
            )
            .map_err(|mount_error| mount_error.to_string())?;
            self.mounts.insert(mount_key, mounted_folder);
            Ok(mount_path)
        }
    }

    /// Unmount the session folder of the saved server `server_reference`.
    pub fn close_folder(
        &mut self,
        data_directory: &Path,
        server_reference: &str,
    ) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (data_directory, server_reference);
            Err("session folders are available on Linux only".to_string())
        }
        #[cfg(target_os = "linux")]
        {
            let server_store_path =
                koshi_ipc::remote_servers::resolve_server_store_path(data_directory);
            let server_store = koshi_ipc::remote_servers::ServerStore::load_server_store_from_path(
                &server_store_path,
            )
            .map_err(|load_error| format!("the saved servers could not be read: {load_error}"))?;
            let mount_key = match server_store.find_saved_server(server_reference) {
                koshi_ipc::remote_servers::SavedServerLookup::Saved(saved_server) => saved_server
                    .server_name
                    .clone()
                    .unwrap_or_else(|| saved_server.server_address.clone()),
                koshi_ipc::remote_servers::SavedServerLookup::NotSaved => {
                    return Err(format!("no saved server is named {server_reference}"));
                }
                koshi_ipc::remote_servers::SavedServerLookup::Ambiguous => {
                    return Err(format!(
                        "more than one saved server matches {server_reference}"
                    ));
                }
            };
            let Some(mut mounted_folder) = self.mounts.remove(&mount_key) else {
                return Ok(());
            };
            if let Err(unmount_error) = mounted_folder.unmount_with_system_command(false) {
                mounted_folder
                    .session_folder
                    .note_idle_unmount_refused(std::time::Instant::now());
                self.mounts.insert(mount_key, mounted_folder);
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
