//! The router's session folder mounts.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::mpsc::Sender;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use koshi_ipc::router::RouterResult;

/// One mounted session folder carried to the next router process.
pub struct CarriedSessionFolderExport {
    pub state_folder_key: String,
    pub server_reference: String,
    pub mount_key: String,
    pub idle_minutes: u32,
    pub carried_socket: koshi_ipc::forward_stream::CarriedSocket,
}

/// One session folder carried into this router process.
pub struct CarriedSessionFolder {
    pub state_folder_key: String,
    pub server_reference: String,
    pub mount_key: String,
    pub idle_minutes: u32,
    pub carried_socket: koshi_ipc::forward_stream::CarriedSocket,
}

struct MountedFolderRecord {
    mount_key: String,
    server_identity: String,
    server_address: String,
    saved_server_name: Option<String>,
    mounted_folder: crate::session_folder_mount::MountedSessionFolder,
}

/// The router's session folder service.
#[derive(Default)]
pub struct SessionFolderService {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mounted_folder_by_mount_key: std::collections::HashMap<String, MountedFolderRecord>,
    /// Requests waiting for a folder open in progress, by mount name.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    open_waiters_by_server_name: std::collections::HashMap<String, Vec<Sender<RouterResult>>>,
    /// Close requests waiting for a folder open in progress, by mount name.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    close_waiters_by_server_name: std::collections::HashMap<String, Vec<Sender<RouterResult>>>,
}

/// What opening a saved server's session folder does next.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub enum FolderOpenPlan {
    /// The folder is already mounted at this path.
    AlreadyMounted(PathBuf),
    /// The folder opens on a worker thread.
    Start(PreparedFolderMount),
}

/// The inputs one worker thread needs to mount a saved server's folder.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct PreparedFolderMount {
    /// The folder name under `~/koshi`.
    pub mount_key: String,
    /// The stable identity of the saved server.
    pub server_identity: String,
    /// The saved server whose folder opens.
    pub saved_server: koshi_ipc::remote_servers::SavedServer,
    /// The name or address the open request gave for the saved server.
    pub server_reference: String,
}

