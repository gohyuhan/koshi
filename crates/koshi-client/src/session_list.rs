//! The list of the sessions of every machine: its machines, sessions and tabs,
//! the typed filter and the selected row.
//!
//! Machine `0` is this machine, and each saved server follows it. A row is
//! named by the ids of what it shows, so the selection stays on its session
//! while rows arrive, leave or are filtered out around it.

use koshi_core::discovery::SessionOverview;
use koshi_core::ids::{LayoutAreaId, SessionId, TabId};
pub use koshi_renderer::session_list::SessionListEntry;

pub mod reads;

#[cfg(test)]
mod tests;

/// One tab of a listed session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedTab {
    /// The tab's id.
    pub tab_id: TabId,
    /// The name of the tab's active pane, else the tab's own name.
    pub tab_label: String,
    /// The folder of the tab's active pane, when known.
    pub pane_folder: Option<String>,
    /// Whether a pane of the tab waits for a person.
    pub is_waiting: bool,
}

/// One session of a listed machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSession {
    /// The session's id.
    pub session_id: SessionId,
    /// The session's name.
    pub session_name: String,
    /// The session's tabs, in tab bar order.
    pub tabs: Vec<ListedTab>,
    /// Whether a pane of the session, floating panes included, waits for a
    /// person.
    pub is_waiting: bool,
    /// The user id that owns the folder of the shared directory advertising
    /// the session, or `None` for a session of this user's and for every
    /// session of a saved server.
    pub owner_user_id: Option<u32>,
}

impl ListedSession {
    /// The listed form of `session_overview`, whose texts are filtered
    /// already, owned by `owner_user_id` as [`ListedSession::owner_user_id`]
    /// states.
    #[must_use]
    pub fn from_overview(session_overview: &SessionOverview, owner_user_id: Option<u32>) -> Self {
        let tabs = session_overview
            .tabs
            .iter()
            .map(|tab| {
                let active_pane = session_overview
                    .panes
                    .iter()
                    .find(|pane| Some(pane.pane_id) == tab.active_pane_id);
                ListedTab {
                    tab_id: tab.tab_id,
                    tab_label: active_pane
                        .and_then(|pane| pane.pane_name.clone())
                        .unwrap_or_else(|| tab.tab_name.clone()),
                    pane_folder: active_pane.and_then(|pane| pane.pane_folder.clone()),
                    is_waiting: session_overview.panes.iter().any(|pane| {
                        pane.layout_area_id == LayoutAreaId::Tab(tab.tab_id)
                            && pane.attention.is_some()
                    }),
                }
            })
            .collect();
        ListedSession {
            session_id: session_overview.session.session_id,
            session_name: session_overview.session.session_name.clone(),
            tabs,
            is_waiting: session_overview
                .panes
                .iter()
                .any(|pane| pane.attention.is_some()),
            owner_user_id,
        }
    }
}

/// Where the read of one machine stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineReadState {
    /// The read is waiting or under way.
    Reading,
    /// The machine answered.
    Answered,
    /// The machine gave no list.
    Failed {
        /// What the machine's row says, such as `no answer`.
        row_text: String,
    },
}

/// What a read says about one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineUpdate {
    /// Where the read stands.
    pub read_state: MachineReadState,
    /// With [`MachineReadState::Reading`], sessions that answered so far, added
    /// to the machine's. Otherwise every session of the machine.
    pub sessions: Vec<ListedSession>,
    /// Whether this user may start a session there.
    pub can_start_session: bool,
    /// How many sessions of the machine run and did not answer.
    pub unanswered_session_count: usize,
}

impl MachineUpdate {
    /// The update of a read under way that has `sessions` so far.
    #[must_use]
    pub fn reading(sessions: Vec<ListedSession>) -> Self {
        MachineUpdate {
            read_state: MachineReadState::Reading,
            sessions,
            can_start_session: false,
            unanswered_session_count: 0,
        }
    }

    /// The update of a read that gave no list, whose row says `row_text`.
    #[must_use]
    pub fn failed(row_text: impl Into<String>) -> Self {
        MachineUpdate {
            read_state: MachineReadState::Failed {
                row_text: row_text.into(),
            },
            sessions: Vec::new(),
            can_start_session: false,
            unanswered_session_count: 0,
        }
    }
}

/// One machine of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedMachine {
    /// `this machine`, or the label of the saved server.
    pub machine_name: String,
    /// Where its read stands.
    pub read_state: MachineReadState,
    /// Its sessions, in name then session id order.
    pub sessions: Vec<ListedSession>,
    /// Whether this user may start a session there.
    pub can_start_session: bool,
    /// How many of its sessions run and did not answer.
    pub unanswered_session_count: usize,
}

