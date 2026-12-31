//! Building the discovery overview from live session state.
//!
//! [`Server::build_overview`] answers an IPC `Discovery` request: it walks the
//! process's session — tabs in bar order, every pane a tab's layout holds,
//! every floating pane, every attached client — and packs them into one
//! [`SessionOverview`], the serializable answer the CLI filters for whichever
//! listing or inspect query it was given. The dispatcher thread builds it,
//! from the same state a command reads.

use std::collections::HashMap;

use koshi_core::discovery::{
    ClientDiscovery, PaneAttentionDiscovery, PaneDiscovery, PaneLifecycle,
    PaneProgramStatusDiscovery, SessionDiscovery, SessionOverview, TabDiscovery,
};
use koshi_core::ids::{LayoutAreaId, PaneId};
use koshi_core::process::SpawnSpec;
use koshi_session::session::state::{Session, Tab};

use koshi_terminal::engine::TerminalEngine;

use crate::server::Server;

impl Server {
    /// Describe this process's running session as one [`SessionOverview`],
    /// or `None` when no session is running (the window between the last
    /// session ending and the process exiting).
    ///
    /// `session.pane_count` counts every pane the session registry holds, and
    /// each tab's `pane_count` every leaf of that tab's layout.
    /// Both keep counting a pane that `pane_discoveries` gives no row.
    #[must_use]
    pub fn build_overview(&self) -> Option<SessionOverview> {
        let session = self.get_sole_session()?;

        let mut tabs: Vec<&Tab> = session.tabs.values().collect();
        tabs.sort_by_key(|tab| tab.get_tab_index());
        let tab_discoveries = tabs
            .iter()
            .map(|tab| TabDiscovery {
                tab_id: tab.get_tab_id(),
                session_id: session.session_id,
                tab_name: tab.get_tab_name().to_string(),
                tab_index: tab.get_tab_index(),
                active_pane_id: tab.list_focus_mru().first().copied(),
                pane_count: tab.get_layout_tree().list_leaf_pane_ids().len(),
            })
            .collect();

        let pane_discoveries =
            list_pane_discoveries(session, &tabs, &self.terminal_engine_by_pane_id);

        let client_discoveries: Vec<ClientDiscovery> = session
            .clients
            .list_attached_clients()
            .map(|client| ClientDiscovery {
                client_id: client.get_client_id(),
                label: client.get_label().to_string(),
                color_index: client.get_color_index(),
                session_id: session.session_id,
                attached_at: client.get_attached_at(),
                viewport_size: client.get_viewport_size(),
                active_tab_id: client.get_active_tab_id(),
                focused_pane_id: client.get_active_focused_pane_id(),
                lock_mode: client.get_lock_mode(),
                origin: client.get_origin(),
                pane_area: client.get_reported_pane_area(),
                terminal_focus: client.get_terminal_focus(),
            })
            .collect();

        Some(SessionOverview {
            session: SessionDiscovery {
                session_id: session.session_id,
                session_name: session.session_name.clone(),
                created_at: session.created_at,
                attached_client_ids: client_discoveries
                    .iter()
                    .map(|client| client.client_id)
                    .collect(),
                pane_count: session.panes.count_pane_records(),
                started_by: session
                    .session_start
                    .as_ref()
                    .map(|session_start| session_start.granted_identity.clone()),
            },
            tabs: tab_discoveries,
            panes: pane_discoveries,
            clients: client_discoveries,
            session_start: session.session_start.clone(),
        })
    }
}

