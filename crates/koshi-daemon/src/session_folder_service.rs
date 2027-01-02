//! The router's session folder mounts.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::collections::{BTreeMap, HashSet};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::mpsc::{Sender, SyncSender};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::{Arc, OnceLock};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Instant;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use koshi_ipc::router::RouterResult;
use koshi_ipc::session_folder::FolderWaitingEditCount;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use koshi_ipc::session_folder::{
    compute_fnv1a_64_hex, has_saved_server_stored_edits, SessionFolderChange, SessionFolderEvent,
    WaitingEdit, WaitingEditAnswer, WaitingEditOutcome, WaitingEditsChange,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use koshi_ipc::transport::ConnectionCloser;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::router::RouterEvent;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::session_folder::{
    build_waiting_edits, OutboxChange, SaveRefusalReason, SessionFolder, SessionFolderError,
    SessionFolderSignal, SessionFolderSignalListener,
};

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
    /// The saved server's addresses at mount time. Empty for a folder mounted
    /// with no identity.
    server_addresses: Vec<String>,
    saved_server_name: Option<String>,
    /// The waiting edits at mount time, with the change of each signal since.
    waiting_edit_by_entry_number: BTreeMap<u64, WaitingEdit>,
    mounted_folder: crate::session_folder_mount::MountedSessionFolder,
}

impl MountedFolderRecord {
    /// How many edits of the folder's outbox wait for an answer, at most
    /// `u32::MAX`.
    fn count_waiting_edits(&self) -> u32 {
        u32::try_from(self.waiting_edit_by_entry_number.len()).unwrap_or(u32::MAX)
    }
}

/// One terminal that follows the session folder of one server.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct FolderFollower {
    follower_number: u64,
    server_identity: String,
    change_sender: SyncSender<SessionFolderChange>,
    /// Closes the follower's connection.
    connection_closer: ConnectionCloser,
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
    /// The terminals that follow a folder, mounted or not. Their count for a
    /// server is the count of terminals attached to it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    folder_followers: Vec<FolderFollower>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    next_follower_number: u64,
    /// Set once the mounts that an earlier router left are detached. `None`
    /// when this router detaches none.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stale_mounts_detached: Option<Arc<OnceLock<()>>>,
}