impl SessionFolderService {
    /// Decide how opening `server_reference`'s folder proceeds.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn plan_open_folder(
        &self,
        data_directory: &Path,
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
            let server_identity = server_identity_of_saved_server(&saved_server);
            if let Some(mounted_folder_record) =
                self.mounted_folder_by_mount_key
                    .values()
                    .find(|mounted_folder_record| {
                        mounted_folder_record.server_identity == server_identity
                    })
            {
                return Ok(FolderOpenPlan::AlreadyMounted(
                    mounted_folder_record.mounted_folder.mount_path.clone(),
                ));
            }
            if !crate::session_folder_mount::has_mount_tool() {
                return Err(missing_mount_tool_message(&mount_key));
            }
            Ok(FolderOpenPlan::Start(PreparedFolderMount {
                mount_key,
                server_identity,
                saved_server,
                server_reference: server_reference.to_string(),
            }))
        }
    }

    /// Register a folder the worker thread mounted.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn register_mounted_folder(
        &mut self,
        mount_key: String,
        mounted_folder: crate::session_folder_mount::MountedSessionFolder,
    ) {
        let (server_identity, server_address, saved_server_name) =
            match mounted_folder.mount_identity() {
                Some(mount_identity) => (
                    mount_identity.server_identity.clone(),
                    mount_identity.server_address.clone(),
                    mount_identity.saved_server_name.clone(),
                ),
                None => (mount_key.clone(), String::new(), None),
            };
        let record_mount_key = mounted_folder
            .mount_identity()
            .map(|mount_identity| mount_identity.mount_key.clone())
            .unwrap_or(mount_key.clone());
        self.mounted_folder_by_mount_key.insert(
            mount_key,
            MountedFolderRecord {
                mount_key: record_mount_key,
                server_identity,
                server_address,
                saved_server_name,
                mounted_folder,
            },
        );
    }

    /// Add `response_sender` to the open requests waiting under `mount_key`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn add_open_waiter(&mut self, mount_key: &str, response_sender: Sender<RouterResult>) {
        self.open_waiters_by_server_name
            .entry(mount_key.to_string())
            .or_default()
            .push(response_sender);
    }

    /// Whether a folder open is in progress under `mount_key`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn has_open_in_progress(&self, mount_key: &str) -> bool {
        self.open_waiters_by_server_name.contains_key(mount_key)
    }

    /// Queue a close request behind an open request that is still running.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn add_close_waiter(&mut self, mount_key: &str, response_sender: Sender<RouterResult>) {
        self.close_waiters_by_server_name
            .entry(mount_key.to_string())
            .or_default()
            .push(response_sender);
    }

    /// Remove every waiter for `mount_key` when its open request finishes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
            match server_store.find_saved_server(server_reference) {
                koshi_ipc::remote_servers::SavedServerLookup::Saved(saved_server) => {
                    let server_identity = server_identity_of_saved_server(saved_server);
                    if let Some(mounted_folder_record) = self
                        .mounted_folder_by_mount_key
                        .values()
                        .find(|mounted_folder_record| {
                            mounted_folder_record.server_identity == server_identity
                        })
                    {
                        return Ok(mounted_folder_record.mount_key.clone());
                    }
                    let mount_key = mount_key_of_saved_server(saved_server);
                    validate_mount_key(&mount_key)?;
                    Ok(mount_key)
                }
                koshi_ipc::remote_servers::SavedServerLookup::NotSaved => {
                    if let Some(mounted_folder_record) = self
                        .mounted_folder_by_mount_key
                        .values()
                        .find(|mounted_folder_record| {
                            mounted_folder_record.mount_key == server_reference
                                || mounted_folder_record.server_address == server_reference
                                || mounted_folder_record.saved_server_name.as_deref()
                                    == Some(server_reference)
                        })
                    {
                        return Ok(mounted_folder_record.mount_key.clone());
                    }
                    Err(format!("no saved server is named {server_reference}"))
                }
                koshi_ipc::remote_servers::SavedServerLookup::Ambiguous => Err(format!(
                    "more than one saved server matches {server_reference}"
                )),
            }
        }
    }

    /// Export every mounted folder descriptor for the next router process.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn export_carried_session_folders(
        &self,
        reader_process_id: u32,
    ) -> Vec<CarriedSessionFolderExport> {
        self.mounted_folder_by_mount_key
            .values()
            .filter_map(|mounted_folder_record| {
                let carried_socket = match crate::session_folder_mount::export_carried_descriptor(
                    &mounted_folder_record.mounted_folder,
                    reader_process_id,
                ) {
                    Ok(carried_socket) => carried_socket,
                    Err(export_error) => {
                        tracing::warn!(
                            state_folder_key = %mounted_folder_record.mount_key,
                            %export_error,
                            "a mounted session folder descriptor could not be carried"
                        );
                        return None;
                    }
                };
                let state_folder_key = mounted_folder_record
                    .server_identity
                    .strip_prefix("certificate:")
                    .map(|certificate_fingerprint| {
                        crate::file_service::write_journal::compute_fnv1a_64_hex(
                            certificate_fingerprint.as_bytes(),
                        )
                    })
                    .unwrap_or_default();
                Some(CarriedSessionFolderExport {
                    state_folder_key,
                    server_reference: mounted_folder_record
                        .saved_server_name
                        .clone()
                        .unwrap_or_else(|| mounted_folder_record.server_address.clone()),
                    mount_key: mounted_folder_record.mount_key.clone(),
                    idle_minutes: mounted_folder_record
                        .mounted_folder
                        .session_folder
                        .idle_minutes(),
                    carried_socket,
                })
            })
            .collect()
    }

    /// Rebuild mounted folders from descriptors carried by the previous router.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn restore_carried_session_folders(
        &mut self,
        data_directory: &Path,
        carried_session_folders: Vec<CarriedSessionFolder>,
    ) {
        for carried_session_folder in carried_session_folders {
            let restore_result =
                self.restore_carried_session_folder(data_directory, carried_session_folder);
            if let Err(restore_error) = restore_result {
                tracing::warn!(%restore_error, "a carried session folder could not be restored");
            }
        }
        #[cfg(target_os = "macos")]
        self.detach_stale_session_folder_mounts();
    }

    #[cfg(target_os = "macos")]
    fn detach_stale_session_folder_mounts(&self) {
        let restored_mount_paths: std::collections::HashSet<PathBuf> = self
            .mounted_folder_by_mount_key
            .values()
            .map(|record| record.mounted_folder.mount_path.clone())
            .collect();
        let mounted_session_folder_paths =
            match crate::session_folder_mount::list_mounted_session_folder_paths() {
                Ok(mounted_session_folder_paths) => mounted_session_folder_paths,
                Err(list_error) => {
                    tracing::warn!(%list_error, "the session folder mounts could not be listed");
                    return;
                }
            };
        for mount_path in mounted_session_folder_paths {
            if restored_mount_paths.contains(&mount_path) {
                continue;
            }
            if let Err(unmount_error) =
                crate::session_folder_mount::unmount_carried_mount(&mount_path)
            {
                tracing::warn!(
                    %unmount_error,
                    mount_path = %mount_path.display(),
                    "a stale session folder mount could not be detached"
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn restore_carried_session_folder(
        &mut self,
        data_directory: &Path,
        carried_session_folder: CarriedSessionFolder,
    ) -> Result<(), String> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let carried_listener: Option<OwnedFd> = match carried_session_folder.carried_socket {
            #[cfg(target_os = "linux")]
            koshi_ipc::forward_stream::CarriedSocket::UnixFuseDescriptor { descriptor } => {
                // SAFETY: the descriptor is owned by this process after exec.
                let fuse_descriptor = unsafe { OwnedFd::from_raw_fd(descriptor) };
                drop(fuse_descriptor);
                None
            }
            #[cfg(target_os = "macos")]
            koshi_ipc::forward_stream::CarriedSocket::UnixNfsListener { descriptor } => {
                // SAFETY: the descriptor is owned by this process after exec.
                Some(unsafe { OwnedFd::from_raw_fd(descriptor) })
            }
            _ => {
                return Err("the carried session folder does not hold a mount listener".to_string());
            }
        };
        let should_unmount_stale = cfg!(target_os = "linux") || carried_listener.is_none();
        let carried_mount_path = if carried_session_folder.mount_key.is_empty() {
            None
        } else {
            validate_mount_key(&carried_session_folder.mount_key)?;
            let mount_path = session_folder_mount_path(&carried_session_folder.mount_key)?;
            Some(mount_path)
        };
        let server_store_path =
            koshi_ipc::remote_servers::resolve_server_store_path(data_directory);
        let server_store =
            koshi_ipc::remote_servers::ServerStore::load_server_store_from_path(&server_store_path)
                .map_err(|load_error| {
                    format!("the saved servers could not be read: {load_error}")
                })?;
        let saved_server = saved_server_for_carried_folder(
            &server_store,
            &carried_session_folder.server_reference,
            &carried_session_folder.state_folder_key,
        )?;
        let mount_key = if carried_session_folder.mount_key.is_empty() {
            mount_key_of_saved_server(&saved_server)
        } else {
            carried_session_folder.mount_key.clone()
        };
        validate_mount_key(&mount_key)?;
        let (mount_path, should_unmount_target) = match carried_mount_path {
            Some(mount_path) => (mount_path, false),
            None => (session_folder_mount_path(&mount_key)?, true),
        };
        if should_unmount_target || should_unmount_stale {
            crate::session_folder_mount::unmount_carried_mount(&mount_path).map_err(
                |unmount_error| {
                    format!("the stale session folder mount could not be detached: {unmount_error}")
                },
            )?;
        }
        let session_folder = std::sync::Arc::new(
            crate::session_folder::SessionFolder::open_resumed_with_idle_minutes(
                data_directory,
                &saved_server,
                carried_session_folder.idle_minutes,
            )
            .map_err(|open_error| format!("the session folder could not open: {open_error:?}"))?,
        );
        let (watch_record_sender, watch_record_receiver) = std::sync::mpsc::channel();
        session_folder.set_watch_record_sender(watch_record_sender);
        #[cfg(target_os = "linux")]
        let mounted_folder_result = crate::session_folder_mount::mount_session_folder(
            session_folder,
            mount_path,
            watch_record_receiver,
        );
        #[cfg(target_os = "macos")]
        let mounted_folder_result = match carried_listener {
            Some(listener_descriptor) => {
                crate::session_folder_mount::mount_session_folder_with_descriptor(
                    session_folder,
                    mount_path,
                    listener_descriptor,
                    watch_record_receiver,
                )
            }
            None => crate::session_folder_mount::mount_session_folder(
                session_folder,
                mount_path,
                watch_record_receiver,
            ),
        };
        let mut mounted_folder = mounted_folder_result
            .map_err(|mount_error| format!("the session folder could not mount: {mount_error}"))?;
        mounted_folder.set_mount_identity(crate::session_folder_mount::MountedFolderIdentity {
            mount_key: mount_key.clone(),
            server_identity: server_identity_of_saved_server(&saved_server),
            server_address: saved_server.server_address.clone(),
            saved_server_name: saved_server.server_name.clone(),
        });
        self.register_mounted_folder(mount_key, mounted_folder);
        Ok(())
    }

    /// Unmount every mounted folder whose idle deadline passed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn unmount_idle_folders(&mut self, now: std::time::Instant) {
        let idle_mount_keys: Vec<String> = self
            .mounted_folder_by_mount_key
            .iter()
            .filter(|(_, mounted_folder_record)| {
                mounted_folder_record
                    .mounted_folder
                    .session_folder
                    .should_attempt_idle_unmount(now)
            })
            .map(|(mount_key, _)| mount_key.clone())
            .collect();
        for mount_key in idle_mount_keys {
            if let Err(unmount_error) = self.close_folder_with_mount_key(&mount_key) {
                tracing::warn!(%unmount_error, "a session folder could not unmount when idle");
            }
        }
    }

    /// Whether any folder is mounted or opening.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn has_active_folders(&self) -> bool {
        !self.mounted_folder_by_mount_key.is_empty() || !self.open_waiters_by_server_name.is_empty()
    }

    /// The earliest idle-unmount deadline of a mounted folder.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn next_idle_unmount_at(&self) -> Option<std::time::Instant> {
        self.mounted_folder_by_mount_key
            .values()
            .filter_map(|mounted_folder_record| {
                mounted_folder_record
                    .mounted_folder
                    .session_folder
                    .next_idle_unmount_at()
            })
            .min()
    }

    /// Unmount the folder registered under `mount_key`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn close_folder_with_mount_key(&mut self, mount_key: &str) -> Result<(), String> {
        {
            let Some(mut mounted_folder_record) =
                self.mounted_folder_by_mount_key.remove(mount_key)
            else {
                return Ok(());
            };
            if let Err(unmount_error) = mounted_folder_record
                .mounted_folder
                .unmount_with_system_command(false)
            {
                mounted_folder_record
                    .mounted_folder
                    .session_folder
                    .note_idle_unmount_refused(std::time::Instant::now());
                self.mounted_folder_by_mount_key
                    .insert(mount_key.to_string(), mounted_folder_record);
                return Err(format!("the system refused the unmount: {unmount_error}"));
            }
            let unmount_result = mounted_folder_record
                .mounted_folder
                .session_folder
                .unmount();
            let join_result = mounted_folder_record.mounted_folder.join_watch_thread();
            unmount_result
                .map_err(|unmount_error| {
                    format!("the folder state could not be removed: {unmount_error:?}")
                })
                .and(
                    join_result.map_err(|join_error| {
                        format!("the watch thread did not stop: {join_error}")
                    }),
                )
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn saved_server_for_carried_folder(
    server_store: &koshi_ipc::remote_servers::ServerStore,
    server_reference: &str,
    carried_state_folder_key: &str,
) -> Result<koshi_ipc::remote_servers::SavedServer, String> {
    if let koshi_ipc::remote_servers::SavedServerLookup::Saved(saved_server) =
        server_store.find_saved_server(server_reference)
    {
        if state_folder_key_of_saved_server(saved_server).as_deref()
            == Some(carried_state_folder_key)
        {
            return Ok(saved_server.clone());
        }
    }
    let matching_servers: Vec<&koshi_ipc::remote_servers::SavedServer> = server_store
        .saved_servers
        .iter()
        .filter(|saved_server| {
            state_folder_key_of_saved_server(saved_server).as_deref()
                == Some(carried_state_folder_key)
        })
        .collect();
    match matching_servers.as_slice() {
        [saved_server] => Ok((*saved_server).clone()),
        [] => Err(format!(
            "no saved server matches the carried folder for {server_reference}"
        )),
        _ => Err(format!(
            "more than one saved server matches the carried folder for {server_reference}"
        )),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn state_folder_key_of_saved_server(
    saved_server: &koshi_ipc::remote_servers::SavedServer,
) -> Option<String> {
    saved_server
        .certificate_fingerprint
        .as_deref()
        .map(|certificate_fingerprint| {
            crate::file_service::write_journal::compute_fnv1a_64_hex(
                certificate_fingerprint.as_bytes(),
            )
        })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mount_key_of_saved_server(saved_server: &koshi_ipc::remote_servers::SavedServer) -> String {
    saved_server
        .server_name
        .clone()
        .unwrap_or_else(|| saved_server.server_address.clone())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn server_identity_of_saved_server(
    saved_server: &koshi_ipc::remote_servers::SavedServer,
) -> String {
    match &saved_server.certificate_fingerprint {
        Some(certificate_fingerprint) => format!("certificate:{certificate_fingerprint}"),
        None => format!("address:{}", saved_server.server_address),
    }
}

/// Mount one prepared session folder on a worker thread. The `koshi.kdl` in
/// `config_directory` is read here for the minutes the folder waits with no
/// attached client before it unmounts.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn open_prepared_folder(
    data_directory: &Path,
    config_directory: Option<&Path>,
    prepared_folder_mount: PreparedFolderMount,
) -> Result<crate::session_folder_mount::MountedSessionFolder, String> {
    let idle_minutes = saved_server_idle_minutes(
        config_directory,
        &prepared_folder_mount.server_reference,
        &prepared_folder_mount.saved_server,
    );
    let session_folder = std::sync::Arc::new(
        crate::session_folder::SessionFolder::open_with_idle_minutes(
            data_directory,
            &prepared_folder_mount.saved_server,
            idle_minutes,
        )
        .map_err(|open_error| format!("the session folder could not open: {open_error:?}"))?,
    );
    let mount_path = session_folder_mount_path(&prepared_folder_mount.mount_key)?;
    ensure_mount_path_is_directory(&mount_path)?;
    let (watch_record_sender, watch_record_receiver) = std::sync::mpsc::channel();
    session_folder.set_watch_record_sender(watch_record_sender);
    let mut mounted_folder = crate::session_folder_mount::mount_session_folder(
        session_folder,
        mount_path,
        watch_record_receiver,
    )
    .map_err(|mount_error| mount_error.to_string())?;
    mounted_folder.set_mount_identity(crate::session_folder_mount::MountedFolderIdentity {
        mount_key: prepared_folder_mount.mount_key,
        server_identity: prepared_folder_mount.server_identity,
        server_address: prepared_folder_mount.saved_server.server_address,
        saved_server_name: prepared_folder_mount.saved_server.server_name,
    });
    Ok(mounted_folder)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn validate_mount_key(mount_key: &str) -> Result<(), String> {
    koshi_ipc::file_service::validate_path_names(&[mount_key.to_string()], false)
        .map_err(|_| format!("the saved server name {mount_key:?} is not a valid folder name"))?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn session_folder_mount_path(mount_key: &str) -> Result<PathBuf, String> {
    let home_directory = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())?;
    Ok(home_directory.join("koshi").join(mount_key))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn missing_mount_tool_message(server_name: &str) -> String {
    format!("this machine has no session folder mount tool, so {server_name}'s folder does not show here")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