/// One [`PaneDiscovery`] row per pane that a tab's layout or the floating set
/// holds and the session registry knows: the tabs' panes in the tab-bar order
/// of the tabs holding them and layout order within each tab, then the
/// floating panes in the order they were created and each one's panes in
/// layout order. Each row names the tab or the floating pane that holds it.
/// A pane the registry does not hold gets no row.
fn list_pane_discoveries(
    session: &Session,
    tabs: &[&Tab],
    terminal_engine_by_pane_id: &HashMap<PaneId, TerminalEngine>,
) -> Vec<PaneDiscovery> {
    let mut pane_discoveries = Vec::with_capacity(session.panes.count_pane_records());
    for tab in tabs {
        for pane_id in tab.get_layout_tree().list_leaf_pane_ids() {
            pane_discoveries.extend(build_pane_discovery(
                session,
                LayoutAreaId::Tab(tab.get_tab_id()),
                pane_id,
                terminal_engine_by_pane_id,
            ));
        }
    }
    for floating_pane in session.floating_set.list_floating_panes() {
        for pane_id in floating_pane.list_pane_ids() {
            pane_discoveries.extend(build_pane_discovery(
                session,
                LayoutAreaId::FloatingPane(floating_pane.get_floating_pane_id()),
                pane_id,
                terminal_engine_by_pane_id,
            ));
        }
    }
    pane_discoveries
}

/// The [`PaneDiscovery`] row of `pane_id`, held by the layout tree
/// `layout_area_id`. `None` when the session registry does not hold
/// the pane: a pane whose child exited is gone from the registry. The lifecycle
/// is [`PaneLifecycle::Running`]. The title is the pane terminal's OSC 0/1/2
/// title, once the child has set one. `focused_by_client_ids` lists every
/// attached client whose input the pane takes
/// ([`Client::get_active_focused_pane_id`](koshi_session::client::Client::get_active_focused_pane_id)).
/// `attention` holds the kind and the start time of the pane's wait for a
/// person, and `None` for a pane that waits for nobody. `program_status`
/// holds the state, the blocked kind, the progress and the app name of the
/// pane's root program status record, and `None` for a pane with no root
/// record.
fn build_pane_discovery(
    session: &Session,
    layout_area_id: LayoutAreaId,
    pane_id: PaneId,
    terminal_engine_by_pane_id: &HashMap<PaneId, TerminalEngine>,
) -> Option<PaneDiscovery> {
    let pane_record = session.panes.get_pane_record_by_id(pane_id)?;
    let focused_by_client_ids = session
        .clients
        .list_attached_clients()
        .filter(|client| client.get_active_focused_pane_id() == Some(pane_id))
        .map(|client| client.get_client_id())
        .collect();
    Some(PaneDiscovery {
        pane_id,
        layout_area_id,
        session_id: session.session_id,
        pane_title: terminal_engine_by_pane_id
            .get(&pane_id)
            .and_then(|engine| engine.get_terminal_state().get_title().map(str::to_owned)),
        working_directory: pane_record.working_directory.clone(),
        command_argv: pane_record.spawn_spec.as_ref().map(list_spawn_argv),
        lifecycle: PaneLifecycle::Running,
        focused_by_client_ids,
        attention: pane_record
            .attention
            .as_ref()
            .map(|attention| PaneAttentionDiscovery {
                reason_kind: attention.get_shown_reason().get_reason_kind(),
                raised_at: attention.raised_at,
            }),
        program_status: pane_record
            .program_status_records
            .iter()
            .find(|program_status_record| program_status_record.record_id.is_empty())
            .map(|root_record| PaneProgramStatusDiscovery {
                program_status_state: root_record.program_status_state,
                blocked_kind: root_record.blocked_kind,
                progress_percent: root_record.progress_percent,
                app_name: root_record.app_name.clone(),
            }),
    })
}

/// A spawn spec as the argv discovery reports: the program first, then its
/// arguments.
fn list_spawn_argv(spawn_spec: &SpawnSpec) -> Vec<String> {
    let mut argv = Vec::with_capacity(spawn_spec.arguments.len() + 1);
    argv.push(spawn_spec.program.to_string_lossy().into_owned());
    argv.extend(spawn_spec.arguments.iter().cloned());
    argv
}

#[cfg(test)]
pub(crate) mod tests;
