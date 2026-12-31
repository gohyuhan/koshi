//! Read-only discovery snapshots answering the list and inspect queries.
//!
//! Each discovery struct describes one entity from live runtime state. A
//! `inspect` query renders one of them in full; a `list-*` query keeps the
//! ids and names off them and prints one row per entity. Every struct
//! carries the stable ids printed by Koshi, usable directly as explicit
//! `--session`/`--tab`/`--pane`/`--client` targets.
//!
//! [`SessionOverview`] gathers all four into one picture of a session. A caller
//! makes one request across the process boundary and keeps the rows its query
//! asked for.
//!
//! [`PaneDiscovery::working_directory`] serializes as the path's lossy UTF-8
//! string: bytes that are not valid UTF-8 become U+FFFD.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize, Serializer};

use crate::attention::AttentionReasonKind;
use crate::client::{ClientOrigin, TerminalFocus};
use crate::geometry::{PaneArea, Size};
use crate::ids::{ClientId, LayoutAreaId, PaneId, SessionId, TabId};
use crate::lock::LockMode;
use crate::program_status::{BlockedKind, ProgramStatusState};
use crate::session_start::SessionStartRecord;

/// One session, as `inspect session` reports it and `list-sessions` rows
/// are drawn from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDiscovery {
    /// Stable session id.
    pub session_id: SessionId,
    /// The session's generated display name.
    pub session_name: String,
    /// When the session was created.
    pub created_at: SystemTime,
    /// Ids of the clients currently attached.
    pub attached_client_ids: Vec<ClientId>,
    /// Number of panes the session holds: the panes of its tabs and its
    /// floating panes.
    pub pane_count: usize,
    /// The name of the grant that started the session from another machine.
    /// `None` for a session started on this machine, and for a caller that
    /// does not reach the whole machine or is another account of it.
    pub started_by: Option<String>,
}

/// One tab, as `inspect tab` reports it and `list-tabs` rows are drawn
/// from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabDiscovery {
    /// Stable tab id.
    pub tab_id: TabId,
    /// The session holding the tab.
    pub session_id: SessionId,
    /// The tab's generated display name.
    pub tab_name: String,
    /// The tab's position in the tab bar, zero-based.
    pub tab_index: usize,
    /// The tab's most-recently-focused pane, once one has been focused.
    pub active_pane_id: Option<PaneId>,
    /// Number of panes in the tab.
    pub pane_count: usize,
}

/// Where a pane sits in its life, as reported by discovery queries. Every
/// listed pane runs its child: a pane leaves its session when its child exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneLifecycle {
    /// The pane's child process is running. Serializes as `"Running"`.
    Running,
}

/// One pane, as `inspect pane` reports it and `list-panes` rows are drawn
/// from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneDiscovery {
    /// Stable pane id.
    pub pane_id: PaneId,
    /// The layout tree that holds the pane: its tab's, or its floating pane's.
    pub layout_area_id: LayoutAreaId,
    /// The session holding the pane.
    pub session_id: SessionId,
    /// The pane's name: its program's OSC 0/1/2 title, else the file name of
    /// the program the pane was started with. `None` when neither is known.
    pub pane_name: Option<String>,
    /// The folder the pane is in, with the session machine's home as `~`, or
    /// `host:/path` for a folder on another host. `None` when unknown.
    pub pane_folder: Option<String>,
    /// Working directory the pane started in, when known. Serializes as
    /// the path's lossy UTF-8 string.
    #[serde(serialize_with = "serialize_path_lossy")]
    pub working_directory: Option<PathBuf>,
    /// The argv the pane was spawned to run — program first, then its
    /// arguments — for a command pane; `None` for a shell pane.
    pub command_argv: Option<Vec<String>>,
    /// Where the pane sits in its life.
    pub lifecycle: PaneLifecycle,
    /// Ids of the clients whose focus is on this pane.
    pub focused_by_client_ids: Vec<ClientId>,
    /// The kind of the reason the pane waits for a person and the time the
    /// wait began, or `None` for a pane that waits for nobody.
    /// A row without `attention` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub attention: Option<PaneAttentionDiscovery>,
    /// The pane's root program status record, or `None` for a pane that holds
    /// no root record. A row without `program_status` is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub program_status: Option<PaneProgramStatusDiscovery>,
}

/// A pane's root program status record, as `list-panes` reports it: the
/// state, the blocked kind, the progress and the app name, and no title and
/// no message. A root record `state=blocked:kind=question:app=codex` reports
/// `{ program_status_state: Blocked, blocked_kind: Some(Question),
/// progress_percent: None, app_name: Some("codex") }`.
///
/// A message without one of the `Option` fields is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProgramStatusDiscovery {
    /// The state the record holds.
    pub program_status_state: ProgramStatusState,
    /// What the blocked program needs, or `None`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub blocked_kind: Option<BlockedKind>,
    /// 0 to 100, or `None` when the work is indeterminate.
    #[serde(deserialize_with = "Option::deserialize")]
    pub progress_percent: Option<u8>,
    /// The record's own app name, such as `cargo`, or `None`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub app_name: Option<String>,
}