/// What opening a saved server's session folder does next.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub enum FolderOpenPlan {
    /// The folder is already mounted.
    AlreadyMounted {
        /// Where the folder is mounted.
        mount_path: PathBuf,
        /// How many edits of the folder's outbox wait for an answer.
        waiting_edit_count: u32,
    },
    /// The folder opens on a worker thread.
    Start(Box<PreparedFolderMount>),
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
    /// Set once the mounts that an earlier router left are detached. The mount
    /// waits for it.
    stale_mounts_detached: Option<Arc<OnceLock<()>>>,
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
            let server_store = load_server_store(data_directory)?;
            let saved_server = saved_server_for_reference(&server_store, server_reference)?;
            let mount_key = saved_server.get_server_reference().to_string();
            validate_mount_key(&mount_key)?;
            let server_identity = server_identity_of_saved_server(&saved_server);
            if let Some(mounted_folder_record) =
                self.mounted_folder_by_mount_key
                    .values()
                    .find(|mounted_folder_record| {
                        mounted_folder_record.server_identity == server_identity
                    })
            {
                return Ok(FolderOpenPlan::AlreadyMounted {
                    mount_path: mounted_folder_record.mounted_folder.mount_path.clone(),
                    waiting_edit_count: mounted_folder_record.count_waiting_edits(),
                });
            }
            if !crate::session_folder_mount::has_mount_tool() {
                return Err(missing_mount_tool_message(&mount_key));
            }
            Ok(FolderOpenPlan::Start(Box::new(PreparedFolderMount {
                mount_key,
                server_identity,
                saved_server,
                stale_mounts_detached: self.stale_mounts_detached.clone(),
            })))
        }
    }

    /// Open the folder of `prepared_folder_mount` on a worker thread, and send
    /// the outcome to `response_sender`. A folder that is opening already
    /// takes the sender and starts no second thread.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn start_folder_open(
        &mut self,
        data_directory: &Path,
        config_directory: Option<&Path>,
        prepared_folder_mount: Box<PreparedFolderMount>,
        router_events_sender: &Sender<RouterEvent>,
        response_sender: Sender<RouterResult>,
    ) {
        let mount_key = prepared_folder_mount.mount_key.clone();
        let is_already_opening = self.has_open_in_progress(&mount_key);
        self.add_open_waiter(&mount_key, response_sender);
        if is_already_opening {
            return;
        }
        let events_sender = router_events_sender.clone();
        let worker_data_directory = data_directory.to_path_buf();
        let worker_config_directory = config_directory.map(Path::to_path_buf);
        let worker_mount_key = mount_key.clone();
        let spawn_result = std::thread::Builder::new()
            .name("koshi-session-folder-open".to_string())
            .spawn(move || {
                let outcome = open_prepared_folder(
                    &worker_data_directory,
                    worker_config_directory.as_deref(),
                    *prepared_folder_mount,
                    &events_sender,
                );
                let event = RouterEvent::SessionFolderOpened {
                    mount_key: worker_mount_key,
                    outcome,
                };
                if let Err(std::sync::mpsc::SendError(RouterEvent::SessionFolderOpened {
                    outcome: Ok(mut mounted_folder),
                    ..
                })) = events_sender.send(event)
                {
                    let _ = mounted_folder.unmount_with_system_command(true);
                }
            });
        if let Err(thread_start_error) = spawn_result {
            let (open_waiters, _) = self.take_folder_waiters(&mount_key);
            for response_sender in open_waiters {
                let _ = response_sender.send(crate::router::build_refused_result(format!(
                    "the router could not start a thread to open the folder: {thread_start_error}"
                )));
            }
        }
    }

    /// Open the folder of each saved server whose state folder holds an edit
    /// that the server does not have. A folder that does not open goes to the
    /// log at warn level.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn open_folders_with_waiting_edits(
        &mut self,
        data_directory: &Path,
        config_directory: Option<&Path>,
        router_events_sender: &Sender<RouterEvent>,
    ) {
        let server_store = match load_server_store(data_directory) {
            Ok(server_store) => server_store,
            Err(load_error) => {
                tracing::warn!(%load_error, "no session folder with waiting edits was opened");
                return;
            }
        };
        for saved_server in &server_store.saved_servers {
            if !has_saved_server_stored_edits(data_directory, saved_server) {
                continue;
            }
            match self.plan_open_folder(data_directory, saved_server.get_server_reference()) {
                Ok(FolderOpenPlan::Start(prepared_folder_mount)) => {
                    // No caller waits for this open.
                    let (response_sender, _) = std::sync::mpsc::channel();
                    self.start_folder_open(
                        data_directory,
                        config_directory,
                        prepared_folder_mount,
                        router_events_sender,
                        response_sender,
                    );
                }
                Ok(FolderOpenPlan::AlreadyMounted { .. }) => {}
                Err(open_error) => {
                    tracing::warn!(%open_error, "a session folder with waiting edits did not open");
                }
            }
        }
    }

    /// Register a folder the worker thread mounted.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn register_mounted_folder(
        &mut self,
        mount_key: String,
        mounted_folder: crate::session_folder_mount::MountedSessionFolder,
    ) {
        let (server_identity, server_addresses, saved_server_name) =
            match mounted_folder.mount_identity() {
                Some(mount_identity) => (
                    mount_identity.server_identity.clone(),
                    mount_identity.server_addresses.list_addresses().to_vec(),
                    mount_identity.saved_server_name.clone(),
                ),
                None => (mount_key.clone(), Vec::new(), None),
            };
        let record_mount_key = mounted_folder
            .mount_identity()
            .map(|mount_identity| mount_identity.mount_key.clone())
            .unwrap_or(mount_key.clone());
        let waiting_edit_by_entry_number = build_waiting_edits(
            mounted_folder.session_folder.list_outbox_entries(),
            &resolve_copy_label(),
        )
        .into_iter()
        .map(|waiting_edit| (waiting_edit.entry_number, waiting_edit))
        .collect();
        self.mounted_folder_by_mount_key.insert(
            mount_key,
            MountedFolderRecord {
                mount_key: record_mount_key,
                server_identity: server_identity.clone(),
                server_addresses,
                saved_server_name,
                waiting_edit_by_entry_number,
                mounted_folder,
            },
        );
        self.update_attached_terminal_count(&server_identity, Instant::now());
        self.send_whole_folder_state(&server_identity, None);
    }

    /// How many edits wait in the folder mounted under `mount_key`: `0` when no
    /// folder is mounted under it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn count_waiting_edits(&self, mount_key: &str) -> u32 {
        self.mounted_folder_by_mount_key
            .get(mount_key)
            .map_or(0, MountedFolderRecord::count_waiting_edits)
    }

    /// One item per mounted folder in which edits wait, in the order of the
    /// folder names under `~/koshi`.
    pub fn list_waiting_edit_counts(&self) -> Vec<FolderWaitingEditCount> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut waiting_edit_counts: Vec<FolderWaitingEditCount> = self
                .mounted_folder_by_mount_key
                .values()
                .filter(|mounted_folder_record| {
                    !mounted_folder_record
                        .waiting_edit_by_entry_number
                        .is_empty()
                })
                .map(|mounted_folder_record| FolderWaitingEditCount {
                    folder_name: mounted_folder_record.mount_key.clone(),
                    waiting_edit_count: mounted_folder_record.count_waiting_edits(),
                })
                .collect();
            waiting_edit_counts.sort_by(|first_count, second_count| {
                first_count.folder_name.cmp(&second_count.folder_name)
            });
            waiting_edit_counts
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Vec::new()
    }

    /// Add a terminal that follows the folder of `server_reference`, and send
    /// it the folder's state. `connection_closer` closes the connection of the
    /// terminal, and is used once the terminal leaves its queue full. Returns
    /// the number that
    /// [`remove_folder_follower`](Self::remove_folder_follower) takes.
    ///
    /// # Errors
    /// The text of a saved server that is not found.
    pub fn add_folder_follower(
        &mut self,
        data_directory: &Path,
        server_reference: &str,
        change_sender: SyncSender<SessionFolderChange>,
        connection_closer: ConnectionCloser,
        now: Instant,
    ) -> Result<u64, String> {
        let server_store = load_server_store(data_directory)?;
        let saved_server = saved_server_for_reference(&server_store, server_reference)?;
        let server_identity = server_identity_of_saved_server(&saved_server);
        let follower_number = self.next_follower_number;
        self.next_follower_number += 1;
        let whole_list_change = self.list_every_waiting_edit(&server_identity);
        let _ = change_sender.try_send(self.build_folder_change(
            &server_identity,
            whole_list_change,
            None,
        ));
        self.folder_followers.push(FolderFollower {
            follower_number,
            server_identity: server_identity.clone(),
            change_sender,
            connection_closer,
        });
        self.update_attached_terminal_count(&server_identity, now);
        Ok(follower_number)
    }

    /// Remove the follower `follower_number`. An unknown number changes nothing.
    pub fn remove_folder_follower(&mut self, follower_number: u64, now: Instant) {
        let Some(follower_index) = self
            .folder_followers
            .iter()
            .position(|folder_follower| folder_follower.follower_number == follower_number)
        else {
            return;
        };
        let folder_follower = self.folder_followers.remove(follower_index);
        self.update_attached_terminal_count(&folder_follower.server_identity, now);
    }

    /// The mounted folder of the server `server_identity`.
    fn find_mounted_folder(&self, server_identity: &str) -> Option<&MountedFolderRecord> {
        self.mounted_folder_by_mount_key
            .values()
            .find(|mounted_folder_record| mounted_folder_record.server_identity == server_identity)
    }

    /// Give the mounted folder of `server_identity` the count of its
    /// followers.
    fn update_attached_terminal_count(&self, server_identity: &str, now: Instant) {
        let attached_terminal_count = self
            .folder_followers
            .iter()
            .filter(|folder_follower| folder_follower.server_identity == server_identity)
            .count();
        if let Some(mounted_folder_record) = self.find_mounted_folder(server_identity) {
            mounted_folder_record
                .mounted_folder
                .session_folder
                .set_attached_terminal_count(attached_terminal_count, now);
        }
    }

    /// Every waiting edit of the folder of `server_identity`, and none for a
    /// folder that is not mounted.
    fn list_every_waiting_edit(&self, server_identity: &str) -> WaitingEditsChange {
        WaitingEditsChange::Every {
            waiting_edits: self
                .find_mounted_folder(server_identity)
                .map(|mounted_folder_record| {
                    mounted_folder_record
                        .waiting_edit_by_entry_number
                        .values()
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// The change `waiting_edits_change` of the folder of `server_identity`,
    /// with the rest of the folder's state and `folder_event`.
    fn build_folder_change(
        &self,
        server_identity: &str,
        waiting_edits_change: WaitingEditsChange,
        folder_event: Option<SessionFolderEvent>,
    ) -> SessionFolderChange {
        match self.find_mounted_folder(server_identity) {
            Some(mounted_folder_record) => {
                let mounted_folder = &mounted_folder_record.mounted_folder;
                SessionFolderChange {
                    mount_path: Some(mounted_folder.mount_path.clone()),
                    waiting_edits_change,
                    is_server_reachable: mounted_folder.session_folder.is_server_reachable(),
                    folder_event,
                }
            }
            None => SessionFolderChange {
                mount_path: None,
                waiting_edits_change,
                is_server_reachable: true,
                folder_event,
            },
        }
    }

    /// Send every waiting edit of the folder of `server_identity`, with the rest
    /// of its state and `folder_event`, to each of its followers.
    fn send_whole_folder_state(
        &mut self,
        server_identity: &str,
        folder_event: Option<SessionFolderEvent>,
    ) {
        let whole_list_change = self.list_every_waiting_edit(server_identity);
        self.send_folder_change(server_identity, whole_list_change, folder_event);
    }

    /// Send the change that [`build_folder_change`](Self::build_folder_change)
    /// gives to each follower of the folder of `server_identity`. A follower
    /// whose queue is full is removed, and its connection is closed.
    fn send_folder_change(
        &mut self,
        server_identity: &str,
        waiting_edits_change: WaitingEditsChange,
        folder_event: Option<SessionFolderEvent>,
    ) {
        let has_follower = self
            .folder_followers
            .iter()
            .any(|folder_follower| folder_follower.server_identity == server_identity);
        if !has_follower {
            return;
        }
        let folder_change =
            self.build_folder_change(server_identity, waiting_edits_change, folder_event);
        self.folder_followers.retain(|folder_follower| {
            if folder_follower.server_identity != server_identity {
                return true;
            }
            let has_taken_change = folder_follower
                .change_sender
                .try_send(folder_change.clone())
                .is_ok();
            if !has_taken_change {
                folder_follower.connection_closer.close();
            }
            has_taken_change
        });
        self.update_attached_terminal_count(server_identity, Instant::now());
    }

    /// Take `session_folder_signal` of the folder of `server_identity`: tell
    /// each follower, and unmount the folder by force when desk refused its
    /// grant. A signal of a folder that is not mounted changes nothing.
    pub fn apply_folder_signal(
        &mut self,
        server_identity: &str,
        session_folder_signal: SessionFolderSignal,
    ) {
        let Some(mounted_folder_record) = self
            .mounted_folder_by_mount_key
            .values_mut()
            .find(|mounted_folder_record| mounted_folder_record.server_identity == server_identity)
        else {
            return;
        };
        match session_folder_signal {
            SessionFolderSignal::OutboxChanged { outbox_change } => {
                let waiting_edits_change = match outbox_change {
                    OutboxChange::EntriesChanged { outbox_entries } => {
                        WaitingEditsChange::Changed {
                            waiting_edits: build_waiting_edits(
                                outbox_entries,
                                &resolve_copy_label(),
                            ),
                        }
                    }
                    OutboxChange::EntryRemoved { entry_number } => {
                        WaitingEditsChange::Removed { entry_number }
                    }
                };
                waiting_edits_change
                    .clone()
                    .apply_to(&mut mounted_folder_record.waiting_edit_by_entry_number);
                self.send_folder_change(server_identity, waiting_edits_change, None);
            }
            SessionFolderSignal::ReachabilityChanged => {
                self.send_folder_change(server_identity, WaitingEditsChange::Unchanged, None);
            }
            SessionFolderSignal::EditSaved { path_names } => self.send_folder_change(
                server_identity,
                WaitingEditsChange::Unchanged,
                Some(SessionFolderEvent::EditSaved { path_names }),
            ),
            SessionFolderSignal::DeletionRefused {
                path_names,
                reason_text,
            } => self.send_folder_change(
                server_identity,
                WaitingEditsChange::Unchanged,
                Some(SessionFolderEvent::DeletionRefused {
                    path_names,
                    reason_text,
                }),
            ),
            SessionFolderSignal::NamesHidden { hidden_names } => self.send_folder_change(
                server_identity,
                WaitingEditsChange::Unchanged,
                Some(SessionFolderEvent::NamesHidden { hidden_names }),
            ),
            SessionFolderSignal::GrantRefused => {
                let session_folder =
                    Arc::clone(&mounted_folder_record.mounted_folder.session_folder);
                let mount_key = mounted_folder_record.mount_key.clone();
                if !session_folder.has_refused_grant() {
                    return;
                }
                if let Err(unmount_error) = self.unmount_folder(&mount_key, true) {
                    tracing::warn!(%unmount_error, "a session folder with a refused grant did not end cleanly");
                }
                let waiting_edit_count = session_folder.list_outbox_entries().len();
                self.send_whole_folder_state(
                    server_identity,
                    Some(SessionFolderEvent::GrantEnded { waiting_edit_count }),
                );
            }
        }
    }

    /// The mounted folder of `server_reference`, for a thread that applies an
    /// answer to one of its waiting edits.
    ///
    /// # Errors
    /// The text of a saved server that is not found, and of a folder that is
    /// not mounted.
    pub fn find_answered_folder(
        &self,
        data_directory: &Path,
        server_reference: &str,
    ) -> Result<Arc<SessionFolder>, String> {
        let server_store = load_server_store(data_directory)?;
        let saved_server = saved_server_for_reference(&server_store, server_reference)?;
        self.find_mounted_folder(&server_identity_of_saved_server(&saved_server))
            .map(|mounted_folder_record| {
                Arc::clone(&mounted_folder_record.mounted_folder.session_folder)
            })
            .ok_or_else(|| {
                format!("The session folder of {server_reference} is closed. Attach again.")
            })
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
            let server_store = load_server_store(data_directory)?;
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
                    let mount_key = saved_server.get_server_reference().to_string();
                    validate_mount_key(&mount_key)?;
                    Ok(mount_key)
                }
                koshi_ipc::remote_servers::SavedServerLookup::NotSaved => {
                    if let Some(mounted_folder_record) = self
                        .mounted_folder_by_mount_key
                        .values()
                        .find(|mounted_folder_record| {
                            mounted_folder_record.mount_key == server_reference
                                || mounted_folder_record
                                    .server_addresses
                                    .iter()
                                    .any(|server_address| server_address == server_reference)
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
                        compute_fnv1a_64_hex(certificate_fingerprint.as_bytes())
                    })
                    .unwrap_or_default();
                Some(CarriedSessionFolderExport {
                    state_folder_key,
                    server_reference: mounted_folder_record
                        .saved_server_name
                        .clone()
                        .or_else(|| mounted_folder_record.server_addresses.first().cloned())
                        .unwrap_or_default(),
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
    /// Each folder sends its signals to `router_events_sender`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn restore_carried_session_folders(
        &mut self,
        data_directory: &Path,
        carried_session_folders: Vec<CarriedSessionFolder>,
        router_events_sender: &Sender<RouterEvent>,
    ) {
        for carried_session_folder in carried_session_folders {
            let restore_result = self.restore_carried_session_folder(
                data_directory,
                carried_session_folder,
                router_events_sender,
            );
            if let Err(restore_error) = restore_result {
                tracing::warn!(%restore_error, "a carried session folder could not be restored");
            }
        }
        self.start_stale_mount_detach();
    }

    /// Start a thread that detaches each session folder mount that no mounted
    /// folder of this router serves, as [`detach_stale_session_folder_mounts`]
    /// states. Each folder that opens from here on waits for it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn start_stale_mount_detach(&mut self) {
        let served_mount_paths: HashSet<PathBuf> = self
            .mounted_folder_by_mount_key
            .values()
            .map(|record| record.mounted_folder.mount_path.clone())
            .collect();
        let stale_mounts_detached = Arc::new(OnceLock::new());
        let thread_detached = Arc::clone(&stale_mounts_detached);
        let spawn_result = std::thread::Builder::new()
            .name("koshi-session-folder-detach".to_string())
            .spawn(move || {
                detach_stale_session_folder_mounts(&served_mount_paths);
                let _ = thread_detached.set(());
            });
        match spawn_result {
            Ok(_) => self.stale_mounts_detached = Some(stale_mounts_detached),
            Err(spawn_error) => {
                tracing::warn!(%spawn_error, "stale session folder mounts were not detached");
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn restore_carried_session_folder(
        &mut self,
        data_directory: &Path,
        carried_session_folder: CarriedSessionFolder,
        router_events_sender: &Sender<RouterEvent>,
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
        let server_store = load_server_store(data_directory)?;
        let saved_server = saved_server_for_carried_folder(
            &server_store,
            &carried_session_folder.server_reference,
            &carried_session_folder.state_folder_key,
        )?;
        let mount_key = if carried_session_folder.mount_key.is_empty() {
            saved_server.get_server_reference().to_string()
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
        let session_folder = Arc::new(
            crate::session_folder::SessionFolder::open_resumed_with_idle_minutes(
                data_directory,
                &saved_server,
                carried_session_folder.idle_minutes,
            )
            .map_err(|open_error| format!("the session folder could not open: {open_error}"))?,
        );
        session_folder.set_signal_listener(build_signal_listener(
            router_events_sender,
            server_identity_of_saved_server(&saved_server),
        ));
        #[cfg(target_os = "linux")]
        let mounted_folder_result =
            crate::session_folder_mount::mount_session_folder(session_folder, mount_path);
        #[cfg(target_os = "macos")]
        let mounted_folder_result = match carried_listener {
            Some(listener_descriptor) => {
                crate::session_folder_mount::mount_session_folder_with_descriptor(
                    session_folder,
                    mount_path,
                    listener_descriptor,
                )
            }
            None => crate::session_folder_mount::mount_session_folder(session_folder, mount_path),
        };
        let mut mounted_folder = mounted_folder_result
            .map_err(|mount_error| format!("the session folder could not mount: {mount_error}"))?;
        mounted_folder.set_mount_identity(crate::session_folder_mount::MountedFolderIdentity {
            mount_key: mount_key.clone(),
            server_identity: server_identity_of_saved_server(&saved_server),
            server_addresses: saved_server.server_addresses.clone(),
            saved_server_name: saved_server.server_name.clone(),
        });
        self.register_mounted_folder(mount_key, mounted_folder);
        Ok(())
    }

    /// Unmount every mounted folder whose idle deadline passed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn unmount_idle_folders(&mut self, now: Instant) {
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
            if let Err(unmount_error) = self.unmount_folder(&mount_key, false) {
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
    pub fn next_idle_unmount_at(&self) -> Option<Instant> {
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

    /// Unmount the folder registered under `mount_key`, and tell its followers.
    /// An app that holds a file of the folder makes the system refuse the
    /// unmount, unless `is_forced`. Every write that an app did not finish
    /// moves to the outbox. An unknown `mount_key` changes nothing.
    ///
    /// # Errors
    /// The text of an unmount the system refused, which leaves the folder
    /// mounted, and of state that could not be removed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn unmount_folder(&mut self, mount_key: &str, is_forced: bool) -> Result<(), String> {
        let Some(mut mounted_folder_record) = self.mounted_folder_by_mount_key.remove(mount_key)
        else {
            return Ok(());
        };
        if let Err(unmount_error) = mounted_folder_record
            .mounted_folder
            .unmount_with_system_command(is_forced)
        {
            if !is_forced {
                mounted_folder_record
                    .mounted_folder
                    .session_folder
                    .note_idle_unmount_refused(Instant::now());
                self.mounted_folder_by_mount_key
                    .insert(mount_key.to_string(), mounted_folder_record);
                return Err(format!("the system refused the unmount: {unmount_error}"));
            }
            tracing::warn!(%unmount_error, "the forced unmount of a session folder failed");
        }
        let end_result = end_unmounted_folder(&mut mounted_folder_record.mounted_folder);
        self.send_whole_folder_state(&mounted_folder_record.server_identity, None);
        end_result
    }
}

/// Detach each session folder mount under
/// [`koshi_paths::resolve_session_folders_directory`] that is not in `served_mount_paths`. A
/// router that ended without an unmount leaves such a mount. On macOS, the
/// system first dials the ended router, and the detach takes some seconds.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn detach_stale_session_folder_mounts(served_mount_paths: &HashSet<PathBuf>) {
    let mounted_session_folder_paths = match koshi_paths::resolve_session_folders_directory()
        .and_then(|session_folders_directory| {
            crate::session_folder_mount::list_mounted_session_folder_paths(
                &session_folders_directory,
            )
            .map_err(|list_error| list_error.to_string())
        }) {
        Ok(mounted_session_folder_paths) => mounted_session_folder_paths,
        Err(list_error) => {
            tracing::warn!(%list_error, "the session folder mounts could not be listed");
            return;
        }
    };
    for mount_path in mounted_session_folder_paths {
        if served_mount_paths.contains(&mount_path) {
            continue;
        }
        if let Err(unmount_error) = crate::session_folder_mount::unmount_carried_mount(&mount_path)
        {
            tracing::warn!(
                %unmount_error,
                mount_path = %mount_path.display(),
                "a stale session folder mount could not be detached"
            );
        }
    }
}

/// Remove the state of a folder that the system unmounted, and wait for its
/// watch thread.
///
/// # Errors
/// The text of state that could not be removed, and of a watch thread that
/// panicked.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn end_unmounted_folder(
    mounted_folder: &mut crate::session_folder_mount::MountedSessionFolder,
) -> Result<(), String> {
    let unmount_result = mounted_folder.session_folder.unmount();
    let join_result = mounted_folder.join_watch_thread();
    unmount_result
        .map_err(|unmount_error| format!("the folder state could not be removed: {unmount_error}"))
        .and(
            join_result
                .map_err(|join_error| format!("the watch thread did not stop: {join_error}")),
        )
}

/// A listener that sends each signal of the folder of `server_identity` to
/// `router_events_sender`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_signal_listener(
    router_events_sender: &Sender<RouterEvent>,
    server_identity: String,
) -> SessionFolderSignalListener {
    let router_events_sender = router_events_sender.clone();
    Arc::new(move |session_folder_signal| {
        let _ = router_events_sender.send(RouterEvent::SessionFolderSignalled {
            server_identity: server_identity.clone(),
            session_folder_signal,
        });
    })
}

/// The most bytes of a hostname up to its first `.` that goes into the name of
/// a copy: the limit of one label of a domain name.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_COPY_LABEL_BYTE_COUNT: usize = 63;

/// The label of a copy this machine saves on a server: the hostname up to its
/// first `.`, such as `laptop` for `laptop.local`, or `copy` when that part has
/// more than [`MAX_COPY_LABEL_BYTE_COUNT`] bytes or a file name cannot hold it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn resolve_copy_label() -> String {
    let hostname = koshi_pty::working_directory::get_local_hostname().unwrap_or_default();
    let copy_label = hostname.split('.').next().unwrap_or_default();
    let is_valid_label = copy_label.len() <= MAX_COPY_LABEL_BYTE_COUNT
        && koshi_ipc::file_service::validate_path_names(&[copy_label.to_string()], false).is_ok();
    if is_valid_label {
        copy_label.to_string()
    } else {
        "copy".to_string()
    }
}

/// Apply `waiting_edit_answer` to the edit `entry_number` of the file
/// `path_names` at `edit_revision` in `session_folder`, the folder of
/// `server_reference`.
///
/// # Errors
/// The text of an answer that did not apply, such as `desk refused it: no
/// write permission`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn apply_waiting_edit_answer(
    session_folder: &SessionFolder,
    server_reference: &str,
    entry_number: u64,
    path_names: &[String],
    edit_revision: u64,
    waiting_edit_answer: &WaitingEditAnswer,
) -> Result<WaitingEditOutcome, String> {
    session_folder
        .answer_waiting_edit(
            entry_number,
            path_names,
            edit_revision,
            waiting_edit_answer,
            &resolve_copy_label(),
        )
        .map_err(|answer_error| match answer_error {
            SessionFolderError::Refused(refusal) => format!(
                "{server_reference} refused it: {}",
                SaveRefusalReason::from_refusal(refusal).describe()
            ),
            SessionFolderError::Unreachable => format!("{server_reference} is not reachable"),
            answer_error => answer_error.to_string(),
        })
}

/// Send each of `sent_edits` that still asks whether to send a saved file
/// ([`SessionFolder::send_waiting_edits`]).
///
/// # Errors
/// The text of a state folder that could not be written.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn send_waiting_edits(
    session_folder: &SessionFolder,
    sent_edits: &[koshi_ipc::session_folder::SentWaitingEdit],
) -> Result<WaitingEditOutcome, String> {
    session_folder
        .send_waiting_edits(sent_edits)
        .map_err(|send_error| send_error.to_string())
}

/// The saved-server store under `data_directory`, converted first when it is of
/// an older format.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn load_server_store(
    data_directory: &Path,
) -> Result<koshi_ipc::remote_servers::ServerStore, String> {
    koshi_link::remote_client::load_saved_server_store_from_directory(data_directory)
        .map_err(|load_error| load_error.to_string())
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
        .map(|certificate_fingerprint| compute_fnv1a_64_hex(certificate_fingerprint.as_bytes()))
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
fn server_identity_of_saved_server(
    saved_server: &koshi_ipc::remote_servers::SavedServer,
) -> String {
    match &saved_server.certificate_fingerprint {
        Some(certificate_fingerprint) => format!("certificate:{certificate_fingerprint}"),
        None => format!(
            "address:{}",
            saved_server.server_addresses.get_first_address()
        ),
    }
}

/// Mount one prepared session folder on a worker thread. The `koshi.kdl` in
/// `config_directory` is read here for the minutes the folder waits with no
/// attached client before it unmounts. The folder sends its signals to
/// `router_events_sender`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn open_prepared_folder(
    data_directory: &Path,
    config_directory: Option<&Path>,
    prepared_folder_mount: PreparedFolderMount,
    router_events_sender: &Sender<RouterEvent>,
) -> Result<crate::session_folder_mount::MountedSessionFolder, String> {
    let idle_minutes =
        saved_server_idle_minutes(config_directory, &prepared_folder_mount.saved_server);
    let session_folder = Arc::new(
        crate::session_folder::SessionFolder::open_with_idle_minutes(
            data_directory,
            &prepared_folder_mount.saved_server,
            idle_minutes,
        )
        .map_err(|open_error| format!("the session folder could not open: {open_error}"))?,
    );
    if let Some((refusal_text, waiting_edit_count)) =
        session_folder.find_refused_grant_with_waiting_edits()
    {
        let server_reference = &prepared_folder_mount.mount_key;
        return Err(format!(
            "{refusal_text}. {waiting_edit_count} waiting edits stay on this machine; `koshi \
             folder {server_reference} --keep <folder>` saves copies"
        ));
    }
    session_folder.set_signal_listener(build_signal_listener(
        router_events_sender,
        prepared_folder_mount.server_identity.clone(),
    ));
    if let Some(stale_mounts_detached) = &prepared_folder_mount.stale_mounts_detached {
        stale_mounts_detached.wait();
    }
    let mount_path = session_folder_mount_path(&prepared_folder_mount.mount_key)?;
    ensure_mount_path_is_directory(&mount_path)?;
    let mut mounted_folder =
        crate::session_folder_mount::mount_session_folder(session_folder, mount_path)
            .map_err(|mount_error| mount_error.to_string())?;
    mounted_folder.set_mount_identity(crate::session_folder_mount::MountedFolderIdentity {
        mount_key: prepared_folder_mount.mount_key,
        server_identity: prepared_folder_mount.server_identity,
        server_addresses: prepared_folder_mount.saved_server.server_addresses,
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
    Ok(koshi_paths::resolve_session_folders_directory()?.join(mount_key))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn missing_mount_tool_message(server_name: &str) -> String {
    format!(
        "this machine cannot show the folder of {server_name}: {}",
        crate::session_folder_mount::MISSING_MOUNT_TOOL_TEXT
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn saved_server_idle_minutes(
    config_directory: Option<&Path>,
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
        .find(|remote_server| saved_server.has_name_or_address(&remote_server.server_reference))
        .map(|remote_server| remote_server.session_folder_idle_minutes)
        .unwrap_or(koshi_config::types::DEFAULT_SESSION_FOLDER_IDLE_MINUTES)
}

#[cfg(test)]
mod tests;
