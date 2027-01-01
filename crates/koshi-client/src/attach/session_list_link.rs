//! The machines and reads of the open session list of one attachment, and the
//! row a person picks on it.
//!
//! A closed list costs nothing: it has no thread and reads nothing. Opening it
//! reads the saved servers of this user and starts one
//! [`SessionListReads`]. Closing it drops the reads.

use koshi_core::command::{Command, FocusTabArgs, TabTarget};
use koshi_core::command_target::TabReference;
use koshi_core::ids::{CommandId, SessionId, TabId};
use koshi_core::notification::end_sentence;
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::remote_servers::SavedServer;
use koshi_link::remote_client::{self, SavedServerHandle};
use koshi_renderer::snapshot::{MouseFrame, TabMetadata};

use super::session_move::{MoveRequest, MoveTarget};
use super::*;
use crate::session_list::reads::SessionListReads;
use crate::session_list::{ListedSession, ListedTab, MachineUpdate, SessionList, SessionListEntry};
use crate::session_list_popup::{PickedSessionListRow, SessionListChoice};

#[cfg(test)]
mod tests;

/// What the list calls this machine.
const THIS_MACHINE_NAME: &str = "this machine";

/// The reads of the open list.
#[derive(Default)]
pub(super) struct SessionListLink {
    /// The number of the newest reads. An update of older ones is dropped.
    serial: u64,
    /// The reads, or `None` while the list is closed.
    open_list: Option<OpenList>,
}

/// What the attachment holds of one open list.
struct OpenList {
    /// The reads, or `None` when their thread did not start.
    reads: Option<SessionListReads>,
    /// The saved servers, machine `n` at index `n - 1`.
    saved_servers: Vec<SavedServer>,
    /// The machine of the session on the screen.
    shown_machine_index: usize,
    /// How many machines the list has.
    machine_count: usize,
}

impl SessionListLink {
    /// Give `client` the update a read of serial `serial` reported for the
    /// machine `machine_index`.
    pub(super) fn apply_update(
        &self,
        client: &mut Client,
        serial: u64,
        machine_index: usize,
        machine_update: MachineUpdate,
    ) {
        if serial == self.serial {
            client.apply_session_list_update(machine_index, machine_update);
        }
    }
}

/// What one pass of the attach loop hands the list.
pub(super) struct SessionListPass<'a> {
    pub(super) home: &'a Home,
    pub(super) session_id: SessionId,
    pub(super) mouse_frame: Option<&'a MouseFrame>,
    pub(super) attach_settings: AttachSettings,
    pub(super) cell_size: Option<PixelCellSize>,
    pub(super) config_directory: Option<&'a Path>,
    pub(super) incoming_sender: &'a mpsc::SyncSender<Incoming>,
}

/// Bring the reads to the state of the list, and carry out the row a person
/// picked since the last pass:
///
/// - A question card closes the list.
/// - A list that just opened gets its machines, once a frame was painted.
/// - A closed list drops its reads.
///
/// Returns the ending of the shown session that a move held, when the picked
/// row ends the move without a switch ([`carry_out_choice`]). The attachment
/// ends with it.
#[must_use]
pub(super) fn sync_session_list(
    client: &mut Client,
    uplink: &mut Uplink,
    pass: &SessionListPass<'_>,
) -> Option<AttachmentEnding> {
    if client.find_prompt_card_mode().is_some() {
        client.close_session_list();
    }
    if let Some(choice) = client.take_session_list_choice() {
        let released_ending = carry_out_choice(client, uplink, pass, choice);
        if released_ending.is_some() {
            return released_ending;
        }
    }
    if !client.is_session_list_open() {
        uplink.session_list_link.open_list = None;
        return None;
    }
    if client.needs_session_list_machines() {
        if let Some(mouse_frame) = pass.mouse_frame {
            open_reads(client, uplink, pass, mouse_frame);
        }
    }
    if client.take_session_list_reload() {
        if let Some(OpenList {
            reads: Some(reads),
            machine_count,
            ..
        }) = &uplink.session_list_link.open_list
        {
            reads.read_machines((0..*machine_count).collect());
        }
    }
    None
}