/// A pane's wait for a person, as `list-panes` reports it: the kind of
/// the reason the pane shows, its most important one, and the time the pane
/// began to wait, and no title, body or exit code. A pane that waits since 14:02:11 on a notification titled
/// `build done` reports `{ reason_kind: Notify, raised_at: 14:02:11 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAttentionDiscovery {
    /// The kind of the reason the pane shows
    /// ([`Attention::get_shown_reason`](crate::attention::Attention::get_shown_reason)).
    pub reason_kind: AttentionReasonKind,
    /// The read time of the first signal since the last clear.
    pub raised_at: SystemTime,
}

/// One attached client, as `inspect client` reports it and `list-clients`
/// rows are drawn from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDiscovery {
    /// Stable client id.
    pub client_id: ClientId,
    /// The name the session gave the client at attach
    /// ([`resolve_client_label`](crate::client::resolve_client_label)), such
    /// as `bob`, `host-2` or `C-swift-otter`.
    pub label: String,
    /// The index the session gave the client at attach, held by no other
    /// attached client. The client prints as
    /// [`compute_client_number`](crate::client::compute_client_number) of it.
    pub color_index: u32,
    /// The session the client is attached to.
    pub session_id: SessionId,
    /// When the client attached.
    pub attached_at: SystemTime,
    /// The client's terminal viewport size.
    pub viewport_size: Size,
    /// The tab the client is viewing.
    pub active_tab_id: TabId,
    /// The pane that takes the client's input: its focused floating pane, else
    /// its focused pane in the tab it is viewing. `None` until it has focused
    /// one.
    pub focused_pane_id: Option<PaneId>,
    /// The client's modal input state.
    pub lock_mode: LockMode,
    /// Where the client connected from.
    pub origin: ClientOrigin,
    /// The pane region the client reported, exactly as it arrived, or `None`
    /// from a client that reported none.
    pub pane_area: Option<PaneArea>,
    /// What the client's terminal last reported about its keyboard focus: [`TerminalFocus::Unreported`]
    /// until its first `CSI I` or `CSI O` since it attached.
    pub terminal_focus: TerminalFocus,
}

/// One session described in full: itself, its tabs, every pane of its tabs,
/// its floating panes, and the clients attached to it.
///
/// This is what a session answers a discovery request with. The caller keeps
/// the rows its query asked for and drops the rest, and merges the overviews
/// of several sessions when a query spans more than one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOverview {
    /// The session itself.
    pub session: SessionDiscovery,
    /// The session's tabs, in tab-bar order.
    pub tabs: Vec<TabDiscovery>,
    /// Every pane of the session: the panes of its tabs in tab-bar order, then
    /// its floating panes in the order they were created.
    pub panes: Vec<PaneDiscovery>,
    /// The clients currently attached to the session.
    pub clients: Vec<ClientDiscovery>,
    /// The start of the session from another machine. `None` for a session
    /// started on this machine, and for every caller other than the account
    /// that runs the session.
    pub session_start: Option<SessionStartRecord>,
}

/// Which koshi server one [`ServerVersionRow`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerKind {
    /// The one router this machine runs.
    Router,
    /// One session's own server.
    Session,
}

/// What asking one koshi server for its build produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerBuild {
    /// The server answered and named this build.
    Running {
        /// The build it named, e.g. `0.2.0`.
        version: String,
    },
    /// The server answered and is too old to name its build.
    Unnamed,
    /// Nothing is listening there.
    NotRunning,
    /// The server could not be asked.
    Unreachable {
        /// What went wrong, as the caller would have been told.
        detail: String,
    },
}

/// One `server-version` row: a koshi server, and what asking it produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerVersionRow {
    /// Which server this row is about.
    pub server_kind: ServerKind,
    /// The session this row is about; absent on the router's row.
    pub session_id: Option<SessionId>,
    /// What asking it produced.
    pub build: ServerBuild,
}

/// What `koshi server-version` gathered: one row per koshi server asked, and
/// what was not asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerVersionReport {
    /// The router's row first, then one row per session, in session id order.
    pub server_version_rows: Vec<ServerVersionRow>,
    /// How many sessions the shared directory holds past the listing limit.
    /// They earn no row.
    pub unlisted_session_count: usize,
    /// How many paths the listings of sessions could not read. The sessions
    /// under each one earn no row.
    pub unread_path_count: usize,
    /// One line for each server that did not answer and each part of the
    /// listing that was not asked: `the router did not answer: …`.
    pub gap_notes: Vec<String>,
}

/// Serializes `None` as none and `Some(working_directory_path)` as the path's lossy UTF-8
/// string: bytes that are not valid UTF-8 become U+FFFD.
fn serialize_path_lossy<S>(
    working_directory: &Option<PathBuf>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match working_directory {
        Some(working_directory_path) => {
            serializer.serialize_some(&working_directory_path.to_string_lossy())
        }
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests;