/// One row of the list, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionListRow {
    /// The name of a machine and where its read stands. It is not selectable.
    Machine {
        /// The machine, `0` for this one.
        machine_index: usize,
    },
    /// A selectable row.
    Entry(SessionListEntry),
}

/// The list of sessions: what the reads gave, the typed filter and the
/// selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionList {
    /// This machine, then each saved server.
    machines: Vec<ListedMachine>,
    /// The machine and the session on the screen.
    shown_session: (usize, SessionId),
    /// What the person typed.
    filter_text: String,
    /// The row the selection stays on, also while the filter hides it.
    anchor_entry: SessionListEntry,
}

impl SessionList {
    /// The list of the machines `machine_names` names, this one first, each
    /// being read. `shown_session`, the session on the screen, stands on the
    /// machine `shown_machine_index` from the start and is selected.
    ///
    /// # Panics
    /// When `machine_names` has no machine `shown_machine_index`.
    #[must_use]
    pub fn new(
        machine_names: Vec<String>,
        shown_machine_index: usize,
        shown_session: ListedSession,
    ) -> Self {
        let mut machines: Vec<ListedMachine> = machine_names
            .into_iter()
            .map(|machine_name| ListedMachine {
                machine_name,
                read_state: MachineReadState::Reading,
                sessions: Vec::new(),
                can_start_session: false,
                unanswered_session_count: 0,
            })
            .collect();
        let session_id = shown_session.session_id;
        machines[shown_machine_index].sessions.push(shown_session);
        SessionList {
            machines,
            shown_session: (shown_machine_index, session_id),
            filter_text: String::new(),
            anchor_entry: SessionListEntry::Session {
                machine_index: shown_machine_index,
                session_id,
            },
        }
    }

    /// The machine `machine_index`, or `None` past the last one.
    #[must_use]
    pub fn get_machine(&self, machine_index: usize) -> Option<&ListedMachine> {
        self.machines.get(machine_index)
    }

    /// The session `session_id` of the machine `machine_index`.
    #[must_use]
    pub fn find_session(
        &self,
        machine_index: usize,
        session_id: SessionId,
    ) -> Option<&ListedSession> {
        self.get_machine(machine_index)?
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
    }

    /// Whether the session `session_id` of the machine `machine_index` is the
    /// one on the screen.
    #[must_use]
    pub fn is_shown_session(&self, machine_index: usize, session_id: SessionId) -> bool {
        self.shown_session == (machine_index, session_id)
    }

    /// What the person typed.
    #[must_use]
    pub fn get_filter_text(&self) -> &str {
        &self.filter_text
    }

    /// Filter the rows by `filter_text`, letter case ignored.
    pub fn set_filter_text(&mut self, filter_text: String) {
        self.filter_text = filter_text;
    }

    /// Take `machine_update` of the machine `machine_index`. An index past the
    /// last machine changes nothing. The session on the screen stays on its
    /// machine also when an update leaves it out.
    ///
    /// When the session of the selected row ends, the selection moves to the
    /// next row that stands, else to the one before it.
    pub fn apply_machine_update(&mut self, machine_index: usize, machine_update: MachineUpdate) {
        let entries_before = self.list_entries("");
        let Some(machine) = self.machines.get_mut(machine_index) else {
            return;
        };
        if machine_update.read_state == MachineReadState::Reading {
            for session in machine_update.sessions {
                machine
                    .sessions
                    .retain(|listed| listed.session_id != session.session_id);
                machine.sessions.push(session);
            }
        } else {
            // The session on the screen stays listed, whatever the read of its
            // machine gave.
            let (shown_machine_index, shown_session_id) = self.shown_session;
            let kept_session = (machine_index == shown_machine_index
                && !machine_update
                    .sessions
                    .iter()
                    .any(|session| session.session_id == shown_session_id))
            .then(|| {
                machine
                    .sessions
                    .iter()
                    .position(|session| session.session_id == shown_session_id)
                    .map(|position| machine.sessions.swap_remove(position))
            })
            .flatten();
            machine.sessions = machine_update.sessions;
            machine.sessions.extend(kept_session);
            machine.can_start_session = machine_update.can_start_session;
            machine.unanswered_session_count = machine_update.unanswered_session_count;
        }
        machine.read_state = machine_update.read_state;
        machine.sessions.sort_by(|left, right| {
            (&left.session_name, left.session_id).cmp(&(&right.session_name, right.session_id))
        });

        let entries_after = self.list_entries("");
        if entries_after.contains(&self.anchor_entry) {
            return;
        }
        let Some(anchor_position) = entries_before
            .iter()
            .position(|session_list_entry| *session_list_entry == self.anchor_entry)
        else {
            return;
        };
        let next_standing_entry = entries_before[anchor_position..]
            .iter()
            .chain(entries_before[..anchor_position].iter().rev())
            .find(|session_list_entry| entries_after.contains(session_list_entry));
        if let Some(next_standing_entry) = next_standing_entry {
            self.anchor_entry = *next_standing_entry;
        }
    }