/// Give the list its machines and start their reads.
fn open_reads(
    client: &mut Client,
    uplink: &mut Uplink,
    pass: &SessionListPass<'_>,
    mouse_frame: &MouseFrame,
) {
    let (saved_servers, store_failure_text) = match remote_client::load_saved_server_store() {
        Ok((_, saved_server_store)) => (saved_server_store.saved_servers, None),
        Err(load_error) => (Vec::new(), Some(load_error.to_string())),
    };
    let mut machine_names = vec![THIS_MACHINE_NAME.to_string()];
    machine_names.extend(
        saved_servers
            .iter()
            .map(remote_client::format_saved_server_label),
    );
    let shown_machine_index = match pass.home {
        Home::Local { .. } => 0,
        Home::Remote {
            saved_server_handle,
        } => {
            let saved_index =
                saved_server_handle
                    .refresh_saved_server()
                    .ok()
                    .and_then(|shown_server| {
                        saved_servers
                            .iter()
                            .position(|saved_server| *saved_server == shown_server)
                    });
            match saved_index {
                Some(server_index) => server_index + 1,
                None => {
                    // A server that was forgotten while its session is on the
                    // screen keeps its place in the list.
                    machine_names.push(
                        uplink
                            .server_label
                            .clone()
                            .unwrap_or_else(|| "server".to_string()),
                    );
                    machine_names.len() - 1
                }
            }
        }
    };
    let machine_count = machine_names.len();
    let shown_session = build_shown_session(
        pass.session_id,
        find_home_owner_user_id(pass.home),
        mouse_frame,
    );
    let mut session_list = SessionList::new(machine_names, shown_machine_index, shown_session);
    uplink.session_list_link.serial += 1;
    let serial = uplink.session_list_link.serial;
    let incoming_sender = pass.incoming_sender.clone();
    let reads_start = find_local_runtime_directory(pass.home)
        .map_err(|directory_error| directory_error.to_string())
        .and_then(|runtime_directory| {
            SessionListReads::start(
                runtime_directory,
                uplink.shared_sessions_base_directory.clone(),
                saved_servers.clone(),
                move |machine_index, update| {
                    let _ = incoming_sender.send(Incoming::SessionList {
                        serial,
                        machine_index,
                        update,
                    });
                },
            )
            .map_err(|spawn_error| spawn_error.to_string())
        });
    let reads = match reads_start {
        Ok(reads) => Some(reads),
        Err(start_failure_text) => {
            for machine_index in 0..machine_count {
                session_list.apply_machine_update(
                    machine_index,
                    MachineUpdate::failed(sanitize_reported_text(&start_failure_text)),
                );
            }
            None
        }
    };
    client.set_session_list(session_list);
    if let Some(store_failure_text) = store_failure_text {
        client.post_core_notification(
            NotificationSeverity::Warning,
            &end_sentence(&format!(
                "The saved servers are not listed: {}",
                sanitize_reported_text(&store_failure_text)
            )),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }
    if let Some(reads) = &reads {
        reads.read_machines((0..machine_count).collect());
    }
    uplink.session_list_link.open_list = Some(OpenList {
        reads,
        saved_servers,
        shown_machine_index,
        machine_count,
    });
}

/// The session on the screen, owned by `owner_user_id`, as `mouse_frame`
/// shows it.
fn build_shown_session(
    session_id: SessionId,
    owner_user_id: Option<u32>,
    mouse_frame: &MouseFrame,
) -> ListedSession {
    let session_snapshot = &mouse_frame.session_snapshot;
    ListedSession {
        session_id,
        session_name: sanitize_reported_text(&session_snapshot.session_name),
        tabs: session_snapshot
            .tabs_metadata
            .iter()
            .map(build_shown_tab)
            .collect(),
        is_waiting: session_snapshot
            .tabs_metadata
            .iter()
            .any(|tab| tab.has_waiting_pane),
        owner_user_id,
    }
}

/// The user id that owns the folder of the shared directory advertising the
/// session of `home`: the owner a `Home::Local` names, and `None` for a
/// session of this user's and for a server's session.
fn find_home_owner_user_id(home: &Home) -> Option<u32> {
    match home {
        Home::Local { owner_user_id, .. } => *owner_user_id,
        Home::Remote { .. } => None,
    }
}

fn build_shown_tab(tab: &TabMetadata) -> ListedTab {
    ListedTab {
        tab_id: tab.tab_id,
        tab_label: sanitize_reported_text(tab.pane_name.as_deref().unwrap_or(&tab.tab_name)),
        pane_folder: tab.pane_folder.as_deref().map(sanitize_reported_text),
        is_waiting: tab.has_waiting_pane,
    }
}

/// The runtime directory of this user on this machine.
fn find_local_runtime_directory(home: &Home) -> Result<PathBuf, CliError> {
    match home {
        Home::Local {
            runtime_directory, ..
        } => Ok(runtime_directory.clone()),
        Home::Remote { .. } => ipc_client::resolve_runtime_directory(),
    }
}

/// Ask the session to show `tab_id` to this terminal.
pub(super) fn focus_tab(client: &mut Client, uplink: &mut Uplink, tab_id: TabId) {
    uplink.submit_key_binding_command(
        client,
        CommandId::new(),
        Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Tab(TabReference::TabId(tab_id)),
            client_id: None,
        }),
        None,
    );
}

/// Go where the picked row says. The session on the screen only changes its
/// tab. Another session is joined while this one stays on the screen.
///
/// Returns the ending of the shown session that a move held, when the row
/// cancels that move ([`SessionMover::stay`](super::session_move::SessionMover::stay)) or the next move cannot start
/// ([`SessionMover::start_move`](super::session_move::SessionMover::start_move)).
#[must_use]
fn carry_out_choice(
    client: &mut Client,
    uplink: &mut Uplink,
    pass: &SessionListPass<'_>,
    (choice, picked_session_list_row): (SessionListChoice, PickedSessionListRow),
) -> Option<AttachmentEnding> {
    let PickedSessionListRow {
        machine_name,
        session_name,
        owner_user_id,
    } = picked_session_list_row;
    let (machine_index, session_id, tab_id) = match choice {
        SessionListChoice::Open(SessionListEntry::Session {
            machine_index,
            session_id,
        }) => (machine_index, Some(session_id), None),
        SessionListChoice::Open(SessionListEntry::Tab {
            machine_index,
            session_id,
            tab_id,
        }) => (machine_index, Some(session_id), Some(tab_id)),
        SessionListChoice::Open(SessionListEntry::NewSession { machine_index })
        | SessionListChoice::NewSession { machine_index } => (machine_index, None, None),
    };
    let Some(open_list) = &uplink.session_list_link.open_list else {
        return None;
    };
    let is_shown_machine = machine_index == open_list.shown_machine_index;
    if is_shown_machine
        && session_id == Some(pass.session_id)
        && owner_user_id == find_home_owner_user_id(pass.home)
    {
        let held_ending = uplink.session_mover.stay(client);
        if held_ending.is_some() {
            return held_ending;
        }
        if let Some(tab_id) = tab_id {
            focus_tab(client, uplink, tab_id);
        }
        return None;
    }
    let server = machine_index
        .checked_sub(1)
        .and_then(|server_index| open_list.saved_servers.get(server_index));
    let home_result = match server {
        _ if is_shown_machine && matches!(pass.home, Home::Remote { .. }) => Ok(pass.home.clone()),
        None => find_local_runtime_directory(pass.home).map(|runtime_directory| Home::Local {
            runtime_directory,
            owner_user_id,
        }),
        Some(saved_server) => SavedServerHandle::from_user_store(
            saved_server.server_addresses.clone(),
            saved_server.certificate_fingerprint.clone(),
        )
        .map(|saved_server_handle| Home::Remote {
            saved_server_handle,
        }),
    };
    let target_home = match home_result {
        Ok(target_home) => target_home,
        Err(home_error) => {
            client.post_core_notification(
                NotificationSeverity::Warning,
                &end_sentence(&format!(
                    "This terminal did not move: {}",
                    sanitize_reported_text(&home_error.to_string())
                )),
                NonZeroU32::MIN,
                SystemTime::now(),
            );
            return None;
        }
    };
    let target_name = match (session_id, session_name) {
        (Some(_), Some(session_name)) => format!("session {session_name}"),
        (Some(session_id), None) => session_id.to_string(),
        (None, _) => "a new session".to_string(),
    };
    let target_label = match target_home {
        Home::Local { .. } if session_id.is_some() => target_name,
        _ => format!("{target_name} on {machine_name}"),
    };
    uplink.session_mover.start_move(
        client,
        MoveRequest {
            home: target_home,
            target: match session_id {
                Some(session_id) => {
                    MoveTarget::Session(Some(SessionSelector::SessionId(session_id)))
                }
                None => MoveTarget::NewSession,
            },
            tab_id,
            target_label,
            attach_settings: pass.attach_settings,
            cell_size: pass.cell_size,
            config_directory: pass.config_directory.map(Path::to_path_buf),
        },
        pass.incoming_sender.clone(),
    )
}