    /// The rows that the filter leaves, top to bottom. With no filter, every
    /// machine has its row, whatever its read gave.
    #[must_use]
    pub fn list_rows(&self) -> Vec<SessionListRow> {
        self.list_filtered_rows(&self.filter_text)
    }

    /// The selected row: the one the selection stays on, else the first row
    /// that the filter leaves. `None` when it leaves no selectable row.
    #[must_use]
    pub fn find_selected_entry(&self) -> Option<SessionListEntry> {
        let entries = self.list_entries(&self.filter_text);
        if entries.contains(&self.anchor_entry) {
            return Some(self.anchor_entry);
        }
        entries.first().copied()
    }

    /// Whether `session_list_entry` is a row that the filter leaves.
    #[must_use]
    pub fn has_entry(&self, session_list_entry: SessionListEntry) -> bool {
        self.list_entries(&self.filter_text)
            .contains(&session_list_entry)
    }

    /// Select `session_list_entry`. An entry that the filter does not leave changes
    /// nothing.
    pub fn select_entry(&mut self, session_list_entry: SessionListEntry) {
        if self.has_entry(session_list_entry) {
            self.anchor_entry = session_list_entry;
        }
    }

    /// Select the row below the selected one. The last row stays selected.
    pub fn select_next_entry(&mut self) {
        self.select_entry_at_offset(1);
    }

    /// Select the row above the selected one. The first row stays selected.
    pub fn select_previous_entry(&mut self) {
        self.select_entry_at_offset(-1);
    }

    fn select_entry_at_offset(&mut self, row_offset: isize) {
        let entries = self.list_entries(&self.filter_text);
        if entries.is_empty() {
            return;
        }
        let selected_position = entries
            .iter()
            .position(|session_list_entry| *session_list_entry == self.anchor_entry)
            .unwrap_or(0);
        let new_position = selected_position
            .saturating_add_signed(row_offset)
            .min(entries.len() - 1);
        self.anchor_entry = entries[new_position];
    }

    fn list_entries(&self, filter_text: &str) -> Vec<SessionListEntry> {
        self.list_filtered_rows(filter_text)
            .into_iter()
            .filter_map(|row| match row {
                SessionListRow::Entry(session_list_entry) => Some(session_list_entry),
                SessionListRow::Machine { .. } => None,
            })
            .collect()
    }

    /// The rows `filter_text` leaves. A machine or a session whose own text
    /// holds it keeps every row under it. Otherwise the rows under it that hold
    /// it stay, with the rows above them.
    fn list_filtered_rows(&self, filter_text: &str) -> Vec<SessionListRow> {
        let wanted_text = filter_text.to_lowercase();
        let holds_wanted_text = |text: &str| text.to_lowercase().contains(&wanted_text);
        let mut rows = Vec::new();
        for (machine_index, machine) in self.machines.iter().enumerate() {
            let is_machine_wanted = holds_wanted_text(&machine.machine_name);
            let mut machine_rows = Vec::new();
            for session in &machine.sessions {
                let session_id = session.session_id;
                let is_session_wanted =
                    is_machine_wanted || holds_wanted_text(&session.session_name);
                let tab_rows: Vec<SessionListRow> = session
                    .tabs
                    .iter()
                    .filter(|tab| {
                        is_session_wanted
                            || holds_wanted_text(&tab.tab_label)
                            || tab.pane_folder.as_deref().is_some_and(holds_wanted_text)
                    })
                    .map(|tab| {
                        SessionListRow::Entry(SessionListEntry::Tab {
                            machine_index,
                            session_id,
                            tab_id: tab.tab_id,
                        })
                    })
                    .collect();
                if is_session_wanted || !tab_rows.is_empty() {
                    machine_rows.push(SessionListRow::Entry(SessionListEntry::Session {
                        machine_index,
                        session_id,
                    }));
                    machine_rows.extend(tab_rows);
                }
            }
            if machine.can_start_session && is_machine_wanted {
                machine_rows.push(SessionListRow::Entry(SessionListEntry::NewSession {
                    machine_index,
                }));
            }
            if is_machine_wanted || !machine_rows.is_empty() {
                rows.push(SessionListRow::Machine { machine_index });
                rows.append(&mut machine_rows);
            }
        }
        rows
    }
}
